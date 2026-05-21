use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use sensorium::afk::AfkState;
use sensorium::config::{Config, EnvelopeConfig};
use sensorium::core::envelope::Envelope;
use sensorium::core::session::{self, SessionSentinel};
use sensorium::core::source::{SourceIdentity, SpoolWriter};
use sensorium::core::uploader::UploaderConfig;
use sensorium::core::vlm::{RendererRegistry, VlmDispatcher, VlmHandle};
use sensorium::{BlobStore, DynSink, Spool, Uploader};
#[cfg(any(
    feature = "source-screenshot",
    feature = "source-quickcapture",
    feature = "source-active-window"
))]
use sensorium::core::source::Source;
use serde_json::json;
use tokio::signal;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

/// Synthetic source id for daemon-lifecycle envelopes (`meta.session.start`,
/// `meta.session.end`). Not a `Source` trait impl — sensoriumd writes these
/// directly from main.
const META_SOURCE: &str = "meta";

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();
    let config_path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("config.toml"));
    info!("loading config from {}", config_path.display());
    let cfg = Config::load(&config_path)?;

    let identity_host = resolve_host(&cfg.envelope);
    let session_id = resolve_session_id(&cfg.envelope);
    info!(host = %identity_host, session = %session_id, "process identity");

    let spool = Spool::open(&cfg.spool.db_path).await?;
    let blobs = BlobStore::open(&cfg.spool.blob_root).await?;

    // Build sinks
    let sinks = build_sinks(&cfg).await?;
    if sinks.is_empty() {
        warn!("no sinks enabled — envelopes will accumulate in the spool");
    }
    let sink_ids: Arc<Vec<String>> = Arc::new(sinks.iter().map(|s| s.id().to_string()).collect());
    for id in sink_ids.iter() {
        info!(sink = %id, "sink enabled");
    }

    let cancel = CancellationToken::new();

    // Start afk monitor first so we have its state receiver to give to the
    // VLM dispatcher. The monitor task itself is parked onto `handles`
    // alongside the uploader and sources later.
    let mut handles: Vec<JoinHandle<Result<()>>> = Vec::new();
    let afk_state_rx: Option<watch::Receiver<AfkState>> = if cfg.afk.enabled {
        let handle = sensorium::afk::AfkMonitor::spawn(
            spool.clone(),
            identity_host.clone(),
            session_id.clone(),
            cfg.afk.clone(),
            cancel.clone(),
        );
        let rx = handle.state.clone();
        handles.push(handle.join);
        info!("afk monitor enabled");
        Some(rx)
    } else {
        None
    };

    // Optional VLM dispatcher. When enabled it returns an `envelope_tx` that
    // every SpoolWriter mirrors successful writes into; without it, writers
    // get `None` and behave exactly as before.
    let (event_tx, vlm_handle): (Option<mpsc::Sender<Envelope>>, Option<VlmHandle>) = if cfg
        .vlm
        .enabled
    {
        let registry = build_renderer_registry();
        match VlmDispatcher::builder()
            .with_registry(registry)
            .spawn(
                cfg.vlm.clone(),
                spool.clone(),
                blobs.clone(),
                sink_ids.clone(),
                identity_host.clone(),
                session_id.clone(),
                afk_state_rx.clone(),
                cancel.clone(),
            )
            .await
        {
            Ok(h) => {
                info!("vlm dispatcher enabled");
                (Some(h.envelope_tx.clone()), Some(h))
            }
            Err(e) => {
                warn!(error = %e, "vlm dispatcher failed to start; continuing without it");
                (None, None)
            }
        }
    } else {
        (None, None)
    };

    // Meta-envelope writer (session.start/end, crash backfill). Uses the same
    // spool + sink fan-out as real sources, but with a synthetic source id.
    let meta_writer = {
        let start_seq = spool.max_seq(META_SOURCE).await?;
        let identity = SourceIdentity {
            source: META_SOURCE.to_string(),
            host: identity_host.clone(),
            session_id: session_id.clone(),
        };
        SpoolWriter::new(spool.clone(), identity, start_seq, sink_ids.clone())
            .with_event_tx(event_tx.clone())
    };

    // Session sentinel: previous-process crash inference.
    let sentinel_path = session::sentinel_path(&cfg.spool.db_path);
    let started_at: DateTime<Utc> = Utc::now();
    if let Err(e) = handle_previous_sentinel(&sentinel_path, &meta_writer).await {
        warn!(error = %e, "failed to process previous session sentinel");
    }
    if let Err(e) = write_session_start(&meta_writer, &session_id, &identity_host, started_at).await {
        warn!(error = %e, "failed to write meta.session.start");
    }
    let current_sentinel = SessionSentinel {
        session_id: session_id.clone(),
        started_at,
        clean_exit: false,
    };
    if let Err(e) = session::write_sentinel(&sentinel_path, &current_sentinel).await {
        warn!(error = %e, "failed to write session sentinel");
    }

    // Start uploader (runs even with zero sinks; the GC tick is harmless)
    let uploader_cfg = UploaderConfig {
        batch: cfg.uploader.batch,
        flush: Duration::from_millis(cfg.uploader.flush_ms),
        max_retries: cfg.uploader.max_retries,
        base_backoff: Duration::from_millis(cfg.uploader.base_backoff_ms),
        max_backoff: Duration::from_millis(cfg.uploader.max_backoff_ms),
        gc_after: Duration::from_secs(cfg.spool.purge_after_delivered_hours * 3600),
        gc_interval: Duration::from_secs(60),
    };
    let uploader = Uploader::new(spool.clone(), blobs.clone(), sinks, uploader_cfg);
    handles.extend(uploader.spawn(cancel.clone()));

    // Push VLM dispatcher join handles onto the main shutdown set.
    // `event_tx` (the channel clone the dispatcher reads from) is held by
    // every SpoolWriter we just built, so the channel itself stays open
    // even as we drop the handle's senders here. `redescribe_tx` is unused
    // in the daemon — only the viewer needs that path.
    if let Some(mut h) = vlm_handle {
        handles.extend(h.join_handles.drain(..));
    }

    // Start sources
    let source_handles = build_and_run_sources(
        &cfg,
        spool.clone(),
        blobs.clone(),
        &identity_host,
        &session_id,
        sink_ids.clone(),
        event_tx.clone(),
        cancel.clone(),
    )
    .await?;
    handles.extend(source_handles);

    info!("sensoriumd up");

    // Exit on Ctrl-C / SIGTERM, or if any task cancels the global token
    // (sources do this when they hit an unrecoverable error such as a
    // persistently failing spool).
    let reason: &'static str = tokio::select! {
        r = shutdown_signal() => {
            info!(reason = r, "shutdown signal received");
            r
        }
        _ = cancel.cancelled() => {
            warn!("shutdown triggered by task cancellation");
            "task_failure"
        }
    };

    // Write session.end while the uploader is still running so it has a chance
    // to flush before we cancel. Any envelope still pending in the spool will
    // be redelivered on next startup. Sentinel only flips clean if the end
    // envelope was durably appended — otherwise we want the next start to
    // backfill a crash_inferred for this session.
    match write_session_end(&meta_writer, &session_id, reason, None).await {
        Ok(_) => {
            // Mark sentinel clean *before* draining tasks: if we get killed
            // during the (potentially slow) drain, the next start would
            // otherwise see clean_exit=false and emit a duplicate
            // crash_inferred for a session that already wrote a proper end.
            let final_sentinel = SessionSentinel {
                clean_exit: true,
                ..current_sentinel
            };
            if let Err(e) = session::write_sentinel(&sentinel_path, &final_sentinel).await {
                warn!(error = %e, "failed to mark sentinel clean exit");
            }
        }
        Err(e) => {
            warn!(error = %e, "failed to write meta.session.end — leaving sentinel dirty so next start backfills crash_inferred");
        }
    }

    cancel.cancel();

    for h in handles {
        match h.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(error = %e, "task exited with error"),
            Err(e) => warn!(error = %e, "task join error"),
        }
    }

    info!("sensoriumd stopped");
    Ok(())
}

async fn write_session_start(
    writer: &SpoolWriter,
    session_id: &str,
    host: &str,
    started_at: DateTime<Utc>,
) -> Result<()> {
    let payload = json!({
        "reason": "cold_start",
        "started_at": started_at,
        "session_id": session_id,
        "host": host,
    });
    let b = Envelope::builder(META_SOURCE, "meta.session.start")
        .occurred_at(started_at)
        .payload_value(payload);
    writer.write(b).await?;
    Ok(())
}

async fn write_session_end(
    writer: &SpoolWriter,
    session_id_for_payload: &str,
    reason: &str,
    previous_session_id: Option<&str>,
) -> Result<()> {
    let now = Utc::now();
    let mut payload = json!({
        "reason": reason,
        "ended_at": now,
        "session_id": session_id_for_payload,
    });
    if let Some(prev) = previous_session_id {
        payload["previous_session_id"] = json!(prev);
    }
    let b = Envelope::builder(META_SOURCE, "meta.session.end")
        .occurred_at(now)
        .payload_value(payload);
    writer.write(b).await?;
    Ok(())
}

async fn handle_previous_sentinel(path: &std::path::Path, writer: &SpoolWriter) -> Result<()> {
    let Some(prev) = session::read_sentinel(path).await? else {
        return Ok(());
    };
    if prev.clean_exit {
        return Ok(());
    }
    warn!(
        previous_session = %prev.session_id,
        "previous session did not exit cleanly — backfilling crash_inferred"
    );
    // Backfill is stamped as the *current* session (that's the writer's
    // identity); the previous session id rides in payload.
    write_session_end(writer, &prev.session_id, "crash_inferred", Some(&prev.session_id)).await
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

fn resolve_host(cfg: &EnvelopeConfig) -> String {
    if cfg.host == "auto" {
        hostname::get()
            .ok()
            .and_then(|s| s.into_string().ok())
            .unwrap_or_else(|| "unknown".to_string())
    } else {
        cfg.host.clone()
    }
}

fn resolve_session_id(cfg: &EnvelopeConfig) -> String {
    if cfg.session_id == "auto" {
        Uuid::new_v4().to_string()
    } else {
        cfg.session_id.clone()
    }
}

async fn build_sinks(_cfg: &Config) -> Result<Vec<DynSink>> {
    let mut sinks: Vec<DynSink> = Vec::new();

    if let Some(t) = &_cfg.sinks.fs {
        if t.enabled {
            let s = sensorium::sinks::fs::FsSink::open(t.inner.clone())
                .await
                .context("init fs sink")?;
            sinks.push(Arc::new(s));
        }
    }

    #[cfg(feature = "sink-s3")]
    if let Some(t) = &_cfg.sinks.s3 {
        if t.enabled {
            let s = sensorium::sinks::s3::S3Sink::new(t.inner.clone()).context("init s3 sink")?;
            sinks.push(Arc::new(s));
        }
    }

    #[cfg(feature = "sink-backend")]
    if let Some(t) = &_cfg.sinks.backend {
        if t.enabled {
            let s = sensorium::sinks::backend::BackendSink::new(t.inner.clone())
                .context("init backend sink")?;
            sinks.push(Arc::new(s));
        }
    }

    Ok(sinks)
}

async fn build_and_run_sources(
    _cfg: &Config,
    _spool: Spool,
    _blobs: BlobStore,
    _host: &str,
    _session_id: &str,
    _sink_ids: Arc<Vec<String>>,
    _event_tx: Option<mpsc::Sender<Envelope>>,
    _cancel: CancellationToken,
) -> Result<Vec<JoinHandle<Result<()>>>> {
    #[allow(unused_mut)]
    let mut handles = Vec::new();

    #[cfg(feature = "source-screenshot")]
    if let Some(t) = &_cfg.sources.screenshot {
        if t.enabled {
            let source =
                sensorium::sources::screenshot::ScreenshotSource::new(t.inner.clone(), _blobs.clone());
            spawn_source(
                Box::new(source),
                &_spool,
                _host,
                _session_id,
                _sink_ids.clone(),
                _event_tx.clone(),
                _cancel.clone(),
                &mut handles,
            )
            .await?;
        }
    }

    #[cfg(feature = "source-quickcapture")]
    if let Some(t) = &_cfg.sources.quickcapture {
        if t.enabled {
            let source =
                sensorium::sources::quickcapture::QuickCaptureSource::new(t.inner.clone(), _blobs.clone())
                    .await
                    .context("init quickcapture source")?;
            spawn_source(
                Box::new(source),
                &_spool,
                _host,
                _session_id,
                _sink_ids.clone(),
                _event_tx.clone(),
                _cancel.clone(),
                &mut handles,
            )
            .await?;
        }
    }

    #[cfg(feature = "source-active-window")]
    if let Some(t) = &_cfg.sources.active_window {
        if t.enabled {
            let source = sensorium::sources::active_window::ActiveWindowSource::new(
                t.inner.clone(),
                _blobs.clone(),
            );
            spawn_source(
                Box::new(source),
                &_spool,
                _host,
                _session_id,
                _sink_ids.clone(),
                _event_tx.clone(),
                _cancel.clone(),
                &mut handles,
            )
            .await?;
        }
    }

    Ok(handles)
}

#[cfg(any(
    feature = "source-screenshot",
    feature = "source-quickcapture",
    feature = "source-active-window"
))]
async fn spawn_source(
    source: Box<dyn Source>,
    spool: &Spool,
    host: &str,
    session_id: &str,
    sink_ids: Arc<Vec<String>>,
    event_tx: Option<mpsc::Sender<Envelope>>,
    cancel: CancellationToken,
    handles: &mut Vec<JoinHandle<Result<()>>>,
) -> Result<()> {
    let id = source.id().to_string();
    let start_seq = spool.max_seq(&id).await?;
    let identity = SourceIdentity {
        source: id.clone(),
        host: host.to_string(),
        session_id: session_id.to_string(),
    };
    let writer =
        SpoolWriter::new(spool.clone(), identity, start_seq, sink_ids).with_event_tx(event_tx);
    info!(source = %id, start_seq, "starting source");
    handles.push(source.run(writer, cancel));
    Ok(())
}

/// Build the per-source renderer registry. Feature-gated so unused renderers
/// don't link in. Add new sources here when they implement `render_for_vlm`.
fn build_renderer_registry() -> RendererRegistry {
    let r = RendererRegistry::new();
    #[cfg(feature = "source-screenshot")]
    let r = r.register("screenshot", sensorium::sources::screenshot::render_for_vlm);
    #[cfg(feature = "source-active-window")]
    let r = r.register(
        "active_window",
        sensorium::sources::active_window::render_for_vlm,
    );
    #[cfg(feature = "source-quickcapture")]
    let r = r.register(
        "quickcapture",
        sensorium::sources::quickcapture::render_for_vlm,
    );
    r
}

async fn shutdown_signal() -> &'static str {
    let ctrl_c = async {
        signal::ctrl_c().await.ok();
        "ctrl_c"
    };

    #[cfg(unix)]
    let term = async {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut s) = signal(SignalKind::terminate()) {
            s.recv().await;
        }
        "sigterm"
    };

    #[cfg(not(unix))]
    let term = async {
        std::future::pending::<()>().await;
        "sigterm" // unreachable
    };

    tokio::select! {
        r = ctrl_c => r,
        r = term => r,
    }
}

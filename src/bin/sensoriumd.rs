use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use sensorium::config::{Config, EnvelopeConfig};
use sensorium::core::uploader::UploaderConfig;
use sensorium::{BlobStore, DynSink, Spool, Uploader};
#[cfg(any(
    feature = "source-screenshot",
    feature = "source-quickcapture",
    feature = "source-active-window"
))]
use sensorium::core::source::{Source, SourceIdentity, SpoolWriter};
use tokio::signal;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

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
    let mut handles: Vec<JoinHandle<Result<()>>> = uploader.spawn(cancel.clone());

    // Start sources
    let source_handles = build_and_run_sources(
        &cfg,
        spool.clone(),
        blobs.clone(),
        &identity_host,
        &session_id,
        sink_ids.clone(),
        cancel.clone(),
    )
    .await?;
    handles.extend(source_handles);

    info!("sensoriumd up");

    // Exit on Ctrl-C / SIGTERM, or if any task cancels the global token
    // (sources do this when they hit an unrecoverable error such as a
    // persistently failing spool).
    tokio::select! {
        _ = shutdown_signal() => info!("shutdown signal received"),
        _ = cancel.cancelled() => warn!("shutdown triggered by task cancellation"),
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
                _cancel.clone(),
                &mut handles,
            )
            .await?;
        }
    }

    #[cfg(feature = "source-active-window")]
    if let Some(t) = &_cfg.sources.active_window {
        if t.enabled {
            let source =
                sensorium::sources::active_window::ActiveWindowSource::new(t.inner.clone());
            spawn_source(
                Box::new(source),
                &_spool,
                _host,
                _session_id,
                _sink_ids.clone(),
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
    let writer = SpoolWriter::new(spool.clone(), identity, start_seq, sink_ids);
    info!(source = %id, start_seq, "starting source");
    handles.push(source.run(writer, cancel));
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c().await.ok();
    };

    #[cfg(unix)]
    let term = async {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut s) = signal(SignalKind::terminate()) {
            s.recv().await;
        }
    };

    #[cfg(not(unix))]
    let term = async { std::future::pending::<()>().await };

    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
}

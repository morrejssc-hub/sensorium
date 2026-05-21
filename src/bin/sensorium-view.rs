//! Minimal single-page viewer for an fs-sink directory.
//!
//! Thin CLI wrapper around `sensorium::viewer`. The Tauri shell calls into
//! the same library entry points.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use sensorium::BlobStore;
use sensorium::Spool;
use sensorium::config::Config;
use sensorium::core::vlm::{
    RendererRegistry, UserRedescribeReq, VlmDispatcher, VlmHandle,
};
use sensorium::process::Store;
use sensorium::viewer::RedescribeHandle;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = parse_args()?;

    // Config is *optional* when an explicit root is given — the original
    // documented usage was `sensorium-view <fs-sink-root>` with no config
    // file in cwd, and we keep that working. Without a config we fall back
    // to ProcessConfig defaults for the process db.
    let cfg = match Config::load(&args.config) {
        Ok(c) => Some(c),
        Err(e) => {
            if args.root.is_none() {
                return Err(e).with_context(|| {
                    format!("load config {} (needed to infer fs root)", args.config.display())
                });
            }
            tracing::warn!(
                error = %e,
                "config {} not loaded; using defaults for process db",
                args.config.display()
            );
            None
        }
    };

    let root = match args.root {
        Some(p) => p,
        None => cfg
            .as_ref()
            .and_then(|c| c.sinks.fs.as_ref().map(|t| t.inner.path.clone()))
            .context("no fs-sink in config and no --root provided")?,
    };

    let (db_path, idle_gap_ms, afk) = match &cfg {
        Some(c) => {
            let spool = Spool::open(&c.spool.db_path)
                .await
                .with_context(|| format!("open spool {}", c.spool.db_path.display()))?;
            (
                c.process.db_path.clone(),
                c.process.idle_gap_ms,
                Some((spool, c.process.afk_hard_cut_ms)),
            )
        }
        None => {
            let defaults = sensorium::process::ProcessConfig::default();
            // No config means no spool path either — segmenter rerun from the
            // viewer simply won't see afk intervals. fs-sink-only viewing.
            (defaults.db_path, defaults.idle_gap_ms, None)
        }
    };

    let store = Store::open(&db_path)
        .await
        .context("open process store")?;

    // Optional VLM dispatcher for this binary. sensoriumd is the primary
    // dispatcher owner; sensorium-view runs its own only so the "re-describe
    // this segment" button has somewhere to push to when the user runs the
    // viewer standalone (no co-located daemon). When sensoriumd is running
    // it will write to the same outbox anyway, so this is opportunistic.
    let cancel = CancellationToken::new();
    let (redescribe, vlm_handle): (Option<RedescribeHandle>, Option<VlmHandle>) = match &cfg {
        Some(c) if c.vlm.enabled => {
            let spool = Spool::open(&c.spool.db_path)
                .await
                .with_context(|| format!("open spool {}", c.spool.db_path.display()))?;
            let blobs = BlobStore::open(&c.spool.blob_root).await?;
            // The viewer has no remote sinks to fan out to; the dispatcher's
            // own emitted envelopes land in the fs-sink later by way of the
            // sensoriumd uploader (if any). An empty sink list is harmless.
            let sink_ids: Arc<Vec<String>> = Arc::new(Vec::new());
            let registry = build_renderer_registry();
            let host = hostname::get()
                .ok()
                .and_then(|s| s.into_string().ok())
                .unwrap_or_else(|| "viewer".into());
            let session_id = uuid::Uuid::new_v4().to_string();
            match VlmDispatcher::builder()
                .with_registry(registry)
                .spawn(
                    c.vlm.clone(),
                    spool.clone(),
                    blobs,
                    sink_ids,
                    host,
                    session_id,
                    None,
                    cancel.clone(),
                )
                .await
            {
                Ok(h) => {
                    let tx = h.redescribe_tx.clone();
                    let store_for_resolve = store.clone();
                    let f: RedescribeHandle = Arc::new(move |segment_id: String| {
                        let tx = tx.clone();
                        let store = store_for_resolve.clone();
                        Box::pin(async move {
                            let seg = store
                                .get_segment(&segment_id)
                                .await?
                                .ok_or_else(|| {
                                    anyhow::anyhow!("segment {segment_id} not found")
                                })?;
                            let start_ms = seg.start_ts;
                            let end_ms = seg
                                .end_ts
                                .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
                            tx.send(UserRedescribeReq::Range { start_ms, end_ms })
                                .await
                                .map_err(|e| anyhow::anyhow!("send redescribe req: {e}"))?;
                            Ok(())
                        })
                    });
                    info!("vlm dispatcher started for sensorium-view");
                    (Some(f), Some(h))
                }
                Err(e) => {
                    tracing::warn!(error = %e, "vlm dispatcher failed to start in viewer; continuing without it");
                    (None, None)
                }
            }
        }
        _ => (None, None),
    };

    let addr = SocketAddr::from(([127, 0, 0, 1], args.port));
    let listener = sensorium::viewer::bind(&root, addr).await?;
    let bound = listener.local_addr()?;
    info!(addr = %bound, root = %root.display(), db = %db_path.display(), "sensorium-view listening");
    println!("open http://{}/", bound);
    let cfg = sensorium::viewer::ViewerConfig {
        root,
        store,
        idle_gap_ms,
        afk,
        user_audit: None,
        redescribe,
    };
    let serve_result = sensorium::viewer::serve(listener, cfg).await;
    // Tear down dispatcher tasks on serve exit.
    cancel.cancel();
    if let Some(mut h) = vlm_handle {
        for jh in h.join_handles.drain(..) {
            let _ = jh.await;
        }
    }
    serve_result
}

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

struct Args {
    root: Option<PathBuf>,
    config: PathBuf,
    port: u16,
}

fn parse_args() -> Result<Args> {
    let mut it = std::env::args().skip(1);
    let mut root: Option<PathBuf> = None;
    let mut config: PathBuf = PathBuf::from("config.toml");
    let mut port: u16 = 8765;
    while let Some(a) = it.next() {
        match a.as_str() {
            "--port" | "-p" => {
                port = it
                    .next()
                    .context("--port requires a value")?
                    .parse()
                    .context("invalid port")?;
            }
            "--config" | "-c" => {
                config = PathBuf::from(it.next().context("--config requires a value")?);
            }
            "-h" | "--help" => {
                println!(
                    "usage: sensorium-view [<fs-sink-root>] [--config config.toml] [--port 8765]\n\n\
                     With <fs-sink-root>: config.toml is optional; the process db falls back\n\
                     to its ProcessConfig defaults.\n\
                     Without <fs-sink-root>: config.toml is required to find [sinks.fs]."
                );
                std::process::exit(0);
            }
            other => {
                if root.is_some() {
                    anyhow::bail!("unexpected argument: {other}");
                }
                root = Some(PathBuf::from(other));
            }
        }
    }
    Ok(Args { root, config, port })
}

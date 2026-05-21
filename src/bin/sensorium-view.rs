//! Minimal single-page viewer for an fs-sink directory.
//!
//! Thin CLI wrapper around `sensorium::viewer`. The Tauri shell calls into
//! the same library entry points.

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use sensorium::Spool;
use sensorium::config::Config;
use sensorium::process::Store;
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

    let addr = SocketAddr::from(([127, 0, 0, 1], args.port));
    let listener = sensorium::viewer::bind(&root, addr).await?;
    let bound = listener.local_addr()?;
    info!(addr = %bound, root = %root.display(), db = %db_path.display(), "sensorium-view listening");
    println!("open http://{}/", bound);
    // Standalone `sensorium-view` has no orchestrator hooks: no audit
    // emitter (single-machine read-mostly tool), no VLM dispatcher
    // (sensoriumd owns that). The defaults degrade gracefully on the
    // server side, so the SPA can talk to either flavor uniformly.
    let cfg = sensorium::viewer::ViewerConfig {
        root,
        store,
        idle_gap_ms,
        afk,
        user_audit: None,
        redescribe: None,
    };
    sensorium::viewer::serve(listener, cfg).await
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

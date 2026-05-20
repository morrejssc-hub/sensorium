//! Minimal single-page viewer for an fs-sink directory.
//!
//! Thin CLI wrapper around `sensorium::viewer`. The Tauri shell calls into
//! the same library entry points.

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use tracing::info;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let (root, addr) = parse_args()?;
    let listener = sensorium::viewer::bind(&root, addr).await?;
    let bound = listener.local_addr()?;
    info!(addr = %bound, root = %root.display(), "sensorium-view listening");
    println!("open http://{}/", bound);
    sensorium::viewer::serve(listener, root).await
}

fn parse_args() -> Result<(PathBuf, SocketAddr)> {
    let mut args = std::env::args().skip(1);
    let mut root: Option<PathBuf> = None;
    let mut port: u16 = 8765;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--port" | "-p" => {
                port = args
                    .next()
                    .context("--port requires a value")?
                    .parse()
                    .context("invalid port")?;
            }
            "-h" | "--help" => {
                println!("usage: sensorium-view <fs-sink-root> [--port 8765]");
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
    let root = root.context("usage: sensorium-view <fs-sink-root> [--port 8765]")?;
    Ok((root, SocketAddr::from(([127, 0, 0, 1], port))))
}

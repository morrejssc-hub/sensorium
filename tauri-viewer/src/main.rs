//! Tauri desktop shell around the embedded `sensorium::viewer` HTTP server.
//!
//! Strategy for the first cut: spawn the existing axum router on an ephemeral
//! 127.0.0.1 port and point a Tauri WebviewWindow at it. Reuses the JSX SPA
//! and `/api/envelopes` endpoint unchanged. A later pass can replace the
//! in-process HTTP hop with Tauri commands.

#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};
use tracing::info;
use tracing_subscriber::EnvFilter;

fn parse_root() -> Result<PathBuf> {
    if let Some(arg) = std::env::args().nth(1) {
        return Ok(PathBuf::from(arg));
    }
    if let Ok(env) = std::env::var("SENSORIUM_FS_ROOT") {
        return Ok(PathBuf::from(env));
    }
    anyhow::bail!(
        "fs-sink root not provided: pass as first arg or set SENSORIUM_FS_ROOT"
    )
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let root = parse_root()?;
    let rt = tokio::runtime::Runtime::new().context("build tokio runtime")?;

    // Bind synchronously on tokio so we can pass the resolved URL into the
    // webview before `axum::serve` takes over the listener.
    let addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let listener = rt
        .block_on(sensorium::viewer::bind(&root, addr))
        .context("bind viewer listener")?;
    let bound = listener.local_addr()?;
    let url = format!("http://{}/", bound);
    info!(%url, root = %root.display(), "tauri viewer starting");

    // Hand the serve loop to a background task on the runtime.
    let serve_root = root.clone();
    rt.spawn(async move {
        if let Err(e) = sensorium::viewer::serve(listener, serve_root).await {
            tracing::error!(error = %e, "viewer server exited");
        }
    });

    // Keep the runtime alive for the lifetime of the Tauri app.
    let _guard = rt.enter();

    tauri::Builder::default()
        .setup(move |app| {
            let url_parsed: tauri::Url = url.parse().expect("valid http url");
            WebviewWindowBuilder::new(
                app,
                "main",
                WebviewUrl::External(url_parsed),
            )
            .title("Sensorium Viewer")
            .inner_size(1280.0, 800.0)
            .build()?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .context("run tauri app")?;

    // Hold the runtime until Tauri exits so the spawned serve task isn't dropped.
    drop(_guard);
    drop(rt);
    Ok(())
}

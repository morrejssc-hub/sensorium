//! Minimal single-page viewer for an fs-sink directory.
//!
//! Serves an HTML grid of captured frames, an `/api/envelopes` JSON endpoint,
//! and the underlying blob files. Reads directly from disk on each request —
//! this is the smallest thing that closes the "see what was captured" loop
//! without coupling to the spool or the daemon.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::Html,
    routing::get,
};
use sensorium::core::envelope::Envelope;
use serde::{Deserialize, Serialize};
use tokio::fs;
use tower_http::services::ServeDir;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Clone)]
struct AppState {
    root: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let (root, addr) = parse_args()?;
    fs::metadata(&root)
        .await
        .with_context(|| format!("fs-sink root not found: {}", root.display()))?;

    let state = Arc::new(AppState { root: root.clone() });
    let app = Router::new()
        .route("/", get(index))
        .route("/api/envelopes", get(list_envelopes))
        .route("/vendor/react.development.js",     get(|| async { js(include_str!("../viewer/vendor/react.development.js")) }))
        .route("/vendor/react-dom.development.js", get(|| async { js(include_str!("../viewer/vendor/react-dom.development.js")) }))
        .route("/vendor/babel.min.js",             get(|| async { js(include_str!("../viewer/vendor/babel.min.js")) }))
        .route("/tweaks-panel.jsx", get(|| async { jsx(include_str!("../viewer/tweaks-panel.jsx")) }))
        .route("/data.jsx",         get(|| async { jsx(include_str!("../viewer/data.jsx")) }))
        .route("/thumb.jsx",        get(|| async { jsx(include_str!("../viewer/thumb.jsx")) }))
        .route("/timeline.jsx",     get(|| async { jsx(include_str!("../viewer/timeline.jsx")) }))
        .route("/app.jsx",          get(|| async { jsx(include_str!("../viewer/app.jsx")) }))
        .nest_service("/blobs", ServeDir::new(root.join("blobs")))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(%addr, root = %root.display(), "sensorium-view listening");
    println!("open http://{}/", addr);
    axum::serve(listener, app).await?;
    Ok(())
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

async fn index() -> Html<&'static str> {
    Html(include_str!("../viewer/index.html"))
}

fn jsx(body: &'static str) -> ([(axum::http::header::HeaderName, &'static str); 1], &'static str) {
    ([(axum::http::header::CONTENT_TYPE, "application/javascript; charset=utf-8")], body)
}

fn js(body: &'static str) -> ([(axum::http::header::HeaderName, &'static str); 1], &'static str) {
    ([(axum::http::header::CONTENT_TYPE, "application/javascript; charset=utf-8")], body)
}

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<usize>,
}

#[derive(Serialize)]
struct EnvelopeSummary {
    event_id: String,
    occurred_at: String,
    source: String,
    kind: String,
    host: String,
    session_id: String,
    payload: serde_json::Value,
    blobs: Vec<BlobSummary>,
}

#[derive(Serialize)]
struct BlobSummary {
    path: String,
    sha256: String,
    mime: String,
    size: u64,
}

async fn list_envelopes(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ListQuery>,
) -> Result<Json<Vec<EnvelopeSummary>>, (StatusCode, String)> {
    let dir = state.root.join("envelopes");
    let mut entries = fs::read_dir(&dir).await.map_err(server_err)?;
    let mut items: Vec<EnvelopeSummary> = Vec::new();
    while let Some(ent) = entries.next_entry().await.map_err(server_err)? {
        let name = ent.file_name();
        let name = name.to_string_lossy();
        if !name.ends_with(".json") {
            continue;
        }
        let bytes = match fs::read(ent.path()).await {
            Ok(b) => b,
            Err(e) => {
                warn!(error = %e, path = %ent.path().display(), "skip unreadable envelope");
                continue;
            }
        };
        let env: Envelope = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => {
                warn!(error = %e, path = %ent.path().display(), "skip malformed envelope");
                continue;
            }
        };
        items.push(summarize(env));
    }
    items.sort_by(|a, b| b.occurred_at.cmp(&a.occurred_at));
    if let Some(lim) = q.limit {
        items.truncate(lim);
    }
    Ok(Json(items))
}

fn summarize(e: Envelope) -> EnvelopeSummary {
    let blobs = e
        .blob_refs
        .iter()
        .map(|b| BlobSummary {
            // URL paths are always forward-slash; envelope JSON on Windows
            // may have stored a backslash-separated path.
            path: b.path.to_string_lossy().replace('\\', "/"),
            sha256: hex::encode(b.sha256),
            mime: b.mime.clone(),
            size: b.size,
        })
        .collect();
    EnvelopeSummary {
        event_id: e.event_id.to_string(),
        occurred_at: e.occurred_at.to_rfc3339(),
        source: e.source,
        kind: e.kind,
        host: e.host,
        session_id: e.session_id,
        payload: e.payload,
        blobs,
    }
}

fn server_err<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

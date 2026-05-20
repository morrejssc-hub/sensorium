//! Embedded HTTP viewer for an fs-sink directory.
//!
//! Builds an axum router that serves the SPA, a JSON envelope listing, and
//! the underlying blob files. Used by both the standalone `sensorium-view`
//! binary and the Tauri desktop shell.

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
use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::net::TcpListener;
use tower_http::services::ServeDir;
use tracing::warn;

use crate::core::envelope::Envelope;

#[derive(Clone)]
struct AppState {
    root: PathBuf,
}

pub fn router(root: PathBuf) -> Router {
    let state = Arc::new(AppState { root: root.clone() });
    Router::new()
        .route("/", get(index))
        .route("/api/envelopes", get(list_envelopes))
        .route("/vendor/react.development.js",     get(|| async { js(include_str!("vendor/react.development.js")) }))
        .route("/vendor/react-dom.development.js", get(|| async { js(include_str!("vendor/react-dom.development.js")) }))
        .route("/vendor/babel.min.js",             get(|| async { js(include_str!("vendor/babel.min.js")) }))
        .route("/tweaks-panel.jsx", get(|| async { jsx(include_str!("tweaks-panel.jsx")) }))
        .route("/data.jsx",         get(|| async { jsx(include_str!("data.jsx")) }))
        .route("/thumb.jsx",        get(|| async { jsx(include_str!("thumb.jsx")) }))
        .route("/timeline.jsx",     get(|| async { jsx(include_str!("timeline.jsx")) }))
        .route("/app.jsx",          get(|| async { jsx(include_str!("app.jsx")) }))
        .nest_service("/blobs", ServeDir::new(root.join("blobs")))
        .with_state(state)
}

/// Bind to `addr` (use port 0 for ephemeral) and return the listener so the
/// caller can read the actual bound address before spawning `serve`.
pub async fn bind(root: &PathBuf, addr: SocketAddr) -> Result<TcpListener> {
    fs::metadata(root)
        .await
        .with_context(|| format!("fs-sink root not found: {}", root.display()))?;
    let listener = TcpListener::bind(addr).await?;
    Ok(listener)
}

pub async fn serve(listener: TcpListener, root: PathBuf) -> Result<()> {
    let app = router(root);
    axum::serve(listener, app).await?;
    Ok(())
}

async fn index() -> Html<&'static str> {
    Html(include_str!("index.html"))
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

//! Embedded HTTP viewer for an fs-sink directory.
//!
//! Builds an axum router that serves the SPA, raw envelope JSON, the
//! `process` segment / report API, and the underlying blob files. Used by
//! both the standalone `sensorium-view` binary and the Tauri desktop shell.
//!
//! Single writer: `sensoriumd` (or the dev binary, or the Tauri shell) owns
//! the `process.sqlite` connection; viewers / CLIs all go through this HTTP
//! surface for writes so we never end up with concurrent writers.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{Path as AxPath, Query, State},
    http::StatusCode,
    response::Html,
    routing::{get, post},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::net::TcpListener;
use tower_http::services::ServeDir;
use uuid::Uuid;

use crate::Spool;
use crate::core::envelope::Envelope;
use crate::core::fs_reader::FsReader;
use crate::process::{
    Edit, ReportRow, RulesV1, SegmentFilter, SegmentRow, Segmenter, Store, apply_edit,
};

#[derive(Clone)]
struct AppState {
    root: PathBuf,
    store: Store,
    /// Idle gap used when the viewer kicks off a segmenter rerun. Mirrors
    /// `ProcessConfig::idle_gap_ms` — kept on the state so callers don't
    /// need to re-load config on every `/api/segments/run`.
    idle_gap_ms: u64,
    /// Optional spool + afk hard-cut threshold; when present, the segmenter
    /// will splice in synthetic `meta.afk.*` envelopes. `None` means the
    /// viewer was launched without a config (legacy `sensorium-view <root>`
    /// invocation) and there is no spool to read afk intervals from.
    afk: Option<(Spool, u64)>,
}

pub fn router(
    root: PathBuf,
    store: Store,
    idle_gap_ms: u64,
    afk: Option<(Spool, u64)>,
) -> Router {
    let state = Arc::new(AppState {
        root: root.clone(),
        store,
        idle_gap_ms,
        afk,
    });
    Router::new()
        .route("/", get(index))
        // raw capture surface
        .route("/api/envelopes", get(list_envelopes))
        // segments
        .route("/api/segments", get(list_segments))
        .route("/api/segments/run", post(run_segmenter))
        .route("/api/segments/merge", post(merge_segments))
        .route("/api/segments/move-boundary", post(move_boundary))
        .route("/api/segments/:id", get(get_segment))
        .route("/api/segments/:id/split", post(split_segment))
        .route("/api/segments/:id/relabel", post(relabel_segment))
        .route("/api/segments/:id/suspend", post(suspend_segment))
        // reports
        .route("/api/reports", get(list_reports).post(create_report))
        .route("/api/reports/:id", get(get_report))
        // static SPA assets
        .route("/vendor/react.development.js",     get(|| async { js(include_str!("vendor/react.development.js")) }))
        .route("/vendor/react-dom.development.js", get(|| async { js(include_str!("vendor/react-dom.development.js")) }))
        .route("/vendor/babel.min.js",             get(|| async { js(include_str!("vendor/babel.min.js")) }))
        .route("/tweaks-panel.jsx", get(|| async { jsx(include_str!("tweaks-panel.jsx")) }))
        .route("/data.jsx",         get(|| async { jsx(include_str!("data.jsx")) }))
        .route("/thumb.jsx",        get(|| async { jsx(include_str!("thumb.jsx")) }))
        .route("/timeline.jsx",     get(|| async { jsx(include_str!("timeline.jsx")) }))
        .route("/segments.jsx",     get(|| async { jsx(include_str!("segments.jsx")) }))
        .route("/reports.jsx",      get(|| async { jsx(include_str!("reports.jsx")) }))
        .route("/builder.jsx",      get(|| async { jsx(include_str!("builder.jsx")) }))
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

pub async fn serve(
    listener: TcpListener,
    root: PathBuf,
    store: Store,
    idle_gap_ms: u64,
    afk: Option<(Spool, u64)>,
) -> Result<()> {
    let app = router(root, store, idle_gap_ms, afk);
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

// ── envelopes ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ListEnvQuery {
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
    Query(q): Query<ListEnvQuery>,
) -> Result<Json<Vec<EnvelopeSummary>>, (StatusCode, String)> {
    let reader = FsReader::new(state.root.clone());
    let envs = reader.read_since(None).await.map_err(server_err)?;
    let mut items: Vec<EnvelopeSummary> = envs.into_iter().rev().map(summarize).collect();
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

// ── segments ──────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ListSegQuery {
    /// Unix millis lower bound (inclusive against end_ts).
    from: Option<i64>,
    /// Unix millis upper bound (inclusive against start_ts).
    to: Option<i64>,
    #[serde(default)]
    include_suspended: bool,
}

async fn list_segments(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ListSegQuery>,
) -> Result<Json<Vec<SegmentRow>>, (StatusCode, String)> {
    let segs = state
        .store
        .list_segments(SegmentFilter {
            from_ts: q.from,
            to_ts: q.to,
            include_suspended: q.include_suspended,
        })
        .await
        .map_err(server_err)?;
    Ok(Json(segs))
}

async fn get_segment(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<SegmentRow>, (StatusCode, String)> {
    match state.store.get_segment(&id).await.map_err(server_err)? {
        Some(s) => Ok(Json(s)),
        None => Err((StatusCode::NOT_FOUND, format!("segment {id} not found"))),
    }
}

#[derive(Serialize)]
struct EditResponse {
    suspended: Vec<String>,
    inserted: Vec<String>,
}

#[derive(Deserialize)]
struct SplitBody {
    at_ts: i64,
}

async fn split_segment(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<SplitBody>,
) -> Result<Json<EditResponse>, (StatusCode, String)> {
    let r = apply_edit(
        &state.store,
        Edit::Split {
            id,
            at_ts: body.at_ts,
        },
    )
    .await
    .map_err(bad_req)?;
    Ok(Json(EditResponse {
        suspended: r.suspended,
        inserted: r.inserted,
    }))
}

#[derive(Deserialize)]
struct MergeBody {
    ids: Vec<String>,
}

async fn merge_segments(
    State(state): State<Arc<AppState>>,
    Json(body): Json<MergeBody>,
) -> Result<Json<EditResponse>, (StatusCode, String)> {
    let r = apply_edit(&state.store, Edit::Merge { ids: body.ids })
        .await
        .map_err(bad_req)?;
    Ok(Json(EditResponse {
        suspended: r.suspended,
        inserted: r.inserted,
    }))
}

#[derive(Deserialize)]
struct MoveBoundaryBody {
    left: String,
    right: String,
    new_boundary_ts: i64,
}

async fn move_boundary(
    State(state): State<Arc<AppState>>,
    Json(body): Json<MoveBoundaryBody>,
) -> Result<Json<EditResponse>, (StatusCode, String)> {
    let r = apply_edit(
        &state.store,
        Edit::MoveBoundary {
            left: body.left,
            right: body.right,
            new_boundary_ts: body.new_boundary_ts,
        },
    )
    .await
    .map_err(bad_req)?;
    Ok(Json(EditResponse {
        suspended: r.suspended,
        inserted: r.inserted,
    }))
}

#[derive(Deserialize)]
struct RelabelBody {
    hint: Option<String>,
}

async fn relabel_segment(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<RelabelBody>,
) -> Result<Json<EditResponse>, (StatusCode, String)> {
    let r = apply_edit(
        &state.store,
        Edit::Relabel {
            id,
            hint: body.hint.filter(|s| !s.is_empty()),
        },
    )
    .await
    .map_err(bad_req)?;
    Ok(Json(EditResponse {
        suspended: r.suspended,
        inserted: r.inserted,
    }))
}

async fn suspend_segment(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<EditResponse>, (StatusCode, String)> {
    let r = apply_edit(&state.store, Edit::Suspend { id })
        .await
        .map_err(bad_req)?;
    Ok(Json(EditResponse {
        suspended: r.suspended,
        inserted: r.inserted,
    }))
}

#[derive(Serialize)]
struct SegmenterRunReport {
    envelopes_read: usize,
    segments_emitted: usize,
}

async fn run_segmenter(
    State(state): State<Arc<AppState>>,
) -> Result<Json<SegmenterRunReport>, (StatusCode, String)> {
    let reader = FsReader::new(state.root.clone());
    let rules = RulesV1 {
        idle_gap_ms: state.idle_gap_ms,
    };
    let mut seg = Segmenter::new(state.store.clone(), reader, rules);
    if let Some((spool, hard_cut)) = state.afk.clone() {
        seg = seg.with_afk(spool, hard_cut);
    }
    let r = seg.run().await.map_err(server_err)?;
    Ok(Json(SegmenterRunReport {
        envelopes_read: r.envelopes_read,
        segments_emitted: r.segments_emitted,
    }))
}

// ── reports ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ListReportQuery {
    #[serde(default)]
    include_stale: bool,
}

async fn list_reports(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ListReportQuery>,
) -> Result<Json<Vec<ReportRow>>, (StatusCode, String)> {
    let rs = state
        .store
        .list_reports(q.include_stale)
        .await
        .map_err(server_err)?;
    Ok(Json(rs))
}

async fn get_report(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<ReportRow>, (StatusCode, String)> {
    match state.store.get_report(&id).await.map_err(server_err)? {
        Some(r) => Ok(Json(r)),
        None => Err((StatusCode::NOT_FOUND, format!("report {id} not found"))),
    }
}

#[derive(Deserialize)]
struct CreateReportBody {
    range_start: i64,
    range_end: i64,
    /// If omitted, the server picks every active segment whose start_ts
    /// falls inside the range. Useful so the SPA can just send the range
    /// and not maintain a parallel id list.
    segment_ids: Option<Vec<String>>,
    body_md: Option<String>,
}

async fn create_report(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateReportBody>,
) -> Result<Json<ReportRow>, (StatusCode, String)> {
    if body.range_end <= body.range_start {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "range_end {} must be > range_start {}",
                body.range_end, body.range_start
            ),
        ));
    }
    let segment_ids = match body.segment_ids {
        Some(ids) => ids,
        None => state
            .store
            .list_segments(SegmentFilter {
                from_ts: Some(body.range_start),
                to_ts: Some(body.range_end),
                include_suspended: false,
            })
            .await
            .map_err(server_err)?
            .into_iter()
            .map(|s| s.id)
            .collect(),
    };
    let report = ReportRow {
        id: Uuid::now_v7().to_string(),
        created_at: Utc::now().timestamp_millis(),
        range_start: body.range_start,
        range_end: body.range_end,
        segment_ids,
        body_md: body.body_md,
        stale: false,
    };
    state.store.save_report(&report).await.map_err(server_err)?;
    Ok(Json(report))
}

// ── helpers ───────────────────────────────────────────────────────────────

fn server_err<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn bad_req<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, e.to_string())
}

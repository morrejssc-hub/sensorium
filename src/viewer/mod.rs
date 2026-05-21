//! Embedded HTTP viewer for an fs-sink directory.
//!
//! Builds an axum router that serves the SPA, raw envelope JSON, the
//! `process` segment / report API, and the underlying blob files. Used by
//! both the standalone `sensorium-view` binary and the Tauri desktop shell.
//!
//! Single writer: `sensoriumd` (or the dev binary, or the Tauri shell) owns
//! the `process.sqlite` connection; viewers / CLIs all go through this HTTP
//! surface for writes so we never end up with concurrent writers.
//!
//! Every successful write also drops an audit envelope onto the spool with
//! `source = "user"` so the edit shows up in the fs-sink + every remote
//! sink. See [`UserAudit`].

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{Path as AxPath, Query, State},
    http::StatusCode,
    response::Html,
    routing::{get, patch, post},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::fs;
use tokio::net::TcpListener;
use tower_http::services::ServeDir;
use tracing::warn;
use uuid::Uuid;

use crate::Spool;
use crate::core::envelope::Envelope;
use crate::core::fs_reader::FsReader;
use crate::core::source::{SourceIdentity, SpoolWriter};
use crate::process::{
    Edit, ReportRow, RulesV1, SegmentFilter, SegmentRow, Segmenter, Store, apply_edit,
};

/// Synthetic source id for viewer-originated audit envelopes.
const USER_SOURCE: &str = "user";

/// Optional dispatcher hook the viewer calls when the user clicks
/// "re-describe with VLM". The orchestrator wires this up once the VLM
/// dispatcher chunk lands; until then it stays `None` and the endpoint
/// reports `vlm_disabled`.
///
/// The boxed future returns `Result<()>` so the dispatcher can signal a
/// soft failure (queue full, model offline) without us caring about its
/// internal types — we only log the error and still return `queued` since
/// the audit envelope is what matters for replay.
pub type RedescribeHandle = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send + Sync,
>;

/// Audit handle the viewer uses to fan out every successful write as an
/// envelope. Carries the same fan-out sink list sensoriumd uses for its
/// own meta writes — keeps the "all envelopes go everywhere" invariant.
#[derive(Clone)]
struct UserAudit {
    writer: SpoolWriter,
}

impl UserAudit {
    async fn emit(&self, kind: &str, payload: Value) {
        let b = Envelope::builder(USER_SOURCE, kind)
            .occurred_at(Utc::now())
            .payload_value(payload);
        if let Err(e) = self.writer.write(b).await {
            // Audit envelopes are best-effort; the DB write that triggered
            // this has already succeeded, and a failed emit just means the
            // edit won't show up in the off-machine audit trail until the
            // next sensoriumd start (which doesn't backfill it). Log and
            // move on rather than rolling back a user-visible operation.
            warn!(error = %e, kind, "viewer: failed to emit user audit envelope");
        }
    }
}

/// Knobs the viewer needs at startup. Bundled into a struct so adding the
/// next optional handle (VLM dispatcher, future user-priority producer)
/// doesn't snowball into 8-arg `fn router(...)` calls.
pub struct ViewerConfig {
    pub root: PathBuf,
    pub store: Store,
    pub idle_gap_ms: u64,
    /// Spool + afk hard-cut threshold; when `None`, the segmenter and
    /// `/api/afk` endpoint both degrade silently.
    pub afk: Option<(Spool, u64)>,
    /// Identity stamped onto every viewer-originated audit envelope, and
    /// the fan-out sink list those envelopes are queued for. `None`
    /// disables audit emission entirely (legacy `sensorium-view <root>`).
    pub user_audit: Option<UserAuditConfig>,
    /// Optional VLM re-describe dispatcher hook.
    pub redescribe: Option<RedescribeHandle>,
}

/// What the viewer needs to construct a `SpoolWriter` with `source="user"`.
pub struct UserAuditConfig {
    pub spool: Spool,
    pub host: String,
    pub session_id: String,
    pub sink_ids: Arc<Vec<String>>,
}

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
    /// Audit envelope emitter; `None` matches the legacy CLI invocation
    /// where there's no spool wiring (the writes still land in the
    /// process db, they just aren't replicated as envelopes).
    audit: Option<UserAudit>,
    /// VLM re-describe dispatcher; `None` → endpoint returns `vlm_disabled`.
    redescribe: Option<RedescribeHandle>,
}

pub fn router(cfg: ViewerConfig) -> Router {
    let ViewerConfig {
        root,
        store,
        idle_gap_ms,
        afk,
        user_audit,
        redescribe,
    } = cfg;
    let audit = user_audit.map(|c| {
        let identity = SourceIdentity {
            source: USER_SOURCE.to_string(),
            host: c.host,
            session_id: c.session_id,
        };
        // We don't try to recover the `seq` counter from the spool — the
        // viewer is the sole writer for `source="user"` envelopes and
        // typically lives for the duration of a single sensoriumd, so
        // restarting from 0 is fine for this audit-trail use case
        // (consumers index on event_id, not seq).
        let writer = SpoolWriter::new(c.spool, identity, 0, c.sink_ids);
        UserAudit { writer }
    });
    let state = Arc::new(AppState {
        root: root.clone(),
        store,
        idle_gap_ms,
        afk,
        audit,
        redescribe,
    });
    Router::new()
        .route("/", get(index))
        // raw capture surface
        .route("/api/envelopes", get(list_envelopes))
        // afk intervals — driven from the spool by the afk monitor; the SPA
        // timeline uses these to draw the "user was away" band.
        .route("/api/afk", get(list_afk))
        // segments
        .route("/api/segments", get(list_segments))
        .route("/api/segments/run", post(run_segmenter))
        .route("/api/segments/merge", post(merge_segments))
        .route("/api/segments/move-boundary", post(move_boundary))
        .route(
            "/api/segments/:id",
            get(get_segment).patch(patch_segment),
        )
        .route("/api/segments/:id/envelopes", get(get_segment_envelopes))
        .route("/api/segments/:id/split", post(split_segment))
        .route("/api/segments/:id/relabel", post(relabel_segment))
        .route("/api/segments/:id/suspend", post(suspend_segment))
        .route("/api/segments/:id/redescribe", post(redescribe_segment))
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
        .route("/timeline-view.jsx",get(|| async { jsx(include_str!("timeline-view.jsx")) }))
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

pub async fn serve(listener: TcpListener, cfg: ViewerConfig) -> Result<()> {
    let app = router(cfg);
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

#[derive(Serialize, Clone)]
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

// ── afk ───────────────────────────────────────────────────────────────────

/// Inclusive-millis window query. Both bounds optional so the SPA can ask
/// for "everything", though in practice the timeline always supplies them.
#[derive(Deserialize)]
struct ListAfkQuery {
    from: Option<i64>,
    to: Option<i64>,
}

/// JSON-friendly mirror of [`crate::core::spool::AfkIntervalRow`].
///
/// `AfkIntervalRow` does not derive `Serialize` (it's an internal spool
/// type), so we project into this lean shape at the HTTP boundary. The
/// fields stay in millis to match the rest of the segment API.
#[derive(Serialize)]
struct AfkIntervalDto {
    host: String,
    session_id: String,
    state: String,
    start_ms: i64,
    end_ms: i64,
}

async fn list_afk(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ListAfkQuery>,
) -> Result<Json<Vec<AfkIntervalDto>>, (StatusCode, String)> {
    // No spool means the viewer was started from a legacy
    // `sensorium-view <root>` invocation without a config — there is no
    // afk_interval table to query. Return an empty list rather than 500.
    let Some((spool, _)) = &state.afk else {
        return Ok(Json(Vec::new()));
    };
    let from = q.from.unwrap_or(i64::MIN);
    let to = q.to.unwrap_or(i64::MAX);
    let rows = spool
        .afk_intervals_in_range(from, to)
        .await
        .map_err(server_err)?;
    Ok(Json(
        rows.into_iter()
            .map(|r| AfkIntervalDto {
                host: r.host,
                session_id: r.session_id,
                state: r.state,
                start_ms: r.start_ms,
                end_ms: r.end_ms,
            })
            .collect(),
    ))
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

/// Enriched per-segment view: the row itself plus everything the side
/// panel wants in one round-trip. Builds the envelope list, picks a
/// representative blob, and aggregates intersecting VLM descriptions —
/// pull-based so the SPA stays a thin client.
#[derive(Serialize)]
struct SegmentDetail {
    segment: SegmentRow,
    /// Every envelope whose `occurred_at` falls inside `[start_ts, end_ts)`.
    /// Open-ended segments (`end_ts is None`) include everything from
    /// `start_ts` onwards.
    envelopes: Vec<EnvelopeSummary>,
    /// First envelope inside the window that carries a blob, used as the
    /// segment's thumbnail.
    representative_blob: Option<BlobSummary>,
    /// Concatenation (separated by blank lines) of every intersecting
    /// `vlm.window.described` envelope's `payload.description`. `None`
    /// when no VLM envelope intersects the segment.
    ai_description: Option<String>,
}

async fn get_segment(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<SegmentDetail>, (StatusCode, String)> {
    let segment = match state.store.get_segment(&id).await.map_err(server_err)? {
        Some(s) => s,
        None => return Err((StatusCode::NOT_FOUND, format!("segment {id} not found"))),
    };

    // Pull every envelope once and filter in memory. This mirrors the
    // existing `list_envelopes` pattern — fine for v1; if it gets slow we
    // can index by occurred_at later.
    let reader = FsReader::new(state.root.clone());
    let all = reader.read_since(None).await.map_err(server_err)?;

    let start_ms = segment.start_ts;
    let end_ms = segment.end_ts; // None ⇒ open-ended

    let mut envelopes: Vec<EnvelopeSummary> = Vec::new();
    let mut representative_blob: Option<BlobSummary> = None;
    let mut vlm_descriptions: Vec<String> = Vec::new();
    for env in all {
        // VLM described envelopes carry their own window range in payload;
        // they may not occur inside the segment, so check those first.
        if env.source == "vlm" && env.kind == "window.described" {
            let win_start = env
                .payload
                .get("window_start_ms")
                .and_then(Value::as_i64);
            let win_end = env.payload.get("window_end_ms").and_then(Value::as_i64);
            if let (Some(ws), Some(we)) = (win_start, win_end) {
                let intersects = match end_ms {
                    Some(e) => ws < e && we > start_ms,
                    None => we > start_ms,
                };
                if intersects {
                    if let Some(desc) =
                        env.payload.get("description").and_then(Value::as_str)
                    {
                        vlm_descriptions.push(desc.to_string());
                    }
                }
            }
        }

        let ts = env.occurred_at.timestamp_millis();
        // Half-open: [start_ts, end_ts). The event whose ts == end_ts is the
        // boundary that opened the next segment, so it belongs there — not
        // here. Otherwise every boundary `active_window.changed` would show
        // up in both segments and dupe the representative blob.
        let inside = ts >= start_ms && end_ms.map(|e| ts < e).unwrap_or(true);
        if !inside {
            continue;
        }
        let summary = summarize(env);
        if representative_blob.is_none()
            && let Some(b) = summary.blobs.first()
        {
            representative_blob = Some(b.clone());
        }
        envelopes.push(summary);
    }

    let ai_description = if vlm_descriptions.is_empty() {
        None
    } else {
        Some(vlm_descriptions.join("\n\n"))
    };

    Ok(Json(SegmentDetail {
        segment,
        envelopes,
        representative_blob,
        ai_description,
    }))
}

#[derive(Deserialize)]
struct PatchSegmentBody {
    /// Tri-state semantic, distinguishing "field absent" from "field = null":
    ///   * field absent       → no change (handled by serde default)
    ///   * field = `null`     → clear (`None`)
    ///   * field = `""`       → clear (`None`)  ← UX: empty textarea
    ///   * field = "anything" → set (`Some(..)`)
    ///
    /// The plain `Option<Option<String>>` shape doesn't survive serde
    /// round-tripping because `null` is consumed by the outer Option; we
    /// use the "deserialize_with = deserialize_some" trick from the serde
    /// docs to keep the two cases distinct.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    user_description: Option<Option<String>>,
}

/// Differentiate "field missing" from "field is null". With plain
/// `Option<Option<T>>`, serde collapses `null` into the outer `None`,
/// which means PATCH can't ask "clear this field" without ambiguity.
/// See https://github.com/serde-rs/serde/issues/984 for background.
fn deserialize_optional_field<'de, T, D>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<T>::deserialize(d)?))
}

async fn patch_segment(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<PatchSegmentBody>,
) -> Result<Json<SegmentRow>, (StatusCode, String)> {
    // Existence check first so the 404 is consistent with GET.
    if state
        .store
        .get_segment(&id)
        .await
        .map_err(server_err)?
        .is_none()
    {
        return Err((StatusCode::NOT_FOUND, format!("segment {id} not found")));
    }
    if let Some(desc) = body.user_description {
        // Inner Option: Some(s) ⇒ write s (treating empty as clear),
        // None ⇒ explicit `null`, also clears.
        let normalized: Option<String> = desc.and_then(|s| {
            if s.is_empty() { None } else { Some(s) }
        });
        state
            .store
            .update_segment_user_description(&id, normalized.as_deref())
            .await
            .map_err(server_err)?;
        if let Some(audit) = state.audit.clone() {
            audit
                .emit(
                    "segment.user_described",
                    json!({
                        "id": id.clone(),
                        "user_description": normalized.clone(),
                    }),
                )
                .await;
        }
    }
    let row = state
        .store
        .get_segment(&id)
        .await
        .map_err(server_err)?
        .ok_or((StatusCode::NOT_FOUND, format!("segment {id} not found")))?;
    Ok(Json(row))
}

/// Return every envelope whose `occurred_at` falls inside the segment's
/// `[start_ts, end_ts]` window, as `EnvelopeSummary`s (same shape the SPA
/// already consumes from `/api/envelopes`). An open-ended segment
/// (`end_ts = None`) is treated as "right edge = now".
///
/// The endpoint exists so the timeline side panel can list a segment's
/// envelopes without re-walking the entire fs-sink in the browser. It's a
/// read-only convenience over [`FsReader::read_since`].
async fn get_segment_envelopes(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<Vec<EnvelopeSummary>>, (StatusCode, String)> {
    let seg = match state.store.get_segment(&id).await.map_err(server_err)? {
        Some(s) => s,
        None => return Err((StatusCode::NOT_FOUND, format!("segment {id} not found"))),
    };
    let reader = FsReader::new(state.root.clone());
    let envs = reader.read_since(None).await.map_err(server_err)?;
    let start = seg.start_ts;
    let end = seg.end_ts.unwrap_or(i64::MAX);
    let items: Vec<EnvelopeSummary> = envs
        .into_iter()
        .filter(|e| {
            let ms = e.occurred_at.timestamp_millis();
            ms >= start && ms <= end
        })
        .map(summarize)
        .collect();
    Ok(Json(items))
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
            id: id.clone(),
            at_ts: body.at_ts,
        },
    )
    .await
    .map_err(bad_req)?;
    if let Some(audit) = state.audit.clone() {
        audit
            .emit(
                "segment.split",
                json!({
                    "id": id,
                    "at_ts": body.at_ts,
                    "new_ids": r.inserted.clone(),
                }),
            )
            .await;
    }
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
    let ids = body.ids.clone();
    let r = apply_edit(&state.store, Edit::Merge { ids: body.ids })
        .await
        .map_err(bad_req)?;
    if let Some(audit) = state.audit.clone() {
        // merge always produces exactly one new id; surface it directly
        // rather than the full vec so consumers don't have to unwrap.
        let new_id = r.inserted.first().cloned();
        audit
            .emit(
                "segment.merge",
                json!({
                    "ids": ids,
                    "new_id": new_id,
                }),
            )
            .await;
    }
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
    let left_id = body.left.clone();
    let right_id = body.right.clone();
    let new_boundary_ts = body.new_boundary_ts;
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
    if let Some(audit) = state.audit.clone() {
        // The edit always inserts exactly two new segments, left then right
        // (see `process::edit::move_boundary`). Pull them out by index so
        // downstream consumers don't have to reorder.
        let new_left = r.inserted.first().cloned();
        let new_right = r.inserted.get(1).cloned();
        audit
            .emit(
                "segment.move_boundary",
                json!({
                    "left": left_id,
                    "right": right_id,
                    "new_boundary_ts": new_boundary_ts,
                    "new_left_id": new_left,
                    "new_right_id": new_right,
                }),
            )
            .await;
    }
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
    let hint = body.hint.filter(|s| !s.is_empty());
    let r = apply_edit(
        &state.store,
        Edit::Relabel {
            id: id.clone(),
            hint: hint.clone(),
        },
    )
    .await
    .map_err(bad_req)?;
    if let Some(audit) = state.audit.clone() {
        let new_id = r.inserted.first().cloned();
        audit
            .emit(
                "segment.relabeled",
                json!({
                    "id": id,
                    "new_id": new_id,
                    "hint": hint,
                }),
            )
            .await;
    }
    Ok(Json(EditResponse {
        suspended: r.suspended,
        inserted: r.inserted,
    }))
}

async fn suspend_segment(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<EditResponse>, (StatusCode, String)> {
    let r = apply_edit(
        &state.store,
        Edit::Suspend { id: id.clone() },
    )
    .await
    .map_err(bad_req)?;
    if let Some(audit) = state.audit.clone() {
        audit
            .emit("segment.suspended", json!({ "id": id }))
            .await;
    }
    Ok(Json(EditResponse {
        suspended: r.suspended,
        inserted: r.inserted,
    }))
}

// ── redescribe ─────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct RedescribeResponse {
    status: &'static str,
}

/// Queue a re-describe for `:id` against the VLM dispatcher. When the
/// dispatcher isn't wired up yet (this chunk lands before the dispatcher
/// itself does), report `vlm_disabled` rather than 404 — the route is
/// available; the backend just isn't.
async fn redescribe_segment(
    State(state): State<Arc<AppState>>,
    AxPath(id): AxPath<String>,
) -> Result<(StatusCode, Json<RedescribeResponse>), (StatusCode, String)> {
    if state
        .store
        .get_segment(&id)
        .await
        .map_err(server_err)?
        .is_none()
    {
        return Err((StatusCode::NOT_FOUND, format!("segment {id} not found")));
    }
    match state.redescribe.clone() {
        Some(handle) => {
            if let Err(e) = handle(id.clone()).await {
                // Caller succeeded in queuing-or-something but the dispatcher
                // surfaced a soft error. Log and still report `queued` — the
                // audit envelope is what the consumer cares about.
                warn!(error = %e, segment = %id, "redescribe dispatch error");
            }
            Ok((
                StatusCode::ACCEPTED,
                Json(RedescribeResponse { status: "queued" }),
            ))
        }
        None => Ok((
            StatusCode::ACCEPTED,
            Json(RedescribeResponse {
                status: "vlm_disabled",
            }),
        )),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt; // `oneshot`

    use crate::process::store::{SegmentOrigin, SegmentRow, SegmentStatus};

    /// Build a minimal `ViewerConfig` against a fresh tempdir-backed Store.
    /// `audit` and `redescribe` left None so we exercise the legacy-CLI
    /// shape; audit/spool plumbing is tested separately if/when needed.
    async fn fresh_router() -> (Router, Store, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        // The router needs an "envelopes" dir to exist under root so the
        // FsReader-based handlers don't 500 — handler tests below hit
        // `/api/segments/:id` which does read envelopes.
        tokio::fs::create_dir_all(dir.path().join("envelopes"))
            .await
            .unwrap();
        let store = Store::open(dir.path().join("p.sqlite")).await.unwrap();
        let cfg = ViewerConfig {
            root: dir.path().to_path_buf(),
            store: store.clone(),
            idle_gap_ms: 60_000,
            afk: None,
            user_audit: None,
            redescribe: None,
        };
        (router(cfg), store, dir)
    }

    fn seg(id: &str, start: i64, end: Option<i64>) -> SegmentRow {
        SegmentRow {
            id: id.into(),
            start_ts: start,
            end_ts: end,
            origin: SegmentOrigin::Auto,
            replaces: vec![],
            hint: Some("orig".into()),
            status: SegmentStatus::Active,
            created_at: 0,
            user_description: None,
        }
    }

    #[tokio::test]
    async fn patch_user_description_sets_and_clears() {
        let (router, store, _dir) = fresh_router().await;
        store
            .insert_segment(&seg("a", 100, Some(200)))
            .await
            .unwrap();

        // Set.
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/segments/a")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"user_description":"timeline mvp"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["user_description"], "timeline mvp");

        // Empty string → cleared.
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/segments/a")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"user_description":""}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(v["user_description"].is_null());

        // Explicit null → cleared (idempotent).
        store
            .update_segment_user_description("a", Some("foo"))
            .await
            .unwrap();
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/segments/a")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"user_description":null}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let after = store.get_segment("a").await.unwrap().unwrap();
        assert_eq!(after.user_description, None);
    }

    #[tokio::test]
    async fn patch_missing_segment_404() {
        let (router, _store, _dir) = fresh_router().await;
        let resp = router
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/segments/zzz")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"user_description":"x"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn get_segment_returns_detail_shape() {
        let (router, store, _dir) = fresh_router().await;
        store
            .insert_segment(&seg("a", 100, Some(200)))
            .await
            .unwrap();
        let resp = router
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/segments/a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        // Shape: { segment: SegmentRow, envelopes: [], representative_blob: null, ai_description: null }
        assert_eq!(v["segment"]["id"], "a");
        assert!(v["envelopes"].is_array());
        assert_eq!(v["envelopes"].as_array().unwrap().len(), 0);
        assert!(v["representative_blob"].is_null());
        assert!(v["ai_description"].is_null());
    }

    #[tokio::test]
    async fn redescribe_vlm_disabled_when_no_handle() {
        let (router, store, _dir) = fresh_router().await;
        store
            .insert_segment(&seg("a", 100, Some(200)))
            .await
            .unwrap();
        let resp = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/segments/a/redescribe")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["status"], "vlm_disabled");
    }

    #[tokio::test]
    async fn afk_endpoint_empty_without_spool() {
        let (router, _store, _dir) = fresh_router().await;
        let resp = router
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/afk")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(v.is_array());
        assert_eq!(v.as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn list_afk_with_spool_filters_by_range() {
        // Bring up the router with a real spool so /api/afk has rows to return.
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::create_dir_all(dir.path().join("envelopes")).await.unwrap();
        let store = Store::open(dir.path().join("p.sqlite")).await.unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();
        // Seed two intervals: one [200,300] overlapping [100,500], plus
        // [1000,1500] which sits entirely after the queried range.
        spool.afk_open_interval("host", "sess", "afk", 200).await.unwrap();
        spool.afk_heartbeat("host", "sess", 200, 300).await.unwrap();
        spool.afk_open_interval("host", "sess", "active", 1000).await.unwrap();
        spool.afk_heartbeat("host", "sess", 1000, 1500).await.unwrap();

        let cfg = ViewerConfig {
            root: dir.path().to_path_buf(),
            store,
            idle_gap_ms: 60_000,
            afk: Some((spool, 60_000)),
            user_audit: None,
            redescribe: None,
        };
        let app = router(cfg);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/afk?from=100&to=500")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 1, "only the [200,300] interval falls in [100,500]");
        assert_eq!(arr[0]["state"], "afk");
        assert_eq!(arr[0]["start_ms"], 200);
        assert_eq!(arr[0]["end_ms"], 300);
    }

    #[tokio::test]
    async fn segment_envelopes_filters_to_window() {
        let (router, store, dir) = fresh_router().await;

        // Write three envelopes in the fs-sink layout (one JSON file per
        // envelope under `<root>/envelopes/<id>.json`). Only ts=250 falls
        // inside the segment window [200, 500).
        let env_dir = dir.path().join("envelopes");
        let mk = |id: &str, ts_ms: i64| Envelope {
            event_id: uuid::Uuid::parse_str(id).unwrap(),
            occurred_at: chrono::TimeZone::timestamp_millis_opt(&Utc, ts_ms).single().unwrap(),
            source: "screenshot".into(),
            kind: "screenshot.captured".into(),
            schema_version: 1,
            seq: ts_ms as u64,
            host: "h".into(),
            session_id: "s".into(),
            payload: serde_json::json!({}),
            blob_refs: vec![],
        };
        for (id, ts) in [
            ("00000000-0000-0000-0000-000000000001", 100i64),
            ("00000000-0000-0000-0000-000000000002", 250i64),
            ("00000000-0000-0000-0000-000000000003", 900i64),
        ] {
            let env = mk(id, ts);
            tokio::fs::write(env_dir.join(format!("{id}.json")), serde_json::to_string(&env).unwrap())
                .await
                .unwrap();
        }
        store
            .insert_segment(&SegmentRow {
                id: "seg-abc".into(),
                start_ts: 200,
                end_ts: Some(500),
                origin: SegmentOrigin::Auto,
                replaces: vec![],
                hint: None,
                status: SegmentStatus::Active,
                created_at: 0,
                user_description: None,
            })
            .await
            .unwrap();

        let resp = router
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/segments/seg-abc/envelopes")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 1, "only ts=250 lies inside [200,500)");
        assert_eq!(arr[0]["event_id"], "00000000-0000-0000-0000-000000000002");
    }
}

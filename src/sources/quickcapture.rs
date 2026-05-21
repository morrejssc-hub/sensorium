//! GUI-triggered quick-capture source.
//!
//! Listens on a local mpsc channel for `Trigger`s and writes envelopes:
//!   - `quickcapture.shot` — one envelope per monitor, with a WebP blob
//!   - `quickcapture.note` — text-only envelope
//!
//! The control endpoint (a small HTTP server bound to `127.0.0.1`) is spawned
//! by the source itself. Hotkey ownership lives in the GUI process; this
//! daemon just receives `POST /capture` with a JSON body of the form
//! `{"shot": bool?, "note": string?, "image": {"data": "<base64>", "mime":
//! "image/png|webp|..."}?}`.
//!
//! Validation: at least one of `shot=true`, non-empty `note`, or `image` must
//! be present. `shot` and `image` are mutually exclusive (both = the GUI is
//! confused — return 400). If `image` is supplied the daemon writes those
//! bytes verbatim into the blob store and emits a single `quickcapture.shot`
//! envelope tagged `source_hint = "clipboard"`; no per-monitor capture is
//! taken. If `shot=true` the daemon captures each monitor itself, same as
//! before. `note` (when present) is attached to whichever shot envelopes are
//! emitted, or emitted alone as `quickcapture.note`.

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    routing::post,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::core::blob::BlobStore;
use crate::core::envelope::Envelope;
use crate::core::source::{Source, SpoolWriter};
use crate::core::vlm::VlmRender;
use crate::sources::screenshot::capture::{self, CapturedFrame, FramePayload};

#[derive(Debug, Clone, Deserialize)]
pub struct QuickCaptureConfig {
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default = "default_webp_quality")]
    pub webp_quality: f32,
    #[serde(default = "default_channel_capacity")]
    pub channel_capacity: usize,
}

fn default_bind() -> String {
    "127.0.0.1:7733".into()
}
fn default_webp_quality() -> f32 {
    90.0
}
fn default_channel_capacity() -> usize {
    32
}

impl Default for QuickCaptureConfig {
    fn default() -> Self {
        Self {
            bind: default_bind(),
            webp_quality: default_webp_quality(),
            channel_capacity: default_channel_capacity(),
        }
    }
}

#[derive(Debug, Clone)]
enum Trigger {
    Shot {
        note: Option<String>,
    },
    Note {
        text: String,
    },
    /// Pre-captured image bytes (e.g. the user's clipboard). The daemon
    /// stores them as-is — no transcoding — and emits a single shot envelope.
    ClipboardShot {
        bytes: Vec<u8>,
        mime: String,
        note: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize)]
struct ShotPayload {
    #[serde(flatten)]
    frame: FramePayload,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

/// Payload for shots that came from the GUI's clipboard rather than a
/// daemon-side monitor capture. No `monitor` field — we don't know which
/// display the user grabbed from.
#[derive(Debug, Clone, Serialize)]
struct ClipboardShotPayload {
    /// Always `"clipboard"` for now; future origins (file drop, paste from
    /// another app's API) would set a different hint.
    source_hint: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct NotePayload {
    text: String,
}

pub struct QuickCaptureSource {
    cfg: QuickCaptureConfig,
    blobs: BlobStore,
    tx: mpsc::Sender<Trigger>,
    rx: mpsc::Receiver<Trigger>,
    listener: tokio::net::TcpListener,
}

impl QuickCaptureSource {
    /// Bind the control endpoint eagerly so configuration errors (invalid
    /// address, port already in use) surface at daemon startup instead of
    /// being swallowed inside the source's spawned task.
    pub async fn new(cfg: QuickCaptureConfig, blobs: BlobStore) -> Result<Self> {
        let addr: std::net::SocketAddr = cfg
            .bind
            .parse()
            .with_context(|| format!("parse quickcapture bind {}", cfg.bind))?;
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("bind quickcapture endpoint {addr}"))?;
        info!(%addr, "quickcapture: control endpoint bound");
        let (tx, rx) = mpsc::channel(cfg.channel_capacity.max(1));
        Ok(Self { cfg, blobs, tx, rx, listener })
    }
}

#[async_trait]
impl Source for QuickCaptureSource {
    fn id(&self) -> &str {
        "quickcapture"
    }

    fn run(self: Box<Self>, out: SpoolWriter, cancel: CancellationToken) -> JoinHandle<Result<()>> {
        let QuickCaptureSource { cfg, blobs, tx, mut rx, listener } = *self;
        tokio::spawn(async move {
            info!(bind = %cfg.bind, "quickcapture source: starting");

            // The capture endpoint accepts base64-encoded clipboard images,
            // which can easily exceed axum's 2 MB default body cap once a
            // full HiDPI screenshot is encoded. 32 MB is enough headroom for
            // ~24 MB raw PNG payloads after base64 inflation (~33%); GUIs
            // that need more should transcode to WebP client-side.
            let router = Router::new()
                .route("/capture", post(post_capture))
                .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
                .with_state(Arc::new(tx.clone()));

            let server_cancel = cancel.clone();
            let server = tokio::spawn(async move {
                let res = axum::serve(listener, router)
                    .with_graceful_shutdown(async move { server_cancel.cancelled().await })
                    .await;
                if let Err(e) = res {
                    error!(error = %e, "quickcapture: control endpoint exited with error");
                }
            });

            // Drop the local sender clone — only the server holds senders now.
            // (Once both server and any external senders drop, `rx.recv()` returns None.)
            drop(tx);

            let webp_quality = cfg.webp_quality;
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        info!("quickcapture source: cancelled");
                        break;
                    }
                    maybe = rx.recv() => {
                        let Some(trigger) = maybe else {
                            info!("quickcapture source: trigger channel closed");
                            break;
                        };
                        if let Err(e) = handle_trigger(trigger, &blobs, &out, webp_quality).await {
                            error!(error = %e, "quickcapture: trigger handling failed");
                        }
                    }
                }
            }

            // Server should already be shutting down via the cancel token, but
            // make sure we don't leak the task.
            let _ = server.await;
            info!("quickcapture source: finished");
            Ok(())
        })
    }
}

async fn handle_trigger(
    trigger: Trigger,
    blobs: &BlobStore,
    out: &SpoolWriter,
    webp_quality: f32,
) -> Result<()> {
    match trigger {
        Trigger::Note { text } => {
            let payload = NotePayload { text };
            let built = Envelope::builder("quickcapture", "quickcapture.note")
                .occurred_at(Utc::now())
                .payload(&payload)?;
            out.write(built).await?;
            Ok(())
        }
        Trigger::ClipboardShot { bytes, mime, note } => {
            let blob = blobs.put(bytes, &mime).await?;
            let payload = ClipboardShotPayload {
                source_hint: "clipboard",
                note,
            };
            let built = Envelope::builder("quickcapture", "quickcapture.shot")
                .occurred_at(Utc::now())
                .payload(&payload)?
                .blob(blob);
            out.write(built).await?;
            Ok(())
        }
        Trigger::Shot { note } => {
            let now = Utc::now();
            let frames: Vec<CapturedFrame> =
                tokio::task::spawn_blocking(move || capture::capture_all_monitors(now))
                    .await
                    .map_err(|e| anyhow::anyhow!(e))??;

            if frames.is_empty() {
                warn!("quickcapture: no monitors returned a frame");
            }

            for frame in frames {
                let image = frame.image.clone();
                let webp_bytes =
                    tokio::task::spawn_blocking(move || capture::encode_webp(&image, webp_quality))
                        .await
                        .map_err(|e| anyhow::anyhow!(e))??;
                let blob = blobs.put(webp_bytes, "image/webp").await?;
                let payload = ShotPayload {
                    frame: FramePayload { monitor: frame.monitor },
                    note: note.clone(),
                };
                let built = Envelope::builder("quickcapture", "quickcapture.shot")
                    .occurred_at(frame.captured_at)
                    .payload(&payload)?
                    .blob(blob);
                out.write(built).await?;
            }
            Ok(())
        }
    }
}

// ---- HTTP handlers ------------------------------------------------------

#[derive(Deserialize, Default)]
struct CaptureRequest {
    #[serde(default)]
    shot: Option<bool>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    image: Option<CaptureImage>,
}

#[derive(Deserialize)]
struct CaptureImage {
    /// Base64-encoded image bytes (standard alphabet, padding optional).
    data: String,
    /// MIME type of the encoded bytes; written verbatim into the blob ref.
    mime: String,
}

#[derive(Serialize)]
struct Accepted {
    ok: bool,
}

/// Unified trigger endpoint. Accepts `{shot?, note?, image?}`; at least one
/// of `shot=true`, non-empty `note`, or `image` must be present. `shot` and
/// `image` are mutually exclusive — both set is a client bug, return 400.
/// When `note` accompanies a shot or clipboard image it rides along inside
/// the resulting envelope instead of being emitted as a standalone note.
async fn post_capture(
    State(tx): State<Arc<mpsc::Sender<Trigger>>>,
    body: Option<Json<CaptureRequest>>,
) -> Result<(StatusCode, Json<Accepted>), (StatusCode, String)> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let want_shot = req.shot.unwrap_or(false);
    let note = req.note.and_then(|s| {
        let t = s.trim();
        if t.is_empty() { None } else { Some(t.to_string()) }
    });

    if want_shot && req.image.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "`shot=true` and `image` are mutually exclusive".into(),
        ));
    }

    let trigger = match (want_shot, req.image, note) {
        (false, None, None) => {
            return Err((
                StatusCode::BAD_REQUEST,
                "at least one of `shot=true`, `image`, or non-empty `note` is required".into(),
            ));
        }
        (true, _, note) => Trigger::Shot { note },
        (false, Some(img), note) => {
            let bytes = B64
                .decode(img.data.as_bytes())
                .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid base64 image: {e}")))?;
            if bytes.is_empty() {
                return Err((StatusCode::BAD_REQUEST, "image bytes are empty".into()));
            }
            let mime = img.mime.trim().to_string();
            if mime.is_empty() {
                return Err((StatusCode::BAD_REQUEST, "image.mime must be non-empty".into()));
            }
            Trigger::ClipboardShot { bytes, mime, note }
        }
        (false, None, Some(text)) => Trigger::Note { text },
    };

    tx.send(trigger)
        .await
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "quickcapture source not running".into()))?;
    Ok((StatusCode::ACCEPTED, Json(Accepted { ok: true })))
}

/// Render a `quickcapture.*` envelope into a VLM prompt snippet. Both
/// `quickcapture.shot` and `quickcapture.note` map into a single uniform
/// snippet shape; downstream the model doesn't care which produced it.
/// Unrelated kinds return `None`.
///
/// The `note` text is the most useful signal here — the user explicitly
/// typed it. When absent (a bare hotkey screenshot) we still emit a
/// snippet so the blobs aren't orphaned in the prompt.
pub fn render_for_vlm(env: &Envelope) -> Option<VlmRender> {
    if env.source != "quickcapture" {
        return None;
    }
    let note = match env.kind.as_str() {
        "quickcapture.note" => env
            .payload
            .get("text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        "quickcapture.shot" => env
            .payload
            .get("note")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => return None,
    };
    let text = match note {
        Some(n) => format!("User note: {n}"),
        None => "User note: (none)".to_string(),
    };
    let blobs = env.blob_refs.clone();
    Some(VlmRender { text, blobs })
}

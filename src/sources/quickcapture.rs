//! GUI-triggered quick-capture source.
//!
//! Listens on a local mpsc channel for `Trigger`s and writes envelopes:
//!   - `quickcapture.shot` — one envelope per monitor, with a WebP blob
//!   - `quickcapture.note` — text-only envelope
//!
//! The control endpoint (a small HTTP server bound to `127.0.0.1`) is spawned
//! by the source itself. Hotkey ownership lives in the GUI process; this
//! daemon just receives `POST /capture` with a JSON body of the form
//! `{"shot": bool?, "note": string?}` — at least one of the two must be set
//! (i.e. `shot=true` or a non-empty `note`). Combining both attaches the note
//! to each emitted shot envelope.

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::post,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::core::blob::BlobStore;
use crate::core::envelope::Envelope;
use crate::core::source::{Source, SpoolWriter};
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
    Shot { note: Option<String> },
    Note { text: String },
}

#[derive(Debug, Clone, Serialize)]
struct ShotPayload {
    #[serde(flatten)]
    frame: FramePayload,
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

            let router = Router::new()
                .route("/capture", post(post_capture))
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
}

#[derive(Serialize)]
struct Accepted {
    ok: bool,
}

/// Unified trigger endpoint. Accepts `{shot?: bool, note?: string}`; at
/// least one of `shot=true` or a non-empty `note` must be present. If both
/// are set, the note is attached to each emitted shot envelope rather than
/// emitted as a standalone `quickcapture.note`.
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

    let trigger = match (want_shot, note) {
        (false, None) => {
            return Err((
                StatusCode::BAD_REQUEST,
                "at least one of `shot=true` or non-empty `note` is required".into(),
            ));
        }
        (true, note) => Trigger::Shot { note },
        (false, Some(text)) => Trigger::Note { text },
    };

    tx.send(trigger)
        .await
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "quickcapture source not running".into()))?;
    Ok((StatusCode::ACCEPTED, Json(Accepted { ok: true })))
}

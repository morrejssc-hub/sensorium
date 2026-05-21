use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use image::DynamicImage;
use serde::Deserialize;
use tokio::task::JoinHandle;
use tokio::time;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info};

use crate::core::blob::BlobStore;
use crate::core::envelope::Envelope;
use crate::core::ocr::{NoOpOcr, Ocr};
use crate::core::source::{Source, SpoolWriter};
use crate::core::vlm::VlmRender;
use crate::sources::screenshot::capture::{self, CapturedFrame, FramePayload};

#[derive(Debug, Clone, Deserialize)]
pub struct ScreenshotConfig {
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default = "default_force_interval_secs")]
    pub force_interval_secs: u64,
    #[serde(default = "default_dhash_threshold")]
    pub dhash_threshold: u32,
    #[serde(default = "default_webp_quality")]
    pub webp_quality: f32,
}

fn default_interval_secs() -> u64 {
    2
}
fn default_force_interval_secs() -> u64 {
    60
}
fn default_dhash_threshold() -> u32 {
    10
}
fn default_webp_quality() -> f32 {
    75.0
}

impl Default for ScreenshotConfig {
    fn default() -> Self {
        Self {
            interval_secs: default_interval_secs(),
            timeout_secs: None,
            force_interval_secs: default_force_interval_secs(),
            dhash_threshold: default_dhash_threshold(),
            webp_quality: default_webp_quality(),
        }
    }
}

struct MonitorState {
    last_dhash: Option<u64>,
    last_time: Option<DateTime<Utc>>,
}

impl MonitorState {
    fn new() -> Self {
        Self {
            last_dhash: None,
            last_time: None,
        }
    }
}

pub struct ScreenshotSource {
    cfg: ScreenshotConfig,
    blobs: BlobStore,
}

impl ScreenshotSource {
    pub fn new(cfg: ScreenshotConfig, blobs: BlobStore) -> Self {
        Self { cfg, blobs }
    }
}

#[async_trait]
impl Source for ScreenshotSource {
    fn id(&self) -> &str {
        "screenshot"
    }

    fn run(self: Box<Self>, out: SpoolWriter, cancel: CancellationToken) -> JoinHandle<Result<()>> {
        let cfg = self.cfg.clone();
        let blobs = self.blobs.clone();
        tokio::spawn(async move {
            info!("screenshot source: starting (interval={}s)", cfg.interval_secs);
            let states: Arc<Mutex<HashMap<u32, MonitorState>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let mut ticker = time::interval(Duration::from_secs(cfg.interval_secs));
            ticker.set_missed_tick_behavior(time::MissedTickBehavior::Delay);

            let deadline: Option<tokio::time::Instant> = cfg
                .timeout_secs
                .map(|s| tokio::time::Instant::now() + Duration::from_secs(s));

            loop {
                let tick = async {
                    ticker.tick().await;
                };
                let deadline_fut = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending::<()>().await,
                    }
                };

                tokio::select! {
                    _ = cancel.cancelled() => {
                        info!("screenshot source: cancelled");
                        break;
                    }
                    _ = deadline_fut => {
                        info!("screenshot source: timeout reached");
                        break;
                    }
                    _ = tick => {
                        if let Err(e) = capture_tick(&cfg, &blobs, &out, states.clone()).await {
                            error!(error = %e, "screenshot source: tick failed");
                        }
                    }
                }
                if let Some(d) = deadline {
                    if tokio::time::Instant::now() >= d {
                        break;
                    }
                }
            }
            info!("screenshot source: finished");
            Ok(())
        })
    }
}

async fn capture_tick(
    cfg: &ScreenshotConfig,
    blobs: &BlobStore,
    out: &SpoolWriter,
    states: Arc<Mutex<HashMap<u32, MonitorState>>>,
) -> Result<()> {
    let now = Utc::now();
    let frames: Vec<CapturedFrame> =
        tokio::task::spawn_blocking(move || capture::capture_all_monitors(now))
            .await
            .map_err(|e| anyhow::anyhow!(e))??;

    let webp_quality = cfg.webp_quality;
    for frame in frames {
        if should_skip(&states, frame.monitor.id, &frame.image, cfg) {
            debug!(monitor = frame.monitor.id, "screenshot source: skip unchanged");
            continue;
        }
        let image = frame.image.clone();
        let webp_bytes =
            tokio::task::spawn_blocking(move || capture::encode_webp(&image, webp_quality))
                .await
                .map_err(|e| anyhow::anyhow!(e))??;

        let blob = blobs.put(webp_bytes, "image/webp").await?;
        let payload = FramePayload { monitor: frame.monitor };
        let built = Envelope::builder("screenshot", "screenshot.frame")
            .occurred_at(frame.captured_at)
            .payload(&payload)?
            .blob(blob);
        out.write(built).await?;
    }
    Ok(())
}

fn should_skip(
    states: &Mutex<HashMap<u32, MonitorState>>,
    monitor_id: u32,
    image: &DynamicImage,
    cfg: &ScreenshotConfig,
) -> bool {
    let now = Utc::now();
    let hash = capture::dhash(image);
    let mut guard = states.lock().unwrap();
    let state = guard.entry(monitor_id).or_insert_with(MonitorState::new);

    if let Some(last_time) = state.last_time {
        let force = TimeDelta::try_seconds(cfg.force_interval_secs as i64).unwrap();
        if now - last_time > force {
            state.last_dhash = Some(hash);
            state.last_time = Some(now);
            return false;
        }
        if now - last_time < TimeDelta::try_milliseconds(100).unwrap() {
            return true;
        }
    }
    if let Some(last_hash) = state.last_dhash {
        if capture::hamming_distance(hash, last_hash) < cfg.dhash_threshold {
            return true;
        }
    }
    state.last_dhash = Some(hash);
    state.last_time = Some(now);
    false
}

/// Render a `screenshot.frame` envelope into a VLM prompt snippet. Returns
/// `None` for unrelated kinds.
///
/// Output shape: `Monitor <id> captured.\nOCR snippet: "<snippet>"` plus
/// any image/webp blobs attached to the envelope. OCR text comes from
/// [`NoOpOcr`] today (empty); when a real OCR backend is wired in the
/// snippet starts carrying real text without touching the dispatcher.
///
/// Non-`screenshot.frame` envelopes return `None` even when the source is
/// `"screenshot"` — that keeps the dispatcher from generating empty
/// snippets for kinds we don't know how to render yet.
pub fn render_for_vlm(env: &Envelope) -> Option<VlmRender> {
    if env.source != "screenshot" || env.kind != "screenshot.frame" {
        return None;
    }

    // Pull monitor id out of payload best-effort. If the payload is
    // malformed (shouldn't happen in practice — sources always serialize a
    // `FramePayload`) we still emit a useful snippet by falling back to
    // `?`. The whole point of `render_for_vlm` is "best-effort string for
    // the prompt", not "validate the envelope".
    let monitor = env
        .payload
        .get("monitor")
        .and_then(|m| m.get("id"))
        .and_then(|v| v.as_u64())
        .map(|n| n.to_string())
        .unwrap_or_else(|| "?".to_string());

    // OCR: call the stub so the wiring is exercised. The first attached
    // image/webp blob is the obvious input — we don't yet have a way to
    // read blob bytes from inside a pure render function (the BlobStore
    // would need to be plumbed in), so for now we pass an empty slice.
    // `NoOpOcr` ignores its input anyway; the real OCR plumb-through is a
    // dispatcher concern, not a foundation one.
    let ocr_snippet = NoOpOcr.extract(&[]).unwrap_or_default();

    let text = format!("Monitor {monitor} captured.\nOCR snippet: \"{ocr_snippet}\"");

    let blobs: Vec<_> = env
        .blob_refs
        .iter()
        .filter(|b| b.mime == "image/webp")
        .cloned()
        .collect();

    Some(VlmRender { text, blobs })
}

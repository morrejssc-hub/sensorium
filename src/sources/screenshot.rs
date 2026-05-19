use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Error, Result};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use image::{DynamicImage, imageops};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio::time;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use webp::Encoder;
use xcap::{Monitor, Window};

use crate::core::blob::BlobStore;
use crate::core::envelope::Envelope;
use crate::core::source::{Source, SpoolWriter};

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

/// Per-monitor metadata captured at frame time.
#[derive(Debug, Clone, Serialize)]
struct MonitorMeta {
    id: u32,
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

/// Focused window at frame time. Metadata only — pixels live in the monitor frame.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct ActiveWindow {
    id: u32,
    pid: Option<u32>,
    app_name: String,
    title: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Serialize)]
struct FramePayload {
    monitor: MonitorMeta,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_window: Option<ActiveWindow>,
}

/// State tracking for dhash skip decisions, keyed by monitor id.
struct MonitorState {
    last_dhash: Option<u64>,
    last_time: Option<DateTime<Utc>>,
    last_window_sig: Option<(u32, String)>,
}

impl MonitorState {
    fn new() -> Self {
        Self {
            last_dhash: None,
            last_time: None,
            last_window_sig: None,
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
            let states: Arc<Mutex<HashMap<u32, MonitorState>>> = Arc::new(Mutex::new(HashMap::new()));
            let mut ticker = time::interval(Duration::from_secs(cfg.interval_secs));
            ticker.set_missed_tick_behavior(time::MissedTickBehavior::Delay);

            let mut deadline: Option<tokio::time::Instant> = cfg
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
                // Re-check deadline so a single very short ticker doesn't outrun it.
                if let Some(d) = deadline {
                    if tokio::time::Instant::now() >= d {
                        break;
                    }
                }
                // deadline never moves; suppress unused-mut warning paths
                let _ = &mut deadline;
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
    // xcap is blocking; capture monitors + active window in one blocking call so their
    // timestamps stay tight.
    let frames = tokio::task::spawn_blocking(move || -> Result<Vec<CapturedFrame>> {
        let monitors = Monitor::all()?;
        let active = active_window();
        let mut frames = Vec::new();
        for m in monitors {
            let monitor_id = m.id().ok();
            match capture_one(&m) {
                Ok(mut f) => {
                    if let (Some(mid), Some((win, win_monitor_id))) = (monitor_id, active.as_ref()) {
                        if *win_monitor_id == Some(mid) {
                            f.active_window = Some(win.clone());
                        }
                    }
                    frames.push(f);
                }
                Err(e) => warn!(error = %e, "screenshot source: monitor capture failed"),
            }
        }
        Ok(frames)
    })
    .await
    .map_err(|e| anyhow::anyhow!(e))??;

    let webp_quality = cfg.webp_quality;
    for frame in frames {
        if should_skip(&states, frame.monitor.id, &frame.image, frame.active_window.as_ref(), cfg) {
            debug!(monitor = frame.monitor.id, "screenshot source: skip unchanged");
            continue;
        }
        let image = frame.image.clone();
        let webp_bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
            let enc = Encoder::from_image(&image)
                .map_err(|e| anyhow::anyhow!("webp encoder: {e}"))?;
            let data = if webp_quality >= 100.0 {
                enc.encode_lossless()
            } else {
                enc.encode(webp_quality)
            };
            Ok(data.to_vec())
        })
        .await
        .map_err(|e| anyhow::anyhow!(e))??;

        let blob = blobs.put(webp_bytes, "image/webp").await?;
        let payload = FramePayload {
            monitor: frame.monitor,
            active_window: frame.active_window,
        };
        let built = Envelope::builder("screenshot", "screenshot.frame")
            .occurred_at(frame.captured_at)
            .payload(&payload)?
            .blob(blob);
        out.write(built).await?;
    }
    Ok(())
}

struct CapturedFrame {
    captured_at: DateTime<Utc>,
    monitor: MonitorMeta,
    image: DynamicImage,
    active_window: Option<ActiveWindow>,
}

fn capture_one(m: &Monitor) -> Result<CapturedFrame> {
    let meta = MonitorMeta {
        id: m.id()?,
        name: m.name()?,
        x: m.x()?,
        y: m.y()?,
        width: m.width()?,
        height: m.height()?,
    };
    let img = m.capture_image()?;
    let dynimg = DynamicImage::ImageRgba8(img);
    Ok(CapturedFrame {
        captured_at: Utc::now(),
        monitor: meta,
        image: dynimg,
        active_window: None,
    })
}

/// Returns (focused window metadata, the monitor id it sits on). `None` if no
/// focused window is reported (common on Wayland or headless sessions).
fn active_window() -> Option<(ActiveWindow, Option<u32>)> {
    let windows = Window::all().ok()?;
    for w in windows {
        if w.is_focused().unwrap_or(false) {
            let meta = ActiveWindow {
                id: w.id().ok()?,
                pid: w.pid().ok(),
                app_name: w.app_name().unwrap_or_default(),
                title: w.title().unwrap_or_default(),
                x: w.x().unwrap_or(0),
                y: w.y().unwrap_or(0),
                width: w.width().unwrap_or(0),
                height: w.height().unwrap_or(0),
            };
            let monitor_id = w.current_monitor().ok().and_then(|m| m.id().ok());
            return Some((meta, monitor_id));
        }
    }
    None
}

fn should_skip(
    states: &Mutex<HashMap<u32, MonitorState>>,
    monitor_id: u32,
    image: &DynamicImage,
    active_window: Option<&ActiveWindow>,
    cfg: &ScreenshotConfig,
) -> bool {
    let now = Utc::now();
    let hash = dhash(image);
    let window_sig = active_window.map(|w| (w.id, w.title.clone()));
    let mut guard = states.lock().unwrap();
    let state = guard.entry(monitor_id).or_insert_with(MonitorState::new);

    if let Some(last_time) = state.last_time {
        let force = TimeDelta::try_seconds(cfg.force_interval_secs as i64).unwrap();
        if now - last_time > force {
            state.last_dhash = Some(hash);
            state.last_time = Some(now);
            state.last_window_sig = window_sig;
            return false;
        }
        if now - last_time < TimeDelta::try_milliseconds(100).unwrap() {
            return true;
        }
    }
    // Pixels look the same — but if focus moved to a different window/title,
    // the user's context changed and we want to record it.
    let window_changed = window_sig != state.last_window_sig;
    if let Some(last_hash) = state.last_dhash {
        if !window_changed && hamming_distance(hash, last_hash) < cfg.dhash_threshold {
            return true;
        }
    }
    state.last_dhash = Some(hash);
    state.last_time = Some(now);
    state.last_window_sig = window_sig;
    false
}

/// Perceptual difference hash, 8x8 grid.
pub fn dhash(image: &DynamicImage) -> u64 {
    let resolution: u32 = 8;
    let resized = imageops::resize(
        image,
        resolution + 1,
        resolution,
        imageops::FilterType::Nearest,
    );
    let gray = imageops::grayscale(&resized);
    let mut hash = 0u64;
    for y in 0..resolution {
        for x in 0..resolution {
            let l = gray.get_pixel(x, y)[0];
            let r = gray.get_pixel(x + 1, y)[0];
            if l < r {
                hash |= 1 << (y * resolution + x);
            }
        }
    }
    hash
}

pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

// `Error` from `anyhow::Error` is imported so xcap's `?` works above.
#[allow(dead_code)]
fn _force_use(_: Error) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_images_have_zero_distance() {
        let img = DynamicImage::new_rgba8(50, 50);
        assert_eq!(hamming_distance(dhash(&img), dhash(&img)), 0);
    }
}

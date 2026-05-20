//! Shared screen-capture primitives.
//!
//! Anything that grabs pixels via `xcap`, encodes them as WebP, or fingerprints
//! a frame for change-detection belongs here. Specific sources (the polling
//! auto-capture, the GUI-triggered quick-capture) compose these primitives;
//! they do not call into `xcap` directly.

use anyhow::Result;
use chrono::{DateTime, Utc};
use image::{DynamicImage, imageops};
use serde::Serialize;
use webp::Encoder;
use xcap::{Monitor, Window};

#[derive(Debug, Clone, Serialize)]
pub struct MonitorMeta {
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ActiveWindow {
    pub id: u32,
    pub pid: Option<u32>,
    pub app_name: String,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct FramePayload {
    pub monitor: MonitorMeta,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_window: Option<ActiveWindow>,
}

pub struct CapturedFrame {
    pub captured_at: DateTime<Utc>,
    pub monitor: MonitorMeta,
    pub image: DynamicImage,
    pub active_window: Option<ActiveWindow>,
}

/// Enumerate monitors, capture each one, and attach the focused window metadata
/// to whichever monitor currently hosts it. Runs `xcap` calls inline — call
/// from a `spawn_blocking` context.
pub fn capture_all_monitors(now: DateTime<Utc>) -> Result<Vec<CapturedFrame>> {
    let monitors = Monitor::all()?;
    let active = active_window();
    let mut frames = Vec::new();
    for m in monitors {
        let monitor_id = m.id().ok();
        match capture_one(&m, now) {
            Ok(mut f) => {
                if let (Some(mid), Some((win, win_monitor_id))) = (monitor_id, active.as_ref()) {
                    if *win_monitor_id == Some(mid) {
                        f.active_window = Some(win.clone());
                    }
                }
                frames.push(f);
            }
            Err(e) => tracing::warn!(error = %e, "capture: monitor capture failed"),
        }
    }
    Ok(frames)
}

fn capture_one(m: &Monitor, now: DateTime<Utc>) -> Result<CapturedFrame> {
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
        captured_at: now,
        monitor: meta,
        image: dynimg,
        active_window: None,
    })
}

/// Returns (focused window metadata, the monitor id it sits on). `None` if no
/// focused window is reported (common on Wayland or headless sessions).
pub fn active_window() -> Option<(ActiveWindow, Option<u32>)> {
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

/// Encode an image as WebP. `quality >= 100.0` selects lossless.
pub fn encode_webp(image: &DynamicImage, quality: f32) -> Result<Vec<u8>> {
    let enc = Encoder::from_image(image).map_err(|e| anyhow::anyhow!("webp encoder: {e}"))?;
    let data = if quality >= 100.0 {
        enc.encode_lossless()
    } else {
        enc.encode(quality)
    };
    Ok(data.to_vec())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_images_have_zero_distance() {
        let img = DynamicImage::new_rgba8(50, 50);
        assert_eq!(hamming_distance(dhash(&img), dhash(&img)), 0);
    }
}

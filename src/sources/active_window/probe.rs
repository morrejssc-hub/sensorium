//! Active-window probe — wraps `xcap` to fetch the currently focused window.
//!
//! Kept separate from the screenshot pipeline: active-window state changes
//! whenever the user switches focus, independent of any screen-capture cadence,
//! and a focused window doesn't necessarily live on a monitor we're capturing.

use serde::Serialize;
use xcap::Window;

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
    /// Monitor id the focused window currently sits on, if reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor_id: Option<u32>,
}

/// Query xcap for the currently focused window. Returns `None` if no focused
/// window is reported (common on Wayland or headless sessions). Runs xcap
/// calls inline — call from a `spawn_blocking` context.
pub fn probe() -> Option<ActiveWindow> {
    let windows = Window::all().ok()?;
    for w in windows {
        if w.is_focused().unwrap_or(false) {
            return Some(ActiveWindow {
                id: w.id().ok()?,
                pid: w.pid().ok(),
                app_name: w.app_name().unwrap_or_default(),
                title: w.title().unwrap_or_default(),
                x: w.x().unwrap_or(0),
                y: w.y().unwrap_or(0),
                width: w.width().unwrap_or(0),
                height: w.height().unwrap_or(0),
                monitor_id: w.current_monitor().ok().and_then(|m| m.id().ok()),
            });
        }
    }
    None
}

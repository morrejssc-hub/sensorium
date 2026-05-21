//! Wayland fallback: report 0 idle_ms (i.e., always "active"). Logs once on
//! first sample so the user understands why afk never flips on a Wayland
//! session. A real Wayland implementation (via the idle-inhibit or ext-idle
//! protocols) is tracked as future work; v1 only needs to not crash.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

use super::backend::IdleBackend;

pub struct WaylandIdleBackend {
    warned: AtomicBool,
}

impl WaylandIdleBackend {
    pub fn new() -> Self {
        Self {
            warned: AtomicBool::new(false),
        }
    }
}

impl Default for WaylandIdleBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl IdleBackend for WaylandIdleBackend {
    fn idle_ms(&mut self) -> Result<u64> {
        if !self.warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "afk: no X11 display — using Wayland fallback (idle_ms always 0)"
            );
        }
        Ok(0)
    }
}

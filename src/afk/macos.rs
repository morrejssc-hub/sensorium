//! macOS idle backend.
//!
//! v1 is a graceful-degradation stub (always reports 0 idle_ms, logs once).
//! Per `CLAUDE.md`, Windows is the priority and Linux/macOS "能编译 + 功能
//! 降级即可"; a real implementation via `CGEventSourceSecondsSinceLastEventType`
//! is tracked as future work and would slot in here without changing the
//! trait or dispatch.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

use super::backend::IdleBackend;

pub struct MacosIdleBackend {
    warned: AtomicBool,
}

impl MacosIdleBackend {
    pub fn new() -> Self {
        Self {
            warned: AtomicBool::new(false),
        }
    }
}

impl Default for MacosIdleBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl IdleBackend for MacosIdleBackend {
    fn idle_ms(&mut self) -> Result<u64> {
        if !self.warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "afk: macOS idle backend is a stub (idle_ms always 0); a real \
                 CGEventSourceSecondsSinceLastEventType implementation is TODO"
            );
        }
        Ok(0)
    }
}

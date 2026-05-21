//! Per-platform `idle_ms` backends for the afk monitor.
//!
//! Source-priority (`CLAUDE.md`): Windows is the priority target. Linux X11
//! is second; Wayland degrades to a "0" backend that logs once. macOS uses
//! `CGEventSourceSecondsSinceLastEventType`. Selection happens at runtime on
//! Linux so a single binary handles both X11 and Wayland sessions.

use anyhow::Result;

/// Read milliseconds since the last user input. Implementations are
/// platform-specific and may be stateful (caching a display handle, etc.).
pub trait IdleBackend: Send + 'static {
    fn idle_ms(&mut self) -> Result<u64>;
}

/// Build the platform default backend. Linux tries X11 first and falls back
/// to a no-op Wayland backend if `XOpenDisplay` returns null.
pub fn make_backend() -> Box<dyn IdleBackend> {
    platform::make_backend()
}

#[cfg(target_os = "windows")]
mod platform {
    use super::IdleBackend;

    pub fn make_backend() -> Box<dyn IdleBackend> {
        Box::new(super::super::windows::WindowsIdleBackend::new())
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::IdleBackend;

    pub fn make_backend() -> Box<dyn IdleBackend> {
        match super::super::linux_x11::X11IdleBackend::try_new() {
            Some(b) => Box::new(b),
            None => Box::new(super::super::linux_wayland::WaylandIdleBackend::new()),
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::IdleBackend;

    pub fn make_backend() -> Box<dyn IdleBackend> {
        Box::new(super::super::macos::MacosIdleBackend::new())
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
mod platform {
    use super::IdleBackend;
    use anyhow::Result;

    struct Noop;
    impl IdleBackend for Noop {
        fn idle_ms(&mut self) -> Result<u64> {
            Ok(0)
        }
    }

    pub fn make_backend() -> Box<dyn IdleBackend> {
        tracing::warn!("afk: no idle backend for this OS — reporting 0 idle_ms");
        Box::new(Noop)
    }
}

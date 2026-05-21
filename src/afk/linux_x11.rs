//! Linux X11 idle backend via the XScreenSaver extension.
//!
//! We `dlopen` libX11.so.6 and libXss.so.1 at runtime instead of linking
//! against them. This keeps the build working on systems without the X11
//! development headers (notably the headless CI / Wayland-only dev boxes
//! flagged in `CLAUDE.md`): if the libraries aren't present or the display
//! can't be opened, `try_new` returns `None` and the Wayland fallback
//! backend takes over.

use anyhow::Result;
#[cfg(not(target_os = "linux"))]
use anyhow::anyhow;

use super::backend::IdleBackend;

pub struct X11IdleBackend {
    #[cfg(target_os = "linux")]
    inner: imp::Inner,
}

impl X11IdleBackend {
    #[cfg(target_os = "linux")]
    pub fn try_new() -> Option<Self> {
        imp::Inner::try_new().map(|inner| Self { inner })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn try_new() -> Option<Self> {
        None
    }
}

#[cfg(target_os = "linux")]
impl IdleBackend for X11IdleBackend {
    fn idle_ms(&mut self) -> Result<u64> {
        self.inner.idle_ms()
    }
}

#[cfg(not(target_os = "linux"))]
impl IdleBackend for X11IdleBackend {
    fn idle_ms(&mut self) -> Result<u64> {
        Err(anyhow!("x11 idle backend not available on this target"))
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::ffi::c_void;
    use std::os::raw::{c_int, c_ulong};
    use std::ptr;

    use anyhow::{Result, anyhow};
    use libloading::{Library, Symbol};

    // Minimal C ABI declarations — we only need a tiny slice of Xlib + Xss.
    #[allow(non_camel_case_types)]
    type Display = c_void;
    #[allow(non_camel_case_types)]
    type Drawable = c_ulong;

    #[repr(C)]
    struct XScreenSaverInfo {
        window: c_ulong,
        state: c_int,
        kind: c_int,
        til_or_since: c_ulong,
        idle: c_ulong,
        event_mask: c_ulong,
    }

    type FnXOpenDisplay = unsafe extern "C" fn(*const i8) -> *mut Display;
    type FnXCloseDisplay = unsafe extern "C" fn(*mut Display) -> c_int;
    type FnXDefaultRootWindow = unsafe extern "C" fn(*mut Display) -> Drawable;
    type FnXFree = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnXSSAlloc = unsafe extern "C" fn() -> *mut XScreenSaverInfo;
    type FnXSSQuery = unsafe extern "C" fn(
        *mut Display,
        Drawable,
        *mut XScreenSaverInfo,
    ) -> c_int;

    pub(super) struct Inner {
        // The libraries must outlive the symbols we hand-rolled; keep them
        // alive on the struct.
        _xlib: Library,
        _xss: Library,
        x_close_display: FnXCloseDisplay,
        x_default_root_window: FnXDefaultRootWindow,
        x_free: FnXFree,
        xss_query: FnXSSQuery,
        display: *mut Display,
        info: *mut XScreenSaverInfo,
    }

    // Safety: see comment on the X11IdleBackend module — the backend is owned
    // by a single async task at a time. Tokio may shuffle it across worker
    // threads, but never shares it concurrently.
    unsafe impl Send for Inner {}

    impl Inner {
        pub(super) fn try_new() -> Option<Self> {
            unsafe {
                let xlib = open_lib(&["libX11.so.6", "libX11.so"])?;
                let xss = open_lib(&["libXss.so.1", "libXss.so"])?;

                let x_open_display: Symbol<FnXOpenDisplay> =
                    xlib.get(b"XOpenDisplay\0").ok()?;
                let x_close_display: Symbol<FnXCloseDisplay> =
                    xlib.get(b"XCloseDisplay\0").ok()?;
                let x_default_root_window: Symbol<FnXDefaultRootWindow> =
                    xlib.get(b"XDefaultRootWindow\0").ok()?;
                let x_free: Symbol<FnXFree> = xlib.get(b"XFree\0").ok()?;
                let xss_alloc: Symbol<FnXSSAlloc> =
                    xss.get(b"XScreenSaverAllocInfo\0").ok()?;
                let xss_query: Symbol<FnXSSQuery> =
                    xss.get(b"XScreenSaverQueryInfo\0").ok()?;

                let display = x_open_display(ptr::null());
                if display.is_null() {
                    return None;
                }
                let info = xss_alloc();
                if info.is_null() {
                    x_close_display(display);
                    return None;
                }

                let x_close_display = *x_close_display;
                let x_default_root_window = *x_default_root_window;
                let x_free = *x_free;
                let xss_query = *xss_query;
                Some(Self {
                    _xlib: xlib,
                    _xss: xss,
                    x_close_display,
                    x_default_root_window,
                    x_free,
                    xss_query,
                    display,
                    info,
                })
            }
        }

        pub(super) fn idle_ms(&mut self) -> Result<u64> {
            unsafe {
                let root = (self.x_default_root_window)(self.display);
                let status = (self.xss_query)(self.display, root, self.info);
                if status == 0 {
                    return Err(anyhow!("XScreenSaverQueryInfo failed"));
                }
                Ok((*self.info).idle as u64)
            }
        }
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            unsafe {
                if !self.info.is_null() {
                    (self.x_free)(self.info as *mut c_void);
                }
                if !self.display.is_null() {
                    (self.x_close_display)(self.display);
                }
            }
        }
    }

    unsafe fn open_lib(candidates: &[&str]) -> Option<Library> {
        for name in candidates {
            if let Ok(lib) = unsafe { Library::new(*name) } {
                return Some(lib);
            }
        }
        None
    }
}

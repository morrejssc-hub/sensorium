//! Windows `idle_ms` via `GetLastInputInfo` + `GetTickCount`.

use anyhow::{Result, anyhow};

use super::backend::IdleBackend;

pub struct WindowsIdleBackend;

impl WindowsIdleBackend {
    pub fn new() -> Self {
        Self
    }
}

impl Default for WindowsIdleBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "windows")]
impl IdleBackend for WindowsIdleBackend {
    fn idle_ms(&mut self) -> Result<u64> {
        use std::mem::size_of;
        use windows_sys::Win32::System::SystemInformation::GetTickCount;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            GetLastInputInfo, LASTINPUTINFO,
        };

        let mut lii = LASTINPUTINFO {
            cbSize: size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        let ok = unsafe { GetLastInputInfo(&mut lii) };
        if ok == 0 {
            return Err(anyhow!("GetLastInputInfo failed"));
        }
        let now = unsafe { GetTickCount() };
        // dwTime / GetTickCount both wrap at u32::MAX; `wrapping_sub` returns
        // the correct delta as long as the gap fits in a u32 (~49 days).
        Ok(now.wrapping_sub(lii.dwTime) as u64)
    }
}

#[cfg(not(target_os = "windows"))]
impl IdleBackend for WindowsIdleBackend {
    fn idle_ms(&mut self) -> Result<u64> {
        Err(anyhow!("windows idle backend not available on this target"))
    }
}

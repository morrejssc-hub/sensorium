//! Resolve a process's executable path from its pid.
//!
//! Used by `active_window`'s `exclude_exes` config to drop focus events whose
//! owning process matches a configured exe-path prefix (e.g. the project's own
//! quickcapture popup, screenshot tools).
//!
//! Per CLAUDE.md "Windows 优先": the Windows impl is the priority. Linux uses
//! `/proc/<pid>/exe`. macOS / other platforms stub to `None` and are tracked
//! as a follow-up.

use std::path::PathBuf;

pub fn exe_for_pid(pid: u32) -> Option<PathBuf> {
    platform::exe_for_pid(pid)
}

#[cfg(target_os = "windows")]
mod platform {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    pub fn exe_for_pid(pid: u32) -> Option<PathBuf> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
            if handle.is_null() {
                return None;
            }
            let mut buf = [0u16; 1024];
            let mut size = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size);
            CloseHandle(handle);
            if ok == 0 || size == 0 {
                return None;
            }
            let os = OsString::from_wide(&buf[..size as usize]);
            Some(PathBuf::from(os))
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::path::PathBuf;
    pub fn exe_for_pid(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod platform {
    use std::path::PathBuf;
    pub fn exe_for_pid(_pid: u32) -> Option<PathBuf> {
        // TODO(macos): proc_pidpath via libproc.
        None
    }
}

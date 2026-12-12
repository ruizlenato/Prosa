use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SW_RESTORE, SetForegroundWindow, ShowWindow};
use windows::core::{PCWSTR, w};

const INSTANCE_MUTEX: &str = r"Local\com.prosa.desktop.instance";

pub struct InstanceGuard {
    handle: HANDLE,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn try_acquire_named(name: &str) -> Option<InstanceGuard> {
    let wide = to_wide(name);
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }.ok()?;
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already_exists {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    Some(InstanceGuard { handle })
}

pub fn acquire() -> Option<InstanceGuard> {
    if let Some(guard) = try_acquire_named(INSTANCE_MUTEX) {
        return Some(guard);
    }
    unsafe {
        if let Ok(hwnd) = FindWindowW(None, w!("Prosa")) {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::try_acquire_named;

    #[test]
    fn mutex_blocks_second_acquire_until_dropped() {
        let name = format!(r"Local\com.prosa.test.{}", std::process::id());
        let first = try_acquire_named(&name);
        assert!(first.is_some());
        assert!(try_acquire_named(&name).is_none());
        drop(first);
        assert!(try_acquire_named(&name).is_some());
    }
}

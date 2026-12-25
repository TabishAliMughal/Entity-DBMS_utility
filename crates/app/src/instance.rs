//! One window per data folder: a second start brings the first one forward.

use std::fs::File;
use std::path::Path;

use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, IsIconic, IsWindowVisible, SW_RESTORE, SetForegroundWindow, ShowWindow,
};

/// The lock to keep while the app runs; `None` when another instance has it. A folder that cannot
/// be locked for another reason does not stop the app.
pub fn claim(dir: &Path) -> Option<Option<File>> {
    let lock = std::fs::create_dir_all(dir)
        .and_then(|()| File::options().create(true).truncate(false).write(true).open(dir.join("instance.lock")));
    let Ok(lock) = lock else { return Some(None) };
    match lock.try_lock() {
        Ok(()) => {
            let _ = std::fs::write(dir.join("instance.pid"), std::process::id().to_string());
            Some(Some(lock))
        }
        Err(std::fs::TryLockError::WouldBlock) => None,
        Err(std::fs::TryLockError::Error(_)) => Some(None),
    }
}

/// Shows the window of the instance that holds the lock.
pub fn raise(dir: &Path) {
    let pid = std::fs::read_to_string(dir.join("instance.pid")).ok().and_then(|t| t.trim().parse::<u32>().ok());
    let Some(pid) = pid else { return };
    // SAFETY: `show` matches the callback type and reads `pid` back from the value passed here,
    // which is not a pointer.
    unsafe { EnumWindows(Some(show), pid as LPARAM) };
}

unsafe extern "system" fn show(window: HWND, wanted: LPARAM) -> i32 {
    let mut pid = 0;
    // SAFETY: `window` is the handle EnumWindows is passing, and `pid` outlives the call.
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    // SAFETY: the same handle; the call only reads its state.
    if pid != wanted as u32 || unsafe { IsWindowVisible(window) } == 0 {
        return 1;
    }
    // SAFETY: the same handle; these only change how that window is shown.
    unsafe {
        if IsIconic(window) != 0 {
            ShowWindow(window, SW_RESTORE);
        }
        SetForegroundWindow(window);
    }
    0
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_one_holds_a_folder() {
        let dir = std::env::temp_dir().join(format!("sqv-instance-{}", std::process::id()));
        let first = super::claim(&dir);
        assert!(matches!(first, Some(Some(_))));
        assert!(super::claim(&dir).is_none());
        drop(first);
        assert!(matches!(super::claim(&dir), Some(Some(_))));
        std::fs::remove_dir_all(dir).unwrap();
    }
}

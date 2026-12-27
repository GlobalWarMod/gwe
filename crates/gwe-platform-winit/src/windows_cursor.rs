use std::sync::Mutex;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::{
    Foundation::RECT,
    UI::WindowsAndMessaging::{
        ClipCursor, GetClipCursor, GetForegroundWindow, IsIconic, IsWindowVisible,
    },
};

type ClipRect = [i32; 4];

pub(super) fn can_capture(window: &winit::window::Window) -> bool {
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return false;
    };
    let hwnd = handle.hwnd.get() as _;
    // SAFETY: the window owns a live HWND. These Win32 calls only read its state.
    unsafe { GetForegroundWindow() == hwnd && IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 }
}

pub(super) fn current_clip() -> Option<ClipRect> {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: rect is writable for the duration of the Win32 call.
    (unsafe { GetClipCursor(&mut rect) } != 0).then_some([
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
    ])
}

#[derive(Default)]
pub(super) struct CursorClip(Mutex<Option<ClipRect>>);

impl CursorClip {
    pub(super) fn remember(&self, before: Option<ClipRect>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = new_lock(before, current_clip());
    }

    pub(super) fn release(&self) {
        let own = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        // winit may clear its cursor flags after the window becomes inactive
        // without updating ClipCursor. Only remove the exact clip we installed,
        // never a different clip a newly focused application may have set.
        if own.is_some() && own == current_clip() {
            // SAFETY: a null RECT pointer releases the current desktop clip.
            if unsafe { ClipCursor(std::ptr::null()) } == 0 {
                log::debug!(
                    "winit: releasing lingering Windows cursor clip failed: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
    }
}

fn new_lock(before: Option<ClipRect>, after: Option<ClipRect>) -> Option<ClipRect> {
    // winit 0.30 clips to a single pixel on Windows in Locked mode, or
    // in Confined mode while the cursor is hidden.
    let before = before?;
    after.filter(|&[left, top, right, bottom]| {
        before != [left, top, right, bottom]
            && left.checked_add(1) == Some(right)
            && top.checked_add(1) == Some(bottom)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_new_single_pixel_clip_is_attributed_to_the_window() {
        let desktop = Some([-1920, 0, 1920, 1080]);
        let lock = Some([-20, 42, -19, 43]);
        assert_eq!(new_lock(desktop, lock), lock);
        assert_eq!(new_lock(lock, lock), None);
        assert_eq!(new_lock(None, lock), None);
        assert_eq!(new_lock(lock, desktop), None);
    }
}

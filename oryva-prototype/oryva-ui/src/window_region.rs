//! Some Windows compositors display a grey rectangle behind transparent
//! pixels. Clip the frameless HWND to the same outline as the Slint shell.
use slint::winit_030::winit::{
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::Window,
};
use std::cell::Cell;
use windows_sys::Win32::Graphics::{
    Dwm::{DWM_BB_ENABLE, DWM_BLURBEHIND, DwmEnableBlurBehindWindow},
    Gdi::{COMPLEXREGION, CreateRoundRectRgn, DeleteObject, GetWindowRgnBox, SetWindowRgn},
};

#[derive(Default)]
pub struct Region {
    applied: Cell<Option<(isize, i32, i32, i32)>>,
    updating: Cell<bool>,
}

impl Region {
    pub fn sync(&self, window: &Window, maximized: bool) {
        if self.updating.get() {
            return;
        }
        let Ok(handle) = window.window_handle() else {
            return;
        };
        let RawWindowHandle::Win32(raw) = handle.as_raw() else {
            return;
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let diameter = if maximized || window.fullscreen().is_some() {
            0
        } else {
            (48.0 * window.scale_factor()).round() as i32
        };
        let (w, h) = (size.width as i32, size.height as i32);
        let key = (raw.hwnd.get(), w, h, diameter);
        let hwnd = raw.hwnd.get() as _;
        // SAFETY: the live winit window owns the HWND on this UI thread.
        unsafe {
            if self.applied.get() == Some(key) {
                // A style change can clear the region without changing the size.
                if diameter == 0 || GetWindowRgnBox(hwnd, &mut Default::default()) == COMPLEXREGION
                {
                    return;
                }
            }
            let shape = if diameter == 0 {
                std::ptr::null_mut()
            } else {
                let region = CreateRoundRectRgn(0, 0, w + 1, h + 1, diameter, diameter);
                if region.is_null() {
                    return;
                }
                region
            };
            // Both calls can synchronously send window-position messages.
            self.updating.set(true);
            if self.applied.get().map(|old| old.0) != Some(key.0) {
                // Undo winit's transparent-window blur behind the main HWND.
                // The native region alone defines its silhouette.
                let blur = DWM_BLURBEHIND {
                    dwFlags: DWM_BB_ENABLE,
                    ..Default::default()
                };
                DwmEnableBlurBehindWindow(hwnd, &blur);
            }
            if SetWindowRgn(hwnd, shape, 1) == 0 {
                self.applied.set(None);
                // SetWindowRgn takes ownership only on success.
                if !shape.is_null() {
                    DeleteObject(shape);
                }
            } else {
                self.applied.set(Some(key));
            }
            self.updating.set(false);
        }
    }
}

pub fn corners_clipped(window: &Window) -> bool {
    use windows_sys::Win32::Graphics::Gdi::{CreateRectRgn, GetWindowRgn, PtInRegion};
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(raw) = handle.as_raw() else {
        return false;
    };
    let size = window.inner_size();
    let (x, y) = (size.width as i32 - 1, size.height as i32 - 1);
    // SAFETY: GetWindowRgn copies the live HWND's region into our own HRGN.
    unsafe {
        let rgn = CreateRectRgn(0, 0, 0, 0);
        if rgn.is_null() {
            return false;
        }
        let ok = GetWindowRgn(raw.hwnd.get() as _, rgn) == COMPLEXREGION
            && [(0, 0), (x, 0), (0, y), (x, y)]
                .iter()
                .all(|&(a, b)| PtInRegion(rgn, a, b) == 0)
            && [(x / 2, 0), (x / 2, y), (0, y / 2), (x, y / 2)]
                .iter()
                .all(|&(a, b)| PtInRegion(rgn, a, b) != 0);
        DeleteObject(rgn);
        ok
    }
}

//! Some Windows compositors display a grey rectangle behind transparent
//! pixels. Clip the frameless HWND to the same outline as the Slint shell.
use slint::winit_030::winit::{
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::Window,
};
use std::cell::Cell;
use windows_sys::Win32::Graphics::Gdi::{CreateRoundRectRgn, DeleteObject, SetWindowRgn};

#[derive(Default)]
pub struct Region {
    applied: Cell<Option<(isize, i32, i32, i32)>>,
}

impl Region {
    pub fn sync(&self, window: &Window, maximized: bool) {
        let Ok(handle) = window.window_handle() else { return };
        let RawWindowHandle::Win32(raw) = handle.as_raw() else { return };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 { return; }
        let diameter = if maximized || window.fullscreen().is_some() {
            0
        } else {
            (48.0 * window.scale_factor()).round() as i32
        };
        let (w, h) = (size.width as i32, size.height as i32);
        let key = (raw.hwnd.get(), w, h, diameter);
        if self.applied.get() == Some(key) { return; }
        // SAFETY: the live winit window owns the HWND on this UI thread.
        // SetWindowRgn takes ownership on success only. Cache before the call
        // because Windows can synchronously send window-position messages.
        unsafe {
            let shape = if diameter == 0 {
                std::ptr::null_mut()
            } else {
                let region = CreateRoundRectRgn(0, 0, w + 1, h + 1, diameter, diameter);
                if region.is_null() { return; }
                region
            };
            self.applied.set(Some(key));
            if SetWindowRgn(raw.hwnd.get() as _, shape, 1) == 0 {
                self.applied.set(None);
                if !shape.is_null() { DeleteObject(shape); }
            }
        }
    }
}

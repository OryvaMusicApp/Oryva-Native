//! Some Windows compositors display a grey rectangle behind transparent
//! pixels. Clip the frameless HWND to the same outline as the Slint shell.
use slint::winit_030::winit::{
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::Window,
};
use std::cell::Cell;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::{
    Dwm::{DWM_BB_ENABLE, DWM_BLURBEHIND, DwmEnableBlurBehindWindow},
    Gdi::{COMPLEXREGION, CreateRoundRectRgn, DeleteObject, GetWindowRgnBox, SetWindowRgn},
};
use windows_sys::Win32::UI::{
    Shell::{DefSubclassProc, GetWindowSubclass, RemoveWindowSubclass, SetWindowSubclass},
    WindowsAndMessaging::{WM_NCACTIVATE, WM_NCDESTROY, WM_NCPAINT},
};

// Undocumented Windows theme messages bypass WM_NCPAINT (see Chromium's
// ui/views/win/hwnd_message_handler.h).
const WM_NCUAHDRAWCAPTION: u32 = 0xAE;
const WM_NCUAHDRAWFRAME: u32 = 0xAF;

// winit keeps WS_CAPTION for Snap even when the client covers the entire HWND.
// Prevent Windows from briefly painting that caption over the Slint title bar.
unsafe extern "system" fn frameless_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    // SAFETY: comctl32 calls us on the owning thread with a live subclass chain.
    unsafe {
        match msg {
            WM_NCPAINT | WM_NCUAHDRAWCAPTION | WM_NCUAHDRAWFRAME => 0,
            // Keep winit's focus tracking. -1 tells DefWindowProc to skip repaint.
            WM_NCACTIVATE => DefSubclassProc(hwnd, msg, wparam, -1),
            _ => {
                if msg == WM_NCDESTROY {
                    RemoveWindowSubclass(hwnd, Some(frameless_proc), id);
                }
                DefSubclassProc(hwnd, msg, wparam, lparam)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, SendMessageW, WM_SIZE, WS_OVERLAPPEDWINDOW,
    };

    // Stand in for winit and report exactly which messages reached it.
    unsafe extern "system" fn probe(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        match msg {
            WM_NCPAINT | WM_NCUAHDRAWCAPTION | WM_NCUAHDRAWFRAME => 42,
            WM_NCACTIVATE if lparam == -1 => 10 + wparam as isize,
            WM_SIZE => lparam,
            _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
        }
    }

    #[test]
    fn skips_frame_paint_but_forwards_activation_and_resize() {
        // SAFETY: this test owns a hidden window and both callbacks on this thread.
        unsafe {
            let hwnd = CreateWindowExW(
                0,
                windows_sys::w!("STATIC"),
                core::ptr::null(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                640,
                480,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null(),
            );
            assert!(!hwnd.is_null());
            assert_ne!(SetWindowSubclass(hwnd, Some(probe), 1, 0), 0);
            assert_eq!(SendMessageW(hwnd, WM_NCPAINT, 1, 0), 42);
            assert_ne!(SetWindowSubclass(hwnd, Some(frameless_proc), 1, 0), 0);
            for msg in [WM_NCPAINT, WM_NCUAHDRAWCAPTION, WM_NCUAHDRAWFRAME] {
                assert_eq!(SendMessageW(hwnd, msg, 1, 0), 0);
            }
            assert_eq!(SendMessageW(hwnd, WM_NCACTIVATE, 0, 0), 10);
            assert_eq!(SendMessageW(hwnd, WM_NCACTIVATE, 1, 0), 11);
            let size = (480 << 16) | 640;
            assert_eq!(SendMessageW(hwnd, WM_SIZE, 0, size), size);
            RemoveWindowSubclass(hwnd, Some(probe), 1);
            assert_ne!(DestroyWindow(hwnd), 0);
        }
    }
}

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
                // Install before SetWindowRgn triggers a non-client repaint.
                if SetWindowSubclass(hwnd, Some(frameless_proc), 1, 0) == 0 {
                    eprintln!("Failed to install Windows frameless window handler");
                }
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

pub fn frameless_and_clipped(window: &Window) -> bool {
    use windows_sys::Win32::Graphics::Gdi::{CreateRectRgn, GetWindowRgn, PtInRegion};
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(raw) = handle.as_raw() else {
        return false;
    };
    let size = window.inner_size();
    let (x, y) = (size.width as i32 - 1, size.height as i32 - 1);
    // SAFETY: query this live HWND on its UI thread and copy its region into our HRGN.
    unsafe {
        if GetWindowSubclass(raw.hwnd.get() as _, Some(frameless_proc), 1, &mut 0) == 0 {
            return false;
        }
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

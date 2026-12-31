//! The see-through window the liquid outline is drawn on. It sits above
//! everything, never takes focus and lets every click fall through.

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC,
    HGDIOBJ,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassExW, SetWindowPos, ShowWindow,
    UpdateLayeredWindow, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_HIDE,
    SW_SHOWNOACTIVATE, ULW_ALPHA, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::geom::Rect;
use crate::glow::{GlowScene, Plan};

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub struct Overlay {
    hwnd: HWND,
    dc: HDC,
    bitmap: Option<(HBITMAP, HGDIOBJ)>,
    bits: *mut u8,
    size: (usize, usize),
    visible: bool,
}

impl Overlay {
    pub fn new(instance: HINSTANCE) -> Option<Overlay> {
        unsafe {
            let class = w!("CoalesceOverlay");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(overlay_proc),
                hInstance: instance,
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            );
            let hwnd = match hwnd {
                Ok(h) => h,
                Err(e) => {
                    crate::log!("could not create the overlay window: {e}");
                    return None;
                }
            };
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                crate::log!("could not create a drawing context for the overlay");
                let _ = DestroyWindow(hwnd);
                return None;
            }
            Some(Overlay { hwnd, dc, bitmap: None, bits: std::ptr::null_mut(), size: (0, 0), visible: false })
        }
    }

    /// Make sure the bitmap behind the window is exactly `width` by `height`.
    fn ensure(&mut self, width: usize, height: usize) -> bool {
        if self.size == (width, height) && !self.bits.is_null() {
            return true;
        }
        self.release_bitmap();
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Negative height: rows run top to bottom, as the renderer draws.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let created = unsafe { CreateDIBSection(Some(self.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) };
        match created {
            Ok(bitmap) if !bits.is_null() => {
                let old = unsafe { SelectObject(self.dc, bitmap.into()) };
                self.bitmap = Some((bitmap, old));
                self.bits = bits as *mut u8;
                self.size = (width, height);
                true
            }
            Ok(bitmap) => {
                unsafe {
                    let _ = DeleteObject(bitmap.into());
                }
                false
            }
            Err(e) => {
                crate::log!("could not create a {width}x{height} overlay bitmap: {e}");
                false
            }
        }
    }

    fn release_bitmap(&mut self) {
        if let Some((bitmap, old)) = self.bitmap.take() {
            unsafe {
                SelectObject(self.dc, old);
                let _ = DeleteObject(bitmap.into());
            }
        }
        self.bits = std::ptr::null_mut();
        self.size = (0, 0);
    }

    /// Draw the scene and put it on screen. `clip` is the area of all monitors.
    pub fn show(&mut self, scene: &GlowScene, clip: &Rect) {
        // One desktop unit is one physical pixel here. Sizes step in 64s so the
        // bitmap is reused from frame to frame while a window is dragged.
        let Some(plan) = Plan::aligned(scene, 1.0, Some(clip), 64.0) else {
            self.hide();
            return;
        };
        if !self.ensure(plan.width, plan.height) {
            return;
        }
        let pixels = unsafe { std::slice::from_raw_parts_mut(self.bits, plan.byte_len()) };
        plan.draw(pixels);

        let dst = POINT { x: plan.origin.x.round() as i32, y: plan.origin.y.round() as i32 };
        let size = SIZE { cx: plan.width as i32, cy: plan.height as i32 };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            let result = UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&dst),
                Some(&size),
                Some(self.dc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            if let Err(e) = result {
                crate::log!("UpdateLayeredWindow failed: {e}");
                return;
            }
            if !self.visible {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                self.visible = true;
            }
        }
    }

    pub fn hide(&mut self) {
        if self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.release_bitmap();
        unsafe {
            let _ = DeleteDC(self.dc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

//! The see-through windows the liquid glass is drawn on. Every picture (the
//! standing frame of one group, or the liquid between two loose windows) has
//! a window of its own. It never takes focus, lets every click fall through,
//! and is kept directly above the windows it belongs to, so that whatever is
//! in front of those windows is in front of their glass as well.

use std::collections::HashMap;

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC,
    HGDIOBJ,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindow, RegisterClassExW, SetWindowPos,
    ShowWindow, UpdateLayeredWindow, GW_HWNDPREV, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::wm::{self, hwnd_of};
use crate::glow::{self, GlowScene, Plan};
use crate::layout::WinId;

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// One picture of glass on screen.
struct Overlay {
    hwnd: HWND,
    dc: HDC,
    bitmap: Option<(HBITMAP, HGDIOBJ)>,
    bits: *mut u8,
    size: (usize, usize),
    /// Where the window's top-left corner is, in screen pixels, and its size.
    origin: (i32, i32),
    extent: (i32, i32),
    /// What it is showing, and whether that picture is whole (not cut off at
    /// the edge of the screens), which is what allows it to be moved about
    /// instead of drawn again.
    scene: Option<GlowScene>,
    whole: bool,
    /// The windows it belongs directly above.
    above: Vec<HWND>,
    visible: bool,
    /// How often it has been drawn, and how often merely moved.
    draws: u32,
    moves: u32,
}

impl Overlay {
    fn new(instance: HINSTANCE) -> Option<Overlay> {
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("CoalesceOverlay"),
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
                    crate::log!("could not create an overlay window: {e}");
                    return None;
                }
            };
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                crate::log!("could not create a drawing context for an overlay");
                let _ = DestroyWindow(hwnd);
                return None;
            }
            Some(Overlay {
                hwnd,
                dc,
                bitmap: None,
                bits: std::ptr::null_mut(),
                size: (0, 0),
                origin: (0, 0),
                extent: (0, 0),
                scene: None,
                whole: false,
                above: Vec::new(),
                visible: false,
                draws: 0,
                moves: 0,
            })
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

    /// Put the scene on screen, above the highest of `above`.
    fn show(&mut self, scene: &GlowScene, above: &[HWND]) {
        let clip = wm::virtual_screen();
        let on_screen = glow::bounds(scene)
            .is_some_and(|b| b.x >= clip.x && b.y >= clip.y && b.right() <= clip.right() && b.bottom() <= clip.bottom());

        // The same picture somewhere else only needs the window moved. That
        // is what makes a frame keep up with a group being dragged.
        let moved = match (&self.scene, self.whole && on_screen && self.visible) {
            (Some(prev), true) => prev.moved_to(scene).filter(|(dx, dy)| dx.fract() == 0.0 && dy.fract() == 0.0),
            _ => None,
        };
        if let Some((dx, dy)) = moved {
            if dx != 0.0 || dy != 0.0 {
                self.moves += 1;
                self.origin = (self.origin.0 + dx as i32, self.origin.1 + dy as i32);
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        None,
                        self.origin.0,
                        self.origin.1,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            self.scene = Some(scene.clone());
            self.place(above);
            return;
        }

        // One desktop unit is one physical pixel here. Sizes step in 64s so
        // the bitmap is reused from frame to frame while things are moving.
        let Some(plan) = Plan::aligned(scene, 1.0, Some(&clip), 64.0) else {
            self.hide();
            return;
        };
        if plan.width as f64 != plan.size.0 || plan.height as f64 != plan.size.1 {
            // Too big to draw at full size; this window cannot stretch a picture.
            self.hide();
            return;
        }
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
        let result = unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&dst),
                Some(&size),
                Some(self.dc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        };
        if let Err(e) = result {
            crate::log!("UpdateLayeredWindow failed: {e}");
            return;
        }
        self.draws += 1;
        self.origin = (dst.x, dst.y);
        self.extent = (size.cx, size.cy);
        self.whole = !plan.clipped;
        self.scene = Some(scene.clone());
        if scene.still {
            // Windows keeps its own copy of the picture. A frame that is
            // going to sit there unchanged does not need ours as well.
            self.release_bitmap();
        }
        self.place(above);
    }

    /// Show or hide the window to match the windows it belongs to, and keep
    /// it directly above them.
    fn place(&mut self, above: &[HWND]) {
        if self.above != above {
            self.above = above.to_vec();
        }
        // On another virtual desktop, minimized or hidden: the glass goes too.
        let showing = !self.above.is_empty() && self.above.iter().all(|h| wm::on_show(*h));
        if !showing {
            if self.visible {
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                self.visible = false;
            }
            return;
        }
        if !self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.visible = true;
        }
        // Checked every time the picture changes: cheap when nothing is out
        // of place, and it puts right anything that has shuffled the order.
        self.stack();
    }

    /// Sit directly above the highest of the windows this glass belongs to,
    /// and in the same band as it: always-on-top only if that window is.
    /// Glass that was always-on-top over an ordinary window would stay in
    /// front of every other ordinary window too.
    fn stack(&self) {
        let Some(top) = wm::highest(&self.above) else { return };
        let pinned = wm::is_topmost(top);
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        unsafe {
            if wm::is_topmost(self.hwnd) != pinned {
                let band = if pinned { HWND_TOPMOST } else { HWND_NOTOPMOST };
                let _ = SetWindowPos(self.hwnd, Some(band), 0, 0, 0, 0, flags);
            }
            let after = match GetWindow(top, GW_HWNDPREV).ok().filter(|p| !p.is_invalid()) {
                Some(prev) if prev == self.hwnd => return,
                // Directly behind whatever is directly in front of that window.
                Some(prev) if wm::is_topmost(prev) == pinned => prev,
                // Nothing of its own band is in front of it: go to the front
                // of the band.
                _ if pinned => HWND_TOPMOST,
                _ => HWND_TOP,
            };
            let result = SetWindowPos(self.hwnd, Some(after), 0, 0, 0, 0, flags);
            if super::tracing() {
                crate::log!(
                    "TRACE stack {:#x} above {:#x} (pinned {pinned}) after {:#x}: {result:?}; now in front of it:{}",
                    self.hwnd.0 as usize,
                    top.0 as usize,
                    after.0 as usize,
                    wm::in_front_of(top, 4)
                );
            }
        }
    }

    /// Look again at where this glass should be and whether it should show.
    fn refresh(&mut self) {
        if self.scene.is_none() {
            return;
        }
        let above = self.above.clone();
        self.place(&above);
    }

    fn hide(&mut self) {
        if self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
        self.scene = None;
        self.release_bitmap();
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

/// Every picture of glass on screen, by layer.
pub struct Glass {
    instance: HINSTANCE,
    layers: HashMap<u32, Overlay>,
    /// How many more times to look at the stacking order from the timer.
    /// Windows are raised by their own programs a moment after being asked,
    /// so the order has to be checked again once that has happened.
    again: u8,
}

impl Glass {
    pub fn new(instance: HINSTANCE) -> Glass {
        unsafe {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(overlay_proc),
                hInstance: instance,
                lpszClassName: w!("CoalesceOverlay"),
                ..Default::default()
            };
            RegisterClassExW(&wc);
        }
        Glass { instance, layers: HashMap::new(), again: 0 }
    }

    pub fn show(&mut self, layer: u32, scene: &GlowScene, above: &[WinId]) {
        if !self.layers.contains_key(&layer) {
            match Overlay::new(self.instance) {
                Some(o) => {
                    self.layers.insert(layer, o);
                }
                None => return,
            }
        }
        let above: Vec<HWND> = above.iter().map(|id| hwnd_of(*id)).collect();
        if let Some(o) = self.layers.get_mut(&layer) {
            o.show(scene, &above);
        }
    }

    /// Take a layer down. Layer 0 comes and goes with every drag, so its
    /// window is kept; a group's window goes when the group does.
    pub fn hide(&mut self, layer: u32) {
        if layer == 0 {
            if let Some(o) = self.layers.get_mut(&layer) {
                o.hide();
            }
        } else {
            self.layers.remove(&layer);
        }
    }

    /// Check every picture's place in the stacking order and whether it
    /// should be showing at all.
    pub fn restack(&mut self) {
        for o in self.layers.values_mut() {
            o.refresh();
        }
    }

    /// As [`Glass::restack`], and again shortly, from the timer.
    pub fn restack_soon(&mut self) {
        self.restack();
        self.again = 3;
    }

    pub fn on_timer(&mut self) {
        if self.again > 0 {
            self.again -= 1;
            self.restack();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.layers.values().all(|o| o.scene.is_none())
    }

    /// The window a layer is drawn on, while it is showing.
    pub fn window_of(&self, layer: u32) -> Option<HWND> {
        self.layers.get(&layer).filter(|o| o.visible).map(|o| o.hwnd)
    }

    /// For the self-test: is this layer on screen, and is it directly above
    /// `hwnd` in the stacking order?
    pub fn directly_above(&self, layer: u32, hwnd: HWND) -> Option<bool> {
        let o = self.layers.get(&layer)?;
        if !o.visible {
            return None;
        }
        Some(unsafe { GetWindow(hwnd, GW_HWNDPREV) }.is_ok_and(|prev| prev == o.hwnd))
    }

    /// For the self-test: is this layer on screen, and does its window take
    /// in everything its picture is meant to cover?
    pub fn covers(&self, layer: u32) -> Option<bool> {
        let o = self.layers.get(&layer)?;
        if !o.visible {
            return None;
        }
        let want = glow::bounds(o.scene.as_ref()?)?.intersect(&wm::virtual_screen())?;
        let have = wm::outer(o.hwnd)?;
        // Where the engine put it and where Windows says it is must agree.
        let agrees = (have.x - o.origin.0 as f64).abs() < 1.0 && (have.w - o.extent.0 as f64).abs() < 1.0;
        Some(
            agrees
                && have.x <= want.x
                && have.y <= want.y
                && have.right() >= want.right()
                && have.bottom() >= want.bottom(),
        )
    }

    /// For the self-test: how often a layer was drawn, and how often moved
    /// without being drawn again.
    pub fn counts(&self, layer: u32) -> (u32, u32) {
        self.layers.get(&layer).map(|o| (o.draws, o.moves)).unwrap_or((0, 0))
    }
}

//! The strips that lie in the gaps between grouped windows and take the
//! mouse there. They cannot be seen. Dragging one moves the seam; clicking
//! one breaks it. Without them a click in a gap would land on whatever
//! happens to be behind the group.

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindow, GetWindowLongPtrW, LoadCursorW,
    RegisterClassExW, SetCursor, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos,
    GWLP_USERDATA, GW_HWNDPREV, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IDC_SIZENS, IDC_SIZEWE,
    LWA_ALPHA, MA_NOACTIVATE, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SWP_SHOWWINDOW, WM_CAPTURECHANGED, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_SETCURSOR, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_POPUP,
};

use super::wm;
use crate::engine::Seam;
use crate::geom::{Axis, Rect};

/// A seam is never thinner than this to the mouse, in design pixels.
const MIN_GRIP: f64 = 8.0;

unsafe extern "system" fn seam_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_SETCURSOR => {
                let across = GetWindowLongPtrW(hwnd, GWLP_USERDATA) == 0;
                if let Ok(c) = LoadCursorW(None, if across { IDC_SIZEWE } else { IDC_SIZENS }) {
                    SetCursor(Some(c));
                }
                return LRESULT(1);
            }
            WM_LBUTTONDOWN => {
                SetCapture(hwnd);
                super::with_app(|app| app.seam_press(hwnd));
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                super::with_app(|app| app.seam_move());
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                super::with_app(|app| app.seam_release(true));
                let _ = ReleaseCapture();
                return LRESULT(0);
            }
            WM_CAPTURECHANGED => {
                // Taken from us part of the way: keep the size, break nothing.
                super::with_app(|app| app.seam_release(false));
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

struct Strip {
    hwnd: HWND,
    seam: Option<Seam>,
    rect: Rect,
    visible: bool,
}

pub struct Seams {
    instance: HINSTANCE,
    strips: Vec<Strip>,
}

impl Seams {
    pub fn new(instance: HINSTANCE) -> Seams {
        unsafe {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(seam_proc),
                hInstance: instance,
                lpszClassName: w!("CoalesceSeam"),
                ..Default::default()
            };
            RegisterClassExW(&wc);
        }
        Seams { instance, strips: Vec::new() }
    }

    fn create(&self) -> Option<Strip> {
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("CoalesceSeam"),
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(self.instance),
                None,
            )
            .map_err(|e| crate::log!("could not create a seam window: {e}"))
            .ok()?;
            // As close to clear as it can be and still be hit by the mouse.
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA);
            Some(Strip { hwnd, seam: None, rect: Rect::default(), visible: false })
        }
    }

    /// Lay a strip along each of these seams. `over` is, for each, the window
    /// it has to be in front of (the group's glass, or its frontmost member),
    /// or nothing if the group is not on show.
    pub fn sync(&mut self, seams: &[(Seam, Option<HWND>)], scale: impl Fn(&Rect) -> f64) {
        while self.strips.len() < seams.len() {
            match self.create() {
                Some(s) => self.strips.push(s),
                None => return,
            }
        }
        let ours: Vec<HWND> = self.strips.iter().map(|s| s.hwnd).collect();
        for (i, strip) in self.strips.iter_mut().enumerate() {
            let want = seams.get(i).and_then(|(s, over)| over.map(|o| (*s, o)));
            let Some((seam, over)) = want else {
                strip.seam = None;
                if strip.visible {
                    strip.visible = false;
                    let flags = SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
                    unsafe {
                        let _ = SetWindowPos(strip.hwnd, None, 0, 0, 0, 0, flags);
                    }
                }
                continue;
            };
            let axis = seam.side.axis();
            let grow = (MIN_GRIP * scale(&seam.rect) - seam.rect.extent(axis)).max(0.0) / 2.0;
            let rect = seam
                .rect
                .with_span(axis, seam.rect.start(axis) - grow, seam.rect.extent(axis) + 2.0 * grow)
                .round();
            strip.seam = Some(seam);
            unsafe {
                if !strip.visible || strip.rect != rect {
                    SetWindowLongPtrW(strip.hwnd, GWLP_USERDATA, (axis == Axis::V) as isize);
                    let _ = SetWindowPos(
                        strip.hwnd,
                        None,
                        rect.x as i32,
                        rect.y as i32,
                        rect.w as i32,
                        rect.h as i32,
                        SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    strip.visible = true;
                    strip.rect = rect;
                }
                stack(strip.hwnd, over, &ours);
            }
        }
    }

    pub fn seam_of(&self, hwnd: HWND) -> Option<Seam> {
        self.strips.iter().find(|s| s.hwnd == hwnd).and_then(|s| s.seam)
    }

    /// For the self-test: how many strips are out.
    pub fn showing(&self) -> usize {
        self.strips.iter().filter(|s| s.visible).count()
    }
}

/// Put a strip directly in front of `over`, give or take our other strips.
unsafe fn stack(hwnd: HWND, over: HWND, ours: &[HWND]) {
    unsafe {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        let pinned = wm::is_topmost(over);
        if wm::is_topmost(hwnd) != pinned {
            let _ = SetWindowPos(hwnd, Some(if pinned { HWND_TOPMOST } else { HWND_NOTOPMOST }), 0, 0, 0, 0, flags);
        }
        let mut at = over;
        loop {
            match GetWindow(at, GW_HWNDPREV).ok().filter(|p| !p.is_invalid()) {
                Some(prev) if prev == hwnd => return,
                Some(prev) if ours.contains(&prev) => at = prev,
                Some(prev) if wm::is_topmost(prev) == pinned => {
                    let _ = SetWindowPos(hwnd, Some(prev), 0, 0, 0, 0, flags);
                    return;
                }
                _ => {
                    let _ = SetWindowPos(hwnd, Some(if pinned { HWND_TOPMOST } else { HWND_TOP }), 0, 0, 0, 0, flags);
                    return;
                }
            }
        }
    }
}

impl Drop for Seams {
    fn drop(&mut self) {
        for s in &self.strips {
            unsafe {
                let _ = DestroyWindow(s.hwnd);
            }
        }
    }
}

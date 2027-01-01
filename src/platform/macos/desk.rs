//! What is on screen: the system's window list and the screens themselves.
//!
//! Two coordinate systems meet here. The window list and Accessibility
//! measure from the top-left of the primary display with y growing downward,
//! which is what the engine uses. AppKit measures from the bottom-left with y
//! growing upward, so anything from `NSScreen` is flipped on the way in.

use std::cell::RefCell;
use std::ffi::c_void;

use core_foundation::base::TCFType;
use core_foundation::dictionary::{CFDictionary, CFDictionaryGetValue, CFDictionaryRef};
use core_foundation::number::{CFNumber, CFNumberRef};
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::geometry::CGRect;
use core_graphics::window::{
    copy_window_info, kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer,
    kCGWindowListExcludeDesktopElements, kCGWindowListOptionIncludingWindow,
    kCGWindowListOptionOnScreenOnly, kCGWindowNumber, kCGWindowOwnerName, kCGWindowOwnerPID,
};
use objc2::MainThreadMarker;
use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSScreen};

use super::ax::AxCache;
use crate::engine::{Desktop, Mods};
use crate::geom::{Point, Rect};
use crate::layout::WinId;
use crate::snap::WindowInfo;

/// Processes whose layer-0 windows are system furniture, not app windows.
const SYSTEM_OWNERS: &[&str] =
    &["Dock", "Window Server", "WindowManager", "Control Center", "Notification Center", "Spotlight"];

#[derive(Clone, Copy, Debug)]
pub struct Listed {
    pub id: u32,
    pub pid: i32,
    pub rect: Rect,
}

unsafe fn value(dict: CFDictionaryRef, key: CFStringRef) -> *const c_void {
    unsafe { CFDictionaryGetValue(dict, key as *const c_void) }
}

unsafe fn number(dict: CFDictionaryRef, key: CFStringRef) -> Option<f64> {
    let v = unsafe { value(dict, key) };
    if v.is_null() {
        return None;
    }
    unsafe { CFNumber::wrap_under_get_rule(v as CFNumberRef) }.to_f64()
}

unsafe fn rect(dict: CFDictionaryRef, key: CFStringRef) -> Option<Rect> {
    let v = unsafe { value(dict, key) };
    if v.is_null() {
        return None;
    }
    let bounds: CFDictionary = unsafe { CFDictionary::wrap_under_get_rule(v as CFDictionaryRef) };
    let r: CGRect = CGRect::from_dict_representation(&bounds)?;
    Some(Rect::new(r.origin.x, r.origin.y, r.size.width, r.size.height))
}

unsafe fn string(dict: CFDictionaryRef, key: CFStringRef) -> Option<String> {
    let v = unsafe { value(dict, key) };
    if v.is_null() {
        return None;
    }
    Some(unsafe { CFString::wrap_under_get_rule(v as CFStringRef) }.to_string())
}

unsafe fn listed(dict: CFDictionaryRef) -> Option<Listed> {
    unsafe {
        // Layer 0 is where ordinary windows live; menus, the Dock and
        // overlays are on other layers.
        if number(dict, kCGWindowLayer)? != 0.0 {
            return None;
        }
        if number(dict, kCGWindowAlpha).is_some_and(|a| a <= 0.01) {
            return None;
        }
        Some(Listed {
            id: number(dict, kCGWindowNumber)? as u32,
            pid: number(dict, kCGWindowOwnerPID)? as i32,
            rect: rect(dict, kCGWindowBounds)?,
        })
    }
}

/// Ordinary windows on screen right now, front to back.
pub fn list_windows(own_pid: i32) -> Vec<Listed> {
    let options = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
    let Some(array) = copy_window_info(options, kCGNullWindowID) else { return Vec::new() };
    let mut out = Vec::with_capacity(array.len() as usize);
    for item in array.iter() {
        let dict = *item as CFDictionaryRef;
        if dict.is_null() {
            continue;
        }
        let Some(w) = (unsafe { listed(dict) }) else { continue };
        if w.pid == own_pid || w.rect.w < 120.0 || w.rect.h < 80.0 {
            continue;
        }
        let system = unsafe { string(dict, kCGWindowOwnerName) }
            .is_some_and(|owner| SYSTEM_OWNERS.contains(&owner.as_str()));
        if !system {
            out.push(w);
        }
    }
    out
}

/// Every window on screen at the level ordinary windows live at, front to
/// back and with nothing left out, our own included. This is the stacking
/// order the glass has to find its place in.
pub fn stack(own_pid: i32, dragging: Option<u32>) -> super::overlay::Stack {
    let options = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
    let mut ids = Vec::new();
    let mut front = None;
    if let Some(array) = copy_window_info(options, kCGNullWindowID) {
        for item in array.iter() {
            let dict = *item as CFDictionaryRef;
            if dict.is_null() {
                continue;
            }
            let Some(w) = (unsafe { listed(dict) }) else { continue };
            ids.push((w.id, w.pid));
            let ordinary = w.pid != own_pid
                && w.rect.w >= 120.0
                && w.rect.h >= 80.0
                && !unsafe { string(dict, kCGWindowOwnerName) }
                    .is_some_and(|owner| SYSTEM_OWNERS.contains(&owner.as_str()));
            if ordinary && front.is_none() {
                front = Some(w.id);
            }
        }
    }
    super::overlay::Stack { ids, own_pid, front, dragging }
}

/// Where one window is right now, whether or not it is on screen.
pub fn window_rect(id: u32) -> Option<Rect> {
    let array = copy_window_info(kCGWindowListOptionIncludingWindow, id)?;
    let item = array.iter().next()?;
    let dict = *item as CFDictionaryRef;
    if dict.is_null() {
        return None;
    }
    unsafe { rect(dict, kCGWindowBounds) }
}

#[derive(Clone, Copy, Debug)]
pub struct Screen {
    pub frame: Rect,
    /// The frame minus the menu bar and the Dock.
    pub visible: Rect,
    pub scale: f64,
}

#[derive(Clone, Debug, Default)]
pub struct Screens {
    /// Height of the primary display, the hinge of the coordinate flip.
    pub primary_height: f64,
    pub list: Vec<Screen>,
}

impl Screens {
    pub fn read(mtm: MainThreadMarker) -> Screens {
        let screens = NSScreen::screens(mtm);
        let mut list = Vec::new();
        let mut primary_height = 0.0;
        for (i, screen) in screens.iter().enumerate() {
            let f = screen.frame();
            if i == 0 {
                // The first screen is always the one with the menu bar, at (0, 0).
                primary_height = f.size.height;
            }
            let v = screen.visibleFrame();
            let flip = |x: f64, y: f64, w: f64, h: f64| Rect::new(x, primary_height - (y + h), w, h);
            list.push(Screen {
                frame: flip(f.origin.x, f.origin.y, f.size.width, f.size.height),
                visible: flip(v.origin.x, v.origin.y, v.size.width, v.size.height),
                scale: screen.backingScaleFactor(),
            });
        }
        Screens { primary_height, list }
    }

    /// The screen that holds most of `r`.
    pub fn nearest(&self, r: &Rect) -> Option<&Screen> {
        let overlap = |s: &Screen| s.frame.intersect(r).map(|i| i.area()).unwrap_or(0.0);
        let best = self.list.iter().max_by(|a, b| overlap(a).total_cmp(&overlap(b)))?;
        if overlap(best) > 0.0 {
            return Some(best);
        }
        // Off every screen: fall back to the closest by centre distance.
        let c = r.center();
        self.list.iter().min_by(|a, b| {
            let d = |s: &Screen| {
                let k = s.frame.center();
                (k.x - c.x).powi(2) + (k.y - c.y).powi(2)
            };
            d(a).total_cmp(&d(b))
        })
    }

    /// The area covered by all screens together.
    pub fn bounds(&self) -> Rect {
        let mut it = self.list.iter().map(|s| s.frame);
        match it.next() {
            Some(first) => it.fold(first, |acc, r| acc.union(&r)),
            None => Rect::new(0.0, 0.0, 1440.0, 900.0),
        }
    }

    /// Turn an engine rectangle into AppKit's bottom-left coordinates.
    pub fn to_cocoa(&self, r: &Rect) -> (f64, f64, f64, f64) {
        (r.x, self.primary_height - (r.y + r.h), r.w, r.h)
    }
}

/// The mouse position in engine coordinates.
pub fn cursor(screens: &Screens) -> Point {
    let p = NSEvent::mouseLocation();
    Point::new(p.x, screens.primary_height - p.y)
}

pub fn mods() -> Mods {
    let flags = NSEvent::modifierFlags_class();
    Mods {
        detach: flags.contains(NSEventModifierFlags::Option),
        bypass: flags.contains(NSEventModifierFlags::Shift),
    }
}

/// The engine's view of the screen for the length of one event.
pub struct MacDesk<'a> {
    ax: &'a AxCache,
    screens: &'a Screens,
    own_pid: i32,
    cache: RefCell<Option<Vec<WindowInfo>>>,
}

impl<'a> MacDesk<'a> {
    pub fn new(ax: &'a AxCache, screens: &'a Screens, own_pid: i32) -> Self {
        Self { ax, screens, own_pid, cache: RefCell::new(None) }
    }
}

impl Desktop for MacDesk<'_> {
    fn windows(&self) -> Vec<WindowInfo> {
        if let Some(c) = self.cache.borrow().as_ref() {
            return c.clone();
        }
        let list: Vec<WindowInfo> = list_windows(self.own_pid)
            .into_iter()
            .map(|w| {
                self.ax.note(w.id, w.pid);
                WindowInfo { id: w.id as WinId, rect: w.rect }
            })
            .collect();
        *self.cache.borrow_mut() = Some(list.clone());
        list
    }

    fn can_manage(&self, id: WinId) -> bool {
        self.ax.can_manage(id as u32)
    }

    fn cursor(&self) -> Option<Point> {
        Some(cursor(self.screens))
    }

    fn work_area(&self, near: &Rect) -> Rect {
        self.screens.nearest(near).map(|s| s.visible).unwrap_or_else(|| self.screens.bounds())
    }

    fn scale(&self, _near: &Rect) -> f64 {
        // Engine units are already points on macOS.
        1.0
    }
}

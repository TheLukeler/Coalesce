//! The Accessibility API: the only sanctioned way on macOS to move, resize,
//! minimize or raise another application's windows.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use accessibility_sys::{
    kAXErrorSuccess, kAXTrustedCheckOptionPrompt, kAXValueTypeCGPoint, kAXValueTypeCGSize,
    AXError, AXIsProcessTrusted, AXIsProcessTrustedWithOptions, AXUIElementCopyAttributeValue,
    AXUIElementCreateApplication, AXUIElementCreateSystemWide, AXUIElementIsAttributeSettable,
    AXUIElementPerformAction, AXUIElementRef, AXUIElementSetAttributeValue,
    AXUIElementSetMessagingTimeout, AXValueCreate, AXValueGetValue, AXValueRef,
};
use core_foundation::array::{CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef};
use core_foundation::base::{CFGetTypeID, CFRelease, CFRetain, CFTypeRef, TCFType};
use core_foundation::boolean::{CFBoolean, CFBooleanGetTypeID, CFBooleanRef};
use core_foundation::number::CFBooleanGetValue;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::{CFString, CFStringGetTypeID, CFStringRef};
use core_graphics::geometry::{CGPoint, CGSize};

use crate::geom::Rect;

/// Returned when the element's window no longer exists.
const INVALID_ELEMENT: AXError = -25202;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    /// Private but long-standing: the window-server id behind an element.
    /// Every window manager on macOS relies on it to match Accessibility
    /// elements with the system's window list.
    fn _AXUIElementGetWindow(element: AXUIElementRef, out: *mut u32) -> AXError;
}

/// An owned Core Foundation object, released when dropped.
struct Owned(CFTypeRef);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

fn key(name: &'static str) -> CFString {
    CFString::from_static_string(name)
}

unsafe fn copy_value(element: AXUIElementRef, name: &'static str) -> Result<Owned, AXError> {
    let mut value: CFTypeRef = std::ptr::null();
    let err = unsafe { AXUIElementCopyAttributeValue(element, key(name).as_concrete_TypeRef(), &mut value) };
    if err == kAXErrorSuccess && !value.is_null() {
        Ok(Owned(value))
    } else {
        Err(err)
    }
}

unsafe fn bool_value(element: AXUIElementRef, name: &'static str) -> Option<bool> {
    let v = unsafe { copy_value(element, name) }.ok()?;
    unsafe {
        if CFGetTypeID(v.0) != CFBooleanGetTypeID() {
            return None;
        }
        Some(CFBooleanGetValue(v.0 as CFBooleanRef))
    }
}

unsafe fn string_value(element: AXUIElementRef, name: &'static str) -> Option<String> {
    let v = unsafe { copy_value(element, name) }.ok()?;
    unsafe {
        if CFGetTypeID(v.0) != CFStringGetTypeID() {
            return None;
        }
        Some(CFString::wrap_under_get_rule(v.0 as CFStringRef).to_string())
    }
}

unsafe fn set_bool(element: AXUIElementRef, name: &'static str, on: bool) -> bool {
    let value = if on { CFBoolean::true_value() } else { CFBoolean::false_value() };
    let err = unsafe { AXUIElementSetAttributeValue(element, key(name).as_concrete_TypeRef(), value.as_CFTypeRef()) };
    err == kAXErrorSuccess
}

unsafe fn settable(element: AXUIElementRef, name: &'static str) -> bool {
    let mut out: u8 = 0;
    let err = unsafe { AXUIElementIsAttributeSettable(element, key(name).as_concrete_TypeRef(), &mut out) };
    err == kAXErrorSuccess && out != 0
}

/// Has the user allowed this app under Privacy & Security > Accessibility?
/// With `prompt`, macOS adds the app to that list and shows its own dialog.
pub fn trusted(prompt: bool) -> bool {
    unsafe {
        if !prompt {
            return AXIsProcessTrusted();
        }
        let option = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
        let dict = CFDictionary::from_CFType_pairs(&[(option.as_CFType(), CFBoolean::true_value().as_CFType())]);
        AXIsProcessTrustedWithOptions(dict.as_concrete_TypeRef())
    }
}

/// Never wait long on an application that has stopped responding: a hung app
/// must not freeze window management for everything else.
pub fn set_global_timeout() {
    unsafe {
        let system = AXUIElementCreateSystemWide();
        if !system.is_null() {
            AXUIElementSetMessagingTimeout(system, 0.35);
            CFRelease(system as CFTypeRef);
        }
    }
}

/// One window of another application.
pub struct AxWindow {
    element: AXUIElementRef,
    pub pid: i32,
    /// Apps that set this animate every frame change, which makes following a
    /// drag look like wading through treacle. It is switched off around moves.
    enhanced: bool,
}

impl Drop for AxWindow {
    fn drop(&mut self) {
        unsafe { CFRelease(self.element as CFTypeRef) };
    }
}

impl AxWindow {
    /// Find the Accessibility element for window `wid` of process `pid`.
    pub fn find(pid: i32, wid: u32) -> Option<AxWindow> {
        unsafe {
            let app = AXUIElementCreateApplication(pid);
            if app.is_null() {
                return None;
            }
            let _app_owner = Owned(app as CFTypeRef);
            let windows = copy_value(app, "AXWindows").ok()?;
            let array = windows.0 as CFArrayRef;
            for i in 0..CFArrayGetCount(array) {
                let element = CFArrayGetValueAtIndex(array, i) as AXUIElementRef;
                if element.is_null() {
                    continue;
                }
                let mut id: u32 = 0;
                if _AXUIElementGetWindow(element, &mut id) == kAXErrorSuccess && id == wid {
                    CFRetain(element as CFTypeRef);
                    let enhanced = bool_value(app, "AXEnhancedUserInterface").unwrap_or(false);
                    return Some(AxWindow { element, pid, enhanced });
                }
            }
            None
        }
    }

    /// An ordinary document-style window that can be both moved and resized.
    pub fn is_standard(&self) -> bool {
        unsafe {
            string_value(self.element, "AXRole").as_deref() == Some("AXWindow")
                && string_value(self.element, "AXSubrole").as_deref() == Some("AXStandardWindow")
                && settable(self.element, "AXPosition")
                && settable(self.element, "AXSize")
        }
    }

    pub fn is_fullscreen(&self) -> bool {
        unsafe { bool_value(self.element, "AXFullScreen") == Some(true) }
    }

    /// For the self-test.
    pub fn set_fullscreen(&self, on: bool) {
        unsafe { set_bool(self.element, "AXFullScreen", on) };
    }

    pub fn is_minimized(&self) -> bool {
        unsafe { bool_value(self.element, "AXMinimized") == Some(true) }
    }

    /// False once the window has been closed.
    pub fn alive(&self) -> bool {
        unsafe { !matches!(copy_value(self.element, "AXRole"), Err(INVALID_ELEMENT)) }
    }

    pub fn frame(&self) -> Option<Rect> {
        unsafe {
            let pos = copy_value(self.element, "AXPosition").ok()?;
            let size = copy_value(self.element, "AXSize").ok()?;
            let mut p = CGPoint::new(0.0, 0.0);
            let mut s = CGSize::new(0.0, 0.0);
            let got_p = AXValueGetValue(pos.0 as AXValueRef, kAXValueTypeCGPoint, &mut p as *mut CGPoint as *mut c_void);
            let got_s = AXValueGetValue(size.0 as AXValueRef, kAXValueTypeCGSize, &mut s as *mut CGSize as *mut c_void);
            (got_p && got_s).then(|| Rect::new(p.x, p.y, s.width, s.height))
        }
    }

    unsafe fn set_position(&self, x: f64, y: f64) -> bool {
        let p = CGPoint::new(x, y);
        unsafe {
            let value = AXValueCreate(kAXValueTypeCGPoint, &p as *const CGPoint as *const c_void);
            if value.is_null() {
                return false;
            }
            let _owner = Owned(value as CFTypeRef);
            AXUIElementSetAttributeValue(self.element, key("AXPosition").as_concrete_TypeRef(), value as CFTypeRef)
                == kAXErrorSuccess
        }
    }

    unsafe fn set_size(&self, w: f64, h: f64) -> bool {
        let s = CGSize::new(w, h);
        unsafe {
            let value = AXValueCreate(kAXValueTypeCGSize, &s as *const CGSize as *const c_void);
            if value.is_null() {
                return false;
            }
            let _owner = Owned(value as CFTypeRef);
            AXUIElementSetAttributeValue(self.element, key("AXSize").as_concrete_TypeRef(), value as CFTypeRef)
                == kAXErrorSuccess
        }
    }

    /// Move and resize. With `settle` the size is applied on both sides of
    /// the move, because macOS will not let a window grow past a screen edge
    /// until it has been moved away from it.
    pub fn set_frame(&self, r: &Rect, settle: bool) -> bool {
        unsafe {
            let app = if self.enhanced { AXUIElementCreateApplication(self.pid) } else { std::ptr::null_mut() };
            if !app.is_null() {
                set_bool(app, "AXEnhancedUserInterface", false);
            }
            let mut ok = true;
            if settle {
                self.set_size(r.w, r.h);
            }
            ok &= self.set_position(r.x, r.y);
            ok &= self.set_size(r.w, r.h);
            if !app.is_null() {
                set_bool(app, "AXEnhancedUserInterface", true);
                CFRelease(app as CFTypeRef);
            }
            ok
        }
    }

    pub fn set_minimized(&self, on: bool) -> bool {
        unsafe { set_bool(self.element, "AXMinimized", on) }
    }

    /// Bring the window to the front without giving its app the keyboard.
    pub fn raise(&self) -> bool {
        unsafe { AXUIElementPerformAction(self.element, key("AXRaise").as_concrete_TypeRef()) == kAXErrorSuccess }
    }
}

struct Entry {
    window: Option<AxWindow>,
    standard: bool,
    /// When a failed lookup may be tried again.
    retry_at: Instant,
}

/// Accessibility elements are slow to look up, so each window's is kept.
#[derive(Default)]
pub struct AxCache {
    entries: RefCell<HashMap<u32, Entry>>,
    pids: RefCell<HashMap<u32, i32>>,
}

impl AxCache {
    /// Remember which process owns a window (from the system window list).
    pub fn note(&self, wid: u32, pid: i32) {
        self.pids.borrow_mut().insert(wid, pid);
    }

    pub fn forget(&self, wid: u32) {
        self.entries.borrow_mut().remove(&wid);
        self.pids.borrow_mut().remove(&wid);
    }

    /// Drop everything we know when the list has grown unreasonably.
    pub fn trim(&self) {
        if self.entries.borrow().len() > 300 {
            self.entries.borrow_mut().clear();
        }
        if self.pids.borrow().len() > 2000 {
            self.pids.borrow_mut().clear();
        }
    }

    fn ensure(&self, wid: u32) {
        let mut entries = self.entries.borrow_mut();
        if let Some(e) = entries.get(&wid) {
            if e.window.is_some() || Instant::now() < e.retry_at {
                return;
            }
        }
        let pid = self.pids.borrow().get(&wid).copied();
        let window = pid.and_then(|pid| AxWindow::find(pid, wid));
        let standard = window.as_ref().is_some_and(|w| w.is_standard());
        entries.insert(wid, Entry { window, standard, retry_at: Instant::now() + Duration::from_secs(2) });
    }

    /// Run `f` with the window's element, looking it up if needed.
    pub fn with<R>(&self, wid: u32, f: impl FnOnce(&AxWindow) -> R) -> Option<R> {
        self.ensure(wid);
        let entries = self.entries.borrow();
        entries.get(&wid).and_then(|e| e.window.as_ref()).map(f)
    }

    /// Is this a normal window we are able to move and resize?
    pub fn standard(&self, wid: u32) -> bool {
        self.ensure(wid);
        self.entries.borrow().get(&wid).is_some_and(|e| e.standard)
    }

    /// Can this window join a group right now?
    pub fn can_manage(&self, wid: u32) -> bool {
        self.standard(wid) && self.with(wid, |w| !w.is_fullscreen() && !w.is_minimized()).unwrap_or(false)
    }
}

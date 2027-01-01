//! Finding, measuring and moving other applications' windows.

use std::cell::RefCell;
use std::collections::HashMap;

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromRect, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_MENU, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetCursorPos, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed, SetWindowPos,
    SetWindowPlacement, ShowWindow, ShowWindowAsync, WINDOWPLACEMENT, GWL_EXSTYLE, GWL_STYLE, GW_OWNER, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_MINIMIZE, SW_RESTORE, SW_SHOWNOACTIVATE, WS_CHILD,
    WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_THICKFRAME,
};

use crate::engine::{Desktop, Mods};
use crate::geom::{Point, Rect};
use crate::layout::WinId;
use crate::snap::WindowInfo;

pub fn id_of(hwnd: HWND) -> WinId {
    hwnd.0 as usize as WinId
}

pub fn hwnd_of(id: WinId) -> HWND {
    HWND(id as usize as *mut core::ffi::c_void)
}

fn to_rect(r: &RECT) -> Rect {
    Rect::new(r.left as f64, r.top as f64, (r.right - r.left) as f64, (r.bottom - r.top) as f64)
}

fn to_win(r: &Rect) -> RECT {
    RECT {
        left: r.x.round() as i32,
        top: r.y.round() as i32,
        right: r.right().round() as i32,
        bottom: r.bottom().round() as i32,
    }
}

fn outer_rect(hwnd: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r).ok()? };
    Some(r)
}

/// The window as the eye sees it. `GetWindowRect` includes invisible resize
/// borders on Windows 10 and 11, so ask the compositor instead.
fn visible_win_rect(hwnd: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut core::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        )
    };
    match ok {
        Ok(()) if r.right > r.left && r.bottom > r.top => Some(r),
        _ => outer_rect(hwnd),
    }
}

pub fn visible_rect(hwnd: HWND) -> Option<Rect> {
    visible_win_rect(hwnd).map(|r| to_rect(&r))
}

/// The window's whole rectangle as Windows reports it.
pub fn outer(hwnd: HWND) -> Option<Rect> {
    outer_rect(hwnd).map(|r| to_rect(&r))
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    ok.is_ok() && cloaked != 0
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn styles(hwnd: HWND) -> (u32, u32) {
    unsafe {
        (GetWindowLongPtrW(hwnd, GWL_STYLE) as u32, GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32)
    }
}

const SHELL_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Windows.UI.Core.CoreWindow",
    "XamlExplorerHostIslandWindow",
    "MultitaskingViewFrame",
    "TaskListThumbnailWnd",
    "ForegroundStaging",
    "Shell_InputSwitchTopLevelWindow",
    "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland",
];

fn monitor_info(r: &RECT) -> Option<(HMONITOR, MONITORINFO)> {
    unsafe {
        let mon = MonitorFromRect(r, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(mon, &mut info).as_bool().then_some((mon, info))
    }
}

/// An ordinary application window that is on screen right now. These are the
/// windows that can cover one another, whether or not we may move them.
pub fn is_ordinary(hwnd: HWND, own_pid: u32) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == own_pid {
            return false;
        }
    }
    let (style, ex) = styles(hwnd);
    if style & WS_CHILD.0 != 0 || ex & WS_EX_NOACTIVATE.0 != 0 {
        return false;
    }
    let app_window = ex & WS_EX_APPWINDOW.0 != 0;
    if ex & WS_EX_TOOLWINDOW.0 != 0 && !app_window {
        return false;
    }
    let owned = unsafe { GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.is_invalid()) };
    if owned && !app_window {
        return false;
    }
    if is_cloaked(hwnd) {
        return false;
    }
    let class = class_name(hwnd);
    if SHELL_CLASSES.contains(&class.as_str()) {
        return false;
    }
    match visible_win_rect(hwnd) {
        Some(r) => r.right - r.left >= 120 && r.bottom - r.top >= 80,
        None => false,
    }
}

/// Does this window fill its whole screen (a game, a video, a slideshow)?
pub fn is_fullscreen(hwnd: HWND) -> bool {
    let Some(r) = visible_win_rect(hwnd) else { return false };
    let Some((_, info)) = monitor_info(&r) else { return false };
    let m = info.rcMonitor;
    r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
}

pub fn is_maximized(hwnd: HWND) -> bool {
    unsafe { IsZoomed(hwnd).as_bool() }
}

pub fn is_minimized(hwnd: HWND) -> bool {
    unsafe { IsIconic(hwnd).as_bool() }
}

pub fn exists(hwnd: HWND) -> bool {
    unsafe { IsWindow(Some(hwnd)).as_bool() }
}

/// Still exists but has been hidden, as apps do when they close to the tray.
pub fn is_hidden(hwnd: HWND) -> bool {
    unsafe { !IsWindowVisible(hwnd).as_bool() }
}

/// Is this window actually on show: there, not minimized, not hidden, and
/// not away on another virtual desktop?
pub fn on_show(hwnd: HWND) -> bool {
    exists(hwnd) && unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() } && !is_cloaked(hwnd)
}

/// Is this window set to stay in front of ordinary windows?
pub fn is_topmost(hwnd: HWND) -> bool {
    styles(hwnd).1 & WS_EX_TOPMOST.0 != 0
}

/// For diagnostics: the windows in front of this one, nearest first, with
/// their class and whether each is always-on-top and visible.
pub fn in_front_of(hwnd: HWND, limit: usize) -> String {
    use windows::Win32::UI::WindowsAndMessaging::GW_HWNDPREV;
    let mut out = String::new();
    let mut at = hwnd;
    for _ in 0..limit {
        let Ok(prev) = (unsafe { GetWindow(at, GW_HWNDPREV) }) else { break };
        if prev.is_invalid() {
            break;
        }
        let visible = unsafe { IsWindowVisible(prev).as_bool() };
        out.push_str(&format!(
            " <{:#x} {}{}{}>",
            prev.0 as usize,
            class_name(prev),
            if is_topmost(prev) { " pinned" } else { "" },
            if visible { "" } else { " hidden" }
        ));
        at = prev;
    }
    out
}

/// Whichever of these windows is frontmost.
pub fn highest(list: &[HWND]) -> Option<HWND> {
    match list {
        [] => None,
        [only] => Some(*only),
        _ => top_level().into_iter().find(|h| list.contains(h)),
    }
}

thread_local! {
    /// Whether each window lets us move it. Windows run by an administrator
    /// refuse, and asking is not free, so remember the answer.
    static MOVABLE: RefCell<HashMap<isize, bool>> = RefCell::new(HashMap::new());
}

pub fn forget(hwnd: HWND) {
    MOVABLE.with(|m| m.borrow_mut().remove(&(hwnd.0 as isize)));
}

/// Can this window join a group right now? It must be movable and sitting at
/// an ordinary size, not maximized, minimized or full screen.
pub fn can_manage(hwnd: HWND) -> bool {
    !is_maximized(hwnd) && !is_minimized(hwnd) && !is_fullscreen(hwnd) && can_move(hwnd)
}

/// Is this a resizable window that lets us move it?
pub fn can_move(hwnd: HWND) -> bool {
    let (style, _) = styles(hwnd);
    if style & WS_THICKFRAME.0 == 0 {
        return false;
    }
    let key = hwnd.0 as isize;
    if let Some(known) = MOVABLE.with(|m| m.borrow().get(&key).copied()) {
        return known;
    }
    // A request that changes nothing still fails for windows we may not touch.
    let allowed = unsafe {
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        )
        .is_ok()
    };
    if !allowed {
        crate::log!("window {key:#x} ({}) cannot be moved; probably running as administrator", class_name(hwnd));
    }
    MOVABLE.with(|m| m.borrow_mut().insert(key, allowed));
    allowed
}

/// Take a window out of the maximized state straight to `rect`, rather than
/// by way of whatever size it had before it was maximized.
pub fn unmaximize(hwnd: HWND, rect: &Rect) {
    let mut place = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    // Placements count from the corner of the main screen's work area. The
    // frame is put exactly right straight afterwards by `set_frame`.
    let origin = monitor_info(&RECT { left: 0, top: 0, right: 1, bottom: 1 })
        .map(|(_, i)| (i.rcWork.left - i.rcMonitor.left, i.rcWork.top - i.rcMonitor.top))
        .unwrap_or((0, 0));
    let want = to_win(rect);
    place.showCmd = SW_SHOWNOACTIVATE.0 as u32;
    place.rcNormalPosition = RECT {
        left: want.left - origin.0,
        top: want.top - origin.1,
        right: want.right - origin.0,
        bottom: want.bottom - origin.1,
    };
    if let Err(e) = unsafe { SetWindowPlacement(hwnd, &place) } {
        crate::log!("could not take {:#x} out of the maximized state: {e}", hwnd.0 as isize);
    }
    if is_maximized(hwnd) {
        // Asked politely it stayed as it was. This may also give it the
        // keyboard, which is why it is not the first choice.
        crate::log!("window {:#x} is still maximized; restoring it", hwnd.0 as isize);
        let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
    }
}

/// Put the visible frame of a window exactly at `rect`.
pub fn set_frame(hwnd: HWND, rect: &Rect) {
    if is_maximized(hwnd) || is_minimized(hwnd) {
        return;
    }
    let (Some(outer), Some(vis)) = (outer_rect(hwnd), visible_win_rect(hwnd)) else { return };
    // Invisible borders around the visible frame.
    let l = (vis.left - outer.left).clamp(0, 32);
    let t = (vis.top - outer.top).clamp(0, 32);
    let r = (outer.right - vis.right).clamp(0, 32);
    let b = (outer.bottom - vis.bottom).clamp(0, 32);
    let want = to_win(rect);
    let result = unsafe {
        SetWindowPos(
            hwnd,
            None,
            want.left - l,
            want.top - t,
            (want.right - want.left) + l + r,
            (want.bottom - want.top) + t + b,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        )
    };
    if let Err(e) = result {
        crate::log!("SetWindowPos failed for {:#x}: {e}", hwnd.0 as isize);
        MOVABLE.with(|m| m.borrow_mut().insert(hwnd.0 as isize, false));
    }
}

pub fn minimize(hwnd: HWND) {
    unsafe {
        let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
    }
}

pub fn restore(hwnd: HWND) {
    unsafe {
        let _ = ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
    }
}

/// Stack `ids` directly behind `leader`, in order, without activating them.
pub fn raise_behind(ids: &[WinId], leader: HWND) {
    let (_, ex) = styles(leader);
    if ex & WS_EX_TOPMOST.0 != 0 {
        // Inserting after an always-on-top window would make these topmost too.
        return;
    }
    let mut after = leader;
    for &id in ids {
        let hwnd = hwnd_of(id);
        if !exists(hwnd) || is_minimized(hwnd) {
            continue;
        }
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(after),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            );
        }
        after = hwnd;
    }
}

pub fn cursor() -> Point {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    Point::new(p.x as f64, p.y as f64)
}

fn key_down(vk: u16) -> bool {
    unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

/// Is the primary mouse button held down right now?
pub fn primary_button_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_LBUTTON, VK_RBUTTON};
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON};
    // The key state is about the physical button; left-handed setups swap them.
    let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
    key_down(if swapped { VK_RBUTTON.0 } else { VK_LBUTTON.0 })
}

/// The top-level window in front, the one a click has just landed on.
pub fn foreground() -> Option<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetForegroundWindow, GA_ROOT};
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }
        let root = GetAncestor(hwnd, GA_ROOT);
        Some(if root.is_invalid() { hwnd } else { root })
    }
}

pub fn mods() -> Mods {
    Mods { detach: key_down(VK_MENU.0), bypass: key_down(VK_SHIFT.0) }
}

/// Bounds of the whole desktop across every monitor.
pub fn virtual_screen() -> Rect {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };
    unsafe {
        Rect::new(
            GetSystemMetrics(SM_XVIRTUALSCREEN) as f64,
            GetSystemMetrics(SM_YVIRTUALSCREEN) as f64,
            GetSystemMetrics(SM_CXVIRTUALSCREEN) as f64,
            GetSystemMetrics(SM_CYVIRTUALSCREEN) as f64,
        )
    }
}

unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let out = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    out.push(hwnd);
    BOOL(1)
}

/// Every top-level window, front to back.
fn top_level() -> Vec<HWND> {
    let mut all: Vec<HWND> = Vec::with_capacity(256);
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut all as *mut Vec<HWND> as isize));
    }
    all
}

/// The engine's view of the screen. Built fresh for each event so the window
/// list is read at most once per event.
pub struct WinDesk {
    own_pid: u32,
    cache: RefCell<Option<Vec<WindowInfo>>>,
}

impl WinDesk {
    pub fn new() -> Self {
        Self { own_pid: unsafe { GetCurrentProcessId() }, cache: RefCell::new(None) }
    }
}

impl Default for WinDesk {
    fn default() -> Self {
        Self::new()
    }
}

impl Desktop for WinDesk {
    fn windows(&self) -> Vec<WindowInfo> {
        if let Some(c) = self.cache.borrow().as_ref() {
            return c.clone();
        }
        let list: Vec<WindowInfo> = top_level()
            .into_iter()
            .filter(|&h| is_ordinary(h, self.own_pid))
            .filter_map(|h| visible_rect(h).map(|rect| WindowInfo { id: id_of(h), rect }))
            .collect();
        *self.cache.borrow_mut() = Some(list.clone());
        list
    }

    fn can_manage(&self, id: WinId) -> bool {
        can_manage(hwnd_of(id))
    }

    fn cursor(&self) -> Option<Point> {
        Some(cursor())
    }

    fn can_merge(&self, id: WinId) -> bool {
        let hwnd = hwnd_of(id);
        // A maximized window can measure as full screen when the taskbar
        // hides itself, but it still has a title bar to drop things on.
        !is_minimized(hwnd) && (is_maximized(hwnd) || !is_fullscreen(hwnd)) && can_move(hwnd)
    }

    fn is_maximized(&self, id: WinId) -> bool {
        is_maximized(hwnd_of(id))
    }

    fn edge_maximizes(&self) -> bool {
        super::snap::docks()
    }

    fn work_area(&self, near: &Rect) -> Rect {
        match monitor_info(&to_win(near)) {
            Some((_, info)) => to_rect(&info.rcWork),
            None => virtual_screen(),
        }
    }

    fn scale(&self, near: &Rect) -> f64 {
        let Some((mon, _)) = monitor_info(&to_win(near)) else { return 1.0 };
        let (mut x, mut y) = (96u32, 96u32);
        match unsafe { GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut x, &mut y) } {
            Ok(()) if x > 0 => x as f64 / 96.0,
            _ => 1.0,
        }
    }
}

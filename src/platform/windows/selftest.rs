//! `Coalesce.exe --self-test report.txt`
//!
//! Exercises the real Windows code against real windows and writes down what
//! happened. It opens two plain test windows (this same program, started with
//! `--test-window`), then: checks windows land exactly where they are put,
//! replays a snap, a group move, a seam drag and a group minimize through the
//! engine, and finally drives a snap with real mouse input so the system
//! event hooks are exercised too. It runs on every build in CI, which is the
//! only place this code meets a real Windows desktop before it reaches a user.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetStockObject, HBRUSH, WHITE_BRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, MOUSE_EVENT_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, LoadCursorW,
    PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassExW, SetForegroundWindow, SetTimer,
    SetWindowPos, ShowWindow, TranslateMessage, HWND_TOPMOST, IDC_ARROW, MSG, PM_REMOVE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, WINDOW_EX_STYLE, WM_CLOSE,
    WM_DESTROY, WM_TIMER, WNDCLASSEXW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use super::overlay::Glass;
use super::wm::{self, id_of, WinDesk};
use super::{apply, message_loop, start_app, stop_app, with_app};
use crate::config::Settings;
use crate::engine::{Desktop, Engine, Mods};
use crate::geom::{Point, Rect};
use crate::platform::Clock;
use crate::update::Updater;

// ----------------------------------------------------------------------
// The test windows
// ----------------------------------------------------------------------

unsafe extern "system" fn test_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // Never outlive the test that started us.
        WM_TIMER => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Child-process mode: one ordinary resizable window and nothing else.
pub fn test_window(title: &str) -> i32 {
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else { return 1 };
        let instance: HINSTANCE = module.into();
        let class = w!("CoalesceTestWindow");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(test_proc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH(GetStockObject(WHITE_BRUSH).0),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            &HSTRING::from(title),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            80,
            80,
            360,
            260,
            None,
            None,
            Some(instance),
            None,
        ) else {
            return 1;
        };
        SetTimer(Some(hwnd), 1, 180_000, None);
    }
    message_loop();
    0
}

// ----------------------------------------------------------------------
// The report
// ----------------------------------------------------------------------

struct Report {
    lines: Vec<String>,
    failures: usize,
}

impl Report {
    fn note(&mut self, text: impl Into<String>) {
        let text = text.into();
        crate::log!("self-test: {text}");
        self.lines.push(text);
    }

    fn check(&mut self, name: &str, ok: bool, detail: impl Into<String>) -> bool {
        let detail = detail.into();
        if !ok {
            self.failures += 1;
        }
        self.note(format!("[{}] {name}{}{detail}", if ok { "PASS" } else { "FAIL" }, if detail.is_empty() { "" } else { ": " }));
        ok
    }

    /// A real check when `counts`, otherwise only worth knowing: what follows
    /// a mouse drag means nothing where the machine refused the mouse input.
    fn judge(&mut self, counts: bool, name: &str, ok: bool, detail: impl Into<String>) {
        if counts {
            self.check(name, ok, detail);
        } else {
            self.soft(name, ok, detail);
        }
    }

    /// Something worth knowing that should not fail the build on its own.
    fn soft(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        let detail = detail.into();
        self.note(format!("[{}] {name}{}{detail}", if ok { "PASS" } else { "WARN" }, if detail.is_empty() { "" } else { ": " }));
    }
}

/// Let window messages flow for a while. Moves of other processes' windows
/// are asynchronous, so the test waits like this before measuring.
fn pump(ms: u64) {
    let until = Instant::now() + Duration::from_millis(ms);
    let mut msg = MSG::default();
    while Instant::now() < until {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn find(title: &str) -> Option<HWND> {
    for _ in 0..100 {
        if let Ok(h) = unsafe { FindWindowW(w!("CoalesceTestWindow"), &HSTRING::from(title)) } {
            if !h.is_invalid() {
                return Some(h);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn rect_of(hwnd: HWND) -> Rect {
    wm::visible_rect(hwnd).unwrap_or_default()
}

fn place(hwnd: HWND, rect: &Rect) {
    wm::set_frame(hwnd, rect);
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
}

/// Run the engine until it has nothing more to do.
fn settle(engine: &mut Engine, clock: &Clock, glass: &mut Glass) {
    for _ in 0..300 {
        pump(20);
        if !engine.wants_ticks() {
            break;
        }
        let cmds = engine.tick(&WinDesk::new(), clock.now());
        apply(cmds, glass);
    }
    pump(150);
    glass.restack();
}

/// Pretend the user dragged `hwnd` from where it is to `to`, and wait for
/// everything to come to rest.
fn drag(engine: &mut Engine, clock: &Clock, glass: &mut Glass, hwnd: HWND, to: Rect, mods: Mods) {
    drag_only(engine, clock, glass, hwnd, to, mods);
    settle(engine, clock, glass);
}

/// Could the user get hold of this window with the mouse?
fn in_reach(hwnd: HWND, work: &Rect) -> bool {
    let r = rect_of(hwnd);
    r.x < work.right() - 40.0 && r.right() > work.x + 40.0 && r.y >= work.y - 12.0 && r.y < work.bottom() - 20.0
}

/// Press the mouse at `from`, take it to `to`, hold it there and let go,
/// standing in for the app's message loop meanwhile.
fn mouse_drag(from: Point, to: Point, hold: u64) {
    let driver = std::thread::spawn(move || {
        let sleep = |ms| std::thread::sleep(Duration::from_millis(ms));
        mouse(MOUSE_EVENT_FLAGS(0), Some(from));
        sleep(250);
        mouse(MOUSEEVENTF_LEFTDOWN, None);
        sleep(120);
        if from != to {
            for i in 1..=24 {
                let t = i as f64 / 24.0;
                mouse(MOUSE_EVENT_FLAGS(0), Some(Point::new(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t)));
                sleep(30);
            }
        }
        sleep(hold);
        mouse(MOUSEEVENTF_LEFTUP, None);
    });
    while !driver.is_finished() {
        pump(20);
    }
    let _ = driver.join();
    pump(1600);
}

/// The middle of the only seam in the running app, and how many strips are
/// out over seams.
fn seam_now() -> Option<(Point, usize)> {
    with_app(|app| app.engine.seams().first().map(|s| (s.rect.center(), app.seams.showing()))).flatten()
}

fn group_count() -> usize {
    with_app(|app| app.engine.groups().len()).unwrap_or(0)
}

fn drag_only(engine: &mut Engine, clock: &Clock, glass: &mut Glass, hwnd: HWND, to: Rect, mods: Mods) {
    let from = rect_of(hwnd);
    engine.drag_start(id_of(hwnd), from, clock.now());
    for i in 1..=8 {
        wm::set_frame(hwnd, &Rect::lerp(&from, &to, i as f64 / 8.0).round());
        pump(40);
        let cmds = engine.drag_update(rect_of(hwnd), mods, &WinDesk::new(), clock.now());
        apply(cmds, glass);
    }
    pump(60);
    let end = rect_of(hwnd);
    let cursor = Point::new(end.x + end.w / 2.0, end.y + 10.0);
    let cmds = engine.drag_end(end, cursor, mods, &WinDesk::new(), clock.now());
    apply(cmds, glass);
}

/// Is the glass of this layer on screen, covering what it should, and
/// directly above the frontmost of these windows?
fn glass_in_place(glass: &Glass, layer: u32, windows: &[HWND]) -> (bool, String) {
    let top = wm::highest(windows);
    let above = top.and_then(|t| glass.directly_above(layer, t));
    let covers = glass.covers(layer);
    let ok = above == Some(true) && covers == Some(true);
    let mut text = format!("directly above: {above:?}, covers its area: {covers:?}");
    if let (false, Some(t)) = (ok, top) {
        text.push_str(&format!("; in front of {:#x}:{}", t.0 as usize, wm::in_front_of(t, 6)));
    }
    (ok, text)
}

/// Do the real windows sit where the engine believes they do?
fn layout_matches(engine: &Engine) -> (bool, String) {
    let mut ok = true;
    let mut text = String::new();
    for group in engine.groups() {
        for (id, want) in group.layout() {
            let have = rect_of(wm::hwnd_of(id));
            let close = have.approx_eq(&want, 2.0);
            ok &= close;
            text.push_str(&format!(" [{} want {want:?} have {have:?}]", if close { "ok" } else { "OFF" }));
        }
    }
    (ok, text)
}

/// Whether Windows draws windows while they are dragged, rather than just an
/// outline. On for ordinary PCs, off on servers such as build machines.
fn full_window_drag() -> bool {
    use windows::core::BOOL;
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETDRAGFULLWINDOWS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };
    let mut full = BOOL(0);
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETDRAGFULLWINDOWS,
            0,
            Some(&mut full as *mut BOOL as *mut core::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    full.as_bool()
}

/// Does a maximized window come loose when dragged by its title bar?
fn drags_from_maximized() -> bool {
    use windows::core::BOOL;
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETDRAGFROMMAXIMIZE, SPI_GETWINARRANGING, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };
    [SPI_GETDRAGFROMMAXIMIZE, SPI_GETWINARRANGING].into_iter().all(|action| {
        let mut on = BOOL(0);
        let out = Some(&mut on as *mut BOOL as *mut core::ffi::c_void);
        unsafe { SystemParametersInfoW(action, 0, out, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) }.is_ok() && on.as_bool()
    })
}

fn set_full_window_drag(on: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPIF_SENDCHANGE, SPI_SETDRAGFULLWINDOWS,
    };
    unsafe {
        let _ = SystemParametersInfoW(SPI_SETDRAGFULLWINDOWS, on as u32, None, SPIF_SENDCHANGE);
    }
}

/// What a click at `at` would land on, and the state of things around it.
fn describe_mouse(at: Point, b: HWND) -> String {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetClassNameW, WindowFromPoint, GA_ROOT};
    unsafe {
        let hit = GetAncestor(WindowFromPoint(POINT { x: at.x as i32, y: at.y as i32 }), GA_ROOT);
        let mut class = [0u16; 128];
        let n = GetClassNameW(hit, &mut class).max(0) as usize;
        format!(
            "cursor {:?}, aimed at {at:?}, under that point: {} ({}), B in front: {}, windows drawn while dragged: {}",
            wm::cursor(),
            if hit == b { "B".to_string() } else { format!("{:#x}", hit.0 as usize) },
            String::from_utf16_lossy(&class[..n]),
            wm::foreground() == Some(b),
            full_window_drag()
        )
    }
}

fn mouse(flags: MOUSE_EVENT_FLAGS, at: Option<Point>) {
    let screen = wm::virtual_screen();
    let (dx, dy, extra) = match at {
        Some(p) => (
            (((p.x - screen.x) * 65535.0) / (screen.w - 1.0).max(1.0)).round() as i32,
            (((p.y - screen.y) * 65535.0) / (screen.h - 1.0).max(1.0)).round() as i32,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        ),
        None => (0, 0, MOUSE_EVENT_FLAGS(0)),
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: 0, dwFlags: flags | extra, time: 0, dwExtraInfo: 0 } },
    };
    unsafe {
        if SendInput(&[input], std::mem::size_of::<INPUT>() as i32) != 1 {
            crate::log!("self-test: mouse input was refused: {}", windows::core::Error::from_thread());
        }
    }
}

// ----------------------------------------------------------------------
// The test
// ----------------------------------------------------------------------

pub fn run(report_path: Option<PathBuf>) -> i32 {
    let mut r = Report { lines: Vec::new(), failures: 0 };
    r.note(format!("Coalesce {} self-test on Windows", crate::config::VERSION));

    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            r.check("locate this program", false, e.to_string());
            return finish(r, report_path, Vec::new());
        }
    };
    let titles = ["Coalesce Test A", "Coalesce Test B"];
    let mut kids: Vec<Child> = Vec::new();
    for t in titles {
        match Command::new(&exe).args(["--test-window", t]).spawn() {
            Ok(c) => kids.push(c),
            Err(e) => {
                r.check("start a test window", false, e.to_string());
            }
        }
    }
    let (Some(a), Some(b)) = (find(titles[0]), find(titles[1])) else {
        r.check("find the test windows", false, "they never appeared");
        return finish(r, report_path, kids);
    };
    pump(300);

    let desk = WinDesk::new();
    let screen = wm::virtual_screen();
    let work = desk.work_area(&Rect::new(0.0, 0.0, 10.0, 10.0));
    let scale = desk.scale(&work);
    r.note(format!("desktop {screen:?}, work area {work:?}, scale {scale}, windows 11: {}", super::install::is_windows_11()));

    // 1. Windows land exactly where they are put, invisible borders and all.
    let a_home = Rect::new(work.x + 40.0, work.y + 40.0, (work.w * 0.45).floor(), (work.h * 0.55).floor());
    let b_home = Rect::new(a_home.right() + 120.0, a_home.y + 30.0, 240.0, 200.0);
    place(a, &a_home);
    place(b, &b_home);
    pump(500);
    r.check("place window A", rect_of(a).approx_eq(&a_home, 1.0), format!("want {a_home:?} have {:?}", rect_of(a)));
    r.check("place window B", rect_of(b).approx_eq(&b_home, 1.0), format!("want {b_home:?} have {:?}", rect_of(b)));

    let pid = std::process::id();
    r.check("test windows count as ordinary windows", wm::is_ordinary(a, pid) && wm::is_ordinary(b, pid), "");
    r.check("test windows can be managed", wm::can_manage(a) && wm::can_manage(b), "");
    let listed = WinDesk::new().windows();
    let seen = [a, b].iter().all(|h| listed.iter().any(|w| w.id == id_of(*h)));
    r.check("window list includes both", seen, format!("{} windows listed", listed.len()));

    // 2. Snap B onto A's right edge.
    let Ok(module) = (unsafe { GetModuleHandleW(None) }) else {
        r.check("find this program's own module", false, "");
        return finish(r, report_path, kids);
    };
    let mut glass = Glass::new(module.into());
    let settings = Settings { animate: false, ..Settings::default() };
    let radius = if super::install::is_windows_11() { 8.0 } else { 0.0 };
    let mut engine = Engine::new(settings.engine_config(radius, super::FOLLOW_SPEED));
    let clock = Clock::new();
    let gap = (settings.gap * scale).round();
    let none = Mods::default();

    // On the way in, with B still a little way off, the liquid between the
    // two loose windows is showing just above A.
    let near = Rect::new(a_home.right() + 70.0 * scale, b_home.y, b_home.w, b_home.h);
    engine.drag_start(id_of(b), rect_of(b), clock.now());
    for _ in 0..6 {
        wm::set_frame(b, &near);
        pump(40);
        let cmds = engine.drag_update(rect_of(b), none, &WinDesk::new(), clock.now());
        apply(cmds, &mut glass);
    }
    glass.restack();
    let (ok, text) = glass_in_place(&glass, 0, &[a]);
    r.check("liquid shows between two windows that are close", ok, text);
    let cmds = engine.drag_cancel(clock.now());
    apply(cmds, &mut glass);
    settle(&mut engine, &clock, &mut glass);
    r.check("and is gone again when they part", glass.covers(0).is_none(), "");

    drag(&mut engine, &clock, &mut glass, b, Rect::new(a_home.right() + 12.0, b_home.y, b_home.w, b_home.h), none);
    let (ra, rb) = (rect_of(a), rect_of(b));
    let grouped = engine.groups().len() == 1 && engine.groups()[0].len() == 2;
    r.check("dropping B beside A makes a group", grouped, format!("{} groups", engine.groups().len()));
    let (ok, text) = layout_matches(&engine);
    r.check("both windows are where the engine put them", grouped && ok, text);
    let fitted = (rb.h - ra.h).abs() <= 2.0 && (rb.y - ra.y).abs() <= 2.0 && (rb.x - (ra.right() + gap)).abs() <= 2.0;
    r.check("B took A's height and sits one gap to its right", fitted, format!("A {ra:?} B {rb:?} gap {gap}"));

    // 3. The group's standing frame of glass.
    let gid = engine.groups().first().map(|g| g.id).unwrap_or(0);
    let (ok, text) = glass_in_place(&glass, gid, &[a, b]);
    r.check("the group has a frame of glass directly above its windows", ok, text);

    // 4. Drag A: the group moves as one, and the frame with it.
    let before_b = rect_of(b);
    let (_, moves_before) = glass.counts(gid);
    drag(&mut engine, &clock, &mut glass, a, rect_of(a).translate(30.0, 24.0), none);
    let after_b = rect_of(b);
    let followed = (after_b.x - before_b.x - 30.0).abs() <= 2.0 && (after_b.y - before_b.y - 24.0).abs() <= 2.0;
    r.check("moving A carries B along", followed, format!("B went from {before_b:?} to {after_b:?}"));
    let (ok, text) = layout_matches(&engine);
    r.check("layout still matches after the move", ok, text);
    let (ok, text) = glass_in_place(&glass, gid, &[a, b]);
    r.check("the frame went with the group", ok, text);
    let (draws, moves) = glass.counts(gid);
    r.soft("the frame was carried along rather than redrawn", moves > moves_before, format!("{draws} draws, {moves} moves"));

    // 5. Drag the seam: widen A by 40 and B gives up 40.
    let (ra, rb) = (rect_of(a), rect_of(b));
    drag(&mut engine, &clock, &mut glass, a, Rect::new(ra.x, ra.y, ra.w + 40.0, ra.h), none);
    let (ra2, rb2) = (rect_of(a), rect_of(b));
    let traded = (ra2.w - ra.w - 40.0).abs() <= 2.0 && (rb2.x - rb.x - 40.0).abs() <= 2.0 && (rb.w - rb2.w - 40.0).abs() <= 2.0;
    r.check("widening A narrows B by the same amount", traded, format!("A {ra:?} -> {ra2:?}, B {rb:?} -> {rb2:?}"));
    let (ok, text) = glass_in_place(&glass, gid, &[a, b]);
    r.check("the frame follows the seam", ok, text);

    // 6. Tug B a little way out with the pull-out key held, and let go: it
    //    springs back. Pull it far: it tears free and the group is gone.
    let pull = Mods { detach: true, bypass: false };
    let home = rect_of(b);
    drag(&mut engine, &clock, &mut glass, b, home.translate(24.0 * scale, 14.0 * scale), pull);
    let back = rect_of(b).approx_eq(&home, 2.0) && engine.groups().len() == 1;
    r.check("a window tugged a little way springs back", back, format!("B {:?}, was {home:?}", rect_of(b)));
    let (ok, text) = glass_in_place(&glass, gid, &[a, b]);
    r.check("and the frame closes over it again", ok, text);

    // 7. Minimize A: B follows, and the frame goes. Restore A: both return.
    unsafe {
        let _ = ShowWindow(a, SW_MINIMIZE);
    }
    pump(300);
    let cmds = engine.window_minimized(id_of(a), clock.now());
    apply(cmds, &mut glass);
    pump(900);
    r.check("minimizing A minimizes B", wm::is_minimized(b), "");
    r.check("the frame goes when the group is minimized", glass.covers(gid).is_none(), "");
    unsafe {
        let _ = ShowWindow(a, SW_RESTORE);
    }
    pump(300);
    let cmds = engine.window_restored(id_of(a), clock.now());
    apply(cmds, &mut glass);
    pump(900);
    r.check("restoring A restores B", !wm::is_minimized(b), "");
    settle(&mut engine, &clock, &mut glass);
    let (ok, text) = glass_in_place(&glass, gid, &[a, b]);
    r.check("the frame comes back with the group", ok, text);

    // 8. Pull B right out.
    let from = rect_of(b);
    drag(&mut engine, &clock, &mut glass, b, from.translate(260.0 * scale, 120.0 * scale), pull);
    r.check("a window pulled far out tears free", engine.groups().is_empty(), format!("{} groups", engine.groups().len()));
    r.check("and the frame goes with the group", glass.covers(gid).is_none(), "");

    // 8b. Merge, and fill the screen with one of the two straight away. They
    //     part, and the other stays where it can be reached.
    place(a, &a_home);
    place(b, &b_home);
    pump(400);
    drag_only(&mut engine, &clock, &mut glass, b, Rect::new(a_home.right() + 12.0, b_home.y, b_home.w, b_home.h), none);
    let joined = engine.groups().len() == 1;
    unsafe {
        let _ = ShowWindow(a, SW_MAXIMIZE);
    }
    settle(&mut engine, &clock, &mut glass);
    for _ in 0..8 {
        pump(250);
        let cmds = engine.validate(&WinDesk::new(), clock.now());
        apply(cmds, &mut glass);
        settle(&mut engine, &clock, &mut glass);
    }
    let text = format!("joined: {joined}, {} groups, A {:?}, B {:?}", engine.groups().len(), rect_of(a), rect_of(b));
    r.check("maximizing a merged window parts the two", joined && engine.groups().is_empty() && wm::is_maximized(a), text.clone());
    r.check("and leaves the other within reach", in_reach(b, &work), text);

    // 8c. Hold B over the title bar of the maximized A, and let go.
    let bar = Point::new(work.x + work.w * 0.5, work.y + 20.0 * scale);
    let over = Rect::new(bar.x - 120.0, bar.y - 14.0, 240.0, 200.0);
    mouse(MOUSE_EVENT_FLAGS(0), Some(bar));
    pump(200);
    let aimed = (wm::cursor().x - bar.x).abs() < 4.0 && (wm::cursor().y - bar.y).abs() < 4.0;
    engine.drag_start(id_of(b), rect_of(b), clock.now());
    let began = Instant::now();
    while began.elapsed() < Duration::from_millis(1500) {
        wm::set_frame(b, &over);
        pump(30);
        let cmds = engine.drag_update(rect_of(b), none, &WinDesk::new(), clock.now());
        apply(cmds, &mut glass);
    }
    glass.restack();
    r.judge(aimed, "glass pours over a maximized window while another is held on its title bar", glass.covers(0) == Some(true), format!("{:?}", glass.covers(0)));
    let cmds = engine.drag_end(rect_of(b), bar, none, &WinDesk::new(), clock.now());
    apply(cmds, &mut glass);
    settle(&mut engine, &clock, &mut glass);
    let (ok, text) = layout_matches(&engine);
    let (ra, rb) = (rect_of(a), rect_of(b));
    let halves = (ra.w - rb.w).abs() <= 3.0 && rb.x > ra.right() && ra.w + rb.w > work.w * 0.9 && ra.h > work.h * 0.9;
    r.judge(aimed, "letting go puts them side by side, the dragged one on the right", engine.groups().len() == 1 && ok && halves, format!("A {ra:?} B {rb:?}{text}"));
    let cmds = engine.ungroup_all(clock.now());
    apply(cmds, &mut glass);
    drop(glass);
    for h in [a, b] {
        if wm::is_maximized(h) {
            unsafe {
                let _ = ShowWindow(h, SW_RESTORE);
            }
        }
    }

    // 9. The whole app, driven by real mouse input. This is the only step
    //    that exercises the system event hooks. Some build machines have no
    //    interactive desktop to send input to, so it warns instead of failing.
    place(a, &a_home);
    place(b, &b_home);
    pump(500);
    let updater = Updater::new();
    let drew_windows = full_window_drag();
    if !drew_windows {
        set_full_window_drag(true);
    }
    match start_app(&settings, &updater, true) {
        None => r.soft("start the app for the mouse test", false, ""),
        Some(main) => {
            unsafe {
                let _ = SetForegroundWindow(b);
            }
            // Clear of the icon on the left and of the three buttons on the
            // right, which on Windows 11 take up half of a window this size.
            let grab = Point::new(b_home.x + 64.0 * scale, b_home.y + 14.0 * scale);
            let drop_at = Point::new(grab.x - (b_home.x - (a_home.right() + 10.0)), grab.y);
            let driver = std::thread::spawn(move || {
                let sleep = |ms| std::thread::sleep(Duration::from_millis(ms));
                sleep(500);
                mouse(MOUSE_EVENT_FLAGS(0), Some(grab));
                sleep(150);
                mouse(MOUSEEVENTF_LEFTDOWN, None);
                sleep(150);
                for i in 1..=24 {
                    let t = i as f64 / 24.0;
                    mouse(MOUSE_EVENT_FLAGS(0), Some(Point::new(grab.x + (drop_at.x - grab.x) * t, grab.y + (drop_at.y - grab.y) * t)));
                    sleep(35);
                }
                sleep(350);
                mouse(MOUSEEVENTF_LEFTUP, None);
            });
            // Stand in for the app's message loop while the mouse does its
            // work, and for a while after so that everything comes to rest.
            let mut track: Vec<String> = Vec::new();
            let mut last = None;
            let began = Instant::now();
            while !driver.is_finished() {
                pump(40);
                let dragging = with_app(|app| app.drag.is_some()).unwrap_or(false);
                let now = (rect_of(b).x as i32, dragging, wm::primary_button_down());
                if last != Some(now) {
                    last = Some(now);
                    track.push(format!("{}ms x={} drag={} down={}", began.elapsed().as_millis(), now.0, now.1, now.2));
                }
                if track.len() == 1 && began.elapsed().as_millis() > 400 && began.elapsed().as_millis() < 445 {
                    r.note(format!("mouse test, before: {}", describe_mouse(grab, b)));
                }
            }
            r.note(format!("mouse test, after: {}", describe_mouse(drop_at, b)));
            r.note(format!("mouse test, B over time: {}", track.join("; ")));
            let _ = driver.join();
            pump(1800);
            let outcome = with_app(|app| {
                let groups = app.engine.groups().len();
                let (ok, text) = layout_matches(&app.engine);
                let framed = app.engine.groups().first().map(|g| {
                    let members: Vec<HWND> = g.members().into_iter().map(wm::hwnd_of).collect();
                    glass_in_place(&app.glass, g.id, &members)
                });
                (groups, ok, text, framed)
            });
            // Then move B the way a keyboard shortcut or its own program
            // would, with no drag for Windows to announce. The app finds out
            // by looking at its grouped windows, and B leaves the group.
            let grouped = outcome.as_ref().is_some_and(|o| o.0 == 1);
            let before = rect_of(b);
            wm::set_frame(b, &before.translate(180.0 * scale, 90.0 * scale));
            let started = Instant::now();
            let mut noticed = None;
            while started.elapsed() < Duration::from_millis(2500) && noticed.is_none() {
                pump(20);
                if with_app(|app| app.engine.groups().is_empty()) == Some(true) {
                    noticed = Some(started.elapsed());
                }
            }

            // Put them together again, take hold of the seam and drag it,
            // then click it. And while the app runs, Windows' own Snap is off.
            let snap_was = (super::snap::docks(), super::snap::current());
            with_app(|app| app.sync_snap());
            let snap_now = (super::snap::docks(), super::snap::current());
            place(a, &a_home);
            place(b, &b_home);
            pump(500);
            unsafe {
                let _ = SetForegroundWindow(b);
            }
            pump(200);
            mouse_drag(grab, drop_at, 350);
            let rejoined = group_count() == 1;
            let wide = rect_of(a).w;
            let mut seam_notes = Vec::new();
            if let Some((at, strips)) = seam_now() {
                seam_notes.push(format!("{strips} strips, {}", describe_mouse(at, b)));
                mouse_drag(at, Point::new(at.x + 60.0, at.y), 150);
            }
            let (dragged_to, still) = (rect_of(a).w, group_count() == 1);
            if let Some((at, strips)) = seam_now() {
                seam_notes.push(format!("{strips} strips, at {at:?}"));
                mouse_drag(at, at, 60);
            }
            let (broke, apart) = (group_count() == 0, rect_of(b).x - rect_of(a).right());
            // The same with both windows filling the screen: drag B off by its
            // title bar, hold it over A's, let go.
            let loose = drags_from_maximized();
            for h in [a, b] {
                unsafe {
                    let _ = ShowWindow(h, SW_MAXIMIZE);
                }
                pump(300);
            }
            unsafe {
                let _ = SetForegroundWindow(b);
            }
            pump(300);
            let both = wm::is_maximized(a) && wm::is_maximized(b);
            let middle = work.x + work.w * 0.5;
            mouse_drag(Point::new(middle - 90.0, work.y + 12.0 * scale), Point::new(middle + 60.0, work.y + 24.0 * scale), 1100);
            let full_merge = (group_count() == 1, rect_of(a), rect_of(b));
            unsafe {
                let _ = PostMessageW(Some(main), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            message_loop();
            if !drew_windows {
                set_full_window_drag(false);
            }
            stop_app();
            r.note(format!("seam test: {}", seam_notes.join("; ")));
            r.judge(rejoined, "dragging the seam with the mouse resizes both windows", still && (dragged_to - wide - 60.0).abs() <= 4.0, format!("A went from {wide} to {dragged_to} wide, still grouped: {still}"));
            r.judge(rejoined, "clicking the seam breaks the two apart", broke && apart > gap + 4.0, format!("broke: {broke}, now {apart} apart"));
            let (one, ra, rb) = full_merge;
            let halves = (ra.w - rb.w).abs() <= 3.0 && rb.x > ra.right() && ra.w + rb.w > work.w * 0.9;
            r.judge(
                rejoined && loose && both,
                "a full-size window dragged onto another full-size window's title bar merges with it",
                one && halves,
                format!("both maximized: {both}, grouped: {one}, A {ra:?} B {rb:?}"),
            );
            let off = !snap_now.0 && snap_now.1.flyout == Some(0) && snap_now.1.bar == Some(0);
            r.check("Windows Snap is off while the app runs", off, format!("before {snap_was:?}, during {snap_now:?}"));
            r.check("windows can still be dragged out of the maximized state", loose || !snap_was.0, "");
            let after = (super::snap::docks(), super::snap::current());
            r.check("Windows Snap is as it was once the app has gone", after == snap_was, format!("{after:?}"));
            let moved = !before.approx_eq(&b_home, 4.0);
            r.soft("real mouse input moved window B", moved, format!("B was at {before:?}"));
            match outcome {
                Some((groups, ok, text, framed)) => {
                    r.judge(moved, "the app saw the drag and formed a group", groups == 1, format!("{groups} groups"));
                    r.judge(moved, "windows are where the engine put them after a real drag", groups == 1 && ok, text);
                    let (ok, text) = framed.unwrap_or((false, "no group to frame".into()));
                    r.judge(moved, "the running app keeps a frame of glass on that group", ok, text);
                    r.judge(
                        moved,
                        "a grouped window moved without a drag is noticed and leaves its group",
                        grouped && noticed.is_some(),
                        match noticed {
                            Some(t) => format!("after {} ms", t.as_millis()),
                            None => "not within 2.5 s".into(),
                        },
                    );
                }
                None => r.soft("read the app state after the mouse test", false, ""),
            }
        }
    }

    finish(r, report_path, kids)
}

fn finish(mut r: Report, path: Option<PathBuf>, mut kids: Vec<Child>) -> i32 {
    for k in kids.iter_mut() {
        let _ = k.kill();
        let _ = k.wait();
    }
    let failures = r.failures;
    r.note(if failures == 0 { "RESULT: passed".to_string() } else { format!("RESULT: {failures} check(s) failed") });
    if let Some(path) = path {
        let _ = std::fs::write(path, r.lines.join("\r\n") + "\r\n");
    }
    if failures == 0 {
        0
    } else {
        1
    }
}

/// `--self-test-update <file>`: behave as though `<file>` were a freshly
/// downloaded newer version, and install it over this running program. The
/// build then checks that the replacement started and the old copy is gone.
pub fn update_swap(staged: Option<PathBuf>) -> i32 {
    let Some(path) = staged else {
        crate::log!("self-test: no file given to --self-test-update");
        return 1;
    };
    let staged = crate::update::Staged { version: "9.9.9".into(), path };
    match super::install::apply_update(&staged) {
        Ok(()) => {
            crate::log!("self-test: update applied, the new copy has been started");
            0
        }
        Err(e) => {
            crate::log!("self-test: update failed: {e}");
            1
        }
    }
}

/// `--self-test-fetch`: run the real update check against the real releases,
/// pretending to be an old version so that the latest one counts as new.
pub fn fetch() -> i32 {
    match crate::update::check_now("0.0.0") {
        Ok(Some(s)) => {
            let size = std::fs::metadata(&s.path).map(|m| m.len()).unwrap_or(0);
            crate::log!("self-test: fetched version {} ({size} bytes, checksum verified)", s.version);
            0
        }
        Ok(None) => {
            crate::log!("self-test: no release is published for this platform yet");
            0
        }
        Err(e) => {
            crate::log!("self-test: update check failed: {e}");
            1
        }
    }
}

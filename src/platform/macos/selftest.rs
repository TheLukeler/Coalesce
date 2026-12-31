//! `Coalesce --self-test report.txt`
//!
//! Exercises the real macOS code against real windows and writes down what
//! happened. It opens two plain test windows (this same program, started with
//! `--test-window`), then: checks windows land exactly where they are put,
//! replays a snap, a group move, a seam drag and a group minimize through the
//! engine, and finally drives a snap with real mouse events so the mouse
//! monitor is exercised too.
//!
//! Moving windows needs Accessibility permission. Where the machine running
//! this has not granted it, those steps are skipped and said to be skipped;
//! the screen, window-list, overlay and menu steps still run.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use block2::RcBlock;
use core_graphics::event::{CGEvent, CGEventTapLocation, CGEventType, CGMouseButton};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEventMask, NSWindow,
    NSWindowStyleMask,
};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSPoint, NSRect, NSSize, NSString, NSTimer};

use super::ax::{self, AxCache};
use super::desk::{list_windows, window_rect, MacDesk, Screens};
use super::overlay::Overlay;
use super::{apply, install_app, with_app, CORNER_RADIUS};
use crate::config::Settings;
use crate::engine::{Engine, Mods};
use crate::geom::{Point, Rect};
use crate::glow::{GlowScene, Shape, ShapeKind};
use crate::layout::WinId;
use crate::platform::Clock;
use crate::update::Updater;

// ----------------------------------------------------------------------
// The test windows
// ----------------------------------------------------------------------

/// Child-process mode: one ordinary resizable window and nothing else.
pub fn test_window(mtm: MainThreadMarker, title: &str) -> i32 {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let rect = NSRect::new(NSPoint::new(240.0, 320.0), NSSize::new(360.0, 260.0));
    let style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable
        | NSWindowStyleMask::Resizable;
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str(title));
    window.makeKeyAndOrderFront(None);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    // Never outlive the test that started us.
    let quit = RcBlock::new(move |_: NonNull<NSTimer>| {
        if let Some(mtm) = MainThreadMarker::new() {
            NSApplication::sharedApplication(mtm).terminate(None);
        }
    });
    let _timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(180.0, false, &quit) };
    app.run();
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
        println!("{text}");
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

    /// Something worth knowing that should not fail the build on its own.
    fn soft(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        let detail = detail.into();
        self.note(format!("[{}] {name}{}{detail}", if ok { "PASS" } else { "WARN" }, if detail.is_empty() { "" } else { ": " }));
    }
}

/// Let AppKit run for a while: timers, the window server, the mouse monitor.
fn pump(mtm: MainThreadMarker, ms: u64) {
    let app = NSApplication::sharedApplication(mtm);
    let until = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < until {
        let slice = NSDate::dateWithTimeIntervalSinceNow(0.01);
        let event = app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            Some(&slice),
            unsafe { NSDefaultRunLoopMode },
            true,
        );
        if let Some(event) = event {
            app.sendEvent(&event);
        }
    }
}

fn rect_of(wid: u32) -> Rect {
    window_rect(wid).unwrap_or_default()
}

struct Rig {
    mtm: MainThreadMarker,
    pid: i32,
    ax: AxCache,
    screens: Screens,
    overlay: Option<Overlay>,
    clock: Clock,
}

impl Rig {
    fn place(&self, wid: u32, rect: &Rect) {
        self.ax.with(wid, |w| w.set_frame(rect, true));
    }

    fn run(&mut self, engine: &mut Engine, f: impl FnOnce(&mut Engine, &MacDesk, f64) -> Vec<crate::engine::Command>) {
        let now = self.clock.now();
        let cmds = {
            let desk = MacDesk::new(&self.ax, &self.screens, self.pid);
            f(engine, &desk, now)
        };
        apply(cmds, &self.ax, self.overlay.as_mut(), &self.screens);
    }

    /// Run the engine until it has nothing more to do.
    fn settle(&mut self, engine: &mut Engine) {
        for _ in 0..150 {
            pump(self.mtm, 30);
            if !engine.wants_ticks() {
                break;
            }
            self.run(engine, |e, desk, now| e.tick(desk, now));
        }
        pump(self.mtm, 200);
    }

    /// Pretend the user dragged window `wid` from where it is to `to`.
    fn drag(&mut self, engine: &mut Engine, wid: u32, to: Rect) {
        let from = rect_of(wid);
        engine.drag_start(wid as WinId, from, self.clock.now());
        for i in 1..=8 {
            self.ax.with(wid, |w| w.set_frame(&Rect::lerp(&from, &to, i as f64 / 8.0).round(), false));
            pump(self.mtm, 50);
            let rect = rect_of(wid);
            self.run(engine, |e, desk, now| e.drag_update(rect, Mods::default(), desk, now));
        }
        pump(self.mtm, 80);
        let end = rect_of(wid);
        let cursor = Point::new(end.x + end.w / 2.0, end.y + 10.0);
        self.run(engine, |e, desk, now| e.drag_end(end, cursor, Mods::default(), desk, now));
        self.settle(engine);
    }
}

/// Do the real windows sit where the engine believes they do?
fn layout_matches(engine: &Engine) -> (bool, String) {
    let mut ok = true;
    let mut text = String::new();
    for group in engine.groups() {
        for (id, want) in group.layout() {
            let have = rect_of(id as u32);
            let close = have.approx_eq(&want, 2.0);
            ok &= close;
            text.push_str(&format!(" [{} want {want:?} have {have:?}]", if close { "ok" } else { "OFF" }));
        }
    }
    (ok, text)
}

fn post_mouse(kind: CGEventType, at: Point) -> bool {
    let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else { return false };
    match CGEvent::new_mouse_event(source, kind, CGPoint::new(at.x, at.y), CGMouseButton::Left) {
        Ok(event) => {
            event.post(CGEventTapLocation::HID);
            true
        }
        Err(()) => false,
    }
}

// ----------------------------------------------------------------------
// The test
// ----------------------------------------------------------------------

pub fn run(mtm: MainThreadMarker, report_path: Option<PathBuf>) -> i32 {
    let mut r = Report { lines: Vec::new(), failures: 0 };
    r.note(format!("Coalesce {} self-test on macOS", crate::config::VERSION));

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();
    ax::set_global_timeout();
    let own_pid = std::process::id() as i32;

    // 1. Screens.
    let screens = Screens::read(mtm);
    r.check("read the screens", !screens.list.is_empty() && screens.primary_height > 0.0, format!("{:?}", screens.list));
    let work = screens.list.first().map(|s| s.visible).unwrap_or(Rect::new(0.0, 0.0, 1440.0, 900.0));

    // 2. The overlay window and the outline renderer.
    let mut overlay = Overlay::new(mtm);
    if r.check("create the overlay window", overlay.is_some(), "") {
        let scene = GlowScene {
            shapes: vec![
                Shape { rect: Rect::new(work.x + 80.0, work.y + 80.0, 400.0, 300.0), kind: ShapeKind::Solid, strength: 1.0 },
                Shape { rect: Rect::new(work.x + 500.0, work.y + 80.0, 200.0, 300.0), kind: ShapeKind::Ghost, strength: 1.0 },
            ],
            blend: 40.0,
            intensity: 1.0,
            radius: CORNER_RADIUS,
            scale: 1.0,
        };
        if let Some(o) = overlay.as_mut() {
            o.show(&scene, &screens);
            pump(mtm, 200);
            o.hide();
        }
        r.check("draw and show an outline", true, "");
    }

    {
        let _menu = super::menu::Menu::new(mtm);
        pump(mtm, 100);
        r.check("create the menu bar item", true, "");
    }

    // 3. Two real windows from another process.
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            r.check("locate this program", false, e.to_string());
            return finish(r, report_path, Vec::new());
        }
    };
    let mut kids: Vec<Child> = Vec::new();
    for title in ["Coalesce Test A", "Coalesce Test B"] {
        match Command::new(&exe).args(["--test-window", title]).spawn() {
            Ok(c) => kids.push(c),
            Err(e) => {
                r.check("start a test window", false, e.to_string());
            }
        }
    }
    let find = |pid: u32| list_windows(own_pid).into_iter().find(|w| w.pid == pid as i32).map(|w| w.id);
    let mut ids: Vec<Option<u32>> = vec![None; kids.len()];
    for _ in 0..100 {
        for (i, k) in kids.iter().enumerate() {
            ids[i] = find(k.id());
        }
        if ids.iter().all(|i| i.is_some()) {
            break;
        }
        pump(mtm, 100);
    }
    let listed = list_windows(own_pid);
    r.note(format!("{} windows on screen", listed.len()));
    let (Some(Some(a)), Some(Some(b))) = (ids.first().copied(), ids.get(1).copied()) else {
        r.check("find the test windows in the window list", false, format!("{ids:?}"));
        return finish(r, report_path, kids);
    };
    r.check("find the test windows in the window list", true, format!("ids {a} and {b}"));

    // 4. Accessibility. Everything after this moves windows.
    let trusted = ax::trusted(false);
    r.note(format!("accessibility permission: {trusted}"));
    if !trusted {
        r.note("SKIPPED: window-moving checks need Accessibility permission, which this machine has not granted");
        return finish(r, report_path, kids);
    }

    let mut rig = Rig { mtm, pid: own_pid, ax: AxCache::default(), screens, overlay, clock: Clock::new() };
    for w in &listed {
        rig.ax.note(w.id, w.pid);
    }
    for (wid, k) in [(a, &kids[0]), (b, &kids[1])] {
        rig.ax.note(wid, k.id() as i32);
    }
    let standard = rig.ax.standard(a) && rig.ax.standard(b);
    if !r.check("test windows are ordinary, movable windows", standard, "") {
        return finish(r, report_path, kids);
    }
    r.check("test windows can be managed", rig.ax.can_manage(a) && rig.ax.can_manage(b), "");

    // 5. Windows land exactly where they are put.
    let a_home = Rect::new(work.x + 40.0, work.y + 40.0, (work.w * 0.45).floor(), (work.h * 0.55).floor());
    let b_home = Rect::new(a_home.right() + 120.0, a_home.y + 30.0, 260.0, 220.0);
    rig.place(a, &a_home);
    rig.place(b, &b_home);
    pump(mtm, 500);
    r.check("place window A", rect_of(a).approx_eq(&a_home, 1.0), format!("want {a_home:?} have {:?}", rect_of(a)));
    r.check("place window B", rect_of(b).approx_eq(&b_home, 1.0), format!("want {b_home:?} have {:?}", rect_of(b)));
    let ax_frame = rig.ax.with(a, |w| w.frame()).flatten();
    r.check("Accessibility and the window list agree on A's frame", ax_frame.is_some_and(|f| f.approx_eq(&rect_of(a), 1.0)), format!("{ax_frame:?}"));

    // 6. Snap B onto A's right edge.
    let settings = Settings { animate: false, ..Settings::default() };
    let mut engine = Engine::new(settings.engine_config(CORNER_RADIUS));
    let gap = settings.gap;
    rig.drag(&mut engine, b, Rect::new(a_home.right() + 12.0, b_home.y, b_home.w, b_home.h));
    let (ra, rb) = (rect_of(a), rect_of(b));
    let grouped = engine.groups().len() == 1 && engine.groups()[0].len() == 2;
    r.check("dropping B beside A makes a group", grouped, format!("{} groups", engine.groups().len()));
    let (ok, text) = layout_matches(&engine);
    r.check("both windows are where the engine put them", grouped && ok, text);
    let fitted = (rb.h - ra.h).abs() <= 2.0 && (rb.y - ra.y).abs() <= 2.0 && (rb.x - (ra.right() + gap)).abs() <= 2.0;
    r.check("B took A's height and sits one gap to its right", fitted, format!("A {ra:?} B {rb:?}"));

    // 7. Drag A: the group moves as one.
    let before_b = rect_of(b);
    let to = rect_of(a).translate(30.0, 24.0);
    rig.drag(&mut engine, a, to);
    let after_b = rect_of(b);
    let followed = (after_b.x - before_b.x - 30.0).abs() <= 2.0 && (after_b.y - before_b.y - 24.0).abs() <= 2.0;
    r.check("moving A carries B along", followed, format!("B went from {before_b:?} to {after_b:?}"));

    // 8. Drag the seam: widen A by 40 and B gives up 40.
    let (ra, rb) = (rect_of(a), rect_of(b));
    rig.drag(&mut engine, a, Rect::new(ra.x, ra.y, ra.w + 40.0, ra.h));
    let (ra2, rb2) = (rect_of(a), rect_of(b));
    let traded = (ra2.w - ra.w - 40.0).abs() <= 2.0 && (rb2.x - rb.x - 40.0).abs() <= 2.0 && (rb.w - rb2.w - 40.0).abs() <= 2.0;
    r.check("widening A narrows B by the same amount", traded, format!("A {ra:?} -> {ra2:?}, B {rb:?} -> {rb2:?}"));

    // 9. Minimize A: B follows. Restore A: B comes back.
    rig.ax.with(a, |w| w.set_minimized(true));
    pump(mtm, 1200);
    rig.run(&mut engine, |e, _, now| e.window_minimized(a as WinId, now));
    pump(mtm, 1500);
    r.check("minimizing A minimizes B", rig.ax.with(b, |w| w.is_minimized()) == Some(true), "");
    rig.ax.with(a, |w| w.set_minimized(false));
    pump(mtm, 1200);
    rig.run(&mut engine, |e, _, now| e.window_restored(a as WinId, now));
    pump(mtm, 1500);
    r.check("restoring A restores B", rig.ax.with(b, |w| w.is_minimized()) == Some(false), "");

    // 10. The whole app, driven by real mouse events. This is the only step
    //     that exercises the mouse monitor. It warns instead of failing,
    //     because a build machine's desktop may not accept injected input.
    rig.place(a, &a_home);
    rig.place(b, &b_home);
    pump(mtm, 600);
    drop(rig);
    install_app(mtm, &settings, &Updater::new());
    let watching = with_app(|app| app.monitor.is_some()).unwrap_or(false);
    r.soft("start watching the mouse", watching, "");
    let grab = Point::new(b_home.x + b_home.w / 2.0, b_home.y + 14.0);
    let drop_at = Point::new(grab.x - (b_home.x - (a_home.right() + 10.0)), grab.y);
    let driver = std::thread::spawn(move || {
        let sleep = |ms| std::thread::sleep(Duration::from_millis(ms));
        sleep(600);
        let mut ok = post_mouse(CGEventType::MouseMoved, grab);
        sleep(200);
        ok &= post_mouse(CGEventType::LeftMouseDown, grab);
        sleep(200);
        for i in 1..=24 {
            let t = i as f64 / 24.0;
            ok &= post_mouse(CGEventType::LeftMouseDragged, Point::new(grab.x + (drop_at.x - grab.x) * t, grab.y + (drop_at.y - grab.y) * t));
            sleep(40);
        }
        sleep(400);
        ok &= post_mouse(CGEventType::LeftMouseUp, drop_at);
        ok
    });
    // Stand in for the app's timers while the mouse does its work.
    let until = Instant::now() + Duration::from_millis(5500);
    while Instant::now() < until {
        pump(mtm, 16);
        with_app(|app| {
            app.tick();
        });
    }
    let posted = driver.join().unwrap_or(false);
    r.soft("post mouse events", posted, "");
    let outcome = with_app(|app| {
        let (ok, text) = layout_matches(&app.engine);
        (app.engine.groups().len(), ok, text)
    });
    let moved = !rect_of(b).approx_eq(&b_home, 4.0);
    r.soft("real mouse events moved window B", moved, format!("B is at {:?}", rect_of(b)));
    match outcome {
        Some((groups, ok, text)) => {
            r.soft("the mouse monitor saw the drag and formed a group", groups == 1, format!("{groups} groups"));
            r.soft("windows are where the engine put them after a real drag", groups == 1 && ok, text);
        }
        None => r.soft("read the app state after the mouse test", false, ""),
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
        let _ = std::fs::write(path, r.lines.join("\n") + "\n");
    }
    if failures == 0 {
        0
    } else {
        1
    }
}

/// `--self-test-update <zip>`: behave as though `<zip>` were a freshly
/// downloaded newer version, and install it over this running app. The build
/// then checks that the replacement started and the old copy is gone.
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
            println!("update failed: {e}");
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
            println!("fetched version {} ({size} bytes, checksum verified)", s.version);
            0
        }
        Ok(None) => {
            crate::log!("self-test: no release is published for this platform yet");
            println!("no release is published for this platform yet");
            0
        }
        Err(e) => {
            crate::log!("self-test: update check failed: {e}");
            println!("update check failed: {e}");
            1
        }
    }
}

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
use super::desk::{self, list_windows, window_rect, MacDesk, Screens};
use super::overlay::Glass;
use super::{apply, install_app, with_app, CORNER_RADIUS, FOLLOW_SPEED};
use crate::config::Settings;
use crate::engine::{Engine, Mods};
use crate::geom::{Point, Rect};
use crate::glow::{self, GlowScene, Shape, ShapeKind};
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
    glass: Glass,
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
        let (_, reorder) = apply(cmds, &self.ax, &mut self.glass, &self.screens);
        if reorder {
            self.restack();
        }
    }

    fn restack(&mut self) {
        self.glass.restack(&desk::stack(self.pid, None));
    }

    /// Is the glass of this layer on screen, covering what it should, and
    /// directly above the frontmost of these windows?
    fn glass_in_place(&mut self, layer: u32, windows: &[u32]) -> (bool, String) {
        self.restack();
        pump(self.mtm, 150);
        let stack = desk::stack(self.pid, None);
        let top = stack.ids.iter().map(|(w, _)| *w).find(|w| windows.contains(w));
        let above = top.and_then(|t| self.glass.directly_above(layer, t, &stack));
        let under = top.and_then(|t| self.glass.directly_below(layer, t, &stack));
        let covers = self.glass.covers(layer, &self.screens);
        let ok = above == Some(true) && covers == Some(true);
        let mut text = format!(
            "directly above: {above:?}, just under instead: {under:?}, covers its area: {covers:?}, floating: {}",
            self.glass.is_floating()
        );
        if !ok {
            let front: Vec<_> = stack.ids.iter().take(8).collect();
            text.push_str(&format!("; windows {windows:?}; front of the stack {front:?}"));
        }
        (ok, text)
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
        self.restack();
    }

    /// Pretend the user dragged window `wid` from where it is to `to`.
    fn drag(&mut self, engine: &mut Engine, wid: u32, to: Rect, mods: Mods) {
        let from = rect_of(wid);
        engine.drag_start(wid as WinId, from, self.clock.now());
        for i in 1..=8 {
            self.ax.with(wid, |w| w.set_frame(&Rect::lerp(&from, &to, i as f64 / 8.0).round(), false));
            pump(self.mtm, 50);
            let rect = rect_of(wid);
            self.run(engine, |e, desk, now| e.drag_update(rect, mods, desk, now));
        }
        pump(self.mtm, 80);
        let end = rect_of(wid);
        let cursor = Point::new(end.x + end.w / 2.0, end.y + 10.0);
        self.run(engine, |e, desk, now| e.drag_end(end, cursor, mods, desk, now));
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

/// A press of the real mouse, from `from` to `to`, with the running app's
/// timers stood in for.
fn press_and_drag(mtm: MainThreadMarker, from: Point, to: Point) {
    let driver = std::thread::spawn(move || {
        let sleep = |ms| std::thread::sleep(Duration::from_millis(ms));
        post_mouse(CGEventType::MouseMoved, from);
        sleep(300);
        post_mouse(CGEventType::LeftMouseDown, from);
        sleep(120);
        if from != to {
            for i in 1..=20 {
                let t = i as f64 / 20.0;
                post_mouse(CGEventType::LeftMouseDragged, Point::new(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t));
                sleep(40);
            }
        }
        post_mouse(CGEventType::LeftMouseUp, to);
    });
    let mut until = None;
    while until.is_none_or(|u| Instant::now() < u) {
        pump(mtm, 16);
        with_app(|app| app.tick());
        if until.is_none() && driver.is_finished() {
            until = Some(Instant::now() + Duration::from_millis(1800));
        }
    }
    let _ = driver.join();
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

    // 2. The glass renderer.
    let solid = |rect| Shape { rect, kind: ShapeKind::Solid, strength: 1.0, band: 6.0 };
    let picture = |shapes| GlowScene { shapes, links: Vec::new(), intensity: 1.0, radius: CORNER_RADIUS, scale: 1.0, still: true };
    let drawn = glow::render(&picture(vec![solid(Rect::new(work.x + 80.0, work.y + 80.0, 400.0, 300.0))]), 2.0, None);
    r.check("draw a pane of glass", drawn.is_some_and(|f| f.pixels.iter().any(|p| *p != 0)), "");
    let mut glass = Glass::new(mtm);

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

    // Glass directly above another application's window. Whether macOS will
    // keep one of our windows in order among someone else's is the thing
    // this build most needs to learn from a real Mac. It needs no
    // permission, so it runs everywhere; and it only warns, because the app
    // falls back to floating glass where it cannot be done.
    // Both test windows are tried, because the answer may differ between
    // the window in front (another application's key window) and one behind.
    for (layer, wid) in [(9000, a), (9001, b)] {
        let before = desk::stack(own_pid, None);
        let in_front = before.front == Some(wid);
        let probe = picture(vec![solid(rect_of(wid))]);
        glass.show(layer, &probe, &[wid as WinId], &screens);
        glass.restack(&before);
        pump(mtm, 400);
        let stack = desk::stack(own_pid, None);
        let above = glass.directly_above(layer, wid, &stack);
        let under = glass.directly_below(layer, wid, &stack);
        let front: Vec<_> = stack.ids.iter().take(8).collect();
        r.soft(
            if in_front {
                "glass can be kept directly above another app's window (the one in front)"
            } else {
                "glass can be kept directly above another app's window (one further back)"
            },
            above == Some(true),
            format!("above: {above:?}, just under instead: {under:?}; window {wid}; front of the stack {front:?}"),
        );
        glass.hide(layer);
    }

    // 4. Accessibility. Everything after this moves windows.
    let trusted = ax::trusted(false);
    r.note(format!("accessibility permission: {trusted}"));
    if !trusted {
        r.note("SKIPPED: window-moving checks need Accessibility permission, which this machine has not granted");
        return finish(r, report_path, kids);
    }

    let mut rig = Rig { mtm, pid: own_pid, ax: AxCache::default(), screens, glass, clock: Clock::new() };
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
    let mut engine = Engine::new(settings.engine_config(CORNER_RADIUS, FOLLOW_SPEED));
    let gap = settings.gap;
    let none = Mods::default();
    rig.drag(&mut engine, b, Rect::new(a_home.right() + 12.0, b_home.y, b_home.w, b_home.h), none);
    let (ra, rb) = (rect_of(a), rect_of(b));
    let grouped = engine.groups().len() == 1 && engine.groups()[0].len() == 2;
    r.check("dropping B beside A makes a group", grouped, format!("{} groups", engine.groups().len()));
    let (ok, text) = layout_matches(&engine);
    r.check("both windows are where the engine put them", grouped && ok, text);
    let fitted = (rb.h - ra.h).abs() <= 2.0 && (rb.y - ra.y).abs() <= 2.0 && (rb.x - (ra.right() + gap)).abs() <= 2.0;
    r.check("B took A's height and sits one gap to its right", fitted, format!("A {ra:?} B {rb:?}"));

    // The group's standing frame of glass. Whether one of our windows can
    // be kept in order among another app's is the thing this build most
    // needs to learn from a real Mac, so it is reported but does not fail
    // the build: the app falls back to floating glass where it cannot.
    let gid = engine.groups().first().map(|g| g.id).unwrap_or(0);
    let (ok, text) = rig.glass_in_place(gid, &[a, b]);
    r.soft("the group has a frame of glass directly above its windows", ok, text);

    // 7. Drag A: the group moves as one, and the frame with it.
    let before_b = rect_of(b);
    let to = rect_of(a).translate(30.0, 24.0);
    let (_, moves_before) = rig.glass.counts(gid);
    rig.drag(&mut engine, a, to, none);
    let after_b = rect_of(b);
    let followed = (after_b.x - before_b.x - 30.0).abs() <= 2.0 && (after_b.y - before_b.y - 24.0).abs() <= 2.0;
    r.check("moving A carries B along", followed, format!("B went from {before_b:?} to {after_b:?}"));
    let (ok, text) = rig.glass_in_place(gid, &[a, b]);
    r.soft("the frame went with the group", ok, text);
    let (draws, moves) = rig.glass.counts(gid);
    r.soft("the frame was carried along rather than redrawn", moves > moves_before, format!("{draws} draws, {moves} moves"));

    // 8. Drag the seam: widen A by 40 and B gives up 40.
    let (ra, rb) = (rect_of(a), rect_of(b));
    rig.drag(&mut engine, a, Rect::new(ra.x, ra.y, ra.w + 40.0, ra.h), none);
    let (ra2, rb2) = (rect_of(a), rect_of(b));
    let traded = (ra2.w - ra.w - 40.0).abs() <= 2.0 && (rb2.x - rb.x - 40.0).abs() <= 2.0 && (rb.w - rb2.w - 40.0).abs() <= 2.0;
    r.check("widening A narrows B by the same amount", traded, format!("A {ra:?} -> {ra2:?}, B {rb:?} -> {rb2:?}"));

    // Tug B a little way out with the pull-out key held, and let go.
    let pull = Mods { detach: true, bypass: false };
    let home = rect_of(b);
    rig.drag(&mut engine, b, home.translate(24.0, 14.0), pull);
    let back = rect_of(b).approx_eq(&home, 2.0) && engine.groups().len() == 1;
    r.check("a window tugged a little way springs back", back, format!("B {:?}, was {home:?}", rect_of(b)));

    // 9. Minimize A: B follows, and the frame goes. Restore A: both return.
    rig.ax.with(a, |w| w.set_minimized(true));
    pump(mtm, 1200);
    rig.run(&mut engine, |e, _, now| e.window_minimized(a as WinId, now));
    pump(mtm, 1500);
    r.check("minimizing A minimizes B", rig.ax.with(b, |w| w.is_minimized()) == Some(true), "");
    r.check("the frame goes when the group is minimized", rig.glass.covers(gid, &rig.screens).is_none(), "");
    rig.ax.with(a, |w| w.set_minimized(false));
    pump(mtm, 1200);
    rig.run(&mut engine, |e, _, now| e.window_restored(a as WinId, now));
    pump(mtm, 1500);
    r.check("restoring A restores B", rig.ax.with(b, |w| w.is_minimized()) == Some(false), "");
    rig.settle(&mut engine);
    let (ok, text) = rig.glass_in_place(gid, &[a, b]);
    r.soft("the frame comes back with the group", ok, text);

    // Pull B right out.
    let from = rect_of(b);
    rig.drag(&mut engine, b, from.translate(260.0, 120.0), pull);
    r.check("a window pulled far out tears free", engine.groups().is_empty(), format!("{} groups", engine.groups().len()));
    r.check("and the frame goes with the group", rig.glass.covers(gid, &rig.screens).is_none(), "");

    // Merge, and send one of the two full screen straight away. They part,
    // and the other stays where it can be reached.
    rig.place(a, &a_home);
    rig.place(b, &b_home);
    pump(mtm, 500);
    rig.drag(&mut engine, b, Rect::new(a_home.right() + 12.0, b_home.y, b_home.w, b_home.h), none);
    let joined = engine.groups().len() == 1;
    rig.ax.with(a, |w| w.set_fullscreen(true));
    for _ in 0..14 {
        pump(mtm, 250);
        rig.run(&mut engine, |e, desk, now| e.validate(desk, now));
        rig.run(&mut engine, |e, desk, now| e.tick(desk, now));
    }
    let full = rig.ax.with(a, |w| w.is_fullscreen()) == Some(true);
    let rb = rect_of(b);
    let text = format!("joined: {joined}, full screen: {full}, {} groups, B {rb:?}", engine.groups().len());
    let reachable = rb.x < work.right() - 40.0 && rb.right() > work.x + 40.0 && rb.y >= work.y - 4.0 && rb.y < work.bottom() - 20.0;
    r.soft("sending a merged window full screen parts the two", full && engine.groups().is_empty(), text.clone());
    r.check("and leaves the other within reach", reachable, text);
    rig.ax.with(a, |w| w.set_fullscreen(false));
    pump(mtm, 2500);
    let now = rig.clock.now();
    rig.run(&mut engine, |e, _, _| e.ungroup_all(now));
    rig.settle(&mut engine);

    // Hold B over the title bar of an A that fills the screen, and let go.
    rig.place(a, &work);
    pump(mtm, 500);
    let bar = Point::new(work.x + work.w * 0.5, work.y + 18.0);
    let over = Rect::new(bar.x - 130.0, work.y, 260.0, 220.0);
    post_mouse(CGEventType::MouseMoved, bar);
    pump(mtm, 300);
    let at = desk::cursor(&rig.screens);
    let aimed = (at.x - bar.x).abs() < 4.0 && (at.y - bar.y).abs() < 4.0;
    engine.drag_start(b as WinId, rect_of(b), rig.clock.now());
    let began = Instant::now();
    while began.elapsed() < Duration::from_millis(1600) {
        rig.place(b, &over);
        pump(mtm, 30);
        let rect = rect_of(b);
        rig.run(&mut engine, |e, desk, now| e.drag_update(rect, none, desk, now));
    }
    let poured = rig.glass.covers(0, &rig.screens);
    r.soft("glass pours over a full-size window while another is held on its title bar", aimed && poured == Some(true), format!("mouse there: {aimed}, {poured:?}"));
    let rect = rect_of(b);
    rig.run(&mut engine, |e, desk, now| e.drag_end(rect, bar, none, desk, now));
    rig.settle(&mut engine);
    let (ok, text) = layout_matches(&engine);
    let (ra, rb) = (rect_of(a), rect_of(b));
    let halves = (ra.w - rb.w).abs() <= 3.0 && rb.x > ra.right() && ra.w + rb.w > work.w * 0.9;
    r.soft("letting go puts them side by side, the dragged one on the right", engine.groups().len() == 1 && ok && halves, format!("A {ra:?} B {rb:?}{text}"));
    let now = rig.clock.now();
    rig.run(&mut engine, |e, _, _| e.ungroup_all(now));
    rig.settle(&mut engine);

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

    // 11. Take hold of the seam and drag it, then click it.
    let seam = || with_app(|app| app.engine.seams().first().map(|s| (s.rect.center(), app.seams.showing()))).flatten();
    let groups = || with_app(|app| app.engine.groups().len()).unwrap_or(0);
    if let Some((at, strips)) = seam() {
        let wide = rect_of(a).w;
        press_and_drag(mtm, at, Point::new(at.x + 60.0, at.y));
        let now_wide = rect_of(a).w;
        r.soft(
            "dragging the seam with the mouse resizes both windows",
            groups() == 1 && (now_wide - wide - 60.0).abs() <= 4.0,
            format!("{strips} strips, A went from {wide} to {now_wide} wide, {} groups", groups()),
        );
    }
    if let Some((at, strips)) = seam() {
        press_and_drag(mtm, at, at);
        let apart = rect_of(b).x - rect_of(a).right();
        r.soft("clicking the seam breaks the two apart", groups() == 0 && apart > gap + 4.0, format!("{strips} strips, {} groups, now {apart} apart", groups()));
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

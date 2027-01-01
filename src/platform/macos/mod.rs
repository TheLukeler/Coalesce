//! The macOS app: a menu bar item, a global mouse monitor, two timers, and
//! the glue between those and the engine.
//!
//! macOS does not announce "a window started moving", so drags are found by
//! watching: when the mouse button goes down the positions of all windows are
//! noted, and if one of them changes while the mouse is dragged, that is the
//! window in hand.

pub mod ax;
pub mod desk;
pub mod install;
pub mod menu;
pub mod overlay;
pub mod seams;
pub mod selftest;

use std::cell::RefCell;
use std::collections::HashSet;
use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSApplicationActivationPolicy, NSEvent,
    NSEventMask, NSEventType, NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification,
    NSWorkspaceDidActivateApplicationNotification, NSWorkspaceDidHideApplicationNotification,
    NSWorkspaceDidUnhideApplicationNotification,
};
use objc2_foundation::{NSNotification, NSString, NSTimer, NSURL};

use self::ax::AxCache;
use self::desk::{list_windows, window_rect, Listed, MacDesk, Screens};
use self::menu::Menu;
use self::overlay::Glass;
use self::seams::Seams;
use super::Clock;
use crate::config::{Settings, VERSION};
use crate::engine::{Command, Engine, Seam};
use crate::geom::{Axis, Point};
use crate::glow::GlowScene;
use crate::layout::WinId;
use crate::update::{Schedule, Updater};

/// How round macOS draws window corners, in points. From macOS 26 they are
/// rounder, and not all alike; this is the smaller of the sizes it uses.
const CORNER_RADIUS: f64 = 10.0;
const CORNER_RADIUS_26: f64 = 16.0;
/// How fast, in points a second, a group can be dragged before its frame is
/// faded rather than shown trailing behind the windows. Moving another
/// app's window is slower here than on Windows.
const FOLLOW_SPEED: f64 = 800.0;

fn corner_radius() -> f64 {
    let version = objc2_foundation::NSProcessInfo::processInfo().operatingSystemVersion();
    if version.majorVersion >= 26 {
        CORNER_RADIUS_26
    } else {
        CORNER_RADIUS
    }
}
const IDLE_SECONDS: f64 = 0.3;
const TICK_SECONDS: f64 = 1.0 / 60.0;

#[derive(Clone, Copy, PartialEq)]
enum PressState {
    /// The button is down; waiting to see whether a window starts to move.
    Watching,
    /// This window is being moved or resized by the user.
    Dragging(u32),
    /// Whatever is being dragged, it is not a window we handle.
    Inert,
}

/// One press of the left mouse button, from down to up.
struct Press {
    /// Where every window was when the button went down.
    before: Vec<Listed>,
    state: PressState,
    first_move: Option<f64>,
    last_poll: f64,
    last_update: f64,
}

/// The mouse button is down on a seam.
struct SeamPress {
    seam: Seam,
    from: Point,
    /// It has moved far enough to be a drag rather than a click.
    dragging: bool,
}

struct App {
    mtm: MainThreadMarker,
    pid: i32,
    clock: Clock,
    engine: Engine,
    settings: Settings,
    ax: AxCache,
    screens: Screens,
    glass: Glass,
    seams: Seams,
    seam_press: Option<SeamPress>,
    corner_radius: f64,
    menu: Menu,
    press: Option<Press>,
    tick_timer: Option<Retained<NSTimer>>,
    monitor: Option<Retained<AnyObject>>,
    updater: Updater,
    /// When to look for an update again while the app keeps running.
    update_schedule: Schedule,
    trusted: bool,
    front: Option<u32>,
    status_text: String,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Run `f` on the app. AppKit can call back in while something is already
/// being handled (a modal alert is up, say); those nested calls are skipped.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| {
        let mut guard = cell.try_borrow_mut().ok()?;
        guard.as_mut().map(f)
    })
}

/// Carry out the engine's commands. Returns the window that was brought to
/// the front, if any, and whether the glass now needs putting back in order
/// among the windows on screen.
fn apply(cmds: Vec<Command>, ax: &AxCache, glass: &mut Glass, screens: &Screens) -> (Option<u32>, bool) {
    // Several pictures of the same layer can arrive in one batch; only the
    // last of each is worth drawing. Their order is kept, because new glass
    // is meant to go up before old glass comes down.
    let mut pictures: Vec<(u32, Option<GlowScene>, Vec<WinId>)> = Vec::new();
    let mut raised = None;
    for cmd in cmds {
        match cmd {
            Command::SetFrame { id, rect, last } => {
                let ok = ax.with(id as u32, |w| w.set_frame(&rect, last));
                if ok != Some(true) && last {
                    crate::log!("window {id} would not take frame {rect:?}");
                }
            }
            Command::Minimize(id) => {
                ax.with(id as u32, |w| w.set_minimized(true));
            }
            Command::Restore(id) => {
                ax.with(id as u32, |w| w.set_minimized(false));
            }
            // Zoomed windows on macOS are just large; the frame that follows
            // is all there is to it.
            Command::Unmaximize { .. } => {}
            Command::Raise { ids, leader } => {
                // Raise from the back forward so the leader ends on top.
                for id in ids.iter().rev() {
                    ax.with(*id as u32, |w| w.raise());
                }
                ax.with(leader as u32, |w| w.raise());
                raised = Some(leader as u32);
            }
            Command::Glass { layer, scene, above } => {
                pictures.retain(|(l, _, _)| *l != layer);
                pictures.push((layer, scene, above));
            }
        }
    }
    let mut reorder = raised.is_some();
    for (layer, scene, above) in pictures {
        match scene {
            Some(scene) => reorder |= glass.show(layer, &scene, &above, screens),
            None => glass.hide(layer),
        }
    }
    (raised, reorder)
}

impl App {
    fn now(&self) -> f64 {
        self.clock.now()
    }

    // ------------------------------------------------------------------
    // Mouse
    // ------------------------------------------------------------------

    fn mouse_down(&mut self) {
        if !self.trusted {
            return;
        }
        self.glass.clicked();
        if self.engine.is_dragging() {
            // The end of the last drag never reached us. Close it off.
            let cmds = self.engine.drag_cancel(self.now());
            self.execute(cmds);
        }
        let before = list_windows(self.pid);
        for w in &before {
            self.ax.note(w.id, w.pid);
        }
        self.press = Some(Press {
            before,
            state: PressState::Watching,
            first_move: None,
            last_poll: f64::MIN,
            last_update: f64::MIN,
        });
    }

    fn mouse_dragged(&mut self) {
        let now = self.now();
        let Some(press) = self.press.as_mut() else { return };
        if press.state == PressState::Watching {
            let first = *press.first_move.get_or_insert(now);
            if now - press.last_poll < 0.012 {
                return;
            }
            press.last_poll = now;
            // Which window, if any, is no longer where it was?
            let moved = list_windows(self.pid).into_iter().find_map(|w| {
                let was = press.before.iter().find(|b| b.id == w.id)?;
                let ours = self.engine.is_settling(w.id as WinId);
                (!ours && !was.rect.approx_eq(&w.rect, 1.0)).then_some((w, was.rect))
            });
            match moved {
                Some((w, start)) => {
                    self.ax.note(w.id, w.pid);
                    if self.ax.standard(w.id) {
                        press.state = PressState::Dragging(w.id);
                        self.engine.drag_start(w.id as WinId, start, now);
                    } else {
                        press.state = PressState::Inert;
                    }
                }
                None => {
                    // A window drag moves at once. If nothing has moved by
                    // now, something else is being dragged (text, a file…).
                    if now - first > 0.7 {
                        press.state = PressState::Inert;
                    }
                }
            }
        }
        self.drag_update(now);
        self.sync_timer();
    }

    /// Tell the engine where the dragged window is now.
    fn drag_update(&mut self, now: f64) {
        let Some(press) = self.press.as_mut() else { return };
        let PressState::Dragging(wid) = press.state else { return };
        let Some(rect) = window_rect(wid) else { return };
        press.last_update = now;
        let desk = MacDesk::new(&self.ax, &self.screens, self.pid);
        let cmds = self.engine.drag_update(rect, desk::mods(), &desk, now);
        self.execute(cmds);
    }

    fn mouse_up(&mut self) {
        let now = self.now();
        let Some(press) = self.press.take() else { return };
        if let PressState::Dragging(wid) = press.state {
            let cursor = desk::cursor(&self.screens);
            let cmds = match window_rect(wid) {
                Some(rect) => {
                    let desk = MacDesk::new(&self.ax, &self.screens, self.pid);
                    self.engine.drag_end(rect, cursor, desk::mods(), &desk, now)
                }
                None => self.engine.window_gone(wid as WinId, now),
            };
            self.execute(cmds);
        } else if self.trusted {
            // A plain click may have brought a grouped window forward, or
            // minimized or closed one. Look now rather than at the next tick.
            self.health_check();
        }
        self.sync_timer();
    }

    // ------------------------------------------------------------------
    // Carrying out the engine's wishes
    // ------------------------------------------------------------------

    fn execute(&mut self, cmds: Vec<Command>) {
        if cmds.is_empty() {
            return;
        }
        let (raised, reorder) = apply(cmds, &self.ax, &mut self.glass, &self.screens);
        if let Some(leader) = raised {
            self.front = Some(leader);
        }
        if self.sync_seams() || reorder {
            self.restack_glass();
        }
    }

    /// Keep a strip for the mouse along every seam.
    fn sync_seams(&mut self) -> bool {
        let list = self
            .engine
            .seams()
            .into_iter()
            .filter_map(|s| Some((s, self.engine.groups().iter().find(|g| g.id == s.gid)?.members())))
            .collect();
        self.seams.sync(list, &self.screens)
    }

    fn seam_press(&mut self, strip: usize) {
        if let Some(seam) = self.seams.seam_at(strip) {
            self.seam_press = Some(SeamPress { seam, from: desk::cursor(&self.screens), dragging: false });
        }
    }

    fn seam_move(&mut self) {
        let now = self.now();
        let at = desk::cursor(&self.screens);
        let Some(p) = self.seam_press.as_mut() else { return };
        let by = match p.seam.side.axis() {
            Axis::H => at.x - p.from.x,
            Axis::V => at.y - p.from.y,
        };
        if !p.dragging {
            if by.abs() < 4.0 {
                return;
            }
            p.dragging = true;
            let seam = p.seam;
            self.engine.seam_start(&seam, now);
        }
        let cmds = self.engine.seam_to(by, now);
        self.execute(cmds);
        self.sync_timer();
    }

    fn seam_release(&mut self) {
        let now = self.now();
        let Some(p) = self.seam_press.take() else { return };
        let cmds = if p.dragging {
            self.engine.seam_end(now)
        } else {
            let desk = MacDesk::new(&self.ax, &self.screens, self.pid);
            self.engine.break_seam(&p.seam, &desk, now)
        };
        self.execute(cmds);
        self.sync_timer();
    }

    /// Put every picture of glass back in its place among the windows on
    /// screen, and hide those whose windows are not there to be seen.
    fn restack_glass(&mut self) {
        if self.glass.is_empty() && self.seams.is_empty() {
            return;
        }
        let dragging = match self.press.as_ref().map(|p| p.state) {
            Some(PressState::Dragging(id)) => Some(id),
            _ => None,
        };
        let stack = desk::stack(self.pid, dragging);
        self.glass.restack(&stack);
        self.seams.restack(&stack);
    }

    /// Run the fast timer only while something is animating or being dragged.
    fn sync_timer(&mut self) {
        let dragging = matches!(self.press.as_ref().map(|p| p.state), Some(PressState::Dragging(_)));
        let want = dragging || self.engine.wants_ticks();
        match (want, self.tick_timer.is_some()) {
            (true, false) => {
                let block = RcBlock::new(|_: NonNull<NSTimer>| {
                    with_app(|app| app.tick());
                });
                let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(TICK_SECONDS, true, &block) };
                self.tick_timer = Some(timer);
            }
            (false, true) => {
                if let Some(timer) = self.tick_timer.take() {
                    timer.invalidate();
                }
            }
            _ => {}
        }
    }

    fn tick(&mut self) {
        let now = self.now();
        // Keep the engine informed while the mouse is held still, so a key
        // pressed mid-drag is noticed and the outline keeps easing.
        if self.press.as_ref().is_some_and(|p| now - p.last_update > 0.03) {
            self.drag_update(now);
        }
        let desk = MacDesk::new(&self.ax, &self.screens, self.pid);
        let cmds = self.engine.tick(&desk, now);
        self.execute(cmds);
        if self.sync_seams() {
            self.restack_glass();
        }
        self.sync_timer();
    }

    // ------------------------------------------------------------------
    // Keeping an eye on things
    // ------------------------------------------------------------------

    /// Notice what happened to grouped windows without an event telling us:
    /// minimized, restored, closed, sent full screen, or brought forward.
    fn health_check(&mut self) {
        let now = self.now();
        let grouped = self.engine.grouped_ids();
        if grouped.is_empty() {
            self.front = None;
            return;
        }
        let list = list_windows(self.pid);
        let on_screen: HashSet<u32> = list.iter().map(|w| w.id).collect();
        for w in &list {
            self.ax.note(w.id, w.pid);
        }
        for id in grouped {
            let wid = id as u32;
            let group_minimized = self.engine.group_of(id).is_some_and(|g| g.minimized);
            let cmds = if on_screen.contains(&wid) {
                if group_minimized {
                    self.engine.window_restored(id, now)
                } else if self.ax.with(wid, |w| w.is_fullscreen()) == Some(true) {
                    self.ax.forget(wid);
                    self.engine.window_gone(id, now)
                } else {
                    Vec::new()
                }
            } else {
                match self.ax.with(wid, |w| (w.alive(), w.is_minimized())) {
                    Some((false, _)) => {
                        self.ax.forget(wid);
                        self.engine.window_gone(id, now)
                    }
                    Some((true, true)) if !group_minimized => self.engine.window_minimized(id, now),
                    // On another Space, or its app is hidden: leave it be.
                    _ => Vec::new(),
                }
            };
            self.execute(cmds);
        }
        // Did a different window come to the front?
        let front = list.first().map(|w| w.id);
        if front != self.front {
            self.front = front;
            if let Some(wid) = front {
                let cmds = self.engine.window_focused(wid as WinId, now);
                self.execute(cmds);
            }
        }
        let desk = MacDesk::new(&self.ax, &self.screens, self.pid);
        let cmds = self.engine.validate(&desk, now);
        self.execute(cmds);
        self.restack_glass();
    }

    /// The slow timer. Returns true when Accessibility has just been granted,
    /// so the caller can greet the user outside this borrow.
    fn idle(&mut self) -> bool {
        let status = self.updater.status_text();
        if status != self.status_text {
            self.menu.set_status(&status);
            self.status_text = status;
        }

        let trusted = ax::trusted(false);
        let just_granted = trusted && !self.trusted;
        if trusted != self.trusted {
            crate::log!("accessibility permission: {trusted}");
            self.trusted = trusted;
            self.menu.set_permission_needed(!trusted);
            if trusted {
                self.start_watching();
            } else {
                self.stop_watching();
            }
        }

        if self.settings.auto_update && self.update_schedule.due(self.now(), &self.updater.state()) {
            self.updater.check_in_background();
        }
        let dragging = matches!(self.press.as_ref().map(|p| p.state), Some(PressState::Dragging(_)));
        // Restarting forgets which windows are grouped, so an update waits
        // for a moment when none are. On opening there never are any.
        if !dragging && self.engine.groups().is_empty() {
            if let Some(staged) = self.updater.take_ready() {
                match install::apply_update(&staged) {
                    Ok(()) => {
                        crate::log!("restarting into version {}", staged.version);
                        NSApplication::sharedApplication(self.mtm).terminate(None);
                        return false;
                    }
                    Err(e) => crate::log!("could not install the update: {e}"),
                }
            }
        }

        if trusted {
            self.screens = Screens::read(self.mtm);
            self.ax.trim();
            if !dragging {
                self.health_check();
            }
            self.sync_timer();
        }
        just_granted
    }

    fn start_watching(&mut self) {
        if self.monitor.is_some() {
            return;
        }
        let block = RcBlock::new(|event: NonNull<NSEvent>| {
            let kind = unsafe { event.as_ref() }.r#type();
            with_app(|app| {
                if kind == NSEventType::LeftMouseDown {
                    app.mouse_down();
                } else if kind == NSEventType::LeftMouseDragged {
                    app.mouse_dragged();
                } else if kind == NSEventType::LeftMouseUp {
                    app.mouse_up();
                }
            });
        });
        let mask = NSEventMask::LeftMouseDown | NSEventMask::LeftMouseDragged | NSEventMask::LeftMouseUp;
        self.monitor = NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &block);
        if self.monitor.is_none() {
            crate::log!("could not start watching the mouse");
        }
    }

    fn stop_watching(&mut self) {
        if let Some(monitor) = self.monitor.take() {
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
        self.press = None;
        let cmds = self.engine.ungroup_all(self.now());
        self.execute(cmds);
        self.sync_timer();
    }

    // ------------------------------------------------------------------
    // Menu
    // ------------------------------------------------------------------

    /// The first time the app is able to work, arrange for it to open at
    /// login from then on. Nobody is asked and nothing is announced; there
    /// is a switch for it in the menu.
    fn open_at_login_by_default(&mut self) {
        if self.settings.launch_at_login.is_some() || !self.trusted {
            return;
        }
        // Only from a place the app will still be in next time.
        let Some(bundle) = install::bundle_path() else { return };
        if install::is_translocated(&bundle) {
            return;
        }
        let on = install::set_login_item(true);
        crate::log!("first run: open at login {}", if on { "switched on" } else { "could not be switched on" });
        self.settings.launch_at_login = Some(on);
        self.settings.save();
        self.refresh_menu();
    }

    fn refresh_menu(&self) {
        let s = &self.settings;
        self.menu.set_check(menu::ID_ENABLED, s.enabled);
        self.menu.set_check(menu::ID_GLOW, s.glow);
        self.menu.set_check(menu::ID_FRAME, s.frame);
        self.menu.set_check(menu::ID_ANIMATE, s.animate);
        self.menu.set_check(menu::ID_GROUP_MIN, s.group_minimize);
        self.menu.set_check(menu::ID_GROUP_RAISE, s.group_raise);
        self.menu.set_check(menu::ID_LOGIN, install::login_item_enabled());
        self.menu.set_permission_needed(!self.trusted);
    }

    fn on_menu(&mut self, id: u32) {
        match id {
            menu::ID_ENABLED => self.settings.enabled = !self.settings.enabled,
            menu::ID_GLOW => self.settings.glow = !self.settings.glow,
            menu::ID_FRAME => self.settings.frame = !self.settings.frame,
            menu::ID_ANIMATE => self.settings.animate = !self.settings.animate,
            menu::ID_GROUP_MIN => self.settings.group_minimize = !self.settings.group_minimize,
            menu::ID_GROUP_RAISE => self.settings.group_raise = !self.settings.group_raise,
            menu::ID_UNGROUP => {
                let cmds = self.engine.ungroup_all(self.now());
                self.execute(cmds);
            }
            menu::ID_RESCUE => {
                let desk = MacDesk::new(&self.ax, &self.screens, self.pid);
                let (n, cmds) = self.engine.bring_back_all(&desk, self.now());
                crate::log!("brought {n} lost windows back");
                self.execute(cmds);
            }
            menu::ID_LOGIN => {
                let on = !install::login_item_enabled();
                install::set_login_item(on);
                self.settings.launch_at_login = Some(on);
            }
            menu::ID_UPDATE => self.updater.check_in_background(),
            menu::ID_LOG => {
                let path = crate::log::path();
                let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
                NSWorkspace::sharedWorkspace().openURL(&url);
            }
            menu::ID_QUIT => NSApplication::sharedApplication(self.mtm).terminate(None),
            _ => {}
        }
        self.settings.save();
        self.engine.set_config(self.settings.engine_config(self.corner_radius, FOLLOW_SPEED));
        let cmds = self.engine.refresh(self.now());
        self.execute(cmds);
        self.refresh_menu();
        self.sync_timer();
    }
}

/// Called by the menu target for every menu item.
fn on_menu(id: u32) {
    match id {
        // These put up alerts, which must not happen while the app is borrowed.
        menu::ID_HELP => show_help(),
        menu::ID_PERMISSION => request_permission(),
        _ => {
            with_app(|app| app.on_menu(id));
        }
    }
}

/// Show an alert and return the index of the button pressed.
fn alert(mtm: MainThreadMarker, title: &str, text: &str, buttons: &[&str]) -> usize {
    let app = NSApplication::sharedApplication(mtm);
    // A menu bar app has to step forward or its alert opens behind everything.
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(text));
    for b in buttons {
        alert.addButtonWithTitle(&NSString::from_str(b));
    }
    let response = alert.runModal();
    (response - NSAlertFirstButtonReturn).max(0) as usize
}

fn show_help() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    alert(mtm, "How Coalesce works", &super::help_text("Option (⌥)", "Shift (⇧)"), &["OK"]);
}

/// Ask macOS to list the app under Accessibility and open that page.
fn request_permission() {
    ax::trusted(true);
    let url = "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
    if let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) {
        NSWorkspace::sharedWorkspace().openURL(&url);
    }
}

/// Shortly after the app is opened by hand: if it has not been allowed to
/// move windows, explain the one thing it cannot work without. This is the
/// only time the app speaks without being asked, and it never does so when
/// macOS opens it at login.
fn greet() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    // Opened straight from a download, macOS runs the app from a hidden
    // read-only copy. It works, but from there it can neither open at login
    // nor update itself, and nothing would ever say so.
    if install::bundle_path().is_some_and(|b| install::is_translocated(&b)) {
        let choice = alert(
            mtm,
            "Move Coalesce to your Applications folder",
            "macOS is running Coalesce from a temporary copy, because it was opened straight from where it was \
             downloaded. From there it cannot open when you log in or keep itself up to date.\n\n\
             Quit, drag Coalesce into your Applications folder, and open it from there.",
            &["Quit", "Not Now"],
        );
        if choice == 0 {
            NSApplication::sharedApplication(mtm).terminate(None);
            return;
        }
    }
    if ax::trusted(false) {
        return;
    }
    let choice = alert(
        mtm,
        "Allow Coalesce to move windows",
        "macOS only lets an app move and resize other apps' windows if you allow it under Accessibility.\n\n\
         Click Continue, then switch on Coalesce in the list that opens. It starts working the moment you do: \
         drag a window against another and let go.\n\n\
         After that there is nothing more to do. Coalesce opens when you log in and stays out of the way in \
         the menu bar.",
        &["Continue", "Quit"],
    );
    if choice == 1 {
        NSApplication::sharedApplication(mtm).terminate(None);
    } else {
        request_permission();
    }
}

/// Build the app's state (menu bar item, overlay, engine) and make it
/// reachable from the callbacks.
fn install_app(mtm: MainThreadMarker, settings: &Settings, updater: &Updater) {
    let trusted = ax::trusted(false);
    let corner_radius = corner_radius();
    let mut state = App {
        mtm,
        pid: std::process::id() as i32,
        clock: Clock::new(),
        engine: Engine::new(settings.engine_config(corner_radius, FOLLOW_SPEED)),
        ax: AxCache::default(),
        screens: Screens::read(mtm),
        glass: Glass::new(mtm),
        seams: Seams::new(mtm),
        seam_press: None,
        corner_radius,
        menu: Menu::new(mtm),
        press: None,
        tick_timer: None,
        monitor: None,
        updater: updater.clone(),
        update_schedule: Schedule::started(0.0),
        trusted,
        front: None,
        status_text: String::new(),
        settings: settings.clone(),
    };
    state.refresh_menu();
    if trusted {
        state.start_watching();
    }
    APP.with(|cell| *cell.borrow_mut() = Some(state));
}

extern "C" {
    /// Ends the process immediately.
    fn _exit(status: i32) -> !;
}

pub fn run() -> i32 {
    crate::log::init();
    std::panic::set_hook(Box::new(|info| crate::log!("panic: {info}")));
    let args: Vec<String> = std::env::args().skip(1).collect();
    crate::log!("Coalesce {VERSION} starting ({})", args.join(" "));

    let Some(mtm) = MainThreadMarker::new() else {
        crate::log!("not on the main thread");
        return 1;
    };
    if let Some(i) = args.iter().position(|a| a == "--test-window") {
        return selftest::test_window(mtm, args.get(i + 1).map(String::as_str).unwrap_or("A"));
    }
    if let Some(i) = args.iter().position(|a| a == "--self-test") {
        return selftest::run(mtm, args.get(i + 1).map(std::path::PathBuf::from));
    }
    if let Some(i) = args.iter().position(|a| a == "--self-test-update") {
        return selftest::update_swap(args.get(i + 1).map(std::path::PathBuf::from));
    }
    if args.iter().any(|a| a == "--self-test-fetch") {
        return selftest::fetch();
    }
    // Started by a copy that is on its way out: give that one time to go.
    let handover = args.iter().any(|a| a == "--updated" || a == "--restarted");
    // `--self-test-crash` runs the app as usual and then falls over on
    // purpose, to prove that it comes back.
    let crash_test = args.iter().any(|a| a == "--self-test-crash");
    // Opened by macOS at login rather than by a person.
    let background = crash_test || args.iter().any(|a| a == "--background");
    let Some(_instance) = install::single_instance(handover) else {
        crate::log!("already running; exiting");
        return 0;
    };
    install::cleanup();

    // From here on this is the app itself, which runs unseen. If it ever
    // falls over it starts a fresh copy and leaves quietly, rather than
    // lying dead where nobody would notice. Leaving this way also keeps
    // macOS from announcing that it "quit unexpectedly".
    if crash_test {
        crate::recover::forget();
    }
    std::panic::set_hook(Box::new(|info| {
        crate::log!("panic: {info}");
        crate::recover::after_crash(install::start_again);
        // Go at once, without the clean-up an orderly exit would run in a
        // program that is no longer in a fit state for it.
        unsafe { _exit(1) }
    }));
    install::refresh_login_item();

    let app = NSApplication::sharedApplication(mtm);
    // A menu bar app: no Dock icon, no main menu.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    ax::set_global_timeout();

    let settings = Settings::load();
    let updater = Updater::new();
    install_app(mtm, &settings, &updater);
    with_app(|app| app.open_at_login_by_default());
    if let Some(bundle) = install::bundle_path() {
        if install::is_translocated(&bundle) {
            crate::log!("running from a temporary location; it must be moved to Applications to open at login or update");
        }
    }

    // The slow timer runs for the life of the app.
    let idle = RcBlock::new(|_: NonNull<NSTimer>| {
        with_app(|app| {
            if app.idle() {
                // Permission has just been given: the app works from now on.
                app.open_at_login_by_default();
            }
        });
    });
    let _idle_timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(IDLE_SECONDS, true, &idle) };

    // Things that change which windows are on show, or their order, without
    // a mouse press of ours to give them away: another Space, an app hidden
    // or brought forward. Look at the groups and their glass straight away.
    let look = RcBlock::new(|_: NonNull<NSNotification>| {
        with_app(|app| {
            if app.trusted && app.press.is_none() {
                app.health_check();
                app.sync_timer();
            }
        });
    });
    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    let _watchers: Vec<_> = unsafe {
        [
            NSWorkspaceActiveSpaceDidChangeNotification,
            NSWorkspaceDidActivateApplicationNotification,
            NSWorkspaceDidHideApplicationNotification,
            NSWorkspaceDidUnhideApplicationNotification,
        ]
        .into_iter()
        .map(|name| center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &look))
        .collect()
    };

    // Opened by hand without the permission it needs: say so once the run
    // loop is going. Opened at login, the warning sign in the menu bar has
    // to do; nothing is ever put on screen then.
    let hello = RcBlock::new(|_: NonNull<NSTimer>| greet());
    let _hello_timer = (!background)
        .then(|| unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.4, false, &hello) });

    if settings.auto_update {
        updater.check_in_background();
    }

    let crash = RcBlock::new(|_: NonNull<NSTimer>| panic!("self-test: falling over on purpose"));
    let _crash_timer = crash_test
        .then(|| unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(1.5, false, &crash) });

    app.run();
    crate::log!("Coalesce exiting");
    0
}

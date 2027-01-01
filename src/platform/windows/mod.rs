//! The Windows app: a hidden window, a tray icon, a handful of system event
//! hooks, and the glue between those and the engine.

pub mod install;
pub mod overlay;
pub mod seams;
pub mod selftest;
pub mod snap;
pub mod tray;
pub mod wm;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::OnceLock;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, TerminateProcess};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer,
    MessageBoxW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SetTimer,
    TranslateMessage, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_LOCATIONCHANGE,
    EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND,
    EVENT_SYSTEM_MOVESIZESTART, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MSG, SW_SHOWNORMAL,
    WINDOW_EX_STYLE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_CLOSE, WM_CONTEXTMENU,
    WM_DESTROY, WM_LBUTTONUP, WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW, WS_OVERLAPPED,
};

use self::overlay::Glass;
use self::seams::Seams;
use self::tray::{Item, Tray, MAIN_CLASS, WM_TRAY};
use self::wm::{hwnd_of, id_of, WinDesk};
use super::Clock;
use crate::config::{Settings, VERSION};
use crate::engine::{Command, Desktop, Engine, Mods, Seam};
use crate::geom::{Axis, Point};
use crate::glow::GlowScene;
use crate::layout::WinId;
use crate::update::{Schedule, Updater};

const TIMER_TICK: usize = 1;
const TIMER_IDLE: usize = 2;
const TIMER_WATCH: usize = 3;
/// Only set by `--self-test-crash`: time to fall over on purpose.
const TIMER_CRASH: usize = 4;

/// The hidden main window, for the one place that cannot reach the app's
/// state: the handler that runs if the app falls over.
static MAIN_WINDOW: AtomicIsize = AtomicIsize::new(0);

const ID_ENABLED: u32 = 10;
const ID_GLOW: u32 = 11;
const ID_ANIMATE: u32 = 12;
const ID_GROUP_MIN: u32 = 13;
const ID_GROUP_RAISE: u32 = 14;
const ID_FRAME: u32 = 15;
const ID_SNAP: u32 = 16;

/// How fast, in design pixels a second, a group can be dragged before its
/// frame is faded rather than shown trailing behind the windows.
const FOLLOW_SPEED: f64 = 1300.0;
const ID_UNGROUP: u32 = 20;
const ID_RESCUE: u32 = 21;
const ID_AUTOSTART: u32 = 30;
const ID_UPDATE: u32 = 31;
const ID_LOG: u32 = 32;
const ID_HELP: u32 = 33;
const ID_QUIT: u32 = 40;

/// The mouse button is down on a seam.
struct SeamPress {
    seam: Seam,
    from: Point,
    /// It has moved far enough to be a drag rather than a click.
    dragging: bool,
}

struct App {
    hwnd: HWND,
    pid: u32,
    clock: Clock,
    engine: Engine,
    settings: Settings,
    corner_radius: f64,
    glass: Glass,
    seams: Seams,
    seam_press: Option<SeamPress>,
    tray: Tray,
    /// The window the user is moving or resizing right now.
    drag: Option<HWND>,
    /// True when that drag was found by watching rather than announced by
    /// Windows, so it has to be ended by watching too.
    drag_watched: bool,
    /// A window that might be about to be dragged: the mouse button is down
    /// on it, and this is where it was at that moment.
    watch: Option<(HWND, crate::geom::Rect, f64)>,
    /// Set once a press has been ruled out, until the button comes back up.
    watch_spent: bool,
    /// A grouped window moved without anyone dragging it (a keyboard
    /// shortcut, its own program): look at the groups again soon.
    nudged: bool,
    /// Where each grouped window was at the last look, to tell when one has
    /// moved.
    seen: HashMap<WinId, crate::geom::Rect>,
    move_hook: Option<HWINEVENTHOOK>,
    hooks: Vec<HWINEVENTHOOK>,
    ticking: bool,
    updater: Updater,
    /// When to look for an update again while the app keeps running.
    update_schedule: Schedule,
    taskbar_created: u32,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Run `f` on the app. Windows can call back into us while we are already
/// handling something (a modal menu, a message box); those nested calls are
/// skipped rather than allowed to trip over the work in progress.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| {
        let mut guard = cell.try_borrow_mut().ok()?;
        guard.as_mut().map(f)
    })
}

/// Was the app started with COALESCE_TRACE set, to log every window event?
/// Asked once: the answer is wanted on every event, of which there are
/// hundreds a second while the mouse is moving.
pub(crate) fn tracing() -> bool {
    static TRACING: OnceLock<bool> = OnceLock::new();
    *TRACING.get_or_init(|| std::env::var_os("COALESCE_TRACE").is_some())
}

fn hook(first: u32, last: u32) -> Option<HWINEVENTHOOK> {
    let h = unsafe {
        SetWinEventHook(first, last, None, Some(on_win_event), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS)
    };
    if h.is_invalid() {
        crate::log!("could not hook window events {first:#x}..{last:#x}");
        None
    } else {
        Some(h)
    }
}

unsafe extern "system" fn on_win_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if event != EVENT_OBJECT_LOCATIONCHANGE && tracing() {
        crate::log!("TRACE event {event:#06x} hwnd {:#x} obj {id_object} child {id_child}", hwnd.0 as isize);
    }
    // Only events about a window itself, not its caret, cursor or controls.
    if hwnd.is_invalid() || id_object != 0 || id_child != 0 {
        return;
    }
    with_app(|app| app.on_event(event, hwnd));
}

/// Carry out the engine's commands.
fn apply(cmds: Vec<Command>, glass: &mut Glass) {
    // Several pictures of the same layer can arrive in one batch; only the
    // last of each is worth drawing. Their order is kept, because new glass
    // is meant to go up before old glass comes down.
    let mut pictures: Vec<(u32, Option<GlowScene>, Vec<WinId>)> = Vec::new();
    let mut raised = false;
    for cmd in cmds {
        match cmd {
            Command::SetFrame { id, rect, .. } => wm::set_frame(hwnd_of(id), &rect),
            Command::Minimize(id) => wm::minimize(hwnd_of(id)),
            Command::Restore(id) => wm::restore(hwnd_of(id)),
            Command::Unmaximize { id, rect } => wm::unmaximize(hwnd_of(id), &rect),
            Command::Raise { ids, leader } => {
                wm::raise_behind(&ids, hwnd_of(leader));
                raised = true;
            }
            Command::Glass { layer, scene, above } => {
                pictures.retain(|(l, _, _)| *l != layer);
                pictures.push((layer, scene, above));
            }
        }
    }
    for (layer, scene, above) in pictures {
        match scene {
            Some(scene) => glass.show(layer, &scene, &above),
            None => glass.hide(layer),
        }
    }
    if raised {
        // The windows come forward a moment from now; the glass must follow.
        glass.restack_soon();
    }
}

impl App {
    fn now(&self) -> f64 {
        self.clock.now()
    }

    fn on_event(&mut self, event: u32, hwnd: HWND) {
        let id = id_of(hwnd);
        let now = self.now();
        match event {
            EVENT_SYSTEM_MOVESIZESTART => self.begin_drag(hwnd),
            EVENT_SYSTEM_MOVESIZEEND => self.end_drag(hwnd),
            EVENT_OBJECT_LOCATIONCHANGE => {
                if self.drag == Some(hwnd) {
                    self.drag_moved();
                }
            }
            // A window went to, or came back from, another virtual desktop.
            EVENT_OBJECT_CLOAKED | EVENT_OBJECT_UNCLOAKED => self.glass.restack(),
            EVENT_SYSTEM_MINIMIZESTART => {
                let cmds = self.engine.window_minimized(id, now);
                self.execute(cmds);
            }
            EVENT_SYSTEM_MINIMIZEEND => {
                let cmds = self.engine.window_restored(id, now);
                self.execute(cmds);
            }
            EVENT_SYSTEM_FOREGROUND => {
                let cmds = self.engine.window_focused(id, now);
                self.execute(cmds);
                self.glass.restack_soon();
            }
            EVENT_OBJECT_DESTROY => {
                let tracked = self.drag == Some(hwnd) || self.engine.group_of(id).is_some();
                if tracked {
                    wm::forget(hwnd);
                    if self.drag == Some(hwnd) {
                        self.drag = None;
                        self.drag_watched = false;
                    }
                    let cmds = self.engine.window_gone(id, now);
                    self.execute(cmds);
                }
            }
            _ => {}
        }
        self.sync_timers();
    }

    fn begin_drag(&mut self, hwnd: HWND) {
        self.watch = None;
        if self.drag == Some(hwnd) {
            // Already being followed by watching; Windows will tell us when it ends.
            self.drag_watched = false;
            return;
        }
        if self.drag.is_some() || !wm::is_ordinary(hwnd, self.pid) || !wm::can_move(hwnd) {
            return;
        }
        let Some(rect) = wm::visible_rect(hwnd) else { return };
        self.drag = Some(hwnd);
        self.drag_watched = false;
        self.engine.drag_start(id_of(hwnd), rect, self.now());
        self.sync_move_hook();
    }

    /// Position changes are noisy system-wide (every movement of the mouse
    /// is one), so only listen for them while something is being dragged.
    fn sync_move_hook(&mut self) {
        let want = self.drag.is_some();
        if want && self.move_hook.is_none() {
            self.move_hook = hook(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE);
        } else if !want {
            self.unhook_moves();
        }
    }

    /// Has a grouped window moved since the last look, other than by our
    /// own doing? There are only ever a few grouped windows, so looking at
    /// them ten times a second costs next to nothing, where listening for
    /// every position change on the system would not.
    fn grouped_window_moved(&mut self) -> bool {
        let ids = self.engine.grouped_ids();
        self.seen.retain(|id, _| ids.contains(id));
        let mut moved = false;
        for id in ids {
            let Some(now) = wm::visible_rect(hwnd_of(id)) else { continue };
            let before = self.seen.insert(id, now);
            if before.is_some_and(|b| !b.approx_eq(&now, 0.5)) && !self.engine.is_settling(id) {
                moved = true;
            }
        }
        moved
    }

    fn drag_moved(&mut self) {
        let Some(hwnd) = self.drag else { return };
        let Some(rect) = wm::visible_rect(hwnd) else { return };
        let desk = WinDesk::new();
        let cmds = self.engine.drag_update(rect, wm::mods(), &desk, self.now());
        self.execute(cmds);
    }

    /// Most drags are announced by Windows. A few programs move their own
    /// windows without telling it (custom title bars, drag-anywhere tools),
    /// so while the mouse button is held this watches the window in front,
    /// and if it starts to move, treats that as a drag as well.
    fn watch_for_drag(&mut self) {
        let down = wm::primary_button_down();
        if self.seam_press.is_some() {
            return;
        }
        if !down {
            self.watch_spent = false;
            self.watch = None;
            if self.drag_watched {
                if let Some(hwnd) = self.drag {
                    self.end_drag(hwnd);
                }
            }
            return;
        }
        if self.drag.is_some() || self.watch_spent {
            return;
        }
        let now = self.now();
        match self.watch {
            None => {
                let candidate = wm::foreground()
                    .filter(|&h| wm::is_ordinary(h, self.pid) && wm::can_move(h))
                    .and_then(|h| wm::visible_rect(h).map(|r| (h, r, now)));
                match candidate {
                    Some(c) => self.watch = Some(c),
                    None => self.watch_spent = true,
                }
            }
            Some((hwnd, start, since)) => {
                let moved = wm::visible_rect(hwnd).is_some_and(|r| !r.approx_eq(&start, 1.5));
                if moved && wm::is_maximized(hwnd) {
                    // A double-click on the title bar, not a drag.
                    self.watch = None;
                    self.watch_spent = true;
                } else if moved && !self.engine.is_settling(id_of(hwnd)) {
                    self.watch = None;
                    self.drag = Some(hwnd);
                    self.drag_watched = true;
                    self.engine.drag_start(id_of(hwnd), start, now);
                } else if now - since > 2.0 {
                    // Held this long without the window moving: it is a
                    // click-and-hold on something else.
                    self.watch = None;
                    self.watch_spent = true;
                }
            }
        }
    }

    fn end_drag(&mut self, hwnd: HWND) {
        if self.drag != Some(hwnd) {
            return;
        }
        self.drag = None;
        self.drag_watched = false;
        let now = self.now();
        let Some(rect) = wm::visible_rect(hwnd) else {
            let cmds = self.engine.window_gone(id_of(hwnd), now);
            self.execute(cmds);
            return;
        };
        let mut mods = wm::mods();
        if wm::is_maximized(hwnd) || wm::is_minimized(hwnd) {
            // Dropped onto the top of the screen: Windows maximized it.
            mods = Mods { bypass: true, ..mods };
        }
        let desk = WinDesk::new();
        let cmds = self.engine.drag_end(rect, wm::cursor(), mods, &desk, now);
        self.execute(cmds);
    }

    fn unhook_moves(&mut self) {
        if let Some(h) = self.move_hook.take() {
            unsafe {
                let _ = UnhookWinEvent(h);
            }
        }
    }

    fn execute(&mut self, cmds: Vec<Command>) {
        apply(cmds, &mut self.glass);
    }

    /// Keep a strip for the mouse along every seam.
    fn sync_seams(&mut self) {
        let list: Vec<(Seam, Option<HWND>)> = self
            .engine
            .seams()
            .into_iter()
            .map(|s| {
                let members: Vec<HWND> = self
                    .engine
                    .groups()
                    .iter()
                    .find(|g| g.id == s.gid)
                    .map(|g| g.members().into_iter().map(hwnd_of).collect())
                    .unwrap_or_default();
                let over = members
                    .iter()
                    .all(|h| wm::on_show(*h))
                    .then(|| self.glass.window_of(s.gid).or_else(|| wm::highest(&members)))
                    .flatten();
                (s, over)
            })
            .collect();
        let desk = WinDesk::new();
        self.seams.sync(&list, |r| desk.scale(r));
    }

    fn seam_press(&mut self, strip: HWND) {
        if let Some(seam) = self.seams.seam_of(strip) {
            self.seam_press = Some(SeamPress { seam, from: wm::cursor(), dragging: false });
        }
    }

    fn seam_move(&mut self) {
        let now = self.now();
        let at = wm::cursor();
        let Some(p) = self.seam_press.as_mut() else { return };
        let by = match p.seam.side.axis() {
            Axis::H => at.x - p.from.x,
            Axis::V => at.y - p.from.y,
        };
        if !p.dragging {
            if by.abs() < 4.0 * WinDesk::new().scale(&p.seam.rect) {
                return;
            }
            p.dragging = true;
            let seam = p.seam;
            self.engine.seam_start(&seam, now);
        }
        let cmds = self.engine.seam_to(by, now);
        self.execute(cmds);
        self.sync_timers();
    }

    /// The button came up on a seam (`clicked`), or the press was cut short.
    fn seam_release(&mut self, clicked: bool) {
        let now = self.now();
        let Some(p) = self.seam_press.take() else { return };
        let cmds = if p.dragging {
            self.engine.seam_end(now)
        } else if clicked {
            self.engine.break_seam(&p.seam, &WinDesk::new(), now)
        } else {
            return;
        };
        self.execute(cmds);
        self.sync_timers();
    }

    /// Windows' own Snap is off while we are on, unless told otherwise.
    fn sync_snap(&mut self) {
        if !(self.settings.replace_snap && self.settings.enabled) {
            self.give_back_snap();
            return;
        }
        if self.settings.snap_before.is_none() {
            // Written down before anything is changed, so that it can be put
            // right even if we are cut off.
            self.settings.snap_before = Some(snap::current());
            self.settings.save();
        }
        snap::pause();
        crate::log!("standing in for Windows Snap; before: {:?}", self.settings.snap_before);
    }

    fn give_back_snap(&mut self) {
        if let Some(before) = self.settings.snap_before.take() {
            snap::resume(&before);
            crate::log!("Windows Snap is as it was: {before:?}");
            self.settings.save();
        }
    }

    fn sync_timers(&mut self) {
        self.sync_seams();
        self.sync_move_hook();
        let want = self.drag.is_some() || self.watch.is_some() || self.engine.wants_ticks();
        if want == self.ticking {
            return;
        }
        unsafe {
            if want {
                SetTimer(Some(self.hwnd), TIMER_TICK, 10, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), TIMER_TICK);
            }
        }
        self.ticking = want;
    }

    fn on_timer(&mut self, id: usize) {
        match id {
            TIMER_WATCH => {
                self.watch_for_drag();
                self.glass.on_timer();
                // With the button up, a grouped window that moved was moved
                // by something other than a drag. Catch up with it now
                // rather than at the next routine check.
                self.nudged |= self.grouped_window_moved();
                if self.nudged && self.drag.is_none() && !wm::primary_button_down() {
                    self.nudged = false;
                    self.check_groups();
                }
            }
            TIMER_TICK => {
                self.watch_for_drag();
                // Also poll the dragged window, so a key pressed while the
                // mouse is held still is noticed.
                self.drag_moved();
                let desk = WinDesk::new();
                let cmds = self.engine.tick(&desk, self.now());
                self.execute(cmds);
            }
            TIMER_IDLE => self.on_idle(),
            TIMER_CRASH => panic!("self-test: falling over on purpose"),
            _ => {}
        }
        self.sync_timers();
    }

    /// Twice a second: install a finished update, and notice anything that
    /// happened to grouped windows without an event telling us.
    fn on_idle(&mut self) {
        if self.settings.auto_update && self.update_schedule.due(self.now(), &self.updater.state()) {
            self.updater.check_in_background();
        }
        // Restarting forgets which windows are grouped, so an update waits
        // for a moment when none are. On opening there never are any.
        if self.drag.is_none() && self.engine.groups().is_empty() {
            if let Some(staged) = self.updater.take_ready() {
                match install::apply_update(&staged) {
                    Ok(()) => {
                        crate::log!("restarting into version {}", staged.version);
                        unsafe {
                            let _ = DestroyWindow(self.hwnd);
                        }
                        return;
                    }
                    Err(e) => crate::log!("could not install the update: {e}"),
                }
            }
        }
        self.check_groups();
        self.glass.restack();
    }

    /// Notice anything that happened to grouped windows without an event
    /// telling us: closed, maximized, hidden, sent full screen, or moved.
    fn check_groups(&mut self) {
        let now = self.now();
        for id in self.engine.grouped_ids() {
            let hwnd = hwnd_of(id);
            let minimized = wm::exists(hwnd) && wm::is_minimized(hwnd);
            let gone = !wm::exists(hwnd)
                || wm::is_maximized(hwnd)
                || (!minimized && (wm::is_hidden(hwnd) || wm::is_fullscreen(hwnd)));
            if gone {
                wm::forget(hwnd);
                let cmds = self.engine.window_gone(id, now);
                self.execute(cmds);
            }
        }
        let desk = WinDesk::new();
        let cmds = self.engine.validate(&desk, now);
        self.execute(cmds);
    }

    fn menu_items(&self) -> Vec<Item> {
        let s = &self.settings;
        vec![
            Item::Label(self.updater.status_text()),
            Item::Separator,
            Item::Check { id: ID_ENABLED, text: "Snap windows together", checked: s.enabled },
            Item::Check { id: ID_GLOW, text: "Liquid glass", checked: s.glow },
            Item::Check { id: ID_FRAME, text: "Keep a glass frame round groups", checked: s.frame },
            Item::Check { id: ID_ANIMATE, text: "Animate windows", checked: s.animate },
            Item::Check { id: ID_GROUP_MIN, text: "Minimize a group together", checked: s.group_minimize },
            Item::Check { id: ID_GROUP_RAISE, text: "Bring a group forward together", checked: s.group_raise },
            Item::Check { id: ID_SNAP, text: "Replace Windows Snap", checked: s.replace_snap },
            Item::Separator,
            Item::Action { id: ID_UNGROUP, text: "Ungroup all windows" },
            Item::Action { id: ID_RESCUE, text: "Bring lost windows back" },
            Item::Separator,
            Item::Check { id: ID_AUTOSTART, text: "Start when I sign in", checked: install::autostart_enabled() },
            Item::Action { id: ID_UPDATE, text: "Check for updates" },
            Item::Action { id: ID_LOG, text: "Open log file" },
            Item::Action { id: ID_HELP, text: "How it works" },
            Item::Separator,
            Item::Action { id: ID_QUIT, text: "Quit Coalesce" },
        ]
    }

    fn apply_settings(&mut self) {
        self.settings.save();
        self.engine.set_config(self.settings.engine_config(self.corner_radius, FOLLOW_SPEED));
        let cmds = self.engine.refresh(self.now());
        self.execute(cmds);
    }

    fn on_menu(&mut self, id: u32) {
        match id {
            ID_ENABLED => {
                self.settings.enabled = !self.settings.enabled;
                self.sync_snap();
            }
            ID_GLOW => self.settings.glow = !self.settings.glow,
            ID_FRAME => self.settings.frame = !self.settings.frame,
            ID_ANIMATE => self.settings.animate = !self.settings.animate,
            ID_GROUP_MIN => self.settings.group_minimize = !self.settings.group_minimize,
            ID_GROUP_RAISE => self.settings.group_raise = !self.settings.group_raise,
            ID_SNAP => {
                self.settings.replace_snap = !self.settings.replace_snap;
                self.sync_snap();
            }
            ID_RESCUE => {
                let (n, cmds) = self.engine.bring_back_all(&WinDesk::new(), self.now());
                crate::log!("brought {n} lost windows back");
                self.execute(cmds);
            }
            ID_UNGROUP => {
                let cmds = self.engine.ungroup_all(self.now());
                self.execute(cmds);
            }
            ID_AUTOSTART => {
                let on = !install::autostart_enabled();
                install::set_autostart(on);
                self.settings.launch_at_login = Some(on);
            }
            ID_UPDATE => self.updater.check_in_background(),
            ID_LOG => unsafe {
                ShellExecuteW(
                    None,
                    w!("open"),
                    &HSTRING::from(crate::log::path().as_path()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                );
            },
            ID_QUIT => unsafe {
                let _ = DestroyWindow(self.hwnd);
            },
            _ => {}
        }
        self.apply_settings();
        self.sync_timers();
    }
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            with_app(|app| app.on_timer(wparam.0));
            LRESULT(0)
        }
        WM_TRAY => {
            let what = (lparam.0 as u32) & 0xFFFF;
            if what == WM_LBUTTONUP || what == WM_RBUTTONUP || what == WM_CONTEXTMENU {
                // The menu runs its own message loop, so it must not be shown
                // while the app is borrowed: collect, show, then act.
                if let Some(items) = with_app(|app| app.menu_items()) {
                    match tray::show_menu(hwnd, &items) {
                        Some(ID_HELP) => show_help(hwnd),
                        Some(id) => {
                            with_app(|app| app.on_menu(id));
                        }
                        None => {}
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => {
            let recreated = with_app(|app| {
                if msg == app.taskbar_created {
                    // Explorer restarted and lost our icon.
                    app.tray.add();
                    true
                } else {
                    false
                }
            });
            if recreated == Some(true) {
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

fn show_help(hwnd: HWND) {
    let text = super::help_text("Alt", "Shift");
    unsafe {
        MessageBoxW(Some(hwnd), &HSTRING::from(text), w!("How Coalesce works"), MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND);
    }
}

/// The very first run: from now on start with Windows, and say once, in a
/// small notification that needs no answer, that the app is there. After
/// this it never speaks unless asked.
fn first_run() {
    install::set_autostart(true);
    let on = install::autostart_enabled();
    crate::log!("first run: start at sign-in {}", if on { "registered" } else { "could not be registered" });
    with_app(|app| {
        app.settings.launch_at_login = Some(on);
        app.settings.save();
        app.tray.balloon(
            "Coalesce is running",
            "Drag a window against another and let go: they snap together. \
             Coalesce starts with Windows and stays out of the way here by the clock.",
        );
    });
}

/// Create the hidden window, tray icon, overlay and event hooks, and make the
/// app reachable from the callbacks. Returns the hidden window.
fn start_app(settings: &Settings, updater: &Updater, quiet: bool) -> Option<HWND> {
    let corner_radius = if install::is_windows_11() { 8.0 } else { 0.0 };
    let instance: HINSTANCE = match unsafe { GetModuleHandleW(None) } {
        Ok(module) => module.into(),
        Err(e) => {
            crate::log!("GetModuleHandle failed: {e}");
            return None;
        }
    };
    let hwnd = unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(main_proc),
            hInstance: instance,
            lpszClassName: if quiet { w!("CoalesceSelfTest") } else { MAIN_CLASS },
            ..Default::default()
        };
        RegisterClassExW(&wc);
        // Never shown. It exists to receive timers and tray messages.
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            wc.lpszClassName,
            w!("Coalesce"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    };
    let hwnd = match hwnd {
        Ok(h) => h,
        Err(e) => {
            crate::log!("could not create the main window: {e}");
            return None;
        }
    };

    let app = App {
        hwnd,
        pid: unsafe { GetCurrentProcessId() },
        clock: Clock::new(),
        engine: Engine::new(settings.engine_config(corner_radius, FOLLOW_SPEED)),
        corner_radius,
        glass: Glass::new(instance),
        seams: Seams::new(instance),
        seam_press: None,
        tray: Tray::new(hwnd, !quiet),
        drag: None,
        drag_watched: false,
        watch: None,
        watch_spent: false,
        nudged: false,
        seen: HashMap::new(),
        move_hook: None,
        hooks: [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_DESTROY),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ]
        .into_iter()
        .chain(tracing().then_some((0x0001, 0x7FFF_FFFF)))
        .filter_map(|(a, b)| hook(a, b))
        .collect(),
        ticking: false,
        updater: updater.clone(),
        update_schedule: Schedule::started(0.0),
        taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        settings: settings.clone(),
    };
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    if !quiet {
        MAIN_WINDOW.store(hwnd.0 as isize, Ordering::Relaxed);
    }
    unsafe {
        SetTimer(Some(hwnd), TIMER_IDLE, 500, None);
        SetTimer(Some(hwnd), TIMER_WATCH, 100, None);
    }
    Some(hwnd)
}

/// Run until the hidden window is destroyed.
fn message_loop() {
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Take everything down in order: hooks first, then the windows.
fn stop_app() {
    let app = APP.with(|cell| cell.borrow_mut().take());
    if let Some(mut app) = app {
        app.give_back_snap();
        app.unhook_moves();
        for h in app.hooks.drain(..) {
            unsafe {
                let _ = UnhookWinEvent(h);
            }
        }
        drop(app);
    }
}

fn set_dpi_awareness() {
    unsafe {
        // Work in real pixels on every monitor, whatever its scaling. This
        // fails harmlessly when the program's manifest has already said so.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub fn run() -> i32 {
    crate::log::init();
    std::panic::set_hook(Box::new(|info| crate::log!("panic: {info}")));
    let args: Vec<String> = std::env::args().skip(1).collect();
    crate::log!("Coalesce {VERSION} starting ({})", args.join(" "));
    set_dpi_awareness();

    if let Some(i) = args.iter().position(|a| a == "--test-window") {
        return selftest::test_window(args.get(i + 1).map(String::as_str).unwrap_or("A"));
    }
    if let Some(i) = args.iter().position(|a| a == "--self-test") {
        return selftest::run(args.get(i + 1).map(std::path::PathBuf::from));
    }
    if let Some(i) = args.iter().position(|a| a == "--self-test-update") {
        return selftest::update_swap(args.get(i + 1).map(std::path::PathBuf::from));
    }
    if args.iter().any(|a| a == "--self-test-fetch") {
        return selftest::fetch();
    }
    if args.iter().any(|a| a == "--uninstall") {
        install::uninstall();
        unsafe {
            MessageBoxW(None, w!("Coalesce has been removed."), w!("Coalesce"), MB_OK | MB_ICONINFORMATION);
        }
        return 0;
    }
    if let install::Installed::Handed = install::ensure_installed(&args) {
        return 0;
    }
    let handover = args.iter().any(|a| a == "--installed" || a == "--updated" || a == "--restarted");
    let Some(_instance) = install::acquire_single_instance(handover) else {
        crate::log!("already running; exiting");
        return 0;
    };
    install::cleanup();

    // From here on this is the app itself, which runs unseen. If it ever
    // falls over it takes its icon away, starts a fresh copy and leaves
    // quietly, rather than lying dead where nobody would notice.
    let crash_test = args.iter().any(|a| a == "--self-test-crash");
    if crash_test {
        crate::recover::forget();
    }
    std::panic::set_hook(Box::new(|info| {
        crate::log!("panic: {info}");
        let hwnd = MAIN_WINDOW.load(Ordering::Relaxed);
        if hwnd != 0 {
            tray::remove_for(HWND(hwnd as *mut core::ffi::c_void));
        }
        crate::recover::after_crash(install::start_again);
        // Go at once. An orderly exit would run clean-up code in a program
        // that is no longer in a fit state for it, and letting the panic
        // run its course would end in Windows reporting a crash.
        unsafe {
            let _ = TerminateProcess(GetCurrentProcess(), 1);
        }
        std::process::exit(1);
    }));

    let settings = Settings::load();
    let updater = Updater::new();
    let Some(hwnd) = start_app(&settings, &updater, false) else { return 1 };
    if crash_test {
        unsafe {
            SetTimer(Some(hwnd), TIMER_CRASH, 1500, None);
        }
    }

    // Nothing is shown on opening: not at sign-in, and not after an update,
    // which the log and the version in the menu record. A copy run from
    // where it is, for testing, does not register itself to start either.
    if settings.launch_at_login.is_none() && !install::portable(&args) {
        first_run();
    }
    with_app(|app| app.sync_snap());
    if settings.auto_update {
        updater.check_in_background();
    }

    message_loop();
    stop_app();
    crate::log!("Coalesce exiting");
    0
}

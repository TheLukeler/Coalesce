//! The brain of the app, with no operating-system code in it. The platform
//! layer feeds it events (a window started moving, was minimized, closed…)
//! and carries out the commands it returns. Keeping it pure means the whole
//! behaviour can be tested, and replayed in the simulator, on any machine.

use std::collections::HashMap;

use crate::geom::{Point, Rect, Side};
use crate::glow::{GlowScene, Link, Shape, ShapeKind};
use crate::layout::{Group, Removal, WinId};
use crate::snap::{build_proposal, find_candidate, Proposal, SnapParams, WindowInfo};

#[derive(Clone, Debug, PartialEq)]
pub struct EngineConfig {
    pub enabled: bool,
    /// Space between grouped windows, in design pixels.
    pub gap: f64,
    /// How close two edges must be to snap, in design pixels.
    pub snap_distance: f64,
    pub animate: bool,
    /// Draw the liquid glass at all.
    pub glow: bool,
    /// Keep a frame of glass around every group. With this off the glass
    /// only shows while windows are coming together, then fades.
    pub frame: bool,
    pub group_minimize: bool,
    pub group_raise: bool,
    pub anim_secs: f64,
    /// Corner radius used for the glass, in design pixels.
    pub corner_radius: f64,
    /// How fast a group can be dragged, in design pixels a second, before its
    /// frame starts to fade. The frame is drawn by us and the windows by
    /// their own apps, so at speed the two visibly part company.
    pub follow_speed: f64,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            gap: 12.0,
            snap_distance: 40.0,
            animate: true,
            glow: true,
            frame: true,
            group_minimize: true,
            group_raise: true,
            anim_secs: 0.22,
            corner_radius: 10.0,
            follow_speed: 1300.0,
        }
    }
}

/// What the engine needs to know about the screen.
pub trait Desktop {
    /// Ordinary visible windows, front to back.
    fn windows(&self) -> Vec<WindowInfo>;
    /// Can this window be moved and resized by us?
    fn can_manage(&self, id: WinId) -> bool;
    /// Usable area (no taskbar, Dock or menu bar) of the screen nearest `near`.
    fn work_area(&self, near: &Rect) -> Rect;
    /// Desktop units per design pixel on the screen nearest `near`.
    fn scale(&self, near: &Rect) -> f64;
    /// Where the mouse is, if that is known.
    fn cursor(&self) -> Option<Point> {
        None
    }
    /// Could this window join another that is dropped on its title bar? Unlike
    /// [`Desktop::can_manage`] this is also true of a maximized window.
    fn can_merge(&self, id: WinId) -> bool {
        self.can_manage(id)
    }
    /// Does the system maximize a window that is dragged to the top edge?
    fn edge_maximizes(&self) -> bool {
        true
    }
    /// Is this window in the system's own maximized state?
    fn is_maximized(&self, _id: WinId) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Mods {
    /// Pull the dragged window out of its group (Alt / Option).
    pub detach: bool,
    /// Do not snap at all for now (Shift).
    pub bypass: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Move and resize a window. `last` is false for in-between steps of an
    /// animation or a live follow, where speed matters more than precision.
    SetFrame { id: WinId, rect: Rect, last: bool },
    Minimize(WinId),
    Restore(WinId),
    /// Take a window out of the maximized state, straight to this frame.
    Unmaximize { id: WinId, rect: Rect },
    /// Bring `ids` up to sit directly behind `leader`, without taking focus.
    Raise { ids: Vec<WinId>, leader: WinId },
    /// Show this picture of the glass on a layer, or take the layer away.
    /// Layer 0 is the liquid between two loose windows; any other number is
    /// the standing frame of the group with that id. The picture belongs
    /// directly above the highest of the windows in `above`.
    Glass { layer: u32, scene: Option<GlowScene>, above: Vec<WinId> },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum DragMode {
    /// Not yet clear whether this is a move or a resize.
    Pending,
    /// A loose window being moved: look for something to snap to.
    Free,
    /// A grouped window being moved: the whole group comes along.
    GroupMove(u32),
    /// A grouped window being resized: its neighbours give or take space.
    GroupResize(u32),
    /// A grouped window being pulled out on its own. The liquid still has
    /// hold of it: let go now and it springs back, pull further and it tears.
    Tearing(u32),
    Ignored,
}

struct Drag {
    id: WinId,
    start: Rect,
    rect: Rect,
    last_time: f64,
    speed: f64,
    mode: DragMode,
    excluded: Vec<WinId>,
    /// Windows with edges that cannot be snapped to, such as maximized ones.
    unfit: Vec<WinId>,
    /// A grouped window changed size between two updates of a move. Either it
    /// crossed to a screen with another scale, or the system has just taken
    /// it (to maximize or tile it); the next update tells which.
    jumped: bool,
    /// Size to give the window back if it was pulled out of a group.
    restore: Option<(f64, f64)>,
    sticky: Option<(WinId, Side)>,
    proposal: Option<Proposal>,
    /// Nothing is offered to snap to before this time. Set when a window
    /// tears free of its group, so that it is not at once offered the very
    /// place it has just left.
    quiet_until: f64,
}

struct Anim {
    id: WinId,
    from: Rect,
    to: Rect,
    start: f64,
    dur: f64,
}

/// A value on a spring: it chases its goal, overshoots a little and settles.
/// This is what gives the glass its wobble.
#[derive(Clone, Copy, Debug)]
struct Spring {
    x: f64,
    v: f64,
}

impl Spring {
    fn at(x: f64) -> Self {
        Self { x, v: 0.0 }
    }

    fn rests_at(&self, goal: f64) -> bool {
        (self.x - goal).abs() < 0.003 && self.v.abs() < 0.03
    }

    /// `omega` is how stiff the spring is, `zeta` how quickly it stops
    /// bouncing (1 is no bounce at all).
    fn step(&mut self, goal: f64, omega: f64, zeta: f64, dt: f64) {
        let steps = (dt / 0.004).ceil().max(1.0);
        let h = dt / steps;
        for _ in 0..steps as usize {
            let a = omega * omega * (goal - self.x) - 2.0 * zeta * omega * self.v;
            self.v += a * h;
            self.x += self.v * h;
        }
        if self.rests_at(goal) {
            *self = Spring::at(goal);
        }
    }
}

/// How strongly a bridge pulls once two windows are joined.
const PULL_JOINED: f64 = 2.3;

/// The liquid between two facing edges.
#[derive(Clone, Copy, Debug)]
struct Bond {
    pull: Spring,
    spread: Spring,
}

impl Bond {
    fn joined() -> Self {
        Self { pull: Spring::at(PULL_JOINED), spread: Spring::at(1.0) }
    }

    fn link(&self, a: usize, b: usize, side: Side) -> Link {
        Link { a, b, side, pull: fine(self.pull.x.max(0.0)), spread: fine(self.spread.x.clamp(0.0, 1.0)) }
    }
}

/// Round away noise far too small to see, so a picture that has stopped
/// changing compares equal to the one before it.
fn fine(v: f64) -> f64 {
    (v * 1024.0).round() / 1024.0
}

/// The window in hand reaching for another one.
struct Approach {
    target: WinId,
    side: Side,
    /// The group the target belongs to, if it is in one.
    group: Option<u32>,
    bond: Bond,
    /// How far the band of glass has grown round the loose windows.
    grow: Spring,
    /// How strongly their glass shows.
    presence: f64,
    /// The window in hand, and where it is.
    held_id: WinId,
    held: Rect,
    target_rect: Rect,
    ghost: Option<Rect>,
    /// 1, or less while the window is moving too fast for its glass to keep up.
    calm: f64,
    scale: f64,
    /// 0 at the edge of reach, 1 where a drop would snap.
    nearness: f64,
    /// How narrow the liquid is drawn out: 1 up close, less when stretched.
    thin: f64,
    snapping: bool,
    /// Set when this is a seam that has just been broken: where it ran, and
    /// when it broke.
    broken: Option<(Rect, f64)>,
    /// False once the drag is over or the target is out of reach; the liquid
    /// is then letting go and fading.
    live: bool,
}

impl Approach {
    /// The drops a broken seam bursts into.
    fn drops(&self, now: f64) -> Vec<Rect> {
        let Some((seam, at)) = self.broken else { return Vec::new() };
        let age = ((now - at) / BREAK_SECS).clamp(0.0, 1.0);
        let axis = self.side.axis();
        let cross = axis.cross();
        let (len, mid) = (seam.extent(cross), seam.start(axis) + seam.extent(axis) / 2.0);
        let n = ((len / (46.0 * self.scale)).round() as usize).clamp(4, 14);
        (0..n)
            .map(|i| {
                // Scattered, but the same way every time.
                let a = (i as f64 * 2.399).sin();
                let b = (i as f64 * 5.17 + 1.3).sin();
                let u = (i as f64 + 0.5 + 0.3 * a) / n as f64;
                let out = ease_out(age);
                let size = (8.0 + 3.5 * b) * self.scale * (1.0 - age).powf(0.7);
                // Each strand lets go of one side and is drawn into the other.
                let pull = if b < 0.0 { -1.0 } else { 1.0 } * 17.0 * age.powf(1.6);
                let x = mid + (b * 5.0 * out + pull) * self.scale;
                let y = seam.start(cross) + u * len + a * 20.0 * self.scale * out;
                let (x, y) = if axis == crate::geom::Axis::H { (x, y) } else { (y, x) };
                Rect::new(x - size / 2.0, y - size / 2.0, size, size)
            })
            .filter(|r| r.w > 1.5)
            .collect()
    }

    /// Where pull, spread, band growth and presence are heading.
    fn goals(&self) -> (f64, f64, f64, f64) {
        if !self.live {
            return (0.0, 0.08, self.grow.x, 0.0);
        }
        if self.snapping {
            return (PULL_JOINED, 0.26, 1.0, 1.0);
        }
        let n = self.nearness;
        let reach = 1.0 - (1.0 - n).powi(3);
        (0.985 * reach, (0.06 + 0.12 * n) * self.thin, 0.4 + 0.6 * n, 0.3 + 0.7 * n)
    }
}

/// How long the drops from a broken seam last.
const BREAK_SECS: f64 = 0.55;

/// A seam between two windows of a group, as something to take hold of:
/// dragged it resizes both sides, clicked it breaks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Seam {
    pub gid: u32,
    /// The window on its left or upper side, and which side of it this is.
    pub id: WinId,
    pub side: Side,
    pub rect: Rect,
}

/// A seam in the user's hand, and how far it has been moved.
struct SeamDrag {
    gid: u32,
    id: WinId,
    side: Side,
    applied: f64,
}

/// How long the window in hand must be held over a title bar before the glass
/// pours and a drop would merge the two.
const MERGE_HOLD: f64 = 0.45;
/// Slower than this, in design pixels a second, is holding still.
const HOLD_SPEED: f64 = 90.0;
/// Height of the strip along the top of a window that counts as its title
/// bar, in design pixels.
const TITLE_BAR: f64 = 40.0;
/// The very top of that strip is left alone: that is where a window is
/// dragged to maximize it.
const TOP_EDGE: f64 = 4.0;

/// The window in hand is being held over another window's title bar. Glass
/// runs along the bar while it is held there, then pours down over the half
/// of the space the window would take.
struct Merge {
    target: WinId,
    target_rect: Rect,
    /// Where the window in hand would land.
    dest: Rect,
    held: Rect,
    /// Where along the bar the glass wells up.
    at: f64,
    /// How long it has been held there, 0..1.
    hold: f64,
    proposal: Option<Proposal>,
    /// How far the glass has slid across to its half, and fallen to fill it.
    slide: Spring,
    fall: Spring,
    grow: Spring,
    presence: f64,
    scale: f64,
    live: bool,
}

impl Merge {
    fn armed(&self) -> bool {
        self.hold >= 1.0
    }

    /// The pieces of glass: the sheet itself, and the swollen drop it ends in
    /// while it pours. The drop is as wide as the sheet, so together they are
    /// one sheet with a round lower edge, which squares off as it fills.
    fn panes(&self, radius: f64) -> Vec<(Rect, u16)> {
        let s = self.scale;
        let m = 6.0 * s;
        let t = &self.target_rect;
        // Spreading both ways along the bar from where the cursor is.
        let k = ease_out(self.hold);
        let (x0, x1) = (self.at + (t.x + m - self.at) * k, self.at + (t.right() - m - self.at) * k);
        let (y0, y1) = (t.y + m, t.y + m + 28.0 * s);
        let to = self.dest.inflate(-m);
        let (a, b) = (self.slide.x, self.fall.x);
        let mix = |p: f64, q: f64, u: f64| p + (q - p) * u;
        let sheet = Rect::from_edges(
            mix(x0, to.x, a),
            mix(y0, to.y, a),
            mix(x1, to.right(), a),
            mix(y1, to.bottom(), b).max(y1),
        );
        // A ribbon with round ends along the bar, and nearly square in place.
        let ends = mix(14.0 * s, radius, b.clamp(0.0, 1.0));
        let bulge = (b * (1.0 - b)).max(0.0) * 4.0;
        let drop = (bulge.powf(0.6) * sheet.w / 2.0).min(sheet.h / 2.0);
        let mut out = Vec::new();
        if drop > ends {
            let body = Rect::from_edges(sheet.x, sheet.y, sheet.right(), sheet.bottom() - drop);
            out.push((body, ends));
            out.push((Rect::from_edges(sheet.x, sheet.bottom() - 2.0 * drop, sheet.right(), sheet.bottom()), drop));
        } else {
            out.push((sheet, ends));
        }
        out.into_iter().filter(|(r, _)| r.w > 1.0 && r.h > 1.0).map(|(r, c)| (r, c.round() as u16)).collect()
    }
}

/// How far a window must be moved for its title bar to be within reach of
/// the mouse on the screen `work`. Zero when it already is.
fn out_of_reach(r: &Rect, work: &Rect, scale: f64) -> (f64, f64) {
    let grab = (120.0 * scale).min(r.w * 0.5);
    let dx = if r.right() < work.x + grab {
        work.x + grab - r.right()
    } else if r.x > work.right() - grab {
        work.right() - grab - r.x
    } else {
        0.0
    };
    let dy = if r.y < work.y - 10.0 * scale {
        work.y - r.y
    } else if r.y > work.bottom() - 40.0 * scale {
        work.bottom() - 40.0 * scale - r.y
    } else {
        0.0
    };
    (dx, dy)
}

/// A join that has been made but whose liquid is still spreading along it.
struct Seal {
    a: WinId,
    b: WinId,
    /// The side of `a` that faces `b`.
    side: Side,
    bond: Bond,
}

/// A window being pulled out of its group, still held by the liquid.
struct Tether {
    gid: u32,
    id: WinId,
    bond: Bond,
    /// 0 in its place, 1 at the point of tearing.
    stretch: f64,
    calm: f64,
}

/// The standing frame of glass round one group.
struct FrameFx {
    /// Thickness of the band, as a fraction of its resting thickness.
    grow: Spring,
    alpha: f64,
    seals: Vec<Seal>,
    scale: f64,
    /// What the platform was last told to show.
    sent: Option<(GlowScene, Vec<WinId>)>,
}

impl FrameFx {
    fn new(scale: f64) -> Self {
        Self { grow: Spring::at(1.0), alpha: 0.0, seals: Vec::new(), scale, sent: None }
    }
}

pub struct Engine {
    cfg: EngineConfig,
    groups: Vec<Group>,
    next_group: u32,
    drag: Option<Drag>,
    anims: Vec<Anim>,
    approach: Option<Approach>,
    merge: Option<Merge>,
    tether: Option<Tether>,
    seam: Option<SeamDrag>,
    /// Windows that have just left a group, to be brought back if that has
    /// left them somewhere the mouse cannot reach.
    rescue: Vec<WinId>,
    frames: HashMap<u32, FrameFx>,
    loose_sent: Option<(GlowScene, Vec<WinId>)>,
    /// The frame each grouped window had before it joined.
    floating: HashMap<WinId, Rect>,
    verify_at: Option<f64>,
    retries: HashMap<u32, u8>,
    last_cmd: HashMap<u32, f64>,
    /// Where a window actually came to rest when it would not go exactly
    /// where it was asked. Terminals, for one, only resize in whole
    /// character cells. That resting place is accepted as correct.
    settled: HashMap<WinId, Rect>,
    focus_group: Option<u32>,
    now: f64,
    /// When the hold over a title bar was last counted.
    ticked: f64,
}

fn ease_out(t: f64) -> f64 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

impl Engine {
    pub fn new(cfg: EngineConfig) -> Self {
        Self {
            cfg,
            groups: Vec::new(),
            next_group: 1,
            drag: None,
            anims: Vec::new(),
            approach: None,
            merge: None,
            tether: None,
            seam: None,
            rescue: Vec::new(),
            frames: HashMap::new(),
            loose_sent: None,
            floating: HashMap::new(),
            verify_at: None,
            retries: HashMap::new(),
            last_cmd: HashMap::new(),
            settled: HashMap::new(),
            focus_group: None,
            now: 0.0,
            ticked: 0.0,
        }
    }

    pub fn config(&self) -> &EngineConfig {
        &self.cfg
    }

    pub fn set_config(&mut self, cfg: EngineConfig) {
        self.cfg = cfg;
    }

    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    pub fn group_of(&self, id: WinId) -> Option<&Group> {
        self.groups.iter().find(|g| g.contains(id))
    }

    pub fn grouped_ids(&self) -> Vec<WinId> {
        self.groups.iter().flat_map(|g| g.members()).collect()
    }

    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Is this window moving because *we* are moving it? Platforms that find
    /// drags by watching for windows that move need to tell the two apart.
    pub fn is_settling(&self, id: WinId) -> bool {
        if self.anims.iter().any(|a| a.id == id) {
            return true;
        }
        self.group_of(id)
            .and_then(|g| self.last_cmd.get(&g.id))
            .is_some_and(|t| self.now - t < self.settle_time() + 0.4)
    }

    pub fn dragged(&self) -> Option<WinId> {
        self.drag.as_ref().map(|d| d.id)
    }

    /// True while animations, the glass or a pending check need `tick`
    /// called at display rate.
    pub fn wants_ticks(&self) -> bool {
        !self.anims.is_empty()
            || self.verify_at.is_some()
            || self.approach.is_some()
            || self.merge.is_some()
            || !self.rescue.is_empty()
            || self.tether.is_some()
            || (self.cfg.glow && self.frames.keys().any(|gid| self.frame_moving(*gid)))
    }

    /// Apply a change of settings to what is on screen right away.
    pub fn refresh(&mut self, now: f64) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        self.push_glass(&mut out);
        out
    }

    fn group_index(&self, gid: u32) -> Option<usize> {
        self.groups.iter().position(|g| g.id == gid)
    }

    fn params(&self, scale: f64) -> SnapParams {
        SnapParams::scaled(scale, self.cfg.gap, self.cfg.snap_distance)
    }

    /// Where a window is right now as far as we know: mid-animation, or at
    /// rest in its group.
    fn current_rect(&self, id: WinId) -> Option<Rect> {
        if let Some(a) = self.anims.iter().find(|a| a.id == id) {
            let t = ((self.now - a.start) / a.dur).clamp(0.0, 1.0);
            return Some(Rect::lerp(&a.from, &a.to, ease_out(t)));
        }
        self.group_of(id).and_then(|g| g.rect_of(id))
    }

    fn advance(&mut self, now: f64) {
        let dt = (now - self.now).clamp(0.0, 0.1);
        self.now = now;
        if dt <= 0.0 {
            return;
        }
        // Liquid that is letting go stays round the window it was on, even if
        // that window is now on its way somewhere (back to its old size after
        // being torn out of a group and dropped).
        let on_its_way = |id: WinId| {
            self.anims.iter().find(|a| a.id == id).map(|a| {
                let t = ((now - a.start) / a.dur).clamp(0.0, 1.0);
                Rect::lerp(&a.from, &a.to, ease_out(t))
            })
        };
        let riding = self.approach.as_ref().filter(|ap| !ap.live).map(|ap| (on_its_way(ap.held_id), on_its_way(ap.target)));
        if let Some(ap) = self.approach.as_mut() {
            if let Some((held, target)) = riding {
                ap.held = held.unwrap_or(ap.held);
                ap.target_rect = target.unwrap_or(ap.target_rect);
            }
            let (pull, spread, grow, presence) = ap.goals();
            ap.bond.pull.step(pull, 15.0, 0.55, dt);
            ap.bond.spread.step(spread, 11.0, 0.85, dt);
            ap.grow.step(grow, 18.0, 0.7, dt);
            let rate = match ap.broken {
                // A broken seam stays long enough for the break to be seen.
                Some((_, at)) if now - at < BREAK_SECS * 0.85 => 0.0,
                _ if presence > ap.presence => 16.0,
                _ => 8.0,
            };
            ap.presence += (presence - ap.presence) * (1.0 - (-dt * rate).exp());
            if (ap.presence - presence).abs() < 0.004 {
                ap.presence = presence;
            }
            if !ap.live && ap.presence <= 0.0 {
                self.approach = None;
            }
        }
        if let Some(m) = self.merge.as_mut() {
            let pour = if m.live && m.armed() { 1.0 } else if m.live { 0.0 } else { m.slide.x };
            m.slide.step(pour, 15.0, 0.75, dt);
            m.fall.step(if m.live { pour } else { m.fall.x }, 9.5, 0.68, dt);
            m.grow.step(if m.live { 1.0 } else { m.grow.x }, 18.0, 0.6, dt);
            let goal = if m.live { 1.0 } else { 0.0 };
            m.presence += (goal - m.presence) * (1.0 - (-dt * 13.0).exp());
            if (m.presence - goal).abs() < 0.004 {
                m.presence = goal;
            }
            if !m.live && m.presence <= 0.0 {
                self.merge = None;
            }
        }
        if let Some(t) = self.tether.as_mut() {
            // The further it is pulled, the thinner the liquid is drawn out,
            // until only the middle of each bridge still holds.
            let f = t.stretch.clamp(0.0, 1.0);
            t.bond.pull.step(1.1 + 1.2 * (1.0 - f) * (1.0 - f), 18.0, 0.7, dt);
            t.bond.spread.step(1.0 - 0.72 * f, 14.0, 0.8, dt);
        }
        let gids: Vec<u32> = self.frames.keys().copied().collect();
        for gid in gids {
            let goal = self.frame_goal(gid);
            let flying: Vec<WinId> = self.anims.iter().map(|a| a.id).collect();
            let fx = self.frames.get_mut(&gid).unwrap();
            fx.grow.step(1.0, 21.0, 0.45, dt);
            let rate = if goal > fx.alpha { 14.0 } else { 11.0 };
            fx.alpha += (goal - fx.alpha) * (1.0 - (-dt * rate).exp());
            if (fx.alpha - goal).abs() < 0.004 {
                fx.alpha = goal;
            }
            for seal in fx.seals.iter_mut() {
                seal.bond.pull.step(PULL_JOINED, 15.0, 0.55, dt);
                seal.bond.spread.step(1.0, 10.0, 0.9, dt);
            }
            // A seal is done once both windows have arrived and the liquid
            // has spread the whole length of the seam.
            fx.seals.retain(|s| {
                flying.contains(&s.a) || flying.contains(&s.b) || !s.bond.spread.rests_at(1.0)
            });
        }
    }

    /// Move a window to `to`, smoothly if animations are on.
    fn move_window(&mut self, id: WinId, from: Rect, to: Rect, out: &mut Vec<Command>) {
        self.anims.retain(|a| a.id != id);
        if self.cfg.animate && !from.approx_eq(&to, 1.0) {
            self.anims.push(Anim { id, from, to, start: self.now, dur: self.cfg.anim_secs });
        } else {
            out.push(Command::SetFrame { id, rect: to, last: true });
        }
    }

    fn settle_time(&self) -> f64 {
        if self.cfg.animate {
            self.cfg.anim_secs
        } else {
            0.0
        }
    }

    fn touch(&mut self, gid: u32) {
        self.last_cmd.insert(gid, self.now);
        self.retries.remove(&gid);
        // The layout changed, so earlier resting places no longer apply.
        if let Some(i) = self.group_index(gid) {
            for m in self.groups[i].members() {
                self.settled.remove(&m);
            }
        }
        self.verify_at = Some(self.now + self.settle_time() + 0.15);
    }

    // ------------------------------------------------------------------
    // Dragging
    // ------------------------------------------------------------------

    pub fn drag_start(&mut self, id: WinId, rect: Rect, now: f64) {
        self.advance(now);
        self.anims.retain(|a| a.id != id);
        self.drag = Some(Drag {
            id,
            start: rect,
            rect,
            last_time: now,
            speed: 0.0,
            mode: DragMode::Pending,
            excluded: Vec::new(),
            unfit: Vec::new(),
            jumped: false,
            restore: None,
            sticky: None,
            proposal: None,
            quiet_until: f64::MIN,
        });
    }

    pub fn drag_update(
        &mut self,
        rect: Rect,
        mods: Mods,
        desk: &dyn Desktop,
        now: f64,
    ) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        let Some(drag) = self.drag.as_mut() else { return out };
        let id = drag.id;

        let dt = now - drag.last_time;
        if dt > 0.0005 {
            // The fastest-moving edge, so that a resize counts as well as a move.
            let dist = rect.max_edge_delta(&drag.rect);
            let inst = dist / dt;
            drag.speed += (inst - drag.speed) * (1.0 - (-dt * 20.0).exp());
            drag.last_time = now;
        }
        let resized = (rect.w - drag.rect.w).abs() > 2.0 || (rect.h - drag.rect.h).abs() > 2.0;
        drag.rect = rect;
        // A grouped window that changes size has perhaps been maximized, sent
        // full screen or tiled by the system. The group must not follow it
        // there: that would throw the other windows off the screen.
        if resized && self.group_of(id).is_some() {
            if !desk.can_manage(id) {
                return self.window_gone(id, now);
            }
            if let Some(d) = self.drag.as_mut() {
                if matches!(d.mode, DragMode::GroupMove(_)) && !d.jumped {
                    d.jumped = true;
                    return out;
                }
            }
        }
        let Some(drag) = self.drag.as_mut() else { return out };
        drag.jumped = false;

        if drag.mode == DragMode::Pending {
            let s = drag.start;
            let still = |a: f64, b: f64| (a - b).abs() <= 1.5;
            let moved = !still(rect.x, s.x) || !still(rect.y, s.y);
            let sized = !still(rect.w, s.w) || !still(rect.h, s.h);
            if !moved && !sized {
                return out;
            }
            // A resize keeps the opposite edge where it was. A window whose
            // size changes while every edge moves is being *moved*: Windows
            // and macOS both shrink a maximized or tiled window back to its
            // normal size the moment it is dragged away.
            let anchored_x = still(rect.w, s.w) || still(rect.x, s.x) || still(rect.right(), s.right());
            let anchored_y = still(rect.h, s.h) || still(rect.y, s.y) || still(rect.bottom(), s.bottom());
            let resized = sized && anchored_x && anchored_y;
            let gid = self.groups.iter().find(|g| g.contains(id)).map(|g| g.id);
            let drag = self.drag.as_mut().unwrap();
            drag.mode = match (gid, resized) {
                (Some(g), true) => DragMode::GroupResize(g),
                (Some(g), false) => DragMode::GroupMove(g),
                (None, true) => DragMode::Ignored,
                (None, false) => DragMode::Free,
            };
            if let Some(g) = gid {
                // Do not fight animations still running for this group.
                let members = self.groups[self.group_index(g).unwrap()].members();
                self.anims.retain(|a| !members.contains(&a.id));
            }
        }

        match self.drag.as_ref().unwrap().mode {
            DragMode::GroupMove(gid) => {
                if mods.detach {
                    if let Some(d) = self.drag.as_mut() {
                        d.mode = DragMode::Tearing(gid);
                    }
                    self.tether = Some(Tether { gid, id, bond: Bond::joined(), stretch: 0.0, calm: 1.0 });
                    self.update_tearing(gid, rect, mods, desk, &mut out);
                } else {
                    self.follow_move(gid, id, rect, false, &mut out);
                }
            }
            DragMode::Tearing(gid) => self.update_tearing(gid, rect, mods, desk, &mut out),
            DragMode::GroupResize(gid) => self.follow_resize(gid, id, rect, &mut out),
            DragMode::Free => self.update_free(rect, mods, desk, &mut out),
            DragMode::Pending | DragMode::Ignored => {}
        }
        if let Some(DragMode::GroupMove(gid) | DragMode::GroupResize(gid) | DragMode::Tearing(gid)) =
            self.drag.as_ref().map(|d| d.mode)
        {
            if let Some(fx) = self.frames.get_mut(&gid) {
                fx.scale = desk.scale(&rect);
            }
        }
        self.push_glass(&mut out);
        out
    }

    pub fn drag_end(
        &mut self,
        rect: Rect,
        cursor: Point,
        mods: Mods,
        desk: &dyn Desktop,
        now: f64,
    ) -> Vec<Command> {
        // If the window changed size at the very moment of the drop, the
        // system claimed it (dropped on a screen edge to tile or maximize).
        // Leave it to the system.
        let mut mods = mods;
        if let Some(d) = &self.drag {
            let claimed = (rect.w - d.rect.w).abs() > 2.0 || (rect.h - d.rect.h).abs() > 2.0;
            if d.mode == DragMode::Free && claimed {
                mods.bypass = true;
            }
            if matches!(d.mode, DragMode::GroupMove(_)) && (claimed || d.jumped) {
                let id = d.id;
                return self.window_gone(id, now);
            }
        }
        // One last update so the decision uses the final position.
        let mut out = self.drag_update(rect, mods, desk, now);
        let Some(drag) = self.drag.take() else { return out };
        match drag.mode {
            DragMode::Free => match drag.proposal {
                Some(p) if !mods.bypass && self.cfg.enabled => {
                    self.commit(drag.id, drag.restore, rect, p, desk, &mut out)
                }
                _ => {
                    self.let_go();
                    if let Some((w, h)) = drag.restore {
                        // Pulled out of a group and dropped loose: give it its
                        // old size back, keeping it under the cursor.
                        let rel = if rect.w > 0.0 {
                            ((cursor.x - rect.x) / rect.w).clamp(0.0, 1.0)
                        } else {
                            0.5
                        };
                        let work = desk.work_area(&rect);
                        let to = Rect::new(cursor.x - rel * w, rect.y, w, h);
                        let to = Rect::new(
                            to.x.max(work.x - w * 0.5).min(work.right() - w * 0.5),
                            to.y.max(work.y),
                            w,
                            h,
                        )
                        .round();
                        self.move_window(drag.id, rect, to, &mut out);
                        // With animations off it is there already, and so
                        // is what is left of its glass.
                        if !self.anims.iter().any(|a| a.id == drag.id) {
                            if let Some(ap) = self.approach.as_mut().filter(|ap| ap.held_id == drag.id) {
                                ap.held = to;
                            }
                        }
                    }
                }
            },
            DragMode::GroupMove(gid) => {
                self.follow_move(gid, drag.id, rect, true, &mut out);
                self.touch(gid);
                self.keep_in_reach(gid, desk, &mut out);
            }
            DragMode::GroupResize(gid) => {
                if let Some(i) = self.group_index(gid) {
                    for (m, r) in self.groups[i].layout() {
                        out.push(Command::SetFrame { id: m, rect: r, last: true });
                    }
                    self.touch(gid);
                }
            }
            DragMode::Tearing(gid) => self.spring_back(gid, drag.id, rect, &mut out),
            DragMode::Pending | DragMode::Ignored => {}
        }
        self.push_glass(&mut out);
        out
    }

    /// Abandon a drag whose end was never reported. Whatever the group looked
    /// like at that moment is made final, and nothing snaps.
    pub fn drag_cancel(&mut self, now: f64) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        let Some(drag) = self.drag.take() else { return out };
        self.let_go();
        if let DragMode::Tearing(gid) = drag.mode {
            self.spring_back(gid, drag.id, drag.rect, &mut out);
        }
        if let DragMode::GroupMove(gid) | DragMode::GroupResize(gid) = drag.mode {
            if let Some(i) = self.group_index(gid) {
                for (m, r) in self.groups[i].layout() {
                    if m != drag.id {
                        out.push(Command::SetFrame { id: m, rect: r, last: true });
                    }
                }
                self.touch(gid);
            }
        }
        self.push_glass(&mut out);
        out
    }

    fn follow_move(&mut self, gid: u32, id: WinId, rect: Rect, last: bool, out: &mut Vec<Command>) {
        let Some(i) = self.group_index(gid) else { return };
        let Some(expected) = self.groups[i].rect_of(id) else { return };
        let (dx, dy) = (rect.x - expected.x, rect.y - expected.y);
        let moved = dx.abs() >= 0.5 || dy.abs() >= 0.5;
        if moved {
            self.groups[i].translate(dx, dy);
        }
        if moved || last {
            for (m, r) in self.groups[i].layout() {
                if m != id {
                    out.push(Command::SetFrame { id: m, rect: r, last });
                }
            }
        }
    }

    fn follow_resize(&mut self, gid: u32, id: WinId, rect: Rect, out: &mut Vec<Command>) {
        let Some(i) = self.group_index(gid) else { return };
        let before = self.groups[i].layout();
        let Some(expected) = self.groups[i].rect_of(id) else { return };
        for side in Side::ALL {
            let delta = rect.edge(side) - expected.edge(side);
            if delta.abs() >= 0.5 {
                self.groups[i].resize_edge(id, side, delta);
            }
        }
        for ((m, new), (_, old)) in self.groups[i].layout().into_iter().zip(before) {
            if m != id && new != old {
                out.push(Command::SetFrame { id: m, rect: new, last: false });
            }
        }
    }

    /// The dragged window leaves its group mid-drag and becomes a loose window.
    fn detach_dragged(&mut self, gid: u32, out: &mut Vec<Command>) {
        let Some(id) = self.drag.as_ref().map(|d| d.id) else { return };
        let restore = self.floating.remove(&id).map(|r| (r.w, r.h));
        self.remove_member(gid, id, out);
        if let Some(d) = self.drag.as_mut() {
            d.mode = DragMode::Free;
            d.restore = restore;
        }
    }

    /// A grouped window is being pulled out with the liquid still holding it.
    /// Nothing else moves. Past a certain distance it tears free.
    fn update_tearing(&mut self, gid: u32, rect: Rect, mods: Mods, desk: &dyn Desktop, out: &mut Vec<Command>) {
        let Some(drag) = self.drag.as_ref() else { return };
        let (id, speed) = (drag.id, drag.speed);
        let scale = desk.scale(&rect);
        let p = self.params(scale);
        let cell = self.group_index(gid).and_then(|i| self.groups[i].rect_of(id));
        let tear = p.release * 1.25;
        let away = cell.map(|c| ((rect.x - c.x).powi(2) + (rect.y - c.y).powi(2)).sqrt());
        if let Some(away) = away.filter(|a| *a <= tear) {
            let calm = 1.0 / (1.0 + (speed / (2.0 * self.cfg.follow_speed * scale)).powi(2));
            if let Some(t) = self.tether.as_mut() {
                t.stretch = away / tear;
                t.calm = if calm > 0.9 { 1.0 } else { calm };
            }
            return;
        }
        // Torn free. The neighbour it shared the most edge with is shown
        // letting go, so the liquid is seen to part rather than just vanish.
        let tether = self.tether.take();
        let hold = self
            .group_index(gid)
            .map(|i| self.groups[i].neighbours(id))
            .unwrap_or_default()
            .into_iter()
            .max_by(|a, b| a.2.total_cmp(&b.2));
        self.detach_dragged(gid, out);
        // Having just been pulled out of this group, it is not offered a way
        // back into it for the rest of this drag.
        let quiet_until = self.now + self.settle_time() + 0.15;
        let left: Vec<WinId> = self.group_index(gid).map(|i| self.groups[i].members()).unwrap_or_default();
        if let Some(d) = self.drag.as_mut() {
            d.quiet_until = quiet_until;
            d.excluded.extend(left);
        }
        if let (Some(t), Some((target, side, _))) = (tether, hold) {
            let target_rect = self
                .current_rect(target)
                .or_else(|| desk.windows().into_iter().find(|w| w.id == target).map(|w| w.rect));
            if let Some(target_rect) = target_rect {
                self.approach = Some(Approach {
                    target,
                    side,
                    group: self.groups.iter().find(|g| g.contains(target)).map(|g| g.id),
                    bond: t.bond,
                    grow: Spring::at(1.0),
                    presence: 1.0,
                    held_id: id,
                    held: rect,
                    target_rect,
                    ghost: None,
                    calm: t.calm,
                    scale,
                    nearness: 0.0,
                    thin: 0.3,
                    snapping: false,
                    broken: None,
                    live: false,
                });
            }
        }
        self.update_free(rect, mods, desk, out);
    }

    /// A window that was pulled a little way out of its group and let go
    /// goes back where it was, and the liquid closes over the seams again.
    fn spring_back(&mut self, gid: u32, id: WinId, rect: Rect, out: &mut Vec<Command>) {
        let tether = self.tether.take();
        let Some(i) = self.group_index(gid) else { return };
        let Some(cell) = self.groups[i].rect_of(id) else { return };
        let neighbours = self.groups[i].neighbours(id);
        self.move_window(id, rect, cell, out);
        if let (Some(t), Some(fx)) = (tether, self.frames.get_mut(&gid)) {
            for (n, side, _) in neighbours {
                fx.seals.retain(|s| !(s.a == n && s.b == id));
                fx.seals.push(Seal { a: n, b: id, side, bond: t.bond });
            }
            fx.grow.v += 3.0;
        }
        self.touch(gid);
    }

    /// Take a window out of a group and let the rest close up.
    fn remove_member(&mut self, gid: u32, id: WinId, out: &mut Vec<Command>) {
        let Some(i) = self.group_index(gid) else { return };
        let before: HashMap<WinId, Rect> = self.groups[i].layout().into_iter().collect();
        self.anims.retain(|a| a.id != id);
        self.rescue.extend(before.keys().copied());
        match self.groups[i].remove(id) {
            Removal::NotFound => {}
            Removal::Dissolved(last) => {
                self.groups.remove(i);
                self.floating.remove(&last);
                self.floating.remove(&id);
                self.settled.remove(&last);
                self.settled.remove(&id);
                self.retries.remove(&gid);
                self.last_cmd.remove(&gid);
                if self.focus_group == Some(gid) {
                    self.focus_group = None;
                }
            }
            Removal::Removed => {
                self.floating.remove(&id);
                self.settled.remove(&id);
                for (m, to) in self.groups[i].layout() {
                    let from = before.get(&m).copied().unwrap_or(to);
                    if from != to {
                        self.move_window(m, from, to, out);
                    }
                }
                self.touch(gid);
                if let Some(fx) = self.frames.get_mut(&gid) {
                    // The frame gives a little as the group closes up.
                    fx.grow.v -= 3.5;
                    fx.seals.retain(|s| s.a != id && s.b != id);
                }
            }
        }
        if self.tether.as_ref().is_some_and(|t| t.gid == gid && (t.id == id || self.group_index(gid).is_none())) {
            self.tether = None;
        }
    }

    /// A group was just put down. If that leaves any of its windows where the
    /// mouse could not get hold of it, slide the whole group back until it can.
    fn keep_in_reach(&mut self, gid: u32, desk: &dyn Desktop, out: &mut Vec<Command>) {
        let Some(i) = self.group_index(gid) else { return };
        let before = self.groups[i].layout();
        let need = |g: &Group| {
            g.layout().into_iter().find_map(|(_, r)| {
                let n = out_of_reach(&r, &desk.work_area(&r), desk.scale(&r));
                (n != (0.0, 0.0)).then_some(n)
            })
        };
        for _ in 0..=before.len() {
            match need(&self.groups[i]) {
                Some((dx, dy)) => self.groups[i].translate(dx, dy),
                None => break,
            }
        }
        if need(&self.groups[i]).is_some() {
            let work = desk.work_area(&self.groups[i].rect);
            self.groups[i].fit_into(&work);
        }
        let after = self.groups[i].layout();
        if after != before {
            for ((m, from), (_, to)) in before.into_iter().zip(after) {
                self.move_window(m, from, to, out);
            }
            self.touch(gid);
        }
    }

    /// Bring back any of these windows that the mouse cannot reach. Returns
    /// how many there were.
    fn bring_back(&mut self, ids: &[WinId], desk: &dyn Desktop, out: &mut Vec<Command>) -> usize {
        let mut moved = 0;
        for w in desk.windows() {
            if !ids.contains(&w.id) || self.group_of(w.id).is_some() {
                continue;
            }
            let work = desk.work_area(&w.rect);
            if out_of_reach(&w.rect, &work, desk.scale(&w.rect)) == (0.0, 0.0) || !desk.can_manage(w.id) {
                continue;
            }
            let fits = Rect::new(w.rect.x, w.rect.y, w.rect.w.min(work.w), w.rect.h.min(work.h));
            self.move_window(w.id, w.rect, fits.clamp_into(&work).round(), out);
            moved += 1;
        }
        moved
    }

    /// From the menu: bring back every window that is out of the mouse's
    /// reach, whoever put it there.
    pub fn bring_back_all(&mut self, desk: &dyn Desktop, now: f64) -> (usize, Vec<Command>) {
        self.advance(now);
        let mut out = Vec::new();
        let gids: Vec<u32> = self.groups.iter().filter(|g| !g.minimized).map(|g| g.id).collect();
        for gid in gids {
            self.keep_in_reach(gid, desk, &mut out);
        }
        let ids: Vec<WinId> = desk.windows().into_iter().map(|w| w.id).collect();
        let n = self.bring_back(&ids, desk, &mut out);
        self.push_glass(&mut out);
        (n, out)
    }

    /// Is the window in hand being held over another window's title bar? If
    /// so, count how long, and once it has been long enough offer to merge.
    /// Returns true while that is what is going on.
    fn update_merge(&mut self, rect: Rect, mods: Mods, desk: &dyn Desktop) -> bool {
        let Some(drag) = self.drag.as_ref() else { return false };
        let (id, speed, quiet) = (drag.id, drag.speed, drag.quiet_until);
        let scale = desk.scale(&rect);
        // A snap already on offer comes first. The title bar under the
        // cursor may well belong to some window far behind the two that are
        // being put together.
        if drag.proposal.is_some() && !self.merge.as_ref().is_some_and(|m| m.live && m.armed()) {
            self.end_merge(Some(rect));
            return false;
        }
        let over = desk.cursor().filter(|_| !mods.bypass && self.cfg.enabled && self.now >= quiet).and_then(|c| {
            let w = desk.windows().into_iter().find(|w| w.id != id && w.rect.contains(c))?;
            let held = self.merge.as_ref().is_some_and(|m| m.live && m.target == w.id && m.armed());
            // Once the glass has poured, a little straying is forgiven.
            let reach = TITLE_BAR * scale * if held { 1.8 } else { 1.0 };
            let top = w.rect.y.max(desk.work_area(&w.rect).y);
            let edge = if desk.edge_maximizes() { TOP_EDGE * scale } else { 0.0 };
            let ok = c.y >= top + edge
                && c.y <= top + reach
                && !drag.excluded.contains(&w.id)
                && !self.anims.iter().any(|a| a.id == w.id)
                && desk.can_merge(w.id);
            ok.then_some((w, c))
        });
        let Some((w, c)) = over else {
            self.end_merge(Some(rect));
            return false;
        };
        let dt = self.now - self.merge.as_ref().filter(|m| m.live && m.target == w.id).map_or(self.now, |_| self.ticked);
        self.ticked = self.now;
        if self.merge.as_ref().is_none_or(|m| !m.live || m.target != w.id) {
            let size = drag.restore.unwrap_or((rect.w, rect.h));
            let work = desk.work_area(&w.rect);
            let group = self.merge_layout(w.id, &w.rect, id, size, &work, scale);
            let Some(dest) = group.as_ref().and_then(|g| g.rect_of(id)) else { return false };
            self.merge = Some(Merge {
                target: w.id,
                target_rect: w.rect.intersect(&work).unwrap_or(w.rect),
                dest,
                held: rect,
                at: c.x,
                hold: 0.0,
                proposal: group.map(|group| Proposal {
                    target: w.id,
                    side: Side::Right,
                    action: crate::snap::Action::NewGroup,
                    group,
                    dest,
                }),
                slide: Spring::at(0.0),
                fall: Spring::at(0.0),
                grow: Spring::at(0.3),
                presence: 0.0,
                scale,
                live: true,
            });
        }
        let Some(m) = self.merge.as_mut() else { return false };
        m.held = rect;
        if !m.armed() {
            m.at = c.x;
            // It has to be held there. Passing over on the way to somewhere
            // else does not count, however slowly.
            if speed < HOLD_SPEED * scale {
                m.hold = (m.hold + dt.clamp(0.0, 0.1) / MERGE_HOLD).min(1.0);
            } else {
                m.hold = (m.hold - dt.clamp(0.0, 0.1) * 3.0).max(0.0);
            }
        }
        true
    }

    /// How the two would share the space: the window in hand always goes on
    /// the right. A window that fills the screen gives up half of it; a
    /// smaller one keeps its size and the other is put beside it.
    fn merge_layout(
        &self,
        target: WinId,
        target_rect: &Rect,
        id: WinId,
        size: (f64, f64),
        work: &Rect,
        scale: f64,
    ) -> Option<Group> {
        let gap = (self.cfg.gap * scale).round();
        if let Some(g) = self.groups.iter().find(|g| g.contains(target)) {
            let mut g = g.clone();
            g.insert_split(target, Side::Right, id).then_some(())?;
            g.enforce_mins();
            g.fit_into(work);
            return Some(g);
        }
        let fills = target_rect.w >= 0.9 * work.w && target_rect.h >= 0.9 * work.h;
        let mut g = if fills {
            // Room for the group's frame all round.
            let m = (gap / 2.0).round();
            let area = work.inflate(-m);
            let half = ((area.w - gap) / 2.0).floor();
            let left = Rect::new(area.x, area.y, area.w - gap - half, area.h);
            Group::pair(self.next_group, target, left, id, half, Side::Right, gap)
        } else {
            let main = size.0.min(work.w * 0.66).max(1.0);
            Group::pair(self.next_group, target, *target_rect, id, main, Side::Right, gap)
        };
        g.enforce_mins();
        g.fit_into(work);
        Some(g)
    }

    fn end_merge(&mut self, held: Option<Rect>) {
        if let Some(m) = self.merge.as_mut() {
            m.live = false;
            m.proposal = None;
            if let Some(r) = held {
                m.held = r;
            }
        }
    }

    fn update_free(&mut self, rect: Rect, mods: Mods, desk: &dyn Desktop, out: &mut Vec<Command>) {
        let _ = out;
        let scale = desk.scale(&rect);
        let p = self.params(scale);
        let merging = self.update_merge(rect, mods, desk);
        let Some(drag) = self.drag.as_mut() else { return };
        if let Some(pr) = self.merge.as_ref().filter(|m| merging && m.armed()).and_then(|m| m.proposal.clone()) {
            // Held on the title bar long enough: that is what a drop does now.
            drag.proposal = Some(pr);
            drag.sticky = None;
            self.release(Some(rect));
            return;
        }
        if mods.bypass || !self.cfg.enabled || self.now < drag.quiet_until {
            drag.proposal = None;
            drag.sticky = None;
            self.release(Some(rect));
            return;
        }
        let id = drag.id;
        // Windows that are still on their way somewhere are not where they
        // will be, so they are not offered as something to snap to yet.
        let mut windows: Vec<WindowInfo> = desk
            .windows()
            .into_iter()
            .filter(|w| w.id != id && !drag.excluded.contains(&w.id) && !drag.unfit.contains(&w.id) && !self.anims.iter().any(|a| a.id == w.id))
            .collect();
        let cand = loop {
            match find_candidate(&rect, &windows, &self.groups, &p, drag.sticky, p.glow_range) {
                Some(c) if !desk.can_manage(c.target) => {
                    drag.unfit.push(c.target);
                    windows.retain(|w| w.id != c.target);
                }
                other => break other,
            }
        };
        let Some(c) = cand else {
            drag.proposal = None;
            drag.sticky = None;
            self.release(Some(rect));
            return;
        };
        let target_rect = windows.iter().find(|w| w.id == c.target).map(|w| w.rect).unwrap_or(rect);
        let was_sticky = drag.sticky == Some((c.target, c.side));
        let snapping = c.dist <= p.distance || (was_sticky && c.dist <= p.release);
        let size = drag.restore.unwrap_or((rect.w, rect.h));
        let proposal = if snapping {
            let work = desk.work_area(&target_rect);
            build_proposal(&c, id, &rect, size, &target_rect, &self.groups, &p, &work, self.next_group)
        } else {
            None
        };
        drag.sticky = proposal.as_ref().map(|_| (c.target, c.side));
        let ghost = proposal.as_ref().map(|pr| pr.dest);
        let snapping = proposal.is_some();
        drag.proposal = proposal;

        // The glass: the window in hand and its target reach for each other,
        // and a ghost shows where the window would land.
        // Only fade the glass of the window in hand once it is moving fast
        // enough to visibly leave it behind.
        let calm = 1.0 / (1.0 + (drag.speed / (2.0 * self.cfg.follow_speed * scale)).powi(2));
        let calm = if calm > 0.9 { 1.0 } else { calm };
        let nearness =
            1.0 - ((c.dist - p.distance) / (p.glow_range - p.distance).max(1.0)).clamp(0.0, 1.0);
        let thin = (1.9 - c.dist / p.release.max(1.0)).clamp(0.2, 1.0);
        let group = self.groups.iter().find(|g| g.contains(c.target)).map(|g| g.id);
        // In a group the target already stands in its frame, wherever an
        // animation has it at this moment.
        let target_rect = if group.is_some() { self.current_rect(c.target).unwrap_or(target_rect) } else { target_rect };
        let fresh = self.approach.as_ref().is_none_or(|a| a.target != c.target || a.side != c.side);
        if fresh {
            // Changing target mid-drag: the glass round the window in hand
            // carries on as it was.
            let (grow, presence) = match &self.approach {
                Some(old) => (old.grow, old.presence),
                None => (Spring::at(0.3), 0.0),
            };
            self.approach = Some(Approach {
                target: c.target,
                side: c.side,
                group,
                bond: Bond { pull: Spring::at(0.0), spread: Spring::at(0.3) },
                grow,
                presence,
                held_id: id,
                held: rect,
                target_rect,
                ghost,
                calm,
                scale,
                nearness,
                thin,
                snapping,
                broken: None,
                live: true,
            });
        } else if let Some(ap) = self.approach.as_mut() {
            ap.group = group;
            ap.held = rect;
            ap.target_rect = target_rect;
            ap.ghost = ghost;
            ap.calm = calm;
            ap.scale = scale;
            ap.nearness = nearness;
            ap.thin = thin;
            ap.snapping = snapping;
            ap.broken = None;
            ap.live = true;
        }
    }

    /// The window in hand has nothing to reach for any more: let the liquid
    /// go. It keeps following the window while it fades.
    fn release(&mut self, held: Option<Rect>) {
        if let Some(ap) = self.approach.as_mut() {
            ap.live = false;
            ap.snapping = false;
            ap.ghost = None;
            if let Some(r) = held {
                ap.held = r;
            }
        }
    }

    /// The drag is over without a join.
    fn let_go(&mut self) {
        self.release(None);
        self.end_merge(None);
    }

    /// The window was dropped on a snap: make the group real.
    fn commit(
        &mut self,
        id: WinId,
        restore: Option<(f64, f64)>,
        rect: Rect,
        p: Proposal,
        desk: &dyn Desktop,
        out: &mut Vec<Command>,
    ) {
        let actual: HashMap<WinId, Rect> = desk.windows().into_iter().map(|w| (w.id, w.rect)).collect();
        let (w, h) = restore.unwrap_or((rect.w, rect.h));
        self.floating.entry(id).or_insert(Rect::new(rect.x, rect.y, w, h));
        if let Some(r) = actual.get(&p.target).filter(|_| !desk.is_maximized(p.target)) {
            self.floating.entry(p.target).or_insert(*r);
        }

        let gid = p.group.id;
        let scale = desk.scale(&p.dest);
        let layout = p.group.layout();
        match self.group_index(gid) {
            Some(i) => self.groups[i] = p.group,
            None => {
                self.groups.push(p.group);
                self.next_group = self.next_group.max(gid) + 1;
            }
        }
        let mut others = Vec::new();
        for (m, to) in layout {
            let from = if m == id { rect } else { actual.get(&m).copied().unwrap_or(to) };
            if m != id {
                others.push(m);
            }
            if desk.is_maximized(m) {
                self.anims.retain(|a| a.id != m);
                out.push(Command::Unmaximize { id: m, rect: to });
                out.push(Command::SetFrame { id: m, rect: to, last: true });
            } else if m == id || !from.approx_eq(&to, 0.5) {
                self.move_window(m, from, to, out);
            }
        }
        if self.cfg.group_raise && !others.is_empty() {
            out.push(Command::Raise { ids: others, leader: id });
        }
        self.focus_group = Some(gid);
        self.touch(gid);

        // The liquid that was reaching across becomes part of the group's
        // frame, where it goes on spreading along the new seam.
        let ap = self.approach.take();
        let poured = self.merge.as_ref().filter(|m| m.live).map(|m| m.presence);
        self.end_merge(None);
        let born = !self.frames.contains_key(&gid);
        let fx = self.frames.entry(gid).or_insert_with(|| FrameFx::new(scale));
        fx.scale = scale;
        let bond = match ap {
            Some(ap) => {
                if born {
                    fx.grow = ap.grow;
                    fx.alpha = ap.presence;
                }
                ap.bond
            }
            None => {
                if let (true, Some(a)) = (born, poured) {
                    fx.alpha = a * 0.5;
                }
                Bond { pull: Spring::at(1.4), spread: Spring::at(0.1) }
            }
        };
        fx.seals.retain(|s| !(s.a == p.target && s.b == id));
        fx.seals.push(Seal { a: p.target, b: id, side: p.side, bond });
        // And the whole frame swells for a moment, like jelly taking a knock.
        fx.grow.v += 4.5;
    }

    // ------------------------------------------------------------------
    // Glass
    // ------------------------------------------------------------------

    /// Thickness of the band of glass round a window, in desktop units. Two
    /// bands exactly fill the gap between neighbours in a group.
    fn band(&self, scale: f64) -> f64 {
        (self.cfg.gap * scale).round() / 2.0
    }

    /// Is a window of this group in the user's hand right now?
    fn dragging_group(&self, gid: u32) -> Option<&Drag> {
        self.drag.as_ref().filter(|d| {
            matches!(d.mode, DragMode::GroupMove(g) | DragMode::GroupResize(g) | DragMode::Tearing(g) if g == gid)
        })
    }

    /// How opaque a group's frame wants to be right now.
    fn frame_goal(&self, gid: u32) -> f64 {
        let Some(g) = self.groups.iter().find(|g| g.id == gid) else { return 0.0 };
        if g.minimized {
            return 0.0;
        }
        let fx = self.frames.get(&gid);
        if !self.cfg.frame {
            // Without a standing frame the glass only shows while something
            // is happening to the group.
            let busy = fx.is_some_and(|f| !f.seals.is_empty() || !f.grow.rests_at(1.0))
                || self.tether.as_ref().is_some_and(|t| t.gid == gid)
                || self.approach.as_ref().is_some_and(|a| a.group == Some(gid))
                || g.members().iter().any(|m| self.anims.iter().any(|a| a.id == *m));
            if !busy {
                return 0.0;
            }
        }
        match self.dragging_group(gid).filter(|d| !matches!(d.mode, DragMode::Tearing(_))) {
            // The windows are moved by their own apps and the frame by us, so
            // at speed the two part company. Fade the frame rather than show it.
            Some(d) => {
                let scale = fx.map(|f| f.scale).unwrap_or(1.0);
                let v = d.speed / (self.cfg.follow_speed * scale).max(1.0);
                let calm = 1.0 / (1.0 + v * v);
                // At an ordinary pace it stays fully there, which also lets
                // the platform carry the same picture along instead of
                // drawing a slightly fainter one every frame.
                if calm > 0.93 {
                    1.0
                } else {
                    calm.max(0.2)
                }
            }
            None => 1.0,
        }
    }

    fn frame_moving(&self, gid: u32) -> bool {
        let Some(fx) = self.frames.get(&gid) else { return false };
        let Some(g) = self.groups.iter().find(|g| g.id == gid) else { return fx.sent.is_some() };
        if g.minimized {
            return fx.sent.is_some();
        }
        !fx.seals.is_empty() || !fx.grow.rests_at(1.0) || fx.alpha != self.frame_goal(gid)
    }

    /// The picture of one group's frame, and the windows it belongs above.
    fn group_scene(&self, gid: u32) -> Option<(GlowScene, Vec<WinId>)> {
        let g = self.groups.iter().find(|g| g.id == gid)?;
        let fx = self.frames.get(&gid)?;
        if g.minimized || fx.alpha < 0.004 {
            return None;
        }
        let band = fine(self.band(fx.scale) * fx.grow.x.clamp(0.0, 1.6));
        let members = g.members();
        // A window being pulled out is drawn where the user has it, not in
        // the place it still holds in the group.
        let tether = self.tether.as_ref().filter(|t| t.gid == gid);
        let pulled = tether.and_then(|t| self.drag.as_ref().filter(|d| d.id == t.id).map(|d| (t, d.rect)));
        let mut shapes = Vec::with_capacity(members.len() + 2);
        for m in &members {
            let rect = self.current_rect(*m)?;
            shapes.push(match pulled {
                Some((t, at)) if t.id == *m => {
                    Shape { rect: at, kind: ShapeKind::Held, strength: fine(t.calm), band }
                }
                _ => Shape { rect, kind: ShapeKind::Solid, strength: 1.0, band },
            });
        }
        let index = |id: WinId| members.iter().position(|m| *m == id);
        let mut links = Vec::new();
        for seal in &fx.seals {
            if let (Some(a), Some(b)) = (index(seal.a), index(seal.b)) {
                links.push(seal.bond.link(a, b, seal.side));
            }
        }
        if let Some((t, _)) = pulled {
            for (n, side, _) in g.neighbours(t.id) {
                if let (Some(a), Some(b)) = (index(n), index(t.id)) {
                    links.push(t.bond.link(a, b, side));
                }
            }
        }
        let dragged = self.dragging_group(gid).map(|d| d.id);
        let mut still = !self.frame_moving(gid)
            && dragged.is_none()
            && self.seam.as_ref().is_none_or(|s| s.gid != gid)
            && !members.iter().any(|m| self.anims.iter().any(|a| a.id == *m));
        // A window reaching for this group is drawn in the group's own frame,
        // so the two flow into each other.
        if let Some(ap) = self.approach.as_ref().filter(|a| a.group == Some(gid) && a.presence >= 0.004) {
            still = false;
            let held = shapes.len();
            shapes.push(Shape {
                rect: ap.held,
                kind: ShapeKind::Held,
                strength: fine(ap.presence * ap.calm),
                band: fine(self.band(ap.scale) * ap.grow.x.clamp(0.0, 1.6)),
            });
            if let Some(target) = index(ap.target) {
                links.push(ap.bond.link(target, held, ap.side));
            }
            if let Some(rect) = ap.ghost {
                shapes.push(Shape { rect, kind: ShapeKind::Ghost, strength: fine(ap.presence), band: 0.0 });
            }
            for rect in ap.drops(self.now) {
                shapes.push(Shape { rect, kind: ShapeKind::Pane(u16::MAX), strength: fine(ap.presence), band: 0.0 });
            }
        }
        let scene = GlowScene {
            shapes,
            links,
            intensity: fine(fx.alpha),
            radius: self.cfg.corner_radius * fx.scale,
            scale: fx.scale,
            still,
        };
        // While a member is in the user's hand the frame sits beneath it, so
        // that the window hides whatever the frame is late with.
        let above = members.into_iter().filter(|m| Some(*m) != dragged).collect();
        Some((scene, above))
    }

    /// The picture of glass running along a title bar and pouring over half of
    /// the window under it.
    fn merge_scene(&self, m: &Merge) -> Option<(GlowScene, Vec<WinId>)> {
        let mut shapes: Vec<Shape> = m
            .panes(self.cfg.corner_radius * m.scale)
            .into_iter()
            .map(|(r, round)| {
                let rect = Rect::new(fine(r.x), fine(r.y), fine(r.w), fine(r.h));
                Shape { rect, kind: ShapeKind::Pane(round), strength: 1.0, band: 0.0 }
            })
            .collect();
        if m.live {
            let band = fine(self.band(m.scale) * m.grow.x.clamp(0.0, 1.6));
            shapes.push(Shape { rect: m.held, kind: ShapeKind::Held, strength: 1.0, band });
        }
        if shapes.is_empty() {
            return None;
        }
        let scene = GlowScene {
            shapes,
            links: Vec::new(),
            intensity: fine(m.presence),
            radius: self.cfg.corner_radius * m.scale,
            scale: m.scale,
            still: false,
        };
        Some((scene, vec![m.target]))
    }

    /// The picture of a window reaching for a loose window.
    fn loose_scene(&self) -> Option<(GlowScene, Vec<WinId>)> {
        let reaching = self.approach.as_ref().filter(|a| a.group.is_none()).map_or(0.0, |a| a.presence);
        if let Some(m) = self.merge.as_ref().filter(|m| m.presence >= 0.004 && m.presence >= reaching) {
            return self.merge_scene(m);
        }
        let ap = self.approach.as_ref().filter(|a| a.group.is_none() && a.presence >= 0.004)?;
        let band = fine(self.band(ap.scale) * ap.grow.x.clamp(0.0, 1.6));
        let mut shapes = vec![
            Shape { rect: ap.target_rect, kind: ShapeKind::Solid, strength: fine(ap.presence), band },
            Shape { rect: ap.held, kind: ShapeKind::Held, strength: fine(ap.presence * ap.calm), band },
        ];
        if let Some(rect) = ap.ghost {
            shapes.push(Shape { rect, kind: ShapeKind::Ghost, strength: fine(ap.presence), band: 0.0 });
        }
        for rect in ap.drops(self.now) {
            shapes.push(Shape { rect, kind: ShapeKind::Pane(u16::MAX), strength: fine(ap.presence), band: 0.0 });
        }
        let scene = GlowScene {
            shapes,
            links: vec![ap.bond.link(0, 1, ap.side)],
            intensity: 1.0,
            radius: self.cfg.corner_radius * ap.scale,
            scale: ap.scale,
            still: false,
        };
        Some((scene, vec![ap.target]))
    }

    /// Tell the platform about every picture that has changed. New pictures
    /// go up before old ones come down, so that when the liquid passes from
    /// one layer to another there is never a moment with neither showing.
    fn push_glass(&mut self, out: &mut Vec<Command>) {
        let mut down = Vec::new();
        if !self.cfg.glow {
            if self.loose_sent.take().is_some() {
                down.push(0);
            }
            for (gid, fx) in self.frames.iter_mut() {
                if fx.sent.take().is_some() {
                    down.push(*gid);
                }
            }
        } else {
            let ids: Vec<u32> = self.groups.iter().map(|g| g.id).collect();
            for gid in &ids {
                self.frames.entry(*gid).or_insert_with(|| FrameFx::new(1.0));
                let next = self.group_scene(*gid);
                let fx = self.frames.get_mut(gid).unwrap();
                if next != fx.sent {
                    match &next {
                        Some((scene, above)) => out.push(Command::Glass {
                            layer: *gid,
                            scene: Some(scene.clone()),
                            above: above.clone(),
                        }),
                        None => down.push(*gid),
                    }
                    fx.sent = next;
                }
            }
            let loose = self.loose_scene();
            if loose != self.loose_sent {
                match &loose {
                    Some((scene, above)) => {
                        out.push(Command::Glass { layer: 0, scene: Some(scene.clone()), above: above.clone() })
                    }
                    None => down.push(0),
                }
                self.loose_sent = loose;
            }
            // Frames whose group no longer exists.
            let mut gone: Vec<u32> = self.frames.keys().filter(|k| !ids.contains(k)).copied().collect();
            gone.sort_unstable();
            for gid in gone {
                if self.frames.remove(&gid).is_some_and(|fx| fx.sent.is_some()) {
                    down.push(gid);
                }
            }
        }
        down.sort_unstable();
        for layer in down {
            out.push(Command::Glass { layer, scene: None, above: Vec::new() });
        }
    }

    // ------------------------------------------------------------------
    // Things that happen to windows
    // ------------------------------------------------------------------

    /// A grouped window was closed, maximized, sent full screen or otherwise
    /// taken out of our hands.
    pub fn window_gone(&mut self, id: WinId, now: f64) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        if self.drag.as_ref().is_some_and(|d| d.id == id) {
            self.drag = None;
            self.approach = None;
            self.tether = None;
            self.end_merge(None);
        }
        if self.merge.as_ref().is_some_and(|m| m.target == id) {
            self.merge = None;
        }
        if self.approach.as_ref().is_some_and(|a| a.target == id) {
            self.approach = None;
        }
        if let Some(gid) = self.group_of(id).map(|g| g.id) {
            self.remove_member(gid, id, &mut out);
        }
        self.push_glass(&mut out);
        out
    }

    pub fn window_minimized(&mut self, id: WinId, now: f64) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        if !self.cfg.group_minimize {
            return out;
        }
        let Some(i) = self.groups.iter().position(|g| g.contains(id)) else { return out };
        if self.groups[i].minimized {
            return out;
        }
        self.groups[i].minimized = true;
        let members = self.groups[i].members();
        self.anims.retain(|a| !members.contains(&a.id));
        for m in members {
            if m != id {
                out.push(Command::Minimize(m));
            }
        }
        self.push_glass(&mut out);
        out
    }

    pub fn window_restored(&mut self, id: WinId, now: f64) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        let Some(i) = self.groups.iter().position(|g| g.contains(id)) else { return out };
        if !self.groups[i].minimized {
            return out;
        }
        self.groups[i].minimized = false;
        let gid = self.groups[i].id;
        let mut others = Vec::new();
        for m in self.groups[i].members() {
            if m != id {
                out.push(Command::Restore(m));
                others.push(m);
            }
        }
        if self.cfg.group_raise {
            out.push(Command::Raise { ids: others, leader: id });
        }
        self.focus_group = Some(gid);
        self.touch(gid);
        // The frame wells up again round the returning windows.
        if let Some(fx) = self.frames.get_mut(&gid) {
            fx.alpha = 0.0;
            fx.grow = Spring { x: 0.5, v: 0.0 };
        }
        self.push_glass(&mut out);
        out
    }

    /// A window came to the front. If it belongs to a group, bring the rest
    /// of the group up behind it so the group stays in one piece.
    pub fn window_focused(&mut self, id: WinId, now: f64) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        let group = self.group_of(id).map(|g| (g.id, g.minimized, g.members()));
        let previous = self.focus_group;
        self.focus_group = group.as_ref().map(|g| g.0);
        let Some((gid, minimized, members)) = group else { return out };
        if !self.cfg.group_raise || minimized || previous == Some(gid) || self.drag.is_some() {
            return out;
        }
        let others: Vec<WinId> = members.into_iter().filter(|m| *m != id).collect();
        out.push(Command::Raise { ids: others, leader: id });
        out
    }

    // ------------------------------------------------------------------
    // Seams
    // ------------------------------------------------------------------

    /// The seams that can be taken hold of right now.
    pub fn seams(&self) -> Vec<Seam> {
        if self.drag.is_some() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for g in self.groups.iter().filter(|g| !g.minimized) {
            if g.members().iter().any(|m| self.anims.iter().any(|a| a.id == *m)) {
                continue;
            }
            out.extend(g.seams().into_iter().map(|(id, side, rect)| Seam { gid: g.id, id, side, rect }));
        }
        out
    }

    /// Take hold of a seam to drag it.
    pub fn seam_start(&mut self, seam: &Seam, now: f64) {
        self.advance(now);
        self.seam = Some(SeamDrag { gid: seam.gid, id: seam.id, side: seam.side, applied: 0.0 });
    }

    /// The seam in hand has been dragged this far from where it was.
    pub fn seam_to(&mut self, by: f64, now: f64) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        let Some((gid, id, side, step)) = self.seam.as_ref().map(|s| (s.gid, s.id, s.side, by - s.applied)) else {
            return out;
        };
        let Some(i) = self.group_index(gid) else {
            self.seam = None;
            return out;
        };
        let before = self.groups[i].layout();
        let moved = self.groups[i].resize_edge(id, side, step);
        if let Some(s) = self.seam.as_mut() {
            s.applied += moved;
        }
        for ((m, new), (_, old)) in self.groups[i].layout().into_iter().zip(before) {
            if new != old {
                out.push(Command::SetFrame { id: m, rect: new, last: false });
            }
        }
        self.push_glass(&mut out);
        out
    }

    pub fn seam_end(&mut self, now: f64) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        let Some(s) = self.seam.take() else { return out };
        if let Some(i) = self.group_index(s.gid) {
            for (m, r) in self.groups[i].layout() {
                out.push(Command::SetFrame { id: m, rect: r, last: true });
            }
            self.touch(s.gid);
        }
        self.push_glass(&mut out);
        out
    }

    /// A seam was clicked: break the group there. The windows step back from
    /// the break and otherwise stay where they are. Whatever is still joined
    /// elsewhere, and still fills a rectangle, stays a group.
    pub fn break_seam(&mut self, seam: &Seam, desk: &dyn Desktop, now: f64) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        self.seam = None;
        let Some(i) = self.group_index(seam.gid) else { return out };
        let scale = desk.scale(&seam.rect);
        let other = self.groups[i]
            .neighbours(seam.id)
            .into_iter()
            .filter(|n| n.1 == seam.side.opposite())
            .max_by(|a, b| a.2.total_cmp(&b.2))
            .map(|n| n.0);
        let (Some(other), Some(pieces)) = (other, self.groups[i].sever(seam.id, seam.side, 12.0 * scale)) else {
            return out;
        };
        let before: HashMap<WinId, Rect> = self.groups[i].layout().into_iter().collect();
        let old = self.groups.remove(i);
        self.last_cmd.remove(&old.id);
        self.retries.remove(&old.id);
        if self.focus_group == Some(old.id) {
            self.focus_group = None;
        }
        for (root, rect) in pieces {
            let piece = Group { id: self.next_group, root, rect, gap: old.gap, minimized: false };
            for (m, to) in piece.layout() {
                self.settled.remove(&m);
                let from = before.get(&m).copied().unwrap_or(to);
                if from != to {
                    self.move_window(m, from, to, &mut out);
                }
            }
            if piece.len() > 1 {
                let gid = piece.id;
                self.next_group += 1;
                self.groups.push(piece);
                let mut fx = FrameFx::new(scale);
                fx.alpha = 1.0;
                fx.grow.v = -4.0;
                self.frames.insert(gid, fx);
                self.touch(gid);
            } else {
                let ids = piece.members();
                self.floating.retain(|id, _| !ids.contains(id));
                self.rescue.extend(ids);
            }
        }
        // The liquid along the seam lets go: it draws out thin as the two
        // sides part, snaps, and bursts into drops.
        let at = |id: WinId| before.get(&id).copied().unwrap_or(seam.rect);
        self.merge = None;
        self.approach = Some(Approach {
            target: seam.id,
            side: seam.side,
            group: self.groups.iter().find(|g| g.contains(seam.id)).map(|g| g.id),
            bond: Bond::joined(),
            grow: Spring { x: 1.0, v: 5.0 },
            presence: 1.0,
            held_id: other,
            held: at(other),
            target_rect: at(seam.id),
            ghost: None,
            calm: 1.0,
            scale,
            nearness: 0.0,
            thin: 0.3,
            snapping: false,
            broken: Some((seam.rect, now)),
            live: false,
        });
        self.push_glass(&mut out);
        out
    }

    pub fn ungroup_all(&mut self, now: f64) -> Vec<Command> {
        self.advance(now);
        self.rescue.extend(self.groups.iter().flat_map(|g| g.members()));
        self.groups.clear();
        self.floating.clear();
        self.settled.clear();
        self.anims.clear();
        self.retries.clear();
        self.last_cmd.clear();
        self.verify_at = None;
        self.focus_group = None;
        self.let_go();
        let mut out = Vec::new();
        self.push_glass(&mut out);
        out
    }

    // ------------------------------------------------------------------
    // Time
    // ------------------------------------------------------------------

    /// Call at display rate while `wants_ticks` is true.
    pub fn tick(&mut self, desk: &dyn Desktop, now: f64) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.anims.len() {
            let a = &self.anims[i];
            let t = (now - a.start) / a.dur;
            if t >= 1.0 {
                out.push(Command::SetFrame { id: a.id, rect: a.to, last: true });
                self.anims.remove(i);
            } else {
                let rect = Rect::lerp(&a.from, &a.to, ease_out(t)).round();
                out.push(Command::SetFrame { id: a.id, rect, last: false });
                i += 1;
            }
        }
        if let Some(at) = self.verify_at {
            if now >= at && self.anims.is_empty() && self.drag.is_none() && self.seam.is_none() {
                self.verify_at = None;
                self.check(desk, &mut out);
            }
        }
        if !self.rescue.is_empty() && self.anims.is_empty() && self.drag.is_none() {
            let ids = std::mem::take(&mut self.rescue);
            self.bring_back(&ids, desk, &mut out);
        }
        self.push_glass(&mut out);
        out
    }

    /// Call now and then while idle: notices windows that were moved or
    /// resized behind our back and windows that will not take the size asked.
    pub fn validate(&mut self, desk: &dyn Desktop, now: f64) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        if self.drag.is_none() && self.seam.is_none() && self.anims.is_empty() && self.verify_at.is_none() {
            self.check(desk, &mut out);
        }
        self.push_glass(&mut out);
        out
    }

    fn check(&mut self, desk: &dyn Desktop, out: &mut Vec<Command>) {
        let actual: HashMap<WinId, Rect> = desk.windows().into_iter().map(|w| (w.id, w.rect)).collect();
        let mut detach: Vec<(u32, WinId)> = Vec::new();
        let mut recheck = false;
        for gi in 0..self.groups.len() {
            if self.groups[gi].minimized {
                continue;
            }
            let gid = self.groups[gi].id;
            let settling = self.last_cmd.get(&gid).is_some_and(|t| self.now - t < 1.5);
            let tol = if settling { 2.0 } else { 6.0 };
            let mut learned = false;
            let mut off: Vec<(WinId, Rect, Rect)> = Vec::new();
            for (m, want) in self.groups[gi].layout() {
                let Some(have) = actual.get(&m).copied() else { continue };
                let rested = self.settled.get(&m).is_some_and(|r| have.approx_eq(r, tol));
                if have.approx_eq(&want, tol) || rested {
                    continue;
                }
                off.push((m, want, have));
            }
            if off.is_empty() {
                self.retries.remove(&gid);
                continue;
            }
            if !settling {
                // Nothing of ours is in flight, so someone else moved these.
                detach.extend(off.iter().map(|(m, _, _)| (gid, *m)));
                continue;
            }
            // Maximized, sent full screen or otherwise taken over by the
            // system a moment after we placed it: it is no longer ours.
            let taken: Vec<WinId> = off.iter().map(|o| o.0).filter(|m| !desk.can_manage(*m)).collect();
            if !taken.is_empty() {
                detach.extend(taken.into_iter().map(|m| (gid, m)));
                recheck = true;
                continue;
            }
            let work = desk.work_area(&self.groups[gi].rect);
            let mut too_big = Vec::new();
            for (m, want, have) in &off {
                // A window that went where it was told but stayed bigger than
                // asked has a minimum size. One that is somewhere else as
                // well was resized by somebody, which says nothing about it.
                if (have.x - want.x).abs() > 8.0 || (have.y - want.y).abs() > 8.0 {
                    continue;
                }
                let min_w = if have.w > want.w + tol { have.w } else { 0.0 };
                let min_h = if have.h > want.h + tol { have.h } else { 0.0 };
                if min_w <= 0.0 && min_h <= 0.0 {
                    continue;
                }
                // Never make room for it by pushing the others off the screen.
                let mut wider = self.groups[gi].clone();
                if wider.set_min(*m, min_w, min_h) {
                    wider.enforce_mins();
                    if wider.rect.w > work.w + 1.0 || wider.rect.h > work.h + 1.0 {
                        too_big.push((gid, *m));
                    } else {
                        self.groups[gi].set_min(*m, min_w, min_h);
                        learned = true;
                    }
                }
            }
            if !too_big.is_empty() {
                detach.extend(too_big);
                recheck = true;
                continue;
            }
            let tries = self.retries.entry(gid).or_insert(0);
            if *tries >= 2 && !learned {
                // It will not go where it is told. Windows that are far off
                // leave the group; small differences are lived with.
                for (m, want, have) in &off {
                    let far = 32.0_f64.max(0.1 * want.w.min(want.h));
                    if have.max_edge_delta(want) > far {
                        detach.push((gid, *m));
                    } else {
                        self.settled.insert(*m, *have);
                    }
                }
                self.retries.remove(&gid);
                continue;
            }
            *tries += 1;
            if learned {
                self.groups[gi].enforce_mins();
                self.groups[gi].fit_into(&work);
            }
            for (m, want) in self.groups[gi].layout() {
                let have = actual.get(&m).copied();
                if have.is_none_or(|h| !h.approx_eq(&want, 0.5)) {
                    out.push(Command::SetFrame { id: m, rect: want, last: true });
                }
            }
            recheck = true;
        }
        for (gid, m) in detach {
            self.remove_member(gid, m, out);
        }
        if recheck {
            self.verify_at = Some(self.now + 0.18);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A pretend screen whose windows do exactly what they are told (unless
    /// given a minimum size).
    pub(crate) struct FakeDesk {
        pub wins: RefCell<Vec<WindowInfo>>,
        pub mins: HashMap<WinId, (f64, f64)>,
        /// Windows that only take sizes in whole steps, like a terminal.
        pub grid: HashMap<WinId, f64>,
        pub work: Rect,
        pub locked: Vec<WinId>,
        pub maximized: RefCell<Vec<WinId>>,
        pub mouse: RefCell<Option<Point>>,
    }

    impl FakeDesk {
        pub fn new(wins: &[(WinId, Rect)]) -> Self {
            Self {
                wins: RefCell::new(wins.iter().map(|&(id, rect)| WindowInfo { id, rect }).collect()),
                mins: HashMap::new(),
                grid: HashMap::new(),
                work: Rect::new(0.0, 0.0, 2560.0, 1400.0),
                locked: Vec::new(),
                maximized: RefCell::new(Vec::new()),
                mouse: RefCell::new(None),
            }
        }

        pub fn rect(&self, id: WinId) -> Rect {
            self.wins.borrow().iter().find(|w| w.id == id).unwrap().rect
        }

        pub fn set(&self, id: WinId, rect: Rect) {
            let mut wins = self.wins.borrow_mut();
            let i = wins.iter().position(|w| w.id == id).unwrap();
            let mut w = wins.remove(i);
            w.rect = rect;
            wins.insert(i, w);
        }

        pub fn to_front(&self, id: WinId) {
            let mut wins = self.wins.borrow_mut();
            let i = wins.iter().position(|w| w.id == id).unwrap();
            let w = wins.remove(i);
            wins.insert(0, w);
        }

        pub fn apply(&self, cmds: &[Command]) {
            for c in cmds {
                if let Command::Unmaximize { id, rect } = c {
                    self.maximized.borrow_mut().retain(|m| m != id);
                    self.set(*id, *rect);
                }
                if let Command::SetFrame { id, rect, .. } = c {
                    if self.maximized.borrow().contains(id) {
                        continue;
                    }
                    let mut r = *rect;
                    if let Some(&(mw, mh)) = self.mins.get(id) {
                        r.w = r.w.max(mw);
                        r.h = r.h.max(mh);
                    }
                    if let Some(&step) = self.grid.get(id) {
                        r.w = (r.w / step).floor() * step;
                        r.h = (r.h / step).floor() * step;
                    }
                    self.set(*id, r);
                }
            }
        }
    }

    impl Desktop for FakeDesk {
        fn windows(&self) -> Vec<WindowInfo> {
            self.wins.borrow().clone()
        }
        fn can_manage(&self, id: WinId) -> bool {
            !self.locked.contains(&id) && !self.is_maximized(id)
        }
        fn can_merge(&self, id: WinId) -> bool {
            !self.locked.contains(&id)
        }
        fn is_maximized(&self, id: WinId) -> bool {
            self.maximized.borrow().contains(&id)
        }
        fn cursor(&self) -> Option<Point> {
            *self.mouse.borrow()
        }
        fn work_area(&self, _near: &Rect) -> Rect {
            self.work
        }
        fn scale(&self, _near: &Rect) -> f64 {
            1.0
        }
    }

    const A: Rect = Rect::new(100.0, 100.0, 800.0, 600.0);
    const B: Rect = Rect::new(1300.0, 150.0, 300.0, 250.0);
    const C: Rect = Rect::new(1700.0, 800.0, 300.0, 260.0);

    /// The numbers the tests below were worked out with.
    fn animated() -> EngineConfig {
        EngineConfig { gap: 8.0, snap_distance: 28.0, ..EngineConfig::default() }
    }

    fn cfg() -> EngineConfig {
        EngineConfig { animate: false, ..animated() }
    }

    /// Everything but pictures of the glass.
    fn acts(cmds: &[Command]) -> Vec<Command> {
        cmds.iter().filter(|c| !matches!(c, Command::Glass { .. })).cloned().collect()
    }

    /// The last thing said about a layer of glass: `Some(None)` if it was
    /// taken down, `None` if it was never mentioned.
    fn last_glass(cmds: &[Command], layer: u32) -> Option<Option<GlowScene>> {
        cmds.iter().rev().find_map(|c| match c {
            Command::Glass { layer: l, scene, .. } if *l == layer => Some(scene.clone()),
            _ => None,
        })
    }

    /// The frame the platform is currently showing for a group.
    fn frame_of(e: &Engine, gid: u32) -> Option<GlowScene> {
        e.frames.get(&gid).and_then(|f| f.sent.as_ref()).map(|(scene, _)| scene.clone())
    }

    /// Drag a window in a straight line to `to` and let go.
    pub(crate) fn drag(e: &mut Engine, desk: &FakeDesk, id: WinId, to: Rect, mods: Mods, t: &mut f64) -> Vec<Command> {
        let from = desk.rect(id);
        desk.to_front(id);
        e.drag_start(id, from, *t);
        let mut all = Vec::new();
        for i in 1..=10 {
            *t += 0.016;
            let r = Rect::lerp(&from, &to, i as f64 / 10.0).round();
            desk.set(id, r);
            let c = e.drag_update(r, mods, desk, *t);
            desk.apply(&c);
            all.extend(c);
        }
        *t += 0.016;
        let c = e.drag_end(to, Point::new(to.x + 40.0, to.y + 10.0), mods, desk, *t);
        desk.apply(&c);
        all.extend(c);
        all.extend(settle(e, desk, t));
        all
    }

    pub(crate) fn settle(e: &mut Engine, desk: &FakeDesk, t: &mut f64) -> Vec<Command> {
        let mut all = Vec::new();
        for _ in 0..400 {
            if !e.wants_ticks() {
                break;
            }
            *t += 0.016;
            let c = e.tick(desk, *t);
            desk.apply(&c);
            all.extend(c);
        }
        assert!(!e.wants_ticks(), "engine never came to rest");
        all
    }

    fn video_setup() -> (Engine, FakeDesk, f64) {
        let mut e = Engine::new(cfg());
        let desk = FakeDesk::new(&[(1, A), (2, B), (3, C)]);
        let mut t = 0.0;
        // Notes onto the right edge of the browser.
        drag(&mut e, &desk, 2, Rect::new(915.0, 150.0, 300.0, 250.0), Mods::default(), &mut t);
        // Photos under Notes.
        drag(&mut e, &desk, 3, Rect::new(950.0, 690.0, 300.0, 260.0), Mods::default(), &mut t);
        (e, desk, t)
    }

    #[test]
    fn replays_the_video() {
        let mut e = Engine::new(cfg());
        let desk = FakeDesk::new(&[(1, A), (2, B), (3, C)]);
        let mut t = 0.0;

        drag(&mut e, &desk, 2, Rect::new(915.0, 150.0, 300.0, 250.0), Mods::default(), &mut t);
        assert_eq!(e.groups().len(), 1);
        assert_eq!(desk.rect(1), A);
        assert_eq!(desk.rect(2), Rect::new(908.0, 100.0, 300.0, 600.0));

        drag(&mut e, &desk, 3, Rect::new(950.0, 690.0, 300.0, 260.0), Mods::default(), &mut t);
        assert_eq!(e.groups().len(), 1);
        assert_eq!(e.groups()[0].len(), 3);
        assert_eq!(desk.rect(1), A);
        assert_eq!(desk.rect(2), Rect::new(908.0, 100.0, 300.0, 296.0));
        assert_eq!(desk.rect(3), Rect::new(908.0, 404.0, 300.0, 296.0));

        // Drag the seam: the browser's right edge moves 60 to the right.
        e.drag_start(1, desk.rect(1), t);
        for i in 1..=6 {
            t += 0.016;
            let r = Rect::new(100.0, 100.0, 800.0 + 10.0 * i as f64, 600.0);
            desk.set(1, r);
            let c = e.drag_update(r, Mods::default(), &desk, t);
            desk.apply(&c);
        }
        let r = desk.rect(1);
        let c = e.drag_end(r, Point::new(960.0, 300.0), Mods::default(), &desk, t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        assert_eq!(desk.rect(1), Rect::new(100.0, 100.0, 860.0, 600.0));
        assert_eq!(desk.rect(2), Rect::new(968.0, 100.0, 240.0, 296.0));
        assert_eq!(desk.rect(3), Rect::new(968.0, 404.0, 240.0, 296.0));

        // Minimize one and the rest follow; restore one and they come back.
        let gid = e.groups()[0].id;
        assert!(frame_of(&e, gid).is_some());
        let c = e.window_minimized(1, t);
        assert_eq!(acts(&c), vec![Command::Minimize(2), Command::Minimize(3)]);
        // The frame goes down with the windows...
        assert_eq!(last_glass(&c, gid), Some(None));
        assert!(e.window_minimized(2, t).is_empty());
        let c = e.window_restored(3, t);
        assert!(c.contains(&Command::Restore(1)) && c.contains(&Command::Restore(2)));
        assert!(e.window_restored(1, t).is_empty());
        // ...and wells up again when they come back.
        settle(&mut e, &desk, &mut t);
        let frame = frame_of(&e, gid).expect("the frame did not come back");
        assert_eq!((frame.intensity, frame.still), (1.0, true));
    }

    #[test]
    fn dropping_far_away_does_nothing() {
        let mut e = Engine::new(cfg());
        let desk = FakeDesk::new(&[(1, A), (2, B)]);
        let mut t = 0.0;
        let c = drag(&mut e, &desk, 2, Rect::new(1200.0, 900.0, 300.0, 250.0), Mods::default(), &mut t);
        assert!(e.groups().is_empty());
        assert!(!c.iter().any(|c| matches!(c, Command::SetFrame { .. })));
    }

    #[test]
    fn shift_bypasses_snapping() {
        let mut e = Engine::new(cfg());
        let desk = FakeDesk::new(&[(1, A), (2, B)]);
        let mut t = 0.0;
        let mods = Mods { bypass: true, ..Mods::default() };
        drag(&mut e, &desk, 2, Rect::new(915.0, 150.0, 300.0, 250.0), mods, &mut t);
        assert!(e.groups().is_empty());
        assert_eq!(desk.rect(2), Rect::new(915.0, 150.0, 300.0, 250.0));
    }

    #[test]
    fn dragging_a_grouped_window_moves_the_group() {
        let (mut e, desk, mut t) = video_setup();
        let to = desk.rect(1).translate(150.0, 80.0);
        drag(&mut e, &desk, 1, to, Mods::default(), &mut t);
        assert_eq!(desk.rect(1), Rect::new(250.0, 180.0, 800.0, 600.0));
        assert_eq!(desk.rect(2), Rect::new(1058.0, 180.0, 300.0, 296.0));
        assert_eq!(desk.rect(3), Rect::new(1058.0, 484.0, 300.0, 296.0));
        assert_eq!(e.groups()[0].len(), 3);
    }

    #[test]
    fn alt_drag_pulls_a_window_out_and_restores_its_size() {
        let (mut e, desk, mut t) = video_setup();
        let mods = Mods { detach: true, ..Mods::default() };
        let to = Rect::new(1500.0, 900.0, 300.0, 296.0);
        drag(&mut e, &desk, 3, to, mods, &mut t);
        // Photos is loose again at its original size; Notes fills the column.
        assert_eq!(e.groups()[0].len(), 2);
        assert_eq!((desk.rect(3).w, desk.rect(3).h), (300.0, 260.0));
        assert_eq!(desk.rect(2), Rect::new(908.0, 100.0, 300.0, 600.0));
        // Pull the last pair apart and the group is gone.
        drag(&mut e, &desk, 2, Rect::new(2000.0, 200.0, 300.0, 600.0), mods, &mut t);
        assert!(e.groups().is_empty());
        assert_eq!((desk.rect(2).w, desk.rect(2).h), (300.0, 250.0));
        assert_eq!(desk.rect(1), A);
    }

    #[test]
    fn closing_a_window_closes_the_gap() {
        let (mut e, desk, mut t) = video_setup();
        let c = e.window_gone(2, t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        assert_eq!(desk.rect(3), Rect::new(908.0, 100.0, 300.0, 600.0));
        let c = e.window_gone(3, t);
        desk.apply(&c);
        assert!(e.groups().is_empty());
    }

    #[test]
    fn a_window_that_refuses_to_shrink_reshapes_the_group() {
        let mut e = Engine::new(cfg());
        let mut desk = FakeDesk::new(&[(1, A), (2, B), (3, C)]);
        // Photos will not go below 400 tall.
        desk.mins.insert(3, (200.0, 400.0));
        let mut t = 0.0;
        drag(&mut e, &desk, 2, Rect::new(915.0, 150.0, 300.0, 250.0), Mods::default(), &mut t);
        drag(&mut e, &desk, 3, Rect::new(950.0, 690.0, 300.0, 260.0), Mods::default(), &mut t);
        let (b, c) = (desk.rect(2), desk.rect(3));
        assert_eq!(c.h, 400.0);
        assert_eq!(b.h, 600.0 - 8.0 - 400.0);
        assert_eq!(c.y, b.bottom() + 8.0);
        assert_eq!(e.groups()[0].len(), 3);
    }

    #[test]
    fn a_window_that_resizes_in_steps_stays_in_its_group() {
        let mut e = Engine::new(cfg());
        let mut desk = FakeDesk::new(&[(1, A), (2, B)]);
        // Like a terminal: only whole character cells.
        desk.grid.insert(2, 17.0);
        let mut t = 0.0;
        drag(&mut e, &desk, 2, Rect::new(915.0, 150.0, 300.0, 250.0), Mods::default(), &mut t);
        assert_eq!(e.groups().len(), 1);
        let rested = desk.rect(2);
        assert_eq!((rested.x, rested.y), (908.0, 100.0));
        assert!(rested.h < 600.0 && rested.h > 580.0, "{rested:?}");
        // Long after, routine checks must not mistake it for a moved window.
        for _ in 0..10 {
            t += 2.0;
            let c = e.validate(&desk, t);
            desk.apply(&c);
            settle(&mut e, &desk, &mut t);
        }
        assert_eq!(e.groups().len(), 1, "the stepped window was dropped from its group");
        assert_eq!(desk.rect(2), rested);
        // But if it really is moved away, it still leaves.
        desk.set(2, Rect::new(1500.0, 700.0, 289.0, 289.0));
        t += 2.0;
        let c = e.validate(&desk, t);
        desk.apply(&c);
        assert!(e.groups().is_empty());
    }

    #[test]
    fn windows_moved_behind_our_back_leave_the_group() {
        let (mut e, desk, mut t) = video_setup();
        t += 5.0;
        // Something else (a keyboard shortcut, the OS) moved Photos away.
        desk.set(3, Rect::new(0.0, 0.0, 1280.0, 1400.0));
        let c = e.validate(&desk, t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        assert_eq!(e.groups()[0].len(), 2);
        assert_eq!(desk.rect(2), Rect::new(908.0, 100.0, 300.0, 600.0));
        assert_eq!(desk.rect(3), Rect::new(0.0, 0.0, 1280.0, 1400.0));
    }

    /// Two windows, 2 merged onto the right of 1, a moment ago.
    fn just_merged(animate: bool) -> (Engine, FakeDesk, f64) {
        let mut e = Engine::new(EngineConfig { animate, ..animated() });
        let desk = FakeDesk::new(&[(1, A), (2, B)]);
        let mut t = 0.0;
        desk.to_front(2);
        e.drag_start(2, B, t);
        let near = Rect::new(915.0, 150.0, 300.0, 250.0);
        for _ in 0..5 {
            t += 0.016;
            desk.set(2, near);
            let c = e.drag_update(near, Mods::default(), &desk, t);
            desk.apply(&c);
        }
        let c = e.drag_end(near, Point::new(960.0, 160.0), Mods::default(), &desk, t);
        desk.apply(&c);
        assert_eq!(e.groups().len(), 1);
        (e, desk, t)
    }

    fn assert_in_reach(desk: &FakeDesk, id: WinId) {
        let r = desk.rect(id);
        assert_eq!(out_of_reach(&r, &desk.work, 1.0), (0.0, 0.0), "window {id} is lost at {r:?}");
    }

    #[test]
    fn going_full_screen_right_after_a_merge_never_loses_the_partner() {
        let full = Rect::new(0.0, 0.0, 2560.0, 1400.0);
        for animate in [false, true] {
            for known in [true, false] {
                for (big, other) in [(1, 2), (2, 1)] {
                    for delay in [0.0, 0.1, 0.25, 0.4, 1.0, 1.4, 3.0] {
                        let (mut e, desk, mut t) = just_merged(animate);
                        let until = t + delay;
                        while t < until {
                            t += 0.016;
                            let c = e.tick(&desk, t);
                            desk.apply(&c);
                        }
                        // `known`: the system says so. Otherwise it is just
                        // suddenly the size of the screen and will not budge.
                        desk.set(big, full);
                        let mut desk = desk;
                        if known {
                            desk.maximized.borrow_mut().push(big);
                        } else {
                            desk.mins.insert(big, (2560.0, 1400.0));
                        }
                        for i in 0..300 {
                            t += 0.016;
                            let c = e.tick(&desk, t);
                            desk.apply(&c);
                            if i % 30 == 0 {
                                let c = e.validate(&desk, t);
                                desk.apply(&c);
                            }
                            assert_in_reach(&desk, other);
                        }
                        assert!(e.groups().is_empty(), "still grouped: {animate} {known} {big} {delay}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_group_does_not_follow_a_window_the_system_takes_at_the_drop() {
        // Dragged by window 1 to the top edge, where the system maximizes it,
        // or to the side, where it is tiled. Seen first by the last update or
        // only at the drop.
        for taken in [Rect::new(0.0, 0.0, 2560.0, 1400.0), Rect::new(1280.0, 0.0, 1280.0, 1400.0)] {
            for polled in [false, true] {
                let (mut e, desk, mut t) = just_merged(false);
                settle(&mut e, &desk, &mut t);
                desk.to_front(1);
                e.drag_start(1, desk.rect(1), t);
                for i in 1..=20 {
                    t += 0.016;
                    let r = A.translate(20.0 * i as f64, -5.0 * i as f64);
                    desk.set(1, r);
                    let c = e.drag_update(r, Mods::default(), &desk, t);
                    desk.apply(&c);
                }
                let partner = desk.rect(2);
                desk.set(1, taken);
                if polled {
                    t += 0.005;
                    let c = e.drag_update(taken, Mods::default(), &desk, t);
                    desk.apply(&c);
                }
                t += 0.005;
                let c = e.drag_end(taken, Point::new(500.0, 0.0), Mods::default(), &desk, t);
                desk.apply(&c);
                settle(&mut e, &desk, &mut t);
                assert!(e.groups().is_empty());
                assert_eq!(desk.rect(2), partner, "the partner was thrown");
                assert_eq!(desk.rect(1), taken);
                assert_in_reach(&desk, 2);
            }
        }
    }

    #[test]
    fn a_group_put_down_half_off_the_screen_keeps_every_window_in_reach() {
        let (mut e, desk, mut t) = just_merged(true);
        settle(&mut e, &desk, &mut t);
        for to in [
            Rect::new(2300.0, 100.0, 800.0, 600.0),
            Rect::new(-700.0, 1350.0, 800.0, 600.0),
            Rect::new(1900.0, 1390.0, 800.0, 600.0),
        ] {
            drag(&mut e, &desk, 1, to, Mods::default(), &mut t);
            assert_eq!(e.groups().len(), 1);
            assert_in_reach(&desk, 1);
            assert_in_reach(&desk, 2);
        }
    }

    #[test]
    fn lost_windows_can_be_brought_back() {
        let mut e = Engine::new(cfg());
        let desk = FakeDesk::new(&[(1, A), (2, Rect::new(5000.0, 90.0, 3000.0, 700.0)), (3, Rect::new(300.0, -900.0, 400.0, 300.0))]);
        let (n, c) = e.bring_back_all(&desk, 0.0);
        desk.apply(&c);
        assert_eq!(n, 2);
        assert_eq!(desk.rect(1), A);
        assert_eq!(desk.rect(2), Rect::new(0.0, 90.0, 2560.0, 700.0));
        assert_eq!(desk.rect(3), Rect::new(300.0, 0.0, 400.0, 300.0));
    }

    #[test]
    fn clicking_the_seam_breaks_a_pair_where_it_stands() {
        for animate in [false, true] {
            let (mut e, desk, mut t) = just_merged(animate);
            settle(&mut e, &desk, &mut t);
            let seams = e.seams();
            assert_eq!(seams.len(), 1);
            assert_eq!(seams[0].rect, Rect::new(900.0, 100.0, 8.0, 600.0));
            let c = e.break_seam(&seams[0], &desk, t);
            desk.apply(&c);
            assert!(e.groups().is_empty() && e.seams().is_empty());
            // The break is there to be seen: drops, and liquid drawn out.
            let scene = last_glass(&c, 0).flatten().expect("no break shown");
            assert!(scene.shapes.iter().any(|s| matches!(s.kind, ShapeKind::Pane(_))) && scene.links.len() == 1);
            settle(&mut e, &desk, &mut t);
            assert_eq!(desk.rect(1), Rect::new(100.0, 100.0, 788.0, 600.0));
            assert_eq!(desk.rect(2), Rect::new(920.0, 100.0, 288.0, 600.0));
            assert!(e.loose_sent.is_none() && e.frames.is_empty());
        }
    }

    #[test]
    fn breaking_one_seam_of_three_moves_nothing_else() {
        let (mut e, desk, mut t) = video_setup();
        // 1 on the left, 2 above 3 on the right.
        let before: Vec<Rect> = [1, 2, 3].iter().map(|i| desk.rect(*i)).collect();
        let seams = e.seams();
        assert_eq!(seams.len(), 2);
        let across = *seams.iter().find(|s| s.side == Side::Right).unwrap();
        let c = e.break_seam(&across, &desk, t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        // 2 and 3 are still a pair.
        assert_eq!(e.groups().len(), 1);
        assert_eq!(e.groups()[0].members(), vec![2, 3]);
        assert_eq!(desk.rect(2).right(), before[1].right());
        assert_eq!(desk.rect(2).x, before[1].x + 12.0);
        assert_eq!(desk.rect(3).bottom(), before[2].bottom());
        // Break that one too.
        let c = e.break_seam(&e.seams()[0].clone(), &desk, t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        assert!(e.groups().is_empty());
        for (i, was) in [1, 2, 3].iter().zip(before) {
            let now = desk.rect(*i);
            assert!(now.max_edge_delta(&was) <= 12.0, "{now:?} was {was:?}");
        }
    }

    #[test]
    fn a_seam_can_be_dragged_and_stops_at_the_smallest_size() {
        let (mut e, desk, mut t) = just_merged(true);
        settle(&mut e, &desk, &mut t);
        let seam = e.seams()[0];
        e.seam_start(&seam, t);
        for by in [20.0, 60.0, 900.0, -50.0] {
            t += 0.016;
            let c = e.seam_to(by, t);
            desk.apply(&c);
        }
        let c = e.seam_end(t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        assert_eq!(e.groups().len(), 1);
        assert_eq!(desk.rect(1), Rect::new(100.0, 100.0, 750.0, 600.0));
        assert_eq!(desk.rect(2), Rect::new(858.0, 100.0, 350.0, 600.0));
    }

    /// Hold window 2 with the cursor at `at` for `secs`.
    fn hold(e: &mut Engine, desk: &FakeDesk, at: Point, secs: f64, t: &mut f64) -> Rect {
        let r = Rect::new(at.x - 150.0, at.y - 12.0, 300.0, 250.0);
        *desk.mouse.borrow_mut() = Some(at);
        desk.set(2, r);
        let until = *t + secs;
        while *t < until {
            *t += 0.016;
            let c = e.drag_update(r, Mods::default(), desk, *t);
            desk.apply(&c);
            let c = e.tick(desk, *t);
            desk.apply(&c);
        }
        r
    }

    #[test]
    fn a_title_bar_far_behind_does_not_take_over_a_snap() {
        // Window 1 fills the screen behind the two being put together, and
        // the cursor is over its title bar all the while.
        let mut e = Engine::new(cfg());
        let near = Rect::new(200.0, 0.0, 540.0, 500.0);
        let start = Rect::new(900.0, 8.0, 300.0, 250.0);
        let desk = FakeDesk::new(&[(2, start), (3, near), (1, Rect::new(0.0, 0.0, 2560.0, 1400.0))]);
        desk.maximized.borrow_mut().push(1);
        let mut t = 0.0;
        e.drag_start(2, start, t);
        // Slowly, a hundred pixels or so a second.
        for x in (0..=75).map(|i| 900.0 - 2.0 * i as f64) {
            t += 0.016;
            let r = Rect::new(x, 8.0, 300.0, 250.0);
            *desk.mouse.borrow_mut() = Some(Point::new(x + 150.0, 20.0));
            desk.set(2, r);
            let c = e.drag_update(r, Mods::default(), &desk, t);
            desk.apply(&c);
        }
        let r = hold(&mut e, &desk, Point::new(900.0, 20.0), 1.5, &mut t);
        let c = e.drag_end(r, Point::new(900.0, 20.0), Mods::default(), &desk, t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        assert!(e.group_of(2).is_some_and(|g| g.contains(3) && !g.contains(1)));
        assert_eq!(desk.rect(1).w, 2560.0);
    }

    #[test]
    fn holding_a_window_on_a_maximized_windows_title_bar_merges_them() {
        for animate in [false, true] {
            let mut e = Engine::new(EngineConfig { animate, ..EngineConfig::default() });
            let full = Rect::new(0.0, 0.0, 2560.0, 1400.0);
            let desk = FakeDesk::new(&[(2, full), (1, full)]);
            desk.maximized.borrow_mut().push(1);
            let mut t = 0.0;
            // The window in hand was itself maximized until it was dragged.
            e.drag_start(2, full, t);
            let at = Point::new(900.0, 20.0);
            let r = hold(&mut e, &desk, at, 1.2, &mut t);
            assert!(e.merge.as_ref().is_some_and(|m| m.armed()));
            let scene = e.loose_sent.clone().expect("no glass").0;
            assert!(scene.shapes.iter().any(|s| matches!(s.kind, ShapeKind::Pane(_))));
            let c = e.drag_end(r, at, Mods::default(), &desk, t);
            desk.apply(&c);
            settle(&mut e, &desk, &mut t);
            assert_eq!(e.groups().len(), 1);
            assert!(desk.maximized.borrow().is_empty());
            // Half each, the window that was in hand on the right.
            assert_eq!(desk.rect(1), Rect::new(6.0, 6.0, 1268.0, 1388.0));
            assert_eq!(desk.rect(2), Rect::new(1286.0, 6.0, 1268.0, 1388.0));
            assert!(e.merge.is_none() && e.loose_sent.is_none());
        }
    }

    #[test]
    fn passing_over_a_title_bar_or_touching_the_top_edge_does_not_merge() {
        let full = Rect::new(0.0, 0.0, 2560.0, 1400.0);
        for (at, secs) in [
            (Point::new(900.0, 20.0), 0.2),  // not long enough
            (Point::new(900.0, 1.0), 2.0),   // the system's own maximize
            (Point::new(900.0, 400.0), 2.0), // the middle of the window
        ] {
            let mut e = Engine::new(cfg());
            let desk = FakeDesk::new(&[(2, B), (1, full)]);
            desk.maximized.borrow_mut().push(1);
            let mut t = 0.0;
            e.drag_start(2, B, t);
            let r = hold(&mut e, &desk, at, secs, &mut t);
            let c = e.drag_end(r, at, Mods::default(), &desk, t);
            desk.apply(&c);
            settle(&mut e, &desk, &mut t);
            assert!(e.groups().is_empty(), "merged at {at:?}");
            assert_eq!(desk.rect(2), r);
        }
    }

    #[test]
    fn a_title_bar_merge_can_be_backed_out_of_or_held_off_with_shift() {
        let full = Rect::new(0.0, 0.0, 2560.0, 1400.0);
        let desk = FakeDesk::new(&[(2, B), (1, full)]);
        desk.maximized.borrow_mut().push(1);
        let mut e = Engine::new(cfg());
        let mut t = 0.0;
        e.drag_start(2, B, t);
        hold(&mut e, &desk, Point::new(900.0, 20.0), 1.0, &mut t);
        let away = Point::new(900.0, 500.0);
        let r = hold(&mut e, &desk, away, 0.1, &mut t);
        let c = e.drag_end(r, away, Mods::default(), &desk, t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        assert!(e.groups().is_empty());
        e.drag_start(2, r, t);
        let r = hold(&mut e, &desk, Point::new(900.0, 20.0), 1.0, &mut t);
        let shift = Mods { bypass: true, ..Mods::default() };
        let c = e.drag_end(r, Point::new(900.0, 20.0), shift, &desk, t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        assert!(e.groups().is_empty());
    }

    #[test]
    fn dropping_on_a_grouped_windows_title_bar_splits_its_place() {
        let (mut e, desk, mut t) = video_setup();
        assert_eq!(e.groups()[0].len(), 3);
        desk.wins.borrow_mut().insert(0, WindowInfo { id: 9, rect: B });
        e.drag_start(9, B, t);
        let at = Point::new(300.0, 115.0);
        let r = Rect::new(200.0, 105.0, 300.0, 250.0);
        *desk.mouse.borrow_mut() = Some(at);
        desk.set(9, r);
        for _ in 0..60 {
            t += 0.016;
            e.drag_update(r, Mods::default(), &desk, t);
        }
        let c = e.drag_end(r, at, Mods::default(), &desk, t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        assert_eq!(e.groups()[0].len(), 4);
        assert_eq!(desk.rect(1), Rect::new(100.0, 100.0, 396.0, 600.0));
        assert_eq!(desk.rect(9), Rect::new(504.0, 100.0, 396.0, 600.0));
    }

    #[test]
    fn dragging_a_maximized_window_away_still_snaps() {
        let mut e = Engine::new(cfg());
        let big = Rect::new(0.0, 0.0, 2560.0, 1400.0);
        let desk = FakeDesk::new(&[(1, A), (2, big)]);
        let mut t = 0.0;
        desk.to_front(2);
        e.drag_start(2, big, t);
        // The system shrinks it back to normal size under the cursor.
        for r in [Rect::new(1300.0, 40.0, 300.0, 250.0), Rect::new(1100.0, 120.0, 300.0, 250.0), Rect::new(915.0, 150.0, 300.0, 250.0)] {
            t += 0.016;
            desk.set(2, r);
            let c = e.drag_update(r, Mods::default(), &desk, t);
            desk.apply(&c);
        }
        let r = desk.rect(2);
        let c = e.drag_end(r, Point::new(r.x + 40.0, r.y + 10.0), Mods::default(), &desk, t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        assert_eq!(e.groups().len(), 1);
        assert_eq!(desk.rect(2), Rect::new(908.0, 100.0, 300.0, 600.0));
    }

    #[test]
    fn a_window_the_system_tiles_on_drop_is_left_alone() {
        let mut e = Engine::new(cfg());
        let desk = FakeDesk::new(&[(1, A), (2, B)]);
        let mut t = 0.0;
        desk.to_front(2);
        e.drag_start(2, B, t);
        t += 0.016;
        let near = Rect::new(915.0, 150.0, 300.0, 250.0);
        desk.set(2, near);
        e.drag_update(near, Mods::default(), &desk, t);
        // On release the system snaps it to a screen half next to A.
        let tiled = Rect::new(908.0, 0.0, 1652.0, 1400.0);
        desk.set(2, tiled);
        let c = e.drag_end(tiled, Point::new(1000.0, 10.0), Mods::default(), &desk, t + 0.016);
        desk.apply(&c);
        assert!(e.groups().is_empty());
        assert_eq!(desk.rect(2), tiled);
    }

    #[test]
    fn resizing_a_loose_window_is_ignored() {
        let mut e = Engine::new(cfg());
        let desk = FakeDesk::new(&[(1, A), (2, B)]);
        // Drag B's left edge until it almost touches A.
        e.drag_start(2, B, 0.0);
        let r = Rect::from_edges(915.0, 150.0, 1600.0, 400.0);
        desk.set(2, r);
        let c = e.drag_update(r, Mods::default(), &desk, 0.016);
        assert!(c.is_empty(), "{c:?}");
        let c = e.drag_end(r, Point::new(915.0, 200.0), Mods::default(), &desk, 0.032);
        assert!(c.is_empty(), "{c:?}");
        assert!(e.groups().is_empty());
    }

    #[test]
    fn a_drag_that_never_ends_can_be_cancelled() {
        let (mut e, desk, mut t) = video_setup();
        e.drag_start(1, desk.rect(1), t);
        let moved = desk.rect(1).translate(40.0, 0.0);
        desk.set(1, moved);
        t += 0.016;
        let c = e.drag_update(moved, Mods::default(), &desk, t);
        desk.apply(&c);
        assert!(e.is_dragging());
        let c = e.drag_cancel(t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        assert!(!e.is_dragging());
        // The group stayed whole and followed as far as the drag got.
        assert_eq!(e.groups()[0].len(), 3);
        assert_eq!(desk.rect(2).x, 948.0);
        assert!(e.drag_cancel(t).is_empty());
    }

    #[test]
    fn unmanageable_windows_are_skipped() {
        let mut e = Engine::new(cfg());
        let mut desk = FakeDesk::new(&[(1, A), (2, B)]);
        desk.locked.push(1);
        let mut t = 0.0;
        drag(&mut e, &desk, 2, Rect::new(915.0, 150.0, 300.0, 250.0), Mods::default(), &mut t);
        assert!(e.groups().is_empty());
    }

    #[test]
    fn focusing_a_group_raises_it_once() {
        let (mut e, _desk, t) = video_setup();
        // The drop already brought the group forward.
        assert!(e.window_focused(3, t).is_empty());
        assert!(e.window_focused(99, t).is_empty());
        let c = e.window_focused(1, t);
        assert_eq!(c, vec![Command::Raise { ids: vec![2, 3], leader: 1 }]);
        assert!(e.window_focused(2, t).is_empty());
    }

    #[test]
    fn animations_arrive_exactly_and_the_frame_stays() {
        let mut e = Engine::new(animated());
        let desk = FakeDesk::new(&[(1, A), (2, B)]);
        let mut t = 0.0;
        let c = drag(&mut e, &desk, 2, Rect::new(915.0, 150.0, 300.0, 250.0), Mods::default(), &mut t);
        assert_eq!(desk.rect(2), Rect::new(908.0, 100.0, 300.0, 600.0));
        let steps = c.iter().filter(|c| matches!(c, Command::SetFrame { id: 2, last: false, .. })).count();
        assert!(steps >= 5, "expected a visible animation, got {steps} steps");
        // While the two loose windows reach for each other the liquid is on
        // layer 0, just above the window being approached.
        let reaching = c.iter().any(|c| {
            matches!(c, Command::Glass { layer: 0, scene: Some(_), above } if above == &vec![1])
        });
        assert!(reaching);
        // After the drop it belongs to the new group's frame, and stays.
        let gid = e.groups()[0].id;
        assert_eq!(last_glass(&c, 0), Some(None));
        let frame = last_glass(&c, gid).flatten().expect("no frame round the group");
        assert_eq!(frame_of(&e, gid).as_ref(), Some(&frame));
        assert!(frame.still && frame.intensity == 1.0 && frame.links.is_empty(), "{frame:?}");
        let want = |rect| Shape { rect, kind: ShapeKind::Solid, strength: 1.0, band: 4.0 };
        assert_eq!(frame.shapes, vec![want(A), want(Rect::new(908.0, 100.0, 300.0, 600.0))]);
        // The new picture went up before the old one came down.
        let up = c.iter().position(|c| matches!(c, Command::Glass { layer, scene: Some(_), .. } if *layer == gid));
        let down = c.iter().position(|c| matches!(c, Command::Glass { layer: 0, scene: None, .. }));
        assert!(up.unwrap() < down.unwrap());
    }

    #[test]
    fn the_edges_reach_out_before_the_snap() {
        let mut e = Engine::new(animated());
        let desk = FakeDesk::new(&[(1, A), (2, B)]);
        e.drag_start(2, B, 0.0);
        // 80 away: glass on both windows, edges swelling, but not joined and
        // no landing spot yet.
        let r = Rect::new(980.0, 150.0, 300.0, 250.0);
        desk.set(2, r);
        let mut all = Vec::new();
        for i in 1..=40 {
            all.extend(e.drag_update(r, Mods::default(), &desk, 0.016 * i as f64));
        }
        let scene = last_glass(&all, 0).flatten().expect("no glass");
        assert!(scene.shapes.iter().all(|s| s.kind != ShapeKind::Ghost));
        assert_eq!((scene.shapes[0].rect, scene.shapes[1].rect), (A, r));
        let link = scene.links[0];
        assert_eq!((link.a, link.b, link.side), (0, 1, Side::Right));
        assert!(link.pull > 0.2 && link.pull < 1.0, "{link:?}");
        let s = scene.shapes[0];
        assert!(s.strength > 0.2 && s.strength < 0.95 && s.band > 1.0 && s.band < 4.0, "{s:?}");
        // 15 away: joined by a bridge, with a ghost of the landing spot.
        let r = Rect::new(915.0, 150.0, 300.0, 250.0);
        desk.set(2, r);
        for i in 0..60 {
            all.extend(e.drag_update(r, Mods::default(), &desk, 0.7 + 0.016 * i as f64));
        }
        let scene = last_glass(&all, 0).flatten().expect("no glass");
        let ghost = scene.shapes.iter().find(|s| s.kind == ShapeKind::Ghost).unwrap();
        assert_eq!(ghost.rect, Rect::new(908.0, 100.0, 300.0, 600.0));
        assert!(scene.links[0].pull > 1.5 && scene.links[0].spread > 0.2, "{:?}", scene.links[0]);
        assert_eq!((scene.shapes[0].strength, scene.shapes[0].band), (1.0, 4.0));
    }

    #[test]
    fn backing_away_lets_the_liquid_go() {
        let mut e = Engine::new(animated());
        let desk = FakeDesk::new(&[(1, A), (2, B)]);
        let mut t = 0.0;
        e.drag_start(2, B, t);
        let near = Rect::new(915.0, 150.0, 300.0, 250.0);
        desk.set(2, near);
        for _ in 0..40 {
            t += 0.016;
            e.drag_update(near, Mods::default(), &desk, t);
        }
        // Carry it far off and drop it there.
        let far = Rect::new(1500.0, 700.0, 300.0, 250.0);
        desk.set(2, far);
        t += 0.016;
        let mut c = e.drag_update(far, Mods::default(), &desk, t);
        let fading = last_glass(&c, 0).flatten().expect("the glass vanished at once");
        assert!(fading.shapes.iter().all(|s| s.kind != ShapeKind::Ghost));
        c.extend(e.drag_end(far, Point::new(1540.0, 710.0), Mods::default(), &desk, t + 0.016));
        c.extend(settle(&mut e, &desk, &mut t));
        assert!(e.groups().is_empty());
        assert_eq!(last_glass(&c, 0), Some(None));
        assert_eq!(desk.rect(2), far);
    }

    #[test]
    fn a_moved_group_takes_its_frame_along() {
        let (mut e, desk, mut t) = video_setup();
        let gid = e.groups()[0].id;
        let before = frame_of(&e, gid).unwrap();
        assert_eq!(before.shapes.len(), 3);
        let to = desk.rect(1).translate(150.0, 80.0);
        let c = drag(&mut e, &desk, 1, to, Mods::default(), &mut t);
        let after = frame_of(&e, gid).unwrap();
        // Exactly the same picture, somewhere else: the platform can move it
        // without drawing it again.
        assert_eq!(before.moved_to(&after), Some((150.0, 80.0)));
        // While window 1 was in hand the frame sat beneath it, above the rest.
        let beneath = c.iter().any(|c| matches!(c, Command::Glass { layer, above, .. } if *layer == gid && above == &vec![2, 3]));
        let on_top = matches!(e.frames[&gid].sent.as_ref(), Some((_, above)) if above == &vec![1, 2, 3]);
        assert!(beneath && on_top);
    }

    #[test]
    fn a_fast_drag_fades_the_frame_and_it_comes_back() {
        let (mut e, desk, mut t) = video_setup();
        let gid = e.groups()[0].id;
        let from = desk.rect(1);
        e.drag_start(1, from, t);
        let mut faintest: f64 = 1.0;
        for i in 1..=12 {
            t += 0.016;
            let r = from.translate(70.0 * i as f64, 0.0);
            desk.set(1, r);
            let c = e.drag_update(r, Mods::default(), &desk, t);
            desk.apply(&c);
            if let Some(Some(scene)) = last_glass(&c, gid) {
                faintest = faintest.min(scene.intensity);
            }
        }
        assert!(faintest < 0.7, "the frame never faded: {faintest}");
        let r = desk.rect(1);
        let c = e.drag_end(r, Point::new(r.x + 40.0, r.y + 10.0), Mods::default(), &desk, t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        let frame = frame_of(&e, gid).unwrap();
        assert_eq!((frame.intensity, frame.still), (1.0, true));
    }

    #[test]
    fn pulling_a_window_out_stretches_the_liquid_until_it_tears() {
        let (mut e, desk, mut t) = video_setup();
        let gid = e.groups()[0].id;
        let mods = Mods { detach: true, ..Mods::default() };
        let from = desk.rect(3);
        desk.to_front(3);
        e.drag_start(3, from, t);
        // A little way: nothing else moves, the group is still whole, and
        // the window is drawn where it is, held by liquid from both of its
        // neighbours.
        let mut pulls = Vec::new();
        for i in 1..=6 {
            t += 0.016;
            let r = from.translate(5.0 * i as f64, 4.0 * i as f64);
            desk.set(3, r);
            let c = e.drag_update(r, mods, &desk, t);
            assert!(acts(&c).is_empty(), "{c:?}");
            desk.apply(&c);
            assert_eq!(e.groups()[0].len(), 3);
            let scene = frame_of(&e, gid).unwrap();
            let held = scene.shapes.iter().position(|s| s.kind == ShapeKind::Held).expect("not drawn in hand");
            assert_eq!(scene.shapes[held].rect, r);
            assert_eq!(scene.links.iter().filter(|l| l.b == held).count(), 2);
            pulls.push(scene.links[0].pull);
        }
        // Joined throughout, and drawn thinner the further it goes.
        assert!(pulls.iter().all(|p| *p > 1.0) && pulls[5] < pulls[0], "{pulls:?}");
        // Further, and it tears free: the group closes up without it.
        let mut torn_at = None;
        for i in 7..=40 {
            t += 0.016;
            let r = from.translate(5.0 * i as f64, 4.0 * i as f64);
            desk.set(3, r);
            let c = e.drag_update(r, mods, &desk, t);
            desk.apply(&c);
            if torn_at.is_none() && e.groups()[0].len() == 2 {
                torn_at = Some(i);
            }
        }
        assert_eq!(torn_at, Some(9));
        // Torn out of this group, it is not offered a way back in on the
        // same drag, even right up against the group's edge.
        t += 1.0;
        let edge = Rect::new(1218.0, 300.0, 300.0, 296.0);
        desk.set(3, edge);
        let c = e.drag_update(edge, mods, &desk, t);
        desk.apply(&c);
        let offered = frame_of(&e, gid).is_some_and(|s| s.shapes.iter().any(|s| s.kind == ShapeKind::Ghost));
        assert!(!offered && e.groups()[0].len() == 2);
        let far = from.translate(5.0 * 40.0, 4.0 * 40.0);
        desk.set(3, far);
        let c = e.drag_update(far, mods, &desk, t + 0.016);
        desk.apply(&c);
        let r = desk.rect(3);
        let c = e.drag_end(r, Point::new(r.x + 40.0, r.y + 10.0), mods, &desk, t);
        desk.apply(&c);
        settle(&mut e, &desk, &mut t);
        assert_eq!(desk.rect(2), Rect::new(908.0, 100.0, 300.0, 600.0));
        assert_eq!((desk.rect(3).w, desk.rect(3).h), (300.0, 260.0));
        let scene = frame_of(&e, gid).unwrap();
        assert!(scene.still && scene.links.is_empty() && scene.shapes.iter().all(|s| s.kind == ShapeKind::Solid));
        assert!(e.approach.is_none() && e.tether.is_none());
    }

    #[test]
    fn glass_letting_go_stays_round_a_window_that_shrinks_back() {
        // Once gliding there, once jumping straight there.
        for animate in [true, false] {
            let (mut e, desk, mut t) = video_setup();
            e.set_config(EngineConfig { animate, ..animated() });
            let gid = e.groups()[0].id;
            let mods = Mods { detach: true, ..Mods::default() };
            let from = desk.rect(3);
            assert_eq!(from.h, 296.0);
            desk.to_front(3);
            e.drag_start(3, from, t);
            let mut r = from;
            for i in 1..=14 {
                t += 0.016;
                r = from.translate(8.0 * i as f64, 7.0 * i as f64);
                desk.set(3, r);
                let c = e.drag_update(r, mods, &desk, t);
                desk.apply(&c);
            }
            assert_eq!(e.groups()[0].len(), 2, "not torn free");
            let c = e.drag_end(r, Point::new(r.x + 40.0, r.y + 10.0), mods, &desk, t);
            desk.apply(&c);
            // Dropped loose, the window goes back to the size it had before
            // it joined. What is left of its glass is still round it on
            // every frame of the way, not left behind at the size it had in
            // the group.
            let mut seen = 0;
            let mut sizes = Vec::new();
            for _ in 0..40 {
                t += 0.016;
                let c = e.tick(&desk, t);
                desk.apply(&c);
                let Some(scene) = frame_of(&e, gid) else { continue };
                if let Some(held) = scene.shapes.iter().find(|s| s.kind == ShapeKind::Held) {
                    let at = desk.rect(3);
                    let off = (held.rect.x - at.x).abs().max((held.rect.y - at.y).abs());
                    let size = (held.rect.w - at.w).abs().max((held.rect.h - at.h).abs());
                    assert!(off <= 1.0 && size <= 1.0, "glass at {:?}, window at {at:?}", held.rect);
                    sizes.push(at.h);
                    seen += 1;
                }
            }
            assert!(seen > 5, "the glass was gone after {seen} frames");
            if animate {
                // It really was caught part of the way there.
                assert!(sizes.iter().any(|h| *h > 262.0 && *h < 294.0), "{sizes:?}");
            }
            assert_eq!((desk.rect(3).w, desk.rect(3).h), (300.0, 260.0));
            settle(&mut e, &desk, &mut t);
            assert!(e.approach.is_none());
        }
    }

    #[test]
    fn a_window_pulled_a_little_springs_back() {
        let (mut e, desk, mut t) = video_setup();
        let gid = e.groups()[0].id;
        let mods = Mods { detach: true, ..Mods::default() };
        let home = desk.rect(3);
        desk.to_front(3);
        e.drag_start(3, home, t);
        let mut r = home;
        for i in 1..=5 {
            t += 0.016;
            r = home.translate(6.0 * i as f64, 3.0 * i as f64);
            desk.set(3, r);
            let c = e.drag_update(r, mods, &desk, t);
            desk.apply(&c);
        }
        let c = e.drag_end(r, Point::new(r.x + 40.0, r.y + 10.0), mods, &desk, t);
        desk.apply(&c);
        // While it travels back the liquid is still there to close over it.
        let scene = frame_of(&e, gid).unwrap();
        assert_eq!(scene.links.len(), 2);
        settle(&mut e, &desk, &mut t);
        assert_eq!(desk.rect(3), home);
        assert_eq!(e.groups()[0].len(), 3);
        let scene = frame_of(&e, gid).unwrap();
        assert!(scene.still && scene.links.is_empty());
    }

    #[test]
    fn turning_the_glass_off_takes_every_picture_down() {
        let (mut e, _desk, t) = video_setup();
        let gid = e.groups()[0].id;
        e.set_config(EngineConfig { glow: false, ..cfg() });
        let c = e.refresh(t);
        assert_eq!(c, vec![Command::Glass { layer: gid, scene: None, above: vec![] }]);
        assert!(!e.wants_ticks());
        // And back on again.
        e.set_config(cfg());
        let c = e.refresh(t);
        assert!(matches!(last_glass(&c, gid), Some(Some(_))));
    }

    #[test]
    fn without_a_standing_frame_the_glass_fades_after_the_join() {
        let mut e = Engine::new(EngineConfig { frame: false, ..animated() });
        let desk = FakeDesk::new(&[(1, A), (2, B)]);
        let mut t = 0.0;
        let c = drag(&mut e, &desk, 2, Rect::new(915.0, 150.0, 300.0, 250.0), Mods::default(), &mut t);
        let gid = e.groups()[0].id;
        // It showed while the windows came together...
        assert!(c.iter().any(|c| matches!(c, Command::Glass { layer, scene: Some(_), .. } if *layer == gid)));
        // ...and is gone once everything is at rest.
        assert_eq!(last_glass(&c, gid), Some(None));
        assert_eq!(frame_of(&e, gid), None);
    }

    #[test]
    fn closing_a_window_takes_the_frame_down_with_the_group() {
        let mut e = Engine::new(cfg());
        let desk = FakeDesk::new(&[(1, A), (2, B)]);
        let mut t = 0.0;
        drag(&mut e, &desk, 2, Rect::new(915.0, 150.0, 300.0, 250.0), Mods::default(), &mut t);
        let gid = e.groups()[0].id;
        let c = e.window_gone(2, t);
        assert!(e.groups().is_empty());
        assert_eq!(last_glass(&c, gid), Some(None));
        settle(&mut e, &desk, &mut t);
    }
}

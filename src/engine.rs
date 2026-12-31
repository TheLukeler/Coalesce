//! The brain of the app, with no operating-system code in it. The platform
//! layer feeds it events (a window started moving, was minimized, closed…)
//! and carries out the commands it returns. Keeping it pure means the whole
//! behaviour can be tested, and replayed in the simulator, on any machine.

use std::collections::HashMap;

use crate::geom::{Point, Rect, Side};
use crate::glow::{GlowScene, Shape, ShapeKind};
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
    pub glow: bool,
    pub group_minimize: bool,
    pub group_raise: bool,
    pub anim_secs: f64,
    /// Corner radius used for the outline, in design pixels.
    pub corner_radius: f64,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            gap: 8.0,
            snap_distance: 28.0,
            animate: true,
            glow: true,
            group_minimize: true,
            group_raise: true,
            anim_secs: 0.2,
            corner_radius: 10.0,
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
    /// Bring `ids` up to sit directly behind `leader`, without taking focus.
    Raise { ids: Vec<WinId>, leader: WinId },
    /// Show this outline, or hide the overlay.
    Glow(Option<GlowScene>),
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
    /// Size to give the window back if it was pulled out of a group.
    restore: Option<(f64, f64)>,
    sticky: Option<(WinId, Side)>,
    proposal: Option<Proposal>,
}

struct Anim {
    id: WinId,
    from: Rect,
    to: Rect,
    start: f64,
    dur: f64,
}

#[derive(Clone, Copy, PartialEq)]
enum GlowMode {
    Off,
    /// Shapes are supplied by the drag in progress.
    Approach,
    /// Follow a group while it settles, then fade.
    Settle { group: u32, until: f64 },
}

struct GlowState {
    mode: GlowMode,
    shapes: Vec<Shape>,
    intensity: f64,
    target: f64,
    blend: f64,
    blend_target: f64,
    scale: f64,
    visible: bool,
}

pub struct Engine {
    cfg: EngineConfig,
    groups: Vec<Group>,
    next_group: u32,
    drag: Option<Drag>,
    anims: Vec<Anim>,
    glow: GlowState,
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
            glow: GlowState {
                mode: GlowMode::Off,
                shapes: Vec::new(),
                intensity: 0.0,
                target: 0.0,
                blend: 0.0,
                blend_target: 0.0,
                scale: 1.0,
                visible: false,
            },
            floating: HashMap::new(),
            verify_at: None,
            retries: HashMap::new(),
            last_cmd: HashMap::new(),
            settled: HashMap::new(),
            focus_group: None,
            now: 0.0,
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

    /// True while animations, the outline or a pending check need `tick`
    /// called at display rate.
    pub fn wants_ticks(&self) -> bool {
        !self.anims.is_empty()
            || self.glow.visible
            || self.glow.target > 0.0
            || self.verify_at.is_some()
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
        if let GlowMode::Settle { until, .. } = self.glow.mode {
            if now >= until {
                self.glow.target = 0.0;
            }
        }
        let rate = if self.glow.target > self.glow.intensity { 18.0 } else { 7.0 };
        let k = 1.0 - (-dt * rate).exp();
        self.glow.intensity += (self.glow.target - self.glow.intensity) * k;
        let kb = 1.0 - (-dt * 12.0).exp();
        self.glow.blend += (self.glow.blend_target - self.glow.blend) * kb;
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
            restore: None,
            sticky: None,
            proposal: None,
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
            let dist = ((rect.x - drag.rect.x).powi(2) + (rect.y - drag.rect.y).powi(2)).sqrt();
            let inst = dist / dt;
            drag.speed += (inst - drag.speed) * (1.0 - (-dt * 20.0).exp());
            drag.last_time = now;
        }
        drag.rect = rect;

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
                    self.detach_dragged(gid, &mut out);
                    self.update_free(rect, mods, desk, &mut out);
                } else {
                    self.follow_move(gid, id, rect, false, &mut out);
                }
            }
            DragMode::GroupResize(gid) => self.follow_resize(gid, id, rect, &mut out),
            DragMode::Free => self.update_free(rect, mods, desk, &mut out),
            DragMode::Pending | DragMode::Ignored => {}
        }
        self.push_glow(&mut out);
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
                    self.glow.target = 0.0;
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
                    }
                }
            },
            DragMode::GroupMove(gid) => {
                self.follow_move(gid, drag.id, rect, true, &mut out);
                self.touch(gid);
            }
            DragMode::GroupResize(gid) => {
                if let Some(i) = self.group_index(gid) {
                    for (m, r) in self.groups[i].layout() {
                        out.push(Command::SetFrame { id: m, rect: r, last: true });
                    }
                    self.touch(gid);
                }
            }
            DragMode::Pending | DragMode::Ignored => {}
        }
        self.push_glow(&mut out);
        out
    }

    /// Abandon a drag whose end was never reported. Whatever the group looked
    /// like at that moment is made final, and nothing snaps.
    pub fn drag_cancel(&mut self, now: f64) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        let Some(drag) = self.drag.take() else { return out };
        self.glow.target = 0.0;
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
        self.push_glow(&mut out);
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

    /// Take a window out of a group and let the rest close up.
    fn remove_member(&mut self, gid: u32, id: WinId, out: &mut Vec<Command>) {
        let Some(i) = self.group_index(gid) else { return };
        let before: HashMap<WinId, Rect> = self.groups[i].layout().into_iter().collect();
        self.anims.retain(|a| a.id != id);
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
            }
        }
    }

    fn update_free(&mut self, rect: Rect, mods: Mods, desk: &dyn Desktop, out: &mut Vec<Command>) {
        let _ = out;
        let scale = desk.scale(&rect);
        let p = self.params(scale);
        let Some(drag) = self.drag.as_mut() else { return };
        if mods.bypass || !self.cfg.enabled {
            drag.proposal = None;
            drag.sticky = None;
            self.glow.target = 0.0;
            return;
        }
        let id = drag.id;
        let mut windows: Vec<WindowInfo> = desk
            .windows()
            .into_iter()
            .filter(|w| w.id != id && !drag.excluded.contains(&w.id))
            .collect();
        let cand = loop {
            match find_candidate(&rect, &windows, &self.groups, &p, drag.sticky, p.glow_range) {
                Some(c) if !desk.can_manage(c.target) => {
                    drag.excluded.push(c.target);
                    windows.retain(|w| w.id != c.target);
                }
                other => break other,
            }
        };
        let Some(c) = cand else {
            drag.proposal = None;
            drag.sticky = None;
            self.glow.target = 0.0;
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

        // The outline: the target (and everyone in its group), the window in
        // hand, and a ghost of where it would land.
        let mut shapes = Vec::new();
        let members = self
            .groups
            .iter()
            .find(|g| g.contains(c.target))
            .map(|g| g.layout())
            .unwrap_or_else(|| vec![(c.target, target_rect)]);
        for (_, r) in members {
            shapes.push(Shape { rect: r, kind: ShapeKind::Solid, strength: 1.0 });
        }
        // Only fade the outline of the window in hand once it is moving fast
        // enough for the overlay to visibly trail behind it.
        let calm = 1.0 / (1.0 + (drag.speed / (1500.0 * scale)).powi(2));
        let calm = if calm > 0.9 { 1.0 } else { calm };
        shapes.push(Shape { rect, kind: ShapeKind::Held, strength: calm });
        if let Some(pr) = &proposal {
            shapes.push(Shape { rect: pr.dest, kind: ShapeKind::Ghost, strength: 1.0 });
        }
        let nearness =
            1.0 - ((c.dist - p.distance) / (p.glow_range - p.distance).max(1.0)).clamp(0.0, 1.0);
        drag.proposal = proposal;
        let snapping = drag.proposal.is_some();
        self.glow.mode = GlowMode::Approach;
        self.glow.shapes = shapes;
        self.glow.scale = scale;
        self.glow.target = if snapping { 1.0 } else { 0.25 + 0.6 * nearness };
        self.glow.blend_target = scale * if snapping { 46.0 } else { 14.0 + 26.0 * nearness };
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
        if let Some(r) = actual.get(&p.target) {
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
            if m == id || !from.approx_eq(&to, 0.5) {
                self.move_window(m, from, to, out);
            }
        }
        if self.cfg.group_raise && !others.is_empty() {
            out.push(Command::Raise { ids: others, leader: id });
        }
        self.focus_group = Some(gid);
        self.touch(gid);
        self.glow.mode = GlowMode::Settle { group: gid, until: self.now + self.settle_time() + 0.45 };
        self.glow.target = 1.0;
        self.glow.scale = scale;
        self.glow.blend_target = scale * 30.0;
    }

    fn push_glow(&mut self, out: &mut Vec<Command>) {
        if !self.cfg.glow {
            if self.glow.visible {
                self.glow.visible = false;
                out.push(Command::Glow(None));
            }
            return;
        }
        if let GlowMode::Settle { group, .. } = self.glow.mode {
            match self.group_index(group) {
                Some(i) => {
                    let shapes = self.groups[i]
                        .members()
                        .into_iter()
                        .filter_map(|m| self.current_rect(m))
                        .map(|rect| Shape { rect, kind: ShapeKind::Solid, strength: 1.0 })
                        .collect();
                    self.glow.shapes = shapes;
                }
                None => self.glow.target = 0.0,
            }
        }
        let fading_out = self.glow.target <= 0.0 && self.glow.intensity < 0.01;
        if fading_out || self.glow.shapes.is_empty() {
            if self.glow.visible {
                self.glow.visible = false;
                self.glow.mode = GlowMode::Off;
                self.glow.intensity = 0.0;
                out.push(Command::Glow(None));
            }
            return;
        }
        self.glow.visible = true;
        out.push(Command::Glow(Some(GlowScene {
            shapes: self.glow.shapes.clone(),
            blend: self.glow.blend,
            intensity: self.glow.intensity,
            radius: self.cfg.corner_radius * self.glow.scale,
            scale: self.glow.scale,
        })));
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
            self.glow.target = 0.0;
        }
        if let Some(gid) = self.group_of(id).map(|g| g.id) {
            self.remove_member(gid, id, &mut out);
        }
        self.push_glow(&mut out);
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

    pub fn ungroup_all(&mut self, now: f64) -> Vec<Command> {
        self.advance(now);
        self.groups.clear();
        self.floating.clear();
        self.settled.clear();
        self.anims.clear();
        self.retries.clear();
        self.last_cmd.clear();
        self.verify_at = None;
        self.focus_group = None;
        self.glow.target = 0.0;
        let mut out = Vec::new();
        self.push_glow(&mut out);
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
            if now >= at && self.anims.is_empty() && self.drag.is_none() {
                self.verify_at = None;
                self.check(desk, &mut out);
            }
        }
        self.push_glow(&mut out);
        out
    }

    /// Call now and then while idle: notices windows that were moved or
    /// resized behind our back and windows that will not take the size asked.
    pub fn validate(&mut self, desk: &dyn Desktop, now: f64) -> Vec<Command> {
        self.advance(now);
        let mut out = Vec::new();
        if self.drag.is_none() && self.anims.is_empty() && self.verify_at.is_none() {
            self.check(desk, &mut out);
        }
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
            for (m, want, have) in &off {
                // A window that stayed bigger than asked has a minimum size.
                let min_w = if have.w > want.w + tol { have.w } else { 0.0 };
                let min_h = if have.h > want.h + tol { have.h } else { 0.0 };
                if (min_w > 0.0 || min_h > 0.0) && self.groups[gi].set_min(*m, min_w, min_h) {
                    learned = true;
                }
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
                let work = desk.work_area(&self.groups[gi].rect);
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
    }

    impl FakeDesk {
        pub fn new(wins: &[(WinId, Rect)]) -> Self {
            Self {
                wins: RefCell::new(wins.iter().map(|&(id, rect)| WindowInfo { id, rect }).collect()),
                mins: HashMap::new(),
                grid: HashMap::new(),
                work: Rect::new(0.0, 0.0, 2560.0, 1400.0),
                locked: Vec::new(),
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
                if let Command::SetFrame { id, rect, .. } = c {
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
            !self.locked.contains(&id)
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

    fn cfg() -> EngineConfig {
        EngineConfig { animate: false, ..EngineConfig::default() }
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
        let c = e.window_minimized(1, t);
        assert_eq!(c, vec![Command::Minimize(2), Command::Minimize(3)]);
        assert!(e.window_minimized(2, t).is_empty());
        let c = e.window_restored(3, t);
        assert!(c.contains(&Command::Restore(1)) && c.contains(&Command::Restore(2)));
        assert!(e.window_restored(1, t).is_empty());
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
    fn animations_arrive_exactly_and_the_outline_goes_away() {
        let mut e = Engine::new(EngineConfig::default());
        let desk = FakeDesk::new(&[(1, A), (2, B)]);
        let mut t = 0.0;
        let c = drag(&mut e, &desk, 2, Rect::new(915.0, 150.0, 300.0, 250.0), Mods::default(), &mut t);
        assert_eq!(desk.rect(2), Rect::new(908.0, 100.0, 300.0, 600.0));
        let steps = c.iter().filter(|c| matches!(c, Command::SetFrame { id: 2, last: false, .. })).count();
        assert!(steps >= 5, "expected a visible animation, got {steps} steps");
        assert!(c.iter().any(|c| matches!(c, Command::Glow(Some(_)))));
        assert_eq!(c.iter().rev().find(|c| matches!(c, Command::Glow(_))), Some(&Command::Glow(None)));
    }

    #[test]
    fn the_outline_reaches_out_before_the_snap() {
        let mut e = Engine::new(EngineConfig::default());
        let desk = FakeDesk::new(&[(1, A), (2, B)]);
        e.drag_start(2, B, 0.0);
        // 80 away: outline showing, but no landing spot yet.
        let r = Rect::new(980.0, 150.0, 300.0, 250.0);
        desk.set(2, r);
        e.drag_update(r, Mods::default(), &desk, 0.016);
        let c = e.drag_update(r, Mods::default(), &desk, 0.2);
        let Some(Command::Glow(Some(scene))) = c.last() else { panic!("no outline: {c:?}") };
        assert!(scene.shapes.iter().all(|s| s.kind != ShapeKind::Ghost));
        assert!(scene.intensity > 0.2 && scene.intensity < 0.9);
        // 15 away: full strength with a ghost of the landing spot.
        let r = Rect::new(915.0, 150.0, 300.0, 250.0);
        desk.set(2, r);
        let mut c = Vec::new();
        for i in 0..30 {
            c = e.drag_update(r, Mods::default(), &desk, 0.3 + 0.016 * i as f64);
        }
        let Some(Command::Glow(Some(scene))) = c.last() else { panic!("no outline") };
        let ghost = scene.shapes.iter().find(|s| s.kind == ShapeKind::Ghost).unwrap();
        assert_eq!(ghost.rect, Rect::new(908.0, 100.0, 300.0, 600.0));
        assert!(scene.intensity > 0.95);
    }
}

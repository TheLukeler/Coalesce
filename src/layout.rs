//! A group of windows is a small split tree: every leaf is a window, every
//! split lays its children out in a row or a column with a fixed gap between
//! them. All the "fused" behaviour (auto-fit, shared seams, reflow when a
//! window leaves) is an operation on this tree.

use crate::geom::{Axis, Rect, Side};

pub type WinId = u64;

/// Used until a window tells us (by refusing a size) what its real minimum is.
pub const DEFAULT_MIN_W: f64 = 160.0;
pub const DEFAULT_MIN_H: f64 = 100.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Leaf {
    pub id: WinId,
    pub min_w: f64,
    pub min_h: f64,
}

impl Leaf {
    pub fn new(id: WinId) -> Self {
        Self { id, min_w: DEFAULT_MIN_W, min_h: DEFAULT_MIN_H }
    }

    fn min(&self, axis: Axis) -> f64 {
        match axis {
            Axis::H => self.min_w,
            Axis::V => self.min_h,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Split {
    pub axis: Axis,
    pub children: Vec<Node>,
    /// Extent of each child along `axis`. Together with the gaps these always
    /// add up to the split's own extent.
    pub sizes: Vec<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Leaf(Leaf),
    Split(Split),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// Everyone along the axis shares the change in proportion to their size.
    Proportional,
    /// Only the child touching this side changes (a dragged edge).
    AbsorbAt(Side),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removal {
    NotFound,
    Removed,
    /// Only one window was left, so the group no longer exists.
    Dissolved(WinId),
}

fn gaps(n: usize, gap: f64) -> f64 {
    gap * (n.saturating_sub(1)) as f64
}

fn min_extent(node: &Node, axis: Axis, gap: f64) -> f64 {
    match node {
        Node::Leaf(l) => l.min(axis),
        Node::Split(s) => {
            let mins = s.children.iter().map(|c| min_extent(c, axis, gap));
            if s.axis == axis {
                mins.sum::<f64>() + gaps(s.children.len(), gap)
            } else {
                mins.fold(0.0, f64::max)
            }
        }
    }
}

/// Scale `sizes` so they add up to `total`, never taking a slot below its
/// minimum unless there is no other way.
fn distribute_proportional(sizes: &mut [f64], mins: &[f64], total: f64) {
    let n = sizes.len();
    if n == 0 {
        return;
    }
    let min_sum: f64 = mins.iter().sum();
    if min_sum >= total {
        // Cannot honour every minimum: share the shortfall evenly by ratio.
        let k = if min_sum > 0.0 { total / min_sum } else { 0.0 };
        for i in 0..n {
            sizes[i] = mins[i] * k;
        }
        return;
    }
    let mut fixed = vec![false; n];
    loop {
        let fixed_sum: f64 = (0..n).filter(|&i| fixed[i]).map(|i| mins[i]).sum();
        let free_sum: f64 = (0..n).filter(|&i| !fixed[i]).map(|i| sizes[i].max(1e-6)).sum();
        let avail = total - fixed_sum;
        let k = avail / free_sum;
        let mut changed = false;
        for i in 0..n {
            if !fixed[i] && sizes[i].max(1e-6) * k < mins[i] {
                fixed[i] = true;
                changed = true;
            }
        }
        if !changed {
            for i in 0..n {
                sizes[i] = if fixed[i] { mins[i] } else { sizes[i].max(1e-6) * k };
            }
            return;
        }
    }
}

/// Make `sizes` add up to `total` by changing the slot at one end. When that
/// slot would drop below its minimum the remainder cascades inward.
fn absorb_at(sizes: &mut [f64], mins: &[f64], total: f64, from_end: bool) {
    let n = sizes.len();
    if n == 0 {
        return;
    }
    let current: f64 = sizes.iter().sum();
    let delta = total - current;
    let edge = if from_end { n - 1 } else { 0 };
    if delta >= 0.0 {
        sizes[edge] += delta;
        return;
    }
    let mut remaining = -delta;
    let order: Vec<usize> = if from_end { (0..n).rev().collect() } else { (0..n).collect() };
    for i in order {
        let take = (sizes[i] - mins[i]).max(0.0).min(remaining);
        sizes[i] -= take;
        remaining -= take;
        if remaining <= 1e-9 {
            return;
        }
    }
    // Everyone is at minimum; the edge slot has to give anyway.
    sizes[edge] = (sizes[edge] - remaining).max(1.0);
}

/// Tell a subtree that its extent along `axis` is now `extent`.
fn set_extent(node: &mut Node, axis: Axis, extent: f64, gap: f64, mode: Mode) {
    let Node::Split(s) = node else { return };
    if s.axis != axis {
        for c in &mut s.children {
            set_extent(c, axis, extent, gap, mode);
        }
        return;
    }
    let total = extent - gaps(s.children.len(), gap);
    let mins: Vec<f64> = s.children.iter().map(|c| min_extent(c, axis, gap)).collect();
    match mode {
        Mode::Proportional => distribute_proportional(&mut s.sizes, &mins, total),
        Mode::AbsorbAt(side) => absorb_at(&mut s.sizes, &mins, total, !side.is_start()),
    }
    for i in 0..s.children.len() {
        let size = s.sizes[i];
        set_extent(&mut s.children[i], axis, size, gap, mode);
    }
}

fn layout_into(node: &Node, rect: Rect, gap: f64, out: &mut Vec<(WinId, Rect)>) {
    match node {
        Node::Leaf(l) => out.push((l.id, rect.round())),
        Node::Split(s) => {
            let mut pos = rect.start(s.axis);
            for (child, &size) in s.children.iter().zip(&s.sizes) {
                layout_into(child, rect.with_span(s.axis, pos, size), gap, out);
                pos += size + gap;
            }
        }
    }
}

fn find_path(node: &Node, id: WinId, path: &mut Vec<usize>) -> bool {
    match node {
        Node::Leaf(l) => l.id == id,
        Node::Split(s) => {
            for (i, c) in s.children.iter().enumerate() {
                path.push(i);
                if find_path(c, id, path) {
                    return true;
                }
                path.pop();
            }
            false
        }
    }
}

fn node_at_mut<'a>(mut node: &'a mut Node, path: &[usize]) -> &'a mut Node {
    for &i in path {
        node = match node {
            Node::Split(s) => &mut s.children[i],
            Node::Leaf(_) => unreachable!("path runs through a leaf"),
        };
    }
    node
}

fn node_at<'a>(mut node: &'a Node, path: &[usize]) -> &'a Node {
    for &i in path {
        node = match node {
            Node::Split(s) => &s.children[i],
            Node::Leaf(_) => unreachable!("path runs through a leaf"),
        };
    }
    node
}

fn collect_ids(node: &Node, out: &mut Vec<WinId>) {
    match node {
        Node::Leaf(l) => out.push(l.id),
        Node::Split(s) => s.children.iter().for_each(|c| collect_ids(c, out)),
    }
}

/// Collapse single-child splits and merge a split into a parent that runs
/// along the same axis, so the tree stays in its simplest form.
fn normalize(node: &mut Node) {
    let Node::Split(s) = node else { return };
    for c in &mut s.children {
        normalize(c);
    }
    let mut i = 0;
    while i < s.children.len() {
        let same_axis = matches!(&s.children[i], Node::Split(c) if c.axis == s.axis);
        if same_axis {
            let Node::Split(inner) = s.children.remove(i) else { unreachable!() };
            s.sizes.remove(i);
            let count = inner.children.len();
            for (k, (child, size)) in inner.children.into_iter().zip(inner.sizes).enumerate() {
                s.children.insert(i + k, child);
                s.sizes.insert(i + k, size);
            }
            i += count;
        } else {
            i += 1;
        }
    }
    if s.children.len() == 1 {
        let only = s.children.remove(0);
        *node = only;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub id: u32,
    pub root: Node,
    pub rect: Rect,
    pub gap: f64,
    pub minimized: bool,
}

impl Group {
    /// A brand-new group: `dragged` attaches to `side` of `target`, takes the
    /// target's size across that side and keeps its own size along it.
    pub fn pair(
        id: u32,
        target: WinId,
        target_rect: Rect,
        dragged: WinId,
        dragged_main: f64,
        side: Side,
        gap: f64,
    ) -> Group {
        let axis = side.axis();
        let t_extent = target_rect.extent(axis);
        let t = Node::Leaf(Leaf::new(target));
        let d = Node::Leaf(Leaf::new(dragged));
        let (children, sizes) = if side.is_start() {
            (vec![d, t], vec![dragged_main, t_extent])
        } else {
            (vec![t, d], vec![t_extent, dragged_main])
        };
        let mut g = Group {
            id,
            root: Node::Split(Split { axis, children, sizes }),
            rect: target_rect,
            gap,
            minimized: false,
        };
        g.grow_rect(side, dragged_main + gap);
        g
    }

    fn grow_rect(&mut self, side: Side, by: f64) {
        match side {
            Side::Left => {
                self.rect.x -= by;
                self.rect.w += by;
            }
            Side::Right => self.rect.w += by,
            Side::Top => {
                self.rect.y -= by;
                self.rect.h += by;
            }
            Side::Bottom => self.rect.h += by,
        }
    }

    pub fn layout(&self) -> Vec<(WinId, Rect)> {
        let mut out = Vec::new();
        layout_into(&self.root, self.rect, self.gap, &mut out);
        out
    }

    pub fn rect_of(&self, id: WinId) -> Option<Rect> {
        self.layout().into_iter().find(|(i, _)| *i == id).map(|(_, r)| r)
    }

    pub fn members(&self) -> Vec<WinId> {
        let mut out = Vec::new();
        collect_ids(&self.root, &mut out);
        out
    }

    pub fn contains(&self, id: WinId) -> bool {
        self.members().contains(&id)
    }

    pub fn len(&self) -> usize {
        self.members().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The windows that share a seam with `id`: each with the side of *its
    /// own* frame that faces `id`, and the length of edge the two share.
    pub fn neighbours(&self, id: WinId) -> Vec<(WinId, Side, f64)> {
        let layout = self.layout();
        let Some(cell) = layout.iter().find(|(m, _)| *m == id).map(|(_, r)| *r) else { return Vec::new() };
        let close = |a: f64, b: f64| (a - b).abs() <= 1.5;
        let shared = |a0: f64, a1: f64, b0: f64, b1: f64| a1.min(b1) - a0.max(b0);
        let mut out = Vec::new();
        for (m, r) in layout {
            if m == id {
                continue;
            }
            let across = shared(r.y, r.bottom(), cell.y, cell.bottom());
            let along = shared(r.x, r.right(), cell.x, cell.right());
            if close(r.right() + self.gap, cell.x) && across > 4.0 {
                out.push((m, Side::Right, across));
            } else if close(cell.right() + self.gap, r.x) && across > 4.0 {
                out.push((m, Side::Left, across));
            } else if close(r.bottom() + self.gap, cell.y) && along > 4.0 {
                out.push((m, Side::Bottom, along));
            } else if close(cell.bottom() + self.gap, r.y) && along > 4.0 {
                out.push((m, Side::Top, along));
            }
        }
        out
    }

    /// Every seam between neighbours: a window on its left or upper side, the
    /// side of that window it runs along, and the strip itself.
    pub fn seams(&self) -> Vec<(WinId, Side, Rect)> {
        fn end_leaf(node: &Node, axis: Axis) -> WinId {
            match node {
                Node::Leaf(l) => l.id,
                Node::Split(s) => {
                    let i = if s.axis == axis { s.children.len() - 1 } else { 0 };
                    end_leaf(&s.children[i], axis)
                }
            }
        }
        fn walk(node: &Node, rect: Rect, gap: f64, out: &mut Vec<(WinId, Side, Rect)>) {
            let Node::Split(s) = node else { return };
            let mut pos = rect.start(s.axis);
            for (i, (child, &size)) in s.children.iter().zip(&s.sizes).enumerate() {
                walk(child, rect.with_span(s.axis, pos, size), gap, out);
                pos += size;
                if i + 1 < s.children.len() {
                    out.push((end_leaf(child, s.axis), s.axis.end_side(), rect.with_span(s.axis, pos, gap)));
                }
                pos += gap;
            }
        }
        let mut out = Vec::new();
        walk(&self.root, self.rect, self.gap, &mut out);
        out
    }

    /// Cut the group along the seam on `side` of `id`. Nothing changes place:
    /// what comes back is the pieces that are left, each a single window or a
    /// smaller arrangement that still fills a rectangle. The two pieces that
    /// met at the cut each step back from it by `recoil`.
    pub fn sever(&self, id: WinId, side: Side, recoil: f64) -> Option<Vec<(Node, Rect)>> {
        fn run(s: &Split, at: std::ops::Range<usize>, rect: Rect, gap: f64, out: &mut Vec<(Node, Rect)>) {
            if at.is_empty() {
                return;
            }
            let before: f64 = s.sizes[..at.start].iter().map(|v| v + gap).sum();
            let size = s.sizes[at.clone()].iter().sum::<f64>() + gaps(at.len(), gap);
            let rect = rect.with_span(s.axis, rect.start(s.axis) + before, size);
            let node = if at.len() == 1 {
                s.children[at.start].clone()
            } else {
                Node::Split(Split {
                    axis: s.axis,
                    children: s.children[at.clone()].to_vec(),
                    sizes: s.sizes[at].to_vec(),
                })
            };
            out.push((node, rect));
        }
        let path = self.path_to(id)?;
        let axis = side.axis();
        let depth = (0..path.len()).rev().find(|&d| match node_at(&self.root, &path[..d]) {
            Node::Split(s) => s.axis == axis && if side.is_start() { path[d] > 0 } else { path[d] + 1 < s.children.len() },
            Node::Leaf(_) => false,
        })?;
        let mut out = Vec::new();
        let mut node = &self.root;
        let mut rect = self.rect;
        for &k in &path[..depth] {
            let Node::Split(s) = node else { return None };
            run(s, 0..k, rect, self.gap, &mut out);
            run(s, k + 1..s.children.len(), rect, self.gap, &mut out);
            let before: f64 = s.sizes[..k].iter().map(|v| v + self.gap).sum();
            rect = rect.with_span(s.axis, rect.start(s.axis) + before, s.sizes[k]);
            node = &s.children[k];
        }
        let Node::Split(s) = node else { return None };
        let cut = if side.is_start() { path[depth] } else { path[depth] + 1 };
        let first = out.len();
        run(s, 0..cut, rect, self.gap, &mut out);
        run(s, cut..s.children.len(), rect, self.gap, &mut out);
        for (i, (node, r)) in out[first..].iter_mut().enumerate() {
            let back = recoil.min(0.1 * r.extent(axis)).max(0.0);
            let start = r.start(axis) + if i == 1 { back } else { 0.0 };
            *r = r.with_span(axis, start, r.extent(axis) - back);
            set_extent(node, axis, r.extent(axis), self.gap, Mode::Proportional);
        }
        Some(out)
    }

    pub fn translate(&mut self, dx: f64, dy: f64) {
        self.rect = self.rect.translate(dx, dy);
    }

    fn path_to(&self, id: WinId) -> Option<Vec<usize>> {
        let mut path = Vec::new();
        find_path(&self.root, id, &mut path).then_some(path)
    }

    /// Does this window's edge lie on the outside of the group?
    pub fn touches_outer(&self, id: WinId, side: Side) -> bool {
        match self.rect_of(id) {
            Some(r) => (r.edge(side) - self.rect.round().edge(side)).abs() <= 1.0,
            None => false,
        }
    }

    /// How much of the group's `side` this window's edge covers, 0..=1.
    pub fn side_coverage(&self, id: WinId, side: Side) -> f64 {
        let cross = side.axis().cross();
        match self.rect_of(id) {
            Some(r) if self.rect.extent(cross) > 0.0 => {
                (r.extent(cross) / self.rect.extent(cross)).min(1.0)
            }
            _ => 0.0,
        }
    }

    /// Put `new_id` next to `target` by halving the target's own cell. The
    /// group's outline does not change.
    pub fn insert_split(&mut self, target: WinId, side: Side, new_id: WinId) -> bool {
        let Some(path) = self.path_to(target) else { return false };
        let Some(target_rect) = self.rect_of(target) else { return false };
        let Some((&idx, parent_path)) = path.split_last() else { return false };
        let axis = side.axis();
        let gap = self.gap;
        let new_leaf = Node::Leaf(Leaf::new(new_id));
        let Node::Split(parent) = node_at_mut(&mut self.root, parent_path) else { return false };
        if parent.axis == axis {
            let whole = parent.sizes[idx];
            let half = ((whole - gap) / 2.0).max(1.0);
            parent.sizes[idx] = (whole - gap - half).max(1.0);
            let at = if side.is_start() { idx } else { idx + 1 };
            parent.children.insert(at, new_leaf);
            parent.sizes.insert(at, half);
        } else {
            let whole = target_rect.extent(axis);
            let half = ((whole - gap) / 2.0).max(1.0);
            let rest = (whole - gap - half).max(1.0);
            let old = std::mem::replace(&mut parent.children[idx], Node::Leaf(Leaf::new(0)));
            let (children, sizes) = if side.is_start() {
                (vec![new_leaf, old], vec![half, rest])
            } else {
                (vec![old, new_leaf], vec![rest, half])
            };
            parent.children[idx] = Node::Split(Split { axis, children, sizes });
        }
        true
    }

    /// Put `new_id` along a whole outer side of the group. The group grows by
    /// `main_size` (plus a gap) and nobody inside it changes.
    pub fn insert_outer(&mut self, side: Side, new_id: WinId, main_size: f64) {
        let axis = side.axis();
        let new_leaf = Node::Leaf(Leaf::new(new_id));
        let same_axis = matches!(&self.root, Node::Split(s) if s.axis == axis);
        if same_axis {
            let Node::Split(s) = &mut self.root else { unreachable!() };
            if side.is_start() {
                s.children.insert(0, new_leaf);
                s.sizes.insert(0, main_size);
            } else {
                s.children.push(new_leaf);
                s.sizes.push(main_size);
            }
        } else {
            let old_extent = self.rect.extent(axis);
            let old = std::mem::replace(&mut self.root, Node::Leaf(Leaf::new(0)));
            let (children, sizes) = if side.is_start() {
                (vec![new_leaf, old], vec![main_size, old_extent])
            } else {
                (vec![old, new_leaf], vec![old_extent, main_size])
            };
            self.root = Node::Split(Split { axis, children, sizes });
        }
        self.grow_rect(side, main_size + self.gap);
    }

    /// Take a window out. Its neighbours along the same row or column grow to
    /// fill the space; the group's outline does not change.
    pub fn remove(&mut self, id: WinId) -> Removal {
        let Some(path) = self.path_to(id) else { return Removal::NotFound };
        let Some((&idx, parent_path)) = path.split_last() else { return Removal::NotFound };
        let gap = self.gap;
        if let Node::Split(parent) = node_at_mut(&mut self.root, parent_path) {
            let axis = parent.axis;
            parent.children.remove(idx);
            let freed = parent.sizes.remove(idx) + gap;
            if !parent.sizes.is_empty() {
                let total: f64 = parent.sizes.iter().sum::<f64>() + freed;
                let mins: Vec<f64> =
                    parent.children.iter().map(|c| min_extent(c, axis, gap)).collect();
                distribute_proportional(&mut parent.sizes, &mins, total);
                for i in 0..parent.children.len() {
                    let size = parent.sizes[i];
                    set_extent(&mut parent.children[i], axis, size, gap, Mode::Proportional);
                }
            }
        }
        normalize(&mut self.root);
        match &self.root {
            Node::Leaf(l) => Removal::Dissolved(l.id),
            Node::Split(_) => Removal::Removed,
        }
    }

    /// Move one edge of one window by `delta` (positive is right/down) and let
    /// the tree follow: an inner seam trades space between the two sides, an
    /// outer edge changes the group's outline. Returns the delta actually
    /// applied after minimum sizes are respected.
    pub fn resize_edge(&mut self, id: WinId, side: Side, delta: f64) -> f64 {
        let Some(path) = self.path_to(id) else { return 0.0 };
        let axis = side.axis();
        let gap = self.gap;
        let mut depth = path.len();
        while depth > 0 {
            let idx = path[depth - 1];
            let Node::Split(parent) = node_at_mut(&mut self.root, &path[..depth - 1]) else {
                break;
            };
            if parent.axis == axis {
                let n = parent.children.len();
                let internal = if side.is_start() { idx > 0 } else { idx + 1 < n };
                if internal {
                    let (a, b) = if side.is_start() { (idx - 1, idx) } else { (idx, idx + 1) };
                    let a_min = min_extent(&parent.children[a], axis, gap);
                    let b_min = min_extent(&parent.children[b], axis, gap);
                    let lo = -(parent.sizes[a] - a_min).max(0.0);
                    let hi = (parent.sizes[b] - b_min).max(0.0);
                    let d = delta.clamp(lo, hi);
                    parent.sizes[a] += d;
                    parent.sizes[b] -= d;
                    let (sa, sb) = (parent.sizes[a], parent.sizes[b]);
                    set_extent(&mut parent.children[a], axis, sa, gap, Mode::AbsorbAt(axis.end_side()));
                    set_extent(&mut parent.children[b], axis, sb, gap, Mode::AbsorbAt(axis.start_side()));
                    return d;
                }
            }
            depth -= 1;
        }
        // The edge is on the outside of the group.
        let extent = self.rect.extent(axis);
        let min = min_extent(&self.root, axis, gap);
        let wanted = if side.is_start() { -delta } else { delta };
        let grow = wanted.max(min - extent);
        set_extent(&mut self.root, axis, extent + grow, gap, Mode::AbsorbAt(side));
        self.grow_rect(side, grow);
        if side.is_start() {
            -grow
        } else {
            grow
        }
    }

    /// Record that a window will not go smaller than this. Returns true when
    /// that is news.
    pub fn set_min(&mut self, id: WinId, min_w: f64, min_h: f64) -> bool {
        let Some(path) = self.path_to(id) else { return false };
        let Node::Leaf(leaf) = node_at_mut(&mut self.root, &path) else { return false };
        let mut changed = false;
        if min_w > leaf.min_w + 0.5 {
            leaf.min_w = min_w;
            changed = true;
        }
        if min_h > leaf.min_h + 0.5 {
            leaf.min_h = min_h;
            changed = true;
        }
        changed
    }

    pub fn leaf(&self, id: WinId) -> Option<&Leaf> {
        let path = self.path_to(id)?;
        match node_at(&self.root, &path) {
            Node::Leaf(l) => Some(l),
            Node::Split(_) => None,
        }
    }

    /// Re-run the layout so every window gets at least its minimum, growing
    /// the group's outline if there is no other way.
    pub fn enforce_mins(&mut self) {
        for axis in [Axis::H, Axis::V] {
            let need = min_extent(&self.root, axis, self.gap);
            let extent = self.rect.extent(axis).max(need);
            self.rect = self.rect.with_span(axis, self.rect.start(axis), extent);
            set_extent(&mut self.root, axis, extent, self.gap, Mode::Proportional);
        }
    }

    /// Keep the group inside a screen's usable area, shrinking it only when it
    /// is too big to fit at all.
    pub fn fit_into(&mut self, work: &Rect) {
        for axis in [Axis::H, Axis::V] {
            let max = work.extent(axis);
            if self.rect.extent(axis) > max {
                let extent = max.max(min_extent(&self.root, axis, self.gap));
                self.rect = self.rect.with_span(axis, self.rect.start(axis), extent);
                set_extent(&mut self.root, axis, extent, self.gap, Mode::Proportional);
            }
        }
        self.rect = self.rect.clamp_into(work);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAP: f64 = 8.0;

    fn rect_of(g: &Group, id: WinId) -> Rect {
        g.rect_of(id).unwrap()
    }

    /// The layout from the video: A on the left, B over C on the right.
    fn video_group() -> Group {
        let a = Rect::new(100.0, 100.0, 800.0, 600.0);
        let mut g = Group::pair(1, 1, a, 2, 300.0, Side::Right, GAP);
        assert!(g.insert_split(2, Side::Bottom, 3));
        g
    }

    fn assert_tiled(g: &Group) {
        // No overlaps, and everything stays inside the group's outline.
        let l = g.layout();
        for (i, (_, a)) in l.iter().enumerate() {
            assert!(a.w > 0.0 && a.h > 0.0);
            assert!(a.x >= g.rect.round().x - 0.5 && a.right() <= g.rect.round().right() + 0.5);
            assert!(a.y >= g.rect.round().y - 0.5 && a.bottom() <= g.rect.round().bottom() + 0.5);
            for (_, b) in l.iter().skip(i + 1) {
                assert!(a.intersect(b).is_none(), "{a:?} overlaps {b:?}");
            }
        }
    }

    #[test]
    fn pair_fits_the_dragged_window_to_the_target() {
        let a = Rect::new(100.0, 100.0, 800.0, 600.0);
        let g = Group::pair(1, 1, a, 2, 300.0, Side::Right, GAP);
        assert_eq!(rect_of(&g, 1), a);
        assert_eq!(rect_of(&g, 2), Rect::new(908.0, 100.0, 300.0, 600.0));
        assert_eq!(g.rect, Rect::new(100.0, 100.0, 1108.0, 600.0));

        let g = Group::pair(1, 1, a, 2, 200.0, Side::Top, GAP);
        assert_eq!(rect_of(&g, 2), Rect::new(100.0, -108.0, 800.0, 200.0));
        assert_eq!(rect_of(&g, 1), a);
    }

    #[test]
    fn dropping_under_a_window_splits_its_cell() {
        let g = video_group();
        assert_eq!(rect_of(&g, 1), Rect::new(100.0, 100.0, 800.0, 600.0));
        assert_eq!(rect_of(&g, 2), Rect::new(908.0, 100.0, 300.0, 296.0));
        assert_eq!(rect_of(&g, 3), Rect::new(908.0, 404.0, 300.0, 296.0));
        assert_tiled(&g);
    }

    #[test]
    fn dragging_an_inner_seam_trades_space_between_both_sides() {
        let mut g = video_group();
        let outline = g.rect;
        let applied = g.resize_edge(1, Side::Right, 50.0);
        assert_eq!(applied, 50.0);
        assert_eq!(rect_of(&g, 1).w, 850.0);
        assert_eq!(rect_of(&g, 2), Rect::new(958.0, 100.0, 250.0, 296.0));
        assert_eq!(rect_of(&g, 3), Rect::new(958.0, 404.0, 250.0, 296.0));
        assert_eq!(g.rect, outline);
        // The same seam, driven from the other side.
        let applied = g.resize_edge(3, Side::Left, -50.0);
        assert_eq!(applied, -50.0);
        assert_eq!(rect_of(&g, 1).w, 800.0);
        assert_eq!(rect_of(&g, 2).x, 908.0);
        // The seam between B and C only affects those two.
        g.resize_edge(2, Side::Bottom, 40.0);
        assert_eq!(rect_of(&g, 2).h, 336.0);
        assert_eq!(rect_of(&g, 3), Rect::new(908.0, 444.0, 300.0, 256.0));
        assert_eq!(rect_of(&g, 1), Rect::new(100.0, 100.0, 800.0, 600.0));
        assert_tiled(&g);
    }

    #[test]
    fn seams_stop_at_minimum_sizes() {
        let mut g = video_group();
        let applied = g.resize_edge(1, Side::Right, 1000.0);
        assert_eq!(applied, 300.0 - DEFAULT_MIN_W);
        assert_eq!(rect_of(&g, 2).w, DEFAULT_MIN_W);
        assert_eq!(rect_of(&g, 3).w, DEFAULT_MIN_W);
        assert_tiled(&g);
    }

    #[test]
    fn dragging_an_outer_edge_only_changes_what_touches_it() {
        let mut g = video_group();
        // Left edge of A is the group's left side.
        g.resize_edge(1, Side::Left, -40.0);
        assert_eq!(rect_of(&g, 1), Rect::new(60.0, 100.0, 840.0, 600.0));
        assert_eq!(rect_of(&g, 2).x, 908.0);
        assert_eq!(g.rect.x, 60.0);
        // Top edge of B is shared with A (both sit on the group's top side).
        g.resize_edge(2, Side::Top, 20.0);
        assert_eq!(rect_of(&g, 1), Rect::new(60.0, 120.0, 840.0, 580.0));
        assert_eq!(rect_of(&g, 2), Rect::new(908.0, 120.0, 300.0, 276.0));
        assert_eq!(rect_of(&g, 3), Rect::new(908.0, 404.0, 300.0, 296.0));
        // Bottom edge of C grows the whole group downward; B is untouched.
        g.resize_edge(3, Side::Bottom, 30.0);
        assert_eq!(rect_of(&g, 3).h, 326.0);
        assert_eq!(rect_of(&g, 1).bottom(), 730.0);
        assert_eq!(rect_of(&g, 2).h, 276.0);
        assert_tiled(&g);
    }

    #[test]
    fn removing_a_window_lets_neighbours_fill_in() {
        let mut g = video_group();
        assert_eq!(g.remove(3), Removal::Removed);
        assert_eq!(rect_of(&g, 2), Rect::new(908.0, 100.0, 300.0, 600.0));
        assert_eq!(g.remove(2), Removal::Dissolved(1));
        assert_eq!(g.remove(99), Removal::NotFound);
    }

    #[test]
    fn removing_the_big_window_widens_the_column() {
        let mut g = video_group();
        assert_eq!(g.remove(1), Removal::Removed);
        // Root collapses to the column, which now spans the old outline.
        assert_eq!(rect_of(&g, 2), Rect::new(100.0, 100.0, 1108.0, 296.0));
        assert_eq!(rect_of(&g, 3), Rect::new(100.0, 404.0, 1108.0, 296.0));
        assert_tiled(&g);
    }

    #[test]
    fn outer_insert_extends_the_group() {
        let mut g = video_group();
        g.insert_outer(Side::Left, 4, 200.0);
        assert_eq!(rect_of(&g, 4), Rect::new(-108.0, 100.0, 200.0, 600.0));
        assert_eq!(rect_of(&g, 1).x, 100.0);
        // Along the other axis the old group becomes one cell of a new column.
        g.insert_outer(Side::Bottom, 5, 150.0);
        assert_eq!(rect_of(&g, 5), Rect::new(-108.0, 708.0, 1316.0, 150.0));
        assert_eq!(g.len(), 5);
        assert_tiled(&g);
    }

    #[test]
    fn same_axis_inserts_stay_flat() {
        let mut g = video_group();
        assert!(g.insert_split(3, Side::Bottom, 4));
        let Node::Split(root) = &g.root else { panic!() };
        let Node::Split(col) = &root.children[1] else { panic!() };
        assert_eq!(col.children.len(), 3);
        assert_eq!(rect_of(&g, 2).h, 296.0);
        assert_eq!(rect_of(&g, 3).h, 144.0);
        assert_eq!(rect_of(&g, 4), Rect::new(908.0, 556.0, 300.0, 144.0));
        assert_tiled(&g);
    }

    #[test]
    fn nested_seams_follow_the_dragged_edge() {
        // A | (B over (C | D)), with a column wide enough to hold two windows.
        let a = Rect::new(100.0, 100.0, 800.0, 600.0);
        let mut g = Group::pair(1, 1, a, 2, 500.0, Side::Right, GAP);
        assert!(g.insert_split(2, Side::Bottom, 3));
        assert!(g.insert_split(3, Side::Right, 4));
        assert_eq!(rect_of(&g, 3), Rect::new(908.0, 404.0, 246.0, 296.0));
        assert_eq!(rect_of(&g, 4), Rect::new(1162.0, 404.0, 246.0, 296.0));
        // Moving the A|column seam right shrinks B and C, but not D.
        assert_eq!(g.resize_edge(1, Side::Right, 20.0), 20.0);
        assert_eq!(rect_of(&g, 2), Rect::new(928.0, 100.0, 480.0, 296.0));
        assert_eq!(rect_of(&g, 3), Rect::new(928.0, 404.0, 226.0, 296.0));
        assert_eq!(rect_of(&g, 4), Rect::new(1162.0, 404.0, 246.0, 296.0));
        // Pushing further than C can shrink cascades into D, then stops.
        let applied = g.resize_edge(1, Side::Right, 500.0);
        assert_eq!(applied, 480.0 - (2.0 * DEFAULT_MIN_W + GAP));
        assert_eq!(rect_of(&g, 3).w, DEFAULT_MIN_W);
        assert_eq!(rect_of(&g, 4).w, DEFAULT_MIN_W);
        assert_tiled(&g);
    }

    #[test]
    fn learned_minimums_push_the_layout() {
        let mut g = video_group();
        assert!(g.set_min(2, 420.0, 100.0));
        g.enforce_mins();
        assert!(rect_of(&g, 2).w >= 420.0);
        assert!(rect_of(&g, 3).w >= 420.0);
        assert_tiled(&g);
        assert!(!g.set_min(2, 300.0, 50.0));
    }

    #[test]
    fn fit_into_shrinks_and_moves_only_when_needed() {
        let mut g = video_group();
        let work = Rect::new(0.0, 0.0, 1000.0, 2000.0);
        g.fit_into(&work);
        assert_eq!(g.rect.x, 0.0);
        assert_eq!(g.rect.w, 1000.0);
        assert_eq!(g.rect.h, 600.0);
        let l = g.layout();
        let total: f64 = rect_of(&g, 1).w + rect_of(&g, 2).w + GAP;
        assert!((total - 1000.0).abs() <= 1.0, "{l:?}");
        assert_tiled(&g);
    }

    #[test]
    fn coverage_and_outer_sides() {
        let g = video_group();
        assert!(g.touches_outer(1, Side::Left));
        assert!(!g.touches_outer(1, Side::Right));
        assert!(g.touches_outer(2, Side::Right));
        assert!(g.touches_outer(2, Side::Top));
        assert!(!g.touches_outer(2, Side::Bottom));
        assert_eq!(g.side_coverage(1, Side::Left), 1.0);
        assert!(g.side_coverage(2, Side::Right) < 0.5);
    }

    #[test]
    fn neighbours_are_found_with_the_side_that_faces_the_window() {
        let g = video_group();
        // Photos (3) sits under Notes (2) and to the right of the browser (1).
        let mut n = g.neighbours(3);
        n.sort_by_key(|(id, _, _)| *id);
        assert_eq!(n.iter().map(|(id, side, _)| (*id, *side)).collect::<Vec<_>>(), vec![(1, Side::Right), (2, Side::Bottom)]);
        assert_eq!(n[1].2, g.rect_of(3).unwrap().w);
        // The browser touches both windows of the column.
        assert_eq!(g.neighbours(1).len(), 2);
        assert!(g.neighbours(99).is_empty());
    }
}

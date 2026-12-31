//! Works out, while a window is being dragged, which other window it is about
//! to attach to and what the group would look like if it were dropped now.

use crate::geom::{Point, Rect, Side};
use crate::layout::{Group, WinId};

/// A window on screen. Lists of these are always ordered front to back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: WinId,
    pub rect: Rect,
}

#[derive(Clone, Copy, Debug)]
pub struct SnapParams {
    /// Edges closer than this will snap.
    pub distance: f64,
    /// Once a snap is showing it holds until the edges are this far apart.
    pub release: f64,
    /// How far the dragged window may overlap its target and still count.
    pub penetration: f64,
    /// Shared length the two edges need, as a length and as a fraction of the
    /// shorter edge.
    pub min_overlap: f64,
    pub min_overlap_frac: f64,
    /// Space left between windows in a group.
    pub gap: f64,
    /// Distance at which the outline starts to reach out.
    pub glow_range: f64,
}

impl SnapParams {
    pub fn scaled(scale: f64, gap: f64, distance: f64) -> Self {
        Self {
            distance: distance * scale,
            release: distance * 1.6 * scale,
            penetration: 70.0 * scale,
            min_overlap: 48.0 * scale,
            min_overlap_frac: 0.3,
            gap: (gap * scale).round(),
            glow_range: 130.0 * scale,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Candidate {
    pub target: WinId,
    /// Side of the target the dragged window is approaching.
    pub side: Side,
    /// Space between the two facing edges; negative when they overlap.
    pub dist: f64,
    pub overlap: f64,
}

/// Space between `d` and the `side` edge of `t` (negative when overlapping).
pub fn edge_distance(d: &Rect, t: &Rect, side: Side) -> f64 {
    match side {
        Side::Right => d.x - t.right(),
        Side::Left => t.x - d.right(),
        Side::Bottom => d.y - t.bottom(),
        Side::Top => t.y - d.bottom(),
    }
}

/// The stretch along the edge that both rects share, as (start, end).
fn shared_span(d: &Rect, t: &Rect, side: Side) -> (f64, f64) {
    let cross = side.axis().cross();
    let lo = d.start(cross).max(t.start(cross));
    let hi = (d.start(cross) + d.extent(cross)).min(t.start(cross) + t.extent(cross));
    (lo, hi)
}

/// Is the part of the target's edge we would attach to actually on show, or is
/// another window sitting on top of it?
fn edge_visible(
    windows: &[WindowInfo],
    target_index: usize,
    t: &Rect,
    side: Side,
    span: (f64, f64),
) -> bool {
    let inset = 3.0;
    let along = |f: f64| span.0 + (span.1 - span.0) * f;
    let sample = |f: f64| match side {
        Side::Right => Point::new(t.right() - inset, along(f)),
        Side::Left => Point::new(t.x + inset, along(f)),
        Side::Bottom => Point::new(along(f), t.bottom() - inset),
        Side::Top => Point::new(along(f), t.y + inset),
    };
    let visible = [0.2, 0.5, 0.8]
        .iter()
        .filter(|&&f| {
            let p = sample(f);
            !windows[..target_index].iter().any(|w| w.rect.contains(p))
        })
        .count();
    visible >= 2
}

/// The best window edge within `max_dist` of the dragged rect, if any.
/// `windows` must not include the dragged window.
pub fn find_candidate(
    d: &Rect,
    windows: &[WindowInfo],
    groups: &[Group],
    p: &SnapParams,
    sticky: Option<(WinId, Side)>,
    max_dist: f64,
) -> Option<Candidate> {
    let mut best: Option<(f64, Candidate)> = None;
    for (index, w) in windows.iter().enumerate() {
        let t = &w.rect;
        let group = groups.iter().find(|g| g.contains(w.id));
        if group.is_some_and(|g| g.minimized) {
            continue;
        }
        for side in Side::ALL {
            // Inside a group only the outward-facing edges accept a window.
            if group.is_some_and(|g| !g.touches_outer(w.id, side)) {
                continue;
            }
            let is_sticky = sticky == Some((w.id, side));
            let dist = edge_distance(d, t, side);
            let limit = if is_sticky { max_dist.max(p.release) } else { max_dist };
            let pen = p.penetration.min(0.35 * d.extent(side.axis()));
            if dist > limit || dist < -pen {
                continue;
            }
            let span = shared_span(d, t, side);
            let overlap = span.1 - span.0;
            let cross = side.axis().cross();
            let shorter = d.extent(cross).min(t.extent(cross));
            if overlap < p.min_overlap.min(shorter) || overlap < p.min_overlap_frac * shorter {
                continue;
            }
            if !edge_visible(windows, index, t, side, span) {
                continue;
            }
            let mut score = dist.max(0.0) + (-dist).max(0.0) * 0.5 - overlap * 0.02;
            if is_sticky {
                score -= 12.0;
            }
            if best.as_ref().is_none_or(|(s, _)| score < *s) {
                best = Some((score, Candidate { target: w.id, side, dist, overlap }));
            }
        }
    }
    best.map(|(_, c)| c)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Two loose windows become a group.
    NewGroup,
    /// The dragged window shares the target's cell inside an existing group.
    SplitCell,
    /// The dragged window runs along a whole side of an existing group.
    ExtendGroup,
}

#[derive(Clone, Debug)]
pub struct Proposal {
    pub target: WinId,
    pub side: Side,
    pub action: Action,
    /// The group as it will be once the window is dropped.
    pub group: Group,
    /// Where the dragged window lands.
    pub dest: Rect,
}

/// What dropping the dragged window on this candidate would do.
#[allow(clippy::too_many_arguments)]
pub fn build_proposal(
    cand: &Candidate,
    dragged: WinId,
    d_rect: &Rect,
    d_size: (f64, f64),
    target_rect: &Rect,
    groups: &[Group],
    p: &SnapParams,
    work: &Rect,
    new_group_id: u32,
) -> Option<Proposal> {
    let axis = cand.side.axis();
    let cross = axis.cross();
    let wanted_main = match cand.side {
        Side::Left | Side::Right => d_size.0,
        Side::Top | Side::Bottom => d_size.1,
    };
    // Never let one window take more than about two thirds of the screen.
    let main = wanted_main.min(work.extent(axis) * 0.66).max(1.0);

    let existing = groups.iter().find(|g| g.contains(cand.target));
    let (mut group, action) = match existing {
        None => (
            Group::pair(new_group_id, cand.target, *target_rect, dragged, main, cand.side, p.gap),
            Action::NewGroup,
        ),
        Some(g) => {
            let mut g2 = g.clone();
            let coverage = g.side_coverage(cand.target, cand.side);
            let lo = d_rect.start(cross).max(g.rect.start(cross));
            let hi = (d_rect.start(cross) + d_rect.extent(cross))
                .min(g.rect.start(cross) + g.rect.extent(cross));
            let spans = (hi - lo).max(0.0) / g.rect.extent(cross).max(1.0);
            if coverage >= 0.98 || spans >= 0.6 {
                g2.insert_outer(cand.side, dragged, main);
                (g2, Action::ExtendGroup)
            } else {
                if !g2.insert_split(cand.target, cand.side, dragged) {
                    return None;
                }
                (g2, Action::SplitCell)
            }
        }
    };
    group.enforce_mins();
    group.fit_into(work);
    let dest = group.rect_of(dragged)?;
    Some(Proposal { target: cand.target, side: cand.side, action, group, dest })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> SnapParams {
        SnapParams::scaled(1.0, 8.0, 28.0)
    }

    fn win(id: WinId, x: f64, y: f64, w: f64, h: f64) -> WindowInfo {
        WindowInfo { id, rect: Rect::new(x, y, w, h) }
    }

    #[test]
    fn finds_the_facing_edge() {
        let a = win(1, 100.0, 100.0, 800.0, 600.0);
        let d = Rect::new(915.0, 150.0, 300.0, 250.0);
        let c = find_candidate(&d, &[a], &[], &params(), None, 28.0).unwrap();
        assert_eq!((c.target, c.side), (1, Side::Right));
        assert_eq!(c.dist, 15.0);
        // Too far away.
        let far = Rect::new(1000.0, 150.0, 300.0, 250.0);
        assert!(find_candidate(&far, &[a], &[], &params(), None, 28.0).is_none());
        // Close, but diagonal: nothing shared along the edge.
        let diagonal = Rect::new(915.0, 720.0, 300.0, 250.0);
        assert!(find_candidate(&diagonal, &[a], &[], &params(), None, 28.0).is_none());
        // Buried deep inside the target is not an approach.
        let inside = Rect::new(500.0, 150.0, 300.0, 250.0);
        assert!(find_candidate(&inside, &[a], &[], &params(), None, 28.0).is_none());
    }

    #[test]
    fn a_sticky_snap_holds_a_little_longer() {
        let a = win(1, 100.0, 100.0, 800.0, 600.0);
        let d = Rect::new(940.0, 150.0, 300.0, 250.0);
        assert!(find_candidate(&d, &[a], &[], &params(), None, 28.0).is_none());
        let c = find_candidate(&d, &[a], &[], &params(), Some((1, Side::Right)), 28.0);
        assert_eq!(c.unwrap().dist, 40.0);
    }

    #[test]
    fn covered_edges_are_ignored() {
        let a = win(1, 100.0, 100.0, 800.0, 600.0);
        let cover = win(9, 700.0, 50.0, 400.0, 700.0);
        let d = Rect::new(915.0, 150.0, 300.0, 250.0);
        // `cover` is in front of `a` and hides its right edge.
        let c = find_candidate(&d, &[cover, a], &[], &params(), None, 28.0);
        assert!(c.is_none_or(|c| c.target != 1));
        // With `a` in front it is found again.
        let c = find_candidate(&d, &[a, cover], &[], &params(), None, 28.0).unwrap();
        assert_eq!(c.target, 1);
    }

    #[test]
    fn inner_edges_of_a_group_do_not_attract() {
        let a = Rect::new(100.0, 100.0, 800.0, 600.0);
        let g = Group::pair(1, 1, a, 2, 300.0, Side::Right, 8.0);
        let wins = [win(1, 100.0, 100.0, 800.0, 600.0), win(2, 908.0, 100.0, 300.0, 600.0)];
        // Hovering over the seam between the two.
        let d = Rect::new(905.0, 200.0, 200.0, 200.0);
        let c = find_candidate(&d, &wins, std::slice::from_ref(&g), &params(), None, 28.0);
        assert!(c.is_none(), "{c:?}");
        // Under the right-hand window is fine.
        let d = Rect::new(930.0, 705.0, 260.0, 200.0);
        let c = find_candidate(&d, &wins, std::slice::from_ref(&g), &params(), None, 28.0).unwrap();
        assert_eq!((c.target, c.side), (2, Side::Bottom));
    }

    #[test]
    fn proposals_match_the_video() {
        let work = Rect::new(0.0, 0.0, 2560.0, 1400.0);
        let p = params();
        let a = Rect::new(100.0, 100.0, 800.0, 600.0);
        // Notes dropped on the right of the browser: full height, own width.
        let d = Rect::new(915.0, 150.0, 300.0, 250.0);
        let cand = Candidate { target: 1, side: Side::Right, dist: 15.0, overlap: 250.0 };
        let prop = build_proposal(&cand, 2, &d, (300.0, 250.0), &a, &[], &p, &work, 7).unwrap();
        assert_eq!(prop.action, Action::NewGroup);
        assert_eq!(prop.dest, Rect::new(908.0, 100.0, 300.0, 600.0));
        // Photos dropped under Notes: the column splits.
        let groups = [prop.group.clone()];
        let d = Rect::new(950.0, 690.0, 300.0, 260.0);
        let b = Rect::new(908.0, 100.0, 300.0, 600.0);
        let cand = Candidate { target: 2, side: Side::Bottom, dist: -10.0, overlap: 258.0 };
        let prop = build_proposal(&cand, 3, &d, (300.0, 260.0), &b, &groups, &p, &work, 8).unwrap();
        assert_eq!(prop.action, Action::SplitCell);
        assert_eq!(prop.dest, Rect::new(908.0, 404.0, 300.0, 296.0));
        assert_eq!(prop.group.rect_of(2).unwrap(), Rect::new(908.0, 100.0, 300.0, 296.0));
        assert_eq!(prop.group.rect_of(1).unwrap(), a);
        // A wide window under the whole group runs along its full width.
        let groups = [prop.group.clone()];
        let d = Rect::new(150.0, 705.0, 1000.0, 200.0);
        let cand = Candidate { target: 1, side: Side::Bottom, dist: 5.0, overlap: 750.0 };
        let prop = build_proposal(&cand, 4, &d, (1000.0, 200.0), &a, &groups, &p, &work, 9).unwrap();
        assert_eq!(prop.action, Action::ExtendGroup);
        assert_eq!(prop.dest, Rect::new(100.0, 708.0, 1108.0, 200.0));
    }

    #[test]
    fn groups_are_kept_on_screen() {
        let work = Rect::new(0.0, 0.0, 1280.0, 800.0);
        let p = params();
        let a = Rect::new(400.0, 100.0, 800.0, 600.0);
        let d = Rect::new(1215.0, 150.0, 300.0, 250.0);
        let cand = Candidate { target: 1, side: Side::Right, dist: 15.0, overlap: 250.0 };
        let prop = build_proposal(&cand, 2, &d, (300.0, 250.0), &a, &[], &p, &work, 1).unwrap();
        assert!(prop.group.rect.right() <= 1280.0);
        assert_eq!(prop.dest.right(), 1280.0);
        assert_eq!(prop.group.rect_of(1).unwrap().w, 800.0);
    }
}

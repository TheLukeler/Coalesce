//! Basic geometry in "desktop units": y grows downward, origin at the top-left
//! of the primary display. On Windows a unit is a physical pixel; on macOS it
//! is a point.

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }

    pub fn from_edges(left: f64, top: f64, right: f64, bottom: f64) -> Self {
        Self { x: left, y: top, w: right - left, h: bottom - top }
    }

    pub fn right(&self) -> f64 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }

    pub fn center(&self) -> Point {
        Point::new(self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    pub fn area(&self) -> f64 {
        self.w.max(0.0) * self.h.max(0.0)
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0.0 || self.h <= 0.0
    }

    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.x && p.x < self.right() && p.y >= self.y && p.y < self.bottom()
    }

    pub fn inflate(&self, d: f64) -> Rect {
        Rect::new(self.x - d, self.y - d, self.w + 2.0 * d, self.h + 2.0 * d)
    }

    pub fn translate(&self, dx: f64, dy: f64) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }

    pub fn intersect(&self, o: &Rect) -> Option<Rect> {
        let l = self.x.max(o.x);
        let t = self.y.max(o.y);
        let r = self.right().min(o.right());
        let b = self.bottom().min(o.bottom());
        if r > l && b > t {
            Some(Rect::from_edges(l, t, r, b))
        } else {
            None
        }
    }

    pub fn union(&self, o: &Rect) -> Rect {
        let l = self.x.min(o.x);
        let t = self.y.min(o.y);
        let r = self.right().max(o.right());
        let b = self.bottom().max(o.bottom());
        Rect::from_edges(l, t, r, b)
    }

    /// Coordinate of one edge.
    pub fn edge(&self, side: Side) -> f64 {
        match side {
            Side::Left => self.x,
            Side::Right => self.right(),
            Side::Top => self.y,
            Side::Bottom => self.bottom(),
        }
    }

    /// Start coordinate along an axis.
    pub fn start(&self, axis: Axis) -> f64 {
        match axis {
            Axis::H => self.x,
            Axis::V => self.y,
        }
    }

    /// Length along an axis.
    pub fn extent(&self, axis: Axis) -> f64 {
        match axis {
            Axis::H => self.w,
            Axis::V => self.h,
        }
    }

    pub fn with_span(&self, axis: Axis, start: f64, extent: f64) -> Rect {
        match axis {
            Axis::H => Rect::new(start, self.y, extent, self.h),
            Axis::V => Rect::new(self.x, start, self.w, extent),
        }
    }

    pub fn lerp(a: &Rect, b: &Rect, t: f64) -> Rect {
        let l = |p: f64, q: f64| p + (q - p) * t;
        Rect::new(l(a.x, b.x), l(a.y, b.y), l(a.w, b.w), l(a.h, b.h))
    }

    /// Snap every edge to a whole unit. Edges are rounded independently so two
    /// rects that share an edge still share it afterwards.
    pub fn round(&self) -> Rect {
        Rect::from_edges(self.x.round(), self.y.round(), self.right().round(), self.bottom().round())
    }

    /// Largest difference between corresponding edges.
    pub fn max_edge_delta(&self, o: &Rect) -> f64 {
        (self.x - o.x)
            .abs()
            .max((self.y - o.y).abs())
            .max((self.right() - o.right()).abs())
            .max((self.bottom() - o.bottom()).abs())
    }

    pub fn approx_eq(&self, o: &Rect, tol: f64) -> bool {
        self.max_edge_delta(o) <= tol
    }

    /// Move the rect the minimum distance needed to sit inside `bounds`
    /// (aligning to the start edge if it is too large to fit).
    pub fn clamp_into(&self, bounds: &Rect) -> Rect {
        let mut r = *self;
        if r.right() > bounds.right() {
            r.x = bounds.right() - r.w;
        }
        if r.x < bounds.x {
            r.x = bounds.x;
        }
        if r.bottom() > bounds.bottom() {
            r.y = bounds.bottom() - r.h;
        }
        if r.y < bounds.y {
            r.y = bounds.y;
        }
        r
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Axis {
    /// Children laid out left to right.
    H,
    /// Children laid out top to bottom.
    V,
}

impl Axis {
    pub fn cross(self) -> Axis {
        match self {
            Axis::H => Axis::V,
            Axis::V => Axis::H,
        }
    }

    pub fn start_side(self) -> Side {
        match self {
            Axis::H => Side::Left,
            Axis::V => Side::Top,
        }
    }

    pub fn end_side(self) -> Side {
        match self {
            Axis::H => Side::Right,
            Axis::V => Side::Bottom,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

impl Side {
    pub const ALL: [Side; 4] = [Side::Left, Side::Right, Side::Top, Side::Bottom];

    /// The axis along which this side faces (Left/Right face along H).
    pub fn axis(self) -> Axis {
        match self {
            Side::Left | Side::Right => Axis::H,
            Side::Top | Side::Bottom => Axis::V,
        }
    }

    pub fn opposite(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
            Side::Top => Side::Bottom,
            Side::Bottom => Side::Top,
        }
    }

    /// True for the side at the low-coordinate end of its axis.
    pub fn is_start(self) -> bool {
        matches!(self, Side::Left | Side::Top)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_keeps_shared_edges_shared() {
        let a = Rect::new(10.4, 0.0, 99.7, 50.0);
        let b = Rect::new(a.right(), 0.0, 40.2, 50.0);
        assert_eq!(a.round().right(), b.round().x);
    }

    #[test]
    fn clamp_into_moves_minimum_distance() {
        let work = Rect::new(0.0, 0.0, 1000.0, 800.0);
        let r = Rect::new(900.0, -20.0, 300.0, 200.0).clamp_into(&work);
        assert_eq!(r, Rect::new(700.0, 0.0, 300.0, 200.0));
        let big = Rect::new(50.0, 50.0, 1200.0, 100.0).clamp_into(&work);
        assert_eq!(big.x, 0.0);
    }
}

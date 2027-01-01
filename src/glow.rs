//! The liquid glass. Windows are rounded rectangles in a signed distance
//! field, each with a band of glass around it. Bands that come close are
//! merged with a smooth union. Two windows that are being drawn together get a
//! stronger, local pull between their facing edges on top of that, which is
//! what makes the two edges swell toward each other, touch in the middle and
//! then spread along the seam, and what makes the bridge stretch thin and let
//! go when they are pulled apart again.
//!
//! The glass is shaded from the same field: a see-through tinted body, a
//! bright rim that catches light from the upper left, and a soft shadow
//! underneath. Everything is drawn in software into a premultiplied BGRA
//! buffer so the same picture can be shown by a layered window on Windows and
//! a layer on macOS.

use crate::geom::{Point, Rect, Side};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ShapeKind {
    /// A real window. Glass never draws over it, though a ghost may tint it
    /// when another window is about to take part of its space.
    Solid,
    /// The window being dragged. Nothing at all is drawn over it.
    Held,
    /// Where a window is about to land: a faint sheet with a fine edge.
    Ghost,
    /// Not a window at all but a free piece of glass, drawn over whatever is
    /// beneath the picture. Its corners are this round, in desktop units, or
    /// as round as they can be if that is more than fits.
    Pane(u16),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shape {
    pub rect: Rect,
    pub kind: ShapeKind,
    /// 0..=1. How strongly this shape's glass shows.
    pub strength: f64,
    /// Thickness of the band of glass around it, in desktop units.
    pub band: f64,
}

/// Liquid drawn between the facing edges of two shapes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Link {
    /// Indexes into the scene's shapes.
    pub a: usize,
    pub b: usize,
    /// The side of `a` that faces `b`.
    pub side: Side,
    /// 0 is no pull. Just under 1 the two edges have swollen until they almost
    /// touch, at 1 they meet, and above 1 they are joined by a bridge.
    pub pull: f64,
    /// 0..=1: how much of the stretch of edge the two share is covered.
    pub spread: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlowScene {
    pub shapes: Vec<Shape>,
    pub links: Vec<Link>,
    /// Overall opacity, 0..=1.
    pub intensity: f64,
    /// Corner radius of the windows, in desktop units.
    pub radius: f64,
    /// Desktop units per design pixel (the display's scale factor on Windows,
    /// 1.0 on macOS where units are already points).
    pub scale: f64,
    /// Nothing in the picture is moving, so it is worth drawing at full
    /// sharpness even if that takes a little longer.
    pub still: bool,
}

impl GlowScene {
    /// If `other` is this same picture merely moved, by how much?
    pub fn moved_to(&self, other: &GlowScene) -> Option<(f64, f64)> {
        if self.shapes.len() != other.shapes.len()
            || self.links != other.links
            || self.intensity != other.intensity
            || self.radius != other.radius
            || self.scale != other.scale
            || self.shapes.is_empty()
        {
            return None;
        }
        let dx = other.shapes[0].rect.x - self.shapes[0].rect.x;
        let dy = other.shapes[0].rect.y - self.shapes[0].rect.y;
        let same = self.shapes.iter().zip(&other.shapes).all(|(a, b)| {
            a.kind == b.kind
                && a.strength == b.strength
                && a.band == b.band
                && a.rect.w == b.rect.w
                && a.rect.h == b.rect.h
                && (b.rect.x - a.rect.x - dx).abs() < 1e-6
                && (b.rect.y - a.rect.y - dy).abs() < 1e-6
        });
        same.then_some((dx, dy))
    }
}

/// One rendered picture of the glass.
pub struct Frame {
    /// Desktop position of the top-left pixel.
    pub origin: Point,
    /// Size in desktop units.
    pub size: (f64, f64),
    /// Size in device pixels.
    pub width: usize,
    pub height: usize,
    /// Premultiplied BGRA, top row first.
    pub pixels: Vec<u8>,
}

// Everything below is in design pixels unless it says otherwise.

/// Opacity of the body of the glass out in the open, and how much more
/// opaque it is close against a window. Windows cast shadows; glass that
/// let all of that through would look dirty right where it is thinnest.
const A_BODY: f32 = 0.40;
const NEAR_ALPHA: f32 = 0.36;
const NEAR_FROM: f32 = 3.0;
const NEAR_OVER: f32 = 10.0;
/// Out in the open the tint is also paler, by this much toward white.
const OPEN_PALE: f32 = 0.5;
/// In a seam, with a window close on both sides, the glass is clearer again:
/// this much of the extra opacity is taken back.
const SEAM_CLEAR: f32 = 0.45;
/// Extra opacity and whitening where the glass faces the light, at its edge.
const LIT_ALPHA: f32 = 0.20;
const LIT_WHITE: f32 = 0.44;
/// A little of both all the way round the outer edge.
const EDGE_ALPHA: f32 = 0.08;
const EDGE_WHITE: f32 = 0.16;
/// The bright line that runs just inside the outer edge.
const RIM_AT: f32 = 0.85;
const RIM_HALF: f32 = 0.95;
/// The fainter line where glass meets a window.
const INNER_AT: f32 = 0.55;
const INNER_HALF: f32 = 0.85;
const INNER_ALPHA: f32 = 0.28;
/// Shadow under the glass: how far it reaches, how fast it fades, and how dark
/// it is on the side away from the light versus the side toward it.
const SHADOW_REACH: f32 = 26.0;
const SHADOW_FALL: f32 = 6.5;
const SHADOW_BASE: f32 = 0.19;
const SHADOW_DIR: f32 = 0.12;
/// A ghost is a faint sheet with a fine line just inside its edge.
const GHOST_ALPHA: f32 = 0.15;
const GHOST_EDGE: f32 = 1.6;
const GHOST_EDGE_ALPHA: f32 = 0.62;
/// How much the middle of a bridge out-pulls its ends. Makes a stretched
/// bridge neck in the middle before it lets go.
const DOME: f32 = 0.5;

/// Direction the light comes from (unit vector, y down): upper left.
const LIGHT: (f32, f32) = (-0.5, -0.866);

// The tint runs from yellow at the top of the picture through cream and
// peach to pink at the bottom: (how far down, colour).
const TINT: [(f32, [f32; 3]); 4] = [
    (0.00, [0.955, 0.945, 0.500]),
    (0.25, [0.940, 0.890, 0.610]),
    (0.55, [0.975, 0.790, 0.600]),
    (1.00, [1.000, 0.725, 0.650]),
];
/// The glass is also fuller at the top than at the bottom: its opacity is
/// scaled by this much at the top, less this much by the bottom.
const FULL_AT_TOP: f32 = 1.12;
const THINNER_BELOW: f32 = 0.5;
const HILITE: [f32; 3] = [1.0, 0.992, 0.94];
const SHADOW: [f32; 3] = [0.14, 0.06, 0.03];

const MAX_PIXELS: f64 = 9.0e6;
const TILE: usize = 16;
/// A tile plus one sample all round, for slopes.
const N: usize = TILE + 2;
/// Where there is only shadow it is worked out at every `STEP`th pixel:
/// `COARSE` points to span a tile.
const STEP: usize = 4;
const COARSE: usize = TILE / STEP + 1;
const MAX_SHAPES: usize = 24;
const MAX_LINKS: usize = 8;

struct Sdf {
    cx: f32,
    cy: f32,
    hx: f32,
    hy: f32,
    r: f32,
    kind: ShapeKind,
    strength: f32,
    band: f32,
    /// Joins what came before it edge to edge instead of running into it.
    /// True of the free pieces at the head of a picture, which are parts of
    /// one sheet.
    flush: bool,
}

impl Sdf {
    #[inline]
    fn dist(&self, x: f32, y: f32) -> f32 {
        let qx = (x - self.cx).abs() - self.hx + self.r;
        let qy = (y - self.cy).abs() - self.hy + self.r;
        let ax = qx.max(0.0);
        let ay = qy.max(0.0);
        (ax * ax + ay * ay).sqrt() + qx.max(qy).min(0.0) - self.r
    }
}

/// A link, measured and ready to evaluate. All in the picture's own units.
struct Lk {
    a: usize,
    b: usize,
    /// True when the facing edges are vertical lines (left/right neighbours).
    vertical: bool,
    /// Centre of the stretch of edge the two share, and half its covered length.
    c: f32,
    lp: f32,
    /// Length over which the pull fades out past that.
    w: f32,
    /// The corridor between the two facing edges.
    t0: f32,
    t1: f32,
    pad: f32,
    /// Blend radius at the centre.
    k_peak: f32,
}

impl Lk {
    /// The blend radius this link asks for at a point.
    #[inline]
    fn k_at(&self, x: f32, y: f32) -> f32 {
        let (s, t) = if self.vertical { (y, x) } else { (x, y) };
        let u = (s - self.c).abs();
        let reach = self.lp + self.w;
        if u >= reach {
            return 0.0;
        }
        let along = if u <= self.lp {
            1.0
        } else {
            // A long, soft shoulder: the liquid gathers into a rounded drop
            // rather than a slab with ends.
            let q = 1.0 - (u - self.lp) / self.w;
            q * q * q * (q * (q * 6.0 - 15.0) + 10.0)
        };
        let across = if t < self.t0 {
            1.0 - (self.t0 - t) / self.pad
        } else if t > self.t1 {
            1.0 - (t - self.t1) / self.pad
        } else {
            1.0
        };
        if across <= 0.0 {
            return 0.0;
        }
        let q = u / reach;
        self.k_peak * along * across.min(1.0) * (1.0 - DOME * q * q)
    }

    /// Could this link change anything within `r` of the point?
    #[inline]
    fn near(&self, x: f32, y: f32, r: f32) -> bool {
        let (s, t) = if self.vertical { (y, x) } else { (x, y) };
        (s - self.c).abs() < self.lp + self.w + r && t > self.t0 - self.pad - r && t < self.t1 + self.pad + r
    }

    /// How much steeper than a true distance the field can get near this link.
    fn steepness(&self) -> f32 {
        1.0 + 0.25 * self.k_peak * 1.5 / self.w.min(self.pad)
    }
}

#[inline]
fn smin(a: f32, b: f32, k: f32) -> f32 {
    if k <= 0.0 {
        return a.min(b);
    }
    let h = (k - (a - b).abs()).max(0.0) / k;
    a.min(b) - h * h * k * 0.25
}

#[inline]
fn sstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// What a tile looks like from its centre.
struct Centre {
    /// Distance to the nearest real window, the dragged one included.
    hard: f32,
    /// Distance to the dragged window.
    held: f32,
    /// Distance to the nearest ghost.
    ghost: f32,
    /// Distance to the edge of the glass, negative inside it.
    field: f32,
    /// How far `field` may be off, per unit of distance from the centre.
    steep: f32,
}

/// Works out, tile by tile, which shapes and links are close enough to matter
/// so the per-pixel loop only looks at those.
struct Evaluator<'a> {
    shapes: &'a [Sdf],
    links: &'a [Lk],
    k0: f32,
    soft: f32,
    /// False when every shape is at full strength, the common case.
    weighted: bool,
    active: [usize; MAX_SHAPES],
    count: usize,
    /// Active links, with the slots of their two shapes in `active`.
    live: [(usize, usize, usize); MAX_LINKS],
    live_count: usize,
}

impl<'a> Evaluator<'a> {
    fn new(shapes: &'a [Sdf], links: &'a [Lk], k0: f32, soft: f32) -> Self {
        let weighted = shapes.iter().any(|s| s.kind != ShapeKind::Ghost && s.strength < 0.999);
        Self {
            shapes,
            links,
            k0,
            soft,
            weighted,
            active: [0; MAX_SHAPES],
            count: 0,
            live: [(0, 0, 0); MAX_LINKS],
            live_count: 0,
        }
    }

    fn begin_tile(&mut self, x: f32, y: f32, half_diag: f32) -> Centre {
        let n = self.shapes.len();
        let mut dists = [0f32; MAX_SHAPES];
        let mut nearest = f32::MAX;
        for (i, s) in self.shapes.iter().enumerate() {
            let d = s.dist(x, y);
            dists[i] = d;
            if s.kind != ShapeKind::Ghost {
                nearest = nearest.min(d - s.band);
            }
        }
        let mut c = Centre { hard: f32::MAX, held: f32::MAX, ghost: f32::MAX, field: f32::MAX, steep: 1.0 };
        let mut first = true;
        for (i, s) in self.shapes.iter().enumerate() {
            let d = dists[i];
            match s.kind {
                ShapeKind::Ghost => {
                    c.ghost = c.ghost.min(d);
                    continue;
                }
                ShapeKind::Held => {
                    c.hard = c.hard.min(d);
                    c.held = c.held.min(d);
                }
                ShapeKind::Solid => c.hard = c.hard.min(d),
                ShapeKind::Pane(_) => {}
            }
            let e = d - s.band;
            c.field = if first { e } else { smin(c.field, e, if s.flush { 0.0 } else { self.k0 }) };
            first = false;
        }

        // Which links reach this tile, and which shapes they bring with them.
        let mut wanted = [false; MAX_SHAPES];
        self.live_count = 0;
        for (li, l) in self.links.iter().enumerate() {
            if !l.near(x, y, half_diag) {
                continue;
            }
            c.steep = c.steep.max(l.steepness());
            let k = l.k_at(x, y);
            if k > 0.0 {
                let ea = dists[l.a] - self.shapes[l.a].band;
                let eb = dists[l.b] - self.shapes[l.b].band;
                c.field = c.field.min(smin(ea, eb, k));
            }
            wanted[l.a] = true;
            wanted[l.b] = true;
            self.live[self.live_count] = (li, 0, 0);
            self.live_count += 1;
        }

        // A shape matters if it can take part in the smooth union here, or if
        // any pixel of the tile might lie inside it or its band. When
        // strengths differ the falloff of the weighting reaches further.
        let reach = self.k0 + 2.0 * half_diag + if self.weighted { 4.0 * self.soft } else { 0.0 };
        self.count = 0;
        for i in 0..n {
            let s = &self.shapes[i];
            let d = dists[i];
            let keep = match s.kind {
                ShapeKind::Ghost => d < half_diag + 4.0,
                _ => wanted[i] || d - s.band < nearest + reach || d < half_diag + 1.0,
            };
            if keep {
                self.active[self.count] = i;
                self.count += 1;
            }
        }
        for j in 0..self.live_count {
            let l = &self.links[self.live[j].0];
            let active = &self.active[..self.count];
            let sa = active.iter().position(|&a| a == l.a).unwrap_or(0);
            let sb = active.iter().position(|&a| a == l.b).unwrap_or(0);
            self.live[j] = (self.live[j].0, sa, sb);
        }
        c
    }
}

/// Everything the scene could touch, in desktop units.
pub fn bounds(scene: &GlowScene) -> Option<Rect> {
    let s = scene.scale;
    let mut it = scene.shapes.iter().map(|sh| match sh.kind {
        ShapeKind::Ghost => sh.rect.inflate(2.0),
        _ => sh.rect.inflate(sh.band.max(0.0) + (SHADOW_REACH as f64 + 3.0) * s),
    });
    let first = it.next()?;
    let b = it.fold(first, |acc, r| acc.union(&r));
    Some(Rect::from_edges(b.x.floor(), b.y.floor(), b.right().ceil(), b.bottom().ceil()))
}

/// Draw the scene. `px_per_unit` is device pixels per desktop unit (1.0 on
/// Windows, the backing scale on macOS). `clip` limits the picture to an area
/// such as the screens' bounds.
pub fn render(scene: &GlowScene, px_per_unit: f64, clip: Option<&Rect>) -> Option<Frame> {
    render_reusing(scene, px_per_unit, clip, None)
}

/// Like [`render`], but reuses the pixel buffer of an earlier frame instead of
/// allocating a fresh one. At 60 frames a second that matters.
pub fn render_reusing(
    scene: &GlowScene,
    px_per_unit: f64,
    clip: Option<&Rect>,
    recycled: Option<Vec<u8>>,
) -> Option<Frame> {
    let plan = Plan::new(scene, px_per_unit, clip)?;
    let mut pixels = recycled.unwrap_or_default();
    pixels.clear();
    pixels.resize(plan.byte_len(), 0);
    plan.draw(&mut pixels);
    Some(Frame {
        origin: plan.origin,
        size: plan.size,
        width: plan.width,
        height: plan.height,
        pixels,
    })
}

/// A scene that has been measured but not yet drawn. Lets the caller provide
/// the memory to draw into, such as a bitmap the operating system owns.
pub struct Plan {
    /// Desktop position of the top-left pixel.
    pub origin: Point,
    /// Size in desktop units.
    pub size: (f64, f64),
    /// Size in device pixels.
    pub width: usize,
    pub height: usize,
    /// True when `clip` cut part of the picture off, in which case it is only
    /// right for the place it was drawn for.
    pub clipped: bool,
    shapes: Vec<Sdf>,
    links: Vec<Lk>,
    /// Blend radius between any two bands, which rounds the dimples where
    /// seams meet the outside of a group.
    k0: f32,
    scale: f32,
    intensity: f32,
    ppu: f32,
    /// How strongly ghosts show, apart from the scene's overall opacity.
    ghost_gain: f32,
    /// Top of the tint gradient and its height, in the picture's own units.
    tint_top: f32,
    tint_span: f32,
    /// How wide a seam between two neighbours is: both their bands.
    seam: f32,
}

impl Plan {
    pub fn new(scene: &GlowScene, px_per_unit: f64, clip: Option<&Rect>) -> Option<Plan> {
        Self::aligned(scene, px_per_unit, clip, 1.0)
    }

    /// Like [`Plan::new`], with the picture's edges pushed out to multiples of
    /// `align` desktop units. A picture that only changes size in steps lets
    /// the caller keep reusing one bitmap while a window is dragged about.
    pub fn aligned(scene: &GlowScene, px_per_unit: f64, clip: Option<&Rect>, align: f64) -> Option<Plan> {
        if scene.shapes.is_empty() || scene.intensity <= 0.003 {
            return None;
        }
        let mut b = bounds(scene)?;
        if align > 1.0 {
            b = Rect::from_edges(
                (b.x / align).floor() * align,
                (b.y / align).floor() * align,
                (b.right() / align).ceil() * align,
                (b.bottom() / align).ceil() * align,
            );
        }
        let whole = b;
        if let Some(c) = clip {
            b = b.intersect(c)?;
        }
        let clipped = b != whole;
        let mut ppu = px_per_unit.max(0.25);
        if b.w * b.h * ppu * ppu > MAX_PIXELS {
            ppu = (MAX_PIXELS / (b.w * b.h)).sqrt();
        }
        let width = (b.w * ppu).ceil() as usize;
        let height = (b.h * ppu).ceil() as usize;
        if width == 0 || height == 0 {
            return None;
        }
        let s = scene.scale.max(0.1) as f32;

        // Shapes keep their position in the list so links can refer to them;
        // ones with no area are parked far away instead of being dropped.
        let shapes: Vec<Sdf> = scene
            .shapes
            .iter()
            .take(MAX_SHAPES)
            .enumerate()
            .map(|(i, sh)| {
                let ok = sh.rect.w > 0.0 && sh.rect.h > 0.0;
                let hx = (sh.rect.w.max(0.0) / 2.0) as f32;
                let hy = (sh.rect.h.max(0.0) / 2.0) as f32;
                Sdf {
                    cx: if ok { (sh.rect.x - b.x) as f32 + hx } else { -1.0e7 },
                    cy: (sh.rect.y - b.y) as f32 + hy,
                    hx,
                    hy,
                    r: match sh.kind {
                        ShapeKind::Pane(round) => round as f32,
                        _ => scene.radius as f32,
                    }
                    .min(hx).min(hy).max(0.0),
                    kind: sh.kind,
                    strength: sh.strength.clamp(0.0, 1.0) as f32,
                    band: sh.band.max(0.0) as f32,
                    flush: scene.shapes[..=i].iter().all(|p| matches!(p.kind, ShapeKind::Pane(_))),
                }
            })
            .collect();
        if !scene.shapes.iter().any(|sh| sh.rect.w > 0.0 && sh.rect.h > 0.0) {
            return None;
        }

        let mut links = Vec::new();
        for l in scene.links.iter().take(MAX_LINKS) {
            if let Some(lk) = measure_link(scene, l, &b, s) {
                links.push(lk);
            }
        }

        // Where two bands meet at the outside of a group their rounded corners
        // leave a notch. Pick the blend that fills it to a shallow dimple.
        let band = shapes
            .iter()
            .filter(|sh| sh.kind != ShapeKind::Ghost)
            .map(|sh| sh.band)
            .fold(0.0f32, f32::max);
        let reach = scene.radius as f32 + band;
        let dimple = 1.2 * s;
        let k0 = (4.0 * ((reach * reach + (reach - dimple).max(0.0).powi(2)).sqrt() - reach)).max(2.0 * s);

        // The tint follows the height of everything real in the picture.
        let real = scene.shapes.iter().filter(|sh| sh.kind != ShapeKind::Ghost && sh.rect.h > 0.0);
        let top = real.clone().map(|sh| sh.rect.y - sh.band).fold(f64::MAX, f64::min);
        let bottom = real.map(|sh| sh.rect.bottom() + sh.band).fold(f64::MIN, f64::max);
        let (tint_top, tint_span) = if bottom > top {
            ((top - b.y) as f32, (bottom - top) as f32)
        } else {
            (0.0, b.h as f32)
        };

        Some(Plan {
            origin: Point::new(b.x, b.y),
            size: (b.w, b.h),
            width,
            height,
            clipped,
            shapes,
            links,
            k0,
            scale: s,
            intensity: scene.intensity.clamp(0.0, 1.0) as f32,
            ppu: ppu as f32,
            ghost_gain: scene
                .shapes
                .iter()
                .filter(|sh| sh.kind == ShapeKind::Ghost)
                .map(|sh| sh.strength.clamp(0.0, 1.0) as f32)
                .fold(0.0, f32::max),
            tint_top,
            tint_span: tint_span.max(1.0),
            seam: (2.0 * band).max(2.0 * s),
        })
    }

    pub fn byte_len(&self) -> usize {
        self.width * self.height * 4
    }

    /// Draw into `pixels` (premultiplied BGRA, top row first), which must be
    /// exactly [`Plan::byte_len`] long. Everything in it is overwritten.
    pub fn draw(&self, pixels: &mut [u8]) {
        assert_eq!(pixels.len(), self.byte_len(), "pixel buffer has the wrong size");
        pixels.fill(0);
        let s = self.scale;
        let inv = 1.0 / self.ppu;

        // Shadow falloff, looked up instead of calling exp() per pixel.
        let mut shadow_lut = [0f32; 257];
        for (i, v) in shadow_lut.iter_mut().enumerate() {
            let ds = i as f32 / 256.0 * SHADOW_REACH;
            let fade = ((SHADOW_REACH - ds) / 8.0).min(1.0);
            *v = (-ds / SHADOW_FALL).exp() * fade;
        }
        shadow_lut[256] = 0.0;

        let (width, height) = (self.width, self.height);
        let row_bytes = width * 4;
        let ctx = Ctx {
            plan: self,
            soft: self.k0 * 0.5 + 6.0 * s,
            reach: (SHADOW_REACH + 1.0) * s,
            inv,
            half_diag: (TILE as f32 * 0.7072 + 1.5) * inv,
            shadow_lut: &shadow_lut,
            width,
        };

        // Split the picture into horizontal bands of whole tiles, one per thread.
        let tile_rows = height.div_ceil(TILE);
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 6);
        let threads = threads.min(tile_rows.max(1));
        let rows_per = tile_rows.div_ceil(threads) * TILE;
        if threads <= 1 {
            ctx.render_band(pixels, 0, height);
        } else {
            std::thread::scope(|scope| {
                for (i, chunk) in pixels.chunks_mut(rows_per * row_bytes).enumerate() {
                    let ctx = &ctx;
                    let y0 = i * rows_per;
                    let y1 = (y0 + rows_per).min(height);
                    scope.spawn(move || ctx.render_band(chunk, y0, y1));
                }
            });
        }
    }
}

/// Turn a scene's link into numbers the per-pixel loop can use. Returns
/// nothing when the two shapes do not face each other across a gap.
fn measure_link(scene: &GlowScene, l: &Link, b: &Rect, s: f32) -> Option<Lk> {
    let (sa, sb) = (scene.shapes.get(l.a)?, scene.shapes.get(l.b)?);
    if l.a >= MAX_SHAPES || l.b >= MAX_SHAPES || l.a == l.b || l.pull <= 0.0 {
        return None;
    }
    if sa.kind == ShapeKind::Ghost || sb.kind == ShapeKind::Ghost {
        return None;
    }
    let (ra, rb) = (sa.rect, sb.rect);
    let vertical = matches!(l.side, Side::Left | Side::Right);
    // The two facing edges, in order along the axis that crosses them.
    let (near, far) = match l.side {
        Side::Right => (ra.right() - b.x, rb.x - b.x),
        Side::Left => (rb.right() - b.x, ra.x - b.x),
        Side::Bottom => (ra.bottom() - b.y, rb.y - b.y),
        Side::Top => (rb.bottom() - b.y, ra.y - b.y),
    };
    let clear = (far - near) - sa.band - sb.band;
    if clear <= 0.5 {
        return None;
    }
    // The stretch of edge the two share.
    let (lo, hi) = if vertical {
        (ra.y.max(rb.y) - b.y, ra.bottom().min(rb.bottom()) - b.y)
    } else {
        (ra.x.max(rb.x) - b.x, ra.right().min(rb.right()) - b.x)
    };
    let half = (hi - lo) / 2.0;
    if half < 4.0 {
        return None;
    }
    let (half, clear) = (half as f32, clear as f32);
    let w = (0.7 * half).max(1.3 * clear).clamp(28.0 * s, 170.0 * s);
    Some(Lk {
        a: l.a,
        b: l.b,
        vertical,
        c: ((lo + hi) / 2.0) as f32,
        lp: l.spread.clamp(0.0, 1.0) as f32 * half,
        w,
        t0: near as f32,
        t1: far as f32,
        pad: (0.6 * w).max(8.0 * s),
        k_peak: clear * (1.0 + l.pull.min(6.0) as f32),
    })
}

struct Ctx<'a> {
    plan: &'a Plan,
    soft: f32,
    /// How far beyond the glass anything is drawn, in the picture's units.
    reach: f32,
    inv: f32,
    half_diag: f32,
    shadow_lut: &'a [f32; 257],
    width: usize,
}

#[inline]
fn put(out: &mut [u8], o: usize, rgb: [f32; 3], a: f32) {
    out[o] = (rgb[2] * 255.0 + 0.5).min(255.0) as u8;
    out[o + 1] = (rgb[1] * 255.0 + 0.5).min(255.0) as u8;
    out[o + 2] = (rgb[0] * 255.0 + 0.5).min(255.0) as u8;
    out[o + 3] = (a * 255.0 + 0.5).min(255.0) as u8;
}

#[inline]
fn mix3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

/// One sample of everything the shading needs.
#[derive(Clone, Copy)]
struct Sample {
    field: f32,
    gx: f32,
    gy: f32,
    hard: f32,
    /// Distance to the second-nearest real window.
    second: f32,
    held: f32,
    ghost: f32,
    strength: f32,
}

impl Ctx<'_> {
    /// The colour of the glass at a height in the picture, and how full it
    /// is there.
    fn tint(&self, y: f32) -> ([f32; 3], f32) {
        let v = ((y - self.plan.tint_top) / self.plan.tint_span).clamp(0.0, 1.0);
        let mut colour = TINT[TINT.len() - 1].1;
        for pair in TINT.windows(2) {
            let ((v0, c0), (v1, c1)) = (pair[0], pair[1]);
            if v <= v1 {
                colour = mix3(c0, c1, (v - v0) / (v1 - v0));
                break;
            }
        }
        (colour, FULL_AT_TOP - THINNER_BELOW * v)
    }

    /// How dark the shadow under the glass is at a point outside it, given
    /// the field there and its slope.
    #[inline]
    fn shadow(&self, field: f32, gx: f32, gy: f32) -> f32 {
        let slope = (gx * gx + gy * gy).sqrt();
        let ds = (field / slope.max(0.85) / self.plan.scale).max(0.0);
        if ds >= SHADOW_REACH {
            return 0.0;
        }
        let away = if slope > 1.0e-4 { -(gx * LIGHT.0 + gy * LIGHT.1) / slope } else { 0.0 };
        let i = (ds * (256.0 / SHADOW_REACH)) as usize;
        (SHADOW_BASE + SHADOW_DIR * away).max(0.0) * self.shadow_lut[i.min(256)]
    }

    /// Premultiplied colour and opacity of one pixel.
    #[inline]
    fn shade(&self, p: Sample, (tint, fullness): ([f32; 3], f32)) -> ([f32; 3], f32) {
        let ppu = self.plan.ppu;
        let s = self.plan.scale;
        // 1 outside every real window / outside the dragged one.
        let outside = (p.hard * ppu + 0.5).clamp(0.0, 1.0);
        let unheld = (p.held * ppu + 0.5).clamp(0.0, 1.0);
        let in_ghost = (-p.ghost * ppu + 0.5).clamp(0.0, 1.0) * unheld;
        if outside <= 0.0 && in_ghost <= 0.0 {
            return ([0.0; 3], 0.0);
        }
        let mut rgb = [0f32; 3];
        let mut alpha = 0f32;

        // A ghost is a faint sheet with a fine bright edge.
        if in_ghost > 0.0 {
            let edge = ((p.ghost + GHOST_EDGE * s) * ppu + 0.5).clamp(0.0, 1.0);
            let ea = GHOST_EDGE_ALPHA * edge * in_ghost * self.plan.ghost_gain;
            let ta = GHOST_ALPHA * (1.0 - edge) * in_ghost * self.plan.ghost_gain;
            let sheet = mix3(tint, HILITE, 0.35);
            for c in 0..3 {
                rgb[c] = HILITE[c] * ea + sheet[c] * ta;
            }
            alpha = ea + ta;
        }

        if outside > 0.0 {
            let slope = (p.gx * p.gx + p.gy * p.gy).sqrt();
            let gm = slope.max(0.5);
            let (nx, ny) = if slope > 1.0e-4 { (p.gx / slope, p.gy / slope) } else { (0.0, 0.0) };
            // Distance to the edge of the glass, negative inside it.
            let dist = p.field / gm;
            let cover = (-dist * ppu + 0.5).clamp(0.0, 1.0);

            let mut glass = [0f32; 3];
            let mut glass_a = 0f32;
            if cover > 0.0 {
                let depth = (-dist / s).max(0.0);
                let lit = (nx * LIGHT.0 + ny * LIGHT.1).max(0.0);
                let near_lit = 1.0 - sstep(depth / (4.0 + 12.0 * lit));
                let near_edge = 1.0 - sstep(depth / 3.0);
                let near_window = 1.0 - sstep((p.hard / s - NEAR_FROM) / NEAR_OVER);
                // Anywhere a second window is within a seam's width counts
                // as seam, so a seam is the same glass from side to side.
                let in_seam = 1.0 - sstep((p.second - self.plan.seam) / (0.5 * self.plan.seam));
                let thick = near_window * (1.0 - SEAM_CLEAR * in_seam);
                let body = ((A_BODY + NEAR_ALPHA * thick) * fullness + LIT_ALPHA * lit * near_lit + EDGE_ALPHA * near_edge)
                    .min(0.96);
                let pale = OPEN_PALE * (1.0 - near_window);
                let white = pale + (1.0 - pale) * (LIT_WHITE * lit * near_lit + EDGE_WHITE * near_edge);
                let rim = (1.0 - (depth - RIM_AT).abs() / RIM_HALF).clamp(0.0, 1.0) * (0.5 + 0.5 * lit);
                let inner = (1.0 - (p.hard / s - INNER_AT).abs() / INNER_HALF).clamp(0.0, 1.0) * INNER_ALPHA;
                let line = rim + inner - rim * inner;
                let colour = mix3(mix3(tint, HILITE, white), HILITE, line);
                glass_a = body + (1.0 - body) * line;
                for c in 0..3 {
                    glass[c] = colour[c] * glass_a;
                }
            }

            // The shadow lies outside the glass, heavier away from the light.
            let shadow_a = if cover < 1.0 { self.shadow(p.field, p.gx, p.gy) } else { 0.0 };

            let w = outside * p.strength;
            let over_a = (glass_a * cover + shadow_a * (1.0 - cover)) * w;
            // Under the glass a ghost all but disappears, so its outline does
            // not cut across a bridge.
            let under = 1.0 - over_a - 0.8 * cover * w * (1.0 - over_a);
            for c in 0..3 {
                let over = (glass[c] * cover + SHADOW[c] * shadow_a * (1.0 - cover)) * w;
                rgb[c] = over + rgb[c] * under;
            }
            alpha = over_a + alpha * under;
        }

        let gain = self.plan.intensity;
        ([rgb[0] * gain, rgb[1] * gain, rgb[2] * gain], alpha * gain)
    }

    /// Work out one row of samples for a tile: `N` of them, starting one
    /// sample to the left of the tile.
    #[allow(clippy::too_many_arguments)]
    fn row(
        &self,
        ev: &Evaluator,
        xs: &[f32; N],
        y: f32,
        e: &mut [[f32; N]; MAX_SHAPES],
        field: &mut [f32; N],
        hard: &mut [f32; N],
        second: &mut [f32; N],
        held: &mut [f32; N],
        ghost: &mut [f32; N],
        strength: &mut [f32; N],
    ) {
        let shapes = &self.plan.shapes;
        hard.fill(f32::MAX);
        second.fill(f32::MAX);
        held.fill(f32::MAX);
        ghost.fill(f32::MAX);
        let mut first = true;
        for a in 0..ev.count {
            let s = &shapes[ev.active[a]];
            let qy = (y - s.cy).abs() - s.hy + s.r;
            let ay = qy.max(0.0);
            let ay2 = ay * ay;
            let d = &mut e[a];
            for i in 0..N {
                let qx = (xs[i] - s.cx).abs() - s.hx + s.r;
                let ax = qx.max(0.0);
                d[i] = (ax * ax + ay2).sqrt() + qx.max(qy).min(0.0) - s.r;
            }
            if s.kind == ShapeKind::Ghost {
                for i in 0..N {
                    ghost[i] = ghost[i].min(d[i]);
                }
                continue;
            }
            if !matches!(s.kind, ShapeKind::Pane(_)) {
                for i in 0..N {
                    second[i] = second[i].min(hard[i].max(d[i]));
                    hard[i] = hard[i].min(d[i]);
                }
            }
            if s.kind == ShapeKind::Held {
                for i in 0..N {
                    held[i] = held[i].min(d[i]);
                }
            }
            for v in d.iter_mut() {
                *v -= s.band;
            }
            if first {
                *field = *d;
                first = false;
            } else {
                let k = if s.flush { 0.0 } else { ev.k0 };
                for i in 0..N {
                    field[i] = smin(field[i], d[i], k);
                }
            }
        }
        if first {
            field.fill(f32::MAX);
        }
        for &(li, sa, sb) in &ev.live[..ev.live_count] {
            let l = &self.plan.links[li];
            for i in 0..N {
                let k = l.k_at(xs[i], y);
                if k > 0.0 {
                    field[i] = field[i].min(smin(e[sa][i], e[sb][i], k));
                }
            }
        }
        if ev.weighted {
            // Blend each shape's strength by how close it is to being the
            // nearest one.
            for i in 0..N {
                let mut nearest = f32::MAX;
                for a in 0..ev.count {
                    if shapes[ev.active[a]].kind != ShapeKind::Ghost {
                        nearest = nearest.min(e[a][i]);
                    }
                }
                let mut num = 0.0;
                let mut den = 0.0;
                for a in 0..ev.count {
                    let s = &shapes[ev.active[a]];
                    if s.kind == ShapeKind::Ghost {
                        continue;
                    }
                    let u = (e[a][i] - nearest) / ev.soft;
                    let w = 1.0 / (1.0 + u * u * 4.0);
                    num += w * s.strength;
                    den += w;
                }
                strength[i] = if den > 0.0 { num / den } else { 1.0 };
            }
        } else {
            strength.fill(1.0);
        }
    }

    /// Draw rows `y0..y1` into `out`, whose first byte is the start of row `y0`.
    fn render_band(&self, out: &mut [u8], y0: usize, y1: usize) {
        let plan = self.plan;
        let s = plan.scale;
        let mut ev = Evaluator::new(&plan.shapes, &plan.links, plan.k0, self.soft);
        let width = self.width;
        let hd = self.half_diag;
        // Beyond this depth the glass is plain body with no rim in sight.
        let deep = 18.0 * s;
        let ghost_margin = GHOST_EDGE * s + 1.0;
        let mut scratch = [[0f32; N]; MAX_SHAPES];
        let mut field = [[0f32; N]; N];
        let mut hard = [[0f32; N]; N];
        let mut second = [[0f32; N]; N];
        let mut held = [[0f32; N]; N];
        let mut ghost = [[0f32; N]; N];
        let mut strength = [[0f32; N]; N];

        for ty in (y0..y1).step_by(TILE) {
            let y_end = (ty + TILE).min(y1);
            for tx in (0..width).step_by(TILE) {
                let cx = (tx as f32 + TILE as f32 * 0.5) * self.inv;
                let cy = (ty as f32 + TILE as f32 * 0.5) * self.inv;
                let c = ev.begin_tile(cx, cy, hd);
                let slack = hd * c.steep;
                let no_ghost = c.ghost > hd;
                let all_ghost = c.ghost < -(hd + ghost_margin) && c.held > hd;
                // Out of reach of everything.
                if c.field - slack > self.reach && no_ghost {
                    continue;
                }
                // Inside the dragged window, or inside another window with no
                // ghost over it: nothing to draw.
                if c.held < -hd || (c.hard < -hd && no_ghost) {
                    continue;
                }
                let x_end = (tx + TILE).min(width);
                // Out of reach of the glass but well inside a ghost, or deep
                // inside the glass: each row is one flat colour.
                let only_ghost = all_ghost && (c.field - slack > self.reach || c.hard < -hd);
                let only_body =
                    !ev.weighted && (no_ghost || all_ghost) && c.hard > hd && c.field + slack < -deep;
                if only_ghost || only_body {
                    for py in ty..y_end {
                        let y = (py as f32 + 0.5) * self.inv;
                        let sample = Sample {
                            field: if only_body { -deep * 4.0 } else { self.reach * 4.0 },
                            gx: 0.0,
                            gy: 0.0,
                            hard: if c.hard > hd { deep } else { -deep },
                            second: deep,
                            held: deep,
                            ghost: if all_ghost { -deep } else { deep },
                            strength: 1.0,
                        };
                        let (rgb, a) = self.shade(sample, self.tint(y));
                        if a <= 0.002 {
                            continue;
                        }
                        let row = (py - y0) * width * 4;
                        for px in tx..x_end {
                            put(out, row + px * 4, rgb, a);
                        }
                    }
                    continue;
                }

                // Clear of the glass, of every window and of any ghost:
                // nothing here but shadow, which is smooth enough to work
                // out at every fourth pixel and fill in between.
                if no_ghost && c.hard > hd && c.field - slack > 1.5 * self.inv {
                    let mut xs = [0f32; N];
                    for (k, x) in xs.iter_mut().enumerate().take(COARSE + 2) {
                        *x = (tx as f32 + (k as f32 - 1.0) * STEP as f32) * self.inv;
                    }
                    for j in 0..COARSE + 2 {
                        let y = (ty as f32 + (j as f32 - 1.0) * STEP as f32) * self.inv;
                        let (f, h, hl, g, st) = (&mut field[j], &mut hard[j], &mut held[j], &mut ghost[j], &mut strength[j]);
                        self.row(&ev, &xs, y, &mut scratch, f, h, &mut second[j], hl, g, st);
                    }
                    let per_unit = plan.ppu / (2.0 * STEP as f32);
                    let mut shade = [[0f32; COARSE]; COARSE];
                    let mut any = false;
                    for j in 0..COARSE {
                        for k in 0..COARSE {
                            let gx = (field[j + 1][k + 2] - field[j + 1][k]) * per_unit;
                            let gy = (field[j + 2][k + 1] - field[j][k + 1]) * per_unit;
                            let a = self.shadow(field[j + 1][k + 1], gx, gy) * strength[j + 1][k + 1] * plan.intensity;
                            shade[j][k] = a;
                            any |= a > 0.002;
                        }
                    }
                    if !any {
                        continue;
                    }
                    for py in ty..y_end {
                        let v = (py - ty) as f32 + 0.5;
                        let (j, fy) = ((v as usize) / STEP, (v % STEP as f32) / STEP as f32);
                        let row = (py - y0) * width * 4;
                        for px in tx..x_end {
                            let u = (px - tx) as f32 + 0.5;
                            let (k, fx) = ((u as usize) / STEP, (u % STEP as f32) / STEP as f32);
                            let top = shade[j][k] + (shade[j][k + 1] - shade[j][k]) * fx;
                            let low = shade[j + 1][k] + (shade[j + 1][k + 1] - shade[j + 1][k]) * fx;
                            let a = top + (low - top) * fy;
                            if a > 0.002 {
                                put(out, row + px * 4, [SHADOW[0] * a, SHADOW[1] * a, SHADOW[2] * a], a);
                            }
                        }
                    }
                    continue;
                }

                // General case. Sample the tile and one extra all round, so
                // slopes can be taken from neighbouring samples.
                let mut xs = [0f32; N];
                for (i, x) in xs.iter_mut().enumerate() {
                    *x = ((tx + i) as f32 - 0.5) * self.inv;
                }
                let rows = y_end - ty + 2;
                for j in 0..rows {
                    let y = ((ty + j) as f32 - 0.5) * self.inv;
                    let (f, h, hl, g, st) = (&mut field[j], &mut hard[j], &mut held[j], &mut ghost[j], &mut strength[j]);
                    self.row(&ev, &xs, y, &mut scratch, f, h, &mut second[j], hl, g, st);
                }
                let per_unit = 0.5 * plan.ppu;
                for py in ty..y_end {
                    let j = py - ty + 1;
                    let y = (py as f32 + 0.5) * self.inv;
                    let tint = self.tint(y);
                    let row = (py - y0) * width * 4;
                    for px in tx..x_end {
                        let i = px - tx + 1;
                        let sample = Sample {
                            field: field[j][i],
                            gx: (field[j][i + 1] - field[j][i - 1]) * per_unit,
                            gy: (field[j + 1][i] - field[j - 1][i]) * per_unit,
                            hard: hard[j][i],
                            second: second[j][i],
                            held: held[j][i],
                            ghost: ghost[j][i],
                            strength: strength[j][i],
                        };
                        let (rgb, a) = self.shade(sample, tint);
                        if a > 0.002 {
                            put(out, row + px * 4, rgb, a);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BAND: f64 = 6.0;

    fn scene(shapes: Vec<Shape>, links: Vec<Link>) -> GlowScene {
        GlowScene { shapes, links, intensity: 1.0, radius: 10.0, scale: 1.0, still: true }
    }

    fn solid(x: f64, y: f64, w: f64, h: f64) -> Shape {
        Shape { rect: Rect::new(x, y, w, h), kind: ShapeKind::Solid, strength: 1.0, band: BAND }
    }

    fn alpha_at(f: &Frame, x: f64, y: f64) -> u8 {
        let px = (x - f.origin.x) as usize;
        let py = (y - f.origin.y) as usize;
        f.pixels[(py * f.width + px) * 4 + 3]
    }

    fn rgb_at(f: &Frame, x: f64, y: f64) -> [u8; 3] {
        let px = (x - f.origin.x) as usize;
        let py = (y - f.origin.y) as usize;
        let o = (py * f.width + px) * 4;
        [f.pixels[o + 2], f.pixels[o + 1], f.pixels[o]]
    }

    #[test]
    fn window_interiors_stay_clear() {
        let f = render(&scene(vec![solid(100.0, 100.0, 400.0, 300.0)], vec![]), 1.0, None).unwrap();
        assert_eq!(alpha_at(&f, 300.0, 250.0), 0);
        assert_eq!(alpha_at(&f, 104.0, 250.0), 0);
        // Just outside the edge is glass: see-through, but clearly there.
        let band = alpha_at(&f, 97.0, 250.0);
        assert!(band > 90 && band < 230, "{band}");
        // Beyond the band only a faint shadow, fading with distance.
        let near = alpha_at(&f, 90.0, 250.0);
        let far = alpha_at(&f, 75.0, 250.0);
        assert!(near < band && far < near && far < 20, "{band} {near} {far}");
    }

    #[test]
    fn the_rim_is_brighter_than_the_body_and_the_top_is_lit() {
        let f = render(&scene(vec![solid(100.0, 100.0, 400.0, 300.0)], vec![]), 1.0, None).unwrap();
        // Outer rim of the top band against its middle.
        let rim = alpha_at(&f, 300.0, 94.9);
        let body = alpha_at(&f, 300.0, 98.5);
        assert!(rim > body, "{rim} {body}");
        // The top faces the light, the bottom does not.
        let top = alpha_at(&f, 300.0, 97.0);
        let bottom = alpha_at(&f, 300.0, 403.0);
        assert!(top > bottom + 20, "{top} {bottom}");
        // Yellow above, pink below: far less green in the mix at the bottom.
        let (t, b) = (rgb_at(&f, 300.0, 97.0), rgb_at(&f, 300.0, 403.0));
        let green = |c: [u8; 3]| c[1] as f32 / c[0].max(1) as f32;
        assert!(green(t) > green(b) + 0.15, "{t:?} {b:?}");
    }

    #[test]
    fn neighbours_in_a_group_share_one_seam_of_glass() {
        // Two windows a gap of two bands apart: the seam is filled.
        let s = scene(vec![solid(0.0, 0.0, 300.0, 300.0), solid(312.0, 0.0, 300.0, 300.0)], vec![]);
        let f = render(&s, 1.0, None).unwrap();
        for x in [301.0, 306.0, 311.0] {
            assert!(alpha_at(&f, x, 150.0) > 90, "hole in the seam at {x}");
        }
        // And the notch where the seam meets the top of the group is shallow.
        assert!(alpha_at(&f, 306.0, -3.0) > 90);
    }

    #[test]
    fn distant_windows_do_not_bridge_without_a_pull() {
        let far = scene(vec![solid(0.0, 0.0, 300.0, 300.0), solid(380.0, 0.0, 300.0, 300.0)], vec![]);
        let f = render(&far, 1.0, None).unwrap();
        assert!(alpha_at(&f, 340.0, 150.0) < 30);
    }

    fn pulled(pull: f64, spread: f64) -> Frame {
        let link = Link { a: 0, b: 1, side: Side::Right, pull, spread };
        let s = scene(vec![solid(0.0, 0.0, 300.0, 600.0), solid(380.0, 150.0, 300.0, 300.0)], vec![link]);
        render(&s, 1.0, None).unwrap()
    }

    #[test]
    fn a_pull_makes_the_edges_swell_then_meet() {
        // A weak pull: both edges have swollen but the middle is still open.
        let f = pulled(0.9, 0.4);
        assert!(alpha_at(&f, 312.0, 300.0) > 70, "no swelling on the left");
        assert!(alpha_at(&f, 368.0, 300.0) > 70, "no swelling on the right");
        assert!(alpha_at(&f, 340.0, 300.0) < 40, "bridged too early");
        // Away from the middle of the shared edge nothing has moved yet.
        assert!(alpha_at(&f, 312.0, 170.0) < 40);
        // A strong pull: a bridge through the middle.
        let f = pulled(2.2, 0.4);
        assert!(alpha_at(&f, 340.0, 300.0) > 70, "no bridge");
        // But not yet along the whole shared edge.
        assert!(alpha_at(&f, 340.0, 165.0) < 40);
        // Spread all the way and the whole shared edge is covered.
        let f = pulled(2.2, 1.0);
        assert!(alpha_at(&f, 340.0, 165.0) > 70);
        assert!(alpha_at(&f, 340.0, 435.0) > 70);
        // The bridge never reaches past the two windows.
        assert!(alpha_at(&f, 340.0, 60.0) < 40);
    }

    #[test]
    fn a_stretched_bridge_necks_in_the_middle_last() {
        // Barely joined: the centre holds while the rest has let go.
        let f = pulled(1.03, 0.6);
        assert!(alpha_at(&f, 340.0, 300.0) > 70);
        assert!(alpha_at(&f, 340.0, 215.0) < 60);
    }

    #[test]
    fn ghosts_are_tinted_not_filled() {
        let ghost = Shape { rect: Rect::new(320.0, 0.0, 200.0, 300.0), kind: ShapeKind::Ghost, strength: 1.0, band: 0.0 };
        let f = render(&scene(vec![solid(0.0, 0.0, 300.0, 300.0), ghost], vec![]), 1.0, None).unwrap();
        let a = alpha_at(&f, 420.0, 150.0);
        assert!(a > 20 && a < 70, "{a}");
    }

    #[test]
    fn a_ghost_shows_over_a_window_but_never_over_the_dragged_one() {
        // The ghost covers the lower half of a window that is about to shrink,
        // and the dragged window overlaps part of that ghost.
        let ghost = Shape { rect: Rect::new(0.0, 150.0, 300.0, 150.0), kind: ShapeKind::Ghost, strength: 1.0, band: 0.0 };
        let held = Shape { rect: Rect::new(200.0, 250.0, 300.0, 200.0), kind: ShapeKind::Held, strength: 1.0, band: BAND };
        let f = render(&scene(vec![solid(0.0, 0.0, 300.0, 300.0), held, ghost], vec![]), 1.0, None).unwrap();
        // Upper half of the window: untouched.
        assert_eq!(alpha_at(&f, 100.0, 60.0), 0);
        // Lower half, under the ghost: tinted.
        let a = alpha_at(&f, 100.0, 220.0);
        assert!(a > 20 && a < 70, "{a}");
        // The ghost's edge is a bright line.
        assert!(alpha_at(&f, 100.0, 150.0) > 110);
        // Where the dragged window overlaps the ghost: nothing.
        assert_eq!(alpha_at(&f, 250.0, 280.0), 0);
        assert_eq!(alpha_at(&f, 400.0, 400.0), 0);
    }

    #[test]
    fn output_is_premultiplied() {
        let link = Link { a: 0, b: 1, side: Side::Right, pull: 1.6, spread: 0.7 };
        let s = scene(vec![solid(0.0, 0.0, 200.0, 200.0), solid(260.0, 20.0, 200.0, 160.0)], vec![link]);
        let f = render(&s, 1.0, None).unwrap();
        for p in f.pixels.chunks_exact(4) {
            assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
        }
    }

    #[test]
    fn empty_or_invisible_scenes_render_nothing() {
        assert!(render(&scene(vec![], vec![]), 1.0, None).is_none());
        let mut s = scene(vec![solid(0.0, 0.0, 200.0, 200.0)], vec![]);
        s.intensity = 0.0;
        assert!(render(&s, 1.0, None).is_none());
    }

    #[test]
    fn a_moved_scene_is_recognised_as_the_same_picture() {
        let a = scene(vec![solid(0.0, 0.0, 300.0, 300.0), solid(312.0, 0.0, 300.0, 300.0)], vec![]);
        let mut b = a.clone();
        for sh in &mut b.shapes {
            sh.rect = sh.rect.translate(40.0, -15.0);
        }
        assert_eq!(a.moved_to(&b), Some((40.0, -15.0)));
        b.shapes[1].rect.w += 1.0;
        assert_eq!(a.moved_to(&b), None);
        // And the two pictures really are identical, pixel for pixel.
        let mut c = a.clone();
        for sh in &mut c.shapes {
            sh.rect = sh.rect.translate(40.0, -15.0);
        }
        let (fa, fc) = (render(&a, 1.0, None).unwrap(), render(&c, 1.0, None).unwrap());
        assert_eq!((fa.width, fa.height), (fc.width, fc.height));
        assert!(fa.pixels == fc.pixels);
    }
}

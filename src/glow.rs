//! The liquid outline. Windows are treated as rounded rectangles in a signed
//! distance field and merged with a smooth union, which is what makes two
//! outlines reach for each other and fuse as they get close. Everything is
//! drawn in software into a premultiplied BGRA buffer so the same picture can
//! be shown by a layered window on Windows and a layer on macOS.

use crate::geom::{Point, Rect};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ShapeKind {
    /// A real window. The outline never draws over it, though a ghost may
    /// tint it when another window is about to take part of its space.
    Solid,
    /// The window being dragged. Nothing at all is drawn over it.
    Held,
    /// Where a window is about to land: a light tint with a fine edge.
    Ghost,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shape {
    pub rect: Rect,
    pub kind: ShapeKind,
    /// 0..=1. Lets the outline of a fast-moving window fade so it does not
    /// visibly trail behind.
    pub strength: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlowScene {
    pub shapes: Vec<Shape>,
    /// How far outlines reach toward each other, in desktop units.
    pub blend: f64,
    /// Overall opacity, 0..=1.
    pub intensity: f64,
    /// Corner radius of the windows, in desktop units.
    pub radius: f64,
    /// Desktop units per design pixel (the display's scale factor on Windows,
    /// 1.0 on macOS where units are already points).
    pub scale: f64,
}

/// One rendered picture of the outline.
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

const BORDER: f32 = 3.5;
const GLOW_SIGMA: f32 = 13.0;
const GLOW_ALPHA: f32 = 0.42;
const GHOST_ALPHA: f32 = 0.22;
/// Fine line just inside a ghost's edge, in design pixels, and its opacity.
const GHOST_EDGE: f32 = 2.0;
const GHOST_EDGE_ALPHA: f32 = 0.9;
const MAX_PIXELS: f64 = 9.0e6;
const TILE: usize = 16;

// Warm cream next to the window, deepening to peach at the outer edge.
const INNER: [f32; 3] = [1.0, 0.965, 0.875];
const OUTER: [f32; 3] = [1.0, 0.80, 0.58];
const HALO: [f32; 3] = [1.0, 0.66, 0.36];
const GHOST: [f32; 3] = [1.0, 0.80, 0.58];

struct Sdf {
    cx: f32,
    cy: f32,
    hx: f32,
    hy: f32,
    r: f32,
    kind: ShapeKind,
    strength: f32,
}

#[inline]
fn smin(a: f32, b: f32, k: f32) -> f32 {
    if k <= 0.0 {
        return a.min(b);
    }
    let h = (k - (a - b).abs()).max(0.0) / k;
    a.min(b) - h * h * k * 0.25
}

struct Field {
    /// Distance to the union of real windows, the dragged one included.
    hard: f32,
    /// Distance to the dragged window.
    held: f32,
    /// Distance to the smooth union of everything.
    smooth: f32,
    /// Distance to the nearest ghost.
    ghost: f32,
}

const MAX_SHAPES: usize = 24;

/// Classifies a tile and works out which shapes are close enough to matter
/// inside it, so the per-pixel loop only looks at those.
struct Evaluator<'a> {
    shapes: &'a [Sdf],
    k: f32,
    soft: f32,
    /// False when every shape is at full strength, the common case.
    weighted: bool,
    active: [usize; MAX_SHAPES],
    count: usize,
}

impl<'a> Evaluator<'a> {
    fn new(shapes: &'a [Sdf], k: f32, soft: f32) -> Self {
        let weighted = shapes.iter().any(|s| s.strength < 0.999);
        Self {
            shapes,
            k,
            soft,
            weighted,
            active: [0; MAX_SHAPES],
            count: 0,
        }
    }

    /// Evaluate at a tile's centre using every shape, and remember which
    /// shapes can influence any pixel within `half_diag` of that centre.
    fn begin_tile(&mut self, x: f32, y: f32, half_diag: f32) -> Field {
        let mut dists = [0f32; MAX_SHAPES];
        let mut nearest = f32::MAX;
        for (i, s) in self.shapes.iter().enumerate() {
            let qx = (x - s.cx).abs() - s.hx + s.r;
            let qy = (y - s.cy).abs() - s.hy + s.r;
            let d = if qx > 0.0 && qy > 0.0 {
                (qx * qx + qy * qy).sqrt() - s.r
            } else {
                qx.max(qy) - s.r
            };
            dists[i] = d;
            nearest = nearest.min(d);
        }
        // A shape matters if it can take part in the smooth union here, or if
        // any pixel of the tile might lie inside it. When strengths differ the
        // falloff of the weighting reaches further, so keep more.
        let reach = self.k + 2.0 * half_diag + if self.weighted { 4.0 * self.soft } else { 0.0 };
        self.count = 0;
        for (i, &d) in dists.iter().enumerate().take(self.shapes.len()) {
            if d < nearest + reach || d < half_diag + 1.0 {
                self.active[self.count] = i;
                self.count += 1;
            }
        }
        // The field at the centre itself, from every shape.
        let mut f = Field { hard: f32::MAX, held: f32::MAX, smooth: f32::MAX, ghost: f32::MAX };
        for (i, s) in self.shapes.iter().enumerate() {
            let d = dists[i];
            match s.kind {
                ShapeKind::Solid => f.hard = f.hard.min(d),
                ShapeKind::Held => {
                    f.hard = f.hard.min(d);
                    f.held = f.held.min(d);
                }
                ShapeKind::Ghost => f.ghost = f.ghost.min(d),
            }
            f.smooth = if i == 0 { d } else { smin(f.smooth, d, self.k) };
        }
        f
    }
}

/// Everything the scene could touch, in desktop units.
pub fn bounds(scene: &GlowScene) -> Option<Rect> {
    let s = scene.scale as f32;
    let reach = (BORDER * s + GLOW_SIGMA * s * 3.1) as f64 + scene.blend * 0.25 + 2.0;
    let mut it = scene.shapes.iter().map(|sh| sh.rect.inflate(reach));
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
    shapes: Vec<Sdf>,
    k: f32,
    scale: f32,
    intensity: f32,
    ppu: f32,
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
        if let Some(c) = clip {
            b = b.intersect(c)?;
        }
        let mut ppu = px_per_unit.max(0.25);
        if b.w * b.h * ppu * ppu > MAX_PIXELS {
            ppu = (MAX_PIXELS / (b.w * b.h)).sqrt();
        }
        let width = (b.w * ppu).ceil() as usize;
        let height = (b.h * ppu).ceil() as usize;
        if width == 0 || height == 0 {
            return None;
        }
        let mut shapes: Vec<Sdf> = scene
            .shapes
            .iter()
            .filter(|sh| sh.rect.w > 0.0 && sh.rect.h > 0.0)
            .map(|sh| {
                let hx = (sh.rect.w / 2.0) as f32;
                let hy = (sh.rect.h / 2.0) as f32;
                Sdf {
                    cx: (sh.rect.x - b.x) as f32 + hx,
                    cy: (sh.rect.y - b.y) as f32 + hy,
                    hx,
                    hy,
                    r: (scene.radius as f32).min(hx).min(hy),
                    kind: sh.kind,
                    strength: sh.strength.clamp(0.0, 1.0) as f32,
                }
            })
            .collect();
        if shapes.is_empty() {
            return None;
        }
        shapes.truncate(MAX_SHAPES);
        Some(Plan {
            origin: Point::new(b.x, b.y),
            size: (b.w, b.h),
            width,
            height,
            shapes,
            k: scene.blend as f32,
            scale: scene.scale as f32,
            intensity: scene.intensity.clamp(0.0, 1.0) as f32,
            ppu: ppu as f32,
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
        let border = BORDER * s;
        let sigma = GLOW_SIGMA * s;
        let inv = 1.0 / self.ppu;

        // Halo falloff, looked up instead of calling exp() per pixel.
        let mut halo_lut = [0f32; 257];
        for (i, v) in halo_lut.iter_mut().enumerate() {
            let gx = i as f32 / 256.0 * 3.1;
            *v = GLOW_ALPHA * (-0.5 * gx * gx).exp();
        }
        halo_lut[256] = 0.0;

        let (width, height) = (self.width, self.height);
        let row_bytes = width * 4;
        let ctx = Ctx {
            shapes: &self.shapes,
            k: self.k,
            soft: self.k * 0.5 + 4.0 * s,
            border,
            sigma,
            cut: sigma * 3.1,
            intensity: self.intensity,
            ppu: self.ppu,
            inv,
            half_diag: (TILE as f32 * 0.7072 + 1.0) * inv,
            halo_lut: &halo_lut,
            ghost_edge: GHOST_EDGE * s,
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

struct Ctx<'a> {
    shapes: &'a [Sdf],
    k: f32,
    soft: f32,
    border: f32,
    sigma: f32,
    cut: f32,
    intensity: f32,
    ppu: f32,
    inv: f32,
    half_diag: f32,
    halo_lut: &'a [f32; 257],
    ghost_edge: f32,
    width: usize,
}

#[inline]
fn put(out: &mut [u8], o: usize, rgb: [f32; 3], a: f32) {
    out[o] = (rgb[2] * 255.0 + 0.5).min(255.0) as u8;
    out[o + 1] = (rgb[1] * 255.0 + 0.5).min(255.0) as u8;
    out[o + 2] = (rgb[0] * 255.0 + 0.5).min(255.0) as u8;
    out[o + 3] = (a * 255.0 + 0.5).min(255.0) as u8;
}

impl Ctx<'_> {
    /// Draw rows `y0..y1` into `out`, whose first byte is the start of row `y0`.
    fn render_band(&self, out: &mut [u8], y0: usize, y1: usize) {
        let mut ev = Evaluator::new(self.shapes, self.k, self.soft);
        let width = self.width;
        for ty in (y0..y1).step_by(TILE) {
            let y_end = (ty + TILE).min(y1);
            for tx in (0..width).step_by(TILE) {
                let cx = (tx as f32 + TILE as f32 * 0.5) * self.inv;
                let cy = (ty as f32 + TILE as f32 * 0.5) * self.inv;
                let f = ev.begin_tile(cx, cy, self.half_diag);
                let hd = self.half_diag;
                // Out of reach of everything.
                if f.smooth - hd > self.border + self.cut {
                    continue;
                }
                // Inside the dragged window, or inside another window with no
                // ghost over it: nothing to draw.
                if f.held < -hd || (f.hard < -hd && f.ghost > hd) {
                    continue;
                }
                let x_end = (tx + TILE).min(width);
                // Well inside a ghost and clear of the dragged window: one
                // flat tint, whatever is underneath.
                if f.ghost < -(hd + self.ghost_edge + 1.0) && f.held > hd && !ev.weighted {
                    let a = GHOST_ALPHA * self.intensity;
                    let rgb = [GHOST[0] * a, GHOST[1] * a, GHOST[2] * a];
                    for py in ty..y_end {
                        let row = (py - y0) * width * 4;
                        for px in tx..x_end {
                            put(out, row + px * 4, rgb, a);
                        }
                    }
                    continue;
                }
                // Entirely inside a liquid bridge: one flat fill.
                if f.hard > hd && f.ghost > hd && f.smooth < -hd && !ev.weighted {
                    let a = self.intensity;
                    let rgb = [INNER[0] * a, INNER[1] * a, INNER[2] * a];
                    for py in ty..y_end {
                        let row = (py - y0) * width * 4;
                        for px in tx..x_end {
                            put(out, row + px * 4, rgb, a);
                        }
                    }
                    continue;
                }
                // General case, a row of the tile at a time. The distance
                // loops are written over fixed-size arrays so the compiler
                // can turn them into SIMD.
                let mut xs = [0f32; TILE];
                for (i, x) in xs.iter_mut().enumerate() {
                    *x = ((tx + i) as f32 + 0.5) * self.inv;
                }
                let n = x_end - tx;
                for py in ty..y_end {
                    let y = (py as f32 + 0.5) * self.inv;
                    let mut hard = [f32::MAX; TILE];
                    let mut held = [f32::MAX; TILE];
                    let mut ghost = [f32::MAX; TILE];
                    let mut smooth = [f32::MAX; TILE];
                    let mut dists = [[0f32; TILE]; MAX_SHAPES];
                    for a in 0..ev.count {
                        let s = &self.shapes[ev.active[a]];
                        let qy = (y - s.cy).abs() - s.hy + s.r;
                        let ay = qy.max(0.0);
                        let ay2 = ay * ay;
                        let d = &mut dists[a];
                        for i in 0..TILE {
                            let qx = (xs[i] - s.cx).abs() - s.hx + s.r;
                            let ax = qx.max(0.0);
                            d[i] = (ax * ax + ay2).sqrt() + qx.max(qy).min(0.0) - s.r;
                        }
                        let target = if s.kind == ShapeKind::Ghost { &mut ghost } else { &mut hard };
                        for i in 0..TILE {
                            target[i] = target[i].min(d[i]);
                        }
                        if s.kind == ShapeKind::Held {
                            for i in 0..TILE {
                                held[i] = held[i].min(d[i]);
                            }
                        }
                        if a == 0 {
                            smooth = *d;
                        } else {
                            for i in 0..TILE {
                                smooth[i] = smin(smooth[i], d[i], self.k);
                            }
                        }
                    }
                    let row = (py - y0) * width * 4;
                    for i in 0..n {
                        // 1 outside every real window / outside the dragged one.
                        let outside = (hard[i] * self.ppu + 0.5).clamp(0.0, 1.0);
                        let unheld = (held[i] * self.ppu + 0.5).clamp(0.0, 1.0);
                        let in_ghost = (-ghost[i] * self.ppu + 0.5).clamp(0.0, 1.0) * unheld;
                        if outside <= 0.0 && in_ghost <= 0.0 {
                            continue;
                        }
                        let sm = smooth[i];
                        let band = ((self.border - sm) * self.ppu + 0.5).clamp(0.0, 1.0);
                        // Halo beyond the outline.
                        let gx = (sm - self.border).max(0.0) / self.sigma;
                        let halo_a = self.halo_lut[((gx * (256.0 / 3.1)) as usize).min(256)];
                        let halo_w = (1.0 - band) * halo_a;

                        let strength = if ev.weighted {
                            // Blend each shape's strength by how close it is
                            // to being the nearest one.
                            let nearest = hard[i].min(ghost[i]);
                            let mut num = 0.0;
                            let mut den = 0.0;
                            for a in 0..ev.count {
                                let u = (dists[a][i] - nearest) / self.soft;
                                let w = 1.0 / (1.0 + u * u * 4.0);
                                num += w * self.shapes[ev.active[a]].strength;
                                den += w;
                            }
                            num / den
                        } else {
                            1.0
                        };

                        // Liquid (outline, bridges, halo) lives outside every
                        // window and gives way inside a ghost.
                        let liquid_w = outside * (1.0 - in_ghost);
                        // A ghost is a light tint with a fine bright edge.
                        let edge = ((ghost[i] + self.ghost_edge) * self.ppu + 0.5).clamp(0.0, 1.0);
                        let edge_a = GHOST_EDGE_ALPHA * edge * in_ghost;
                        let tint_a = GHOST_ALPHA * (1.0 - edge) * in_ghost;

                        let gain = self.intensity * strength;
                        let a = ((band + halo_w) * liquid_w + edge_a + tint_a) * gain;
                        if a <= 0.002 {
                            continue;
                        }
                        let t = (sm / self.border).clamp(0.0, 1.0);
                        let mut rgb = [0f32; 3];
                        for c in 0..3 {
                            let liquid = INNER[c] + (OUTER[c] - INNER[c]) * t;
                            rgb[c] = ((liquid * band + HALO[c] * halo_w) * liquid_w
                                + INNER[c] * edge_a
                                + GHOST[c] * tint_a)
                                * gain;
                        }
                        put(out, row + (tx + i) * 4, rgb, a);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(shapes: Vec<Shape>, blend: f64) -> GlowScene {
        GlowScene { shapes, blend, intensity: 1.0, radius: 10.0, scale: 1.0 }
    }

    fn solid(x: f64, y: f64, w: f64, h: f64) -> Shape {
        Shape { rect: Rect::new(x, y, w, h), kind: ShapeKind::Solid, strength: 1.0 }
    }

    fn alpha_at(f: &Frame, x: f64, y: f64) -> u8 {
        let px = (x - f.origin.x) as usize;
        let py = (y - f.origin.y) as usize;
        f.pixels[(py * f.width + px) * 4 + 3]
    }

    #[test]
    fn window_interiors_stay_clear() {
        let f = render(&scene(vec![solid(100.0, 100.0, 400.0, 300.0)], 30.0), 1.0, None).unwrap();
        assert_eq!(alpha_at(&f, 300.0, 250.0), 0);
        assert_eq!(alpha_at(&f, 104.0, 250.0), 0);
        // Just outside the edge is the opaque outline, further out the halo fades.
        assert!(alpha_at(&f, 98.0, 250.0) > 240);
        let near = alpha_at(&f, 90.0, 250.0);
        let far = alpha_at(&f, 70.0, 250.0);
        assert!(near > far && far < 40, "{near} {far}");
    }

    #[test]
    fn close_windows_bridge_and_distant_ones_do_not() {
        // 20 units apart: the middle of the gap fills in.
        let near = scene(vec![solid(0.0, 0.0, 300.0, 300.0), solid(320.0, 0.0, 300.0, 300.0)], 40.0);
        let f = render(&near, 1.0, None).unwrap();
        assert!(alpha_at(&f, 310.0, 150.0) > 240);
        // 90 units apart: only halo, if anything, in the middle.
        let far = scene(vec![solid(0.0, 0.0, 300.0, 300.0), solid(390.0, 0.0, 300.0, 300.0)], 40.0);
        let f = render(&far, 1.0, None).unwrap();
        assert!(alpha_at(&f, 345.0, 150.0) < 40);
    }

    #[test]
    fn ghosts_are_tinted_not_filled() {
        let ghost = Shape { rect: Rect::new(320.0, 0.0, 200.0, 300.0), kind: ShapeKind::Ghost, strength: 1.0 };
        let f = render(&scene(vec![solid(0.0, 0.0, 300.0, 300.0), ghost], 30.0), 1.0, None).unwrap();
        let a = alpha_at(&f, 420.0, 150.0);
        assert!(a > 30 && a < 90, "{a}");
    }

    #[test]
    fn a_ghost_shows_over_a_window_but_never_over_the_dragged_one() {
        // The ghost covers the lower half of a window that is about to shrink,
        // and the dragged window overlaps part of that ghost.
        let ghost = Shape { rect: Rect::new(0.0, 150.0, 300.0, 150.0), kind: ShapeKind::Ghost, strength: 1.0 };
        let held = Shape { rect: Rect::new(200.0, 250.0, 300.0, 200.0), kind: ShapeKind::Held, strength: 1.0 };
        let f = render(&scene(vec![solid(0.0, 0.0, 300.0, 300.0), held, ghost], 30.0), 1.0, None).unwrap();
        // Upper half of the window: untouched.
        assert_eq!(alpha_at(&f, 100.0, 60.0), 0);
        // Lower half, under the ghost: tinted.
        let a = alpha_at(&f, 100.0, 220.0);
        assert!(a > 30 && a < 90, "{a}");
        // The ghost's edge is a bright line.
        assert!(alpha_at(&f, 100.0, 151.0) > 150);
        // Where the dragged window overlaps the ghost: nothing.
        assert_eq!(alpha_at(&f, 250.0, 280.0), 0);
        assert_eq!(alpha_at(&f, 400.0, 400.0), 0);
    }

    #[test]
    fn output_is_premultiplied() {
        let f = render(&scene(vec![solid(0.0, 0.0, 200.0, 200.0)], 30.0), 1.0, None).unwrap();
        for p in f.pixels.chunks_exact(4) {
            assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
        }
    }

    #[test]
    fn empty_or_invisible_scenes_render_nothing() {
        assert!(render(&scene(vec![], 30.0), 1.0, None).is_none());
        let mut s = scene(vec![solid(0.0, 0.0, 200.0, 200.0)], 30.0);
        s.intensity = 0.0;
        assert!(render(&s, 1.0, None).is_none());
    }
}

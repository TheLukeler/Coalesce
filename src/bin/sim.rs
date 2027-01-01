//! Offline simulator: replays a scripted set of drags through the real engine
//! and the real outline renderer against pretend windows, and writes PNG
//! frames. It exists so the behaviour and the look can be checked on a
//! machine that has neither macOS nor Windows.
//!
//!   cargo run --release --features sim --bin coalesce-sim -- out_dir [scale]
//!
//! Everything the engine asks for (moving the other windows, redrawing the
//! glass) is shown one frame late, because that is about how far behind the
//! real thing runs: the window in hand is moved by the operating system at
//! once, and everything else follows.
//!
//! Environment, for tuning the look:
//!   COALESCE_SIM_BG=file.png     use this picture as the wallpaper
//!   COALESCE_SIM_ONLY=90,200-260 only write these frames
//!   COALESCE_SIM_SCENE=merge     hold a window over the title bar of one that
//!                                fills the screen, then click the seam
//!   COALESCE_SIM_LAG=0           show everything at once instead
//!   COALESCE_SIM_FPS=240         frames per second of the script (60);
//!                                played back at 60 this is slow motion

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use coalesce::engine::{Command, Desktop, Engine, EngineConfig, Mods};
use coalesce::geom::{Point, Rect};
use coalesce::glow::{self, Frame, GlowScene, Link, Shape, ShapeKind};
use coalesce::layout::WinId;
use coalesce::snap::WindowInfo;

const W: usize = 1600;
const H: usize = 1000;
/// Frames per second unless COALESCE_SIM_FPS says otherwise.
const FPS: f64 = 60.0;

struct Win {
    id: WinId,
    rect: Rect,
    body: [f32; 3],
    bar: [f32; 3],
    dark: bool,
    minimized: bool,
}

/// One picture of glass, as the platform would hold it.
struct Layer {
    scene: GlowScene,
    above: Vec<WinId>,
    frame: Option<Frame>,
}

struct Desk {
    wins: RefCell<Vec<Win>>,
    layers: RefCell<HashMap<u32, Layer>>,
    cursor: std::cell::Cell<Point>,
    scale: f64,
    /// (renders, moves without a render, total milliseconds)
    drawn: RefCell<(usize, usize, Vec<f64>)>,
}

impl Desk {
    fn rect(&self, id: WinId) -> Rect {
        self.wins.borrow().iter().find(|w| w.id == id).unwrap().rect
    }
    fn set(&self, id: WinId, rect: Rect) {
        self.wins.borrow_mut().iter_mut().find(|w| w.id == id).unwrap().rect = rect;
    }
    fn to_front(&self, id: WinId) {
        let mut wins = self.wins.borrow_mut();
        let i = wins.iter().position(|w| w.id == id).unwrap();
        let w = wins.remove(i);
        wins.insert(0, w);
    }
    fn apply(&self, cmds: &[Command]) {
        for c in cmds {
            match c {
                Command::SetFrame { id, rect, .. } | Command::Unmaximize { id, rect } => self.set(*id, *rect),
                Command::Glass { layer, scene: None, .. } => {
                    self.layers.borrow_mut().remove(layer);
                }
                Command::Glass { layer, scene: Some(scene), above } => {
                    let mut layers = self.layers.borrow_mut();
                    let old = layers.remove(layer);
                    // The same picture somewhere else is moved, not redrawn,
                    // exactly as the real overlays do it.
                    let moved = old.and_then(|o| {
                        let (dx, dy) = o.scene.moved_to(scene)?;
                        let mut f = o.frame?;
                        f.origin = Point::new(f.origin.x + dx, f.origin.y + dy);
                        Some(f)
                    });
                    let frame = match moved {
                        Some(f) => {
                            self.drawn.borrow_mut().1 += 1;
                            Some(f)
                        }
                        None => {
                            let started = std::time::Instant::now();
                            let f = glow::render(scene, 1.0, None);
                            let mut d = self.drawn.borrow_mut();
                            d.0 += 1;
                            d.2.push(started.elapsed().as_secs_f64() * 1000.0);
                            f
                        }
                    };
                    layers.insert(*layer, Layer { scene: scene.clone(), above: above.clone(), frame });
                }
                Command::Minimize(id) => {
                    self.wins.borrow_mut().iter_mut().find(|w| w.id == *id).unwrap().minimized = true
                }
                Command::Restore(id) => {
                    self.wins.borrow_mut().iter_mut().find(|w| w.id == *id).unwrap().minimized = false
                }
                Command::Raise { ids, leader } => {
                    let mut wins = self.wins.borrow_mut();
                    let mut front: Vec<Win> = Vec::new();
                    for id in std::iter::once(leader).chain(ids.iter()) {
                        if let Some(i) = wins.iter().position(|w| w.id == *id) {
                            front.push(wins.remove(i));
                        }
                    }
                    front.append(&mut wins);
                    *wins = front;
                }
            }
        }
    }
}

impl Desktop for Desk {
    fn windows(&self) -> Vec<WindowInfo> {
        self.wins
            .borrow()
            .iter()
            .filter(|w| !w.minimized)
            .map(|w| WindowInfo { id: w.id, rect: w.rect })
            .collect()
    }
    fn can_manage(&self, _id: WinId) -> bool {
        true
    }
    fn cursor(&self) -> Option<Point> {
        Some(self.cursor.get())
    }
    fn work_area(&self, _near: &Rect) -> Rect {
        Rect::new(0.0, 28.0 * self.scale, W as f64, H as f64 - 28.0 * self.scale)
    }
    fn scale(&self, _near: &Rect) -> f64 {
        self.scale
    }
}

struct Canvas {
    px: Vec<f32>,
}

fn sd_round_rect(x: f32, y: f32, r: &Rect, rad: f32) -> f32 {
    let hx = r.w as f32 / 2.0;
    let hy = r.h as f32 / 2.0;
    let qx = (x - (r.x as f32 + hx)).abs() - hx + rad;
    let qy = (y - (r.y as f32 + hy)).abs() - hy + rad;
    (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - rad
}

impl Canvas {
    /// A picture stretched over the whole canvas, for comparing against
    /// reference footage. Returns nothing if it cannot be read.
    fn from_png(path: &str) -> Option<Self> {
        let decoder = png::Decoder::new(std::io::BufReader::new(File::open(path).ok()?));
        let mut reader = decoder.read_info().ok()?;
        let mut buf = vec![0u8; reader.output_buffer_size()?];
        let info = reader.next_frame(&mut buf).ok()?;
        let step = match info.color_type {
            png::ColorType::Rgb => 3,
            png::ColorType::Rgba => 4,
            _ => return None,
        };
        let (iw, ih) = (info.width as usize, info.height as usize);
        let mut px = vec![0f32; W * H * 3];
        for y in 0..H {
            for x in 0..W {
                let o = ((y * ih / H) * iw + x * iw / W) * step;
                for c in 0..3 {
                    px[(y * W + x) * 3 + c] = buf[o + c] as f32 / 255.0;
                }
            }
        }
        Some(Self { px })
    }

    fn background() -> Self {
        if let Some(bg) = std::env::var("COALESCE_SIM_BG").ok().and_then(|p| Self::from_png(&p)) {
            return bg;
        }
        // A warm wallpaper in the spirit of the reference video.
        let mut px = vec![0f32; W * H * 3];
        for y in 0..H {
            for x in 0..W {
                let u = x as f32 / W as f32;
                let v = y as f32 / H as f32;
                let swirl = ((u * 3.1 + v * 2.2).sin() * 0.5 + 0.5) * 0.35;
                let blue = ((u - 0.95).powi(2) + (v - 0.05).powi(2)).sqrt();
                let blue = (1.0 - blue * 2.2).clamp(0.0, 1.0);
                let r = 0.93 - 0.20 * v + 0.05 * swirl;
                let g = 0.62 - 0.22 * v + 0.22 * swirl;
                let b = 0.22 + 0.10 * swirl;
                let o = (y * W + x) * 3;
                px[o] = r * (1.0 - blue) + 0.36 * blue;
                px[o + 1] = g * (1.0 - blue) + 0.58 * blue;
                px[o + 2] = b * (1.0 - blue) + 0.86 * blue;
            }
        }
        Self { px }
    }

    fn blend(&mut self, x: usize, y: usize, c: [f32; 3], a: f32) {
        let o = (y * W + x) * 3;
        for i in 0..3 {
            self.px[o + i] = self.px[o + i] * (1.0 - a) + c[i] * a;
        }
    }

    fn window(&mut self, w: &Win, s: f32) {
        let rad = 10.0 * s;
        let m = 40.0 * s;
        let x0 = (w.rect.x as f32 - m).floor().max(0.0) as usize;
        let y0 = (w.rect.y as f32 - m).floor().max(0.0) as usize;
        let x1 = ((w.rect.right() as f32 + m).ceil() as usize).min(W);
        let y1 = ((w.rect.bottom() as f32 + m * 1.4).ceil() as usize).min(H);
        let bar_h = 30.0 * s;
        for y in y0..y1 {
            for x in x0..x1 {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let d = sd_round_rect(fx, fy, &w.rect, rad);
                if d > 0.5 {
                    // Soft drop shadow, offset downward.
                    let ds = sd_round_rect(fx, fy - 8.0 * s, &w.rect, rad);
                    let a = 0.30 * (-(ds.max(0.0) / (13.0 * s)).powi(2)).exp();
                    if a > 0.004 {
                        self.blend(x, y, [0.0, 0.0, 0.0], a);
                    }
                    continue;
                }
                let cover = (0.5 - d).clamp(0.0, 1.0);
                let local_y = fy - w.rect.y as f32;
                let local_x = fx - w.rect.x as f32;
                let mut c = if local_y < bar_h { w.bar } else { w.body };
                if local_y < bar_h {
                    // Traffic lights.
                    for (i, col) in [[1.0, 0.37, 0.34], [1.0, 0.74, 0.18], [0.16, 0.78, 0.25]].iter().enumerate() {
                        let cx = (16.0 + 18.0 * i as f32) * s;
                        let dd = ((local_x - cx).powi(2) + (local_y - bar_h / 2.0).powi(2)).sqrt();
                        if dd < 5.5 * s {
                            c = *col;
                        }
                    }
                } else {
                    // Suggest some content with grey bars.
                    let row = ((local_y - bar_h - 26.0 * s) / (22.0 * s)).floor();
                    let in_row = (local_y - bar_h - 26.0 * s) - row * 22.0 * s;
                    let len = 0.45 + 0.4 * ((row * 1.7).sin() * 0.5 + 0.5);
                    if (0.0..9.0).contains(&row)
                        && in_row > 0.0
                        && in_row < 8.0 * s
                        && local_x > 26.0 * s
                        && local_x < (w.rect.w as f32 - 26.0 * s) * len + 26.0 * s
                    {
                        let ink = if w.dark { 0.30 } else { 0.86 };
                        c = [ink, ink, ink + 0.01];
                    }
                }
                self.blend(x, y, c, cover);
            }
        }
    }

    /// Composite the overlay exactly as the OS would: premultiplied "over".
    fn overlay(&mut self, f: &Frame) {
        let sx = f.width as f64 / f.size.0;
        let sy = f.height as f64 / f.size.1;
        let x0 = f.origin.x.max(0.0) as usize;
        let y0 = f.origin.y.max(0.0) as usize;
        let x1 = ((f.origin.x + f.size.0).max(0.0) as usize).min(W);
        let y1 = ((f.origin.y + f.size.1).max(0.0) as usize).min(H);
        for y in y0..y1 {
            let fy = (((y as f64 + 0.5 - f.origin.y) * sy) as usize).min(f.height - 1);
            for x in x0..x1 {
                let fx = (((x as f64 + 0.5 - f.origin.x) * sx) as usize).min(f.width - 1);
                let p = &f.pixels[(fy * f.width + fx) * 4..][..4];
                let a = p[3] as f32 / 255.0;
                if a == 0.0 {
                    continue;
                }
                let o = (y * W + x) * 3;
                self.px[o] = self.px[o] * (1.0 - a) + p[2] as f32 / 255.0;
                self.px[o + 1] = self.px[o + 1] * (1.0 - a) + p[1] as f32 / 255.0;
                self.px[o + 2] = self.px[o + 2] * (1.0 - a) + p[0] as f32 / 255.0;
            }
        }
    }

    fn cursor(&mut self, p: Point, s: f32, held: bool) {
        let r = if held { 7.0 } else { 6.0 } * s;
        let x0 = (p.x as f32 - r - 2.0).max(0.0) as usize;
        let y0 = (p.y as f32 - r - 2.0).max(0.0) as usize;
        for y in y0..((p.y as f32 + r + 2.0) as usize).min(H) {
            for x in x0..((p.x as f32 + r + 2.0) as usize).min(W) {
                let d = ((x as f32 + 0.5 - p.x as f32).powi(2) + (y as f32 + 0.5 - p.y as f32).powi(2)).sqrt();
                let ring = (r - d).clamp(0.0, 1.0);
                let core = (r - 1.6 * s - d).clamp(0.0, 1.0);
                self.blend(x, y, [1.0, 1.0, 1.0], ring * 0.95);
                self.blend(x, y, if held { [0.15, 0.15, 0.17] } else { [0.05, 0.05, 0.06] }, core);
            }
        }
    }

    fn save(&self, path: &Path) {
        let file = BufWriter::new(File::create(path).expect("create frame"));
        let mut enc = png::Encoder::new(file, W as u32, H as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc.write_header().expect("png header");
        let bytes: Vec<u8> = self.px.iter().map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8).collect();
        writer.write_image_data(&bytes).expect("png data");
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Move,
    /// Drag the right edge of the window.
    ResizeRight,
    /// Press and let go in the gap on the right of the window.
    ClickSeam,
}

/// One drag, from pressing the mouse to letting go. `path` is where the
/// window has got to at each fraction of the way through: (fraction, dx, dy).
struct Beat {
    start: f64,
    end: f64,
    id: WinId,
    kind: Kind,
    path: &'static [(f64, f64, f64)],
    mods: Mods,
}

fn smooth(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Offset along a path at fraction `u`, easing in and out of every leg.
fn along(path: &[(f64, f64, f64)], u: f64) -> (f64, f64) {
    let mut from = (0.0, 0.0, 0.0);
    for &to in path {
        if u <= to.0 {
            let k = smooth((u - from.0) / (to.0 - from.0).max(1e-9));
            return (from.1 + (to.1 - from.1) * k, from.2 + (to.2 - from.2) * k);
        }
        from = to;
    }
    (from.1, from.2)
}

fn grab_point(kind: Kind, r: &Rect, s: f64) -> Point {
    match kind {
        Kind::Move => Point::new(r.x + r.w * 0.5, r.y + 15.0 * s),
        Kind::ResizeRight => Point::new(r.right() + 2.0, r.y + r.h * 0.45),
        Kind::ClickSeam => Point::new(r.right() + 6.0 * s, r.y + r.h * 0.45),
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let out = args.next().unwrap_or_else(|| "sim-out".into());
    if out == "--bench" {
        return bench(args.next().and_then(|s| s.parse().ok()).unwrap_or(1.0));
    }
    if out == "--icons" {
        return icons(&args.next().unwrap_or_else(|| "assets/icon".into()));
    }
    let scale: f64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1.0);
    std::fs::create_dir_all(&out).expect("output dir");
    let s = scale;
    // Single frames and ranges of them: "90,200-260".
    let only: Option<Vec<(usize, usize)>> = std::env::var("COALESCE_SIM_ONLY").ok().map(|v| {
        v.split(',')
            .filter_map(|part| {
                let (a, b) = part.trim().split_once('-').unwrap_or((part.trim(), part.trim()));
                Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
            })
            .collect()
    });
    let lag = std::env::var("COALESCE_SIM_LAG").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(1);
    let fps = std::env::var("COALESCE_SIM_FPS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|f| *f >= 1.0)
        .unwrap_or(FPS);

    let dark = |id, rect| Win { id, rect, body: [0.12, 0.12, 0.13], bar: [0.16, 0.16, 0.17], dark: true, minimized: false };
    let merge_scene = std::env::var("COALESCE_SIM_SCENE").is_ok_and(|v| v == "merge");
    let light = |id, rect| Win { id, rect, body: [1.0, 1.0, 1.0], bar: [0.90, 0.91, 0.93], dark: false, minimized: false };
    let desk = Desk {
        cursor: std::cell::Cell::new(Point::new(900.0, 520.0)),
        scale,
        layers: RefCell::new(HashMap::new()),
        drawn: RefCell::new((0, 0, Vec::new())),
        wins: RefCell::new(if merge_scene { vec![
            dark(2, Rect::new(560.0, 420.0, 760.0, 460.0)),
            light(1, Rect::new(0.0, 28.0 * s, W as f64, H as f64 - 28.0 * s)),
        ] } else { vec![
            dark(2, Rect::new(1090.0, 170.0, 300.0, 250.0)),
            Win { id: 3, rect: Rect::new(1236.0, 734.0, 300.0, 240.0), body: [0.97, 0.95, 0.99], bar: [0.14, 0.14, 0.15], dark: false, minimized: false },
            Win { id: 1, rect: Rect::new(110.0, 110.0, 700.0, 560.0), body: [1.0, 1.0, 1.0], bar: [0.90, 0.91, 0.93], dark: false, minimized: false },
        ] }),
    };
    let mut engine = Engine::new(EngineConfig::default());
    let none = Mods::default();
    let alt = Mods { detach: true, bypass: false };
    let merging = [
        Beat { start: 0.4, end: 3.2, id: 2, kind: Kind::Move, path: &[(0.35, -80.0, -389.0), (1.0, -74.0, -391.0)], mods: none },
        Beat { start: 4.6, end: 5.4, id: 1, kind: Kind::ResizeRight, path: &[(1.0, 120.0, 0.0)], mods: none },
        Beat { start: 6.4, end: 6.5, id: 1, kind: Kind::ClickSeam, path: &[(1.0, 0.0, 0.0)], mods: none },
    ];
    let snapping = [
        // Notes drifts toward the browser's right edge, hesitates while the
        // two edges swell, comes close enough to join, and is let go.
        Beat {
            start: 0.6,
            end: 3.9,
            id: 2,
            kind: Kind::Move,
            path: &[(0.30, -206.0, -20.0), (0.46, -214.0, -22.0), (0.62, -234.0, -24.0), (0.74, -238.0, -24.0), (0.88, -252.0, -24.0), (1.0, -252.0, -24.0)],
            mods: none,
        },
        // Photos slides in under Notes, then up to join.
        Beat {
            start: 5.0,
            end: 7.9,
            id: 3,
            kind: Kind::Move,
            path: &[(0.46, -384.0, 2.0), (0.60, -392.0, 0.0), (0.80, -396.0, -36.0), (1.0, -396.0, -36.0)],
            mods: none,
        },
        // Drag the seam between the browser and the column.
        Beat { start: 9.0, end: 9.9, id: 1, kind: Kind::ResizeRight, path: &[(1.0, 110.0, 0.0)], mods: none },
        Beat { start: 10.0, end: 10.8, id: 1, kind: Kind::ResizeRight, path: &[(1.0, -70.0, 0.0)], mods: none },
        // Move the whole group, gently and then briskly.
        Beat { start: 11.6, end: 12.6, id: 1, kind: Kind::Move, path: &[(1.0, -50.0, 70.0)], mods: none },
        Beat { start: 12.9, end: 13.3, id: 1, kind: Kind::Move, path: &[(1.0, 40.0, -90.0)], mods: none },
        // Tug Photos a little way out with Alt/Option held and let go: the
        // liquid holds and it springs back.
        Beat {
            start: 14.2,
            end: 15.3,
            id: 3,
            kind: Kind::Move,
            path: &[(0.55, 46.0, 24.0), (1.0, 50.0, 26.0)],
            mods: alt,
        },
        // Then pull it right out: the liquid stretches thin and tears.
        Beat {
            start: 16.3,
            end: 18.6,
            id: 3,
            kind: Kind::Move,
            path: &[(0.24, 50.0, 26.0), (0.42, 62.0, 33.0), (1.0, 392.0, 86.0)],
            mods: alt,
        },
    ];
    let (beats, total): (&[Beat], f64) = if merge_scene { (&merging, 8.2) } else { (&snapping, 19.8) };

    let bg = Canvas::background();
    let mut active: Option<(usize, Rect, Point)> = None;
    let mut cursor = Point::new(900.0, 520.0);
    let mut waiting: std::collections::VecDeque<Vec<Command>> = std::collections::VecDeque::new();
    let frames = (total * fps).round() as usize;
    // The cursor eases toward its next drag at the same pace whatever the
    // frame rate.
    let ease = 1.0 - (1.0f64 - 0.09).powf(FPS / fps);

    for n in 0..frames {
        let t = n as f64 / fps;
        let mut cmds = Vec::new();

        if let Some((bi, from, grab)) = active {
            let b = &beats[bi];
            let (dx, dy) = along(b.path, (t - b.start) / (b.end - b.start));
            let rect = match b.kind {
                Kind::Move => from.translate(dx, dy).round(),
                Kind::ResizeRight => Rect::new(from.x, from.y, (from.w + dx).round(), from.h),
                Kind::ClickSeam => from,
            };
            cursor = Point::new(grab.x + dx, grab.y + dy);
            desk.cursor.set(cursor);
            if b.kind == Kind::ClickSeam {
                if t >= b.end {
                    if let Some(seam) = engine.seams().first().copied() {
                        cmds.extend(engine.break_seam(&seam, &desk, t));
                    }
                    active = None;
                }
            } else {
            desk.set(b.id, rect);
            if t >= b.end {
                cmds.extend(engine.drag_end(rect, cursor, b.mods, &desk, t));
                active = None;
            } else {
                cmds.extend(engine.drag_update(rect, b.mods, &desk, t));
            }
            }
        } else if let Some(bi) = beats.iter().position(|b| t >= b.start && t < b.end) {
            let b = &beats[bi];
            let from = desk.rect(b.id);
            let grab = grab_point(b.kind, &from, s);
            cursor = grab;
            if b.kind != Kind::ClickSeam {
                desk.to_front(b.id);
                cmds.extend(engine.window_focused(b.id, t));
                engine.drag_start(b.id, from, t);
            }
            active = Some((bi, from, grab));
        } else if let Some(next) = beats.iter().find(|b| b.start > t) {
            // Ease the cursor toward where the next drag will begin.
            let goal = grab_point(next.kind, &desk.rect(next.id), s);
            cursor = Point::new(cursor.x + (goal.x - cursor.x) * ease, cursor.y + (goal.y - cursor.y) * ease);
        }

        if engine.wants_ticks() {
            cmds.extend(engine.tick(&desk, t));
        }
        // What the engine asks for now takes effect `lag` frames from now.
        waiting.push_back(cmds);
        while waiting.len() > lag {
            desk.apply(&waiting.pop_front().unwrap());
        }

        if only.as_ref().is_some_and(|o| !o.iter().any(|(a, b)| (*a..=*b).contains(&n))) {
            continue;
        }
        let mut canvas = Canvas { px: bg.px.clone() };
        {
            // Back to front, each layer of glass directly above the highest
            // of the windows it belongs to.
            let wins = desk.wins.borrow();
            let layers = desk.layers.borrow();
            let front_of = |l: &Layer| {
                wins.iter().position(|w| !w.minimized && l.above.contains(&w.id)).unwrap_or(usize::MAX)
            };
            for (i, w) in wins.iter().enumerate().rev() {
                if w.minimized {
                    continue;
                }
                canvas.window(w, s as f32);
                let mut here: Vec<(&u32, &Layer)> = layers.iter().filter(|(_, l)| front_of(l) == i).collect();
                here.sort_by_key(|(id, _)| std::cmp::Reverse(**id));
                for (_, l) in here {
                    if let Some(f) = &l.frame {
                        canvas.overlay(f);
                    }
                }
            }
        }
        canvas.cursor(cursor, s as f32, active.is_some());
        canvas.save(&Path::new(&out).join(format!("f_{n:04}.png")));
    }

    let rects: HashMap<WinId, Rect> = desk.windows().into_iter().map(|w| (w.id, w.rect)).collect();
    let (renders, moves, mut times) = desk.drawn.take();
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let avg = times.iter().sum::<f64>() / times.len().max(1) as f64;
    let p95 = times.get(times.len() * 95 / 100).copied().unwrap_or(0.0);
    let worst = times.last().copied().unwrap_or(0.0);
    println!(
        "frames: {frames}, glass drawn {renders} times (avg {avg:.2} ms, p95 {p95:.2} ms, worst {worst:.2} ms), moved without drawing {moves} times"
    );
    println!("groups at the end: {}, layers of glass showing: {}", engine.groups().len(), desk.layers.borrow().len());
    for (id, r) in &rects {
        println!("window {id}: {r:?}");
    }
}

/// Time the glass renderer on fixed scenes: a settled three-window group,
/// a window joined to it by a bridge with a ghost showing, and the same with
/// the dragged window's glass half faded.
fn bench(ppu: f64) {
    let shape = |x: f64, y: f64, w: f64, h: f64, kind: ShapeKind, strength: f64| Shape {
        rect: Rect::new(x, y, w, h),
        kind,
        strength,
        band: if kind == ShapeKind::Ghost { 0.0 } else { 6.0 },
    };
    let group = vec![
        shape(100.0, 100.0, 800.0, 600.0, ShapeKind::Solid, 1.0),
        shape(912.0, 100.0, 300.0, 294.0, ShapeKind::Solid, 1.0),
        shape(912.0, 406.0, 300.0, 294.0, ShapeKind::Solid, 1.0),
    ];
    let mut approach = group.clone();
    approach.push(shape(1250.0, 180.0, 300.0, 250.0, ShapeKind::Held, 1.0));
    approach.push(shape(1224.0, 100.0, 300.0, 600.0, ShapeKind::Ghost, 1.0));
    let mut fast = approach.clone();
    fast[3].strength = 0.6;
    let link = Link { a: 1, b: 3, side: coalesce::geom::Side::Right, pull: 2.3, spread: 0.62 };
    for (name, shapes, links) in [
        ("settled group", group, vec![]),
        ("bridge + ghost", approach, vec![link]),
        ("bridge, fading", fast, vec![link]),
    ] {
        let scene = GlowScene { shapes, links, intensity: 1.0, radius: 10.0, scale: 1.0, still: false };
        let mut best = f64::MAX;
        let mut total = 0.0;
        let runs = 60;
        let mut size = (0, 0);
        for _ in 0..runs {
            let t = std::time::Instant::now();
            let f = glow::render(&scene, ppu, None).unwrap();
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            best = best.min(ms);
            total += ms;
            size = (f.width, f.height);
        }
        println!("{name:>18}: {}x{} px, avg {:.2} ms, best {best:.2} ms", size.0, size.1, total / runs as f64);
    }
}

fn save_rgba(path: &Path, size: usize, rgba: &[u8]) {
    let file = BufWriter::new(File::create(path).expect("create icon"));
    let mut enc = png::Encoder::new(file, size as u32, size as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().expect("png header");
    writer.write_image_data(rgba).expect("png data");
}

/// Write the app icon at every size the two platforms ask for.
fn icons(dir: &str) {
    std::fs::create_dir_all(dir).expect("icon dir");
    for size in [16usize, 24, 32, 48, 64, 128, 256, 512, 1024] {
        let rgba = coalesce::icon::app_icon(size);
        save_rgba(&Path::new(dir).join(format!("icon-{size}.png")), size, &rgba);
    }
    println!("icons written to {dir}");
}

//! Offline simulator: replays a scripted set of drags through the real engine
//! and the real outline renderer against pretend windows, and writes PNG
//! frames. It exists so the behaviour and the look can be checked on a
//! machine that has neither macOS nor Windows.
//!
//!   cargo run --release --features sim --bin coalesce-sim -- out_dir [scale]

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use coalesce::engine::{Command, Desktop, Engine, EngineConfig, Mods};
use coalesce::geom::{Point, Rect};
use coalesce::glow::{self, Frame, GlowScene};
use coalesce::layout::WinId;
use coalesce::snap::WindowInfo;

const W: usize = 1600;
const H: usize = 1000;
const FPS: f64 = 60.0;

struct Win {
    id: WinId,
    rect: Rect,
    body: [f32; 3],
    bar: [f32; 3],
    dark: bool,
    minimized: bool,
}

struct Desk {
    wins: RefCell<Vec<Win>>,
    scale: f64,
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
    fn apply(&self, cmds: &[Command], scene: &mut Option<GlowScene>) {
        for c in cmds {
            match c {
                Command::SetFrame { id, rect, .. } => self.set(*id, *rect),
                Command::Glow(s) => *scene = s.clone(),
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
    fn background() -> Self {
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
        let x1 = ((f.origin.x + f.size.0) as usize).min(W);
        let y1 = ((f.origin.y + f.size.1) as usize).min(H);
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

#[derive(Clone, Copy)]
enum Kind {
    Move,
    /// Drag the right edge of the window.
    ResizeRight,
}

struct Beat {
    start: f64,
    end: f64,
    id: WinId,
    kind: Kind,
    dx: f64,
    dy: f64,
    mods: Mods,
}

fn smooth(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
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

    let desk = Desk {
        scale,
        wins: RefCell::new(vec![
            Win { id: 2, rect: Rect::new(1090.0, 170.0, 300.0, 250.0), body: [0.12, 0.12, 0.13], bar: [0.16, 0.16, 0.17], dark: true, minimized: false },
            Win { id: 3, rect: Rect::new(1180.0, 640.0, 300.0, 250.0), body: [0.97, 0.95, 0.99], bar: [0.14, 0.14, 0.15], dark: false, minimized: false },
            Win { id: 1, rect: Rect::new(110.0, 110.0, 700.0, 560.0), body: [1.0, 1.0, 1.0], bar: [0.90, 0.91, 0.93], dark: false, minimized: false },
        ]),
    };
    let mut engine = Engine::new(EngineConfig::default());
    let none = Mods::default();
    let alt = Mods { detach: true, bypass: false };
    let beats = [
        // Notes glides over to the browser's right edge.
        Beat { start: 0.7, end: 2.3, id: 2, kind: Kind::Move, dx: -258.0, dy: -24.0, mods: none },
        // Photos comes up under Notes.
        Beat { start: 3.2, end: 4.8, id: 3, kind: Kind::Move, dx: -330.0, dy: 38.0, mods: none },
        // Drag the seam between the browser and the column.
        Beat { start: 5.7, end: 6.6, id: 1, kind: Kind::ResizeRight, dx: 110.0, dy: 0.0, mods: none },
        Beat { start: 6.7, end: 7.5, id: 1, kind: Kind::ResizeRight, dx: -70.0, dy: 0.0, mods: none },
        // Move the whole group.
        Beat { start: 8.2, end: 9.4, id: 1, kind: Kind::Move, dx: -40.0, dy: 60.0, mods: none },
        // Pull Photos back out with Alt/Option held.
        Beat { start: 10.1, end: 11.3, id: 3, kind: Kind::Move, dx: 360.0, dy: 80.0, mods: alt },
    ];
    let total = 12.2;

    let bg = Canvas::background();
    let mut scene: Option<GlowScene> = None;
    let mut active: Option<(usize, Rect, Point)> = None;
    let mut cursor = Point::new(900.0, 520.0);
    let mut times: Vec<f64> = Vec::new();
    let frames = (total * FPS) as usize;

    for n in 0..frames {
        let t = n as f64 / FPS;
        let mut cmds = Vec::new();

        if let Some((bi, from, grab)) = active {
            let b = &beats[bi];
            let k = smooth((t - b.start) / (b.end - b.start));
            let rect = match b.kind {
                Kind::Move => from.translate(b.dx * k, b.dy * k).round(),
                Kind::ResizeRight => Rect::new(from.x, from.y, (from.w + b.dx * k).round(), from.h),
            };
            cursor = Point::new(grab.x + b.dx * k, grab.y + b.dy * k);
            desk.set(b.id, rect);
            if t >= b.end {
                cmds.extend(engine.drag_end(rect, cursor, b.mods, &desk, t));
                active = None;
            } else {
                cmds.extend(engine.drag_update(rect, b.mods, &desk, t));
            }
        } else if let Some(bi) = beats.iter().position(|b| t >= b.start && t < b.end) {
            let b = &beats[bi];
            let from = desk.rect(b.id);
            let grab = match b.kind {
                Kind::Move => Point::new(from.x + from.w * 0.5, from.y + 15.0 * s),
                Kind::ResizeRight => Point::new(from.right() + 2.0, from.y + from.h * 0.45),
            };
            cursor = grab;
            desk.to_front(b.id);
            cmds.extend(engine.window_focused(b.id, t));
            engine.drag_start(b.id, from, t);
            active = Some((bi, from, grab));
        } else if let Some(next) = beats.iter().find(|b| b.start > t) {
            // Ease the cursor toward where the next drag will begin.
            let from = desk.rect(next.id);
            let goal = match next.kind {
                Kind::Move => Point::new(from.x + from.w * 0.5, from.y + 15.0 * s),
                Kind::ResizeRight => Point::new(from.right() + 2.0, from.y + from.h * 0.45),
            };
            let k = 0.09;
            cursor = Point::new(cursor.x + (goal.x - cursor.x) * k, cursor.y + (goal.y - cursor.y) * k);
        }

        if engine.wants_ticks() {
            cmds.extend(engine.tick(&desk, t));
        }
        desk.apply(&cmds, &mut scene);

        let mut canvas = Canvas { px: bg.px.clone() };
        {
            let wins = desk.wins.borrow();
            for w in wins.iter().rev().filter(|w| !w.minimized) {
                canvas.window(w, s as f32);
            }
        }
        if let Some(sc) = &scene {
            let started = std::time::Instant::now();
            let clip = Rect::new(0.0, 0.0, W as f64, H as f64);
            if let Some(frame) = glow::render(sc, 1.0, Some(&clip)) {
                times.push(started.elapsed().as_secs_f64() * 1000.0);
                canvas.overlay(&frame);
            }
        }
        canvas.cursor(cursor, s as f32, active.is_some());
        canvas.save(&Path::new(&out).join(format!("f_{n:04}.png")));
    }

    let rects: HashMap<WinId, Rect> = desk.windows().into_iter().map(|w| (w.id, w.rect)).collect();
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let avg = times.iter().sum::<f64>() / times.len().max(1) as f64;
    let p95 = times.get(times.len() * 95 / 100).copied().unwrap_or(0.0);
    let worst = times.last().copied().unwrap_or(0.0);
    println!(
        "frames: {frames}, outline renders: {} (avg {avg:.2} ms, p95 {p95:.2} ms, worst {worst:.2} ms)",
        times.len()
    );
    println!("groups at the end: {}", engine.groups().len());
    for id in [1, 2, 3] {
        println!("window {id}: {:?}", rects[&id]);
    }
}

/// Time the outline renderer on fixed scenes: a settled three-window group,
/// and a window approaching it with a ghost showing.
fn bench(ppu: f64) {
    use coalesce::glow::{Shape, ShapeKind};
    let solid = |x: f64, y: f64, w: f64, h: f64, strength: f64| Shape {
        rect: Rect::new(x, y, w, h),
        kind: ShapeKind::Solid,
        strength,
    };
    let group = vec![
        solid(100.0, 100.0, 800.0, 600.0, 1.0),
        solid(908.0, 100.0, 300.0, 296.0, 1.0),
        solid(908.0, 404.0, 300.0, 296.0, 1.0),
    ];
    let mut approach = group.clone();
    approach.push(Shape { rect: Rect::new(1225.0, 180.0, 300.0, 250.0), kind: ShapeKind::Held, strength: 1.0 });
    approach.push(Shape { rect: Rect::new(1216.0, 100.0, 300.0, 600.0), kind: ShapeKind::Ghost, strength: 1.0 });
    let mut fast = approach.clone();
    fast[3].strength = 0.6;
    for (name, shapes) in [("settled group", group), ("approach + ghost", approach), ("approach, fading", fast)] {
        let scene = GlowScene { shapes, blend: 40.0, intensity: 1.0, radius: 10.0, scale: 1.0 };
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

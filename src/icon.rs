//! The app's mark, drawn in code so every platform and every size comes from
//! one description: two rounded panes joined by a liquid bridge.

/// Signed distance to a rounded rectangle given by centre and half-size.
fn pane(x: f32, y: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (x - cx).abs() - hx + r;
    let qy = (y - cy).abs() - hy + r;
    (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r
}

fn smin(a: f32, b: f32, k: f32) -> f32 {
    let h = (k - (a - b).abs()).max(0.0) / k;
    a.min(b) - h * h * k * 0.25
}

const PANES: [(f32, f32, f32, f32); 3] = [
    // centre x, centre y, half width, half height
    (0.36, 0.50, 0.185, 0.27),
    (0.71, 0.3525, 0.115, 0.1225),
    (0.71, 0.6475, 0.115, 0.1225),
];
const PANE_RADIUS: f32 = 0.055;

/// Distance to the three panes themselves, in a unit square.
fn panes(x: f32, y: f32) -> f32 {
    PANES.iter().map(|&(cx, cy, hx, hy)| pane(x, y, cx, cy, hx, hy, PANE_RADIUS)).fold(f32::MAX, f32::min)
}

/// Distance to the liquid that wraps the panes and fills the seams between
/// them: the same smooth union the app draws around real windows.
fn liquid(x: f32, y: f32) -> f32 {
    PANES
        .iter()
        .map(|&(cx, cy, hx, hy)| pane(x, y, cx, cy, hx, hy, PANE_RADIUS))
        .reduce(|a, b| smin(a, b, 0.20))
        .unwrap_or(f32::MAX)
        - 0.03
}

/// Just the mark in one colour on a clear background: the tray icon.
/// Returns straight (not premultiplied) RGBA, top row first.
pub fn glyph(size: usize, rgb: [u8; 3]) -> Vec<u8> {
    let mut out = vec![0u8; size * size * 4];
    let n = size as f32;
    for py in 0..size {
        for px in 0..size {
            // The mark without its tile, scaled up to fill small sizes.
            let x = ((px as f32 + 0.5) / n - 0.5) / 1.3 + 0.5;
            let y = ((py as f32 + 0.5) / n - 0.5) / 1.3 + 0.5;
            let solid = (0.5 - panes(x, y) * n * 1.3).clamp(0.0, 1.0);
            let film = (0.5 - liquid(x, y) * n * 1.3).clamp(0.0, 1.0);
            // Panes at full strength, the liquid between them fainter.
            let a = solid + (1.0 - solid) * film * 0.45;
            let o = (py * size + px) * 4;
            out[o] = rgb[0];
            out[o + 1] = rgb[1];
            out[o + 2] = rgb[2];
            out[o + 3] = (a * 255.0 + 0.5) as u8;
        }
    }
    out
}

/// The full app icon: three cream panes held together by liquid, on a warm
/// rounded tile. Returns straight RGBA, top row first.
pub fn app_icon(size: usize) -> Vec<u8> {
    let mut out = vec![0u8; size * size * 4];
    let n = size as f32;
    for py in 0..size {
        for px in 0..size {
            let x = (px as f32 + 0.5) / n;
            let y = (py as f32 + 0.5) / n;
            // Tile with a small margin, as desktop icons have.
            let tile = pane(x, y, 0.5, 0.5, 0.44, 0.44, 0.20) * n;
            let tile_a = (0.5 - tile).clamp(0.0, 1.0);
            if tile_a <= 0.0 {
                continue;
            }
            // Sunset gradient with a soft highlight toward the top-left.
            let t = (x * 0.35 + y * 0.65).clamp(0.0, 1.0);
            let glow = (1.0 - ((x - 0.28).powi(2) + (y - 0.2).powi(2)).sqrt() * 1.5).clamp(0.0, 1.0);
            let mut c = [
                0.99 - 0.12 * t + 0.01 * glow,
                0.60 - 0.30 * t + 0.14 * glow,
                0.22 - 0.08 * t + 0.10 * glow,
            ];
            let mix = |c: &mut [f32; 3], to: [f32; 3], a: f32| {
                for i in 0..3 {
                    c[i] += (to[i] - c[i]) * a;
                }
            };
            // A halo, then the liquid film, then the panes on top.
            let l = liquid(x, y) * n;
            mix(&mut c, [1.0, 0.86, 0.62], 0.35 * (-(l.max(0.0) / (n * 0.04)).powi(2)).exp());
            mix(&mut c, [1.0, 0.90, 0.72], 0.62 * (0.5 - l).clamp(0.0, 1.0));
            mix(&mut c, [1.0, 0.985, 0.94], (0.5 - panes(x, y) * n).clamp(0.0, 1.0));
            let o = (py * size + px) * 4;
            for i in 0..3 {
                out[o + i] = (c[i].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
            out[o + 3] = (tile_a * 255.0 + 0.5) as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyph_has_ink_and_clear_corners() {
        let g = glyph(32, [255, 160, 60]);
        assert_eq!(g.len(), 32 * 32 * 4);
        let alpha = |x: usize, y: usize| g[(y * 32 + x) * 4 + 3];
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(31, 31), 0);
        assert!(alpha(10, 16) > 200, "big pane should be solid");
        let inked = g.chunks_exact(4).filter(|p| p[3] > 128).count();
        assert!(inked > 250 && inked < 800, "{inked}");
    }

    #[test]
    fn app_icon_is_a_rounded_tile() {
        let i = app_icon(64);
        let alpha = |x: usize, y: usize| i[(y * 64 + x) * 4 + 3];
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(32, 32), 255);
    }
}

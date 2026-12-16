//! Procedural chat wallpaper: an original, seamless doodle tile (rings, dots, squiggles and
//! small line glyphs on a jittered grid), generated once at startup and tiled behind the
//! conversation with a repeating texture. No artwork is copied from any app.

use eframe::egui::{self, Color32, ColorImage, Painter, Pos2, Rect, TextureHandle, TextureOptions, TextureWrapMode};

use super::theme;

/// Tile side in texels (one texel = one physical pixel when painted).
const TILE: usize = 512;
/// Grid cells per side; each holds one doodle.
const CELLS: usize = 11;
const SEED: u64 = 0x0057_A119_A9E2_0025;
/// Stroke tones (lowest and highest contrast against `theme::CHAT_BG`).
const TONE_LO: [f32; 3] = [0x1F as f32, 0x21 as f32, 0x21 as f32];
const TONE_HI: [f32; 3] = [0x23 as f32, 0x25 as f32, 0x25 as f32];

pub struct Wallpaper {
    texture: TextureHandle,
}

impl Wallpaper {
    pub fn new(ctx: &egui::Context) -> Self {
        let started = std::time::Instant::now();
        let image = generate();
        log::debug!("wallpaper tile generated in {:?}", started.elapsed());
        let options = TextureOptions { wrap_mode: TextureWrapMode::Repeat, ..TextureOptions::LINEAR };
        Self { texture: ctx.load_texture("wallpaper", image, options) }
    }

    /// Tile the pattern over `rect`. `anchor` is the screen point where a tile starts, so
    /// that rects painted separately (message area, composer bar) share one continuous
    /// pattern; texels stay pixel-aligned whatever the pane size is.
    pub fn paint(&self, painter: &Painter, rect: Rect, anchor: Pos2, pixels_per_point: f32) {
        let tile = TILE as f32;
        let origin = ((rect.min - anchor) * pixels_per_point).round() / tile;
        let extent = rect.size() * pixels_per_point / tile;
        let uv = Rect::from_min_max(origin.to_pos2(), (origin + extent).to_pos2());
        painter.image(self.texture.id(), rect, uv, Color32::WHITE);
    }
}

/// xorshift64*: deterministic and dependency-free.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let v = self.0.wrapping_mul(0x2545_F491_4F6C_DD1D);
        (v >> 40) as f32 / (1u64 << 24) as f32
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.next()
    }
}

/// Coverage (0..1) and stroke tone (0..1) per texel, drawn with wrap-around so the tile is
/// seamless.
struct Canvas {
    coverage: Vec<f32>,
    tone: Vec<f32>,
}

impl Canvas {
    /// Antialiased stroke of half-width `half` along the segment `a`-`b` (round caps).
    fn segment(&mut self, a: (f32, f32), b: (f32, f32), half: f32, tone: f32) {
        let pad = half + 1.0;
        let (x0, x1) = ((a.0.min(b.0) - pad).floor() as i32, (a.0.max(b.0) + pad).ceil() as i32);
        let (y0, y1) = ((a.1.min(b.1) - pad).floor() as i32, (a.1.max(b.1) + pad).ceil() as i32);
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len2 = dx * dx + dy * dy;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let (px, py) = (x as f32 + 0.5 - a.0, y as f32 + 0.5 - a.1);
                let t = if len2 > 0.0 { ((px * dx + py * dy) / len2).clamp(0.0, 1.0) } else { 0.0 };
                let d = ((px - t * dx).powi(2) + (py - t * dy).powi(2)).sqrt();
                let c = (half + 0.5 - d).clamp(0.0, 1.0);
                if c > 0.0 {
                    let i = y.rem_euclid(TILE as i32) as usize * TILE + x.rem_euclid(TILE as i32) as usize;
                    if c > self.coverage[i] {
                        self.coverage[i] = c;
                        self.tone[i] = tone;
                    }
                }
            }
        }
    }

    fn polyline(&mut self, points: &[(f32, f32)], closed: bool, half: f32, tone: f32) {
        for w in points.windows(2) {
            self.segment(w[0], w[1], half, tone);
        }
        if closed && points.len() > 2 {
            self.segment(points[points.len() - 1], points[0], half, tone);
        }
    }
}

/// Points of the arc of a circle (degrees), rotated by `rot` degrees around `c`.
fn arc(c: (f32, f32), r: f32, from: f32, to: f32, rot: f32) -> Vec<(f32, f32)> {
    let steps = (((to - from).abs() / 15.0).ceil() as usize).max(2);
    (0..=steps)
        .map(|i| {
            let a = (from + (to - from) * i as f32 / steps as f32 + rot).to_radians();
            (c.0 + r * a.cos(), c.1 + r * a.sin())
        })
        .collect()
}

fn rotate(points: &[(f32, f32)], c: (f32, f32), degrees: f32) -> Vec<(f32, f32)> {
    let (s, co) = degrees.to_radians().sin_cos();
    points.iter().map(|&(x, y)| (c.0 + x * co - y * s, c.1 + x * s + y * co)).collect()
}

fn draw_doodle(cv: &mut Canvas, rng: &mut Rng, c: (f32, f32)) {
    let size = rng.range(7.0, 13.0);
    let rot = rng.range(0.0, 360.0);
    let tone = rng.next();
    let half = rng.range(0.6, 0.85);
    match (rng.next() * 10.0) as u32 {
        0 => cv.polyline(&arc(c, size, 0.0, 360.0, 0.0), true, half, tone),
        1 => {
            cv.segment(c, c, 1.6, tone);
        }
        2 => {
            let s = size * 0.8;
            let sq = rotate(&[(-s, -s), (s, -s), (s, s), (-s, s)], c, rot);
            cv.polyline(&sq, true, half, tone);
        }
        3 => {
            let p = rotate(&[(-size, 0.0), (size, 0.0)], c, rot);
            let q = rotate(&[(0.0, -size), (0.0, size)], c, rot);
            cv.segment(p[0], p[1], half, tone);
            cv.segment(q[0], q[1], half, tone);
        }
        4 => {
            let wave: Vec<(f32, f32)> =
                (0..=16).map(|i| (-size * 1.4 + 2.8 * size * i as f32 / 16.0, (i as f32 * 0.8).sin() * size * 0.35)).collect();
            cv.polyline(&rotate(&wave, c, rot), false, half, tone);
        }
        5 => {
            let tri = rotate(&[(0.0, -size), (size * 0.9, size * 0.6), (-size * 0.9, size * 0.6)], c, rot);
            cv.polyline(&tri, true, half, tone);
        }
        6 => cv.polyline(&arc(c, size, 0.0, 210.0, rot), false, half, tone),
        7 => {
            for k in 0..3 {
                let a = (rot + k as f32 * 120.0).to_radians();
                cv.segment((c.0 + size * 0.7 * a.cos(), c.1 + size * 0.7 * a.sin()), (c.0 + size * 0.7 * a.cos(), c.1 + size * 0.7 * a.sin()), 1.2, tone);
            }
        }
        8 => {
            let star: Vec<(f32, f32)> = (0..10)
                .map(|i| {
                    let r = if i % 2 == 0 { size } else { size * 0.45 };
                    let a = (i as f32 * 36.0 - 90.0).to_radians();
                    (r * a.cos(), r * a.sin())
                })
                .collect();
            cv.polyline(&rotate(&star, c, rot), true, half, tone);
        }
        _ => {
            // Lens: two facing arcs.
            let mut lens = arc((c.0, c.1 - size * 0.55), size * 1.1, 30.0, 150.0, 0.0);
            lens.extend(arc((c.0, c.1 + size * 0.55), size * 1.1, 210.0, 330.0, 0.0));
            cv.polyline(&rotate(&lens, c, rot), true, half, tone);
        }
    }
}

fn generate() -> ColorImage {
    let mut rng = Rng(SEED);
    let mut cv = Canvas { coverage: vec![0.0; TILE * TILE], tone: vec![0.0; TILE * TILE] };
    let cell = TILE as f32 / CELLS as f32;
    for gy in 0..CELLS {
        for gx in 0..CELLS {
            let c = ((gx as f32 + rng.range(0.3, 0.7)) * cell, (gy as f32 + rng.range(0.3, 0.7)) * cell);
            draw_doodle(&mut cv, &mut rng, c);
        }
    }
    let base = theme::CHAT_BG.to_array();
    let pixels = cv
        .coverage
        .iter()
        .zip(&cv.tone)
        .map(|(&a, &t)| {
            let mix = |ch: usize| {
                let ink = TONE_LO[ch] + (TONE_HI[ch] - TONE_LO[ch]) * t;
                (f32::from(base[ch]) + (ink - f32::from(base[ch])) * a).round() as u8
            };
            Color32::from_rgb(mix(0), mix(1), mix(2))
        })
        .collect();
    ColorImage::new([TILE, TILE], pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_is_deterministic_and_subtle() {
        let a = generate();
        assert_eq!(a.pixels(), generate().pixels());
        // Doodles exist, and none is brighter than the high tone.
        assert!(a.pixels().iter().any(|&p| p != theme::CHAT_BG));
        assert!(a.pixels().iter().all(|p| p.r() <= 0x23 && p.g() <= 0x25 && p.b() <= 0x25));
    }

    #[test]
    fn strokes_wrap_around_the_tile_edges() {
        let mut cv = Canvas { coverage: vec![0.0; TILE * TILE], tone: vec![0.0; TILE * TILE] };
        cv.segment((-3.0, 100.5), (3.0, 100.5), 1.0, 0.5);
        assert!(cv.coverage[100 * TILE + TILE - 1] > 0.5, "left of the edge continues on the far side");
        assert!(cv.coverage[100 * TILE] > 0.5);
    }
}

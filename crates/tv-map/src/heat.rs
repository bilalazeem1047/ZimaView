//! Screen-space density heatmap: bilinear splat into a coarse grid, 3x box blur (~gaussian),
//! colour by density relative to the densest spot on screen (square-root scale).

use crate::points::GeoPoint;
use egui::{Color32, ColorImage};

pub const CELL: f32 = 4.0; // logical px per grid cell
const SIGMA_PX: f32 = 15.0;

pub struct Grid {
    pub w: usize,
    pub h: usize,
    v: Vec<f32>,
    tmp: Vec<f32>,
    /// Log-compressed counts, blurred: the blobs' shape and soft edge.
    shape: Vec<f32>,
}

impl Default for Grid {
    fn default() -> Self {
        Self::new()
    }
}

impl Grid {
    pub fn new() -> Self {
        Self { w: 0, h: 0, v: vec![], tmp: vec![], shape: vec![] }
    }

    /// `to_screen(wx, wy)` -> position relative to the map rect's top-left, logical px.
    /// `copies`: world-wrap offsets to try (in world units).
    pub fn build(&mut self, pts: &[GeoPoint], size: egui::Vec2, to_screen: impl Fn(f64, f64) -> (f32, f32), copies: &[f64]) -> ColorImage {
        let pad = 4.0 * SIGMA_PX / CELL;
        let w = (size.x / CELL + 2.0 * pad).ceil().max(1.0) as usize;
        let h = (size.y / CELL + 2.0 * pad).ceil().max(1.0) as usize;
        self.w = w;
        self.h = h;
        self.v.clear();
        self.v.resize(w * h, 0.0);
        for p in pts {
            for &c in copies {
                let (sx, sy) = to_screen(p.wx + c, p.wy);
                let gx = sx / CELL + pad - 0.5;
                let gy = sy / CELL + pad - 0.5;
                if gx < 0.0 || gy < 0.0 || gx >= (w - 1) as f32 || gy >= (h - 1) as f32 {
                    continue;
                }
                let (ix, iy) = (gx as usize, gy as usize);
                let (fx, fy) = (gx - ix as f32, gy - iy as f32);
                let i = iy * w + ix;
                self.v[i] += (1.0 - fx) * (1.0 - fy);
                self.v[i + 1] += fx * (1.0 - fy);
                self.v[i + w] += (1.0 - fx) * fy;
                self.v[i + w + 1] += fx * fy;
            }
        }
        // Two fields, both blurred by a true (isotropic) gaussian so blobs
        // stay round: log-compressed counts give the shape and soft edge (raw
        // counts of a 15k city would stay strong out to the kernel's edge and
        // cut off square), raw counts give the colour (how dense).
        let sigma = SIGMA_PX / CELL;
        let k = kernel(sigma);
        let logc: Vec<f32> = self.v.iter().map(|v| if *v > 0.0 { v.ln_1p() } else { 0.0 }).collect();
        conv_h(&logc, &mut self.tmp, w, h, &k);
        let mut shape = std::mem::take(&mut self.shape);
        conv_v(&self.tmp, &mut shape, w, h, &k);
        self.shape = shape;
        conv_h(&self.v, &mut self.tmp, w, h, &k);
        conv_v(&self.tmp, &mut self.v, w, h, &k);
        // A lone point peaks at 1/(2 pi sigma^2) after blurring (ln 2 times that in the log field).
        let single = 1.0 / (2.0 * std::f32::consts::PI * sigma * sigma);
        let crop_x = pad.round() as usize;
        let crop_y = pad.round() as usize;
        let ow = (size.x / CELL).ceil().max(1.0) as usize;
        let oh = (size.y / CELL).ceil().max(1.0) as usize;
        // Colour is density relative to the densest spot on screen (never
        // less than a few dozen items, so a handful of photos stays cool).
        let mut vmax = single * 40.0;
        for y in 0..oh {
            for x in 0..ow {
                let (gx, gy) = (x + crop_x, y + crop_y);
                if gx < w && gy < h {
                    vmax = vmax.max(self.v[gy * w + gx]);
                }
            }
        }
        let mut img = ColorImage::filled([ow, oh], Color32::TRANSPARENT);
        for y in 0..oh {
            for x in 0..ow {
                let (gx, gy) = (x + crop_x, y + crop_y);
                if gx >= w || gy >= h {
                    continue;
                }
                let v = self.v[gy * w + gx];
                // presence: the blob's soft edge (a lone point reads ~0.6 at its centre)
                let presence = 1.0 - (-1.3 * self.shape[gy * w + gx] / single).exp();
                if presence > 0.01 {
                    img.pixels_mut()[y * ow + x] = shade(level(v, vmax), presence);
                }
            }
        }
        img
    }
}

fn kernel(sigma: f32) -> Vec<f32> {
    let r = (4.0 * sigma).ceil() as i32;
    let mut k: Vec<f32> = (-r..=r).map(|i| (-(i * i) as f32 / (2.0 * sigma * sigma)).exp()).collect();
    let s: f32 = k.iter().sum();
    k.iter_mut().for_each(|x| *x /= s);
    k
}

fn conv_h(src: &[f32], dst: &mut Vec<f32>, w: usize, h: usize, k: &[f32]) {
    dst.clear();
    dst.resize(w * h, 0.0);
    let r = (k.len() / 2) as isize;
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        let out = &mut dst[y * w..(y + 1) * w];
        for (x, &v) in row.iter().enumerate() {
            if v == 0.0 {
                continue;
            }
            for (j, kv) in k.iter().enumerate() {
                let t = x as isize + j as isize - r;
                if t >= 0 && (t as usize) < w {
                    out[t as usize] += v * kv;
                }
            }
        }
    }
}

fn conv_v(src: &[f32], dst: &mut Vec<f32>, w: usize, h: usize, k: &[f32]) {
    dst.clear();
    dst.resize(w * h, 0.0);
    let r = (k.len() / 2) as isize;
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        if row.iter().all(|v| *v == 0.0) {
            continue;
        }
        for (j, kv) in k.iter().enumerate() {
            let t = y as isize + j as isize - r;
            if t < 0 || t as usize >= h {
                continue;
            }
            let out = &mut dst[t as usize * w..(t as usize + 1) * w];
            for x in 0..w {
                out[x] += row[x] * kv;
            }
        }
    }
}

/// Relative density 0..1 on a perceptual (square-root) scale: 1% of the
/// peak reads 0.1, a quarter reads 0.5.
pub fn level(v: f32, vmax: f32) -> f32 {
    (v / vmax.max(1e-9)).clamp(0.0, 1.0).sqrt()
}

/// Colour for a density level, faded by `presence` at the blob's edge.
/// Dim cool blue for sparse places through violet and coral to a hot white core.
fn shade(t: f32, presence: f32) -> Color32 {
    const STOPS: [(f32, [f32; 4]); 5] = [
        (0.00, [55.0, 105.0, 225.0, 0.42]),
        (0.25, [105.0, 95.0, 240.0, 0.58]),
        (0.50, [195.0, 80.0, 205.0, 0.72]),
        (0.75, [255.0, 110.0, 75.0, 0.86]),
        (1.00, [255.0, 238.0, 185.0, 0.96]),
    ];
    let t = t.clamp(0.0, 1.0);
    let mut i = 0;
    while i + 2 < STOPS.len() && t > STOPS[i + 1].0 {
        i += 1;
    }
    let (t0, a) = STOPS[i];
    let (t1, b) = STOPS[i + 1];
    let f = ((t - t0) / (t1 - t0)).clamp(0.0, 1.0);
    let c: Vec<f32> = (0..4).map(|k| a[k] + (b[k] - a[k]) * f).collect();
    Color32::from_rgba_unmultiplied(c[0] as u8, c[1] as u8, c[2] as u8, (c[3] * presence.clamp(0.0, 1.0) * 255.0) as u8)
}

#[cfg(test)]
mod tests {
    #[test]
    fn density_is_distinct() {
        // 130 items next to 15k: clearly cooler than the peak
        let small = super::level(130.0, 15_000.0);
        let big = super::level(15_000.0, 15_000.0);
        assert!(small < 0.12 && big == 1.0, "{small}");
        assert_ne!(super::shade(small, 1.0), super::shade(big, 1.0));
    }
}

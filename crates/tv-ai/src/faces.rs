//! Faces: SCRFD-10G finds them (box, five landmarks), ArcFace R50 turns
//! each into a 512-number fingerprint. Two fingerprints of one person have
//! a cosine similarity well above two of different people.

use crate::{vec, ScanSession};
use anyhow::Context;
use image::RgbImage;
use std::path::Path;

/// The detector's square input.
const DET: u32 = 640;
const STRIDES: [usize; 3] = [8, 16, 32];
const ANCHORS: usize = 2;
pub const DET_THRESHOLD: f32 = 0.5;
const NMS: f32 = 0.4;
/// The recognizer's input, and where the five landmarks go in it.
const REC: u32 = 112;
const TEMPLATE: [[f32; 2]; 5] = [[38.2946, 51.6963], [73.5318, 51.5014], [56.0252, 71.7366], [41.5493, 92.3655], [70.7299, 92.2041]];

#[derive(Clone, Debug, PartialEq)]
pub struct Face {
    /// x1, y1, x2, y2 in the image's pixels.
    pub bbox: [f32; 4],
    pub score: f32,
    /// Eyes, nose, mouth corners.
    pub kps: [[f32; 2]; 5],
}

impl Face {
    pub fn width(&self) -> f32 {
        self.bbox[2] - self.bbox[0]
    }
    pub fn height(&self) -> f32 {
        self.bbox[3] - self.bbox[1]
    }
}

pub struct Detector {
    s: ScanSession,
    pub gpu: bool,
}

fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let (x1, y1, x2, y2) = (a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3]));
    let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
    let area = |r: &[f32; 4]| (r[2] - r[0]).max(0.0) * (r[3] - r[1]).max(0.0);
    let u = area(a) + area(b) - inter;
    if u <= 0.0 { 0.0 } else { inter / u }
}

/// Keeps the best of each set of overlapping faces.
pub fn nms(mut faces: Vec<Face>, thresh: f32) -> Vec<Face> {
    faces.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut keep: Vec<Face> = Vec::new();
    for f in faces {
        if keep.iter().all(|k| iou(&k.bbox, &f.bbox) <= thresh) {
            keep.push(f);
        }
    }
    keep
}

/// The detector's raw outputs (per stride: scores, boxes, landmarks) to
/// faces in the input's pixels.
pub fn decode(scores: &[&[f32]; 3], boxes: &[&[f32]; 3], kps: &[&[f32]; 3], size: usize, thresh: f32) -> Vec<Face> {
    let mut out = Vec::new();
    for (si, &stride) in STRIDES.iter().enumerate() {
        let g = size / stride;
        let n = g * g * ANCHORS;
        let (sc, bx, kp) = (scores[si], boxes[si], kps[si]);
        if sc.len() < n || bx.len() < n * 4 {
            continue;
        }
        for i in 0..n {
            let s = sc[i];
            if s < thresh {
                continue;
            }
            let cell = i / ANCHORS;
            let (cx, cy) = (((cell % g) * stride) as f32, ((cell / g) * stride) as f32);
            let d = &bx[i * 4..i * 4 + 4];
            let st = stride as f32;
            let bbox = [cx - d[0] * st, cy - d[1] * st, cx + d[2] * st, cy + d[3] * st];
            let mut k = [[0f32; 2]; 5];
            if kp.len() >= n * 10 {
                for (j, p) in k.iter_mut().enumerate() {
                    *p = [cx + kp[i * 10 + j * 2] * st, cy + kp[i * 10 + j * 2 + 1] * st];
                }
            }
            out.push(Face { bbox, score: s, kps: k });
        }
    }
    nms(out, NMS)
}

impl Detector {
    pub fn load(models: &Path) -> anyhow::Result<Detector> {
        let s = ScanSession::open(models.join("faces/det_10g.onnx"))?;
        let gpu = s.gpu;
        Ok(Detector { s, gpu })
    }

    /// Every face in `img`, best first.
    pub fn detect(&mut self, img: &RgbImage) -> anyhow::Result<Vec<Face>> {
        let (w, h) = img.dimensions();
        // fit in the square, top-left, the rest black
        let k = DET as f32 / w.max(h).max(1) as f32;
        let (rw, rh) = (((w as f32 * k).round() as u32).clamp(1, DET), ((h as f32 * k).round() as u32).clamp(1, DET));
        let small = image::imageops::resize(img, rw, rh, image::imageops::FilterType::Triangle);
        let n = (DET * DET) as usize;
        let mut data = vec![0f32; 3 * n];
        // (0 - 127.5) / 128 where there is no picture
        data.iter_mut().for_each(|v| *v = -127.5 / 128.0);
        for (x, y, p) in small.enumerate_pixels() {
            let i = (y * DET + x) as usize;
            for c in 0..3 {
                data[c * n + i] = (p.0[c] as f32 - 127.5) / 128.0;
            }
        }
        let out = self.s.run(&[1, 3, DET as usize, DET as usize], &data)?;
        anyhow::ensure!(out.len() >= 9, "the face detector gave {} outputs, not 9", out.len());
        let v: Vec<Vec<f32>> = out.into_iter().take(9).map(|o| o.data).collect();
        let faces = decode(&[&v[0], &v[1], &v[2]], &[&v[3], &v[4], &v[5]], &[&v[6], &v[7], &v[8]], DET as usize, DET_THRESHOLD);
        // back to the image's pixels
        Ok(faces
            .into_iter()
            .map(|mut f| {
                f.bbox.iter_mut().for_each(|c| *c /= k);
                f.kps.iter_mut().for_each(|p| {
                    p[0] /= k;
                    p[1] /= k;
                });
                f
            })
            .collect())
    }
}

/// The similarity transform (scale, rotation, shift) that best maps
/// `src` onto `dst`: q = a·p + b, with complex numbers.
pub fn similarity(src: &[[f32; 2]; 5], dst: &[[f32; 2]; 5]) -> ([f32; 2], [f32; 2]) {
    let mean = |p: &[[f32; 2]; 5]| {
        let (sx, sy) = p.iter().fold((0.0, 0.0), |a, q| (a.0 + q[0], a.1 + q[1]));
        [sx / 5.0, sy / 5.0]
    };
    let (ps, qs) = (mean(src), mean(dst));
    let (mut num_re, mut num_im, mut den) = (0f32, 0f32, 0f32);
    for (p, q) in src.iter().zip(dst) {
        let (px, py) = (p[0] - ps[0], p[1] - ps[1]);
        let (qx, qy) = (q[0] - qs[0], q[1] - qs[1]);
        // (q)(p*) = (qx + i qy)(px - i py)
        num_re += qx * px + qy * py;
        num_im += qy * px - qx * py;
        den += px * px + py * py;
    }
    let a = if den > 0.0 { [num_re / den, num_im / den] } else { [1.0, 0.0] };
    // b = q̄ - a·p̄
    let b = [qs[0] - (a[0] * ps[0] - a[1] * ps[1]), qs[1] - (a[0] * ps[1] + a[1] * ps[0])];
    (a, b)
}

/// The face, upright and scaled so its landmarks sit on ArcFace's template.
pub fn align(img: &RgbImage, f: &Face) -> RgbImage {
    let (a, b) = similarity(&f.kps, &TEMPLATE);
    // inverse: p = (q - b) / a
    let m = a[0] * a[0] + a[1] * a[1];
    let inv = if m > 0.0 { [a[0] / m, -a[1] / m] } else { [1.0, 0.0] };
    let (w, h) = img.dimensions();
    RgbImage::from_fn(REC, REC, |u, v| {
        let (qx, qy) = (u as f32 - b[0], v as f32 - b[1]);
        let x = inv[0] * qx - inv[1] * qy;
        let y = inv[0] * qy + inv[1] * qx;
        sample(img, x, y, w, h)
    })
}

fn sample(img: &RgbImage, x: f32, y: f32, w: u32, h: u32) -> image::Rgb<u8> {
    if x < -1.0 || y < -1.0 || x > w as f32 || y > h as f32 {
        return image::Rgb([0, 0, 0]);
    }
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = (x - x0, y - y0);
    let px = |xx: f32, yy: f32| -> [f32; 3] {
        if xx < 0.0 || yy < 0.0 || xx >= w as f32 || yy >= h as f32 {
            return [0.0; 3];
        }
        let p = img.get_pixel(xx as u32, yy as u32).0;
        [p[0] as f32, p[1] as f32, p[2] as f32]
    };
    let (a, b, c, d) = (px(x0, y0), px(x0 + 1.0, y0), px(x0, y0 + 1.0), px(x0 + 1.0, y0 + 1.0));
    let mut o = [0u8; 3];
    for i in 0..3 {
        let top = a[i] + (b[i] - a[i]) * fx;
        let bot = c[i] + (d[i] - c[i]) * fx;
        o[i] = (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8;
    }
    image::Rgb(o)
}

pub struct Embedder {
    s: ScanSession,
    pub gpu: bool,
}

impl Embedder {
    pub fn load(models: &Path) -> anyhow::Result<Embedder> {
        let s = ScanSession::open(models.join("faces/w600k_r50.onnx"))?;
        let gpu = s.gpu;
        Ok(Embedder { s, gpu })
    }

    /// Unit-length fingerprints of these faces in `img` (one run each:
    /// the model takes one face at a time).
    pub fn embed(&mut self, img: &RgbImage, faces: &[Face]) -> anyhow::Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(faces.len());
        let n = (REC * REC) as usize;
        for f in faces {
            let crop = align(img, f);
            let mut data = vec![0f32; 3 * n];
            for (x, y, p) in crop.enumerate_pixels() {
                let i = (y * REC + x) as usize;
                for c in 0..3 {
                    data[c * n + i] = (p.0[c] as f32 - 127.5) / 127.5;
                }
            }
            let o = self.s.run(&[1, 3, REC as usize, REC as usize], &data)?;
            let mut v = o.into_iter().next().context("the face model gave no output")?.data;
            vec::normalize(&mut v);
            out.push(v);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn similarity_recovers_a_known_transform() {
        // rotate 30°, scale 2, shift (10, -4)
        let (c, s) = (2.0 * 30f32.to_radians().cos(), 2.0 * 30f32.to_radians().sin());
        let src = TEMPLATE;
        let dst = src.map(|p| [c * p[0] - s * p[1] + 10.0, s * p[0] + c * p[1] - 4.0]);
        let (a, b) = similarity(&src, &dst);
        assert!((a[0] - c).abs() < 1e-3 && (a[1] - s).abs() < 1e-3, "{a:?}");
        assert!((b[0] - 10.0).abs() < 1e-2 && (b[1] + 4.0).abs() < 1e-2, "{b:?}");
    }

    #[test]
    fn decodes_one_anchor() {
        let size = 64usize;
        let mk = |stride: usize, per: usize| vec![0f32; (size / stride).pow(2) * ANCHORS * per];
        let (mut s8, s16, s32) = (mk(8, 1), mk(16, 1), mk(32, 1));
        let (mut b8, b16, b32) = (mk(8, 4), mk(16, 4), mk(32, 4));
        let (k8, k16, k32) = (mk(8, 10), mk(16, 10), mk(32, 10));
        // cell (2, 1) of the 8x8 grid, first anchor: centre (16, 8)
        let i = (8 + 2) * ANCHORS;
        s8[i] = 0.9;
        b8[i * 4..i * 4 + 4].copy_from_slice(&[1.0, 0.5, 1.0, 2.0]);
        let f = decode(&[&s8, &s16, &s32], &[&b8, &b16, &b32], &[&k8, &k16, &k32], size, 0.5);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].bbox, [8.0, 4.0, 24.0, 24.0]);
    }

    #[test]
    fn nms_keeps_the_best_of_overlaps() {
        let f = |x: f32, s: f32| Face { bbox: [x, 0.0, x + 10.0, 10.0], score: s, kps: [[0.0; 2]; 5] };
        let k = nms(vec![f(0.0, 0.6), f(1.0, 0.9), f(50.0, 0.7)], 0.4);
        assert_eq!(k.iter().map(|f| f.score).collect::<Vec<_>>(), vec![0.9, 0.7]);
    }
}

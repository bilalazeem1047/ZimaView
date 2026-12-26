//! MobileCLIP2 (S2) image and text embeddings, for search by description.
//! Images go in at the model's size (256 px, the size of the app's
//! thumbnails, so indexing never reads the originals).

use crate::{input_name, vec, ModelError, Runtime, ScanSession};
use anyhow::{anyhow, Context};
use image::RgbImage;
use ort::session::Session;
use ort::value::Tensor;
use std::path::Path;

/// The text model's fixed length, in tokens.
const CONTEXT: usize = 77;
const START: i64 = 49406;
const END: i64 = 49407;

/// `preprocessor_config.json`: size and normalization.
#[derive(Clone, Debug, PartialEq)]
pub struct Prep {
    pub size: u32,
    pub mean: [f32; 3],
    pub std: [f32; 3],
}

impl Prep {
    pub fn read(path: &Path) -> anyhow::Result<Prep> {
        let j: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
        Ok(Prep::from_json(&j))
    }

    pub fn from_json(j: &serde_json::Value) -> Prep {
        // "crop_size" wins (the square that goes in), then "size": a number,
        // or {"shortest_edge"} / {"height", "width"}
        let side = |v: &serde_json::Value| -> Option<u32> {
            v.as_u64().or_else(|| v.get("shortest_edge").and_then(|x| x.as_u64())).or_else(|| v.get("height").and_then(|x| x.as_u64())).map(|x| x as u32)
        };
        let size = j.get("crop_size").and_then(side).or_else(|| j.get("size").and_then(side)).unwrap_or(256);
        let three = |k: &str, d: f32| -> [f32; 3] {
            match j.get(k).and_then(|v| v.as_array()) {
                Some(a) if a.len() == 3 => [0, 1, 2].map(|i| a[i].as_f64().unwrap_or(d as f64) as f32),
                _ => [d; 3],
            }
        };
        Prep { size, mean: three("image_mean", 0.0), std: three("image_std", 1.0) }
    }

    /// Shortest side to `size`, the middle square, as CHW floats.
    pub fn pixels(&self, img: &RgbImage) -> Vec<f32> {
        let s = self.size;
        let (w, h) = img.dimensions();
        let k = s as f32 / w.min(h).max(1) as f32;
        let (rw, rh) = (((w as f32 * k).round() as u32).max(s), ((h as f32 * k).round() as u32).max(s));
        let resized = if (rw, rh) == (w, h) { img.clone() } else { image::imageops::resize(img, rw, rh, image::imageops::FilterType::Triangle) };
        let (x0, y0) = ((rw - s) / 2, (rh - s) / 2);
        let n = (s * s) as usize;
        let mut out = vec![0f32; 3 * n];
        for y in 0..s {
            for x in 0..s {
                let p = resized.get_pixel(x0 + x, y0 + y).0;
                let i = (y * s + x) as usize;
                for c in 0..3 {
                    out[c * n + i] = (p[c] as f32 / 255.0 - self.mean[c]) / self.std[c];
                }
            }
        }
        out
    }
}

/// The embedding a model returned: the named output when it has one.
fn take_embeds(out: &ort::session::SessionOutputs, prefer: &str) -> anyhow::Result<(Vec<usize>, Vec<f32>)> {
    let v = if out.contains_key(prefer) { &out[prefer] } else { &out[0] };
    let (shape, data) = v.try_extract_tensor::<f32>().map_err(|e| anyhow!(e.to_string()))?;
    Ok((shape.iter().map(|&d| d as usize).collect(), data.to_vec()))
}

fn rows(shape: &[usize], data: Vec<f32>, n: usize) -> anyhow::Result<Vec<Vec<f32>>> {
    let d = *shape.last().ok_or_else(|| anyhow!("empty output"))?;
    anyhow::ensure!(d > 0 && data.len() == n * d, "unexpected output shape {shape:?}");
    Ok(data
        .chunks_exact(d)
        .map(|c| {
            let mut v = c.to_vec();
            vec::normalize(&mut v);
            v
        })
        .collect())
}

pub struct ClipImage {
    s: ScanSession,
    pub prep: Prep,
    pub gpu: bool,
    /// The model takes one image at a time (a fixed batch of 1).
    single: bool,
}

impl ClipImage {
    pub fn load(models: &Path) -> anyhow::Result<ClipImage> {
        let prep = Prep::read(&models.join("clip/preprocessor_config.json")).context("reading the CLIP preprocessor config")?;
        let s = ScanSession::open(models.join("clip/vision_model.onnx"))?;
        let gpu = s.gpu;
        Ok(ClipImage { s, prep, gpu, single: false })
    }

    /// Unit-length embeddings, one per image.
    pub fn embed(&mut self, imgs: &[RgbImage]) -> anyhow::Result<Vec<Vec<f32>>> {
        if imgs.is_empty() {
            return Ok(Vec::new());
        }
        if !self.single {
            match self.run(imgs) {
                Ok(v) => return Ok(v),
                // a model exported with batch 1: one at a time from now on
                Err(e) if imgs.len() > 1 && e.is::<ModelError>() => self.single = true,
                Err(e) => return Err(e),
            }
        }
        let mut out = Vec::with_capacity(imgs.len());
        for i in imgs {
            out.extend(self.run(std::slice::from_ref(i))?);
        }
        Ok(out)
    }

    fn run(&mut self, imgs: &[RgbImage]) -> anyhow::Result<Vec<Vec<f32>>> {
        let s = self.prep.size as usize;
        let mut data = Vec::with_capacity(imgs.len() * 3 * s * s);
        for i in imgs {
            data.extend(self.prep.pixels(i));
        }
        let n = imgs.len();
        let mut out = self.s.run(&[n, 3, s, s], &data)?;
        anyhow::ensure!(!out.is_empty(), "the image model gave no output");
        let o = out.swap_remove(out.iter().position(|o| o.name == "image_embeds").unwrap_or(0));
        let (shape, data) = (o.shape.iter().map(|&d| d as usize).collect::<Vec<_>>(), o.data);
        rows(&shape, data, n)
    }
}

pub struct ClipText {
    s: Session,
    tok: tokenizers::Tokenizer,
    ids: String,
    mask: Option<String>,
}

/// Token ids for the text model: start, the words, end, then zeros.
pub fn token_ids(tok: &tokenizers::Tokenizer, text: &str) -> anyhow::Result<Vec<i64>> {
    let enc = tok.encode(text.to_lowercase(), false).map_err(|e| anyhow!(e.to_string()))?;
    let mut ids: Vec<i64> = vec![START];
    ids.extend(enc.get_ids().iter().map(|&i| i as i64).filter(|&i| i != START && i != END).take(CONTEXT - 2));
    ids.push(END);
    ids.resize(CONTEXT, 0);
    Ok(ids)
}

impl ClipText {
    pub fn load(models: &Path) -> anyhow::Result<ClipText> {
        let tok = tokenizers::Tokenizer::from_file(models.join("clip/tokenizer.json")).map_err(|e| anyhow!("reading the CLIP tokenizer: {e}"))?;
        // stays on the screen's GPU: it lives as long as the app, and on
        // the strongest GPU would keep that one awake
        let (s, _) = Runtime::get()?.session(&models.join("clip/text_model.onnx"))?;
        let ids = input_name(&s, 0)?;
        let mask = s.inputs().iter().map(|o| o.name().to_string()).find(|n| n.contains("mask"));
        Ok(ClipText { s, tok, ids, mask })
    }

    /// A unit-length embedding of `text`.
    pub fn embed(&mut self, text: &str) -> anyhow::Result<Vec<f32>> {
        let ids = token_ids(&self.tok, text)?;
        let used = ids.iter().position(|&i| i == END).map_or(CONTEXT, |p| p + 1);
        let t = Tensor::from_array(([1usize, CONTEXT], ids)).map_err(|e| anyhow!(e.to_string()))?;
        let out = match &self.mask {
            Some(m) => {
                let mask: Vec<i64> = (0..CONTEXT).map(|i| (i < used) as i64).collect();
                let mt = Tensor::from_array(([1usize, CONTEXT], mask)).map_err(|e| anyhow!(e.to_string()))?;
                self.s.run(ort::inputs![self.ids.as_str() => t, m.as_str() => mt])
            }
            None => self.s.run(ort::inputs![self.ids.as_str() => t]),
        }
        .map_err(|e| anyhow!(e.to_string()))?;
        let (shape, data) = take_embeds(&out, "text_embeds")?;
        rows(&shape, data, 1)?.pop().ok_or_else(|| anyhow!("no embedding"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_preprocessor_configs() {
        let p = Prep::from_json(&serde_json::json!({"size": {"shortest_edge": 256}, "crop_size": {"height": 256, "width": 256}, "image_mean": [0,0,0], "image_std": [1,1,1]}));
        assert_eq!(p, Prep { size: 256, mean: [0.0; 3], std: [1.0; 3] });
        let p = Prep::from_json(&serde_json::json!({"size": 224, "image_mean": [0.5, 0.5, 0.5], "image_std": [0.25, 0.25, 0.25]}));
        assert_eq!(p.size, 224);
        assert_eq!(p.std, [0.25; 3]);
    }

    #[test]
    fn crops_the_middle_square() {
        let prep = Prep { size: 4, mean: [0.0; 3], std: [1.0; 3] };
        // 8x4: the middle 4x4 is white, the sides black
        let img = RgbImage::from_fn(8, 4, |x, _| if (2..6).contains(&x) { image::Rgb([255, 255, 255]) } else { image::Rgb([0, 0, 0]) });
        let px = prep.pixels(&img);
        assert_eq!(px.len(), 3 * 16);
        assert!(px.iter().all(|&v| (v - 1.0).abs() < 1e-6));
    }
}

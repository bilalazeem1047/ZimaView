//! Full-quality pictures for grid cells shown big (zoomed far in): decoded
//! at the cell's size off the UI thread, only for cells on screen once
//! scrolling slows, and dropped again as soon as they scroll away.

use eframe::egui::{self, ColorImage, TextureHandle, TextureId, TextureOptions, Vec2};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};

const WORKERS: usize = 2;
/// Seconds a picture stays after its cell was last drawn.
const KEEP: f64 = 0.4;

struct Job {
    key: String,
    path: PathBuf,
    video: bool,
    side: u32,
    /// Only this part (0..1 of the picture), `side` its long side.
    crop: Option<egui::Rect>,
}

struct Tex {
    tex: TextureHandle,
    size: Vec2,
    side: u32,
    used: f64,
    /// When it arrived (it fades in over the thumbnail).
    at: f64,
}

pub struct HiRes {
    ctx: Option<egui::Context>,
    tex: HashMap<String, Tex>,
    pending: HashSet<String>,
    /// Newest asks last; workers take from the end and skip ones no longer wanted.
    queue: Arc<(Mutex<Vec<Job>>, Condvar)>,
    wanted: Arc<Mutex<HashSet<String>>>,
    rx: Option<Receiver<(String, u32, Option<ColorImage>)>>,
    done: Vec<(String, u32, Option<ColorImage>)>,
    /// What was asked for this frame (becomes `wanted`).
    frame: HashSet<String>,
    frame_at: f64,
}

impl HiRes {
    pub fn new() -> Self {
        HiRes { ctx: None, tex: HashMap::new(), pending: HashSet::new(), queue: Arc::new((Mutex::new(Vec::new()), Condvar::new())), wanted: Arc::new(Mutex::new(HashSet::new())), rx: None, done: Vec::new(), frame: HashSet::new(), frame_at: -1.0 }
    }

    fn start(&mut self, ctx: &egui::Context) {
        if self.rx.is_some() {
            return;
        }
        self.ctx = Some(ctx.clone());
        let (tx, rx) = channel();
        self.rx = Some(rx);
        for _ in 0..WORKERS {
            let (q, w, tx, ctx): (_, _, Sender<_>, _) = (self.queue.clone(), self.wanted.clone(), tx.clone(), ctx.clone());
            let _ = std::thread::Builder::new().name("grid-hires".into()).spawn(move || {
                let mut grabber: Option<tv_video::RemoteGrabber> = None;
                loop {
                    let job = {
                        let (m, cv) = &*q;
                        let mut g = m.lock().unwrap();
                        loop {
                            if let Some(j) = g.pop() {
                                break j;
                            }
                            g = cv.wait(g).unwrap();
                        }
                    };
                    if !w.lock().unwrap().contains(&job.key) {
                        let _ = tx.send((job.key, 0, None));
                        continue;
                    }
                    let img = decode(&job, &mut grabber);
                    if tx.send((job.key, job.side, img)).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            });
        }
    }

    /// Call once per frame (any grid may): takes in finished pictures (one
    /// upload a frame) and lets go of the ones not drawn lately.
    pub fn pump(&mut self, ctx: &egui::Context, now: f64) {
        if self.frame_at == now {
            return;
        }
        // last frame's asks are what's wanted now
        *self.wanted.lock().unwrap() = std::mem::take(&mut self.frame);
        let prev = self.frame_at;
        self.frame_at = now;
        if let Some(rx) = &self.rx {
            while let Ok(d) = rx.try_recv() {
                self.done.push(d);
            }
        }
        let mut uploaded = false;
        while let Some((key, side, img)) = self.done.pop() {
            match img {
                Some(img) if !uploaded => {
                    self.pending.remove(&key);
                    let size = Vec2::new(img.width() as f32, img.height() as f32);
                    let tex = ctx.load_texture(format!("hires:{key}"), img, TextureOptions::LINEAR);
                    self.tex.insert(key, Tex { tex, size, side, used: now, at: now });
                    uploaded = true;
                }
                Some(img) => {
                    // one a frame: the rest next frame
                    self.done.push((key, side, Some(img)));
                    ctx.request_repaint();
                    break;
                }
                None => {
                    self.pending.remove(&key);
                }
            }
        }
        // (what was drawn last frame stays: a wake after a still pause
        // mustn't drop everything the grid is about to draw again)
        self.tex.retain(|_, t| t.used >= prev || now - t.used < KEEP);
        if self.tex.values().any(|t| t.used < prev) {
            // wake to let go of what scrolled away
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(KEEP));
        }
    }

    /// The full picture for this cell if ready: (texture, pixel size, fade 0..1).
    /// `ask`: start loading it if it isn't (scrolling has slowed).
    pub fn get(&mut self, ctx: &egui::Context, key: &str, path: &PathBuf, video: bool, side: u32, now: f64, ask: bool) -> Option<(TextureId, Vec2, f32)> {
        self.get_part(ctx, key, path, video, None, side, now, ask)
    }

    /// Like `get`, for one part of the picture (`crop`, 0..1 of it): a face
    /// zoomed in on gets the sharpness of the photo, not of its thumbnail.
    #[allow(clippy::too_many_arguments)]
    pub fn get_part(&mut self, ctx: &egui::Context, key: &str, path: &PathBuf, video: bool, crop: Option<egui::Rect>, side: u32, now: f64, ask: bool) -> Option<(TextureId, Vec2, f32)> {
        let side = side.clamp(256, 2560);
        if let Some(t) = self.tex.get_mut(key) {
            t.used = now;
            let out = (t.tex.id(), t.size, ((now - t.at) / 0.18).clamp(0.0, 1.0) as f32);
            let sharper = side > t.side * 3 / 2;
            self.frame.insert(key.to_string());
            // much bigger now: a sharper one (this one shows meanwhile)
            if ask && sharper && !self.pending.contains(key) {
                self.ask(ctx, key, path, video, crop, side);
            }
            if out.2 < 1.0 {
                ctx.request_repaint();
            }
            return Some(out);
        }
        if ask {
            self.frame.insert(key.to_string());
            if !self.pending.contains(key) {
                self.ask(ctx, key, path, video, crop, side);
            }
        }
        None
    }

    fn ask(&mut self, ctx: &egui::Context, key: &str, path: &PathBuf, video: bool, crop: Option<egui::Rect>, side: u32) {
        self.start(ctx);
        self.pending.insert(key.to_string());
        let (m, cv) = &*self.queue;
        let mut q = m.lock().unwrap();
        q.retain(|j| j.key != key);
        q.push(Job { key: key.to_string(), path: path.clone(), video, side, crop });
        cv.notify_one();
    }
}

fn decode(j: &Job, grabber: &mut Option<tv_video::RemoteGrabber>) -> Option<ColorImage> {
    // a part is cut from the whole picture, so that is read at full size
    let want = if j.crop.is_some() { None } else { Some(j.side) };
    let img: image::DynamicImage = if j.video {
        let f = grabber.get_or_insert_with(|| tv_video::RemoteGrabber::new(false)).grab(&j.path, want, 0.0).ok()?;
        image::RgbaImage::from_raw(f.width, f.height, f.pixels)?.into()
    } else if tv_video::is_heif(&j.path) {
        let f = tv_video::decode_heif(&j.path, want).ok()?;
        image::RgbaImage::from_raw(f.width, f.height, f.pixels)?.into()
    } else {
        crate::loader::decode_dynamic(&j.path).ok()?
    };
    let img = crate::loader::with_overlay(&j.path, img);
    let img = match j.crop {
        Some(c) => {
            let (w, h) = (img.width() as f32, img.height() as f32);
            let x0 = (c.min.x.clamp(0.0, 1.0) * w) as u32;
            let y0 = (c.min.y.clamp(0.0, 1.0) * h) as u32;
            let x1 = ((c.max.x.clamp(0.0, 1.0) * w).ceil() as u32).min(img.width()).max(x0 + 1);
            let y1 = ((c.max.y.clamp(0.0, 1.0) * h).ceil() as u32).min(img.height()).max(y0 + 1);
            img.crop_imm(x0, y0, x1 - x0, y1 - y0)
        }
        None => img,
    };
    let img = if img.width().max(img.height()) > j.side { img.thumbnail(j.side, j.side) } else { img };
    let rgba = img.into_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    (w > 0 && h > 0).then(|| ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw()))
}

/// Part of a picture (`crop`, 0..1 of it), its long side at most `side`,
/// read now on this thread (covers cut sharp from the photo).
pub fn decode_part(path: &std::path::Path, video: bool, crop: egui::Rect, side: u32) -> Option<ColorImage> {
    let j = Job { key: String::new(), path: path.to_path_buf(), video, side, crop: Some(crop) };
    decode(&j, &mut None)
}

//! Background decoding with a small cache around the current photo.
//! Two worker threads take jobs from a shared queue; the current photo
//! jumps the queue. Files are never stat-ed per frame.

use eframe::egui::{self, ColorImage, TextureHandle, TextureId, TextureOptions, Vec2};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

/// Largest side kept in GPU memory. Panoramas above this are downscaled.
const MAX_SIDE: u32 = 8192;
const WORKERS: usize = 2;

pub enum Slot {
    Loading,
    Ready(TextureHandle, [usize; 2]),
    Unsupported(String),
    Failed(String),
}

struct Entry {
    gen: u64,
    slot: Slot,
    /// Quarter turns clockwise applied on screen on top of the decoded
    /// pixels (rotations made this session; the file is already updated).
    turns: i32,
    /// A snap with text and stickers over it: the picture that isn't in
    /// `slot`, without them or with them.
    other: Option<TextureHandle>,
    /// When they last traded places (see `veil`).
    traded: Option<Instant>,
}

/// A snap's text and stickers fade in and out over this long, seconds.
const VEIL: f32 = 0.08;

/// Of a hidden snap that is a video: its picture without them, once made.
type Poster = Option<(TextureHandle, [usize; 2])>;

struct Done {
    path: PathBuf,
    gen: u64,
    /// As it shows, and a snap without its text and stickers.
    result: Result<(ColorImage, Option<ColorImage>), Fail>,
}

pub enum Fail {
    Unsupported(String),
    Error(String),
}

type Queue = Arc<(Mutex<VecDeque<(PathBuf, u64)>>, Condvar)>;

pub struct Loader {
    ctx: egui::Context,
    rx: Receiver<Done>,
    queue: Queue,
    cache: HashMap<PathBuf, Entry>,
    next_gen: u64,
    /// Rotations queued or in flight per file: never evict these.
    writing: HashMap<PathBuf, u32>,
    /// Finished decodes not uploaded yet.
    done: VecDeque<Done>,
    /// Snaps shown without their text and stickers (until they are left).
    plain: HashSet<PathBuf>,
    posters: HashMap<PathBuf, Poster>,
    poster_rx: Receiver<(PathBuf, ColorImage)>,
    poster_tx: Sender<(PathBuf, ColorImage)>,
}

fn ext(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

pub use tv_video::is_video_path as is_video;

/// Stills the `image` crate can't read; libmpv (ffmpeg) decodes them.
pub fn needs_ffmpeg(p: &Path) -> bool {
    matches!(ext(p).as_str(), "heic" | "heif" | "avif" | "hif" | "dng" | "jxl")
}

thread_local! {
    /// One libmpv frame grabber per decode worker, in a helper process so a
    /// decoder crash on a bad file never takes the app down.
    static GRABBER: std::cell::RefCell<tv_video::RemoteGrabber> = std::cell::RefCell::new(tv_video::RemoteGrabber::new(false));
}

/// Video thumbnails for tv-thumbs: the first frame (t = 0, a keyframe),
/// rendered straight at thumbnail size with the display rotation applied,
/// in a helper process. None (not a video, or the grab failed) lets
/// tv-thumbs fall back to the Windows shell thumbnail.
pub fn video_thumb_provider() -> std::sync::Arc<tv_thumbs::Provider> {
    use std::sync::Mutex;
    // Idle helpers kept for reuse; thumbnail workers borrow one per grab.
    let idle: Mutex<Vec<tv_video::RemoteGrabber>> = Mutex::new(Vec::new());
    // (stills reach it only when nothing else can read them: AVIF on a PC
    // without the AV1 extension, say; ffmpeg reads them like the viewer does)
    std::sync::Arc::new(move |p: &Path, short: u32| {
        let mut g = idle.lock().unwrap().pop().unwrap_or_else(|| tv_video::RemoteGrabber::new(true));
        let r = g.grab_short(p, short, 1024, 0.0);
        let mut idle = idle.lock().unwrap();
        if idle.len() < 2 {
            idle.push(g);
        }
        drop(idle);
        let f = r.ok()?;
        image::RgbaImage::from_raw(f.width, f.height, f.pixels)
    })
}

/// HEIC/HEIF/AVIF and anything else the `image` crate rejects, through ffmpeg.
/// HEIF goes to Windows' own codec right here first (the helper would use
/// the same codec, plus a process hop and a copy of every pixel).
fn decode_ffmpeg(p: &Path) -> Result<image::DynamicImage, Fail> {
    if tv_video::is_heif(p) {
        if let Ok(f) = tv_video::decode_heif(p, Some(MAX_SIDE)) {
            if let Some(img) = image::RgbaImage::from_raw(f.width, f.height, f.pixels) {
                return Ok(image::DynamicImage::ImageRgba8(img));
            }
        }
    }
    GRABBER.with(|g| {
        let f = g.borrow_mut().grab(p, Some(MAX_SIDE), 0.0).map_err(Fail::Error)?;
        let img = image::RgbaImage::from_raw(f.width, f.height, f.pixels).ok_or_else(|| Fail::Error("bad frame".into()))?;
        Ok(image::DynamicImage::ImageRgba8(img))
    })
}

/// Decode with EXIF orientation applied.
pub fn decode_dynamic(p: &Path) -> Result<image::DynamicImage, Fail> {
    if is_video(p) {
        return Err(Fail::Unsupported("This is a video.".into()));
    }
    if needs_ffmpeg(p) {
        return decode_ffmpeg(p);
    }
    match decode_image_crate(p) {
        Ok(img) => Ok(img),
        // unknown/odd formats: let ffmpeg try before giving up
        Err(e) => decode_ffmpeg(p).map_err(|_| e),
    }
}

fn decode_image_crate(p: &Path) -> Result<image::DynamicImage, Fail> {
    use image::ImageDecoder;
    let reader = image::ImageReader::open(p)
        .map_err(|e| Fail::Error(e.to_string()))?
        .with_guessed_format()
        .map_err(|e| Fail::Error(e.to_string()))?;
    let mut dec = reader.into_decoder().map_err(|e| Fail::Error(e.to_string()))?;
    let orientation = dec.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(dec).map_err(|e| Fail::Error(e.to_string()))?;
    img.apply_orientation(orientation);
    Ok(img)
}

/// `img`, `p`'s picture, with a snap's text and stickers over it.
pub fn with_overlay(p: &Path, img: image::DynamicImage) -> image::DynamicImage {
    let Some(over) = tv_thumbs::overlay::load(p).ok().flatten() else { return img };
    let mut img = img.into_rgba8();
    tv_thumbs::overlay::blend(&mut img, &over);
    img.into()
}

/// `decode_dynamic`, as the item looks.
pub fn decode_shown(p: &Path) -> Result<image::DynamicImage, Fail> {
    decode_dynamic(p).map(|i| with_overlay(p, i))
}

/// How the video players find a snap's text and stickers.
pub fn set_video_overlays() {
    tv_video::set_overlays(
        |p| tv_core::snapchat::overlay_of(p).is_some(),
        |p| {
            let o = tv_thumbs::overlay::load(p).ok()??;
            Some(tv_video::Overlay { size: [o.width(), o.height()], pixels: o.into_raw() })
        },
        tv_thumbs::overlay::place,
    );
}

fn decode(p: &Path) -> Result<(ColorImage, Option<ColorImage>), Fail> {
    let mut img = decode_dynamic(p)?;
    if img.width() > MAX_SIDE || img.height() > MAX_SIDE {
        img = img.resize(MAX_SIDE, MAX_SIDE, image::imageops::FilterType::Triangle);
    }
    let rgba = img.into_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    let image = |i: &image::RgbaImage| ColorImage::from_rgba_unmultiplied(size, i.as_raw());
    let plain = image(&rgba);
    match tv_thumbs::overlay::load(p).ok().flatten() {
        Some(over) => {
            let mut rgba = rgba;
            tv_thumbs::overlay::blend(&mut rgba, &over);
            Ok((image(&rgba), Some(plain)))
        }
        None => Ok((plain, None)),
    }
}

/// The picture in `slot` trades places with the other one, if there is one.
fn swap(slot: &mut Slot, other: &mut Option<TextureHandle>) {
    if let (Slot::Ready(t, _), Some(o)) = (slot, other) {
        std::mem::swap(t, o);
    }
}

impl Loader {
    pub fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = channel::<Done>();
        let queue: Queue = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        for _ in 0..WORKERS {
            let (q, tx, ctx) = (queue.clone(), tx.clone(), ctx.clone());
            std::thread::spawn(move || loop {
                let (path, gen) = {
                    let (m, cv) = &*q;
                    let mut g = m.lock().unwrap();
                    loop {
                        if let Some(j) = g.pop_front() {
                            break j;
                        }
                        g = cv.wait(g).unwrap();
                    }
                };
                let result = decode(&path);
                if tx.send(Done { path, gen, result }).is_err() {
                    return;
                }
                ctx.request_repaint();
            });
        }
        let (poster_tx, poster_rx) = channel();
        Loader { ctx, rx, queue, cache: HashMap::new(), next_gen: 1, writing: HashMap::new(), done: VecDeque::new(), plain: HashSet::new(), posters: HashMap::new(), poster_rx, poster_tx }
    }

    /// Accept finished decodes; call once per frame. Uploads at most one
    /// image per frame (a big texture upload is what makes skimming hitch).
    pub fn pump(&mut self) {
        while let Ok((p, img)) = self.poster_rx.try_recv() {
            let size = img.resolution();
            let t = self.ctx.load_texture(format!("{} poster", p.display()), img, TextureOptions::LINEAR);
            self.posters.insert(p, Some((t, size)));
        }
        while let Ok(d) = self.rx.try_recv() {
            self.done.push_back(d);
        }
        let mut uploaded = false;
        while let Some(d) = self.done.pop_front() {
            let Some(e) = self.cache.get_mut(&d.path) else { continue };
            if e.gen != d.gen || !matches!(e.slot, Slot::Loading) {
                continue;
            }
            if uploaded && d.result.is_ok() {
                self.done.push_front(d);
                self.ctx.request_repaint();
                break;
            }
            uploaded |= d.result.is_ok();
            e.slot = match d.result {
                Ok((img, bare)) => {
                    let size = img.resolution();
                    let bare = bare.map(|b| self.ctx.load_texture(format!("{} plain", d.path.display()), b, TextureOptions::LINEAR));
                    let (mut slot, mut other) = (Slot::Ready(self.ctx.load_texture(d.path.to_string_lossy(), img, TextureOptions::LINEAR), size), bare);
                    if self.plain.contains(&d.path) {
                        swap(&mut slot, &mut other);
                        // (the thumbnail stood in for it, with them)
                        e.traded = Some(Instant::now());
                    }
                    e.other = other;
                    slot
                }
                Err(Fail::Unsupported(m)) => Slot::Unsupported(m),
                Err(Fail::Error(m)) => Slot::Failed(m),
            };
        }
    }

    /// Queue a decode unless cached. `urgent` jumps the queue.
    pub fn request(&mut self, p: &Path, urgent: bool) {
        if self.cache.contains_key(p) {
            return;
        }
        let gen = self.next_gen;
        self.next_gen += 1;
        self.cache.insert(p.to_path_buf(), Entry { gen, slot: Slot::Loading, turns: 0, other: None, traded: None });
        let (m, cv) = &*self.queue;
        let mut q = m.lock().unwrap();
        if urgent {
            q.push_front((p.to_path_buf(), gen));
        } else {
            q.push_back((p.to_path_buf(), gen));
        }
        cv.notify_one();
    }

    pub fn get(&self, p: &Path) -> Option<&Slot> {
        self.cache.get(p).map(|e| &e.slot)
    }

    /// The snap `p` shows without its text and stickers.
    pub fn plain(&self, p: &Path) -> bool {
        self.plain.contains(p)
    }

    /// Hide the snap's text and stickers, or show them again.
    pub fn toggle_plain(&mut self, p: &Path) {
        if !self.plain.remove(p) {
            self.plain.insert(p.to_path_buf());
        }
        let gone = self.veil(p).map_or(0.0, |v| v.1);
        if let Some(e) = self.cache.get_mut(p) {
            swap(&mut e.slot, &mut e.other);
            // (pressed again half way: back from there)
            e.traded = Instant::now().checked_sub(std::time::Duration::from_secs_f32(gone * VEIL));
        }
    }

    /// Snaps other than `keep` have been left: they show their text and
    /// stickers again the next time. (Call while they're off the screen.)
    pub fn leave_plain(&mut self, keep: Option<&Path>) {
        let left: Vec<PathBuf> = self.plain.iter().filter(|p| Some(p.as_path()) != keep).cloned().collect();
        for p in left {
            self.plain.remove(&p);
            self.posters.remove(&p);
            if let Some(e) = self.cache.get_mut(&p) {
                swap(&mut e.slot, &mut e.other);
                e.traded = None;
            }
        }
    }

    /// The picture `get` just replaced (a snap's text and stickers shown or
    /// hidden), to draw over it at this strength while it fades away.
    pub fn veil(&self, p: &Path) -> Option<(TextureId, f32)> {
        let e = self.cache.get(p)?;
        let a = 1.0 - e.traded?.elapsed().as_secs_f32() / VEIL;
        let t = e.other.as_ref().filter(|_| a > 0.0)?;
        self.ctx.request_repaint();
        Some((t.id(), a.min(1.0)))
    }

    /// The picture of a snap that isn't the one showing (with its text and
    /// stickers while they're hidden, without them while they show).
    pub fn other(&self, p: &Path) -> Option<TextureId> {
        self.cache.get(p)?.other.as_ref().map(|t| t.id())
    }

    /// The hidden snap `p` without its text and stickers: the photo, or the
    /// video's first frame.
    pub fn bare(&self, p: &Path) -> Option<(TextureId, Vec2)> {
        if !self.plain(p) {
            return None;
        }
        let v = |s: &[usize; 2]| Vec2::new(s[0] as f32, s[1] as f32);
        match self.cache.get(p) {
            Some(Entry { slot: Slot::Ready(t, s), other: Some(_), .. }) => Some((t.id(), v(s))),
            _ => self.posters.get(p)?.as_ref().map(|(t, s)| (t.id(), v(s))),
        }
    }

    /// Make the hidden video's `bare` picture (its frame at `at` seconds),
    /// once, in the background.
    pub fn want_poster(&mut self, p: &Path, at: f64) {
        if self.posters.contains_key(p) {
            return;
        }
        self.posters.insert(p.to_path_buf(), None);
        let (p, tx, ctx) = (p.to_path_buf(), self.poster_tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let Ok(f) = tv_video::RemoteGrabber::new(false).grab(&p, Some(1024), at) else { return };
            let img = ColorImage::from_rgba_unmultiplied([f.width as usize, f.height as usize], &f.pixels);
            let _ = tx.send((p, img));
            ctx.request_repaint();
        });
    }

    /// `p` has text and stickers over it (once decoded).
    pub fn has_overlay(&self, p: &Path) -> bool {
        self.cache.get(p).is_some_and(|e| e.other.is_some())
    }

    pub fn turns(&self, p: &Path) -> i32 {
        self.cache.get(p).map(|e| e.turns).unwrap_or(0)
    }

    pub fn add_turn(&mut self, p: &Path, d: i32) {
        if let Some(e) = self.cache.get_mut(p) {
            e.turns += d;
        }
    }

    pub fn begin_write(&mut self, p: &Path) {
        *self.writing.entry(p.to_path_buf()).or_default() += 1;
    }

    pub fn is_writing(&self, p: &Path) -> bool {
        self.writing.contains_key(p)
    }

    pub fn end_write(&mut self, p: &Path) {
        if let Some(n) = self.writing.get_mut(p) {
            *n -= 1;
            if *n == 0 {
                self.writing.remove(p);
            }
        }
    }

    pub fn forget(&mut self, p: &Path) {
        self.cache.remove(p);
    }

    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }

    /// Keep only `keep` (and files being written); frees GPU memory of
    /// everything else and drops their queued jobs.
    pub fn retain(&mut self, keep: &[&Path]) {
        let writing = &self.writing;
        self.cache.retain(|k, _| keep.contains(&k.as_path()) || writing.contains_key(k));
        let cache = &self.cache;
        let (m, _) = &*self.queue;
        m.lock().unwrap().retain(|(p, g)| cache.get(p).is_some_and(|e| e.gen == *g));
    }
}

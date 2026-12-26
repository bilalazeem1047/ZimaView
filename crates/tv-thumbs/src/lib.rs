//! Reusable thumbnail cache for Gallery, People and the viewer carousel.
//!
//! - Disk tier: `thumbs.db` in the app data folder (`tv_core::db::default_dir`) on the internal SSD,
//!   256 px short side, JPEG q82. The Takeout drive is only read.
//! - Small ones (128 px, q75) for the most zoomed-out grid levels, made from
//!   the 256 px ones when a cell first asks (`get_small`),
//!   or ahead of time by `warm`.
//! - GPU tier: an LRU of egui textures, renewed by every `get` in a frame.
//!   Until a 256 px one is loaded, a loaded small one stands in for it.
//!
//! Usage, once per frame on the UI thread:
//! ```ignore
//! thumbs.begin_frame();
//! match thumbs.get(&key) { Thumb::Ready { id, size, alpha } => ..., Thumb::Loading => ..., Thumb::Failed => ... }
//! ```

mod gen;
pub mod overlay;
mod pool;
mod shell;
mod store;

pub use gen::{is_video, Provider, SHORT_SIDE, SMALL_SIDE};
pub use image::RgbaImage;

/// Generate a thumbnail straight from the original (no cache). Blocking.
pub fn generate_thumbnail(path: &Path) -> Result<RgbaImage, String> {
    gen::generate(path, None).map_err(|e| e.message().to_string())
}

use egui::{Color32, ColorImage, Context, TextureHandle, TextureId, TextureOptions, Vec2};
use pool::{Done, DoneKind, Job, Pool, Slot};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

/// Bump when generated output changes (size, decoder, orientation fix):
/// every thumbnail, and every cached failure, is then regenerated.
const GEN_VERSION: u64 = 1;
/// Mixed into video keys only, so a change to video thumbnails does not
/// regenerate every photo. 2: first frame via the frame grabber (was shell).
/// 3: HDR (HLG, Dolby Vision) tone-mapped instead of blown out.
const VIDEO_GEN_VERSION: u64 = 3;
/// Seconds a late-arriving thumbnail takes to fade in.
const FADE: f64 = 0.18;
/// Arrivals faster than this after the first request are shown without a fade.
const INSTANT: f64 = 0.09;
/// Upload work per frame: a small thumbnail counts 1, anything else 2.
const UPLOAD_UNITS: usize = 96;

fn fnv(h: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *h ^= *b as u64;
        *h = h.wrapping_mul(0x100000001b3);
    }
}

/// Identifies one version of one file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ThumbKey {
    id: u64,
    pub path: PathBuf,
}

impl ThumbKey {
    /// `ident` must be stable for the file across drive-letter changes when
    /// possible (e.g. `"{volume_guid}|{rel_path}"` for library media).
    /// `size`/`mtime` make edits (rotation) produce a new thumbnail.
    pub fn new(ident: &str, path: impl Into<PathBuf>, size: u64, mtime: i64) -> Self {
        let mut h = 0xcbf29ce484222325u64;
        fnv(&mut h, ident.as_bytes());
        fnv(&mut h, &size.to_le_bytes());
        fnv(&mut h, &mtime.to_le_bytes());
        fnv(&mut h, &GEN_VERSION.to_le_bytes());
        let path = path.into();
        if gen::is_video(&path) {
            fnv(&mut h, &VIDEO_GEN_VERSION.to_le_bytes());
        }
        ThumbKey { id: h, path }
    }

    /// For loose files outside the library (viewer carousel). Stats the file.
    pub fn for_file(path: &Path) -> Option<Self> {
        let md = std::fs::metadata(path).ok()?;
        let mtime = md
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Some(Self::for_listed(path, md.len(), mtime))
    }

    /// `for_file` with the size and modified time already known (from a
    /// folder listing), so the file isn't opened.
    pub fn for_listed(path: &Path, size: u64, mtime: i64) -> Self {
        let ident = path.to_string_lossy().to_lowercase();
        Self::new(&ident, path, size, mtime)
    }

    pub fn id(&self) -> u64 {
        self.id
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Thumb {
    /// `size` in pixels (already EXIF-oriented). `alpha` is the fade-in, 0..=1.
    Ready { id: TextureId, size: Vec2, alpha: f32 },
    Loading,
    Failed,
}

struct Tex {
    handle: TextureHandle,
    size: Vec2,
    born: f64,
    instant: bool,
    used: u64,
}

pub struct ThumbCache {
    ctx: Context,
    pool: Pool,
    rx: Receiver<Done>,
    tex: HashMap<Slot, Tex>,
    /// key -> (error, when). Retried after a minute (drive may be plugged back in).
    failed: HashMap<u64, (String, f64)>,
    /// key -> time first requested
    inflight: HashMap<Slot, f64>,
    frame: u64,
    seq: u64,
    now: f64,
    /// Max textures kept on the GPU, counted in 256 px ones (~350 KB each at
    /// 256x341). A small one counts a quarter, so about 2000 of those fit:
    /// three screenfuls at the densest level.
    pub gpu_cap: usize,
    /// Thumbnails the app put in place of the file's own (a trimmed video
    /// starts later), by lower-cased path.
    overrides: HashMap<String, (TextureHandle, Vec2)>,
    /// Keys that moved (`rekey`): old id -> what it is now.
    moved: HashMap<u64, u64>,
}

pub const TEX_OPTIONS: TextureOptions = TextureOptions {
    magnification: egui::TextureFilter::Linear,
    minification: egui::TextureFilter::Linear,
    wrap_mode: egui::TextureWrapMode::ClampToEdge,
    mipmap_mode: Some(egui::TextureFilter::Linear),
};

impl ThumbCache {
    /// Opens or creates `dir/thumbs.db` and starts the workers.
    pub fn new(ctx: &Context, dir: &Path) -> anyhow::Result<Self> {
        let (tx, rx) = channel();
        let c2 = ctx.clone();
        let pool = Pool::new(&dir.join("thumbs.db"), tx, Box::new(move || c2.request_repaint()))?;
        Ok(ThumbCache {
            ctx: ctx.clone(),
            pool,
            rx,
            tex: HashMap::new(),
            failed: HashMap::new(),
            inflight: HashMap::new(),
            frame: 1,
            seq: 0,
            now: 0.0,
            gpu_cap: 500,
            overrides: HashMap::new(),
            moved: HashMap::new(),
        })
    }

    /// Extra generator tried first on the slow path (e.g. tv-video frame grab).
    pub fn set_provider(&self, p: Option<Arc<Provider>>) {
        self.pool.set_provider(p);
    }

    /// Call once per frame before any `get`. Uploads finished thumbnails
    /// (bounded per frame to avoid hitches) and evicts unused textures.
    pub fn begin_frame(&mut self) {
        self.frame += 1;
        self.pool.set_frame(self.frame);
        self.now = self.ctx.input(|i| i.time);
        let start = std::time::Instant::now();
        let mut units = 0;
        while units < UPLOAD_UNITS && start.elapsed().as_micros() < 5000 {
            let Ok(d) = self.rx.try_recv() else { break };
            units += if d.key.1 && matches!(d.kind, DoneKind::Ready(..)) { 1 } else { 2 };
            let requested = self.inflight.remove(&d.key);
            match d.kind {
                DoneKind::Ready(img, [w, h]) => {
                    let size = Vec2::new(w as f32, h as f32);
                    let ci = ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw());
                    let handle = self.ctx.load_texture(format!("thumb-{:x}{}", d.key.0, if d.key.1 { "-small" } else { "" }), ci, TEX_OPTIONS);
                    // taking over from the small one: a fade would blink the cell
                    let stood_in = !d.key.1 && self.tex.contains_key(&(d.key.0, true));
                    let instant = stood_in || requested.map(|t| self.now - t < INSTANT).unwrap_or(false);
                    self.tex.insert(d.key, Tex { handle, size, born: self.now, instant, used: self.frame });
                }
                DoneKind::Failed(e) => {
                    self.failed.insert(d.key.0, (e, self.now));
                }
                DoneKind::Dropped => {}
            }
        }
        if units >= UPLOAD_UNITS {
            self.ctx.request_repaint();
        }
        // in quarters of a 256 px texture
        let cost = |slot: &Slot| if slot.1 { 1 } else { 4 };
        let mut total: usize = self.tex.keys().map(cost).sum();
        if total > self.gpu_cap * 4 {
            let mut old: Vec<(u64, Slot)> =
                self.tex.iter().filter(|(_, t)| t.used + 2 < self.frame).map(|(k, t)| (t.used, *k)).collect();
            old.sort_unstable();
            for (_, k) in old {
                if total <= self.gpu_cap * 4 {
                    break;
                }
                self.tex.remove(&k);
                total -= cost(&k);
            }
        }
    }

    fn request(&mut self, key: &ThumbKey, small: bool, hot: bool) {
        let slot = (self.id_of(key), small);
        if self.inflight.contains_key(&slot) {
            self.pool.touch(slot, self.frame, hot);
            return;
        }
        self.seq += 1;
        self.inflight.insert(slot, self.now);
        self.pool.submit(Job { key: slot, path: key.path.clone(), frame: self.frame, seq: self.seq, hot });
    }

    /// A file's date changed, not its picture: what was loaded as `old` is
    /// `new`'s now, and whoever still asks for `old` is given `new` (nothing
    /// is made again).
    pub fn rekey(&mut self, old: &ThumbKey, new: &ThumbKey) {
        if old.id == new.id {
            return;
        }
        for to in self.moved.values_mut().filter(|to| **to == old.id) {
            *to = new.id;
        }
        self.moved.insert(old.id, new.id);
        self.moved.remove(&new.id);
        for small in [false, true] {
            if let Some(t) = self.tex.remove(&(old.id, small)) {
                self.tex.insert((new.id, small), t);
            }
        }
        self.failed.remove(&old.id);
        rekey_faces(old.id, new.id);
    }

    fn id_of(&self, key: &ThumbKey) -> u64 {
        self.moved.get(&key.id).copied().unwrap_or(key.id)
    }

    /// The thumbnail for a visible item; requests it if needed. Requests made
    /// earlier in a frame are served first, so call in visual order.
    pub fn get(&mut self, key: &ThumbKey) -> Thumb {
        if let Some((h, s)) = self.override_of(key) {
            return Thumb::Ready { id: h.id(), size: s, alpha: 1.0 };
        }
        self.get_raw(key)
    }

    /// Like `get`, for cells no bigger than `SMALL_SIDE` pixels: the small
    /// thumbnail is enough, though a loaded 256 px one is used as it is.
    pub fn get_small(&mut self, key: &ThumbKey) -> Thumb {
        if let Some((h, s)) = self.override_of(key) {
            return Thumb::Ready { id: h.id(), size: s, alpha: 1.0 };
        }
        let id = self.id_of(key);
        if let Some(t) = self.shown((id, false)).or_else(|| self.shown((id, true))) {
            return t;
        }
        if self.failed_lately(id) {
            return Thumb::Failed;
        }
        self.request(key, true, true);
        Thumb::Loading
    }

    /// Like `get`, but the item's own thumbnail even when an edited one
    /// stands in for it (to draw the edit over it again).
    pub fn get_raw(&mut self, key: &ThumbKey) -> Thumb {
        let id = self.id_of(key);
        if let Some(t) = self.shown((id, false)) {
            return t;
        }
        let failed = self.failed_lately(id);
        if !failed {
            self.request(key, false, true);
        }
        // the small one stands in meanwhile
        self.shown((id, true)).unwrap_or(if failed { Thumb::Failed } else { Thumb::Loading })
    }

    /// A loaded texture as `get` hands it out, kept alive this frame.
    fn shown(&mut self, slot: Slot) -> Option<Thumb> {
        let t = self.tex.get_mut(&slot)?;
        t.used = self.frame;
        let alpha = if t.instant {
            1.0
        } else {
            let a = ((self.now - t.born) / FADE).clamp(0.0, 1.0) as f32;
            if a < 1.0 {
                self.ctx.request_repaint();
            }
            1.0 - (1.0 - a) * (1.0 - a) // ease-out
        };
        Some(Thumb::Ready { id: t.handle.id(), size: t.size, alpha })
    }

    /// Failed within the last minute (an older failure is forgotten, to retry).
    fn failed_lately(&mut self, id: u64) -> bool {
        match self.failed.get(&id) {
            Some((_, t)) if self.now - t < 60.0 => true,
            Some(_) => {
                self.failed.remove(&id);
                false
            }
            None => false,
        }
    }

    /// Low-priority background request (never dropped). For covers and the
    /// rows just past the viewport.
    pub fn prefetch(&mut self, key: &ThumbKey) {
        let id = self.id_of(key);
        if self.tex.contains_key(&(id, false)) || self.failed.contains_key(&id) {
            return;
        }
        self.request(key, false, false);
    }

    /// A loaded texture without requesting anything; keeps it alive this frame.
    /// The viewer can show this instantly while the full image decodes.
    pub fn texture(&mut self, key: &ThumbKey) -> Option<(TextureHandle, Vec2)> {
        if let Some(o) = self.override_of(key) {
            return Some(o);
        }
        self.texture_raw(key)
    }

    /// Like `texture`, but the item's own thumbnail even when an edited
    /// one stands in for it.
    pub fn texture_raw(&mut self, key: &ThumbKey) -> Option<(TextureHandle, Vec2)> {
        let id = self.id_of(key);
        let slot = (id, !self.tex.contains_key(&(id, false)));
        let t = self.tex.get_mut(&slot)?;
        t.used = self.frame;
        Some((t.handle.clone(), t.size))
    }

    /// The texture of `key`'s edited thumbnail, if it has one: to tell when a
    /// new one has taken its place.
    pub fn override_id(&self, key: &ThumbKey) -> Option<TextureId> {
        self.override_of(key).map(|(h, _)| h.id())
    }

    /// `key`'s item shows an edited thumbnail of its own (`set_override`).
    pub fn overridden(&self, key: &ThumbKey) -> bool {
        self.override_of(key).is_some()
    }

    fn override_of(&self, key: &ThumbKey) -> Option<(TextureHandle, Vec2)> {
        if self.overrides.is_empty() {
            return None;
        }
        self.overrides.get(&key.path.to_string_lossy().to_lowercase()).cloned()
    }

    /// Show `img` as `path`'s thumbnail (None: its own again).
    pub fn set_override(&mut self, path: &Path, img: Option<egui::ColorImage>) {
        let k = path.to_string_lossy().to_lowercase();
        match img {
            Some(img) => {
                let size = Vec2::new(img.resolution()[0] as f32, img.resolution()[1] as f32);
                let h = self.ctx.load_texture(format!("thumb-override:{k}"), img, TEX_OPTIONS);
                self.overrides.insert(k, (h, size));
            }
            None => {
                self.overrides.remove(&k);
            }
        }
        self.ctx.request_repaint();
    }

    pub fn failure(&self, key: &ThumbKey) -> Option<&str> {
        self.failed.get(&key.id).map(|(s, _)| s.as_str())
    }

    /// Forget a GPU texture (e.g. after the file was edited and the caller
    /// has no new size/mtime yet). The disk entry is keyed by version and stays.
    pub fn forget(&mut self, key: &ThumbKey) {
        self.tex.remove(&(key.id, false));
        self.tex.remove(&(key.id, true));
        self.failed.remove(&key.id);
    }
}

/// Square (or any aspect) center-crop UV for drawing `img` into `cell`.
/// `bias_y` 0.5 = centered; lower values keep more of the top (faces in portraits).
pub fn cover_uv(img: Vec2, cell: Vec2, bias_y: f32) -> egui::Rect {
    let (ia, ca) = (img.x / img.y.max(1.0), cell.x / cell.y.max(1.0));
    if ia > ca {
        let w = ca / ia;
        let x0 = (1.0 - w) * 0.5;
        egui::Rect::from_min_max(egui::pos2(x0, 0.0), egui::pos2(x0 + w, 1.0))
    } else {
        let h = ia / ca;
        let y0 = (1.0 - h) * bias_y.clamp(0.0, 1.0);
        egui::Rect::from_min_max(egui::pos2(0.0, y0), egui::pos2(1.0, y0 + h))
    }
}

/// Faces to centre people's round covers on: (thumbnail id, person's
/// name) -> the face's box in 0..1 of the upright picture.
/// (cover thumbnail id, person name) -> face box (0..1 of the picture).
pub type CoverFaces = HashMap<(u64, String), [f32; 4]>;

static COVER_FACES: std::sync::RwLock<Option<CoverFaces>> = std::sync::RwLock::new(None);

pub fn set_cover_faces(faces: HashMap<(u64, String), [f32; 4]>) {
    if let Ok(mut g) = COVER_FACES.write() {
        *g = Some(faces);
    }
}

/// The part of a person's cover to show in a `cell`: zoomed in on their
/// face when it is known, else as `cover_uv`.
pub fn avatar_uv(key: &ThumbKey, name: &str, img: Vec2, cell: Vec2, bias_y: f32) -> egui::Rect {
    let face = COVER_FACES.read().ok().and_then(|g| g.as_ref().and_then(|m| m.get(&(key.id, name.to_string())).copied()));
    match face {
        Some(f) => face_uv(f, img, cell),
        None => cover_uv(img, cell, bias_y),
    }
}

/// One face box for a cover (a cover just picked), kept with the rest.
pub fn set_cover_face(key: u64, name: &str, face: [f32; 4]) {
    if let Ok(mut g) = COVER_FACES.write() {
        g.get_or_insert_with(HashMap::new).insert((key, name.to_string()), face);
    }
}

/// Sharp face-zoomed covers: a cover zoomed in on a face asks for one
/// (`sharp_asks`); the app cuts that part out of the photo itself and hands
/// it back (`set_sharp`). Until then the thumbnail is zoomed instead.
struct Sharp {
    /// (cover thumbnail id, name) -> (the cut, the part of the photo it is, last drawn)
    tex: HashMap<(u64, String), (egui::TextureHandle, egui::Rect, std::time::Instant)>,
    asks: HashMap<(u64, String), egui::Rect>,
}

static SHARP: std::sync::Mutex<Option<Sharp>> = std::sync::Mutex::new(None);

/// Face boxes and sharp covers follow a thumbnail whose id moved.
fn rekey_faces(old: u64, new: u64) {
    if let Ok(mut g) = COVER_FACES.write() {
        if let Some(m) = g.as_mut() {
            let mine: Vec<_> = m.iter().filter(|(k, _)| k.0 == old).map(|(k, f)| (k.1.clone(), *f)).collect();
            m.extend(mine.into_iter().map(|(name, f)| ((new, name), f)));
        }
    }
    if let Ok(mut g) = SHARP.lock() {
        if let Some(s) = g.as_mut() {
            let mine: Vec<_> = s.tex.keys().filter(|k| k.0 == old).cloned().collect();
            for k in mine {
                if let Some(v) = s.tex.remove(&k) {
                    s.tex.insert((new, k.1), v);
                }
            }
        }
    }
}

/// What to draw a person's round cover with: their face cut sharp from
/// the photo when there is one (asking for it when not), else the
/// thumbnail (`thumb`, `img` its size) as `avatar_uv`.
/// `edited`: the thumbnail is the item as edited (cropped, turned): its
/// face box and the photo's own pixels no longer match it, so it is
/// shown whole, as `cover_uv`.
pub fn avatar_tex(key: &ThumbKey, name: &str, thumb: egui::TextureId, img: Vec2, cell: Vec2, bias_y: f32, edited: bool) -> (egui::TextureId, egui::Rect) {
    if edited {
        return (thumb, cover_uv(img, cell, bias_y));
    }
    let face = COVER_FACES.read().ok().and_then(|g| g.as_ref().and_then(|m| m.get(&(key.id, name.to_string())).copied()));
    let Some(f) = face else { return (thumb, cover_uv(img, cell, bias_y)) };
    let uv = face_uv(f, img, cell);
    let Ok(mut g) = SHARP.lock() else { return (thumb, uv) };
    let s = g.get_or_insert_with(|| Sharp { tex: HashMap::new(), asks: HashMap::new() });
    let k = (key.id, name.to_string());
    if let Some((t, part, used)) = s.tex.get_mut(&k) {
        let same = (part.min - uv.min).length() < 2e-3 && (part.max - uv.max).length() < 2e-3;
        if same {
            *used = std::time::Instant::now();
            return (t.id(), egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)));
        }
    }
    s.asks.insert(k, uv);
    (thumb, uv)
}

/// The sharp covers asked for since last time: (thumbnail id, name, part).
pub fn sharp_asks() -> Vec<(u64, String, egui::Rect)> {
    let Ok(mut g) = SHARP.lock() else { return Vec::new() };
    let Some(s) = g.as_mut() else { return Vec::new() };
    s.asks.drain().map(|((id, n), r)| (id, n, r)).collect()
}

/// A sharp cover cut (see `avatar_tex`); ones not drawn for a minute go.
pub fn set_sharp(key: u64, name: String, part: egui::Rect, tex: egui::TextureHandle) {
    if let Ok(mut g) = SHARP.lock() {
        let s = g.get_or_insert_with(|| Sharp { tex: HashMap::new(), asks: HashMap::new() });
        s.tex.retain(|_, (_, _, used)| used.elapsed().as_secs() < 60);
        s.tex.insert((key, name), (tex, part, std::time::Instant::now()));
    }
}

/// A box around the face (about twice its size, the face a little above
/// the middle), the cell's shape, kept inside the picture.
pub fn face_uv(f: [f32; 4], img: Vec2, cell: Vec2) -> egui::Rect {
    let (iw, ih) = (img.x.max(1.0), img.y.max(1.0));
    // face in pixels
    let (fx, fy, fw, fh) = (f[0] * iw, f[1] * ih, f[2] * iw, f[3] * ih);
    let ca = cell.x / cell.y.max(1.0);
    let side = fw.max(fh) * 2.2;
    let (mut w, mut h) = if ca >= 1.0 { (side * ca, side) } else { (side, side / ca) };
    // never past the picture: shrink to fit, keeping the cell's shape
    let k = (iw / w).min(ih / h).min(1.0);
    w *= k;
    h *= k;
    let cx = fx + fw / 2.0;
    let cy = fy + fh * 0.6;
    let x0 = (cx - w / 2.0).clamp(0.0, iw - w);
    let y0 = (cy - h / 2.0).clamp(0.0, ih - h);
    egui::Rect::from_min_max(egui::pos2(x0 / iw, y0 / ih), egui::pos2((x0 + w) / iw, (y0 + h) / ih))
}

/// Reads and writes stored thumbnails directly (for jobs off the UI thread).
pub struct StoreReader(store::Store);

impl StoreReader {
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        Ok(StoreReader(store::Store::open(&dir.join("thumbs.db"))?))
    }

    /// The stored thumbnail, upright.
    pub fn get(&self, key: &ThumbKey) -> Option<RgbaImage> {
        match self.0.get(key.id).ok()?? {
            store::Hit::Data(b) => gen::decode_jpeg(&b).ok(),
            store::Hit::Failed(_) => None,
        }
    }

    /// Makes the thumbnail from the original (videos: their first frame,
    /// through `provider`), stores it and returns it.
    pub fn make(&self, key: &ThumbKey, provider: Option<&Provider>) -> Option<RgbaImage> {
        match gen::generate(&key.path, provider) {
            Ok(img) => {
                if let Ok(j) = gen::encode_jpeg(&img, 82) {
                    let _ = self.0.put(key.id, img.width(), img.height(), &j);
                }
                Some(img)
            }
            Err(e) => {
                let _ = self.0.put_failed(key.id, e.message());
                None
            }
        }
    }
}

/// White tint with the given opacity, for fading textures in.
pub fn tint(alpha: f32) -> Color32 {
    Color32::from_white_alpha((alpha.clamp(0.0, 1.0) * 255.0) as u8)
}

/// The thumbnail cache on disk: bytes it takes (with its journal), how many
/// thumbnails it holds, and how many of `ids` still lack one, in either
/// size, that it hasn't given up on. An error when it can't be read: that isn't an empty cache.
pub fn cache_stats(dir: &Path, ids: &std::collections::HashSet<u64>) -> anyhow::Result<(u64, usize, usize)> {
    let bytes = ["thumbs.db", "thumbs.db-wal", "thumbs.db-shm"].iter().filter_map(|f| std::fs::metadata(dir.join(f)).ok()).map(|m| m.len()).sum();
    let have = store::Store::open(&dir.join("thumbs.db"))?.stored()?;
    Ok((bytes, have.values().filter(|s| s.made).count(), ids.iter().filter(|k| !have.get(k).is_some_and(|s| s.done())).count()))
}

/// Deletes these thumbnails from the cache (a missing cache is fine).
pub fn remove_cached(dir: &Path, ids: &[u64]) -> anyhow::Result<()> {
    if !dir.join("thumbs.db").exists() {
        return Ok(());
    }
    store::Store::open(&dir.join("thumbs.db"))?.remove(ids)
}

/// Deletes every stored thumbnail (the file stays, nearly empty).
pub fn clear_cache(dir: &Path) -> anyhow::Result<()> {
    store::Store::open(&dir.join("thumbs.db"))?.clear()
}

/// Width and height of every thumbnail `dir/thumbs.db` has, by key id.
/// Slow (walks both tables): call on a thread.
pub fn shapes(dir: &Path) -> anyhow::Result<HashMap<u64, (u32, u32)>> {
    if !dir.join("thumbs.db").exists() {
        return Ok(HashMap::new());
    }
    store::Store::open(&dir.join("thumbs.db"))?.shapes()
}

/// Makes and stores every thumbnail in `keys` that `dir/thumbs.db` doesn't
/// have yet, in both sizes (blocking; `threads` workers). An item lacking
/// just the small one gets it from its stored thumbnail, without its file.
/// `progress(done, total)` is called as items finish, each counted once
/// whatever it lacked. Returns (made, failed).
pub fn warm(
    dir: &Path,
    keys: Vec<ThumbKey>,
    provider: Option<Arc<Provider>>,
    threads: usize,
    progress: &(dyn Fn(usize, usize) + Sync),
    stop: &(dyn Fn() -> bool + Sync),
    waiting: &(dyn Fn(Option<&Path>) + Sync),
) -> anyhow::Result<(usize, usize)> {
    let db = dir.join("thumbs.db");
    store::Store::create(&db)?;
    let have = store::Store::open(&db)?.stored()?;
    // thumbnails nothing in the library uses any more (deleted files, older
    // generator versions) go, so the cache doesn't only ever grow
    let wanted: std::collections::HashSet<u64> = keys.iter().map(|k| k.id).collect();
    let stale: Vec<u64> = have.keys().filter(|k| !wanted.contains(k)).copied().collect();
    if !stale.is_empty() {
        store::Store::open(&db)?.remove(&stale)?;
    }
    fill(dir, keys, provider, threads, progress, stop, waiting)
}

/// [`warm`] for just these keys: it never removes any.
pub fn fill(
    dir: &Path,
    keys: Vec<ThumbKey>,
    provider: Option<Arc<Provider>>,
    threads: usize,
    progress: &(dyn Fn(usize, usize) + Sync),
    stop: &(dyn Fn() -> bool + Sync),
    waiting: &(dyn Fn(Option<&Path>) + Sync),
) -> anyhow::Result<(usize, usize)> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let db = dir.join("thumbs.db");
    store::Store::create(&db)?;
    let have = store::Store::open(&db)?.stored()?;
    let mut seen = std::collections::HashSet::new();
    let todo: Vec<ThumbKey> = keys.into_iter().filter(|k| !have.get(&k.id).is_some_and(|s| s.done()) && seen.insert(k.id)).collect();
    let total = todo.len();
    let (next, done, made, failed) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    progress(0, total);
    std::thread::scope(|s| {
        for _ in 0..threads.max(1) {
            let Ok(store) = store::Store::open(&db) else { continue };
            let (todo, have, next, done, made, failed, provider) = (&todo, &have, &next, &done, &made, &failed, provider.clone());
            s.spawn(move || {
                // small ones are written many at a time
                let mut small = SmallBatch { store: &store, rows: Vec::new() };
                loop {
                    if stop() {
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(k) = todo.get(i) else { break };
                    if have.contains_key(&k.id) {
                        if let Ok(Some(store::Hit::Data(b))) = store.get(k.id) {
                            if let Ok(img) = gen::decode_jpeg(&b) {
                                small.add(k.id, &img);
                                made.fetch_add(1, Ordering::Relaxed);
                                progress(done.fetch_add(1, Ordering::Relaxed) + 1, total);
                                continue;
                            }
                        }
                        // unreadable: both are made again
                    }
                    // a drive that drops out mid-build: wait for it instead of
                    // counting its files as failed
                    let drive = k.path.ancestors().last().map(Path::to_path_buf).unwrap_or_default();
                    let gone = || !drive.as_os_str().is_empty() && !drive.exists();
                    let res = loop {
                        let mut waited = false;
                        while gone() {
                            if stop() {
                                return;
                            }
                            waiting(Some(&drive));
                            waited = true;
                            std::thread::sleep(std::time::Duration::from_millis(500));
                        }
                        if waited {
                            waiting(None);
                        }
                        let r = gen::generate(&k.path, provider.as_deref());
                        if matches!(&r, Err(e) if !matches!(e, gen::GenError::Decode(_))) && gone() {
                            continue;
                        }
                        break r;
                    };
                    match res {
                        Ok(img) => {
                            if let Ok(jpeg) = gen::encode_jpeg(&img, 82) {
                                let _ = store.put(k.id, img.width(), img.height(), &jpeg);
                                small.add(k.id, &img);
                            }
                            made.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            if let gen::GenError::Decode(m) = &e {
                                let _ = store.put_failed(k.id, m);
                            }
                            failed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    progress(done.fetch_add(1, Ordering::Relaxed) + 1, total);
                }
            });
        }
    });
    Ok((made.into_inner(), failed.into_inner()))
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    /// Runs frames until `done` says the workers have delivered.
    fn until(c: &mut ThumbCache, mut done: impl FnMut(&mut ThumbCache) -> bool) {
        for _ in 0..500 {
            c.begin_frame();
            if done(c) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("nothing arrived");
    }

    #[test]
    fn small_stands_in_for_the_big_one() {
        let dir = std::env::temp_dir().join(format!("tv-thumbs-standin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join("thumbs.db");
        store::Store::create(&db).unwrap();
        let key = ThumbKey::new("a", "a.jpg", 1, 1);
        let jpeg = gen::encode_jpeg(&RgbaImage::new(341, 256), 82).unwrap();
        store::Store::open(&db).unwrap().put(key.id, 341, 256, &jpeg).unwrap();

        let mut c = ThumbCache::new(&Context::default(), &dir).unwrap();
        until(&mut c, |c| matches!(c.get_small(&key), Thumb::Ready { .. }));
        assert!(!c.tex.contains_key(&(key.id, false)) && c.inflight.is_empty());

        let Thumb::Ready { id: small, size, .. } = c.get(&key) else { panic!("no stand-in") };
        assert_eq!(size, Vec2::new(341.0, 256.0));
        assert!(c.inflight.contains_key(&(key.id, false)));

        until(&mut c, |c| c.tex.contains_key(&(key.id, false)));
        let Thumb::Ready { id, alpha, .. } = c.get(&key) else { panic!("gone") };
        assert!(id != small && alpha == 1.0);

        // the writer thread gets to the small one in its own time
        let s = store::Store::open(&db).unwrap();
        until(&mut c, |_| s.get_small(key.id).unwrap().is_some());
        drop((s, c));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Small thumbnails on their way to the store; what is left is written
/// when it goes, however its worker ends.
struct SmallBatch<'a> {
    store: &'a store::Store,
    rows: Vec<(u64, u32, u32, Vec<u8>)>,
}

impl SmallBatch<'_> {
    fn add(&mut self, id: u64, full: &RgbaImage) {
        if let Ok(j) = gen::encode_jpeg(&gen::shrink(full), 75) {
            self.rows.push((id, full.width(), full.height(), j));
        }
        if self.rows.len() >= 64 {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if !self.rows.is_empty() {
            let _ = self.store.put_small_many(&self.rows);
            self.rows.clear();
        }
    }
}

impl Drop for SmallBatch<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod warm_tests {
    use super::*;

    #[test]
    fn fill_leaves_the_others() {
        let dir = std::env::temp_dir().join(format!("tv-thumbs-fill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join("thumbs.db");
        store::Store::create(&db).unwrap();
        let s = store::Store::open(&db).unwrap();
        let other = ThumbKey::new("other", dir.join("other.jpg"), 1, 1);
        s.put(other.id, 341, 256, &[7]).unwrap();
        let new = ThumbKey::new("new", dir.join("new.png"), 1, 1);
        RgbaImage::new(600, 400).save(&new.path).unwrap();
        assert_eq!(fill(&dir, vec![new.clone()], None, 2, &|_, _| {}, &|| false, &|_| {}).unwrap(), (1, 0));
        assert!(s.get_small(new.id).unwrap().is_some());
        assert!(matches!(s.get(other.id).unwrap(), Some(store::Hit::Data(d)) if d == [7]));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn warm_adds_missing_small_ones() {
        let dir = std::env::temp_dir().join(format!("tv-thumbs-warm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join("thumbs.db");
        store::Store::create(&db).unwrap();
        let s = store::Store::open(&db).unwrap();
        // one stored without its small one (its file is gone), one that
        // can't be read, one new
        let (old, bad) = (ThumbKey::new("old", dir.join("old.jpg"), 1, 1), ThumbKey::new("bad", dir.join("bad.jpg"), 1, 1));
        let jpeg = gen::encode_jpeg(&RgbaImage::new(341, 256), 82).unwrap();
        s.put(old.id, 341, 256, &jpeg).unwrap();
        s.put_failed(bad.id, "no").unwrap();
        let new = ThumbKey::new("new", dir.join("new.png"), 1, 1);
        RgbaImage::new(600, 400).save(&new.path).unwrap();
        let ids = [old.id, bad.id, new.id].into_iter().collect();
        let stats = || cache_stats(&dir, &ids).map(|(_, n, missing)| (n, missing)).unwrap();
        assert_eq!(stats(), (1, 2));

        let run = || warm(&dir, vec![old.clone(), bad.clone(), new.clone()], None, 2, &|_, _| {}, &|| false, &|_| {}).unwrap();
        assert_eq!(run(), (2, 0));
        assert_eq!(stats(), (2, 0));
        assert_eq!(s.get_small(new.id).unwrap().map(|r| (r.0, r.1)), Some((384, 256)));
        assert!(matches!(s.get(old.id).unwrap(), Some(store::Hit::Data(d)) if d == jpeg));
        assert_eq!(run(), (0, 0));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod face_tests {
    use super::*;

    #[test]
    fn face_box_stays_inside() {
        // a face near the top-left corner of a 400x300 picture
        let r = face_uv([0.0, 0.0, 0.1, 0.1], Vec2::new(400.0, 300.0), Vec2::splat(1.0));
        assert!(r.min.x >= 0.0 && r.min.y >= 0.0 && r.max.x <= 1.0 + 1e-6 && r.max.y <= 1.0 + 1e-6);
        // square on screen
        let (w, h) = (r.width() * 400.0, r.height() * 300.0);
        assert!((w - h).abs() < 0.5, "{w} x {h}");
        // a big face: shrinks to the picture's height
        let r = face_uv([0.3, 0.1, 0.4, 0.8], Vec2::new(400.0, 300.0), Vec2::splat(1.0));
        assert!(r.height() <= 1.0 + 1e-6);
    }
}

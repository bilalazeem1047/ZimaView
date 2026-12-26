//! Smart features: semantic search (MobileCLIP2), faces (SCRFD + ArcFace)
//! and text in photos (Windows OCR). Nothing runs by itself: every job is
//! started from Settings › Smart Features, or from a selection's menu, runs
//! one at a time off the UI thread, and can be stopped.

use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tv_ai::store;
use tv_people::MediaRef;

/// The model downloader, written next to the models and run with PowerShell.
const GET_MODELS: &str = include_str!("../../get-models.ps1");
/// Long side photos are read at for faces.
const FACE_SIDE: u32 = 1600;
/// Takeout-tagged photos sampled per person to learn their face.
const SEEDS_PER_PERSON: usize = 60;
/// A face counts for Only Them when it is at least this tall (of the photo).
pub(super) const FACE_MIN_H: f32 = 0.05;

/// What a download or a delete is for: each feature's models come and go
/// on their own (the GPU runtime both need comes with the first).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Pack {
    Search,
    Faces,
}

impl Pack {
    pub fn files(self) -> &'static [&'static str] {
        match self {
            Pack::Search => tv_ai::CLIP_FILES,
            Pack::Faces => tv_ai::FACE_FILES,
        }
    }

    fn arg(self) -> &'static str {
        match self {
            Pack::Search => "search",
            Pack::Faces => "faces",
        }
    }

    fn other(self) -> Pack {
        match self {
            Pack::Search => Pack::Faces,
            Pack::Faces => Pack::Search,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum JobKind {
    Download(Pack),
    Clip,
    FaceSeed,
    FaceScan,
    FaceSelection,
    Ocr,
}

pub(super) enum JobEnd {
    Done(String),
    Failed(String),
    /// Faces to review (the selection's).
    Review(Vec<i64>),
}

pub(super) struct Job {
    pub kind: JobKind,
    pub done: Arc<AtomicUsize>,
    pub total: Arc<AtomicUsize>,
    pub cancel: Arc<AtomicBool>,
    pub note: Arc<Mutex<String>>,
    rx: Receiver<JobEnd>,
}

/// What a photo's faces say, for Only Them: who each is (confirmed, or the
/// guess) and how tall it is in the photo.
pub(super) type FacesOf = HashMap<String, Vec<(Option<String>, f32)>>;

/// The semantic query worker: text in, a unit vector out.
struct SemWorker {
    tx: Sender<String>,
    rx: Receiver<(String, Result<Vec<f32>, String>)>,
}

/// A sharp cover cut to make: (thumbnail id, name, part of the photo, its file).
type SharpJob = (u64, String, egui::Rect, PathBuf);
/// And made: (thumbnail id, name, part, the cut).
type SharpDone = (u64, String, egui::Rect, Option<egui::ColorImage>);
/// A cover's face: (thumbnail id, name, its box).
type CoverFace = (u64, String, [f32; 4]);

type Counts = (i64, i64, i64, i64, i64, i64);
/// An auto-add run: its id, and each face's (person, media) named.
pub(super) type AutoRun = (i64, Vec<(String, String)>);

/// More of what ai.db holds: photos learned from (their people's tags),
/// and about how much each feature's data takes (bytes).
#[derive(Clone, Copy, Default)]
pub(super) struct Extra {
    /// How much of the search index, the photos looked at for faces and
    /// those read for text belongs to hidden folders.
    pub hidden_clip: i64,
    pub hidden_looked: i64,
    pub hidden_ocr: i64,
    pub seeded: i64,
    pub clip_b: i64,
    pub faces_b: i64,
    pub ocr_b: i64,
    /// The last auto-add run still undoable: (its id, faces).
    pub last_auto: Option<(i64, i64)>,
}

/// What an Auto-add Undo takes back: (name, media), and the library rows of
/// hidden folders' items.
pub(super) type AutoUndone = (Vec<(String, String)>, Vec<MediaRef>);

pub(super) enum Sem {
    Ready(Arc<HashMap<i64, f32>>),
    Wait,
    Off,
}

pub(super) struct AiState {
    pub job: Option<Job>,
    /// (clip vectors, faces, named faces, photos looked at for faces,
    /// people with samples, photos read for text)
    pub counts: Counts,
    pub extra: Extra,
    /// Face review shows each guess's accuracy rating (kept as the
    /// `show-accuracy` file in the data folder).
    pub show_acc: bool,
    /// Auto-adding sure guesses (see `auto_add_faces`): who and which photos.
    pub auto_rx: Option<Receiver<AutoRun>>,
    /// An auto-add Undo running: the people it had added (name, media).
    pub auto_undo_rx: Option<Receiver<AutoUndone>>,
    /// The next faces-named pass skips Auto-add (an Auto-add run or its
    /// Undo caused it).
    pub skip_auto: bool,
    /// This launch's own auto-add ran (it waits for the face review to
    /// have been opened, see `review_opened`).
    pub auto_started: bool,
    /// A face review page was opened this launch: the launch's auto-add
    /// runs only after that (the owner's rule), never just for starting up.
    pub review_opened: bool,
    /// Auto Detect Faces finished: its sure guesses auto-added (run id,
    /// faces named) and how many of its faces are left to review, read
    /// before the review opens (and the faces it found).
    pub detect_rx: Option<(Receiver<(i64, Vec<(String, String)>, usize)>, Vec<i64>)>,
    /// Photos Learn Assigned Faces would learn from.
    pub seed_total: i64,
    /// The counts have been read at least once (until then they show as loading).
    pub counts_known: bool,
    counts_rx: Option<Receiver<(Counts, Extra)>>,
    pub counts_at: f64,
    /// Model files not there yet: (search, faces).
    pub missing: (Vec<String>, Vec<String>),
    pub missing_at: f64,
    /// Settings asks before deleting these models.
    pub confirm_delete: Option<Pack>,
    /// Settings' Delete for a feature (0 search, 1 faces, 2 text): asking
    /// what to delete, then (`ask_data`) before deleting its data.
    pub ask_del: Option<u8>,
    pub ask_data: Option<u8>,
    /// A feature's data being deleted (which, when done).
    data_rx: Option<Receiver<u8>>,
    /// Smart Features' content height (the card grows to fit it).
    pub page_h: f32,
    // ---- semantic search
    pub index: Option<Arc<store::ClipIndex>>,
    index_rx: Option<Receiver<Option<store::ClipIndex>>>,
    /// ai.db was read for the index (none there: no semantic search).
    index_tried: bool,
    sem: Option<SemWorker>,
    /// text -> (thumbnail key -> similarity)
    pub sem_scores: HashMap<String, Arc<HashMap<i64, f32>>>,
    pub sem_wait: Option<String>,
    pub sem_err: Option<String>,
    /// Bumped when a query's scores arrive (the search re-runs).
    pub sem_gen: u64,
    // ---- faces
    pub faces_of: Arc<FacesOf>,
    faces_rx: Option<Receiver<(FacesOf, tv_thumbs::CoverFaces, std::collections::HashSet<i64>)>>,
    /// Thumbnail keys the face scan has looked at (for "no faces").
    pub looked: std::collections::HashSet<i64>,
    /// Photos looked at for faces when they were read (another process may add more).
    face_n: i64,
    /// A check whether ai.db grew under us: (search index, faces, text) stale.
    fresh_rx: Option<Receiver<(bool, bool, bool)>>,
    fresh_at: Option<std::time::Instant>,
    // ---- text (OCR)
    pub ocr: Option<Arc<HashMap<i64, String>>>,
    ocr_rx: Option<Receiver<HashMap<i64, String>>>,
    /// Faces were read once at start.
    started: bool,
    // ---- covers
    /// Sharp cover cuts being made (thumbnail id, name), and the worker.
    sharp_pending: std::collections::HashSet<(u64, String)>,
    /// Sharp cuts that couldn't be made (not asked again), and when each was
    /// last asked (a cover whose part keeps moving asks at most once a second).
    sharp_failed: std::collections::HashSet<(u64, String)>,
    sharp_asked: HashMap<(u64, String), std::time::Instant>,
    sharp_tx: Option<Sender<SharpJob>>,
    sharp_rx: Option<Receiver<SharpDone>>,
    /// A new cover's face, being looked for.
    cover_rx: Option<Receiver<Option<CoverFace>>>,
}

impl AiState {
    /// A new cover's face is being looked for.
    pub(super) fn finding_cover(&self) -> bool {
        self.cover_rx.is_some()
    }

    pub fn new() -> Self {
        AiState {
            job: None,
            counts: (0, 0, 0, 0, 0, 0),
            extra: Extra::default(),
            show_acc: tv_core::db::default_dir().join("show-accuracy").exists(),
            auto_rx: None,
            auto_undo_rx: None,
            skip_auto: false,
            auto_started: false,
            review_opened: false,
            detect_rx: None,
            seed_total: 0,
            counts_known: false,
            counts_rx: None,
            counts_at: -10.0,
            missing: (Vec::new(), Vec::new()),
            missing_at: -10.0,
            confirm_delete: None,
            ask_del: None,
            ask_data: None,
            data_rx: None,
            page_h: 0.0,
            index: None,
            index_rx: None,
            index_tried: false,
            sem: None,
            sem_scores: HashMap::new(),
            sem_wait: None,
            sem_err: None,
            sem_gen: 0,
            faces_of: Arc::new(HashMap::new()),
            faces_rx: None,
            looked: Default::default(),
            face_n: 0,
            fresh_rx: None,
            fresh_at: None,
            ocr: None,
            ocr_rx: None,
            started: false,
            sharp_pending: Default::default(),
            sharp_failed: Default::default(),
            sharp_asked: Default::default(),
            sharp_tx: None,
            sharp_rx: None,
            cover_rx: None,
        }
    }

    /// The search index is still being read.
    pub fn index_loading(&self) -> bool {
        self.index_rx.is_some()
    }
}

pub(crate) fn models(data: &Path) -> PathBuf {
    tv_ai::models_dir(data)
}

/// Model files a Delete couldn't remove (in use), one path a line, removed
/// at the next start.
fn deletes_file(m: &Path) -> PathBuf {
    m.join("delete-on-start.txt")
}

fn marked_deletes(m: &Path) -> Vec<PathBuf> {
    std::fs::read_to_string(deletes_file(m)).map(|s| s.lines().filter(|l| !l.trim().is_empty()).map(PathBuf::from).collect()).unwrap_or_default()
}

fn write_deletes(m: &Path, list: &[PathBuf]) {
    if list.is_empty() {
        let _ = std::fs::remove_file(deletes_file(m));
    } else {
        let s: String = list.iter().map(|p| format!("{}\n", p.display())).collect();
        let _ = std::fs::write(deletes_file(m), s);
    }
}

fn mark_deletes(m: &Path, add: &[PathBuf]) {
    let mut list = marked_deletes(m);
    list.extend(add.iter().filter(|p| !list.contains(p)).cloned().collect::<Vec<_>>());
    write_deletes(m, &list);
}

fn unmark_deletes(m: &Path, keep: &[PathBuf]) {
    let list: Vec<PathBuf> = marked_deletes(m).into_iter().filter(|p| !keep.contains(p)).collect();
    write_deletes(m, &list);
}

/// At start, before anything loads them: the files a Delete left behind.
fn finish_deletes(m: &Path) {
    let left: Vec<PathBuf> = marked_deletes(m).into_iter().filter(|p| p.exists() && std::fs::remove_file(p).is_err()).collect();
    write_deletes(m, &left);
}

/// A photo for faces: upright, long side at most FACE_SIDE.
fn face_photo(p: &Path) -> Option<image::RgbImage> {
    let mut img = crate::loader::decode_dynamic(p).ok()?;
    if img.width().max(img.height()) > FACE_SIDE {
        img = img.resize(FACE_SIDE, FACE_SIDE, image::imageops::FilterType::Triangle);
    }
    Some(img.into_rgb8())
}

/// A small square JPEG around a face, for the review sheet.
fn face_crop(img: &image::RgbImage, f: &tv_ai::faces::Face) -> Option<Vec<u8>> {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let side = f.width().max(f.height()) * 1.4;
    let (cx, cy) = ((f.bbox[0] + f.bbox[2]) / 2.0, (f.bbox[1] + f.bbox[3]) / 2.0);
    let x0 = (cx - side / 2.0).clamp(0.0, (w - 1.0).max(0.0));
    let y0 = (cy - side / 2.0).clamp(0.0, (h - 1.0).max(0.0));
    let s = side.min(w - x0).min(h - y0).max(1.0);
    let sub = image::imageops::crop_imm(img, x0 as u32, y0 as u32, s as u32, s as u32).to_image();
    let small = image::imageops::resize(&sub, 112, 112, image::imageops::FilterType::Triangle);
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85).encode_image(&small).ok()?;
    Some(out)
}

/// Finds, fingerprints and stores the faces of one photo. `seed`: the
/// person tagged alone in it (their face is the one face, or one much
/// bigger than the rest). Returns the stored face ids.
pub(crate) fn faces_in(
    det: &mut tv_ai::faces::Detector,
    emb: &mut tv_ai::faces::Embedder,
    c: &rusqlite::Connection,
    m: &MediaRef,
    seed: Option<&str>,
) -> anyhow::Result<Vec<i64>> {
    let key = m.thumb.id() as i64;
    let Some(img) = face_photo(&m.path) else {
        // unreadable: looked at, nothing found
        store::put_faces(c, key, &m.ident, m.taken, &[])?;
        return Ok(Vec::new());
    };
    let faces: Vec<tv_ai::faces::Face> = det.detect(&img)?.into_iter().filter(|f| f.width() >= 24.0 && f.height() >= 24.0).collect();
    let vs = emb.embed(&img, &faces)?;
    let area = |f: &tv_ai::faces::Face| f.width() * f.height();
    let pick = seed.and_then(|_| {
        let mut order: Vec<usize> = (0..faces.len()).collect();
        order.sort_by(|&a, &b| area(&faces[b]).total_cmp(&area(&faces[a])));
        match order.as_slice() {
            [one] if faces[*one].score >= 0.6 => Some(*one),
            [a, b, ..] if faces[*a].score >= 0.6 && area(&faces[*a]) >= 2.5 * area(&faces[*b]) => Some(*a),
            _ => None,
        }
    });
    let (w, h) = (img.width() as f32, img.height() as f32);
    let new: Vec<store::NewFace> = faces
        .iter()
        .zip(vs)
        .enumerate()
        .map(|(i, (f, v))| store::NewFace {
            rect: [f.bbox[0] / w, f.bbox[1] / h, f.width() / w, f.height() / h],
            score: f.score,
            v,
            crop: face_crop(&img, f),
            name: (pick == Some(i)).then(|| seed.unwrap_or_default().to_string()),
            seed: pick == Some(i),
        })
        .collect();
    store::put_faces(c, key, &m.ident, m.taken, &new)
}

/// After faces change: drop odd samples, guess every unnamed face again.
pub(crate) fn relabel(c: &rusqlite::Connection) -> anyhow::Result<()> {
    let all = store::all_faces(c)?;
    for id in tv_ai::people::odd_seeds(&all) {
        c.execute("UPDATE faces SET name=NULL, seed=0 WHERE id=?1", [id])?;
    }
    let all = store::all_faces(c)?;
    store::set_guesses(c, &tv_ai::people::label(&all))
}

/// A vector for each thumbnail in `keys` (made first when missing), in
/// chunks of 32, stored in ai.db. `step` gets the count done so far, `stop`
/// is asked between chunks. Returns (done, unreadable, stopped).
pub(crate) fn embed_clip(
    c: &rusqlite::Connection,
    model: &mut tv_ai::clip::ClipImage,
    thumbs: &tv_thumbs::StoreReader,
    provider: &tv_thumbs::Provider,
    keys: &[&tv_thumbs::ThumbKey],
    step: &mut dyn FnMut(usize),
    stop: &dyn Fn() -> bool,
) -> anyhow::Result<(usize, usize, bool)> {
    let (mut n, mut bad) = (0, 0);
    for chunk in keys.chunks(32) {
        if stop() {
            return Ok((n, bad, true));
        }
        let mut ids = Vec::new();
        let mut imgs = Vec::new();
        for k in chunk {
            match thumbs.get(k).or_else(|| thumbs.make(k, Some(provider))) {
                Some(img) => {
                    ids.push(k.id() as i64);
                    imgs.push(image::DynamicImage::ImageRgba8(img).into_rgb8());
                }
                None => bad += 1,
            }
        }
        let vs = model.embed(&imgs)?;
        store::put_clip(c, &ids.into_iter().zip(vs).collect::<Vec<_>>())?;
        n += chunk.len();
        step(n);
    }
    Ok((n, bad, false))
}

/// Reads the text in each of `todo` (photos) with Windows OCR and stores it
/// in ai.db in batches of 50. `step` gets the count done, `stop` is asked
/// before each photo. Returns how many were read.
pub(crate) fn read_ocr(c: &rusqlite::Connection, eng: &mut tv_ai::ocr::Engine, todo: &[&MediaRef], step: &mut dyn FnMut(usize), stop: &dyn Fn() -> bool) -> anyhow::Result<usize> {
    let mut n = 0;
    let mut batch: Vec<(i64, String)> = Vec::new();
    for m in todo {
        if stop() {
            break;
        }
        let text = crate::loader::decode_shown(&m.path).ok().and_then(|img| eng.read(&img.into_rgba8()).ok()).unwrap_or_default();
        batch.push((m.thumb.id() as i64, text));
        n += 1;
        if batch.len() >= 50 {
            tv_ai::ocr::put(c, &batch)?;
            batch.clear();
        }
        step(n);
    }
    tv_ai::ocr::put(c, &batch)?;
    Ok(n)
}

/// Looks for faces in each of `todo` (photos), stores them and guesses who
/// they are again. `step` gets the count done, `stop` is asked before each
/// photo. Returns the stored face ids.
pub(crate) fn scan_faces(c: &rusqlite::Connection, models: &Path, todo: &[&MediaRef], step: &mut dyn FnMut(usize), stop: &dyn Fn() -> bool) -> anyhow::Result<Vec<i64>> {
    let mut det = tv_ai::faces::Detector::load(models)?;
    let mut emb = tv_ai::faces::Embedder::load(models)?;
    let mut ids = Vec::new();
    for (i, it) in todo.iter().enumerate() {
        if stop() {
            break;
        }
        ids.extend(faces_in(&mut det, &mut emb, c, it, None)?);
        step(i + 1);
    }
    relabel(c)?;
    Ok(ids)
}

/// Samples spread over the years: `n` of `items` (newest first).
fn spread(items: &[MediaRef], n: usize) -> Vec<MediaRef> {
    if items.len() <= n {
        return items.to_vec();
    }
    (0..n).map(|i| items[i * items.len() / n].clone()).collect()
}

impl App {
    fn spawn_job(&mut self, kind: JobKind, total: usize, f: impl FnOnce(&Job2) -> JobEnd + Send + 'static) {
        if self.ai.job.is_some() {
            self.toast("Another smart job is running");
            return;
        }
        let (tx, rx) = channel();
        let j2 = Job2 { done: Arc::new(AtomicUsize::new(0)), total: Arc::new(AtomicUsize::new(total)), cancel: Arc::new(AtomicBool::new(false)), note: Arc::new(Mutex::new(String::new())) };
        self.ai.job = Some(Job { kind, done: j2.done.clone(), total: j2.total.clone(), cancel: j2.cancel.clone(), note: j2.note.clone(), rx });
        let ctx = self.ctx.clone();
        std::thread::Builder::new()
            .name(format!("ai-{kind:?}"))
            .spawn(move || {
                crate::app::background_thread();
                let end = f(&j2);
                let _ = tx.send(end);
                ctx.request_repaint();
            })
            .expect("spawn ai job");
    }

    pub(super) fn stop_ai_job(&mut self) {
        if let Some(j) = &self.ai.job {
            j.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Items got new thumbnail ids (a folder re-rooted): what was read from
    /// ai.db by the old ones is read again.
    pub(super) fn reread_ai(&mut self) {
        self.ai.index = None;
        self.ai.index_rx = None;
        self.ai.index_tried = false;
        self.ai.sem_scores.clear();
        self.ai.ocr = None;
        self.ai.ocr_rx = None;
        self.ai.sem_gen += 1;
        self.ai.counts_at = -10.0;
        if self.ai.started {
            self.load_faces();
        }
    }

    /// Every frame: a finished job, counts, loaded indexes, query vectors.
    pub(super) fn pump_ai(&mut self, ctx: &egui::Context) {
        if !self.ai.started && self.lib_started {
            self.ai.started = true;
            finish_deletes(&models(&self.data_dir));
            self.load_faces();
        }
        let end = self.ai.job.as_ref().and_then(|j| j.rx.try_recv().ok().map(|e| (j.kind, e)));
        if let Some((kind, end)) = end {
            self.ai.job = None;
            if matches!(kind, JobKind::FaceSeed | JobKind::FaceScan) {
                self.auto_add_faces();
            }
            self.ai.counts_at = -10.0;
            self.ai.missing_at = -10.0;
            match kind {
                JobKind::Clip => {
                    self.ai.index = None;
                    self.ai.index_tried = false;
                    self.ai.sem_scores.clear();
                    self.ai.sem_err = None;
                    self.ai.sem_gen += 1;
                }
                JobKind::Ocr => {
                    self.ai.ocr = None;
                    self.ai.sem_gen += 1;
                }
                JobKind::FaceSeed | JobKind::FaceScan | JobKind::FaceSelection => self.load_faces(),
                JobKind::Download(_) => {}
            }
            match end {
                JobEnd::Done(m) => self.toast(m),
                JobEnd::Failed(e) => self.toast(e),
                JobEnd::Review(ids) => self.detect_review(ids),
            }
        }
        if self.ai.job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        if let Some(rx) = &self.ai.counts_rx {
            if let Ok((c, e)) = rx.try_recv() {
                self.ai.counts = c;
                self.ai.extra = e;
                self.ai.counts_known = true;
                self.ai.counts_rx = None;
            }
        }
        if let Some(rx) = &self.ai.index_rx {
            if let Ok(i) = rx.try_recv() {
                self.ai.index_rx = None;
                self.ai.index = i.map(Arc::new);
                // scores made from an older index are stale
                self.ai.sem_scores.clear();
                self.ai.sem_gen += 1;
            }
        }
        if let Some(rx) = &self.ai.fresh_rx {
            if let Ok((idx, faces, text)) = rx.try_recv() {
                self.ai.fresh_rx = None;
                if text {
                    self.ai.ocr = None;
                    self.ai.sem_gen += 1;
                }
                if idx && self.ai.index_rx.is_none() {
                    self.read_index();
                }
                if faces {
                    self.load_faces();
                }
            }
        }
        if let Some(rx) = &self.ai.faces_rx {
            if let Ok((of, covers, looked)) = rx.try_recv() {
                self.ai.face_n = looked.len() as i64;
                self.ai.looked = looked;
                // (a search for faces or counts re-runs)
                self.ai.sem_gen += 1;
                self.ai.faces_rx = None;
                self.ai.faces_of = Arc::new(of);
                tv_thumbs::set_cover_faces(covers);
            }
        }
        if let Some(rx) = &self.ai.ocr_rx {
            if let Ok(m) = rx.try_recv() {
                self.ai.ocr_rx = None;
                self.ai.ocr = Some(Arc::new(m));
                self.ai.sem_gen += 1;
            }
        }
        self.pump_covers(ctx);
        let mut got = Vec::new();
        if let Some(w) = &self.ai.sem {
            while let Ok(r) = w.rx.try_recv() {
                got.push(r);
            }
        }
        for (text, r) in got {
            match r {
                Ok(q) => {
                    let scores: HashMap<i64, f32> = self.ai.index.as_ref().map(|i| i.scores(&q).into_iter().collect()).unwrap_or_default();
                    self.ai.sem_scores.insert(text.clone(), Arc::new(scores));
                    self.ai.sem_err = None;
                }
                Err(e) => self.ai.sem_err = Some(e),
            }
            if self.ai.sem_wait.as_deref() == Some(text.as_str()) {
                self.ai.sem_wait = None;
            }
            self.ai.sem_gen += 1;
        }
    }

    /// Settings shows these; read on opening and after jobs.
    pub(super) fn refresh_ai_counts(&mut self, now: f64) {
        if self.ai.counts_rx.is_none() && (self.ai.counts_at < 0.0 || (self.ai.job.is_some() && now - self.ai.counts_at > 3.0)) {
            self.ai.counts_at = now;
            let (data, ctx) = (self.data_dir.clone(), self.ctx.clone());
            let (tx, rx) = channel();
            // what Learn Assigned Faces learns from: how much of it is done
            let plan: Vec<i64> = self.seed_plan().iter().flat_map(|p| p.1.iter().map(|m| m.thumb.id() as i64)).collect();
            self.ai.seed_total = plan.len() as i64;
            std::thread::spawn(move || {
                if let Ok(c) = store::open(&data) {
                    let (f, named, done, people) = store::face_counts(&c);
                    let learned = store::seeded_keys(&c);
                    let seeded = plan.iter().filter(|k| learned.contains(k)).count() as i64;
                    let ocr = c.query_row("SELECT COUNT(*) FROM ocr", [], |r| r.get::<_, i64>(0)).unwrap_or(0);
                    let q = |s: &str| c.query_row(s, [], |r| r.get::<_, i64>(0)).unwrap_or(0);
                    let off = crate::library::hidden_media(&data.join("library.db")).keys;
                    let of_hidden = |k: anyhow::Result<std::collections::HashSet<i64>>| k.map_or(0, |k| k.intersection(&off).count() as i64);
                    let some = !off.is_empty();
                    let e = Extra {
                        hidden_clip: if some { of_hidden(store::clip_keys(&c)) } else { 0 },
                        hidden_looked: if some { of_hidden(store::face_done(&c)) } else { 0 },
                        hidden_ocr: if some { of_hidden(tv_ai::ocr::done(&c)) } else { 0 },
                        seeded,
                        last_auto: store::last_auto(&c),
                        clip_b: q("SELECT COALESCE(SUM(LENGTH(v)), 0) + COUNT(*) * 16 FROM clip"),
                        faces_b: q("SELECT COALESCE(SUM(LENGTH(v)), 0) + COALESCE(SUM(LENGTH(crop)), 0) + COUNT(*) * 120 FROM faces"),
                        ocr_b: q("SELECT COALESCE(SUM(LENGTH(text)), 0) + COUNT(*) * 16 FROM ocr"),
                    };
                    let _ = tx.send(((store::clip_count(&c), f, named, done, people, ocr), e));
                    ctx.request_repaint();
                }
            });
            self.ai.counts_rx = Some(rx);
        }
        if self.ai.missing_at < 0.0 || now - self.ai.missing_at > 5.0 {
            self.ai.missing_at = now;
            let m = models(&self.data_dir);
            self.ai.missing = (tv_ai::missing(&m, tv_ai::CLIP_FILES), tv_ai::missing(&m, tv_ai::FACE_FILES));
        }
    }

    // ---- models

    /// Downloads one feature's models with PowerShell (and the GPU runtime
    /// both need, the first time), reporting "x / y MB" as it goes.
    pub(super) fn download_models(&mut self, pack: Pack) {
        let m = models(&self.data_dir);
        let Some(app_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) else { return };
        let script = self.data_dir.join("get-models.ps1");
        if let Err(e) = std::fs::create_dir_all(&m).and_then(|_| std::fs::write(&script, GET_MODELS)) {
            self.toast(format!("Couldn't write the downloader: {e}"));
            return;
        }
        // what is downloaded again is no longer to be deleted at the next start
        let mut keep: Vec<PathBuf> = pack.files().iter().map(|f| m.join(f)).collect();
        keep.extend(tv_ai::runtime_files());
        unmark_deletes(&m, &keep);
        let (log, prog) = (m.join("download.log"), m.join("download.progress"));
        let _ = std::fs::remove_file(&log);
        let _ = std::fs::remove_file(&prog);
        self.spawn_job(JobKind::Download(pack), 0, move |j| {
            let mut cmd = std::process::Command::new("powershell");
            cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]).arg(&script).arg("-Models").arg(&m).arg("-AppDir").arg(&app_dir).arg("-Pack").arg(pack.arg());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => return JobEnd::Failed(format!("Couldn't start PowerShell: {e}")),
            };
            let end = loop {
                if let Ok(s) = std::fs::read_to_string(&log) {
                    if let Some(l) = s.lines().last() {
                        *j.note.lock().unwrap() = l.to_string();
                    }
                }
                // bytes done and in all, kept in KB
                if let Some((d, n)) = std::fs::read_to_string(&prog).ok().and_then(|s| {
                    let mut it = s.split_whitespace().map(|x| x.parse::<u64>().ok());
                    Some((it.next()??, it.next()??))
                }) {
                    j.done.store((d / 1024) as usize, Ordering::Relaxed);
                    j.total.store((n / 1024) as usize, Ordering::Relaxed);
                }
                if j.cancel.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    break JobEnd::Done("Download stopped".into());
                }
                match child.try_wait() {
                    Ok(Some(s)) if s.success() => break JobEnd::Done(match pack {
                        Pack::Search => "Search model downloaded. Build the index to search by description.".into(),
                        Pack::Faces => "Face models downloaded".into(),
                    }),
                    Ok(Some(_)) => {
                        let last = std::fs::read_to_string(&log).ok().and_then(|s| s.lines().last().map(String::from)).unwrap_or_default();
                        break JobEnd::Failed(format!("Download failed: {}", last.trim_start_matches("Failed: ")));
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(200)),
                    Err(e) => break JobEnd::Failed(format!("Download failed: {e}")),
                }
            };
            let _ = std::fs::remove_file(&prog);
            end
        });
    }

    /// Deletes one feature's model files, and the GPU runtime when the other
    /// feature's models aren't there either. What is in use (loaded in this
    /// run) goes at the next start instead.
    pub(super) fn delete_models(&mut self, pack: Pack) {
        if self.ai.job.is_some() {
            self.toast("Stop the running smart job first");
            return;
        }
        let m = models(&self.data_dir);
        if pack == Pack::Search {
            // let go of the loaded words model
            self.ai.sem = None;
            self.ai.sem_wait = None;
        }
        let mut gone: Vec<PathBuf> = pack.files().iter().map(|f| m.join(f)).filter(|p| p.exists()).collect();
        let other_there = pack.other().files().iter().any(|f| m.join(f).is_file());
        if !other_there {
            gone.extend(tv_ai::runtime_files().into_iter().filter(|p| p.exists()));
        }
        let later: Vec<PathBuf> = gone.into_iter().filter(|p| std::fs::remove_file(p).is_err()).collect();
        self.ai.missing_at = -10.0;
        if later.is_empty() {
            self.toast(match pack {
                Pack::Search => "Search model deleted",
                Pack::Faces => "Face models deleted",
            });
        } else {
            mark_deletes(&m, &later);
            self.toast("Some files are in use: they'll be deleted when ZimaView next starts");
        }
    }

    /// Bytes the models of `pack` take, and the runtime if it would go too.
    pub(super) fn models_size(&self, pack: Pack) -> (u64, u64) {
        let m = models(&self.data_dir);
        let size = |p: &Path| std::fs::metadata(p).map(|x| x.len()).unwrap_or(0);
        let own = pack.files().iter().map(|f| size(&m.join(f))).sum();
        let other_there = pack.other().files().iter().any(|f| m.join(f).is_file());
        let rt = if other_there { 0 } else { tv_ai::runtime_files().iter().map(|p| size(p)).sum() };
        (own, rt)
    }

    // ---- deleting a feature's data

    /// Delete what a feature has made (0: the search index, 1: the faces
    /// found, their guesses and the names confirmed in face review, 2: the
    /// text read from photos). The models stay.
    pub(super) fn delete_ai_data(&mut self, what: u8) {
        if self.ai.data_rx.is_some() || self.ai.job.is_some() {
            return;
        }
        let (data, ctx) = (self.data_dir.clone(), self.ctx.clone());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            if let Ok(c) = store::open(&data) {
                let sql = match what {
                    0 => "DELETE FROM clip;",
                    1 => "DELETE FROM faces; DELETE FROM face_done; DROP TABLE IF EXISTS face_seeded; DELETE FROM auto_faces; DELETE FROM auto_people; DELETE FROM auto_undone;",
                    _ => "CREATE TABLE IF NOT EXISTS ocr (key INTEGER PRIMARY KEY, text TEXT NOT NULL); DELETE FROM ocr;",
                };
                let _ = c.execute_batch(sql);
            }
            let _ = tx.send(what);
            ctx.request_repaint();
        });
        self.ai.data_rx = Some(rx);
    }

    /// A feature's data deleted: what was read from it is forgotten.
    pub(super) fn pump_ai_data(&mut self) {
        let Some(Ok(what)) = self.ai.data_rx.as_ref().map(|rx| rx.try_recv()) else { return };
        self.ai.data_rx = None;
        self.ai.counts_at = -10.0;
        match what {
            0 => {
                self.ai.index = None;
                self.ai.index_tried = false;
                self.ai.sem_scores.clear();
                self.toast("Search index deleted");
            }
            1 => {
                self.load_faces();
                self.toast("Face data deleted");
            }
            _ => {
                self.ai.ocr = None;
                self.toast("Text read from photos deleted");
            }
        }
    }

    /// Data being deleted right now.
    pub(super) fn ai_data_busy(&self) -> bool {
        self.ai.data_rx.is_some()
    }

    // ---- semantic search

    /// Starts reading the search index (once), so searches by description
    /// can run.
    pub(super) fn want_index(&mut self) {
        if self.ai.index.is_some() || self.ai.index_rx.is_some() || self.ai.index_tried {
            return;
        }
        self.ai.index_tried = true;
        self.read_index();
    }

    /// Reads ai.db's vectors into a new index on a thread.
    fn read_index(&mut self) {
        let (data, ctx) = (self.data_dir.clone(), self.ctx.clone());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let idx = store::open(&data).and_then(|c| store::ClipIndex::load(&c)).ok().filter(|i| !i.is_empty());
            let _ = tx.send(idx);
            ctx.request_repaint();
        });
        self.ai.index_rx = Some(rx);
    }

    /// Another process (the background agent) may have added vectors and
    /// faces to ai.db: when a search starts, count them on a thread (at most
    /// every 10 s) and read them again if there are more than we hold.
    fn check_ai_fresh(&mut self) {
        let due = self.ai.fresh_at.is_none_or(|t| t.elapsed() > Duration::from_secs(10));
        if !due || self.ai.fresh_rx.is_some() || !self.data_dir.join("ai.db").exists() {
            return;
        }
        self.ai.fresh_at = Some(std::time::Instant::now());
        let (held, face_n) = (self.ai.index.as_ref().map(|i| i.len() as i64), self.ai.face_n);
        let ocr_n = self.ai.ocr.as_ref().map(|o| o.len() as i64);
        let (data, ctx) = (self.data_dir.clone(), self.ctx.clone());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            if let Ok(c) = store::open(&data) {
                let idx = held.is_some_and(|h| store::clip_count(&c) > h);
                let faces = c.query_row("SELECT COUNT(*) FROM face_done", [], |r| r.get::<_, i64>(0)).is_ok_and(|n| n > face_n);
                let text = ocr_n.is_some_and(|h| c.query_row("SELECT COUNT(*) FROM ocr WHERE text != ''", [], |r| r.get::<_, i64>(0)).is_ok_and(|n| n > h));
                let _ = tx.send((idx, faces, text));
                ctx.request_repaint();
            } else {
                let _ = tx.send((false, false, false));
            }
        });
        self.ai.fresh_rx = Some(rx);
    }

    /// The scores for a description: ready, asked for (they arrive later),
    /// or not possible (no index, or the model would not load).
    pub(super) fn sem_scores(&mut self, text: &str) -> Sem {
        if let Some(s) = self.ai.sem_scores.get(text) {
            return Sem::Ready(s.clone());
        }
        if self.ai.index.is_none() || self.ai.sem_err.is_some() {
            return Sem::Off;
        }
        if self.ai.sem.is_none() && !tv_ai::missing(&models(&self.data_dir), tv_ai::CLIP_FILES).is_empty() {
            // the model was deleted (or never downloaded): plain search only
            return Sem::Off;
        }
        if self.ai.sem.is_none() {
            let (qtx, qrx) = channel::<String>();
            let (rtx, rrx) = channel();
            let (m, ctx) = (models(&self.data_dir), self.ctx.clone());
            std::thread::Builder::new()
                .name("clip-text".into())
                .spawn(move || {
                    let mut model: Option<tv_ai::clip::ClipText> = None;
                    while let Ok(mut t) = qrx.recv() {
                        // only the latest of what was typed meanwhile
                        while let Ok(n) = qrx.try_recv() {
                            t = n;
                        }
                        if model.is_none() {
                            match tv_ai::clip::ClipText::load(&m) {
                                Ok(x) => model = Some(x),
                                Err(e) => {
                                    let _ = rtx.send((t, Err(format!("{e:#}"))));
                                    ctx.request_repaint();
                                    continue;
                                }
                            }
                        }
                        let r = model.as_mut().map(|x| x.embed(&t).map_err(|e| format!("{e:#}"))).unwrap_or_else(|| Err("no model".into()));
                        let _ = rtx.send((t, r));
                        ctx.request_repaint();
                    }
                })
                .expect("spawn clip-text");
            self.ai.sem = Some(SemWorker { tx: qtx, rx: rrx });
        }
        if self.ai.sem_wait.as_deref() != Some(text) {
            self.check_ai_fresh();
            self.ai.sem_wait = Some(text.to_string());
            if let Some(w) = &self.ai.sem {
                let _ = w.tx.send(text.to_string());
            }
        }
        Sem::Wait
    }

    /// Settings › Build: a vector for every photo and video without one,
    /// from its thumbnail (made first when missing).
    pub(super) fn build_clip_index(&mut self) {
        let items: Vec<MediaRef> = self.gallery.items.to_vec();
        let data = self.data_dir.clone();
        self.spawn_job(JobKind::Clip, items.len(), move |j| {
            let run = || -> anyhow::Result<String> {
                let c = store::open(&data)?;
                let have = store::clip_keys(&c)?;
                // everything still in the library: hidden, locked and binned
                // items keep their vectors
                let mut live = crate::library::thumb_ids(&data.join("library.db"))?;
                live.extend(items.iter().map(|m| m.thumb.id() as i64));
                let pruned = store::prune_clip(&c, &live)?;
                let todo: Vec<&MediaRef> = items.iter().filter(|m| !have.contains(&(m.thumb.id() as i64))).collect();
                j.total.store(todo.len(), Ordering::Relaxed);
                if todo.is_empty() {
                    return Ok(if pruned > 0 { format!("Search index up to date ({pruned} removed)") } else { "Search index already up to date".into() });
                }
                let mut model = tv_ai::clip::ClipImage::load(&models(&data))?;
                *j.note.lock().unwrap() = if model.gpu { "on the GPU".into() } else { "on the CPU".into() };
                let thumbs = tv_thumbs::StoreReader::open(&data)?;
                let provider = crate::loader::video_thumb_provider();
                let keys: Vec<&tv_thumbs::ThumbKey> = todo.iter().map(|m| &m.thumb).collect();
                let (n, bad, stopped) = embed_clip(&c, &mut model, &thumbs, provider.as_ref(), &keys, &mut |n| j.done.store(n, Ordering::Relaxed), &|| j.cancel.load(Ordering::Relaxed))?;
                if stopped {
                    return Ok(format!("Search index stopped at {}/{}", tv_people::thousands(n as u32), tv_people::thousands(todo.len() as u32)));
                }
                let k = |x: usize| tv_people::thousands(x as u32);
                Ok(if bad > 0 { format!("Indexed {} \u{00B7} {} couldn't be read", k(n - bad), k(bad)) } else { format!("Indexed {}", k(n)) })
            };
            match run() {
                Ok(m) => JobEnd::Done(m),
                Err(e) => JobEnd::Failed(format!("Search index: {e:#}")),
            }
        });
    }

    // ---- faces

    /// Reads who is in each photo by face, and the faces to centre covers on.
    pub(super) fn load_faces(&mut self) {
        let (data, ctx) = (self.data_dir.clone(), self.ctx.clone());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            if !data.join("ai.db").exists() {
                return;
            }
            let Ok(c) = store::open(&data) else { return };
            let Ok(all) = store::all_faces(&c) else { return };
            let mut of: FacesOf = HashMap::new();
            let mut covers = HashMap::new();
            for f in all {
                let who = f.name.clone().or_else(|| f.guess.clone().filter(|_| f.sim.unwrap_or(0.0) >= tv_ai::people::MATCH));
                of.entry(f.media.clone()).or_default().push((who.clone(), f.rect[3]));
                if let Some(n) = who {
                    // the biggest face of that person in the photo
                    let e = covers.entry((f.key as u64, n)).or_insert(f.rect);
                    if f.rect[2] * f.rect[3] > e[2] * e[3] {
                        *e = f.rect;
                    }
                }
            }
            // faces picked for covers chosen by hand win
            for (k, f) in cover_pins(&c) {
                covers.insert(k, f);
            }
            let looked = store::face_done(&c).unwrap_or_default();
            let _ = tx.send((of, covers, looked));
            ctx.request_repaint();
        });
        self.ai.faces_rx = Some(rx);
    }

    /// Only Them also leaves out photos with someone else's face in them:
    /// anyone known who isn't one of `names`, or more faces than people.
    pub(super) fn solo_by_faces(&self, solo: &mut std::collections::HashSet<i64>, items: &[MediaRef], names: &[String]) {
        let of = &self.ai.faces_of;
        if of.is_empty() {
            return;
        }
        for m in items {
            if !solo.contains(&m.id) {
                continue;
            }
            let Some(faces) = of.get(&m.ident) else { continue };
            let big: Vec<&(Option<String>, f32)> = faces.iter().filter(|f| f.1 >= FACE_MIN_H).collect();
            let other_known = big.iter().any(|f| f.0.as_ref().is_some_and(|n| !names.contains(n)));
            let mine_or_unknown = big.iter().filter(|f| f.0.as_ref().is_none_or(|n| names.contains(n))).count();
            if other_known || mine_or_unknown > names.len() {
                solo.remove(&m.id);
            }
        }
    }

    /// Settings › Learn: each person's face from photos Takeout tagged them
    /// alone in (and their cover).
    /// What Learn Assigned Faces learns from: for each person, photos of them
    /// alone (spread over time), and their cover.
    pub(super) fn seed_plan(&self) -> Vec<(String, Vec<MediaRef>)> {
        let po = self.gallery.people_of.clone();
        let mut plan: Vec<(String, Vec<MediaRef>)> = Vec::new();
        for p in self.people.people().iter().chain(self.people.hidden_people()) {
            let solo: Vec<MediaRef> = p.media.iter().filter(|m| !m.is_video && po.get(&m.id).is_none_or(|v| v.len() <= 1)).cloned().collect();
            let mut pick = spread(&solo, SEEDS_PER_PERSON);
            if let Some(c) = p.cover.as_ref().filter(|c| !c.is_video && !pick.iter().any(|m| m.id == c.id)) {
                pick.push(c.clone());
            }
            if !pick.is_empty() {
                plan.push((p.name.clone(), pick));
            }
        }
        plan
    }

    pub(super) fn seed_faces(&mut self) {
        self.people.poll(&mut self.cache);
        let plan = self.seed_plan();
        let total = plan.iter().map(|p| p.1.len()).sum();
        let data = self.data_dir.clone();
        self.spawn_job(JobKind::FaceSeed, total, move |j| {
            let run = || -> anyhow::Result<String> {
                let c = store::open(&data)?;
                // what an earlier (stopped) run learned isn't learned again
                let learned = store::seeded_keys(&c);
                let left: usize = plan.iter().map(|p| p.1.iter().filter(|m| !learned.contains(&(m.thumb.id() as i64))).count()).sum();
                j.total.store(left, Ordering::Relaxed);
                if left == 0 {
                    return Ok("Assigned faces already learned".into());
                }
                let m = models(&data);
                let mut det = tv_ai::faces::Detector::load(&m)?;
                let mut emb = tv_ai::faces::Embedder::load(&m)?;
                let mut n = 0;
                for (name, items) in &plan {
                    *j.note.lock().unwrap() = name.clone();
                    for it in items {
                        if j.cancel.load(Ordering::Relaxed) {
                            relabel(&c)?;
                            return Ok("Stopped learning faces".into());
                        }
                        if learned.contains(&(it.thumb.id() as i64)) {
                            continue;
                        }
                        // the cover isn't always alone: only seed what is
                        faces_in(&mut det, &mut emb, &c, it, Some(name))?;
                        store::mark_seeded(&c, it.thumb.id() as i64)?;
                        n += 1;
                        j.done.store(n, Ordering::Relaxed);
                    }
                }
                relabel(&c)?;
                let (_, _, _, people) = store::face_counts(&c);
                Ok(format!("Learned the faces of {people} people"))
            };
            match run() {
                Ok(m) => JobEnd::Done(m),
                Err(e) => JobEnd::Failed(format!("Faces: {e:#}")),
            }
        });
    }

    /// Find faces in `items` (photos), then review them; `all`: every photo
    /// not looked at yet (from Settings), reviewed from Settings later.
    pub(super) fn detect_faces(&mut self, items: Vec<MediaRef>, all: bool) {
        let photos: Vec<MediaRef> = items.into_iter().filter(|m| !m.is_video).collect();
        if photos.is_empty() {
            self.toast("No photos picked");
            return;
        }
        if !tv_ai::missing(&models(&self.data_dir), tv_ai::FACE_FILES).is_empty() {
            self.toast("Download the face models in Settings › Smart Features first");
            return;
        }
        let data = self.data_dir.clone();
        let kind = if all { JobKind::FaceScan } else { JobKind::FaceSelection };
        self.spawn_job(kind, photos.len(), move |j| {
            let run = || -> anyhow::Result<JobEnd> {
                let c = store::open(&data)?;
                let todo: Vec<&MediaRef> = if all {
                    let done = store::face_done(&c)?;
                    photos.iter().filter(|m| !done.contains(&(m.thumb.id() as i64))).collect()
                } else {
                    photos.iter().collect()
                };
                j.total.store(todo.len(), Ordering::Relaxed);
                let ids = scan_faces(&c, &models(&data), &todo, &mut |n| j.done.store(n, Ordering::Relaxed), &|| j.cancel.load(Ordering::Relaxed))?;
                Ok(if all {
                    JobEnd::Done(format!("Found {} faces. Review them in Settings › Smart Features.", tv_people::thousands(ids.len() as u32)))
                } else if ids.is_empty() {
                    JobEnd::Done("No faces found".into())
                } else {
                    JobEnd::Review(ids)
                })
            };
            run().unwrap_or_else(|e| JobEnd::Failed(format!("Faces: {e:#}")))
        });
    }

    // ---- text in photos

    /// Settings › Read: Windows OCR on every photo not read yet.
    pub(super) fn build_ocr(&mut self) {
        let photos: Vec<MediaRef> = self.gallery.items.iter().filter(|m| !m.is_video).cloned().collect();
        let data = self.data_dir.clone();
        self.spawn_job(JobKind::Ocr, photos.len(), move |j| {
            let run = || -> anyhow::Result<String> {
                let c = store::open(&data)?;
                let have = tv_ai::ocr::done(&c)?;
                let todo: Vec<&MediaRef> = photos.iter().filter(|m| !have.contains(&(m.thumb.id() as i64))).collect();
                j.total.store(todo.len(), Ordering::Relaxed);
                let mut eng = tv_ai::ocr::Engine::new()?;
                *j.note.lock().unwrap() = eng.language().to_string();
                let n = read_ocr(&c, &mut eng, &todo, &mut |n| j.done.store(n, Ordering::Relaxed), &|| j.cancel.load(Ordering::Relaxed))?;
                Ok(format!("Read the text in {} photos", tv_people::thousands(n as u32)))
            };
            match run() {
                Ok(m) => JobEnd::Done(m),
                Err(e) => JobEnd::Failed(format!("Text in photos: {e:#}")),
            }
        });
    }

    /// The text read in each photo (by thumbnail key), loaded once.
    pub(super) fn want_ocr(&mut self) -> Option<Arc<HashMap<i64, String>>> {
        if let Some(o) = &self.ai.ocr {
            // the agent may have read more photos: look now and then
            let o = o.clone();
            self.check_ai_fresh();
            return Some(o);
        }
        if self.ai.ocr_rx.is_none() {
            let (data, ctx) = (self.data_dir.clone(), self.ctx.clone());
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                let m = store::open(&data).and_then(|c| tv_ai::ocr::all(&c)).unwrap_or_default();
                let _ = tx.send(m);
                ctx.request_repaint();
            });
            self.ai.ocr_rx = Some(rx);
        }
        None
    }
}

/// The parts of a job its thread holds.
pub(super) struct Job2 {
    pub done: Arc<AtomicUsize>,
    pub total: Arc<AtomicUsize>,
    pub cancel: Arc<AtomicBool>,
    pub note: Arc<Mutex<String>>,
}

// ---- covers

/// Long side of a sharp cover cut.
const SHARP_SIDE: u32 = 384;
/// Faces picked for covers chosen by hand, kept in ai.db: one a line,
/// "thumbnail id \t name \t x,y,w,h".
const COVER_PINS: &str = "cover_faces";

fn cover_pins(c: &rusqlite::Connection) -> Vec<((u64, String), [f32; 4])> {
    let s = store::get_meta(c, COVER_PINS).unwrap_or_default();
    s.lines()
        .filter_map(|l| {
            let mut it = l.split('\t');
            let id = it.next()?.parse::<u64>().ok()?;
            let name = it.next()?.to_string();
            let v: Vec<f32> = it.next()?.split(',').filter_map(|x| x.parse().ok()).collect();
            (v.len() == 4).then(|| ((id, name), [v[0], v[1], v[2], v[3]]))
        })
        .collect()
}

/// Keeps the face picked for this person's cover (one per person).
fn put_cover_pin(c: &rusqlite::Connection, id: u64, name: &str, f: [f32; 4]) -> anyhow::Result<()> {
    set_cover_pin(c, name, Some(((id, name.to_string()), f)))
}

type Pin = ((u64, String), [f32; 4]);

/// This person's kept face becomes `pin` (None: none).
fn set_cover_pin(c: &rusqlite::Connection, name: &str, pin: Option<Pin>) -> anyhow::Result<()> {
    let mut pins: Vec<Pin> = cover_pins(c).into_iter().filter(|((_, n), _)| n != name).collect();
    pins.extend(pin);
    let s: String = pins.iter().map(|((id, n), f)| format!("{id}\t{n}\t{},{},{},{}\n", f[0], f[1], f[2], f[3])).collect();
    store::set_meta(c, COVER_PINS, &s)
}

/// A person's kept face before a new cover replaced it: (name, the face, if
/// there was one). None: nothing was written.
pub(super) type PinBefore = std::sync::Arc<std::sync::Mutex<Option<(String, Option<Pin>)>>>;

/// Puts back the face a cover change replaced (blocks: on a worker).
pub(super) fn restore_cover_pin(data: &std::path::Path, before: &PinBefore) -> anyhow::Result<()> {
    let Some((name, pin)) = before.lock().unwrap_or_else(|e| e.into_inner()).take() else { return Ok(()) };
    set_cover_pin(&store::open(data)?, &name, pin)
}

/// Of a photo's faces, the one that is `name`: named so, else guessed so,
/// else the one most like their confirmed faces, else the only (or the
/// biggest) one.
fn face_of(rows: &[store::FaceRow], all: &[store::FaceRow], name: &str) -> Option<[f32; 4]> {
    let area = |f: &store::FaceRow| f.rect[2] * f.rect[3];
    if let Some(f) = rows.iter().find(|f| f.name.as_deref() == Some(name)) {
        return Some(f.rect);
    }
    if let Some(f) = rows.iter().filter(|f| f.name.is_none() && f.guess.as_deref() == Some(name)).max_by(|a, b| a.sim.unwrap_or(0.0).total_cmp(&b.sim.unwrap_or(0.0))) {
        return Some(f.rect);
    }
    let free: Vec<&store::FaceRow> = rows.iter().filter(|f| f.name.is_none()).collect();
    if free.len() == 1 {
        return Some(free[0].rect);
    }
    let theirs: Vec<&store::FaceRow> = all.iter().filter(|f| f.name.as_deref() == Some(name)).collect();
    if !theirs.is_empty() {
        let like = |f: &store::FaceRow| theirs.iter().map(|t| tv_ai::vec::dot(&f.v, &t.v)).fold(f32::MIN, f32::max);
        if let Some(f) = free.iter().max_by(|a, b| like(a).total_cmp(&like(b))) {
            return Some(f.rect);
        }
    }
    free.into_iter().max_by(|a, b| area(a).total_cmp(&area(b))).map(|f| f.rect)
}

impl App {
    /// Every frame: sharp cover cuts asked for and made, and a new cover's face.
    fn pump_covers(&mut self, ctx: &egui::Context) {
        let asks = tv_thumbs::sharp_asks();
        if !asks.is_empty() {
            if self.ai.sharp_tx.is_none() {
                let (jtx, jrx) = channel::<SharpJob>();
                let (rtx, rrx) = channel();
                let c = ctx.clone();
                let _ = std::thread::Builder::new().name("cover-sharp".into()).spawn(move || {
                    while let Ok((id, name, part, path)) = jrx.recv() {
                        let img = crate::hires::decode_part(&path, false, part, SHARP_SIDE);
                        if rtx.send((id, name, part, img)).is_err() {
                            return;
                        }
                        c.request_repaint();
                    }
                });
                self.ai.sharp_tx = Some(jtx);
                self.ai.sharp_rx = Some(rrx);
            }
            for (id, name, part) in asks {
                let k = (id, name.clone());
                if self.ai.sharp_pending.contains(&k) || self.ai.sharp_failed.contains(&k) || self.ai.sharp_asked.get(&k).is_some_and(|t| t.elapsed().as_secs_f32() < 1.0) {
                    continue;
                }
                self.ai.sharp_asked.insert(k, std::time::Instant::now());
                // the cover's photo: a person's cover, else any item with that thumbnail
                let path = self
                    .people
                    .people()
                    .iter()
                    .chain(self.people.hidden_people())
                    .filter_map(|p| p.cover.as_ref())
                    .chain(self.gallery.items.iter())
                    .find(|m| m.thumb.id() == id && !m.is_video)
                    .map(|m| m.path.clone());
                let (Some(path), Some(tx)) = (path, self.ai.sharp_tx.as_ref()) else { continue };
                if tx.send((id, name.clone(), part, path)).is_ok() {
                    crate::app::frame_note("sharp cover cut asked");
                    self.ai.sharp_pending.insert((id, name));
                }
            }
        }
        if let Some(rx) = &self.ai.sharp_rx {
            while let Ok((id, name, part, img)) = rx.try_recv() {
                crate::app::frame_note("sharp cover cut uploaded");
                if img.is_none() {
                    // (not asked again: the photo can't be read for it)
                    self.ai.sharp_failed.insert((id, name.clone()));
                }
                if let Some(img) = img {
                    let tex = ctx.load_texture(format!("cover-sharp:{id}:{name}"), img, egui::TextureOptions::LINEAR);
                    tv_thumbs::set_sharp(id, name.clone(), part, tex);
                }
                // (a failed one isn't asked again until the cover changes)
                if self.ai.sharp_pending.remove(&(id, name.clone())) {
                    ctx.request_repaint();
                }
            }
        }
        if let Some(rx) = &self.ai.cover_rx {
            if let Ok(r) = rx.try_recv() {
                self.ai.cover_rx = None;
                if let Some((id, name, f)) = r {
                    tv_thumbs::set_cover_face(id, &name, f);
                    ctx.request_repaint();
                }
            }
        }
    }

    /// A cover was just picked for `person`: zoom it in on their face. Its
    /// faces are read from ai.db (the photo is looked at for faces first if
    /// it never was and the face models are there), and the one picked is
    /// kept for next time.
    /// `before`: told which face was kept before, if a new one is written.
    pub(super) fn find_cover_face(&mut self, person: i64, before: Option<PinBefore>) {
        let Some(p) = self.people.person(person).or_else(|| self.people.hidden_people().iter().find(|p| p.id == person)) else { return };
        let Some(m) = p.cover.clone().filter(|m| !m.is_video) else { return };
        let name = p.name.clone();
        let data = self.data_dir.clone();
        let can_look = tv_ai::missing(&models(&data), tv_ai::FACE_FILES).is_empty();
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let find = || -> anyhow::Result<Option<CoverFace>> {
                let c = store::open(&data)?;
                let key = m.thumb.id() as i64;
                let mut rows = store::faces_where(&c, "key=?1", &[&key])?;
                if rows.is_empty() && can_look && !store::face_done(&c)?.contains(&key) {
                    let models = models(&data);
                    let mut det = tv_ai::faces::Detector::load(&models)?;
                    let mut emb = tv_ai::faces::Embedder::load(&models)?;
                    faces_in(&mut det, &mut emb, &c, &m, None)?;
                    relabel(&c)?;
                    rows = store::faces_where(&c, "key=?1", &[&key])?;
                }
                if rows.is_empty() {
                    return Ok(None);
                }
                let all = store::all_faces(&c)?;
                let Some(f) = face_of(&rows, &all, &name) else { return Ok(None) };
                if let Some(b) = &before {
                    let kept = cover_pins(&c).into_iter().find(|((_, n), _)| *n == name);
                    // (the first one noted is what was there)
                    b.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert((name.clone(), kept));
                }
                put_cover_pin(&c, m.thumb.id(), &name, f)?;
                Ok(Some((m.thumb.id(), name, f)))
            };
            let _ = tx.send(find().unwrap_or(None));
            ctx.request_repaint();
        });
        self.ai.cover_rx = Some(rx);
    }
}

//! The worker thread: one job at a time (probe a phone, back it up, move
//! staged files to the drive). It reports to the window thread with a
//! channel and a posted message.

use super::{log, MSG_JOB_DONE, MSG_JOB_PROGRESS};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tv_backup::drive;
use tv_backup::hidden::{Hidden, WithHidden};
use tv_backup::import::SPARE_BYTES;
use tv_backup::source::{DeviceInfo, PhoneObj, PhoneSource};
use tv_backup::store::{self, now, Status};
use tv_backup::camera::CameraSummary;
use tv_backup::{plan_new, MoveSummary, Progress, RunSummary};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

/// Where a backup should put what it copies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackupTo {
    /// The laptop; straight to the drive only when the laptop can't take it.
    Auto,
    /// Always the laptop.
    Laptop,
    /// Like `Auto`, then move this phone's files to the drive.
    Drive,
}

/// Phone keys are the store's device keys (serial, else PnP id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Job {
    /// Is the phone unlocked and listing files?
    Probe(String),
    /// The last: the answer to "scan for faces?" (None: not asked).
    Backup(String, BackupTo, Option<bool>),
    /// Count what a backup of the phone would take (no copying).
    Count(String),
    /// Stage this PC's Camera Roll photos for the drive.
    CameraRoll,
    /// Mark everything on the phone now as already taken.
    Baseline(String),
    /// Move what waits on the laptop to the drive: all of it, or one device's.
    Move(Option<i64>),
    /// Index what a backup just copied (`rels` under `root`): search vectors,
    /// faces and text, whichever models are there.
    /// `then_move`: the device whose files go to the drive once this is done.
    Smart { root: PathBuf, rels: Vec<String>, then_move: Option<i64> },
    /// Thumbnails (both sizes) for what a backup just copied. Silent.
    Thumbs { root: PathBuf, rels: Vec<String> },
}

/// What is queued and what runs, so identical requests collapse.
#[derive(Debug, Default)]
pub(crate) struct Queue {
    pending: Vec<Job>,
    running: Option<Job>,
}

impl Queue {
    /// Queue a job; false if the same job is already queued or running.
    pub(crate) fn add(&mut self, j: Job) -> bool {
        if self.running.as_ref() == Some(&j) || self.pending.contains(&j) {
            return false;
        }
        self.pending.push(j);
        true
    }

    fn start(&mut self, j: &Job) {
        self.pending.retain(|p| p != j);
        self.running = Some(j.clone());
    }

    fn finish(&mut self) {
        self.running = None;
    }

    /// Is anything running or queued (an update waits for all of it)?
    pub(crate) fn busy(&self) -> bool {
        self.running.is_some() || !self.pending.is_empty()
    }

    /// Is a backup or a move running (a probe is too short to matter)?
    pub(crate) fn active(&self) -> bool {
        matches!(self.running, Some(Job::Backup(..) | Job::Move(_)))
    }

    /// Is a job running that Cancel can stop?
    pub(crate) fn cancellable(&self) -> bool {
        matches!(self.running, Some(Job::Backup(..) | Job::Move(_) | Job::Smart { .. } | Job::CameraRoll))
    }

    /// Is a backup, a move or a phone's count waiting (indexing and thumbnails
    /// step aside for it)?
    fn work_waits(&self) -> bool {
        self.pending.iter().any(|j| matches!(j, Job::Backup(..) | Job::Move(_) | Job::Count(_)))
    }
}

/// Where a backup went.
#[derive(Debug, Clone)]
pub(crate) struct Dest {
    pub laptop: bool,
    /// The backup drive's name, even when the files went to the laptop.
    pub label: String,
    /// The laptop was too full, so they went straight to the drive.
    pub straight: bool,
}

pub(crate) enum Outcome {
    Probe { ready: bool },
    /// A backup found nothing to list: the phone is locked (or not trusted).
    Locked { name: String },
    Baseline { name: String, count: usize },
    Backup { name: String, device_id: i64, dest: Dest, summary: RunSummary },
    /// The phone's new media was counted (or cleared when it is locked).
    Count,
    /// Camera Roll photos staged; None when the toggle is off.
    Camera { summary: Option<CameraSummary> },
    Move { label: String, summary: MoveSummary },
    /// `yielded`: stopped for a waiting job. `cancelled`: by the user or quit.
    Smart { yielded: bool, cancelled: bool },
    /// `yielded`: stopped for a waiting job.
    Thumbs { yielded: bool },
    Failed(String),
}

pub(crate) struct Done {
    pub job: Job,
    pub out: Outcome,
}

/// What the running job is doing now, for the tray tip and the progress toast.
#[derive(Debug, Clone, Default)]
pub(crate) struct Live {
    pub job: Option<Job>,
    /// Phone name, or the drive's name for a move.
    pub who: String,
    pub done: u64,
    pub total: u64,
    pub note: String,
}

pub(crate) struct Jobs {
    tx: Option<Sender<Job>>,
    queue: Arc<Mutex<Queue>>,
    cancel: Arc<AtomicBool>,
    pub(crate) live: Arc<Mutex<Live>>,
    pub(crate) done: Receiver<Done>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Jobs {
    pub(crate) fn start(hwnd: HWND, data_dir: PathBuf) -> Jobs {
        let (tx, rx) = channel::<Job>();
        let (dtx, drx) = channel::<Done>();
        let queue = Arc::new(Mutex::new(Queue::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let live = Arc::new(Mutex::new(Live::default()));
        let w = Worker { hwnd: hwnd.0 as isize, data_dir, queue: queue.clone(), cancel: cancel.clone(), live: live.clone(), done: dtx };
        let handle = std::thread::Builder::new().name("agent-jobs".into()).spawn(move || w.run(rx)).ok();
        Jobs { tx: Some(tx), queue, cancel, live, done: drx, handle }
    }

    /// Queue a job unless an identical one is waiting or running.
    pub(crate) fn submit(&self, j: Job) -> bool {
        let added = self.queue.lock().map(|mut q| q.add(j.clone())).unwrap_or(false);
        if added {
            if let Some(tx) = &self.tx {
                let _ = tx.send(j);
            }
        }
        added
    }

    pub(crate) fn busy(&self) -> bool {
        self.queue.lock().map(|q| q.busy()).unwrap_or(true)
    }

    pub(crate) fn active(&self) -> bool {
        self.queue.lock().map(|q| q.active()).unwrap_or(false)
    }

    pub(crate) fn cancellable(&self) -> bool {
        self.queue.lock().map(|q| q.cancellable()).unwrap_or(false)
    }

    /// The smart jobs running or queued: (root, rels).
    pub(crate) fn smart_jobs(&self) -> Vec<(PathBuf, Vec<String>)> {
        let Ok(q) = self.queue.lock() else { return Vec::new() };
        q.running
            .iter()
            .chain(&q.pending)
            .filter_map(|j| match j {
                Job::Smart { root, rels, .. } => Some((root.clone(), rels.clone())),
                _ => None,
            })
            .collect()
    }

    /// Stop the running job (after the file it is on) and drop what waits.
    pub(crate) fn cancel(&self) {
        if let Ok(mut q) = self.queue.lock() {
            q.pending.clear();
            // thumbnails stop too, though the tray offers no Cancel for them
            if q.cancellable() || matches!(q.running, Some(Job::Thumbs { .. })) {
                self.cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Ask the worker to stop and wait up to 3 s for it (the process leaves
    /// anyway: a phone read can't always be interrupted).
    pub(crate) fn shutdown(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.tx = None;
        if let Some(h) = self.handle.take() {
            let t0 = Instant::now();
            while !h.is_finished() && t0.elapsed() < Duration::from_secs(3) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

struct Worker {
    hwnd: isize,
    data_dir: PathBuf,
    queue: Arc<Mutex<Queue>>,
    cancel: Arc<AtomicBool>,
    live: Arc<Mutex<Live>>,
    done: Sender<Done>,
}

impl Worker {
    fn post(&self, msg: u32) {
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as *mut core::ffi::c_void)), msg, WPARAM(0), LPARAM(0));
        }
    }

    fn run(self, rx: Receiver<Job>) {
        let _com = tv_backup::wpd::com_init().map_err(|e| log(&format!("worker COM: {e:#}"))).ok();
        let store = match store::open(&self.data_dir) {
            Ok(s) => Some(s),
            Err(e) => {
                log(&format!("worker store: {e:#}"));
                None
            }
        };
        while let Ok(job) = rx.recv() {
            if let Ok(mut q) = self.queue.lock() {
                q.start(&job);
            }
            self.cancel.store(false, Ordering::Relaxed);
            let out = match &store {
                Some(s) => match self.run_job(s, &job) {
                    Ok(o) => o,
                    Err(e) => Outcome::Failed(format!("{e:#}")),
                },
                None => Outcome::Failed("Can't open the backup database.".into()),
            };
            if let Some(s) = &store {
                let _ = s.clear_status();
                if matches!(job, Job::Count(_)) {
                    let _ = s.set_check_progress(None);
                }
            }
            if let Ok(mut l) = self.live.lock() {
                *l = Live::default();
            }
            if let Ok(mut q) = self.queue.lock() {
                q.finish();
            }
            let _ = self.done.send(Done { job, out });
            self.post(MSG_JOB_DONE);
        }
    }

    /// Report progress: at most every 500 ms to backup.db, the tray and the toast.
    fn reporter<'a>(&'a self, store: &'a store::Store, job: &'a str, device: Option<i64>, who: &'a str) -> impl Fn(Progress) + 'a {
        let last = Cell::new(Instant::now() - Duration::from_secs(1));
        move |p: Progress| {
            if last.get().elapsed() < Duration::from_millis(500) && p.done < p.total {
                return;
            }
            last.set(Instant::now());
            if let Ok(mut l) = self.live.lock() {
                l.who = who.to_string();
                l.done = p.done;
                l.total = p.total;
                l.note = p.note.clone();
            }
            let _ = store.set_status(&Status { job: job.into(), device, done: p.done, total: p.total, bytes: p.bytes, note: p.note, at: now() });
            self.post(MSG_JOB_PROGRESS);
        }
    }

    fn set_live(&self, job: Job, who: &str, note: &str) {
        if let Ok(mut l) = self.live.lock() {
            *l = Live { job: Some(job), who: who.into(), done: 0, total: 0, note: note.into() };
        }
        self.post(MSG_JOB_PROGRESS);
    }

    fn run_job(&self, store: &store::Store, job: &Job) -> anyhow::Result<Outcome> {
        // what was still queued when phone backup was turned off doesn't run
        anyhow::ensure!(store.config()?.enabled, "phone backup is off");
        match job {
            Job::Probe(key) => {
                let dev = find_device(key)?;
                let src = tv_backup::wpd::WpdSource::open(&dev)?;
                let ready = src.ready();
                // only once it lists: a locked phone is retried every 5 s
                if ready && dev.kind == "iphone" {
                    name_phone(store, &dev);
                }
                Ok(Outcome::Probe { ready })
            }
            Job::Count(key) => {
                let dev = find_device(key)?;
                let src = tv_backup::wpd::WpdSource::open(&dev)?;
                let device = store.upsert_device(&dev.info())?;
                // for the checking toast and the page's ring; not a `Status`,
                // which would show a running job
                self.set_live(job.clone(), &device.name, "");
                let mut last: Option<Instant> = None;
                let mut step = |f: f32| {
                    if f < 1.0 && last.is_some_and(|t| t.elapsed() < Duration::from_millis(250)) {
                        return;
                    }
                    last = Some(Instant::now());
                    let permille = (f * 1000.0) as u32;
                    if let Ok(mut l) = self.live.lock() {
                        (l.done, l.total) = (u64::from(permille), 1000);
                    }
                    let _ = store.set_check_progress(Some((key, permille)));
                    self.post(MSG_JOB_PROGRESS);
                };
                // a locked phone lists nothing: its count is unknown, not zero
                let mut objs = if src.ready() { src.list_with(&mut step)? } else { Vec::new() };
                if dev.kind == "iphone" && !objs.is_empty() {
                    let hidden = Hidden::new(&dev.pnp_id, &self.data_dir);
                    objs.extend(hidden.list());
                    log_hidden(&device.name, &hidden);
                }
                if objs.is_empty() {
                    store.clear_counts(device.id)?;
                    return Ok(Outcome::Count);
                }
                let (n, bytes) = plan_new(objs, store, &device, None, false).totals();
                store.set_counts(device.id, n, bytes)?;
                log(&format!("count {}: {n} new", device.name));
                Ok(Outcome::Count)
            }
            Job::CameraRoll => {
                let cfg = store.config()?;
                if !cfg.camera_roll {
                    return Ok(Outcome::Camera { summary: None });
                }
                store.camera_device()?;
                let root = tv_backup::camera::roll_dir();
                let summary = tv_backup::camera::stage_roll(store, &root, &self.cancel)?;
                if summary.staged > 0 || summary.failed > 0 || !summary.notes.is_empty() {
                    log(&format!("camera roll: staged {}, failed {}", summary.staged, summary.failed));
                    for n in &summary.notes {
                        log(&format!("  {n}"));
                    }
                }
                Ok(Outcome::Camera { summary: Some(summary) })
            }
            Job::Backup(key, to, _) => {
                let dev = find_device(key)?;
                let device = store.upsert_device(&dev.info())?;
                // the stored name: the phone's own, kept when this listing couldn't read it
                let who = device.name.clone();
                self.set_live(job.clone(), &who, "Looking at the phone");
                let _ = store.set_status(&Status { job: "backup".into(), device: Some(device.id), note: "Looking at the phone".into(), at: now(), ..Default::default() });
                let wpd = tv_backup::wpd::WpdSource::open(&dev)?;
                let hidden = (dev.kind == "iphone").then(|| Hidden::new(&dev.pnp_id, &self.data_dir));
                let src = ListOnce::new(WithHidden { inner: wpd, hidden });
                let cfg = store.config()?;
                let drive_root = cfg.drive.as_ref().and_then(drive::locate);
                let objs = src.list()?;
                log(&format!("backup {who}: {} files listed", objs.len()));
                if objs.is_empty() {
                    log(&format!("backup {who}: phone shows {}", src.inner.inner.outline()));
                    // a locked iPhone lists nothing: say so rather than "nothing new"
                    let _ = store.clear_status();
                    return Ok(Outcome::Locked { name: who });
                }
                let need = plan_new(objs, store, &device, None, false).totals().1;
                // the laptop first, so the phone is free soon; the drive gets it after
                let laptop_free = match std::fs::create_dir_all(&cfg.staging) {
                    Ok(()) => drive::free_bytes(&cfg.staging).unwrap_or(u64::MAX),
                    Err(e) => {
                        log(&format!("laptop folder: {e}"));
                        0
                    }
                };
                let drive_free = drive_root.as_ref().and_then(|p| drive::free_bytes(p).ok());
                let on_drive = drive_root.filter(|_| straight_to_drive(need, laptop_free, drive_free, *to));
                let straight = on_drive.is_some();
                if straight {
                    log(&format!("backup {who}: {need} needed, {laptop_free} free on the laptop: straight to the drive"));
                }
                let (root, laptop) = match on_drive {
                    Some(p) => (p, false),
                    None => (cfg.staging.clone(), true),
                };
                let label = cfg.drive.as_ref().map(|d| d.label.clone()).unwrap_or_else(|| "the backup drive".into());
                log(&format!("backup {who}: {} to plan, {}", need, if laptop { "laptop" } else { "drive" }));
                let progress = self.reporter(store, "backup", Some(device.id), &who);
                let mut summary = tv_backup::backup(&src, store, &device, &root, laptop, &progress, &self.cancel)?;
                log(&format!("backup {who}: copied {}, skipped {}, failed {}", summary.copied, summary.skipped, summary.failed));
                for n in &summary.notes {
                    log(&format!("  {n}"));
                }
                if let Some(h) = &src.inner.hidden {
                    log_hidden(&who, h);
                    if h.problem().is_some() && !h.unavailable() {
                        summary.hints.push("Hidden photos couldn't be read this time.".into());
                    }
                }
                drop(progress);
                Ok(Outcome::Backup { name: who, device_id: device.id, dest: Dest { laptop, label, straight }, summary })
            }
            Job::Baseline(key) => {
                let dev = find_device(key)?;
                let hidden = (dev.kind == "iphone").then(|| Hidden::new(&dev.pnp_id, &self.data_dir));
                let src = WithHidden { inner: tv_backup::wpd::WpdSource::open(&dev)?, hidden };
                let device = store.upsert_device(&dev.info())?;
                let keys: Vec<(String, u64)> = src.list()?.into_iter().map(|o| (o.key, o.size)).collect();
                store.baseline(device.id, &keys)?;
                log(&format!("baseline {}: {} items", device.name, keys.len()));
                Ok(Outcome::Baseline { name: device.name, count: keys.len() })
            }
            Job::Smart { root, rels, .. } => {
                self.set_live(job.clone(), "", "Indexing for search");
                let _low = Background::begin();
                let (clips, faces, texts, yielded) = self.smart(store, root, rels)?;
                log(&format!("indexed {} photos and videos, looked at {} photos for faces, read text in {}{}", clips, faces, texts, if yielded { " (stopped for another job)" } else { "" }));
                Ok(Outcome::Smart { yielded, cancelled: self.cancel.load(Ordering::Relaxed) })
            }
            Job::Thumbs { root, rels } => {
                // the cache was deleted: thumbnails are then made only as they're scrolled to
                if crate::warm::on_demand() {
                    return Ok(Outcome::Thumbs { yielded: false });
                }
                let _low = Background::begin();
                let items = find_items(&self.data_dir, root, &fallback_roots(&store.config()?), rels)?;
                let keys = items.into_iter().map(|i| i.thumb).collect();
                let (cancel, queue) = (&self.cancel, &self.queue);
                let cancelled = || cancel.load(Ordering::Relaxed);
                let waits = || queue.lock().map(|q| q.work_waits()).unwrap_or(false);
                // every worker asks this first, so each lowers its own priority here
                let stop = || {
                    thread_local!(static LOW: Cell<bool> = const { Cell::new(false) });
                    if !LOW.replace(true) {
                        // never ended: the thread goes with the job
                        std::mem::forget(Background::begin());
                    }
                    cancelled() || waits()
                };
                let provider = Some(crate::loader::video_thumb_provider());
                let (made, failed) = tv_thumbs::fill(&self.data_dir, keys, provider, 2, &|_, _| {}, &stop, &|_| {})?;
                log(&format!("thumbnails: {made} made, {failed} failed"));
                Ok(Outcome::Thumbs { yielded: !cancelled() && waits() })
            }
            Job::Move(only) => {
                let cfg = store.config()?;
                let Some(d) = cfg.drive.as_ref() else { anyhow::bail!("No backup drive chosen.") };
                let Some(root) = drive::locate(d) else { anyhow::bail!("{} isn't plugged in.", d.label) };
                self.set_live(job.clone(), &d.label, "Starting");
                let progress = self.reporter(store, "move", *only, &d.label);
                let summary = tv_backup::move_staged(store, &cfg.staging, &root, cfg.keep_laptop_copy, *only, &progress, &self.cancel)?;
                log(&format!("move to {}: moved {}, skipped {}, failed {}", d.label, summary.moved, summary.skipped, summary.failed));
                for n in &summary.notes {
                    log(&format!("  {n}"));
                }
                Ok(Outcome::Move { label: d.label.clone(), summary })
            }
        }
    }

    /// Search vectors, faces and text for the files a backup copied, for
    /// whichever models are there. It writes its progress to backup.db (done
    /// and total over all steps) and stops for a waiting backup or move (or
    /// Cancel). The models are dropped on return. Returns (vectors made,
    /// photos looked at for faces, photos read for text, stopped for a
    /// waiting job).
    fn smart(&self, store: &store::Store, root: &std::path::Path, rels: &[String]) -> anyhow::Result<(usize, usize, usize, bool)> {
        use crate::app::ai::{embed_clip, models, read_ocr, scan_faces};
        let m = models(&self.data_dir);
        let clip_ok = tv_ai::missing(&m, tv_ai::CLIP_FILES).is_empty();
        let faces_ok = tv_ai::missing(&m, tv_ai::FACE_FILES).is_empty();
        // the files may have moved to the drive since the question was asked
        let items = find_items(&self.data_dir, root, &fallback_roots(&store.config()?), rels)?;
        let c = tv_ai::store::open(&self.data_dir)?;
        let have_clip = if clip_ok { tv_ai::store::clip_keys(&c)? } else { Default::default() };
        let have_face = if faces_ok { tv_ai::store::face_done(&c)? } else { Default::default() };
        let have_ocr = tv_ai::ocr::done(&c)?;
        let clip_todo: Vec<&tv_thumbs::ThumbKey> = if clip_ok { items.iter().filter(|i| !have_clip.contains(&(i.thumb.id() as i64))).map(|i| &i.thumb).collect() } else { Vec::new() };
        let face_todo: Vec<&tv_people::MediaRef> = if faces_ok { items.iter().filter(|i| !i.is_video && !have_face.contains(&(i.thumb.id() as i64))).collect() } else { Vec::new() };
        let ocr_todo: Vec<&tv_people::MediaRef> = items.iter().filter(|i| !i.is_video && !have_ocr.contains(&(i.thumb.id() as i64))).collect();
        let total = (clip_todo.len() + face_todo.len() + ocr_todo.len()) as u64;
        if total == 0 {
            return Ok((0, 0, 0, false));
        }
        let cancelled = || self.cancel.load(Ordering::Relaxed);
        let waits = || self.queue.lock().map(|q| q.work_waits()).unwrap_or(false);
        let stop = || cancelled() || waits();
        // at most every 500 ms, like the other jobs
        let last = Cell::new(Instant::now() - Duration::from_secs(1));
        let report = |done: usize, note: &str| {
            if last.get().elapsed() < Duration::from_millis(500) && (done as u64) < total {
                return;
            }
            last.set(Instant::now());
            let _ = store.set_status(&Status { job: "smart".into(), done: done as u64, total, note: note.into(), at: now(), ..Default::default() });
        };
        report(0, "Search by description");
        let (mut clips, mut looked, mut texts) = (0, 0, 0);
        let mut base = 0;
        if !clip_todo.is_empty() && !stop() {
            let run = || -> anyhow::Result<usize> {
                let mut model = tv_ai::clip::ClipImage::load(&m)?;
                let thumbs = tv_thumbs::StoreReader::open(&self.data_dir)?;
                let provider = crate::loader::video_thumb_provider();
                Ok(embed_clip(&c, &mut model, &thumbs, provider.as_ref(), &clip_todo, &mut |k| report(k, "Search by description"), &stop)?.0)
            };
            match run() {
                Ok(n) => clips = n,
                Err(e) => log(&format!("indexing vectors: {e:#}")),
            }
        }
        base += clip_todo.len();
        if !face_todo.is_empty() && !stop() {
            let run = || -> anyhow::Result<usize> {
                let n = Cell::new(0);
                scan_faces(&c, &m, &face_todo, &mut |k| {
                    n.set(k);
                    report(base + k, "Faces");
                }, &stop)?;
                Ok(n.get())
            };
            match run() {
                Ok(n) => looked = n,
                Err(e) => log(&format!("indexing faces: {e:#}")),
            }
        }
        base += face_todo.len();
        if !ocr_todo.is_empty() && !stop() {
            let run = || -> anyhow::Result<usize> {
                let mut eng = tv_ai::ocr::Engine::new()?;
                read_ocr(&c, &mut eng, &ocr_todo, &mut |k| report(base + k, "Text in photos"), &stop)
            };
            match run() {
                Ok(n) => texts = n,
                Err(e) => log(&format!("reading text: {e:#}")),
            }
        }
        Ok((clips, looked, texts, !cancelled() && waits()))
    }
}

/// Does a backup skip the laptop? Only when it can't take it all, the drive
/// is allowed, plugged in and can.
fn straight_to_drive(need: u64, laptop_free: u64, drive_free: Option<u64>, to: BackupTo) -> bool {
    let fits = |free: u64| free.saturating_sub(SPARE_BYTES) >= need;
    !fits(laptop_free) && to != BackupTo::Laptop && drive_free.is_some_and(fits)
}

/// Where else a backup's files can be by now: the laptop folder and the drive.
fn fallback_roots(cfg: &store::Config) -> Vec<PathBuf> {
    let mut v = vec![cfg.staging.clone()];
    v.extend(cfg.drive.as_ref().and_then(drive::locate));
    v
}

/// Library rows of the files a backup copied: under `root`, else the same
/// path under one of `others`.
fn find_items(data: &std::path::Path, root: &std::path::Path, others: &[PathBuf], rels: &[String]) -> anyhow::Result<Vec<tv_people::MediaRef>> {
    let (mut out, mut missing) = new_items(data, root, rels, true)?;
    for other in others.iter().filter(|o| o.as_path() != root) {
        if missing.is_empty() {
            break;
        }
        let (got, still) = new_items(data, other, &missing, false)?;
        out.extend(got);
        missing = still;
    }
    Ok(out)
}

/// The rows of `rels` under `root`, as the gallery would read them, and the
/// rels it lacks. `add`: make `root` a library root if it isn't one.
fn new_items(data: &std::path::Path, root: &std::path::Path, rels: &[String], add: bool) -> anyhow::Result<(Vec<tv_people::MediaRef>, Vec<String>)> {
    use rusqlite::OptionalExtension;
    let c = tv_core::db::open(&data.join("library.db"))?;
    let root_id = if add {
        Some(tv_core::scan::upsert_root(&c, root)?)
    } else {
        match tv_core::volume::resolve(root) {
            Ok(v) => c.query_row("SELECT id FROM roots WHERE volume=?1 AND rel=?2", [&v.volume, &v.rel], |r| r.get::<_, i64>(0)).optional()?,
            Err(_) => None,
        }
    };
    let Some(root_id) = root_id else { return Ok((Vec::new(), rels.to_vec())) };
    let volume: String = c.query_row("SELECT volume FROM roots WHERE id=?1", [root_id], |r| r.get(0))?;
    use tv_core::health::{NO_DATE_SQL, NO_PLACE_SQL};
    let mut st = c.prepare(&format!(
        "SELECT id, is_video, taken, rel_path, size, mtime, taken + COALESCE(tz_offset_s, 0), NOT ({NO_PLACE_SQL}), NOT ({NO_DATE_SQL}) FROM media m
         WHERE root_id=?1 AND rel_path=?2 COLLATE NOCASE AND trashed=0 AND live_of IS NULL AND {}",
        tv_core::db::shown("m")
    ))?;
    let (mut out, mut missing) = (Vec::new(), Vec::new());
    for rel in rels {
        let row = st.query_row(rusqlite::params![root_id, rel], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?, r.get::<_, bool>(7)?, r.get::<_, bool>(8)?)));
        let Ok((id, is_video, taken, rel, size, mtime, local, placed, dated)) = row else {
            missing.push(rel.clone());
            continue;
        };
        let path = root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let ident = format!("{volume}|{rel}");
        let thumb = tv_thumbs::ThumbKey::new(&ident, path.clone(), size as u64, mtime);
        out.push(tv_people::MediaRef { id, path, is_video, taken, local, thumb, ident, motion: None, size: size as u64, placed, dated });
    }
    Ok((out, missing))
}

/// Runs the thread at background priority (low CPU, disk and memory) until dropped.
struct Background;

impl Background {
    fn begin() -> Background {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
        }
        Background
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_END};
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
        }
    }
}

/// Ask an unnamed iPhone for its name (Apple's service is started for it if
/// nothing serves it) and store it.
fn name_phone(store: &store::Store, dev: &tv_backup::wpd::WpdDevice) {
    let info = dev.info();
    let Ok(known) = store.devices() else { return };
    if known.iter().any(|d| d.key == info.key && !store::generic_name(&d.name)) {
        return;
    }
    let apple = tv_backup::wpd::devices().map(|v| v.iter().filter(|d| d.kind == "iphone").count()).unwrap_or(0);
    let Some(name) = tv_backup::name_starting_service(&dev.pnp_id, apple) else {
        log("phone not named");
        return;
    };
    match store.upsert_device(&DeviceInfo { name, ..info }) {
        Ok(d) => log(&format!("phone named {}", d.name)),
        Err(e) => log(&format!("phone name: {e:#}")),
    }
}

/// What reading the hidden photos ran into (counts only, never names).
fn log_hidden(who: &str, h: &Hidden) {
    if let Some(p) = h.problem() {
        log(&format!("{who}: hidden photos: {p}"));
    }
    if h.missing() > 0 {
        log(&format!("{who}: {} hidden items aren't on the phone", h.missing()));
    }
}

/// The connected phone with this store key.
fn find_device(key: &str) -> anyhow::Result<tv_backup::wpd::WpdDevice> {
    tv_backup::wpd::devices()?.into_iter().find(|d| d.info().key == key).ok_or_else(|| anyhow::anyhow!("The phone isn't connected anymore."))
}

/// Lists the phone once: a backup needs the list to size the job and again to run it.
struct ListOnce<S: PhoneSource> {
    inner: S,
    list: RefCell<Option<Vec<PhoneObj>>>,
}

impl<S: PhoneSource> ListOnce<S> {
    fn new(inner: S) -> Self {
        ListOnce { inner, list: RefCell::new(None) }
    }
}

impl<S: PhoneSource> PhoneSource for ListOnce<S> {
    fn info(&self) -> DeviceInfo {
        self.inner.info()
    }

    fn list(&self) -> anyhow::Result<Vec<PhoneObj>> {
        if let Some(l) = self.list.borrow().as_ref() {
            return Ok(l.clone());
        }
        let l = self.inner.list()?;
        *self.list.borrow_mut() = Some(l.clone());
        Ok(l)
    }

    fn read(&self, obj: &PhoneObj, out: &mut dyn std::io::Write) -> anyhow::Result<u64> {
        self.inner.read(obj, out)
    }

    fn prepare(&self, objs: &[&PhoneObj]) {
        self.inner.prepare(objs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tv_backup::FolderSource;

    #[test]
    fn identical_jobs_collapse() {
        let mut q = Queue::default();
        assert!(q.add(Job::Backup("a".into(), BackupTo::Auto, None)));
        assert!(!q.add(Job::Backup("a".into(), BackupTo::Auto, None)));
        assert!(q.add(Job::Backup("b".into(), BackupTo::Auto, None)));
        assert!(q.add(Job::Move(None)));
        assert!(!q.add(Job::Move(None)));
        assert!(q.add(Job::Move(Some(3))), "another device's move is another job");
        assert!(q.add(Job::Count("a".into())));
        assert!(q.add(Job::CameraRoll));
        assert!(!q.add(Job::CameraRoll));
        q.start(&Job::Backup("a".into(), BackupTo::Auto, None));
        assert!(q.active());
        assert!(!q.add(Job::Backup("a".into(), BackupTo::Auto, None)), "running counts");
        q.finish();
        assert!(!q.active());
        assert!(q.add(Job::Backup("a".into(), BackupTo::Auto, None)));
        assert!(q.add(Job::Probe("a".into())));
    }

    #[test]
    fn indexing_steps_aside_for_backup_and_move() {
        let smart = Job::Smart { root: PathBuf::from("r"), rels: vec!["a.jpg".into()], then_move: None };
        let mut q = Queue::default();
        assert!(q.add(smart.clone()));
        assert!(!q.add(smart.clone()));
        q.start(&smart);
        assert!(q.cancellable() && !q.active() && !q.work_waits());
        assert!(q.add(Job::Probe("a".into())));
        assert!(!q.work_waits());
        assert!(q.add(Job::Move(None)));
        assert!(q.work_waits());
        q.finish();
        assert!(!q.cancellable());
    }

    #[test]
    fn new_items_reads_the_copied_rows() {
        let base = std::env::temp_dir().join(format!("tv-agent-newitems-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("root").join("Photos from 2026");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.jpg"), b"not really a jpeg").unwrap();
        let mut c = tv_core::db::open(&base.join("library.db")).unwrap();
        tv_core::scan::upsert_root(&c, &base.join("root")).unwrap();
        tv_core::scan::scan_dirs(&mut c, &base.join("root"), &[dir.clone()], |_, _, _| {}).unwrap();
        drop(c);
        let rels = ["Photos from 2026/a.jpg".to_string(), "Photos from 2026/none.jpg".to_string()];
        let (got, missing) = new_items(&base, &base.join("root"), &rels, true).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, dir.join("a.jpg"));
        assert!(got[0].ident.ends_with("|Photos from 2026/a.jpg"));
        assert_eq!(missing, ["Photos from 2026/none.jpg"]);

        // moved since: found under another library root, and no root is made for a folder that isn't one
        std::fs::create_dir_all(base.join("stage")).unwrap();
        std::fs::create_dir_all(base.join("other")).unwrap();
        let got = find_items(&base, &base.join("stage"), &[base.join("other"), base.join("root")], &rels).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, dir.join("a.jpg"));
        let c = tv_core::db::open(&base.join("library.db")).unwrap();
        let roots: i64 = c.query_row("SELECT COUNT(*) FROM roots", [], |r| r.get(0)).unwrap();
        assert_eq!(roots, 2, "root and stage");
        drop(c);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_laptop_comes_first() {
        let gb = 1u64 << 30;
        let (roomy, full) = (SPARE_BYTES + 10 * gb, SPARE_BYTES + gb);
        assert!(!straight_to_drive(5 * gb, roomy, Some(roomy), BackupTo::Auto));
        assert!(straight_to_drive(5 * gb, full, Some(roomy), BackupTo::Auto));
        assert!(straight_to_drive(5 * gb, full, Some(roomy), BackupTo::Drive));
        assert!(!straight_to_drive(5 * gb, full, Some(roomy), BackupTo::Laptop));
        assert!(!straight_to_drive(5 * gb, full, Some(full), BackupTo::Auto));
        assert!(!straight_to_drive(5 * gb, full, None, BackupTo::Auto));
    }

    #[test]
    fn probe_is_not_active() {
        let mut q = Queue::default();
        q.start(&Job::Probe("a".into()));
        assert!(!q.active());
    }

    #[test]
    fn list_is_read_once() {
        let d = std::env::temp_dir().join(format!("tv-agent-listonce-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.jpg"), b"x").unwrap();
        let s = ListOnce::new(FolderSource::new(&d, "t"));
        let first = s.list().unwrap();
        std::fs::write(d.join("b.jpg"), b"y").unwrap();
        assert_eq!(s.list().unwrap(), first);
        assert_eq!(first.len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }
}

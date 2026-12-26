//! Worker threads. Two tiers so SSD cache hits never wait behind HDD decodes:
//! - fast: look up thumbs.db and decode the stored JPEG (~1 ms)
//! - slow: read the original from the HDD, decode, downscale, store
//!
//! Visible requests are served newest-first; ones the UI stopped asking for
//! (scrolled away) are dropped before any work is done on them.
//!
//! Small thumbnails are shrunk from the 256 px ones when first asked for; a
//! thread of their own stores them, so showing one never waits for a write.

use crate::gen::{self, GenError, Provider};
use crate::store::{Hit, Store};
use image::RgbaImage;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, RwLock};

/// A visible request not renewed for this many frames is dropped.
const STALE_FRAMES: u64 = 3;
/// Small thumbnails waiting to be stored; more are dropped (made again next time).
const SMALL_QUEUE: usize = 256;
/// Most small thumbnails stored in one transaction.
const SMALL_BATCH: usize = 64;

/// One size of one thumbnail: (key, true = the small one).
pub type Slot = (u64, bool);

pub struct Job {
    pub key: Slot,
    pub path: PathBuf,
    pub frame: u64,
    pub seq: u64,
    /// Visible now (true) or background prefetch (false, never dropped, lowest priority).
    pub hot: bool,
}

pub enum DoneKind {
    /// The picture, and the size of the 256 px thumbnail (a small one's too).
    Ready(RgbaImage, [u32; 2]),
    Failed(String),
    Dropped,
}

pub struct Done {
    pub key: Slot,
    pub kind: DoneKind,
}

#[derive(Default)]
struct Queue {
    jobs: HashMap<Slot, Job>,
}

struct Lane {
    q: Mutex<Queue>,
    cv: Condvar,
}

impl Lane {
    fn new() -> Self {
        Lane { q: Mutex::new(Queue::default()), cv: Condvar::new() }
    }
}

struct Shared {
    fast: Lane,
    slow: Lane,
    frame: AtomicU64,
    quit: AtomicBool,
    provider: RwLock<Option<Arc<Provider>>>,
    tx: Mutex<Sender<Done>>,
    wake: Box<dyn Fn() + Send + Sync>,
    /// (key, the 256 px size, the small picture) to be stored.
    small_tx: SyncSender<(u64, u32, u32, RgbaImage)>,
}

impl Shared {
    fn send(&self, key: Slot, kind: DoneKind) {
        let _ = self.tx.lock().unwrap().send(Done { key, kind });
        (self.wake)();
    }

    /// Sends what `slot` asked for, given its 256 px thumbnail.
    fn ready(&self, slot: Slot, full: RgbaImage) {
        let size = [full.width(), full.height()];
        let img = if slot.1 {
            let small = gen::shrink(&full);
            let _ = self.small_tx.try_send((slot.0, size[0], size[1], small.clone()));
            small
        } else {
            full
        };
        self.send(slot, DoneKind::Ready(img, size));
    }

    /// Block until a job is available. Drops stale visible jobs on the way.
    fn pop(&self, lane: &Lane) -> Option<Job> {
        let mut q = lane.q.lock().unwrap();
        loop {
            if self.quit.load(Ordering::Relaxed) {
                return None;
            }
            let now = self.frame.load(Ordering::Relaxed);
            let stale: Vec<Slot> =
                q.jobs.values().filter(|j| j.hot && j.frame + STALE_FRAMES < now).map(|j| j.key).collect();
            for k in stale {
                q.jobs.remove(&k);
                self.send(k, DoneKind::Dropped);
            }
            let best = q
                .jobs
                .values()
                .max_by_key(|j| (j.hot, j.frame, std::cmp::Reverse(j.seq)))
                .map(|j| j.key);
            if let Some(k) = best {
                return q.jobs.remove(&k);
            }
            q = lane.cv.wait(q).unwrap();
        }
    }
}

pub struct Pool {
    shared: Arc<Shared>,
}

impl Pool {
    pub fn new(db: &Path, tx: Sender<Done>, wake: Box<dyn Fn() + Send + Sync>) -> anyhow::Result<Self> {
        Store::create(db)?;
        let (small_tx, small_rx) = sync_channel(SMALL_QUEUE);
        let shared = Arc::new(Shared {
            fast: Lane::new(),
            slow: Lane::new(),
            frame: AtomicU64::new(0),
            quit: AtomicBool::new(false),
            provider: RwLock::new(None),
            tx: Mutex::new(tx),
            wake,
            small_tx,
        });
        // never joined: it ends once the workers have, and exit doesn't wait
        let store = Store::open(db)?;
        std::thread::Builder::new().name("thumb-small".into()).spawn(move || small_writer(small_rx, store))?;
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let slow_n = (cores / 4).clamp(2, 4);
        let fast_n = (cores / 4).clamp(2, 4);
        for i in 0..fast_n {
            let (s, store) = (shared.clone(), Store::open(db)?);
            std::thread::Builder::new().name(format!("thumb-fast-{i}")).spawn(move || fast_worker(s, store))?;
        }
        for i in 0..slow_n {
            let (s, store) = (shared.clone(), Store::open(db)?);
            std::thread::Builder::new().name(format!("thumb-slow-{i}")).spawn(move || slow_worker(s, store))?;
        }
        Ok(Pool { shared })
    }

    pub fn set_frame(&self, f: u64) {
        self.shared.frame.store(f, Ordering::Relaxed);
    }

    pub fn set_provider(&self, p: Option<Arc<Provider>>) {
        *self.shared.provider.write().unwrap() = p;
    }

    pub fn submit(&self, job: Job) {
        let lane = &self.shared.fast;
        lane.q.lock().unwrap().jobs.insert(job.key, job);
        lane.cv.notify_one();
    }

    /// Renew a queued request. Promotes a prefetch to visible.
    pub fn touch(&self, key: Slot, frame: u64, hot: bool) {
        for lane in [&self.shared.fast, &self.shared.slow] {
            if let Some(j) = lane.q.lock().unwrap().jobs.get_mut(&key) {
                j.frame = frame;
                j.hot |= hot;
                return;
            }
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.quit.store(true, Ordering::Relaxed);
        self.shared.fast.cv.notify_all();
        self.shared.slow.cv.notify_all();
    }
}

fn fast_worker(s: Arc<Shared>, store: Store) {
    while let Some(job) = s.pop(&s.fast) {
        let (key, small) = job.key;
        if small {
            // missing or corrupt: made from the 256 px one below
            if let Ok(Some((w, h, bytes))) = store.get_small(key) {
                if let Ok(img) = gen::decode_jpeg(&bytes) {
                    s.send(job.key, DoneKind::Ready(img, [w, h]));
                    continue;
                }
            }
        }
        match store.get(key) {
            Ok(Some(Hit::Data(bytes))) => match gen::decode_jpeg(&bytes) {
                Ok(img) => s.ready(job.key, img),
                Err(_) => to_slow(&s, job), // corrupt entry: regenerate
            },
            Ok(Some(Hit::Failed(e))) => s.send(job.key, DoneKind::Failed(e)),
            Ok(None) | Err(_) => to_slow(&s, job),
        }
    }
}

fn to_slow(s: &Shared, job: Job) {
    s.slow.q.lock().unwrap().jobs.insert(job.key, job);
    s.slow.cv.notify_one();
}

/// Encodes and stores small thumbnails, whatever is waiting at once.
fn small_writer(rx: Receiver<(u64, u32, u32, RgbaImage)>, store: Store) {
    while let Ok(first) = rx.recv() {
        let rows: Vec<_> = std::iter::once(first)
            .chain(rx.try_iter())
            .take(SMALL_BATCH)
            .filter_map(|(key, w, h, img)| Some((key, w, h, gen::encode_jpeg(&img, 75).ok()?)))
            .collect();
        let _ = store.put_small_many(&rows);
    }
}

fn slow_worker(s: Arc<Shared>, store: Store) {
    while let Some(job) = s.pop(&s.slow) {
        let key = job.key.0;
        // the other size's job may just have made it
        match store.get(key) {
            Ok(Some(Hit::Data(bytes))) => {
                if let Ok(img) = gen::decode_jpeg(&bytes) {
                    s.ready(job.key, img);
                    continue;
                }
            }
            Ok(Some(Hit::Failed(e))) => {
                s.send(job.key, DoneKind::Failed(e));
                continue;
            }
            Ok(None) | Err(_) => {}
        }
        let provider = s.provider.read().unwrap().clone();
        match gen::generate(&job.path, provider.as_deref()) {
            Ok(img) => {
                if let Ok(jpeg) = gen::encode_jpeg(&img, 82) {
                    let _ = store.put(key, img.width(), img.height(), &jpeg);
                }
                s.ready(job.key, img);
            }
            Err(e) => {
                if let GenError::Decode(m) = &e {
                    let _ = store.put_failed(key, m);
                }
                s.send(job.key, DoneKind::Failed(e.message().to_string()));
            }
        }
    }
}

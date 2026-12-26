//! Tile sources, background rendering workers and the GPU texture cache.

use crate::mbtiles::MbTiles;
use crate::mvt::{self, Tile};
use crate::pmtiles::Archive;

enum Src {
    Pm(Archive),
    Mb(MbTiles),
}

impl Src {
    fn max_zoom(&self) -> u8 {
        match self {
            Src::Pm(a) => a.header.max_zoom,
            Src::Mb(m) => m.max_zoom,
        }
    }
    fn get(&self, z: u8, x: u32, y: u32) -> anyhow::Result<Option<Vec<u8>>> {
        match self {
            Src::Pm(a) => a.get(z, x, y),
            Src::Mb(m) => m.get(z, x, y),
        }
    }
}
use crate::render::{self, Label};
use egui::{ColorImage, TextureHandle, TextureOptions};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

pub type Key = (u8, u32, u32);

/// All local archives, most detailed first. A tile is taken from the first archive that has it;
/// missing tiles fall back to the nearest ancestor (overzoom).
pub struct Sources {
    archives: Vec<Src>,
    decoded: Mutex<(HashMap<Key, Arc<Tile>>, VecDeque<Key>)>,
}

impl Sources {
    pub fn open_dir(dir: &Path) -> Self {
        let mut archives = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                match p.extension().and_then(|s| s.to_str()) {
                    Some("pmtiles") => match Archive::open(&p) {
                        Ok(a) if a.header.tile_type == 1 => archives.push(Src::Pm(a)),
                        Ok(_) => eprintln!("tv-map: {} is not a vector archive, skipped", p.display()),
                        Err(e) => eprintln!("tv-map: {e:#}"),
                    },
                    Some("mbtiles") => match MbTiles::open(&p) {
                        Ok(m) => archives.push(Src::Mb(m)),
                        Err(e) => eprintln!("tv-map: {}: {e:#}", p.display()),
                    },
                    _ => {}
                }
            }
        }
        archives.sort_by_key(|a| std::cmp::Reverse(a.max_zoom()));
        Self { archives, decoded: Mutex::new((HashMap::new(), VecDeque::new())) }
    }

    pub fn is_empty(&self) -> bool {
        self.archives.is_empty()
    }

    pub fn max_zoom(&self) -> u8 {
        self.archives.iter().map(|a| a.max_zoom()).max().unwrap_or(0)
    }

    /// Nearest available source tile for `key` (itself or an ancestor).
    pub fn source_for(&self, key: Key) -> Option<(Key, Arc<Tile>)> {
        let (z, x, y) = key;
        for d in 0..=z {
            let k = (z - d, x >> d, y >> d);
            if let Some(t) = self.decoded.lock().unwrap().0.get(&k) {
                return Some((k, t.clone()));
            }
            for a in &self.archives {
                match a.get(k.0, k.1, k.2) {
                    Ok(Some(bytes)) => match mvt::decode(&bytes) {
                        Ok(t) => {
                            let t = Arc::new(t);
                            let mut c = self.decoded.lock().unwrap();
                            c.0.insert(k, t.clone());
                            c.1.push_back(k);
                            while c.1.len() > 96 {
                                let old = c.1.pop_front().unwrap();
                                c.0.remove(&old);
                            }
                            return Some((k, t));
                        }
                        Err(e) => {
                            eprintln!("tv-map: bad tile {k:?}: {e:#}");
                            continue;
                        }
                    },
                    Ok(None) => continue,
                    Err(e) => {
                        eprintln!("tv-map: read {k:?}: {e:#}");
                        continue;
                    }
                }
            }
        }
        None
    }
}

struct Done {
    key: Key,
    image: ColorImage,
    labels: Vec<Label>,
}

struct Queue {
    want: Vec<Key>,
    busy: Vec<Key>,
    quit: bool,
}

pub struct Loaded {
    pub tex: TextureHandle,
    pub labels: Vec<Label>,
    pub born: Instant,
    pub used: u64,
}

pub struct TileStore {
    pub sources: Arc<Sources>,
    queue: Arc<(Mutex<Queue>, Condvar)>,
    rx: Receiver<Done>,
    pub loaded: HashMap<Key, Loaded>,
    frame: u64,
    pub capacity: usize,
    ctx: egui::Context,
}

pub const TILE_PX: u32 = 512;

impl TileStore {
    pub fn new(ctx: &egui::Context, dir: &Path) -> Self {
        Self::with_sources(ctx, Arc::new(Sources::open_dir(dir)))
    }

    /// Workers and textures of its own over archives already open.
    pub fn with_sources(ctx: &egui::Context, sources: Arc<Sources>) -> Self {
        let queue = Arc::new((Mutex::new(Queue { want: vec![], busy: vec![], quit: false }), Condvar::new()));
        let (tx, rx) = channel::<Done>();
        let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 12) / 3;
        for i in 0..n.max(2) {
            let (s, q, tx, ctx): (Arc<Sources>, _, Sender<Done>, egui::Context) = (sources.clone(), queue.clone(), tx.clone(), ctx.clone());
            std::thread::Builder::new().name(format!("tv-map-{i}")).spawn(move || worker(s, q, tx, ctx)).ok();
        }
        Self { sources, queue, rx, loaded: HashMap::new(), frame: 0, capacity: 320, ctx: ctx.clone() }
    }

    /// Replace the work list. Order = priority. Already loaded or in-flight keys are skipped.
    pub fn want(&mut self, keys: impl IntoIterator<Item = Key>) {
        let (m, cv) = &*self.queue;
        let mut q = m.lock().unwrap();
        q.want.clear();
        for k in keys {
            if !self.loaded.contains_key(&k) && !q.busy.contains(&k) && !q.want.contains(&k) {
                q.want.push(k);
            }
        }
        q.want.reverse(); // workers pop from the back
        if !q.want.is_empty() {
            cv.notify_all();
        }
    }

    /// Upload finished tiles; call once per frame before drawing.
    pub fn pump(&mut self) {
        self.frame += 1;
        let mut uploaded = 0;
        while let Ok(d) = self.rx.try_recv() {
            let name = format!("map-{}-{}-{}", d.key.0, d.key.1, d.key.2);
            let tex = self.ctx.load_texture(name, d.image, TextureOptions::LINEAR);
            self.loaded.insert(d.key, Loaded { tex, labels: d.labels, born: Instant::now(), used: self.frame });
            uploaded += 1;
            if uploaded >= 12 {
                self.ctx.request_repaint();
                break;
            }
        }
        if self.loaded.len() > self.capacity {
            let mut v: Vec<(u64, Key)> = self.loaded.iter().map(|(k, l)| (l.used, *k)).collect();
            v.sort_unstable();
            let excess = self.loaded.len() - self.capacity;
            for (used, k) in v.into_iter().take(excess) {
                if used + 2 < self.frame {
                    self.loaded.remove(&k);
                }
            }
        }
    }

    pub fn touch(&mut self, k: &Key) -> Option<&Loaded> {
        let f = self.frame;
        self.loaded.get_mut(k).map(|l| {
            l.used = f;
            &*l
        })
    }

    pub fn pending(&self) -> bool {
        let q = self.queue.0.lock().unwrap();
        !q.want.is_empty() || !q.busy.is_empty()
    }
}

impl Drop for TileStore {
    fn drop(&mut self) {
        let (m, cv) = &*self.queue;
        m.lock().unwrap().quit = true;
        cv.notify_all();
    }
}

fn worker(s: Arc<Sources>, q: Arc<(Mutex<Queue>, Condvar)>, tx: Sender<Done>, ctx: egui::Context) {
    let (m, cv) = &*q;
    loop {
        let key = {
            let mut g = m.lock().unwrap();
            loop {
                if g.quit {
                    return;
                }
                if let Some(k) = g.want.pop() {
                    g.busy.push(k);
                    break k;
                }
                g = cv.wait(g).unwrap();
            }
        };
        let src = s.source_for(key);
        let r = match &src {
            Some((sk, t)) => render::render(Some(t), *sk, key, TILE_PX),
            None => render::render(None, key, key, TILE_PX),
        };
        let image = ColorImage::from_rgba_premultiplied([TILE_PX as usize; 2], r.pixmap.data());
        let ok = tx.send(Done { key, image, labels: r.labels }).is_ok();
        m.lock().unwrap().busy.retain(|k| *k != key);
        if !ok {
            return;
        }
        ctx.request_repaint();
    }
}

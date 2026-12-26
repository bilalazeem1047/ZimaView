//! What search asks about that the library database doesn't hold: each
//! video's length and frame rate, the size, the phone or camera behind each
//! item and how it shot. Read once per file in the background (headers only)
//! and kept in `data/media-facts.tsv`. Files saved before sizes and camera
//! details were kept are read once more, in a slower pass of their own.

use eframe::egui;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

const FILE: &str = "media-facts.tsv";
/// Readers in the pass over old files (a USB disk: 16 ms a file, 52 with one).
const WORKERS: usize = 8;

#[derive(Clone, Debug, Default)]
pub struct Fact {
    pub dur: Option<f32>,
    pub fps: Option<f32>,
    pub device: Option<Arc<str>>,
    /// Pixels as shown (upright).
    pub size: Option<(u32, u32)>,
    pub iso: Option<u32>,
    /// 35 mm equivalent focal length, mm.
    pub focal35: Option<u32>,
    /// Taken with the front camera.
    pub front: bool,
    /// The four above were looked for (lines saved before them haven't).
    pub full: bool,
}

/// Where the pass over old files is.
const IDLE: u8 = 0;
const RUNNING: u8 = 1;
const WAITING: u8 = 2;

/// What the window and the reading threads tell each other.
struct Shared {
    born: Instant,
    /// The viewer is open or a video plays.
    viewing: AtomicBool,
    /// Something scrolled: quiet until this long after `born`, ms.
    moved_until: AtomicU64,
    /// These facts were thrown away.
    stop: AtomicBool,
    state: AtomicU8,
    done: AtomicUsize,
}

impl Shared {
    fn new() -> Self {
        Shared { born: Instant::now(), viewing: false.into(), moved_until: 0.into(), stop: false.into(), state: IDLE.into(), done: 0.into() }
    }

    fn busy(&self) -> bool {
        self.viewing.load(Relaxed) || (self.born.elapsed().as_millis() as u64) < self.moved_until.load(Relaxed)
    }

    /// Waits while the person is busy. False: stop.
    fn turn(&self) -> bool {
        while self.busy() && !self.stop.load(Relaxed) {
            std::thread::sleep(Duration::from_millis(200));
        }
        !self.stop.load(Relaxed)
    }

    /// False: stop.
    fn sleep(&self, d: Duration) -> bool {
        let t = Instant::now();
        while t.elapsed() < d && !self.stop.load(Relaxed) {
            std::thread::sleep(Duration::from_millis(100).min(d));
        }
        !self.stop.load(Relaxed)
    }
}

/// Low CPU and disk priority for this thread.
fn background() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
        SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
}

/// Low CPU priority only: Windows sends low priority reads to a hard disk
/// nearly one at a time (timed: up to 2.5 times slower), and the pass already
/// waits while the person is busy.
fn quiet() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
    }
}

pub struct Facts {
    data: PathBuf,
    map: HashMap<String, Fact>,
    rx: Option<Receiver<Vec<(String, Fact)>>>,
    /// Bumped when new facts arrive (search re-runs on it).
    pub gen: u64,
    /// Every device seen, most items first.
    pub devices: Vec<(String, u32)>,
    devices_gen: u64,
    asked: usize,
    /// Hidden folders' items aren't counted.
    off: Arc<crate::library::Hidden>,
    shared: Arc<Shared>,
    /// The pass over old files: looked for once, its results, how many.
    passed: bool,
    pass_rx: Option<Receiver<Vec<(String, Fact)>>>,
    pass_total: usize,
    scroll_seen: f32,
}

impl Drop for Facts {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
    }
}

fn intern(pool: &mut HashMap<String, Arc<str>>, s: &str) -> Arc<str> {
    pool.entry(s.to_string()).or_insert_with(|| Arc::from(s)).clone()
}

impl Facts {
    /// Starts empty: the saved facts are read on a worker thread (never on
    /// the window's thread) and arrive through `pump`, like new ones do.
    pub fn new(ctx: &egui::Context, data: &Path) -> Self {
        let (tx, rx) = channel();
        let (file, ctx) = (data.join(FILE), ctx.clone());
        let _ = std::thread::Builder::new().name("media-facts-load".into()).spawn(move || {
            let mut pool = HashMap::new();
            let all: Vec<(String, Fact)> = std::fs::read_to_string(file).unwrap_or_default().lines().filter_map(|l| parse_line(l, &mut pool)).collect();
            let _ = tx.send(all);
            ctx.request_repaint();
        });
        Facts { data: data.to_path_buf(), map: HashMap::new(), rx: Some(rx), gen: 1, devices: Vec::new(), devices_gen: 0, asked: 0, off: Default::default(), shared: Arc::new(Shared::new()), passed: false, pass_rx: None, pass_total: 0, scroll_seen: 0.0 }
    }

    pub fn get(&self, ident: &str) -> Option<&Fact> {
        self.map.get(ident)
    }

    /// Read whatever of `items` isn't known yet (once per new list).
    pub fn want(&mut self, ctx: &egui::Context, items: &[tv_people::MediaRef]) {
        if self.rx.is_some() {
            return;
        }
        if !self.passed {
            self.passed = true;
            self.start_pass(ctx, items);
        }
        if items.len() == self.asked {
            return;
        }
        self.asked = items.len();
        // this PC's camera (Camera Roll), for facts saved before it was named
        let mut named = false;
        for m in items {
            if let Some(f) = self.map.get_mut(&m.ident).filter(|f| f.device.is_none() && !m.is_video) {
                if let Some(d) = tv_core::exif::fallback_device(&m.path) {
                    f.device = Some(Arc::from(d.as_str()));
                    named = true;
                }
            }
        }
        if named {
            self.gen += 1;
            self.devices_gen = 0;
        }
        let todo: Vec<(String, PathBuf, bool)> = items.iter().filter(|m| !self.map.contains_key(&m.ident)).map(|m| (m.ident.clone(), m.path.clone(), m.is_video)).collect();
        if todo.is_empty() {
            return;
        }
        let (tx, rx) = channel();
        let (data, ctx, shared) = (self.data.clone(), ctx.clone(), self.shared.clone());
        let _ = std::thread::Builder::new().name("media-facts".into()).spawn(move || {
            background();
            // after start-up's own reading
            std::thread::sleep(Duration::from_secs(20));
            let mut out = std::fs::OpenOptions::new().create(true).append(true).open(data.join(FILE)).ok();
            let mut batch = Vec::new();
            let mut last = Instant::now();
            let mut pool = HashMap::new();
            for (ident, path, video) in todo {
                if !shared.turn() {
                    return;
                }
                // a drive that's away: try again another time
                if std::fs::metadata(&path).is_err() {
                    continue;
                }
                let f = read(&path, video, &mut pool);
                if let Some(o) = out.as_mut() {
                    // in one write, so a line is never left half there
                    let _ = o.write_all(line(&ident, &f).as_bytes());
                }
                batch.push((ident, f));
                if last.elapsed() > Duration::from_secs(2) {
                    last = Instant::now();
                    if tx.send(std::mem::take(&mut batch)).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            }
            let _ = tx.send(batch);
            ctx.request_repaint();
        });
        self.rx = Some(rx);
    }

    /// Reads once more what was saved without sizes and camera details.
    fn start_pass(&mut self, ctx: &egui::Context, items: &[tv_people::MediaRef]) {
        let mut seen = std::collections::HashSet::new();
        let mut todo: Vec<Old> = items
            .iter()
            .filter_map(|m| {
                let f = self.map.get(&m.ident).filter(|f| again(&m.path, m.is_video, f))?;
                seen.insert(&m.ident).then(|| (m.ident.clone(), m.path.clone(), m.is_video, f.clone()))
            })
            .collect();
        if todo.is_empty() {
            return;
        }
        // photos first, each by path (folder by folder is far faster on a disk)
        todo.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.1.cmp(&b.1)));
        self.pass_total = todo.len();
        let (tx, rx) = channel();
        let (file, shared, ctx) = (self.data.join(FILE), self.shared.clone(), ctx.clone());
        let _ = std::thread::Builder::new().name("media-facts-old".into()).spawn(move || {
            // after start-up's own reading
            if shared.sleep(Duration::from_secs(20)) {
                old_pass(todo, &file, &shared, &tx, &|| ctx.request_repaint());
            }
        });
        self.pass_rx = Some(rx);
    }

    /// Every frame: the readers wait while the viewer is open, a video plays
    /// or something moved in the last 2 s. `scroll`: the gallery's.
    pub fn watch(&mut self, viewing: bool, moved: bool, scroll: f32) {
        let s = &self.shared;
        s.viewing.store(viewing, Relaxed);
        if moved || scroll != self.scroll_seen {
            s.moved_until.store(s.born.elapsed().as_millis() as u64 + 2000, Relaxed);
            self.scroll_seen = scroll;
        }
    }

    /// (done, total) while old files are being read.
    pub fn progress(&self) -> Option<(usize, usize)> {
        (self.shared.state.load(Relaxed) != IDLE).then(|| self.counted())
    }

    /// The same, also once it's over (for the row fading out).
    pub fn counted(&self) -> (usize, usize) {
        (self.shared.done.load(Relaxed), self.pass_total)
    }

    pub fn drive_away(&self) -> bool {
        self.shared.state.load(Relaxed) == WAITING
    }

    /// What the pass is doing, in words.
    pub fn status(&self) -> &'static str {
        if self.drive_away() {
            "Waiting for the drive"
        } else if self.shared.busy() {
            "Paused"
        } else {
            "Reading camera info"
        }
    }

    pub fn pump(&mut self) {
        if let Some(rx) = &self.pass_rx {
            loop {
                match rx.try_recv() {
                    Ok(b) => {
                        self.gen += u64::from(!b.is_empty());
                        self.map.extend(b);
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        self.pass_rx = None;
                        break;
                    }
                }
            }
        }
        let Some(rx) = &self.rx else { return };
        let mut got = false;
        loop {
            match rx.try_recv() {
                Ok(b) => {
                    got |= !b.is_empty();
                    self.map.extend(b);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.rx = None;
                    break;
                }
            }
        }
        if got {
            self.gen += 1;
        }
    }

    pub fn set_off(&mut self, off: &Arc<crate::library::Hidden>) {
        if !Arc::ptr_eq(&self.off, off) {
            self.off = off.clone();
            self.devices_gen = 0;
        }
    }

    /// Devices, most items first (recounted when new facts came in).
    pub fn devices(&mut self) -> &[(String, u32)] {
        if self.devices_gen != self.gen {
            self.devices_gen = self.gen;
            let mut n: HashMap<&str, u32> = HashMap::new();
            for (_, f) in self.map.iter().filter(|(ident, _)| !self.off.idents.contains(*ident)) {
                if let Some(d) = &f.device {
                    *n.entry(d).or_default() += 1;
                }
            }
            let mut v: Vec<(String, u32)> = n.into_iter().map(|(k, c)| (k.to_string(), c)).collect();
            v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            self.devices = v;
        }
        &self.devices
    }
}

/// An old file to read again: ident, path, video, what was known.
type Old = (String, PathBuf, bool, Fact);

/// Saved without sizes and camera details, and of a kind that can have them.
fn again(p: &Path, video: bool, f: &Fact) -> bool {
    if f.full {
        return false;
    }
    if video {
        return tv_core::mp4::is_mp4_family(p);
    }
    let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "heic" | "heif" | "avif" => true,
        // a JPEG with no camera has nothing more to say
        "jpg" | "jpeg" => f.device.is_some(),
        _ => false,
    }
}

/// None: its drive is away, try later. What was known stays when the file
/// doesn't say (or can't be opened).
fn reread(p: &Path, video: bool, old: &Fact, pool: &mut HashMap<String, Arc<str>>) -> Option<Fact> {
    let mut f = read(p, video, pool);
    if f.size.is_none() && p.ancestors().last().is_some_and(|root| std::fs::metadata(root).is_err()) {
        return None;
    }
    f.dur = f.dur.or(old.dur);
    f.fps = f.fps.or(old.fps);
    f.device = f.device.or_else(|| old.device.clone());
    Some(f)
}

/// Reads `todo` with several workers, saving and handing over what's done
/// every 30 s. Files on a drive that's away are tried again every 2 minutes.
fn old_pass(mut todo: Vec<Old>, file: &Path, shared: &Shared, tx: &Sender<Vec<(String, Fact)>>, wake: &dyn Fn()) {
    shared.state.store(RUNNING, Relaxed);
    wake();
    while !todo.is_empty() {
        let next = AtomicUsize::new(0);
        let mut later = Vec::new();
        std::thread::scope(|s| {
            let (wtx, wrx) = channel();
            for _ in 0..WORKERS {
                let (wtx, next, todo) = (wtx.clone(), &next, &todo);
                s.spawn(move || {
                    quiet();
                    let mut pool = HashMap::new();
                    while shared.turn() {
                        let i = next.fetch_add(1, Relaxed);
                        let Some((_, path, video, old)) = todo.get(i) else { break };
                        let _ = wtx.send((i, reread(path, *video, old, &mut pool)));
                    }
                });
            }
            drop(wtx);
            let (mut batch, mut lines, mut last) = (Vec::new(), String::new(), Instant::now());
            loop {
                let got = wrx.recv_timeout(Duration::from_millis(500));
                let over = matches!(got, Err(RecvTimeoutError::Disconnected));
                match got {
                    Ok((i, Some(f))) => {
                        lines += &line(&todo[i].0, &f);
                        batch.push((todo[i].0.clone(), f));
                        shared.done.fetch_add(1, Relaxed);
                        // (a retry shows as reading only once something reads)
                        shared.state.store(RUNNING, Relaxed);
                    }
                    Ok((i, None)) => later.push(i),
                    Err(_) => {}
                }
                if (over || last.elapsed() >= Duration::from_secs(30)) && !batch.is_empty() {
                    last = Instant::now();
                    // whole lines, in one write
                    if let Ok(mut o) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
                        let _ = o.write_all(lines.as_bytes());
                    }
                    lines.clear();
                    let _ = tx.send(std::mem::take(&mut batch));
                    wake();
                }
                if over {
                    break;
                }
            }
        });
        if shared.stop.load(Relaxed) {
            return;
        }
        later.sort_unstable();
        let mut at = 0;
        todo = todo
            .into_iter()
            .enumerate()
            .filter_map(|(i, x)| {
                let keep = later.get(at) == Some(&i);
                at += usize::from(keep);
                keep.then_some(x)
            })
            .collect();
        if !todo.is_empty() {
            shared.state.store(WAITING, Relaxed);
            wake();
            if !shared.sleep(Duration::from_secs(120)) {
                return;
            }
        }
    }
    shared.state.store(IDLE, Relaxed);
    wake();
}

/// A saved line: ident, dur, fps, device, then w, h, iso, focal35, front.
fn line(ident: &str, f: &Fact) -> String {
    let fmt = |v: Option<f32>| v.map(|v| format!("{v:.3}")).unwrap_or_default();
    let int = |v: Option<u32>| v.map(|v| v.to_string()).unwrap_or_default();
    format!(
        "{ident}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
        fmt(f.dur),
        fmt(f.fps),
        f.device.as_deref().unwrap_or("").replace(['\t', '\r', '\n'], " "),
        int(f.size.map(|s| s.0)),
        int(f.size.map(|s| s.1)),
        int(f.iso),
        int(f.focal35),
        if f.front { "1" } else { "" },
    )
}

fn parse_line(l: &str, pool: &mut HashMap<String, Arc<str>>) -> Option<(String, Fact)> {
    let mut it = l.split('\t');
    let id = it.next()?.to_string();
    let dur = it.next()?.parse().ok();
    let fps = it.next()?.parse().ok();
    let device = it.next().and_then(tv_core::mp4::clean_device).filter(|d| !tv_core::mp4::is_app_name(d)).map(|d| intern(pool, &d));
    let mut int = || it.next().map(|v| v.parse::<u32>().ok());
    let (w, h, iso, focal35) = (int(), int(), int(), int());
    let front = it.next();
    let size = w.flatten().zip(h.flatten());
    Some((id, Fact { dur, fps, device, size, iso: iso.flatten(), focal35: focal35.flatten(), front: front == Some("1"), full: front.is_some() }))
}

fn read(p: &Path, video: bool, pool: &mut HashMap<String, Arc<str>>) -> Fact {
    let mut f = Fact { full: true, ..Default::default() };
    if video {
        if let Some(v) = tv_core::mp4::is_mp4_family(p).then(|| tv_core::mp4::facts(p)).flatten() {
            f.dur = v.duration.map(|d| d as f32);
            f.fps = v.fps.map(|d| d as f32);
            f.size = v.size;
            f.device = v.device.map(|d| intern(pool, &d));
        }
    } else {
        let v = tv_core::exif::photo(p);
        f.size = v.size;
        f.iso = v.exif.iso;
        f.focal35 = v.exif.focal35;
        f.front = v.exif.lens.is_some_and(|l| l.to_ascii_lowercase().contains("front"));
        f.device = v.device.or_else(|| tv_core::exif::fallback_device(p)).map(|d| intern(pool, &d));
    }
    // an app's name isn't a device (it's written down, so it isn't read again)
    if f.device.as_deref().is_some_and(tv_core::mp4::is_app_name) {
        f.device = None;
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_pass_reads_and_keeps() {
        let dir = std::env::temp_dir().join(format!("tv-facts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = Fact { device: Some("iPhone 12".into()), ..Default::default() };
        // which old files are worth another read
        let is = |n: &str, video, f: &Fact| again(Path::new(n), video, f);
        assert!(is("a.HEIC", false, &Fact::default()) && is("a.jpg", false, &old) && is("a.mov", true, &Fact::default()));
        assert!(!is("a.jpg", false, &Fact::default()) && !is("a.png", false, &old) && !is("a.heic", false, &Fact { full: true, ..Default::default() }));
        // a JPEG named .heic, and a file that's gone
        let jpg = dir.join("a.heic");
        std::fs::write(&jpg, [0xFF, 0xD8, 0xFF, 0xC0, 0, 11, 8, 0, 20, 0, 40, 1, 1, 0x11, 0]).unwrap();
        let todo = vec![("a".to_string(), jpg, false, old.clone()), ("b".to_string(), dir.join("gone.jpg"), false, old.clone())];
        let (shared, (tx, rx), out) = (Shared::new(), channel(), dir.join(FILE));
        old_pass(todo, &out, &shared, &tx, &|| {});
        assert_eq!((shared.done.load(Relaxed), shared.state.load(Relaxed)), (2, IDLE));
        let got: HashMap<String, Fact> = rx.try_iter().flatten().collect();
        assert!(got["a"].size == Some((40, 20)) && got["a"].device == old.device && got["a"].full);
        assert!(got["b"].size.is_none() && got["b"].device == old.device && got["b"].full);
        assert_eq!(std::fs::read_to_string(&out).unwrap().lines().count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_and_new_lines() {
        let mut pool = HashMap::new();
        let mut get = |l: &str| parse_line(l, &mut pool).unwrap();
        let (id, old) = get("v|a.mp4\t12.500\t30.000\tiPhone 12");
        assert!(id == "v|a.mp4" && old.dur == Some(12.5) && old.device.as_deref() == Some("iPhone 12"));
        assert!(!old.full && old.size.is_none() && old.iso.is_none() && !old.front);
        let f = Fact { size: Some((3024, 4032)), iso: Some(125), focal35: Some(26), front: true, full: true, ..old.clone() };
        let (_, new) = get(line("v|a.mp4", &f).trim_end_matches('\n'));
        assert_eq!((new.size, new.iso, new.focal35, new.front, new.full), (f.size, f.iso, f.focal35, true, true));
        assert_eq!((new.dur, new.fps, new.device), (f.dur, f.fps, f.device));
        // looked and found nothing is still looked
        let (_, none) = get(line("v|b.jpg", &Fact { full: true, ..Default::default() }).trim_end_matches('\n'));
        assert!(none.full && none.size.is_none() && none.iso.is_none() && !none.front);
    }
}

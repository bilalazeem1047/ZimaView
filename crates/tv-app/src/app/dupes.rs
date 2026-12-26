//! Review Duplicates (Settings › Library): byte-identical files in the
//! library, found in the background (only files that share a size are
//! read), then shown side by side, one set per row, in the shared grid.

use super::*;
use std::hash::Hasher;
use std::io::Read;
use tv_people::MediaRef;

/// The search's news: how far it is, or what it found (sets of item ids).
pub(super) enum DupesMsg {
    Progress(usize, usize),
    Done(Vec<Vec<i64>>),
}

/// `path`'s contents hashed (None: unreadable).
fn content_hash(path: &Path) -> Option<u64> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.write(&buf[..n]);
    }
    Some(h.finish())
}

/// Sets of files with the very same bytes: the same size first, then the
/// same contents (a full read of only those).
fn find_sets(items: Vec<(i64, PathBuf, Option<u64>)>, tx: &Sender<DupesMsg>, ctx: &egui::Context, stop: &std::sync::atomic::AtomicBool) -> Vec<Vec<i64>> {
    let mut by_size: HashMap<u64, Vec<(i64, PathBuf)>> = HashMap::new();
    for (id, p, size) in items {
        // (a Live Photo's listed size counts its video: the still's is read here)
        let size = size.unwrap_or_else(|| std::fs::metadata(&p).map_or(0, |m| m.len()));
        if size > 0 {
            by_size.entry(size).or_default().push((id, p));
        }
    }
    let todo: Vec<Vec<(i64, PathBuf)>> = by_size.into_values().filter(|v| v.len() > 1).collect();
    let total: usize = todo.iter().map(|v| v.len()).sum();
    let mut done = 0;
    let mut last = std::time::Instant::now();
    let mut sets = Vec::new();
    for group in todo {
        let mut by_hash: HashMap<u64, Vec<i64>> = HashMap::new();
        for (id, p) in group {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                return Vec::new();
            }
            if let Some(h) = content_hash(&p) {
                by_hash.entry(h).or_default().push(id);
            }
            done += 1;
            if last.elapsed().as_millis() > 100 {
                last = std::time::Instant::now();
                let _ = tx.send(DupesMsg::Progress(done, total));
                ctx.request_repaint();
            }
        }
        sets.extend(by_hash.into_values().filter(|v| v.len() > 1));
    }
    sets
}

impl App {
    /// Review Duplicates: look for them (in the background), then the page.
    pub(super) fn find_dupes(&mut self) {
        if self.dupes_rx.is_some() {
            return;
        }
        let items: Vec<(i64, PathBuf, Option<u64>)> = self.gallery.items.iter().map(|m| (m.id, m.path.clone(), m.motion.is_none().then_some(m.size))).collect();
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.dupes_stop = stop.clone();
        std::thread::spawn(move || {
            let _ = tx.send(DupesMsg::Progress(0, 0));
            let sets = find_sets(items, &tx, &ctx, &stop);
            let _ = tx.send(DupesMsg::Done(sets));
            ctx.request_repaint();
        });
        self.dupes_prog = (0, 0);
        self.dupes_rx = Some(rx);
    }

    /// The ring's stop: the search ends (nothing is shown).
    pub(super) fn stop_dupes(&mut self) {
        self.dupes_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.dupes_rx = None;
    }

    /// The search's news; once done, the page (or a word that there are none).
    pub(super) fn pump_dupes(&mut self) {
        let Some(rx) = &self.dupes_rx else { return };
        let mut found = None;
        while let Ok(m) = rx.try_recv() {
            match m {
                DupesMsg::Progress(d, n) => self.dupes_prog = (d, n),
                DupesMsg::Done(sets) => found = Some(sets),
            }
        }
        let Some(sets) = found else { return };
        self.dupes_rx = None;
        if sets.is_empty() {
            self.toast("No duplicates found");
            return;
        }
        let set_of: HashMap<i64, usize> = sets.iter().enumerate().flat_map(|(k, v)| v.iter().map(move |id| (*id, k))).collect();
        let items: Vec<MediaRef> = self.gallery.items.iter().filter(|m| set_of.contains_key(&m.id)).cloned().collect();
        let n = sets.len();
        self.settings_open = false;
        let title = if n == 1 { "1 set of duplicates".to_string() } else { format!("{} sets of duplicates", tv_people::thousands(n as u32)) };
        let i = self.push_page(pages::PageKind::Group { title }, Vec::<MediaRef>::new().into(), Fit::Full, false);
        let now = self.ctx.input(|i| i.time);
        let g = &mut self.pages[i].grid;
        g.opts.tools = true;
        g.center_rows = true;
        g.sets = Some(std::sync::Arc::new(set_of));
        let mut v = g.view().clone();
        v.sort = crate::grid::Sort::Size;
        g.set_view(v, now);
        g.set_items(items.clone().into());
        g.start_selecting();
        self.pages[i].base = items.into();
    }
}

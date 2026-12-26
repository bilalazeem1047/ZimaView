//! The Trash: deleted items wait here (marked in library.db, the files
//! where they are) until restored or moved to the Recycle Bin. Both moves
//! can be undone.

use super::*;
use pages::{GridRef, PageKind};
use tv_people::MediaRef;

impl App {
    /// The viewer's Delete goes to the Trash (not from the Trash or the
    /// Locked Folder, which go to the Recycle Bin, nor without a library).
    pub(super) fn viewer_bins(&self) -> bool {
        if let (Source::People { .. }, GridRef::Page(i)) = (&self.source, self.ret_grid) {
            if self.pages.get(i).is_some_and(|p| matches!(p.kind, PageKind::Trash | PageKind::Locked)) {
                return false;
            }
        }
        self.data_dir.join("library.db").exists()
    }

    /// A library item by id, from what's loaded.
    fn media_by_id(&self, id: i64) -> Option<MediaRef> {
        self.gallery.items.iter().find(|m| m.id == id).or_else(|| self.pages.iter().find_map(|p| p.base.iter().find(|m| m.id == id))).cloned()
    }

    /// The viewer's item into the Trash: gone from the viewer at once.
    pub(super) fn trash_current(&mut self) {
        let motion = self.current().and_then(|p| self.motion.get(p).cloned());
        let Some(spot) = self.take_current() else { return };
        match spot.lib.as_ref().map(|l| l.0) {
            Some(id) => {
                let items: Vec<MediaRef> = self.media_by_id(id).into_iter().collect();
                self.bin(vec![id], items, true, Some(spot));
            }
            None => {
                // opened from Explorer: found in the library by its path
                let id = std::sync::Arc::new(std::sync::Mutex::new(None));
                let (path, found) = (spot.path.clone(), id.clone());
                let job = self.writer.send(Box::new(move |c| {
                    *found.lock().unwrap() = tv_core::db::bin_path(c, &path)?;
                    Ok(())
                }));
                let step = self.history.reserve();
                self.after_write.insert(job, AfterWrite::BinPath { spot, motion, id, step });
            }
        }
    }

    /// Into the Trash (`on`) or out of it. The pages change now (shrinking
    /// away), the library follows its write; Undo is offered. `spot`: a
    /// viewer item's place, for its Undo.
    pub(super) fn bin(&mut self, ids: Vec<i64>, items: Vec<MediaRef>, on: bool, spot: Option<Spot>) {
        if ids.is_empty() {
            return;
        }
        let w_ids = ids.clone();
        let job = self.writer.send(Box::new(move |c| tv_core::db::set_binned(c, &w_ids, on)));
        self.after_write.insert(job, AfterWrite::Binned);
        self.trash_views(&ids, &items, on);
        let u = Undo::Bin { ids, items, on, spot };
        let msg = u.label();
        self.toast_undo(msg, u);
        self.history.link_write(job);
    }

    /// The grid and pages follow items into the Trash (`on`) or out of it.
    pub(super) fn trash_views(&mut self, ids: &[i64], items: &[MediaRef], on: bool) {
        let gone: std::collections::HashSet<i64> = ids.iter().copied().collect();
        // where they leave, they shrink away (the lists catch up below and
        // when the gallery reloads)
        if on {
            self.gallery.grid.vanish(ids);
            self.gallery.grid.morph_next = true;
        } else {
            self.gallery.grid.morph_next = true;
        }
        for p in self.pages.iter_mut() {
            let trash = matches!(p.kind, PageKind::Trash);
            if p.grid.selecting && !p.grid.pick {
                p.grid.exit_selection();
            }
            let base: Vec<MediaRef> = if trash == on {
                // the Trash gains them back (what's known of them)
                if !trash {
                    continue;
                }
                let mut v: Vec<MediaRef> = p.base.to_vec();
                let have: std::collections::HashSet<i64> = v.iter().map(|m| m.id).collect();
                v.extend(items.iter().filter(|m| !have.contains(&m.id) && !self.hidden_seen.ids.contains(&m.id)).cloned());
                v.sort_by(|a, b| b.taken.cmp(&a.taken).then(a.id.cmp(&b.id)));
                v
            } else {
                p.grid.vanish(ids);
                p.base.iter().filter(|m| !gone.contains(&m.id)).cloned().collect()
            };
            if base.len() == p.base.len() {
                continue;
            }
            if let PageKind::Person { count, .. } = &mut p.kind {
                *count = base.len();
            }
            p.base = base.into();
            p.grid.morph_next = true;
            let b = p.base.clone();
            p.grid.set_items(b);
        }
        if self.gallery.grid.selecting {
            self.gallery.grid.exit_selection();
        }
    }

    /// A selection's Delete: asks first (to the Trash, or for `hard` to the
    /// Recycle Bin). What's on an unplugged drive stays put.
    pub(super) fn ask_delete(&mut self, items: Vec<MediaRef>, hard: bool) {
        let (here, away): (Vec<_>, Vec<_>) = if hard { items.into_iter().partition(|m| std::fs::metadata(&m.path).is_ok()) } else { (items, Vec::new()) };
        if here.is_empty() {
            self.toast("Drive not detected");
            return;
        }
        if !away.is_empty() {
            self.toast(format!("Drive not detected for {}: only the rest will be deleted", tv_people::thousands(away.len() as u32)));
        }
        self.sel_delete = Some(here);
        self.sel_delete_hard = hard;
    }

    /// The sidebar's Trash: read on a worker, the page slides up once its
    /// items are in (`pump_trash`).
    pub(super) fn open_trash(&mut self) {
        if self.pages.iter().any(|p| matches!(p.kind, PageKind::Trash) && !p.sheet.closing()) {
            return;
        }
        self.start_library();
        self.read_trash();
    }

    fn read_trash(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel();
        let (db, ctx) = (self.data_dir.join("library.db"), self.ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(crate::gallery::load_binned(&db).unwrap_or_default());
            ctx.request_repaint();
        });
        self.trash_rx = Some(rx);
    }

    /// An open Trash page reads its items again (something came back into
    /// the Trash: an undone Recycle Bin move).
    pub(super) fn refresh_trash(&mut self) {
        if self.pages.iter().any(|p| matches!(p.kind, PageKind::Trash) && !p.sheet.closing()) {
            self.read_trash();
        }
    }

    pub(super) fn pump_trash(&mut self) {
        if let Some(items) = self.trash_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.trash_rx = None;
            match self.pages.iter_mut().find(|p| matches!(p.kind, PageKind::Trash) && !p.sheet.closing()) {
                Some(p) => {
                    p.base = items.into();
                    p.grid.morph_next = true;
                    let b = p.base.clone();
                    p.grid.set_items(b);
                }
                None => {
                    self.push_page(PageKind::Trash, items.into(), Fit::Full, false);
                }
            }
        }
        // a file opened from Explorer: its neighbours in the Trash leave the filmstrip
        if let Some(binned) = self.binned_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.binned_rx = None;
            if !matches!(self.source, Source::Folder) || binned.is_empty() {
                return;
            }
            let set: std::collections::HashSet<String> = binned.iter().map(|p| p.to_string_lossy().to_lowercase()).collect();
            let cur = self.current().cloned();
            let before = self.files.len();
            self.files.retain(|f| Some(f) == cur.as_ref() || !set.contains(&f.to_string_lossy().to_lowercase()));
            if self.files.len() != before {
                if let Some(c) = cur {
                    self.idx = self.files.iter().position(|f| *f == c).unwrap_or(0);
                }
                self.strip.set(self.idx as f32);
            }
        }
    }

    /// Opened from Explorer: which files are in the Trash, read on a worker.
    pub(super) fn read_binned_siblings(&mut self) {
        let db = self.data_dir.join("library.db");
        if !db.exists() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let v = tv_core::db::open_reader(&db).ok().and_then(|c| tv_core::db::binned_paths(&c).ok()).unwrap_or_default();
            let _ = tx.send(v);
            ctx.request_repaint();
        });
        self.binned_rx = Some(rx);
    }
}

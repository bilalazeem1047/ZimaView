//! Library scans in the background: adding and rescanning Takeout folders, de-duplicating, watching for changes, map tiles.

use super::*;
use crate::library::Deduped;
use std::sync::{Arc, Mutex};

impl App {
    /// Rescan every indexed Takeout folder in the background (same as tv-index).
    pub(super) fn start_rescan(&mut self) {
        self.start_scan(ScanJob::All);
    }

    /// Opens the folder picker (on its own thread): a folder to add, or the
    /// new location of folder `id`.
    pub(super) fn pick_folder(&mut self, target: Option<i64>) {
        let (tx, rx) = channel();
        let (hwnd, c) = (self.hwnd, self.ctx.clone());
        std::thread::spawn(move || {
            let title = if target.is_some() { "New location of this Takeout folder" } else { "Add an extracted Google Photos Takeout folder" };
            let _ = tx.send((target, crate::library::pick_folder(hwnd, title)));
            c.request_repaint();
        });
        self.pick_rx = Some(rx);
    }

    pub(super) fn ask_dedupe(&mut self, root: i64) {
        match crate::library::dup_plan(&self.data_dir.join("library.db"), root) {
            Ok(p) if p.items.is_empty() => self.toast("No duplicates in this folder"),
            Ok(p) => self.dedupe_ask = Some(p),
            Err(e) => self.toast(format!("{e}")),
        }
    }

    /// Takes a folder out of the library on a thread (database and cache
    /// rows only; files on disk stay).
    pub(super) fn start_remove_root(&mut self, id: i64, path: &str) {
        let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty()).unwrap_or_else(|| path.to_string());
        let (tx, rx) = channel();
        let (data, c) = (self.data_dir.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let r = crate::library::remove_folder(&data, id).map_err(|e| format!("{e:#}"));
            let _ = tx.send((name, r));
            c.request_repaint();
        });
        self.remove_rx = Some(rx);
    }

    /// The removal finished: the views read the library again, like after a scan.
    fn pump_remove(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.remove_rx else { return };
        let Ok((name, r)) = rx.try_recv() else { return };
        self.remove_rx = None;
        match r {
            Ok(_) => {
                self.watch_epoch = 0;
                self.lib_stats_at = -10.0;
                self.thumbs_stats_at = -10.0;
                self.gallery.reload(ctx);
                self.people.reload(ctx);
                let cam = self.map.user_camera();
                let _ = self.map.load_library(&tv_map::default_db());
                if let Some(c) = cam {
                    self.map.set_camera(c);
                }
                self.toast(format!("Removed {name}"));
            }
            Err(e) => self.toast(format!("Couldn't remove {name}: {e}")),
        }
    }

    /// A library folder was hidden or shown (the gallery's new list is in):
    /// open pages, the viewer and what's read from ai.db follow. Hidden items
    /// go as deleted ones do; nothing kept about them is touched.
    pub(super) fn follow_hidden(&mut self) {
        self.gallery.pump();
        if Arc::ptr_eq(&self.hidden_seen, &self.gallery.hidden) {
            return;
        }
        let hidden = self.gallery.hidden.clone();
        let was = std::mem::replace(&mut self.hidden_seen, hidden.clone());
        if was.ids == hidden.ids {
            return;
        }
        let off = &hidden.ids;
        for p in self.pages.iter_mut() {
            // (faces are read again below; the Trash reads its own list)
            if matches!(p.kind, pages::PageKind::Faces { .. } | pages::PageKind::Trash) {
                continue;
            }
            let (out, mut v): (Vec<tv_people::MediaRef>, Vec<tv_people::MediaRef>) = p.base.iter().cloned().partition(|m| off.contains(&m.id));
            let (still, back): (Vec<tv_people::MediaRef>, Vec<tv_people::MediaRef>) = std::mem::take(&mut p.stash).into_iter().partition(|m| off.contains(&m.id));
            p.stash = still;
            p.stash.extend(out.iter().cloned());
            if let pages::PageKind::Person { cover, .. } = &mut p.kind {
                if cover.as_ref().is_some_and(|c| off.contains(&c.id)) {
                    p.cover_away = cover.take();
                    *cover = v.iter().find(|m| !m.is_video).cloned();
                } else if p.cover_away.as_ref().is_some_and(|c| !off.contains(&c.id)) {
                    *cover = p.cover_away.take();
                }
            }
            // (an opened month holds the library's items too: it closes)
            if out.is_empty() && back.is_empty() && p.grid.expanded.is_empty() {
                continue;
            }
            if !back.is_empty() {
                v.extend(back);
                v.sort_by(|a, b| b.taken.cmp(&a.taken).then(a.id.cmp(&b.id)));
            }
            if let pages::PageKind::Person { count, .. } = &mut p.kind {
                *count = v.len();
            }
            p.base = v.into();
            let base = p.base.clone();
            // (the picker showing Suggested has its own grid set aside)
            let grid = match &mut p.kind {
                pages::PageKind::Pick { other: Some(g), suggest: true, .. } => g.as_mut(),
                _ => &mut p.grid,
            };
            if grid.selecting && !grid.pick {
                grid.exit_selection();
            }
            let ids: Vec<i64> = out.iter().map(|m| m.id).collect();
            grid.expanded.clear();
            grid.vanish(&ids);
            grid.morph_next = true;
            grid.set_items(base);
        }
        self.refresh_trash();
        self.reread_faces();
        // Smart Features' numbers count again
        self.ai.counts_at = -10.0;
        for g in self.health.report.groups.iter_mut() {
            g.items.retain(|i| i.media_id.is_none_or(|id| !off.contains(&id)));
        }
        self.health.report.groups.retain(|g| !g.items.is_empty());
        if self.mode != Mode::Viewer {
            return;
        }
        let current_off = |app: &App| matches!(&app.source, Source::People { ids, .. } if ids.get(app.idx).is_some_and(|i| off.contains(i)));
        while self.mode == Mode::Viewer && current_off(self) {
            if self.take_current().is_none() {
                break;
            }
        }
        if let Source::People { ids, idents } = &mut self.source {
            let mut i = 0;
            while i < ids.len() && i < self.files.len() {
                if off.contains(&ids[i]) {
                    ids.remove(i);
                    idents.remove(i);
                    self.files.remove(i);
                    if i < self.idx {
                        self.idx -= 1;
                    }
                } else {
                    i += 1;
                }
            }
            self.strip.set(self.idx as f32);
        }
    }

    pub(super) fn start_dedupe(&mut self, plan: crate::library::DupPlan) {
        let (tx, rx) = channel();
        let (db, c) = (self.data_dir.join("library.db"), self.ctx.clone());
        self.dedupe_root = Some(plan.root);
        self.dedupe_prog = (0, plan.items.len());
        // the whole run is one step
        let step = self.history.reserve();
        std::thread::spawn(move || {
            let progress = |d: usize, n: usize| {
                let _ = tx.send(DedupeMsg::Progress(d, n));
                c.request_repaint();
            };
            let (done, failed) = crate::library::dedupe(&db, &plan, &progress);
            let _ = tx.send(DedupeMsg::Done(done, failed, step));
            c.request_repaint();
        });
        self.dedupe_rx = Some(rx);
    }

    /// Remove duplicates taken back (the copies out of the Trash, and what
    /// the kept ones were given off them again), or done again.
    pub(super) fn replay_dedupe(&mut self, done: Arc<Mutex<Deduped>>, redo: bool) {
        let ids: Vec<i64> = done.lock().unwrap_or_else(|e| e.into_inner()).pairs.iter().map(|p| p.0).collect();
        let job = self.writer.send(Box::new(move |c| {
            let was = done.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if redo {
                let mut again = Deduped::default();
                for chunk in was.pairs.chunks(100) {
                    crate::library::bin_dups(c, chunk, &mut again)?;
                }
                *done.lock().unwrap_or_else(|e| e.into_inner()) = again;
            } else {
                crate::library::unbin_dups(c, &was)?;
            }
            Ok(())
        }));
        self.after_write.insert(job, AfterWrite::Binned);
        self.history.link_write(job);
        self.trash_views(&ids, &[], redo);
    }

    /// Watch every library folder that's connected; once files stop
    /// changing in one for a moment, scan just the folders that changed.
    pub(super) fn pump_watch(&mut self, ctx: &egui::Context) {
        use crate::library::WatchMsg;
        // folders are matched again only when drives come or go, or the
        // library's folders change (not on a timer)
        let epoch = crate::library::drive_epoch();
        if epoch != self.watch_epoch && self.scan_rx.is_none() && self.lib_started {
            self.watch_epoch = epoch;
            let roots = crate::library::online_roots(&self.data_dir.join("library.db"));
            let mut lost = false;
            self.watched.retain(|id, (p, stop)| {
                let keep = roots.iter().any(|(i, q)| i == id && q == p);
                if !keep {
                    stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    lost |= !roots.iter().any(|(i, _)| i == id);
                }
                keep
            });
            if lost {
                self.toast("Drive disconnected");
            }
            for (id, path) in roots {
                if let std::collections::hash_map::Entry::Vacant(e) = self.watched.entry(id) {
                    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    e.insert((path.clone(), stop.clone()));
                    let c = ctx.clone();
                    crate::library::watch(id, path, stop, self.watch_tx.clone(), move || c.request_repaint());
                }
            }
        }
        while let Ok(m) = self.watch_rx.try_recv() {
            match m {
                WatchMsg::Changed(id, d) => {
                    let e = self.watch_pending.entry(id).or_insert_with(|| (Default::default(), false, Instant::now()));
                    e.0.insert(d);
                    e.2 = Instant::now();
                }
                WatchMsg::Overflow(id) => {
                    let e = self.watch_pending.entry(id).or_insert_with(|| (Default::default(), false, Instant::now()));
                    e.1 = true;
                    e.2 = Instant::now();
                }
                WatchMsg::Gone(id, path) => {
                    if self.watched.get(&id).is_some_and(|(p, _)| *p == path) {
                        self.watched.remove(&id);
                    }
                }
            }
        }
        // (our own writes: looked at once the edit is done)
        if self.scan_rx.is_some() || self.meta.busy() {
            return;
        }
        let ready = self.watch_pending.iter().find(|(_, (_, _, at))| at.elapsed() > Duration::from_millis(1500)).map(|(id, _)| *id);
        if let Some(id) = ready {
            if let Some((dirs, all, _)) = self.watch_pending.remove(&id) {
                self.start_scan(ScanJob::Dirs(id, if all { Vec::new() } else { dirs.into_iter().collect() }));
            }
        } else if !self.watch_pending.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(300));
        }
    }

    pub(super) fn pump_library(&mut self, ctx: &egui::Context) {
        // (a scan the watcher began while the picker was open ends first)
        if let Some(rx) = self.pick_rx.as_ref().filter(|_| self.scan_rx.is_none()) {
            if let Ok((target, path)) = rx.try_recv() {
                self.pick_rx = None;
                if let Some(p) = path {
                    self.start_scan(match target {
                        Some(id) => ScanJob::Move(id, p),
                        None => ScanJob::Add(p),
                    });
                }
            }
        }
        let mut done = None;
        if let Some(rx) = &self.dedupe_rx {
            while let Ok(m) = rx.try_recv() {
                match m {
                    DedupeMsg::Progress(d, n) => self.dedupe_prog = (d, n),
                    DedupeMsg::Done(r, failed, step) => done = Some((r, failed, step)),
                }
            }
        }
        if let Some((r, failed, step)) = done {
            self.dedupe_rx = None;
            self.dedupe_root = None;
            self.lib_stats_at = -10.0;
            self.thumbs_stats_at = -10.0;
            self.gallery.reload(ctx);
            self.people.reload(ctx);
            let cam = self.map.user_camera();
            let _ = self.map.load_library(&tv_map::default_db());
            if let Some(c) = cam {
                self.map.set_camera(c);
            }
            let n = r.pairs.len();
            let msg = match &failed {
                Some(e) => format!("De-duplicating stopped: {e}"),
                None if n == 1 => "Moved 1 duplicate to Trash".to_string(),
                None => format!("Moved {} duplicates to Trash", tv_people::thousands(n as u32)),
            };
            if n == 0 {
                self.history.drop_step(step);
                self.toast(msg);
            } else {
                let ids: Vec<i64> = r.pairs.iter().map(|p| p.0).collect();
                self.trash_views(&ids, &[], true);
                self.refresh_trash();
                self.toast_filled(step, msg, Undo::Dedupe { done: Arc::new(Mutex::new(r)) });
            }
        }
    }

    /// Asks before moving a folder's duplicates to the Trash.
    pub(super) fn dedupe_dialog(&mut self, ui: &mut egui::Ui, full: Rect) {
        use crate::confirm::{Answer, Ask, Line};
        let ask = self.dedupe_ask.as_ref().map(|plan| {
            let k = |n: usize| tv_people::thousands(n as u32);
            let n = plan.items.len();
            let lines = vec![
                (format!("{} from {}", fmt_bytes(plan.bytes), plan.base.display()), Line::Detail),
                ("The same items stay in the folders above this one, and their people and favourites move to the copies that stay.".to_string(), Line::Note),
            ];
            Ask {
                title: format!("Move {} duplicates to Trash?", k(n)),
                lines,
                cancel: "Cancel",
                go: "Move to Trash",
                danger: true,
                keys: true,
            }
        });
        match self.dedupe_card.show(ui, full, ask, self.accent) {
            Some(Answer::Go) => {
                if let Some(plan) = self.dedupe_ask.take() {
                    self.start_dedupe(plan);
                }
            }
            Some(_) => self.dedupe_ask = None,
            None => {}
        }
    }

    pub(super) fn start_scan(&mut self, job: ScanJob) {
        let db = self.data_dir.join("library.db");
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        let quiet = matches!(job, ScanJob::Dirs(..));
        self.scan_quiet = quiet;
        let moving = matches!(job, ScanJob::Move(..));
        let data = self.data_dir.clone();
        std::thread::spawn(move || {
            let mut moved = false;
            let mut changed = 0usize;
            let mut orphans: Vec<std::path::PathBuf> = Vec::new();
            let r = (|| -> anyhow::Result<(usize, String)> {
                let mut c = tv_core::db::open(&db)?;
                // a change of location that was interrupted: finished first
                moved = tv_backup::finish_root_moves(&data, &mut |_, _| {})? > 0;
                let roots: Vec<(i64, String, String, String)> = c
                    .prepare("SELECT id, volume, rel, last_path FROM roots ORDER BY id")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                    .collect::<Result<_, _>>()?;
                let (mut geo, mut parts) = (0, Vec::new());
                let mut todo: Vec<std::path::PathBuf> = Vec::new();
                // a Takeout extraction: the folder holding "Photos from …";
                // any other folder of photos and videos is used as it is
                let takeout = |p: &std::path::Path| -> anyhow::Result<std::path::PathBuf> {
                    anyhow::ensure!(p.is_dir(), "{} can't be opened", p.display());
                    Ok(tv_core::scan::takeout_root(p).unwrap_or_else(|| p.to_path_buf()))
                };
                match job {
                    ScanJob::Dirs(id, dirs) => {
                        // files changed in a few folders (the Camera app saving a photo)
                        let Some((_, volume, rel, last)) = roots.iter().find(|r| r.0 == id) else { return Ok((0, String::new())) };
                        let Some(rp) = tv_core::volume::current_root(volume, rel, last) else { return Ok((0, String::new())) };
                        let st = if dirs.is_empty() {
                            tv_core::scan::scan_root(&mut c, &rp, |_, _, _| {})?
                        } else {
                            tv_core::scan::scan_dirs(&mut c, &rp, &dirs, |_, _, _| {})?
                        };
                        changed = st.media - st.unchanged + st.removed;
                        return Ok((st.with_geo, String::new()));
                    }
                    ScanJob::All | ScanJob::Root(_) => {
                        anyhow::ensure!(!roots.is_empty(), "no Takeout folder has been added yet");
                        for (id, volume, rel, last) in roots {
                            if matches!(job, ScanJob::Root(r) if r != id) {
                                continue;
                            }
                            // the drive may have a new letter: find it by its volume id
                            match tv_core::volume::current_root(&volume, &rel, &last) {
                                Some(rp) => todo.push(rp),
                                None => parts.push(format!("{last} is not connected")),
                            }
                        }
                    }
                    ScanJob::Add(p) => {
                        let p = takeout(&p)?;
                        let v = tv_core::volume::resolve(&p)?;
                        anyhow::ensure!(!roots.iter().any(|r| r.1 == v.volume && r.2 == v.rel), "{} is already in the library", p.display());
                        todo.push(p);
                    }
                    ScanJob::Move(id, p) => {
                        let to = tv_core::relocate::plan_move(&c, id, &p)?;
                        if let Some(prefix) = &to.prefix {
                            // a folder above: the items stay, their paths grow
                            let _ = tx.send(ScanMsg::Root(id));
                            ctx.request_repaint();
                            tv_core::relocate::nest_root(&mut c, id, &to.root, prefix)?;
                            moved = true;
                            tv_backup::finish_root_moves(&data, &mut |d, n| {
                                let _ = tx.send(ScanMsg::Carry(d, n));
                                ctx.request_repaint();
                            })?;
                        } else {
                            let v = tv_core::volume::resolve(&to.root)?;
                            c.execute(
                                "UPDATE roots SET volume=?1, rel=?2, last_path=?3 WHERE id=?4",
                                rusqlite::params![v.volume, v.rel, to.root.to_string_lossy(), id],
                            )?;
                        }
                        todo.push(to.root);
                    }
                }
                for rp in todo {
                    let id = tv_core::scan::upsert_root(&c, &rp)?;
                    let _ = tx.send(ScanMsg::Root(id));
                    ctx.request_repaint();
                    let st = tv_core::scan::scan_root(&mut c, &rp, |d, n, f| {
                        let _ = tx.send(ScanMsg::Progress(d, n, f));
                        ctx.request_repaint();
                    })?;
                    geo += st.with_geo;
                    changed += st.media - st.unchanged + st.removed;
                    orphans.extend(st.orphan_jsons);
                    parts.push(format!("{} new or changed, {} removed", st.media - st.unchanged, st.removed));
                }
                Ok((geo, parts.join("; ")))
            })();
            // the health report, after every scan the user started
            let health = (r.is_ok() && !quiet).then(|| tv_core::db::open(&db).and_then(|c| tv_core::health::report(&c, &orphans)).ok()).flatten();
            let _ = tx.send(match r {
                Ok((added_geo, summary)) => ScanMsg::Done { added_geo, summary, changed, quiet, health, moved },
                Err(e) if moving => ScanMsg::MoveFailed { e: e.to_string(), moved },
                Err(e) => ScanMsg::Failed(e.to_string()),
            });
            ctx.request_repaint();
        });
        self.scan_rx = Some(rx);
        self.scan_prog = (0, 0, 0);
        self.scan_carry = None;
    }

    /// Items changed their paths (and so idents and thumbnail ids): what was
    /// read or remembered by the old ones goes.
    fn after_reroot(&mut self, ctx: &egui::Context) {
        self.facts = crate::facts::Facts::new(ctx, &self.data_dir);
        let trimmed = std::mem::take(&mut self.durations.trimmed);
        self.durations = crate::grid::Durations::new(ctx, &self.data_dir);
        self.durations.trimmed = trimmed;
        self.history.clear();
        self.reread_ai();
    }

    /// Street-level map detail for new photo locations (tv-map-fetch beside
    /// the exe; it skips tiles already downloaded).
    pub(super) fn update_map_tiles(&mut self) {
        let Some(exe) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("tv-map-fetch.exe"))) else { return };
        if !exe.exists() {
            return;
        }
        let (db, out) = (self.data_dir.join("library.db"), tv_map::default_map_dir());
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let mut cmd = std::process::Command::new(exe);
            cmd.arg("--db").arg(db).arg("--out").arg(out);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            let ok = cmd.status().is_ok_and(|s| s.success());
            let _ = tx.send(if ok { ScanMsg::MapUpdated } else { ScanMsg::Failed("map download failed".into()) });
            ctx.request_repaint();
        });
        self.map_rx = Some(rx);
    }

    /// The phone backup agent (another process) added or moved files in
    /// library.db: show them like after a scan. A thread looks at the file it
    /// touches every 1.5 s and wakes the window only when it changed.
    pub(super) fn pump_external(&mut self, ctx: &egui::Context) {
        use std::sync::atomic::Ordering;
        let Some(flag) = &self.ext_changed else {
            let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (f, c, path) = (flag.clone(), ctx.clone(), self.data_dir.join(tv_backup::LIBRARY_CHANGED));
            std::thread::spawn(move || {
                let stamp = || std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                let mut seen = stamp();
                loop {
                    std::thread::sleep(Duration::from_millis(1500));
                    let now = stamp();
                    if now != seen {
                        seen = now;
                        f.store(true, Ordering::Relaxed);
                        c.request_repaint();
                    }
                }
            });
            self.ext_changed = Some(flag);
            return;
        };
        // after the app's own scan: that one reloads (and may be mid-write)
        if self.scan_rx.is_some() || !flag.swap(false, Ordering::Relaxed) {
            return;
        }
        self.watch_epoch = 0; // a new folder (the laptop's backup folder) gets watched
        self.lib_stats_at = -10.0;
        self.thumbs_stats_at = -10.0;
        self.gallery.reload(ctx);
        self.people.reload(ctx);
        let cam = self.map.user_camera();
        let _ = self.map.load_library(&tv_map::default_db());
        if let Some(c) = cam {
            self.map.set_camera(c);
        }
    }

    pub(super) fn pump_scan(&mut self, ctx: &egui::Context) {
        self.pump_remove(ctx);
        let mut done = Vec::new();
        if let Some(rx) = &self.scan_rx {
            while let Ok(m) = rx.try_recv() {
                match m {
                    ScanMsg::Progress(d, n, f) => self.scan_prog = (d, n, f),
                    ScanMsg::Carry(d, n) => self.scan_carry = Some((d, n)),
                    ScanMsg::Root(id) => {
                        self.scan_root_id = Some(id);
                        self.scan_prog = (0, 0, 0);
                        self.scan_carry = None;
                        self.lib_stats_at = -10.0;
                    }
                    m => done.push(m),
                }
            }
        }
        if let Some(rx) = &self.map_rx {
            while let Ok(m) = rx.try_recv() {
                done.push(m);
            }
        }
        for m in done {
            match m {
                ScanMsg::Done { added_geo, summary, changed, quiet, health, moved } => {
                    if moved {
                        self.after_reroot(ctx);
                    }
                    if let Some(h) = health {
                        self.show_health(h);
                    }
                    self.scan_rx = None;
                    self.watch_epoch = 0;
                    self.scan_root_id = None;
                    self.scan_quiet = false;
                    self.scan_carry = None;
                    self.lib_stats_at = -10.0;
                    if quiet && changed == 0 && !moved {
                        continue;
                    }
                    if self._db_keep.is_none() {
                        self._db_keep = tv_core::db::open(&self.data_dir.join("library.db")).ok();
                    }
                    self.gallery.reload(ctx);
                    self.people.reload(ctx);
                    let cam = self.map.user_camera();
                    let _ = self.map.load_library(&tv_map::default_db());
                    if let Some(c) = cam {
                        self.map.set_camera(c);
                    }
                    if !quiet {
                        self.toast(format!("Library updated: {summary}"));
                    }
                    // new media waits for Build New in Settings
                    self.thumbs_stats_at = -10.0;
                    if added_geo > 0 {
                        self.update_map_tiles();
                    }
                }
                ScanMsg::MoveFailed { e, moved } => {
                    self.scan_rx = None;
                    self.scan_root_id = None;
                    self.scan_carry = None;
                    self.lib_stats_at = -10.0;
                    // (the paths may have changed before it failed)
                    if moved {
                        self.after_reroot(ctx);
                        self.watch_epoch = 0;
                        self.thumbs_stats_at = -10.0;
                        self.gallery.reload(ctx);
                        self.people.reload(ctx);
                    }
                    self.toast(format!("Couldn't change the folder: {e}"));
                }
                ScanMsg::Failed(e) => {
                    if self.map_rx.is_some() && e.starts_with("map") {
                        self.map_rx = None;
                    } else {
                        self.scan_rx = None;
                        self.scan_root_id = None;
                        self.lib_stats_at = -10.0;
                    }
                    self.toast(format!("Scan failed: {e}"));
                }
                ScanMsg::MapUpdated => {
                    self.map_rx = None;
                    // new tiles: fresh tile store, same view
                    let cam = self.map.user_camera();
                    self.map = tv_map::MapView::new(ctx, &tv_map::default_map_dir());
                    let _ = self.map.load_library(&tv_map::default_db());
                    if let Some(c) = cam {
                        self.map.set_camera(c);
                    }
                }
                ScanMsg::Progress(..) | ScanMsg::Root(_) | ScanMsg::Carry(..) => {}
            }
        }
    }
}

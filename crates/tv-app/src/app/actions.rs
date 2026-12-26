//! Viewer actions: switching photos, rotating, deleting, saving frames, undo / redo, copy / reveal, and the keyboard.

use super::*;
use crate::shortcuts::{self, Cmd};
use tv_people::MediaRef;

impl App {
    pub(super) fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    pub(super) fn set_mode(&mut self, m: Mode) {
        if m == Mode::Library && !self.outer.is_empty() {
            // left for the library some other way (map, gallery): the
            // waiting viewers and their pages go
            self.outer.clear();
            for p in self.pages.iter_mut().filter(|p| p.parked > 0) {
                p.parked = 0;
                p.sheet.close();
            }
        }
        if self.mode != m {
            self.mode = m;
            self.fade.set(0.0);
            self.fade.target = 1.0;
            self.confirm = false;
        }
    }

    /// Change photo. `slide`: animate a one-step move sideways.
    pub(super) fn set_idx(&mut self, new: usize, slide: bool) {
        if self.files.is_empty() {
            return;
        }
        let new = new.min(self.files.len() - 1);
        if new == self.idx {
            return;
        }
        let d = new as isize - self.idx as isize;
        if slide && d.abs() == 1 {
            // keep the picture where it is; the spring carries it home
            self.slide.value += d as f32 * self.slide_w;
        } else {
            self.slide.set(0.0);
        }
        self.slide.target = 0.0;
        self.idx = new;
        self.last_nav = Instant::now();
        self.pan_vel = Vec2::ZERO;
        self.view = View::default();
        self.snap_view = true;
        // a video turn in flight finishes on disk; its still goes
        self.vid_rot = None;
        let turns = self.current().map(|p| self.loader.turns(p)).unwrap_or(0);
        self.rot.set(turns as f32 * FRAC_PI_2);
        self.confirm = false;
        if self.strip_live.is_none() {
            self.strip.target = new as f32;
        }
    }

    pub(super) fn go(&mut self, delta: isize) {
        if self.files.is_empty() {
            return;
        }
        let n = self.files.len() as isize;
        self.set_idx((self.idx as isize + delta).clamp(0, n - 1) as usize, true);
    }

    pub(super) fn scrubbing(&self) -> bool {
        self.strip_live.is_some() || self.scrub_at.is_some_and(|t| t.elapsed() < Duration::from_millis(140))
    }

    /// Moving through items quickly (filmstrip, flicks, held arrow keys):
    /// show thumbnails only, start no decodes or video loads.
    pub(super) fn skimming(&self) -> bool {
        // resting on one item for a moment (even mid-scrub): load it properly
        let resting = self.last_nav.elapsed() >= Duration::from_millis(100) && self.strip.velocity.abs() <= 4.0;
        if resting && !(self.slide_live.is_none() && self.slide.velocity.abs() > 1500.0) {
            return false;
        }
        self.scrubbing()
            || self.last_nav.elapsed() < Duration::from_millis(200)
            || self.strip.velocity.abs() > 4.0
            || (self.slide_live.is_none() && self.slide.velocity.abs() > 1500.0)
    }

    /// Decode current first, then neighbours; drop everything else.
    /// While skimming only thumbnails are shown (queued decodes are dropped).
    pub(super) fn schedule(&mut self) {
        let Some(cur) = self.current().cloned() else { return };
        let near: Vec<PathBuf> = [self.idx + 1, self.idx.wrapping_sub(1), self.idx + 2, self.idx.wrapping_sub(2)]
            .iter()
            .filter_map(|&i| self.files.get(i).cloned())
            .collect();
        let mut keep: Vec<&Path> = near.iter().map(|p| p.as_path()).collect();
        keep.push(&cur);
        if self.skimming() {
            // keep what's already decoded around here, cancel the rest
            self.loader.retain(&keep);
            return;
        }
        // files on an unplugged drive are shown from their thumbnails only
        if !self.is_missing(&cur) {
            self.loader.request(&cur, true);
        }
        for p in &near {
            if !self.is_missing(p) {
                self.loader.request(p, false);
            }
        }
        self.loader.retain(&keep);
    }

    pub(super) fn rotate(&mut self, d: i32) {
        let Some(p) = self.current().cloned() else { return };
        if self.is_missing(&p) {
            self.toast("Drive not detected");
            return;
        }
        // same byte sniffing as the writer (Takeout's ".png" JPEGs, ".heic" JPEGs)
        let kind = match ops::rotate_kind(&p) {
            Ok(k) => k,
            Err(e) => {
                self.toast(e.to_string());
                return;
            }
        };
        let video = kind == ops::RotateKind::Mp4;
        if video != tv_video::is_video_path(&p) {
            // e.g. an .mp4 that is really a photo: the viewer would not show the turn
            self.toast("Rotating this file isn't supported yet");
            return;
        }
        self.view = View::default();
        if video {
            match self.vid_rot.as_mut() {
                // still being captured: the turn starts with the others
                Some(vr) if vr.tex.is_none() => vr.pending += d,
                Some(vr) => {
                    // mpv must let go of the file before it is written again
                    let reloading = std::mem::take(&mut vr.reloading);
                    if reloading {
                        self.stop_video();
                    }
                    self.rot.target += d as f32 * FRAC_PI_2;
                    self.queue_rotation(p.clone(), d);
                }
                None => {
                    let size = self.media_size(&p).unwrap_or(Vec2::new(16.0, 9.0));
                    let live = self.vid_path.as_ref() == Some(&p);
                    let (pos, paused) = match self.video.as_mut().filter(|_| live) {
                        Some(v) => {
                            v.request_snapshot();
                            let st = v.state();
                            (if st.eof { 0.0 } else { st.position }, st.paused)
                        }
                        None => (0.0, false),
                    };
                    self.rot.set(0.0);
                    self.vid_rot = Some(VidRot { tex: None, pending: d, size, pos, paused, waited: 0, reloading: false, swap: 0 });
                }
            }
            self.note_rotation(&p, d);
            return;
        }
        if !matches!(self.loader.get(&p), Some(Slot::Ready(..))) {
            return;
        }
        self.note_rotation(&p, d);
        self.loader.add_turn(&p, d);
        self.rot.target += d as f32 * FRAC_PI_2;
        // a playing GIF lets go of its file while it's rewritten (it plays
        // again, turned, once written)
        if kind == ops::RotateKind::Gif {
            self.stop_live();
        }
        // a Live Photo's motion half turns with it (written after the still)
        if let Some(m) = self.motion.get(&p).cloned() {
            self.stop_live();
            self.queue_rotation(m, d);
        }
        self.queue_rotation(p, d);
    }

    /// Hand a quarter turn to the writer thread (in order, one at a time).
    pub(super) fn queue_rotation(&mut self, p: PathBuf, d: i32) {
        self.loader.begin_write(&p);
        *self.strip_turns.entry(p.clone()).or_default() += d;
        let _ = self.rot_tx.send((p, d));
    }

    pub(super) fn pump_rotations(&mut self) {
        while let Ok((p, d, r)) = self.rot_rx.try_recv() {
            self.loader.end_write(&p);
            if let Err(e) = r {
                self.loader.add_turn(&p, -d);
                if self.current() == Some(&p) && (!tv_video::is_video_path(&p) || self.vid_rot.is_some()) {
                    self.rot.target -= d as f32 * FRAC_PI_2;
                }
                *self.strip_turns.entry(p.clone()).or_default() -= d;
                self.history.forget_rotation(&p);
                if std::fs::metadata(&p).is_err() {
                    self.toast("Drive not detected");
                } else {
                    self.toast(format!("Rotate failed: {e}"));
                }
            }
            // new thumbnail only once every queued turn is on disk
            if !self.loader.is_writing(&p) {
                self.strip_turns.remove(&p);
                self.file_changed(&p);
            }
        }
    }

    /// The viewer's Delete (asked first): to the Trash, or for items
    /// already there, in the Locked Folder or outside the library, to the
    /// Recycle Bin.
    pub(super) fn delete(&mut self) {
        if self.viewer_bins() {
            self.trash_current();
        } else {
            self.recycle_current();
        }
    }

    /// The viewer's item to the Recycle Bin.
    pub(super) fn recycle_current(&mut self) {
        let Some(p) = self.current().cloned() else { return };
        let motion = self.motion.get(&p).cloned();
        let Some(spot) = self.take_current() else { return };
        let step = self.history.reserve();
        self.spawn_recycle(spot, motion, step);
    }

    /// Where the viewer's item is in its list (for putting it back).
    pub(super) fn viewer_spot(&self) -> Option<Spot> {
        if self.mode != Mode::Viewer {
            return None;
        }
        let path = self.current()?.clone();
        let idx = self.idx;
        let lib = match &self.source {
            Source::People { ids, idents } => ids.get(idx).copied().zip(idents.get(idx).cloned()),
            Source::Folder => None,
        };
        let key = self.keys.get(&path).cloned();
        Some(Spot { path, idx, lib, key })
    }

    /// A file that is going away leaves the viewer's list, if it is in it.
    pub(super) fn drop_from_strip(&mut self, path: &Path) {
        self.frame_of.remove(path);
        if self.mode != Mode::Viewer {
            return;
        }
        let Some(i) = self.files.iter().position(|f| f == path) else { return };
        self.loader.forget(path);
        if i == self.idx {
            self.drop_current();
            return;
        }
        self.files.remove(i);
        if let Source::People { ids, idents } = &mut self.source {
            if i < ids.len() {
                ids.remove(i);
                idents.remove(i);
            }
        }
        if i < self.idx {
            self.idx -= 1;
            self.strip.value -= 1.0;
            self.strip.target -= 1.0;
        }
        self.info_asked = None;
    }

    /// The viewer's item leaves its list at once (a delete): where it was,
    /// for putting it back.
    pub(super) fn take_current(&mut self) -> Option<Spot> {
        let p = self.current().cloned()?;
        self.confirm = false;
        if self.vid_path.as_ref() == Some(&p) {
            // mpv holds the file open
            self.stop_video();
        }
        if self.motion.contains_key(&p) {
            self.stop_live();
        }
        let key = self.keys.get(&p).cloned();
        self.loader.forget(&p);
        let idx = self.idx;
        self.files.remove(idx);
        let lib = match &mut self.source {
            Source::People { ids, idents } => Some((ids.remove(idx), idents.remove(idx))),
            Source::Folder => None,
        };
        self.info_asked = None;
        if self.idx >= self.files.len() && self.idx > 0 {
            self.idx -= 1;
        }
        self.view = View::default();
        self.snap_view = true;
        self.slide.set(0.0);
        self.strip.set(self.idx as f32);
        let turns = self.current().map(|p| self.loader.turns(p)).unwrap_or(0);
        self.rot.set(turns as f32 * FRAC_PI_2);
        if self.files.is_empty() {
            self.set_mode(Mode::Library);
        }
        Some(Spot { path: p, idx, lib, key })
    }

    /// Back into the viewer where it was (an undone delete).
    pub(super) fn put_back(&mut self, s: Spot) {
        self.missing.remove(&s.path);
        if self.mode != Mode::Viewer || self.hero.is_some() {
            return;
        }
        let i = s.idx.min(self.files.len());
        self.files.insert(i, s.path.clone());
        if let (Source::People { ids, idents }, Some((id, ident))) = (&mut self.source, s.lib) {
            let at = i.min(ids.len());
            ids.insert(at, id);
            idents.insert(at, ident);
        }
        if let Some(k) = s.key {
            self.keys.insert(s.path.clone(), k);
        }
        // back where it was, shown at once
        self.idx = i;
        self.last_nav = Instant::now();
        self.view = View::default();
        self.snap_view = true;
        self.vid_rot = None;
        self.slide.set(0.0);
        self.strip.set(i as f32);
        let turns = self.loader.turns(&s.path);
        self.rot.set(turns as f32 * FRAC_PI_2);
    }

    /// The Recycle Bin move (slow on a spinning drive) and the library rows
    /// kept for Undo happen on a worker; `pump_delete` finishes up (or puts
    /// the item back).
    pub(super) fn spawn_recycle(&mut self, spot: Spot, motion: Option<PathBuf>, step: u64) {
        let db = self.data_dir.join("library.db");
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = self.ctx.clone();
        let (path, mot) = (spot.path.clone(), motion);
        std::thread::spawn(move || {
            // its library rows as they are now, so the delete can be undone
            let mut snap = Vec::new();
            if let Some(c) = db.exists().then(|| tv_core::db::open(&db).ok()).flatten() {
                for f in std::iter::once(&path).chain(mot.as_ref()) {
                    snap.extend(tv_core::db::snapshot(&c, f).ok().flatten());
                }
            }
            let r = ops::delete(&path).map_err(|e| e.to_string());
            // a Live Photo's motion half goes with it (and comes back with Undo)
            let motion = match (&r, &mot) {
                (Ok(_), Some(m)) => Some(ops::delete(m).map_err(|e| e.to_string())),
                _ => None,
            };
            let _ = tx.send(Deleted { path, motion: mot.zip(motion), result: r, snap });
            ctx.request_repaint();
        });
        self.del_rx.push((rx, spot.idx, spot.lib, spot.key, step));
    }

    /// A viewer delete finished on its worker: Undo is offered, or the item
    /// comes back where it was if the delete failed.
    pub(super) fn pump_delete(&mut self) {
        let mut i = 0;
        while i < self.del_rx.len() {
            let Ok(d) = self.del_rx[i].0.try_recv() else {
                i += 1;
                continue;
            };
            let (_, idx, lib, key, step) = self.del_rx.remove(i);
            let mut gone = match d.result {
                Ok(g) => g,
                Err(e) => {
                    self.history.drop_step(step);
                    self.toast(format!("Delete failed: {e}"));
                    // back where it was (the viewer may have moved on)
                    let at = idx.min(self.files.len());
                    self.files.insert(at, d.path.clone());
                    if let (Source::People { ids, idents }, Some((id, ident))) = (&mut self.source, lib) {
                        let at = at.min(ids.len());
                        ids.insert(at, id);
                        idents.insert(at, ident);
                    }
                    if let Some(k) = key {
                        self.keys.insert(d.path, k);
                    }
                    if self.mode == Mode::Viewer && self.idx >= at && self.files.len() > 1 {
                        self.idx += 1;
                        self.strip.set(self.idx as f32);
                    }
                    continue;
                }
            };
            frame_note("delete finished");
            self.file_changed(&d.path);
            if let Some((m, r)) = d.motion {
                match r {
                    Ok(g) => {
                        gone.extend(g);
                        self.file_changed(&m);
                    }
                    Err(e) => self.toast(format!("Couldn't delete the Live Photo's video: {e}")),
                }
            }
            // (a snap's text and stickers are part of it: not worth a word)
            let extra = match (gone.iter().filter(|g| !g.file_name().is_some_and(|n| tv_core::snapchat::is_overlay(&n.to_string_lossy())) && !g.extension().is_some_and(|e| e.eq_ignore_ascii_case("json"))).count() > 1, gone.iter().any(|g| g.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")))) {
                (true, true) => " (with its motion video and Takeout .json)",
                (true, false) => " (with its motion video)",
                (false, true) => " (and its Takeout .json)",
                _ => "",
            };
            self.toast_filled(step, format!("Moved to Recycle Bin{extra}"), Undo::Delete { gone, idx, lib, key, snap: d.snap });
        }
    }

    /// The video's frame on screen, saved as a JPEG beside it. It joins the
    /// filmstrip once written (see `saved_frames`); the viewer stays on the
    /// video, so more frames can be saved.
    pub(super) fn save_frame(&mut self) {
        let Some(v) = self.current().cloned() else { return };
        if self.vid_path.as_ref() != Some(&v) {
            return;
        }
        let Some(player) = self.video.as_mut() else { return };
        let t = player.state().position.max(0.0);
        let stem = v.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "video".into());
        let ms = (t * 1000.0).round() as u64;
        let base = format!("{stem} frame {}-{:02}.{:03}", ms / 60_000, (ms / 1000) % 60, ms % 1000);
        let dir = v.parent().map(|d| d.to_path_buf()).unwrap_or_default();
        let mut out = dir.join(format!("{base}.jpg"));
        let mut k = 2;
        while out.exists() || self.frames_pending.iter().any(|f| f.0 == out) {
            out = dir.join(format!("{base} ({k}).jpg"));
            k += 1;
        }
        player.save_frame(&out);
        // the player saves the frame as stored: a phone video's turn (its
        // rotation metadata) is put on the photo once it's written
        let turn = player.rotation();
        // dated just after the video's start, next to it in the Gallery
        self.mark_derived(&out, &v, t.round() as i64);
        let step = self.history.reserve();
        self.frames_pending.push((out, v, Instant::now(), 0, turn, None, step));
    }

    /// The viewer video's sound switched (its button, M): an undoable step,
    /// like a turn. (In edit mode its own undo keeps it.)
    pub(super) fn watch_mute(&mut self) {
        let now = match (self.vid_path.as_ref(), self.video.as_ref()) {
            (Some(p), Some(v)) if self.mode == Mode::Viewer => Some((p.clone(), v.state().muted)),
            _ => None,
        };
        let Some((path, muted)) = now else {
            self.mute_seen = None;
            return;
        };
        let changed = matches!(&self.mute_seen, Some((p, m)) if *p == path && *m != muted);
        self.mute_seen = Some((path.clone(), muted));
        if changed && self.edit.is_none() {
            self.push_undo(Undo::Mute { path, muted });
        }
    }

    /// Sound off or on for the viewer's video at `path`, if it's playing
    /// (not itself recorded as a step).
    pub(super) fn set_viewer_muted(&mut self, path: &Path, muted: bool) {
        if self.vid_path.as_deref() != Some(path) {
            return;
        }
        if let Some(v) = self.video.as_mut() {
            v.set_muted(muted);
            self.mute_seen = Some((path.to_path_buf(), muted));
        }
    }

    /// Frames being written: once a file is complete it slides into the
    /// filmstrip right after its video.
    pub(super) fn saved_frames(&mut self, ctx: &egui::Context) {
        if self.frames_pending.is_empty() {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(60));
        let mut done = Vec::new();
        for (k, (path, _, t0, last, turn, turning, _)) in self.frames_pending.iter_mut().enumerate() {
            if let Some(rx) = turning {
                if !matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                    done.push(k);
                }
                continue;
            }
            let len = std::fs::metadata(&*path).map(|m| m.len()).unwrap_or(0);
            if len > 0 && len == *last {
                // written: upright it (EXIF orientation, off this thread)
                let o = match *turn {
                    90 => 6,
                    180 => 3,
                    270 => 8,
                    _ => 1,
                };
                if o == 1 {
                    done.push(k);
                } else {
                    let (tx, rx) = channel();
                    let (p, c) = (path.clone(), ctx.clone());
                    std::thread::spawn(move || {
                        let _ = tv_core::jpeg_orient::update(&p, |_| o);
                        let _ = tx.send(());
                        c.request_repaint();
                    });
                    *turning = Some(rx);
                }
            } else if t0.elapsed() > Duration::from_secs(8) {
                done.push(k);
                *last = u64::MAX; // gave up
            } else {
                *last = len;
            }
        }
        for k in done.into_iter().rev() {
            let (path, video, _, last, _, _, step) = self.frames_pending.remove(k);
            if last == u64::MAX {
                self.history.drop_step(step);
                self.toast("Couldn't save the frame");
                continue;
            }
            if self.mode == Mode::Viewer {
                self.insert_after(&video, path.clone());
            }
            self.toast_filled(step, "Saved frame as photo", Undo::Made { what: "Saved frame", made: vec![(video, path)], gone: Vec::new(), snap: Vec::new() });
        }
    }

    /// A new file (saved frame, duplicate) slides into the filmstrip right
    /// after `orig` and what was already added after it.
    pub(super) fn insert_after(&mut self, orig: &Path, path: PathBuf) {
        let video = orig.to_path_buf();
        {
            let Some(at) = self.files.iter().position(|f| *f == video) else { return };
            let mut at = at + 1;
            while self.files.get(at).is_some_and(|f| self.frame_of.get(f) == Some(&video)) {
                at += 1;
            }
            self.files.insert(at, path.clone());
            if let Source::People { ids, idents } = &mut self.source {
                if at <= ids.len() {
                    ids.insert(at, -1);
                    idents.insert(at, String::new());
                }
            }
            if at <= self.idx {
                self.idx += 1;
                self.strip.value += 1.0;
                self.strip.target += 1.0;
            }
            self.frame_of.insert(path.clone(), video);
            self.strip_new.insert(path, Instant::now());
        }
    }

    /// The viewer's item leaves its list (locked away): the next one shows,
    /// or the viewer closes if it was the last.
    pub(super) fn drop_current(&mut self) {
        if self.mode != Mode::Viewer || self.files.is_empty() {
            return;
        }
        if self.current().is_some_and(|p| self.vid_path.as_ref() == Some(p)) {
            self.stop_video();
        }
        let idx = self.idx;
        self.files.remove(idx);
        if let Source::People { ids, idents } = &mut self.source {
            if idx < ids.len() {
                ids.remove(idx);
                idents.remove(idx);
            }
        }
        self.info_asked = None;
        if self.idx >= self.files.len() && self.idx > 0 {
            self.idx -= 1;
        }
        self.view = View::default();
        self.snap_view = true;
        self.slide.set(0.0);
        self.strip.set(self.idx as f32);
        let turns = self.current().map(|p| self.loader.turns(p)).unwrap_or(0);
        self.rot.set(turns as f32 * FRAC_PI_2);
        if self.files.is_empty() {
            self.close_viewer();
        }
    }

    /// Remember a quarter turn for undo; turns of the same file in a row add up.
    pub(super) fn note_rotation(&mut self, p: &Path, d: i32) {
        if self.history.replaying() {
            return;
        }
        let prev = match self.history.undo.last().and_then(|s| s.u.as_ref()) {
            Some(Undo::Rotate { path, d: prev }) if path == p => Some(*prev),
            _ => None,
        };
        let total = prev.unwrap_or(0) + d;
        let total = (total % 4 + 4) % 4;
        let total = if total == 3 { -1 } else { total };
        if prev.is_some() {
            self.history.undo.pop();
        }
        if total == 0 {
            self.history.redo.clear();
            self.toast = None;
            return;
        }
        let msg = match total {
            1 => "Rotated right",
            -1 => "Rotated left",
            _ => "Rotated 180°",
        };
        self.toast_undo(msg, Undo::Rotate { path: p.to_path_buf(), d: total });
    }

    /// Ctrl+C: the file (and a still's pixels) onto the clipboard, off the UI thread.
    pub(super) fn copy_current(&mut self) {
        let Some(p) = self.current().cloned() else { return };
        if self.is_missing(&p) {
            self.toast("Drive not detected");
            return;
        }
        self.copied = self.viewer_item().map(|x| x.0);
        self.people.poll(&mut self.cache);
        self.copy_paths(vec![p]);
    }

    /// Copy a selection: all its files at once.
    pub(super) fn copy_items(&mut self, items: Vec<MediaRef>) {
        self.copied = match &items[..] {
            [m] => Some(m.clone()),
            _ => None,
        };
        self.people.poll(&mut self.cache);
        self.copy_paths(items.into_iter().map(|m| m.path).collect());
    }

    fn copy_paths(&mut self, paths: Vec<PathBuf>) {
        let (tx, ctx) = (self.note_tx.clone(), self.ctx.clone());
        let data = self.data_dir.clone();
        let edits: Vec<_> = paths.into_iter().map(|p| (self.edits.get(&p), p)).collect();
        let working = Working::new(&self.ctx);
        std::thread::spawn(move || {
            let _working = working;
            let done = |msg: String| {
                let _ = tx.send(msg);
                ctx.request_repaint();
            };
            let n = edits.len();
            let mut out = Vec::new();
            for (e, p) in edits {
                if std::fs::metadata(&p).is_err() {
                    return done("Drive not detected".into());
                }
                // as it looks: an edited one goes as its edited copy
                out.push(match export::exported(&data, &p, &e, false) {
                    Ok(o) => o,
                    Err(_) => {
                        let _ = tx.send("Couldn't include the edits".to_string());
                        p
                    }
                });
            }
            // pixels too for a single still (pastes into editors and chats); huge ones only as a file
            let pixels = match &out[..] {
                [p] if !tv_video::is_video_path(p) => loader::decode_dynamic(p).ok().filter(|i| (i.width() as u64 * i.height() as u64) <= 40_000_000).map(|i| i.into_rgba8()),
                _ => None,
            };
            done(match crate::clip::copy(&out, pixels.as_ref()) {
                Ok(()) if n == 1 => "Copied".to_string(),
                Ok(()) => format!("Copied {}", tv_people::items(n as u32)),
                Err(e) => format!("Copy failed: {e}"),
            });
        });
    }

    pub(super) fn reveal(&self) {
        #[cfg(windows)]
        if let Some(p) = self.current() {
            use std::os::windows::process::CommandExt;
            let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", p.display())).spawn();
        }
    }

    pub(super) fn run(&mut self, a: Action) {
        if !matches!(a, Action::Loop) {
            self.menu.open = false;
        }
        if matches!(a, Action::Delete | Action::Copy) {
            if let Some(p) = self.current().cloned() {
                if self.is_missing(&p) {
                    self.toast("Drive not detected");
                    return;
                }
            }
        }
        match a {
            Action::Delete => {
                if self.current().is_some() {
                    self.confirm = true;
                }
            }
            Action::Copy => self.copy_current(),
            Action::Duplicate => self.duplicate(),
            Action::Info => {
                let open = self.info.target < 0.5;
                self.info.target = if open { 1.0 } else { 0.0 };
            }
            Action::AddPeople | Action::Lock => {
                let Some(path) = self.current().cloned() else { return };
                let Some(m) = self.gallery.items.iter().find(|m| m.path == path).cloned() else {
                    self.toast("This item isn't in the library");
                    return;
                };
                if matches!(a, Action::Lock) {
                    self.lock_items(vec![m]);
                } else {
                    let already: Vec<i64> = self.info_cache.get(&path).map(|i| i.people.iter().map(|x| x.0).collect()).unwrap_or_default();
                    self.open_picker(vec![m], None, already);
                }
            }
            Action::SaveFrame => self.save_frame(),
            Action::Overlays => {
                // (a video's player follows when it's next drawn)
                if let Some(p) = self.current().cloned().filter(|_| self.on_overlay()) {
                    self.loader.toggle_plain(&p);
                }
            }
            Action::Loop => {
                self.looping = !self.looping;
                if let Some(p) = self.video.as_mut() {
                    p.set_loop(self.looping);
                }
                let _ = std::fs::write(self.data_dir.join("loop"), if self.looping { "1" } else { "0" });
                self.toast(if self.looping { "Loop on" } else { "Loop off" });
            }
        }
    }

    pub(super) fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        self.fullscreen = on;
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(on));
    }

    /// Bar (and cursor) back, also wakes a playing video's controls.
    pub(super) fn show_chrome(&mut self) {
        self.chrome_on = true;
        self.b_hidden = false;
        self.hide_anchor = None;
        self.controls.poke(&self.ctx);
    }

    /// Hidden bar comes back when the mouse moves (a click alone doesn't).
    pub(super) fn unhide_on_move(&mut self, ctx: &egui::Context) {
        if self.mode != Mode::Viewer || (self.chrome_on && !self.b_hidden) || self.placing.is_some() {
            self.hide_anchor = None;
            return;
        }
        let Some(p) = ctx.input(|i| i.pointer.hover_pos()) else { return };
        match self.hide_anchor {
            None => self.hide_anchor = Some(p),
            Some(a) if a.distance(p) > 8.0 => self.show_chrome(),
            _ => {}
        }
        if self.b_hidden && self.current().is_some_and(|f| !tv_video::is_video_path(f)) {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        }
    }

    /// Touchscreen: two fingers drive the same pipeline as the touchpad
    /// (pinch + pan together, swipes, escaping), one combined move per frame.
    pub(super) fn touch_events(&mut self, ctx: &egui::Context) {
        let evs: Vec<(u64, egui::TouchPhase, Pos2)> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Touch { id, phase, pos, .. } => Some((id.0, *phase, *pos)),
                    _ => None,
                })
                .collect()
        });
        self.touch_anchor = None;
        if evs.is_empty() {
            return;
        }
        // (also while it opens: a pinch lands it and zooms from there)
        let active = self.mode == Mode::Viewer && self.hero.as_ref().is_none_or(|h| !h.closing) && !self.confirm;
        let was = self.touches.len() >= 2;
        for (id, ph, pos) in evs {
            match ph {
                egui::TouchPhase::Start | egui::TouchPhase::Move => {
                    self.touches.insert(id, pos);
                }
                egui::TouchPhase::End | egui::TouchPhase::Cancel => {
                    self.touches.remove(&id);
                }
            }
        }
        let now = Instant::now();
        let two = |t: &HashMap<u64, Pos2>| -> Option<(Pos2, f32)> {
            let mut v: Vec<&Pos2> = t.values().collect();
            if v.len() < 2 {
                return None;
            }
            v.sort_by(|a, b| a.x.total_cmp(&b.x));
            let (a, b) = (*v[0], *v[1]);
            Some((Pos2::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0), a.distance(b).max(1.0)))
        };
        let cur = two(&self.touches);
        match (was, cur) {
            (false, Some(c)) if active => {
                // a one-finger drag that became two fingers stops paging
                if self.slide_live == Some(Src::Drag) {
                    self.slide_live = None;
                    self.slide.target = 0.0;
                }
                self.touch_last = Some(c);
                self.touch_hist.clear();
                self.tp_events.push(TpEvent::Begin { pos: c.0 });
            }
            (true, Some(c)) => {
                if let Some((lc, ld)) = self.touch_last {
                    let d = c.0 - lc;
                    self.touch_anchor = Some(lc);
                    self.touch_hist.push((now, d));
                    self.tp_events.push(TpEvent::Pan { delta: d, scale: c.1 / ld });
                }
                self.touch_last = Some(c);
            }
            (true, None) => {
                self.touch_hist.retain(|(t, _)| now.duration_since(*t) < Duration::from_millis(300));
                let v = tv_touchpad::velocity(&self.touch_hist, now, Duration::from_millis(80));
                self.tp_events.push(TpEvent::Lift { velocity: v });
                self.tp_events.push(TpEvent::End);
                self.touch_last = None;
            }
            _ => {}
        }
    }

    pub(super) fn keys(&mut self, ctx: &egui::Context) {
        // Set Location has the keys (`take_input`)
        if self.placing.is_some() {
            return;
        }

        // a shortcut chip in Settings is waiting: the next key is its, and
        // nothing else hears it
        if let Some((cmd, slot)) = self.key_set {
            // (Some(None): a key that only comes as copy, cut or paste)
            let got = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Key { key, pressed: true, repeat: false, modifiers, .. } if !shortcuts::is_modifier(*key) => Some(Some(shortcuts::Chord::of(*key, *modifiers))),
                    // Ctrl+C arrives as Copy, not as a key
                    egui::Event::Copy => Some(Some(shortcuts::Chord { key: Key::C, ctrl: true, alt: false, shift: false })),
                    egui::Event::Cut | egui::Event::Paste(_) | egui::Event::PasteImage(_) => Some(None),
                    _ => None,
                })
            });
            match got {
                Some(Some(c)) if c.key == Key::Escape => self.key_set = None,
                Some(Some(c)) if !shortcuts::refused(c) => {
                    let lost = std::rc::Rc::make_mut(&mut self.binds).set(cmd, slot, c);
                    self.binds.save(&self.data_dir);
                    self.key_set = None;
                    if !lost.is_empty() {
                        self.toast(format!("{} removed from {}", c.label(), lost.join(" and ")));
                    }
                }
                Some(_) => self.toast("That key can't be used"),
                None => {}
            }
            return;
        }

        let pressed: Vec<(Key, egui::Modifiers)> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Key { key, pressed: true, modifiers, .. } => Some((*key, *modifiers)),
                    // Ctrl+C arrives as Copy, not as a key
                    egui::Event::Copy => Some((Key::C, egui::Modifiers { ctrl: true, command: true, ..Default::default() })),
                    _ => None,
                })
                .collect()
        });
        let viewer = self.mode == Mode::Viewer;
        // space on a video: a tap plays / pauses (on release), held it plays 2x
        let on_video = viewer && self.vid_path.is_some() && self.video.is_some() && !self.confirm && !self.settings_open && self.hero.is_none() && self.top_page().is_none();
        // editing a Live Photo or a GIF: a tap plays / pauses it too
        let on_live = viewer
            && !on_video
            && !self.confirm
            && self.edit.as_ref().is_some_and(|m| m.timed && m.ask.is_none() && self.live_still.as_ref() == Some(&m.path) && self.live_player.is_some());
        // a tap on a Live Photo plays it once, as its badge does
        let on_photo_live = viewer
            && !on_video
            && self.edit.is_none()
            && !self.confirm
            && !self.settings_open
            && self.sel_delete.is_none()
            && !self.picker.open
            && !self.meta.flyout_open()
            && !self.menu.open
            && self.hero.is_none()
            && self.top_page().is_none()
            && self.current().is_some_and(|p| self.motion.contains_key(p));
        let space: Vec<bool> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Key { key: Key::Space, pressed, repeat: false, .. } => Some(*pressed),
                    _ => None,
                })
                .collect()
        });
        // (held down it repeats: only the press itself counts)
        let mut space_down = space.contains(&true);
        for down in space {
            if down && on_photo_live {
                self.tap_live();
            }
            if down {
                self.space_at = (on_video || on_live).then(Instant::now);
            } else if self.space_at.take().is_some() {
                if self.fast.as_ref().is_some_and(|f| f.key) {
                    self.end_fast();
                } else if on_live || on_video && self.edit.is_some() {
                    self.edit_toggle_play();
                } else if let (true, Some(p)) = (on_video, self.video.as_mut()) {
                    p.toggle_pause();
                    // playing gets the controls out of the way, as a click does
                    if !p.state().paused {
                        self.controls.hide_now();
                    }
                }
            }
        }
        if let Some(t) = self.space_at {
            if !on_video && !on_live {
                self.space_at = None;
            } else if on_live {
                ctx.request_repaint_after(Duration::from_millis(20));
            } else if t.elapsed().as_secs_f32() >= tune::HOLD_PLAY {
                self.begin_fast(true);
            } else {
                ctx.request_repaint_after(Duration::from_millis(20));
            }
        }
        let mut loop_key = false;
        // typing in the search bar: the keys are its own
        let typing = self.picker.open || self.meta.flyout_open() || self.lock.typing() || (!viewer && self.tab == Tab::Gallery && self.search.focused);
        let binds = self.binds.clone();
        for (k, mods) in pressed {
            // where this press landed
            let here = if self.edit.is_some() {
                shortcuts::EDIT
            } else if !viewer {
                shortcuts::GRID
            } else if self.current().is_some_and(|p| tv_video::is_video_path(p)) {
                shortcuts::VIDEO
            } else if self.current().is_some_and(|p| crate::grid::is_gif(p)) {
                shortcuts::GIF
            } else {
                shortcuts::PHOTO
            };
            let is = |c: Cmd| binds.hit(c, k, mods, here);
            if is(Cmd::Copy) && viewer && !self.confirm && self.hero.is_none() && !self.meta.flyout_open() && (!typing || mods.command || mods.alt) {
                self.run(Action::Copy);
                continue;
            }
            // the next / previous tab (the search bar having the keys or not)
            if (is(Cmd::NextTab) || is(Cmd::PrevTab)) && (!typing || mods.command || mods.alt) {
                if self.may_step_tab(ctx) {
                    if let Some(id) = ctx.memory(|m| m.focused()) {
                        ctx.memory_mut(|m| m.surrender_focus(id));
                    }
                    self.search.focused = false;
                    self.tab_next = Some(step_tab(self.tab_next.unwrap_or(self.tab), is(Cmd::PrevTab)));
                    ctx.request_repaint();
                }
                continue;
            }
            // the scan question answers its own keys: Esc mustn't leave the page
            if self.scan_ask_key(k) {
                continue;
            }
            if typing {
                continue;
            }
            // a delete card is open: it answers Enter and Esc itself, and
            // nothing under it moves meanwhile
            if self.sel_delete.is_some() || self.dedupe_ask.is_some() {
                continue;
            }
            if viewer && is(Cmd::Duplicate) && !self.confirm && self.hero.is_none() && self.top_page().is_none() {
                self.duplicate();
                continue;
            }
            // editing takes the keys
            if viewer && !self.confirm && self.edit_key(k, mods) {
                continue;
            }
            if viewer && !self.confirm && self.hero.is_none() && self.top_page().is_none() {
                let timed = self.current().is_some_and(|p| tv_video::is_video_path(p) || crate::grid::is_gif(p));
                if is(Cmd::Edit) || timed && is(Cmd::Trim) {
                    self.enter_edit();
                    continue;
                }
                if timed && (is(Cmd::TrimStart) || is(Cmd::TrimEnd)) {
                    self.trim_here(is(Cmd::TrimStart));
                    continue;
                }
            }
            // a flyout over everything takes Esc itself (the people picker,
            // the health report, the PIN pad): the pages and grids under it
            // stay as they are
            if k == Key::Escape && (self.picker.open || self.meta.flyout_open() || self.health.open || self.lock.typing()) {
                continue;
            }
            if self.settings_open && !self.confirm && self.sel_delete.is_none() {
                if k == Key::Escape {
                    if self.dedupe_ask.is_some() {
                        self.dedupe_ask = None;
                    } else if self.ask_thumbs_del {
                        self.ask_thumbs_del = false;
                    } else if self.ask_remove_root.is_some() {
                        self.ask_remove_root = None;
                    } else if self.ai.ask_del.is_some() || self.ai.ask_data.is_some() {
                        self.ai.ask_del = None;
                        self.ai.ask_data = None;
                    } else if self.ai.confirm_delete.is_some() {
                        self.ai.confirm_delete = None;
                    } else if self.settings_page == settings::SET_HIDDEN && !self.hidden_covers.selected.is_empty() {
                        // picking in Hidden People: Esc stops picking first
                        self.hidden_covers.selected.clear();
                    } else if self.settings_page != settings::SET_MAIN {
                        self.settings_page = settings::settings_parent(self.settings_page);
                    } else {
                        self.settings_open = false;
                    }
                }
                continue;
            }
            // Esc ends a search (once nothing else above it wants Esc)
            if k == Key::Escape
                && !viewer
                && self.tab == Tab::Gallery
                && !self.search.text.is_empty()
                && self.top_page().is_none()
                && !self.gallery.grid.selecting
                && !self.settings_open
                && !self.confirm
            {
                self.clear_search();
                continue;
            }
            if is(Cmd::Search) && !viewer && self.tab == Tab::Gallery && self.top_page().is_none() {
                self.search.focus();
                continue;
            }
            // the selected items (or the viewer's) to the Locked Folder
            if is(Cmd::Lock) && !self.confirm && self.hero.is_none() && self.edit.is_none() {
                let in_locked = self.top_page().is_some_and(|i| matches!(self.pages[i].kind, pages::PageKind::Locked | pages::PageKind::Trash));
                if let Some(g) = self.sel_grid() {
                    let items = g.selected_items();
                    if !in_locked && !items.is_empty() {
                        g.exit_selection();
                        self.lock_items(items);
                    }
                    continue;
                }
                if viewer && !in_locked {
                    self.run(Action::Lock);
                }
                continue;
            }
            // the grid on screen: scrolling it, and selecting all of it
            let (up, down) = (is(Cmd::ScrollUp), is(Cmd::ScrollDown));
            if (up || down || is(Cmd::SelectAll)) && !viewer && !self.confirm && self.hero.is_none() && !self.overlay_open() && !self.menu.open {
                if let Some(g) = self.key_grid() {
                    if up {
                        g.key_scroll(-1.0);
                    } else if down {
                        g.key_scroll(1.0);
                    } else {
                        g.select_all();
                    }
                    continue;
                }
            }
            // a grid in selection mode: Esc leaves it, Delete and Rotate act on the selection
            let (esc, del) = (k == Key::Escape && !mods.command, is(Cmd::Delete));
            if !self.confirm && self.hero.is_none() && self.sel_delete.is_none() && (esc || del || is(Cmd::Rotate)) {
                if let Some(g) = self.sel_grid() {
                    if esc {
                        g.exit_selection();
                    } else {
                        g.request(del);
                    }
                    continue;
                }
            }
            // a page on the layer being shown takes Esc; over the viewer it takes the keys
            if let Some(i) = self.top_page().filter(|_| !self.confirm && self.hero.is_none()) {
                if k == Key::Escape {
                    self.pages[i].sheet.close();
                    continue;
                }
                if viewer && !is(Cmd::Fullscreen) {
                    continue;
                }
            }
            if self.confirm {
                match k {
                    Key::Enter | Key::Y => self.delete(),
                    Key::Escape | Key::N => self.confirm = false,
                    _ => {}
                }
                continue;
            }
            // playback keys while a video is current; plain arrows still navigate
            if let (true, Some(_), Some(p)) = (viewer, self.vid_path.as_ref(), self.video.as_mut()) {
                let handled = match k {
                    // (space is handled on release above)
                    Key::Space => true,
                    _ if is(Cmd::Play) => {
                        p.toggle_pause();
                        true
                    }
                    _ if is(Cmd::Back10) => {
                        p.seek_relative(-10.0);
                        true
                    }
                    _ if is(Cmd::Loop) => {
                        loop_key = true;
                        true
                    }
                    _ if is(Cmd::Back5) => {
                        p.seek_relative(-5.0);
                        true
                    }
                    _ if is(Cmd::Forward5) => {
                        p.seek_relative(5.0);
                        true
                    }
                    _ if is(Cmd::FrameBack) => {
                        p.frame_step(false);
                        true
                    }
                    _ if is(Cmd::FrameNext) => {
                        p.frame_step(true);
                        true
                    }
                    _ if is(Cmd::Mute) => {
                        let m = p.state().muted;
                        p.set_muted(!m);
                        true
                    }
                    _ if is(Cmd::VolumeUp) => {
                        let v = p.state().volume;
                        p.set_volume(v + 5.0);
                        true
                    }
                    _ if is(Cmd::VolumeDown) => {
                        let v = p.state().volume;
                        p.set_volume(v - 5.0);
                        true
                    }
                    _ => false,
                };
                if handled {
                    // (Space leaves the controls to the release)
                    if k != Key::Space {
                        self.controls.poke(ctx);
                    }
                    continue;
                }
            }
            match k {
                _ if is(Cmd::Redo) => self.redo_last(),
                _ if is(Cmd::Undo) => self.undo_last(),
                Key::Escape if self.menu.open => self.menu.open = false,
                // editing its people: that ends first
                Key::Escape if viewer && self.info_edit.is_some() => self.info_edit = None,
                Key::Escape if viewer && (self.info.target > 0.5 || self.info_live.is_some()) => {
                    self.info_live = None;
                    self.info.target = 0.0;
                }
                _ if viewer && is(Cmd::Info) => self.run(Action::Info),
                _ if is(Cmd::Sidebar) => {
                    if self.mode == Mode::Library {
                        self.sidebar_open = !self.sidebar_open;
                    }
                }
                _ if is(Cmd::Fullscreen) || viewer && is(Cmd::ViewFull) => {
                    let on = !self.fullscreen;
                    self.set_fullscreen(ctx, on);
                }
                Key::Escape if self.fullscreen => self.set_fullscreen(ctx, false),
                Key::Escape if viewer && self.view.scale.is_some() => self.view = View::default(),
                Key::Escape if viewer && self.can_escape() => self.close_viewer(),
                // opened from Explorer, at fit: Esc closes the window
                Key::Escape if viewer && self.view.scale.is_none() => ctx.send_viewport_cmd(ViewportCommand::Close),
                _ if viewer && is(Cmd::Hide) => {
                    self.toggle_ui(ctx);
                }
                // Up / Down: the info card in and out; Down also leaves zoom,
                // then the viewer
                _ if (is(Cmd::InfoUp) || is(Cmd::InfoDown))
                    && viewer && self.edit.is_none() && !self.menu.open && !self.health.open && !self.confirm && self.hero.is_none() =>
                {
                    let up = self.info.target > 0.5 || self.info_live.is_some();
                    if is(Cmd::InfoUp) {
                        if !up {
                            self.run(Action::Info);
                        }
                    } else if up {
                        self.info_edit = None;
                        self.info_live = None;
                        self.info.target = 0.0;
                    } else if self.view.scale.is_some() {
                        self.view = View::default();
                    } else if self.can_escape() {
                        self.close_viewer();
                    }
                }
                // a Live Photo's Space plays it (above)
                Key::Space if viewer && self.current().is_some_and(|p| self.motion.contains_key(p)) => {}
                // on a photo or GIF it hides the bars, as B does (always this key)
                Key::Space if viewer => {
                    if std::mem::take(&mut space_down) && mods.is_none() && self.current().is_some_and(|p| !tv_video::is_video_path(p)) {
                        self.toggle_ui(ctx);
                    }
                }
                _ if viewer && is(Cmd::Next) => self.go(1),
                _ if viewer && is(Cmd::Prev) => self.go(-1),
                _ if viewer && is(Cmd::First) => self.set_idx(0, false),
                _ if viewer && is(Cmd::Last) => self.set_idx(self.files.len().saturating_sub(1), false),
                _ if viewer && is(Cmd::RotateBack) => self.rotate_edit(-1),
                _ if viewer && is(Cmd::Rotate) => self.rotate_edit(1),
                _ if viewer && is(Cmd::Flip) => self.flip_edit(),
                _ if viewer && is(Cmd::Overlays) => self.run(Action::Overlays),
                _ if viewer && is(Cmd::Delete) => self.run(Action::Delete),
                _ if viewer && is(Cmd::Fit) => self.view = View::default(),
                _ if viewer && is(Cmd::Actual) => self.view = View { scale: Some(1.0), pan: Vec2::ZERO },
                _ => {}
            }
            }
        if loop_key {
            self.run(Action::Loop);
        }
    }

    /// The viewer's bars and buttons: gone, or back.
    fn toggle_ui(&mut self, ctx: &egui::Context) {
        if self.b_hidden || !self.chrome_on {
            self.show_chrome();
        } else {
            self.chrome_on = false;
            self.b_hidden = true;
            self.hide_anchor = ctx.pointer_latest_pos();
        }
    }

    /// The sidebar is there to switch tabs and nothing is up over it.
    fn may_step_tab(&self, ctx: &egui::Context) -> bool {
        self.mode == Mode::Library
            && self.sidebar_open
            && !self.overlay_open()
            && !self.health.open
            && !self.confirm
            && self.sel_delete.is_none()
            && self.dedupe_ask.is_none()
            && self.hero.is_none()
            && ![&self.menu, &self.people_menu, &self.person_menu, &self.sel_menu].iter().any(|m| m.up(ctx))
    }
}

/// The tab after `t` in the sidebar (before it when `back`), wrapping.
fn step_tab(t: Tab, back: bool) -> Tab {
    const ORDER: [Tab; 3] = [Tab::Gallery, Tab::People, Tab::Map];
    let i = ORDER.iter().position(|o| *o == t).unwrap_or(0);
    ORDER[(i + if back { ORDER.len() - 1 } else { 1 }) % ORDER.len()]
}

#[cfg(test)]
mod tab_tests {
    use super::*;

    #[test]
    fn steps_in_sidebar_order_and_wraps() {
        assert!(step_tab(Tab::Gallery, false) == Tab::People);
        assert!(step_tab(Tab::People, false) == Tab::Map);
        assert!(step_tab(Tab::Map, false) == Tab::Gallery);
        assert!(step_tab(Tab::Gallery, true) == Tab::Map);
        assert!(step_tab(Tab::Map, true) == Tab::People);
        assert!(step_tab(Tab::People, true) == Tab::Gallery);
    }
}

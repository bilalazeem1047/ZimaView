//! Undo and redo (Ctrl+Z, Ctrl+Shift+Z / Ctrl+Y, the toast's Undo): the last
//! 50 changes, in memory only.
//!
//! A change that is still being made holds its place with an empty step
//! (`reserve`, then `fill` or `drop_step`): Ctrl+Z waits for it. Taking a
//! step back that needs a worker answers `Replay::Later`, and the worker's
//! end calls `finish_replay`. While a step is taken back or done again the
//! functions it reuses record nothing (`push_undo` does nothing).

use super::*;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tv_ai::store;
use tv_people::MediaRef;

const STEPS: usize = 50;
/// Old bytes kept for undoing metadata edits, over all steps.
pub(super) const UNDO_BYTES: usize = 256 << 20;

/// One change. `u`: None while it is still being made.
pub(super) struct Step {
    pub id: u64,
    /// Its toast's time (the toast's Undo takes back this one).
    pub at: Instant,
    pub u: Option<Undo>,
}

/// What a worker leaves to be done on the window's thread.
pub(super) type Later = Box<dyn FnOnce(&mut App) + Send>;

/// Ctrl+Z / Ctrl+Shift+Z not carried out yet. `at`: that toast's step.
#[derive(Clone, Copy)]
struct Want {
    redo: bool,
    at: Option<Instant>,
}

pub(super) struct History {
    pub undo: Vec<Step>,
    pub redo: Vec<Step>,
    next: u64,
    /// The step being taken back (false) or done again (true) right now.
    replaying: Option<(u64, bool)>,
    /// One being taken back or done again on a worker (and what it was, and
    /// `next` then: steps from there on are newer than it).
    running: Option<(u64, bool, String, u64)>,
    wanted: VecDeque<Want>,
    /// Library writes a step waits on: the step goes if its write fails.
    jobs: HashMap<u64, u64>,
    /// `clear` came while a step was on a worker: it isn't kept when done.
    forget_running: bool,
    tx: Sender<Later>,
    rx: Receiver<Later>,
}

impl History {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        History { undo: Vec::new(), redo: Vec::new(), next: 1, replaying: None, running: None, wanted: VecDeque::new(), jobs: HashMap::new(), forget_running: false, tx, rx }
    }

    /// Forgets every step (what they name has moved). One being replayed
    /// still finishes.
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.wanted.clear();
        self.jobs.clear();
        self.forget_running = self.running.is_some();
    }

    pub fn replaying(&self) -> bool {
        self.replaying.is_some()
    }

    fn add(&mut self, id: u64, at: Instant, u: Option<Undo>) {
        self.undo.push(Step { id, at, u });
        if self.undo.len() > STEPS {
            self.undo.remove(0);
        }
        self.trim();
    }

    /// Over the memory cap, the oldest metadata steps go.
    fn trim(&mut self) {
        let size = |s: &Step| match &s.u {
            Some(Undo::Meta { way, .. }) => way.size(),
            _ => 0,
        };
        while self.undo.iter().chain(&self.redo).map(size).sum::<usize>() > UNDO_BYTES {
            let Some(id) = self.undo.iter().chain(&self.redo).filter(|s| size(s) > 0).map(|s| s.id).min() else { break };
            self.undo.retain(|s| s.id != id);
            self.redo.retain(|s| s.id != id);
        }
    }

    /// A new step: what was taken back can't be done again any more.
    fn push(&mut self, u: Option<Undo>, at: Instant) -> Option<u64> {
        if self.replaying() {
            return None;
        }
        let id = self.next;
        self.next += 1;
        self.redo.clear();
        self.add(id, at, u);
        Some(id)
    }

    /// The place of a change that is still being made. While a step is done
    /// again, it is that step's own.
    pub fn reserve(&mut self) -> u64 {
        match self.replaying {
            Some((id, _)) => {
                self.add(id, Instant::now(), None);
                id
            }
            None => self.push(None, Instant::now()).unwrap_or(0),
        }
    }

    /// The change is made: how to take it back.
    pub(super) fn fill(&mut self, id: u64, u: Undo, at: Instant) -> bool {
        match self.undo.iter_mut().chain(self.redo.iter_mut()).find(|s| s.id == id) {
            Some(s) => {
                s.u = Some(u);
                s.at = at;
                self.trim();
                self.undo.iter().chain(&self.redo).any(|s| s.id == id)
            }
            None => false,
        }
    }

    /// Nothing was changed after all (or it can't be taken back).
    pub fn drop_step(&mut self, id: u64) {
        // (whoever pressed Ctrl+Z was waiting for this one, not the one below)
        if self.undo.iter().chain(self.redo.iter()).any(|s| s.id == id && s.u.is_none()) {
            self.wanted.clear();
        }
        self.undo.retain(|s| s.id != id);
        self.redo.retain(|s| s.id != id);
    }

    /// The library write `job` belongs to the step just recorded (or the one
    /// being replayed): a failed write drops it.
    pub fn link_write(&mut self, job: u64) {
        if let Some(id) = self.replaying.map(|r| r.0).or_else(|| self.undo.last().map(|s| s.id)) {
            self.jobs.insert(job, id);
        }
    }

    pub fn written(&mut self, job: u64, ok: bool) {
        if let Some(id) = self.jobs.remove(&job) {
            if !ok {
                self.drop_step(id);
            }
        }
    }

    /// A turn of `p` couldn't be written: its latest step goes.
    pub fn forget_rotation(&mut self, p: &Path) {
        let is = |s: &Step| matches!(&s.u, Some(Undo::Rotate { path, .. }) if path == p);
        if let Some(i) = self.redo.iter().rposition(is) {
            self.redo.remove(i);
        } else if let Some(i) = self.undo.iter().rposition(is) {
            self.undo.remove(i);
        }
    }
}

// ---------------------------------------------------------------- the kinds that need more than a path

/// People put on items or taken off them, and faces named with that.
#[derive(Clone)]
pub(super) struct PeopleStep {
    pub label: String,
    pub changes: Vec<tv_core::db::PeopleChange>,
    /// What open person pages gained (true) or lost: (name, gained, items).
    pub pages: Vec<(String, bool, Vec<MediaRef>)>,
    /// How the library rows were before (filled by the write itself).
    pub notes: Arc<Mutex<Vec<tv_core::db::PeopleNote>>>,
    pub faces: Option<FaceStep>,
}

#[derive(Clone)]
pub(super) struct FaceStep {
    pub op: FaceOp,
    /// The touched rows of ai.db as they were (filled by the write itself).
    pub before: Arc<Mutex<Vec<store::FaceState>>>,
}

#[derive(Clone)]
pub(super) enum FaceOp {
    /// These faces are `name`; those in `not_them` aren't that person.
    Named { ids: Vec<i64>, name: String, not_them: Vec<(i64, String)> },
    /// Face `new` is guessed as `name` instead of face `old`.
    Swap { old: i64, new: i64, name: String },
}

impl FaceStep {
    pub fn new(op: FaceOp) -> Self {
        FaceStep { op, before: Default::default() }
    }

    fn ids(&self) -> Vec<i64> {
        match &self.op {
            FaceOp::Named { ids, not_them, .. } => ids.iter().copied().chain(not_them.iter().map(|x| x.0)).collect(),
            FaceOp::Swap { old, new, .. } => vec![*old, *new],
        }
    }

    /// Writes it to ai.db (on a worker), or takes it back.
    pub fn run(&self, data: &Path, undo: bool) -> anyhow::Result<()> {
        let c = store::open(data)?;
        if undo {
            store::restore_faces(&c, &self.before.lock().unwrap_or_else(|e| e.into_inner()))?;
        } else {
            *self.before.lock().unwrap_or_else(|e| e.into_inner()) = store::face_states(&c, &self.ids())?;
        }
        match &self.op {
            FaceOp::Named { ids, name, not_them } => {
                if !undo {
                    for id in ids {
                        store::set_face_name(&c, *id, Some(name))?;
                    }
                    for (id, n) in not_them {
                        store::reject_guess(&c, *id, n)?;
                    }
                }
                // more (or fewer) samples of them: the rest are guessed again
                store::set_guesses(&c, &tv_ai::people::label(&store::all_faces(&c)?))?;
            }
            FaceOp::Swap { old, new, name } => {
                if !undo {
                    store::reject_guess(&c, *old, name)?;
                    store::set_guess(&c, *new, name)?;
                }
            }
        }
        Ok(())
    }
}

/// A cover picked for a person, and what it replaced.
#[derive(Clone)]
pub(super) struct CoverStep {
    pub person: i64,
    pub ident: String,
    pub before: tv_people::CoverChoice,
    /// The cover's face kept before (filled when a new one is written).
    pub pin: super::ai::PinBefore,
}

/// How taking a step back (or doing it again) went.
pub(super) enum Replay {
    /// Done: the step for the other list.
    Done(Undo),
    /// On a worker: `finish_replay` says how it went.
    Later,
    /// Done, and not to be done again.
    Gone,
    /// Why not; the step is dropped.
    Failed(String),
}

/// The end of a worker's replay, on the window's thread.
pub(super) type Then = Box<dyn FnOnce(&mut App) -> Undo + Send>;

/// Files back from the Recycle Bin, with their library rows.
fn restore_files(db: &Path, gone: &[PathBuf], snap: &[tv_core::db::RowSnap]) -> Result<(), String> {
    ops::restore(gone).map_err(|e| format!("Couldn't undo: {e}"))?;
    if !snap.is_empty() && db.exists() {
        let c = tv_core::db::open(db).map_err(|e| e.to_string())?;
        for s in snap {
            tv_core::db::restore(&c, s).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Files to the Recycle Bin again: their library rows as they were.
fn recycle_files(db: &Path, files: &[PathBuf]) -> Result<Vec<tv_core::db::RowSnap>, String> {
    let conn = db.exists().then(|| tv_core::db::open(db).ok()).flatten();
    let mut snap = Vec::new();
    if let Some(c) = &conn {
        for f in files {
            snap.extend(tv_core::db::snapshot(c, f).ok().flatten());
        }
    }
    trash::delete_all(files).map_err(|e| e.to_string())?;
    if let Some(c) = &conn {
        for f in files {
            let _ = tv_core::db::sync_file(c, f);
        }
    }
    Ok(snap)
}

/// Putting items in plain view asks for the PIN.
fn needs_pin(u: &Undo, redo: bool) -> bool {
    matches!(u, Undo::Lock { on, .. } if *on != redo)
}

impl App {
    /// A change with no toast of its own.
    pub(super) fn push_undo(&mut self, u: Undo) {
        self.history.push(Some(u), Instant::now());
    }

    /// A toast with an Undo button for `u`.
    pub(super) fn toast_undo(&mut self, msg: impl Into<String>, u: Undo) {
        let now = Instant::now();
        self.toast = Some((msg.into(), now));
        self.history.push(Some(u), now);
    }

    /// The change reserved as `id` is made: its toast, with Undo.
    pub(super) fn toast_filled(&mut self, id: u64, msg: impl Into<String>, u: Undo) {
        let now = Instant::now();
        self.toast = Some((msg.into(), now));
        self.history.fill(id, u, now);
    }

    /// `work` on its own thread, then what it returns on this one.
    pub(super) fn later(&self, work: impl FnOnce() -> Later + Send + 'static) {
        let (tx, ctx) = (self.history.tx.clone(), self.ctx.clone());
        let working = Working::new(&self.ctx);
        std::thread::spawn(move || {
            let _working = working;
            let _ = tx.send(work());
            ctx.request_repaint();
        });
    }

    pub(super) fn replay_later(&self, work: impl FnOnce() -> Result<Then, String> + Send + 'static) -> Replay {
        self.later(move || {
            let r = work();
            Box::new(move |app: &mut App| {
                let r = r.map(|then| then(app));
                app.finish_replay(r);
            })
        });
        Replay::Later
    }

    /// Ctrl+Z.
    pub(super) fn undo_last(&mut self) {
        self.want(false, None);
    }

    /// Ctrl+Shift+Z / Ctrl+Y: what the last undo took back, done again.
    pub(super) fn redo_last(&mut self) {
        self.want(true, None);
    }

    /// The toast's Undo: its own step.
    pub(super) fn undo_toast(&mut self, at: Instant) {
        self.want(false, Some(at));
    }

    fn want(&mut self, redo: bool, at: Option<Instant>) {
        // (the PIN pad is up for one already)
        if self.lock.typing() {
            return;
        }
        self.history.wanted.push_back(Want { redo, at });
        self.run_wanted();
    }

    /// Every frame: workers' ends, then what was waiting for them.
    pub(super) fn pump_history(&mut self) {
        while let Ok(f) = self.history.rx.try_recv() {
            f(self);
        }
        self.run_wanted();
    }

    /// Nothing else is writing what this step would.
    fn step_ready(&self, u: &Undo) -> bool {
        let faces_idle = self.face_named_rx.is_none() && self.ai.auto_rx.is_none() && self.ai.auto_undo_rx.is_none();
        match u {
            Undo::AutoAdd { .. } => faces_idle,
            Undo::People(s) => s.faces.is_none() || faces_idle,
            Undo::Cover(_) => !self.ai.finding_cover(),
            _ => true,
        }
    }

    fn run_wanted(&mut self) {
        while self.history.running.is_none() && !self.lock.typing() {
            let Some(&Want { redo, at }) = self.history.wanted.front() else { return };
            let stack = if redo { &self.history.redo } else { &self.history.undo };
            let step = match at {
                Some(t) => stack.iter().rev().find(|s| s.at == t),
                None => stack.last(),
            };
            let Some(step) = step else {
                self.history.wanted.pop_front();
                if at.is_none() {
                    self.toast(if redo { "Nothing to redo" } else { "Nothing to undo" });
                }
                continue;
            };
            // still being made (or written): its end wakes us
            let Some(u) = step.u.as_ref().filter(|u| self.step_ready(u)) else { return };
            let (id, pin) = (step.id, needs_pin(u, redo));
            self.history.wanted.pop_front();
            // (a Lock's own toast takes it back without asking)
            if pin && !(at.is_some() && !redo) {
                self.ask_pin_for_step(id, redo);
                return;
            }
            self.replay_step(id, redo);
        }
    }

    /// Take step `id` back (or do it again) now.
    pub(super) fn replay_step(&mut self, id: u64, redo: bool) {
        let stack = if redo { &mut self.history.redo } else { &mut self.history.undo };
        let Some(i) = stack.iter().position(|s| s.id == id) else { return };
        let Some(u) = stack.remove(i).u else { return };
        let label = u.label();
        self.toast = None;
        self.history.replaying = Some((id, redo));
        let r = self.replay(u, redo);
        self.history.replaying = None;
        // (done again by something that records itself once it's made)
        if redo && self.history.undo.iter().any(|s| s.id == id) {
            return;
        }
        self.history.running = Some((id, redo, label, self.history.next));
        match r {
            Replay::Later => {}
            Replay::Done(u) => self.finish_replay(Ok(u)),
            Replay::Gone => {
                let label = self.history.running.take().map(|r| r.2).unwrap_or_default();
                self.toast(format!("Undo: {label}"));
            }
            Replay::Failed(why) => self.finish_replay(Err(why)),
        }
    }

    /// The step being replayed is done: it moves to the other list. Or it
    /// failed: it says why and is gone.
    pub(super) fn finish_replay(&mut self, r: Result<Undo, String>) {
        let Some((id, redo, label, since)) = self.history.running.take() else { return };
        if std::mem::take(&mut self.history.forget_running) && r.is_ok() {
            return;
        }
        match r {
            Ok(u) => {
                let now = Instant::now();
                // (a change made while a worker had it is newer: it stays on
                // top, and what was taken back can't be done again after it)
                let newer = self.history.undo.iter().position(|s| s.id >= since);
                if redo {
                    self.history.add(id, now, Some(u));
                    let added = self.history.undo.last().is_some_and(|s| s.id == id);
                    if let Some(i) = newer.filter(|_| added) {
                        if let Some(step) = self.history.undo.pop() {
                            self.history.undo.insert(i.min(self.history.undo.len()), step);
                        }
                    }
                    self.toast = Some((format!("Redo: {label}"), now));
                } else {
                    if self.history.next == since {
                        self.history.redo.push(Step { id, at: now, u: Some(u) });
                    }
                    self.toast(format!("Undo: {label}"));
                }
            }
            Err(why) => {
                self.history.wanted.clear();
                self.toast(why);
            }
        }
    }

    fn replay(&mut self, u: Undo, redo: bool) -> Replay {
        match u {
            Undo::AutoAdd { batch } => {
                if !redo {
                    self.undo_auto_add(batch);
                }
                Replay::Gone
            }
            Undo::Edit { path, before, after } => {
                self.set_edit(&path, if redo { after } else { before });
                Replay::Done(Undo::Edit { path, before, after })
            }
            Undo::Mute { path, muted } => {
                if self.vid_path.as_ref() != Some(&path) || self.video.is_none() {
                    return Replay::Failed("That video isn't open".into());
                }
                self.set_viewer_muted(&path, muted == redo);
                Replay::Done(Undo::Mute { path, muted })
            }
            Undo::RotateMany { edits } => {
                for (p, before, after) in &edits {
                    self.set_edit(p, if redo { *after } else { *before });
                }
                Replay::Done(Undo::RotateMany { edits })
            }
            Undo::Rotate { path, d } => {
                if std::fs::metadata(&path).is_err() {
                    return Replay::Failed("Drive not detected".into());
                }
                let turn = if redo { d } else { -d };
                if self.mode == Mode::Viewer && self.current() == Some(&path) {
                    self.rotate(turn);
                } else {
                    if !tv_video::is_video_path(&path) {
                        self.loader.add_turn(&path, turn);
                    }
                    self.queue_rotation(path.clone(), turn);
                }
                Replay::Done(Undo::Rotate { path, d })
            }
            Undo::Delete { gone, idx, lib, key, snap } => {
                let Some(p) = gone.first().cloned() else { return Replay::Gone };
                let db = self.data_dir.join("library.db");
                if redo {
                    if self.mode == Mode::Viewer && self.current() == Some(&p) {
                        // (its step and toast come when the worker is done)
                        self.recycle_current();
                        return Replay::Done(Undo::Delete { gone, idx, lib, key, snap });
                    }
                    return self.replay_later(move || {
                        let snap = recycle_files(&db, &gone).map_err(|e| format!("Delete failed: {e}"))?;
                        Ok(Box::new(move |app: &mut App| {
                            app.file_changed(&p);
                            let _ = app.lib_tx.send(());
                            app.refresh_trash();
                            Undo::Delete { gone, idx, lib, key, snap }
                        }) as Then)
                    });
                }
                self.toast("Restoring\u{2026}");
                self.replay_later(move || {
                    restore_files(&db, &gone, &snap)?;
                    Ok(Box::new(move |app: &mut App| {
                        for g in &gone {
                            app.missing.remove(g);
                        }
                        let _ = app.lib_tx.send(());
                        app.put_back(Spot { path: p, idx, lib: lib.clone(), key: key.clone() });
                        app.refresh_trash();
                        Undo::Delete { gone, idx, lib, key, snap }
                    }) as Then)
                })
            }
            Undo::DeleteMany { gone, snap, n } => {
                let db = self.data_dir.join("library.db");
                if !redo {
                    self.toast("Restoring\u{2026}");
                }
                self.replay_later(move || {
                    let snap = if redo {
                        recycle_files(&db, &gone).map_err(|e| format!("Delete failed: {e}"))?
                    } else {
                        restore_files(&db, &gone, &snap)?;
                        snap
                    };
                    Ok(Box::new(move |app: &mut App| {
                        for g in &gone {
                            if redo {
                                app.file_changed(g);
                            } else {
                                app.missing.remove(g);
                            }
                        }
                        // what comes back grows into place
                        app.gallery.grid.morph_next = true;
                        let _ = app.lib_tx.send(());
                        app.refresh_trash();
                        Undo::DeleteMany { gone, snap, n }
                    }) as Then)
                })
            }
            Undo::Bin { ids, items, on, spot } => {
                if redo {
                    let in_view = spot.as_ref().is_some_and(|s| self.mode == Mode::Viewer && self.current() == Some(&s.path));
                    if on && in_view {
                        self.trash_current();
                    } else {
                        self.bin(ids.clone(), items.clone(), on, None);
                    }
                } else {
                    // (a trashed viewer item comes back into the viewer)
                    let back = spot.clone().filter(|_| on);
                    self.bin(ids.clone(), items.clone(), !on, None);
                    if let Some(s) = back {
                        self.put_back(s);
                    }
                }
                Replay::Done(Undo::Bin { ids, items, on, spot })
            }
            Undo::Lock { items, on, spot } => {
                self.set_locked(&items, on == redo);
                if !redo && on {
                    if let Some(s) = spot.clone() {
                        self.put_back(s);
                    }
                }
                Replay::Done(Undo::Lock { items, on, spot })
            }
            Undo::People(s) => {
                self.replay_people(&s, redo);
                Replay::Done(Undo::People(s))
            }
            Undo::Cover(s) => self.replay_cover(s, redo),
            Undo::Hide { ids } => {
                for id in &ids {
                    if redo {
                        self.people.hide(*id);
                    } else {
                        self.people.unhide(*id);
                    }
                }
                if redo {
                    self.close_person_pages(&ids);
                }
                Replay::Done(Undo::Hide { ids })
            }
            Undo::Made { what, made, gone, snap } => self.replay_made(what, made, gone, snap, redo),
            Undo::Kept { kind, items, added } => self.replay_kept(kind, items, added, redo),
            Undo::Jsons { items, files } => self.replay_jsons(items, files, redo),
            Undo::Dedupe { done } => {
                self.replay_dedupe(done.clone(), redo);
                Replay::Done(Undo::Dedupe { done })
            }
            Undo::Meta { ids, edit, way } => {
                self.replay_meta(ids, edit, way, redo);
                Replay::Later
            }
        }
    }

    fn replay_people(&mut self, s: &PeopleStep, redo: bool) {
        if !s.changes.is_empty() {
            let (changes, notes) = (s.changes.clone(), s.notes.clone());
            let job = self.writer.send(Box::new(move |c| {
                let mut notes = notes.lock().unwrap_or_else(|e| e.into_inner());
                if redo {
                    *notes = tv_core::db::change_people(c, &changes)?;
                } else {
                    tv_core::db::undo_people(c, &notes)?;
                }
                Ok(())
            }));
            let mut paths: Vec<PathBuf> = s.pages.iter().flat_map(|p| p.2.iter().map(|m| m.path.clone())).collect();
            paths.sort();
            paths.dedup();
            self.after_write.insert(job, AfterWrite::People { paths });
            self.history.link_write(job);
        }
        for (name, gained, items) in &s.pages {
            let (add, remove) = if *gained == redo { (Some(name.as_str()), None) } else { (None, Some(name.as_str())) };
            self.people_pages(items, add, remove);
        }
        if let Some(f) = &s.faces {
            // (not named again on their own right after)
            self.ai.skip_auto = true;
            self.face_review.quiet = true;
            self.run_faces(f.clone(), !redo);
        }
    }

    /// A face step on its worker; faces are read again once it's done.
    pub(super) fn run_faces(&mut self, f: FaceStep, undo: bool) {
        let (data, ctx) = (self.data_dir.clone(), self.ctx.clone());
        let (tx, rx) = channel();
        let note = self.note_tx.clone();
        std::thread::spawn(move || {
            crate::app::background_thread();
            if let Err(e) = f.run(&data, undo) {
                let _ = note.send(format!("Couldn't change faces: {e}"));
            }
            let _ = tx.send(());
            ctx.request_repaint();
        });
        self.face_named_rx = Some(rx);
    }

    fn replay_cover(&mut self, s: CoverStep, redo: bool) -> Replay {
        if redo {
            self.people.set_cover(s.person, &s.ident);
            self.find_cover_face(s.person, Some(s.pin.clone()));
            let cover = self.people.cover_choice(s.person).and_then(|c| c.media);
            self.set_page_cover(s.person, cover);
            return Replay::Done(Undo::Cover(s));
        }
        let data = self.data_dir.clone();
        self.replay_later(move || {
            super::ai::restore_cover_pin(&data, &s.pin).map_err(|e| format!("Couldn't undo: {e}"))?;
            Ok(Box::new(move |app: &mut App| {
                app.people.restore_cover(s.person, &s.before);
                app.set_page_cover(s.person, s.before.media.clone());
                app.load_faces();
                // (the earlier cover may be in a folder hidden since)
                if !app.hidden_seen.ids.is_empty() {
                    let ctx = app.ctx.clone();
                    app.people.reload(&ctx);
                }
                Undo::Cover(s)
            }) as Then)
        })
    }

    fn replay_made(&mut self, what: &'static str, made: Vec<(PathBuf, PathBuf)>, gone: Vec<PathBuf>, snap: Vec<tv_core::db::RowSnap>, redo: bool) -> Replay {
        let db = self.data_dir.join("library.db");
        if redo {
            return self.replay_later(move || {
                restore_files(&db, &gone, &snap)?;
                Ok(Box::new(move |app: &mut App| {
                    for (src, new) in &made {
                        app.missing.remove(new);
                        if app.mode == Mode::Viewer {
                            app.insert_after(src, new.clone());
                        }
                    }
                    app.gallery.grid.morph_next = true;
                    let _ = app.lib_tx.send(());
                    Undo::Made { what, made, gone: Vec::new(), snap: Vec::new() }
                }) as Then)
            });
        }
        // they leave the viewer first (and whatever plays one lets go)
        for (_, new) in &made {
            self.drop_from_strip(new);
        }
        self.replay_later(move || {
            let mut gone = Vec::new();
            let mut snap = Vec::new();
            let mut why = "Already deleted".to_string();
            for (_, new) in made.iter().filter(|m| m.1.exists()) {
                let mut files = vec![new.clone()];
                files.extend(tv_core::files::companions(new));
                match recycle_files(&db, &files) {
                    Ok(s) => {
                        gone.extend(files);
                        snap.extend(s);
                    }
                    Err(e) => why = e,
                }
            }
            if gone.is_empty() {
                return Err(format!("Couldn't undo: {why}"));
            }
            Ok(Box::new(move |app: &mut App| {
                for g in &gone {
                    app.file_changed(g);
                }
                let _ = app.lib_tx.send(());
                app.refresh_trash();
                let made = made.into_iter().filter(|m| gone.contains(&m.1)).collect();
                Undo::Made { what, made, gone, snap }
            }) as Then)
        })
    }
}

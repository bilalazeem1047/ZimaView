//! Edit Metadata: a new date (or place) written into the owner's files, their
//! .json and the library, and the date flyout. Files are written only when the
//! owner saves such an edit.

use super::*;
use anyhow::Context as _;
use rusqlite::OptionalExtension as _;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::SystemTime;
use tv_core::meta_edit::{self, Change, Embed, When};
use super::pages::PageKind;
use tv_people::MediaRef;

/// Held while files are written in place (also by the rotation thread), so
/// two writers never work on one file.
pub(super) static FILE_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The window has to go now: an edit stops before its next item, and nothing
/// queued starts.
static CLOSING: AtomicBool = AtomicBool::new(false);

/// The last thing before the process ends: whatever is being written is
/// finished, and nothing new starts.
pub(super) fn wait_for_writers() {
    CLOSING.store(true, Ordering::SeqCst);
    std::mem::forget(FILE_WRITE.lock().unwrap_or_else(|e| e.into_inner()));
}

/// What an edit sets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Edit {
    Date(NewDate),
    /// (lat, lon)
    Place(f64, f64),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum NewDate {
    /// The earliest item's new wall-clock time (seconds); the others keep
    /// their distance to it.
    At(i64),
    /// Every item moved by this many seconds.
    #[allow(dead_code)] // (no UI yet)
    Shift(i64),
}

// ---------------------------------------------------------------- dates

/// The instant of the wall clock `wall`, in the zone `place` has then, else at
/// `off_now`. Whole-minute offsets (old zones have odd seconds).
fn when_local(wall: i64, off_now: i32, place: Option<(f64, f64)>) -> When {
    let off = match place {
        Some((lat, lon)) => {
            let zone = tv_core::tz::zone_at(lat, lon);
            tv_core::tz::offset_at(zone, tv_core::tz::local_to_utc(zone, wall))
        }
        None => off_now,
    } / 60
        * 60;
    When { utc: wall - off as i64, off }
}

fn when_utc(utc: i64, off_now: i32, place: Option<(f64, f64)>) -> When {
    let off = match place {
        Some((lat, lon)) => tv_core::tz::offset_at(tv_core::tz::zone_at(lat, lon), utc),
        None => off_now,
    } / 60
        * 60;
    When { utc, off }
}

/// An item as a date edit sees it.
#[derive(Clone, Copy, Debug)]
struct Dated {
    id: i64,
    taken: i64,
    off: i32,
    place: Option<(f64, f64)>,
}

/// Each item's new time, in the order given.
fn new_dates(items: &[Dated], new: NewDate) -> Vec<When> {
    let Some(first) = items.iter().min_by_key(|d| (d.taken, d.id)) else { return Vec::new() };
    let shift = match new {
        NewDate::At(wall) => when_local(wall, first.off, first.place).utc - first.taken,
        NewDate::Shift(s) => s,
    };
    items
        .iter()
        .map(|d| match new {
            // exactly what was typed for the first one
            NewDate::At(wall) if d.id == first.id => when_local(wall, d.off, d.place),
            _ => when_utc(d.taken + shift, d.off, d.place),
        })
        .collect()
}

/// `id`'s wall-clock time as the info card shows it.
fn shown_local(c: &rusqlite::Connection, id: i64) -> anyhow::Result<i64> {
    let (taken, tz): (i64, Option<i64>) = c.query_row("SELECT taken, tz_offset_s FROM media WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(taken + tz.unwrap_or_else(|| crate::info::local_offset(taken)))
}

// ---------------------------------------------------------------- the worker

/// What an edit came to.
#[derive(Default)]
pub(super) struct Report {
    /// How many items were asked for, and how many are wholly changed.
    pub total: usize,
    pub changed: usize,
    /// (file name, why) for what could not be written.
    pub failed: Vec<(String, String)>,
    /// Nothing at all was changed, and why.
    pub refused: Option<String>,
    /// Thumbnails that moved to a new id: (as it was, as it is).
    pub rekeys: Vec<(ThumbKey, ThumbKey)>,
    /// The changed items as the library has them now.
    pub fresh: Vec<MediaRef>,
    /// Every file that was to be written.
    pub paths: Vec<PathBuf>,
    /// How to take the edit back.
    pub way: Way,
    /// Too much to keep for that.
    pub too_large: bool,
}

/// How to take one edit back: the files it wrote and the rows as they were.
#[derive(Default)]
pub(super) struct Way {
    /// In the order written.
    files: Vec<Put>,
    rows: Vec<tv_core::db::EditRow>,
}

/// One written file.
struct Put {
    path: PathBuf,
    /// None: it can't be put back.
    back: Option<meta_edit::Back>,
    /// The selected item it belongs to.
    item: usize,
    /// A photo or video, not a .json.
    media: bool,
}

impl Way {
    /// Nothing was changed.
    pub(super) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The memory it holds, roughly.
    pub(super) fn size(&self) -> usize {
        self.files.iter().map(|f| 128 + f.back.as_ref().map_or(0, meta_edit::Back::size)).sum::<usize>() + self.rows.iter().map(tv_core::db::EditRow::size).sum::<usize>()
    }
}

/// What the worker needs from outside.
pub(super) struct Hooks<'a> {
    /// Fully decodes a photo, or opens a video (an error: it doesn't open).
    pub probe: &'a dyn Fn(&Path) -> anyhow::Result<()>,
    /// Returns once nothing holds these files.
    pub release: &'a dyn Fn(&[PathBuf]),
    /// (items done, items in this edit)
    pub progress: &'a dyn Fn(usize, usize),
}

/// One file to write.
struct Plan {
    t: tv_core::db::Target,
    when: Option<When>,
    /// The selected item it belongs to.
    item: usize,
    /// The selected item's own file (not one that is someone's copy).
    own: bool,
    /// A Live Photo's video: the still's .json speaks for both.
    half: bool,
}

fn name(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn lower(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

/// There, and can be opened for writing (nothing is changed by asking).
fn writable(p: &Path) -> Result<(), String> {
    let md = std::fs::metadata(p).map_err(|_| format!("{} is not there (is its drive connected?)", name(p)))?;
    if md.permissions().readonly() {
        return Err(format!("{} is read-only", name(p)));
    }
    std::fs::OpenOptions::new().write(true).open(p).map(drop).map_err(|e| format!("{} can't be changed: {e}", name(p)))
}

/// A file of a Takeout export: in a "Photos from …" folder, or in an album
/// folder beside them.
fn in_takeout(p: &Path) -> bool {
    let year = |d: &Path| d.file_name().is_some_and(|n| n.to_string_lossy().starts_with(tv_core::scan::FOLDER_PREFIX));
    p.ancestors().skip(1).any(year)
        || p.parent().and_then(Path::parent).is_some_and(|top| std::fs::read_dir(top).is_ok_and(|it| it.flatten().any(|e| e.path().is_dir() && year(&e.path()))))
}

/// Everything to write, one entry per file. An error: nothing may be changed.
fn plan(c: &rusqlite::Connection, ids: &[i64], edit: Edit) -> anyhow::Result<(Vec<Plan>, usize)> {
    let logical = |id: i64| -> anyhow::Result<Option<i64>> { Ok(c.query_row("SELECT COALESCE(live_of, id) FROM media WHERE id=?1", [id], |r| r.get(0)).optional()?) };
    let mut items: Vec<i64> = Vec::new();
    for &id in ids {
        let id = logical(id)?.context("an item isn't in the library any more")?;
        if !items.contains(&id) {
            items.push(id);
        }
    }
    let whens: Vec<Option<When>> = match edit {
        Edit::Date(new) => {
            let mut dated = Vec::new();
            for &id in &items {
                dated.push(c.query_row("SELECT taken, tz_offset_s, lat, lon FROM media WHERE id=?1", [id], |r| {
                    let (taken, tz): (i64, Option<i32>) = (r.get(0)?, r.get(1)?);
                    let place = r.get::<_, Option<f64>>(2)?.zip(r.get::<_, Option<f64>>(3)?).filter(|p| *p != (0.0, 0.0));
                    Ok(Dated { id, taken, off: tz.unwrap_or_else(|| crate::info::local_offset(taken) as i32), place })
                })?);
            }
            new_dates(&dated, new).into_iter().map(Some).collect()
        }
        Edit::Place(lat, lon) => {
            let mut v = Vec::new();
            for &id in &items {
                v.push(tv_core::db::clock(c, id)?.moved_to((lat, lon)));
            }
            v
        }
    };
    let mut plans: Vec<Plan> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for (k, &item) in items.iter().enumerate() {
        let targets = tv_core::db::edit_targets(c, item)?;
        anyhow::ensure!(!targets.is_empty(), "an item is in the Trash");
        for t in targets {
            let own = match t.id {
                Some(id) => logical(id)? == Some(item),
                None => false,
            };
            let when = whens[k].map(|w| When { utc: w.utc + t.live_gap, off: w.off });
            let new = Plan { own, when, item: k, half: false, t };
            match at.get(&lower(&new.t.path)) {
                // an item's own values win over those it gets as a copy
                Some(&i) => {
                    if new.own && !plans[i].own {
                        plans[i] = new;
                    }
                }
                None => {
                    at.insert(lower(&new.t.path), plans.len());
                    plans.push(new);
                }
            }
        }
    }
    let stills: HashSet<String> = plans.iter().filter(|p| !tv_video::is_video_path(&p.t.path)).map(|p| lower(&p.t.path.with_extension(""))).collect();
    for p in &mut plans {
        p.half = tv_video::is_video_path(&p.t.path) && stills.contains(&lower(&p.t.path.with_extension("")));
    }
    // item by item, stills before their videos: a .json the two share keeps the still's time
    plans.sort_by_key(|p| (p.item, p.t.live_gap != 0));
    Ok((plans, items.len()))
}

/// Every library item's thumbnail key, by id.
fn library_items(db: &Path) -> anyhow::Result<HashMap<i64, MediaRef>> {
    let mut all = Vec::new();
    // (hidden folders' too: an edit can change copies there)
    for items in [crate::gallery::load_any(db, false, false), crate::gallery::load_any(db, true, false), crate::gallery::load_any(db, false, true)] {
        all.extend(items.map_err(anyhow::Error::msg)?);
    }
    Ok(all.into_iter().map(|m| (m.id, m)).collect())
}

/// The file's size and modified second, as the edit thumbnails name them.
fn version(p: &Path) -> Option<(u64, u64)> {
    let md = std::fs::metadata(p).ok()?;
    let at = md.modified().ok().and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    Some((at, md.len()))
}

fn set_mtime(p: &Path, t: SystemTime) -> std::io::Result<()> {
    std::fs::OpenOptions::new().write(true).open(p)?.set_modified(t)
}

/// A player may take a moment to let a file go: a write (or the way back)
/// leaves it as it was on an error, so it is tried again.
fn patiently<T>(mut write: impl FnMut() -> anyhow::Result<T>) -> anyhow::Result<T> {
    let mut tries = 0;
    loop {
        let r = write();
        let busy = r.as_ref().err().is_some_and(|e| {
            e.chain().any(|c| c.downcast_ref::<std::io::Error>().is_some_and(|io| matches!(io.raw_os_error(), Some(5 | 32 | 33))))
        });
        tries += 1;
        if !busy || tries >= 8 {
            return r;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// Writes one file, its .json and its library row. `Err`: the reason to show.
/// What was written is noted in `way` (not yet sealed), whatever happens.
fn write_one(c: &rusqlite::Connection, p: &Plan, place: Option<(f64, f64)>, probe: &dyn Fn(&Path) -> anyhow::Result<()>, json_done: &mut HashSet<String>, way: &mut Way) -> Result<(), String> {
    let path = &p.t.path;
    let text = |e: anyhow::Error| format!("{e:#}");
    let before = std::fs::metadata(path).and_then(|m| m.modified()).map_err(|e| e.to_string())?;
    let change = Change { when: p.when, place };
    // a file that never opened here (no codec) can't be judged by opening it
    let opens = probe(path).is_ok();
    let check = |new: &Path| if opens { probe(new) } else { Ok(()) };
    let (embed, back) = patiently(|| meta_edit::write_file_back(path, &change, &check)).map_err(text)?;
    let mine = way.files.len();
    way.files.push(Put { path: path.clone(), back, item: p.item, media: true });
    let json_put = |way: &mut Way, path: &Path, back| way.files.push(Put { path: path.to_path_buf(), back: Some(back), item: p.item, media: false });

    let mut json = p.t.json.clone();
    let mut problem = None;
    match &json {
        Some(j) => {
            if !json_done.contains(&lower(j)) {
                match meta_edit::write_sidecar_back(j, &change) {
                    Ok(back) => {
                        json_done.insert(lower(j));
                        json_put(way, j, back);
                    }
                    Err(e) => problem = Some(format!("its .json wasn't changed: {e:#}")),
                }
            }
        }
        None if embed == Embed::Unsupported || (!p.half && in_takeout(path)) => match meta_edit::create_sidecar_back(path, &change) {
            Ok((j, back)) => {
                json_put(way, &j, back);
                for row in &mut way.rows {
                    row.also_needs(path, &j);
                }
                json = Some(j);
            }
            // nothing anywhere holds the new value
            Err(e) if embed == Embed::Unsupported => {
                way.files.truncate(mine);
                return Err(text(e));
            }
            Err(e) => problem = Some(format!("no .json could be made: {e:#}")),
        },
        None => {}
    }
    // (a format that holds nothing itself, and its .json failed: nothing was set)
    if let (Embed::Unsupported, Some(why)) = (embed, &problem) {
        way.files.truncate(mine);
        return Err(why.clone());
    }
    if problem.is_some() {
        json = None;
    }
    // modified time: the new date; a new place keeps the old one
    let modified = match (place, p.when) {
        (None, Some(w)) if w.utc < 0 => SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(w.utc.unsigned_abs())),
        (None, Some(w)) => SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(w.utc as u64)),
        _ => Some(before),
    };
    if let Some(t) = modified {
        if let Err(e) = set_mtime(path, t) {
            problem.get_or_insert(format!("its modified time wasn't set: {e}"));
        }
    }
    if let Some(id) = p.t.id {
        let (size, mtime) = tv_core::db::file_stat(path).map_err(text)?;
        let json_mtime = json.as_deref().and_then(|j| tv_core::db::file_stat(j).ok()).map(|s| s.1);
        tv_core::db::meta_edited(c, id, p.when, place, size, mtime, json.as_deref(), json_mtime).map_err(text)?;
    }
    problem.map_or(Ok(()), Err)
}

/// The edit, start to end. Blocks: never on the window's thread. `edited`:
/// (file, its edit thumbnail's key) for files shown through an edit.
pub(super) fn run_edit(data: &Path, ids: &[i64], edit: Edit, edited: &[(PathBuf, u64)], hooks: &Hooks) -> Report {
    let mut report = Report { total: ids.len(), ..Default::default() };
    if let Err(e) = try_edit(data, ids, edit, edited, hooks, &mut report) {
        report.refused = Some(format!("{e:#}"));
    }
    report
}

fn try_edit(data: &Path, ids: &[i64], edit: Edit, edited: &[(PathBuf, u64)], hooks: &Hooks, report: &mut Report) -> anyhow::Result<()> {
    let _one_writer = FILE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let db = data.join("library.db");
    let c = tv_core::db::open(&db)?;
    let (plans, items) = plan(&c, ids, edit)?;
    report.total = items;
    for p in &plans {
        for f in std::iter::once(&p.t.path).chain(&p.t.json) {
            writable(f).map_err(anyhow::Error::msg)?;
        }
    }
    report.paths = plans.iter().map(|p| p.t.path.clone()).collect();
    (hooks.release)(&report.paths);
    let before = library_items(&db)?;
    let place = match edit {
        Edit::Place(lat, lon) => Some((lat, lon)),
        Edit::Date(_) => None,
    };

    // the library hears of it before any file is written
    let target_ids: Vec<i64> = plans.iter().filter_map(|p| p.t.id).collect();
    let files: Vec<_> = plans.iter().map(|p| (p.t.id, p.t.path.clone(), p.t.json.clone())).collect();
    let rows = tv_core::db::edit_snapshot(&c, &files)?;
    let mut way = Way { files: Vec::new(), rows };
    tv_core::db::edit_begin(&c, &target_ids)?;
    let mut pinned = HashSet::new();
    for j in plans.iter().filter_map(|p| p.t.json.as_ref()) {
        if pinned.insert(lower(j)) {
            tv_core::db::pin_others(&c, j, &target_ids)?;
        }
    }

    let mut json_done = HashSet::new();
    let mut bad_items = HashSet::new();
    let mut versions = Vec::new();
    (hooks.progress)(0, items);
    for (n, p) in plans.iter().enumerate() {
        // (between items only: a Live Photo is never left half changed)
        if CLOSING.load(Ordering::SeqCst) && (n == 0 || plans[n - 1].item != p.item) {
            bad_items.extend(plans[n..].iter().map(|p| p.item));
            break;
        }
        let thumb = edited.iter().find(|(f, _)| lower(f) == lower(&p.t.path)).and_then(|(_, key)| Some((*key, version(&p.t.path)?)));
        let written = way.files.len();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| write_one(&c, p, place, hooks.probe, &mut json_done, &mut way)))
            .unwrap_or_else(|_| Err("couldn't understand this file".to_string()));
        // (nothing more happens to them: this is how the edit leaves them)
        for put in way.files.iter_mut().skip(written) {
            if let Some(back) = &mut put.back {
                back.seal(&put.path);
            }
        }
        report.too_large |= way.size() > super::history::UNDO_BYTES;
        if report.too_large {
            way.files.clear();
        }
        if let Err(e) = r {
            report.failed.push((name(&p.t.path), e));
            bad_items.insert(p.item);
        }
        if let Some((key, old)) = thumb {
            versions.push((p.t.path.clone(), key, old));
        }
        // (plans are item by item: the item is done with its last file)
        if plans.get(n + 1).is_none_or(|next| next.item != p.item) {
            (hooks.progress)(p.item + 1, items);
        }
    }
    report.changed = items - bad_items.len();
    report.way = way;

    // (only a new date moves the faces' times)
    follow(data, &db, &before, versions, &target_ids, place.is_none(), report)
}

/// What goes by a written file's size and time follows it, and the changed
/// items are read again for the views.
fn follow(data: &Path, db: &Path, before: &HashMap<i64, MediaRef>, versions: Vec<(PathBuf, u64, (u64, u64))>, ids: &[i64], faces_taken: bool, report: &mut Report) -> anyhow::Result<()> {
    // the edit thumbnails (same picture) keep their place under the new name
    let dir = data.join("edit-thumbs");
    for (path, key, (at, len)) in versions {
        if let Some((at2, len2)) = version(&path) {
            let _ = std::fs::rename(dir.join(format!("{key:016x}-{at:x}-{len:x}.jpg")), dir.join(format!("{key:016x}-{at2:x}-{len2:x}.jpg")));
        }
    }
    // thumbnails, faces and covers follow the files' new ids
    let after = library_items(db)?;
    for (id, m) in &after {
        let Some(old) = before.get(id) else { continue };
        let moved = old.thumb.id() != m.thumb.id();
        if moved {
            if let Err(e) = tv_backup::rekey_ids(data, old.thumb.id(), m.thumb.id()) {
                report.failed.push((name(&m.path), format!("its faces weren't carried over: {e:#}")));
            }
            report.rekeys.push((old.thumb.clone(), m.thumb.clone()));
        }
        if moved || old.taken != m.taken {
            if faces_taken {
                let _ = tv_backup::set_face_taken(data, m.thumb.id(), m.taken);
            }
        }
        if moved || old.taken != m.taken || old.local != m.local || ids.contains(id) {
            report.fresh.push(m.clone());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- taking it back

/// Takes an edit back: each file only if it is exactly as the edit left it,
/// then the rows of those that went back. Blocks, like `run_edit`.
pub(super) fn run_undo(data: &Path, way: &Way, edited: &[(PathBuf, u64)], hooks: &Hooks) -> Report {
    let mut report = Report::default();
    if let Err(e) = try_undo(data, way, edited, hooks, &mut report) {
        report.refused = Some(format!("{e:#}"));
    }
    report
}

fn try_undo(data: &Path, way: &Way, edited: &[(PathBuf, u64)], hooks: &Hooks, report: &mut Report) -> anyhow::Result<()> {
    let _one_writer = FILE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let db = data.join("library.db");
    let c = tv_core::db::open(&db)?;
    let items: HashSet<usize> = way.files.iter().map(|f| f.item).collect();
    report.total = items.len();
    report.paths = way.files.iter().filter(|f| f.media).map(|f| f.path.clone()).collect();
    (hooks.release)(&report.paths);
    let before = library_items(&db)?;
    let ids: Vec<i64> = way.rows.iter().map(tv_core::db::EditRow::id).collect();
    // (as before an edit: locked Live Photos stay hidden if this stops half way)
    tv_core::db::edit_begin(&c, &ids)?;

    // whether each file is as it was again
    let mut state: HashMap<String, bool> = way.files.iter().map(|f| (lower(&f.path), false)).collect();
    let mut bad_items = HashSet::new();
    let mut versions = Vec::new();
    let mut done = 0;
    (hooks.progress)(0, items.len());
    // newest first
    let files: Vec<&Put> = way.files.iter().rev().collect();
    for (n, f) in files.iter().enumerate() {
        if CLOSING.load(Ordering::SeqCst) && (n == 0 || files[n - 1].item != f.item) {
            bad_items.extend(files[n..].iter().map(|f| f.item));
            break;
        }
        let thumb = edited.iter().find(|(p, _)| lower(p) == lower(&f.path)).and_then(|(_, key)| Some((*key, version(&f.path)?)));
        let r = match &f.back {
            Some(back) => patiently(|| meta_edit::revert(&f.path, back)).map_err(|e| format!("{e:#}")),
            None => Err("its old contents weren't kept".to_string()),
        };
        match r {
            Ok(()) => {
                state.insert(lower(&f.path), true);
            }
            Err(e) => {
                report.failed.push((name(&f.path), e));
                bad_items.insert(f.item);
            }
        }
        if let Some((key, old)) = thumb {
            versions.push((f.path.clone(), key, old));
        }
        if files.get(n + 1).is_none_or(|next| next.item != f.item) {
            done += 1;
            (hooks.progress)(done, items.len());
        }
    }
    report.changed = items.len() - bad_items.len();
    // (an error here still lets the views follow the files)
    if let Err(e) = tv_core::db::edit_restore(&c, &way.rows, &|p| state.get(&lower(p)).copied()) {
        report.failed.push(("The library".to_string(), format!("it wasn't put back: {e:#}")));
    }
    follow(data, &db, &before, versions, &ids, true, report)
}

/// Why an undo didn't put everything back (None: it did).
fn not_put_back(r: &Report) -> Option<String> {
    if let Some(why) = &r.refused {
        return Some(format!("Couldn't undo: {why}"));
    }
    let named: Vec<String> = r.failed.iter().take(3).map(|(file, why)| format!("{file}: {why}")).collect();
    let more = match r.failed.len() - named.len() {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    (!named.is_empty()).then(|| format!("Couldn't undo {}{more}", named.join(", ")))
}

/// Fully decodes a photo, or opens a video in the frame grabber (a process of
/// its own, so a broken file can't take the app down).
fn probe(p: &Path) -> anyhow::Result<()> {
    if tv_video::is_video_path(p) {
        anyhow::ensure!(tv_video::preload(), "no video player");
        tv_video::RemoteGrabber::new(false).grab(p, Some(64), 0.0).ok().map(drop).context("the video doesn't open any more")
    } else if tv_video::is_heif(p) {
        tv_video::decode_heif(p, Some(64)).ok().map(drop).context("the picture doesn't open any more")
    } else {
        loader::decode_dynamic(p).ok().map(drop).context("the picture doesn't open any more")
    }
}

// ---------------------------------------------------------------- the app's side

enum Msg {
    Release(Vec<PathBuf>),
    Progress(usize, usize),
    Done(Box<Report>),
}

/// What the worker is asked to do.
#[derive(Clone)]
enum Work {
    Edit(Edit),
    /// The same edit again (a redo).
    Redo(Edit),
    /// An edit taken back.
    Undo(Edit, Arc<Way>),
}

/// One saved change, waiting its turn.
struct Queued {
    ids: Vec<i64>,
    work: Work,
    /// The place held for it in the history (a new edit).
    step: u64,
}

struct Running {
    rx: Receiver<Msg>,
    go: Sender<()>,
    /// Files kept away from players and decoders until it's done.
    held: Vec<PathBuf>,
    /// Since when the worker waits for them to be let go.
    releasing: Option<Instant>,
    /// (items done, items in this edit)
    progress: (usize, usize),
    what: Queued,
}

/// Everything saved since the queue was last empty, for the progress shown
/// and the one summary at the end.
#[derive(Default)]
struct Tally {
    /// Items of the edits already finished (the progress).
    done: usize,
    /// Which kinds of edit are in it.
    dates: bool,
    places: bool,
    /// Every item asked for, once each however often it was edited.
    ids: HashSet<i64>,
    total: usize,
    changed: usize,
    failed: Vec<(String, String)>,
    /// Why, for each edit refused outright.
    refused: Vec<String>,
    /// What undos and redos came to.
    notes: Vec<String>,
    too_large: bool,
    /// The newest step's toast time: the summary's Undo is that step's.
    undo_at: Option<Instant>,
}

impl Tally {
    fn add(&mut self, r: &Report) {
        self.total += r.total;
        match &r.refused {
            Some(why) => self.refused.push(why.clone()),
            None => self.changed += r.changed,
        }
        self.failed.extend(r.failed.iter().cloned());
    }

    /// What the progress counts.
    fn noun(&self) -> &'static str {
        match (self.dates, self.places) {
            (true, false) => "dates",
            (false, true) => "locations",
            _ => "items",
        }
    }
}

/// The date flyout's fields.
struct Flyout {
    ids: Vec<i64>,
    /// Day, month, year, hour, minute.
    fields: [String; 5],
    /// Kept as they were.
    seconds: i64,
    /// None of them has a real date yet ("Add", as the menu says).
    add: bool,
}

pub(super) struct Meta {
    /// The earliest item's time is being read for the flyout.
    asking: Option<Receiver<Flyout>>,
    flyout: Option<Flyout>,
    open: bool,
    anim: Spring,
    job: Option<Running>,
    /// Saved while another ran, in order.
    queue: VecDeque<Queued>,
    tally: Tally,
    /// A close was asked for: it happens once the queue is empty.
    closing: bool,
    /// (items done, items in all, what they are): kept when it ends, for the
    /// Settings row closing.
    shown: (usize, usize, &'static str),
    /// Edits finished so far, and what the last one came to (for whoever
    /// started one: see the count go up).
    pub finished: u64,
    pub last: Option<Report>,
}

impl Meta {
    pub(super) fn new() -> Self {
        Meta { asking: None, flyout: None, open: false, anim: Spring::with(0.0, crate::anim::POP, 0.002), job: None, queue: VecDeque::new(), tally: Tally::default(), closing: false, shown: (0, 0, "items"), finished: 0, last: None }
    }

    /// The flyout is up (keys and gestures are its own).
    pub(super) fn flyout_open(&self) -> bool {
        self.open
    }

    /// Edits are running or waiting.
    pub(super) fn busy(&self) -> bool {
        self.job.is_some() || !self.queue.is_empty()
    }

    /// Files are being written right now (not so between two queued edits).
    pub(super) fn writing(&self) -> bool {
        self.job.is_some()
    }

    /// (items done, items in all queued edits, "dates" / "locations" /
    /// "items"). Once idle: how the last run ended.
    pub(super) fn progress(&self) -> (usize, usize, &'static str) {
        self.shown
    }

    fn count(&mut self) {
        if !self.busy() {
            return;
        }
        let (done, total) = self.job.as_ref().map_or((0, 0), |j| j.progress);
        let waiting: usize = self.queue.iter().map(|q| q.ids.len()).sum();
        self.shown = (self.tally.done + done, self.tally.done + total + waiting, self.tally.noun());
    }
}

fn fields_of(local: i64) -> ([String; 5], i64) {
    use chrono::{Datelike, Timelike};
    let d = chrono::DateTime::from_timestamp(local, 0).unwrap_or_default().naive_utc();
    let f = [format!("{:02}", d.day()), format!("{:02}", d.month()), format!("{:04}", d.year()), format!("{:02}", d.hour()), format!("{:02}", d.minute())];
    (f, d.second() as i64)
}

/// The wall-clock seconds the fields say, if they are a real date and time.
fn wall_of(f: &[String; 5], seconds: i64) -> Option<i64> {
    let n: Vec<u32> = f.iter().filter_map(|s| s.trim().parse().ok()).collect();
    if n.len() != 5 || f[2].trim().len() != 4 {
        return None;
    }
    let t = chrono::NaiveDate::from_ymd_opt(n[2] as i32, n[1], n[0])?.and_hms_opt(n[3], n[4], 0)?;
    Some(t.and_utc().timestamp() + seconds)
}

/// Field `i` one step up or down, round at its ends; the day stays within the month.
fn step(f: &mut [String; 5], i: usize, d: i32) {
    let num = |s: &String| s.trim().parse::<i32>().ok();
    let month_len = |f: &[String; 5]| {
        let (y, m) = (num(&f[2]).unwrap_or(2000), num(&f[1]).unwrap_or(1) as u32);
        (28..=31).rev().find(|&day| chrono::NaiveDate::from_ymd_opt(y, m, day).is_some()).unwrap_or(31) as i32
    };
    let (lo, hi) = match i {
        0 => (1, month_len(f)),
        1 => (1, 12),
        2 => (1, 9999),
        3 => (0, 23),
        _ => (0, 59),
    };
    let v = match num(&f[i]) {
        Some(v) if i == 2 => (v + d).clamp(lo, hi),
        Some(v) => lo + (v + d - lo).rem_euclid(hi - lo + 1),
        None => lo,
    };
    f[i] = if i == 2 { format!("{v:04}") } else { format!("{v:02}") };
    if i == 1 || i == 2 {
        let last = month_len(f);
        if num(&f[0]).is_some_and(|day| day > last) {
            f[0] = format!("{last:02}");
        }
    }
}

impl App {
    /// "Edit Date & Time" for these items: the flyout, showing the earliest's.
    pub(super) fn date_flyout(&mut self, items: Vec<MediaRef>) {
        let Some(first) = items.iter().min_by_key(|m| (m.taken, m.id)) else { return };
        let (first, shown) = (first.id, first.local);
        let ids = items.iter().map(|m| m.id).collect();
        let add = !items.iter().any(|m| m.dated);
        let (tx, rx) = channel();
        let (db, ctx) = (self.data_dir.join("library.db"), self.ctx.clone());
        std::thread::spawn(move || {
            let local = tv_core::db::open_reader(&db).and_then(|c| shown_local(&c, first)).unwrap_or(shown);
            let (fields, seconds) = fields_of(local);
            let _ = tx.send(Flyout { ids, fields, seconds, add });
            ctx.request_repaint();
        });
        self.meta.asking = Some(rx);
    }

    /// A close asked for while files are being written waits for everything
    /// saved; asked again, only for the item being written. Then it happens.
    pub(super) fn hold_close(&mut self, ctx: &egui::Context) {
        if !self.meta.busy() {
            if self.meta.closing {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        } else if ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self.meta.closing {
                CLOSING.store(true, Ordering::SeqCst);
            }
            self.meta.closing = true;
            self.toast("Finishing\u{2026}");
        }
    }

    /// Writes `edit` into these items' files, off the window's thread, after
    /// whatever was saved before it.
    pub(super) fn edit_metadata(&mut self, ids: Vec<i64>, edit: Edit) {
        let step = self.history.reserve();
        self.queue_work(Queued { ids, work: Work::Edit(edit), step });
    }

    /// An edit's step taken back, or done again, in the same queue;
    /// `finish_edit` tells the history how it went.
    pub(super) fn replay_meta(&mut self, ids: Vec<i64>, edit: Edit, way: Arc<Way>, redo: bool) {
        let work = if redo { Work::Redo(edit) } else { Work::Undo(edit, way) };
        self.queue_work(Queued { ids, work, step: 0 });
    }

    fn queue_work(&mut self, q: Queued) {
        let (Work::Edit(edit) | Work::Redo(edit) | Work::Undo(edit, _)) = &q.work;
        match edit {
            Edit::Date(_) => self.meta.tally.dates = true,
            Edit::Place(..) => self.meta.tally.places = true,
        }
        if !matches!(q.work, Work::Undo(..)) {
            self.meta.tally.ids.extend(q.ids.iter().copied());
        }
        self.meta.queue.push_back(q);
        self.meta.count();
        self.ctx.request_repaint();
    }

    fn start_work(&mut self, q: Queued) {
        let (ids, work) = (q.ids.clone(), q.work.clone());
        let items = ids.len();
        // (read now: an edit may have changed since this was saved)
        let edited: Vec<(PathBuf, u64)> = self.edits.all().filter_map(|(p, e)| Some((p.clone(), super::edit::thumb_key(p, e)?))).collect();
        let (tx, rx) = channel();
        let (go, go_rx) = channel::<()>();
        let (data, ctx) = (self.data_dir.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let say = |m: Msg| {
                let _ = tx.send(m);
                ctx.request_repaint();
            };
            let hooks = Hooks {
                probe: &probe,
                release: &|paths| {
                    say(Msg::Release(paths.to_vec()));
                    // (the window gone: nothing holds them)
                    let _ = go_rx.recv_timeout(Duration::from_secs(10));
                },
                progress: &|done, total| say(Msg::Progress(done, total)),
            };
            let report = match work {
                Work::Edit(edit) | Work::Redo(edit) => run_edit(&data, &ids, edit, &edited, &hooks),
                Work::Undo(_, way) => run_undo(&data, &way, &edited, &hooks),
            };
            say(Msg::Done(Box::new(report)));
        });
        self.meta.job = Some(Running { rx, go, held: Vec::new(), releasing: None, progress: (0, items), what: q });
    }

    /// Players and decoders let go of files about to be written.
    fn release_files(&mut self, paths: &[PathBuf]) {
        let held: HashSet<&PathBuf> = paths.iter().collect();
        for p in paths {
            self.loader.begin_write(p);
        }
        crate::grid::hold_files(paths.to_vec());
        self.peek = None;
        if self.live_still.as_ref().is_some_and(|p| held.contains(p) || self.motion.get(p).is_some_and(|m| held.contains(m))) {
            self.stop_live();
        }
        let Some(p) = self.vid_path.clone().filter(|p| held.contains(p)) else { return };
        let shown = self.mode == Mode::Viewer && self.current() == Some(&p);
        match self.vid_rot.as_mut() {
            // mid-turn: it loads again once written
            Some(vr) => {
                vr.paused = true;
                vr.reloading = false;
                if vr.tex.is_some() {
                    self.stop_video();
                }
            }
            // a still of its frame stays up while the file is written, as
            // for a turn (by no quarters); it comes back paused
            None if shown => {
                let size = self.media_size(&p).unwrap_or(Vec2::new(16.0, 9.0));
                let Some(v) = self.video.as_mut() else { return };
                v.pause();
                v.request_snapshot();
                let st = v.state();
                let pos = if st.eof { 0.0 } else { st.position };
                self.menu_paused = false;
                self.rot.set(0.0);
                self.vid_rot = Some(VidRot { tex: None, pending: 0, size, pos, paused: true, waited: 0, reloading: false, swap: 0 });
            }
            None => self.stop_video(),
        }
    }

    pub(super) fn pump_meta(&mut self, ctx: &egui::Context) {
        if let Some(f) = self.meta.asking.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.meta.asking = None;
            self.meta.flyout = Some(f);
            self.meta.open = true;
        }
        if CLOSING.load(Ordering::SeqCst) {
            self.meta.queue.clear();
        }
        if self.meta.job.is_none() {
            // a reload the last edit asked for goes first, so that views are
            // right while a long queue runs (one still loading isn't waited
            // for: the next comes after)
            if self.reload_due.is_some() && !self.gallery.is_loading() {
                return;
            }
            let Some(q) = self.meta.queue.pop_front() else { return };
            self.start_work(q);
        }
        let Some(mut job) = self.meta.job.take() else { return };
        let mut done = None;
        loop {
            match job.rx.try_recv() {
                Ok(Msg::Release(paths)) => {
                    self.release_files(&paths);
                    job.held = paths;
                    job.releasing = Some(Instant::now());
                }
                Ok(Msg::Progress(n, total)) => job.progress = (n, total),
                Ok(Msg::Done(r)) => done = Some(*r),
                Err(std::sync::mpsc::TryRecvError::Disconnected) if done.is_none() => {
                    done = Some(Report { total: job.progress.1, refused:Some("The change stopped unexpectedly".into()), ..Default::default() });
                    break;
                }
                Err(_) => break,
            }
        }
        if let Some(at) = job.releasing {
            // the video is let go once its still is taken
            let playing = self.vid_path.as_ref().is_some_and(|p| job.held.contains(p));
            if playing && at.elapsed() > Duration::from_millis(1500) {
                self.stop_video();
            } else if !playing {
                let _ = job.go.send(());
                job.releasing = None;
            }
        }
        match done {
            Some(report) => self.finish_edit(ctx, job, report),
            None => {
                ctx.request_repaint_after(Duration::from_millis(100));
                self.meta.job = Some(job);
            }
        }
        self.meta.count();
    }

    /// Everything that shows the changed items follows, without a restart.
    fn finish_edit(&mut self, ctx: &egui::Context, job: Running, report: Report) {
        for p in &job.held {
            self.loader.end_write(p);
        }
        crate::grid::hold_files(Vec::new());
        for (old, new) in &report.rekeys {
            self.cache.rekey(old, new);
        }
        let fresh: HashMap<i64, MediaRef> = report.fresh.iter().map(|m| (m.id, m.clone())).collect();
        if !fresh.is_empty() {
            for m in fresh.values() {
                if let Some(k) = self.keys.get_mut(&m.path) {
                    *k = m.thumb.clone();
                }
                for o in self.outer.iter_mut() {
                    if let Some(k) = o.keys.get_mut(&m.path) {
                        *k = m.thumb.clone();
                    }
                }
            }
            // at once (an old key would have its thumbnail made again); the
            // reload below brings the rest
            self.gallery.refresh(&fresh);
            for p in self.pages.iter_mut() {
                if let PageKind::Person { cover: Some(c), .. } = &mut p.kind {
                    if let Some(m) = fresh.get(&c.id) {
                        *c = m.clone();
                    }
                }
                if !p.base.iter().any(|m| fresh.contains_key(&m.id)) {
                    continue;
                }
                let mut base: Vec<MediaRef> = p.base.iter().map(|m| fresh.get(&m.id).unwrap_or(m).clone()).collect();
                // grouped pages keep their order
                if !p.grid.grouped() {
                    base.sort_by_key(|m| std::cmp::Reverse(m.taken));
                    p.grid.morph_next = true;
                }
                p.base = base.into();
                let base = p.base.clone();
                p.grid.set_items(base);
            }
        }
        // the info card reads again (the old text stays until it has)
        for p in &report.paths {
            if self.current() == Some(p) {
                self.info_loader.request(p);
            } else {
                self.info_cache.remove(p);
            }
        }
        if report.refused.is_none() {
            if self.lib_started {
                self.reload_due = Some(ctx.input(|i| i.time));
            }
            let cam = self.map.user_camera();
            let _ = self.map.load_library(&tv_map::default_db());
            if let Some(c) = cam {
                self.map.set_camera(c);
            }
        }
        let mut report = report;
        self.meta.tally.done += job.progress.1;
        self.settle_step(job.what, &mut report);
        // one toast, once nothing is left
        if self.meta.queue.is_empty() {
            let tally = std::mem::take(&mut self.meta.tally);
            self.meta.shown = (tally.done, tally.done, tally.noun());
            let mut line = vec![summary(&tally)];
            line.extend(tally.notes.iter().cloned());
            if tally.too_large {
                line.push("Too large to undo".into());
            }
            line.retain(|s| !s.is_empty());
            self.toast = Some((line.join(". "), tally.undo_at.unwrap_or_else(Instant::now)));
        }
        self.meta.finished += 1;
        self.meta.last = Some(report);
        ctx.request_repaint();
    }

    /// The history hears how a piece of work went.
    fn settle_step(&mut self, what: Queued, report: &mut Report) {
        let way = std::mem::take(&mut report.way);
        let ids = what.ids;
        match what.work {
            Work::Edit(edit) => {
                self.meta.tally.add(report);
                self.meta.tally.too_large |= report.too_large;
                let now = Instant::now();
                let filled = !way.is_empty() && self.history.fill(what.step, Undo::Meta { ids, edit, way: Arc::new(way) }, now);
                if !filled {
                    self.history.drop_step(what.step);
                }
                self.meta.tally.undo_at = filled.then_some(now);
            }
            Work::Redo(edit) => {
                let r = if !way.is_empty() {
                    Ok(Undo::Meta { ids, edit, way: Arc::new(way) })
                } else if report.too_large {
                    Err("Changed again. Too large to undo".to_string())
                } else {
                    let why = report.refused.clone().or_else(|| report.failed.first().map(|(file, why)| format!("{file}: {why}")));
                    Err(format!("Couldn't redo: {}", why.unwrap_or_else(|| "nothing was changed".into())))
                };
                let ok = r.is_ok();
                let failed: Vec<String> = report.failed.iter().filter(|_| ok).map(|(file, why)| format!("{file}: {why}")).collect();
                self.toast = None;
                self.finish_replay(r);
                if let Some((text, at)) = self.toast.take() {
                    self.meta.tally.notes.push(std::iter::once(text).chain(failed).collect::<Vec<_>>().join(". "));
                    self.meta.tally.undo_at = ok.then_some(at);
                }
            }
            Work::Undo(edit, _) => {
                let r = match not_put_back(report) {
                    // (nothing of the old way is needed to do it again)
                    None => Ok(Undo::Meta { ids, edit, way: Default::default() }),
                    Some(why) => Err(why),
                };
                self.toast = None;
                self.finish_replay(r);
                if let Some((text, _)) = self.toast.take() {
                    self.meta.tally.notes.push(text);
                }
                self.meta.tally.undo_at = None;
            }
        }
    }

    pub(super) fn draw_date_flyout(&mut self, ui: &mut egui::Ui, full: Rect) {
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        self.meta.anim.target = if self.meta.open { 1.0 } else { 0.0 };
        if self.meta.anim.step(dt) {
            ui.ctx().request_repaint();
        }
        let t = self.meta.anim.value.clamp(0.0, 1.0);
        let open = self.meta.open;
        if t <= 0.01 && !open {
            self.meta.flyout = None;
            return;
        }
        let Some(f) = self.meta.flyout.as_mut() else { return };
        let p = ui.painter_at(full);
        p.rect_filled(full, 0.0, Color32::from_black_alpha((crate::theme::SCRIM_ALPHA as f32 * t) as u8));
        let backdrop = open.then(|| ui.interact(full, egui::Id::unique("date_back"), Sense::click_and_drag()));
        let size = Vec2::new(360.0, 262.0).min(full.size() - Vec2::splat(16.0));
        let card = Rect::from_center_size(full.center(), size * (0.92 + 0.08 * t));
        p.rect(card, crate::theme::R_CARD, crate::theme::CARD.gamma_multiply(t), egui::Stroke::new(1.0, Color32::from_white_alpha((20.0 * t) as u8)), egui::StrokeKind::Inside);
        let pc = p.with_clip_rect(card);
        let fg = Color32::from_gray(235).gamma_multiply(t);
        let title = if f.add { "Add Date & Time" } else { "Edit Date & Time" };
        pc.text(Pos2::new(card.left() + 20.0, card.top() + 28.0), Align2::LEFT_CENTER, title, FontId::new(crate::theme::TEXT_TITLE, FontFamily::Name("bold".into())), fg);
        if open {
            // (clicks on the card itself don't reach the backdrop)
            ui.interact(card, egui::Id::unique("date_card"), Sense::click_and_drag());
        }
        // five columns: up, the typed number, down (the date, a gap, the time)
        let widths = [1.0, 1.0, 1.5, 1.0, 1.0];
        let gap = 6.0;
        let unit = (card.width() - 32.0 - gap * 4.0 - 10.0) / widths.iter().sum::<f32>();
        let mut x = card.left() + 16.0;
        for (i, label) in ["Day", "Month", "Year", "Hour", "Minute"].iter().enumerate() {
            if i == 3 {
                x += 10.0;
            }
            let w = unit * widths[i];
            let col = Rect::from_min_size(Pos2::new(x, card.top() + 52.0), Vec2::new(w, 144.0));
            x += w + gap;
            pc.text(Pos2::new(col.center().x, col.top() + 6.0), Align2::CENTER_CENTER, *label, FontId::proportional(crate::theme::TEXT_NOTE), Color32::from_gray(150).gamma_multiply(t));
            let button = |y: f32| Rect::from_min_size(Pos2::new(col.left(), col.top() + y), Vec2::new(w, 36.0));
            if flyout_btn(ui, &pc, button(18.0), "\u{E70E}", icon_font(11.0), t, open, egui::Id::unique(("date_up", i)), "") {
                step(&mut f.fields, i, 1);
            }
            if flyout_btn(ui, &pc, button(104.0), "\u{E70D}", icon_font(11.0), t, open, egui::Id::unique(("date_down", i)), "") {
                step(&mut f.fields, i, -1);
            }
            let field = button(61.0);
            pc.rect_filled(field, 8.0, Color32::from_white_alpha((14.0 * t) as u8));
            if open {
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(field.shrink2(Vec2::new(4.0, 7.0))));
                child.add(
                    egui::TextEdit::singleline(&mut f.fields[i])
                        .id(egui::Id::unique(("date_field", i)))
                        .frame(egui::Frame::NONE)
                        .font(FontId::proportional(crate::theme::TEXT_SUBTITLE))
                        .text_color(Color32::from_gray(240))
                        .char_limit(if i == 2 { 4 } else { 2 })
                        .align(Align2::CENTER_CENTER)
                        .desired_width(w - 8.0),
                );
            } else {
                pc.text(field.center(), Align2::CENTER_CENTER, &f.fields[i], FontId::proportional(crate::theme::TEXT_SUBTITLE), fg);
            }
        }
        let wall = wall_of(&f.fields, f.seconds);
        let bw = (card.width() - 40.0) / 2.0;
        let cancel = Rect::from_min_size(Pos2::new(card.left() + 16.0, card.bottom() - 52.0), Vec2::new(bw, 36.0));
        let save = cancel.translate(Vec2::new(bw + 8.0, 0.0));
        let font = FontId::proportional(crate::theme::TEXT_BODY);
        let cancelled = flyout_btn(ui, &pc, cancel, "Cancel", font.clone(), t, open, egui::Id::unique("date_cancel"), "");
        let saved = flyout_btn(ui, &pc, save, "Save", font, t, open && wall.is_some(), egui::Id::unique("date_save"), "");
        if !open {
            return; // fading out
        }
        let (esc, enter) = ui.input(|i| (i.key_pressed(Key::Escape), i.key_pressed(Key::Enter)));
        let outside = backdrop.is_some_and(|b| b.clicked() && !card.contains(b.interact_pointer_pos().unwrap_or(card.center())));
        if cancelled || esc || outside {
            self.meta.open = false;
        } else if let Some(wall) = wall.filter(|_| saved || enter) {
            let ids = f.ids.clone();
            self.edit_metadata(ids, Edit::Date(NewDate::At(wall)));
            self.meta.open = false;
        }
    }
}

/// The one toast at the end, over every edit that was queued.
fn summary(t: &Tally) -> String {
    let nothing = t.changed == 0 && t.failed.is_empty();
    let refused = match &t.refused[..] {
        [] => String::new(),
        [why, rest @ ..] => {
            let more = if rest.is_empty() { String::new() } else { format!(" ({} more refused)", rest.len()) };
            format!("{}: {why}{more}", if nothing { "Nothing was changed" } else { "Not changed" })
        }
    };
    // (an item edited twice is one item)
    let (changed, total) = (t.changed.min(t.ids.len()), t.total.min(t.ids.len()));
    let done = match changed {
        0 => String::new(),
        1 if total == 1 && t.dates != t.places => if t.places { "Location changed" } else { "Date changed" }.to_string(),
        n => format!("{} changed", tv_people::items(n as u32)),
    };
    let mut failed = match &t.failed[..] {
        [] => String::new(),
        [(file, why)] => format!("{file}: {why}"),
        [(file, why), ..] => format!("{} files failed, first {file}: {why}", t.failed.len()),
    };
    if done.is_empty() && !failed.is_empty() {
        failed = format!("Couldn't change {failed}");
    }
    [done, refused, failed].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(". ")
}

#[cfg(test)]
#[path = "meta_tests.rs"]
mod tests;

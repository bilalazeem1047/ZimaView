//! The library's side of Edit Metadata (re-exported by `db`). `user_meta`
//! remembers what the owner set (never what was there before) and is put
//! over `media` by everything that rewrites rows. Nothing here writes to a
//! photo, video or .json; `meta_edit` does that.
//!
//! A row of `user_meta`:
//!   taken, tz_off  the date; NULL = not ours, leave the row's own
//!   lat, lon, alt  the place, when `held` or `lat` isn't NULL
//!   src            NULL: the owner's date. Else the `taken_src` of a date
//!                  held for a neighbour of an edited file (see `pin_others`)
//!   pinned         1: nothing on the row is an edit of this file

use crate::meta_edit::When;
use crate::{files, matcher, scan, tz, volume};
use rusqlite::types::Value;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

pub(crate) const TABLES: &str = "
    CREATE TABLE IF NOT EXISTS user_meta (
        root_id  INTEGER NOT NULL,
        rel_path TEXT NOT NULL COLLATE NOCASE,
        taken    INTEGER,
        tz_off   INTEGER,
        lat      REAL,
        lon      REAL,
        alt      REAL,
        src      TEXT,
        held     INTEGER NOT NULL DEFAULT 0,
        pinned   INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY(root_id, rel_path)
    );
    -- name (lower case) and size an edited file had: a phone backup must not
    -- bring the unedited original back
    CREATE TABLE IF NOT EXISTS was_known (
        name TEXT NOT NULL,
        size INTEGER NOT NULL,
        PRIMARY KEY(name, size)
    );";

/// Runs `f` as one change: its own transaction, or a savepoint inside the
/// caller's. (Immediate, so it waits for another writer instead of failing
/// half way through.)
pub(crate) fn atomic<T>(c: &Connection, f: impl FnOnce(&Connection) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let (begin, commit, undo) = if c.is_autocommit() {
        ("BEGIN IMMEDIATE", "COMMIT", "ROLLBACK")
    } else {
        ("SAVEPOINT atomic", "RELEASE atomic", "ROLLBACK TO atomic; RELEASE atomic")
    };
    c.execute_batch(begin)?;
    // (also undone if `f` panics)
    struct Undo<'a>(&'a Connection, &'static str, bool);
    impl Drop for Undo<'_> {
        fn drop(&mut self) {
            if self.2 {
                let _ = self.0.execute_batch(self.1);
            }
        }
    }
    let mut guard = Undo(c, undo, true);
    let v = f(c)?;
    c.execute_batch(commit)?;
    guard.2 = false;
    Ok(v)
}

// ---------------------------------------------------------------- locks and people follow the key

type KeyState = (bool, Vec<(String, i64)>);

fn key_state(c: &Connection, key: &str) -> anyhow::Result<KeyState> {
    let locked = c.query_row("SELECT EXISTS(SELECT 1 FROM locked WHERE media_key=?1)", [key], |r| r.get(0))?;
    let edits = c
        .prepare_cached("SELECT name, added FROM people_edits WHERE media_key=?1 ORDER BY name")?
        .query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok((locked, edits))
}

/// A key only this file has.
fn own_key(c: &Connection, id: i64, key: &str) -> anyhow::Result<String> {
    let k: String = c.query_row("SELECT ?2 || '#' || root_id || ':' || lower(rel_path) FROM media WHERE id=?1", params![id, key], |r| r.get(0))?;
    c.execute("UPDATE media SET dedupe_key=?2 WHERE id=?1", params![id, k])?;
    Ok(k)
}

/// Row `id` had the key `old` and may have another now: the lock and the
/// people edits go with it (copied while another row still has `old`). Keys
/// are size and time, so another item can have the new one: unless its lock
/// and people edits are the same, this row gets a key of its own, so that
/// neither takes the other's. Call inside the change that moved the key.
pub(crate) fn carry_key(c: &Connection, id: i64, old: &str) -> anyhow::Result<()> {
    let new: Option<String> = c.query_row("SELECT dedupe_key FROM media WHERE id=?1", [id], |r| r.get(0)).optional()?;
    let Some(mut new) = new.filter(|n| n != old) else { return Ok(()) };
    let (mine, theirs) = (key_state(c, old)?, key_state(c, &new)?);
    let empty = |s: &KeyState| !s.0 && s.1.is_empty();
    if empty(&mine) && empty(&theirs) {
        return Ok(());
    }
    let taken: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM media WHERE dedupe_key=?1 AND id<>?2)", params![new, id], |r| r.get(0))?;
    if taken && mine != theirs {
        new = own_key(c, id, &new)?;
    }
    if mine.0 {
        c.execute("INSERT OR IGNORE INTO locked(media_key) VALUES (?1)", [&new])?;
    }
    for (name, added) in &mine.1 {
        c.execute("INSERT OR REPLACE INTO people_edits(media_key, name, added) VALUES (?1, ?2, ?3)", params![new, name, added])?;
    }
    let still_used: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM media WHERE dedupe_key=?1)", [old], |r| r.get(0))?;
    if !still_used {
        c.execute("DELETE FROM locked WHERE media_key=?1", [old])?;
        c.execute("DELETE FROM people_edits WHERE media_key=?1", [old])?;
    }
    Ok(())
}

/// The videos of a locked Live Photo are locked too, so they stay hidden if
/// an edit un-pairs them (half done, or a scan in the middle of it).
fn lock_videos(c: &Connection, still: i64) -> anyhow::Result<()> {
    let videos: Vec<(i64, String)> = c
        .prepare(
            "SELECT v.id, v.dedupe_key FROM media s JOIN media v ON v.live_of = s.id
             WHERE s.id=?1 AND EXISTS (SELECT 1 FROM locked l WHERE l.media_key = s.dedupe_key)
               AND NOT EXISTS (SELECT 1 FROM locked l WHERE l.media_key = v.dedupe_key)",
        )?
        .query_map([still], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (id, mut key) in videos {
        // an unrelated item on the same key must not be locked with it
        let shared: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM media WHERE dedupe_key=?1 AND id<>?2 AND live_of IS NULL)", params![key, id], |r| r.get(0))?;
        if shared {
            key = own_key(c, id, &key)?;
        }
        c.execute("INSERT OR IGNORE INTO locked(media_key) VALUES (?1)", [&key])?;
    }
    Ok(())
}

// ---------------------------------------------------------------- the owner's values over the rows

/// The writes of `apply_user_meta`, for one row or all, without moving locks
/// (the caller does, with `carry_key`).
pub(crate) fn put_user_meta(c: &Connection, id: Option<i64>) -> anyhow::Result<()> {
    let one = if id.is_some() { " AND media.id = ?1" } else { "" };
    let args: Vec<i64> = id.into_iter().collect();
    // (`u.rel_path` first: its NOCASE decides the comparison)
    let date = format!(
        "UPDATE media SET
            dedupe_key = CASE WHEN media.taken = u.taken OR media.dedupe_key LIKE 'made:%' THEN media.dedupe_key
                              ELSE media.size || ':' || u.taken END,
            taken = u.taken, tz_offset_s = COALESCE(u.tz_off, media.tz_offset_s), taken_src = COALESCE(u.src, 'json'),
            exif_local = NULL, exif_off = NULL
         FROM user_meta u WHERE u.root_id = media.root_id AND u.rel_path = media.rel_path AND u.taken IS NOT NULL{one}"
    );
    c.prepare_cached(&date)?.execute(rusqlite::params_from_iter(&args))?;
    let place = format!(
        "UPDATE media SET lat = u.lat, lon = u.lon, alt = u.alt
         FROM user_meta u WHERE u.root_id = media.root_id AND u.rel_path = media.rel_path AND (u.held OR u.lat IS NOT NULL){one}"
    );
    c.prepare_cached(&place)?.execute(rusqlite::params_from_iter(&args))?;
    Ok(())
}

/// Puts `user_meta` over `media`: the owner's dates and places win over what
/// the .json files, EXIF and file times say. A lock or people edit follows a
/// row whose key changes. Safe at any time, and inside a transaction.
pub fn apply_user_meta(c: &Connection) -> anyhow::Result<()> {
    atomic(c, |c| {
        let moving: Vec<(i64, String)> = c
            .prepare(
                "SELECT media.id, media.dedupe_key FROM media, user_meta u
                 WHERE u.root_id = media.root_id AND u.rel_path = media.rel_path AND u.taken IS NOT NULL AND media.taken <> u.taken",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        put_user_meta(c, None)?;
        for (id, old) in moving {
            carry_key(c, id, &old)?;
        }
        Ok(())
    })
}

// ---------------------------------------------------------------- finding files

/// `(root_id, rel_path)` of a file, under each root's present place or last
/// known path.
fn rels_of(c: &Connection, path: &Path) -> anyhow::Result<Vec<(i64, String)>> {
    let roots: Vec<(i64, String, String, String)> = c
        .prepare("SELECT id, volume, rel, last_path FROM roots")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let full = path.to_string_lossy().replace('\\', "/");
    let lower = full.to_lowercase();
    let mut out = Vec::new();
    for (id, vol, rel, last) in roots {
        let now = volume::current_root(&vol, &rel, &last).map(|p| p.to_string_lossy().into_owned());
        for base in now.into_iter().chain([last]) {
            let base = base.replace('\\', "/").trim_end_matches('/').to_lowercase() + "/";
            if let Some(r) = lower.starts_with(&base).then(|| full.get(base.len()..)).flatten() {
                out.push((id, r.to_string()));
                break;
            }
        }
    }
    Ok(out)
}

/// `id` and the other rows that are the very same file (roots inside roots).
fn twins(c: &Connection, id: i64) -> anyhow::Result<Vec<i64>> {
    let (last, rel): (String, String) = c.query_row("SELECT r.last_path, m.rel_path FROM media m JOIN roots r ON r.id = m.root_id WHERE m.id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let mut out = vec![id];
    for (root, rel) in rels_of(c, &Path::new(&last).join(rel))? {
        let other: Option<i64> = c.query_row("SELECT id FROM media WHERE root_id=?1 AND rel_path=?2 COLLATE NOCASE", params![root, rel], |r| r.get(0)).optional()?;
        if let Some(o) = other.filter(|o| !out.contains(o)) {
            out.push(o);
        }
    }
    Ok(out)
}

/// Size and modified time of a file, as the scanner records them.
pub fn file_stat(p: &Path) -> anyhow::Result<(i64, i64)> {
    let md = std::fs::metadata(p)?;
    let mtime = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
    Ok((md.len() as i64, mtime))
}

// ---------------------------------------------------------------- what an edit of one item writes

/// A file an edit of one item has to write.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    /// The library row; None for a copy in a Takeout album folder.
    pub id: Option<i64>,
    pub path: PathBuf,
    /// Its own .json (or one shared only with other targets and their
    /// neighbours). None: it has none, or only another file's on loan, which
    /// must not be written.
    pub json: Option<PathBuf>,
    /// A Live Photo's video: its seconds after the still (else 0). Give it
    /// the still's time plus this, so they still pair.
    pub live_gap: i64,
}

#[derive(Clone)]
struct Row {
    id: i64,
    root: i64,
    rel: String,
    video: bool,
    taken: i64,
    json: Option<String>,
    kind: String,
    live_of: Option<i64>,
    binned: bool,
}

const ROW: &str = "SELECT m.id, m.root_id, m.rel_path, m.is_video, m.taken, m.json_path, m.match_kind, m.live_of,
    EXISTS (SELECT 1 FROM binned b WHERE b.root_id = m.root_id AND b.rel_path = m.rel_path)
    FROM media m";

fn rows(c: &Connection, cond: &str, args: impl rusqlite::Params) -> anyhow::Result<Vec<Row>> {
    let mut st = c.prepare(&format!("{ROW} WHERE {cond} ORDER BY m.root_id, m.rel_path"))?;
    let v = st
        .query_map(args, |r| {
            Ok(Row {
                id: r.get(0)?,
                root: r.get(1)?,
                rel: r.get(2)?,
                video: r.get(3)?,
                taken: r.get(4)?,
                json: r.get(5)?,
                kind: r.get(6)?,
                live_of: r.get(7)?,
                binned: r.get(8)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(v)
}

/// Where each root is now (None: its drive is away).
#[derive(Default)]
struct Roots(HashMap<i64, Option<PathBuf>>);

impl Roots {
    fn path(&mut self, c: &Connection, root: i64, rel: &str) -> anyhow::Result<Option<PathBuf>> {
        if let std::collections::hash_map::Entry::Vacant(e) = self.0.entry(root) {
            let (vol, r, last): (String, String, String) = c.query_row("SELECT volume, rel, last_path FROM roots WHERE id=?1", [root], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            e.insert(volume::current_root(&vol, &r, &last));
        }
        Ok(self.0[&root].as_ref().map(|b| b.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))))
    }
}

/// The file name without a "-edited" (the matcher's rule), lower case.
fn unedited(rel: &str) -> String {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_lowercase();
    let (stem, ext) = matcher::split_ext(&name);
    match stem.rfind("-edited") {
        Some(i) => format!("{}{}{ext}", &stem[..i], &stem[i + 7..]),
        None => name.clone(),
    }
}

fn norm(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/").to_lowercase()
}

fn same_bytes(a: &Path, b: &Path) -> bool {
    let run = || -> std::io::Result<bool> {
        let (mut a, mut b) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
        if a.metadata()?.len() != b.metadata()?.len() {
            return Ok(false);
        }
        let (mut x, mut y) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
        loop {
            let n = a.read(&mut x)?;
            if n == 0 {
                return Ok(true);
            }
            b.read_exact(&mut y[..n])?;
            if x[..n] != y[..n] {
                return Ok(false);
            }
        }
    };
    run().unwrap_or(false)
}

/// Kinds of match where the .json is the file's own, not one on loan.
fn own_match(kind: &str) -> bool {
    matches!(kind, "exact" | "counter" | "truncated" | "title")
}

struct Found {
    target: Target,
    row: Option<Row>,
}

#[derive(Default)]
struct Targets {
    list: Vec<Found>,
    /// Paths listed, or never to be (in the Trash).
    seen: HashSet<String>,
}

impl Targets {
    fn add(&mut self, path: PathBuf, row: Option<Row>, json: Option<PathBuf>, live_gap: i64) {
        if row.as_ref().is_some_and(|r| r.binned) {
            self.seen.insert(norm(&path));
        } else if path.is_file() && self.seen.insert(norm(&path)) {
            let id = row.as_ref().map(|r| r.id);
            self.list.push(Found { target: Target { id, path, json, live_gap }, row });
        }
    }
}

/// Every file an edit of `media_id` must write: the item (a Live Photo's
/// video leads to its still), its video, the original / "-edited" partner
/// sharing its .json, byte-identical copies in the library, and ones in the
/// album folders beside "Photos from …". Not files in the Trash, nor copies
/// on a drive that is away (they can't be compared). Only reads. An error
/// when the item's own file can't be reached.
pub fn edit_targets(c: &Connection, media_id: i64) -> anyhow::Result<Vec<Target>> {
    let one = |id: i64| -> anyhow::Result<Row> { rows(c, "m.id = ?1", [id])?.pop().ok_or_else(|| anyhow::anyhow!("not in the library")) };
    let mut item = one(media_id)?;
    if let Some(still) = item.live_of {
        item = one(still)?;
    }
    let mut roots = Roots::default();
    let path = roots.path(c, item.root, &item.rel)?;
    let path = path.filter(|p| p.is_file()).ok_or_else(|| anyhow::anyhow!("{} is not there (is its drive connected?)", item.rel))?;
    let mut t = Targets::default();
    if item.binned {
        return Ok(Vec::new());
    }
    t.add(path, Some(item.clone()), None, 0);

    // the partner sharing its .json
    let mut stills = vec![item.clone()];
    if let Some(j) = &item.json {
        for p in rows(c, "m.root_id = ?1 AND m.json_path = ?2", params![item.root, j])? {
            let dir = |r: &str| r.rsplit_once('/').map(|x| x.0.to_lowercase());
            if p.id != item.id && p.live_of.is_none() && dir(&p.rel) == dir(&item.rel) && unedited(&p.rel) == unedited(&item.rel) {
                if let Some(path) = roots.path(c, p.root, &p.rel)? {
                    t.add(path, Some(p.clone()), None, 0);
                    stills.push(p);
                }
            }
        }
    }
    for s in &stills {
        for v in rows(c, "m.live_of = ?1", [s.id])? {
            if let Some(path) = roots.path(c, v.root, &v.rel)? {
                let gap = v.taken - s.taken;
                t.add(path, Some(v), None, gap);
            }
        }
    }

    // byte-identical copies in the library (and a copied still's video)
    let mut i = 0;
    let originals = t.list.len();
    while i < originals {
        let (path, gap, video) = (t.list[i].target.path.clone(), t.list[i].target.live_gap, t.list[i].row.as_ref().is_some_and(|r| r.video));
        i += 1;
        let size = std::fs::metadata(&path)?.len() as i64;
        for copy in rows(c, "m.size = ?1 AND m.is_video = ?2", params![size, video])? {
            let Some(p) = roots.path(c, copy.root, &copy.rel)? else { continue };
            if t.seen.contains(&norm(&p)) || !same_bytes(&path, &p) {
                continue;
            }
            t.add(p, Some(copy.clone()), None, gap);
            for v in rows(c, "m.live_of = ?1", [copy.id])? {
                if let Some(path) = roots.path(c, v.root, &v.rel)? {
                    let gap = v.taken - copy.taken;
                    t.add(path, Some(v), None, gap);
                }
            }
        }
    }

    album_copies(&mut t)?;

    // each library file's own .json
    let ids: HashSet<i64> = t.list.iter().filter_map(|f| f.row.as_ref().map(|r| r.id)).collect();
    for f in &mut t.list {
        let Some(r) = &f.row else { continue };
        let Some(j) = &r.json else { continue };
        if !own_match(&r.kind) {
            let owners: Vec<Row> = rows(c, "m.root_id = ?1 AND m.json_path = ?2", params![r.root, j])?.into_iter().filter(|o| own_match(&o.kind)).collect();
            if !owners.is_empty() && !owners.iter().any(|o| ids.contains(&o.id)) {
                continue;
            }
        }
        f.target.json = roots.path(c, r.root, j)?.filter(|p| p.is_file());
    }
    Ok(t.list.into_iter().map(|f| f.target).collect())
}

/// Copies in the album folders of the Takeouts the targets are in.
fn album_copies(t: &mut Targets) -> anyhow::Result<()> {
    // takeout root -> (file to compare with, its size, its live gap)
    let mut wanted: HashMap<PathBuf, Vec<(PathBuf, u64, i64)>> = HashMap::new();
    for f in &t.list {
        let p = &f.target.path;
        let year = p.ancestors().skip(1).find(|a| a.file_name().is_some_and(|n| n.to_string_lossy().starts_with(scan::FOLDER_PREFIX)));
        if let Some(root) = year.and_then(Path::parent) {
            wanted.entry(root.to_path_buf()).or_default().push((p.clone(), std::fs::metadata(p)?.len(), f.target.live_gap));
        }
    }
    let mut wanted: Vec<_> = wanted.into_iter().collect();
    wanted.sort();
    for (root, want) in wanted {
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        let hidden = scan::phone_locked(&root).is_some();
        let mut albums: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                e.file_type().is_ok_and(|k| k.is_dir()) && !n.starts_with(scan::FOLDER_PREFIX) && n != scan::LOCKED_FOLDER && !(hidden && n.eq_ignore_ascii_case(scan::PHONE_LOCKED))
            })
            .map(|e| e.path())
            .collect();
        albums.sort();
        for dir in albums {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            let (mut media, mut jsons, mut same) = (Vec::new(), Vec::new(), Vec::new());
            for e in entries.flatten() {
                let Ok(md) = e.metadata() else { continue };
                if !md.is_file() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                if matcher::is_json(&name) {
                    jsons.push(name);
                } else if matcher::is_media(&name) {
                    let p = e.path();
                    if let Some(w) = want.iter().find(|w| w.1 == md.len() && !t.seen.contains(&norm(&p)) && same_bytes(&w.0, &p)) {
                        same.push((name.clone(), w.2));
                    }
                    media.push(name);
                }
            }
            if same.is_empty() {
                continue;
            }
            media.sort();
            jsons.sort();
            same.sort();
            let titles: Vec<Option<String>> = jsons.iter().map(|j| std::fs::read(dir.join(j)).ok().and_then(|b| crate::sidecar::parse(&b).ok()).and_then(|s| s.title)).collect();
            let m = files::match_folder(&dir, &media, &jsons, &titles);
            let ours: HashSet<&str> = same.iter().map(|s| s.0.as_str()).collect();
            for (name, gap) in &same {
                let Some(at) = media.iter().position(|n| n == name) else { continue };
                let json = m[at].0.filter(|&j| {
                    let owners: Vec<&str> = media.iter().zip(&m).filter(|(_, x)| x.0 == Some(j) && own_match(x.1.as_str())).map(|(n, _)| n.as_str()).collect();
                    own_match(m[at].1.as_str()) || owners.is_empty() || owners.iter().any(|o| ours.contains(o))
                });
                t.add(dir.join(name), None, json.map(|j| dir.join(&jsons[j])), *gap);
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- recording an edit

/// Before a .json is written: the other library files that use it keep the
/// date, offset and place they have now (`user_meta`, pinned). Their files
/// aren't written. Returns how many. Call for each target .json.
pub fn pin_others(c: &Connection, json: &Path, target_ids: &[i64]) -> anyhow::Result<usize> {
    atomic(c, |c| {
        let mut skip = HashSet::new();
        for &id in target_ids {
            skip.extend(twins(c, id)?);
        }
        let mut n = 0;
        for (root, rel) in rels_of(c, json)? {
            let users: Vec<i64> = c
                .prepare("SELECT id FROM media WHERE root_id=?1 AND json_path=?2 COLLATE NOCASE")?
                .query_map(params![root, rel], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            for id in users.into_iter().filter(|id| !skip.contains(id)) {
                // (what an earlier edit or pin set stays; only gaps are filled)
                n += c.execute(
                    "INSERT INTO user_meta(root_id, rel_path, taken, tz_off, lat, lon, alt, src, held, pinned)
                     SELECT root_id, rel_path, taken, tz_offset_s, lat, lon, alt, taken_src, 1, 1 FROM media WHERE id=?1
                     ON CONFLICT(root_id, rel_path) DO UPDATE SET
                        tz_off = CASE WHEN user_meta.taken IS NULL THEN excluded.tz_off ELSE user_meta.tz_off END,
                        src = CASE WHEN user_meta.taken IS NULL THEN excluded.src ELSE user_meta.src END,
                        taken = COALESCE(user_meta.taken, excluded.taken),
                        lat = CASE WHEN user_meta.held THEN user_meta.lat ELSE excluded.lat END,
                        lon = CASE WHEN user_meta.held THEN user_meta.lon ELSE excluded.lon END,
                        alt = CASE WHEN user_meta.held THEN user_meta.alt ELSE excluded.alt END,
                        held = 1",
                    [id],
                )?;
            }
        }
        Ok(n)
    })
}

fn remember_size(c: &Connection, rel: &str, size: i64) -> anyhow::Result<()> {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_lowercase();
    c.execute("INSERT OR IGNORE INTO was_known(name, size) VALUES (?1, ?2)", params![name, size])?;
    Ok(())
}

/// Call with the targets' ids before writing any file: remembers their sizes
/// for the phone backup (a scan may see the new files before `meta_edited`)
/// and locks the videos of locked Live Photos.
pub fn edit_begin(c: &Connection, ids: &[i64]) -> anyhow::Result<()> {
    atomic(c, |c| {
        for &id in ids {
            let row: Option<(String, i64)> = c.query_row("SELECT rel_path, size FROM media WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            if let Some((rel, size)) = row {
                remember_size(c, &rel, size)?;
                lock_videos(c, id)?;
            }
        }
        Ok(())
    })
}

/// Records that the files of row `id` now say `when` / `place` (None: not
/// changed by this edit). `size`, `mtime`: the media file as it is now
/// (`file_stat`); `json`, `json_mtime`: its own .json if one was written or
/// created (beside the file). Updates the row and `user_meta`, takes the
/// lock and people edits to the new key, in one change; the same call again
/// changes nothing.
#[allow(clippy::too_many_arguments)]
pub fn meta_edited(c: &Connection, id: i64, when: Option<When>, place: Option<(f64, f64)>, size: i64, mtime: i64, json: Option<&Path>, json_mtime: Option<i64>) -> anyhow::Result<()> {
    atomic(c, |c| {
        anyhow::ensure!(c.query_row("SELECT EXISTS(SELECT 1 FROM media WHERE id=?1)", [id], |r| r.get::<_, bool>(0))?, "not in the library any more");
        for id in twins(c, id)? {
            edited_row(c, id, when, place, size, mtime, json, json_mtime)?;
        }
        // made files take the new values
        if c.query_row("SELECT EXISTS(SELECT 1 FROM derived)", [], |r| r.get::<_, bool>(0))? {
            crate::db::apply_derived(c)?;
        }
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
fn edited_row(c: &Connection, id: i64, when: Option<When>, place: Option<(f64, f64)>, size: i64, mtime: i64, json: Option<&Path>, json_mtime: Option<i64>) -> anyhow::Result<()> {
    let (root, rel, old_size, old_taken, old_key, old_json): (i64, String, i64, i64, String, Option<String>) = c.query_row(
        "SELECT root_id, rel_path, size, taken, dedupe_key, json_path FROM media WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
    )?;
    if size != old_size {
        remember_size(c, &rel, old_size)?;
    }
    if when.is_some() || place.is_some() {
        c.execute(
            "INSERT INTO user_meta(root_id, rel_path, taken, tz_off, lat, lon, held, pinned)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)
             ON CONFLICT(root_id, rel_path) DO UPDATE SET
                pinned = 0,
                -- a held date keeps its time; the new place decides its offset
                tz_off = CASE WHEN excluded.taken IS NOT NULL THEN excluded.tz_off
                              WHEN excluded.held AND user_meta.src IN ('json', 'mtime') THEN NULL ELSE user_meta.tz_off END,
                src = CASE WHEN excluded.taken IS NOT NULL THEN NULL ELSE user_meta.src END,
                taken = COALESCE(excluded.taken, user_meta.taken),
                lat = CASE WHEN excluded.held THEN excluded.lat ELSE user_meta.lat END,
                lon = CASE WHEN excluded.held THEN excluded.lon ELSE user_meta.lon END,
                alt = CASE WHEN excluded.held THEN NULL ELSE user_meta.alt END,
                held = user_meta.held OR excluded.held",
            params![root, rel, when.map(|w| w.utc), when.map(|w| w.off), place.map(|p| p.0), place.map(|p| p.1), place.is_some()],
        )?;
    }
    c.execute("UPDATE media SET size=?2, mtime=?3 WHERE id=?1", params![id, size, mtime])?;
    if let Some(j) = json {
        let name = j.file_name().and_then(|n| n.to_str()).ok_or_else(|| anyhow::anyhow!("unreadable .json name"))?;
        let jrel = match rel.rsplit_once('/') {
            Some((dir, _)) => format!("{dir}/{name}"),
            None => name.to_string(),
        };
        if old_json.as_ref().is_some_and(|o| o.to_lowercase() == jrel.to_lowercase()) {
            c.execute("UPDATE media SET json_mtime=?2 WHERE id=?1", params![id, json_mtime])?;
        } else {
            // one just created: the scanner will match it by its exact name
            c.execute(
                "UPDATE media SET json_path=?2, json_mtime=?3, match_kind='exact', src_folder=COALESCE(src_folder, '') WHERE id=?1",
                params![id, jrel, json_mtime],
            )?;
        }
    }
    put_user_meta(c, Some(id))?;
    // only the place changed, on a date that isn't fixed: its zone is new
    if let (Some((la, lo)), None) = (place, when) {
        let free: Option<i64> = c
            .query_row(
                "SELECT m.taken FROM media m WHERE m.id=?1 AND m.exif_local IS NULL AND m.exif_off IS NULL
                 AND NOT EXISTS (SELECT 1 FROM user_meta u WHERE u.root_id = m.root_id AND u.rel_path = m.rel_path AND u.tz_off IS NOT NULL)",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(taken) = free {
            c.execute("UPDATE media SET tz_offset_s=?2 WHERE id=?1", params![id, tz::offset_at(tz::zone_at(la, lo), taken)])?;
        }
    }
    let (taken, key): (i64, String) = c.query_row("SELECT taken, dedupe_key FROM media WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if key == old_key && !key.starts_with("made:") && (size != old_size || taken != old_taken) {
        c.execute("UPDATE media SET dedupe_key=?2 WHERE id=?1", params![id, format!("{size}:{taken}")])?;
    }
    carry_key(c, id, &old_key)?;
    lock_videos(c, id)
}

// ---------------------------------------------------------------- taking an edit back

/// The columns of `media` an edit can change. The last three describe the
/// file itself.
const EDITED: [&str; 15] = ["taken", "tz_offset_s", "taken_src", "exif_local", "exif_off", "lat", "lon", "alt", "json_path", "json_mtime", "match_kind", "src_folder", "size", "mtime", "dedupe_key"];
const OF_THE_FILE: usize = 3;

/// A row as it was before an edit.
#[derive(Clone, Debug)]
pub struct EditRow {
    id: i64,
    root: i64,
    rel: String,
    /// `EDITED`, in order.
    vals: Vec<Value>,
    /// Its `user_meta` row (every column), if it had one.
    user: Option<Vec<Value>>,
    /// The row's own file is written by the edit: `needs` starts with it.
    own: bool,
    /// The files whose going back brings the row back.
    needs: Vec<PathBuf>,
}

impl EditRow {
    pub fn id(&self) -> i64 {
        self.id
    }

    /// The edit made `file` for `media`: the row needs that gone too.
    pub fn also_needs(&mut self, media: &Path, file: &Path) {
        if self.own && self.needs.first().is_some_and(|m| m == media) {
            self.needs.push(file.to_path_buf());
        }
    }

    /// The memory it holds, roughly.
    pub fn size(&self) -> usize {
        256 + self.rel.len() + self.vals.iter().chain(self.user.iter().flatten()).map(|v| if let Value::Text(t) = v { t.len() + 32 } else { 32 }).sum::<usize>()
    }
}

fn user_row(c: &Connection, root: i64, rel: &str) -> anyhow::Result<Option<Vec<Value>>> {
    let mut st = c.prepare_cached("SELECT * FROM user_meta WHERE root_id=?1 AND rel_path=?2")?;
    let n = st.column_count();
    Ok(st.query_row(params![root, rel], |r| (0..n).map(|i| r.get(i)).collect()).optional()?)
}

fn read_row(c: &Connection, id: i64, own: bool, needs: Vec<PathBuf>) -> anyhow::Result<EditRow> {
    let (root, rel): (i64, String) = c.query_row("SELECT root_id, rel_path FROM media WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let vals = c.query_row(&format!("SELECT {} FROM media WHERE id=?1", EDITED.join(", ")), [id], |r| (0..EDITED.len()).map(|i| r.get(i)).collect::<Result<_, _>>())?;
    let user = user_row(c, root, &rel)?;
    Ok(EditRow { id, root, rel, vals, user, own, needs })
}

/// Every row an edit of `files` (library id, media file, its .json) can
/// change: theirs and their twins', those `pin_others` pins for a .json, and
/// the files made from any of them. Call before the first write.
pub fn edit_snapshot(c: &Connection, files: &[(Option<i64>, PathBuf, Option<PathBuf>)]) -> anyhow::Result<Vec<EditRow>> {
    let mut out: Vec<EditRow> = Vec::new();
    let mut seen: HashMap<i64, usize> = HashMap::new();
    for (id, media, json) in files {
        let Some(id) = *id else { continue };
        for id in twins(c, id)? {
            if let std::collections::hash_map::Entry::Vacant(e) = seen.entry(id) {
                e.insert(out.len());
                out.push(read_row(c, id, true, std::iter::once(media.clone()).chain(json.clone()).collect())?);
            }
        }
    }
    for json in files.iter().filter_map(|f| f.2.as_ref()) {
        for (root, rel) in rels_of(c, json)? {
            let users: Vec<i64> = c
                .prepare("SELECT id FROM media WHERE root_id=?1 AND json_path=?2 COLLATE NOCASE")?
                .query_map(params![root, rel], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            for id in users {
                match seen.get(&id) {
                    Some(&i) => {
                        if !out[i].own && !out[i].needs.contains(json) {
                            out[i].needs.push(json.clone());
                        }
                    }
                    None => {
                        seen.insert(id, out.len());
                        out.push(read_row(c, id, false, vec![json.clone()])?);
                    }
                }
            }
        }
    }
    // made files (and ones made from those)
    let mut i = 0;
    while i < out.len() {
        let made: Vec<i64> = c
            .prepare_cached(
                "SELECT m.id FROM media s
                 CROSS JOIN derived d ON d.root_id = s.root_id AND d.src_rel = s.rel_path COLLATE BINARY
                 CROSS JOIN media m ON m.root_id = d.root_id AND m.rel_path = d.rel_path COLLATE BINARY
                 WHERE s.id = ?1",
            )?
            .query_map([out[i].id], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for id in made {
            if let std::collections::hash_map::Entry::Vacant(e) = seen.entry(id) {
                e.insert(out.len());
                let needs = out[i].needs.clone();
                out.push(read_row(c, id, false, needs)?);
            }
        }
        i += 1;
    }
    Ok(out)
}

/// Puts the snapshotted columns and `user_meta` rows back, in one change;
/// locks and people edits follow the key, everything else stays. `put_back`,
/// for a file: None, the edit didn't write it; true, it is as it was again;
/// false, it couldn't be put back.
pub fn edit_restore(c: &Connection, rows: &[EditRow], put_back: &dyn Fn(&Path) -> Option<bool>) -> anyhow::Result<()> {
    atomic(c, |c| {
        for row in rows {
            let held = row.needs.iter().any(|p| put_back(p) == Some(false));
            // (`all`: the file's size, time and key too)
            let all = if row.own {
                let Some(media) = row.needs.first().filter(|p| put_back(p) == Some(true)) else { continue };
                if held {
                    // its .json still has the new values: the row keeps them,
                    // and only learns what the file is now
                    let (size, mtime) = file_stat(media)?;
                    c.execute("UPDATE media SET size=?2, mtime=?3 WHERE id=?1 AND rel_path=?4", params![row.id, size, mtime, row.rel])?;
                    continue;
                }
                true
            } else {
                // a neighbour edited on its own since keeps that
                let edited_since = |u: &Option<Vec<Value>>| u.as_ref().is_some_and(|u| u.last() == Some(&Value::Integer(0)));
                if held || (edited_since(&user_row(c, row.root, &row.rel)?) && !edited_since(&row.user)) {
                    continue;
                }
                false
            };
            let old: Option<String> = c
                .query_row("SELECT dedupe_key FROM media WHERE id=?1 AND root_id=?2 AND rel_path=?3", params![row.id, row.root, row.rel], |r| r.get(0))
                .optional()?;
            // gone, or moved, since
            let Some(old) = old else { continue };
            let n = if all { EDITED.len() } else { EDITED.len() - OF_THE_FILE };
            let set: Vec<String> = EDITED[..n].iter().enumerate().map(|(i, col)| format!("{col}=?{}", i + 2)).collect();
            let args = std::iter::once(Value::Integer(row.id)).chain(row.vals[..n].iter().cloned());
            c.execute(&format!("UPDATE media SET {} WHERE id=?1", set.join(", ")), rusqlite::params_from_iter(args))?;
            c.execute("DELETE FROM user_meta WHERE root_id=?1 AND rel_path=?2", params![row.root, row.rel])?;
            if let Some(u) = &row.user {
                let marks = (1..=u.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ");
                c.execute(&format!("INSERT INTO user_meta VALUES ({marks})"), rusqlite::params_from_iter(u.iter()))?;
            }
            carry_key(c, row.id, &old)?;
        }
        Ok(())
    })
}

// ---------------------------------------------------------------- a new place without a new date

/// An item's clock, as far as a change of place is concerned.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clock {
    pub utc: i64,
    pub off: i32,
    /// The owner set this date.
    pub owners: bool,
    /// The camera's wall clock, when the date is from it and it noted no offset.
    pub camera: Option<i64>,
}

impl Clock {
    /// The date to write along with a new place (lat, lon) when the owner
    /// didn't ask for one. Some: the wall clock stays (the owner's own date,
    /// or a camera clock with no offset), in the new place's zone; write it
    /// to every target (`utc + live_gap`) and pass it to `meta_edited`.
    /// None: the UTC time stays; write and pass no date.
    pub fn moved_to(&self, place: (f64, f64)) -> Option<When> {
        let wall = match (self.owners, self.camera) {
            (true, _) => self.utc + self.off as i64,
            (false, Some(local)) => local,
            _ => return None,
        };
        let zone = tz::zone_at(place.0, place.1);
        // whole minutes: old dates have zones with odd seconds
        let off = tz::offset_at(zone, tz::local_to_utc(zone, wall)) / 60 * 60;
        Some(When { utc: wall - off as i64, off })
    }
}

/// The clock of row `media_id` (a Live Photo's: ask with the still).
pub fn clock(c: &Connection, media_id: i64) -> anyhow::Result<Clock> {
    Ok(c.query_row(
        "SELECT m.taken, COALESCE(m.tz_offset_s, 0),
            EXISTS (SELECT 1 FROM user_meta u WHERE u.root_id = m.root_id AND u.rel_path = m.rel_path AND u.taken IS NOT NULL AND u.src IS NULL),
            CASE WHEN m.taken_src = 'exif' AND m.exif_off IS NULL THEN m.exif_local END
         FROM media m WHERE m.id=?1",
        [media_id],
        |r| Ok(Clock { utc: r.get(0)?, off: r.get(1)?, owners: r.get(2)?, camera: r.get(3)? }),
    )?)
}

#[cfg(test)]
mod tests;

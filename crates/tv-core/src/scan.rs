//! Read-only scan of a Takeout root into the library database.
//! Only top-level folders named `Photos from ...` are indexed.

use crate::{matcher, sidecar, snapchat, volume};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const FOLDER_PREFIX: &str = "Photos from";
pub const LOCKED_FOLDER: &str = "Locked Folder";
/// Where a phone backup puts the phone's hidden photos.
pub const PHONE_LOCKED: &str = "locked";

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub dirs: usize,
    pub media: usize,
    pub videos: usize,
    pub unchanged: usize,
    pub by_kind: HashMap<&'static str, usize>,
    pub json_total: usize,
    pub json_orphans: usize,
    pub json_parse_errors: usize,
    pub with_geo: usize,
    pub with_people: usize,
    pub other_files: usize,
    pub removed: usize,
    pub unmatched: Vec<PathBuf>,
    pub orphan_jsons: Vec<PathBuf>,
    /// Rows whose time-zone offset (or EXIF-derived UTC time) changed, and the time it took.
    pub tz_updated: usize,
    pub tz_ms: u128,
}

const VIDEO_EXTS: &[&str] = &["mp4", "mov", "m4v", "3gp", "avi", "mkv", "webm", "mts", "m2ts", "wmv", "mpg", "mpeg"];

fn is_video(name: &str) -> bool {
    let ext = matcher::split_ext(name).1.trim_start_matches('.').to_ascii_lowercase();
    VIDEO_EXTS.contains(&ext.as_str())
}

fn mtime_of(md: &std::fs::Metadata) -> i64 {
    md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Where the camera says it was taken: a photo's EXIF GPS, a video's
/// QuickTime location. (lat, lon, altitude)
pub fn file_gps(p: &Path, video: bool) -> Option<(f64, f64, Option<f64>)> {
    if video {
        if !crate::mp4::is_mp4_family(p) {
            return None;
        }
        return crate::mp4::facts(p)?.location;
    }
    crate::exif::read(p)?.gps
}

/// One-off, for libraries scanned before places were read from the files
/// themselves: GPS for rows with none (iPhone photos copied off the phone,
/// Takeout items whose .json has no place). Waits for a drive that isn't
/// connected (tried again next launch); true if any place was found.
pub fn migrate_gps(c: &mut Connection) -> anyhow::Result<bool> {
    let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    // (1: tz::migrate's EXIF dates are in; it runs first)
    if v != 1 {
        return Ok(false);
    }
    let rows: Vec<(i64, String, String, String, String, bool)> = c
        .prepare(
            "SELECT m.id, r.volume, r.rel, r.last_path, m.rel_path, m.is_video FROM media m JOIN roots r ON r.id = m.root_id
             WHERE m.lat IS NULL
               AND NOT EXISTS (SELECT 1 FROM user_meta u WHERE u.root_id = m.root_id AND u.rel_path = m.rel_path AND u.held)",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
        .collect::<Result<_, _>>()?;
    let mut roots: HashMap<(String, String, String), Option<PathBuf>> = HashMap::new();
    let mut all_reachable = true;
    let mut found = Vec::new();
    for (id, vol, rel, last, path, video) in rows {
        let root = roots.entry((vol.clone(), rel.clone(), last.clone())).or_insert_with(|| volume::current_root(&vol, &rel, &last)).clone();
        let Some(root) = root else {
            all_reachable = false;
            continue;
        };
        if let Some(g) = file_gps(&root.join(&path), video) {
            found.push((id, g));
        }
    }
    let tx = c.transaction()?;
    for (id, (la, lo, alt)) in &found {
        tx.execute("UPDATE media SET lat=?2, lon=?3, alt=?4, tz_offset_s=NULL WHERE id=?1 AND lat IS NULL", params![id, la, lo, alt])?;
    }
    if all_reachable {
        tx.execute_batch("PRAGMA user_version = 2")?;
    }
    tx.commit()?;
    if !found.is_empty() {
        // local times from the new places
        crate::tz::assign_offsets(c)?;
    }
    Ok(!found.is_empty())
}

/// A "Photos from …" folder.
fn is_year(e: &std::fs::DirEntry) -> bool {
    e.file_type().is_ok_and(|t| t.is_dir()) && e.file_name().to_string_lossy().starts_with(FOLDER_PREFIX)
}

/// Whether `d` is a Takeout export: "Photos from …" folders right in it.
pub(crate) fn is_export(d: &Path) -> bool {
    std::fs::read_dir(d).is_ok_and(|it| it.flatten().any(|e| is_year(&e)))
}

/// The export's folder of hidden phone photos. (A Takeout album that happens
/// to have the name has a metadata.json.)
pub(crate) fn phone_locked(export: &Path) -> Option<PathBuf> {
    let d = export.join(PHONE_LOCKED);
    (d.is_dir() && !d.join("metadata.json").is_file()).then_some(d)
}

/// What is indexed of the export at `d`, given its entries: the "Photos from …"
/// folders and the Locked Folder (not the album folders, which hold copies).
/// Empty when `d` is not an export.
fn export_dirs(d: &Path, entries: &[std::fs::DirEntry]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = entries.iter().filter(|e| is_year(e)).map(|e| e.path()).collect();
    // Takeout's Locked Folder: indexed, and kept locked (see db::lock_takeout_locked)
    if !out.is_empty() {
        let lf = d.join(LOCKED_FOLDER);
        if lf.is_dir() {
            out.push(lf);
        }
        out.extend(phone_locked(d));
    }
    out
}

/// Directories to index: `<export>/Photos from */**`, where the export is the
/// root itself or folders anywhere under it.
fn year_dirs(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let top: Vec<std::fs::DirEntry> = std::fs::read_dir(root)?.collect::<Result<_, _>>()?;
    let mut stack = export_dirs(root, &top);
    if stack.is_empty() {
        // not a Takeout export (a Camera Roll, a phone backup, a folder of
        // exports…): the folder itself and everything under it, skipping
        // hidden/system folders and ones that can't be read
        let mut walk = vec![root.to_path_buf()];
        while let Some(d) = walk.pop() {
            let Ok(it) = std::fs::read_dir(&d) else { continue };
            let entries: Vec<std::fs::DirEntry> = it.flatten().collect();
            let export = export_dirs(&d, &entries);
            if !export.is_empty() {
                stack.extend(export);
                continue;
            }
            // a Snapchat export: its snaps only, never the chats and account data
            if entries.iter().any(|e| e.file_name().eq_ignore_ascii_case(snapchat::DIR)) {
                if let Some(m) = snapchat::memories(&d) {
                    out.push(m);
                    continue;
                }
            }
            for e in &entries {
                let n = e.file_name().to_string_lossy().into_owned();
                if e.file_type().is_ok_and(|t| t.is_dir()) && !n.starts_with('.') && !n.starts_with('$') {
                    walk.push(e.path());
                }
            }
            out.push(d);
        }
    }
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)? {
            let e = e?;
            if e.file_type()?.is_dir() {
                stack.push(e.path());
            }
        }
        out.push(d);
    }
    out.sort();
    Ok(out)
}

/// The folder inside `p` that holds the "Photos from …" folders: `p` itself,
/// or one a few levels down (a picked Takeout extraction, `Takeout`, …).
pub fn takeout_root(p: &Path) -> Option<PathBuf> {
    let mut level = vec![p.to_path_buf()];
    for _ in 0..4 {
        let mut next = Vec::new();
        for d in level {
            if is_export(&d) {
                return Some(d);
            }
            if let Ok(it) = std::fs::read_dir(&d) {
                let mut subs: Vec<PathBuf> = it.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
                subs.sort();
                next.extend(subs);
            }
        }
        if next.len() > 400 {
            break;
        }
        level = next;
    }
    None
}

pub fn upsert_root(c: &Connection, root: &Path) -> anyhow::Result<i64> {
    let v = volume::resolve(root)?;
    let last = root.to_string_lossy();
    c.execute(
        "INSERT INTO roots(volume, rel, last_path) VALUES (?1, ?2, ?3)
         ON CONFLICT(volume, rel) DO UPDATE SET last_path = excluded.last_path",
        params![v.volume, v.rel, last],
    )?;
    Ok(c.query_row("SELECT id FROM roots WHERE volume=?1 AND rel=?2", params![v.volume, v.rel], |r| r.get(0))?)
}

fn person_id(c: &Connection, cache: &mut HashMap<String, i64>, name: &str) -> anyhow::Result<i64> {
    if let Some(&id) = cache.get(name) {
        return Ok(id);
    }
    c.execute("INSERT OR IGNORE INTO people(name) VALUES (?1)", [name])?;
    let id: i64 = c.query_row("SELECT id FROM people WHERE name=?1", [name], |r| r.get(0))?;
    cache.insert(name.to_string(), id);
    Ok(id)
}

/// Takeout's "Locked Folder" in roots indexed before it was read: scanned
/// now (and locked). Returns whether anything was added.
pub fn index_locked_folders(c: &mut Connection) -> anyhow::Result<bool> {
    let roots: Vec<(i64, String)> = c.prepare("SELECT id, last_path FROM roots")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    let mut added = false;
    for (id, path) in roots {
        let root = PathBuf::from(&path);
        let lf = root.join(LOCKED_FOLDER);
        if !lf.is_dir() {
            continue;
        }
        let have: i64 = c.query_row("SELECT COUNT(*) FROM media WHERE root_id=?1 AND rel_path LIKE 'Locked Folder/%'", [id], |r| r.get(0))?;
        if have > 0 {
            continue;
        }
        let st = scan_dirs(c, &root, &[lf], |_, _, _| {})?;
        added |= st.media > 0;
    }
    Ok(added)
}

/// Scan one root. `progress` gets (dirs done, dirs total, files processed so far).
/// Items indexed before the app read `localFolderName`: read it from their
/// .json once (unchanged files are otherwise never re-read).
fn fill_folders(c: &mut Connection, root: &Path, root_id: i64, mut progress: impl FnMut(usize)) -> anyhow::Result<usize> {
    let todo: Vec<(i64, String)> = c
        .prepare("SELECT id, json_path FROM media WHERE root_id=?1 AND src_folder IS NULL AND json_path IS NOT NULL")?
        .query_map([root_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let tx = c.transaction()?;
    for (i, (id, jp)) in todo.iter().enumerate() {
        if i % 500 == 0 {
            progress(i);
        }
        let folder = std::fs::read(root.join(jp)).ok().and_then(|b| sidecar::parse(&b).ok()).and_then(|s| s.folder).unwrap_or_default();
        tx.execute("UPDATE media SET src_folder=?1 WHERE id=?2", params![folder, id])?;
    }
    tx.commit()?;
    Ok(todo.len())
}

pub fn scan_root(c: &mut Connection, root: &Path, progress: impl FnMut(usize, usize, usize)) -> anyhow::Result<Stats> {
    let dirs = year_dirs(root)?;
    scan_in(c, root, dirs, true, progress)
}

/// Whether a full scan of `root` would index the folder `d`: below the first
/// export on the way down, only its "Photos from …" and locked folders.
fn in_scope(root: &Path, d: &Path) -> bool {
    let Ok(rel) = d.strip_prefix(root) else { return false };
    let mut at = root.to_path_buf();
    let mut parts = rel.components();
    loop {
        let next = parts.next();
        if is_export(&at) {
            return next.is_some_and(|c| {
                let n = c.as_os_str().to_string_lossy();
                n.starts_with(FOLDER_PREFIX) || n == LOCKED_FOLDER || (n.eq_ignore_ascii_case(PHONE_LOCKED) && phone_locked(&at).is_some())
            });
        }
        let Some(c) = next else { return true };
        if snapchat::memories(&at).is_some() {
            return c.as_os_str().eq_ignore_ascii_case(snapchat::DIR) && parts.next().is_none();
        }
        at.push(c);
    }
}

/// Scan only `dirs` (folders under `root` where files just changed, each
/// on its own, not its subfolders). In a Takeout export only folders inside
/// "Photos from …" count (album folders hold copies).
pub fn scan_dirs(c: &mut Connection, root: &Path, dirs: &[PathBuf], progress: impl FnMut(usize, usize, usize)) -> anyhow::Result<Stats> {
    let mut keep: Vec<PathBuf> = dirs.iter().filter(|d| d.is_dir() && in_scope(root, d)).cloned().collect();
    keep.sort();
    keep.dedup();
    scan_in(c, root, keep, false, progress)
}

fn scan_in(c: &mut Connection, root: &Path, dirs: Vec<PathBuf>, full: bool, mut progress: impl FnMut(usize, usize, usize)) -> anyhow::Result<Stats> {
    let root_id = upsert_root(c, root)?;
    let gen: i64 = c.query_row("SELECT COALESCE(MAX(seen_gen), 0) + 1 FROM media WHERE root_id=?1", [root_id], |r| r.get(0))?;
    let mut st = Stats::default();
    let mut people_cache = HashMap::new();
    // rows above this are new in this scan
    let prev_max: i64 = c.query_row("SELECT COALESCE(MAX(id), 0) FROM media", [], |r| r.get(0))?;
    let has = |t: &str| c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {t})"), [], |r| r.get::<_, bool>(0));
    let (owned, made) = (has("user_meta")?, has("derived")?);
    let mut exports: HashMap<PathBuf, snapchat::Export> = HashMap::new();

    for (di, dir) in dirs.iter().enumerate() {
        progress(di, dirs.len(), st.media + st.json_total);
        st.dirs += 1;
        let mut media: Vec<(String, std::fs::Metadata)> = Vec::new();
        let mut jsons: Vec<(String, std::fs::Metadata)> = Vec::new();
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            let md = e.metadata()?;
            if !md.is_file() {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if matcher::is_json(&name) {
                jsons.push((name, md));
            } else if matcher::is_media(&name) {
                media.push((name, md));
            } else {
                st.other_files += 1;
            }
        }
        let snaps = snapchat::part_of(dir).map(|p| &*exports.entry(snapchat::id(&p)).or_insert_with(|| snapchat::Export::read(&p)));
        if let Some(x) = snaps {
            // (the text and stickers are drawn over their snap, not listed)
            media.retain(|(n, md)| !snapchat::is_overlay(n) && x.counts(&dir.join(n), md.len()));
            jsons.clear();
        }
        media.sort_by(|a, b| a.0.cmp(&b.0));
        jsons.sort_by(|a, b| a.0.cmp(&b.0));
        st.json_total += jsons.len();

        // Sidecars are parsed lazily: an unchanged file on rescan costs no JSON read.
        let mut parsed: Vec<Option<Option<sidecar::Sidecar>>> = vec![None; jsons.len()];
        let mut reads = 0usize;
        let mut load = |ji: usize, st: &mut Stats, parsed: &mut Vec<Option<Option<sidecar::Sidecar>>>| -> Option<sidecar::Sidecar> {
            if parsed[ji].is_none() {
                reads += 1;
                if reads.is_multiple_of(250) {
                    progress(di, dirs.len(), st.media + reads);
                }
                let r = std::fs::read(dir.join(&jsons[ji].0)).map_err(anyhow::Error::from).and_then(|b| sidecar::parse(&b));
                if r.is_err() {
                    st.json_parse_errors += 1;
                }
                parsed[ji] = Some(r.ok());
            }
            parsed[ji].clone().flatten()
        };
        let names: Vec<String> = media.iter().map(|m| m.0.clone()).collect();
        let jnames: Vec<String> = jsons.iter().map(|j| j.0.clone()).collect();
        let rel_dir = dir.strip_prefix(root).unwrap_or(dir).to_path_buf();
        let rel_of = |name: &str| rel_dir.join(name).to_string_lossy().replace('\\', "/");
        // A .json the app made is matched by its exact name only. It is read
        // to tell only when a new or changed loan of it turns up.
        let mut ours = vec![false; jsons.len()];
        let matches = loop {
            let mut matches = matcher::match_dir_with(&names, &jnames, &vec![None; jsons.len()], &ours);
            if matches.iter().any(|m| m.0.is_none()) {
                // Title fallback needs the titles of sidecars nobody claimed by name.
                let mut claimed = vec![false; jsons.len()];
                for m in &matches {
                    if let Some(j) = m.0 {
                        claimed[j] = true;
                    }
                }
                let titles: Vec<Option<String>> = (0..jsons.len())
                    .map(|j| if claimed[j] { None } else { load(j, &mut st, &mut parsed).and_then(|s| s.title) })
                    .collect();
                matches = matcher::match_dir_with(&names, &jnames, &titles, &ours);
            }
            let mut again = false;
            for ((name, _), (j, kind)) in media.iter().zip(&matches) {
                let Some(j) = *j else { continue };
                if *kind == matcher::MatchKind::Exact || ours[j] {
                    continue;
                }
                let seen: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM media WHERE root_id=?1 AND rel_path=?2 AND json_path=?3 AND json_mtime=?4 AND match_kind=?5)",
                    params![root_id, rel_of(name), rel_of(&jsons[j].0), mtime_of(&jsons[j].1), kind.as_str()],
                    |r| r.get(0),
                )?;
                if !seen && load(j, &mut st, &mut parsed).is_some_and(|s| s.own) {
                    ours[j] = true;
                    again = true;
                }
            }
            if !again {
                break matches;
            }
        };

        let mut used = vec![false; jsons.len()];
        let tx = c.transaction()?;
        let mut wrote = false;
        for ((name, md), (j, kind)) in media.iter().zip(&matches) {
            // (without the .json they are read again once it is there)
            let snap = snaps.filter(|_| snapchat::is_main(name));
            let kind = snap.map_or(kind.as_str(), |x| if x.dated { "snap" } else { "snap-nojson" });
            st.media += 1;
            *st.by_kind.entry(kind).or_default() += 1;
            let video = is_video(name);
            if video {
                st.videos += 1;
            }
            if let Some(j) = j {
                used[*j] = true;
            } else if snaps.is_none() {
                st.unmatched.push(dir.join(name));
            }
            let rel = rel_dir.join(name).to_string_lossy().replace('\\', "/");
            let size = md.len() as i64;
            let mtime = mtime_of(md);
            let (jpath, jmtime) = match j {
                Some(j) => (Some(rel_dir.join(&jsons[*j].0).to_string_lossy().replace('\\', "/")), Some(mtime_of(&jsons[*j].1))),
                None => (None, None),
            };

            let existing: Option<(i64, i64, i64, Option<i64>, Option<String>, String, String)> = tx
                .query_row(
                    "SELECT id, size, mtime, json_mtime, json_path, match_kind, dedupe_key FROM media WHERE root_id=?1 AND rel_path=?2",
                    params![root_id, rel],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
                )
                .optional()?;
            let mut old_key = None;
            if let Some((id, s0, m0, jm0, jp0, k0, key)) = existing {
                if s0 == size && m0 == mtime && jm0 == jmtime && jp0 == jpath && k0 == kind {
                    tx.execute("UPDATE media SET seen_gen=?1 WHERE id=?2", params![gen, id])?;
                    st.unchanged += 1;
                    continue;
                }
                old_key = Some(key);
            }
            wrote = true;
            let mut side = j.and_then(|j| load(j, &mut st, &mut parsed)).unwrap_or_default();
            if let Some(x) = snap {
                // changed since it was exported (turned, edited): by the day
                // in its name, else what its row says
                let row = || {
                    tx.query_row(
                        "SELECT taken, lat, lon FROM media WHERE root_id=?1 AND rel_path=?2 AND match_kind='snap' AND taken_src='json'",
                        params![root_id, rel],
                        |r| Ok(snapchat::Snap { taken: r.get(0)?, place: r.get::<_, Option<f64>>(1)?.zip(r.get(2)?) }),
                    )
                    .ok()
                };
                if let Some(s) = x.at(mtime, video).or_else(|| x.on_day(name, video)).or_else(row) {
                    side.taken = Some(s.taken);
                    (side.lat, side.lon) = s.place.unzip();
                }
                side.folder = Some(snapchat::FOLDER.into());
            }
            if side.lat.is_none() {
                // no place in a Takeout .json (or none at all, a phone's own
                // folder): the place the camera wrote into the file
                if let Some((la, lo, alt)) = file_gps(&dir.join(name), video) {
                    (side.lat, side.lon, side.alt) = (Some(la), Some(lo), alt);
                }
            }
            if side.lat.is_some() {
                st.with_geo += 1;
            }
            if !side.people.is_empty() {
                st.with_people += 1;
            }
            // no Takeout date: the camera's EXIF date beats the file's mtime
            let exif = || if video { None } else { crate::jpeg_orient::exif_time(&dir.join(name)) };
            // EXIF is the camera's local clock: provisional UTC here, made
            // exact by tz::assign_offsets at the end of the scan
            let (taken, taken_src, exif_local, exif_off) = match side.taken {
                Some(t) => (t, "json", None, None),
                None => match exif() {
                    Some((local, off)) => (local - off.unwrap_or(0) as i64, "exif", Some(local), off),
                    None => (mtime, "mtime", None, None),
                },
            };
            let dedupe = format!("{size}:{taken}");
            tx.execute(
                "INSERT INTO media(root_id, rel_path, size, mtime, is_video, json_path, json_mtime, match_kind,
                    taken, taken_src, lat, lon, alt, title, description, favorited, archived, trashed, dedupe_key, seen_gen,
                    exif_local, exif_off, src_folder)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23)
                 ON CONFLICT(root_id, rel_path) DO UPDATE SET
                    size=excluded.size, mtime=excluded.mtime, is_video=excluded.is_video,
                    json_path=excluded.json_path, json_mtime=excluded.json_mtime, match_kind=excluded.match_kind,
                    taken=excluded.taken, taken_src=excluded.taken_src, lat=excluded.lat, lon=excluded.lon, alt=excluded.alt,
                    title=excluded.title, description=excluded.description, favorited=excluded.favorited,
                    archived=excluded.archived, trashed=excluded.trashed,
                    -- same size and time (or a made file): the same key
                    dedupe_key=CASE WHEN media.dedupe_key LIKE 'made:%' OR (media.size=excluded.size AND media.taken=excluded.taken)
                        THEN media.dedupe_key ELSE excluded.dedupe_key END,
                    content_hash=NULL, seen_gen=excluded.seen_gen, exif_local=excluded.exif_local,
                    exif_off=excluded.exif_off, tz_offset_s=NULL, src_folder=excluded.src_folder",
                params![
                    root_id, rel, size, mtime, video, jpath, jmtime, kind, taken, taken_src,
                    side.lat, side.lon, side.alt, side.title, side.description,
                    side.favorited, side.archived, side.trashed, dedupe, gen, exif_local, exif_off,
                    // '' = read, names no folder (NULL: not read yet, see fill_folders)
                    if jpath.is_some() || snap.is_some() { Some(side.folder.clone().unwrap_or_default()) } else { None }
                ],
            )?;
            let mid: i64 = tx.query_row("SELECT id FROM media WHERE root_id=?1 AND rel_path=?2", params![root_id, rel], |r| r.get(0))?;
            tx.execute("DELETE FROM media_people WHERE media_id=?1", [mid])?;
            for p in &side.people {
                let pid = person_id(&tx, &mut people_cache, p)?;
                tx.execute("INSERT OR IGNORE INTO media_people(media_id, person_id) VALUES (?1, ?2)", params![mid, pid])?;
            }
            // the owner's values, and the lock to the new key, before anyone sees the row
            if owned {
                crate::user_meta::put_user_meta(&tx, Some(mid))?;
            }
            if let Some(old) = old_key {
                crate::user_meta::carry_key(&tx, mid, &old)?;
            }
        }
        // (a new copy of a locked file is never seen unlocked)
        if made && wrote {
            crate::db::apply_derived(&tx)?;
        }
        tx.commit()?;
        for (i, u) in used.iter().enumerate() {
            if !u {
                st.json_orphans += 1;
                st.orphan_jsons.push(dir.join(&jsons[i].0));
            }
        }
    }
    progress(dirs.len(), dirs.len(), st.media + st.json_total);
    if full {
        let done = st.media + st.json_total;
        fill_folders(c, root, root_id, |n| progress(dirs.len(), dirs.len(), done + n))?;
    }
    if full {
        st.removed = c.execute("DELETE FROM media WHERE root_id=?1 AND seen_gen<?2", params![root_id, gen])?;
    } else {
        // only files directly in the scanned folders
        for d in &dirs {
            let rel = d.strip_prefix(root).unwrap_or(d).to_string_lossy().replace('\\', "/");
            let prefix = if rel.is_empty() { String::new() } else { format!("{rel}/") };
            st.removed += c.execute(
                "DELETE FROM media WHERE root_id=?1 AND seen_gen<?2 AND substr(rel_path, 1, ?3) = ?4 AND instr(substr(rel_path, ?3 + 1), '/') = 0",
                params![root_id, gen, prefix.chars().count() as i64, prefix],
            )?;
        }
    }
    // before anything that goes by the key
    crate::db::apply_user_meta(c)?;
    crate::db::apply_people_edits(c)?;
    crate::db::lock_takeout_locked(c)?;
    // a phone's hidden photos arrive locked; only new rows, so an unlock stays
    for d in &dirs {
        let named = d.file_name().is_some_and(|n| n.eq_ignore_ascii_case(PHONE_LOCKED));
        if !named || !d.parent().is_some_and(|p| is_export(p) && phone_locked(p).is_some()) {
            continue;
        }
        let prefix = format!("{}/", d.strip_prefix(root).unwrap_or(d).to_string_lossy().replace('\\', "/"));
        c.execute(
            "INSERT OR IGNORE INTO locked(media_key) SELECT dedupe_key FROM media WHERE root_id=?1 AND id>?2 AND substr(rel_path, 1, ?3) = ?4",
            params![root_id, prev_max, prefix.chars().count() as i64, prefix],
        )?;
    }
    c.execute("DELETE FROM people WHERE id NOT IN (SELECT person_id FROM media_people)", [])?;
    // local times: GPS zones, then nearest-in-time zones for the rest
    let tz = crate::tz::assign_offsets(c)?;
    st.tz_updated = tz.updated;
    st.tz_ms = tz.load_ms + tz.pass_ms + tz.write_ms;
    crate::db::pair_live(c)?;
    crate::db::apply_derived(c)?;
    Ok(st)
}

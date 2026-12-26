//! Move the files waiting on the laptop to the backup drive: copy, verify,
//! move the library row and its data in place, then delete the laptop copy.

use crate::hash::{hash_file, HashingWriter};
use crate::import::{Progress, SPARE_BYTES};
use crate::plan;
use crate::rekey::rekey;
use crate::store::{Staged, Store};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tv_core::relocate::{relocate, Moved};

#[derive(Debug, Clone, Default)]
pub struct MoveSummary {
    pub run_id: i64,
    pub moved: u64,
    /// Already on the drive, identical: only the library was updated.
    pub skipped: u64,
    pub failed: u64,
    pub bytes: u64,
    /// Files left on the laptop because the drive was too full.
    pub no_room: u64,
    pub cancelled: bool,
    /// First few failures.
    pub notes: Vec<String>,
}

fn path_of(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for part in rel.split('/') {
        p.push(part);
    }
    p
}

fn part_of(dst: &Path) -> PathBuf {
    let mut s = dst.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

fn mtime_secs(md: &std::fs::Metadata) -> i64 {
    md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Same size and hash as the staged file?
fn same_as(p: &Path, s: &Staged) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() == s.size) && hash_file(p).is_ok_and(|h| h == s.sha256)
}

/// Where the file goes on the drive before any " (n)" suffix.
fn base_rel(s: &Staged) -> &str {
    s.dest_rel.as_deref().unwrap_or(&s.rel)
}

/// The folder the file sits in now.
fn root_of(s: &Staged, staging_root: &Path) -> PathBuf {
    s.src_root.as_deref().map(PathBuf::from).unwrap_or_else(|| staging_root.to_path_buf())
}

/// Group key: folder and stem, so a Live Photo's two files share one suffix.
fn group_of(rel: &str) -> String {
    let l = rel.to_lowercase();
    match l.rfind('.') {
        Some(i) if i > l.rfind('/').map_or(0, |s| s + 1) => l[..i].to_string(),
        _ => l,
    }
}

/// Destination name of every staged file whose source exists. A group takes
/// the first suffix (none, then " (2)", " (3)"...) where no member meets a
/// different file on the drive or a name already taken in this run.
fn names(rows: &[&Staged], drive_root: &Path) -> HashMap<i64, String> {
    let mut groups: Vec<(String, Vec<&Staged>)> = Vec::new();
    for s in rows {
        let g = group_of(base_rel(s));
        match groups.iter_mut().find(|x| x.0 == g) {
            Some(x) => x.1.push(s),
            None => groups.push((g, vec![s])),
        }
    }
    let mut taken: HashSet<String> = HashSet::new();
    let mut out = HashMap::new();
    for (_, g) in groups {
        let rel_of = |s: &Staged, n: u32| if n < 2 { base_rel(s).to_string() } else { plan::with_suffix(base_rel(s), n) };
        let mut n = 1u32;
        loop {
            let clash = g.iter().any(|s| {
                let rel = rel_of(s, n);
                let p = path_of(drive_root, &rel);
                taken.contains(&rel.to_lowercase()) || (p.exists() && !same_as(&p, s))
            });
            if !clash || n > 999 {
                break;
            }
            n += 1;
        }
        for s in g {
            let rel = rel_of(s, n);
            taken.insert(rel.to_lowercase());
            out.insert(s.id, rel);
        }
    }
    out
}

/// Edit Metadata writes the date / place into the waiting file, so it no longer
/// has the hash it came with. For a file the library says was edited, and that
/// is as the edit left it: its size and hash now. None: it must still be what
/// was backed up.
fn edited(lib: &rusqlite::Connection, src: &Path) -> anyhow::Result<Option<(u64, String)>> {
    let md = std::fs::metadata(src)?;
    for (root, rel) in tv_core::db::locate_path(lib, src)? {
        let known: bool = lib.query_row(
            "SELECT EXISTS(SELECT 1 FROM media m JOIN user_meta u ON u.root_id = m.root_id AND u.rel_path = m.rel_path
             WHERE m.root_id=?1 AND m.rel_path=?2 COLLATE NOCASE AND m.size=?3 AND m.mtime=?4 AND u.pinned=0)",
            rusqlite::params![root, rel, md.len() as i64, mtime_secs(&md)],
            |r| r.get(0),
        )?;
        if known {
            return Ok(Some((md.len(), hash_file(src)?)));
        }
    }
    Ok(None)
}

/// The .json an edit made for `media` (a phone file has no other).
fn own_json(media: &Path) -> Option<PathBuf> {
    let j = json_of(media);
    let own = std::fs::read(&j).ok().and_then(|b| tv_core::sidecar::parse(&b).ok()).is_some_and(|s| s.own);
    own.then_some(j)
}

fn json_of(media: &Path) -> PathBuf {
    let mut s = media.as_os_str().to_owned();
    s.push(".supplemental-metadata.json");
    PathBuf::from(s)
}

/// Copy the edit's .json beside the file's new place, same modified time.
/// True: made here. An existing one is never written over.
fn copy_json(from: &Path, to: &Path) -> anyhow::Result<bool> {
    let bytes = std::fs::read(from)?;
    if to.exists() {
        anyhow::ensure!(std::fs::read(to)? == bytes, "another .json is in its place on the drive");
        return Ok(false);
    }
    let r = (|| -> anyhow::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(to)?;
        f.write_all(&bytes)?;
        f.set_modified(std::fs::metadata(from)?.modified()?)?;
        f.sync_all()?;
        drop(f);
        anyhow::ensure!(std::fs::read(to)? == bytes, "verification failed");
        Ok(())
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(to);
    }
    r.map(|_| true)
}

/// Copy `src` to `part`, hashing on the way; the hash must be `sha`. Sets the
/// modified time to the source's. The part file is removed on any error.
fn copy_verified(src: &Path, part: &Path, sha: &str, mtime: std::time::SystemTime) -> anyhow::Result<u64> {
    let r = (|| -> anyhow::Result<u64> {
        let mut w = HashingWriter::new(std::fs::File::create(part)?)?;
        std::io::copy(&mut std::fs::File::open(src)?, &mut w)?;
        w.flush()?;
        let (f, got, n) = w.finish()?;
        if got != sha {
            anyhow::bail!("the laptop copy does not match what was backed up");
        }
        f.set_modified(mtime)?;
        f.sync_all()?;
        drop(f);
        if hash_file(part)? != sha {
            anyhow::bail!("verification failed");
        }
        Ok(n)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(part);
    }
    r
}

/// Move everything staged to `drive_root`, or only the rows of `device`.
/// `staging_root` and `drive_root` are Takeout-style roots
/// (`<root>/Photos from YYYY/...`); a row with its own `src_root` / `dest_rel`
/// (the Camera Roll) is read from and written to those instead. With
/// `keep_laptop_copy` the laptop files stay (the library still points at the drive).
pub fn move_staged(
    store: &Store,
    staging_root: &Path,
    drive_root: &Path,
    keep_laptop_copy: bool,
    device: Option<i64>,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> anyhow::Result<MoveSummary> {
    let run_id = store.run_start("move", device, "drive")?;
    let mut sum = MoveSummary { run_id, ..Default::default() };
    let r = run(store, staging_root, drive_root, keep_laptop_copy, device, progress, cancel, &mut sum);
    if let Err(e) = &r {
        sum.notes.push(format!("{e:#}"));
    }
    // Live Photo halves are paired per root: pair them again where they are now
    // (a row a watcher scanned at the destination first may have been dropped)
    if sum.moved > 0 {
        if let Err(e) = tv_core::db::open(&store.data_dir().join("library.db")).and_then(|c| tv_core::db::pair_live(&c)) {
            sum.notes.push(format!("Pairing Live Photos: {e:#}"));
        }
        crate::signal_library_changed(store.data_dir());
    }
    let note = (!sum.notes.is_empty()).then(|| sum.notes.join("; "));
    store.run_finish(run_id, sum.moved, sum.skipped, sum.failed, sum.bytes, note.as_deref())?;
    r.map(|_| sum)
}

#[allow(clippy::too_many_arguments)]
fn run(
    store: &Store,
    staging_root: &Path,
    drive_root: &Path,
    keep: bool,
    device: Option<i64>,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    sum: &mut MoveSummary,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(drive_root)?;
    let data_dir = store.data_dir().to_path_buf();
    let mut lib = tv_core::db::open(&data_dir.join("library.db"))?;
    let new_vol = tv_core::volume::resolve(drive_root)?.volume;
    // volume id of each folder files are read from
    let mut vols: HashMap<PathBuf, String> = HashMap::new();

    // rows whose file is gone are dropped
    let mut rows: Vec<Staged> = Vec::new();
    for mut s in store.staged_list()? {
        if device.is_some() && s.device_id != device {
            continue;
        }
        let src = path_of(&root_of(&s, staging_root), &s.rel);
        if src.is_file() {
            // (one that can't be read fails on its own below)
            if let Ok(Some((size, sha256))) = edited(&lib, &src) {
                (s.size, s.sha256) = (size, sha256);
            }
            rows.push(s);
        } else {
            store.staged_remove(s.id)?;
        }
    }

    // keep spare room on the drive: take what fits
    let free = crate::drive::free_bytes(drive_root).unwrap_or(u64::MAX).saturating_sub(SPARE_BYTES);
    let mut need = 0u64;
    let fit = rows
        .iter()
        .position(|s| {
            need = need.saturating_add(s.size);
            need > free
        })
        .unwrap_or(rows.len());
    if fit < rows.len() {
        sum.no_room = (rows.len() - fit) as u64;
        rows.truncate(fit);
        sum.notes.push(format!("{} items left on the laptop: not enough room on the drive", sum.no_room));
    }

    let refs: Vec<&Staged> = rows.iter().collect();
    let dst_rels = names(&refs, drive_root);
    let total = rows.len() as u64;
    let mut fails = 0usize;

    for (i, s) in rows.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            sum.cancelled = true;
            break;
        }
        progress(Progress { done: i as u64, total, bytes: sum.bytes, note: if plan::is_locked_rel(&s.rel) { "Hidden item".to_string() } else { s.rel.rsplit('/').next().unwrap_or(&s.rel).to_string() } });
        let dst_rel = dst_rels.get(&s.id).cloned().unwrap_or_else(|| base_rel(s).to_string());
        let src_root = root_of(s, staging_root);
        let old_vol = match vols.get(&src_root) {
            Some(v) => Ok(v.clone()),
            None => tv_core::volume::resolve(&src_root).map(|v| {
                vols.insert(src_root.clone(), v.volume.clone());
                v.volume
            }),
        };
        let moved = old_vol.and_then(|old_vol| move_one(store, &mut lib, &src_root, drive_root, &old_vol, &new_vol, s, &dst_rel, keep));
        match moved {
            Ok(true) => {
                sum.moved += 1;
                sum.bytes += s.size;
            }
            Ok(false) => sum.skipped += 1,
            Err(e) => {
                sum.failed += 1;
                fails += 1;
                if fails <= 5 {
                    // (a hidden photo's name stays out of the log, the error's paths too)
                    sum.notes.push(if plan::is_locked_rel(&s.rel) { "Hidden item: couldn't be moved".to_string() } else { format!("{}: {e:#}", s.rel) });
                }
            }
        }
    }
    progress(Progress { done: sum.moved + sum.skipped + sum.failed, total, bytes: sum.bytes, note: String::new() });
    Ok(())
}

/// One file. Ok(true): copied; Ok(false): an identical file was already there.
#[allow(clippy::too_many_arguments)]
fn move_one(
    store: &Store,
    lib: &mut rusqlite::Connection,
    src_root: &Path,
    drive_root: &Path,
    old_vol: &str,
    new_vol: &str,
    s: &Staged,
    dst_rel: &str,
    keep: bool,
) -> anyhow::Result<bool> {
    let src = path_of(src_root, &s.rel);
    let dst = path_of(drive_root, dst_rel);
    let part = part_of(&dst);
    let smd = std::fs::metadata(&src)?;
    let smtime = smd.modified()?;
    std::fs::create_dir_all(dst.parent().unwrap_or(drive_root))?;

    // 3. copy and verify (nothing to copy when the drive already has it)
    let identical = dst.exists() && same_as(&dst, s);
    if !identical {
        copy_verified(&src, &part, &s.sha256, smtime)?;
    }

    // the .json of an edit goes along (before the file, so a scan sees both)
    let json = own_json(&src).map(|j| (j, json_of(&dst)));
    let json_made = match &json {
        Some((from, to)) => match copy_json(from, to) {
            Ok(made) => made,
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                return Err(e);
            }
        },
        None => false,
    };
    let drop_json = || {
        if let Some((_, to)) = json.as_ref().filter(|_| json_made) {
            let _ = std::fs::remove_file(to);
        }
    };

    // 4. the library row, then its data, then the file appears
    let guess = Moved {
        old_ident: format!("{old_vol}|{}", s.rel),
        new_ident: format!("{new_vol}|{dst_rel}"),
        size: s.size as i64,
        mtime: mtime_secs(&smd),
    };
    let (op, np) = (src.to_string_lossy(), dst.to_string_lossy());
    let mut j = store.journal_add(&guess.old_ident, &guess.new_ident, &op, &np, guess.size, guess.mtime)?;
    let moved = match relocate(lib, &src, drive_root, dst_rel) {
        Ok(m) => m,
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            drop_json();
            store.journal_done(j)?;
            return Err(e);
        }
    };
    if let Some(m) = &moved {
        if *m != guess {
            store.journal_done(j)?;
            j = store.journal_add(&m.old_ident, &m.new_ident, &op, &np, m.size, m.mtime)?;
        }
        rekey(&data_dir_of(store), m, &src, &dst)?;
    }
    if !identical {
        if let Err(e) = std::fs::rename(&part, &dst) {
            // put the library back: the file never arrived
            if let Some(m) = &moved {
                if relocate(lib, &dst, src_root, &s.rel).is_ok() {
                    let back = Moved { old_ident: m.new_ident.clone(), new_ident: m.old_ident.clone(), size: m.size, mtime: m.mtime };
                    let _ = rekey(&data_dir_of(store), &back, &dst, &src);
                }
            }
            let _ = std::fs::remove_file(&part);
            drop_json();
            store.journal_done(j)?;
            return Err(e.into());
        }
    }
    store.journal_done(j)?;
    // a file that took a suffix: its row names the .json by the new name too
    if json.is_some() && moved.is_some() && dst_rel != s.rel {
        let suffix = ".supplemental-metadata.json";
        for (root, rel) in tv_core::db::locate_path(lib, &dst)? {
            lib.execute(
                "UPDATE media SET json_path=?3 WHERE root_id=?1 AND rel_path=?2 COLLATE NOCASE AND json_path=?4 COLLATE NOCASE",
                rusqlite::params![root, rel, format!("{dst_rel}{suffix}"), format!("{}{suffix}", s.rel)],
            )?;
        }
    }

    // 5. the laptop copy goes (a failure to delete is not a failed move)
    if !keep {
        let _ = std::fs::remove_file(&src);
        if let Some((from, _)) = &json {
            let _ = std::fs::remove_file(from);
        }
        if let Some(d) = src.parent() {
            if d != src_root {
                let _ = std::fs::remove_dir(d);
            }
        }
    }
    store.staged_remove(s.id)?;
    Ok(!identical)
}

fn data_dir_of(store: &Store) -> PathBuf {
    store.data_dir().to_path_buf()
}

/// After a crash: rekey the moves that were started but not finished, finish a
/// file left as `.part` when its size is right, and mark them done.
pub fn replay_journal(store: &Store) -> anyhow::Result<usize> {
    let open = store.journal_open()?;
    for j in &open {
        let m = Moved { old_ident: j.old_ident.clone(), new_ident: j.new_ident.clone(), size: j.size, mtime: j.mtime };
        let (op, np) = (PathBuf::from(&j.old_path), PathBuf::from(&j.new_path));
        rekey(store.data_dir(), &m, &op, &np)?;
        let part = part_of(&np);
        if !np.exists() && std::fs::metadata(&part).is_ok_and(|p| p.len() as i64 == j.size) {
            std::fs::rename(&part, &np)?;
        }
        store.journal_done(j.id)?;
    }
    Ok(open.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{FolderSource, PhoneSource};
    use rusqlite::{params, Connection};

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tvb-mv-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(p: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    fn setup(base: &Path, files: &[(&str, &[u8])]) -> (PathBuf, PathBuf, Store, PathBuf) {
        let phone = base.join("phone");
        for (n, b) in files {
            put(&phone.join("DCIM").join(n), b);
        }
        let (data, stage) = (base.join("data"), base.join("stage"));
        let store = crate::store::open(&data).unwrap();
        let src = FolderSource::new(&phone, "P");
        let dev = store.upsert_device(&src.info()).unwrap();
        let s = crate::import::backup(&src, &store, &dev, &stage, true, &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(s.failed, 0, "{:?}", s.notes);
        (data, stage, store, base.join("drive"))
    }

    #[test]
    fn moves_staged_files_and_their_data() {
        let base = tmp("e2e");
        let (data, stage, store, drive) = setup(&base, &[("a.jpg", b"alpha"), ("b.jpg", b"bravo!")]);
        let staged = store.staged_list().unwrap();
        assert_eq!(staged.len(), 2);
        let year = plan::year_of(crate::store::now());
        let rel = format!("Photos from {year}/a.jpg");
        let old_path = path_of(&stage, &rel);

        // library row of a.jpg and the data keyed by its thumb id
        let lib = tv_core::db::open(&data.join("library.db")).unwrap();
        let (id, size, mtime, vol): (i64, i64, i64, String) = lib
            .query_row("SELECT m.id, m.size, m.mtime, r.volume FROM media m JOIN roots r ON r.id=m.root_id WHERE m.rel_path=?1", [&rel], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .unwrap();
        lib.execute("INSERT INTO people(id, name) VALUES (1, 'Ann')", []).unwrap();
        lib.execute("INSERT INTO media_people VALUES (?1, 1)", [id]).unwrap();
        let ident = format!("{vol}|{rel}");
        let old_key = tv_thumbs::ThumbKey::new(&ident, &old_path, size as u64, mtime).id() as i64;
        let ai = crate::rekey::tests::make_ai(&data);
        ai.execute("INSERT INTO clip VALUES (?1, x'01')", [old_key]).unwrap();
        ai.execute("INSERT INTO faces(key, media, taken) VALUES (?1, ?2, 1)", params![old_key, ident]).unwrap();
        drop(ai);
        drop(lib);

        let seen = std::cell::Cell::new(0u64);
        let s = move_staged(&store, &stage, &drive, false, None, &|p| seen.set(p.total), &AtomicBool::new(false)).unwrap();
        assert_eq!((s.moved, s.failed, s.skipped), (2, 0, 0), "{:?}", s.notes);
        assert_eq!(seen.get(), 2);

        let dst = path_of(&drive, &rel);
        assert_eq!(std::fs::read(&dst).unwrap(), b"alpha");
        assert!(!old_path.exists());
        assert!(!part_of(&dst).exists());
        assert_eq!(std::fs::metadata(&dst).unwrap().modified().unwrap(), std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime as u64));
        assert_eq!(store.staged_totals().unwrap(), (0, 0));
        assert!(store.journal_open().unwrap().is_empty());
        let r = &store.runs(1).unwrap()[0];
        assert_eq!((r.kind.as_str(), r.dest.as_str(), r.copied), ("move", "drive", 2));

        let lib = tv_core::db::open(&data.join("library.db")).unwrap();
        let (id2, rp, root): (i64, String, String) = lib
            .query_row("SELECT m.id, m.rel_path, r.last_path FROM media m JOIN roots r ON r.id=m.root_id WHERE m.id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        assert_eq!((id2, rp.as_str()), (id, rel.as_str()));
        assert_eq!(PathBuf::from(&root), drive);
        let mp: i64 = lib.query_row("SELECT COUNT(*) FROM media_people WHERE media_id=?1", [id], |r| r.get(0)).unwrap();
        assert_eq!(mp, 1);

        let new_vol: String = lib.query_row("SELECT volume FROM roots WHERE last_path=?1", [drive.to_string_lossy()], |r| r.get(0)).unwrap();
        let new_key = tv_thumbs::ThumbKey::new(&format!("{new_vol}|{rel}"), &dst, size as u64, mtime).id() as i64;
        let ai = Connection::open(data.join("ai.db")).unwrap();
        let n: i64 = ai.query_row("SELECT COUNT(*) FROM clip WHERE key=?1", [new_key], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        let f: (i64, String) = ai.query_row("SELECT key, media FROM faces", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(f, (new_key, format!("{new_vol}|{rel}")));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Dates edited while the files wait: they still move, with the new date,
    /// the .json and the lock. A file changed by anything else does not.
    #[test]
    fn edited_and_locked_files_move() {
        use tv_core::meta_edit::{create_sidecar, When};
        let base = tmp("edited");
        let (data, stage, store, drive) = setup(&base, &[("a.jpg", b"alpha"), ("b.jpg", b"bravo!"), ("c.jpg", b"charlie")]);
        let year = plan::year_of(crate::store::now());
        let rel = |n: &str| format!("Photos from {year}/{n}");
        // b.jpg is taken on the drive
        put(&path_of(&drive, &rel("b.jpg")), b"other");
        let when = When { utc: 1_500_000_000, off: 0 };
        let mut lib = tv_core::db::open(&data.join("library.db")).unwrap();
        for n in ["a.jpg", "b.jpg"] {
            let p = path_of(&stage, &rel(n));
            let id: i64 = lib.query_row("SELECT id FROM media WHERE rel_path=?1", [rel(n)], |r| r.get(0)).unwrap();
            tv_core::db::set_locked(&mut lib, &[id], true).unwrap();
            put(&p, format!("{n}, new date").as_bytes());
            let j = create_sidecar(&p, &tv_core::meta_edit::Change { when: Some(when), place: None }).unwrap();
            let ((size, mtime), jm) = (tv_core::db::file_stat(&p).unwrap(), tv_core::db::file_stat(&j).unwrap().1);
            tv_core::db::meta_edited(&lib, id, Some(when), None, size, mtime, Some(&j), Some(jm)).unwrap();
        }
        // (damaged, not edited)
        put(&path_of(&stage, &rel("c.jpg")), b"charl!e");

        let s = move_staged(&store, &stage, &drive, false, None, &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!((s.moved, s.skipped, s.failed), (2, 0, 1), "{:?}", s.notes);
        assert_eq!(store.staged_totals().unwrap().0, 1);
        assert!(path_of(&stage, &rel("c.jpg")).exists());
        assert_eq!(std::fs::read(path_of(&drive, &rel("b.jpg"))).unwrap(), b"other");
        let check = |lib: &Connection| {
            for (from, to) in [("a.jpg", "a.jpg"), ("b.jpg", "b (2).jpg")] {
                let (old, new) = (path_of(&stage, &rel(from)), path_of(&drive, &rel(to)));
                assert_eq!(std::fs::read(&new).unwrap(), format!("{from}, new date").as_bytes());
                assert!(!old.exists() && !json_of(&old).exists() && json_of(&new).exists());
                let row: (i64, String, bool) = lib
                    .query_row(
                        "SELECT taken, json_path, EXISTS(SELECT 1 FROM locked WHERE media_key=dedupe_key) FROM media m JOIN roots r ON r.id=m.root_id WHERE rel_path=?1 AND r.last_path=?2",
                        params![rel(to), drive.to_string_lossy()],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .unwrap();
                assert_eq!(row, (when.utc, format!("{}.supplemental-metadata.json", rel(to)), true));
            }
        };
        check(&lib);
        // and a scan of the drive leaves them so
        tv_core::scan::scan_dirs(&mut lib, &drive, &[drive.join(format!("Photos from {year}"))], |_, _, _| {}).unwrap();
        check(&lib);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn suffix_on_clash_identical_skip_and_keep_copy() {
        let base = tmp("clash");
        let (data, stage, store, drive) = setup(&base, &[("a.jpg", b"alpha"), ("b.jpg", b"bravo!"), ("c.jpg", b"charlie")]);
        let year = plan::year_of(crate::store::now());
        // a different file holds a.jpg; the drive already has an identical b.jpg
        put(&drive.join(format!("Photos from {year}/a.jpg")), b"other");
        put(&drive.join(format!("Photos from {year}/b.jpg")), b"bravo!");
        let s = move_staged(&store, &stage, &drive, true, None, &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!((s.moved, s.skipped, s.failed), (2, 1, 0), "{:?}", s.notes);
        let d = drive.join(format!("Photos from {year}"));
        assert_eq!(std::fs::read(d.join("a.jpg")).unwrap(), b"other");
        assert_eq!(std::fs::read(d.join("a (2).jpg")).unwrap(), b"alpha");
        assert_eq!(std::fs::read(d.join("b.jpg")).unwrap(), b"bravo!");
        assert_eq!(std::fs::read(d.join("c.jpg")).unwrap(), b"charlie");
        // keep_laptop_copy: sources stay, staged is empty
        assert!(stage.join(format!("Photos from {year}")).join("a.jpg").exists());
        assert_eq!(store.staged_totals().unwrap(), (0, 0));
        // the library knows a (2) on the drive
        let lib = tv_core::db::open(&data.join("library.db")).unwrap();
        let n: i64 = lib.query_row("SELECT COUNT(*) FROM media WHERE rel_path LIKE '%/a (2).jpg'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn replay_and_cancel_and_missing_source() {
        let base = tmp("rep");
        let (_data, stage, store, drive) = setup(&base, &[("a.jpg", b"alpha"), ("b.jpg", b"bravo!")]);
        // cancelled before the first file
        let s = move_staged(&store, &stage, &drive, false, None, &|_| {}, &AtomicBool::new(true)).unwrap();
        assert!(s.cancelled);
        assert_eq!(store.staged_totals().unwrap().0, 2);
        // a staged file that vanished is dropped
        let year = plan::year_of(crate::store::now());
        std::fs::remove_file(stage.join(format!("Photos from {year}")).join("b.jpg")).unwrap();
        let s = move_staged(&store, &stage, &drive, false, None, &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(s.moved, 1);
        assert_eq!(store.staged_totals().unwrap(), (0, 0));

        // an open journal entry is replayed and closed
        store.journal_add("a|x", "b|x", "C:\\x", "D:\\x", 1, 2).unwrap();
        assert_eq!(replay_journal(&store).unwrap(), 1);
        assert!(store.journal_open().unwrap().is_empty());
        assert_eq!(replay_journal(&store).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn camera_roll_moves_with_its_own_roots_and_device_filter() {
        let base = tmp("cam");
        let (data, stage, store, drive) = setup(&base, &[("p.jpg", b"phone one")]);
        let cam = base.join("Camera Roll");
        let t = 1_600_000_000u64;
        crate::camera::tests::put_at(&cam.join("a.jpg"), b"alpha", t);
        crate::camera::tests::put_at(&cam.join("b.jpg"), b"bravo!", t);
        let stop = AtomicBool::new(false);
        let s = crate::camera::stage_roll(&store, &cam, &stop).unwrap();
        assert_eq!(s.staged, 2, "{:?}", s.notes);
        let dev = store.camera_device().unwrap();
        assert_eq!(store.staged_totals().unwrap().0, 3);
        assert_eq!(store.device_spread(dev.id).unwrap().laptop, (2, 11));

        // a clash on the drive takes a suffix, in the year folder
        put(&drive.join("Photos from 2020/a.jpg"), b"other");

        // only the Camera Roll rows move
        let m = move_staged(&store, &stage, &drive, false, Some(dev.id), &|_| {}, &stop).unwrap();
        assert_eq!((m.moved, m.failed, m.skipped), (2, 0, 0), "{:?}", m.notes);
        assert_eq!(store.staged_totals().unwrap().0, 1, "the phone file still waits");
        let d = drive.join("Photos from 2020");
        assert_eq!(std::fs::read(d.join("a (2).jpg")).unwrap(), b"alpha");
        assert_eq!(std::fs::read(d.join("b.jpg")).unwrap(), b"bravo!");
        assert!(!cam.join("a.jpg").exists() && !cam.join("b.jpg").exists());
        assert!(cam.is_dir(), "the roll itself stays");
        assert_eq!(std::fs::metadata(d.join("b.jpg")).unwrap().modified().unwrap(), std::time::UNIX_EPOCH + std::time::Duration::from_secs(t));
        assert_eq!(store.runs(1).unwrap()[0].device_id, Some(dev.id));
        assert_eq!(store.device_spread(dev.id).unwrap().drive, 2);

        // the library rows moved to the drive root; none is left in the roll
        let lib = tv_core::db::open(&data.join("library.db")).unwrap();
        let on_drive: i64 = lib
            .query_row("SELECT COUNT(*) FROM media m JOIN roots r ON r.id=m.root_id WHERE r.last_path=?1 AND m.rel_path LIKE 'Photos from 2020/%'", [drive.to_string_lossy()], |r| r.get(0))
            .unwrap();
        assert_eq!(on_drive, 2);
        let in_roll: i64 = lib.query_row("SELECT COUNT(*) FROM media m JOIN roots r ON r.id=m.root_id WHERE r.last_path=?1", [cam.to_string_lossy()], |r| r.get(0)).unwrap();
        assert_eq!(in_roll, 0);
        drop(lib);

        // not staged again; the rest (no filter) moves the phone file
        assert_eq!(crate::camera::stage_roll(&store, &cam, &stop).unwrap().staged, 0);
        let m = move_staged(&store, &stage, &drive, false, None, &|_| {}, &stop).unwrap();
        assert_eq!(m.moved, 1, "{:?}", m.notes);
        assert_eq!(store.staged_totals().unwrap(), (0, 0));

        // keep_laptop_copy: the file stays in the roll and is not staged again
        crate::camera::tests::put_at(&cam.join("k.jpg"), b"keep me", t);
        assert_eq!(crate::camera::stage_roll(&store, &cam, &stop).unwrap().staged, 1);
        let m = move_staged(&store, &stage, &drive, true, Some(dev.id), &|_| {}, &stop).unwrap();
        assert_eq!(m.moved, 1);
        assert!(cam.join("k.jpg").exists());
        assert_eq!(crate::camera::stage_roll(&store, &cam, &stop).unwrap().staged, 0);
        let _ = std::fs::remove_dir_all(&base);
    }
}

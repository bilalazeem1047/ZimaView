//! Library folders: the Takeout folders scanned into one gallery, their
//! counts, and moving the copies one folder shares with a folder above it
//! to the app's Trash.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// What a folder's icon shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RootKind {
    Phone,
    Laptop,
    Snaps,
    Takeout,
    Folder,
}

#[derive(Clone)]
pub struct RootInfo {
    pub id: i64,
    /// where it is now (or where it last was, when its drive is gone)
    pub path: String,
    pub online: bool,
    pub files: usize,
    pub folders: usize,
    /// files that a folder higher in the list also has
    pub dups: usize,
    /// the backup drive folder, the phone staging folder or the Camera Roll
    pub connected: bool,
    /// its items are filtered out of the app
    pub hidden: bool,
    /// what its icon shows
    pub kind: RootKind,
}

#[derive(Default)]
pub struct Stats {
    pub roots: Vec<RootInfo>,
    pub files: usize,
    pub folders: usize,
    pub dups: usize,
}

pub fn stats(db: &Path) -> anyhow::Result<Stats> {
    let c = tv_core::db::open_reader(db)?;
    let roots: Vec<(i64, String, String, String)> = c
        .prepare("SELECT id, volume, rel, last_path FROM roots ORDER BY id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let mut files: HashMap<i64, usize> = HashMap::new();
    let mut dirs: HashMap<i64, HashSet<String>> = HashMap::new();
    let mut snaps: HashMap<i64, usize> = HashMap::new();
    {
        let mut st = c.prepare("SELECT root_id, rel_path FROM media")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let (id, rel): (i64, String) = (r.get(0)?, r.get(1)?);
            *files.entry(id).or_default() += 1;
            if tv_core::snapchat::is_main(rel.rsplit(['/', '\\']).next().unwrap_or(&rel)) {
                *snaps.entry(id).or_default() += 1;
            }
            let dir = rel.rsplit_once(['/', '\\']).map(|(d, _)| d).unwrap_or("");
            let set = dirs.entry(id).or_default();
            if !set.contains(dir) {
                set.insert(dir.to_string());
            }
        }
    }
    let dups: HashMap<i64, usize> = c
        .prepare(&format!(
            "SELECT d.root_id, COUNT(*) FROM media d
             WHERE d.live_of IS NULL AND {} AND EXISTS (SELECT 1 FROM media k WHERE {})
             GROUP BY d.root_id",
            not_binned("d"),
            copy_above()
        ))?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as usize)))?
        .collect::<Result<_, _>>()?;
    let hidden: HashSet<i64> = c.prepare("SELECT root_id FROM hidden_roots")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    // Connected Devices folders, from backup.db (not created when absent)
    let cfg = db.parent().filter(|d| d.join("backup.db").exists()).and_then(|d| tv_backup::store::open(d).ok()).and_then(|s| s.config().ok());
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let mut special: Vec<String> = vec![norm(&tv_backup::camera::roll_dir())];
    if let Some(c) = &cfg {
        special.push(norm(&c.staging));
    }
    let mut out = Stats::default();
    for (id, volume, rel, last) in roots {
        let now = tv_core::volume::current_root(&volume, &rel, &last);
        let drive_match = cfg.as_ref().and_then(|c| c.drive.as_ref()).is_some_and(|d| d.volume == volume && d.rel.trim_matches(['/', '\\']) == rel.trim_matches(['/', '\\']));
        let local = now.as_deref().is_some_and(|p| special.contains(&norm(p))) || special.contains(&norm(Path::new(&last)));
        let connected = drive_match || local;
        let takeout = || dirs.get(&id).is_some_and(|s| s.iter().any(|d| d.split(['/', '\\']).any(|part| part.starts_with(tv_core::scan::FOLDER_PREFIX))));
        let kind = if drive_match {
            RootKind::Phone
        } else if local {
            RootKind::Laptop
        } else if snaps.get(&id).copied().unwrap_or(0) * 2 > files.get(&id).copied().unwrap_or(0) {
            RootKind::Snaps
        } else if takeout() {
            RootKind::Takeout
        } else {
            RootKind::Folder
        };
        let info = RootInfo {
            id,
            online: now.is_some(),
            path: now.map(|p| p.display().to_string()).unwrap_or(last),
            files: files.get(&id).copied().unwrap_or(0),
            folders: dirs.get(&id).map_or(0, |s| s.len()),
            dups: dups.get(&id).copied().unwrap_or(0),
            connected,
            hidden: hidden.contains(&id),
            kind,
        };
        out.files += info.files;
        out.folders += info.folders;
        out.dups += info.dups;
        out.roots.push(info);
    }
    Ok(out)
}

/// The row `m` isn't in the Trash.
fn not_binned(m: &str) -> String {
    format!("NOT EXISTS (SELECT 1 FROM binned b WHERE b.root_id = {m}.root_id AND b.rel_path = {m}.rel_path)")
}

/// What hidden folders hold: the app's lists leave it out, and nothing kept
/// about it is thrown away.
#[derive(Default)]
pub struct Hidden {
    /// library ids
    pub ids: HashSet<i64>,
    /// "{volume}|{rel_path}" (faces, facts) that no shown folder has
    pub idents: HashSet<String>,
    /// thumbnail ids (search data) that no shown folder has
    pub keys: HashSet<i64>,
}

pub fn hidden_media(db: &Path) -> Hidden {
    let read = || -> anyhow::Result<Hidden> {
        let c = tv_core::db::open_reader(db)?;
        let mut out = Hidden::default();
        if c.query_row("SELECT COUNT(*) FROM hidden_roots", [], |r| r.get::<_, i64>(0))? == 0 {
            return Ok(out);
        }
        let mut seen: (HashSet<String>, HashSet<i64>) = Default::default();
        let mut st = c.prepare(&format!(
            "SELECT m.id, {}, r.volume, r.last_path, m.rel_path, m.size, m.mtime FROM media m JOIN roots r ON r.id = m.root_id",
            tv_core::db::shown("m")
        ))?;
        let mut rows = st.query([])?;
        while let Some(x) = rows.next()? {
            let (id, shown): (i64, bool) = (x.get(0)?, x.get(1)?);
            let (volume, last, rel, size, mtime): (String, String, String, i64, i64) = (x.get(2)?, x.get(3)?, x.get(4)?, x.get(5)?, x.get(6)?);
            let (ident, key) = (format!("{volume}|{rel}"), thumb_id(&volume, &last, &rel, size, mtime));
            if shown {
                seen.0.insert(ident);
                seen.1.insert(key);
            } else {
                out.ids.insert(id);
                out.idents.insert(ident);
                out.keys.insert(key);
            }
        }
        out.idents.retain(|i| !seen.0.contains(i));
        out.keys.retain(|k| !seen.1.contains(k));
        Ok(out)
    };
    read().unwrap_or_default()
}

/// A file's thumbnail id, as the gallery makes it.
fn thumb_id(volume: &str, last: &str, rel: &str, size: i64, mtime: i64) -> i64 {
    let path = Path::new(last).join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    tv_thumbs::ThumbKey::new(&format!("{volume}|{rel}"), path, size as u64, mtime).id() as i64
}

/// The thumbnail ids of everything in the library: hidden folders, the
/// Trash and the Locked Folder included.
pub fn thumb_ids(db: &Path) -> anyhow::Result<HashSet<i64>> {
    let r = tv_core::db::open_reader(db)?;
    let mut st = r.prepare("SELECT r.volume, r.last_path, m.rel_path, m.size, m.mtime FROM media m JOIN roots r ON r.id = m.root_id")?;
    let mut rows = st.query([])?;
    let mut set = HashSet::new();
    while let Some(x) = rows.next()? {
        let (volume, last, rel, size, mtime): (String, String, String, i64, i64) = (x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?, x.get(4)?);
        set.insert(thumb_id(&volume, &last, &rel, size, mtime));
    }
    Ok(set)
}

/// `k` is a copy of `d` in a folder above it that stays in view (a hidden
/// folder's doesn't). (A Live
/// Photo's video follows its still, and nothing in the Trash counts. Nor does
/// what's locked: the Trash doesn't show it, so it could never be cleared.)
fn copy_above() -> String {
    format!(
        "k.dedupe_key = d.dedupe_key AND k.is_video = d.is_video AND k.root_id < d.root_id AND k.live_of IS NULL AND {} AND {}
         AND NOT EXISTS (SELECT 1 FROM locked l WHERE l.media_key = d.dedupe_key)",
        not_binned("k"),
        tv_core::db::shown("k")
    )
}

/// The copies in one folder that a folder above it also has.
pub struct DupPlan {
    pub root: i64,
    pub base: PathBuf,
    /// (the copy to move to the Trash, the copy that stays)
    pub items: Vec<(i64, i64)>,
    pub bytes: u64,
}

pub fn dup_plan(db: &Path, root: i64) -> anyhow::Result<DupPlan> {
    let c = tv_core::db::open_reader(db)?;
    let (volume, rel, last): (String, String, String) =
        c.query_row("SELECT volume, rel, last_path FROM roots WHERE id=?1", [root], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let base = tv_core::volume::current_root(&volume, &rel, &last).ok_or_else(|| anyhow::anyhow!("{last} is not connected"))?;
    let mut items = Vec::new();
    let mut bytes = 0u64;
    let mut st = c.prepare(&format!(
        "SELECT d.id, d.size, (SELECT k.id FROM media k WHERE {} ORDER BY k.root_id, k.id LIMIT 1) AS keep
         FROM media d WHERE d.root_id = ?1 AND d.live_of IS NULL AND {} AND keep IS NOT NULL",
        copy_above(),
        not_binned("d")
    ))?;
    let mut rows = st.query([root])?;
    while let Some(r) = rows.next()? {
        items.push((r.get(0)?, r.get(2)?));
        bytes += r.get::<_, i64>(1)? as u64;
    }
    Ok(DupPlan { root, base, items, bytes })
}

/// What moving copies to the Trash changed (for its Undo).
#[derive(Clone, Default, Debug)]
pub struct Deduped {
    /// (the copy now in the Trash, the copy that stays)
    pub pairs: Vec<(i64, i64)>,
    /// (the staying copy, a person it was given)
    people: Vec<(i64, i64)>,
    /// Staying copies made favourites.
    faved: Vec<i64>,
}

/// Moves the plan's copies into the app's Trash (rows and files stay), after
/// giving the copy that stays their people and favourite, 100 to a
/// transaction. What was done, also when an error stopped it part way.
pub fn dedupe(db: &Path, plan: &DupPlan, progress: &dyn Fn(usize, usize)) -> (Deduped, Option<String>) {
    let mut done = Deduped::default();
    let total = plan.items.len();
    let mut run = || -> anyhow::Result<()> {
        let mut c = tv_core::db::open(db)?;
        progress(0, total);
        for (i, chunk) in plan.items.chunks(100).enumerate() {
            bin_dups(&mut c, chunk, &mut done)?;
            progress((i * 100 + chunk.len()).min(total), total);
        }
        Ok(())
    };
    let r = run();
    (done, r.err().map(|e| e.to_string()))
}

/// One transaction of `dedupe` (also how it is done again). A copy whose
/// staying copy is itself in the Trash or hidden by now is left alone.
pub fn bin_dups(c: &mut tv_core::db::Connection, pairs: &[(i64, i64)], done: &mut Deduped) -> anyhow::Result<()> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let mut d = Deduped::default();
    let tx = c.transaction()?;
    {
        let mut free = tx.prepare(&format!("SELECT COUNT(*) FROM media m WHERE m.id = ?1 AND {}", not_binned("m")))?;
        let mut stays = tx.prepare(&format!("SELECT COUNT(*) FROM media m WHERE m.id = ?1 AND {} AND {}", not_binned("m"), tv_core::db::shown("m")))?;
        for &(gone, keep) in pairs {
            if free.query_row([gone], |r| r.get::<_, i64>(0))? == 0 || stays.query_row([keep], |r| r.get::<_, i64>(0))? == 0 {
                continue;
            }
            let new: Vec<i64> = tx
                .prepare_cached("SELECT person_id FROM media_people WHERE media_id = ?1 AND person_id NOT IN (SELECT person_id FROM media_people WHERE media_id = ?2)")?
                .query_map([gone, keep], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            for person in new {
                tx.execute("INSERT OR IGNORE INTO media_people(media_id, person_id) VALUES (?1, ?2)", [keep, person])?;
                d.people.push((keep, person));
            }
            if tx.execute("UPDATE media SET favorited = 1 WHERE id = ?2 AND favorited IS NOT 1 AND (SELECT favorited FROM media WHERE id = ?1) = 1", [gone, keep])? > 0 {
                d.faved.push(keep);
            }
            tx.execute("INSERT OR REPLACE INTO binned(root_id, rel_path, at) SELECT root_id, rel_path, ?2 FROM media WHERE id = ?1", [gone, now])?;
            d.pairs.push((gone, keep));
        }
    }
    tx.commit()?;
    done.pairs.extend(d.pairs);
    done.people.extend(d.people);
    done.faved.extend(d.faved);
    Ok(())
}

/// The copies back out of the Trash, and what the staying ones were given
/// taken off them again.
pub fn unbin_dups(c: &mut tv_core::db::Connection, done: &Deduped) -> anyhow::Result<()> {
    let tx = c.transaction()?;
    for (gone, _) in &done.pairs {
        tx.execute("DELETE FROM binned WHERE (root_id, rel_path) IN (SELECT root_id, rel_path FROM media WHERE id = ?1)", [gone])?;
    }
    for &(media, person) in &done.people {
        tx.execute("DELETE FROM media_people WHERE media_id = ?1 AND person_id = ?2", [media, person])?;
    }
    for id in &done.faved {
        tx.execute("UPDATE media SET favorited = 0 WHERE id = ?1", [id])?;
    }
    tx.commit()?;
    Ok(())
}

/// Takes a folder out of the library, then drops what ai.db and thumbs.db
/// kept for its files (their thumbnail ids). Files on disk stay. Returns
/// how many items went. Blocks: run it off the UI thread.
pub fn remove_folder(data: &Path, root: i64) -> anyhow::Result<usize> {
    let db = data.join("library.db");
    let mut c = tv_core::db::open(&db)?;
    // the thumbnail ids of this folder's files, as the gallery makes them
    let mut keys: Vec<i64> = Vec::new();
    {
        let (volume, last): (String, String) = c.query_row("SELECT volume, last_path FROM roots WHERE id=?1", [root], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut st = c.prepare("SELECT rel_path, size, mtime FROM media WHERE root_id=?1")?;
        let mut rows = st.query([root])?;
        while let Some(r) = rows.next()? {
            let (rel, size, mtime): (String, i64, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
            keys.push(thumb_id(&volume, &last, &rel, size, mtime));
        }
    }
    let n = tv_core::db::remove_root(&mut c, root)?;
    drop(c);
    // other rows may still use a key (the same file in a folder above): keep those
    let live = thumb_ids(&db)?;
    keys.retain(|k| !live.contains(k));
    if keys.is_empty() {
        return Ok(n);
    }
    if data.join("ai.db").exists() {
        let a = tv_ai::store::open(data)?;
        let tx = a.unchecked_transaction()?;
        for k in &keys {
            tx.execute("DELETE FROM clip WHERE key=?1", [k])?;
            tx.execute("DELETE FROM face_done WHERE key=?1", [k])?;
            tx.execute("DELETE FROM faces WHERE key=?1", [k])?;
            // these two tables are made on first use
            let _ = tx.execute("DELETE FROM face_seeded WHERE key=?1", [k]);
            let _ = tx.execute("DELETE FROM ocr WHERE key=?1", [k]);
        }
        tx.execute("DELETE FROM auto_faces WHERE face NOT IN (SELECT id FROM faces)", [])?;
        tx.execute("DELETE FROM auto_undone WHERE face NOT IN (SELECT id FROM faces)", [])?;
        tx.commit()?;
    }
    let ids: Vec<u64> = keys.iter().map(|k| *k as u64).collect();
    tv_thumbs::remove_cached(data, &ids)?;
    Ok(n)
}

/// The Windows folder picker. Blocks until it closes; None when cancelled.
#[cfg(windows)]
pub fn pick_folder(owner: isize, title: &str) -> Option<PathBuf> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let o = d.GetOptions().ok()?;
        d.SetOptions(o | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
        let _ = d.SetTitle(&HSTRING::from(title));
        let owner = (owner != 0).then_some(HWND(owner as *mut _));
        d.Show(owner).ok()?;
        let item = d.GetResult().ok()?;
        let s = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let p = s.to_string().ok();
        CoTaskMemFree(Some(s.0 as *const _));
        p.map(PathBuf::from)
    }
}

#[cfg(not(windows))]
pub fn pick_folder(_owner: isize, _title: &str) -> Option<PathBuf> {
    None
}

pub enum WatchMsg {
    /// files changed in this folder of root `id`
    Changed(i64, PathBuf),
    /// too many changes to list: rescan the whole root
    Overflow(i64),
    /// the folder can't be watched any more (drive gone)
    Gone(i64, PathBuf),
}

/// Bumped whenever a drive letter appears or disappears (a USB drive
/// plugged in or pulled out). The app compares it instead of checking
/// drives on a timer, so nothing is redrawn or re-read while idle.
pub static DRIVE_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Starts the drive watcher: one cheap call a second off the UI thread,
/// which wakes the app only when the set of drives changes.
pub fn start_drive_monitor(wake: impl Fn() + Send + 'static) {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetLogicalDrives() -> u32;
        }
        std::thread::Builder::new()
            .name("drive-monitor".into())
            .spawn(move || {
                let mut last = unsafe { GetLogicalDrives() };
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    let now = unsafe { GetLogicalDrives() };
                    if now != last {
                        last = now;
                        DRIVE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        wake();
                        // once more when the new drive has settled (mounting)
                        std::thread::sleep(std::time::Duration::from_millis(1500));
                        DRIVE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        wake();
                    }
                }
            })
            .ok();
    }
    #[cfg(not(windows))]
    let _ = wake;
}

pub fn drive_epoch() -> u64 {
    DRIVE_EPOCH.load(std::sync::atomic::Ordering::Relaxed)
}

/// Watches a library folder (and everything under it) for photos and
/// videos being added, changed or removed, e.g. the Camera app saving into
/// Camera Roll. Runs until the folder goes away.
#[cfg(windows)]
pub fn watch(id: i64, root: PathBuf, stop: std::sync::Arc<std::sync::atomic::AtomicBool>, tx: std::sync::mpsc::Sender<WatchMsg>, wake: impl Fn() + Send + 'static) {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(name: *const u16, access: u32, share: u32, sa: *mut c_void, disp: u32, flags: u32, tmpl: *mut c_void) -> *mut c_void;
        fn ReadDirectoryChangesW(h: *mut c_void, buf: *mut c_void, len: u32, subtree: i32, filter: u32, returned: *mut u32, ov: *mut c_void, cr: *mut c_void) -> i32;
        fn CloseHandle(h: *mut c_void) -> i32;
    }
    std::thread::spawn(move || {
        let w: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
        // FILE_LIST_DIRECTORY, share all, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS
        let h = unsafe { CreateFileW(w.as_ptr(), 1, 7, std::ptr::null_mut(), 3, 0x0200_0000, std::ptr::null_mut()) };
        if h.is_null() || h as isize == -1 {
            let _ = tx.send(WatchMsg::Gone(id, root));
            return;
        }
        let mut buf = vec![0u32; 16 * 1024];
        loop {
            let mut got = 0u32;
            // file names, folder names, sizes, last writes
            let ok = unsafe { ReadDirectoryChangesW(h, buf.as_mut_ptr() as *mut c_void, (buf.len() * 4) as u32, 1, 0x1 | 0x2 | 0x8 | 0x10, &mut got, std::ptr::null_mut(), std::ptr::null_mut()) };
            if ok == 0 {
                let _ = tx.send(WatchMsg::Gone(id, root.clone()));
                break;
            }
            // replaced (folder moved, app closing): end with the next change
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            if got == 0 {
                if tx.send(WatchMsg::Overflow(id)).is_err() {
                    break;
                }
                wake();
                continue;
            }
            let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, got as usize) };
            let mut off = 0usize;
            let mut dirs: HashSet<PathBuf> = HashSet::new();
            loop {
                if off + 12 > bytes.len() {
                    break;
                }
                let rd = |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]) as usize;
                let (next, len) = (rd(off), rd(off + 8));
                let name: Vec<u16> = bytes[off + 12..(off + 12 + len).min(bytes.len())].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                let name = String::from_utf16_lossy(&name);
                let leaf = name.rsplit('\\').next().unwrap_or(&name);
                if tv_core::matcher::is_media(leaf) || tv_core::matcher::is_json(leaf) {
                    if let Some(d) = root.join(&name).parent() {
                        dirs.insert(d.to_path_buf());
                    }
                }
                if next == 0 {
                    break;
                }
                off += next;
            }
            for d in dirs {
                if tx.send(WatchMsg::Changed(id, d)).is_err() {
                    unsafe { CloseHandle(h) };
                    return;
                }
            }
            wake();
        }
        unsafe { CloseHandle(h) };
    });
}

#[cfg(not(windows))]
pub fn watch(_id: i64, _root: PathBuf, _stop: std::sync::Arc<std::sync::atomic::AtomicBool>, _tx: std::sync::mpsc::Sender<WatchMsg>, _wake: impl Fn() + Send + 'static) {}

#[cfg(test)]
mod dedupe_tests {
    use super::*;

    #[test]
    fn duplicates_go_to_the_trash_and_come_back() {
        let d = std::env::temp_dir().join(format!("tv-dedupe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let db = d.join("library.db");
        let mut c = tv_core::db::open(&db).unwrap();
        for id in [1, 2] {
            c.execute("INSERT INTO roots(id, volume, rel, last_path) VALUES (?1, 'no-such-volume', ?1, ?2)", rusqlite::params![id, d.to_string_lossy()]).unwrap();
        }
        // a copy to move (10 / 11), one whose kept copy is in the Trash
        // (20 / 21), and a Live Photo (30 / 31) with its video (32 / 33)
        let rows: [(i64, i64, &str, Option<i64>); 8] =
            [(10, 1, "a", None), (11, 2, "a", None), (20, 1, "b", None), (21, 2, "b", None), (30, 1, "s", None), (31, 2, "s", None), (32, 1, "v", Some(30)), (33, 2, "v", Some(31))];
        for (id, root, key, live) in rows {
            c.execute(
                "INSERT INTO media(id, root_id, rel_path, size, mtime, is_video, match_kind, taken, taken_src, dedupe_key, seen_gen, live_of)
                 VALUES (?1, ?2, ?1, 5, 1, 0, 'none', 1, 'mtime', ?3, 1, ?4)",
                rusqlite::params![id, root, key, live],
            )
            .unwrap();
        }
        c.execute("UPDATE media SET favorited = 1 WHERE id = 11", []).unwrap();
        c.execute("INSERT INTO people(id, name) VALUES (1, 'Ann')", []).unwrap();
        c.execute("INSERT INTO media_people(media_id, person_id) VALUES (11, 1)", []).unwrap();
        c.execute("INSERT INTO binned(root_id, rel_path, at) SELECT root_id, rel_path, 1 FROM media WHERE id = 20", []).unwrap();
        let pairs = vec![(11, 10), (21, 20), (31, 30)];
        let mut done = Deduped::default();
        bin_dups(&mut c, &pairs, &mut done).unwrap();
        // 21 stays: the copy it would leave behind is in the Trash
        assert_eq!(done.pairs, vec![(11, 10), (31, 30)]);
        let n = |c: &tv_core::db::Connection, sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(n(&c, "SELECT COUNT(*) FROM media"), 8);
        assert_eq!(n(&c, "SELECT COUNT(*) FROM binned"), 3);
        assert_eq!(n(&c, "SELECT COUNT(*) FROM media_people WHERE media_id = 10"), 1);
        assert_eq!(n(&c, "SELECT favorited FROM media WHERE id = 10"), 1);
        // counted nowhere any more
        assert_eq!(stats(&db).unwrap().dups, 0);
        unbin_dups(&mut c, &done).unwrap();
        assert_eq!(n(&c, "SELECT COUNT(*) FROM binned"), 1);
        assert_eq!(n(&c, "SELECT COUNT(*) FROM media_people"), 1);
        assert_eq!(n(&c, "SELECT COUNT(*) FROM media WHERE favorited = 1"), 1);
        assert_eq!(stats(&db).unwrap().dups, 2);
        // a hidden folder above keeps nothing: its copies stay where they show
        tv_core::db::set_root_hidden(&c, 1, true).unwrap();
        assert_eq!(stats(&db).unwrap().dups, 0);
        assert!(stats(&db).unwrap().roots[0].hidden);
        assert!(dup_plan(&db, 2).map_or(true, |p| p.items.is_empty()));
        let mut none = Deduped::default();
        bin_dups(&mut c, &pairs, &mut none).unwrap();
        assert!(none.pairs.is_empty());
        tv_core::db::set_root_hidden(&c, 1, false).unwrap();
        assert_eq!(stats(&db).unwrap().dups, 2);
        // locked ones are left alone
        c.execute("INSERT INTO locked(media_key) VALUES ('a')", []).unwrap();
        assert_eq!(stats(&db).unwrap().dups, 1);
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// Library folders that are there now: (id, where).
pub fn online_roots(db: &Path) -> Vec<(i64, PathBuf)> {
    let Ok(c) = tv_core::db::open_reader(db) else { return Vec::new() };
    let Ok(mut st) = c.prepare("SELECT id, volume, rel, last_path FROM roots") else { return Vec::new() };
    let rows: Vec<(i64, String, String, String)> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map(|it| it.flatten().collect())
        .unwrap_or_default();
    rows.into_iter().filter_map(|(id, v, r, l)| tv_core::volume::current_root(&v, &r, &l).map(|p| (id, p))).collect()
}

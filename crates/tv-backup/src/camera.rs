//! Camera Roll Backup: photos this PC's own camera saved wait on the laptop
//! like staged phone photos, then move to the backup drive.

use crate::hash::hash_file;
use crate::plan;
use crate::store::{now, Store};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// A file changed this recently may still be written to.
pub const MIN_AGE_SECS: u64 = 10;

/// `%USERPROFILE%\Pictures\Camera Roll`, the known folder when Windows names one.
pub fn roll_dir() -> PathBuf {
    known_folder().unwrap_or_else(|| {
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        home.join("Pictures").join("Camera Roll")
    })
}

#[cfg(windows)]
fn known_folder() -> Option<PathBuf> {
    use windows::core::GUID;
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(id: *const GUID, flags: u32, token: *mut core::ffi::c_void, out: *mut *mut u16) -> i32;
    }
    // FOLDERID_CameraRoll
    let id = GUID::from_u128(0xAB5FB87B_7CE2_4F83_915D_550846C9537B);
    let mut p: *mut u16 = std::ptr::null_mut();
    let hr = unsafe { SHGetKnownFolderPath(&id, 0, std::ptr::null_mut(), &mut p) };
    if hr < 0 || p.is_null() {
        return None;
    }
    let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) });
    unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(p as *const core::ffi::c_void)) };
    (!s.is_empty()).then(|| PathBuf::from(s))
}

#[cfg(not(windows))]
fn known_folder() -> Option<PathBuf> {
    None
}

#[derive(Debug, Clone, Default)]
pub struct CameraSummary {
    pub staged: u64,
    pub bytes: u64,
    /// Skipped for now: changed in the last few seconds.
    pub recent: u64,
    pub failed: u64,
    pub cancelled: bool,
    pub notes: Vec<String>,
}

fn norm(rel: &str) -> String {
    rel.replace('\\', "/").trim_matches('/').to_lowercase()
}

/// The library root that covers `dir`; added (and scanned) when none does.
/// Returns its folder and whether it was added.
pub fn ensure_root(data_dir: &Path, dir: &Path) -> anyhow::Result<(PathBuf, bool)> {
    let v = tv_core::volume::resolve(dir)?;
    let mut c = tv_core::db::open(&data_dir.join("library.db"))?;
    let want = norm(&v.rel);
    let found = {
        let mut st = c.prepare("SELECT rel, last_path FROM roots WHERE volume=?1")?;
        let rows = st.query_map([&v.volume], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().find(|(rel, last)| {
            let r = norm(rel);
            (r.is_empty() || r == want || want.starts_with(&format!("{r}/"))) && Path::new(last).is_dir()
        })
    };
    if let Some((_, last)) = found {
        return Ok((PathBuf::from(last), false));
    }
    tv_core::scan::upsert_root(&c, dir)?;
    tv_core::scan::scan_root(&mut c, dir, |_, _, _| {})?;
    tv_core::db::pair_live(&c)?;
    crate::signal_library_changed(data_dir);
    Ok((dir.to_path_buf(), true))
}

fn mtime_secs(md: &std::fs::Metadata) -> i64 {
    md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Files under `dir`: (path, rel with `/`).
fn walk(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((d, rel)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(md) = e.metadata() else { continue };
            let sub = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            if md.is_dir() {
                stack.push((e.path(), sub));
            } else if md.is_file() {
                out.push((e.path(), sub));
            }
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

/// Stage every media file of the Camera Roll not seen before.
pub fn stage_roll(store: &Store, root: &Path, cancel: &AtomicBool) -> anyhow::Result<CameraSummary> {
    stage_roll_aged(store, root, MIN_AGE_SECS, cancel)
}

/// `stage_roll` with the age (seconds) a file must have.
///
/// Each new file is hashed and recorded as waiting (`src_root` = the roll,
/// `dest_rel` = `Photos from <year>/<name>`) and in the ledger, so it is not
/// taken again once it has moved. The roll becomes a library root if no root
/// covers it, so its photos show before they move.
pub fn stage_roll_aged(store: &Store, root: &Path, min_age: u64, cancel: &AtomicBool) -> anyhow::Result<CameraSummary> {
    let mut sum = CameraSummary::default();
    if !root.is_dir() {
        return Ok(sum);
    }
    let dev = store.camera_device()?;
    let (lib_root, _) = match ensure_root(store.data_dir(), root) {
        Ok(r) => r,
        Err(e) => {
            sum.notes.push(format!("Library: {e:#}"));
            (root.to_path_buf(), false)
        }
    };
    let root_s = root.to_string_lossy().into_owned();
    let mut touched: Vec<PathBuf> = Vec::new();
    for (path, rel) in walk(root) {
        if cancel.load(Ordering::Relaxed) {
            sum.cancelled = true;
            break;
        }
        let name = rel.rsplit('/').next().unwrap_or(&rel).to_string();
        if name.to_ascii_lowercase().ends_with(".part") || !plan::is_media(&name) {
            continue;
        }
        let Ok(md) = std::fs::metadata(&path) else { continue };
        let (size, mtime) = (md.len(), mtime_secs(&md));
        let key = format!("{rel}|{size}");
        if store.ledger_has(dev.id, &key).unwrap_or(false) || store.staged_has(&rel).unwrap_or(false) {
            continue;
        }
        if now().saturating_sub(mtime) < min_age as i64 {
            sum.recent += 1;
            continue;
        }
        let sha = match hash_file(&path) {
            Ok(h) => h,
            Err(e) => {
                sum.failed += 1;
                if sum.notes.len() < 5 {
                    sum.notes.push(format!("{rel}: {e:#}"));
                }
                continue;
            }
        };
        // changed while it was read: take it next time
        if std::fs::metadata(&path).map(|m| (m.len(), mtime_secs(&m))).ok() != Some((size, mtime)) {
            sum.recent += 1;
            continue;
        }
        let dest = format!("Photos from {}/{}", plan::year_of(mtime), name);
        if let Err(e) = store.staged_add_from(&rel, size, &sha, Some(dev.id), Some(&root_s), Some(&dest)).and_then(|_| store.ledger_add(dev.id, &key, size)) {
            sum.failed += 1;
            sum.notes.push(format!("{rel}: {e:#}"));
            continue;
        }
        sum.staged += 1;
        sum.bytes += size;
        if let Some(d) = path.parent() {
            if !touched.iter().any(|t| t == d) {
                touched.push(d.to_path_buf());
            }
        }
    }
    if !touched.is_empty() {
        let idx = || -> anyhow::Result<()> {
            let mut c = tv_core::db::open(&store.data_dir().join("library.db"))?;
            tv_core::scan::scan_dirs(&mut c, &lib_root, &touched, |_, _, _| {})?;
            tv_core::db::pair_live(&c)?;
            crate::signal_library_changed(store.data_dir());
            Ok(())
        };
        if let Err(e) = idx() {
            sum.notes.push(format!("Indexing: {e:#}"));
        }
    }
    Ok(sum)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tvb-cam-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A file last changed at `secs` since the epoch.
    pub(crate) fn put_at(p: &Path, bytes: &[u8], secs: u64) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
        std::fs::File::options().write(true).open(p).unwrap().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)).unwrap();
    }

    #[test]
    fn stages_old_media_only_once() {
        let base = tmp("stage");
        let (data, cam) = (base.join("data"), base.join("Camera Roll"));
        let store = crate::store::open(&data).unwrap();
        put_at(&cam.join("a.jpg"), b"alpha", 1_600_000_000);
        put_at(&cam.join("b.jpg.part"), b"half", 1_600_000_000);
        put_at(&cam.join("notes.txt"), b"x", 1_600_000_000);
        put_at(&cam.join("sub").join("d.mp4"), b"video", 1_650_000_000);
        std::fs::write(cam.join("c.jpg"), b"just now").unwrap();
        let stop = AtomicBool::new(false);

        let s = stage_roll(&store, &cam, &stop).unwrap();
        assert_eq!((s.staged, s.recent, s.failed), (2, 1, 0), "{:?}", s.notes);
        let rows = store.staged_list().unwrap();
        assert_eq!(rows.len(), 2);
        let a = rows.iter().find(|r| r.rel == "a.jpg").unwrap();
        assert_eq!(a.dest_rel.as_deref(), Some("Photos from 2020/a.jpg"));
        assert_eq!(a.src_root.as_deref(), Some(cam.to_string_lossy().as_ref()));
        let d = rows.iter().find(|r| r.rel == "sub/d.mp4").unwrap();
        assert_eq!(d.dest_rel.as_deref(), Some("Photos from 2022/d.mp4"));
        let dev = store.camera_device().unwrap();
        assert_eq!(a.device_id, Some(dev.id));
        assert!(store.ledger_has(dev.id, "a.jpg|5").unwrap());

        // the roll is now a library root and its photos are in it
        let c = tv_core::db::open(&data.join("library.db")).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM media", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3, "a, c and d");
        drop(c);

        // nothing twice; the recent file waits for its age
        let s = stage_roll(&store, &cam, &stop).unwrap();
        assert_eq!((s.staged, s.recent), (0, 1));
        let s = stage_roll_aged(&store, &cam, 0, &stop).unwrap();
        assert_eq!(s.staged, 1);
        assert_eq!(store.staged_list().unwrap().len(), 3);
        // a missing folder is not an error
        assert_eq!(stage_roll(&store, &base.join("nope"), &stop).unwrap().staged, 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn existing_parent_root_is_reused() {
        let base = tmp("parent");
        let (data, pics) = (base.join("data"), base.join("Pictures"));
        let cam = pics.join("Camera Roll");
        put_at(&cam.join("a.jpg"), b"alpha", 1_600_000_000);
        std::fs::create_dir_all(&data).unwrap();
        let c = tv_core::db::open(&data.join("library.db")).unwrap();
        tv_core::scan::upsert_root(&c, &pics).unwrap();
        drop(c);
        let (root, added) = ensure_root(&data, &cam).unwrap();
        assert_eq!((root, added), (pics.clone(), false));
        let other = base.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let (root, added) = ensure_root(&data, &other).unwrap();
        assert!(added && root == other);
        let _ = std::fs::remove_dir_all(&base);
    }
}

//! Run a backup: copy new files from a phone into `<dest>/Photos from YYYY/`,
//! verify each by hash, remember them in the ledger, then index them.

use crate::hash::{hash_file, HashingWriter};
use crate::plan::{self, CopyItem};
use crate::source::{PhoneObj, PhoneSource};
use crate::store::{now, Device, Store};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Space kept free on the destination.
pub const SPARE_BYTES: u64 = 2 << 30;

#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
    pub bytes: u64,
    /// File being copied.
    pub note: String,
}

#[derive(Debug, Clone, Default)]
pub struct RunSummary {
    pub run_id: i64,
    pub copied: u64,
    pub skipped: u64,
    pub failed: u64,
    pub bytes: u64,
    /// Items not copied because the destination was too full.
    pub no_room: u64,
    pub cancelled: bool,
    /// Folder the copies went into.
    pub root: PathBuf,
    /// Where each copied file landed, relative to `root` (`/` separators).
    pub rels: Vec<String>,
    /// First few failures.
    pub notes: Vec<String>,
    /// Advice for the user (iPhone settings, locked phone).
    pub hints: Vec<String>,
}

fn dest_path(root: &Path, rel: &str) -> PathBuf {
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

enum Outcome {
    /// `rel` is where it landed (the planned name, or the next free " (n)" one).
    Copied { sha: String, size: u64, rel: String },
    Identical,
}

/// Copy one item. The `.part` file is removed on any error.
fn copy_one(src: &dyn PhoneSource, it: &CopyItem, root: &Path) -> anyhow::Result<Outcome> {
    let dst = dest_path(root, &it.rel);
    let part = part_of(&dst);
    let r = (|| -> anyhow::Result<Outcome> {
        std::fs::create_dir_all(dst.parent().unwrap_or(root))?;
        let mut w = HashingWriter::new(std::fs::File::create(&part)?)?;
        src.read(&it.obj, &mut w as &mut dyn Write)?;
        w.flush()?;
        let (f, sha, n) = w.finish()?;
        if n < it.obj.size {
            anyhow::bail!("only {n} of {} bytes read", it.obj.size);
        }
        let when = it.obj.date.filter(|&d| d > 0).map(|d| std::time::UNIX_EPOCH + std::time::Duration::from_secs(d as u64)).unwrap_or_else(std::time::SystemTime::now);
        f.set_modified(when)?;
        f.sync_all()?;
        drop(f);
        // read it back: what is on disk must be what came off the phone
        if hash_file(&part)? != sha {
            anyhow::bail!("verification failed");
        }
        // a different file may hold the name: take the next free " (n)" one
        let mut rel = it.rel.clone();
        let mut dst = dst;
        let mut k = 1u32;
        while dst.exists() {
            if hash_file(&dst)? == sha {
                let _ = std::fs::remove_file(&part);
                return Ok(Outcome::Identical);
            }
            k += 1;
            if k > 999 {
                anyhow::bail!("no free name");
            }
            rel = plan::with_suffix(&it.rel, k);
            dst = dest_path(root, &rel);
        }
        std::fs::rename(&part, &dst)?;
        Ok(Outcome::Copied { sha, size: n, rel })
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    r
}

/// Back up everything new on `src` into `dest_root`. With `laptop`, each file is
/// also recorded as waiting to move to the drive.
pub fn backup(
    src: &dyn PhoneSource,
    store: &Store,
    device: &Device,
    dest_root: &Path,
    laptop: bool,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> anyhow::Result<RunSummary> {
    std::fs::create_dir_all(dest_root)?;
    let run_id = store.run_start("backup", Some(device.id), if laptop { "laptop" } else { "drive" })?;
    let mut sum = RunSummary { run_id, root: dest_root.to_path_buf(), ..Default::default() };
    let r = run(src, store, device, dest_root, laptop, progress, cancel, &mut sum);
    if let Err(e) = &r {
        sum.notes.push(format!("{e:#}"));
    }
    let note = (!sum.notes.is_empty() || !sum.hints.is_empty()).then(|| sum.notes.iter().chain(sum.hints.iter()).cloned().collect::<Vec<_>>().join("; "));
    store.run_finish(run_id, sum.copied, sum.skipped, sum.failed, sum.bytes, note.as_deref())?;
    r.map(|_| sum)
}

#[allow(clippy::too_many_arguments)]
fn run(
    src: &dyn PhoneSource,
    store: &Store,
    device: &Device,
    dest_root: &Path,
    laptop: bool,
    progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
    sum: &mut RunSummary,
) -> anyhow::Result<()> {
    let objs = src.list()?;
    if objs.is_empty() {
        sum.hints.push("Nothing was found on the phone. Unlock it and tap Trust or Allow.".into());
    } else if device.kind == "iphone" {
        let has = |exts: &[&str]| {
            objs.iter().filter(|o| !o.folder.starts_with(plan::HIDDEN_FOLDER)).any(|o| {
                let e = o.name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
                exts.contains(&e.as_str())
            })
        };
        if has(&["jpg", "jpeg"]) && !has(&["heic", "heif"]) {
            sum.hints.push("Only JPEG files are listed. On the iPhone, set Settings > Photos > Transfer to Mac or PC to Keep Originals.".into());
        }
    }

    let planned = plan_new(objs, store, device, Some(dest_root), true);
    sum.skipped += planned.known;
    let mut items = planned.items;

    // keep spare room: take what fits, newest first
    let free = crate::drive::free_bytes(dest_root).unwrap_or(u64::MAX).saturating_sub(SPARE_BYTES);
    let mut need = 0u64;
    let fit = items
        .iter()
        .position(|i| {
            need = need.saturating_add(i.obj.size);
            need > free
        })
        .unwrap_or(items.len());
    if fit < items.len() {
        sum.no_room = (items.len() - fit) as u64;
        items.truncate(fit);
        sum.notes.push(format!("{} items left on the phone: not enough room", sum.no_room));
    }

    src.prepare(&items.iter().map(|i| &i.obj).collect::<Vec<_>>());

    let total = items.len() as u64;
    let mut touched: BTreeSet<PathBuf> = BTreeSet::new();
    let mut fails = 0usize;
    for (i, it) in items.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            sum.cancelled = true;
            break;
        }
        // a hidden photo's name stays out of the status and the log
        let shown = if plan::is_locked_rel(&it.rel) { "Hidden item" } else { &it.obj.name };
        progress(Progress { done: i as u64, total, bytes: sum.bytes, note: shown.to_string() });
        match copy_one(src, it, dest_root) {
            Ok(Outcome::Copied { sha, size, rel }) => {
                if let Err(e) = store.ledger_add(device.id, &it.obj.key, size).and_then(|_| if laptop { store.staged_add(&rel, size, &sha, Some(device.id)) } else { Ok(()) }) {
                    sum.failed += 1;
                    sum.notes.push(format!("{shown}: {e:#}"));
                    continue;
                }
                sum.copied += 1;
                sum.bytes += size;
                sum.rels.push(rel.clone());
                if let Some(d) = dest_path(dest_root, &rel).parent() {
                    touched.insert(d.to_path_buf());
                }
            }
            Ok(Outcome::Identical) => {
                let _ = store.ledger_add(device.id, &it.obj.key, it.obj.size);
                sum.skipped += 1;
            }
            Err(e) => {
                sum.failed += 1;
                fails += 1;
                if fails <= 5 {
                    sum.notes.push(format!("{shown}: {e:#}"));
                }
            }
        }
    }
    progress(Progress { done: sum.copied + sum.skipped + sum.failed, total, bytes: sum.bytes, note: String::new() });

    if !touched.is_empty() {
        let dirs: Vec<PathBuf> = touched.into_iter().collect();
        if let Err(e) = index(store.data_dir(), dest_root, &dirs, &sum.rels) {
            sum.notes.push(format!("Indexing: {e:#}"));
        }
    }
    Ok(())
}

/// What a backup would take from a phone.
#[derive(Debug, Clone, Default)]
pub struct NewItems {
    pub items: Vec<CopyItem>,
    /// Files the library already has under the same name and size.
    pub known: u64,
}

impl NewItems {
    /// (count, bytes) of the items.
    pub fn totals(&self) -> (u64, u64) {
        (self.items.len() as u64, self.items.iter().map(|i| i.obj.size).sum())
    }
}

/// The files of `objs` a backup would copy: media the ledger lacks, minus what
/// the library already holds under the same name and size. `dest_root` (when
/// known) settles names that are taken there. With `remember`, the files the
/// library already has are added to the ledger.
pub fn plan_new(objs: Vec<PhoneObj>, store: &Store, device: &Device, dest_root: Option<&Path>, remember: bool) -> NewItems {
    let has = |k: &str| store.ledger_has(device.id, k).unwrap_or(false);
    let exists = |rel: &str| dest_root.and_then(|r| std::fs::metadata(dest_path(r, rel)).ok()).filter(|m| m.is_file()).map(|m| m.len());
    let mut items = plan::plan(objs, &has, &exists, plan::year_of(now()));
    let known = library_names(store.data_dir());
    let mut skipped = 0u64;
    items.retain(|it| {
        if !known.contains(&(it.obj.name.to_lowercase(), it.obj.size)) {
            return true;
        }
        if remember {
            let _ = store.ledger_add(device.id, &it.obj.key, it.obj.size);
        }
        skipped += 1;
        false
    });
    NewItems { items, known: skipped }
}

/// (file name lower-cased, size) of every file in the library, and of edited
/// files as they were before (the phone still has those).
fn library_names(data_dir: &Path) -> std::collections::HashSet<(String, u64)> {
    let mut out = std::collections::HashSet::new();
    let Ok(c) = tv_core::db::open_reader(&data_dir.join("library.db")) else { return out };
    // (a library from before edits has no such table)
    if let Ok(mut st) = c.prepare("SELECT name, size FROM was_known") {
        if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
            out.extend(rows.flatten().map(|(name, size)| (name, size as u64)));
        }
    }
    let Ok(mut st) = c.prepare("SELECT rel_path, size FROM media") else { return out };
    if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
        for (rel, size) in rows.flatten() {
            let name = rel.rsplit(['/', '\\']).next().unwrap_or(&rel).to_lowercase();
            out.insert((name, size as u64));
        }
    }
    out
}

/// Add the new files to the library database.
fn index(data_dir: &Path, root: &Path, dirs: &[PathBuf], rels: &[String]) -> anyhow::Result<()> {
    let mut c = tv_core::db::open(&data_dir.join("library.db"))?;
    let root_id = tv_core::scan::upsert_root(&c, root)?;
    tv_core::scan::scan_dirs(&mut c, root, dirs, |_, _, _| {})?;
    tv_core::db::pair_live(&c)?;
    // hidden on the phone: locked here, before the app hears of them
    let mut hidden = Vec::new();
    for rel in rels.iter().filter(|r| plan::is_locked_rel(r)) {
        let mut st = c.prepare_cached("SELECT id FROM media WHERE root_id=?1 AND rel_path=?2")?;
        let mut rows = st.query(rusqlite::params![root_id, rel])?;
        if let Some(r) = rows.next()? {
            hidden.push(r.get::<_, i64>(0)?);
        }
    }
    tv_core::db::set_locked(&mut c, &hidden, true)?;
    crate::signal_library_changed(data_dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{FolderSource, PhoneObj};

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tvb-imp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(p: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    fn media_rows(data: &Path) -> Vec<String> {
        let c = tv_core::db::open(&data.join("library.db")).unwrap();
        let mut st = c.prepare("SELECT rel_path FROM media ORDER BY rel_path").unwrap();
        st.query_map([], |r| r.get::<_, String>(0)).unwrap().map(|r| r.unwrap()).collect()
    }

    #[test]
    fn end_to_end_with_folder_source() {
        let base = tmp("e2e");
        let phone = base.join("phone");
        put(&phone.join("DCIM/100APPLE/IMG_0001.JPG"), b"jpeg one");
        put(&phone.join("DCIM/100APPLE/IMG_0002.HEIC"), b"heic two");
        put(&phone.join("DCIM/100APPLE/IMG_0002.MOV"), b"mov two");
        put(&phone.join("DCIM/100APPLE/IMG_0002.AAE"), b"sidecar");
        put(&phone.join("DCIM/101APPLE/IMG_0001.JPG"), b"jpeg other");
        let data = base.join("data");
        let dest = base.join("dest");
        let store = crate::store::open(&data).unwrap();
        let src = FolderSource::new(&phone, "Test phone");
        let dev = store.upsert_device(&src.info()).unwrap();
        let cancel = AtomicBool::new(false);

        let s = backup(&src, &store, &dev, &dest, false, &|_| {}, &cancel).unwrap();
        assert_eq!((s.copied, s.skipped, s.failed), (4, 0, 0), "{:?}", s.notes);
        assert_eq!(s.rels.len(), 4);
        assert_eq!(s.root, dest);
        assert!(s.rels.contains(&format!("Photos from {}/IMG_0002.HEIC", plan::year_of(now()))));
        let year = plan::year_of(now());
        let dir = dest.join(format!("Photos from {year}"));
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, vec!["IMG_0001 (2).JPG", "IMG_0001.JPG", "IMG_0002.HEIC", "IMG_0002.MOV"]);
        assert!(std::fs::read_dir(&dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".part")));
        assert_eq!(std::fs::read(dir.join("IMG_0002.HEIC")).unwrap(), b"heic two");
        assert!(store.ledger_has(dev.id, "DCIM/100APPLE/IMG_0001.JPG|8").unwrap());
        assert_eq!(store.staged_totals().unwrap(), (0, 0));
        assert_eq!(store.runs(5).unwrap()[0].copied, 4);

        let rows = media_rows(&data);
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(rows.iter().all(|r| r.starts_with(&format!("Photos from {year}/"))));
        let c = tv_core::db::open(&data.join("library.db")).unwrap();
        let live: i64 = c.query_row("SELECT COUNT(*) FROM media WHERE live_of IS NOT NULL", [], |r| r.get(0)).unwrap();
        assert_eq!(live, 1);

        // second run: nothing new
        let s2 = backup(&src, &store, &dev, &dest, false, &|_| {}, &cancel).unwrap();
        assert_eq!((s2.copied, s2.skipped, s2.failed), (0, 0, 0));
        drop(c);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn laptop_stages_and_identical_is_skipped() {
        let base = tmp("lap");
        let phone = base.join("phone");
        put(&phone.join("a/one.jpg"), b"1111");
        let data = base.join("data");
        let dest = base.join("stage");
        let store = crate::store::open(&data).unwrap();
        let src = FolderSource::new(&phone, "P");
        let dev = store.upsert_device(&src.info()).unwrap();
        let cancel = AtomicBool::new(false);
        let s = backup(&src, &store, &dev, &dest, true, &|_| {}, &cancel).unwrap();
        assert_eq!(s.copied, 1);
        assert_eq!(store.staged_totals().unwrap(), (1, 4));
        assert!(store.staged_list().unwrap()[0].rel.starts_with("Photos from "));

        // forgotten phone: same file is already there with the same hash
        store.forget(dev.id).unwrap();
        let dev = store.upsert_device(&src.info()).unwrap();
        let s = backup(&src, &store, &dev, &dest, false, &|_| {}, &cancel).unwrap();
        assert_eq!((s.copied, s.skipped, s.failed), (0, 1, 0), "{:?}", s.notes);
        assert!(store.ledger_has(dev.id, "a/one.jpg|4").unwrap());
        assert_eq!(store.staged_totals().unwrap(), (1, 4));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn plan_new_counts_without_copying() {
        let base = tmp("pn");
        let phone = base.join("phone");
        put(&phone.join("a/one.jpg"), b"1111");
        put(&phone.join("a/two.jpg"), b"22222");
        put(&phone.join("a/note.txt"), b"x");
        let data = base.join("data");
        let store = crate::store::open(&data).unwrap();
        let src = FolderSource::new(&phone, "P");
        let dev = store.upsert_device(&src.info()).unwrap();
        let n = plan_new(src.list().unwrap(), &store, &dev, None, false);
        assert_eq!((n.totals(), n.known), ((2, 9), 0));
        // one is in the library already (same name and size): not new, and only remembered on request
        let c = tv_core::db::open(&data.join("library.db")).unwrap();
        let root = base.join("lib");
        put(&root.join("x/one.jpg"), b"1111");
        tv_core::scan::upsert_root(&c, &root).unwrap();
        drop(c);
        let mut c = tv_core::db::open(&data.join("library.db")).unwrap();
        tv_core::scan::scan_root(&mut c, &root, |_, _, _| {}).unwrap();
        drop(c);
        let n = plan_new(src.list().unwrap(), &store, &dev, None, false);
        assert_eq!((n.totals(), n.known), ((1, 5), 1));
        assert!(!store.ledger_has(dev.id, "a/one.jpg|4").unwrap());
        plan_new(src.list().unwrap(), &store, &dev, None, true);
        assert!(store.ledger_has(dev.id, "a/one.jpg|4").unwrap());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_edited_file_is_not_brought_back_unedited() {
        let base = tmp("wk");
        let (phone, root, data) = (base.join("phone"), base.join("lib"), base.join("data"));
        put(&phone.join("a/one.jpg"), b"1111");
        put(&root.join("x/one.jpg"), b"1111");
        let store = crate::store::open(&data).unwrap();
        let src = FolderSource::new(&phone, "P");
        let dev = store.upsert_device(&src.info()).unwrap();
        let mut c = tv_core::db::open(&data.join("library.db")).unwrap();
        tv_core::scan::scan_root(&mut c, &root, |_, _, _| {}).unwrap();
        // edited: the library's file has another size now
        put(&root.join("x/one.jpg"), b"1111 edited");
        let id: i64 = c.query_row("SELECT id FROM media", [], |r| r.get(0)).unwrap();
        let (size, mtime) = tv_core::db::file_stat(&root.join("x/one.jpg")).unwrap();
        tv_core::db::meta_edited(&c, id, Some(tv_core::meta_edit::When { utc: 0, off: 0 }), None, size, mtime, None, None).unwrap();
        let n = plan_new(src.list().unwrap(), &store, &dev, None, false);
        assert_eq!((n.totals().0, n.known), (0, 1));
        // another picture under the same name is still new
        put(&phone.join("a/one.jpg"), b"22222222");
        let n = plan_new(src.list().unwrap(), &store, &dev, None, false);
        assert_eq!((n.totals(), n.known), ((1, 8), 0));
        // a library from before edits has no was_known table
        c.execute_batch("DROP TABLE was_known").unwrap();
        put(&phone.join("a/one.jpg"), b"1111 edited");
        let n = plan_new(src.list().unwrap(), &store, &dev, None, false);
        assert_eq!(n.known, 1);
        drop(c);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn taken_name_gets_a_suffix() {
        let base = tmp("suf");
        let phone = base.join("phone");
        put(&phone.join("a/IMG.jpg"), b"BBBB");
        let data = base.join("data");
        let dest = base.join("dest");
        let year = plan::year_of(now());
        let dir = dest.join(format!("Photos from {year}"));
        // same size, different content: the plan keeps the name, the copy must not fail
        put(&dir.join("IMG.jpg"), b"AAAA");
        let store = crate::store::open(&data).unwrap();
        let src = FolderSource::new(&phone, "P");
        let dev = store.upsert_device(&src.info()).unwrap();
        let cancel = AtomicBool::new(false);
        let s = backup(&src, &store, &dev, &dest, true, &|_| {}, &cancel).unwrap();
        assert_eq!((s.copied, s.failed), (1, 0), "{:?}", s.notes);
        assert_eq!(std::fs::read(dir.join("IMG.jpg")).unwrap(), b"AAAA");
        assert_eq!(std::fs::read(dir.join("IMG (2).jpg")).unwrap(), b"BBBB");
        assert_eq!(store.staged_list().unwrap()[0].rel, format!("Photos from {year}/IMG (2).jpg"));
        // a forgotten phone again: the (2) copy is identical, so it is skipped
        store.forget(dev.id).unwrap();
        let dev = store.upsert_device(&src.info()).unwrap();
        let s = backup(&src, &store, &dev, &dest, false, &|_| {}, &cancel).unwrap();
        assert_eq!((s.copied, s.skipped, s.failed), (0, 1, 0), "{:?}", s.notes);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cancel_and_failure() {
        let base = tmp("can");
        let phone = base.join("phone");
        put(&phone.join("x.jpg"), b"x");
        let data = base.join("data");
        let dest = base.join("dest");
        let store = crate::store::open(&data).unwrap();
        let src = FolderSource::new(&phone, "P");
        let dev = store.upsert_device(&src.info()).unwrap();
        let stop = AtomicBool::new(true);
        let s = backup(&src, &store, &dev, &dest, false, &|_| {}, &stop).unwrap();
        assert!(s.cancelled);
        assert_eq!(s.copied, 0);

        // a source that fails on one file does not stop the rest
        struct Flaky(FolderSource);
        impl PhoneSource for Flaky {
            fn info(&self) -> crate::source::DeviceInfo {
                self.0.info()
            }
            fn list(&self) -> anyhow::Result<Vec<PhoneObj>> {
                self.0.list()
            }
            fn read(&self, o: &PhoneObj, out: &mut dyn Write) -> anyhow::Result<u64> {
                if o.name == "bad.jpg" {
                    out.write_all(b"par")?;
                    anyhow::bail!("unplugged");
                }
                self.0.read(o, out)
            }
        }
        put(&phone.join("bad.jpg"), b"badbad");
        let go = AtomicBool::new(false);
        let s = backup(&Flaky(FolderSource::new(&phone, "P")), &store, &dev, &dest, false, &|_| {}, &go).unwrap();
        assert_eq!((s.copied, s.failed), (1, 1));
        assert!(s.notes[0].contains("bad.jpg"));
        let year = plan::year_of(now());
        assert!(!dest.join(format!("Photos from {year}")).join("bad.jpg.part").exists());
        assert!(!store.ledger_has(dev.id, "bad.jpg|6").unwrap());
        let _ = std::fs::remove_dir_all(&base);
    }
}

//! Synthetic files and databases only, in temp folders.

use super::*;
use crate::meta_edit::{create_sidecar, write_sidecar, Change};
use crate::{db, health, relocate, scan};

/// 2019-03-04 05:06:07 UTC.
const T: i64 = 1_551_675_967;
/// 2021-07-08 09:10:11 at +05:30.
const NEW: When = When { utc: 1_625_715_611, off: 19_800 };
const PLACE: (f64, f64) = (-33.868812, -151.209345);
const KARACHI: (f64, f64) = (24.86, 67.01);
const YEAR: &str = "Photos from 2019";

struct Lib {
    dir: PathBuf,
    root: PathBuf,
    c: Connection,
}

impl Drop for Lib {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Lib {
    fn new() -> Lib {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tv-um-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("Takeout");
        std::fs::create_dir_all(root.join(YEAR)).unwrap();
        let c = db::open(&dir.join("library.db")).unwrap();
        Lib { dir, root, c }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
    }

    fn put(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let p = self.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, bytes).unwrap();
        p
    }

    /// A Takeout .json for `media` (a name in the same folder).
    fn json(&self, media: &str, taken: i64, geo: Option<(f64, f64)>) -> PathBuf {
        let name = media.rsplit('/').next().unwrap();
        let (la, lo) = geo.unwrap_or((0.0, 0.0));
        let j = format!(r#"{{"title": "{name}", "photoTakenTime": {{"timestamp": "{taken}"}}, "geoData": {{"latitude": {la}, "longitude": {lo}, "altitude": 7.0}}}}"#);
        self.put(&format!("{media}.supplemental-metadata.json"), j.as_bytes())
    }

    fn scan(&mut self) {
        scan::scan_root(&mut self.c, &self.root, |_, _, _| {}).unwrap();
    }

    /// Every row read and written again.
    fn rescan(&mut self) {
        self.c.execute("UPDATE media SET mtime = -1", []).unwrap();
        self.scan();
        tz::assign_offsets(&mut self.c).unwrap();
    }

    fn id(&self, rel: &str) -> i64 {
        self.c.query_row("SELECT id FROM media WHERE rel_path=?1", [rel], |r| r.get(0)).unwrap()
    }

    fn get<T: rusqlite::types::FromSql>(&self, col: &str, rel: &str) -> T {
        self.c.query_row(&format!("SELECT {col} FROM media WHERE rel_path=?1"), [rel], |r| r.get(0)).unwrap()
    }

    fn date(&self, rel: &str) -> (i64, i64) {
        (self.get("taken", rel), self.get("tz_offset_s", rel))
    }

    fn place(&self, rel: &str) -> (Option<f64>, Option<f64>) {
        (self.get("lat", rel), self.get("lon", rel))
    }

    fn count(&self, sql: &str) -> i64 {
        self.c.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn locked(&self, rel: &str) -> bool {
        self.count(&format!("SELECT COUNT(*) FROM media m JOIN locked l ON l.media_key = m.dedupe_key WHERE m.rel_path = '{rel}'")) > 0
    }

    fn people(&self, rel: &str) -> Vec<String> {
        self.c
            .prepare("SELECT p.name FROM media m JOIN media_people mp ON mp.media_id = m.id JOIN people p ON p.id = mp.person_id WHERE m.rel_path=?1 ORDER BY p.name")
            .unwrap()
            .query_map([rel], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    /// What the app's worker does, a byte added standing in for the rewrite.
    fn edit(&mut self, rel: &str, ch: Change) -> Vec<Target> {
        let targets = edit_targets(&self.c, self.id(rel)).unwrap();
        let ids: Vec<i64> = targets.iter().filter_map(|t| t.id).collect();
        edit_begin(&self.c, &ids).unwrap();
        for j in targets.iter().filter_map(|t| t.json.as_ref()) {
            pin_others(&self.c, j, &ids).unwrap();
        }
        let mut done = Vec::new();
        for t in &targets {
            let ch = Change { when: ch.when.map(|w| When { utc: w.utc + t.live_gap, off: w.off }), place: ch.place };
            let mut bytes = std::fs::read(&t.path).unwrap();
            bytes.push(b'!');
            std::fs::write(&t.path, bytes).unwrap();
            let json = match &t.json {
                Some(j) => {
                    write_sidecar(j, &ch).unwrap();
                    Some(j.clone())
                }
                None => Some(create_sidecar(&t.path, &ch).unwrap()),
            };
            done.push((t.id, ch, t.path.clone(), json));
        }
        for (id, ch, path, json) in done {
            let Some(id) = id else { continue };
            let (size, mtime) = file_stat(&path).unwrap();
            let jm = json.as_ref().map(|j| file_stat(j).unwrap().1);
            meta_edited(&self.c, id, ch.when, ch.place, size, mtime, json.as_deref(), jm).unwrap();
        }
        targets
    }

    fn dump(&self) -> Vec<String> {
        let mut out = Vec::new();
        for sql in [
            "SELECT quote(id)||quote(rel_path)||quote(size)||quote(mtime)||quote(taken)||quote(tz_offset_s)||quote(taken_src)||quote(lat)||quote(lon)||quote(dedupe_key)||quote(json_path)||quote(json_mtime)||quote(match_kind) FROM media ORDER BY 1",
            "SELECT quote(rel_path)||quote(taken)||quote(tz_off)||quote(lat)||quote(lon)||quote(src)||quote(held)||quote(pinned) FROM user_meta ORDER BY 1",
            "SELECT quote(media_key) FROM locked ORDER BY 1",
            "SELECT quote(media_key)||quote(name)||quote(added) FROM people_edits ORDER BY 1",
            "SELECT quote(name)||quote(size) FROM was_known ORDER BY 1",
        ] {
            let v: Vec<String> = self.c.prepare(sql).unwrap().query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
            out.extend(v);
        }
        out
    }
}

fn both() -> Change {
    Change { when: Some(NEW), place: Some(PLACE) }
}

fn name(p: &Path) -> String {
    p.file_name().unwrap().to_string_lossy().into_owned()
}

/// A JPEG whose only EXIF is DateTimeOriginal (the camera's clock, no offset).
fn camera_jpeg(wall: &str) -> Vec<u8> {
    let mut t = b"II*\0\x08\0\0\0".to_vec();
    let entry = |t: &mut Vec<u8>, tag: u16, ty: u16, n: u32, v: u32| {
        t.extend(tag.to_le_bytes());
        t.extend(ty.to_le_bytes());
        t.extend(n.to_le_bytes());
        t.extend(v.to_le_bytes());
    };
    t.extend(1u16.to_le_bytes());
    entry(&mut t, 0x8769, 4, 1, 26);
    t.extend(0u32.to_le_bytes());
    t.extend(1u16.to_le_bytes());
    entry(&mut t, 0x9003, 2, 20, 44);
    t.extend(0u32.to_le_bytes());
    t.extend(wall.as_bytes());
    t.push(0);
    let mut j = vec![0xFF, 0xD8, 0xFF, 0xE1];
    j.extend(((t.len() + 8) as u16).to_be_bytes());
    j.extend(b"Exif\0\0");
    j.extend(t);
    j.extend([0xFF, 0xD9]);
    j
}

#[test]
fn a_locked_live_photo_keeps_its_values_lock_and_people() {
    let mut l = Lib::new();
    let (still, video) = (format!("{YEAR}/IMG_1.HEIC"), format!("{YEAR}/IMG_1.MP4"));
    l.put(&still, b"still bytes");
    l.put(&video, b"video bytes!!");
    l.json(&still, T, Some(KARACHI));
    l.json(&video, T + 2, Some(KARACHI));
    l.scan();
    let id = l.id(&still);
    db::set_locked(&mut l.c, &[id], true).unwrap();
    db::edit_people(&mut l.c, &[id], "Ann", true).unwrap();

    let targets = l.edit(&video, both());
    let gaps: Vec<(String, i64)> = targets.iter().map(|t| (name(&t.path), t.live_gap)).collect();
    assert_eq!(gaps, [("IMG_1.HEIC".to_string(), 0), ("IMG_1.MP4".to_string(), 2)]);
    let check = |l: &Lib| {
        assert_eq!(l.date(&still), (NEW.utc, NEW.off as i64));
        assert_eq!(l.date(&video), (NEW.utc + 2, NEW.off as i64));
        assert_eq!(l.place(&still), (Some(PLACE.0), Some(PLACE.1)));
        assert_eq!(l.get::<Option<i64>>("live_of", &video), Some(l.id(&still)));
        assert!(l.locked(&still) && l.locked(&video));
        assert_eq!(l.people(&still), ["Ann"]);
        assert_eq!(l.count("SELECT COUNT(*) FROM locked"), 2, "nothing left on the old keys");
        assert_eq!(l.count("SELECT COUNT(*) FROM people_edits"), 1);
    };
    check(&l);
    l.rescan();
    check(&l);
    // a new library from the same files and user_meta
    l.c.execute("DELETE FROM media", []).unwrap();
    l.scan();
    check(&l);
    // unlocking takes the video's lock too
    let id = l.id(&still);
    db::set_locked(&mut l.c, &[id], false).unwrap();
    assert_eq!(l.count("SELECT COUNT(*) FROM locked"), 0);
}

#[test]
fn values_beat_old_json_exif_and_file_time_even_before_1970() {
    let mut l = Lib::new();
    let (a, v) = (format!("{YEAR}/a.jpg"), format!("{YEAR}/clip.mp4"));
    l.put(&a, &camera_jpeg("2019:03:04 05:06:07"));
    l.put(&v, b"a video dated by its file time");
    l.scan();
    let old = When { utc: -86_400 * 400, off: 3600 };
    for rel in [&a, &v] {
        let (size, mtime) = file_stat(&l.path(rel)).unwrap();
        meta_edited(&l.c, l.id(rel), Some(old), None, size, mtime, None, None).unwrap();
    }
    l.rescan();
    for rel in [&a, &v] {
        assert_eq!(l.date(rel), (old.utc, 3600));
        assert_eq!(l.get::<String>("taken_src", rel), "json");
        assert_eq!(l.get::<Option<i64>>("exif_local", rel), None);
    }
    // and whatever else rewrote a row
    l.c.execute("UPDATE media SET taken = 5, tz_offset_s = 0, lat = 1, lon = 1", []).unwrap();
    tz::assign_offsets(&mut l.c).unwrap();
    assert_eq!(l.date(&a), (old.utc, 3600));
}

#[test]
fn health_drops_an_edited_item_and_a_created_json_counts() {
    let mut l = Lib::new();
    let (a, b, keep) = (format!("{YEAR}/a.jpg"), format!("{YEAR}/b.jpg"), format!("{YEAR}/k.jpg"));
    l.put(&a, b"no json");
    l.put(&b, b"old date");
    l.json(&b, 300_000_000, None);
    l.put(&keep, b"fine");
    l.json(&keep, T, None);
    l.scan();
    assert_eq!(health::report(&l.c, &[]).unwrap().total(), 2);
    l.edit(&a, both());
    l.edit(&b, both());
    l.rescan();
    assert_eq!(health::report(&l.c, &[]).unwrap().total(), 0);
    assert_eq!(l.get::<String>("match_kind", &a), "exact");
}

#[test]
fn a_json_in_a_plain_folder_does_not_make_it_a_takeout() {
    let mut l = Lib::new();
    l.root = l.dir.join("Camera");
    l.put("a.gif", b"GIF89a one");
    l.put("b.gif", b"GIF89a two!");
    l.scan();
    assert!(health::report(&l.c, &[]).unwrap().groups.iter().all(|g| g.kind != health::Kind::NoSidecar));
    l.edit("a.gif", both());
    l.rescan();
    assert!(health::report(&l.c, &[]).unwrap().groups.iter().all(|g| g.kind != health::Kind::NoSidecar));
}

#[test]
fn copies_in_albums_and_the_library_are_found_and_nothing_else() {
    let mut l = Lib::new();
    let a = format!("{YEAR}/a.jpg");
    let edited = format!("{YEAR}/a-edited.jpg");
    l.put(&a, b"the photo");
    l.json(&a, T, None);
    l.put(&edited, b"the photo, filtered");
    let same = "Photos from 2020/other name.jpg";
    l.put(same, b"the photo");
    l.put("Photos from 2020/same size.jpg", b"THE PHOTO");
    let album = l.put("Trip/a.jpg", b"the photo");
    let album_json = l.json("Trip/a.jpg", T, None);
    l.put("Other/a.jpg", b"THE PHOTO"); // same name and size, another picture
    let renamed = l.put("Other/b.jpg", b"the photo"); // no .json of its own
    l.put("Locked Folder/z.jpg", b"unrelated");
    l.scan();

    let t = edit_targets(&l.c, l.id(&a)).unwrap();
    let paths: Vec<PathBuf> = t.iter().map(|t| t.path.clone()).collect();
    assert_eq!(paths, [l.path(&a), l.path(&edited), l.path(same), renamed, album.clone()]);
    assert_eq!(t[0].json, t[1].json, "the -edited one shares it");
    assert!(t[0].json.is_some() && t[0].id.is_some());
    assert_eq!(t[2].json, None);
    assert_eq!((t[4].id, t[4].json.clone()), (None, Some(album_json)));

    // in the Trash: left alone
    let id = l.id(same);
    db::set_binned(&mut l.c, &[id], true).unwrap();
    assert!(!edit_targets(&l.c, l.id(&a)).unwrap().iter().any(|t| t.path == l.path(same)));
}

#[test]
fn neighbours_of_a_shared_json_do_not_change() {
    let mut l = Lib::new();
    let (a, copy, png) = (format!("{YEAR}/IMG.jpg"), format!("{YEAR}/IMG(1).jpg"), format!("{YEAR}/IMG.png"));
    l.put(&a, b"one");
    l.put(&copy, b"two, another photo");
    l.put(&png, b"three, a screenshot");
    let json = l.json(&a, T, Some(KARACHI));
    l.scan();
    let before: Vec<_> = [&copy, &png].iter().map(|r| (l.date(r), l.place(r), l.get::<Option<f64>>("alt", r), l.get::<String>("dedupe_key", r))).collect();

    // the borrower's edit leaves the lender's .json alone
    let t = edit_targets(&l.c, l.id(&copy)).unwrap();
    assert_eq!((t.len(), t[0].json.clone()), (1, None));

    let t = l.edit(&a, both());
    assert_eq!((t.len(), t[0].json.clone()), (1, Some(json)));
    l.rescan();
    for (r, was) in [&copy, &png].into_iter().zip(before) {
        assert_eq!((l.date(r), l.place(r), l.get::<Option<f64>>("alt", r), l.get::<String>("dedupe_key", r)), was, "{r}");
    }
    assert_eq!(l.date(&a), (NEW.utc, NEW.off as i64));
    assert_eq!(l.count("SELECT COUNT(*) FROM user_meta WHERE pinned = 1"), 2);

    // a later edit of a neighbour makes what it set its own
    l.edit(&copy, Change { when: Some(When { utc: T + 50, off: 0 }), place: None });
    l.rescan();
    assert_eq!(l.date(&copy), (T + 50, 0));
    assert_eq!(l.place(&copy), (Some(KARACHI.0), Some(KARACHI.1)));
    assert_eq!(l.count("SELECT COUNT(*) FROM user_meta WHERE pinned = 1"), 1);
}

#[test]
fn a_pinned_neighbour_without_a_place_stays_without() {
    let mut l = Lib::new();
    let (a, copy) = (format!("{YEAR}/IMG.jpg"), format!("{YEAR}/IMG(1).jpg"));
    l.put(&a, b"one");
    l.put(&copy, b"two, another photo");
    l.json(&a, T, None);
    l.scan();
    l.edit(&a, both());
    l.rescan();
    assert_eq!(l.place(&copy), (None, None));
    assert_eq!(l.date(&copy).0, T);
}

#[test]
fn a_created_json_is_lent_to_nobody() {
    let mut l = Lib::new();
    let (a, n, e, v) = (format!("{YEAR}/IMG.jpg"), format!("{YEAR}/IMG(1).jpg"), format!("{YEAR}/IMG-edited.png"), format!("{YEAR}/IMG.mp4"));
    let e2 = format!("{YEAR}/IMG-edited.jpg");
    for (i, r) in [&a, &n, &e, &e2, &v].into_iter().enumerate() {
        l.put(r, "x".repeat(i + 1).as_bytes());
    }
    create_sidecar(&l.path(&a), &both()).unwrap();
    l.scan();
    for _ in 0..2 {
        assert_eq!(l.get::<String>("match_kind", &a), "exact");
        for r in [&n, &e, &e2, &v] {
            assert_eq!(l.get::<Option<String>>("json_path", r), None, "{r}");
        }
        // still so after the app rewrites it, and on a second look
        write_sidecar(&l.path(&format!("{a}.supplemental-metadata.json")), &both()).unwrap();
        l.rescan();
    }
    assert_eq!(files::exclusive_sidecar(&l.path(&a)), Some(l.path(&format!("{a}.supplemental-metadata.json"))));
}

#[test]
fn meta_edited_twice_is_once() {
    let mut l = Lib::new();
    let a = format!("{YEAR}/a.jpg");
    l.put(&a, b"photo");
    let json = l.json(&a, T, None);
    l.scan();
    let id = l.id(&a);
    db::set_locked(&mut l.c, &[id], true).unwrap();
    db::edit_people(&mut l.c, &[id], "Ann", true).unwrap();
    l.put(&a, b"photo, rewritten");
    write_sidecar(&json, &both()).unwrap();
    let (size, mtime) = file_stat(&l.path(&a)).unwrap();
    let run = |l: &Lib| meta_edited(&l.c, id, Some(NEW), Some(PLACE), size, mtime, Some(&json), Some(file_stat(&json).unwrap().1)).unwrap();
    run(&l);
    let once = l.dump();
    run(&l);
    assert_eq!(l.dump(), once);
    assert!(l.locked(&a));
    assert_eq!(l.count("SELECT COUNT(*) FROM was_known WHERE name = 'a.jpg' AND size = 5"), 1);
    assert!(meta_edited(&l.c, 999, Some(NEW), None, 1, 1, None, None).is_err());
}

#[test]
fn a_lock_is_copied_while_another_file_has_the_old_key() {
    let mut l = Lib::new();
    let (a, b) = (format!("{YEAR}/a.jpg"), "Photos from 2020/b.jpg".to_string());
    for r in [&a, &b] {
        l.put(r, b"the same");
        l.json(r, T, None);
    }
    l.scan();
    let id = l.id(&a);
    db::set_locked(&mut l.c, &[id], true).unwrap();
    db::edit_people(&mut l.c, &[id], "Ann", true).unwrap();
    let old: String = l.get("dedupe_key", &a);
    assert_eq!(l.get::<String>("dedupe_key", &b), old);
    let (size, mtime) = file_stat(&l.path(&a)).unwrap();
    meta_edited(&l.c, id, Some(NEW), None, size, mtime, None, None).unwrap();
    assert!(l.locked(&a) && l.locked(&b));
    assert_eq!(l.people(&b), ["Ann"]);
    assert_eq!(l.count("SELECT COUNT(*) FROM people_edits"), 2);
    // the second follows, and they are one key again
    meta_edited(&l.c, l.id(&b), Some(NEW), None, size, mtime, None, None).unwrap();
    assert_eq!(l.get::<String>("dedupe_key", &a), l.get::<String>("dedupe_key", &b));
    assert!(l.locked(&a) && l.locked(&b));
    assert_eq!((l.count("SELECT COUNT(*) FROM locked"), l.count("SELECT COUNT(*) FROM people_edits")), (1, 1));
}

#[test]
fn a_key_another_item_has_does_not_share_the_lock() {
    for lock_the_edited in [true, false] {
        let mut l = Lib::new();
        let (a, b) = (format!("{YEAR}/a.jpg"), format!("{YEAR}/b.jpg"));
        l.put(&a, b"AAAA");
        l.json(&a, T, None);
        l.put(&b, b"BBBB");
        l.json(&b, NEW.utc, None);
        l.scan();
        let locked = l.id(if lock_the_edited { &a } else { &b });
        db::set_locked(&mut l.c, &[locked], true).unwrap();
        // `a` takes `b`'s time (same size): the same key
        let (size, mtime) = file_stat(&l.path(&a)).unwrap();
        meta_edited(&l.c, l.id(&a), Some(NEW), None, size, mtime, None, None).unwrap();
        let check = |l: &Lib| {
            assert_eq!(l.locked(&a), lock_the_edited);
            assert_eq!(l.locked(&b), !lock_the_edited);
        };
        check(&l);
        l.rescan();
        check(&l);
        // and through a scan that had to compute the key afresh
        l.put(&a, b"CCCCCC");
        l.scan();
        l.put(&a, b"AAAA");
        l.rescan();
        check(&l);
    }
}

#[test]
fn a_scan_before_meta_edited_keeps_the_lock() {
    let mut l = Lib::new();
    let a = format!("{YEAR}/a.jpg");
    l.put(&a, b"photo");
    let json = l.json(&a, T, None);
    l.scan();
    let id = l.id(&a);
    db::set_locked(&mut l.c, &[id], true).unwrap();
    edit_begin(&l.c, &[id]).unwrap();
    l.put(&a, b"photo, rewritten");
    write_sidecar(&json, &both()).unwrap();
    l.rescan();
    assert!(l.locked(&a), "the watcher got there first");
    let (size, mtime) = file_stat(&l.path(&a)).unwrap();
    meta_edited(&l.c, id, Some(NEW), Some(PLACE), size, mtime, Some(&json), Some(file_stat(&json).unwrap().1)).unwrap();
    assert!(l.locked(&a));
    assert_eq!(l.count("SELECT COUNT(*) FROM was_known WHERE size = 5"), 1);
}

#[test]
fn a_new_place_moves_the_zone_and_the_right_clock_stays() {
    let mut l = Lib::new();
    let (cam, json) = (format!("{YEAR}/cam.jpg"), format!("{YEAR}/j.jpg"));
    l.put(&cam, &camera_jpeg("2019:03:04 05:06:07"));
    l.put(&json, b"from json");
    l.json(&json, T, Some(KARACHI));
    l.scan();
    let wall = |l: &Lib, r: &str| l.date(r).0 + l.date(r).1;
    let camera_wall = wall(&l, &cam);

    // a .json date: the instant stays
    let k = clock(&l.c, l.id(&json)).unwrap();
    assert_eq!(k.moved_to(PLACE), None);
    l.edit(&json, Change { when: None, place: Some(PLACE) });
    assert_eq!(l.date(&json), (T, -36_000));

    // a camera clock with no offset: the wall clock stays
    let k = clock(&l.c, l.id(&cam)).unwrap();
    let when = k.moved_to(PLACE).unwrap();
    assert_eq!((when.utc + when.off as i64, when.off), (camera_wall, -36_000));
    l.edit(&cam, Change { when: Some(when), place: Some(PLACE) });
    l.rescan();
    assert_eq!(wall(&l, &cam), camera_wall);
    assert_eq!(l.date(&cam).1, -36_000);

    // now the owner's date: the wall clock stays again
    let back = clock(&l.c, l.id(&cam)).unwrap().moved_to(KARACHI).unwrap();
    assert_eq!((back.utc + back.off as i64, back.off), (camera_wall, 18_000));

    // without the helper the row still follows its zone at once, key and lock
    let mut l = Lib::new();
    l.put(&cam, &camera_jpeg("2019:03:04 05:06:07"));
    l.scan();
    let id = l.id(&cam);
    db::set_locked(&mut l.c, &[id], true).unwrap();
    let (size, mtime) = file_stat(&l.path(&cam)).unwrap();
    meta_edited(&l.c, id, None, Some(PLACE), size, mtime, None, None).unwrap();
    tz::assign_offsets(&mut l.c).unwrap();
    assert_eq!(wall(&l, &cam), camera_wall);
    assert!(l.locked(&cam));
    assert_eq!(l.count("SELECT COUNT(*) FROM locked"), 1);
}

#[test]
fn a_copy_of_a_locked_file_is_locked_and_its_own_edits_stay() {
    let mut l = Lib::new();
    let (a, d) = (format!("{YEAR}/a.jpg"), format!("{YEAR}/a (2).jpg"));
    l.put(&a, b"photo");
    l.json(&a, T, Some(KARACHI));
    l.scan();
    let id = l.id(&a);
    db::set_locked(&mut l.c, &[id], true).unwrap();
    l.put(&d, b"photo copy");
    db::add_derived(&l.c, &l.path(&d), &l.path(&a), 0).unwrap();
    l.scan();
    assert!(l.locked(&d));
    // it can be unlocked, and stays so
    let id = l.id(&d);
    db::set_locked(&mut l.c, &[id], false).unwrap();
    l.rescan();
    assert!(!l.locked(&d));
    db::set_locked(&mut l.c, &[id], true).unwrap();
    let (size, mtime) = file_stat(&l.path(&d)).unwrap();
    meta_edited(&l.c, id, Some(NEW), Some(PLACE), size, mtime, None, None).unwrap();
    l.rescan();
    db::apply_derived(&l.c).unwrap();
    assert_eq!(l.date(&d), (NEW.utc, NEW.off as i64));
    assert_eq!(l.place(&d), (Some(PLACE.0), Some(PLACE.1)));
    assert!(l.get::<String>("dedupe_key", &d).starts_with("made:"));
    assert!(l.locked(&d) && l.locked(&a));
}

#[test]
fn an_old_library_opens_and_works() {
    let mut l = Lib::new();
    let a = format!("{YEAR}/a.jpg");
    l.put(&a, b"photo");
    l.json(&a, T, None);
    l.scan();
    l.c.execute_batch("DROP TABLE user_meta; DROP TABLE was_known;").unwrap();
    let before = l.get::<String>("dedupe_key", &a);
    l.c = db::open(&l.dir.join("library.db")).unwrap();
    assert_eq!(l.get::<String>("dedupe_key", &a), before);
    l.rescan();
    assert_eq!(l.date(&a).0, T);
    l.edit(&a, both());
    assert_eq!(l.date(&a).0, NEW.utc);
}

#[test]
fn moving_removing_and_deleting_keep_user_meta_in_step() {
    let mut l = Lib::new();
    let a = format!("{YEAR}/a.jpg");
    l.put(&a, b"photo");
    l.scan();
    let (size, mtime) = file_stat(&l.path(&a)).unwrap();
    meta_edited(&l.c, l.id(&a), Some(NEW), Some(PLACE), size, mtime, None, None).unwrap();

    let to = l.dir.join("Drive");
    std::fs::create_dir_all(to.join(YEAR)).unwrap();
    std::fs::rename(l.path(&a), to.join(YEAR).join("b.jpg")).unwrap();
    let from = l.path(&a);
    relocate::relocate(&mut l.c, &from, &to, &format!("{YEAR}/b.jpg")).unwrap().unwrap();
    assert_eq!(l.count("SELECT COUNT(*) FROM user_meta u JOIN media m ON m.root_id = u.root_id AND m.rel_path = u.rel_path WHERE m.rel_path LIKE '%b.jpg'"), 1);
    assert_eq!(l.count("SELECT COUNT(*) FROM user_meta"), 1);

    // deleted, then the delete undone
    let p = to.join(YEAR).join("b.jpg");
    let snap = db::snapshot(&l.c, &p).unwrap().unwrap();
    let bytes = std::fs::read(&p).unwrap();
    std::fs::remove_file(&p).unwrap();
    assert!(db::sync_file(&l.c, &p).unwrap());
    assert_eq!(l.count("SELECT COUNT(*) FROM user_meta"), 0);
    std::fs::write(&p, bytes).unwrap();
    db::restore(&l.c, &snap).unwrap();
    assert_eq!(l.count("SELECT COUNT(*) FROM user_meta"), 1);
    assert_eq!(l.date(&format!("{YEAR}/b.jpg")).0, NEW.utc);

    let root = l.count("SELECT root_id FROM media");
    db::remove_root(&mut l.c, root).unwrap();
    assert_eq!(l.count("SELECT COUNT(*) FROM user_meta"), 0);
}

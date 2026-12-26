//! Synthetic files and databases only, in temp folders.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tv_core::{db, scan};

/// 2019-03-04 05:06:07 UTC.
const T: i64 = 1_551_675_967;
const BERLIN: (f64, f64) = (52.52, 13.405);
const YEAR: &str = "Photos from 2019";

fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
    chrono::NaiveDate::from_ymd_opt(y, mo, d).unwrap().and_hms_opt(h, mi, 0).unwrap().and_utc().timestamp()
}

#[test]
fn date_arithmetic() {
    // no place: the offset it has, in whole minutes
    assert_eq!(when_local(utc(2020, 1, 1, 12, 0), 19_800 + 7, None), When { utc: utc(2020, 1, 1, 6, 30), off: 19_800 });
    // Berlin: winter, summer, and the hour the spring change skips
    let at = |w| when_local(w, 0, Some(BERLIN));
    assert_eq!(at(utc(2021, 1, 10, 12, 0)), When { utc: utc(2021, 1, 10, 11, 0), off: 3600 });
    assert_eq!(at(utc(2021, 7, 10, 12, 0)), When { utc: utc(2021, 7, 10, 10, 0), off: 7200 });
    let gap = utc(2021, 3, 28, 2, 30);
    assert_eq!(at(gap).utc + at(gap).off as i64, gap);
    // before 1970
    assert_eq!(when_local(utc(1961, 5, 4, 3, 2), 3600, None), When { utc: utc(1961, 5, 4, 2, 2), off: 3600 });

    // several: the earliest gets what was typed, the rest keep their spacing
    let d = |id, taken, place| Dated { id, taken, off: 3600, place };
    let items = [d(2, T + 500, None), d(1, T, None), d(3, T + 90_000, Some(BERLIN))];
    let typed = utc(2021, 7, 10, 12, 0);
    let w = new_dates(&items, NewDate::At(typed));
    assert_eq!(w[1], When { utc: typed - 3600, off: 3600 });
    assert_eq!((w[0].utc - w[1].utc, w[2].utc - w[1].utc), (500, 90_000));
    assert_eq!((w[0].off, w[2].off), (3600, 7200));
    let w = new_dates(&items, NewDate::Shift(-60));
    assert_eq!((w[0].utc, w[1].utc, w[2].utc), (T + 440, T - 60, T + 89_940));

    // the flyout's fields
    let (mut f, s) = fields_of(utc(2024, 1, 31, 23, 59) + 42);
    assert_eq!(wall_of(&f, s), Some(utc(2024, 1, 31, 23, 59) + 42));
    step(&mut f, 1, 1);
    assert_eq!((f[0].as_str(), f[1].as_str()), ("29", "02"), "the day stays in the month");
    step(&mut f, 4, 1);
    assert_eq!(f[4], "00");
    f[0] = "30".into();
    assert_eq!(wall_of(&f, s), None);
    f[0] = "1".into();
    f[2] = "20".into();
    assert_eq!(wall_of(&f, s), None, "a year half typed");
}

// ---------------------------------------------------------------- the worker

struct Lib {
    dir: PathBuf,
    c: rusqlite::Connection,
}

impl Drop for Lib {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn picture(p: &Path, shade: u8) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    image::RgbImage::from_pixel(8, 6, image::Rgb([shade, 90, 40])).save(p).unwrap();
}

/// A movie with a header and no picture: enough to hold a date.
fn movie() -> Vec<u8> {
    let atom = |ty: &[u8; 4], body: &[u8]| [&(body.len() as u32 + 8).to_be_bytes()[..], ty, body].concat();
    let mut head = vec![0u8; 4];
    for v in [1u32 << 31, 1 << 31, 1000, 5000] {
        head.extend(v.to_be_bytes());
    }
    head.resize(100, 0);
    [atom(b"ftyp", b"qt  \0\0\0\0qt  "), atom(b"moov", &atom(b"mvhd", &head)), atom(b"mdat", &[1; 64])].concat()
}

fn takeout_json(media: &Path, taken: i64) -> PathBuf {
    let name = media.file_name().unwrap().to_string_lossy().into_owned();
    let j = media.with_file_name(format!("{name}.supplemental-metadata.json"));
    std::fs::write(&j, format!(r#"{{"title": "{name}", "photoTakenTime": {{"timestamp": "{taken}"}}}}"#)).unwrap();
    j
}

impl Lib {
    fn new() -> Lib {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("tv-meta-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let c = db::open(&dir.join("library.db")).unwrap();
        Lib { dir, c }
    }

    fn scan(&mut self, root: &str) {
        scan::scan_root(&mut self.c, &self.dir.join(root), |_, _, _| {}).unwrap();
        tv_core::tz::assign_offsets(&mut self.c).unwrap();
    }

    fn id(&self, p: &Path) -> i64 {
        db::media_id(&self.c, p).unwrap().unwrap_or_else(|| panic!("{p:?} not scanned"))
    }

    fn taken(&self, p: &Path) -> (i64, i64, i64) {
        self.c.query_row("SELECT taken, size, mtime FROM media WHERE id=?1", [self.id(p)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
    }

    fn run(&self, ids: &[i64], edit: Edit) -> Report {
        run_edit(&self.dir, ids, edit, &[], &hooks())
    }

    fn undo(&self, way: &Way) -> Report {
        run_undo(&self.dir, way, &[], &hooks())
    }

    /// Everything an edit can change, and what it must leave: the rows,
    /// `user_meta`, the locks, and every file with its modified time.
    fn state(&self) -> (Vec<String>, Vec<(PathBuf, Vec<u8>, SystemTime)>) {
        let mut rows = Vec::new();
        for sql in [
            "SELECT id, rel_path, taken, tz_offset_s, taken_src, exif_local, exif_off, lat, lon, alt, json_path, json_mtime, match_kind, src_folder, size, mtime, dedupe_key, favorited, live_of FROM media ORDER BY id",
            "SELECT * FROM user_meta ORDER BY root_id, rel_path",
            "SELECT * FROM locked ORDER BY media_key",
        ] {
            let mut st = self.c.prepare(sql).unwrap();
            let n = st.column_count();
            let found = st.query_map([], |r| (0..n).map(|i| r.get::<_, rusqlite::types::Value>(i)).collect::<Result<Vec<_>, _>>()).unwrap();
            rows.extend(found.map(|r| format!("{:?}", r.unwrap())));
        }
        let mut files = Vec::new();
        let mut dirs = vec![self.dir.clone()];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    dirs.push(p);
                } else if !p.file_name().unwrap().to_string_lossy().starts_with("library.db") {
                    files.push((p.clone(), std::fs::read(&p).unwrap(), std::fs::metadata(&p).unwrap().modified().unwrap()));
                }
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        (rows, files)
    }
}

fn hooks() -> Hooks<'static> {
    Hooks {
        probe: &|p| if meta_edit::read_back(p).0.is_some() || image::ImageReader::open(p)?.with_guessed_format()?.decode().is_ok() { Ok(()) } else { anyhow::bail!("unreadable") },
        release: &|_| {},
        progress: &|_, _| {},
    }
}

#[test]
fn undo_puts_files_and_rows_back() {
    let mut l = Lib::new();
    let year = l.dir.join("Takeout").join(YEAR);
    let a = year.join("a.jpg");
    picture(&a, 10);
    let a_json = takeout_json(&a, T);
    // uses a's .json too, but isn't edited: pinned
    let neighbour = year.join("b.jpg");
    picture(&neighbour, 20);
    let still = year.join("live.jpg");
    picture(&still, 60);
    takeout_json(&still, T + 100);
    let motion = year.join("live.mov");
    std::fs::write(&motion, movie()).unwrap();
    // a .json is made for these two
    let gif = year.join("g.gif");
    picture(&gif, 120);
    let bare = year.join("bare.jpg");
    picture(&bare, 200);
    l.scan("Takeout");
    l.c.execute("UPDATE media SET live_of=?1 WHERE id=?2", [l.id(&still), l.id(&motion)]).unwrap();
    let json_rel: String = l.c.query_row("SELECT json_path FROM media WHERE id=?1", [l.id(&a)], |r| r.get(0)).unwrap();
    l.c.execute("UPDATE media SET json_path=?1, match_kind='borrowed' WHERE id=?2", rusqlite::params![json_rel, l.id(&neighbour)]).unwrap();
    let ids: Vec<i64> = [&a, &still, &gif, &bare].iter().map(|p| l.id(p)).collect();
    db::set_locked(&mut l.c, &ids[..2], true).unwrap();

    let before = l.state();
    for edit in [Edit::Date(NewDate::Shift(86_400 * 40)), Edit::Place(BERLIN.0, BERLIN.1)] {
        let r = l.run(&ids, edit);
        assert_eq!((&r.refused, &r.failed, r.changed, r.too_large), (&None, &Vec::new(), 4, false), "{edit:?}");
        assert!(l.state() != before);
        assert!(std::fs::read(&a_json).unwrap() != before.1.iter().find(|f| f.0 == a_json).unwrap().1);
        let pinned: i64 = l.c.query_row("SELECT COUNT(*) FROM user_meta WHERE pinned=1", [], |r| r.get(0)).unwrap();
        assert_eq!(pinned, 1, "the neighbour");
        let u = l.undo(&r.way);
        assert_eq!((u.refused, u.failed, u.changed, u.total), (None, Vec::new(), 4, 4), "{edit:?}");
        let after = l.state();
        assert_eq!(after.0, before.0, "{edit:?}");
        assert!(after.1 == before.1, "{edit:?}: files differ");
    }
}

#[test]
fn undo_leaves_a_file_changed_since() {
    let mut l = Lib::new();
    let (a, b) = (l.dir.join("Camera").join("a.jpg"), l.dir.join("Camera").join("b.jpg"));
    picture(&a, 10);
    picture(&b, 20);
    l.scan("Camera");
    let old = (std::fs::read(&a).unwrap(), l.taken(&a));
    let r = l.run(&[l.id(&a), l.id(&b)], Edit::Date(NewDate::Shift(3600)));
    assert_eq!(r.changed, 2);
    let mut touched = std::fs::read(&b).unwrap();
    touched.push(0);
    std::fs::write(&b, &touched).unwrap();
    let edited = l.taken(&b);
    let u = l.undo(&r.way);
    assert_eq!((u.changed, u.total, u.failed.clone()), (1, 2, vec![("b.jpg".to_string(), "changed since".to_string())]));
    assert_eq!(not_put_back(&u).unwrap(), "Couldn't undo b.jpg: changed since");
    assert_eq!((std::fs::read(&a).unwrap(), l.taken(&a)), old);
    assert_eq!((std::fs::read(&b).unwrap(), l.taken(&b)), (touched, edited));
}

fn modified(p: &Path) -> i64 {
    tv_core::db::file_stat(p).unwrap().1
}

#[test]
fn a_date_edit_writes_every_copy() {
    let mut l = Lib::new();
    let year = l.dir.join("Takeout").join(YEAR);
    let jpg = year.join("a.jpg");
    picture(&jpg, 10);
    let jpg_json = takeout_json(&jpg, T);
    let album = l.dir.join("Takeout").join("Trip").join("a.jpg");
    std::fs::create_dir_all(album.parent().unwrap()).unwrap();
    std::fs::copy(&jpg, &album).unwrap();
    let still = year.join("live.jpg");
    picture(&still, 60);
    takeout_json(&still, T + 100);
    let motion = year.join("live.mov");
    std::fs::write(&motion, movie()).unwrap();
    // a format that holds nothing
    let gif = year.join("g.gif");
    picture(&gif, 120);
    takeout_json(&gif, T + 200);
    let bare = year.join("bare.jpg");
    picture(&bare, 200);
    let own = l.dir.join("Camera").join("own.jpg");
    picture(&own, 30);
    let own_gif = l.dir.join("Camera").join("own.gif");
    picture(&own_gif, 70);
    l.scan("Takeout");
    l.scan("Camera");
    l.c.execute("UPDATE media SET live_of=?1 WHERE id=?2", [l.id(&still), l.id(&motion)]).unwrap();

    let ids: Vec<i64> = [&jpg, &still, &gif, &bare, &own, &own_gif].iter().map(|p| l.id(p)).collect();
    let new = utc(2001, 2, 3, 4, 5);
    let first = l.taken(&jpg).0;
    let spacing: Vec<i64> = ids.iter().map(|&id| l.c.query_row("SELECT taken FROM media WHERE id=?1", [id], |r| r.get::<_, i64>(0)).unwrap() - first).collect();
    let shift = new - first;
    let r = l.run(&ids, Edit::Date(NewDate::Shift(shift)));
    assert_eq!((r.refused, r.failed, r.changed, r.total), (None, Vec::new(), 6, 6));

    for (i, p) in [&jpg, &still, &gif, &bare, &own, &own_gif].iter().enumerate() {
        let (taken, size, mtime) = l.taken(p);
        assert_eq!(taken, new + spacing[i], "{p:?}");
        assert_eq!((size as u64, mtime), (std::fs::metadata(p).unwrap().len(), modified(p)), "{p:?}");
        assert_eq!(modified(p), taken, "{p:?}");
    }
    assert_eq!(l.taken(&motion).0, l.taken(&still).0, "still one Live Photo");
    for p in [&jpg, &album, &still, &motion, &bare, &own] {
        let (time, _) = meta_edit::read_back(p);
        let want = if p == &still || p == &motion { new + spacing[1] } else if p == &bare { new + spacing[3] } else if p == &own { new + spacing[4] } else { new };
        assert_eq!(time.map(|t| t.0), Some(want), "{p:?}");
    }
    assert!(std::fs::read_to_string(&jpg_json).unwrap().contains(&new.to_string()));
    // a .json is made only for a format that holds nothing, or a Takeout item without one
    let made = |p: &Path| PathBuf::from(format!("{}.supplemental-metadata.json", p.display())).exists();
    assert!(made(&bare) && made(&own_gif) && made(&album));
    assert!(!made(&own) && !made(&motion));
    assert_eq!(r.rekeys.len(), 6);
    assert!(r.fresh.len() >= 6);
    assert!(!year.join("a.jpg.tvtmp").exists());
}

#[test]
fn a_place_edit_keeps_the_modified_time() {
    let mut l = Lib::new();
    let jpg = l.dir.join("Camera").join("a.jpg");
    picture(&jpg, 10);
    l.scan("Camera");
    let before = modified(&jpg);
    let r = l.run(&[l.id(&jpg)], Edit::Place(BERLIN.0, BERLIN.1));
    assert_eq!((r.refused, r.failed, r.changed), (None, Vec::new(), 1));
    let place = meta_edit::read_back(&jpg).1.unwrap();
    assert!((place.0 - BERLIN.0).abs() < 1e-5 && (place.1 - BERLIN.1).abs() < 1e-5);
    assert_eq!(modified(&jpg), before);
    let lat: f64 = l.c.query_row("SELECT lat FROM media", [], |r| r.get(0)).unwrap();
    assert!((lat - BERLIN.0).abs() < 1e-5);
}

#[test]
fn a_file_that_cant_be_written_changes_nothing() {
    let mut l = Lib::new();
    let year = l.dir.join("Takeout").join(YEAR);
    let (a, b) = (year.join("a.jpg"), year.join("b.jpg"));
    picture(&a, 10);
    picture(&b, 20);
    l.scan("Takeout");
    let ids = [l.id(&a), l.id(&b)];
    let old = (std::fs::read(&a).unwrap(), l.taken(&a));
    let read_only = |on: bool| {
        let mut p = std::fs::metadata(&b).unwrap().permissions();
        p.set_readonly(on);
        std::fs::set_permissions(&b, p).unwrap();
    };
    read_only(true);
    let r = l.run(&ids, Edit::Date(NewDate::Shift(3600)));
    read_only(false);
    assert_eq!(r.refused.as_deref(), Some("b.jpg is read-only"));
    assert_eq!((std::fs::read(&a).unwrap(), l.taken(&a)), old);

    // its drive away
    std::fs::rename(l.dir.join("Takeout"), l.dir.join("away")).unwrap();
    let r = l.run(&ids, Edit::Date(NewDate::Shift(3600)));
    assert!(r.refused.is_some_and(|w| w.contains("is not there")));
    let kept = std::fs::read(l.dir.join("away").join(YEAR).join("a.jpg")).unwrap();
    assert_eq!(kept, old.0);
}

#[test]
fn a_damaged_file_is_left_and_the_rest_go_on() {
    let mut l = Lib::new();
    let year = l.dir.join("Takeout").join(YEAR);
    let (a, b) = (year.join("a.jpg"), year.join("b.jpg"));
    picture(&a, 10);
    takeout_json(&a, T);
    // starts like a JPEG, isn't one
    std::fs::write(&b, [0xFF, 0xD8, 0xFF, 0xE1, 0xFF, 0xF0, 1, 2]).unwrap();
    let b_json = takeout_json(&b, T);
    l.scan("Takeout");
    let old = (std::fs::read(&b).unwrap(), std::fs::read(&b_json).unwrap(), l.taken(&b));
    let r = l.run(&[l.id(&a), l.id(&b)], Edit::Date(NewDate::Shift(3600)));
    assert_eq!((r.refused, r.changed, r.failed.len()), (None, 1, 1));
    assert_eq!(r.failed[0].0, "b.jpg");
    assert_eq!((std::fs::read(&b).unwrap(), std::fs::read(&b_json).unwrap(), l.taken(&b)), old);
    assert_eq!(l.taken(&a).0, T + 3600);
}

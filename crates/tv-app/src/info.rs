//! What the info sheet (swipe up in the viewer) and the top bar show about
//! the current item: when, who, where, and the file's details. Read on a
//! worker thread (library.db plus a few header bytes of the file).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};

#[derive(Clone, Default)]
pub struct Info {
    pub path: PathBuf,
    /// Wall-clock time where it was taken, as unix seconds read as UTC.
    pub local: Option<i64>,
    /// UTC offset where it was taken, seconds, when known.
    pub tz: Option<i32>,
    pub description: Option<String>,
    /// (person id, name)
    pub people: Vec<(i64, String)>,
    /// (lat, lon)
    pub geo: Option<(f64, f64)>,
    pub size: Option<u64>,
    /// Pixel size as displayed (EXIF orientation applied where known).
    pub dims: Option<(u32, u32)>,
    pub camera: Option<String>,
    /// "ISO 125  ·  f1.6  ·  1/84s"
    pub exposure: Option<String>,
    /// "26mm"
    pub focal: Option<String>,
}

pub struct InfoLoader {
    tx: Sender<PathBuf>,
    rx: Receiver<Info>,
}

impl InfoLoader {
    pub fn new(db: PathBuf, ctx: eframe::egui::Context) -> Self {
        let (tx, jobs) = channel::<PathBuf>();
        let (done, rx) = channel();
        std::thread::Builder::new()
            .name("info".into())
            .spawn(move || {
                let mut conn = None;
                // newest request first (the current item, then its neighbours);
                // stale ones fall off the bottom
                let mut stack: Vec<PathBuf> = Vec::new();
                loop {
                    if stack.is_empty() {
                        match jobs.recv() {
                            Ok(p) => stack.push(p),
                            Err(_) => return,
                        }
                    }
                    while let Ok(n) = jobs.try_recv() {
                        stack.retain(|q| *q != n);
                        stack.push(n);
                    }
                    if stack.len() > 8 {
                        stack.drain(..stack.len() - 8);
                    }
                    let Some(p) = stack.pop() else { continue };
                    if conn.is_none() && db.exists() {
                        conn = tv_core::db::open_reader(&db).ok();
                    }
                    let info = read(conn.as_ref(), &p);
                    if done.send(info).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            })
            .expect("spawn info reader");
        Self { tx, rx }
    }

    pub fn request(&self, p: &Path) {
        let _ = self.tx.send(p.to_path_buf());
    }

    /// Everything read since last time.
    pub fn poll(&self) -> Vec<Info> {
        self.rx.try_iter().collect()
    }
}

fn read(c: Option<&rusqlite::Connection>, p: &Path) -> Info {
    let mut i = Info { path: p.to_path_buf(), ..Default::default() };
    let md = std::fs::metadata(p).ok();
    i.size = md.as_ref().map(|m| m.len());
    if let Some(c) = c {
        if let Ok(Some(id)) = tv_core::db::media_id(c, p) {
            // a Live Photo's size includes its video
            i.size = i.size.map(|s| s + video_size(c, id));
            let row = c.query_row(
                "SELECT taken + COALESCE(tz_offset_s, 0), tz_offset_s, description, lat, lon FROM media WHERE id=?1",
                [id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<f64>>(3)?,
                        r.get::<_, Option<f64>>(4)?,
                    ))
                },
            );
            if let Ok((local, tz, desc, lat, lon)) = row {
                // no known zone: this PC's offset at that moment
                i.local = Some(if tz.is_some() { local } else { local + local_offset(local) });
                i.tz = tz.map(|t| t as i32);
                i.description = desc.map(|d| d.trim().to_string()).filter(|d| !d.is_empty());
                if let (Some(la), Some(lo)) = (lat, lon) {
                    if la != 0.0 || lo != 0.0 {
                        i.geo = Some((la, lo));
                    }
                }
            }
            if let Ok(mut st) = c.prepare("SELECT p.id, p.name FROM media_people mp JOIN people p ON p.id = mp.person_id WHERE mp.media_id=?1 ORDER BY p.name") {
                if let Ok(rows) = st.query_map([id], |r| Ok((r.get(0)?, r.get(1)?))) {
                    i.people = rows.flatten().collect();
                }
            }
        }
    }
    if i.local.is_none() {
        // not in the library: the camera's clock (EXIF), else the file's
        // modified time in this PC's zone
        if let Some((t, off)) = tv_core::jpeg_orient::exif_time(p) {
            i.local = Some(t);
            i.tz = off;
        } else if let Some(t) = md.and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()) {
            let t = t.as_secs() as i64;
            i.local = Some(t + local_offset(t));
        }
    }
    if !tv_video::is_video_path(p) {
        i.camera = if tv_video::is_heif(p) { tv_core::heif_orient::camera(p) } else { tv_core::jpeg_orient::camera(p) };
        i.dims = image::ImageReader::open(p)
            .ok()
            .and_then(|r| r.with_guessed_format().ok())
            .and_then(|r| r.into_dimensions().ok())
            .map(|(w, h)| if tv_core::jpeg_orient::read(p).is_ok_and(|o| o >= 5) { (h, w) } else { (w, h) });
        if i.dims.is_none() && tv_video::is_heif(p) {
            i.dims = tv_core::heif_orient::dims(p);
        }
        // how it was shot; where, for a file the library has no place for
        if let Some(e) = tv_core::exif::read(p) {
            i.exposure = e.exposure_text();
            i.focal = e.focal_text();
            if i.geo.is_none() {
                i.geo = e.gps.map(|g| (g.0, g.1));
            }
        }
    } else if tv_core::mp4::is_mp4_family(p) {
        let f = tv_core::mp4::facts(p);
        if i.geo.is_none() {
            i.geo = f.as_ref().and_then(|f| f.location).map(|g| (g.0, g.1));
        }
        i.camera = f.and_then(|f| f.device);
    }
    if i.camera.is_none() {
        i.camera = tv_core::exif::fallback_device(p);
    }
    i
}

/// Bytes of the videos paired with item `id`: from the files, else (not
/// reachable) from the library.
fn video_size(c: &rusqlite::Connection, id: i64) -> u64 {
    let Ok(mut st) = c.prepare("SELECT r.last_path, v.rel_path, v.size FROM media v JOIN roots r ON r.id = v.root_id WHERE v.live_of = ?1") else { return 0 };
    let Ok(rows) = st.query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))) else { return 0 };
    rows.flatten()
        .map(|(root, rel, size)| {
            let p = Path::new(&root).join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            std::fs::metadata(p).map_or(size as u64, |m| m.len())
        })
        .sum()
}

/// This PC's UTC offset at unix time `t`, seconds.
pub(crate) fn local_offset(t: i64) -> i64 {
    use chrono::{Local, Offset, TimeZone};
    Local.timestamp_opt(t, 0).single().map(|d| d.offset().fix().local_minus_utc() as i64).unwrap_or(0)
}

fn naive(local: i64) -> Option<chrono::NaiveDateTime> {
    chrono::DateTime::from_timestamp(local, 0).map(|d| d.naive_utc())
}

/// "Saturday, June 27" in `this_year`, "Saturday, June 27, 2025" otherwise.
pub fn date_text(local: i64, this_year: i32) -> String {
    use chrono::Datelike;
    let Some(d) = naive(local) else { return String::new() };
    let day = format!("{}, {} {}", d.format("%A"), d.format("%B"), d.day());
    if d.year() == this_year {
        day
    } else {
        format!("{day}, {}", d.year())
    }
}

/// The year now, on this PC.
pub fn this_year() -> i32 {
    use chrono::Datelike;
    chrono::Local::now().year()
}

/// "GMT+5", "GMT+5:30", "GMT−3", "GMT".
pub fn tz_text(off: i32) -> String {
    let (sign, a) = if off < 0 { ('−', -off) } else { ('+', off) };
    let (h, m) = (a / 3600, a / 60 % 60);
    match (h, m) {
        (0, 0) => "GMT".to_string(),
        (_, 0) => format!("GMT{sign}{h}"),
        _ => format!("GMT{sign}{h}:{m:02}"),
    }
}

/// "19:58"
pub fn time_text(local: i64) -> String {
    naive(local).map(|d| d.format("%H:%M").to_string()).unwrap_or_default()
}

pub fn size_text(n: u64) -> String {
    let f = n as f64;
    if f >= 1e9 {
        format!("{:.2} GB", f / 1e9)
    } else if f >= 1e6 {
        format!("{:.1} MB", f / 1e6)
    } else if f >= 1e3 {
        format!("{:.0} KB", f / 1e3)
    } else {
        format!("{n} bytes")
    }
}

/// A size for a tile's badge, shorter than [`size_text`]: whole MB from
/// 10 MB, one decimal (none if .0) from 1 GB.
pub fn size_badge(n: u64) -> String {
    let f = n as f64;
    // what would read "1000 MB"
    if f >= 999.5e6 {
        let g = format!("{:.1}", (f / 1e9).max(1.0));
        format!("{} GB", g.strip_suffix(".0").unwrap_or(&g))
    } else if f >= 9.95e6 {
        format!("{:.0} MB", f / 1e6)
    } else {
        size_text(n)
    }
}

pub fn geo_text(lat: f64, lon: f64) -> String {
    let ns = if lat >= 0.0 { 'N' } else { 'S' };
    let ew = if lon >= 0.0 { 'E' } else { 'W' };
    format!("{:.5}° {ns}, {:.5}° {ew}", lat.abs(), lon.abs())
}

pub fn duration_text(s: f64) -> String {
    let s = s.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    /// Prints what the info card would read for the files listed in
    /// $TV_INFO_FILES (one path per line). Run with --ignored --nocapture.
    #[test]
    #[ignore]
    fn print_info_for_files() {
        let Ok(list) = std::env::var("TV_INFO_FILES") else { return };
        for line in std::fs::read_to_string(list).unwrap().lines() {
            let p = std::path::Path::new(line.trim());
            let i = super::read(None, p);
            println!("{:?} dims={:?} camera={:?}", p.file_name().unwrap(), i.dims, i.camera);
        }
    }

    use super::*;

    #[test]
    fn formats() {
        // 2026-12-01 19:58 (a Tuesday)
        let t = 1_796_155_080;
        assert_eq!(date_text(t, 2026), "Tuesday, December 1");
        assert_eq!(date_text(t, 2027), "Tuesday, December 1, 2026");
        assert_eq!(tz_text(5 * 3600), "GMT+5");
        assert_eq!(tz_text(19_800), "GMT+5:30");
        assert_eq!(tz_text(-3 * 3600), "GMT−3");
        assert_eq!(tz_text(0), "GMT");
        assert_eq!(time_text(t), "19:58");
        assert_eq!(size_text(2_400_000), "2.4 MB");
        for (n, s) in [(999_600_000, "1 GB"), (1_360_000_000, "1.4 GB"), (2_040_000_000, "2 GB"), (340_400_000, "340 MB"), (9_960_000, "10 MB"), (2_400_000, "2.4 MB"), (500, "500 bytes")] {
            assert_eq!(size_badge(n), s, "{n}");
        }
        assert_eq!(duration_text(75.4), "1:15");
        assert_eq!(geo_text(-33.5, 151.25), "33.50000° S, 151.25000° E");
    }
}

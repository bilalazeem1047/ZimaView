//! Snapchat's "My Data" export: snaps saved to Memories, as
//! `memories/YYYY-MM-DD_<uuid>-main.jpg|mp4`, with their text and stickers
//! in a transparent `…-overlay.png` beside them (PNG or WebP inside).
//! Dates and places are in `json/memories_history.json`, the only other
//! file ever opened: chats, friends and account data are never read.

use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const DIR: &str = "memories";
/// What `media.src_folder` says for these.
pub const FOLDER: &str = "Snapchat Memories";
const MAIN: &str = "-main";
const OVERLAY: &str = "-overlay";
/// Places this close together are the same one, in km.
const SAME_KM: f64 = 1.0;

/// ("2016-11-20_<uuid>-main.mp4") -> ("2016-11-20", uuid, "-main", ".mp4").
fn parts(name: &str) -> Option<(&str, &str, &str, &str)> {
    let (stem, ext) = name.split_at(name.rfind('.')?);
    let kind = [MAIN, OVERLAY].into_iter().find(|k| stem.ends_with(k))?;
    let (day, id) = stem.strip_suffix(kind)?.split_once('_')?;
    let shape = |s: &str, dashes: &[usize], len: usize, ok: fn(u8) -> bool| {
        s.len() == len && s.bytes().enumerate().all(|(i, b)| if dashes.contains(&i) { b == b'-' } else { ok(b) })
    };
    (shape(day, &[4, 7], 10, |b| b.is_ascii_digit()) && shape(id, &[8, 13, 18, 23], 36, |b| b.is_ascii_hexdigit())).then_some((day, id, kind, ext))
}

pub fn is_main(name: &str) -> bool {
    parts(name).is_some_and(|p| p.2 == MAIN)
}

pub fn is_overlay(name: &str) -> bool {
    parts(name).is_some_and(|p| p.2 == OVERLAY)
}

/// Where a snap's text and stickers would be; None for any other file.
/// (By name only: the file may not exist.)
pub fn overlay_of(p: &Path) -> Option<PathBuf> {
    let name = p.file_name()?.to_str()?;
    let (day, id, kind, _) = parts(name)?;
    (kind == MAIN).then(|| p.with_file_name(format!("{day}_{id}{OVERLAY}.png")))
}

/// The snaps' folder of the export part at `d`, if it is one.
pub fn memories(d: &Path) -> Option<PathBuf> {
    let m = d.join(DIR);
    std::fs::read_dir(&m).ok()?.flatten().any(|e| e.file_name().to_str().is_some_and(|n| parts(n).is_some())).then_some(m)
}

/// The export part whose snaps `dir` holds.
pub fn part_of(dir: &Path) -> Option<PathBuf> {
    let part = dir.parent().filter(|_| dir.file_name().is_some_and(|n| n.eq_ignore_ascii_case(DIR)))?;
    memories(part).map(|_| part.to_path_buf())
}

/// The same for every part of one export.
pub fn id(part: &Path) -> PathBuf {
    part.with_file_name(base(&part.file_name().unwrap_or_default().to_string_lossy().to_lowercase()))
}

#[derive(Deserialize)]
struct History {
    #[serde(rename = "Saved Media", default)]
    saved: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "Date")]
    date: Option<String>,
    #[serde(rename = "Media Type")]
    kind: Option<String>,
    #[serde(rename = "Location")]
    location: Option<String>,
}

type Place = (f64, f64);

/// "Latitude, Longitude: 24.8, 67.0"; 0.0, 0.0 is none.
fn place_of(s: &str) -> Option<Place> {
    let (la, lo) = s.rsplit(':').next()?.split_once(',')?;
    let (la, lo): (f64, f64) = (la.trim().parse().ok()?, lo.trim().parse().ok()?);
    ((la, lo) != (0.0, 0.0) && (-90.0..=90.0).contains(&la) && (-180.0..=180.0).contains(&lo)).then_some((la, lo))
}

fn km(a: Place, b: Place) -> f64 {
    let lo = (a.1 - b.1).abs();
    let x = lo.min(360.0 - lo) * ((a.0 + b.0) / 2.0).to_radians().cos();
    (a.0 - b.0).hypot(x) * 111.2
}

/// The one place these entries agree on (one without a place has no say).
fn agreed(all: &[Option<Place>]) -> Option<Place> {
    let first = all.iter().flatten().next()?;
    all.iter().flatten().all(|p| km(*first, *p) <= SAME_KM).then_some(*first)
}

/// Where and when a snap was taken.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snap {
    pub taken: i64,
    pub place: Option<Place>,
}

/// A whole export: every part of it (`mydata~1`, `mydata~1-2`…).
#[derive(Default)]
pub struct Export {
    /// The .json was found.
    pub dated: bool,
    by_time: HashMap<(i64, bool), Vec<Option<Place>>>,
    /// Entries by the day in the files' names.
    by_day: HashMap<(String, bool), Vec<Snap>>,
    /// Snaps in it more than once: the file that counts.
    first: HashMap<(String, u64), (i64, PathBuf)>,
}

/// "mydata~17-2" -> "mydata~17".
fn base(name: &str) -> &str {
    match name.rsplit_once('-') {
        Some((b, n)) if !b.is_empty() && !n.is_empty() && n.len() <= 3 && n.bytes().all(|c| c.is_ascii_digit()) => b,
        _ => name,
    }
}

impl Export {
    /// The export that the part at `part` belongs to.
    pub fn read(part: &Path) -> Export {
        let mut out = Export::default();
        let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let mine = name(part);
        let mut all = vec![part.to_path_buf()];
        if let Some(Ok(it)) = part.parent().map(std::fs::read_dir) {
            all.extend(it.flatten().map(|e| e.path()).filter(|p| name(p) != mine && base(&name(p)) == base(&mine)));
        }
        for p in all {
            if let Some(h) = std::fs::read(p.join("json").join("memories_history.json")).ok().and_then(|b| serde_json::from_slice::<History>(&b).ok()) {
                out.dated = true;
                for e in h.saved {
                    let Some(t) = e.date.as_deref().and_then(|d| chrono::NaiveDateTime::parse_from_str(d.trim_end_matches("UTC").trim(), "%Y-%m-%d %H:%M:%S").ok()) else { continue };
                    let video = e.kind.is_some_and(|k| k.eq_ignore_ascii_case("video"));
                    let (taken, place) = (t.and_utc().timestamp(), e.location.as_deref().and_then(place_of));
                    out.by_time.entry((taken, video)).or_default().push(place);
                    out.by_day.entry((t.format("%Y-%m-%d").to_string(), video)).or_default().push(Snap { taken, place });
                }
            }
            let Ok(it) = std::fs::read_dir(p.join(DIR)) else { continue };
            for e in it.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                let (Some((_, id, MAIN, _)), Ok(md)) = (parts(&n), e.metadata()) else { continue };
                let me = (mtime(&md), e.path());
                let at = out.first.entry((id.to_ascii_lowercase(), md.len())).or_insert_with(|| me.clone());
                if me < *at {
                    *at = me;
                }
            }
        }
        out
    }

    /// Not a repeat of a snap that is also in the export with an earlier date.
    pub fn counts(&self, path: &Path, size: u64) -> bool {
        let id = path.file_name().and_then(|n| n.to_str()).and_then(parts).map(|p| p.1.to_ascii_lowercase());
        id.and_then(|id| self.first.get(&(id, size))).is_none_or(|f| f.1.as_os_str().eq_ignore_ascii_case(path))
    }

    /// The entry of the file: its modified time is the entry's date.
    pub fn at(&self, mtime: i64, video: bool) -> Option<Snap> {
        self.by_time.get(&(mtime, video)).map(|l| Snap { taken: mtime, place: agreed(l) })
    }

    /// The only entry of the day in its name, for a file whose time changed.
    pub fn on_day(&self, name: &str, video: bool) -> Option<Snap> {
        match self.by_day.get(&(parts(name)?.0.to_string(), video))?.as_slice() {
            [one] => Some(*one),
            _ => None,
        }
    }
}

fn mtime(md: &std::fs::Metadata) -> i64 {
    md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_places() {
        let id = "f04e47f9-fe24-4c46-83e6-0caf5dbbaca0";
        assert!(is_main(&format!("2016-09-17_{id}-main.jpg")));
        for n in ["a-main.jpg", "2016-09-17_x-main.jpg", "é-main", "-main.jpg", &format!("2016-09-17_{id}-other.jpg")] {
            assert!(!is_main(n), "{n}");
        }
        let o = overlay_of(Path::new(&format!("x/2016-09-17_{id}-main.mp4"))).unwrap();
        assert_eq!(o, Path::new(&format!("x/2016-09-17_{id}-overlay.png")));
        assert!(overlay_of(&o).is_none());
        assert_eq!(place_of("Latitude, Longitude: 24.5, -67.25"), Some((24.5, -67.25)));
        assert_eq!(place_of("Latitude, Longitude: 0.0, 0.0"), None);
        assert_eq!(agreed(&[None, Some((24.5, 67.0)), Some((24.501, 67.0))]), Some((24.5, 67.0)));
        assert_eq!(agreed(&[Some((24.5, 67.0)), Some((25.5, 67.0))]), None);
        assert_eq!((base("mydata~17-2"), base("mydata~17"), base("a-b")), ("mydata~17", "mydata~17", "a-b"));
    }
}

//! Which phone files are new and what they are called on the destination.
//! Pure: no file or database access, so it is easy to test.

use crate::source::PhoneObj;
use std::collections::{HashMap, HashSet};

const MEDIA_EXTS: &[&str] = &["jpg", "jpeg", "heic", "heif", "png", "gif", "webp", "dng", "mp4", "mov", "m4v", "3gp"];

/// Starts the `folder` of an iPhone's hidden items (no real phone folder does).
pub const HIDDEN_FOLDER: &str = "//hidden/";
/// Where they go on the destination.
pub const LOCKED_DIR: &str = tv_core::scan::PHONE_LOCKED;

/// Whether a destination rel is a hidden item's (its name is not to be shown).
pub fn is_locked_rel(rel: &str) -> bool {
    rel.split_once('/').is_some_and(|(dir, _)| dir.eq_ignore_ascii_case(LOCKED_DIR))
}

/// A file to copy and where it goes (`Photos from 2026/IMG_1.HEIC`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyItem {
    pub obj: PhoneObj,
    pub rel: String,
}

/// Split `IMG_1.HEIC` into (`IMG_1`, `.HEIC`).
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// `dir/IMG_1.HEIC` with number `n` (2, 3, ...) becomes `dir/IMG_1 (n).HEIC`.
pub fn with_suffix(rel: &str, n: u32) -> String {
    let (dir, name) = match rel.rfind('/') {
        Some(i) => (&rel[..=i], &rel[i + 1..]),
        None => ("", rel),
    };
    let (stem, ext) = split_ext(name);
    format!("{dir}{stem} ({n}){ext}")
}

/// A photo or video format we keep (not sidecars like `.aae`, not dotfiles).
pub fn is_media(name: &str) -> bool {
    if name.starts_with('.') {
        return false;
    }
    let ext = split_ext(name).1.trim_start_matches('.').to_ascii_lowercase();
    MEDIA_EXTS.contains(&ext.as_str())
}

/// Calendar year of a Unix time (UTC).
pub fn year_of(secs: i64) -> i32 {
    let z = secs.div_euclid(86400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64) as i32
}

/// Work out what to copy.
/// `has(key)`: the ledger already has it. `exists(rel)`: size of a file already
/// at that destination. `this_year`: used for objects without a date.
/// Newest groups come first; a group with no date goes last.
pub fn plan(objs: Vec<PhoneObj>, has: &dyn Fn(&str) -> bool, exists: &dyn Fn(&str) -> Option<u64>, this_year: i32) -> Vec<CopyItem> {
    // group by (folder, stem) so a Live Photo's still and clip stay together
    let mut order: Vec<(String, String)> = Vec::new();
    let mut groups: HashMap<(String, String), Vec<PhoneObj>> = HashMap::new();
    for o in objs {
        if !is_media(&o.name) || has(&o.key) {
            continue;
        }
        let k = (o.folder.to_lowercase(), split_ext(&o.name).0.to_lowercase());
        if !groups.contains_key(&k) {
            order.push(k.clone());
        }
        groups.entry(k).or_default().push(o);
    }
    let mut gs: Vec<Vec<PhoneObj>> = order.into_iter().filter_map(|k| groups.remove(&k)).collect();
    let newest = |g: &Vec<PhoneObj>| g.iter().filter_map(|o| o.date).max();
    // newest first; stable, so ties keep the phone's order
    gs.sort_by_key(|g| std::cmp::Reverse(newest(g).unwrap_or(i64::MIN)));

    let mut taken: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for g in gs {
        let year = g.iter().filter_map(|o| o.date).min().map(year_of).unwrap_or(this_year);
        let hidden = g.iter().any(|o| o.folder.starts_with(HIDDEN_FOLDER));
        let dir = if hidden { LOCKED_DIR.to_string() } else { format!("Photos from {year}") };
        let rel_of = |o: &PhoneObj, n: u32| {
            let (stem, ext) = split_ext(&o.name);
            if n == 0 {
                format!("{dir}/{}", o.name)
            } else {
                format!("{dir}/{stem} ({}){ext}", n + 1)
            }
        };
        // one suffix for the whole group, so the pair keeps one stem
        let mut n = 0u32;
        loop {
            let clash = g.iter().any(|o| {
                let rel = rel_of(o, n);
                taken.contains(&rel.to_lowercase()) || exists(&rel).is_some_and(|s| s != o.size)
            });
            if !clash {
                break;
            }
            n += 1;
        }
        for o in g {
            let rel = rel_of(&o, n);
            taken.insert(rel.to_lowercase());
            out.push(CopyItem { obj: o, rel });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(folder: &str, name: &str, size: u64, date: Option<i64>) -> PhoneObj {
        PhoneObj { key: format!("{folder}/{name}|{size}"), folder: folder.into(), name: name.into(), size, date, id: String::new() }
    }
    const Y2025: i64 = 1_751_000_000; // mid 2025
    const Y2026: i64 = 1_780_000_000; // mid 2026
    fn none(_: &str) -> bool {
        false
    }
    fn nothing(_: &str) -> Option<u64> {
        None
    }

    #[test]
    fn years() {
        assert_eq!(year_of(0), 1970);
        assert_eq!(year_of(Y2025), 2025);
        assert_eq!(year_of(Y2026), 2026);
        assert_eq!(year_of(1_767_225_599), 2025); // 31 Dec 2025 23:59:59
        assert_eq!(year_of(1_767_225_600), 2026);
    }

    #[test]
    fn filters_and_ledger() {
        let o = vec![
            obj("DCIM/100", "IMG_1.HEIC", 10, Some(Y2026)),
            obj("DCIM/100", "IMG_1.AAE", 1, Some(Y2026)),
            obj("DCIM/100", ".hidden.jpg", 1, Some(Y2026)),
            obj("DCIM/100", "notes.txt", 1, Some(Y2026)),
            obj("DCIM/100", "IMG_2.JPG", 10, Some(Y2026)),
        ];
        let done = o[4].key.clone();
        let p = plan(o, &|k| k == done, &nothing, 2030);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].rel, "Photos from 2026/IMG_1.HEIC");
    }

    #[test]
    fn live_pair_stays_paired_on_collision() {
        let o = vec![obj("DCIM", "IMG_5.HEIC", 10, Some(Y2026)), obj("DCIM", "IMG_5.MOV", 20, Some(Y2026 + 1))];
        // the MOV name is taken by a different file; the HEIC is free
        let ex = |rel: &str| (rel == "Photos from 2026/IMG_5.MOV").then_some(99u64);
        let p = plan(o, &none, &ex, 2030);
        let rels: Vec<_> = p.iter().map(|c| c.rel.as_str()).collect();
        assert_eq!(rels, vec!["Photos from 2026/IMG_5 (2).HEIC", "Photos from 2026/IMG_5 (2).MOV"]);
        // same size at the destination: keep the name (import decides by hash)
        let o = vec![obj("DCIM", "IMG_5.MOV", 20, Some(Y2026))];
        let ex = |rel: &str| (rel == "Photos from 2026/IMG_5.MOV").then_some(20u64);
        assert_eq!(plan(o, &none, &ex, 2030)[0].rel, "Photos from 2026/IMG_5.MOV");
    }

    #[test]
    fn same_name_from_two_phone_folders() {
        let o = vec![obj("DCIM/100APPLE", "IMG_1.JPG", 10, Some(Y2026)), obj("DCIM/101APPLE", "IMG_1.JPG", 10, Some(Y2026 - 5))];
        let p = plan(o, &none, &nothing, 2030);
        assert_eq!(p[0].rel, "Photos from 2026/IMG_1.JPG");
        assert_eq!(p[1].rel, "Photos from 2026/IMG_1 (2).JPG");
    }

    #[test]
    fn year_from_min_date_and_newest_first() {
        let o = vec![
            obj("A", "old.jpg", 1, Some(Y2025)),
            obj("A", "pair.heic", 1, Some(Y2026)),
            obj("A", "pair.mov", 1, Some(Y2025)), // min date puts the pair in 2025
            obj("A", "new.jpg", 1, Some(Y2026 + 100)),
            obj("A", "undated.jpg", 1, None),
        ];
        let p = plan(o, &none, &nothing, 2030);
        let rels: Vec<_> = p.iter().map(|c| c.rel.as_str()).collect();
        assert_eq!(
            rels,
            vec!["Photos from 2026/new.jpg", "Photos from 2025/pair.heic", "Photos from 2025/pair.mov", "Photos from 2025/old.jpg", "Photos from 2030/undated.jpg"]
        );
    }
}

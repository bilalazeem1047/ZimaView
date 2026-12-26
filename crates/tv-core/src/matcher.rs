//! Pairs Google Takeout media files with their JSON sidecars.
//!
//! Takeout quirks handled:
//! - `<name>.supplemental-metadata.json` (current) and `<name>.json` (legacy).
//! - Sidecar names cut to 51 chars, so the stem before `.json` is truncated
//!   (`x.jpg.supplemen.json`, `x.jp.json`, long media names losing their tail).
//! - Duplicate counters: `IMG(1).jpg` <-> `IMG.jpg.supplemental-metadata(1).json`
//!   or legacy `IMG.jpg(1).json`.
//! - `-edited` copies use the original's sidecar.
//! - Live photos / siblings: `IMG.MP4` next to `IMG.HEIC` shares its sidecar.
//! - Last resort: the sidecar's `title` field equals the media file name.

use std::collections::HashMap;

pub const MEDIA_EXTS: &[&str] = &[
    "jpg", "jpeg", "jfif", "png", "gif", "webp", "heic", "heif", "avif", "bmp", "tif", "tiff",
    "dng", "cr2", "cr3", "nef", "arw", "raf", "orf", "rw2", "mp4", "mov", "m4v", "3gp", "avi",
    "mkv", "webm", "mts", "m2ts", "wmv", "mpg", "mpeg",
];

const SUFFIX: &str = ".supplemental-metadata";
/// Truncation lengths (in chars) seen for the stem before `.json`.
const TRUNC_MIN: usize = 40;
const TRUNC_MAX: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MatchKind {
    Exact,
    Truncated,
    Counter,
    Copy,
    Edited,
    Sibling,
    Title,
    None,
}

impl MatchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MatchKind::Exact => "exact",
            MatchKind::Truncated => "truncated",
            MatchKind::Counter => "counter",
            MatchKind::Copy => "copy",
            MatchKind::Edited => "edited",
            MatchKind::Sibling => "sibling",
            MatchKind::Title => "title",
            MatchKind::None => "none",
        }
    }
}

pub fn is_media(name: &str) -> bool {
    let (_, ext) = split_ext(name);
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    MEDIA_EXTS.contains(&ext.as_str())
}

pub fn is_json(name: &str) -> bool {
    name.len() > 5 && name[name.len() - 5..].eq_ignore_ascii_case(".json")
}

/// ("IMG_1.jpg") -> ("IMG_1", ".jpg"). No extension -> (name, "").
pub fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// ("IMG(12)") -> ("IMG", Some(12)).
pub fn split_counter(stem: &str) -> (&str, Option<u32>) {
    if let Some(stripped) = stem.strip_suffix(')') {
        if let Some(open) = stripped.rfind('(') {
            let digits = &stripped[open + 1..];
            if !digits.is_empty() && digits.len() <= 4 && digits.bytes().all(|b| b.is_ascii_digit()) {
                return (&stem[..open], digits.parse().ok());
            }
        }
    }
    (stem, None)
}

fn char_prefix(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Full untruncated key first, then truncations, longest first.
fn candidates(full: &str) -> Vec<(String, bool)> {
    let mut out = vec![(full.to_string(), false)];
    let len = full.chars().count();
    for k in (TRUNC_MIN..=TRUNC_MAX).rev() {
        if len > k {
            out.push((char_prefix(full, k).to_string(), true));
        }
    }
    out
}

/// Sidecar lookup tables for one directory.
pub struct DirIndex {
    /// Sidecars matched by their exact name only (see `match_dir_with`).
    exact_only: Vec<bool>,
    raw: HashMap<String, usize>,
    counter: HashMap<(String, u32), usize>,
}

impl DirIndex {
    /// `jsons` are file names ending in `.json`.
    pub fn new(jsons: &[String]) -> Self {
        let mut raw = HashMap::new();
        let mut counter = HashMap::new();
        for (i, j) in jsons.iter().enumerate() {
            // Takeout mixes extension case between media and sidecar (IMG.JPG vs IMG.jpg...json).
            let stem = j[..j.len() - 5].to_lowercase();
            let stem = stem.as_str();
            raw.entry(stem.to_string()).or_insert(i);
            if let (base, Some(n)) = split_counter(stem) {
                counter.entry((base.to_string(), n)).or_insert(i);
            }
        }
        DirIndex { exact_only: vec![false; jsons.len()], raw, counter }
    }

    fn lends(&self, j: usize) -> bool {
        !self.exact_only.get(j).copied().unwrap_or(false)
    }

    fn lookup_raw(&self, name: &str, truncated: bool) -> Option<usize> {
        for full in [format!("{name}{SUFFIX}"), name.to_string()] {
            for (key, t) in candidates(&full) {
                if t != truncated {
                    continue;
                }
                if let Some(&i) = self.raw.get(&key).filter(|&&i| !truncated || self.lends(i)) {
                    return Some(i);
                }
            }
        }
        None
    }

    fn lookup_counter(&self, name: &str) -> Option<usize> {
        let (stem, ext) = split_ext(name);
        let (base, n) = split_counter(stem);
        let n = n?;
        let base_name = format!("{base}{ext}");
        for full in [format!("{base_name}{SUFFIX}"), base_name.clone()] {
            for (key, _) in candidates(&full) {
                if let Some(&i) = self.counter.get(&(key, n)).filter(|&&i| self.lends(i)) {
                    return Some(i);
                }
            }
        }
        None
    }

    /// Order matters: an untruncated exact name wins, then the "(n)" counter
    /// (so `LONGNAME3(1).JPG` takes `LONGNAME(1).json`, not the truncated
    /// sidecar of `LONGNAME3.JPG`), then truncated names.
    fn lookup_direct(&self, name: &str) -> Option<(usize, MatchKind)> {
        if let Some(i) = self.lookup_raw(name, false) {
            return Some((i, MatchKind::Exact));
        }
        if let Some(i) = self.lookup_counter(name) {
            return Some((i, MatchKind::Counter));
        }
        self.lookup_raw(name, true).map(|i| (i, MatchKind::Truncated))
    }

    /// Match one media name without sibling/title fallbacks.
    pub fn lookup(&self, name: &str) -> Option<(usize, MatchKind)> {
        let lowered = name.to_lowercase();
        let name = lowered.as_str();
        if let Some(hit) = self.lookup_direct(name) {
            return Some(hit);
        }
        let (stem, ext) = split_ext(name);
        let lower = stem.to_ascii_lowercase();
        if let Some(pos) = lower.rfind("-edited") {
            // keep any "(n)" counter that follows "-edited"
            let original = format!("{}{}{}", &stem[..pos], &stem[pos + 7..], ext);
            if let Some((i, _)) = self.lookup_direct(&original).filter(|h| self.lends(h.0)) {
                return Some((i, MatchKind::Edited));
            }
        }
        // "(n)" copy with no sidecar of its own: use the original's.
        if let (base, Some(_)) = split_counter(stem) {
            if let Some((i, _)) = self.lookup_direct(&format!("{base}{ext}")).filter(|h| self.lends(h.0)) {
                return Some((i, MatchKind::Copy));
            }
        }
        None
    }
}

/// Match every media file of a directory. `titles[i]` is the `title` field of
/// `jsons[i]` when it could be parsed; used only as a last resort.
pub fn match_dir(media: &[String], jsons: &[String], titles: &[Option<String>]) -> Vec<(Option<usize>, MatchKind)> {
    match_dir_with(media, jsons, titles, &[])
}

/// `match_dir` where `jsons[i]` with `exact_only[i]` (one the app made) goes
/// to the file of its exact name and no other. Missing entries are false.
pub fn match_dir_with(media: &[String], jsons: &[String], titles: &[Option<String>], exact_only: &[bool]) -> Vec<(Option<usize>, MatchKind)> {
    let mut idx = DirIndex::new(jsons);
    idx.exact_only = exact_only.to_vec();
    let mut out: Vec<(Option<usize>, MatchKind)> = media
        .iter()
        .map(|m| match idx.lookup(m) {
            Some((i, k)) => (Some(i), k),
            None => (None, MatchKind::None),
        })
        .collect();

    // Siblings: same stem, different extension (live photos, RAW+JPEG).
    let mut by_stem: HashMap<String, usize> = HashMap::new();
    for (m, (j, _)) in media.iter().zip(&out) {
        if let Some(j) = j.filter(|&j| idx.lends(j)) {
            by_stem.entry(split_ext(m).0.to_lowercase()).or_insert(j);
        }
    }
    // Title fallback: only titles that occur once.
    let mut title_map: HashMap<String, Option<usize>> = HashMap::new();
    for (i, t) in titles.iter().enumerate() {
        if let Some(t) = t.as_ref().filter(|_| idx.lends(i)) {
            title_map
                .entry(t.to_lowercase())
                .and_modify(|v| *v = None)
                .or_insert(Some(i));
        }
    }
    for (m, slot) in media.iter().zip(out.iter_mut()) {
        if slot.0.is_some() {
            continue;
        }
        if let Some(&j) = by_stem.get(&split_ext(m).0.to_lowercase()) {
            *slot = (Some(j), MatchKind::Sibling);
        } else if let Some(Some(j)) = title_map.get(&m.to_lowercase()) {
            *slot = (Some(*j), MatchKind::Title);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(media: &str, jsons: &[&str]) -> (Option<String>, MatchKind) {
        let jsons: Vec<String> = jsons.iter().map(|s| s.to_string()).collect();
        let titles = vec![None; jsons.len()];
        let r = match_dir(&[media.to_string()], &jsons, &titles);
        (r[0].0.map(|i| jsons[i].clone()), r[0].1)
    }

    #[test]
    fn exact_current_and_legacy() {
        assert_eq!(one("9c6.png", &["9c6.png.supplemental-metadata.json"]).1, MatchKind::Exact);
        assert_eq!(one("9c6.png", &["9c6.png.json"]).1, MatchKind::Exact);
    }

    #[test]
    fn truncated_sidecars_from_real_takeout() {
        let cases = [
            ("4c5c29a6288506acc9f78ff99045fad8.jpg", "4c5c29a6288506acc9f78ff99045fad8.jpg.supplemen.json"),
            ("18Ek7Fj4scNHhMi8oAJ5FqnVmyNhKlLAwxqv8OwT59g.jpg", "18Ek7Fj4scNHhMi8oAJ5FqnVmyNhKlLAwxqv8OwT59g.jp.json"),
            ("83b209b20f51879bf9e874e0c60b87e33d5b8efa0189964.jpg", "83b209b20f51879bf9e874e0c60b87e33d5b8efa018996.json"),
            ("600px-Marc_Simonetti_Bran_theironthroneJoff.jpg", "600px-Marc_Simonetti_Bran_theironthroneJoff.jp.json"),
        ];
        for (m, j) in cases {
            let (got, kind) = one(m, &[j, "unrelated.jpg.supplemental-metadata.json"]);
            assert_eq!(got.as_deref(), Some(j), "{m}");
            assert_eq!(kind, MatchKind::Truncated, "{m}");
        }
    }

    #[test]
    fn counters() {
        let js = ["IMG_1.jpg.supplemental-metadata.json", "IMG_1.jpg.supplemental-metadata(1).json"];
        assert_eq!(one("IMG_1(1).jpg", &js).0.as_deref(), Some(js[1]));
        assert_eq!(one("IMG_1.jpg", &js).0.as_deref(), Some(js[0]));
        assert_eq!(one("IMG_1(1).jpg", &["IMG_1.jpg(1).json"]).1, MatchKind::Counter);
        // a real name containing "(1)" with its own sidecar wins over the counter rule
        assert_eq!(one("photo (1).jpg", &["photo (1).jpg.supplemental-metadata.json"]).1, MatchKind::Exact);
    }

    #[test]
    fn edited_uses_original() {
        let (j, k) = one("IMG_2-edited.jpg", &["IMG_2.jpg.supplemental-metadata.json"]);
        assert_eq!(j.as_deref(), Some("IMG_2.jpg.supplemental-metadata.json"));
        assert_eq!(k, MatchKind::Edited);
    }

    #[test]
    fn live_photo_sibling_and_title() {
        let media = vec!["IMG_3.HEIC".to_string(), "IMG_3.MP4".to_string(), "weird name.jpg".to_string()];
        let jsons = vec!["IMG_3.HEIC.supplemental-metadata.json".to_string(), "weird_name.jpg.supplemental-metadata.json".to_string()];
        let titles = vec![Some("IMG_3.HEIC".into()), Some("weird name.jpg".into())];
        let r = match_dir(&media, &jsons, &titles);
        assert_eq!(r[0], (Some(0), MatchKind::Exact));
        assert_eq!(r[1], (Some(0), MatchKind::Sibling));
        assert_eq!(r[2], (Some(1), MatchKind::Title));
    }

    #[test]
    fn short_prefix_does_not_false_match() {
        assert_eq!(one("abcd.jpg", &["abc.json"]).1, MatchKind::None);
    }

    #[test]
    fn extension_case_differs() {
        let js = ["IMG_4354.jpg.supplemental-metadata.json", "IMG_4354.JPG.supplemental-metadata(1).json"];
        assert_eq!(one("IMG_4354.JPG", &js).0.as_deref(), Some(js[0]));
        assert_eq!(one("IMG_4354(1).jpg", &js).0.as_deref(), Some(js[1]));
        assert_eq!(one("IMG_0718.MP4", &["IMG_0718.mp4.supplemental-metadata.json"]).1, MatchKind::Exact);
    }

    #[test]
    fn copy_without_own_sidecar() {
        let (j, k) = one("IMG_1601(1).MP4", &["IMG_1601.MP4.supplemental-metadata.json"]);
        assert_eq!(j.as_deref(), Some("IMG_1601.MP4.supplemental-metadata.json"));
        assert_eq!(k, MatchKind::Copy);
    }

    #[test]
    fn truncated_and_counted() {
        let js = [
            "RNI-Flashback-IMG-E85DB6F2-88C4-4B4B-9FE4-441A.json",
            "RNI-Flashback-IMG-E85DB6F2-88C4-4B4B-9FE4-441A(1).json",
            "filtered-56446797-4E8A-4FDE-9DAD-3DE8ABEFAD10.(1).json",
        ];
        assert_eq!(one("RNI-Flashback-IMG-E85DB6F2-88C4-4B4B-9FE4-441A3.JPG", &js).0.as_deref(), Some(js[0]));
        let (j, k) = one("RNI-Flashback-IMG-E85DB6F2-88C4-4B4B-9FE4-441A3(1).JPG", &js);
        assert_eq!((j.as_deref(), k), (Some(js[1]), MatchKind::Counter));
        assert_eq!(one("filtered-56446797-4E8A-4FDE-9DAD-3DE8ABEFAD10(1).jpg", &js).0.as_deref(), Some(js[2]));
    }
}

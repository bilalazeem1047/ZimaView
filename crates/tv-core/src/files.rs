//! Folder helpers for the viewer: sibling navigation and sidecar ownership.

use crate::matcher;
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// Explorer-like "natural" order: IMG_2 < IMG_10, case-insensitive.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let na = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let nb = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let da = std::str::from_utf8(&a[..na]).unwrap().trim_start_matches('0');
                let db = std::str::from_utf8(&b[..nb]).unwrap().trim_start_matches('0');
                let o = da.len().cmp(&db.len()).then_with(|| da.cmp(db));
                if o != Ordering::Equal {
                    return o;
                }
                a = &a[na..];
                b = &b[nb..];
            }
            (Some(x), Some(y)) => {
                let o = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                a = &a[1..];
                b = &b[1..];
            }
        }
    }
}

/// Media files in the same folder as `path`, in natural order.
pub fn siblings(path: &Path) -> Vec<PathBuf> {
    siblings_meta(path).into_iter().map(|s| s.path).collect()
}

/// A file found by `siblings_meta`, with its size and modified time
/// (seconds since 1970) as the folder listing gave them.
pub struct Sibling {
    pub path: PathBuf,
    /// None when the listing didn't say (the file is then stat'ed later).
    pub meta: Option<(u64, i64)>,
}

/// `siblings` with each file's size and modified time. On Windows these
/// come with the folder listing itself, so nothing opens each file (which
/// costs a disk seek apiece on a spinning drive).
pub fn siblings_meta(path: &Path) -> Vec<Sibling> {
    let Some(dir) = path.parent() else { return vec![Sibling { path: path.to_path_buf(), meta: None }] };
    let mut v: Vec<Sibling> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                .filter(|e| matcher::is_media(&e.file_name().to_string_lossy()))
                // (a snap's text and stickers show over it)
                .filter(|e| !crate::snapchat::is_overlay(&e.file_name().to_string_lossy()))
                .map(|e| {
                    let meta = e.metadata().ok().and_then(|m| {
                        let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                        Some((m.len(), t))
                    });
                    Sibling { path: e.path(), meta }
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| natural_cmp(&a.path.file_name().unwrap().to_string_lossy(), &b.path.file_name().unwrap().to_string_lossy()));
    if !v.iter().any(|s| s.path == path) {
        v.insert(0, Sibling { path: path.to_path_buf(), meta: None });
    }
    v
}

/// `matcher::match_dir` over one folder's names, keeping a .json the app made
/// to its exact name: one that was lent is read to see whose it is.
pub(crate) fn match_folder(dir: &Path, media: &[String], jsons: &[String], titles: &[Option<String>]) -> Vec<(Option<usize>, matcher::MatchKind)> {
    let mut ours = vec![false; jsons.len()];
    let mut read = vec![false; jsons.len()];
    loop {
        let m = matcher::match_dir_with(media, jsons, titles, &ours);
        let mut again = false;
        for (j, kind) in &m {
            let Some(j) = *j else { continue };
            if *kind == matcher::MatchKind::Exact || read[j] {
                continue;
            }
            read[j] = true;
            ours[j] = std::fs::read(dir.join(&jsons[j])).ok().and_then(|b| crate::sidecar::parse(&b).ok()).is_some_and(|s| s.own);
            again |= ours[j];
        }
        if !again {
            return m;
        }
    }
}

/// The files that go where `path` goes: its own sidecar, and a Snapchat
/// snap's text and stickers.
pub fn companions(path: &Path) -> Vec<PathBuf> {
    exclusive_sidecar(path).into_iter().chain(crate::snapchat::overlay_of(path).filter(|o| o.is_file())).collect()
}

/// The Takeout sidecar that belongs only to `path` (no other media in the
/// folder shares it, e.g. a live-photo video or an -edited copy).
pub fn exclusive_sidecar(path: &Path) -> Option<PathBuf> {
    let dir = path.parent()?;
    let me = path.file_name()?.to_string_lossy().into_owned();
    let (mut media, mut jsons) = (Vec::new(), Vec::new());
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if matcher::is_json(&n) {
            jsons.push(n);
        } else if matcher::is_media(&n) {
            media.push(n);
        }
    }
    let titles = vec![None; jsons.len()];
    let m = match_folder(dir, &media, &jsons, &titles);
    let mine = media.iter().position(|n| *n == me)?;
    let j = m[mine].0?;
    let shared = m.iter().enumerate().any(|(i, (jj, _))| i != mine && *jj == Some(j));
    (!shared).then(|| dir.join(&jsons[j]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural() {
        let mut v = vec!["IMG_10.jpg", "img_2.jpg", "IMG_1.jpg", "a.jpg"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["a.jpg", "IMG_1.jpg", "img_2.jpg", "IMG_10.jpg"]);
    }

    #[test]
    fn sidecar_ownership() {
        let d = std::env::temp_dir().join(format!("tvfiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for f in ["A.HEIC", "A.MP4", "B.jpg", "A.HEIC.supplemental-metadata.json", "B.jpg.supplemental-metadata.json"] {
            std::fs::write(d.join(f), b"{}").unwrap();
        }
        assert_eq!(exclusive_sidecar(&d.join("B.jpg")), Some(d.join("B.jpg.supplemental-metadata.json")));
        assert_eq!(exclusive_sidecar(&d.join("A.HEIC")), None); // shared with A.MP4
        assert_eq!(siblings(&d.join("B.jpg")).len(), 3);
    }
}

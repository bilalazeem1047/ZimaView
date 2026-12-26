//! Takeout health report: what a scan found that needs a look (media with
//! no .json, .json with no media, items with no Takeout date, dates that
//! can't be right). Items the user chose to keep are left out.

use rusqlite::{params, Connection};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// 1990-01-01 UTC: anything older is a camera with its clock reset (or
/// a bad export), not a real date in a phone's photo library.
pub const OLD_BEFORE: i64 = 631_152_000;

/// SQL over `media` as `m`: the item has no real date, only its file's
/// modified time.
pub const NO_DATE_SQL: &str = "m.taken_src = 'mtime'";
/// SQL over `media` as `m`: the item has no location.
pub const NO_PLACE_SQL: &str = "m.lat IS NULL";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A photo or video Takeout gave no .json for.
    NoSidecar,
    /// A .json with no photo or video next to it.
    NoMedia,
    /// No photoTakenTime: dated from the file's modified time.
    FileDate,
    /// No photoTakenTime: dated from the camera's EXIF date.
    ExifDate,
    /// Dated before 1990.
    OldDate,
}

impl Kind {
    pub const ALL: [Kind; 5] = [Kind::NoSidecar, Kind::NoMedia, Kind::FileDate, Kind::OldDate, Kind::ExifDate];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::NoSidecar => "no_sidecar",
            Kind::NoMedia => "no_media",
            Kind::FileDate => "file_date",
            Kind::ExifDate => "exif_date",
            Kind::OldDate => "old_date",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Kind::NoSidecar => "No .json file",
            Kind::NoMedia => ".json with no photo or video",
            Kind::FileDate => "No date: dated from the file",
            Kind::ExifDate => "No Takeout date: dated from the camera",
            Kind::OldDate => "Dated before 1990",
        }
    }

    pub fn note(self) -> &'static str {
        match self {
            Kind::NoSidecar => "Takeout has no date, place or people for these.",
            Kind::NoMedia => "The photo or video may be in another part of the Takeout.",
            Kind::FileDate => "No date anywhere in the file: the date shown is when it was saved, likely wrong.",
            Kind::ExifDate => "The .json has no photoTakenTime, so the camera's own date is used. Usually right.",
            Kind::OldDate => "Most likely a camera whose clock was reset.",
        }
    }

    /// Items in the library (that can be viewed), or loose .json files.
    pub fn is_media(self) -> bool {
        self != Kind::NoMedia
    }
}

#[derive(Clone, Debug)]
pub struct Item {
    /// What "keep" remembers: "{volume}|{rel_path}" for media, the path for a .json.
    pub key: String,
    pub path: PathBuf,
    /// The library row (media kinds).
    pub media_id: Option<i64>,
    /// Unix seconds, local wall clock (media kinds).
    pub local: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct Group {
    pub kind: Kind,
    pub items: Vec<Item>,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub groups: Vec<Group>,
}

impl Report {
    pub fn is_empty(&self) -> bool {
        self.groups.iter().all(|g| g.items.is_empty())
    }
    pub fn total(&self) -> usize {
        self.groups.iter().map(|g| g.items.len()).sum()
    }
}

fn kept(c: &Connection) -> anyhow::Result<HashSet<(String, String)>> {
    Ok(c.prepare("SELECT kind, key FROM health_kept")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?)
}

/// The report for the whole library. `orphan_jsons`: the .json files the
/// scan found no media for (only a scan sees those).
pub fn report(c: &Connection, orphan_jsons: &[PathBuf]) -> anyhow::Result<Report> {
    let kept = kept(c)?;
    // Each item shows in one group only: the first that fits.
    let mut st = c.prepare(&format!(
        "SELECT m.id, r.volume, r.last_path, m.rel_path, m.json_path, m.taken_src, m.taken + COALESCE(m.tz_offset_s, 0),
                -- (a .json made by an edit doesn't make a folder a Takeout)
                EXISTS (SELECT 1 FROM media o WHERE o.root_id = m.root_id AND o.json_path IS NOT NULL
                        AND NOT EXISTS (SELECT 1 FROM user_meta u WHERE u.root_id = o.root_id AND u.rel_path = o.rel_path AND u.pinned = 0)),
                EXISTS (SELECT 1 FROM user_meta u WHERE u.root_id = m.root_id AND u.rel_path = m.rel_path AND u.taken IS NOT NULL AND u.src IS NULL),
                {NO_DATE_SQL}
         FROM media m JOIN roots r ON r.id = m.root_id
         WHERE m.trashed = 0 AND m.live_of IS NULL AND {}
           AND m.match_kind NOT LIKE 'snap%' -- (Snapchat's: no .json each)
           AND NOT EXISTS (SELECT 1 FROM locked lk WHERE lk.media_key = m.dedupe_key)
           AND NOT EXISTS (SELECT 1 FROM binned b WHERE b.root_id = m.root_id AND b.rel_path = m.rel_path)
           AND NOT EXISTS (SELECT 1 FROM derived d WHERE d.root_id = m.root_id AND d.rel_path = m.rel_path)
           AND (m.json_path IS NULL OR m.taken_src != 'json' OR m.taken + COALESCE(m.tz_offset_s, 0) < ?1)
         ORDER BY m.taken DESC, m.id",
        crate::db::shown("m")
    ))?;
    let mut groups: Vec<Group> = Kind::ALL.iter().map(|&kind| Group { kind, items: Vec::new() }).collect();
    let mut rows = st.query(params![OLD_BEFORE])?;
    while let Some(r) = rows.next()? {
        let (id, volume, last, rel): (i64, String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        let (json, src, local, takeout): (Option<String>, String, i64, bool) = (r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?);
        // a date the owner set is neither missing nor wrong
        let owners: bool = r.get(8)?;
        let undated: bool = r.get(9)?;
        let kind = if json.is_none() {
            // a plain folder of photos (not a Takeout) has no .json at all
            if !takeout {
                if local < OLD_BEFORE { Kind::OldDate } else { continue }
            } else {
                Kind::NoSidecar
            }
        } else if undated {
            Kind::FileDate
        } else if local < OLD_BEFORE {
            Kind::OldDate
        } else if src == "exif" {
            Kind::ExifDate
        } else {
            continue;
        };
        if owners && kind != Kind::NoSidecar {
            continue;
        }
        let key = format!("{volume}|{rel}");
        if kept.contains(&(kind.as_str().to_string(), key.clone())) {
            continue;
        }
        let path = Path::new(&last).join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let g = groups.iter_mut().find(|g| g.kind == kind).expect("every kind has a group");
        g.items.push(Item { key, path, media_id: Some(id), local: Some(local) });
    }
    let g = groups.iter_mut().find(|g| g.kind == Kind::NoMedia).expect("every kind has a group");
    // (nor loose .json files under a hidden folder)
    let norm = |p: &str| p.replace('\\', "/").trim_end_matches('/').to_lowercase() + "/";
    let hidden: Vec<String> = c
        .prepare("SELECT volume, rel, last_path FROM roots WHERE id IN (SELECT root_id FROM hidden_roots)")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flat_map(|(volume, rel, last)| {
            let now = crate::volume::current_root(&volume, &rel, &last).map(|p| norm(&p.to_string_lossy()));
            now.into_iter().chain([norm(&last)])
        })
        .collect();
    for p in orphan_jsons.iter().filter(|p| !hidden.iter().any(|h| norm(&p.to_string_lossy()).starts_with(h.as_str()))) {
        let key = p.to_string_lossy().into_owned();
        if !kept.contains(&(Kind::NoMedia.as_str().to_string(), key.clone())) && p.exists() {
            g.items.push(Item { key, path: p.clone(), media_id: None, local: None });
        }
    }
    groups.retain(|g| !g.items.is_empty());
    Ok(Report { groups })
}

/// Stop showing these items. Returns the keys not kept before (for `unkeep`).
pub fn keep(c: &Connection, kind: Kind, keys: &[String]) -> anyhow::Result<Vec<String>> {
    let tx = c.unchecked_transaction()?;
    let mut added = Vec::new();
    for k in keys {
        if tx.execute("INSERT OR IGNORE INTO health_kept(kind, key) VALUES (?1, ?2)", params![kind.as_str(), k])? > 0 {
            added.push(k.clone());
        }
    }
    tx.commit()?;
    Ok(added)
}

/// Show these items again.
pub fn unkeep(c: &Connection, kind: Kind, keys: &[String]) -> anyhow::Result<()> {
    let tx = c.unchecked_transaction()?;
    for k in keys {
        tx.execute("DELETE FROM health_kept WHERE kind=?1 AND key=?2", params![kind.as_str(), k])?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib() -> (tempdir::Dir, Connection) {
        let d = tempdir::Dir::new();
        let c = crate::db::open(&d.0.join("library.db")).unwrap();
        c.execute("INSERT INTO roots(id, volume, rel, last_path) VALUES (1, 'V', 'T', 'F:\\T'), (2, 'V', 'P', 'F:\\P')", []).unwrap();
        let add = |id: i64, root: i64, rel: &str, json: Option<&str>, src: &str, taken: i64| {
            c.execute(
                "INSERT INTO media(id, root_id, rel_path, size, mtime, is_video, json_path, match_kind, taken, taken_src, dedupe_key, seen_gen)
                 VALUES (?1, ?2, ?3, 1, 0, 0, ?4, 'exact', ?5, ?6, ?1, 1)",
                params![id, root, rel, json, taken, src],
            )
            .unwrap();
        };
        add(1, 1, "a.jpg", Some("a.jpg.json"), "json", 1_600_000_000);
        add(2, 1, "b.jpg", None, "exif", 1_600_000_000);
        add(3, 1, "c.jpg", Some("c.jpg.json"), "mtime", 1_600_000_000);
        add(4, 1, "d.jpg", Some("d.jpg.json"), "exif", 1_600_000_000);
        add(5, 1, "e.jpg", Some("e.jpg.json"), "json", 300_000_000);
        // a plain folder: no .json is normal there
        add(6, 2, "f.jpg", None, "exif", 1_600_000_000);
        add(7, 2, "g.jpg", None, "exif", 300_000_000);
        (d, c)
    }

    fn ids(r: &Report, k: Kind) -> Vec<i64> {
        r.groups.iter().find(|g| g.kind == k).map(|g| g.items.iter().filter_map(|i| i.media_id).collect()).unwrap_or_default()
    }

    #[test]
    fn sorts_items_into_one_group_each() {
        let (_d, c) = lib();
        let r = report(&c, &[]).unwrap();
        assert_eq!(ids(&r, Kind::NoSidecar), vec![2]);
        assert_eq!(ids(&r, Kind::FileDate), vec![3]);
        assert_eq!(ids(&r, Kind::ExifDate), vec![4]);
        assert_eq!(ids(&r, Kind::OldDate), vec![5, 7]);
        assert_eq!(r.total(), 5);
    }

    #[test]
    fn kept_items_stop_showing() {
        let (_d, c) = lib();
        keep(&c, Kind::OldDate, &["V|e.jpg".into()]).unwrap();
        let r = report(&c, &[]).unwrap();
        assert_eq!(ids(&r, Kind::OldDate), vec![7]);
    }

    /// A throwaway folder for a test database.
    mod tempdir {
        pub struct Dir(pub std::path::PathBuf);
        impl Dir {
            pub fn new() -> Dir {
                use std::sync::atomic::{AtomicUsize, Ordering};
                static N: AtomicUsize = AtomicUsize::new(0);
                let p = std::env::temp_dir().join(format!("tv-health-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
                std::fs::create_dir_all(&p).unwrap();
                Dir(p)
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }
}

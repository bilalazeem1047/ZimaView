//! After a file moves in the library, carry its identity over in the other
//! stores that key on the thumbnail id or the `"{volume}|{rel_path}"` ident.
//! Safe to run again: nothing is left under the old key after the first run.

use rusqlite::{params, Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tv_core::relocate::{self, Moved, RootMove};
use tv_thumbs::ThumbKey;

fn open_existing(p: &Path) -> anyhow::Result<Option<Connection>> {
    if !p.exists() {
        return Ok(None);
    }
    let c = Connection::open_with_flags(p, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    c.busy_timeout(std::time::Duration::from_secs(30))?;
    Ok(Some(c))
}

/// Tables of `c` and which of them have an INTEGER `key` column or a TEXT `media` column.
fn columns(c: &Connection) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let tables: Vec<String> = c
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let (mut keyed, mut media) = (Vec::new(), Vec::new());
    for t in tables {
        let cols: Vec<(String, String)> = c
            .prepare(&format!("PRAGMA table_info(\"{t}\")"))?
            .query_map([], |r| Ok((r.get::<_, String>(1)?.to_lowercase(), r.get::<_, String>(2)?.to_uppercase())))?
            .collect::<Result<_, _>>()?;
        if cols.iter().any(|(n, ty)| n == "key" && ty.contains("INT")) {
            keyed.push(t.clone());
        }
        if cols.iter().any(|(n, ty)| n == "media" && ty.contains("TEXT")) {
            media.push(t);
        }
    }
    Ok((keyed, media))
}

/// Rewrite lines "id\tname\trect" of the cover picks: ids are decimal u64.
fn rekey_pins(s: &str, old: u64, new: u64) -> String {
    let (o, n) = (old.to_string(), new.to_string());
    let mut out = String::new();
    for l in s.lines() {
        match l.split_once('\t') {
            Some((id, rest)) if id == o => out += &format!("{n}\t{rest}\n"),
            _ => {
                out += l;
                out.push('\n');
            }
        }
    }
    out
}

fn walk(v: &mut serde_json::Value, old: &str, new: &str) -> bool {
    match v {
        serde_json::Value::String(s) if s == old => {
            *s = new.to_string();
            true
        }
        serde_json::Value::Array(a) => a.iter_mut().fold(false, |ch, x| walk(x, old, new) | ch),
        serde_json::Value::Object(m) => m.values_mut().fold(false, |ch, x| walk(x, old, new) | ch),
        _ => false,
    }
}

/// The thumbnail id half of `rekey`, for a file that changed where it is
/// (an edit gives it a new size or time, so a new id): its data in ai.db,
/// thumbs.db and the cover picks. Missing databases are fine; safe to repeat.
pub fn rekey_ids(data_dir: &Path, old_id: u64, new_id: u64) -> anyhow::Result<()> {
    if old_id == new_id {
        return Ok(());
    }
    if let Some(mut c) = open_existing(&data_dir.join("ai.db"))? {
        let (keyed, _) = columns(&c)?;
        let tx = c.transaction()?;
        for t in &keyed {
            tx.execute(&format!("UPDATE OR REPLACE \"{t}\" SET key=?1 WHERE key=?2"), params![new_id as i64, old_id as i64])?;
        }
        // hand-picked person covers: "thumbnail id \t name \t x,y,w,h" lines
        let pins: Option<String> = tx.query_row("SELECT v FROM meta WHERE k='cover_faces'", [], |r| r.get(0)).ok();
        if let Some(p) = pins {
            let np = rekey_pins(&p, old_id, new_id);
            if np != p {
                tx.execute("UPDATE meta SET v=?1 WHERE k='cover_faces'", [np])?;
            }
        }
        tx.commit()?;
    }

    if let Some(mut c) = open_existing(&data_dir.join("thumbs.db"))? {
        let (keyed, _) = columns(&c)?;
        if keyed.iter().any(|t| t == "thumbs") {
            let tx = c.transaction()?;
            tx.execute("UPDATE OR REPLACE thumbs SET key=?1 WHERE key=?2", params![new_id as i64, old_id as i64])?;
            tx.commit()?;
        }
    }
    Ok(())
}

/// An item's new date on its faces in ai.db (they are matched by age).
/// `id`: its thumbnail id now.
pub fn set_face_taken(data_dir: &Path, id: u64, taken: i64) -> anyhow::Result<()> {
    if let Some(c) = open_existing(&data_dir.join("ai.db"))? {
        let has: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='faces')", [], |r| r.get(0))?;
        if has {
            c.execute("UPDATE faces SET taken=?2 WHERE key=?1", params![id as i64, taken])?;
        }
    }
    Ok(())
}

/// Move the file's data in ai.db, thumbs.db, people.json and edits.tsv.
pub fn rekey(data_dir: &Path, m: &Moved, old_path: &Path, new_path: &Path) -> anyhow::Result<()> {
    let old_id = ThumbKey::new(&m.old_ident, old_path, m.size as u64, m.mtime).id();
    let new_id = ThumbKey::new(&m.new_ident, new_path, m.size as u64, m.mtime).id();
    rekey_ids(data_dir, old_id, new_id)?;

    if m.old_ident != m.new_ident {
        if let Some(mut c) = open_existing(&data_dir.join("ai.db"))? {
            let (_, media) = columns(&c)?;
            let tx = c.transaction()?;
            for t in &media {
                tx.execute(&format!("UPDATE \"{t}\" SET media=?1 WHERE media=?2"), params![m.new_ident, m.old_ident])?;
            }
            tx.commit()?;
        }
    }

    // people.json: covers are idents
    let pj = data_dir.join("people.json");
    if let Ok(bytes) = std::fs::read(&pj) {
        if let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if walk(&mut v, &m.old_ident, &m.new_ident) {
                let tmp = pj.with_extension("json.tmp");
                std::fs::write(&tmp, serde_json::to_vec_pretty(&v)?)?;
                std::fs::rename(&tmp, &pj)?;
            }
        }
    }

    // edits.tsv: one line per edited file, the path first
    let ef = data_dir.join("edits.tsv");
    if let Ok(text) = std::fs::read_to_string(&ef) {
        let (op, np) = (old_path.display().to_string(), new_path.display().to_string());
        let mut changed = false;
        let mut out = String::with_capacity(text.len());
        for l in text.lines() {
            match l.split_once('\t') {
                Some((p, rest)) if p.eq_ignore_ascii_case(&op) => {
                    out += &format!("{np}\t{rest}\n");
                    changed = true;
                }
                _ => {
                    out += l;
                    out.push('\n');
                }
            }
        }
        if changed {
            let tmp = ef.with_extension("tmp");
            std::fs::write(&tmp, out)?;
            std::fs::rename(&tmp, &ef)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- a whole root re-rooted

/// One item of a re-rooted folder: its ident and thumbnail id, before and after.
struct Renamed {
    old_ident: String,
    new_ident: String,
    old_id: u64,
    new_id: u64,
}

/// Carries the other stores over for every folder re-rooted in library.db
/// (relocate::nest_root) and not finished yet. Safe to run again after a
/// stop part way. `progress`: (items done, items). Returns how many folders.
pub fn finish_root_moves(data_dir: &Path, progress: &mut dyn FnMut(usize, usize)) -> anyhow::Result<usize> {
    // (the start-up thread and a scan may both ask)
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let db = data_dir.join("library.db");
    if !db.exists() {
        return Ok(0);
    }
    let c = tv_core::db::open(&db)?;
    let moves = relocate::pending_moves(&c)?;
    for mv in &moves {
        carry_root(data_dir, &c, mv, progress)?;
        relocate::move_done(&c, mv.root)?;
    }
    Ok(moves.len())
}

fn carry_root(data_dir: &Path, c: &Connection, mv: &RootMove, progress: &mut dyn FnMut(usize, usize)) -> anyhow::Result<()> {
    let volume: String = c.query_row("SELECT volume FROM roots WHERE id=?1", [mv.root], |r| r.get(0))?;
    let slash = format!("{}/", mv.prefix);
    let rows: Vec<(String, i64, i64)> = c
        .prepare("SELECT rel_path, size, mtime FROM media WHERE root_id=?1 AND substr(rel_path, 1, ?2) = ?3")?
        .query_map(params![mv.root, slash.chars().count() as i64, slash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let items: Vec<Renamed> = rows
        .iter()
        .map(|(rel, size, mtime)| {
            let old_ident = format!("{}|{}", mv.old_volume, &rel[slash.len()..]);
            let new_ident = format!("{volume}|{rel}");
            // (the path only tells a video by its extension)
            let old_id = ThumbKey::new(&old_ident, rel, *size as u64, *mtime).id();
            let new_id = ThumbKey::new(&new_ident, rel, *size as u64, *mtime).id();
            Renamed { old_ident, new_ident, old_id, new_id }
        })
        .collect();
    let idents: HashMap<&str, &str> = items.iter().map(|i| (i.old_ident.as_str(), i.new_ident.as_str())).collect();
    // idents that another folder's files have too
    let shared: HashSet<String> = c
        .prepare("SELECT r.volume, m.rel_path FROM media m JOIN roots r ON r.id = m.root_id WHERE m.root_id<>?1")?
        .query_map([mv.root], |r| Ok(format!("{}|{}", r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<HashSet<_>, _>>()?
        .into_iter()
        .filter(|i| idents.contains_key(i.as_str()))
        .collect();
    progress(0, items.len());

    carry_ai(data_dir, c, &items, &idents, &shared)?;

    if let Some(mut t) = open_existing(&data_dir.join("thumbs.db"))? {
        let (keyed, _) = columns(&t)?;
        if keyed.iter().any(|t| t == "thumbs") {
            // the database is big: in pieces, so its log stays small
            for (n, chunk) in items.chunks(2000).enumerate() {
                let tx = t.transaction()?;
                {
                    let mut st = tx.prepare("UPDATE OR REPLACE thumbs SET key=?1 WHERE key=?2")?;
                    for i in chunk {
                        st.execute(params![i.new_id as i64, i.old_id as i64])?;
                    }
                }
                tx.commit()?;
                progress(n * 2000 + chunk.len(), items.len());
            }
        }
    }

    // people.json: covers are idents
    let pj = data_dir.join("people.json");
    if let Ok(bytes) = std::fs::read(&pj) {
        if let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if walk_all(&mut v, &idents) {
                let tmp = pj.with_extension("json.tmp");
                std::fs::write(&tmp, serde_json::to_vec_pretty(&v)?)?;
                std::fs::rename(&tmp, &pj)?;
            }
        }
    }

    // (edits.tsv and the edit thumbnails go by the file's full path, which is the same)
    for name in ["media-facts.tsv", "video-lengths.tsv"] {
        carry_lines(&data_dir.join(name), &idents, &shared)?;
    }
    progress(items.len(), items.len());
    Ok(())
}

/// ai.db's part, in one transaction. `c` is library.db.
fn carry_ai(data_dir: &Path, c: &Connection, items: &[Renamed], idents: &HashMap<&str, &str>, shared: &HashSet<String>) -> anyhow::Result<()> {
    let Some(mut ai) = open_existing(&data_dir.join("ai.db"))? else { return Ok(()) };
    let (keyed, media) = columns(&ai)?;
    let has_faces = keyed.iter().any(|t| t == "faces") && media.iter().any(|t| t == "faces");
    // every thumbnail id the library has now
    let live: HashSet<i64> = if has_faces {
        let mut st = c.prepare("SELECT r.volume, m.rel_path, m.size, m.mtime FROM media m JOIN roots r ON r.id = m.root_id")?;
        let ids = st
            .query_map([], |r| {
                let (volume, rel): (String, String) = (r.get(0)?, r.get(1)?);
                let (size, mtime): (i64, i64) = (r.get(2)?, r.get(3)?);
                Ok(ThumbKey::new(&format!("{volume}|{rel}"), &rel, size as u64, mtime).id() as i64)
            })?
            .collect::<Result<_, _>>()?;
        ids
    } else {
        HashSet::new()
    };
    let tx = ai.transaction()?;
    for t in &keyed {
        // (faces say whose they are too: by the key, so that another folder's
        // faces with the same ident stay)
        let faces = has_faces && t == "faces";
        let sql = if faces { "UPDATE faces SET key=?1, media=?3 WHERE key=?2".to_string() } else { format!("UPDATE OR REPLACE \"{t}\" SET key=?1 WHERE key=?2") };
        let mut st = tx.prepare(&sql)?;
        for i in items {
            if faces {
                st.execute(params![i.new_id as i64, i.old_id as i64, i.new_ident])?;
            } else {
                st.execute(params![i.new_id as i64, i.old_id as i64])?;
            }
        }
    }
    for t in &media {
        let faces = has_faces && t == "faces";
        let key = if faces { "key" } else { "0" };
        let found: Vec<(i64, i64, String)> = tx
            .prepare(&format!("SELECT rowid, {key}, media FROM \"{t}\""))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        let mut st = tx.prepare(&format!("UPDATE \"{t}\" SET media=?1 WHERE rowid=?2"))?;
        for (row, key, old) in found {
            let Some(new) = idents.get(old.as_str()) else { continue };
            // a face left under an earlier key of its file: ours only if no
            // other folder has that ident and no file has that key
            if faces && (shared.contains(&old) || live.contains(&key)) {
                continue;
            }
            st.execute(params![new, row])?;
        }
    }
    // hand-picked person covers, all at once
    let pins: Option<String> = tx.query_row("SELECT v FROM meta WHERE k='cover_faces'", [], |r| r.get(0)).ok();
    if let Some(p) = pins {
        let ids: HashMap<String, u64> = items.iter().map(|i| (i.old_id.to_string(), i.new_id)).collect();
        let np: String = p
            .lines()
            .map(|l| match l.split_once('\t').and_then(|(id, rest)| Some((ids.get(id)?, rest))) {
                Some((id, rest)) => format!("{id}\t{rest}\n"),
                None => format!("{l}\n"),
            })
            .collect();
        if np != p {
            tx.execute("UPDATE meta SET v=?1 WHERE k='cover_faces'", [np])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Every string that is an old ident becomes the new one.
fn walk_all(v: &mut serde_json::Value, idents: &HashMap<&str, &str>) -> bool {
    match v {
        serde_json::Value::String(s) => match idents.get(s.as_str()) {
            Some(new) => {
                *s = new.to_string();
                true
            }
            None => false,
        },
        serde_json::Value::Array(a) => a.iter_mut().fold(false, |ch, x| walk_all(x, idents) | ch),
        serde_json::Value::Object(m) => m.values_mut().fold(false, |ch, x| walk_all(x, idents) | ch),
        _ => false,
    }
}

/// A file of "ident \t ..." lines. The old line stays when another folder has
/// that ident (and isn't copied again if the new one is there already).
fn carry_lines(file: &Path, idents: &HashMap<&str, &str>, shared: &HashSet<String>) -> anyhow::Result<()> {
    let Ok(text) = std::fs::read_to_string(file) else { return Ok(()) };
    let have: HashSet<&str> = text.lines().filter_map(|l| l.split_once('\t').map(|x| x.0)).collect();
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    for l in text.lines() {
        if let Some((ident, rest)) = l.split_once('\t') {
            if let Some(new) = idents.get(ident) {
                let keep = shared.contains(ident);
                if !(keep && have.contains(new)) {
                    out += &format!("{new}\t{rest}\n");
                    changed = true;
                }
                if !keep {
                    continue;
                }
            }
        }
        out += l;
        out.push('\n');
    }
    if changed {
        let tmp = file.with_extension("tmp");
        std::fs::write(&tmp, out)?;
        std::fs::rename(&tmp, file)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    pub(crate) fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tvb-rk-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// The tables of tv-ai's store.rs and ocr.rs, by hand (tv-ai pulls in ONNX).
    pub(crate) fn make_ai(data: &Path) -> Connection {
        let c = Connection::open(data.join("ai.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE clip (key INTEGER PRIMARY KEY, v BLOB NOT NULL);
             CREATE TABLE faces (id INTEGER PRIMARY KEY, key INTEGER NOT NULL, media TEXT NOT NULL, x REAL, y REAL, w REAL, h REAL,
               score REAL, v BLOB, taken INTEGER, name TEXT, guess TEXT, sim REAL, cluster INTEGER, seed INTEGER NOT NULL DEFAULT 0, rejected TEXT, crop BLOB);
             CREATE TABLE face_done (key INTEGER PRIMARY KEY, n INTEGER NOT NULL);
             CREATE TABLE face_seeded (key INTEGER PRIMARY KEY);
             CREATE TABLE ocr (key INTEGER PRIMARY KEY, text TEXT NOT NULL);
             CREATE TABLE auto_people (batch INTEGER NOT NULL, name TEXT NOT NULL, media TEXT NOT NULL);
             CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )
        .unwrap();
        c
    }

    fn count(c: &Connection, sql: &str) -> i64 {
        c.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn rekeys_every_store_and_is_idempotent() {
        let d = tmp("all");
        let m = Moved { old_ident: "{v1}|Photos from 2026/a.jpg".into(), new_ident: "{v2}|Photos from 2026/a.jpg".into(), size: 10, mtime: 1_700_000_000 };
        let (op, np) = (PathBuf::from("C:\\stage\\Photos from 2026\\a.jpg"), PathBuf::from("E:\\Backup\\Photos from 2026\\a.jpg"));
        let old = ThumbKey::new(&m.old_ident, &op, 10, m.mtime).id();
        let new = ThumbKey::new(&m.new_ident, &np, 10, m.mtime).id();
        assert_ne!(old, new);

        let c = make_ai(&d);
        c.execute("INSERT INTO clip VALUES (?1, x'01')", [old as i64]).unwrap();
        c.execute("INSERT INTO clip VALUES (?1, x'02')", [new as i64]).unwrap(); // stale row at the new key is replaced
        c.execute("INSERT INTO faces(key, media, taken) VALUES (?1, ?2, 5)", params![old as i64, m.old_ident]).unwrap();
        c.execute("INSERT INTO face_done VALUES (?1, 1)", [old as i64]).unwrap();
        c.execute("INSERT INTO face_seeded VALUES (?1)", [old as i64]).unwrap();
        c.execute("INSERT INTO ocr VALUES (?1, 'hi')", [old as i64]).unwrap();
        c.execute("INSERT INTO auto_people VALUES (1, 'Ann', ?1)", [&m.old_ident]).unwrap();
        c.execute("INSERT INTO meta VALUES ('cover_faces', ?1)", [format!("{old}\tAnn\t0.1,0.1,0.2,0.2\n99\tBob\t0,0,1,1\n")]).unwrap();
        drop(c);

        let t = Connection::open(d.join("thumbs.db")).unwrap();
        t.execute_batch("CREATE TABLE thumbs (key INTEGER PRIMARY KEY, w INTEGER NOT NULL, h INTEGER NOT NULL, data BLOB, err TEXT, used INTEGER NOT NULL)").unwrap();
        t.execute("INSERT INTO thumbs VALUES (?1, 1, 1, x'ff', NULL, 1)", [old as i64]).unwrap();
        drop(t);

        std::fs::write(d.join("people.json"), format!("{{\"covers\": {{\"Ann\": \"{}\", \"Bob\": \"x|y\"}}, \"hidden\": []}}", m.old_ident)).unwrap();
        std::fs::write(d.join("edits.tsv"), format!("{}\t0\t1\t0\t0\t0\t1\t1\t0\t\t\nD:\\other.jpg\t0\t0\t0\t0\t0\t1\t1\t0\t\t\n", op.display())).unwrap();

        for _ in 0..2 {
            rekey(&d, &m, &op, &np).unwrap();
            let c = Connection::open(d.join("ai.db")).unwrap();
            assert_eq!(count(&c, &format!("SELECT COUNT(*) FROM clip WHERE key={}", old as i64)), 0);
            assert_eq!(count(&c, "SELECT COUNT(*) FROM clip"), 1);
            let v: Vec<u8> = c.query_row(&format!("SELECT v FROM clip WHERE key={}", new as i64), [], |r| r.get(0)).unwrap();
            assert_eq!(v, vec![1u8]);
            for t in ["faces", "face_done", "face_seeded", "ocr"] {
                assert_eq!(count(&c, &format!("SELECT COUNT(*) FROM {t} WHERE key={}", new as i64)), 1, "{t}");
                assert_eq!(count(&c, &format!("SELECT COUNT(*) FROM {t} WHERE key={}", old as i64)), 0, "{t}");
            }
            let fm: String = c.query_row("SELECT media FROM faces", [], |r| r.get(0)).unwrap();
            assert_eq!(fm, m.new_ident);
            let am: String = c.query_row("SELECT media FROM auto_people", [], |r| r.get(0)).unwrap();
            assert_eq!(am, m.new_ident);
            let pins: String = c.query_row("SELECT v FROM meta WHERE k='cover_faces'", [], |r| r.get(0)).unwrap();
            assert_eq!(pins, format!("{new}\tAnn\t0.1,0.1,0.2,0.2\n99\tBob\t0,0,1,1\n"));
            let t = Connection::open(d.join("thumbs.db")).unwrap();
            assert_eq!(count(&t, &format!("SELECT COUNT(*) FROM thumbs WHERE key={}", new as i64)), 1);
            assert_eq!(count(&t, &format!("SELECT COUNT(*) FROM thumbs WHERE key={}", old as i64)), 0);
            let pj: serde_json::Value = serde_json::from_slice(&std::fs::read(d.join("people.json")).unwrap()).unwrap();
            assert_eq!(pj["covers"]["Ann"], m.new_ident.as_str());
            assert_eq!(pj["covers"]["Bob"], "x|y");
            let e = std::fs::read_to_string(d.join("edits.tsv")).unwrap();
            assert!(e.starts_with(&np.display().to_string()) && e.contains("D:\\other.jpg"), "{e}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rekeys_by_id_and_sets_a_face_date() {
        let d = tmp("ids");
        rekey_ids(&d, 1, 2).unwrap();
        set_face_taken(&d, 2, 9).unwrap();
        assert!(!d.join("ai.db").exists() && !d.join("thumbs.db").exists());
        let c = make_ai(&d);
        let (old, new) = (u64::MAX - 1, 7u64); // ids use all 64 bits
        c.execute("INSERT INTO faces(key, media, taken) VALUES (?1, 'v|a.jpg', 5)", [old as i64]).unwrap();
        c.execute("INSERT INTO meta VALUES ('cover_faces', ?1)", [format!("{old}\tAnn\t0,0,1,1\n")]).unwrap();
        drop(c);
        let t = Connection::open(d.join("thumbs.db")).unwrap();
        t.execute_batch("CREATE TABLE thumbs (key INTEGER PRIMARY KEY, data BLOB); ").unwrap();
        t.execute("INSERT INTO thumbs VALUES (?1, x'ff')", [old as i64]).unwrap();
        drop(t);
        for _ in 0..2 {
            rekey_ids(&d, old, new).unwrap();
            set_face_taken(&d, new, 99).unwrap();
            let c = Connection::open(d.join("ai.db")).unwrap();
            let f: (i64, String, i64) = c.query_row("SELECT key, media, taken FROM faces", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
            assert_eq!(f, (7, "v|a.jpg".to_string(), 99));
            let pins: String = c.query_row("SELECT v FROM meta WHERE k='cover_faces'", [], |r| r.get(0)).unwrap();
            assert_eq!(pins, "7\tAnn\t0,0,1,1\n");
            let t = Connection::open(d.join("thumbs.db")).unwrap();
            assert_eq!(count(&t, "SELECT COUNT(*) FROM thumbs WHERE key = 7"), 1);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_files_are_fine() {
        let d = tmp("none");
        let m = Moved { old_ident: "a|b".into(), new_ident: "c|b".into(), size: 1, mtime: 2 };
        rekey(&d, &m, Path::new("C:\\a\\b.jpg"), Path::new("D:\\a\\b.jpg")).unwrap();
        assert!(!d.join("ai.db").exists() && !d.join("thumbs.db").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}

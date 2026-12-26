//! Move a library row to another root and path in place, so its id (and with
//! it people, tags, the Trash entry and health choices) survives.

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::path::{Path, PathBuf};

/// What changed identity: the old and new `"{volume}|{rel_path}"`, and the
/// file's size and mtime (thumbnail and AI keys are made from them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub old_ident: String,
    pub new_ident: String,
    pub size: i64,
    pub mtime: i64,
}

fn mtime_of(md: &std::fs::Metadata) -> Option<i64> {
    md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64)
}

/// Move the library row of file `from` to `<to_root>/<to_rel>` (`/` separators).
/// None when `from` is not in the library. One transaction.
pub fn relocate(c: &mut Connection, from: &Path, to_root: &Path, to_rel: &str) -> anyhow::Result<Option<Moved>> {
    let tx = c.transaction()?;
    let mut found = None;
    for (root, rel) in crate::db::locate_path(&tx, from)? {
        let row: Option<(i64, i64, i64, String)> = tx
            .query_row("SELECT id, size, mtime, rel_path FROM media WHERE root_id=?1 AND rel_path=?2 COLLATE NOCASE", params![root, rel], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        if let Some((id, size, mtime, stored)) = row {
            found = Some((root, stored, id, size, mtime));
            break;
        }
    }
    let Some((old_root, old_rel, id, size, row_mtime)) = found else { return Ok(None) };

    let new_root = crate::scan::upsert_root(&tx, to_root)?;
    let old_vol: String = tx.query_row("SELECT volume FROM roots WHERE id=?1", [old_root], |r| r.get(0))?;
    let new_vol: String = tx.query_row("SELECT volume FROM roots WHERE id=?1", [new_root], |r| r.get(0))?;
    let old_ident = format!("{old_vol}|{old_rel}");
    let new_ident = format!("{new_vol}|{to_rel}");

    let dest = to_root.join(to_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    let mtime = std::fs::metadata(&dest).ok().and_then(|m| mtime_of(&m)).unwrap_or(row_mtime);
    let same = old_root == new_root && old_rel.eq_ignore_ascii_case(to_rel);

    if !same {
        // a row already at the destination (scanned before the move) has no data of its own
        tx.execute("DELETE FROM media WHERE root_id=?1 AND rel_path=?2 COLLATE NOCASE AND id<>?3", params![new_root, to_rel, id])?;
        tx.execute("DELETE FROM binned WHERE root_id=?1 AND rel_path=?2", params![new_root, to_rel])?;
        tx.execute("DELETE FROM derived WHERE root_id=?1 AND rel_path=?2", params![new_root, to_rel])?;
        tx.execute("DELETE FROM user_meta WHERE root_id=?1 AND rel_path=?2", params![new_root, to_rel])?;
    }
    tx.execute("UPDATE user_meta SET root_id=?1, rel_path=?2 WHERE root_id=?3 AND rel_path=?4", params![new_root, to_rel, old_root, old_rel])?;
    tx.execute("UPDATE media SET root_id=?1, rel_path=?2, mtime=?3 WHERE id=?4", params![new_root, to_rel, mtime, id])?;
    tx.execute("UPDATE binned SET root_id=?1, rel_path=?2 WHERE root_id=?3 AND rel_path=?4", params![new_root, to_rel, old_root, old_rel])?;
    tx.execute("UPDATE derived SET root_id=?1, rel_path=?2 WHERE root_id=?3 AND rel_path=?4", params![new_root, to_rel, old_root, old_rel])?;
    // derived rows name their original within one root: follow it when the root is the same.
    // When the original moves to another root, the row stays as it is (what it took is already applied).
    if old_root == new_root {
        tx.execute("UPDATE derived SET src_rel=?1 WHERE root_id=?2 AND src_rel=?3", params![to_rel, old_root, old_rel])?;
    }
    if old_ident != new_ident {
        tx.execute("UPDATE OR REPLACE health_kept SET key=?1 WHERE key=?2", params![new_ident, old_ident])?;
    }
    tx.commit()?;
    Ok(Some(Moved { old_ident, new_ident, size, mtime }))
}

// ---------------------------------------------------------------- a root picked further up

/// A re-rooted folder whose other stores still have to follow (see
/// `nest_root`): the root, where it was, and what went in front of its paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootMove {
    pub root: i64,
    pub old_volume: String,
    pub old_path: String,
    pub prefix: String,
}

pub fn pending_moves(c: &Connection) -> anyhow::Result<Vec<RootMove>> {
    let moves = c
        .prepare("SELECT root_id, old_volume, old_path, prefix FROM root_moves ORDER BY root_id")?
        .query_map([], |r| Ok(RootMove { root: r.get(0)?, old_volume: r.get(1)?, old_path: r.get(2)?, prefix: r.get(3)? }))?
        .collect::<Result<_, _>>()?;
    Ok(moves)
}

pub fn move_done(c: &Connection, root: i64) -> anyhow::Result<()> {
    c.execute("DELETE FROM root_moves WHERE root_id=?1", [root])?;
    Ok(())
}

/// A dedupe key that names a file of root `id` (`made:{root}:{path}`,
/// `{key}#{root}:{path}`) with `low` (the new folders, lower case) before the path.
fn nest_key(key: &str, id: i64, low: &str) -> String {
    let own = format!("#{id}:");
    let mut s = key.replace(&own, &format!("{own}{low}/"));
    let made = format!("made:{id}:");
    if let Some(rest) = s.strip_prefix(&made) {
        s = format!("{made}{low}/{rest}");
    }
    s
}

/// Root `id` becomes `new_root`, a folder above it: every path of it gets
/// `prefix/` (`/` separators) in front, so its rows stay the same items. One
/// transaction. ai.db and the rest follow through `root_moves`.
pub fn nest_root(c: &mut Connection, id: i64, new_root: &Path, prefix: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!prefix.is_empty(), "no folder to put in front");
    let v = crate::volume::resolve(new_root)?;
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let pending: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM root_moves WHERE root_id=?1)", [id], |r| r.get(0))?;
    anyhow::ensure!(!pending, "the last move of this folder isn't finished");
    let (old_vol, old_path): (String, String) = tx.query_row("SELECT volume, last_path FROM roots WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    tx.execute("INSERT INTO root_moves(root_id, old_volume, old_path, prefix) VALUES (?1, ?2, ?3, ?4)", params![id, old_vol, old_path, prefix])?;
    tx.execute("UPDATE roots SET volume=?1, rel=?2, last_path=?3 WHERE id=?4", params![v.volume, v.rel, new_root.to_string_lossy(), id])?;
    let slash = format!("{prefix}/");

    // health choices, by ident (before the paths change: they say which are ours)
    let head = format!("{old_vol}|");
    let kept: Vec<String> = tx
        .prepare("SELECT DISTINCT key FROM health_kept WHERE substr(key, 1, ?1) = ?2")?
        .query_map(params![head.chars().count() as i64, head], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut renamed = Vec::new();
    for key in kept {
        let rel = &key[head.len()..];
        let ours: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM media WHERE root_id=?1 AND rel_path=?2)", params![id, rel], |r| r.get(0))?;
        if !ours {
            continue;
        }
        // another folder's file of the same name keeps the old key too
        let shared: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM media m JOIN roots r ON r.id = m.root_id WHERE r.volume=?1 AND m.root_id<>?2 AND m.rel_path=?3)",
            params![old_vol, id, rel],
            |r| r.get(0),
        )?;
        let new = format!("{}|{slash}{rel}", v.volume);
        renamed.push((key, new, shared));
    }
    for (old, new, shared) in renamed.iter().filter(|r| r.0 != r.1) {
        tx.execute("INSERT OR IGNORE INTO health_kept(kind, key) SELECT kind, ?2 FROM health_kept WHERE key=?1", params![old, new])?;
        if !shared {
            tx.execute("DELETE FROM health_kept WHERE key=?1", [old])?;
        }
    }

    // keys that name a file of this root, wherever they are kept (lower case
    // as SQL's lower() does it: ASCII only)
    let low = prefix.to_ascii_lowercase();
    let (made, own) = (format!("made:{id}:"), format!("#{id}:"));
    let keys: Vec<String> = tx
        .prepare(
            "SELECT dedupe_key FROM media WHERE substr(dedupe_key, 1, length(?1)) = ?1 OR instr(dedupe_key, ?2) > 0
             UNION SELECT media_key FROM locked WHERE substr(media_key, 1, length(?1)) = ?1 OR instr(media_key, ?2) > 0
             UNION SELECT media_key FROM people_edits WHERE substr(media_key, 1, length(?1)) = ?1 OR instr(media_key, ?2) > 0",
        )?
        .query_map([&made, &own], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for old in keys {
        let new = nest_key(&old, id, &low);
        tx.prepare_cached("UPDATE media SET dedupe_key=?2 WHERE dedupe_key=?1")?.execute([&old, &new])?;
        tx.prepare_cached("UPDATE OR REPLACE locked SET media_key=?2 WHERE media_key=?1")?.execute([&old, &new])?;
        tx.prepare_cached("UPDATE OR REPLACE people_edits SET media_key=?2 WHERE media_key=?1")?.execute([&old, &new])?;
    }

    // the paths (a NULL json_path stays NULL)
    for sql in [
        "UPDATE media SET rel_path = ?2 || rel_path, json_path = ?2 || json_path WHERE root_id=?1",
        "UPDATE binned SET rel_path = ?2 || rel_path WHERE root_id=?1",
        "UPDATE derived SET rel_path = ?2 || rel_path, src_rel = ?2 || src_rel WHERE root_id=?1",
        "UPDATE user_meta SET rel_path = ?2 || rel_path WHERE root_id=?1",
    ] {
        tx.execute(sql, params![id, slash])?;
    }
    tx.commit()?;
    Ok(())
}

/// Where a folder's new location puts its root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveTo {
    pub root: PathBuf,
    /// Some: `root` is above the old one, and its paths get this in front.
    pub prefix: Option<String>,
}

/// The folders of a volume-relative (or absolute) path.
fn parts(rel: &str) -> Vec<&str> {
    rel.split(['\\', '/']).filter(|s| !s.is_empty()).collect()
}

/// Whether `a` is `b` or a folder above it (Windows: any case).
fn above(a: &[&str], b: &[&str]) -> bool {
    a.len() <= b.len() && a.iter().zip(b).all(|(x, y)| x.to_lowercase() == y.to_lowercase())
}

/// The folders `down` under `top` as they are spelled on disk, which is how a
/// scan writes them. Fails where a scan from `top` would not reach them.
fn walked(top: &Path, down: &[&str]) -> anyhow::Result<String> {
    let mut at = top.to_path_buf();
    let mut out: Vec<String> = Vec::new();
    for want in down {
        anyhow::ensure!(!crate::scan::is_export(&at), "{} is a Takeout folder: its other folders aren't read", at.display());
        let found = std::fs::read_dir(&at)?.flatten().find(|e| e.file_name().to_string_lossy().to_lowercase() == want.to_lowercase());
        let Some(e) = found else { anyhow::bail!("{} can't be opened", at.join(want).display()) };
        let name = e.file_name().to_string_lossy().into_owned();
        // (a link, or a hidden or system folder)
        let skipped = !e.file_type().is_ok_and(|t| t.is_dir()) || name.starts_with('.') || name.starts_with('$');
        anyhow::ensure!(!skipped, "{} isn't read from a folder above it", e.path().display());
        at.push(&name);
        out.push(name);
    }
    Ok(out.join("/"))
}

/// What picking `p` as the new location of root `id` means.
pub fn plan_move(c: &Connection, id: i64, p: &Path) -> anyhow::Result<MoveTo> {
    anyhow::ensure!(p.is_dir(), "{} can't be opened", p.display());
    let (old_vol, old_rel): (String, String) = c.query_row("SELECT volume, rel FROM roots WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let all: Vec<String> = c.prepare("SELECT rel_path FROM media WHERE root_id=?1 ORDER BY rel_path")?.query_map([id], |r| r.get(0))?.collect::<Result<_, _>>()?;
    // up to 200, spread over the whole folder
    let sample: Vec<&String> = all.iter().step_by(all.len().div_ceil(200).max(1)).collect();
    let found = |base: &Path| sample.iter().any(|r| base.join(r).is_file());

    let v = crate::volume::resolve(p)?;
    let (old, picked) = (parts(&old_rel), parts(&v.rel));
    let mut to = None;
    if !sample.is_empty() && v.volume.eq_ignore_ascii_case(&old_vol) && picked.len() < old.len() && above(&picked, &old) {
        let down = &old[picked.len()..];
        let prefix = down.join("/");
        if found(&p.join(&prefix)) {
            to = Some(MoveTo { root: p.to_path_buf(), prefix: Some(walked(p, down)?) });
        }
    }
    let to = match to {
        Some(to) => to,
        None if found(p) => MoveTo { root: p.to_path_buf(), prefix: None },
        None => {
            let t = crate::scan::takeout_root(p);
            if sample.is_empty() {
                MoveTo { root: t.unwrap_or_else(|| p.to_path_buf()), prefix: None }
            } else {
                match t.filter(|t| found(t)) {
                    Some(t) => MoveTo { root: t, prefix: None },
                    None => anyhow::bail!("none of this folder's photos are in {}. To use a different folder, add it instead", p.display()),
                }
            }
        }
    };

    let new = crate::volume::resolve(&to.root)?;
    let new_parts = parts(&new.rel);
    let moves = !(new.volume.eq_ignore_ascii_case(&old_vol) && new_parts.len() == old.len() && above(&new_parts, &old));
    let others: Vec<(String, String, String)> = c
        .prepare("SELECT volume, rel, last_path FROM roots WHERE id<>?1")?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    for (vol, rel, last) in others {
        if !vol.eq_ignore_ascii_case(&new.volume) {
            continue;
        }
        let other = parts(&rel);
        let (holds, inside) = (above(&new_parts, &other), above(&other, &new_parts));
        let at = to.root.display();
        anyhow::ensure!(!(holds && inside), "{at} is already in the library");
        anyhow::ensure!(!(moves && holds), "{at} also holds {last}, which is already in the library");
        anyhow::ensure!(!(moves && inside), "{at} is inside {last}, which is already in the library");
    }
    Ok(to)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("tvc-reloc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn add(c: &Connection, root: i64, rel: &str, mtime: i64) -> i64 {
        c.execute(
            "INSERT INTO media(root_id, rel_path, size, mtime, is_video, match_kind, taken, taken_src, dedupe_key, seen_gen)
             VALUES (?1, ?2, 10, ?3, 0, 'none', 5, 'mtime', ?4, 1)",
            params![root, rel, mtime, format!("k:{rel}")],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    #[test]
    fn moves_row_and_related_tables() {
        let base = tmp("a");
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(a.join("Photos from 2026")).unwrap();
        std::fs::create_dir_all(b.join("Photos from 2026")).unwrap();
        let mut c = crate::db::open(&base.join("library.db")).unwrap();
        let ra = crate::scan::upsert_root(&c, &a).unwrap();
        let rb = crate::scan::upsert_root(&c, &b).unwrap();
        let id = add(&c, ra, "Photos from 2026/x.jpg", 100);
        let other = add(&c, ra, "Photos from 2026/y.jpg", 100);
        let clash = add(&c, rb, "Photos from 2026/x.jpg", 50);
        c.execute("INSERT INTO people(id, name) VALUES (1, 'Ann')", []).unwrap();
        c.execute("INSERT INTO media_people VALUES (?1, 1)", [id]).unwrap();
        c.execute("INSERT INTO media_people VALUES (?1, 1)", [clash]).unwrap();
        c.execute("INSERT INTO binned VALUES (?1, 'Photos from 2026/x.jpg', 7)", [ra]).unwrap();
        c.execute("INSERT INTO derived VALUES (?1, 'Photos from 2026/y.jpg', 'Photos from 2026/x.jpg', 3)", [ra]).unwrap();
        let (va, vb): (String, String) = (
            c.query_row("SELECT volume FROM roots WHERE id=?1", [ra], |r| r.get(0)).unwrap(),
            c.query_row("SELECT volume FROM roots WHERE id=?1", [rb], |r| r.get(0)).unwrap(),
        );
        c.execute("INSERT INTO health_kept VALUES ('k', ?1)", [format!("{va}|Photos from 2026/x.jpg")]).unwrap();

        // the destination file exists: its mtime wins
        let dst = b.join("Photos from 2026").join("x.jpg");
        std::fs::write(&dst, b"0123456789").unwrap();
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options().write(true).open(&dst).unwrap().set_modified(t).unwrap();

        let m = relocate(&mut c, &a.join("Photos from 2026").join("x.jpg"), &b, "Photos from 2026/x.jpg").unwrap().unwrap();
        assert_eq!(m.old_ident, format!("{va}|Photos from 2026/x.jpg"));
        assert_eq!(m.new_ident, format!("{vb}|Photos from 2026/x.jpg"));
        assert_eq!((m.size, m.mtime), (10, 1_700_000_000));

        let (root, rel, mt): (i64, String, i64) = c.query_row("SELECT root_id, rel_path, mtime FROM media WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        assert_eq!((root, rel.as_str(), mt), (rb, "Photos from 2026/x.jpg", 1_700_000_000));
        let n: i64 = c.query_row("SELECT COUNT(*) FROM media WHERE id=?1", [clash], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        let mp: i64 = c.query_row("SELECT COUNT(*) FROM media_people WHERE media_id=?1", [id], |r| r.get(0)).unwrap();
        assert_eq!(mp, 1);
        let mp: i64 = c.query_row("SELECT COUNT(*) FROM media_people", [], |r| r.get(0)).unwrap();
        assert_eq!(mp, 1);
        let br: i64 = c.query_row("SELECT root_id FROM binned WHERE rel_path='Photos from 2026/x.jpg'", [], |r| r.get(0)).unwrap();
        assert_eq!(br, rb);
        let hk: String = c.query_row("SELECT key FROM health_kept", [], |r| r.get(0)).unwrap();
        assert_eq!(hk, m.new_ident);
        // the other file is untouched; its derived row stays (the original left the root)
        let (oroot,): (i64,) = c.query_row("SELECT root_id FROM media WHERE id=?1", [other], |r| Ok((r.get(0)?,))).unwrap();
        assert_eq!(oroot, ra);
        let dr: i64 = c.query_row("SELECT root_id FROM derived", [], |r| r.get(0)).unwrap();
        assert_eq!(dr, ra);

        // not in the library
        assert!(relocate(&mut c, &a.join("nope.jpg"), &b, "Photos from 2026/nope.jpg").unwrap().is_none());
        drop(c);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn same_root_follows_derived_source() {
        let base = tmp("b");
        let a = base.join("a");
        std::fs::create_dir_all(&a).unwrap();
        let mut c = crate::db::open(&base.join("library.db")).unwrap();
        let ra = crate::scan::upsert_root(&c, &a).unwrap();
        add(&c, ra, "Photos from 2026/x.jpg", 100);
        add(&c, ra, "Photos from 2026/y.jpg", 100);
        c.execute("INSERT INTO derived VALUES (?1, 'Photos from 2026/y.jpg', 'Photos from 2026/x.jpg', 3)", [ra]).unwrap();
        let m = relocate(&mut c, &a.join("Photos from 2026").join("x.jpg"), &a, "Photos from 2026/x (2).jpg").unwrap().unwrap();
        assert_eq!(m.mtime, 100);
        let s: String = c.query_row("SELECT src_rel FROM derived", [], |r| r.get(0)).unwrap();
        assert_eq!(s, "Photos from 2026/x (2).jpg");
        drop(c);
        let _ = std::fs::remove_dir_all(&base);
    }
}

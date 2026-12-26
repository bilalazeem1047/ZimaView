//! Library database. Lives on the internal SSD; the Takeout folder is only read.

pub use crate::user_meta::{apply_user_meta, clock, edit_begin, edit_restore, edit_snapshot, edit_targets, file_stat, meta_edited, pin_others, Clock, EditRow, Target};
use crate::user_meta::atomic;
pub use rusqlite::Connection;
use std::path::{Path, PathBuf};

/// App data (library.db, thumbs.db, map\) lives in a `data` folder beside the exe, so it works
/// however the app is started and moves with it. `ZIMAVIEW_DATA` (or the older `MYPHOTOS_DATA`) overrides the location.
pub fn default_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("ZIMAVIEW_DATA").or_else(|| std::env::var_os("MYPHOTOS_DATA")) {
        return PathBuf::from(d);
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("data")))
        .unwrap_or_else(|| PathBuf::from("data"))
}

/// A reader of library.db for the views (Gallery, People, Map). Opened
/// read-write but query-only: a pure read-only open of a WAL database fails
/// with "unable to open database file" whenever the WAL needs recovering or
/// its -shm can't be set up that way, which a normal open handles. Falls
/// back to read-only (e.g. a read-only folder). The error names the path.
pub fn open_reader(path: &Path) -> anyhow::Result<Connection> {
    use rusqlite::OpenFlags;
    let rw = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let c = match Connection::open_with_flags(path, rw) {
        Ok(c) => {
            // a library from before folders could be hidden: every list asks
            // for that table, so a reader makes it too (a no-op once there)
            c.busy_timeout(std::time::Duration::from_secs(5))?;
            let _ = c.execute_batch(HIDDEN_TABLE);
            c.execute_batch("PRAGMA query_only = 1;")?;
            c
        }
        Err(e) => Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .map_err(|e2| anyhow::anyhow!("{e2} ({}; read-write: {e})", path.display()))?,
    };
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(c)
}

/// Library folders the user hid: their items are filtered out of every list
/// (a view only: nothing kept about them is touched).
const HIDDEN_TABLE: &str = "CREATE TABLE IF NOT EXISTS hidden_roots (root_id INTEGER PRIMARY KEY)";

/// SQL over `media` as `m`: its folder isn't hidden.
pub fn shown(m: &str) -> String {
    format!("{m}.root_id NOT IN (SELECT root_id FROM hidden_roots)")
}

/// Hide a library folder's items from the app, or show them again.
pub fn set_root_hidden(c: &Connection, id: i64, on: bool) -> anyhow::Result<()> {
    if on {
        c.execute("INSERT OR IGNORE INTO hidden_roots(root_id) VALUES (?1)", [id])?;
    } else {
        c.execute("DELETE FROM hidden_roots WHERE root_id = ?1", [id])?;
    }
    Ok(())
}

pub fn open(path: &Path) -> anyhow::Result<Connection> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let c = Connection::open(path)?;
    // another writer (a folder rescan, a background save) may hold the
    // database for a while: wait for it rather than failing at once
    c.busy_timeout(std::time::Duration::from_secs(30))?;
    c.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        CREATE TABLE IF NOT EXISTS roots (
            id        INTEGER PRIMARY KEY,
            volume    TEXT NOT NULL,
            rel       TEXT NOT NULL,
            last_path TEXT NOT NULL,
            UNIQUE(volume, rel)
        );
        CREATE TABLE IF NOT EXISTS media (
            id          INTEGER PRIMARY KEY,
            root_id     INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
            rel_path    TEXT NOT NULL,
            size        INTEGER NOT NULL,
            mtime       INTEGER NOT NULL,
            is_video    INTEGER NOT NULL,
            json_path   TEXT,
            json_mtime  INTEGER,
            match_kind  TEXT NOT NULL,
            taken       INTEGER NOT NULL,      -- unix s UTC; falls back to mtime
            taken_src   TEXT NOT NULL,         -- json | exif | mtime
            lat REAL, lon REAL, alt REAL,
            title TEXT, description TEXT,
            favorited INTEGER NOT NULL DEFAULT 0,
            archived  INTEGER NOT NULL DEFAULT 0,
            trashed   INTEGER NOT NULL DEFAULT 0,
            dedupe_key TEXT NOT NULL,          -- size:taken; refined by content hash later
            content_hash TEXT,
            seen_gen  INTEGER NOT NULL,
            UNIQUE(root_id, rel_path)
        );
        CREATE INDEX IF NOT EXISTS media_taken ON media(taken DESC);
        CREATE INDEX IF NOT EXISTS media_dedupe ON media(dedupe_key);
        CREATE INDEX IF NOT EXISTS media_geo ON media(lat, lon) WHERE lat IS NOT NULL;
        CREATE TABLE IF NOT EXISTS people (
            id   INTEGER PRIMARY KEY,
            name TEXT NOT NULL UNIQUE
        );
        CREATE TABLE IF NOT EXISTS media_people (
            media_id  INTEGER NOT NULL REFERENCES media(id) ON DELETE CASCADE,
            person_id INTEGER NOT NULL REFERENCES people(id) ON DELETE CASCADE,
            PRIMARY KEY(media_id, person_id)
        );
        CREATE INDEX IF NOT EXISTS media_people_person ON media_people(person_id);
        -- people added to / taken off photos in the app, by the photo's
        -- dedupe key and the person's name: a rescan (which rewrites
        -- media_people from the Takeout .json files) puts them back
        CREATE TABLE IF NOT EXISTS people_edits (
            media_key TEXT NOT NULL,
            name      TEXT NOT NULL,
            added     INTEGER NOT NULL,
            PRIMARY KEY(media_key, name)
        );
        -- the Locked Folder (by dedupe key): kept out of everything else.
        -- Takeout's own "Locked Folder" items, and ones locked in the app
        CREATE TABLE IF NOT EXISTS locked (
            media_key TEXT PRIMARY KEY
        );
        -- the app's Trash, by file (each copy on its own): kept out of
        -- everything else until restored or moved to the Recycle Bin
        CREATE TABLE IF NOT EXISTS binned (
            root_id  INTEGER NOT NULL,
            rel_path TEXT NOT NULL COLLATE NOCASE,
            at       INTEGER NOT NULL,
            PRIMARY KEY(root_id, rel_path)
        );
        -- files the app made from another (saved frames, duplicates): they
        -- take the original's date (plus `offset` seconds), place and people,
        -- and are never merged with it as copies of one item
        CREATE TABLE IF NOT EXISTS derived (
            root_id  INTEGER NOT NULL,
            rel_path TEXT NOT NULL COLLATE NOCASE,
            src_rel  TEXT NOT NULL COLLATE NOCASE,
            offset   INTEGER NOT NULL,
            PRIMARY KEY(root_id, rel_path)
        );
        -- Takeout health report items the user chose to keep (stop showing):
        -- kind (see health.rs) and the item ("{volume}|{rel_path}", or a
        -- .json file's path)
        CREATE TABLE IF NOT EXISTS health_kept (
            kind TEXT NOT NULL,
            key  TEXT NOT NULL,
            PRIMARY KEY(kind, key)
        );
        -- folders re-rooted one or more levels up (relocate::nest_root) whose
        -- other stores (ai.db, thumbs.db…) still have the old names
        CREATE TABLE IF NOT EXISTS root_moves (
            root_id    INTEGER PRIMARY KEY,
            old_volume TEXT NOT NULL,
            old_path   TEXT NOT NULL,
            prefix     TEXT NOT NULL
        );
        "#,
    )?;
    c.execute_batch(crate::user_meta::TABLES)?;
    c.execute_batch(HIDDEN_TABLE)?;
    // Columns added after the first release (see tz.rs):
    //   tz_offset_s  UTC offset where/when it was taken (local = taken + tz_offset_s)
    //   exif_local   EXIF DateTimeOriginal as written (camera clock read as UTC)
    //   exif_off     EXIF OffsetTimeOriginal, seconds, when the camera wrote one
    let cols: Vec<String> = c.prepare("PRAGMA table_info(media)")?.query_map([], |r| r.get(1))?.collect::<Result<_, _>>()?;
    //   live_of      on the video half of a Live Photo: the still's id (see pair_live)
    //   src_folder   the phone folder Google Photos uploaded it from (sidecar
    //                localFolderName); '' when the .json names none, NULL until read
    for (name, ty) in [("tz_offset_s", "INTEGER"), ("exif_local", "INTEGER"), ("exif_off", "INTEGER"), ("live_of", "INTEGER"), ("src_folder", "TEXT")] {
        if !cols.iter().any(|c| c == name) {
            c.execute_batch(&format!("ALTER TABLE media ADD COLUMN {name} {ty}"))?;
            if name == "live_of" {
                c.execute_batch("CREATE INDEX IF NOT EXISTS media_live ON media(live_of) WHERE live_of IS NOT NULL")?;
                pair_live(&c)?;
            }
        }
    }
    Ok(c)
}

/// Live Photos: Takeout exports the still (HEIC/JPG) and its motion part (a
/// short MP4/MOV) as two files with the same name in the same folder, taken
/// within a second or two of each other. The video gets `live_of` = the
/// still's id; the views hide it and play it from the still. Recomputed for
/// the whole library (a fraction of a second); returns the pairs found.
pub fn pair_live(c: &Connection) -> anyhow::Result<usize> {
    use std::collections::HashMap;
    struct Row {
        id: i64,
        video: bool,
        taken: i64,
        size: i64,
        ext: String,
    }
    let mut groups: HashMap<(i64, String), Vec<Row>> = HashMap::new();
    {
        let mut st = c.prepare("SELECT id, root_id, rel_path, is_video, taken, size FROM media WHERE trashed = 0")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let rel: String = r.get(2)?;
            let rel = rel.replace('\\', "/").to_lowercase();
            let (stem, ext) = match rel.rfind('.') {
                Some(i) if i > rel.rfind('/').map_or(0, |s| s + 1) => (rel[..i].to_string(), rel[i + 1..].to_string()),
                _ => (rel.clone(), String::new()),
            };
            groups.entry((r.get(1)?, stem)).or_default().push(Row { id: r.get(0)?, video: r.get(3)?, taken: r.get(4)?, size: r.get(5)?, ext });
        }
    }
    let mut pairs: Vec<(i64, i64)> = Vec::new();
    for g in groups.values() {
        if g.len() < 2 {
            continue;
        }
        for v in g.iter().filter(|r| r.video && r.size < 40 << 20) {
            // the closest still in time; a screenshot (.png) only if nothing else
            let best = g
                .iter()
                .filter(|r| !r.video && (r.taken - v.taken).abs() <= 3)
                .min_by_key(|r| ((r.ext == "png") as i64, (r.taken - v.taken).abs(), r.id));
            if let Some(s) = best {
                pairs.push((v.id, s.id));
            }
        }
    }
    let tx = c.unchecked_transaction()?;
    tx.execute("UPDATE media SET live_of = NULL WHERE live_of IS NOT NULL", [])?;
    {
        let mut st = tx.prepare("UPDATE media SET live_of = ?2 WHERE id = ?1")?;
        for (v, s) in &pairs {
            st.execute([v, s])?;
        }
    }
    tx.commit()?;
    Ok(pairs.len())
}

/// Lower-cased with `/` separators, for comparing Windows paths.
fn norm(s: &str) -> String {
    s.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

/// After the viewer rotates or deletes a file: refresh its row's size/mtime
/// (thumbnails are keyed on them) or drop the row if the file is gone.
/// Returns true if a library row matched.
/// `(root_id, rel_path)` candidates for a file under an indexed root.
fn locate(c: &Connection, path: &Path) -> anyhow::Result<Vec<(i64, String)>> {
    let roots: Vec<(i64, String)> = c
        .prepare("SELECT id, last_path FROM roots")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let full = path.to_string_lossy().replace('\\', "/");
    let lower = full.to_lowercase();
    Ok(roots
        .into_iter()
        .filter_map(|(id, last)| {
            let root = norm(&last) + "/";
            if !lower.starts_with(&root) {
                return None;
            }
            full.get(root.len()..).map(|r| (id, r.to_string()))
        })
        .collect())
}

/// `(root_id, rel_path)` candidates for a file under an indexed root (for relocate).
pub fn locate_path(c: &Connection, path: &Path) -> anyhow::Result<Vec<(i64, String)>> {
    locate(c, path)
}

/// `new` was made from `src` (a saved frame `offset` seconds in, or a
/// duplicate): remembered, and applied now if it is already scanned.
pub fn add_derived(c: &Connection, new: &Path, src: &Path, offset: i64) -> anyhow::Result<()> {
    let (Some((root, rel)), Some((sroot, srel))) = (locate(c, new)?.into_iter().next(), locate(c, src)?.into_iter().next()) else {
        return Ok(());
    };
    if root != sroot {
        return Ok(());
    }
    c.execute(
        "INSERT INTO derived(root_id, rel_path, src_rel, offset) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(root_id, rel_path) DO UPDATE SET src_rel=excluded.src_rel, offset=excluded.offset",
        rusqlite::params![root, rel, srel, offset],
    )?;
    atomic(c, |c| {
        apply_derived(c)?;
        // (also when the path held a made file before, so keeps its key)
        c.execute(
            "INSERT OR IGNORE INTO locked(media_key)
             SELECT m.dedupe_key FROM media m, media s JOIN locked l ON l.media_key = s.dedupe_key
             WHERE m.root_id = ?1 AND m.rel_path = ?2 AND s.root_id = ?1 AND s.rel_path = ?3",
            rusqlite::params![root, rel, srel],
        )?;
        Ok(())
    })
}

/// Made files: their original's date, place and people; their own key. One
/// made from a locked item is locked too (once, when it gets that key, so it
/// can be unlocked). What the owner set on the made file itself stays.
pub fn apply_derived(c: &Connection) -> anyhow::Result<()> {
    atomic(c, |c| {
        c.execute_batch(
            "INSERT OR IGNORE INTO locked(media_key)
                SELECT 'made:' || m.root_id || ':' || lower(m.rel_path) FROM derived d
                CROSS JOIN media m ON m.root_id = d.root_id AND m.rel_path = d.rel_path COLLATE BINARY
                CROSS JOIN media s ON s.root_id = d.root_id AND s.rel_path = d.src_rel COLLATE BINARY
                CROSS JOIN locked l ON l.media_key = s.dedupe_key
                WHERE m.dedupe_key NOT LIKE 'made:%';
             UPDATE media SET taken = s.taken + d.offset, taken_src = s.taken_src,
                -- the owner's own place decides the zone
                tz_offset_s = CASE WHEN EXISTS (SELECT 1 FROM user_meta u WHERE u.root_id = d.root_id AND u.rel_path = d.rel_path AND u.lat IS NOT NULL)
                    THEN media.tz_offset_s ELSE s.tz_offset_s END,
                exif_local = s.exif_local + d.offset, exif_off = s.exif_off, lat = s.lat, lon = s.lon, alt = s.alt,
                dedupe_key = 'made:' || media.root_id || ':' || lower(media.rel_path)
             FROM derived d CROSS JOIN media s ON s.root_id = d.root_id AND s.rel_path = d.src_rel COLLATE BINARY
             WHERE media.root_id = d.root_id AND media.rel_path = d.rel_path COLLATE BINARY;
             INSERT OR IGNORE INTO media_people(media_id, person_id)
                SELECT m.id, mp.person_id FROM derived d
                CROSS JOIN media m ON m.root_id = d.root_id AND m.rel_path = d.rel_path COLLATE BINARY
                CROSS JOIN media s ON s.root_id = d.root_id AND s.rel_path = d.src_rel COLLATE BINARY
                CROSS JOIN media_people mp ON mp.media_id = s.id;",
        )?;
        apply_user_meta(c)
    })
}

/// The library row id of a file, if it is in the library.
pub fn media_id(c: &Connection, path: &Path) -> anyhow::Result<Option<i64>> {
    use rusqlite::OptionalExtension;
    for (root, rel) in locate(c, path)? {
        let id = c
            .query_row("SELECT id FROM media WHERE root_id=?1 AND rel_path=?2 COLLATE NOCASE", rusqlite::params![root, rel], |r| r.get(0))
            .optional()?;
        if id.is_some() {
            return Ok(id);
        }
    }
    Ok(None)
}

/// Re-apply the app's people edits over what the scan wrote.
/// Lock (or unlock) items, by their files' key: every copy goes with them.
pub fn set_locked(c: &mut Connection, media_ids: &[i64], on: bool) -> anyhow::Result<()> {
    let tx = c.transaction()?;
    for id in media_ids {
        // (a Live Photo's video goes with its still)
        let keys: Vec<String> = tx.prepare("SELECT dedupe_key FROM media WHERE id=?1 OR live_of=?1")?.query_map([id], |r| r.get(0))?.collect::<Result<_, _>>()?;
        for key in keys {
            if on {
                tx.execute("INSERT OR IGNORE INTO locked(media_key) VALUES (?1)", [&key])?;
            } else {
                tx.execute("DELETE FROM locked WHERE media_key=?1", [&key])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// Move items into the app's Trash, or back out of it.
pub fn set_binned(c: &mut Connection, media_ids: &[i64], on: bool) -> anyhow::Result<()> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let tx = c.transaction()?;
    for id in media_ids {
        if on {
            tx.execute("INSERT OR REPLACE INTO binned(root_id, rel_path, at) SELECT root_id, rel_path, ?2 FROM media WHERE id=?1", rusqlite::params![id, now])?;
        } else {
            tx.execute("DELETE FROM binned WHERE (root_id, rel_path) IN (SELECT root_id, rel_path FROM media WHERE id=?1)", [id])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// The file at `path` into the Trash, if it's in the library: its id.
pub fn bin_path(c: &mut Connection, path: &Path) -> anyhow::Result<Option<i64>> {
    use rusqlite::OptionalExtension;
    for (root, rel) in locate(c, path)? {
        let id: Option<i64> = c.query_row("SELECT id FROM media WHERE root_id=?1 AND rel_path=?2 COLLATE NOCASE", rusqlite::params![root, rel], |r| r.get(0)).optional()?;
        if let Some(id) = id {
            set_binned(c, &[id], true)?;
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// Trash entries whose file has left the library (moved to the Recycle
/// Bin and not brought back): forgotten, so a new file at the same place
/// isn't born in the Trash.
pub fn tidy_binned(c: &Connection) -> anyhow::Result<()> {
    c.execute("DELETE FROM binned WHERE NOT EXISTS (SELECT 1 FROM media m WHERE m.root_id = binned.root_id AND m.rel_path = binned.rel_path)", [])?;
    Ok(())
}

/// Takes a folder out of the library in one transaction: its Trash, derived
/// and `user_meta` rows, then the folder itself (its media and their people go with
/// it). Returns how many media rows went. Files on disk are not touched.
pub fn remove_root(c: &mut Connection, id: i64) -> anyhow::Result<usize> {
    let tx = c.transaction()?;
    tx.execute("DELETE FROM binned WHERE root_id = ?1", [id])?;
    tx.execute("DELETE FROM derived WHERE root_id = ?1", [id])?;
    tx.execute("DELETE FROM user_meta WHERE root_id = ?1", [id])?;
    // (root ids are used again)
    tx.execute("DELETE FROM hidden_roots WHERE root_id = ?1", [id])?;
    tx.execute("DELETE FROM root_moves WHERE root_id = ?1", [id])?;
    // explicit, in case foreign keys are off on this connection
    tx.execute("DELETE FROM media_people WHERE media_id IN (SELECT id FROM media WHERE root_id = ?1)", [id])?;
    let n = tx.execute("DELETE FROM media WHERE root_id = ?1", [id])?;
    tx.execute("DELETE FROM roots WHERE id = ?1", [id])?;
    tx.commit()?;
    Ok(n)
}

/// Every file in the Trash, as full paths (with the drive as last seen).
pub fn binned_paths(c: &Connection) -> anyhow::Result<Vec<std::path::PathBuf>> {
    let mut st = c.prepare("SELECT r.last_path, b.rel_path FROM binned b JOIN roots r ON r.id = b.root_id")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut out = Vec::new();
    for r in rows {
        let (last, rel) = r?;
        out.push(Path::new(&last).join(rel.replace('/', std::path::MAIN_SEPARATOR_STR)));
    }
    Ok(out)
}

/// Items in a Takeout "Locked Folder" folder are locked: the root's own, and
/// that of an export further down (one beside "Photos from …" folders).
pub fn lock_takeout_locked(c: &Connection) -> anyhow::Result<()> {
    c.execute(
        "INSERT OR IGNORE INTO locked(media_key) SELECT dedupe_key FROM media WHERE rel_path LIKE 'Locked Folder/%'",
        [],
    )?;
    // ('.../' + "Photos from" .. "Photos fron": a range the (root_id, rel_path) index answers)
    c.execute(
        "INSERT OR IGNORE INTO locked(media_key)
         SELECT m.dedupe_key FROM media m
         WHERE instr(m.rel_path, '/Locked Folder/') > 0 AND EXISTS (
            SELECT 1 FROM media y WHERE y.root_id = m.root_id
               AND y.rel_path >= substr(m.rel_path, 1, instr(m.rel_path, '/Locked Folder/')) || 'Photos from'
               AND y.rel_path < substr(m.rel_path, 1, instr(m.rel_path, '/Locked Folder/')) || 'Photos fron'
               AND instr(substr(y.rel_path, instr(m.rel_path, '/Locked Folder/') + 1), '/') > 0)",
        [],
    )?;
    Ok(())
}

pub fn apply_people_edits(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch(
        "INSERT OR IGNORE INTO people(name) SELECT DISTINCT name FROM people_edits WHERE added=1;
         INSERT OR IGNORE INTO media_people(media_id, person_id)
            SELECT m.id, p.id FROM people_edits e
            JOIN media m ON m.dedupe_key = e.media_key
            JOIN people p ON p.name = e.name
            WHERE e.added = 1;
         DELETE FROM media_people WHERE EXISTS (
            SELECT 1 FROM people_edits e
            JOIN media m ON m.dedupe_key = e.media_key
            JOIN people p ON p.name = e.name
            WHERE e.added = 0 AND m.id = media_people.media_id AND p.id = media_people.person_id);
         DELETE FROM people WHERE id NOT IN (SELECT person_id FROM media_people);",
    )?;
    Ok(())
}

/// Put `name` on these photos (`added`) or take them off it; kept so a
/// rescan keeps it. A new name makes a new person.
pub fn edit_people(c: &mut Connection, media_ids: &[i64], name: &str, added: bool) -> anyhow::Result<()> {
    change_people(c, &[PeopleChange { name: name.to_string(), added, ids: media_ids.to_vec() }])?;
    Ok(())
}

/// One name put on items (`added`) or taken off them.
#[derive(Clone, Debug)]
pub struct PeopleChange {
    pub name: String,
    pub added: bool,
    pub ids: Vec<i64>,
}

/// A (file key, name) as it was before a change: its `people_edits` row, and
/// which of the key's items had the person.
#[derive(Clone, Debug)]
pub struct PeopleNote {
    key: String,
    name: String,
    edit: Option<i64>,
    /// The person's id, kept so that an open page still finds them.
    person: Option<i64>,
    had: Vec<(i64, bool)>,
}

/// `edit_people` for several names at once, saying how things were before
/// (for `undo_people`).
pub fn change_people(c: &mut Connection, changes: &[PeopleChange]) -> anyhow::Result<Vec<PeopleNote>> {
    use rusqlite::OptionalExtension;
    let tx = c.transaction()?;
    let mut notes: Vec<PeopleNote> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut rows: Vec<(String, &str, bool)> = Vec::new();
    // noted first: nothing is changed yet
    for ch in changes {
        for id in &ch.ids {
            let key: Option<String> = tx.query_row("SELECT dedupe_key FROM media WHERE id=?1", [id], |r| r.get(0)).optional()?;
            let Some(key) = key else { continue };
            if seen.insert((key.clone(), ch.name.clone())) {
                let edit = tx.query_row("SELECT added FROM people_edits WHERE media_key=?1 AND name=?2", [&key, &ch.name], |r| r.get(0)).optional()?;
                let person = tx.query_row("SELECT id FROM people WHERE name=?1", [&ch.name], |r| r.get(0)).optional()?;
                let had = tx
                    .prepare_cached(
                        "SELECT m.id, EXISTS(SELECT 1 FROM media_people mp JOIN people p ON p.id = mp.person_id WHERE mp.media_id = m.id AND p.name = ?2)
                         FROM media m WHERE m.dedupe_key = ?1",
                    )?
                    .query_map([&key, &ch.name], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                notes.push(PeopleNote { key: key.clone(), name: ch.name.clone(), edit, person, had });
            }
            rows.push((key, &ch.name, ch.added));
        }
    }
    for (key, name, added) in rows {
        tx.execute(
            "INSERT INTO people_edits(media_key, name, added) VALUES (?1, ?2, ?3)
             ON CONFLICT(media_key, name) DO UPDATE SET added=excluded.added",
            rusqlite::params![key, name, added as i64],
        )?;
    }
    apply_people_edits(&tx)?;
    tx.commit()?;
    Ok(notes)
}

/// Takes a `change_people` back: the edit rows and who is on what, as noted.
pub fn undo_people(c: &mut Connection, notes: &[PeopleNote]) -> anyhow::Result<()> {
    let tx = c.transaction()?;
    for n in notes {
        match n.edit {
            Some(added) => tx.execute(
                "INSERT INTO people_edits(media_key, name, added) VALUES (?1, ?2, ?3)
                 ON CONFLICT(media_key, name) DO UPDATE SET added=excluded.added",
                rusqlite::params![n.key, n.name, added],
            )?,
            None => tx.execute("DELETE FROM people_edits WHERE media_key=?1 AND name=?2", [&n.key, &n.name])?,
        };
        for (media, _) in n.had.iter().filter(|h| !h.1) {
            tx.execute("DELETE FROM media_people WHERE media_id=?1 AND person_id IN (SELECT id FROM people WHERE name=?2)", rusqlite::params![media, n.name])?;
        }
    }
    // (people left with nothing go first: their ids may have been reused)
    tx.execute("DELETE FROM people WHERE id NOT IN (SELECT person_id FROM media_people)", [])?;
    for n in notes {
        for (media, _) in n.had.iter().filter(|h| h.1) {
            if let Some(id) = n.person {
                tx.execute("INSERT OR IGNORE INTO people(id, name) VALUES (?1, ?2)", rusqlite::params![id, n.name])?;
            }
            tx.execute("INSERT OR IGNORE INTO people(name) VALUES (?1)", [&n.name])?;
            tx.execute("INSERT OR IGNORE INTO media_people(media_id, person_id) SELECT ?1, id FROM people WHERE name=?2", rusqlite::params![media, n.name])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// A library row as it was, so a delete can be undone (the Recycle Bin gives
/// the file back; this gives back its dates, location, people, ...).
#[derive(Clone, Debug)]
pub struct RowSnap {
    cols: Vec<String>,
    vals: Vec<rusqlite::types::Value>,
    /// (person id, name) for media_people.
    people: Vec<(i64, String)>,
    /// Its `user_meta` row (every column), if it has one.
    user: Option<Vec<rusqlite::types::Value>>,
}

pub fn snapshot(c: &Connection, path: &Path) -> anyhow::Result<Option<RowSnap>> {
    use rusqlite::OptionalExtension;
    for (root, rel) in locate(c, path)? {
        let mut st = c.prepare("SELECT * FROM media WHERE root_id=?1 AND rel_path=?2 COLLATE NOCASE")?;
        let cols: Vec<String> = st.column_names().iter().map(|s| s.to_string()).collect();
        let n = cols.len();
        let row: Option<Vec<rusqlite::types::Value>> =
            st.query_row(rusqlite::params![root, rel], |r| (0..n).map(|i| r.get(i)).collect()).optional()?;
        let Some(vals) = row else { continue };
        let id_at = cols.iter().position(|c| c == "id").unwrap_or(0);
        let rusqlite::types::Value::Integer(id) = vals[id_at] else { continue };
        let people = c
            .prepare("SELECT p.id, p.name FROM media_people mp JOIN people p ON p.id = mp.person_id WHERE mp.media_id=?1")?
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let mut st = c.prepare("SELECT * FROM user_meta WHERE root_id=?1 AND rel_path=?2")?;
        let n = st.column_count();
        let user = st.query_row(rusqlite::params![root, rel], |r| (0..n).map(|i| r.get(i)).collect()).optional()?;
        return Ok(Some(RowSnap { cols, vals, people, user }));
    }
    Ok(None)
}

/// Put a snapshotted row back (same id), with its people.
pub fn restore(c: &Connection, s: &RowSnap) -> anyhow::Result<()> {
    let names = s.cols.join(", ");
    let marks = (1..=s.cols.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ");
    c.execute(&format!("INSERT OR REPLACE INTO media({names}) VALUES ({marks})"), rusqlite::params_from_iter(s.vals.iter()))?;
    let id_at = s.cols.iter().position(|c| c == "id").unwrap_or(0);
    if let rusqlite::types::Value::Integer(id) = s.vals[id_at] {
        for (pid, name) in &s.people {
            c.execute("INSERT OR IGNORE INTO people(id, name) VALUES (?1, ?2)", rusqlite::params![pid, name])?;
            c.execute("INSERT OR IGNORE INTO media_people(media_id, person_id) VALUES (?1, ?2)", rusqlite::params![id, pid])?;
        }
    }
    if let Some(u) = &s.user {
        let marks = (1..=u.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ");
        c.execute(&format!("INSERT OR REPLACE INTO user_meta VALUES ({marks})"), rusqlite::params_from_iter(u.iter()))?;
    }
    apply_user_meta(c)
}

pub fn sync_file(c: &Connection, path: &Path) -> anyhow::Result<bool> {
    for (id, rel) in locate(c, path)? {
        let n = match std::fs::metadata(path) {
            Ok(md) => {
                let mtime = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                c.execute(
                    "UPDATE media SET size=?1, mtime=?2 WHERE root_id=?3 AND rel_path=?4 COLLATE NOCASE",
                    rusqlite::params![md.len() as i64, mtime, id, rel],
                )?
            }
            Err(_) => atomic(c, |c| {
                c.execute("DELETE FROM user_meta WHERE root_id=?1 AND rel_path=?2", rusqlite::params![id, rel])?;
                Ok(c.execute("DELETE FROM media WHERE root_id=?1 AND rel_path=?2 COLLATE NOCASE", rusqlite::params![id, rel])?)
            })?,
        };
        if n > 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_root_takes_only_its_rows() {
        let d = std::env::temp_dir().join(format!("tvdb-rmroot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let mut c = open(&d.join("library.db")).unwrap();
        for id in [1, 2] {
            c.execute("INSERT INTO roots(id, volume, rel, last_path) VALUES (?1, 'v', ?1, 'x')", [id]).unwrap();
            c.execute(
                "INSERT INTO media(id, root_id, rel_path, size, mtime, is_video, match_kind, taken, taken_src, dedupe_key, seen_gen)
                 VALUES (?1, ?1, 'a.jpg', 1, 1, 0, 'none', 1, 'mtime', 'k', 1)",
                [id],
            )
            .unwrap();
            c.execute("INSERT INTO binned(root_id, rel_path, at) VALUES (?1, 'a.jpg', 1)", [id]).unwrap();
            c.execute("INSERT INTO derived(root_id, rel_path, src_rel, offset) VALUES (?1, 'b.jpg', 'a.jpg', 0)", [id]).unwrap();
        }
        c.execute("INSERT INTO people(id, name) VALUES (1, 'Ann')", []).unwrap();
        c.execute("INSERT INTO media_people(media_id, person_id) VALUES (1, 1), (2, 1)", []).unwrap();
        assert_eq!(remove_root(&mut c, 1).unwrap(), 1);
        let n = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(n("SELECT COUNT(*) FROM roots"), 1);
        assert_eq!(n("SELECT COUNT(*) FROM media WHERE root_id = 1"), 0);
        assert_eq!(n("SELECT COUNT(*) FROM media"), 1);
        assert_eq!(n("SELECT COUNT(*) FROM binned"), 1);
        assert_eq!(n("SELECT COUNT(*) FROM derived"), 1);
        assert_eq!(n("SELECT COUNT(*) FROM media_people"), 1);
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn people_edits_survive_a_rewrite() {
        let d = std::env::temp_dir().join(format!("tvdb-people-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let mut c = open(&d.join("library.db")).unwrap();
        c.execute("INSERT INTO roots(id, volume, rel, last_path) VALUES (1, 'v', '', 'x')", []).unwrap();
        for (id, key) in [(1, "a"), (2, "b")] {
            c.execute(
                "INSERT INTO media(id, root_id, rel_path, size, mtime, is_video, match_kind, taken, taken_src, dedupe_key, seen_gen)
                 VALUES (?1, 1, ?2, 100, 1, 0, 'exact', 0, 'json', ?2, 1)",
                rusqlite::params![id, key],
            )
            .unwrap();
        }
        c.execute("INSERT INTO people(id, name) VALUES (7, 'Ana')", []).unwrap();
        c.execute("INSERT INTO media_people(media_id, person_id) VALUES (1, 7), (2, 7)", []).unwrap();
        // move item 2 from Ana to someone new
        edit_people(&mut c, &[2], "Ana", false).unwrap();
        edit_people(&mut c, &[2], "Bo", true).unwrap();
        let who = |c: &Connection, m: i64| -> Vec<String> {
            c.prepare("SELECT p.name FROM media_people mp JOIN people p ON p.id=mp.person_id WHERE mp.media_id=?1 ORDER BY p.name")
                .unwrap()
                .query_map([m], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(who(&c, 2), vec!["Bo".to_string()]);
        // a rescan rewrites media_people from the .json: the edit comes back
        c.execute("DELETE FROM media_people WHERE media_id=2", []).unwrap();
        c.execute("INSERT INTO media_people(media_id, person_id) VALUES (2, 7)", []).unwrap();
        apply_people_edits(&c).unwrap();
        assert_eq!(who(&c, 2), vec!["Bo".to_string()]);
        assert_eq!(who(&c, 1), vec!["Ana".to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn undoing_people_puts_rows_back_exactly() {
        let d = std::env::temp_dir().join(format!("tvdb-undopeople-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let mut c = open(&d.join("library.db")).unwrap();
        c.execute("INSERT INTO roots(id, volume, rel, last_path) VALUES (1, 'v', '', 'x')", []).unwrap();
        // items 2 and 3 are copies of one file
        for (id, key) in [(1, "a"), (2, "b"), (3, "b")] {
            c.execute(
                "INSERT INTO media(id, root_id, rel_path, size, mtime, is_video, match_kind, taken, taken_src, dedupe_key, seen_gen)
                 VALUES (?1, 1, ?1, 100, 1, 0, 'exact', 0, 'json', ?2, 1)",
                rusqlite::params![id, key],
            )
            .unwrap();
        }
        c.execute("INSERT INTO people(id, name) VALUES (7, 'Ana'), (8, 'Bo')", []).unwrap();
        c.execute("INSERT INTO media_people(media_id, person_id) VALUES (2, 7), (1, 8)", []).unwrap();
        c.execute("INSERT INTO people_edits(media_key, name, added) VALUES ('a', 'Bo', 1)", []).unwrap();
        let state = |c: &Connection| -> Vec<String> {
            c.prepare(
                "SELECT m.id || ' ' || p.id || ' ' || p.name FROM media_people mp JOIN media m ON m.id = mp.media_id JOIN people p ON p.id = mp.person_id
                 UNION ALL SELECT media_key || ' ' || name || ' ' || added FROM people_edits ORDER BY 1",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
        };
        let before = state(&c);
        // move Ana (who goes with that) to Bo, who item 1 already had
        let changes = [
            PeopleChange { name: "Ana".into(), added: false, ids: vec![2] },
            PeopleChange { name: "Bo".into(), added: true, ids: vec![1, 2] },
            PeopleChange { name: "Cy".into(), added: true, ids: vec![1] },
        ];
        let notes = change_people(&mut c, &changes).unwrap();
        assert_ne!(state(&c), before);
        undo_people(&mut c, &notes).unwrap();
        assert_eq!(state(&c), before);
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn live_photos_pair_by_name_and_time() {
        let d = std::env::temp_dir().join(format!("tvdb-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let c = open(&d.join("library.db")).unwrap();
        c.execute("INSERT INTO roots(id, volume, rel, last_path) VALUES (1, 'v', '', 'x')", []).unwrap();
        let add = |id: i64, rel: &str, video: bool, taken: i64| {
            c.execute(
                "INSERT INTO media(id, root_id, rel_path, size, mtime, is_video, match_kind, taken, taken_src, dedupe_key, seen_gen)
                 VALUES (?1, 1, ?2, 100, 1, ?3, 'exact', ?4, 'json', ?2, 1)",
                rusqlite::params![id, rel, video, taken],
            )
            .unwrap();
        };
        add(1, "P/IMG_1.HEIC", false, 1000);
        add(2, "P/IMG_1.MP4", true, 1001);
        // same name, months apart: a reused camera counter, not a pair
        add(3, "P/IMG_2.JPG", false, 1000);
        add(4, "P/IMG_2.MOV", true, 9_000_000);
        // other folder
        add(5, "Q/IMG_1.MP4", true, 1000);
        assert_eq!(pair_live(&c).unwrap(), 1);
        let of = |id: i64| c.query_row("SELECT live_of FROM media WHERE id=?1", [id], |r| r.get::<_, Option<i64>>(0)).unwrap();
        assert_eq!((of(2), of(4), of(5)), (Some(1), None, None));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sync_updates_then_deletes() {
        let d = std::env::temp_dir().join(format!("tvdb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Photos from 2017")).unwrap();
        let c = open(&d.join("library.db")).unwrap();
        c.execute("INSERT INTO roots(id, volume, rel, last_path) VALUES (1, 'v', '', ?1)", [d.to_string_lossy()]).unwrap();
        c.execute(
            "INSERT INTO media(root_id, rel_path, size, mtime, is_video, match_kind, taken, taken_src, dedupe_key, seen_gen)
             VALUES (1, 'Photos from 2017/A.jpg', 1, 1, 0, 'exact', 0, 'mtime', 'k', 1)",
            [],
        )
        .unwrap();
        let f = d.join("Photos from 2017").join("A.jpg");
        std::fs::write(&f, b"12345").unwrap();
        assert!(sync_file(&c, &f).unwrap());
        let size: i64 = c.query_row("SELECT size FROM media", [], |r| r.get(0)).unwrap();
        assert_eq!(size, 5);
        // undo of a delete: the row comes back as it was, with its people
        c.execute("INSERT INTO people(id, name) VALUES (7, 'Ana')", []).unwrap();
        let mid: i64 = c.query_row("SELECT id FROM media", [], |r| r.get(0)).unwrap();
        c.execute("INSERT INTO media_people(media_id, person_id) VALUES (?1, 7)", [mid]).unwrap();
        let snap = snapshot(&c, &f).unwrap().expect("row found");
        std::fs::remove_file(&f).unwrap();
        assert!(sync_file(&c, &f).unwrap());
        let n: i64 = c.query_row("SELECT COUNT(*) FROM media", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        restore(&c, &snap).unwrap();
        let (id2, size2): (i64, i64) = c.query_row("SELECT id, size FROM media", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((id2, size2), (mid, 5));
        let p: i64 = c.query_row("SELECT person_id FROM media_people WHERE media_id=?1", [mid], |r| r.get(0)).unwrap();
        assert_eq!(p, 7);
        c.execute("DELETE FROM media", []).unwrap();
        assert!(!sync_file(&c, Path::new(r"Z:\elsewhere\b.jpg")).unwrap());
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }
}

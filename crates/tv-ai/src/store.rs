//! `ai.db` next to library.db: CLIP vectors and faces, keyed by the
//! thumbnail key of the file (path, size and modified time), so a changed
//! file is simply looked at again and a rescan never loses work.

use crate::vec;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use std::path::Path;

pub fn open(data: &Path) -> anyhow::Result<Connection> {
    let c = Connection::open(data.join("ai.db"))?;
    c.busy_timeout(std::time::Duration::from_secs(10))?;
    c.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         -- one unit vector per photo or video (MobileCLIP2), as signed bytes
         CREATE TABLE IF NOT EXISTS clip (
             key INTEGER PRIMARY KEY,
             v   BLOB NOT NULL
         );
         -- every face found: box in 0..1 of the upright photo, the ArcFace
         -- vector (f32), and who it is: confirmed (name) or a guess
         CREATE TABLE IF NOT EXISTS faces (
             id        INTEGER PRIMARY KEY,
             key       INTEGER NOT NULL,
             media     TEXT NOT NULL,      -- \"{volume}|{rel_path}\"
             x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL, h REAL NOT NULL,
             score     REAL NOT NULL,
             v         BLOB NOT NULL,
             taken     INTEGER NOT NULL,   -- unix s, for matching by age
             name      TEXT,               -- confirmed: the person
             guess     TEXT,               -- the best match, not confirmed
             sim       REAL,               -- how close the guess is (cosine)
             cluster   INTEGER,            -- unknown faces grouped together
             seed      INTEGER NOT NULL DEFAULT 0,  -- a sample from Takeout tags
             rejected  TEXT,               -- names the user said it isn't (tab separated)
             crop      BLOB                -- a small JPEG of the face, for review
         );
         CREATE INDEX IF NOT EXISTS faces_key ON faces(key);
         CREATE INDEX IF NOT EXISTS faces_media ON faces(media);
         CREATE INDEX IF NOT EXISTS faces_name ON faces(name) WHERE name IS NOT NULL;
         -- photos already looked at for faces (also those with none)
         CREATE TABLE IF NOT EXISTS face_done (
             key INTEGER PRIMARY KEY,
             n   INTEGER NOT NULL
         );
         -- faces auto-added (named for a sure guess), by run, for its Undo;
         -- the people added to photos by it; and what an Undo took back
         -- (never auto-added to that person again)
         CREATE TABLE IF NOT EXISTS auto_faces (batch INTEGER NOT NULL, face INTEGER NOT NULL, name TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS auto_people (batch INTEGER NOT NULL, name TEXT NOT NULL, media TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS auto_undone (face INTEGER NOT NULL, name TEXT NOT NULL, PRIMARY KEY (face, name));",
    )?;
    Ok(c)
}

// ---- CLIP

pub fn clip_keys(c: &Connection) -> anyhow::Result<HashSet<i64>> {
    Ok(c.prepare("SELECT key FROM clip")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)
}

pub fn put_clip(c: &Connection, rows: &[(i64, Vec<f32>)]) -> anyhow::Result<()> {
    let tx = c.unchecked_transaction()?;
    {
        let mut st = tx.prepare_cached("INSERT OR REPLACE INTO clip(key, v) VALUES (?1, ?2)")?;
        for (k, v) in rows {
            st.execute(params![k, vec::i8_bytes(&vec::to_i8(v))])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Every CLIP vector, for search: held in memory as bytes (about 36 MB
/// for 70,000 items).
pub struct ClipIndex {
    pub keys: Vec<i64>,
    pub dim: usize,
    data: Vec<i8>,
}

impl ClipIndex {
    pub fn load(c: &Connection) -> anyhow::Result<ClipIndex> {
        let mut st = c.prepare("SELECT key, v FROM clip")?;
        let mut rows = st.query([])?;
        let (mut keys, mut data, mut dim) = (Vec::new(), Vec::new(), 0usize);
        while let Some(r) = rows.next()? {
            let (k, b): (i64, Vec<u8>) = (r.get(0)?, r.get(1)?);
            if dim == 0 {
                dim = b.len();
            }
            if b.len() != dim {
                continue;
            }
            keys.push(k);
            data.extend(vec::bytes_i8(&b));
        }
        Ok(ClipIndex { keys, dim, data })
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// (key, cosine) of every item, for a unit query.
    pub fn scores(&self, q: &[f32]) -> Vec<(i64, f32)> {
        if self.dim == 0 || q.len() != self.dim {
            return Vec::new();
        }
        self.keys.iter().zip(self.data.chunks_exact(self.dim)).map(|(&k, v)| (k, vec::dot_i8(q, v))).collect()
    }
}

/// How many items have a CLIP vector.
pub fn clip_count(c: &Connection) -> i64 {
    c.query_row("SELECT COUNT(*) FROM clip", [], |r| r.get(0)).unwrap_or(0)
}

/// Drop vectors of files no longer in the library.
pub fn prune_clip(c: &Connection, live: &HashSet<i64>) -> anyhow::Result<usize> {
    let gone: Vec<i64> = clip_keys(c)?.into_iter().filter(|k| !live.contains(k)).collect();
    let tx = c.unchecked_transaction()?;
    for k in &gone {
        tx.execute("DELETE FROM clip WHERE key=?1", [k])?;
    }
    tx.commit()?;
    Ok(gone.len())
}

/// A setting kept in ai.db.
pub fn get_meta(c: &Connection, k: &str) -> Option<String> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL)").ok()?;
    c.query_row("SELECT v FROM meta WHERE k=?1", [k], |r| r.get(0)).optional().ok().flatten()
}

pub fn set_meta(c: &Connection, k: &str, v: &str) -> anyhow::Result<()> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL)")?;
    c.execute("INSERT OR REPLACE INTO meta(k, v) VALUES (?1, ?2)", params![k, v])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_round_trip() {
        let d = std::env::temp_dir().join(format!("tv-ai-store-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let c = open(&d).unwrap();
        let mut a = vec![1.0f32, 0.0, 0.0, 0.0];
        let mut b = vec![0.6f32, 0.8, 0.0, 0.0];
        vec::normalize(&mut a);
        vec::normalize(&mut b);
        put_clip(&c, &[(1, a.clone()), (2, b)]).unwrap();
        let idx = ClipIndex::load(&c).unwrap();
        let s = idx.scores(&a);
        assert_eq!(s.len(), 2);
        assert!((s[0].1 - 1.0).abs() < 0.01 && (s[1].1 - 0.6).abs() < 0.01);
        assert_eq!(prune_clip(&c, &[1].into_iter().collect()).unwrap(), 1);
        assert_eq!(clip_count(&c), 1);
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }
}

// ---- faces

/// A face as stored.
#[derive(Clone, Debug)]
pub struct FaceRow {
    pub id: i64,
    pub key: i64,
    pub media: String,
    /// x, y, w, h in 0..1 of the upright picture.
    pub rect: [f32; 4],
    pub score: f32,
    pub v: Vec<f32>,
    pub taken: i64,
    pub name: Option<String>,
    pub guess: Option<String>,
    pub sim: Option<f32>,
    pub cluster: Option<i64>,
    pub seed: bool,
    pub rejected: Vec<String>,
}

/// A face found in a photo, to store.
pub struct NewFace {
    pub rect: [f32; 4],
    pub score: f32,
    pub v: Vec<f32>,
    pub crop: Option<Vec<u8>>,
    /// Known already (a seed from Takeout tags).
    pub name: Option<String>,
    pub seed: bool,
}

const FACE_COLS: &str = "id, key, media, x, y, w, h, score, v, taken, name, guess, sim, cluster, seed, rejected";

fn face_row(r: &rusqlite::Row) -> rusqlite::Result<FaceRow> {
    let b: Vec<u8> = r.get(8)?;
    let rej: Option<String> = r.get(15)?;
    Ok(FaceRow {
        id: r.get(0)?,
        key: r.get(1)?,
        media: r.get(2)?,
        rect: [r.get::<_, f64>(3)? as f32, r.get::<_, f64>(4)? as f32, r.get::<_, f64>(5)? as f32, r.get::<_, f64>(6)? as f32],
        score: r.get::<_, f64>(7)? as f32,
        v: vec::bytes_f32(&b),
        taken: r.get(9)?,
        name: r.get(10)?,
        guess: r.get(11)?,
        sim: r.get::<_, Option<f64>>(12)?.map(|x| x as f32),
        cluster: r.get(13)?,
        seed: r.get::<_, i64>(14)? != 0,
        rejected: rej.map(|s| s.split('\t').filter(|x| !x.is_empty()).map(String::from).collect()).unwrap_or_default(),
    })
}

/// Photos already looked at for faces.
pub fn face_done(c: &Connection) -> anyhow::Result<HashSet<i64>> {
    Ok(c.prepare("SELECT key FROM face_done")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)
}

/// Stores the faces of one photo (replacing what it had), and marks it done.
pub fn put_faces(c: &Connection, key: i64, media: &str, taken: i64, faces: &[NewFace]) -> anyhow::Result<Vec<i64>> {
    let tx = c.unchecked_transaction()?;
    // names given before stay with the photo's faces (matched by position)
    let old: Vec<FaceRow> = {
        let mut st = tx.prepare(&format!("SELECT {FACE_COLS} FROM faces WHERE key=?1"))?;
        let v = st.query_map([key], face_row)?.collect::<Result<Vec<_>, _>>()?;
        v
    };
    tx.execute("DELETE FROM faces WHERE key=?1", [key])?;
    let mut ids = Vec::new();
    for f in faces {
        let prev = old.iter().find(|o| {
            let (a, b) = (o.rect, f.rect);
            (a[0] + a[2] / 2.0 - b[0] - b[2] / 2.0).abs() < b[2] * 0.3 && (a[1] + a[3] / 2.0 - b[1] - b[3] / 2.0).abs() < b[3] * 0.3
        });
        let name = f.name.clone().or_else(|| prev.and_then(|p| p.name.clone()));
        let rejected = prev.map(|p| p.rejected.join("\t")).filter(|s| !s.is_empty());
        tx.execute(
            "INSERT INTO faces(key, media, x, y, w, h, score, v, taken, name, seed, rejected, crop) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![key, media, f.rect[0], f.rect[1], f.rect[2], f.rect[3], f.score, vec::f32_bytes(&f.v), taken, name, f.seed as i64, rejected, f.crop],
        )?;
        ids.push(tx.last_insert_rowid());
    }
    tx.execute("INSERT OR REPLACE INTO face_done(key, n) VALUES (?1, ?2)", params![key, faces.len() as i64])?;
    tx.commit()?;
    Ok(ids)
}

pub fn faces_where(c: &Connection, cond: &str, args: &[&dyn rusqlite::ToSql]) -> anyhow::Result<Vec<FaceRow>> {
    let mut st = c.prepare(&format!("SELECT {FACE_COLS} FROM faces WHERE {cond}"))?;
    let v = st.query_map(args, face_row)?.collect::<Result<Vec<_>, _>>()?;
    Ok(v)
}

pub fn all_faces(c: &Connection) -> anyhow::Result<Vec<FaceRow>> {
    faces_where(c, "1", &[])
}

pub fn face_crop(c: &Connection, id: i64) -> Option<Vec<u8>> {
    c.query_row("SELECT crop FROM faces WHERE id=?1", [id], |r| r.get::<_, Option<Vec<u8>>>(0)).ok().flatten()
}

/// The user says who it is (None: nobody known; clears the guess too).
pub fn set_face_name(c: &Connection, id: i64, name: Option<&str>) -> anyhow::Result<()> {
    c.execute("UPDATE faces SET name=?2, guess=NULL, sim=NULL WHERE id=?1", params![id, name])?;
    Ok(())
}

/// Guess `name` for a face nobody has confirmed (the user picked it).
pub fn set_guess(c: &Connection, id: i64, name: &str) -> anyhow::Result<()> {
    c.execute("UPDATE faces SET guess=?2, sim=1.0 WHERE id=?1 AND name IS NULL", params![id, name])?;
    Ok(())
}

/// The user says it isn't `name`.
pub fn reject_guess(c: &Connection, id: i64, name: &str) -> anyhow::Result<()> {
    let cur: Option<String> = c.query_row("SELECT rejected FROM faces WHERE id=?1", [id], |r| r.get(0)).optional()?.flatten();
    let mut v: Vec<String> = cur.map(|s| s.split('\t').filter(|x| !x.is_empty()).map(String::from).collect()).unwrap_or_default();
    if !v.iter().any(|x| x == name) {
        v.push(name.to_string());
    }
    c.execute("UPDATE faces SET rejected=?2, guess=NULL, sim=NULL, name=CASE WHEN name=?3 THEN NULL ELSE name END WHERE id=?1", params![id, v.join("\t"), name])?;
    Ok(())
}

/// (face id, guess, similarity, group of unknown faces)
pub type Label = (i64, Option<String>, Option<f32>, Option<i64>);

pub fn set_guesses(c: &Connection, g: &[Label]) -> anyhow::Result<()> {
    let tx = c.unchecked_transaction()?;
    for (id, guess, sim, cluster) in g {
        tx.execute("UPDATE faces SET guess=?2, sim=?3, cluster=?4 WHERE id=?1", params![id, guess, sim, cluster])?;
    }
    tx.commit()?;
    Ok(())
}

/// What a naming changes on a face, as it was (for its Undo).
#[derive(Clone, Debug, PartialEq)]
pub struct FaceState {
    id: i64,
    name: Option<String>,
    guess: Option<String>,
    sim: Option<f64>,
    cluster: Option<i64>,
    rejected: Option<String>,
}

pub fn face_states(c: &Connection, ids: &[i64]) -> anyhow::Result<Vec<FaceState>> {
    let mut st = c.prepare("SELECT id, name, guess, sim, cluster, rejected FROM faces WHERE id=?1")?;
    let mut out = Vec::new();
    for id in ids {
        let f = st.query_row([id], |r| Ok(FaceState { id: r.get(0)?, name: r.get(1)?, guess: r.get(2)?, sim: r.get(3)?, cluster: r.get(4)?, rejected: r.get(5)? })).optional()?;
        out.extend(f);
    }
    Ok(out)
}

pub fn restore_faces(c: &Connection, states: &[FaceState]) -> anyhow::Result<()> {
    let tx = c.unchecked_transaction()?;
    for f in states {
        tx.execute("UPDATE faces SET name=?2, guess=?3, sim=?4, cluster=?5, rejected=?6 WHERE id=?1", params![f.id, f.name, f.guess, f.sim, f.cluster, f.rejected])?;
    }
    tx.commit()?;
    Ok(())
}

pub fn rename_person(c: &Connection, from: &str, to: &str) -> anyhow::Result<()> {
    c.execute("UPDATE faces SET name=?2 WHERE name=?1", params![from, to])?;
    c.execute("UPDATE faces SET guess=?2 WHERE guess=?1", params![from, to])?;
    Ok(())
}

/// Counts for Settings: (faces, named, photos looked at, people with samples).
/// Photos Learn Assigned Faces has learned from: marked as it goes (so a
/// stopped run picks up where it left off), plus any with a seed face from
/// before that was kept.
pub fn seeded_keys(c: &Connection) -> HashSet<i64> {
    let _ = c.execute_batch("CREATE TABLE IF NOT EXISTS face_seeded (key INTEGER PRIMARY KEY)");
    let mut out = HashSet::new();
    // (a face confirmed in review is as good as learned: it's named already)
    for q in ["SELECT key FROM face_seeded", "SELECT DISTINCT key FROM faces WHERE seed = 1 OR name IS NOT NULL"] {
        if let Ok(mut st) = c.prepare(q) {
            if let Ok(rows) = st.query_map([], |r| r.get::<_, i64>(0)) {
                out.extend(rows.flatten());
            }
        }
    }
    out
}

pub fn mark_seeded(c: &Connection, key: i64) -> anyhow::Result<()> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS face_seeded (key INTEGER PRIMARY KEY)")?;
    c.execute("INSERT OR IGNORE INTO face_seeded(key) VALUES (?1)", [key])?;
    Ok(())
}

pub fn face_counts(c: &Connection) -> (i64, i64, i64, i64) {
    let q = |s: &str| c.query_row(s, [], |r| r.get::<_, i64>(0)).unwrap_or(0);
    (
        q("SELECT COUNT(*) FROM faces"),
        q("SELECT COUNT(*) FROM faces WHERE name IS NOT NULL"),
        q("SELECT COUNT(*) FROM face_done"),
        q("SELECT COUNT(DISTINCT name) FROM faces WHERE seed = 1"),
    )
}

// ---- auto-added faces (sure guesses named without asking), for Undo

/// The last auto-add run still undoable: its id and how many faces.
pub fn last_auto(c: &Connection) -> Option<(i64, i64)> {
    c.query_row("SELECT batch, COUNT(*) FROM auto_faces WHERE batch = (SELECT MAX(batch) FROM auto_faces) GROUP BY batch", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .ok()
        .flatten()
}

/// Faces an Undo took back from a person: (face id, name).
pub fn auto_undone(c: &Connection) -> HashSet<(i64, String)> {
    let mut out = HashSet::new();
    if let Ok(mut st) = c.prepare("SELECT face, name FROM auto_undone") {
        if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
            out.extend(rows.flatten());
        }
    }
    out
}

pub fn note_auto_face(c: &Connection, batch: i64, face: i64, name: &str) -> anyhow::Result<()> {
    c.execute("INSERT INTO auto_faces(batch, face, name) VALUES (?1, ?2, ?3)", params![batch, face, name])?;
    Ok(())
}

pub fn note_auto_person(c: &Connection, batch: i64, name: &str, media: &str) -> anyhow::Result<()> {
    c.execute("INSERT INTO auto_people(batch, name, media) VALUES (?1, ?2, ?3)", params![batch, name, media])?;
    Ok(())
}

/// Takes run `batch` back: its faces unnamed (suggestions again, never
/// auto-added to that person again). Returns the people it had added to
/// photos (name, media), to take off them too.
pub fn undo_auto(c: &Connection, batch: i64) -> anyhow::Result<Vec<(String, String)>> {
    let faces: Vec<(i64, String)> = c.prepare("SELECT face, name FROM auto_faces WHERE batch = ?1")?.query_map([batch], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    let people: Vec<(String, String)> = c.prepare("SELECT name, media FROM auto_people WHERE batch = ?1")?.query_map([batch], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    for (id, name) in &faces {
        // only if still as auto-add left it
        c.execute("UPDATE faces SET name = NULL, guess = ?2 WHERE id = ?1 AND name = ?2", params![id, name])?;
        c.execute("INSERT OR IGNORE INTO auto_undone(face, name) VALUES (?1, ?2)", params![id, name])?;
    }
    c.execute("DELETE FROM auto_faces WHERE batch = ?1", [batch])?;
    c.execute("DELETE FROM auto_people WHERE batch = ?1", [batch])?;
    Ok(people)
}

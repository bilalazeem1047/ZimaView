//! On-disk thumbnail store: one SQLite file on the internal SSD.
//! A single file avoids 75k tiny files on NTFS and keeps reads to one seek.

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::path::Path;
use std::time::Duration;

pub enum Hit {
    /// Encoded JPEG bytes.
    Data(Vec<u8>),
    /// Generation failed before for this exact file version; do not retry.
    Failed(String),
}

/// What the store has for a key.
#[derive(Clone, Copy)]
pub struct Stored {
    /// Its thumbnail (false: it couldn't be made).
    pub made: bool,
    /// The small one too.
    pub small: bool,
}

impl Stored {
    /// Nothing left to make: both sizes are there, or neither can be.
    pub fn done(self) -> bool {
        self.small || !self.made
    }
}

pub struct Store {
    c: Connection,
}

fn now_days() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64 / 86400).unwrap_or(0)
}

impl Store {
    pub fn create(path: &Path) -> anyhow::Result<()> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let c = Connection::open(path)?;
        c.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS thumbs (
                 key  INTEGER PRIMARY KEY,
                 w    INTEGER NOT NULL,
                 h    INTEGER NOT NULL,
                 data BLOB,
                 err  TEXT,
                 used INTEGER NOT NULL   -- unix day, for pruning
             );
             -- the small ones; w, h: the size of the thumbnail each was made from
             CREATE TABLE IF NOT EXISTS thumbs_small (
                 key  INTEGER PRIMARY KEY,
                 w    INTEGER NOT NULL,
                 h    INTEGER NOT NULL,
                 data BLOB NOT NULL
             );
             -- triggers, so whatever removes or re-keys a thumbnail (tv-backup
             -- too) takes its small one along
             CREATE TRIGGER IF NOT EXISTS thumbs_small_delete AFTER DELETE ON thumbs BEGIN
                 DELETE FROM thumbs_small WHERE key = OLD.key;
             END;
             CREATE TRIGGER IF NOT EXISTS thumbs_small_rekey AFTER UPDATE OF key ON thumbs WHEN OLD.key <> NEW.key BEGIN
                 DELETE FROM thumbs_small WHERE key = NEW.key;
                 UPDATE thumbs_small SET key = NEW.key WHERE key = OLD.key;
             END;",
        )?;
        // v1: stills nothing else reads now go through ffmpeg (the app's
        // provider), so what failed before is tried once more
        let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if v < 1 {
            c.execute_batch("DELETE FROM thumbs WHERE data IS NULL; PRAGMA user_version = 1;")?;
        }
        Ok(())
    }

    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let c = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        c.busy_timeout(Duration::from_secs(10))?;
        c.execute_batch("PRAGMA synchronous = NORMAL;")?;
        Ok(Store { c })
    }

    pub fn get(&self, key: u64) -> anyhow::Result<Option<Hit>> {
        let row: Option<(Option<Vec<u8>>, Option<String>, i64)> = self
            .c
            .query_row("SELECT data, err, used FROM thumbs WHERE key=?1", [key as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        let Some((data, err, used)) = row else { return Ok(None) };
        let today = now_days();
        if today - used > 7 {
            let _ = self.c.execute("UPDATE thumbs SET used=?2 WHERE key=?1", params![key as i64, today]);
        }
        Ok(Some(match data {
            Some(d) => Hit::Data(d),
            None => Hit::Failed(err.unwrap_or_default()),
        }))
    }

    pub fn put(&self, key: u64, w: u32, h: u32, jpeg: &[u8]) -> anyhow::Result<()> {
        self.c.execute(
            "INSERT OR REPLACE INTO thumbs(key, w, h, data, err, used) VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
            params![key as i64, w, h, jpeg, now_days()],
        )?;
        Ok(())
    }

    pub fn put_failed(&self, key: u64, err: &str) -> anyhow::Result<()> {
        self.c.execute(
            "INSERT OR REPLACE INTO thumbs(key, w, h, data, err, used) VALUES (?1, 0, 0, NULL, ?2, ?3)",
            params![key as i64, err, now_days()],
        )?;
        Ok(())
    }

    /// The small one: the size of the thumbnail it was made from, and its JPEG.
    pub fn get_small(&self, key: u64) -> anyhow::Result<Option<(u32, u32, Vec<u8>)>> {
        Ok(self
            .c
            .query_row("SELECT w, h, data FROM thumbs_small WHERE key=?1", [key as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?)
    }

    /// Stores small ones (key, w, h, jpeg) in one transaction. One whose
    /// thumbnail has gone meanwhile is skipped, so none is left orphaned.
    pub fn put_small_many(&self, rows: &[(u64, u32, u32, Vec<u8>)]) -> anyhow::Result<()> {
        let tx = self.c.unchecked_transaction()?;
        {
            let mut st = tx.prepare(
                "INSERT OR REPLACE INTO thumbs_small(key, w, h, data)
                 SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM thumbs WHERE key = ?1 AND data IS NOT NULL)",
            )?;
            for (key, w, h, jpeg) in rows {
                st.execute(params![*key as i64, w, h, jpeg])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Every key, and what is stored for it. Walks the whole table: seconds when the
    /// file isn't in memory yet.
    pub fn stored(&self) -> anyhow::Result<std::collections::HashMap<u64, Stored>> {
        let mut st = self.c.prepare("SELECT t.key, t.data IS NOT NULL, s.key IS NOT NULL FROM thumbs t LEFT JOIN thumbs_small s ON s.key = t.key")?;
        let v = st
            .query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, Stored { made: r.get(1)?, small: r.get(2)? })))?
            .collect::<Result<_, _>>()?;
        Ok(v)
    }

    /// Width and height of every stored thumbnail (the small ones' rows first).
    pub fn shapes(&self) -> anyhow::Result<std::collections::HashMap<u64, (u32, u32)>> {
        let mut out = std::collections::HashMap::new();
        for q in ["SELECT key, w, h FROM thumbs_small WHERE w > 0", "SELECT key, w, h FROM thumbs WHERE w > 0"] {
            let mut st = self.c.prepare(q)?;
            let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, (r.get(1)?, r.get(2)?))))?;
            for row in rows {
                let (key, wh) = row?;
                out.entry(key).or_insert(wh);
            }
        }
        Ok(out)
    }

    /// Deletes every thumbnail and gives the space back to the disk.
    pub fn clear(&self) -> anyhow::Result<()> {
        self.c.execute("DELETE FROM thumbs", [])?;
        self.c.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }

    /// Deletes these thumbnails (one transaction).
    pub fn remove(&self, keys: &[u64]) -> anyhow::Result<()> {
        let tx = self.c.unchecked_transaction()?;
        {
            let mut st = tx.prepare("DELETE FROM thumbs WHERE key = ?1")?;
            for k in keys {
                st.execute([*k as i64])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tv-thumbs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("thumbs.db")
    }

    fn small(s: &Store, key: u64) -> Option<Vec<u8>> {
        s.get_small(key).unwrap().map(|r| r.2)
    }

    #[test]
    fn small_rows_follow_their_thumbnail() {
        let db = temp_db("small");
        Store::create(&db).unwrap();
        let s = Store::open(&db).unwrap();
        for k in [1, 2, 3] {
            s.put(k, 341, 256, &[k as u8]).unwrap();
        }
        s.put_failed(4, "no").unwrap();
        let rows: Vec<_> = [1u64, 2, 3, 4, 9].iter().map(|&k| (k, 341, 256, vec![k as u8 + 10])).collect();
        s.put_small_many(&rows).unwrap();
        assert_eq!(s.get_small(1).unwrap(), Some((341, 256, vec![11])));
        assert!(small(&s, 4).is_none() && small(&s, 9).is_none());

        s.remove(&[1]).unwrap();
        assert!(small(&s, 1).is_none());
        s.c.execute("UPDATE thumbs SET key = 5 WHERE key = 2", []).unwrap();
        assert!(small(&s, 2).is_none());
        assert_eq!(small(&s, 5), Some(vec![12]));
        // onto a key that is taken
        s.c.execute("UPDATE OR REPLACE thumbs SET key = 3 WHERE key = 5", []).unwrap();
        assert!(small(&s, 5).is_none());
        assert_eq!(small(&s, 3), Some(vec![12]));
        s.clear().unwrap();
        assert!(small(&s, 3).is_none());
        drop(s);
        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn old_database_keeps_its_rows() {
        let db = temp_db("old");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE thumbs (key INTEGER PRIMARY KEY, w INTEGER NOT NULL, h INTEGER NOT NULL, data BLOB, err TEXT, used INTEGER NOT NULL);
             INSERT INTO thumbs VALUES (1, 341, 256, x'07', NULL, 0);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(c);
        Store::create(&db).unwrap();
        Store::create(&db).unwrap();
        let s = Store::open(&db).unwrap();
        assert!(matches!(s.get(1).unwrap(), Some(Hit::Data(d)) if d == [7]));
        assert!(small(&s, 1).is_none());
        drop(s);
        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }
}

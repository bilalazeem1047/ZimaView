//! backup.db: settings, known phones, the ledger of what was already copied,
//! files waiting on the laptop, run history, the move journal and the live
//! status of a running job.

use crate::drive::DriveRef;
use crate::source::DeviceInfo;
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Seconds since the Unix epoch.
pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
/// On by default: the agent starts with the app and asks when a phone is plugged in.
pub struct Config {
    pub enabled: bool,
    pub drive: Option<DriveRef>,
    pub staging: PathBuf,
    pub keep_laptop_copy: bool,
    /// Camera Roll Backup: this PC's own camera photos wait here and move to the drive.
    pub camera_roll: bool,
}

/// Key of the device row that stands for this PC's Camera Roll.
pub const CAMERA_KEY: &str = "camera-roll";

impl Default for Config {
    fn default() -> Config {
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        Config { enabled: true, drive: None, staging: home.join("Pictures").join("ZimaView phone backup"), keep_laptop_copy: false, camera_roll: false }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    /// backup | move | smart
    pub job: String,
    pub device: Option<i64>,
    pub done: u64,
    pub total: u64,
    pub bytes: u64,
    pub note: String,
    pub at: i64,
}

/// Files a backup copied, waiting for a yes to the smart features.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmartWait {
    pub root: PathBuf,
    pub rels: Vec<String>,
}

/// A name that says only what kind of phone it is.
pub fn generic_name(n: &str) -> bool {
    matches!(n.trim(), "" | "iPhone" | "iPad" | "Apple iPhone" | "Apple iPad")
}

/// A phone we have seen. `mode`: 0 ask, 1 automatic, 2 off.
#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub id: i64,
    pub key: String,
    pub name: String,
    pub maker: String,
    pub kind: String,
    pub mode: i64,
    pub usb_vid: Option<u32>,
    pub usb_pid: Option<u32>,
    pub first_seen: i64,
    pub last_seen: i64,
    pub last_backup: Option<i64>,
    pub baseline: bool,
    /// Media on the phone not yet backed up (None: not counted, or not connected).
    pub new_count: Option<u64>,
    pub new_bytes: Option<u64>,
    pub counted_at: Option<i64>,
}

/// Where a device's media lives now.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Spread {
    /// (count, bytes) still on the phone; None when not counted (phone away).
    pub phone: Option<(u64, u64)>,
    /// (count, bytes) waiting on the laptop.
    pub laptop: (u64, u64),
    /// Count already on the drive (ledger rows minus those still waiting).
    pub drive: u64,
}

/// A file copied to the laptop that still has to move to the drive.
#[derive(Debug, Clone, PartialEq)]
pub struct Staged {
    pub id: i64,
    pub rel: String,
    pub size: u64,
    pub sha256: String,
    pub device_id: Option<i64>,
    pub at: i64,
    /// Folder the file sits in now (None: the staging folder).
    pub src_root: Option<String>,
    /// Where it goes on the drive (None: the same as `rel`).
    pub dest_rel: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub id: i64,
    /// backup | move | smart
    pub kind: String,
    pub device_id: Option<i64>,
    /// drive | laptop
    pub dest: String,
    pub started: i64,
    pub finished: Option<i64>,
    pub copied: u64,
    pub skipped: u64,
    pub failed: u64,
    pub bytes: u64,
    pub note: Option<String>,
}

/// One move of a file's identity, written before the rekey so a crash can replay it.
#[derive(Debug, Clone, PartialEq)]
pub struct Journal {
    pub id: i64,
    pub old_ident: String,
    pub new_ident: String,
    pub old_path: String,
    pub new_path: String,
    pub size: i64,
    pub mtime: i64,
}

pub struct Store {
    c: Connection,
    dir: PathBuf,
}

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS devices (
  id INTEGER PRIMARY KEY, key TEXT NOT NULL UNIQUE,
  name TEXT NOT NULL, maker TEXT NOT NULL, kind TEXT NOT NULL,
  mode INTEGER NOT NULL DEFAULT 0,
  usb_vid INTEGER, usb_pid INTEGER,
  first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL, last_backup INTEGER,
  baseline INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS ledger (device_id INTEGER NOT NULL, obj_key TEXT NOT NULL, size INTEGER NOT NULL,
  at INTEGER NOT NULL, PRIMARY KEY (device_id, obj_key));
CREATE TABLE IF NOT EXISTS staged (id INTEGER PRIMARY KEY, rel TEXT NOT NULL UNIQUE COLLATE NOCASE,
  size INTEGER NOT NULL, sha256 TEXT NOT NULL, device_id INTEGER, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS runs (id INTEGER PRIMARY KEY, kind TEXT NOT NULL,
  device_id INTEGER, dest TEXT NOT NULL,
  started INTEGER NOT NULL, finished INTEGER, copied INTEGER NOT NULL DEFAULT 0,
  skipped INTEGER NOT NULL DEFAULT 0, failed INTEGER NOT NULL DEFAULT 0, bytes INTEGER NOT NULL DEFAULT 0, note TEXT);
CREATE TABLE IF NOT EXISTS moves (id INTEGER PRIMARY KEY, old_ident TEXT NOT NULL, new_ident TEXT NOT NULL,
  old_path TEXT NOT NULL, new_path TEXT NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
  done INTEGER NOT NULL DEFAULT 0);
"#;

/// Open (and create) `<data_dir>/backup.db`.
pub fn open(data_dir: &Path) -> Result<Store> {
    std::fs::create_dir_all(data_dir)?;
    let c = Connection::open(data_dir.join("backup.db"))?;
    c.busy_timeout(std::time::Duration::from_secs(30))?;
    c.execute_batch(SCHEMA)?;
    migrate(&c)?;
    Ok(Store { c, dir: data_dir.to_path_buf() })
}

/// Add a column an older backup.db lacks.
fn add_column(c: &Connection, table: &str, col: &str, decl: &str) -> Result<()> {
    let have: Vec<String> = c.prepare(&format!("PRAGMA table_info({table})"))?.query_map([], |r| r.get::<_, String>(1))?.collect::<Result<_, _>>()?;
    if have.iter().any(|h| h == col) {
        return Ok(());
    }
    match c.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {decl}"), []) {
        Ok(_) => Ok(()),
        // the app and the agent may both open an old file at once
        Err(e) if e.to_string().contains("duplicate column") => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn migrate(c: &Connection) -> Result<()> {
    add_column(c, "devices", "new_count", "INTEGER")?;
    add_column(c, "devices", "new_bytes", "INTEGER")?;
    add_column(c, "devices", "counted_at", "INTEGER")?;
    add_column(c, "staged", "src_root", "TEXT")?;
    add_column(c, "staged", "dest_rel", "TEXT")?;
    // look first: an update takes the write lock even when nothing matches
    const APPLE: &str = "kind='iphone' AND name IN ('Apple iPhone', 'Apple iPad')";
    if c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM devices WHERE {APPLE})"), [], |r| r.get::<_, bool>(0))? {
        c.execute(&format!("UPDATE devices SET name=substr(name, 7) WHERE {APPLE}"), [])?;
    }
    Ok(())
}

fn device_of(r: &rusqlite::Row) -> rusqlite::Result<Device> {
    Ok(Device {
        id: r.get(0)?,
        key: r.get(1)?,
        name: r.get(2)?,
        maker: r.get(3)?,
        kind: r.get(4)?,
        mode: r.get(5)?,
        usb_vid: r.get::<_, Option<i64>>(6)?.map(|v| v as u32),
        usb_pid: r.get::<_, Option<i64>>(7)?.map(|v| v as u32),
        first_seen: r.get(8)?,
        last_seen: r.get(9)?,
        last_backup: r.get(10)?,
        baseline: r.get::<_, i64>(11)? != 0,
        new_count: r.get::<_, Option<i64>>(12)?.map(|v| v as u64),
        new_bytes: r.get::<_, Option<i64>>(13)?.map(|v| v as u64),
        counted_at: r.get(14)?,
    })
}

const DEVICE_COLS: &str = "id, key, name, maker, kind, mode, usb_vid, usb_pid, first_seen, last_seen, last_backup, baseline, new_count, new_bytes, counted_at";

impl Store {
    pub fn data_dir(&self) -> &Path {
        &self.dir
    }

    fn kv_get<T: for<'de> Deserialize<'de>>(&self, k: &str) -> Result<Option<T>> {
        let v: Option<String> = self.c.query_row("SELECT v FROM kv WHERE k=?1", [k], |r| r.get(0)).optional()?;
        Ok(v.and_then(|s| serde_json::from_str(&s).ok()))
    }

    fn kv_set<T: Serialize>(&self, k: &str, v: &T) -> Result<()> {
        self.c.execute("INSERT INTO kv(k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v", params![k, serde_json::to_string(v)?])?;
        Ok(())
    }

    pub fn config(&self) -> Result<Config> {
        Ok(self.kv_get("config")?.unwrap_or_default())
    }

    pub fn set_config(&self, cfg: &Config) -> Result<()> {
        self.kv_set("config", cfg)
    }

    /// Add the phone or refresh its name and last-seen time.
    pub fn upsert_device(&self, d: &DeviceInfo) -> Result<Device> {
        let t = now();
        // a name the phone gave before beats a generic one
        let mut name = d.name.clone();
        if generic_name(&name) {
            let old: Option<String> = self.c.query_row("SELECT name FROM devices WHERE key=?1", [&d.key], |r| r.get(0)).optional()?;
            if let Some(old) = old.filter(|o| !generic_name(o)) {
                name = old;
            }
        }
        self.c.execute(
            "INSERT INTO devices(key, name, maker, kind, usb_vid, usb_pid, first_seen, last_seen) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT(key) DO UPDATE SET name=excluded.name, maker=excluded.maker, kind=excluded.kind,
               usb_vid=COALESCE(excluded.usb_vid, usb_vid), usb_pid=COALESCE(excluded.usb_pid, usb_pid), last_seen=excluded.last_seen",
            params![d.key, name, d.maker, d.kind, d.usb_vid, d.usb_pid, t],
        )?;
        Ok(self.c.query_row(&format!("SELECT {DEVICE_COLS} FROM devices WHERE key=?1"), [&d.key], device_of)?)
    }

    pub fn device(&self, id: i64) -> Result<Option<Device>> {
        Ok(self.c.query_row(&format!("SELECT {DEVICE_COLS} FROM devices WHERE id=?1"), [id], device_of).optional()?)
    }

    pub fn devices(&self) -> Result<Vec<Device>> {
        let mut st = self.c.prepare(&format!("SELECT {DEVICE_COLS} FROM devices ORDER BY last_seen DESC, id"))?;
        let rows = st.query_map([], device_of)?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn set_mode(&self, id: i64, mode: i64) -> Result<()> {
        self.c.execute("UPDATE devices SET mode=?1 WHERE id=?2", params![mode, id])?;
        Ok(())
    }

    /// Remove a phone and its ledger (it will look new next time).
    pub fn forget(&self, id: i64) -> Result<()> {
        self.c.execute("DELETE FROM ledger WHERE device_id=?1", [id])?;
        self.c.execute("DELETE FROM devices WHERE id=?1", [id])?;
        Ok(())
    }

    /// Forget a device by key when nothing was ever taken from it and nothing
    /// of it waits (a drive Windows listed as a phone). True if it was removed.
    pub fn forget_if_empty(&self, key: &str) -> Result<bool> {
        let Some(id) = self.c.query_row("SELECT id FROM devices WHERE key=?1", [key], |r| r.get::<_, i64>(0)).optional()? else { return Ok(false) };
        let used: i64 = self.c.query_row(
            "SELECT (SELECT COUNT(*) FROM ledger WHERE device_id=?1) + (SELECT COUNT(*) FROM staged WHERE device_id=?1)",
            [id],
            |r| r.get(0),
        )?;
        if used > 0 {
            return Ok(false);
        }
        self.forget(id)?;
        Ok(true)
    }

    /// The row for this PC's Camera Roll (made on first use, named after the PC).
    pub fn camera_device(&self) -> Result<Device> {
        let name = tv_core::exif::this_pc().unwrap_or_else(|| "This PC".into());
        self.upsert_device(&DeviceInfo { key: CAMERA_KEY.into(), name, maker: String::new(), kind: "camera".into(), usb_vid: None, usb_pid: None })
    }

    /// Media on the phone that a backup would take.
    pub fn set_counts(&self, id: i64, n: u64, bytes: u64) -> Result<()> {
        self.c.execute("UPDATE devices SET new_count=?1, new_bytes=?2, counted_at=?3 WHERE id=?4", params![n as i64, bytes as i64, now(), id])?;
        Ok(())
    }

    /// The phone left: its count is no longer known.
    pub fn clear_counts(&self, id: i64) -> Result<()> {
        self.c.execute("UPDATE devices SET new_count=NULL, new_bytes=NULL, counted_at=NULL WHERE id=?1", [id])?;
        Ok(())
    }

    /// Where this device's media is: phone, laptop, drive.
    pub fn device_spread(&self, id: i64) -> Result<Spread> {
        let phone = self
            .c
            .query_row("SELECT new_count, new_bytes, counted_at FROM devices WHERE id=?1", [id], |r| {
                Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<i64>>(2)?))
            })
            .optional()?
            .and_then(|(n, b, at)| at.map(|_| (n.unwrap_or(0) as u64, b.unwrap_or(0) as u64)));
        let laptop: (i64, i64) = self.c.query_row("SELECT COUNT(*), COALESCE(SUM(size), 0) FROM staged WHERE device_id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let taken: i64 = self.c.query_row("SELECT COUNT(*) FROM ledger WHERE device_id=?1", [id], |r| r.get(0))?;
        Ok(Spread { phone, laptop: (laptop.0 as u64, laptop.1 as u64), drive: (taken - laptop.0).max(0) as u64 })
    }

    pub fn ledger_has(&self, id: i64, key: &str) -> Result<bool> {
        Ok(self.c.query_row("SELECT 1 FROM ledger WHERE device_id=?1 AND obj_key=?2", params![id, key], |_| Ok(())).optional()?.is_some())
    }

    pub fn ledger_add(&self, id: i64, key: &str, size: u64) -> Result<()> {
        self.c.execute("INSERT OR REPLACE INTO ledger(device_id, obj_key, size, at) VALUES (?1, ?2, ?3, ?4)", params![id, key, size as i64, now()])?;
        Ok(())
    }

    /// "Skip what's on the phone now": mark these (key, size) as already taken.
    pub fn baseline(&self, id: i64, keys: &[(String, u64)]) -> Result<()> {
        let tx = self.c.unchecked_transaction()?;
        {
            let mut st = tx.prepare("INSERT OR IGNORE INTO ledger(device_id, obj_key, size, at) VALUES (?1, ?2, ?3, ?4)")?;
            let t = now();
            for (k, s) in keys {
                st.execute(params![id, k, *s as i64, t])?;
            }
        }
        tx.execute("UPDATE devices SET baseline=1 WHERE id=?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    /// Record a file waiting on the laptop (replaces a row with the same rel).
    pub fn staged_add(&self, rel: &str, size: u64, sha256: &str, device_id: Option<i64>) -> Result<()> {
        self.staged_add_from(rel, size, sha256, device_id, None, None)
    }

    /// Like `staged_add` for a file that sits outside the staging folder
    /// (`src_root`) and/or goes to another place on the drive (`dest_rel`).
    pub fn staged_add_from(&self, rel: &str, size: u64, sha256: &str, device_id: Option<i64>, src_root: Option<&str>, dest_rel: Option<&str>) -> Result<()> {
        self.c.execute(
            "INSERT OR REPLACE INTO staged(rel, size, sha256, device_id, at, src_root, dest_rel) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![rel, size as i64, sha256, device_id, now(), src_root, dest_rel],
        )?;
        Ok(())
    }

    /// Is a file with this `rel` already waiting?
    pub fn staged_has(&self, rel: &str) -> Result<bool> {
        Ok(self.c.query_row("SELECT 1 FROM staged WHERE rel=?1", [rel], |_| Ok(())).optional()?.is_some())
    }

    pub fn staged_list(&self) -> Result<Vec<Staged>> {
        let mut st = self.c.prepare("SELECT id, rel, size, sha256, device_id, at, src_root, dest_rel FROM staged ORDER BY id")?;
        let rows = st
            .query_map([], |r| {
                Ok(Staged {
                    id: r.get(0)?,
                    rel: r.get(1)?,
                    size: r.get::<_, i64>(2)? as u64,
                    sha256: r.get(3)?,
                    device_id: r.get(4)?,
                    at: r.get(5)?,
                    src_root: r.get(6)?,
                    dest_rel: r.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn staged_remove(&self, id: i64) -> Result<()> {
        self.c.execute("DELETE FROM staged WHERE id=?1", [id])?;
        Ok(())
    }

    /// (count, total bytes) of files waiting on the laptop.
    pub fn staged_totals(&self) -> Result<(u64, u64)> {
        let (n, b): (i64, i64) = self.c.query_row("SELECT COUNT(*), COALESCE(SUM(size), 0) FROM staged", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok((n as u64, b as u64))
    }

    pub fn run_start(&self, kind: &str, device_id: Option<i64>, dest: &str) -> Result<i64> {
        self.c.execute("INSERT INTO runs(kind, device_id, dest, started) VALUES (?1, ?2, ?3, ?4)", params![kind, device_id, dest, now()])?;
        Ok(self.c.last_insert_rowid())
    }

    pub fn run_finish(&self, id: i64, copied: u64, skipped: u64, failed: u64, bytes: u64, note: Option<&str>) -> Result<()> {
        self.c.execute(
            "UPDATE runs SET finished=?1, copied=?2, skipped=?3, failed=?4, bytes=?5, note=?6 WHERE id=?7",
            params![now(), copied as i64, skipped as i64, failed as i64, bytes as i64, note, id],
        )?;
        // a finished backup is the phone's last backup
        self.c.execute(
            "UPDATE devices SET last_backup=?1 WHERE id=(SELECT device_id FROM runs WHERE id=?2 AND kind='backup')",
            params![now(), id],
        )?;
        Ok(())
    }

    /// Newest runs first.
    pub fn runs(&self, limit: usize) -> Result<Vec<Run>> {
        let mut st = self.c.prepare(
            "SELECT id, kind, device_id, dest, started, finished, copied, skipped, failed, bytes, note FROM runs ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = st
            .query_map([limit as i64], |r| {
                Ok(Run {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    device_id: r.get(2)?,
                    dest: r.get(3)?,
                    started: r.get(4)?,
                    finished: r.get(5)?,
                    copied: r.get::<_, i64>(6)? as u64,
                    skipped: r.get::<_, i64>(7)? as u64,
                    failed: r.get::<_, i64>(8)? as u64,
                    bytes: r.get::<_, i64>(9)? as u64,
                    note: r.get(10)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Write a move to the journal (not done yet); returns its id.
    pub fn journal_add(&self, old_ident: &str, new_ident: &str, old_path: &str, new_path: &str, size: i64, mtime: i64) -> Result<i64> {
        self.c.execute(
            "INSERT INTO moves(old_ident, new_ident, old_path, new_path, size, mtime) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![old_ident, new_ident, old_path, new_path, size, mtime],
        )?;
        Ok(self.c.last_insert_rowid())
    }

    pub fn journal_done(&self, id: i64) -> Result<()> {
        self.c.execute("UPDATE moves SET done=1 WHERE id=?1", [id])?;
        Ok(())
    }

    /// Moves that were started but not finished.
    pub fn journal_open(&self) -> Result<Vec<Journal>> {
        let mut st = self.c.prepare("SELECT id, old_ident, new_ident, old_path, new_path, size, mtime FROM moves WHERE done=0 ORDER BY id")?;
        let rows = st
            .query_map([], |r| {
                Ok(Journal { id: r.get(0)?, old_ident: r.get(1)?, new_ident: r.get(2)?, old_path: r.get(3)?, new_path: r.get(4)?, size: r.get(5)?, mtime: r.get(6)? })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn status(&self) -> Result<Option<Status>> {
        self.kv_get("status")
    }

    pub fn set_status(&self, s: &Status) -> Result<()> {
        self.kv_set("status", s)
    }

    /// Keys of the phones plugged in now, as the agent last saw them (the
    /// Settings page reads this instead of opening every phone itself).
    pub fn set_connected(&self, keys: &[String]) -> Result<()> {
        self.kv_set("connected", &keys)
    }

    pub fn connected(&self) -> Result<Vec<String>> {
        Ok(self.kv_get("connected")?.unwrap_or_default())
    }

    /// Keys of the phones the agent is looking at right now.
    pub fn set_checking(&self, keys: &[String]) -> Result<()> {
        self.kv_set("checking", &keys)
    }

    pub fn checking(&self) -> Result<Vec<String>> {
        Ok(self.kv_get("checking")?.unwrap_or_default())
    }

    /// How far the running count of a phone's new files is: its key, per mille.
    pub fn set_check_progress(&self, p: Option<(&str, u32)>) -> Result<()> {
        self.kv_set("check_progress", &p)
    }

    pub fn check_progress(&self) -> Result<Option<(String, u32)>> {
        Ok(self.kv_get::<Option<(String, u32)>>("check_progress")?.flatten())
    }

    /// What waits for a yes before the smart features run.
    pub fn smart_wait(&self) -> Result<Vec<SmartWait>> {
        Ok(self.kv_get("smart_wait")?.unwrap_or_default())
    }

    pub fn add_smart_wait(&self, root: &Path, rels: &[String]) -> Result<()> {
        let mut all = self.smart_wait()?;
        let i = all.iter().position(|w| w.root == root).unwrap_or_else(|| {
            all.push(SmartWait { root: root.to_path_buf(), rels: Vec::new() });
            all.len() - 1
        });
        let mut have: std::collections::HashSet<String> = all[i].rels.iter().cloned().collect();
        all[i].rels.extend(rels.iter().filter(|r| have.insert((*r).clone())).cloned());
        self.kv_set("smart_wait", &all)
    }

    pub fn clear_smart_wait(&self) -> Result<()> {
        self.c.execute("DELETE FROM kv WHERE k='smart_wait'", [])?;
        Ok(())
    }

    pub fn clear_status(&self) -> Result<()> {
        self.c.execute("DELETE FROM kv WHERE k='status'", [])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tvb-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn info(key: &str) -> DeviceInfo {
        DeviceInfo { key: key.into(), name: "Pixel".into(), maker: "Google".into(), kind: "android".into(), usb_vid: Some(0x18d1), usb_pid: Some(0x4ee1) }
    }

    #[test]
    fn config_and_status_round_trip() {
        let d = tmp("cfg");
        let s = open(&d).unwrap();
        assert!(s.config().unwrap().enabled, "on by default");
        let cfg = Config {
            enabled: true,
            drive: Some(DriveRef { volume: "\\\\?\\Volume{x}\\".into(), rel: "Photos".into(), marker: "m".into(), label: "Backup".into() }),
            staging: PathBuf::from("C:\\stage"),
            keep_laptop_copy: true,
            camera_roll: true,
        };
        s.set_config(&cfg).unwrap();
        assert_eq!(s.config().unwrap(), cfg);
        assert!(s.status().unwrap().is_none());
        let st = Status { job: "backup".into(), device: Some(1), done: 2, total: 5, bytes: 9, note: "x".into(), at: 7 };
        s.set_status(&st).unwrap();
        assert_eq!(s.status().unwrap(), Some(st));
        s.clear_status().unwrap();
        assert!(s.status().unwrap().is_none());
        drop(s);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn old_file_is_migrated_and_spread_counts() {
        let d = tmp("mig");
        {
            // a backup.db from before the count and src_root columns
            let c = Connection::open(d.join("backup.db")).unwrap();
            c.execute_batch(
                "CREATE TABLE devices (id INTEGER PRIMARY KEY, key TEXT NOT NULL UNIQUE, name TEXT NOT NULL, maker TEXT NOT NULL, kind TEXT NOT NULL,
                   mode INTEGER NOT NULL DEFAULT 0, usb_vid INTEGER, usb_pid INTEGER, first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL,
                   last_backup INTEGER, baseline INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO devices(key, name, maker, kind, first_seen, last_seen) VALUES ('K', 'Old', 'M', 'android', 1, 2);
                 CREATE TABLE staged (id INTEGER PRIMARY KEY, rel TEXT NOT NULL UNIQUE COLLATE NOCASE, size INTEGER NOT NULL, sha256 TEXT NOT NULL,
                   device_id INTEGER, at INTEGER NOT NULL);
                 INSERT INTO staged(rel, size, sha256, device_id, at) VALUES ('a.jpg', 5, 'h', 1, 3);",
            )
            .unwrap();
        }
        let s = open(&d).unwrap();
        let _ = open(&d).unwrap(); // a second open is fine
        let dev = s.devices().unwrap().remove(0);
        assert_eq!((dev.name.as_str(), dev.new_count, dev.counted_at), ("Old", None, None));
        let st = s.staged_list().unwrap();
        assert_eq!((st[0].src_root.clone(), st[0].dest_rel.clone()), (None, None));

        // no count yet: the phone part is unknown
        assert_eq!(s.device_spread(dev.id).unwrap(), Spread { phone: None, laptop: (1, 5), drive: 0 });
        s.ledger_add(dev.id, "a.jpg|5", 5).unwrap();
        s.ledger_add(dev.id, "b.jpg|7", 7).unwrap();
        s.ledger_add(dev.id, "c.jpg|9", 9).unwrap();
        s.set_counts(dev.id, 12, 3456).unwrap();
        assert_eq!(s.device_spread(dev.id).unwrap(), Spread { phone: Some((12, 3456)), laptop: (1, 5), drive: 2 });
        assert_eq!(s.device(dev.id).unwrap().unwrap().new_bytes, Some(3456));
        s.set_counts(dev.id, 0, 0).unwrap();
        assert_eq!(s.device_spread(dev.id).unwrap().phone, Some((0, 0)));
        s.clear_counts(dev.id).unwrap();
        assert_eq!(s.device_spread(dev.id).unwrap().phone, None);
        assert_eq!(s.device_spread(999).unwrap(), Spread::default());
        drop(s);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_generic_name_does_not_replace_a_real_one() {
        let d = tmp("name");
        let s = open(&d).unwrap();
        let phone = |name: &str| DeviceInfo { name: name.into(), maker: "Apple Inc.".into(), kind: "iphone".into(), ..info("I") };
        let a = s.upsert_device(&phone("Sam\u{2019}s iPhone")).unwrap();
        let b = s.upsert_device(&phone("iPhone")).unwrap();
        assert_eq!((b.id, b.name.as_str()), (a.id, "Sam\u{2019}s iPhone"));
        let c = s.upsert_device(&DeviceInfo { key: "J".into(), ..phone("Apple iPhone") }).unwrap();
        assert_eq!(s.upsert_device(&DeviceInfo { key: "J".into(), ..phone("Kim's iPhone") }).unwrap().name, "Kim's iPhone");
        // an old row loses the maker's name on open
        s.c.execute("UPDATE devices SET name='Apple iPhone' WHERE id=?1", [c.id]).unwrap();
        drop(s);
        let s = open(&d).unwrap();
        assert_eq!(s.device(c.id).unwrap().unwrap().name, "iPhone");
        drop(s);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn smart_wait_merges_by_root() {
        let d = tmp("smart");
        let s = open(&d).unwrap();
        assert!(s.smart_wait().unwrap().is_empty());
        s.add_smart_wait(Path::new("a"), &["1".into(), "2".into()]).unwrap();
        s.add_smart_wait(Path::new("b"), &["1".into()]).unwrap();
        s.add_smart_wait(Path::new("a"), &["2".into(), "3".into(), "3".into()]).unwrap();
        let w = s.smart_wait().unwrap();
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].rels, ["1", "2", "3"]);
        s.clear_smart_wait().unwrap();
        assert!(s.smart_wait().unwrap().is_empty());
        drop(s);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn forget_if_empty_keeps_used_devices() {
        let d = tmp("fie");
        let s = open(&d).unwrap();
        let a = s.upsert_device(&info("USED")).unwrap();
        s.upsert_device(&info("EMPTY")).unwrap();
        s.ledger_add(a.id, "k", 1).unwrap();
        assert!(!s.forget_if_empty("USED").unwrap());
        assert!(!s.forget_if_empty("NOPE").unwrap());
        assert!(s.forget_if_empty("EMPTY").unwrap());
        assert_eq!(s.devices().unwrap().len(), 1);
        let c = s.camera_device().unwrap();
        assert_eq!((c.key.as_str(), c.kind.as_str(), c.mode), (CAMERA_KEY, "camera", 0));
        assert_eq!(s.camera_device().unwrap().id, c.id);
        drop(s);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn devices_ledger_staged_runs_journal() {
        let d = tmp("db");
        let s = open(&d).unwrap();
        let a = s.upsert_device(&info("A")).unwrap();
        let a2 = s.upsert_device(&DeviceInfo { name: "Pixel 8".into(), ..info("A") }).unwrap();
        assert_eq!(a.id, a2.id);
        assert_eq!(a2.name, "Pixel 8");
        assert_eq!(a2.mode, 0);
        assert_eq!(a2.usb_vid, Some(0x18d1));
        let b = s.upsert_device(&info("B")).unwrap();
        assert_eq!(s.devices().unwrap().len(), 2);
        s.set_mode(a.id, 1).unwrap();
        assert_eq!(s.device(a.id).unwrap().unwrap().mode, 1);

        assert!(!s.ledger_has(a.id, "k1").unwrap());
        s.ledger_add(a.id, "k1", 10).unwrap();
        assert!(s.ledger_has(a.id, "k1").unwrap());
        assert!(!s.ledger_has(b.id, "k1").unwrap());
        s.baseline(b.id, &[("x".into(), 1), ("y".into(), 2)]).unwrap();
        assert!(s.ledger_has(b.id, "y").unwrap());
        assert!(s.device(b.id).unwrap().unwrap().baseline);

        s.staged_add("Photos from 2026/IMG_1.HEIC", 100, "aa", Some(a.id)).unwrap();
        s.staged_add("Photos from 2026/IMG_2.HEIC", 50, "bb", None).unwrap();
        assert_eq!(s.staged_totals().unwrap(), (2, 150));
        let l = s.staged_list().unwrap();
        assert_eq!(l[0].rel, "Photos from 2026/IMG_1.HEIC");
        s.staged_remove(l[0].id).unwrap();
        assert_eq!(s.staged_totals().unwrap(), (1, 50));

        let r = s.run_start("backup", Some(a.id), "drive").unwrap();
        s.run_finish(r, 3, 1, 2, 999, Some("two failed")).unwrap();
        let runs = s.runs(8).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!((runs[0].copied, runs[0].skipped, runs[0].failed, runs[0].bytes), (3, 1, 2, 999));
        assert_eq!(runs[0].note.as_deref(), Some("two failed"));
        assert!(s.device(a.id).unwrap().unwrap().last_backup.is_some());

        let j = s.journal_add("v|a", "w|a", "C:\\a", "D:\\a", 5, 6).unwrap();
        assert_eq!(s.journal_open().unwrap().len(), 1);
        s.journal_done(j).unwrap();
        assert!(s.journal_open().unwrap().is_empty());

        s.forget(a.id).unwrap();
        assert!(!s.ledger_has(a.id, "k1").unwrap());
        assert_eq!(s.devices().unwrap().len(), 1);
        drop(s);
        let _ = std::fs::remove_dir_all(&d);
    }
}

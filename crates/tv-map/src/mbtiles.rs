//! Local MBTiles store (SQLite). `tv-map-fetch` writes the offline basemap here.

use anyhow::Result;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::io::Read;
use std::path::Path;
use std::sync::Mutex;

pub struct MbTiles {
    conn: Mutex<Connection>,
    pub max_zoom: u8,
}

pub const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS metadata (name TEXT PRIMARY KEY, value TEXT);
    CREATE TABLE IF NOT EXISTS tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);
    CREATE UNIQUE INDEX IF NOT EXISTS tile_index ON tiles (zoom_level, tile_column, tile_row);";

/// MBTiles rows are TMS (y flipped).
pub fn tms(z: u8, y: u32) -> u32 {
    (1u32 << z) - 1 - y
}

pub fn gunzip_if_needed(b: Vec<u8>) -> Result<Vec<u8>> {
    if b.len() > 2 && b[0] == 0x1f && b[1] == 0x8b {
        let mut out = Vec::with_capacity(b.len() * 3);
        flate2::read::GzDecoder::new(&b[..]).read_to_end(&mut out)?;
        Ok(out)
    } else {
        Ok(b)
    }
}

impl MbTiles {
    pub fn open(path: &Path) -> Result<Self> {
        let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        let max_zoom: Option<i64> = c.query_row("SELECT max(zoom_level) FROM tiles", [], |r| r.get(0)).optional()?.flatten();
        Ok(Self { conn: Mutex::new(c), max_zoom: max_zoom.unwrap_or(0) as u8 })
    }

    pub fn get(&self, z: u8, x: u32, y: u32) -> Result<Option<Vec<u8>>> {
        let raw: Option<Vec<u8>> = {
            let c = self.conn.lock().unwrap();
            let mut st = c.prepare_cached("SELECT tile_data FROM tiles WHERE zoom_level=?1 AND tile_column=?2 AND tile_row=?3")?;
            st.query_row(params![z, x, tms(z, y)], |r| r.get(0)).optional()?
        };
        raw.map(gunzip_if_needed).transpose()
    }
}

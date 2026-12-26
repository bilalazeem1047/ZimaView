//! Real local times. `media.taken` is true UTC; `media.tz_offset_s` is the
//! UTC offset (DST aware) where and when the photo was taken, so the UI can
//! show the wall-clock date the photographer saw.
//!
//! The zone comes from the photo's own GPS position (offline polygon lookup,
//! tzf-rs + chrono-tz, no network). Photos without GPS borrow the zone of the
//! nearest-in-time photo that has one: one pass over the rows sorted by
//! time with two pointers. EXIF times are the camera's local clock: they are
//! converted with OffsetTimeOriginal when the camera wrote it, else with
//! that zone.

use chrono::{DateTime, LocalResult, Offset, TimeZone};
use chrono_tz::Tz;
use rusqlite::{params, Connection};
use std::path::PathBuf;
use std::sync::OnceLock;

struct Zones {
    finder: tzf_rs::DefaultFinder,
    /// Finder index -> parsed zone.
    tz: Vec<Option<Tz>>,
}

fn zones() -> &'static Zones {
    static Z: OnceLock<Zones> = OnceLock::new();
    Z.get_or_init(|| {
        let finder = tzf_rs::DefaultFinder::new();
        let tz = finder.timezonenames().iter().map(|n| n.parse::<Tz>().ok()).collect();
        Zones { finder, tz }
    })
}

/// Where a point is: an IANA zone, or (open sea, unknown names) the nautical
/// zone from the longitude.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Zone {
    Iana(Tz),
    Fixed(i32),
}

pub fn zone_at(lat: f64, lon: f64) -> Zone {
    let z = zones();
    match z.finder.get_tz_index(lon, lat).and_then(|i| z.tz.get(i).copied().flatten()) {
        Some(tz) => Zone::Iana(tz),
        None => Zone::Fixed(((lon / 15.0).round() as i32).clamp(-12, 14) * 3600),
    }
}

/// UTC offset in seconds of `zone` at the UTC instant `utc`.
pub fn offset_at(zone: Zone, utc: i64) -> i32 {
    match zone {
        Zone::Fixed(s) => s,
        Zone::Iana(tz) => DateTime::from_timestamp(utc, 0)
            .map(|d| tz.offset_from_utc_datetime(&d.naive_utc()).fix().local_minus_utc())
            .unwrap_or(0),
    }
}

/// This computer's zone, for libraries with no GPS at all.
fn system_offset(utc: i64) -> i32 {
    DateTime::from_timestamp(utc, 0).map(|d| chrono::Local.offset_from_utc_datetime(&d.naive_utc()).local_minus_utc()).unwrap_or(0)
}

/// A wall-clock time (unix seconds as if local were UTC) in `zone` to UTC.
/// Ambiguous (clocks going back): the earlier. Skipped (clocks going
/// forward): read with the offset from just before the gap.
pub fn local_to_utc(zone: Zone, local: i64) -> i64 {
    match zone {
        Zone::Fixed(s) => local - s as i64,
        Zone::Iana(tz) => {
            let Some(n) = DateTime::from_timestamp(local, 0).map(|d| d.naive_utc()) else { return local };
            match tz.from_local_datetime(&n) {
                LocalResult::Single(d) | LocalResult::Ambiguous(d, _) => d.timestamp(),
                LocalResult::None => local - offset_at(zone, local - 86_400) as i64,
            }
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Report {
    pub rows: usize,
    pub with_gps: usize,
    pub updated: usize,
    pub exif_backfilled: usize,
    pub load_ms: u128,
    pub pass_ms: u128,
    pub write_ms: u128,
}

/// Sets `tz_offset_s` on every row (and `taken` of EXIF-dated rows) from
/// GPS zones. O(n) after the sorted read; writes only rows that change.
/// The owner's values (`user_meta`) go in first, in the same transaction:
/// their places give the zones, and a date of theirs is left as it is.
pub fn assign_offsets(c: &mut Connection) -> anyhow::Result<Report> {
    let _ = zones(); // build the lookup before the database is held
    crate::user_meta::atomic(c, assign)
}

fn assign(c: &Connection) -> anyhow::Result<Report> {
    crate::db::apply_user_meta(c)?;
    let mut rep = Report::default();
    let t0 = std::time::Instant::now();
    struct Row {
        id: i64,
        taken: i64,
        size: i64,
        gps: Option<(f64, f64)>,
        exif_local: Option<i64>,
        exif_off: Option<i32>,
        off: Option<i32>,
        exif: bool,
        fixed: bool,
    }
    let rows: Vec<Row> = c
        .prepare(
            "SELECT id, taken, size, lat, lon, exif_local, exif_off, tz_offset_s, taken_src,
                EXISTS (SELECT 1 FROM user_meta u WHERE u.root_id = media.root_id AND u.rel_path = media.rel_path
                        AND u.taken IS NOT NULL AND u.tz_off IS NOT NULL)
             FROM media ORDER BY taken, id",
        )?
        .query_map([], |r| {
            let (lat, lon): (Option<f64>, Option<f64>) = (r.get(3)?, r.get(4)?);
            Ok(Row {
                id: r.get(0)?,
                taken: r.get(1)?,
                size: r.get(2)?,
                gps: lat.zip(lon),
                exif_local: r.get(5)?,
                exif_off: r.get(6)?,
                off: r.get(7)?,
                exif: r.get::<_, String>(8)? == "exif",
                fixed: r.get(9)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    rep.rows = rows.len();
    rep.load_ms = t0.elapsed().as_millis();

    let t1 = std::time::Instant::now();
    // zones of the rows that have GPS, in time order
    let gps: Vec<(i64, Zone)> = rows.iter().filter_map(|r| r.gps.map(|(la, lo)| (r.taken, zone_at(la, lo)))).collect();
    rep.with_gps = gps.len();
    let mut changes: Vec<(i64, i64, i32, i64)> = Vec::new(); // id, taken, offset, size
    let mut j = 0usize; // gps[j] is the last GPS row at or before the current time
    for r in &rows {
        let zone = match r.gps {
            Some((la, lo)) => Some(zone_at(la, lo)),
            None if gps.is_empty() => None,
            None => {
                while j + 1 < gps.len() && gps[j + 1].0 <= r.taken {
                    j += 1;
                }
                let before = gps[j];
                let after = gps.get(j + 1).copied();
                Some(match after {
                    Some(a) if before.0 > r.taken || (a.0 - r.taken) < (r.taken - before.0) => a.1,
                    _ => before.1,
                })
            }
        };
        let (taken, off) = match (r.exif, r.exif_local, r.exif_off) {
            (true, Some(local), Some(o)) => (local - o as i64, o),
            (true, Some(local), None) => {
                let utc = match zone {
                    Some(z) => local_to_utc(z, local),
                    None => local - system_offset(local) as i64,
                };
                (utc, zone.map(|z| offset_at(z, utc)).unwrap_or_else(|| system_offset(utc)))
            }
            _ => (r.taken, zone.map(|z| offset_at(z, r.taken)).unwrap_or_else(|| system_offset(r.taken))),
        };
        if !r.fixed && (taken != r.taken || Some(off) != r.off) {
            changes.push((r.id, taken, off, r.size));
        }
    }
    rep.pass_ms = t1.elapsed().as_millis();

    let t2 = std::time::Instant::now();
    {
        // (a made file keeps its own key)
        let mut up = c.prepare(
            "UPDATE media SET taken=?2, tz_offset_s=?3, dedupe_key = CASE WHEN dedupe_key LIKE 'made:%' THEN dedupe_key ELSE ?4 END WHERE id=?1",
        )?;
        let mut off_only = c.prepare("UPDATE media SET tz_offset_s=?2 WHERE id=?1")?;
        let mut key = c.prepare("SELECT dedupe_key FROM media WHERE id=?1")?;
        let old: std::collections::HashMap<i64, i64> = rows.iter().map(|r| (r.id, r.taken)).collect();
        for (id, taken, off, size) in &changes {
            if old.get(id) == Some(taken) {
                off_only.execute(params![id, off])?;
            } else {
                let was: String = key.query_row([id], |r| r.get(0))?;
                up.execute(params![id, taken, off, format!("{size}:{taken}")])?;
                // a lock or people edit follows the row to its new key
                crate::user_meta::carry_key(c, *id, &was)?;
            }
        }
    }
    rep.updated = changes.len();
    rep.write_ms = t2.elapsed().as_millis();
    Ok(rep)
}

/// One-off upgrade of a library scanned before time zones existed: EXIF
/// dates for rows that fell back to the file time (JPEGs only, reading just
/// their heads), then offsets for every row. The EXIF part waits for the
/// drive if it isn't connected; offsets are computed either way.
pub fn migrate(c: &mut Connection) -> anyhow::Result<Option<Report>> {
    let exif_done: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let missing: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM media WHERE tz_offset_s IS NULL)", [], |r| r.get(0))?;
    if exif_done >= 1 && !missing {
        return Ok(None);
    }
    let mut backfilled = 0;
    if exif_done < 1 {
        let rows: Vec<(i64, String, String, String, String)> = c
            .prepare(
                "SELECT m.id, r.volume, r.rel, r.last_path, m.rel_path FROM media m JOIN roots r ON r.id = m.root_id
                 WHERE m.taken_src = 'mtime' AND m.is_video = 0
                   AND NOT EXISTS (SELECT 1 FROM user_meta u WHERE u.root_id = m.root_id AND u.rel_path = m.rel_path AND u.taken IS NOT NULL)",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .collect::<Result<_, _>>()?;
        let mut roots: std::collections::HashMap<(String, String, String), Option<PathBuf>> = Default::default();
        let mut all_reachable = true;
        let mut found = Vec::new();
        for (id, vol, rel, last, path) in rows {
            let root = roots
                .entry((vol.clone(), rel.clone(), last.clone()))
                .or_insert_with(|| crate::volume::current_root(&vol, &rel, &last))
                .clone();
            let Some(root) = root else {
                all_reachable = false;
                continue;
            };
            let p = root.join(&path);
            let jpeg = {
                use std::io::Read;
                let mut b = [0u8; 2];
                std::fs::File::open(&p).and_then(|mut f| f.read_exact(&mut b)).is_ok() && b == [0xFF, 0xD8]
            };
            if !jpeg {
                continue;
            }
            if let Some((local, off)) = crate::jpeg_orient::exif_time(&p) {
                found.push((id, local, off));
            }
        }
        let tx = c.transaction()?;
        for (id, local, off) in &found {
            tx.execute(
                "UPDATE media SET taken_src='exif', exif_local=?2, exif_off=?3, taken=?4 WHERE id=?1",
                params![id, local, off, local - off.unwrap_or(0) as i64],
            )?;
        }
        if all_reachable {
            tx.execute_batch("PRAGMA user_version = 1")?;
        }
        tx.commit()?;
        backfilled = found.len();
    }
    let mut rep = assign_offsets(c)?;
    rep.exif_backfilled = backfilled;
    Ok(Some(rep))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_and_dst() {
        let karachi = zone_at(24.86, 67.01);
        assert_eq!(karachi, Zone::Iana(chrono_tz::Asia::Karachi));
        assert_eq!(offset_at(karachi, 1_700_000_000), 5 * 3600);
        let ny = zone_at(40.71, -74.0);
        assert_eq!(offset_at(ny, 1_689_000_000), -4 * 3600); // July: EDT
        assert_eq!(offset_at(ny, 1_700_000_000), -5 * 3600); // November: EST
        // 2023-07-10 12:00 local in New York = 16:00 UTC
        assert_eq!(local_to_utc(ny, 1_688_990_400), 1_689_004_800);
        // middle of the Atlantic
        assert!(matches!(zone_at(30.0, -40.0), Zone::Fixed(_) | Zone::Iana(_)));
    }

    #[test]
    fn nearest_gps_row_lends_its_zone() {
        let d = std::env::temp_dir().join(format!("tvtz-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut c = crate::db::open(&d.join("library.db")).unwrap();
        c.execute("INSERT INTO roots(id, volume, rel, last_path) VALUES (1, 'v', '', 'X:\\none')", []).unwrap();
        let add = |c: &Connection, id: i64, taken: i64, src: &str, gps: Option<(f64, f64)>, exif: Option<(i64, Option<i32>)>| {
            c.execute(
                "INSERT INTO media(id, root_id, rel_path, size, mtime, is_video, match_kind, taken, taken_src, lat, lon,
                    exif_local, exif_off, dedupe_key, seen_gen)
                 VALUES (?1, 1, ?1 || '.jpg', 10, 0, 0, 'exact', ?2, ?3, ?4, ?5, ?6, ?7, 'k', 1)",
                params![id, taken, src, gps.map(|g| g.0), gps.map(|g| g.1), exif.map(|e| e.0), exif.and_then(|e| e.1)],
            )
            .unwrap();
        };
        let t = 1_700_000_000;
        add(&c, 1, t, "json", Some((24.86, 67.01)), None); // Karachi
        add(&c, 2, t + 100, "json", None, None); // near Karachi
        add(&c, 3, t + 90_000, "json", Some((40.71, -74.0)), None); // New York, a day later
        add(&c, 4, t + 89_000, "json", None, None); // nearer to New York
        add(&c, 5, t + 89_500, "exif", None, Some((t + 89_500, None))); // camera clock, no offset
        add(&c, 6, t + 50, "exif", None, Some((t + 50, Some(3600)))); // camera wrote +01:00
        let rep = assign_offsets(&mut c).unwrap();
        assert_eq!(rep.with_gps, 2);
        let off = |id: i64| c.query_row("SELECT tz_offset_s, taken FROM media WHERE id=?1", [id], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, i64>(1)?))).unwrap();
        assert_eq!(off(1).0, 18_000);
        assert_eq!(off(2).0, 18_000);
        assert_eq!(off(4).0, -18_000);
        assert_eq!(off(5), (-18_000, t + 89_500 + 18_000)); // local NY clock to UTC
        assert_eq!(off(6), (3600, t + 50 - 3600));
        // idempotent
        assert_eq!(assign_offsets(&mut c).unwrap().updated, 0);
        drop(c);
        let _ = std::fs::remove_dir_all(&d);
    }
}

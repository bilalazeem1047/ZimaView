//! Geotagged media from the library database.

use anyhow::Result;

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug)]
pub struct GeoPoint {
    pub id: i64,
    /// Web Mercator, 0..1 (x east, y south)
    pub wx: f64,
    pub wy: f64,
    pub taken: i64,
}

pub fn lonlat_to_world(lon: f64, lat: f64) -> (f64, f64) {
    let lat = lat.clamp(-85.051_128, 85.051_128).to_radians();
    let x = (lon + 180.0) / 360.0;
    let y = (1.0 - (lat.tan() + 1.0 / lat.cos()).ln() / std::f64::consts::PI) / 2.0;
    (x.rem_euclid(1.0), y)
}

pub fn world_to_lonlat(x: f64, y: f64) -> (f64, f64) {
    let lon = x * 360.0 - 180.0;
    let n = std::f64::consts::PI * (1.0 - 2.0 * y);
    (lon, n.sinh().atan().to_degrees())
}

pub fn default_db() -> PathBuf {
    tv_core::db::default_dir().join("library.db")
}
/// Where the offline map archives (*.pmtiles) live.
pub fn default_map_dir() -> PathBuf {
    tv_core::db::default_dir().join("map")
}

/// Every non-trashed geotagged item (one per dedupe_key, so copies in several Takeout roots count once), skipping the 0,0 placeholder Takeout writes for "no location".
pub fn load(db: &Path) -> Result<Vec<GeoPoint>> {
    let c = tv_core::db::open_reader(db)?;
    let mut st = c.prepare(&format!(
        "SELECT min(id), lat, lon, taken FROM media
         WHERE lat IS NOT NULL AND lon IS NOT NULL AND trashed = 0 AND live_of IS NULL AND {}
           AND NOT EXISTS (SELECT 1 FROM locked lk WHERE lk.media_key = media.dedupe_key)
           AND NOT EXISTS (SELECT 1 FROM binned b WHERE b.root_id = media.root_id AND b.rel_path = media.rel_path)
           AND NOT (abs(lat) < 1e-6 AND abs(lon) < 1e-6)
           AND lat BETWEEN -90 AND 90 AND lon BETWEEN -180 AND 180
         GROUP BY dedupe_key",
        // (before the grouping: the id is a copy that shows)
        tv_core::db::shown("media")
    ))?;
    let rows = st.query_map([], |r| {
        let (lat, lon): (f64, f64) = (r.get(1)?, r.get(2)?);
        let (wx, wy) = lonlat_to_world(lon, lat);
        Ok(GeoPoint { id: r.get(0)?, wx, wy, taken: r.get(3)? })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

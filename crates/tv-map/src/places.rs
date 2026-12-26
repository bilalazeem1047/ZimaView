//! Place names for search: which towns, cities, neighbourhoods and regions
//! each geotagged item lies in or near, read from the offline map's place
//! labels (no network).

use crate::mvt::GeomType;
use crate::points::GeoPoint;
use crate::tiles::Sources;
use std::collections::{HashMap, HashSet};

/// Lower-case place name -> (the name as written, ids of the items there).
#[derive(Default)]
pub struct PlaceIndex {
    pub names: HashMap<String, (String, Vec<i64>)>,
    /// Lower-case name -> where the biggest place of that name is (world x, y).
    pub centres: HashMap<String, (f64, f64)>,
}

impl PlaceIndex {
    /// The items within `radius` metres of the place.
    pub fn within(&self, name: &str, radius: f64, points: &[GeoPoint]) -> HashSet<i64> {
        let Some(&(x, y)) = self.centres.get(name) else { return HashSet::new() };
        // in world units, at the place's latitude
        let r = radius / metres(y);
        points.iter().filter(|p| (p.wx - x).powi(2) + (p.wy - y).powi(2) <= r * r).map(|p| p.id).collect()
    }
}

struct Place {
    name: String,
    wx: f64,
    wy: f64,
    rank: u8,
    pop: f32,
}

type Key = (u8, u32, u32);

fn tile_of(z: u8, wx: f64, wy: f64) -> Key {
    let n = (1u32 << z) as f64;
    (z, (wx.clamp(0.0, 0.999_999) * n) as u32, (wy.clamp(0.0, 0.999_999) * n) as u32)
}

fn around((z, x, y): Key) -> impl Iterator<Item = Key> {
    let n = 1i64 << z;
    (-1i64..=1).flat_map(move |dy| (-1i64..=1).map(move |dx| (x as i64 + dx, y as i64 + dy))).filter(move |(_, y)| *y >= 0 && *y < n).map(move |(x, y)| (z, x.rem_euclid(n) as u32, y as u32))
}

/// The place labels of a source tile, in world coordinates.
fn labels(src: &Sources, key: Key) -> Vec<Place> {
    let Some(((sz, sx, sy), tile)) = src.source_for(key) else { return Vec::new() };
    let Some(l) = tile.layer("places") else { return Vec::new() };
    let n = (1u32 << sz) as f64;
    let mut out = Vec::new();
    for f in l.features.iter().filter(|f| f.kind == GeomType::Point) {
        let Some(p) = f.parts.first().and_then(|p| p.first()) else { continue };
        let rank = match l.kind(f) {
            "region" | "state" => 1,
            "locality" | "city" | "town" | "village" => 2,
            "neighbourhood" | "macrohood" | "microhood" | "suburb" | "hamlet" => 3,
            _ => continue,
        };
        let Some(name) = l.str(f, "name:en").or_else(|| l.str(f, "name")) else { continue };
        let wx = (sx as f64 + p[0] as f64 / l.extent as f64) / n;
        let wy = (sy as f64 + p[1] as f64 / l.extent as f64) / n;
        let pop = l.num(f, "population_rank").or_else(|| l.num(f, "pmap:population_rank")).unwrap_or(0.0) as f32;
        out.push(Place { name: name.to_owned(), wx, wy, rank, pop });
    }
    out
}

/// Metres per world unit at this latitude (Web Mercator).
fn metres(wy: f64) -> f64 {
    let lat = (std::f64::consts::PI * (1.0 - 2.0 * wy)).sinh().atan();
    40_075_016.0 * lat.cos()
}

/// Build the index for `points` (slow: run off the UI thread).
pub fn build(src: &Sources, points: &[GeoPoint]) -> PlaceIndex {
    let mut idx = PlaceIndex::default();
    if src.is_empty() || points.is_empty() {
        return idx;
    }
    // towns and neighbourhoods from detailed tiles, cities and regions from coarse ones
    let fine_z = src.max_zoom().min(12);
    let coarse_z = 7u8.min(fine_z);
    let mut cache: HashMap<Key, Vec<Place>> = HashMap::new();
    let mut by_tile: HashMap<Key, Vec<&GeoPoint>> = HashMap::new();
    let mut biggest: HashMap<String, (f32, std::cmp::Reverse<u8>)> = HashMap::new();
    for p in points {
        by_tile.entry(tile_of(fine_z, p.wx, p.wy)).or_default().push(p);
    }
    let add = |idx: &mut PlaceIndex, name: &str, id: i64| {
        let e = idx.names.entry(name.to_lowercase()).or_insert_with(|| (name.to_owned(), Vec::new()));
        if e.1.last() != Some(&id) {
            e.1.push(id);
        }
    };
    for (key, pts) in by_tile {
        let mut near: Vec<&Place> = Vec::new();
        let mut seen = HashSet::new();
        for k in around(key).chain(around(tile_of(coarse_z, pts[0].wx, pts[0].wy))) {
            cache.entry(k).or_insert_with(|| {
                let found = labels(src, k);
                for pl in &found {
                    // the most people, then the wider kind
                    let size = (pl.pop, std::cmp::Reverse(pl.rank));
                    let name = pl.name.to_lowercase();
                    if biggest.get(&name).is_none_or(|b| size > *b) {
                        biggest.insert(name.clone(), size);
                        idx.centres.insert(name, (pl.wx, pl.wy));
                    }
                }
                found
            });
        }
        for k in around(key).chain(around(tile_of(coarse_z, pts[0].wx, pts[0].wy))) {
            for pl in &cache[&k] {
                if seen.insert((pl.name.as_str(), (pl.wx * 1e6) as i64, (pl.wy * 1e6) as i64)) {
                    near.push(pl);
                }
            }
        }
        for p in pts {
            let m = metres(p.wy);
            let dist = |pl: &Place| ((pl.wx - p.wx).powi(2) + (pl.wy - p.wy).powi(2)).sqrt() * m;
            // the nearest town or village, and every city big enough to reach here
            let mut best: Option<(&Place, f64)> = None;
            for pl in near.iter().filter(|pl| pl.rank == 2) {
                let d = dist(pl);
                if best.is_none_or(|(_, b)| d < b) {
                    best = Some((pl, d));
                }
                let reach = 1_500.0 * 1.32f64.powf(pl.pop as f64);
                if d < reach.min(45_000.0) {
                    add(&mut idx, &pl.name, p.id);
                }
            }
            if let Some((pl, d)) = best.filter(|(_, d)| *d < 25_000.0) {
                let _ = d;
                add(&mut idx, &pl.name, p.id);
            }
            // the nearest neighbourhood, if close
            if let Some(pl) = near.iter().filter(|pl| pl.rank == 3).map(|pl| (pl, dist(pl))).filter(|(_, d)| *d < 2_500.0).min_by(|a, b| a.1.total_cmp(&b.1)).map(|(pl, _)| pl) {
                add(&mut idx, &pl.name, p.id);
            }
        }
        // keep memory flat over a large library: drop far-away tiles now and then
        if cache.len() > 4000 {
            cache.clear();
        }
    }
    for v in idx.names.values_mut() {
        v.1.sort_unstable();
        v.1.dedup();
    }
    idx
}

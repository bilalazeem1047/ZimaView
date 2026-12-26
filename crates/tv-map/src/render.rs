//! Vector tile -> raster tile (tiny-skia) with a dark style matching the app chrome.
//! Overzoom: a tile at `z` can be drawn from any ancestor `sz <= z`, so geometry stays sharp
//! past the deepest zoom that was downloaded.

use crate::mvt::{Feature, GeomType, Layer, Tile};
use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, StrokeDash, Transform};

pub const WATER: [u8; 3] = [17, 22, 31];
const LAND: [u8; 3] = [27, 27, 31];
const URBAN: [u8; 3] = [31, 31, 36];
const GREEN: [u8; 3] = [24, 33, 28];
const SAND: [u8; 3] = [36, 34, 30];
const ICE: [u8; 3] = [40, 44, 50];
const BLDG: [u8; 3] = [40, 40, 47];
const MINOR: [u8; 3] = [47, 47, 55];
const MAJOR: [u8; 3] = [62, 62, 73];
const HIGHWAY: [u8; 3] = [84, 80, 74];
const PATH: [u8; 3] = [44, 44, 50];
const RAIL: [u8; 3] = [52, 52, 60];
const BORDER: [u8; 3] = [92, 92, 104];

#[derive(Clone, Debug)]
pub struct Label {
    pub text: String,
    /// Position inside the target tile, 0..1.
    pub pos: [f32; 2],
    /// 0 country, 1 region, 2 city/locality, 3 neighbourhood
    pub rank: u8,
    pub min_zoom: f32,
    pub pop: f32,
}

pub struct Rendered {
    pub pixmap: Pixmap,
    pub labels: Vec<Label>,
}

fn paint(c: [u8; 3]) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(Color::from_rgba8(c[0], c[1], c[2], 255));
    p.anti_alias = true;
    p
}

/// Width in logical px, exponential interpolation between (z0,w0) and (z1,w1).
fn w(z: f32, z0: f32, w0: f32, z1: f32, w1: f32) -> f32 {
    if z <= z0 {
        return w0;
    }
    if z >= z1 {
        return w1;
    }
    let t = (z - z0) / (z1 - z0);
    w0 * (w1 / w0).powf(t)
}

struct Ctx {
    scale: f32,
    ox: f32,
    oy: f32,
    size: f32,
}

impl Ctx {
    fn path(&self, f: &Feature, close: bool) -> Option<tiny_skia::Path> {
        let mut pb = PathBuilder::new();
        let pad = 64.0;
        for part in &f.parts {
            if part.len() < 2 {
                continue;
            }
            let (mut minx, mut miny, mut maxx, mut maxy) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
            for p in part {
                let x = p[0] * self.scale - self.ox;
                let y = p[1] * self.scale - self.oy;
                minx = minx.min(x);
                miny = miny.min(y);
                maxx = maxx.max(x);
                maxy = maxy.max(y);
            }
            if maxx < -pad || maxy < -pad || minx > self.size + pad || miny > self.size + pad {
                // A polygon ring that encloses the whole tile is still needed.
                if !(close && minx < 0.0 && miny < 0.0 && maxx > self.size && maxy > self.size) {
                    continue;
                }
            }
            let mut it = part.iter();
            let p0 = it.next().unwrap();
            pb.move_to(p0[0] * self.scale - self.ox, p0[1] * self.scale - self.oy);
            for p in it {
                pb.line_to(p[0] * self.scale - self.ox, p[1] * self.scale - self.oy);
            }
            if close {
                pb.close();
            }
        }
        pb.finish()
    }
}

fn fill(pm: &mut Pixmap, cx: &Ctx, f: &Feature, c: [u8; 3]) {
    if let Some(p) = cx.path(f, true) {
        pm.fill_path(&p, &paint(c), FillRule::EvenOdd, Transform::identity(), None);
    }
}

fn line(pm: &mut Pixmap, cx: &Ctx, f: &Feature, c: [u8; 3], width_px: f32, dash: Option<&[f32]>) {
    if width_px <= 0.05 {
        return;
    }
    if let Some(p) = cx.path(f, false) {
        let mut s = Stroke { width: width_px, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Default::default() };
        if let Some(d) = dash {
            s.line_cap = LineCap::Butt;
            s.dash = StrokeDash::new(d.to_vec(), 0.0);
        }
        // Hairlines: fade instead of going thinner than ~0.6px.
        let mut pt = paint(c);
        if width_px < 0.6 {
            pt.shader = tiny_skia::Shader::SolidColor(Color::from_rgba8(c[0], c[1], c[2], (255.0 * width_px / 0.6) as u8));
            s.width = 0.6;
        }
        pm.stroke_path(&p, &pt, &s, Transform::identity(), None);
    }
}

fn polys(l: &Layer) -> impl Iterator<Item = &Feature> {
    l.features.iter().filter(|f| f.kind == GeomType::Polygon)
}
fn lines(l: &Layer) -> impl Iterator<Item = &Feature> {
    l.features.iter().filter(|f| f.kind == GeomType::Line)
}

fn landuse_color(kind: &str) -> Option<[u8; 3]> {
    Some(match kind {
        "park" | "nature_reserve" | "forest" | "wood" | "grass" | "grassland" | "golf_course" | "garden" | "meadow"
        | "national_park" | "protected_area" | "cemetery" | "scrub" | "farmland" | "recreation_ground" | "pitch"
        | "playground" | "zoo" | "wetland" => GREEN,
        "beach" | "sand" | "barren" | "desert" | "bare_rock" => SAND,
        "glacier" => ICE,
        "urban_area" | "residential" | "industrial" | "commercial" | "retail" | "hospital" | "school" | "university"
        | "college" | "airport" | "military" | "railway" | "pedestrian" | "aerodrome" => URBAN,
        _ => return None,
    })
}

/// Render `target` (z,x,y) from `src` tile located at (sz,sx,sy). `size` = output px.
pub fn render(tile: Option<&Tile>, src: (u8, u32, u32), target: (u8, u32, u32), size: u32) -> Rendered {
    let mut pm = Pixmap::new(size, size).unwrap();
    pm.fill(Color::from_rgba8(WATER[0], WATER[1], WATER[2], 255));
    let mut labels = Vec::new();
    let Some(tile) = tile else { return Rendered { pixmap: pm, labels } };

    let (sz, sx, sy) = src;
    let (z, x, y) = target;
    let d = (z - sz) as u32;
    let k = (1u64 << d) as f32;
    let extent = tile.layers.first().map(|l| l.extent).unwrap_or(4096.0);
    let sizef = size as f32;
    let cx = Ctx {
        scale: sizef * k / extent,
        ox: (x - (sx << d)) as f32 * sizef,
        oy: (y - (sy << d)) as f32 * sizef,
        size: sizef,
    };
    let zf = z as f32;
    let r = sizef / 256.0; // px per logical px

    // Current schema: oceans are the absence of `earth`. Builds without an earth layer at
    // this zoom carry oceans in `water`, so start from land there.
    if tile.layer("earth").is_none() {
        pm.fill(Color::from_rgba8(LAND[0], LAND[1], LAND[2], 255));
    }
    if let Some(l) = tile.layer("earth") {
        for f in polys(l) {
            fill(&mut pm, &cx, f, LAND);
        }
    }
    for name in ["landcover", "natural", "landuse"] {
        if let Some(l) = tile.layer(name) {
            for f in polys(l) {
                if let Some(c) = landuse_color(l.kind(f)) {
                    fill(&mut pm, &cx, f, c);
                }
            }
        }
    }
    if let Some(l) = tile.layer("water") {
        for f in polys(l) {
            fill(&mut pm, &cx, f, WATER);
        }
        for f in lines(l) {
            let wd = match l.kind(f) {
                "river" | "canal" => w(zf, 8.0, 0.4, 16.0, 6.0),
                _ => w(zf, 12.0, 0.3, 16.0, 2.0),
            };
            line(&mut pm, &cx, f, WATER, wd * r, None);
        }
    }
    if zf >= 14.0 {
        if let Some(l) = tile.layer("buildings") {
            for f in polys(l) {
                fill(&mut pm, &cx, f, BLDG);
            }
        }
    }
    if let Some(l) = tile.layer("transit") {
        if zf >= 11.0 {
            for f in lines(l) {
                if matches!(l.kind(f), "rail" | "railway" | "") {
                    line(&mut pm, &cx, f, RAIL, w(zf, 11.0, 0.4, 16.0, 1.5) * r, Some(&[4.0 * r, 3.0 * r]));
                }
            }
        }
    }
    if let Some(l) = tile.layer("roads") {
        // painter's order: small first so bigger roads sit on top
        for pass in 0..4 {
            for f in lines(l) {
                let kind = l.kind(f);
                let (p, c, wd) = match kind {
                    "path" | "footway" | "pedestrian" | "cycleway" => (0, PATH, if zf >= 15.0 { w(zf, 15.0, 0.5, 18.0, 1.5) } else { 0.0 }),
                    "minor_road" | "other" => (1, MINOR, w(zf, 12.0, 0.3, 18.0, 9.0)),
                    "medium_road" | "major_road" => (2, MAJOR, w(zf, 7.0, 0.3, 18.0, 14.0)),
                    "highway" => (3, HIGHWAY, w(zf, 5.0, 0.4, 18.0, 16.0)),
                    _ => (1, MINOR, w(zf, 13.0, 0.3, 18.0, 6.0)),
                };
                if p == pass {
                    line(&mut pm, &cx, f, c, wd * r, None);
                }
            }
        }
    }
    if let Some(l) = tile.layer("boundaries") {
        for f in lines(l) {
            let lvl = l.num(f, "kind_detail").or_else(|| l.num(f, "pmap:min_admin_level")).or_else(|| l.num(f, "admin_level"));
            let country = match l.kind(f) {
                "country" => true,
                "region" | "county" | "locality" => false,
                _ => lvl.map(|v| v <= 2.0).unwrap_or(true),
            };
            if country {
                line(&mut pm, &cx, f, BORDER, w(zf, 2.0, 0.6, 12.0, 1.4) * r, None);
            } else if zf >= 4.0 {
                line(&mut pm, &cx, f, BORDER, w(zf, 4.0, 0.4, 12.0, 0.9) * r, Some(&[3.0 * r, 2.5 * r]));
            }
        }
    }

    if let Some(l) = tile.layer("places") {
        for f in l.features.iter().filter(|f| f.kind == GeomType::Point) {
            let Some(p) = f.parts.first().and_then(|p| p.first()) else { continue };
            let px = (p[0] * cx.scale - cx.ox) / sizef;
            let py = (p[1] * cx.scale - cx.oy) / sizef;
            if !(0.0..1.0).contains(&px) || !(0.0..1.0).contains(&py) {
                continue;
            }
            let rank = match l.kind(f) {
                "country" => 0,
                "region" | "state" => 1,
                "locality" | "city" | "town" | "village" => 2,
                "neighbourhood" | "macrohood" | "microhood" | "suburb" | "hamlet" => 3,
                _ => continue,
            };
            let name = l.str(f, "name:en").or_else(|| l.str(f, "name"));
            let Some(name) = name.filter(|n| renderable(n)) else { continue };
            let min_zoom = l.num(f, "min_zoom").or_else(|| l.num(f, "pmap:min_zoom")).unwrap_or(0.0) as f32;
            let pop = l.num(f, "population_rank").or_else(|| l.num(f, "pmap:population_rank")).unwrap_or(0.0) as f32;
            labels.push(Label { text: name.to_owned(), pos: [px, py], rank, min_zoom, pop });
        }
    }
    Rendered { pixmap: pm, labels }
}

/// The bundled egui fonts cover Latin, Greek and Cyrillic; skip names that would show as boxes.
fn renderable(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| (c as u32) < 0x0530 || ('\u{2000}'..='\u{206F}').contains(&c))
}

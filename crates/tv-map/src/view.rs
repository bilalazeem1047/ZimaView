//! The map widget: camera, gestures (mouse, touchpad, touch), tiles, heatmap, labels, picking.

use crate::heat::{Grid, CELL};
use crate::points::{world_to_lonlat, GeoPoint};
use crate::tiles::{Key, TileStore};
use egui::{pos2, vec2, Align2, Color32, FontId, Pos2, Rect, Response, Sense, Stroke, TextureHandle, TextureOptions, Ui, Vec2};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Instant;

const TILE: f64 = 256.0;
const MAX_ZOOM: f64 = 19.5;
const PICK_R: f32 = 22.0;
/// Velocity decay per second after a fling (UIScrollView "normal" is ~2.0).
const DECAY: f32 = 2.3;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    /// Web Mercator centre, 0..1
    pub x: f64,
    pub y: f64,
    pub zoom: f64,
}

impl Default for Camera {
    fn default() -> Self {
        Self { x: 0.5, y: 0.5, zoom: 2.0 }
    }
}

/// What a click/tap on the map selected. `ids` are `media.id`, newest first.
#[derive(Clone, Debug)]
pub struct Picked {
    pub ids: Vec<i64>,
    pub lon: f64,
    pub lat: f64,
}

pub struct MapResponse {
    pub response: Response,
    /// A tap/click on a point or cluster (the results sheet opens with these items).
    pub picked: Option<Picked>,
    /// A click on the map away from any photo (closes the results sheet).
    pub clicked_empty: bool,
}

/// Input the host kept out of egui for this map (one that is up over the
/// rest of the app, which must not see any of it).
#[derive(Default)]
pub struct Feed {
    /// Wheel, zoom and key events.
    pub events: Vec<egui::Event>,
    /// Two fingers on the screen: their middle, pinch factor and movement.
    pub multi: Option<(Pos2, f32, Vec2)>,
}

struct Fly {
    from: Camera,
    to: Camera,
    t0: Instant,
    dur: f32,
}

pub struct MapView {
    /// the app's accent (selection ring)
    pub accent: Color32,
    tiles: TileStore,
    points: Vec<GeoPoint>,
    points_gen: u64,
    cam: Camera,
    rect: Rect,
    vel: Vec2,
    samples: VecDeque<(Instant, Pos2)>,
    zoom_target: Option<(f64, Pos2)>,
    fly: Option<Fly>,
    pending_fit: bool,
    last_touchpad: Option<Instant>,
    heat: Grid,
    heat_tex: Option<TextureHandle>,
    heat_key: Option<(Camera, Vec2, Vec2, u64)>,
    label_seen: HashMap<String, Instant>,
    pinching: bool,
    /// Draw the density heatmap (on by default).
    pub show_heat: bool,
    /// Set when the host feeds precision-touchpad gestures through `gesture_pan`/`gesture_lift`
    /// (DirectManipulation); fractional wheel events are then ignored instead of treated as pans.
    pub external_touchpad: bool,
    db: Option<PathBuf>,
    /// Part of the map covered by the host's sheet: no hover or input there.
    pub covered: Option<Rect>,
    /// The hover circle only: no counting what's under it.
    pub quiet: bool,
    /// The ordinary cursor and no circle (the small map, or something the
    /// host has up over this one).
    pub plain_pointer: bool,
    /// When a finger was last on the screen: it gets no circle.
    touched: Option<Instant>,
    /// Shift of the camera centre from the rect centre (points), so a place
    /// stays centred in the part of the map not covered by a sheet.
    pub center_offset: Vec2,
    /// The selected place (world coords) and its ring's fade-in.
    selection: Option<(f64, f64)>,
    /// The ring's radius in world units: the area that was picked, at any zoom.
    sel_r: f64,
    sel_t: f32,
    /// Select the photos around this place once the camera arrives.
    pending_pick: Option<(f64, f64)>,
    clicked_empty: bool,
    /// Geotagged items being read from the library on a worker thread.
    loading: Option<std::sync::mpsc::Receiver<Vec<GeoPoint>>>,
    ctx: egui::Context,
    /// Wheel, pinch and momentum are not the map's (a scroll that began on a
    /// sheet that has gone). Fingers, the mouse and keys still are.
    pub wheel_off: bool,
    /// Choosing a place, the one in the middle: every zoom is about the
    /// middle, a tap flies there, nothing is picked.
    pub choosing: bool,
    /// Choosing: where the last tap flew to (world coords).
    tap: Option<(f64, f64)>,
    /// This press is no tap (a pinch, or it caught a fling).
    pinched: bool,
    /// See `Feed`; taken by the next frame.
    pub feed: Feed,
}

fn smoothstep(e0: f64, e1: f64, x: f64) -> f64 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

impl MapView {
    /// `map_dir` holds the offline *.pmtiles archives (see `tv-map-fetch`).
    pub fn new(ctx: &egui::Context, map_dir: &Path) -> Self {
        Self::with_tiles(ctx, TileStore::new(ctx, map_dir))
    }

    /// Another map over the same archives, with a camera of its own.
    pub fn sharing(other: &MapView) -> Self {
        let mut tiles = TileStore::with_sources(&other.ctx, other.sources());
        // (one screenful and some: the first map keeps its own)
        tiles.capacity = 128;
        Self::with_tiles(&other.ctx, tiles)
    }

    fn with_tiles(ctx: &egui::Context, tiles: TileStore) -> Self {
        Self {
            accent: Color32::from_rgb(120, 170, 255),
            tiles,
            points: vec![],
            points_gen: 0,
            cam: Camera::default(),
            rect: Rect::NOTHING,
            vel: Vec2::ZERO,
            samples: VecDeque::new(),
            zoom_target: None,
            fly: None,
            pending_fit: true,
            last_touchpad: None,
            heat: Grid::new(),
            heat_tex: None,
            heat_key: None,
            label_seen: HashMap::new(),
            pinching: false,
            show_heat: true,
            external_touchpad: false,
            db: None,
            covered: None,
            quiet: false,
            plain_pointer: false,
            touched: None,
            center_offset: Vec2::ZERO,
            selection: None,
            sel_r: 0.0,
            sel_t: 0.0,
            pending_pick: None,
            clicked_empty: false,
            loading: None,
            ctx: ctx.clone(),
            wheel_off: false,
            choosing: false,
            tap: None,
            pinched: false,
            feed: Feed::default(),
        }
    }

    /// Start afresh at `at`, else framed on the points once there are any.
    pub fn open_at(&mut self, at: Option<Camera>) {
        self.stop_motion();
        self.samples.clear();
        self.pinching = false;
        self.tap = None;
        // (not `NOTHING`: the first frame must not zoom all the way out)
        self.rect = Rect::ZERO;
        self.pending_fit = at.is_none();
        self.cam = at.unwrap_or_default();
    }

    /// The same points as `other`'s, leaving this camera alone.
    pub fn follow(&mut self, other: &MapView) {
        if self.points_gen != other.points_gen {
            self.points = other.points.clone();
            self.points_gen = other.points_gen;
        }
    }

    /// Ends a fling, a flight or a zoom where it is.
    pub fn stop_motion(&mut self) {
        self.vel = Vec2::ZERO;
        self.zoom_target = None;
        self.fly = None;
    }

    /// The place in the middle of the map, as (lon, lat).
    pub fn middle(&self) -> (f64, f64) {
        world_to_lonlat(self.cam.x.rem_euclid(1.0), self.cam.y)
    }

    pub fn has_map_data(&self) -> bool {
        !self.tiles.sources.is_empty()
    }

    /// Load geotagged items from library.db; the results sheet also reads it.
    /// Read on a worker thread (never on the window's thread); the points
    /// arrive through `pump`. A camera the user has moved (or a flight
    /// already asked for) is kept when they arrive.
    pub fn load_library(&mut self, db: &Path) -> anyhow::Result<()> {
        self.db = Some(db.to_owned());
        let (tx, rx) = std::sync::mpsc::channel();
        let (db, ctx) = (db.to_owned(), self.ctx.clone());
        std::thread::Builder::new().name("map-points".into()).spawn(move || {
            if let Ok(pts) = crate::points::load(&db) {
                let _ = tx.send(pts);
                ctx.request_repaint();
            }
        })?;
        self.loading = Some(rx);
        Ok(())
    }

    /// Takes in points read by `load_library` (call every frame).
    pub fn pump(&mut self) {
        let Some(pts) = self.loading.as_ref().and_then(|rx| rx.try_recv().ok()) else { return };
        self.loading = None;
        let keep = self.user_camera();
        self.set_points(pts);
        if let Some(c) = keep {
            self.cam = c;
            self.pending_fit = false;
        }
    }

    /// Ring a place (lon, lat) as selected, or clear it.
    pub fn set_selection(&mut self, at: Option<(f64, f64)>) {
        self.selection = at.map(|(lon, lat)| crate::points::lonlat_to_world(lon, lat));
        self.sel_r = PICK_R as f64 / self.scale();
    }

    /// Fly to a place and select the photos around it when the camera
    /// arrives (reported as `MapResponse::picked`).
    pub fn focus_and_pick(&mut self, lon: f64, lat: f64, zoom: f64) {
        self.focus(lon, lat, Some(zoom));
        self.pending_pick = Some(crate::points::lonlat_to_world(lon, lat));
    }

    /// Keep a place centred (animating with the camera) without changing zoom.
    pub fn center_on(&mut self, lon: f64, lat: f64) {
        let (x, y) = crate::points::lonlat_to_world(lon, lat);
        self.pending_fit = false;
        self.fly_to(Camera { x, y, zoom: self.cam.zoom }, 0.45);
    }

    pub fn set_points(&mut self, pts: Vec<GeoPoint>) {
        self.points = pts;
        self.points_gen += 1;
        self.pending_fit = true;
    }
    pub fn points(&self) -> &[GeoPoint] {
        &self.points
    }
    /// Bumped each time the points change.
    pub fn points_gen(&self) -> u64 {
        self.points_gen
    }
    /// The offline map archives (for reading place names off the UI thread).
    pub fn sources(&self) -> std::sync::Arc<crate::tiles::Sources> {
        self.tiles.sources.clone()
    }

    pub fn camera(&self) -> Camera {
        self.cam
    }
    /// The camera the user is looking through, once the map has been framed
    /// (None before the first fit: there is nothing to keep yet).
    pub fn user_camera(&self) -> Option<Camera> {
        (!self.pending_fit).then_some(self.cam)
    }
    pub fn set_camera(&mut self, c: Camera) {
        self.cam = c;
        self.pending_fit = false;
        self.stop_motion();
    }

    /// Animate to a location, e.g. "show on map" from the viewer. `zoom` None keeps the current zoom (min 14).
    pub fn focus(&mut self, lon: f64, lat: f64, zoom: Option<f64>) {
        let (x, y) = crate::points::lonlat_to_world(lon, lat);
        let zoom = zoom.unwrap_or(self.cam.zoom.max(14.0)).clamp(0.0, MAX_ZOOM);
        self.pending_fit = false;
        self.fly_to(Camera { x, y, zoom }, 0.55);
    }

    /// Direct-manipulation input from the host (e.g. tv-touchpad): pan by `delta` points and
    /// zoom by `scale` (1.0 = none) around `anchor`. Call once per gesture update.
    pub fn gesture_pan(&mut self, delta: Vec2, scale: f32, anchor: Pos2) {
        self.vel = Vec2::ZERO;
        self.zoom_target = None;
        self.fly = None;
        self.pan(delta);
        if (scale - 1.0).abs() > 1e-5 && scale > 0.0 {
            self.zoom_by((scale as f64).log2(), anchor);
        }
    }

    /// Fingers lifted with `velocity` (points/s): continue as a fling. Skip if the source already
    /// delivers its own inertia as further `gesture_pan` calls.
    pub fn gesture_lift(&mut self, velocity: Vec2) {
        if velocity.length() > 120.0 {
            self.vel = if velocity.length() > 9000.0 { velocity.normalized() * 9000.0 } else { velocity };
        }
    }

    fn scale(&self) -> f64 {
        TILE * 2f64.powf(self.cam.zoom)
    }

    fn min_zoom(&self) -> f64 {
        (self.rect.height().max(self.rect.width() * 0.5) as f64 / TILE).log2().max(0.0)
    }

    fn center(&self) -> Pos2 {
        self.rect.center() + self.center_offset
    }

    fn to_screen(&self, wx: f64, wy: f64) -> Pos2 {
        let s = self.scale();
        let c = self.center();
        pos2(c.x + ((wx - self.cam.x) * s) as f32, c.y + ((wy - self.cam.y) * s) as f32)
    }

    fn to_world(&self, p: Pos2) -> (f64, f64) {
        let s = self.scale();
        let c = self.center();
        (self.cam.x + (p.x - c.x) as f64 / s, self.cam.y + (p.y - c.y) as f64 / s)
    }

    /// World-wrap offsets that are on screen.
    fn copies(&self) -> Vec<f64> {
        let s = self.scale();
        let half = (self.rect.width() / 2.0 + self.center_offset.x.abs()) as f64 / s;
        let (a, b) = ((self.cam.x - half).floor() as i64, (self.cam.x + half).floor() as i64);
        (a..=b).map(|k| k as f64).collect()
    }

    fn pan(&mut self, d: Vec2) {
        let s = self.scale();
        self.cam.x -= d.x as f64 / s;
        self.cam.y -= d.y as f64 / s;
    }

    fn zoom_by(&mut self, dz: f64, anchor: Pos2) {
        let (ax, ay) = self.to_world(anchor);
        self.cam.zoom = (self.cam.zoom + dz).clamp(self.min_zoom(), MAX_ZOOM);
        let s = self.scale();
        let c = self.center();
        self.cam.x = ax - (anchor.x - c.x) as f64 / s;
        self.cam.y = ay - (anchor.y - c.y) as f64 / s;
    }

    fn clamp(&mut self) {
        let min = self.min_zoom();
        self.cam.zoom = self.cam.zoom.clamp(min, MAX_ZOOM);
        let half = self.rect.height() as f64 / 2.0 / self.scale();
        self.cam.y = if half >= 0.5 { 0.5 } else { self.cam.y.clamp(half, 1.0 - half) };
        self.cam.x = self.cam.x.rem_euclid(1.0);
    }

    fn fly_to(&mut self, to: Camera, dur: f32) {
        self.vel = Vec2::ZERO;
        self.zoom_target = None;
        let mut to = to;
        // shortest way round the date line
        if (to.x - self.cam.x).abs() > 0.5 {
            to.x += if to.x > self.cam.x { -1.0 } else { 1.0 };
        }
        self.fly = Some(Fly { from: self.cam, to, t0: Instant::now(), dur });
    }

    fn fit_now(&mut self) {
        if self.points.is_empty() || self.rect.width() < 2.0 {
            return;
        }
        let mut xs: Vec<f64> = self.points.iter().map(|p| p.wx).collect();
        let mut ys: Vec<f64> = self.points.iter().map(|p| p.wy).collect();
        xs.sort_by(f64::total_cmp);
        ys.sort_by(f64::total_cmp);
        let q = |v: &Vec<f64>, f: f64| v[((v.len() - 1) as f64 * f).round() as usize];
        let (x0, x1, y0, y1) = (q(&xs, 0.02), q(&xs, 0.98), q(&ys, 0.02), q(&ys, 0.98));
        let dx = (x1 - x0).max(1e-6);
        let dy = (y1 - y0).max(1e-6);
        let zx = (self.rect.width() as f64 * 0.8 / (dx * TILE)).log2();
        let zy = (self.rect.height() as f64 * 0.8 / (dy * TILE)).log2();
        self.cam = Camera { x: (x0 + x1) / 2.0, y: (y0 + y1) / 2.0, zoom: zx.min(zy).min(15.0) };
        self.clamp();
    }

    fn near(&self, at: Pos2, r: f32) -> Vec<&GeoPoint> {
        let copies = self.copies();
        let r2 = r * r;
        self.points
            .iter()
            .filter(|p| copies.iter().any(|&c| (self.to_screen(p.wx + c, p.wy) - at).length_sq() <= r2))
            .collect()
    }

    /// Draw into `rect` (e.g. the Map tab's content area).
    pub fn show_in(&mut self, ui: &mut Ui, rect: Rect) -> MapResponse {
        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| self.show(ui)).inner
    }

    /// Draw into the remaining space of `ui`.
    pub fn show(&mut self, ui: &mut Ui) -> MapResponse {
        self.pump();
        let rect = ui.available_rect_before_wrap();
        let resp = ui.allocate_rect(rect, Sense::click_and_drag());
        let first = self.rect == Rect::NOTHING;
        self.rect = rect;
        if self.pending_fit && !self.points.is_empty() {
            self.fit_now();
            self.pending_fit = false;
        } else if first {
            self.cam.zoom = self.min_zoom();
        }

        let picked = self.input(ui, &resp);
        self.clamp();
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        let want = if self.selection.is_some() { 1.0 } else { 0.0 };
        let moving_sel = (self.sel_t - want).abs() > 0.001;
        self.sel_t += (want - self.sel_t) * (1.0 - (-dt * 14.0).exp());
        if !moving_sel {
            self.sel_t = want;
        }
        let picked = picked.or_else(|| {
            // the camera reached a place asked for with focus_and_pick
            if self.fly.is_some() {
                return None;
            }
            let (wx, wy) = self.pending_pick.take()?;
            let mut c = self.to_screen(wx, wy);
            for k in self.copies() {
                let p = self.to_screen(wx + k, wy);
                if self.rect.contains(p) {
                    c = p;
                }
            }
            let mut hits = self.near(c, PICK_R);
            hits.sort_by_key(|g| std::cmp::Reverse(g.taken));
            let (lon, lat) = world_to_lonlat(wx.rem_euclid(1.0), wy);
            Some(Picked { ids: hits.iter().map(|g| g.id).collect(), lon, lat })
        });
        if let Some(p) = &picked {
            self.selection = Some(crate::points::lonlat_to_world(p.lon, p.lat));
            self.sel_r = PICK_R as f64 / self.scale();
        }

        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, Color32::from_rgb(crate::render::WATER[0], crate::render::WATER[1], crate::render::WATER[2]));
        let fading = self.draw_tiles(&painter);
        if self.show_heat {
            self.draw_heat(ui.ctx(), &painter);
        }
        let label_fading = self.draw_labels(&painter);
        let pt = self.sel_t;
        if let (Some(at), true) = (self.selection, pt > 0.0) {
            let mut c = self.to_screen(at.0, at.1);
            for k in self.copies() {
                let s = self.to_screen(at.0 + k, at.1);
                if self.rect.contains(s) {
                    c = s;
                }
            }
            let r = ((self.sel_r * self.scale()) as f32).clamp(3.0, 20_000.0);
            painter.circle_filled(c, r, self.accent.gamma_multiply(0.12 * pt));
            painter.circle_stroke(c, r, Stroke::new(2.0, self.accent.gamma_multiply(pt)));
        }
        let over_panel = |p: Pos2| self.covered.is_some_and(|r| r.contains(p));
        // the pointer over the map itself (not over a window above it): no
        // wait for egui's hover hand-over once a sheet slides off
        let here = ui.input(|i| i.pointer.hover_pos()).filter(|p| rect.contains(*p) && ui.ctx().layer_id_at(*p).is_none_or(|l| l == ui.layer_id()));
        if ui.input(|i| i.any_touches() || i.raw.events.iter().any(|e| matches!(e, egui::Event::Touch { .. }))) {
            self.touched = Some(Instant::now());
        }
        let finger = self.touched.is_some_and(|t| t.elapsed().as_secs_f32() < 0.7);
        if let Some(p) = here {
            // (and nothing over the map has the pointer: a card, a button)
            if !self.plain_pointer && !finger && !self.pinching && !over_panel(p) && resp.contains_pointer() {
                // the circle is the pointer here
                ui.ctx().set_cursor_icon(egui::CursorIcon::None);
                self.draw_hover(&painter, p);
            }
        }
        painter.text(rect.right_bottom() - vec2(8.0, 6.0), Align2::RIGHT_BOTTOM, "© OpenStreetMap", FontId::proportional(10.0), Color32::from_gray(110));
        if !self.has_map_data() {
            painter.text(rect.center_top() + vec2(0.0, 40.0), Align2::CENTER_TOP, "Offline map data not downloaded yet", FontId::proportional(14.0), Color32::from_gray(170));
        }

        if moving_sel || fading || label_fading || self.vel != Vec2::ZERO || self.zoom_target.is_some() || self.fly.is_some() {
            ui.ctx().request_repaint();
        }
        let clicked_empty = std::mem::take(&mut self.clicked_empty);
        MapResponse { response: resp, picked, clicked_empty }
    }

    fn input(&mut self, ui: &Ui, resp: &Response) -> Option<Picked> {
        let now = Instant::now();
        let dt = ui.input(|i| i.stable_dt).clamp(1.0 / 240.0, 1.0 / 20.0);
        let panel = self.covered;
        let hover = resp
            .hover_pos()
            .or(ui.input(|i| i.pointer.hover_pos()))
            .filter(|p| self.rect.contains(*p) && !panel.is_some_and(|r| r.contains(*p)));
        let (mut events, mut zoom_delta, multi) = ui.input(|i| (i.raw.events.clone(), i.zoom_delta(), i.multi_touch().map(|m| (m.center_pos, m.translation_delta))));
        let feed = std::mem::take(&mut self.feed);
        let multi = multi.or(feed.multi.map(|(at, _, moved)| (at, moved)));
        zoom_delta *= feed.multi.map_or(1.0, |m| m.1);
        // (egui made its zoom out of these for itself; here it is by hand, alike)
        for e in &feed.events {
            match e {
                egui::Event::Zoom(z) => zoom_delta *= z,
                egui::Event::MouseWheel { unit, delta, modifiers, .. } if modifiers.ctrl || modifiers.command => {
                    let pts = if *unit == egui::MouseWheelUnit::Point { 1.0 } else { 40.0 };
                    zoom_delta *= (delta.y * pts / 200.0).exp();
                }
                _ => {}
            }
        }
        let fed_key = |k: egui::Key| feed.events.iter().any(|e| matches!(e, egui::Event::Key { key, pressed: true, .. } if *key == k));
        let (mut zin, mut zout) = (fed_key(egui::Key::Plus) || fed_key(egui::Key::Equals), fed_key(egui::Key::Minus));
        events.extend(feed.events);
        if self.wheel_off {
            events.clear();
            if multi.is_none() {
                zoom_delta = 1.0;
            }
        }
        let mut picked = None;
        let before = self.cam;
        // choosing: every zoom is about the middle, so the spot doesn't drift
        let pin = self.choosing.then(|| self.center());
        if self.choosing {
            if ui.input(|i| i.pointer.any_pressed()) {
                self.pinched = false;
            }
            self.pinched |= multi.is_some();
        }

        // Pinch (touchscreen two fingers, touchpad pinch, ctrl+wheel): direct, no smoothing.
        let over = pin.is_some() || hover.is_some() || multi.is_some();
        if over && (zoom_delta - 1.0).abs() > 1e-5 {
            let anchor = pin.or(multi.map(|m| m.0)).or(hover).unwrap_or(self.rect.center());
            self.stop_motion();
            self.zoom_by((zoom_delta as f64).log2(), anchor);
        }
        if let Some((at, moved)) = multi {
            if !self.pinching {
                self.samples.clear();
            }
            self.pinching = true;
            self.stop_motion();
            self.pan(moved);
            self.samples.push_back((now, at));
        } else if self.pinching {
            self.pinching = false;
            self.fling(now);
        }

        if let Some(at) = pin.or(hover) {
            for e in &events {
                let egui::Event::MouseWheel { unit, delta, modifiers, source, .. } = e else { continue };
                if modifiers.ctrl || modifiers.command {
                    continue; // already in zoom_delta
                }
                match unit {
                    egui::MouseWheelUnit::Point => {
                        self.stop_motion();
                        self.pan(*delta);
                    }
                    egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page => {
                        // Windows reports precision-touchpad scrolling as fractional "lines";
                        // a wheel notch is a whole line. Touchpad = pan, wheel = zoom.
                        let frac = (delta.y - delta.y.round()).abs() > 0.01 || delta.x != 0.0;
                        let recent = self.last_touchpad.map(|t| now.duration_since(t).as_millis() < 250).unwrap_or(false);
                        let pad = match source {
                            egui::MouseWheelSource::Wheel => false,
                            egui::MouseWheelSource::Unknown => frac || recent,
                            _ if self.external_touchpad => continue,
                            _ => true,
                        };
                        if pad && self.external_touchpad {
                            continue;
                        }
                        if pad {
                            self.last_touchpad = Some(now);
                            self.stop_motion();
                            self.pan(*delta * 40.0);
                        } else {
                            let steps = if *unit == egui::MouseWheelUnit::Page { delta.y * 2.0 } else { delta.y * 0.6 };
                            let base = self.zoom_target.map(|z| z.0).unwrap_or(self.cam.zoom);
                            self.vel = Vec2::ZERO;
                            self.fly = None;
                            self.zoom_target = Some(((base + steps as f64).clamp(self.min_zoom(), MAX_ZOOM), at));
                        }
                    }
                }
            }
            if resp.hovered() {
                let (a, b) = ui.input(|i| (i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals), i.key_pressed(egui::Key::Minus)));
                zin |= a;
                zout |= b;
            }
            if zin || zout {
                let base = self.zoom_target.map(|z| z.0).unwrap_or(self.cam.zoom);
                let t = (base + if zin { 1.0 } else { -1.0 }).clamp(self.min_zoom(), MAX_ZOOM);
                self.fly = None;
                self.zoom_target = Some((t, pin.unwrap_or(self.rect.center())));
            }
        }

        // One finger / mouse drag
        if multi.is_none() && !self.pinching {
            if resp.is_pointer_button_down_on() && (self.vel != Vec2::ZERO || self.fly.is_some()) && !resp.dragged() {
                self.pinched |= self.vel != Vec2::ZERO; // (no tap: it only catches)
                self.stop_motion(); // touch down catches a fling, like iOS
            }
            if resp.drag_started() {
                self.stop_motion();
                self.samples.clear();
            }
            if resp.dragged() {
                self.pan(resp.drag_delta());
                if let Some(p) = resp.interact_pointer_pos() {
                    self.samples.push_back((now, p));
                }
            }
            if resp.drag_stopped() {
                self.fling(now);
            }
        }
        while self.samples.front().map(|s| now.duration_since(s.0).as_secs_f32() > 0.12).unwrap_or(false) {
            self.samples.pop_front();
        }

        if self.choosing {
            // a tap flies that spot under the pin, a second one zooms in on it
            if resp.double_clicked() {
                if let Some((x, y)) = self.tap {
                    let base = self.zoom_target.map(|z| z.0).unwrap_or(self.cam.zoom);
                    self.fly_to(Camera { x, y, zoom: (base + 1.0).min(MAX_ZOOM) }, 0.35);
                }
            } else if resp.clicked() && !self.pinched {
                if let Some(p) = resp.interact_pointer_pos() {
                    let (x, y) = self.to_world(p);
                    self.tap = Some((x, y));
                    self.fly_to(Camera { x, y, zoom: self.cam.zoom }, 0.35);
                }
            }
        } else if resp.double_clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                let base = self.zoom_target.map(|z| z.0).unwrap_or(self.cam.zoom);
                self.zoom_target = Some(((base + 1.0).min(MAX_ZOOM), p));
            }
        } else if resp.clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                let mut hits = self.near(p, PICK_R);
                if hits.is_empty() {
                    self.clicked_empty = !self.covered.is_some_and(|r| r.contains(p));
                } else if !self.covered.is_some_and(|r| r.contains(p)) {
                    hits.sort_by_key(|g| std::cmp::Reverse(g.taken));
                    let (wx, wy) = self.to_world(p);
                    let (lon, lat) = world_to_lonlat(wx.rem_euclid(1.0), wy);
                    picked = Some(Picked { ids: hits.iter().map(|g| g.id).collect(), lon, lat });
                }
            }
        }

        // Animations
        if self.vel != Vec2::ZERO {
            let v = self.vel;
            self.pan(v * dt);
            self.vel *= (-DECAY * dt).exp();
            if self.vel.length() < 8.0 {
                self.vel = Vec2::ZERO;
            }
        }
        if let Some((target, anchor)) = self.zoom_target {
            let cur = self.cam.zoom;
            let mut nz = target + (cur - target) * (-(dt as f64) * 16.0).exp();
            if (nz - target).abs() < 0.002 {
                nz = target;
                self.zoom_target = None;
            }
            self.zoom_by(nz - cur, anchor);
        }
        if let Some(f) = &self.fly {
            let t = (now.duration_since(f.t0).as_secs_f32() / f.dur).min(1.0);
            let e = 1.0 - (1.0 - t as f64).powi(3);
            let (a, b) = (f.from, f.to);
            self.cam = Camera { x: a.x + (b.x - a.x) * e, y: a.y + (b.y - a.y) * e, zoom: a.zoom + (b.zoom - a.zoom) * e };
            if t >= 1.0 {
                self.fly = None;
            }
        }
        // choosing: a view the user has moved stays when the points arrive
        if self.choosing && self.cam != before {
            self.pending_fit = false;
        }
        picked
    }

    fn fling(&mut self, now: Instant) {
        let (Some(a), Some(b)) = (self.samples.front(), self.samples.back()) else { return };
        let dt = b.0.duration_since(a.0).as_secs_f32();
        let fresh = now.duration_since(b.0).as_secs_f32() < 0.05;
        if dt > 0.008 && fresh {
            let v = (b.1 - a.1) / dt;
            if v.length() > 120.0 {
                self.vel = if v.length() > 9000.0 { v.normalized() * 9000.0 } else { v };
            }
        }
        self.samples.clear();
    }

    fn tile_rect(&self, n: u8, tx: i64, ty: i64) -> Rect {
        let nn = (1u64 << n) as f64;
        Rect::from_min_max(self.to_screen(tx as f64 / nn, ty as f64 / nn), self.to_screen((tx + 1) as f64 / nn, (ty + 1) as f64 / nn))
    }

    fn visible(&self, n: u8) -> Vec<(Key, Rect)> {
        let nn = 1i64 << n;
        let (x0, y0) = self.to_world(self.rect.min);
        let (x1, y1) = self.to_world(self.rect.max);
        let (tx0, tx1) = ((x0 * nn as f64).floor() as i64, (x1 * nn as f64).floor() as i64);
        let (ty0, ty1) = (((y0 * nn as f64).floor() as i64).max(0), ((y1 * nn as f64).floor() as i64).min(nn - 1));
        let mut v = Vec::new();
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                v.push(((n, tx.rem_euclid(nn) as u32, ty as u32), self.tile_rect(n, tx, ty)));
            }
        }
        let c = self.rect.center();
        v.sort_by(|a, b| (a.1.center() - c).length_sq().total_cmp(&(b.1.center() - c).length_sq()));
        v
    }

    fn level(&self) -> u8 {
        self.cam.zoom.round().clamp(0.0, 18.0) as u8
    }

    /// Returns true while something is still fading in.
    fn draw_tiles(&mut self, painter: &egui::Painter) -> bool {
        self.tiles.pump();
        let n = self.level();
        let vis = self.visible(n);
        let mut want: Vec<Key> = vis.iter().map(|v| v.0).collect();
        if n > 0 {
            let mut parents: Vec<Key> = want.iter().map(|k| (n - 1, k.1 / 2, k.2 / 2)).collect();
            parents.dedup();
            want.extend(parents);
        }
        self.tiles.want(want);

        let mut fading = false;
        let uv_full = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        for (key, r) in &vis {
            let alpha = self.tiles.touch(key).map(|l| (l.born.elapsed().as_secs_f32() / 0.18).min(1.0));
            if alpha.map(|a| a < 1.0).unwrap_or(true) {
                self.draw_fallback(painter, *key, *r);
            }
            if let Some(a) = alpha {
                if a < 1.0 {
                    fading = true;
                }
                let id = self.tiles.loaded[key].tex.id();
                painter.image(id, *r, uv_full, Color32::WHITE.gamma_multiply(a));
            }
        }
        // (tiles still being made wake the app themselves when they're done)
        fading
    }

    fn draw_fallback(&mut self, painter: &egui::Painter, (z, x, y): Key, r: Rect) {
        for d in 1..=z.min(10) {
            let k = (z - d, x >> d, y >> d);
            if let Some(l) = self.tiles.touch(&k) {
                let m = (1u32 << d) as f32;
                let (sx, sy) = ((x & ((1 << d) - 1)) as f32, (y & ((1 << d) - 1)) as f32);
                let uv = Rect::from_min_size(pos2(sx / m, sy / m), vec2(1.0 / m, 1.0 / m));
                painter.image(l.tex.id(), r, uv, Color32::WHITE);
                return;
            }
        }
        if z < 18 {
            let (w, h) = (r.width() / 2.0, r.height() / 2.0);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let k = (z + 1, x * 2 + dx, y * 2 + dy);
                if let Some(l) = self.tiles.touch(&k) {
                    let cr = Rect::from_min_size(r.min + vec2(w * dx as f32, h * dy as f32), vec2(w, h));
                    painter.image(l.tex.id(), cr, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                }
            }
        }
    }

    fn draw_heat(&mut self, ctx: &egui::Context, painter: &egui::Painter) {
        if self.points.is_empty() {
            return;
        }
        let a = 1.0 - 0.65 * smoothstep(13.0, 17.0, self.cam.zoom);
        let key = (self.cam, self.rect.size(), self.center_offset, self.points_gen);
        if self.heat_key != Some(key) {
            let copies = self.copies();
            let (cam, rect) = (self.cam, self.rect);
            let s = TILE * 2f64.powf(cam.zoom);
            // the camera centre on screen (moved aside while a sheet covers part)
            let half = rect.size() / 2.0 + self.center_offset;
            let img = self.heat.build(
                &self.points,
                rect.size(),
                |wx, wy| (half.x + ((wx - cam.x) * s) as f32, half.y + ((wy - cam.y) * s) as f32),
                &copies,
            );
            match &mut self.heat_tex {
                Some(t) => t.set(img, TextureOptions::LINEAR),
                None => self.heat_tex = Some(ctx.load_texture("map-heat", img, TextureOptions::LINEAR)),
            }
            self.heat_key = Some(key);
        }
        if let Some(t) = &self.heat_tex {
            let [w, h] = t.resolution();
            let r = Rect::from_min_size(self.rect.min, vec2(w as f32 * CELL, h as f32 * CELL));
            painter.image(t.id(), r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE.gamma_multiply(a as f32));
        }
    }

    /// The circle a click would pick from, and how many are in it (if any).
    fn draw_hover(&self, painter: &egui::Painter, at: Pos2) {
        painter.circle_stroke(at, PICK_R, Stroke::new(1.5, Color32::from_white_alpha(170)));
        if self.quiet {
            return;
        }
        let hits = self.near(at, PICK_R);
        if hits.is_empty() {
            return;
        }
        let n = hits.len().to_string();
        let mut txt = String::new();
        for (i, c) in n.chars().enumerate() {
            if i > 0 && (n.len() - i).is_multiple_of(3) {
                txt.push(',');
            }
            txt.push(c);
        }
        // the host's bold face when it has one
        let bold = egui::FontFamily::Name("bold".into());
        let fam = if painter.ctx().fonts(|f| f.families().contains(&bold)) { bold } else { egui::FontFamily::Proportional };
        let g = painter.layout_no_wrap(txt, FontId::new(15.0, fam), Color32::WHITE);
        let r = Rect::from_center_size(at - vec2(0.0, PICK_R + 17.0), g.size() + vec2(16.0, 8.0));
        painter.rect_filled(r, 8.0, Color32::from_rgba_premultiplied(22, 22, 26, 235));
        painter.galley(r.center() - g.size() / 2.0, g, Color32::WHITE);
    }

    /// Returns true while labels are fading in.
    fn draw_labels(&mut self, painter: &egui::Painter) -> bool {
        let n = self.level();
        let z = self.cam.zoom as f32;
        let mut cands: Vec<(u8, f32, String, Pos2)> = Vec::new();
        for (key, r) in self.visible(n) {
            let Some(l) = self.tiles.loaded.get(&key) else { continue };
            for lb in &l.labels {
                let show = match lb.rank {
                    0 => false, // country names: not wanted
                    1 => (4.0..10.0).contains(&z),
                    2 => lb.min_zoom <= z + 0.6,
                    _ => z >= 12.5 && lb.min_zoom <= z + 0.6,
                };
                if show {
                    let p = pos2(r.min.x + lb.pos[0] * r.width(), r.min.y + lb.pos[1] * r.height());
                    cands.push((lb.rank, lb.pop, lb.text.clone(), p));
                }
            }
        }
        // city names only when a single city is in view (zoomed into it)
        let mut cities: Vec<&str> = cands.iter().filter(|c| c.0 == 2 && self.rect.contains(c.3)).map(|c| c.2.as_str()).collect();
        cities.sort_unstable();
        cities.dedup();
        if cities.len() > 1 {
            cands.retain(|c| c.0 != 2);
        }
        cands.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.total_cmp(&a.1)));
        let now = Instant::now();
        let mut placed: Vec<Rect> = Vec::new();
        let mut keep = HashMap::new();
        let mut fading = false;
        for (rank, pop, text, p) in cands {
            if keep.contains_key(&text) {
                continue;
            }
            let (size, gray) = match rank {
                0 => (13.5, 215),
                1 => (12.0, 150),
                2 => (if pop >= 10.0 { 13.5 } else { 12.5 }, 205),
                _ => (11.0, 150),
            };
            let g = painter.layout_no_wrap(text.clone(), FontId::proportional(size), Color32::WHITE);
            let r = Rect::from_center_size(p, g.size()).expand(5.0);
            if !self.rect.contains_rect(r) || placed.iter().any(|o| o.intersects(r)) {
                continue;
            }
            placed.push(r);
            let born = *self.label_seen.get(&text).unwrap_or(&now);
            let a = (now.duration_since(born).as_secs_f32() / 0.25).min(1.0);
            if a < 1.0 {
                fading = true;
            }
            let pos = p - g.size() / 2.0;
            let shadow = painter.layout_no_wrap(text.clone(), FontId::proportional(size), Color32::from_black_alpha((200.0 * a) as u8));
            for o in [vec2(1.0, 0.0), vec2(-1.0, 0.0), vec2(0.0, 1.0), vec2(0.0, -1.0)] {
                painter.galley(pos + o, shadow.clone(), Color32::BLACK);
            }
            painter.galley_with_override_text_color(pos, g, Color32::from_gray(gray).gamma_multiply(a));
            keep.insert(text, born);
        }
        self.label_seen = keep;
        fading
    }
}

//! "Set Location": a card over whatever is open, with a map of its own, a pin
//! held in its middle and a bar with the spot under it. What is under the card
//! is drawn as before and gets no input at all: `take_input` keeps the wheel,
//! keys and fingers from egui, `ui` hides the pointer while it draws, and the
//! card's backdrop takes every press.

use super::faces_ui::{accent_btn, btn_width};
use super::*;
use tv_people::MediaRef;

/// The title row under the pill, and the map's margin in the card.
const HEAD: f32 = 38.0;
const INSET: f32 = 8.0;

pub(super) struct Placing {
    ids: Vec<i64>,
    /// None of them has a place yet ("Add Location").
    adding: bool,
    /// The items' present place (lon, lat), being read.
    asking: Option<Receiver<Option<(f64, f64)>>>,
    /// The card, once that is read.
    sheet: Option<Sheet>,
    /// What was kept out of egui for the card's map.
    feed: tv_map::Feed,
    /// Fingers on the screen, and the first two's middle and spread last frame.
    fingers: Vec<(u64, Pos2)>,
    pinch: Option<(Pos2, f32)>,
    /// The camera last frame, and when it last changed: the pin lifts.
    seen: Option<tv_map::Camera>,
    moved: Option<Instant>,
    lift: Spring,
}

impl Placing {
    /// How far up the card is, 0..1.
    pub(super) fn shown(&self) -> f32 {
        self.sheet.as_ref().map_or(0.0, |s| s.t.value.clamp(0.0, 1.0))
    }

    /// Takes wheel, zoom, keys and fingers on the screen out of `raw`: only the
    /// card's map sees them.
    pub(super) fn take_input(&mut self, raw: &mut egui::RawInput) {
        let Placing { feed, fingers, pinch, .. } = self;
        raw.events.retain(|e| match e {
            egui::Event::MouseWheel { .. } | egui::Event::Zoom(_) | egui::Event::Key { pressed: true, .. } => {
                feed.events.push(e.clone());
                false
            }
            egui::Event::Text(_) | egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_) | egui::Event::Ime(_) => false,
            egui::Event::Touch { id, phase, pos, .. } => match phase {
                egui::TouchPhase::Start | egui::TouchPhase::Move => {
                    match fingers.iter_mut().find(|f| f.0 == id.0) {
                        Some(f) => f.1 = *pos,
                        None => fingers.push((id.0, *pos)),
                    }
                    false
                }
                // (lifts go through, for fingers egui saw land)
                egui::TouchPhase::End | egui::TouchPhase::Cancel => {
                    fingers.retain(|f| f.0 != id.0);
                    true
                }
            },
            _ => true,
        });
        let now = (fingers.len() >= 2).then(|| {
            let (a, b) = (fingers[0].1, fingers[1].1);
            (a + (b - a) / 2.0, a.distance(b).max(1.0))
        });
        feed.multi = now.map(|(mid, spread)| {
            let (was, wide) = pinch.unwrap_or((mid, spread));
            (mid, spread / wide, mid - was)
        });
        *pinch = now;
    }
}

/// The first of these items' places, as (lon, lat).
fn present_place(c: &rusqlite::Connection, ids: &[i64]) -> Option<(f64, f64)> {
    ids.iter().find_map(|id| {
        let p: (Option<f64>, Option<f64>) = c.query_row("SELECT lat, lon FROM media WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).ok()?;
        p.0.zip(p.1).filter(|p| *p != (0.0, 0.0)).map(|(lat, lon)| (lon, lat))
    })
}

/// The pin, its tip at `tip`, about 34 x 48 points: a smooth teardrop and a
/// darker dot, drawn in a box of 465 x 660. `lift` raises it off its shadow.
fn paint_pin(p: &egui::Painter, tip: Pos2, lift: f32, accent: Color32) {
    const S: f32 = 48.0 / 660.0;
    const MID: f32 = 232.5;
    // the right side from the top down to the tip, as cubic curves
    const CURVES: [[(f32, f32); 3]; 4] = [
        [(361.0, 0.0), (465.0, 99.0), (465.0, 222.0)],
        [(465.0, 290.0), (440.0, 350.0), (395.0, 420.0)],
        [(345.0, 498.0), (290.0, 562.0), (258.0, 635.0)],
        [(248.0, 655.0), (240.0, 660.0), (MID, 660.0)],
    ];
    let low = 1.0 - 0.45 * lift.clamp(0.0, 1.0);
    p.add(Shape::ellipse_filled(tip, Vec2::new(7.0, 2.5) * low, Color32::from_black_alpha((110.0 * low) as u8)));
    let raised = tip - Vec2::new(0.0, 7.0 * lift);
    let at = |x: f32, y: f32| raised + Vec2::new(x - MID, y - 660.0) * S;
    let mut right = vec![(MID, 0.0)];
    for [b, c, d] in CURVES {
        let a = right[right.len() - 1];
        for i in 1..=10 {
            let t = i as f32 / 10.0;
            let u = 1.0 - t;
            let k = [u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t];
            right.push((k[0] * a.0 + k[1] * b.0 + k[2] * c.0 + k[3] * d.0, k[0] * a.1 + k[1] * b.1 + k[2] * c.1 + k[3] * d.1));
        }
    }
    let left = right[1..right.len() - 1].iter().rev().map(|&(x, y)| (2.0 * MID - x, y));
    let edge: Vec<Pos2> = right.iter().copied().chain(left).map(|(x, y)| at(x, y)).collect();
    // not convex: a fan from the dot's middle, and a 1 px soft rim
    let body = tv_people::deep(accent, false);
    let px = 1.0 / p.ctx().pixels_per_point();
    let n = edge.len();
    let mut mesh = Mesh::default();
    mesh.colored_vertex(at(MID, 228.0), body);
    for i in 0..n {
        let d = edge[(i + 1) % n] - edge[(i + n - 1) % n];
        let out = Vec2::new(d.y, -d.x).normalized() * (px / 2.0);
        mesh.colored_vertex(edge[i] - out, body);
        mesh.colored_vertex(edge[i] + out, Color32::TRANSPARENT);
    }
    for i in 0..n {
        let (a, b) = (1 + 2 * i as u32, 1 + 2 * ((i + 1) % n) as u32);
        mesh.add_triangle(0, a, b);
        mesh.add_triangle(a, a + 1, b + 1);
        mesh.add_triangle(a, b + 1, b);
    }
    p.add(Shape::mesh(mesh));
    let mut dot = egui::ecolor::Hsva::from(body);
    dot.v *= 0.47;
    p.circle_filled(at(MID, 228.0), 90.0 * S, Color32::from(dot));
}

impl App {
    /// "Edit Location" / "Add Location": choose a place for these items.
    pub(super) fn ask_place(&mut self, items: Vec<MediaRef>) {
        if items.is_empty() || self.placing.is_some() {
            return;
        }
        let ids: Vec<i64> = items.iter().map(|m| m.id).collect();
        let (tx, rx) = channel();
        let (db, ctx, want) = (self.data_dir.join("library.db"), self.ctx.clone(), ids.clone());
        std::thread::spawn(move || {
            let _ = tx.send(tv_core::db::open_reader(&db).ok().and_then(|c| present_place(&c, &want)));
            ctx.request_repaint();
        });
        // a video stays paused where it is (the menu's own pause too)
        if let Some(v) = self.video.as_mut() {
            let st = v.state();
            if st.loaded && !st.paused {
                v.pause();
            }
        }
        self.menu_paused = false;
        // what goes on by itself underneath stops
        self.stop_live();
        self.peek = None;
        self.pending_click = None;
        self.touches.clear();
        self.stop_glide();
        self.placing = Some(Placing {
            ids,
            adding: items.iter().all(|m| !m.placed),
            asking: Some(rx),
            sheet: None,
            feed: tv_map::Feed::default(),
            fingers: Vec::new(),
            pinch: None,
            seen: None,
            moved: None,
            lift: Spring::with(0.0, crate::anim::BOUNCE, 0.002),
        });
    }

    /// A touchpad glide under way ends here (it isn't the next thing's).
    fn stop_glide(&mut self) {
        self.tp_scroll.begin();
        self.tp_zoom_vel = 0.0;
    }

    /// The card's map, opened on `at` (lon, lat), else where the Map tab is,
    /// else framed on the photos. The Map tab's own map is left alone.
    fn open_place_map(&mut self, at: Option<(f64, f64)>) {
        let sources = self.map.sources();
        // (made again after a map download: the archives are new)
        let old = self.place_map.take().filter(|m| std::sync::Arc::ptr_eq(&m.sources(), &sources));
        let mut map = old.unwrap_or_else(|| {
            let mut m = tv_map::MapView::sharing(&self.map);
            m.choosing = true;
            m.plain_pointer = true;
            Box::new(m)
        });
        map.follow(&self.map);
        let last = self.map.user_camera();
        map.open_at(match at {
            Some((lon, lat)) => {
                let (x, y) = tv_map::points::lonlat_to_world(lon, lat);
                Some(tv_map::Camera { x, y, zoom: last.map_or(14.0, |c| c.zoom.max(14.0)) })
            }
            None => last,
        });
        self.place_map = Some(map);
    }

    /// Over everything but the window's own chrome and the toast.
    pub(super) fn place_card(&mut self, ui: &mut egui::Ui, full: Rect) {
        let Some(mut p) = self.placing.take() else { return };
        ui.ctx().set_cursor_icon(CursorIcon::Default);
        // nothing under the card takes a press
        ui.interact(full, egui::Id::unique("place_back"), Sense::click_and_drag());
        if let Some(at) = p.asking.as_ref().and_then(|rx| rx.try_recv().ok()) {
            p.asking = None;
            self.open_place_map(at);
            p.sheet = Some(Sheet::open(Fit::Full));
        }
        let Some(mut map) = self.place_map.take() else {
            // still being read
            p.feed.events.clear();
            self.placing = Some(p);
            return;
        };
        let up = self.draw_place(ui, full, &mut p, &mut map);
        self.place_map = Some(map);
        if up {
            self.placing = Some(p);
        } else {
            self.stop_glide();
            ui.ctx().request_repaint();
        }
    }

    /// False once the card is gone.
    fn draw_place(&mut self, ui: &mut egui::Ui, full: Rect, p: &mut Placing, map: &mut tv_map::MapView) -> bool {
        let Some(sheet) = p.sheet.as_mut() else {
            p.feed.events.clear();
            return true;
        };
        // where the Locked Folder's card sits; over the viewer, under the title bar
        let canvas = if self.mode == Mode::Viewer {
            let top = if self.fullscreen { 0.0 } else { TITLE_H };
            Rect::from_min_max(Pos2::new(full.left(), full.top() + top), full.max)
        } else {
            self.page_canvas(full, false)
        };
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        if sheet.step(dt, canvas, false) {
            ui.ctx().request_repaint();
        }
        if sheet.gone() {
            return false;
        }
        let up = !sheet.closing();
        ui.painter().rect_filled(full, 0.0, Color32::from_black_alpha((110.0 * sheet.progress(canvas)) as u8));
        let r = sheet.draw(ui, canvas, egui::Id::unique("place_sheet"));
        let paint = ui.painter_at(canvas);

        // a pin and the name, then how many
        let bold = FontId::new(crate::theme::TEXT_TITLE, FontFamily::Name("bold".into()));
        let title = paint.layout_no_wrap(if p.adding { "Add Location" } else { "Set Location" }.to_string(), bold, Color32::from_gray(235));
        let count = (p.ids.len() > 1).then(|| paint.layout_no_wrap(tv_people::items(p.ids.len() as u32), FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(140)));
        let y = r.top() + crate::sheet::PILL_ZONE + 16.0;
        let x = r.center().x - (24.0 + title.size().x + count.as_ref().map_or(0.0, |c| 10.0 + c.size().x)) / 2.0;
        paint.text(Pos2::new(x + 8.0, y), Align2::CENTER_CENTER, "\u{E707}", icon_font(15.0), self.accent);
        let after = x + 24.0 + title.size().x;
        paint.galley(Pos2::new(x + 24.0, y - title.size().y / 2.0), title, Color32::WHITE);
        if let Some(c) = count {
            paint.galley(Pos2::new(after + 10.0, y - c.size().y / 2.0), c, Color32::WHITE);
        }

        // the map, its corners rounded by the card's colour around them
        let m = Rect::from_min_max(Pos2::new(r.left() + INSET, r.top() + crate::sheet::PILL_ZONE + HEAD), r.max - Vec2::splat(INSET));
        let pressed = |k: Key| p.feed.events.iter().any(|e| matches!(e, egui::Event::Key { key, pressed: true, repeat: false, .. } if *key == k));
        let (esc, enter) = (pressed(Key::Escape), pressed(Key::Enter));
        let feed = std::mem::take(&mut p.feed);
        map.follow(&self.map);
        map.accent = self.accent;
        if up {
            map.feed = feed;
        }
        let mut child = ui.new_child(egui::UiBuilder::new().scope_id(egui::Id::unique("place_map")).max_rect(m));
        child.set_clip_rect(m.intersect(canvas));
        let dragged = map.show_in(&mut child, m).response.dragged();
        let rounding = crate::theme::R_CARD + 3.0;
        paint.add(Shape::Rect(RectShape::stroke(m.expand(3.0), rounding, Stroke::new(6.0, crate::sheet::COLOR), egui::StrokeKind::Middle)));

        // the pin stands in the middle; it lifts while the map moves
        let cam = map.camera();
        if p.seen.is_some_and(|c| c != cam) {
            p.moved = Some(Instant::now());
        }
        p.seen = Some(cam);
        let moving = dragged || p.moved.is_some_and(|t| t.elapsed() < Duration::from_millis(90));
        p.lift.target = if moving && !crate::anim::reduced_motion() { 1.0 } else { 0.0 };
        if p.lift.step(dt) || moving {
            ui.ctx().request_repaint();
        }
        paint_pin(&ui.painter_at(m.intersect(canvas)), m.center(), p.lift.value, self.accent);

        // the bar: the spot, Cancel, Set Location (in two rows when narrow)
        let (lon, lat) = map.middle();
        let font = FontId::proportional(crate::theme::TEXT_BODY);
        // (a fixed width, so nothing moves as the numbers change)
        let coords_w = paint.layout_no_wrap(crate::info::geo_text(88.88888, 188.88888), font.clone(), Color32::WHITE).size().x + 8.0;
        let set_w = btn_width(&paint, "Set Location");
        let cancel_w = 84.0;
        let buttons = cancel_w + 8.0 + set_w;
        let one = 14.0 + coords_w + 14.0 + buttons + 10.0;
        let wide = one <= m.width() - 16.0;
        let size = if wide { Vec2::new(one, 54.0) } else { Vec2::new(coords_w.max(buttons) + 20.0, 86.0) };
        // (above the map's credit line)
        let bar = Rect::from_min_size(Pos2::new(m.center().x - size.x / 2.0, m.bottom() - 24.0 - size.y), size);
        ui.interact(bar, egui::Id::unique("place_bar"), Sense::click_and_drag());
        let shadow = egui::Shadow { offset: [0, 4], blur: 18, spread: 0, color: Color32::from_black_alpha(120) };
        paint.add(shadow.as_shape(bar, crate::theme::R_CARD));
        paint.rect_filled(bar, crate::theme::R_CARD, crate::theme::CARD);
        let (right, coords) = if wide {
            (bar.right() - 10.0, Pos2::new(bar.left() + 14.0 + coords_w / 2.0, bar.center().y))
        } else {
            (bar.center().x + buttons / 2.0, Pos2::new(bar.center().x, bar.top() + 22.0))
        };
        paint.text(coords, Align2::CENTER_CENTER, crate::info::geo_text(lat, lon), font, Color32::from_gray(210));
        let set = Rect::from_min_size(Pos2::new(right - set_w, bar.bottom() - 44.0), Vec2::new(set_w, 34.0));
        let cancel = Rect::from_min_size(Pos2::new(set.left() - 8.0 - cancel_w, set.top()), Vec2::new(cancel_w, 34.0));
        let cancelled = flyout_btn(ui, &paint, cancel, "Cancel", FontId::proportional(crate::theme::TEXT_LABEL), 1.0, up, egui::Id::unique("place_cancel"), "");
        // (0, 0 means "no location")
        let somewhere = lat.abs() > 1e-6 || lon.abs() > 1e-6;
        let chosen = accent_btn(ui, &paint, set, "Set Location", up && somewhere, self.accent, egui::Id::unique("place_set"), 1.0);

        if up {
            if cancelled || esc {
                sheet.close();
            } else if somewhere && (chosen || enter) {
                // the spot under the pin now, even mid-fling
                map.stop_motion();
                self.edit_metadata(p.ids.clone(), meta::Edit::Place(lat, lon));
                sheet.close();
            }
            if sheet.closing() {
                ui.ctx().request_repaint();
            }
        }
        true
    }
}

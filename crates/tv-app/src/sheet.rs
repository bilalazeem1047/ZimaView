//! A card that slides up from the bottom with a thin pill at its top: drag
//! the pill or scroll down past the top of its content to pull it down
//! (it follows the fingers), let go to dismiss or spring back. Used for the
//! person page, the month page and the map's results.

use crate::anim::Spring;
use eframe::egui::{self, Color32, Pos2, Rect, Sense, Vec2};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    /// The whole window.
    Full,
    /// The right half when the window is wider than tall, else the bottom half.
    Half,
}

pub const PILL_ZONE: f32 = 26.0;
const RADIUS: f32 = 14.0;
pub const COLOR: Color32 = Color32::from_rgb(15, 15, 18);

pub struct Sheet {
    /// 0 = below the window, 1 = up.
    pub t: Spring,
    /// Pulled down by this many points (follows the fingers, springs back).
    drag: Spring,
    hist: Vec<(Instant, f32)>,
    last_pull: Option<Instant>,
    pill_live: bool,
    pub fit: Fit,
}

impl Sheet {
    pub fn open(fit: Fit) -> Self {
        let mut t = Spring::with(0.0, crate::anim::SHEET, 0.001);
        t.target = 1.0;
        Sheet { t, drag: Spring::with(0.0, crate::tune::SHEET_DRAG, 0.3), hist: Vec::new(), last_pull: None, pill_live: false, fit }
    }

    pub fn close(&mut self) {
        self.close_quick();
    }

    /// Going away is quicker than coming up (it keeps its speed).
    fn close_quick(&mut self) {
        let v = self.t.velocity;
        self.t = Spring::with(self.t.value, crate::anim::STANDARD, 0.001);
        self.t.velocity = v;
        self.t.target = 0.0;
    }

    pub fn closing(&self) -> bool {
        self.t.target < 0.5
    }

    /// Opening, closing or being dragged (not at rest).
    pub fn moving(&self) -> bool {
        !self.t.settled() || self.pulling()
    }

    /// Fully down after closing: drop it.
    pub fn gone(&self) -> bool {
        self.closing() && self.t.value < 0.002 && self.drag.value < 1.0
    }

    /// Where it rests when open.
    pub fn frame(fit: Fit, canvas: Rect) -> Rect {
        match fit {
            Fit::Full => canvas,
            Fit::Half if canvas.width() > canvas.height() => Rect::from_min_max(Pos2::new(canvas.center().x, canvas.top()), canvas.max),
            Fit::Half => Rect::from_min_max(Pos2::new(canvas.left(), canvas.center().y), canvas.max),
        }
    }

    /// Where it is now.
    pub fn rect(&self, canvas: Rect) -> Rect {
        let f = Self::frame(self.fit, canvas);
        let down = (1.0 - self.t.value) * (f.height() + 30.0) + self.drag.value.max(0.0);
        f.translate(Vec2::new(0.0, down))
    }

    /// How far up it is, 0..1 (pulling counts): shared elements and the
    /// backdrop follow this.
    pub fn progress(&self, canvas: Rect) -> f32 {
        let f = Self::frame(self.fit, canvas);
        let down = (1.0 - self.t.value) * f.height() + self.drag.value.max(0.0);
        (1.0 - down / f.height().max(1.0)).clamp(0.0, 1.0)
    }

    /// True while a pull is moving it (content should not scroll).
    pub fn pulling(&self) -> bool {
        self.drag.value > 0.5 || self.pill_live || self.last_pull.is_some()
    }

    /// Fingers / wheel moved it down by `dy` points (negative = back up).
    pub fn pull(&mut self, dy: f32) {
        if dy == 0.0 {
            return;
        }
        let now = Instant::now();
        self.drag.set((self.drag.value + dy).max(0.0));
        self.hist.push((now, dy));
        self.hist.retain(|(t, _)| now.duration_since(*t) < Duration::from_millis(200));
        self.last_pull = Some(now);
    }

    /// Let go: dismiss if pulled far or flicked down, else spring back.
    pub fn release(&mut self, canvas: Rect) {
        let Some(last) = self.last_pull.take() else { return };
        let h = Self::frame(self.fit, canvas).height().max(1.0);
        let window = Duration::from_millis(100);
        let v: f32 = self.hist.iter().filter(|(t, _)| last.duration_since(*t) <= window).map(|(_, d)| d).sum::<f32>() / window.as_secs_f32();
        self.hist.clear();
        if self.drag.value > 0.28 * h || v > 650.0 {
            // the pull becomes the close: carry its position and speed
            self.t.value = (self.t.value - self.drag.value / h).max(0.0);
            self.close_quick();
            self.t.velocity = -v.max(0.0) / h;
            self.drag.set(0.0);
        } else {
            self.drag.target = 0.0;
            self.drag.velocity = v;
        }
    }

    /// Advance the springs; `released` = a touchpad gesture ended this frame.
    /// Wheel pulls with no lift event end after a short pause.
    pub fn step(&mut self, dt: f32, canvas: Rect, released: bool) -> bool {
        if !self.pill_live {
            if let Some(last) = self.last_pull {
                if released || last.elapsed() > Duration::from_millis(140) {
                    self.release(canvas);
                }
            }
        }
        let mut moving = self.t.step(dt);
        if self.last_pull.is_none() {
            moving |= self.drag.step(dt);
        }
        moving || self.last_pull.is_some()
    }

    /// Background, top corners and the pill; dragging the pill pulls the sheet.
    pub fn draw(&mut self, ui: &mut egui::Ui, canvas: Rect, id: egui::Id) -> Rect {
        let r = self.rect(canvas);
        let p = ui.painter();
        let shadow = 18.0;
        for i in 0..6 {
            let e = shadow * (i as f32 + 1.0) / 6.0;
            p.rect_filled(r.expand(e), RADIUS + e, Color32::from_black_alpha((16.0 - 2.4 * i as f32) as u8));
        }
        let round = egui::CornerRadius { nw: RADIUS as u8, ne: RADIUS as u8, sw: 0, se: 0 };
        p.rect_filled(r, round, COLOR);
        let pill = Rect::from_center_size(Pos2::new(r.center().x, r.top() + 11.0), Vec2::new(38.0, 5.0));
        let zone = Rect::from_min_max(r.min, Pos2::new(r.right(), r.top() + PILL_ZONE));
        let resp = ui.interact(zone, id.with("pill"), Sense::click_and_drag());
        let hot = resp.hovered() || resp.dragged();
        p.rect_filled(pill, 3.0, Color32::from_white_alpha(if hot { 110 } else { 70 }));
        if resp.dragged() {
            self.pill_live = true;
            self.pull(resp.drag_delta().y);
        }
        if resp.drag_stopped() {
            self.pill_live = false;
            self.release(canvas);
        }
        if resp.clicked() {
            self.close();
        }
        r
    }
}

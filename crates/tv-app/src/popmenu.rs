//! The "..." menu: a card that grows out of its button with a spring. Shared
//! by the viewer and the person page (and the grid's sort button).

use crate::anim::Spring;
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};

pub enum Row<'a> {
    Item {
        icon: Option<&'a str>,
        label: &'a str,
        keys: &'a str,
        danger: bool,
        /// A switch drawn left of the shortcut (on / off).
        switch: Option<bool>,
        /// A check mark on the right (the picked option of a choice).
        checked: bool,
        /// Greyed out, not clickable.
        disabled: bool,
    },
    Sep,
    /// A destructive action: red icon, ordinary text.
    Delete { icon: &'a str, label: &'a str, keys: &'a str },
    /// Opens in place to show the `Child` rows that follow it. Choosing it
    /// is never returned by `show`.
    Expand { icon: &'a str, label: &'a str },
    Child { icon: &'a str, label: &'a str },
}

pub struct PopMenu {
    pub open: bool,
    anim: Spring,
    /// An `Expand` row is open; `sub` is how far.
    expanded: bool,
    sub: Spring,
    was_open: bool,
    salt: &'static str,
    /// A right-click outside it while open: it closed at once, and the
    /// owner opens what that right-click opens (taken with `take_reopen`).
    reopen: Option<Pos2>,
    /// The pass it was last drawn in.
    drawn: u64,
}

const ROW: f32 = 34.0;
const SEP: f32 = 9.0;
const PAD: f32 = 6.0;

impl PopMenu {
    pub fn new(salt: &'static str) -> Self {
        PopMenu { open: false, anim: Spring::with(0.0, crate::anim::QUICK, 0.002), expanded: false, sub: Spring::with(0.0, crate::anim::QUICK, 0.002), was_open: false, salt, reopen: None, drawn: 0 }
    }

    /// Shown at all (open, or still shrinking away).
    pub fn visible(&self) -> bool {
        self.open || self.anim.value > 0.01
    }

    /// Open and on screen (one left open on a tab that was switched away
    /// from isn't).
    pub fn up(&self, ctx: &egui::Context) -> bool {
        self.open && ctx.cumulative_pass_nr() <= self.drawn + 1
    }

    /// Where a right-click closed it (see `reopen`).
    pub fn take_reopen(&mut self) -> Option<Pos2> {
        self.reopen.take()
    }

    /// Jump closed with no animation (the thing it belongs to went away).
    pub fn reset(&mut self) {
        self.open = false;
        self.anim.set(0.0);
        self.collapse();
    }

    fn collapse(&mut self) {
        self.expanded = false;
        self.sub.set(0.0);
    }

    /// The button it hangs from: pressed look while held or open; a click
    /// toggles. Draws the glyph; returns the button's response.
    pub fn button(&mut self, ui: &mut egui::Ui, painter: &egui::Painter, r: Rect, glyph: &str, size: f32, color: Color32, live: bool) -> Option<egui::Response> {
        // (drag too: a press on it must not reach a grid under it)
        let resp = if live { Some(ui.interact(r, egui::Id::unique((self.salt, "btn")), Sense::click_and_drag())) } else { None };
        let hot = resp.as_ref().is_some_and(|r| r.is_pointer_button_down_on()) || self.open;
        if hot {
            painter.circle_filled(r.center(), r.width().min(r.height()) / 2.0 - 1.0, Color32::from_white_alpha((34.0 * color.a() as f32 / 255.0) as u8));
        }
        painter.text(r.center(), Align2::CENTER_CENTER, glyph, crate::app::icon_font(size), color);
        if resp.as_ref().is_some_and(|r| r.clicked()) {
            self.open = !self.open;
        }
        resp
    }

    /// Draw the menu hanging below `anchor` (its top-right corner when
    /// `from_right`, else its top-left). Call after whatever lies under it:
    /// a click anywhere else in `canvas` closes it. Returns the picked row.
    pub fn show(&mut self, ui: &mut egui::Ui, canvas: Rect, anchor: Pos2, from_right: bool, width: f32, rows: &[Row], accent: Color32) -> Option<usize> {
        self.drawn = ui.ctx().cumulative_pass_nr();
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        self.anim.target = if self.open { 1.0 } else { 0.0 };
        if self.anim.step(dt) {
            ui.ctx().request_repaint();
        }
        let t = self.anim.value.clamp(0.0, 1.0);
        // every opening starts closed up
        if (self.open && !self.was_open) || (t <= 0.01 && !self.open) {
            self.collapse();
        }
        self.was_open = self.open;
        if t <= 0.01 && !self.open {
            return None;
        }
        if self.open {
            // a click anywhere else closes it (registered first: the rows win);
            // drags are sensed too, or a held press falls to the grid under it
            let bg = ui.interact(canvas, egui::Id::unique((self.salt, "bg")), Sense::click_and_drag());
            // (not the right button Windows sends when a held finger lifts)
            if crate::touch::right_clicked(ui.ctx(), &bg) {
                self.reset();
                self.reopen = bg.interact_pointer_pos();
                return None;
            }
            if bg.clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.open = false;
            }
        }
        self.sub.target = if self.expanded { 1.0 } else { 0.0 };
        if self.sub.step(dt) {
            ui.ctx().request_repaint();
        }
        let e = self.sub.value.clamp(0.0, 1.0);
        let icons = rows.iter().any(|r| matches!(r, Row::Item { icon: Some(_), .. } | Row::Delete { .. } | Row::Expand { .. }));
        let height = |e: f32| {
            rows.iter()
                .map(|r| match r {
                    Row::Sep => SEP,
                    Row::Child { .. } => ROW * e,
                    _ => ROW,
                })
                .sum::<f32>()
                + PAD * 2.0
        };
        let (base, h) = (height(0.0), height(e));
        let k = 0.92 + 0.08 * t;
        // always inside the window: flipped left / up at an edge, then nudged
        // in (opened out it keeps its place, shifting only if it would leave)
        let win = ui.ctx().content_rect().shrink(8.0);
        let from_right = from_right || anchor.x + width > win.right();
        let up = anchor.y + base > win.bottom() && anchor.y - base >= win.top();
        let (w, hk) = (width * k, h * k);
        let x0 = if from_right { anchor.x - w } else { anchor.x };
        let y0 = if up { anchor.y - base * k } else { anchor.y };
        let x0 = x0.clamp(win.left(), (win.right() - w).max(win.left()));
        let y0 = y0.clamp(win.top(), (win.bottom() - hk).max(win.top()));
        let card = Rect::from_min_size(Pos2::new(x0, y0), Vec2::new(w, hk));
        if self.open {
            // the whole card swallows presses (separators, greyed rows)
            ui.interact(card, egui::Id::unique((self.salt, "card")), Sense::click_and_drag());
        }
        let p = ui.painter_at(ui.ctx().content_rect());
        p.rect_filled(card.translate(Vec2::new(0.0, 4.0)).expand(2.0), 12.0, Color32::from_black_alpha((70.0 * t) as u8));
        p.rect(card, crate::theme::R_MENU, crate::theme::MENU.gamma_multiply(t), Stroke::new(1.0, Color32::from_white_alpha((18.0 * t) as u8)), egui::StrokeKind::Inside);
        let mut y = card.top() + PAD * k;
        let mut chosen = None;
        // the rest steps back a little while a row is opened out
        let dim = t * (1.0 - 0.3 * e);
        for (i, row) in rows.iter().enumerate() {
            let (icon, label, keys, red, switch, checked, disabled, a) = match *row {
                Row::Sep => {
                    let ly = y + SEP * k / 2.0;
                    p.line_segment([Pos2::new(card.left() + 10.0, ly), Pos2::new(card.right() - 10.0, ly)], Stroke::new(1.0, Color32::from_white_alpha((22.0 * dim) as u8)));
                    y += SEP * k;
                    continue;
                }
                Row::Item { icon, label, keys, danger, switch, checked, disabled } => {
                    (icon, label, keys, (danger, danger), switch, checked, disabled, dim)
                }
                Row::Delete { icon, label, keys } => (Some(icon), label, keys, (true, false), None, false, false, dim),
                Row::Expand { icon, label } => (Some(icon), label, "", (false, false), None, false, false, t),
                Row::Child { icon, label } => (Some(icon), label, "", (false, false), None, false, false, t * e),
            };
            let child = matches!(row, Row::Child { .. });
            let slot = if child { ROW * e * k } else { ROW * k };
            if child && e <= 0.01 {
                continue;
            }
            // a child slides down into its slot, indented
            let (dy, indent) = if child { (-(1.0 - e) * 10.0, 16.0) } else { (0.0, 0.0) };
            let r = Rect::from_min_size(Pos2::new(card.left() + 5.0, y + dy), Vec2::new(card.width() - 10.0, ROW * k));
            let shown = Rect::from_min_size(Pos2::new(r.left(), y), Vec2::new(r.width(), slot));
            y += slot;
            if !self.open || disabled || (child && (!self.expanded || e < 0.5)) {
                // shrinking away (or greyed out): drawn, not clickable
            } else {
                let resp = ui.interact(shown, egui::Id::unique((self.salt, "row", i)), Sense::click_and_drag());
                if resp.hovered() {
                    p.rect_filled(shown, 6.0, Color32::from_white_alpha((20.0 * t) as u8));
                }
                if resp.clicked() {
                    if matches!(row, Row::Expand { .. }) {
                        self.expanded = !self.expanded;
                        ui.ctx().request_repaint();
                    } else {
                        chosen = Some(i);
                    }
                }
            }
            let text = if disabled { Color32::from_gray(110) } else if red.1 { crate::theme::DANGER_TEXT } else { Color32::from_gray(235) };
            let tint = if red.0 && !disabled { crate::theme::DANGER_TEXT } else { text };
            let p = p.with_clip_rect(shown.intersect(p.clip_rect()));
            let mut x = r.left() + 12.0 + indent;
            if let Some(g) = icon {
                p.text(Pos2::new(x, r.center().y), Align2::LEFT_CENTER, g, crate::app::icon_font(13.5), tint.gamma_multiply(a));
            }
            if icons {
                x += 24.0;
            }
            p.text(Pos2::new(x, r.center().y), Align2::LEFT_CENTER, label, FontId::proportional(crate::theme::TEXT_LABEL), text.gamma_multiply(a));
            if matches!(row, Row::Expand { .. }) {
                // a chevron, turning from "right" to "down"
                let c = Pos2::new(r.right() - 16.0, r.center().y);
                let turn = egui::emath::Rot2::from_angle(e * std::f32::consts::FRAC_PI_2);
                let at = |x: f32, y: f32| c + turn * Vec2::new(x, y);
                let line = Stroke::new(1.5, Color32::from_gray(150).gamma_multiply(a));
                p.line_segment([at(-2.0, -4.0), at(2.0, 0.0)], line);
                p.line_segment([at(2.0, 0.0), at(-2.0, 4.0)], line);
            }
            // a toggle sits at the far right, its shortcut just before it
            let keys_x = if switch.is_some() { r.right() - 40.0 } else { r.right() - 12.0 };
            p.text(Pos2::new(keys_x, r.center().y), Align2::RIGHT_CENTER, keys, FontId::proportional(crate::theme::TEXT_NOTE), Color32::from_gray(140).gamma_multiply(a));
            if checked {
                p.text(Pos2::new(r.right() - 12.0, r.center().y), Align2::RIGHT_CENTER, "\u{E73E}", crate::app::icon_font(12.0), accent.gamma_multiply(a));
            }
            if let Some(on) = switch {
                // a round checkbox
                let c = Pos2::new(r.right() - 20.0, r.center().y);
                let on = crate::anim::animate_bool(ui.ctx(), egui::Id::unique((self.salt, "sw", i)), on, crate::anim::QUICK);
                let fill = tv_people::deep(accent, false);
                p.circle_stroke(c, 8.5, Stroke::new(1.5, Color32::from_gray(150).lerp_to_gamma(fill, on).gamma_multiply(a)));
                if on > 0.01 {
                    p.circle_filled(c, 9.25 * on, fill.gamma_multiply(a));
                    p.text(c, Align2::CENTER_CENTER, "\u{E73E}", crate::app::icon_font((10.0 * on).max(0.5)), Color32::WHITE.gamma_multiply(a * on));
                }
            }
        }
        if chosen.is_some() {
            self.open = false;
        }
        chosen
    }
}

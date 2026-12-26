//! The one "are you sure?" card: the same dimming, card, buttons,
//! spring and keys for every question the app asks.

use crate::anim::Spring;
use crate::theme;
use eframe::egui::{self, Align2, Color32, FontId, Key, Pos2, Rect, Sense, Stroke, Vec2};

/// What a card says.
#[derive(Clone, PartialEq)]
pub struct Ask {
    pub title: String,
    /// Lines under the title, each with how it looks.
    pub lines: Vec<(String, Line)>,
    pub cancel: &'static str,
    pub go: &'static str,
    /// The go button is red (deletes) rather than the accent colour.
    pub danger: bool,
    /// Enter and Esc answer it (off where the caller already takes them).
    pub keys: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Line {
    /// A file name, size or place: a little brighter.
    Detail,
    /// An explanation.
    Note,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Answer {
    Go,
    Cancel,
    /// A tap or click outside the card.
    Outside,
}

/// A card's spring, and what it last asked so it can fade out after.
pub struct Confirm {
    t: Spring,
    last: Option<Ask>,
    id: &'static str,
}

impl Confirm {
    pub fn new(id: &'static str) -> Self {
        Confirm { t: Spring::with(0.0, crate::anim::POP, 0.002), last: None, id }
    }

    /// Gone at once, with no fade (its screen went away under it).
    pub fn reset(&mut self) {
        self.last = None;
        self.t.set(0.0);
    }

    /// Draws the card over `area` while `ask` is Some, and for a moment
    /// after while it fades. Answers only while open.
    pub fn show(&mut self, ui: &mut egui::Ui, area: Rect, ask: Option<Ask>, accent: Color32) -> Option<Answer> {
        let open = ask.is_some();
        if let Some(a) = ask {
            self.last = Some(a);
        }
        self.t.target = if open { 1.0 } else { 0.0 };
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        if self.t.step(dt) {
            ui.ctx().request_repaint();
        }
        let t = self.t.value.clamp(0.0, 1.0);
        if !open && t <= 0.01 {
            self.last = None;
            self.t.set(0.0);
            return None;
        }
        let Some(ask) = &self.last else { return None };
        let p = ui.painter_at(area);
        p.rect_filled(area, 0.0, Color32::from_black_alpha((theme::SCRIM_ALPHA * t) as u8));
        // (a fading card takes no input, so a second tap can't answer it twice)
        let backdrop = ui.interact(area, egui::Id::unique((self.id, "back")), if open { Sense::click() } else { Sense::hover() });

        let w = 420.0_f32.min(area.width() - 40.0).max(200.0);
        let wrap = w - 48.0;
        let title = p.layout(ask.title.clone(), FontId::proportional(theme::TEXT_TITLE), Color32::WHITE.gamma_multiply(t), wrap);
        let lines: Vec<_> = ask
            .lines
            .iter()
            .map(|(s, kind)| {
                let (size, c) = match kind {
                    Line::Detail => (theme::TEXT_BODY, Color32::from_gray(theme::GREY_SECOND)),
                    Line::Note => (theme::TEXT_NOTE, Color32::from_gray(theme::GREY_FAINT)),
                };
                p.layout(s.clone(), FontId::proportional(size), c.gamma_multiply(t), wrap)
            })
            .collect();
        let text_h = title.size().y + lines.iter().map(|g| g.size().y + 10.0).sum::<f32>();
        let h = 26.0 + text_h + 24.0 + 36.0 + 20.0;
        let scale = 0.94 + 0.06 * t;
        let card = Rect::from_center_size(area.center(), Vec2::new(w, h) * scale);
        p.rect(card, theme::R_CARD, theme::CARD.gamma_multiply(t), Stroke::new(1.0, Color32::from_white_alpha((theme::EDGE_ALPHA * t) as u8)), egui::StrokeKind::Inside);
        let clip = p.with_clip_rect(card.shrink(20.0));
        let mut y = card.top() + 26.0 * scale;
        let th = title.size().y;
        clip.galley(Pos2::new(card.left() + 24.0, y), title, Color32::WHITE);
        y += th + 10.0;
        for g in lines {
            let gh = g.size().y;
            clip.galley(Pos2::new(card.left() + 24.0, y), g, Color32::WHITE);
            y += gh + 10.0;
        }

        let bw = (card.width() - 60.0) / 2.0;
        let cancel = Rect::from_min_size(Pos2::new(card.left() + 20.0, card.bottom() - 56.0 * scale), Vec2::new(bw, 36.0 * scale));
        let go = Rect::from_min_size(Pos2::new(card.right() - 20.0 - bw, card.bottom() - 56.0 * scale), Vec2::new(bw, 36.0 * scale));
        let sense = if open { Sense::click() } else { Sense::hover() };
        let rc = ui.interact(cancel, egui::Id::unique((self.id, "cancel")), sense);
        let rg = ui.interact(go, egui::Id::unique((self.id, "go")), sense);
        // hot: under the pointer, or held down by a finger
        let hot = |r: &egui::Response| r.hovered() || r.is_pointer_button_down_on();
        p.rect_filled(cancel, theme::R_CONTROL, Color32::from_white_alpha(if hot(&rc) { theme::BUTTON_HOT_ALPHA } else { theme::BUTTON_ALPHA }).gamma_multiply(t));
        let go_fill = if ask.danger {
            if hot(&rg) { theme::DANGER_HOT } else { theme::DANGER }
        } else {
            tv_people::deep(accent, hot(&rg))
        };
        p.rect_filled(go, theme::R_CONTROL, go_fill.gamma_multiply(t));
        p.text(cancel.center(), Align2::CENTER_CENTER, ask.cancel, FontId::proportional(theme::TEXT_BODY), Color32::from_gray(theme::GREY_BODY).gamma_multiply(t));
        p.text(go.center(), Align2::CENTER_CENTER, ask.go, FontId::proportional(theme::TEXT_BODY), Color32::WHITE.gamma_multiply(t));
        if !open {
            return None;
        }
        let (enter, esc) = if ask.keys { ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape))) } else { (false, false) };
        if rg.clicked() || enter {
            Some(Answer::Go)
        } else if rc.clicked() || esc {
            Some(Answer::Cancel)
        } else if backdrop.clicked() && !card.contains(backdrop.interact_pointer_pos().unwrap_or(card.center())) {
            Some(Answer::Outside)
        } else {
            None
        }
    }
}

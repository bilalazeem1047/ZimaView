//! Round covers in a scrolling grid, with picking: the People tab and
//! Settings › Hidden People draw their people with this.
//!
//! A click opens a person (picks / unpicks once someone is picked); holding
//! a cover still, a right-click on it, or a drag begun sideways on it starts
//! picking (the drag sweeps every cover from it to the pointer). A drag
//! begun up or down scrolls, on a cover or between them, with a mouse or a
//! finger.

use crate::data::Person;
use crate::{deep, elide, initials, items, skeleton, CardRects};
use egui::epaint::RectShape;
use egui::{pos2, vec2, Align2, Color32, CornerRadius, FontId, Id, Pos2, Rect, Sense, Ui, Vec2};
use std::collections::{HashMap, HashSet};
use tv_thumbs::{tint, Thumb, ThumbCache};

/// Sizes of the grid.
pub struct Layout {
    /// Space left and right of the grid.
    pub pad: f32,
    /// Narrowest a cover gets (the columns follow from it).
    pub card_min: f32,
    pub gap: f32,
    /// Space above the first row (a header scrolls with the grid there).
    pub top: f32,
    pub name: f32,
    pub count: f32,
    /// At least this many columns.
    pub min_cols: usize,
}

/// What this frame's input asks of the owner.
pub enum CoverEvent {
    /// A click on a cover, nobody picked.
    Open { id: i64, from: CardRects },
    /// A right-click on a cover (now picked): its menu, at `at`.
    Menu { at: Pos2 },
}

/// How the grid is drawn and fed this frame.
pub struct Frame {
    /// Hover and clicks (false while something covers it).
    pub interactive: bool,
    /// Wheel / touchpad scrolling (drag scrolling works regardless).
    pub wheel: bool,
    /// Scrolling taken from the wheel by the owner (an overlay gets the
    /// wheel this way): applied while the pointer is over the grid.
    pub extra_wheel: Vec2,
    pub accent: Color32,
    /// Fade of everything drawn (0 to 1).
    pub alpha: f32,
}

/// A sideways drag across covers, picking them (or, begun on a picked one, unpicking).
struct Sweep {
    anchor: usize,
    deselect: bool,
    base: Vec<i64>,
}

pub struct Covers {
    salt: &'static str,
    /// People picked (in the order they were picked). Picking is on while
    /// anyone is.
    pub selected: Vec<i64>,
    sweep: Option<Sweep>,
    /// A cover held still (picked when let go).
    held: Option<i64>,
    /// The cover a press began on, until it is known whether the drag
    /// goes sideways (a sweep) or up and down (a scroll).
    press: Option<usize>,
    /// Card rects drawn last frame, by person id.
    cards: HashMap<i64, CardRects>,
    /// A person whose cover, name and count are not drawn.
    pub skip: Option<i64>,
}

impl Covers {
    pub fn new(salt: &'static str) -> Self {
        Covers { salt, selected: Vec::new(), sweep: None, held: None, press: None, cards: HashMap::new(), skip: None }
    }

    /// The card of a person as drawn last frame (None if off screen).
    pub fn card_rects(&self, id: i64) -> Option<CardRects> {
        self.cards.get(&id).copied()
    }

    /// Picks the cover at `p` (a right-click that closed a menu lands here).
    /// True if there was one.
    pub fn pick_at(&mut self, p: Pos2) -> bool {
        let Some(id) = self.cards.iter().find(|(_, c)| c.avatar.expand(12.0).contains(p)).map(|(id, _)| *id) else { return false };
        if !self.selected.contains(&id) {
            self.selected.push(id);
        }
        true
    }

    /// Draw the grid over `ui`'s whole rect. `header` paints what sits
    /// above the first row (given the scrolled top left).
    pub fn ui(&mut self, ui: &mut Ui, thumbs: &mut ThumbCache, people: &[Person], lay: &Layout, f: &Frame, header: impl FnOnce(&egui::Painter, Pos2)) -> Option<CoverEvent> {
        let rect = ui.max_rect();
        let visuals = ui.visuals().clone();
        let fade = f.alpha;
        let strong = visuals.strong_text_color().gamma_multiply(fade);
        let weak = visuals.weak_text_color().gamma_multiply(fade);
        let phase = ((ui.input(|i| i.time) * 2.4).sin() * 0.5 + 0.5) as f32;
        let interactive = f.interactive;
        let now = ui.input(|i| i.time);
        let g = Grid::new(rect.width(), lay);
        let content_h = g.card(pos2(0.0, 0.0), people.len().saturating_sub(1)).0.bottom() + 80.0;
        let mut clicked = None;
        let mut menu = None;
        let mut need_repaint = false;
        let picked: HashSet<i64> = self.selected.iter().copied().collect();
        let picking = !picked.is_empty();
        let accent = f.accent;
        let mut slots: Vec<(usize, i64, Rect)> = Vec::new();
        let mut hold: Option<i64> = None;
        let ids: Vec<i64> = people.iter().map(|p| p.id).collect();
        let mut cards = HashMap::new();
        let skip = self.skip;
        let (pressed, down, press_o, at) = ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.pointer.press_origin(), i.pointer.interact_pos()));
        // the pointer hasn't moved off where it went down
        let still = press_o.zip(at).is_some_and(|(o, p)| o.distance(p) < 6.0);
        if !down {
            self.press = None;
        }

        let mut scroll = egui::ScrollArea::vertical().id_salt((self.salt, "scroll")).auto_shrink([false, false]);
        scroll = scroll.scroll_source(if !interactive {
            egui::containers::scroll_area::ScrollSource::NONE
        } else {
            egui::containers::scroll_area::ScrollSource {
                scroll_bar: true,
                // (not while a sweep picks)
                drag: if self.sweep.is_some() { egui::containers::scroll_area::DragScroll::Never } else { egui::containers::scroll_area::DragScroll::Always },
                mouse_wheel: f.wheel,
            }
        });
        scroll.show_viewport(ui, |ui, vp| {
            ui.set_min_size(vec2(rect.width(), content_h));
            if interactive && f.wheel && f.extra_wheel != Vec2::ZERO && ui.input(|i| i.pointer.hover_pos()).is_some_and(|q| rect.contains(q)) {
                ui.scroll_with_delta_animation(f.extra_wheel, egui::style::ScrollAnimation::none());
            }
            let origin = ui.min_rect().min;
            let painter = ui.painter().clone();
            header(&painter, origin);
            let vis = vp.translate(origin.to_vec2()).expand(200.0);
            let mode = tv_anim::animate_bool(ui.ctx(), Id::unique((self.salt, "picking")), picking, tv_anim::STANDARD);
            for (i, person) in people.iter().enumerate() {
                let (cover, name_y) = g.card(origin, i);
                let card = Rect::from_min_max(cover.min, pos2(cover.max.x, name_y + 40.0));
                if !card.intersects(vis) {
                    continue;
                }
                let id = Id::unique((self.salt, "card", person.id));
                // clicks only: a drag goes to the scroll area (or a sweep)
                let resp = ui.interact(card, id, if interactive { Sense::click() } else { Sense::hover() });
                slots.push((i, person.id, card));
                if interactive && pressed && press_o.is_some_and(|o| card.contains(o) && rect.contains(o)) {
                    self.press = Some(i);
                }
                let on = picked.contains(&person.id);
                let down_on = resp.is_pointer_button_down_on() && still;
                let target = if down_on {
                    0.955
                } else if resp.hovered() && interactive {
                    1.025
                } else {
                    1.0
                };
                // picked or unpicked: a quick dip and back
                let flip = ui.ctx().data_mut(|d| {
                    let v: &mut (bool, f64) = d.get_temp_mut_or_insert_with(id.with("flip"), || (on, -1.0));
                    if v.0 != on {
                        *v = (on, now);
                    }
                    v.1
                });
                let e = ((now - flip) / 0.12).clamp(0.0, 1.0) as f32;
                if e < 1.0 {
                    need_repaint = true;
                }
                let target: f32 = if on { target * 0.9 } else { target };
                let s = tv_anim::animate(ui.ctx(), id.with("s"), target, tv_anim::QUICK, 0.001) * (1.0 - 0.1 * (e * std::f32::consts::PI).sin());
                let r = Rect::from_center_size(cover.center(), cover.size() * s);
                let ring = tv_anim::animate_bool(ui.ctx(), id.with("ring"), on, tv_anim::QUICK);
                let name_c = pos2(cover.center().x, name_y + lay.name * 0.6);
                let count_c = pos2(cover.center().x, name_y + 21.0 + lay.count * 0.6);
                cards.insert(person.id, CardRects { avatar: r, name: name_c, count: count_c });
                if skip == Some(person.id) {
                    continue;
                }
                let radius = CornerRadius::same((r.width() / 2.0).min(255.0) as u8);
                match person.cover.as_ref().map(|c| (c, thumbs.get(&c.thumb))) {
                    Some((c, Thumb::Ready { id: tex, size, alpha })) => {
                        if alpha < 1.0 {
                            painter.circle_filled(r.center(), r.width() / 2.0, skeleton(ui, 0.5).gamma_multiply(fade));
                        }
                        // zoomed in on their face when it is known
                        let edited = thumbs.overridden(&c.thumb);
                        let (tex, uv) = tv_thumbs::avatar_tex(&c.thumb, &person.name, tex, size, r.size(), 0.38, edited);
                        painter.add(RectShape::filled(r, radius, tint(alpha * fade)).with_texture(tex, uv));
                    }
                    Some((_, Thumb::Loading)) => {
                        painter.circle_filled(r.center(), r.width() / 2.0, skeleton(ui, phase).gamma_multiply(fade));
                        need_repaint = true;
                    }
                    _ => {
                        painter.circle_filled(r.center(), r.width() / 2.0, visuals.faint_bg_color.gamma_multiply(fade));
                        painter.text(r.center(), Align2::CENTER_CENTER, initials(&person.name), FontId::proportional(r.width() * 0.3), weak);
                    }
                }
                if resp.hovered() && interactive {
                    painter.circle_filled(r.center(), r.width() / 2.0, Color32::from_white_alpha(8));
                }
                if mode > 0.001 {
                    // picking: every cover ringed, grey, the accent once picked
                    let rr = r.width() / 2.0 + 5.0;
                    let col = Color32::from_gray(95).lerp_to_gamma(deep(accent, false), ring).gamma_multiply(mode * fade);
                    painter.circle_stroke(r.center(), rr, egui::Stroke::new(3.0, col));
                }
                if ring > 0.001 {
                    // and a tick sitting on the ring
                    let b = r.center() + Vec2::angled(std::f32::consts::FRAC_PI_4) * (r.width() / 2.0 + 5.0);
                    painter.circle_filled(b, 15.0 * ring, Color32::from_rgb(18, 18, 21).gamma_multiply(fade));
                    painter.circle_filled(b, 13.0 * ring, deep(accent, false).gamma_multiply(fade));
                    painter.text(b, Align2::CENTER_CENTER, "\u{E73E}", FontId::new((12.0 * ring).max(0.5), egui::FontFamily::Name("icons".into())), Color32::BLACK.gamma_multiply(ring * fade));
                }
                let name = elide(ui, &person.name, FontId::proportional(lay.name), strong, cover.width() + lay.gap - 4.0);
                painter.galley(name_c - name.size() / 2.0, name, strong);
                painter.text(count_c, Align2::CENTER_CENTER, items(person.photos + person.videos), FontId::proportional(lay.count), weak);
                // held still: picking starts with this one
                if resp.is_pointer_button_down_on() && still {
                    let held = ui.input(|i| i.pointer.press_start_time().is_some_and(|t0| i.time - t0 >= 0.45));
                    if held {
                        hold = Some(person.id);
                    } else {
                        need_repaint = true;
                    }
                }
                if resp.clicked() {
                    clicked = Some(person.id);
                }
                if resp.secondary_clicked() {
                    // right-click: picked (picking starts), and its menu
                    if !self.selected.contains(&person.id) {
                        self.selected.push(person.id);
                    }
                    menu = resp.interact_pointer_pos().or(Some(r.center()));
                }
            }
        });
        self.cards = cards;
        // a drag begun on a cover: once it is clearly sideways, a sweep
        if let (Some(a), Some(o), Some(p)) = (self.press, press_o, at) {
            let d = p - o;
            if d.length() > 8.0 {
                self.press = None;
                if d.x.abs() > d.y.abs() && self.sweep.is_none() && a < ids.len() {
                    self.sweep = Some(Sweep { anchor: a, deselect: picked.contains(&ids[a]), base: self.selected.clone() });
                }
            }
        }
        // the sweep: from the card it began on to the one under the pointer
        if let Some(sw) = &self.sweep {
            if !down || !interactive {
                self.sweep = None;
            } else if let Some(p) = at {
                // the card under it, else the nearest on screen
                let to = slots.iter().find(|s| s.2.contains(p)).or_else(|| slots.iter().min_by(|a, b| a.2.center().distance(p).total_cmp(&b.2.center().distance(p)))).map(|s| s.0);
                if let Some(to) = to {
                    let (lo, hi) = (sw.anchor.min(to), sw.anchor.max(to));
                    let mut sel: Vec<i64> = sw.base.iter().copied().filter(|id| !(sw.deselect && ids[lo..=hi].contains(id))).collect();
                    if !sw.deselect {
                        for id in &ids[lo..=hi] {
                            if !sel.contains(id) {
                                sel.push(*id);
                            }
                        }
                    }
                    self.selected = sel;
                }
                need_repaint = true;
            }
            // dragging isn't a click
            clicked = None;
        }
        // held long enough: picking starts with that one at once; letting
        // go afterwards isn't a click
        if let Some(id) = hold {
            if self.held != Some(id) {
                self.held = Some(id);
                if !self.selected.contains(&id) {
                    self.selected.push(id);
                }
            }
        }
        if self.held.is_some() {
            clicked = None;
            if !ui.input(|i| i.pointer.any_down()) {
                self.held = None;
            }
        }
        // picking: a click picks / unpicks instead of opening
        if let (Some(id), true) = (clicked, picking) {
            clicked = None;
            if let Some(k) = self.selected.iter().position(|x| *x == id) {
                self.selected.remove(k);
            } else {
                self.selected.push(id);
            }
        }
        self.selected.retain(|id| ids.contains(id));
        if need_repaint {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
        }
        if let Some(at) = menu {
            return Some(CoverEvent::Menu { at });
        }
        let id = clicked?;
        let from = self.cards.get(&id).copied()?;
        Some(CoverEvent::Open { id, from })
    }
}



struct Grid {
    cols: usize,
    w: f32,
    pad: f32,
    gap: f32,
    top: f32,
}

impl Grid {
    fn new(width: f32, lay: &Layout) -> Self {
        let avail = (width - 2.0 * lay.pad).max(lay.card_min);
        let cols = (((avail + lay.gap) / (lay.card_min + lay.gap)).floor() as usize).max(lay.min_cols);
        let w = (avail - lay.gap * (cols - 1) as f32) / cols as f32;
        Grid { cols, w, pad: lay.pad, gap: lay.gap, top: lay.top }
    }

    /// (cover rect, y of the name line) for card `i`.
    fn card(&self, origin: Pos2, i: usize) -> (Rect, f32) {
        let (row, col) = (i / self.cols, i % self.cols);
        let h = self.w + 52.0;
        let min = origin + vec2(self.pad + col as f32 * (self.w + self.gap), self.top + row as f32 * (h + self.gap));
        let cover = Rect::from_min_size(min, Vec2::splat(self.w));
        (cover, cover.bottom() + 10.0)
    }
}

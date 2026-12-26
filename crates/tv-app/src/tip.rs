//! Tooltips: an icon-only button's name, shown after the mouse rests on it
//! for a moment. Never for a finger or pen (see `tv_touchpad::mouse_now`).

use crate::theme;
use eframe::egui::{self, Color32, FontId, Pos2, Rect, Stroke, Vec2};

/// How long the mouse rests on a button before its name shows.
const DELAY: f64 = 0.5;

#[derive(Clone, Copy, Default)]
struct State {
    id: Option<egui::Id>,
    /// When the mouse came onto it (or `None`: pressed, so no tip until it leaves).
    since: Option<f64>,
    /// The pass it was last seen hovered in.
    pass: u64,
}

/// Call after a button's `ui.interact`: shows `label` under it once the
/// mouse has rested on it. An empty label shows nothing.
pub fn tip(ui: &egui::Ui, resp: &egui::Response, label: &str) {
    if label.is_empty() {
        return;
    }
    let ctx = ui.ctx();
    let key = egui::Id::unique("tip-state");
    let now = ctx.input(|i| i.time);
    let pass = ctx.cumulative_pass_nr();
    let mut st: State = ctx.data(|d| d.get_temp(key)).unwrap_or_default();
    let on = resp.hovered() && tv_touchpad::mouse_now();
    if on {
        let fresh = st.id != Some(resp.id) || st.pass + 1 < pass;
        if fresh {
            st = State { id: Some(resp.id), since: Some(now), pass };
        }
        st.pass = pass;
        if resp.is_pointer_button_down_on() || resp.clicked() {
            st.since = None;
        }
    }
    ctx.data_mut(|d| d.insert_temp(key, st));
    let shown = on && st.since.is_some_and(|s| now - s >= DELAY);
    let a = crate::anim::animate_bool(ctx, resp.id.with("tip"), shown, crate::anim::QUICK);
    if on && !shown {
        if let Some(s) = st.since {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64((s + DELAY - now).max(0.0)));
        }
    }
    if a <= 0.01 {
        return;
    }
    paint(ctx, resp.rect, label, a);
}

/// Draws the tip card for `label` under `r` (above it near the bottom).
fn paint(ctx: &egui::Context, r: Rect, label: &str, a: f32) {
    let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("tips")));
    let g = p.layout(label.to_string(), FontId::proportional(theme::TEXT_NOTE), Color32::from_gray(235).gamma_multiply(a), 320.0);
    let size = g.size() + Vec2::new(16.0, 10.0);
    let screen = ctx.content_rect();
    // under it, or above it near the bottom; kept on screen
    let mut top = r.bottom() + 6.0;
    if top + size.y > screen.bottom() - 4.0 {
        top = r.top() - 6.0 - size.y;
    }
    let left = (r.center().x - size.x / 2.0).clamp(screen.left() + 4.0, (screen.right() - 4.0 - size.x).max(screen.left() + 4.0));
    let card = Rect::from_min_size(Pos2::new(left, top), size);
    p.rect(card, theme::R_CONTROL, theme::MENU.gamma_multiply(a), Stroke::new(1.0, Color32::from_white_alpha((theme::EDGE_ALPHA * a) as u8)), egui::StrokeKind::Inside);
    p.galley(card.center() - g.size() / 2.0, g, Color32::WHITE);
}

#[derive(Clone, Copy, Default)]
struct Press {
    /// When the press began and where (`None`: not pressed).
    at: Option<(f64, Pos2)>,
    /// It has gone long (or moved off, then it never will).
    long: bool,
    moved: bool,
}

/// How long a press holds before it counts as a long press.
const HOLD: f64 = 0.5;

/// Long-press tip (finger or mouse, about half a second): shows `label`
/// while held. Gives true on the release that ends a long press: drop that
/// click. Call after the widget's `ui.interact`, before reading `clicked()`.
pub fn press_tip(ui: &egui::Ui, resp: &egui::Response, label: &str) -> bool {
    let ctx = ui.ctx();
    let key = resp.id.with("press-tip");
    let now = ctx.input(|i| i.time);
    let mut st: Press = ctx.data(|d| d.get_temp(key)).unwrap_or_default();
    let down = resp.is_pointer_button_down_on();
    let mut swallow = false;
    if down {
        let pos = ctx.input(|i| i.pointer.latest_pos()).unwrap_or(resp.rect.center());
        let (t0, o) = *st.at.get_or_insert((now, pos));
        if pos.distance(o) > 10.0 {
            st.moved = true;
        }
        if !st.moved && !st.long {
            if now - t0 >= HOLD {
                st.long = true;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64((t0 + HOLD - now).max(0.0)));
            }
        }
    } else {
        swallow = st.long;
        st = Press::default();
    }
    ctx.data_mut(|d| d.insert_temp(key, st));
    let a = crate::anim::animate_bool(ctx, key.with("a"), down && st.long && !label.is_empty(), crate::anim::QUICK);
    if a > 0.01 {
        paint(ctx, resp.rect, label, a);
    }
    swallow
}

//! Hold a cell in any grid: the item comes out of it, as big as fits, over
//! a dimmed backdrop (a video, Live Photo or GIF plays its motion), until
//! let go. Moving while it opens or is open drags it out instead (the grid
//! decides that; see `MediaGrid::peeking`).

use super::*;
use pages::GridRef;

/// The look in progress: the item, the cell it came out of, its grid.
pub(super) struct Peek {
    item: tv_people::MediaRef,
    cell: Rect,
    grid: GridRef,
    /// 0 in the cell, 1 out.
    t: f32,
    /// Where it was drawn last (a drag out starts from there).
    pub rect: Rect,
}

impl Peek {
    pub(super) fn item_id(&self) -> i64 {
        self.item.id
    }
}

impl App {
    /// Each frame, over everything but the cards: the held cell's look.
    pub(super) fn grid_peek(&mut self, ui: &mut egui::Ui, canvas: Rect) {
        let now = ui.input(|i| i.time);
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        // which grid holds one (Review Faces has its own look)
        let mut held: Option<(GridRef, usize, Rect)> = self.gallery.grid.peeking().map(|(i, r)| (GridRef::Gallery, i, r));
        for (k, p) in self.pages.iter().enumerate() {
            if held.is_none() && !p.grid.peek_hold {
                held = p.grid.peeking().map(|(i, r)| (GridRef::Page(k), i, r));
            }
        }
        if let Some((g, i, cell)) = held {
            let item = match g {
                GridRef::Gallery => self.gallery.grid.items().get(i).cloned(),
                GridRef::Page(k) => self.pages.get(k).and_then(|p| p.grid.items().get(i).cloned()),
            };
            if let Some(item) = item {
                let (t, rect) = self.peek.as_ref().filter(|p| p.item.id == item.id).map_or((0.0, cell), |p| (p.t, p.rect));
                self.peek = Some(Peek { item, cell, grid: g, t, rect });
            }
        }
        let Some(pk) = self.peek.as_mut() else {
            // dragged out of it: the backdrop fades by itself, quickly
            if self.peek_dim > 0.0 {
                self.peek_dim = (self.peek_dim - dt / 0.15).max(0.0);
                let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("grid_peek"));
                ui.ctx().layer_painter(layer).rect_filled(canvas, 0.0, Color32::from_black_alpha((150.0 * self.peek_dim) as u8));
                ui.ctx().request_repaint();
            }
            return;
        };
        // ease out while held, back in once let go
        let target = if held.is_some() { 1.0 } else { 0.0 };
        let mut k = pk.t + (target - pk.t) * (1.0 - (-dt * 14.0).exp());
        if (k - target).abs() < 0.002 || crate::anim::reduced_motion() {
            k = target;
        }
        pk.t = k;
        // let go: back into the cell at its own size (it grew while held)
        let cell = if held.is_some() { pk.cell } else { Rect::from_center_size(pk.cell.center(), pk.cell.size() / (1.0 + crate::grid::GROW)) };
        let (item, grid) = (pk.item.clone(), pk.grid);
        // the cell stays empty while its picture is out of it (the grid
        // drew this frame already: back in, this frame still draws it here)
        let hide = (k > 0.0).then_some(item.id);
        match grid {
            GridRef::Gallery => self.gallery.grid.hide_cell = hide,
            GridRef::Page(j) => {
                if let Some(p) = self.pages.get_mut(j) {
                    p.grid.hide_cell = hide;
                }
            }
        }
        if k <= 0.0 {
            self.peek = None;
        } else {
            ui.ctx().request_repaint();
        }
        let e = 1.0 - (1.0 - k).powi(3);
        self.peek_dim = e;
        let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("grid_peek"));
        let pp = ui.ctx().layer_painter(layer);
        pp.rect_filled(canvas, 0.0, Color32::from_black_alpha((150.0 * e) as u8));
        // an edited item as its edited thumbnail (as the grid and viewer
        // show it); else the whole picture once loaded, the thumbnail before
        let edited = self.cache.overridden(&item.thumb);
        let side = (canvas.width().max(canvas.height()) * ui.ctx().pixels_per_point()) as u32;
        let full = if edited { None } else { crate::grid::hires_full(ui.ctx(), &item, side, now).filter(|h| h.2 >= 1.0) };
        let (tex, size) = match full {
            Some((id, size, _)) => (id, size),
            None => match self.cache.get(&item.thumb) {
                Thumb::Ready { id, size, .. } => (id, size),
                _ => return,
            },
        };
        let room = canvas.shrink(32.0);
        let s = (room.width() / size.x).min(room.height() / size.y);
        let to = Rect::from_center_size(room.center(), size * s);
        let from_uv = tv_thumbs::cover_uv(size, cell.size(), 0.4);
        let full_uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        let lerp_r = |a: Rect, b: Rect| Rect::from_min_max(a.min + (b.min - a.min) * e, a.max + (b.max - a.max) * e);
        let rect = lerp_r(cell, to);
        let uv = lerp_r(from_uv, full_uv);
        if let Some(pk) = self.peek.as_mut() {
            pk.rect = rect;
        }
        let radius = (4.0 + 8.0 * e) as u8;
        pp.rect_filled(rect.translate(Vec2::new(0.0, 6.0)).expand(4.0), radius, Color32::from_black_alpha((70.0 * e) as u8));
        // its motion playing (the grid's preview, for the held cell), the
        // picture fading off it
        // (the player only decodes what it paints: painted under the
        // picture while it loads)
        // (let go, it flies back with the motion still playing as long as the
        // grid's hover preview is still this item's: it carries on in the cell)
        // (a GIF looping in its cell: from that slot)
        let mine = held.is_some() || crate::grid::motion_is(item.id);
        let motion = if mine { crate::grid::motion_shown(item.id) } else { 0.0 };
        if mine && (item.is_video || item.motion.is_some() || crate::grid::is_gif(&item.path)) {
            crate::grid::motion_paint_into(ui.ctx(), &pp.with_clip_rect(rect), rect, radius, item.id);
        }
        pp.add(Shape::Rect(RectShape::filled(rect, radius, Color32::WHITE.gamma_multiply(1.0 - motion)).with_texture(tex, uv)));
    }
}

//! Takeout health report: a flyout after every scan the user starts,
//! listing what needs a look (media with no .json, .json with no media,
//! items with no Takeout date, dates before 1990). Each item, or a whole
//! group, can be kept (it stops showing) or deleted (Recycle Bin).

use super::history::{Replay, Then};
use super::*;
use tv_core::health::{Item, Kind, Report};

const ROW: f32 = 34.0;
const HEAD: f32 = 62.0;

pub(super) struct HealthUi {
    pub report: Report,
    pub open: bool,
    pub anim: Spring,
    /// The group whose items are listed.
    pub expanded: Option<Kind>,
    pub scroll: f32,
    /// "Add": Add Location / Add Date & Time, where it opened and for which
    /// items.
    add: crate::popmenu::PopMenu,
    add_at: Pos2,
    add_for: Vec<i64>,
}

impl HealthUi {
    pub fn new() -> Self {
        HealthUi { report: Report::default(), open: false, anim: Spring::with(0.0, crate::anim::POP, 0.002), expanded: None, scroll: 0.0, add: crate::popmenu::PopMenu::new("health_add"), add_at: Pos2::ZERO, add_for: Vec::new() }
    }
}

enum HAct {
    Toggle(Kind),
    View(Kind),
    Keep(Kind, Option<usize>),
    Delete(Kind, Option<usize>),
    /// The two choices, opening under this point.
    Add(Kind, Option<usize>, Pos2),
}

fn day(local: i64) -> String {
    chrono::DateTime::from_timestamp(local, 0).map(|d| d.format("%-d %b %Y").to_string()).unwrap_or_default()
}

impl App {
    /// After a scan the user started: the report, shown when there is
    /// anything in it.
    pub(super) fn show_health(&mut self, report: Report) {
        let any = !report.is_empty();
        self.health.report = report;
        self.health.scroll = 0.0;
        self.health.expanded = self.health.report.groups.first().filter(|g| g.items.len() <= 40).map(|g| g.kind);
        if any {
            self.health.open = true;
        }
    }

    /// After an edit: the report again (off the window's thread), so items
    /// whose finding no longer holds leave the list.
    pub(super) fn pump_health(&mut self, ctx: &egui::Context) {
        if let Some(r) = self.health_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.health_rx = None;
            self.health.report = r;
        }
        if self.health_seen == self.meta.finished {
            return;
        }
        self.health_seen = self.meta.finished;
        if self.health.report.is_empty() {
            return;
        }
        // (only a scan finds the loose .json files: those listed are kept)
        let orphans: Vec<PathBuf> = self.health.report.groups.iter().filter(|g| !g.kind.is_media()).flat_map(|g| g.items.iter().map(|i| i.path.clone())).collect();
        let (tx, rx) = channel();
        let (db, ctx) = (self.data_dir.join("library.db"), ctx.clone());
        std::thread::spawn(move || {
            if let Ok(r) = tv_core::db::open(&db).and_then(|c| tv_core::health::report(&c, &orphans)) {
                let _ = tx.send(r);
                ctx.request_repaint();
            }
        });
        self.health_rx = Some(rx);
    }

    pub(super) fn health_flyout(&mut self, ui: &mut egui::Ui, full: Rect) {
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        self.health.anim.target = if self.health.open { 1.0 } else { 0.0 };
        if self.health.anim.step(dt) {
            ui.ctx().request_repaint();
        }
        let t = self.health.anim.value.clamp(0.0, 1.0);
        if t <= 0.01 && !self.health.open {
            return;
        }
        let p = ui.painter_at(full);
        p.rect_filled(full, 0.0, Color32::from_black_alpha((crate::theme::SCRIM_ALPHA * t) as u8));
        let backdrop = ui.interact(full, egui::Id::unique("health_back"), Sense::click_and_drag());
        let w = 640.0_f32.min(full.width() - 32.0);
        let h = 600.0_f32.min(full.height() - 40.0);
        let card = Rect::from_center_size(full.center(), Vec2::new(w, h) * (0.94 + 0.06 * t));
        p.rect(card, crate::theme::R_CARD, crate::theme::CARD.gamma_multiply(t), Stroke::new(1.0, Color32::from_white_alpha((20.0 * t) as u8)), egui::StrokeKind::Inside);
        let pc = p.with_clip_rect(card);
        let fg = |g: u8| Color32::from_gray(g).gamma_multiply(t);
        let (l, r) = (card.left() + 20.0, card.right() - 20.0);
        let k = |n: usize| tv_people::thousands(n as u32);
        let total = self.health.report.total();
        pc.text(Pos2::new(l, card.top() + 20.0), Align2::LEFT_TOP, "Takeout health", FontId::new(crate::theme::TEXT_TITLE, FontFamily::Name("bold".into())), fg(255));
        let sub = if total == 0 { "Nothing left to look at.".to_string() } else if total == 1 { "1 item to look at".to_string() } else { format!("{} items to look at", k(total)) };
        pc.text(Pos2::new(l, card.top() + 44.0), Align2::LEFT_TOP, sub, FontId::proportional(crate::theme::TEXT_BODY), fg(150));

        // ---- the groups, scrolled
        let body = Rect::from_min_max(Pos2::new(card.left(), card.top() + 74.0), Pos2::new(card.right(), card.bottom() - 64.0));
        let pb = p.with_clip_rect(body.intersect(card));
        let groups = self.health.report.groups.clone();
        let mut content = 0.0;
        for g in &groups {
            content += HEAD + 8.0;
            if self.health.expanded == Some(g.kind) {
                content += g.items.len() as f32 * ROW + 6.0;
            }
        }
        let scroll_resp = ui.interact(body, egui::Id::unique("health_body"), Sense::hover());
        if scroll_resp.hovered() {
            let dy = ui.input(|i| i.smooth_scroll_delta.y);
            self.health.scroll -= dy;
        }
        self.health.scroll = self.health.scroll.clamp(0.0, (content - body.height()).max(0.0));
        let mut y = body.top() - self.health.scroll;
        let mut act: Option<HAct> = None;
        for g in &groups {
            let head = Rect::from_min_size(Pos2::new(l, y), Vec2::new(r - l, HEAD));
            if head.bottom() >= body.top() && head.top() <= body.bottom() {
                pb.rect_filled(head, 10.0, Color32::from_white_alpha(10).gamma_multiply(t));
                let open = self.health.expanded == Some(g.kind);
                // buttons, right to left
                let mut bx = head.right() - 10.0;
                let mut btn = |ui: &mut egui::Ui, label: &str, salt: &str| {
                    let bw = pb.layout_no_wrap(label.to_string(), FontId::proportional(crate::theme::TEXT_BODY), Color32::WHITE).size().x + 20.0;
                    let br = Rect::from_min_max(Pos2::new(bx - bw, head.top() + 10.0), Pos2::new(bx, head.top() + 38.0));
                    bx -= bw + 6.0;
                    br.intersects(body) && flyout_btn(ui, &pb, br, label, FontId::proportional(crate::theme::TEXT_BODY), t, true, egui::Id::unique(("health_g", g.kind.as_str(), salt)), "")
                };
                if btn(ui, "Delete all", "del") {
                    act = Some(HAct::Delete(g.kind, None));
                }
                if btn(ui, "Keep all", "keep") {
                    act = Some(HAct::Keep(g.kind, None));
                }
                if g.kind.is_media() && btn(ui, "Add all", "add") {
                    act = Some(HAct::Add(g.kind, None, ui.input(|i| i.pointer.interact_pos()).unwrap_or(head.right_bottom())));
                }
                if g.kind.is_media() && btn(ui, "View", "view") {
                    act = Some(HAct::View(g.kind));
                }
                // the title toggles the list
                let tr = Rect::from_min_max(head.min, Pos2::new(bx, head.bottom()));
                let tresp = ui.interact(tr.intersect(body), egui::Id::unique(("health_t", g.kind.as_str())), Sense::click());
                if tresp.clicked() {
                    act = Some(HAct::Toggle(g.kind));
                }
                let chev = if open { "\u{E70D}" } else { "\u{E76C}" };
                pb.text(Pos2::new(head.left() + 18.0, head.top() + 24.0), Align2::CENTER_CENTER, chev, icon_font(10.0), fg(if tresp.hovered() { 255 } else { 190 }));
                let tx0 = head.left() + 34.0;
                let pt = pb.with_clip_rect(Rect::from_min_max(Pos2::new(tx0, head.top()), Pos2::new(bx, head.bottom())).intersect(body));
                pt.text(Pos2::new(tx0, head.top() + 24.0), Align2::LEFT_CENTER, format!("{} \u{00B7} {}", g.kind.title(), k(g.items.len())), FontId::proportional(crate::theme::TEXT_LABEL), fg(240));
                pt.text(Pos2::new(tx0, head.top() + 46.0), Align2::LEFT_CENTER, g.kind.note(), FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
            }
            y += HEAD + 8.0;
            if self.health.expanded == Some(g.kind) {
                for (i, it) in g.items.iter().enumerate() {
                    let row = Rect::from_min_size(Pos2::new(l + 12.0, y), Vec2::new(r - l - 12.0, ROW));
                    y += ROW;
                    if row.bottom() < body.top() || row.top() > body.bottom() {
                        continue;
                    }
                    let mut bx = row.right() - 4.0;
                    let mut btn = |ui: &mut egui::Ui, label: &str, salt: &str| {
                        let bw = pb.layout_no_wrap(label.to_string(), FontId::proportional(crate::theme::TEXT_NOTE), Color32::WHITE).size().x + 18.0;
                        let br = Rect::from_min_max(Pos2::new(bx - bw, row.top() + 4.0), Pos2::new(bx, row.bottom() - 4.0));
                        bx -= bw + 6.0;
                        br.intersects(body) && flyout_btn(ui, &pb, br, label, FontId::proportional(crate::theme::TEXT_NOTE), t, true, egui::Id::unique(("health_i", g.kind.as_str(), i, salt)), "")
                    };
                    if btn(ui, "Delete", "del") {
                        act = Some(HAct::Delete(g.kind, Some(i)));
                    }
                    if btn(ui, "Keep", "keep") {
                        act = Some(HAct::Keep(g.kind, Some(i)));
                    }
                    if g.kind.is_media() && btn(ui, "Add", "add") {
                        act = Some(HAct::Add(g.kind, Some(i), ui.input(|i| i.pointer.interact_pos()).unwrap_or(row.right_bottom())));
                    }
                    let name = it.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let folder = it.path.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let when = it.local.map(day).unwrap_or_default();
                    let room = ((bx - row.left() - 8.0) / 6.8).max(8.0) as usize;
                    let pr = pb.with_clip_rect(Rect::from_min_max(row.min, Pos2::new(bx, row.bottom())).intersect(body));
                    pr.text(Pos2::new(row.left() + 6.0, row.center().y - 7.0), Align2::LEFT_CENTER, middle_ellipsis(&name, room), FontId::proportional(crate::theme::TEXT_BODY), fg(225));
                    let meta = if when.is_empty() { folder } else { format!("{when} \u{00B7} {folder}") };
                    pr.text(Pos2::new(row.left() + 6.0, row.center().y + 8.0), Align2::LEFT_CENTER, middle_ellipsis(&meta, room + 6), FontId::proportional(crate::theme::TEXT_CAPTION), fg(130));
                }
                y += 6.0;
            }
        }

        // ---- Done
        let done = Rect::from_min_size(Pos2::new(r - 120.0, card.bottom() - 52.0), Vec2::new(120.0, 34.0));
        let done_hit = flyout_btn(ui, &pc, done, "Done", FontId::proportional(crate::theme::TEXT_BODY), t, true, egui::Id::unique("health_done"), "");
        if !self.health.open {
            return; // fading out
        }
        // the two choices of "Add" (Esc closes them first)
        let adding = self.health.add.open;
        let row = |icon: &'static str, label: &'static str| crate::popmenu::Row::Item { icon: Some(icon), label, keys: "", danger: false, switch: None, checked: false, disabled: false };
        let rows = [row("\u{E707}", "Add Location"), row("\u{E787}", "Add Date & Time")];
        if let Some(n) = self.health.add.show(ui, full, self.health.add_at, true, 210.0, &rows, self.accent) {
            self.health.add.open = false;
            let want: std::collections::HashSet<i64> = self.health.add_for.iter().copied().collect();
            let items: Vec<tv_people::MediaRef> = self.gallery.items.iter().filter(|m| want.contains(&m.id)).cloned().collect();
            if items.is_empty() {
                self.toast("These aren't in the library view");
            } else if n == 0 {
                self.ask_place(items);
            } else {
                self.date_flyout(items);
            }
        }
        // (the date flyout opens over this one, and has its keys; so does
        // choosing a location)
        if self.meta.flyout_open() || self.placing.is_some() {
            return;
        }
        let esc = !adding && ui.input(|i| i.key_pressed(egui::Key::Escape));
        if done_hit || esc || (backdrop.clicked() && !card.contains(backdrop.interact_pointer_pos().unwrap_or(card.center()))) {
            self.health.open = false;
        }
        match act {
            Some(HAct::Toggle(kind)) => {
                self.health.expanded = if self.health.expanded == Some(kind) { None } else { Some(kind) };
            }
            Some(HAct::View(kind)) => self.health_view(kind),
            Some(HAct::Keep(kind, i)) => self.health_keep(kind, i),
            Some(HAct::Delete(kind, i)) => self.health_delete(kind, i),
            Some(HAct::Add(kind, i, at)) => {
                if let Some(g) = self.health.report.groups.iter().find(|g| g.kind == kind) {
                    self.health.add_for = g.items.iter().enumerate().filter(|(n, _)| i.is_none_or(|i| i == *n)).filter_map(|(_, it)| it.media_id).collect();
                    self.health.add_at = at;
                    self.health.add.open = true;
                    ui.ctx().request_repaint();
                }
            }
            None => {}
        }
    }

    /// Takes the picked items out of the report (one, or the whole group),
    /// each with its place in the group.
    fn health_take(&mut self, kind: Kind, i: Option<usize>) -> Vec<(usize, Item)> {
        let Some(gi) = self.health.report.groups.iter().position(|g| g.kind == kind) else { return Vec::new() };
        let g = &mut self.health.report.groups[gi];
        let out = match i {
            Some(i) if i < g.items.len() => vec![(i, g.items.remove(i))],
            Some(_) => Vec::new(),
            None => std::mem::take(&mut g.items).into_iter().enumerate().collect(),
        };
        self.health_drop_empty(kind);
        out
    }

    /// The same, for items taken once before (redo).
    fn health_take_again(&mut self, kind: Kind, items: &[(usize, Item)]) {
        let keys: std::collections::HashSet<&str> = items.iter().map(|x| x.1.key.as_str()).collect();
        if let Some(g) = self.health.report.groups.iter_mut().find(|g| g.kind == kind) {
            g.items.retain(|it| !keys.contains(it.key.as_str()));
        }
        self.health_drop_empty(kind);
    }

    fn health_drop_empty(&mut self, kind: Kind) {
        let groups = &mut self.health.report.groups;
        let before = groups.len();
        groups.retain(|g| g.kind != kind || !g.items.is_empty());
        if groups.len() != before && self.health.expanded == Some(kind) {
            self.health.expanded = None;
        }
    }

    /// Items back in the report, each at its place (an Undo).
    fn health_put_back(&mut self, kind: Kind, items: &[(usize, Item)]) {
        let order = |k: Kind| Kind::ALL.iter().position(|x| *x == k);
        // (not those whose folder has been hidden since)
        let off = self.hidden_seen.clone();
        let items: Vec<&(usize, Item)> = items.iter().filter(|x| x.1.media_id.is_none_or(|id| !off.ids.contains(&id))).collect();
        if items.is_empty() {
            return;
        }
        let groups = &mut self.health.report.groups;
        let gi = match groups.iter().position(|g| g.kind == kind) {
            Some(i) => i,
            None => {
                let at = groups.iter().position(|g| order(g.kind) > order(kind)).unwrap_or(groups.len());
                groups.insert(at, tv_core::health::Group { kind, items: Vec::new() });
                at
            }
        };
        let g = &mut groups[gi];
        for (i, it) in items {
            if !g.items.iter().any(|x| x.key == it.key) {
                g.items.insert((*i).min(g.items.len()), it.clone());
            }
        }
    }

    fn health_view(&mut self, kind: Kind) {
        let Some(g) = self.health.report.groups.iter().find(|g| g.kind == kind) else { return };
        let want: std::collections::HashSet<i64> = g.items.iter().filter_map(|i| i.media_id).collect();
        let items: Vec<tv_people::MediaRef> = self.gallery.items.iter().filter(|m| want.contains(&m.id)).cloned().collect();
        if items.is_empty() {
            self.toast("These aren't in the library view");
            return;
        }
        self.health.open = false;
        self.push_page(pages::PageKind::Group { title: kind.title().to_string() }, items.into(), Fit::Full, false);
    }

    fn health_keep(&mut self, kind: Kind, i: Option<usize>) {
        let items = self.health_take(kind, i);
        if items.is_empty() {
            return;
        }
        let keys: Vec<String> = items.iter().map(|x| x.1.key.clone()).collect();
        let db = self.data_dir.join("library.db");
        let step = self.history.reserve();
        self.later(move || {
            let r = tv_core::db::open(&db).and_then(|c| tv_core::health::keep(&c, kind, &keys));
            Box::new(move |app: &mut App| match r {
                Ok(added) => {
                    let n = items.len();
                    let msg = if n == 1 { "Kept 1 item".to_string() } else { format!("Kept {} items", tv_people::thousands(n as u32)) };
                    app.toast_filled(step, msg, Undo::Kept { kind, items, added });
                }
                Err(e) => {
                    app.history.drop_step(step);
                    app.health_put_back(kind, &items);
                    app.toast(format!("Couldn't keep: {e}"));
                }
            })
        });
    }

    /// Keep taken back (only the rows it added), or done again.
    pub(super) fn replay_kept(&mut self, kind: Kind, items: Vec<(usize, Item)>, added: Vec<String>, redo: bool) -> Replay {
        let db = self.data_dir.join("library.db");
        if redo {
            self.health_take_again(kind, &items);
        }
        self.replay_later(move || {
            let added = tv_core::db::open(&db)
                .and_then(|c| {
                    if !redo {
                        tv_core::health::unkeep(&c, kind, &added)?;
                        return Ok(added);
                    }
                    let keys: Vec<String> = items.iter().map(|x| x.1.key.clone()).collect();
                    tv_core::health::keep(&c, kind, &keys)
                })
                .map_err(|e| format!("Couldn't undo: {e}"))?;
            Ok(Box::new(move |app: &mut App| {
                if !redo {
                    app.health_put_back(kind, &items);
                }
                Undo::Kept { kind, items, added }
            }) as Then)
        })
    }

    /// Deleted .json files back from the Recycle Bin, or to it again.
    pub(super) fn replay_jsons(&mut self, items: Vec<(usize, Item)>, files: Vec<PathBuf>, redo: bool) -> Replay {
        if redo {
            self.health_take_again(Kind::NoMedia, &items);
        }
        self.replay_later(move || {
            let r = if redo { trash::delete_all(&files).map_err(|e| e.to_string()) } else { ops::restore(&files).map_err(|e| e.to_string()) };
            r.map_err(|e| format!("Couldn't undo: {e}"))?;
            Ok(Box::new(move |app: &mut App| {
                if !redo {
                    app.health_put_back(Kind::NoMedia, &items);
                }
                Undo::Jsons { items, files }
            }) as Then)
        })
    }

    fn health_delete(&mut self, kind: Kind, i: Option<usize>) {
        let items = self.health_take(kind, i);
        if kind.is_media() {
            let items: Vec<Item> = items.into_iter().map(|x| x.1).collect();
            let want: std::collections::HashSet<i64> = items.iter().filter_map(|i| i.media_id).collect();
            let refs: Vec<tv_people::MediaRef> = self.gallery.items.iter().filter(|m| want.contains(&m.id)).cloned().collect();
            if refs.is_empty() || self.sel_del_rx.is_some() {
                return;
            }
            self.sel_vanished = refs.iter().map(|m| m.id).collect();
            self.delete_items(refs);
        } else {
            let files: Vec<PathBuf> = items.iter().map(|x| x.1.path.clone()).filter(|p| p.exists()).collect();
            let n = files.len();
            if n == 0 {
                return;
            }
            let step = self.history.reserve();
            self.later(move || {
                let ok = trash::delete_all(&files).is_ok();
                Box::new(move |app: &mut App| {
                    if ok {
                        let msg = format!("Moved {} .json file{} to the Recycle Bin", n, if n == 1 { "" } else { "s" });
                        app.toast_filled(step, msg, Undo::Jsons { items, files });
                    } else {
                        app.history.drop_step(step);
                        app.health_put_back(kind, &items);
                        app.toast("Couldn't delete those .json files");
                    }
                })
            });
        }
    }
}

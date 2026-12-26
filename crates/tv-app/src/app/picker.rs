//! Putting people on photos and taking them off: the person picker (a card
//! centred over the window, like Settings) that adds someone to photos or
//! moves them from one person to another, a new person included; and the
//! edits themselves (kept in library.db so a rescan keeps them).

use super::*;
use history::PeopleStep;
use pages::PageKind;
use tv_people::MediaRef;

pub(super) struct Picker {
    pub open: bool,
    t: Spring,
    /// Moving from this person (id, name); None: adding someone.
    from: Option<(i64, String)>,
    media: Vec<MediaRef>,
    /// People already on the photo (the info card's Add): left out.
    already: Vec<i64>,
    text: String,
    focus: bool,
    /// The names ticked so far (moving: the one picked).
    checked: Vec<String>,
    /// A pick came after the last typing: Ctrl+Z is the picks'.
    picked_last: bool,
    /// Select the text next frame: typing on starts a new name.
    select: bool,
    scroll: f32,
}

impl Picker {
    pub fn new() -> Self {
        Picker { open: false, t: Spring::with(0.0, crate::anim::QUICK, 0.002), from: None, media: Vec::new(), already: Vec::new(), text: String::new(), focus: false, checked: Vec::new(), picked_last: false, select: false, scroll: 0.0 }
    }
}

const W: f32 = 440.0;

impl App {
    /// Open the picker: add someone to `media`, or (`from`) move them from
    /// that person to someone else.
    pub(super) fn open_picker(&mut self, media: Vec<MediaRef>, from: Option<(i64, String)>, already: Vec<i64>) {
        if media.is_empty() {
            return;
        }
        self.people.poll(&mut self.cache);
        let p = &mut self.picker;
        p.open = true;
        p.from = from;
        p.media = media;
        p.already = already;
        p.text.clear();
        p.checked.clear();
        p.picked_last = false;
        p.select = false;
        p.scroll = 0.0;
        p.focus = true;
    }

    /// Who is in the item copied last (nobody after copying several).
    fn copied_people(&self) -> Vec<String> {
        let Some(m) = &self.copied else { return Vec::new() };
        let names: Vec<String> = self.gallery.people_of.get(&m.id).into_iter().flatten().filter_map(|id| self.people.person(*id)).map(|p| p.name.clone()).collect();
        if !names.is_empty() {
            return names;
        }
        // (a locked one is in no list, but the viewer has read it)
        self.info_cache.get(&m.path).map(|i| i.people.iter().map(|x| x.1.clone()).collect()).unwrap_or_default()
    }

    /// The copied item's id while Paste People has someone to paste.
    pub(super) fn paste_from(&self) -> Option<i64> {
        self.copied.as_ref().map(|m| m.id).filter(|_| !self.copied_people().is_empty())
    }

    /// Paste People: whoever is in the copied item, onto these too.
    pub(super) fn paste_people(&mut self, media: Vec<MediaRef>) {
        let names = self.copied_people();
        if !names.is_empty() && !media.is_empty() {
            self.put_people(media, names, None);
        }
    }

    /// Put `add` on these photos and / or take `remove` off them, then
    /// refresh what shows them (People, the gallery's search, the info card,
    /// open person pages).
    /// The library is written on its worker (`writer.rs`); what re-reads
    /// it follows once that's done (`pump_writes`). Open pages change now.
    /// Records nothing: auto-add has its own Undo. See `people_change`.
    pub(super) fn edit_people(&mut self, media: &[MediaRef], add: Option<&str>, remove: Option<&str>) {
        let adds: Vec<String> = add.map(str::to_string).into_iter().collect();
        self.people_write(media, &adds, remove, Default::default());
        self.people_pages(media, add, remove);
    }

    /// The same for something the user did (any number of names at once):
    /// the step to take it back with, and its write (`toast_people`).
    pub(super) fn people_change(&mut self, media: &[MediaRef], adds: &[String], remove: Option<&str>) -> (PeopleStep, Option<u64>) {
        let mut pages: Vec<(String, bool, Vec<MediaRef>)> = Vec::new();
        if let Some(n) = remove {
            pages.push((n.to_string(), false, media.to_vec()));
        }
        for name in adds {
            // who has them already keeps them through an Undo
            let mut had: std::collections::HashSet<i64> = self.people.people().iter().chain(self.people.hidden_people()).filter(|p| p.name.eq_ignore_ascii_case(name)).flat_map(|p| p.media.iter().map(|m| m.id)).collect();
            had.extend(self.pages.iter().filter(|p| matches!(&p.kind, PageKind::Person { name: n, .. } if n == name)).flat_map(|p| p.base.iter().map(|m| m.id)));
            let fresh: Vec<MediaRef> = media.iter().filter(|m| !had.contains(&m.id)).cloned().collect();
            if !fresh.is_empty() {
                pages.push((name.clone(), true, fresh));
            }
        }
        let notes: std::sync::Arc<std::sync::Mutex<Vec<tv_core::db::PeopleNote>>> = Default::default();
        let (job, changes) = self.people_write(media, adds, remove, notes.clone());
        if let Some(n) = remove {
            self.people_pages(media, None, Some(n));
        }
        for name in adds {
            self.people_pages(media, Some(name), None);
        }
        (PeopleStep { label: String::new(), changes, pages, notes, faces: None }, job)
    }

    /// Say what a people change did, with Undo if it did anything.
    pub(super) fn toast_people(&mut self, msg: String, mut step: PeopleStep, job: Option<u64>) {
        if step.pages.is_empty() && step.faces.is_none() {
            self.toast(msg);
            return;
        }
        step.label = msg.clone();
        self.toast_undo(msg, Undo::People(step));
        if let Some(job) = job {
            self.history.link_write(job);
        }
    }

    fn people_write(&mut self, media: &[MediaRef], adds: &[String], remove: Option<&str>, notes: std::sync::Arc<std::sync::Mutex<Vec<tv_core::db::PeopleNote>>>) -> (Option<u64>, Vec<tv_core::db::PeopleChange>) {
        crate::app::frame_note("people edited");
        let ids: Vec<i64> = media.iter().map(|m| m.id).collect();
        let change = |name: &str, added| tv_core::db::PeopleChange { name: name.to_string(), added, ids: ids.clone() };
        let changes: Vec<_> = remove.map(|n| change(n, false)).into_iter().chain(adds.iter().map(|n| change(n, true))).collect();
        if changes.is_empty() || ids.is_empty() {
            return (None, Vec::new());
        }
        let w = changes.clone();
        let job = self.writer.send(Box::new(move |c| {
            *notes.lock().unwrap_or_else(|e| e.into_inner()) = tv_core::db::change_people(c, &w)?;
            Ok(())
        }));
        self.after_write.insert(job, crate::app::AfterWrite::People { paths: media.iter().map(|m| m.path.clone()).collect() });
        (Some(job), changes)
    }

    /// Open person pages follow at once.
    pub(super) fn people_pages(&mut self, media: &[MediaRef], add: Option<&str>, remove: Option<&str>) {
        let ids: Vec<i64> = media.iter().map(|m| m.id).collect();
        // Only Them leaves out what someone was just added to
        if add.is_some() {
            let now = self.ctx.input(|i| i.time);
            for p in self.pages.iter_mut() {
                p.grid.drop_from_solo(&ids, now);
            }
        }
        // (locked ones never join a page: only the Locked Folder shows them)
        let locked: std::collections::HashSet<i64> = self.pages.iter().filter(|p| matches!(p.kind, PageKind::Locked)).flat_map(|p| p.base.iter().map(|m| m.id)).collect();
        // open person pages follow at once
        let gone: std::collections::HashSet<i64> = ids.iter().copied().collect();
        for p in self.pages.iter_mut() {
            let PageKind::Person { name, count, .. } = &mut p.kind else { continue };
            let base: Vec<MediaRef> = if Some(name.as_str()) == remove && Some(name.as_str()) != add {
                p.base.iter().filter(|m| !gone.contains(&m.id)).cloned().collect()
            } else if Some(name.as_str()) == add {
                let have: std::collections::HashSet<i64> = p.base.iter().map(|m| m.id).collect();
                let mut v: Vec<MediaRef> = p.base.to_vec();
                v.extend(media.iter().filter(|m| !have.contains(&m.id) && !locked.contains(&m.id) && !self.hidden_seen.ids.contains(&m.id)).cloned());
                v.sort_by(|a, b| b.taken.cmp(&a.taken).then(a.id.cmp(&b.id)));
                v
            } else {
                continue;
            };
            if base.len() == p.base.len() && Some(name.as_str()) != add {
                continue;
            }
            *count = base.len();
            p.base = base.into();
            p.grid.morph_next = true;
            let base = p.base.clone();
            p.grid.set_items(base);
        }
    }

    /// The picker card, over everything: a little People tab, picking on.
    pub(super) fn draw_picker(&mut self, ui: &mut egui::Ui, full: Rect) {
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        self.picker.t.target = if self.picker.open { 1.0 } else { 0.0 };
        if self.picker.t.step(dt) {
            ui.ctx().request_repaint();
        }
        let t = self.picker.t.value.clamp(0.0, 1.0);
        if t <= 0.01 && !self.picker.open {
            return;
        }
        let p = ui.painter_at(full);
        p.rect_filled(full, 0.0, Color32::from_black_alpha((crate::theme::SCRIM_ALPHA * t) as u8));
        let backdrop = ui.interact(full, egui::Id::unique("picker_back"), Sense::click_and_drag());
        let w = W.min(full.width() - 32.0);
        let h = 560.0_f32.min(full.height() - 40.0);
        let card = Rect::from_center_size(full.center(), Vec2::new(w, h) * (0.94 + 0.06 * t));
        p.rect(card, crate::theme::R_CARD, crate::theme::CARD.gamma_multiply(t), Stroke::new(1.0, Color32::from_white_alpha((20.0 * t) as u8)), egui::StrokeKind::Inside);
        let fg = Color32::from_gray(240).gamma_multiply(t);
        let n = self.picker.media.len();
        let moving = self.picker.from.is_some();
        let title = match (&self.picker.from, n) {
            (Some((_, from)), 1) => format!("Move from {from} to\u{2026}"),
            (Some((_, from)), n) => format!("Move {} items from {from} to\u{2026}", tv_people::thousands(n as u32)),
            (None, 1) => "Add People".to_string(),
            (None, n) => format!("Add People to {} items", tv_people::thousands(n as u32)),
        };
        let pc = p.with_clip_rect(card);
        pc.text(Pos2::new(card.left() + 20.0, card.top() + 26.0), Align2::LEFT_CENTER, title, FontId::new(crate::theme::TEXT_TITLE, FontFamily::Name("bold".into())), fg);
        // the name box: filters the people, or names someone new
        let field = Rect::from_min_size(Pos2::new(card.left() + 16.0, card.top() + 48.0), Vec2::new(card.width() - 32.0, 36.0));
        pc.rect_filled(field, 9.0, Color32::from_white_alpha((14.0 * t) as u8));
        let mut entered = false;
        if self.picker.open {
            // Ctrl+Z: the last one picked is let go (typed since: the text's own)
            if !self.picker.checked.is_empty() && (self.picker.picked_last || self.picker.text.is_empty()) && ui.input_mut(|i| !i.modifiers.shift && i.consume_key(egui::Modifiers::COMMAND, Key::Z)) {
                self.picker.checked.pop();
            }
            let id = egui::Id::unique("picker_text");
            if std::mem::take(&mut self.picker.select) {
                if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), id) {
                    let end = egui::text::CCursor::new(self.picker.text.chars().count());
                    st.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), end)));
                    st.store(ui.ctx(), id);
                }
            }
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(field.shrink2(Vec2::new(12.0, 8.0))));
            let te = egui::TextEdit::singleline(&mut self.picker.text)
                .id(id)
                .frame(egui::Frame::NONE)
                .hint_text("Search, or a new name")
                .font(FontId::proportional(crate::theme::TEXT_LABEL))
                .text_color(Color32::from_gray(235))
                .desired_width(field.width() - 24.0);
            let r = child.add(te);
            if r.changed() {
                self.picker.picked_last = false;
                self.picker.scroll = 0.0;
            }
            entered = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            // the keys stay the box's, whatever was clicked
            if std::mem::take(&mut self.picker.focus) || !r.has_focus() {
                r.request_focus();
            }
        } else {
            pc.text(Pos2::new(field.left() + 12.0, field.center().y), Align2::LEFT_CENTER, &self.picker.text, FontId::proportional(crate::theme::TEXT_LABEL), fg);
        }
        // who can be picked: everyone the search matches (new names already
        // ticked among them), best first, then someone new for what's typed
        let q = self.picker.text.trim().to_lowercase();
        let skip: Vec<i64> = self.picker.from.iter().map(|f| f.0).chain(self.picker.already.iter().copied()).collect();
        let known = |n: &str| self.people.people().iter().chain(self.people.hidden_people()).any(|pp| pp.name.eq_ignore_ascii_case(n));
        let mut cells: Vec<PersonCell> = Vec::new();
        let typed = self.picker.text.trim().to_string();
        for c in self.picker.checked.iter().filter(|c| !known(c) && name_rank(c, &q).is_some()) {
            cells.push(PersonCell { key: c.clone(), cover: None, count: None, new: true, hidden: false });
        }
        for pp in self.people.people() {
            if skip.contains(&pp.id) || name_rank(&pp.name, &q).is_none() {
                continue;
            }
            cells.push(PersonCell { key: pp.name.clone(), cover: pp.cover.clone(), count: Some(pp.photos + pp.videos), new: false, hidden: false });
        }
        // hidden people too, once their name is being typed (a closed eye on them)
        if !q.is_empty() {
            for pp in self.people.hidden_people() {
                if skip.contains(&pp.id) || name_rank(&pp.name, &q).is_none() {
                    continue;
                }
                cells.push(PersonCell { key: pp.name.clone(), cover: pp.cover.clone(), count: Some(pp.photos + pp.videos), new: false, hidden: true });
            }
            // (stable: ties stay as listed)
            cells.sort_by_key(|c| name_rank(&c.key, &q));
            if !known(&typed) && !self.picker.checked.iter().any(|c| c.eq_ignore_ascii_case(&typed)) {
                cells.push(PersonCell { key: typed.clone(), cover: None, count: None, new: true, hidden: false });
            }
        }
        let foot = 64.0;
        let body = Rect::from_min_max(Pos2::new(card.left() + 8.0, field.bottom() + 12.0), Pos2::new(card.right() - 8.0, card.bottom() - foot));
        let checked = self.picker.checked.clone();
        let mut scroll = self.picker.scroll;
        let mut flips = self.people_cells(ui, &pc, body, &cells, &checked, &mut scroll, self.picker.open, !moving, t, "picker");
        self.picker.scroll = scroll;
        if cells.is_empty() {
            pc.text(body.center_top() + Vec2::new(0.0, 30.0), Align2::CENTER_CENTER, "No one else to pick", FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(130).gamma_multiply(t));
        }
        // Enter: the top result, picked (one already picked stays so), and
        // the box is ready for the next name
        if entered && !q.is_empty() {
            flips = cells.first().filter(|c| !checked.contains(&c.key)).map(|c| c.key.clone()).into_iter().collect();
            if !cells.is_empty() {
                self.picker.text.clear();
            }
        } else if !flips.is_empty() {
            self.picker.select = true;
        }
        for name in flips {
            if let Some(k) = self.picker.checked.iter().position(|c| c == &name) {
                self.picker.checked.remove(k);
            } else {
                if moving {
                    // moving goes to one person
                    self.picker.checked.clear();
                }
                self.picker.checked.push(name.clone());
                self.picker.picked_last = true;
                if name.eq_ignore_ascii_case(self.picker.text.trim()) {
                    self.picker.text.clear();
                }
            }
        }
        // the button, bottom right
        let k = self.picker.checked.len();
        let label = match (moving, k) {
            (true, _) => "Move".to_string(),
            (false, k) if k > 1 => format!("Add {k} People"),
            _ => "Add".to_string(),
        };
        let mut go: Vec<String> = Vec::new();
        let g = pc.layout_no_wrap(label, FontId::new(crate::theme::TEXT_LABEL, FontFamily::Name("bold".into())), Color32::PLACEHOLDER);
        let br = Rect::from_min_size(Pos2::new(card.right() - 16.0 - g.size().x - 40.0, card.bottom() - 14.0 - 38.0), Vec2::new(g.size().x + 40.0, 38.0));
        let on = k > 0 && self.picker.open;
        let resp = ui.interact(br, egui::Id::unique("picker_add"), if on { Sense::click() } else { Sense::hover() });
        let bg = if !on { crate::theme::OFF } else { tv_people::deep(self.accent, resp.hovered()) };
        pc.rect_filled(br, 19.0, bg.gamma_multiply(t));
        pc.galley(br.center() - g.size() / 2.0, g, if on { Color32::WHITE } else { Color32::from_gray(120) }.gamma_multiply(t));
        if (resp.clicked() || (entered && q.is_empty())) && on {
            go = self.picker.checked.clone();
        }
        // bottom left, level with it: let the app find them instead (adding
        // only; greyed with no photo to look at)
        let mut detect = false;
        if !moving {
            let photo = self.picker.media.iter().any(|m| !m.is_video);
            let text = "Auto-Detect Faces";
            let size = crate::theme::TEXT_LABEL;
            let tw = pc.layout_no_wrap(text.to_string(), FontId::proportional(size), Color32::WHITE).size().x;
            // (narrow: smaller, so it never reaches the Add button)
            let room = (br.left() - 8.0 - (card.left() + 16.0)).max(0.0);
            let dw = (tw + 28.0).min(room);
            let dr = Rect::from_min_size(Pos2::new(card.left() + 16.0, br.top()), Vec2::new(dw, br.height()));
            let font = FontId::proportional(size * ((dw - 16.0) / tw).clamp(0.5, 1.0));
            detect = flyout_btn(ui, &pc, dr, text, font, t, photo && self.picker.open, egui::Id::unique("picker_detect"), "");
        }
        if detect && self.picker.open {
            self.picker.open = false;
            self.picker.checked.clear();
            go.clear();
            let media = std::mem::take(&mut self.picker.media);
            self.detect_faces(media, false);
        }
        let esc = ui.input(|i| i.key_pressed(Key::Escape));
        if self.picker.open && (esc || (backdrop.clicked() && !card.contains(backdrop.interact_pointer_pos().unwrap_or(card.center())))) {
            self.picker.open = false;
        }
        if !go.is_empty() && self.picker.open {
            self.picker.open = false;
            self.picker.checked.clear();
            let media = std::mem::take(&mut self.picker.media);
            let from = self.picker.from.take();
            self.put_people(media, go, from);
        }
    }

    /// These people onto these items (`from`: moved off that person), said
    /// in a toast with Undo; the selection they came from ends.
    fn put_people(&mut self, media: Vec<MediaRef>, go: Vec<String>, from: Option<(i64, String)>) {
        // what's really new: each person on the items they weren't on yet
        let fresh: Vec<usize> = go
            .iter()
            .map(|name| {
                let had: std::collections::HashSet<i64> = self.people.people().iter().chain(self.people.hidden_people()).find(|p| p.name.eq_ignore_ascii_case(name)).map(|p| p.media.iter().map(|m| m.id).collect()).unwrap_or_default();
                media.iter().filter(|m| !had.contains(&m.id)).count()
            })
            .collect();
        // (a move takes them off the old person once)
        let (step, job) = self.people_change(&media, &go, from.as_ref().map(|f| f.1.as_str()));
        {
            let what = tv_people::items(media.len() as u32);
            let who = if go.len() == 1 { go[0].clone() } else { format!("{} people", go.len()) };
            let msg = match from {
                Some(_) => format!("Moved {what} to {who}"),
                None => {
                    let new: usize = fresh.iter().sum();
                    match (go.len(), new) {
                        (1, 0) if media.len() == 1 => format!("{who} was already in it"),
                        (1, 0) => format!("{who} was already in all {what}"),
                        (_, 0) => "Everyone was already there".to_string(),
                        (1, n) => format!("Added {who} to {}", tv_people::items(n as u32)),
                        _ => {
                            let each: Vec<String> = go.iter().zip(&fresh).filter(|x| *x.1 > 0).map(|(n, c)| format!("{n} to {}", tv_people::items(*c as u32))).collect();
                            format!("Added {}", each.join(", "))
                        }
                    }
                }
            };
            self.toast_people(msg, step, job);
        }
        for p in self.pages.iter_mut() {
            if p.grid.selecting && !p.grid.pick {
                p.grid.exit_selection();
            }
        }
        if self.gallery.grid.selecting {
            self.gallery.grid.exit_selection();
        }
    }

    /// A little People tab, picking on: round covers with names (and how
    /// many items), each with a ring that turns the accent colour and a tick
    /// when picked. Scrolls on its own (`scroll`: the wheel, or a drag up or
    /// down); with `multi`, a sideways drag sweeps picks as in the People
    /// tab. Returns the keys whose pick flips.
    pub(super) fn people_cells(&mut self, ui: &mut egui::Ui, p: &egui::Painter, body: Rect, cells: &[PersonCell], picked: &[String], scroll: &mut f32, live: bool, multi: bool, t: f32, salt: &str) -> Vec<String> {
        let now = ui.input(|i| i.time);
        let cell = Vec2::new(100.0, 128.0);
        let cols = ((body.width() / cell.x).floor() as usize).max(1);
        let x0 = body.left() + (body.width() - cols as f32 * cell.x) / 2.0;
        let rows = cells.len().div_ceil(cols);
        let content_h = rows as f32 * cell.y + 8.0;
        let max_scroll = (content_h - body.height()).max(0.0);
        if live && ui.input(|i| i.pointer.hover_pos()).is_some_and(|q| body.contains(q)) {
            *scroll -= self.overlay_wheel.y;
        }
        *scroll = scroll.clamp(0.0, max_scroll);
        let bp = p.with_clip_rect(body.intersect(p.clip_rect()));
        let accent = tv_people::deep(self.accent, false);
        let mut clicked = None;
        // like the People tab: a drag begun sideways on a cover sweeps every
        // cover from it to the one under the pointer into the picks (or, begun
        // on a picked one, out of them); one begun up or down scrolls
        let drag_id = egui::Id::unique((salt, "drag"));
        let mut drag: Option<CellDrag> = ui.ctx().data(|d| d.get_temp(drag_id)).flatten();
        let (down, ptr, pdelta) = ui.input(|i| (i.pointer.primary_down(), i.pointer.interact_pos(), i.pointer.delta()));
        if !down || !live {
            drag = None;
        }
        if live {
            // a drag on the gaps between covers scrolls too
            let bg = ui.interact(body, egui::Id::unique((salt, "body")), Sense::drag());
            if bg.drag_started() && drag.is_none() {
                drag = Some(CellDrag::Scroll);
            }
        }
        let mut slots: Vec<(usize, Rect)> = Vec::new();
        for (k, c) in cells.iter().enumerate() {
            let (row, col) = (k / cols, k % cols);
            let r = Rect::from_min_size(Pos2::new(x0 + col as f32 * cell.x, body.top() + 6.0 + row as f32 * cell.y - *scroll), cell);
            if !r.intersects(body) {
                continue;
            }
            let id = egui::Id::unique((salt, c.key.as_str()));
            let resp = ui.interact(r.intersect(body), id, if live { Sense::click_and_drag() } else { Sense::hover() });
            let on = picked.contains(&c.key);
            slots.push((k, r.intersect(body)));
            if live && resp.drag_started() && drag.is_none() {
                let d = ui.input(|i| i.pointer.press_origin().zip(ptr).map(|(o, q)| q - o)).unwrap_or_default();
                drag = Some(if multi && d.x.abs() > d.y.abs() { CellDrag::Sweep { anchor: k, deselect: on, base: picked.to_vec() } } else { CellDrag::Scroll });
            }
            // a quick dip and back when picked or unpicked
            let flip = ui.ctx().data_mut(|d| {
                let v: &mut (bool, f64) = d.get_temp_mut_or_insert_with(id.with("flip"), || (on, -1.0));
                if v.0 != on {
                    *v = (on, now);
                }
                v.1
            });
            let e = ((now - flip) / 0.12).clamp(0.0, 1.0) as f32;
            if e < 1.0 {
                ui.ctx().request_repaint();
            }
            let pop = 1.0 - 0.1 * (e * std::f32::consts::PI).sin();
            let press = if resp.is_pointer_button_down_on() { 0.95 } else { 1.0 };
            let ring_t = crate::anim::animate_bool(ui.ctx(), id.with("ring"), on, crate::anim::QUICK);
            let size = 74.0 * pop * press;
            let c0 = Pos2::new(r.center().x, r.top() + 44.0);
            let av = Rect::from_center_size(c0, Vec2::splat(size));
            if c.new {
                // someone new: a dotted circle with a plus
                let ink = Color32::from_gray(if resp.hovered() { 210 } else { 150 }).gamma_multiply(t);
                dotted_circle(&bp, c0, size / 2.0 - 1.0, ink);
                let arm = size * 0.16;
                bp.line_segment([c0 - Vec2::new(arm, 0.0), c0 + Vec2::new(arm, 0.0)], Stroke::new(2.0, ink));
                bp.line_segment([c0 - Vec2::new(0.0, arm), c0 + Vec2::new(0.0, arm)], Stroke::new(2.0, ink));
            } else {
                pages::paint_avatar(&bp, &mut self.cache, c.cover.as_ref(), &c.key, av, t);
                if resp.hovered() {
                    bp.circle_filled(c0, size / 2.0, Color32::from_white_alpha(10));
                }
                if c.hidden {
                    let b = c0 + Vec2::angled(-std::f32::consts::FRAC_PI_4) * (size / 2.0 + 4.0);
                    bp.circle_filled(b, 13.0, crate::theme::CARD.gamma_multiply(t));
                    bp.circle_filled(b, 11.0, Color32::from_gray(70).gamma_multiply(t));
                    bp.text(b, Align2::CENTER_CENTER, "\u{ED1A}", icon_font(12.0), Color32::from_gray(230).gamma_multiply(t));
                }
            }
            // the ring: grey, the accent once picked
            let rr = size / 2.0 + 4.0;
            let ring = Color32::from_gray(95).lerp_to_gamma(accent, ring_t).gamma_multiply(t);
            bp.circle_stroke(c0, rr, Stroke::new(2.5, ring));
            if ring_t > 0.01 {
                // the tick sits on the ring
                let b = c0 + Vec2::angled(std::f32::consts::FRAC_PI_4) * rr;
                let br = 11.0 * ring_t;
                bp.circle_filled(b, br + 2.0, crate::theme::CARD.gamma_multiply(t));
                bp.circle_filled(b, br, accent.gamma_multiply(t));
                bp.text(b, Align2::CENTER_CENTER, "\u{E73E}", icon_font((10.0 * ring_t).max(0.5)), Color32::BLACK.gamma_multiply(t * ring_t));
            }
            let name = if c.new { format!("New \u{201C}{}\u{201D}", c.key) } else { c.key.clone() };
            let g = tv_people::elide(ui, &name, FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(230).gamma_multiply(t), cell.x - 8.0);
            bp.galley(Pos2::new(r.center().x - g.size().x / 2.0, c0.y + 42.0), g, Color32::WHITE);
            if let Some(n) = c.count {
                bp.text(Pos2::new(r.center().x, c0.y + 66.0), Align2::CENTER_CENTER, tv_people::items(n), FontId::proportional(crate::theme::TEXT_NOTE), Color32::from_gray(140).gamma_multiply(t));
            }
            if resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if resp.clicked() {
                clicked = Some(c.key.clone());
            }
        }
        let out = match &drag {
            Some(CellDrag::Scroll) => {
                *scroll = (*scroll - pdelta.y).clamp(0.0, max_scroll);
                Vec::new()
            }
            Some(CellDrag::Sweep { anchor, deselect, base }) => {
                // the cover under the pointer, else the nearest on screen
                let near = |q: Pos2| slots.iter().find(|s| s.1.contains(q)).or_else(|| slots.iter().min_by(|a, b| a.1.center().distance(q).total_cmp(&b.1.center().distance(q)))).map(|s| s.0);
                match ptr.and_then(near) {
                    Some(to) => {
                        let (lo, hi) = ((*anchor).min(to), (*anchor).max(to));
                        // what the picks should be now; hand back the ones that differ
                        let want = |k: usize, key: &String| if (lo..=hi).contains(&k) { !*deselect } else { base.contains(key) };
                        cells.iter().enumerate().filter(|(k, c)| want(*k, &c.key) != picked.contains(&c.key)).map(|(_, c)| c.key.clone()).collect()
                    }
                    None => Vec::new(),
                }
            }
            None => clicked.into_iter().collect(),
        };
        if drag.is_some() {
            ui.ctx().request_repaint();
        }
        ui.ctx().data_mut(|d| d.insert_temp(drag_id, drag));
        out
    }
}

/// How well a name fits what's typed (lowercase), best first: the name
/// itself, its start, the start of its words, anywhere in it. None: it
/// doesn't. Nothing typed fits everyone.
fn name_rank(name: &str, q: &str) -> Option<u8> {
    let n = name.to_lowercase();
    if n == q {
        Some(0)
    } else if n.starts_with(q) {
        Some(1)
    } else if q.split_whitespace().all(|w| n.split_whitespace().any(|x| x.starts_with(w))) {
        Some(2)
    } else if q.split_whitespace().all(|w| n.contains(w)) {
        Some(3)
    } else {
        None
    }
}

/// A drag in [`App::people_cells`]: scrolling, or sweeping the covers from
/// `anchor` to the pointer into the picks (out of them with `deselect`);
/// `base` is the picks before it began.
#[derive(Clone)]
enum CellDrag {
    Scroll,
    Sweep { anchor: usize, deselect: bool, base: Vec<String> },
}

/// One cover in [`App::people_cells`]: `key` is the name (or the new name).
pub(super) struct PersonCell {
    pub key: String,
    pub cover: Option<MediaRef>,
    pub count: Option<u32>,
    pub new: bool,
    /// A hidden person (a closed eye on their circle).
    pub hidden: bool,
}

/// A circle of short dashes.
pub(super) fn dotted_circle(p: &egui::Painter, c: Pos2, rad: f32, ink: Color32) {
    let dots = ((std::f32::consts::TAU * rad) / 7.0).round().max(12.0) as usize;
    for k in 0..dots {
        let a0 = k as f32 / dots as f32 * std::f32::consts::TAU;
        let a1 = a0 + std::f32::consts::TAU / dots as f32 * 0.5;
        p.line_segment([c + Vec2::angled(a0) * rad, c + Vec2::angled(a1) * rad], Stroke::new(1.5, ink));
    }
}

//! The info sheet that swipes up over a photo: when and where it was taken, who is in it, file details.

use super::*;

impl App {
    /// Swipe-up sheet: when and where it was taken, who is in it, file details.
    pub(super) fn info_sheet(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, canvas: Rect) {
        if self.info.value <= 0.002 && self.info.target < 0.5 {
            return;
        }
        let top = canvas.bottom() - self.sheet_h(canvas);
        let sheet = Rect::from_min_max(Pos2::new(canvas.left(), top), canvas.right_bottom());
        let p = ui.painter_at(canvas);
        p.add(Shape::Rect(RectShape::filled(sheet, egui::CornerRadius { nw: 18, ne: 18, sw: 0, se: 0 }, SHEET)));
        // the sheet itself can be dragged with the mouse; clicks on it stay on it
        let drag = ui.interact(sheet, egui::Id::unique("info_sheet"), Sense::click_and_drag());
        if drag.drag_started() {
            self.info_live = Some(Src::Drag);
        }
        if drag.dragged() && self.info_live == Some(Src::Drag) {
            self.info_move(drag.drag_delta().y);
        }
        if drag.drag_stopped() && self.info_live == Some(Src::Drag) {
            let v = ctx.input(|i| i.pointer.velocity().y);
            self.release_info(v);
        }
        p.rect_filled(Rect::from_center_size(Pos2::new(sheet.center().x, top + 10.0), Vec2::new(38.0, 4.0)), 2.0, Color32::from_gray(90));

        // Until the details are read a skeleton of the same layout shimmers
        // in their place; sections move (animated) rather than jump.
        let cur = self.current().cloned();
        let info = cur.as_ref().and_then(|c| self.info_cache.get(c)).cloned();
        let now = ctx.input(|i| i.time);
        let shimmer = Color32::from_gray((34.0 + 12.0 * ((now * 3.2).sin() * 0.5 + 0.5)) as u8);
        if info.is_none() {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
        let fg = Color32::from_gray(238);
        let dim = Color32::from_gray(150);
        let y0 = top + 30.0;
        let (last_map, last_people, last_rows) = self.info_shape;
        let has_map = info.as_ref().map_or(last_map, |i| i.geo.is_some());
        let people_n = info.as_ref().map_or(last_people, |i| i.people.len());
        // always: at least the Add Person slot
        let has_people = true;
        let path = cur.clone().unwrap_or_default();

        // the details rows
        let video = tv_video::is_video_path(&path);
        let mut rows: Vec<(&str, String, String)> = Vec::new();
        let mut cam_alts: Vec<String> = Vec::new();
        if let Some(info) = &info {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let folder = path.parent().map(|d| d.display().to_string()).unwrap_or_default();
            // (a Live Photo and a GIF draw their own mark instead)
            rows.push((if video { I_VIDEO } else { I_CAMERA }, name, folder));
            let (dims, dur, fps) = if video && self.vid_path.as_ref() == Some(&path) {
                let st = self.video.as_ref().map(|v| v.state());
                (
                    st.and_then(|s| s.video_size).map(|[w, h]| (w, h)),
                    st.map(|s| s.duration).filter(|d| *d > 0.0),
                    st.map(|s| s.fps).filter(|f| *f > 0.0),
                )
            } else {
                (info.dims, None, None)
            };
            let mut spec: Vec<String> = Vec::new();
            if let Some((w, h)) = dims {
                spec.push(format!("{w} × {h}"));
                if !video {
                    spec.push(format!("{:.1} MP", w as f64 * h as f64 / 1e6));
                }
            }
            // then the lens (35 mm equivalent)
            if let Some(f) = info.focal.clone().filter(|_| !video) {
                spec.push(f);
            }
            if let Some(d) = dur {
                spec.push(crate::info::duration_text(d));
            }
            if let Some(f) = fps {
                // 29.97 stays as it is; 30.00 reads 30
                let t = format!("{f:.2}");
                spec.push(format!("{} fps", t.trim_end_matches('0').trim_end_matches('.')));
            }
            // (the size sits beside the date; with no date it stays here)
            if info.local.is_none() {
                spec.extend(info.size.map(crate::info::size_text));
            }
            if !spec.is_empty() {
                rows.push((I_SIZE, spec.join("  ·  "), String::new()));
            }
            // an app's name ("Layout from Instagram") goes after the size instead
            let device = info.camera.clone().filter(|c| !tv_core::mp4::is_app_name(c)).unwrap_or_else(|| "Unknown device".to_string());
            // how it was shot after the device: closer together, then left
            // off, when the card is too narrow for all of it
            cam_alts = match &info.exposure {
                Some(x) => vec![format!("{device}  ·  {x}"), format!("{device} · {}", x.replace("  ·  ", " · ")), device.clone()],
                None => vec![device.clone()],
            };
            rows.push((I_CAMERA, device, String::new()));
        }
        let row_h = |r: &(&str, String, String)| if r.2.is_empty() { 44.0 } else { 56.0 };
        let rows_h: f32 = if info.is_some() { rows.iter().map(row_h).sum() } else { last_rows };
        if info.is_some() {
            self.info_shape = (has_map, people_n, rows_h);
        }

        // Three cards, the same height (the details card sets it): when and
        // who, the map, the file's details. Side by side when there is room
        // (left-aligned, not stretched; a missing one lets the next move
        // into its place), else one above the other.
        let gap = 24.0;
        let avail = canvas.width() - 48.0;
        let wide = avail >= 3.0 * 290.0 + 2.0 * gap;
        let card_w = if wide { ((avail - 2.0 * gap) / 3.0).min(380.0) } else { avail.min(720.0) };
        let x0 = if wide { canvas.left() + 24.0 } else { canvas.center().x - card_w / 2.0 };
        let desc_h = info
            .as_ref()
            .and_then(|i| i.description.clone())
            .map(|d| p.layout(d, FontId::proportional(crate::theme::TEXT_LABEL), fg, card_w).size().y + 8.0)
            .unwrap_or(0.0);
        let per_row = ((card_w + 28.0) / 84.0).floor().max(1.0) as usize;
        let people_block = if has_people { 28.0 + (people_n + 1).div_ceil(per_row) as f32 * 86.0 } else { 0.0 };
        let std_h = 24.0 + rows_h;
        let when_h = (52.0 + desc_h + people_block).max(if wide { std_h } else { 0.0 });
        let card_h = [when_h, if has_map { std_h } else { 0.0 }, std_h];
        // (slot x, y) of each present card, relative to (x0, y0)
        let mut slots: Vec<(usize, f32, f32)> = Vec::new();
        let (mut sx, mut sy) = (0.0, 0.0);
        for (k, h) in card_h.iter().enumerate() {
            if *h <= 0.0 {
                continue;
            }
            slots.push((k, sx, sy));
            if wide {
                sx += card_w + gap;
            } else {
                sy += h + 22.0;
            }
        }
        let mut rect_of = [Rect::NOTHING; 3];
        let mut bottom: f32 = 0.0;
        for (k, dx, dy) in slots {
            let a = |what: &str, v: f32| crate::anim::animate(ctx, egui::Id::unique(("info-card", k, what)), v, crate::anim::SETTLE, 0.001);
            let (ax, ay, aw) = (a("x", dx), a("y", dy), a("w", card_w));
            let h = card_h[k];
            rect_of[k] = Rect::from_min_size(Pos2::new(x0 + ax, y0 + ay), Vec2::new(aw, h));
            bottom = bottom.max(ay + h);
        }
        let want_h = 30.0 + bottom + 24.0;
        self.info_h = crate::anim::animate(ctx, egui::Id::unique("info-h"), want_h, crate::anim::STANDARD, 0.001);
        let header = |p: &egui::Painter, r: Rect, text: &str| {
            p.text(Pos2::new(r.left(), r.top()), Align2::LEFT_TOP, text, FontId::proportional(crate::theme::TEXT_BODY), dim);
        };

        // 1. when, what was written, who
        let d = rect_of[0];
        match info.as_ref().and_then(|i| i.local) {
            Some(local) => {
                let date = crate::info::date_text(local, crate::info::this_year());
                let g = p.layout_no_wrap(date, FontId::new(crate::theme::TEXT_TITLE, FontFamily::Name("bold".into())), fg);
                let g = elide_galley(ui, g, d.width());
                p.galley(Pos2::new(d.left(), d.top()), g, fg);
                let mut when = crate::info::time_text(local);
                if let Some(tz) = info.as_ref().and_then(|i| i.tz) {
                    when = format!("{when}  ·  {}", crate::info::tz_text(tz));
                }
                // how much room it takes, beside when
                if let Some(sz) = info.as_ref().and_then(|i| i.size) {
                    when = format!("{when}  ·  {}", crate::info::size_text(sz));
                    if let Some(app) = info.as_ref().and_then(|i| i.camera.as_ref()).filter(|c| tv_core::mp4::is_app_name(c)) {
                        when = format!("{when}  ·  {app}");
                    }
                }
                p.text(Pos2::new(d.left(), d.top() + 30.0), Align2::LEFT_TOP, when, FontId::proportional(crate::theme::TEXT_SUBTITLE), Color32::from_gray(190));
            }
            None => {
                p.rect_filled(Rect::from_min_size(Pos2::new(d.left(), d.top() + 3.0), Vec2::new(d.width().min(260.0) * 0.8, 18.0)), 6.0, shimmer);
                p.rect_filled(Rect::from_min_size(Pos2::new(d.left(), d.top() + 32.0), Vec2::new(90.0, 13.0)), 5.0, shimmer);
            }
        }
        let mut y = d.top() + 52.0;
        if let Some(desc) = info.as_ref().and_then(|i| i.description.clone()) {
            let g = p.layout(desc, FontId::proportional(crate::theme::TEXT_LABEL), Color32::from_gray(205), d.width());
            p.galley(Pos2::new(d.left(), y), g, Color32::from_gray(205));
            y += desc_h;
        }
        if has_people {
            let r = Rect::from_min_max(Pos2::new(d.left(), y + 4.0), d.max);
            self.people.poll(&mut self.cache);
            header(&p, r, "People");
            // the pencil after it: minus badges on the faces, to take people off
            // the sheet being swiped (away): editing its people ends
            if self.info_live.is_some() {
                self.info_edit = None;
            }
            if self.info_edit.as_ref().is_some_and(|e| *e != path) {
                self.info_edit = None;
            }
            let editing = self.info_edit.is_some();
            let hw = p.layout_no_wrap("People".into(), FontId::proportional(crate::theme::TEXT_BODY), dim).size().x;
            let pen = Rect::from_center_size(Pos2::new(r.left() + hw + 16.0, r.top() + 8.0), Vec2::splat(24.0));
            let any = info.as_ref().is_some_and(|i| !i.people.is_empty());
            let pr = ui.interact(pen, egui::Id::unique("info-people-edit"), if any || editing { Sense::click() } else { Sense::hover() });
            if any || editing {
                if pr.hovered() || editing {
                    p.circle_filled(pen.center(), 12.0, if editing { tv_people::deep(self.accent, false) } else { Color32::from_white_alpha(18) });
                }
                p.text(pen.center(), Align2::CENTER_CENTER, "\u{E70F}", icon_font(11.0), if editing { Color32::WHITE } else { dim });
                if pr.hovered() {
                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                }
                if pr.clicked() {
                    self.info_edit = if editing { None } else { Some(path.clone()) };
                }
            }
            if !any {
                self.info_edit = None;
            }
            let edit_t = crate::anim::animate_bool(ctx, egui::Id::unique("info-edit-t"), self.info_edit.is_some(), crate::anim::STANDARD);
            let mut remove: Option<(i64, String)> = None;
            let size = 56.0;
            let step = 84.0;
            let mut open = None;
            let list: Vec<(i64, String)> = info.as_ref().map(|i| i.people.clone()).unwrap_or_else(|| vec![(-1, String::new()); people_n.max(1)]);
            let flying = self.info_person_page();
            // read after the sheet was drawn: the faces fade in over the skeleton
            let pa = crate::anim::animate_bool(ctx, egui::Id::unique(("info-people", &path)), info.is_some(), crate::anim::STANDARD);
            for (i, (pid, name)) in list.iter().enumerate() {
                let (rx, ry) = ((i % per_row) as f32, (i / per_row) as f32);
                let c = Pos2::new(r.left() + size / 2.0 + rx * step, r.top() + 24.0 + size / 2.0 + ry * (size + 30.0));
                let av = Rect::from_center_size(c, Vec2::splat(size));
                if *pid < 0 {
                    p.circle_filled(c, size / 2.0, shimmer);
                    p.rect_filled(Rect::from_center_size(c + Vec2::new(0.0, size / 2.0 + 12.0), Vec2::new(48.0, 10.0)), 4.0, shimmer);
                    continue;
                }
                // a hidden person: greyed, a closed eye on the circle, not opened
                let hidden = self.people.person(*pid).is_none() && self.people.hidden_people().iter().any(|h| h.id == *pid);
                let cover = self.people.person(*pid).or_else(|| self.people.hidden_people().iter().find(|h| h.id == *pid)).and_then(|pp| pp.cover.clone());
                let resp = ui.interact(av.union(Rect::from_center_size(c + Vec2::new(0.0, size / 2.0 + 10.0), Vec2::new(step - 6.0, 18.0))), egui::Id::unique(("person", *pid)), if hidden && self.info_edit.is_none() { Sense::hover() } else { Sense::click() });
                if flying == Some(*pid) {
                    // drawn by the person page's open / close animation
                    if resp.clicked() {
                        open = Some((*pid, tv_people::CardRects { avatar: av, name: av.center(), count: av.center() }));
                    }
                    continue;
                }
                if pa < 1.0 {
                    p.circle_filled(c, size / 2.0, shimmer.gamma_multiply(1.0 - pa));
                }
                pages::paint_avatar(&p, &mut self.cache, cover.as_ref(), name, av, pa);
                if hidden {
                    p.circle_filled(c, size / 2.0, Color32::from_black_alpha((120.0 * pa) as u8));
                }
                if resp.hovered() && (!hidden || self.info_edit.is_some()) {
                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                }
                let fg = if hidden { fg.gamma_multiply(0.5) } else { fg };
                let g = p.layout_no_wrap(name.clone(), FontId::proportional(crate::theme::TEXT_BODY), fg.gamma_multiply(pa));
                let g = elide_galley(ui, g, step - 8.0);
                let name_c = Pos2::new(c.x, c.y + size / 2.0 + 4.0 + g.size().y / 2.0);
                p.galley(Pos2::new(c.x - g.size().x / 2.0, c.y + size / 2.0 + 4.0), g, fg.gamma_multiply(pa));
                if hidden {
                    // the closed eye at the circle's top right
                    let b = c + Vec2::angled(-std::f32::consts::FRAC_PI_4) * (size / 2.0);
                    p.circle_filled(b, 11.0, SHEET.gamma_multiply(pa));
                    p.circle_filled(b, 9.5, Color32::from_gray(70).gamma_multiply(pa));
                    p.text(b, Align2::CENTER_CENTER, "\u{ED1A}", icon_font(10.5), Color32::from_gray(225).gamma_multiply(pa));
                }
                // editing: every face darkens with a minus over it; a click takes
                // them off this item
                if edit_t > 0.01 {
                    let hot = resp.hovered() && edit_t > 0.9;
                    let press = if resp.is_pointer_button_down_on() && edit_t > 0.9 { 0.9 } else { 1.0 };
                    p.circle_filled(c, size / 2.0, Color32::from_black_alpha(((if hot { 175.0 } else { 140.0 }) * edit_t * pa) as u8));
                    let arm = size * 0.15 * edit_t * press;
                    p.line_segment([c - Vec2::new(arm, 0.0), c + Vec2::new(arm, 0.0)], Stroke::new(2.2, Color32::WHITE.gamma_multiply(edit_t)));
                    if resp.clicked() && edit_t > 0.9 {
                        remove = Some((*pid, name.clone()));
                    }
                }
                if resp.clicked() && !hidden && self.info_edit.is_none() {
                    open = Some((*pid, tv_people::CardRects { avatar: av, name: name_c, count: name_c }));
                }
            }
            // Add Person: a skeleton of a face, opening the picker
            if let Some(inf) = info.as_ref() {
                let i = list.len();
                let (rx, ry) = ((i % per_row) as f32, (i / per_row) as f32);
                let c = Pos2::new(r.left() + size / 2.0 + rx * step, r.top() + 24.0 + size / 2.0 + ry * (size + 30.0));
                let av = Rect::from_center_size(c, Vec2::splat(size));
                let resp = ui.interact(av.union(Rect::from_center_size(c + Vec2::new(0.0, size / 2.0 + 10.0), Vec2::new(step - 6.0, 18.0))), egui::Id::unique("info-add-person"), Sense::click());
                let hot = resp.hovered();
                // a dotted ring with a plus in the middle
                let ink = Color32::from_gray(if hot { 200 } else { 130 }).gamma_multiply(pa);
                if hot {
                    p.circle_filled(c, size / 2.0, Color32::from_white_alpha(10).gamma_multiply(pa));
                }
                let rad = size / 2.0 - 1.0;
                let dots = ((std::f32::consts::TAU * rad) / 7.0).round().max(12.0) as usize;
                for k in 0..dots {
                    let a0 = k as f32 / dots as f32 * std::f32::consts::TAU;
                    let a1 = a0 + std::f32::consts::TAU / dots as f32 * 0.5;
                    p.line_segment([c + Vec2::angled(a0) * rad, c + Vec2::angled(a1) * rad], Stroke::new(1.5, ink));
                }
                let arm = size * 0.16;
                p.line_segment([c - Vec2::new(arm, 0.0), c + Vec2::new(arm, 0.0)], Stroke::new(2.0, ink));
                p.line_segment([c - Vec2::new(0.0, arm), c + Vec2::new(0.0, arm)], Stroke::new(2.0, ink));
                if hot {
                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                }
                if resp.clicked() {
                    let m = self.gallery.items.iter().find(|m| m.path == path).cloned();
                    match m {
                        Some(m) => {
                            let already: Vec<i64> = inf.people.iter().map(|x| x.0).collect();
                            self.open_picker(vec![m], None, already);
                        }
                        None => self.toast("This item isn't in the library"),
                    }
                }
            }
            if let Some((pid, name)) = remove {
                match self.gallery.items.iter().find(|m| m.path == path).cloned() {
                    Some(m) => {
                        let (step, job) = self.people_change(&[m], &[], Some(&name));
                        if let Some(i) = self.info_cache.get_mut(&path) {
                            i.people.retain(|x| x.0 != pid);
                        }
                        self.toast_people(format!("Removed {name} from this item"), step, job);
                    }
                    None => self.toast("This item isn't in the library"),
                }
            }
            if let Some((id, from)) = open {
                self.open_person(id, from);
                return;
            }
        }

        // 2. the map: coordinates above it on the right; a click opens the Map tab there
        if has_map {
            let m = rect_of[1];
            header(&p, m, "Map");
            let map_r = Rect::from_min_max(Pos2::new(m.left(), m.top() + 24.0), m.max);
            match info.as_ref().and_then(|i| i.geo) {
                Some((lat, lon)) => {
                    p.text(Pos2::new(m.right(), m.top()), Align2::RIGHT_TOP, crate::info::geo_text(lat, lon), FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(185));
                    let mm = self.mini_map.as_mut().expect("mini map");
                    let (wx, wy) = tv_map::points::lonlat_to_world(lon, lat);
                    // anything the map did with input last frame is undone
                    mm.set_camera(tv_map::Camera { x: wx, y: wy, zoom: 13.0 });
                    let mresp = mm.show_in(ui, map_r);
                    // round the corners: a stroke in the sheet's colour around them
                    p.add(Shape::Rect(RectShape::stroke(map_r.expand(3.0), 15.0, Stroke::new(6.0, SHEET), egui::StrokeKind::Middle)));
                    // the photo itself as the pin
                    let c = map_r.center();
                    p.circle_filled(c + Vec2::new(0.0, 2.0), 22.0, Color32::from_black_alpha(80));
                    p.circle_filled(c, 21.0, Color32::WHITE);
                    if let Some((t, ts, _)) = self.thumb(&path) {
                        let pr = Rect::from_center_size(c, Vec2::splat(38.0));
                        p.add(Shape::Rect(RectShape::filled(pr, 19, Color32::WHITE).with_texture(t, tv_thumbs::cover_uv(ts, Vec2::splat(1.0), 0.4))));
                    }
                    if mresp.response.hovered() {
                        ctx.set_cursor_icon(CursorIcon::PointingHand);
                    }
                    if mresp.response.clicked() {
                        self.open_in_map(lat, lon);
                        return;
                    }
                }
                None => {
                    p.rect_filled(Rect::from_min_size(Pos2::new(m.right() - 150.0, m.top() + 2.0), Vec2::new(150.0, 11.0)), 5.0, shimmer);
                    p.rect_filled(map_r, 12.0, shimmer);
                }
            }
        }

        // 3. the file
        let d = rect_of[2];
        header(&p, d, "Details");
        let y = d.top() + 24.0;
        let card = Rect::from_min_size(Pos2::new(d.left(), y), Vec2::new(d.width(), rows_h));
        p.rect_filled(card, 12.0, ROW);
        if info.is_none() {
            let mut ry = y;
            for h in [56.0f32, 56.0, 44.0] {
                p.circle_filled(Pos2::new(d.left() + 24.0, ry + h / 2.0), 8.0, shimmer);
                p.rect_filled(Rect::from_min_size(Pos2::new(d.left() + 48.0, ry + h / 2.0 - 6.0), Vec2::new((d.width() - 80.0).min(220.0), 12.0)), 5.0, shimmer);
                ry += h;
            }
        }
        let mut ry = y;
        let mut reveal = false;
        for (i, row) in rows.iter().enumerate() {
            let (glyph, a, b) = row;
            let h = row_h(row);
            let r = Rect::from_min_size(Pos2::new(d.left(), ry), Vec2::new(d.width(), h));
            // the file's name and folder: click to show it in Explorer
            let fg = if i == 0 {
                let resp = ui.interact(r.shrink2(Vec2::new(6.0, 2.0)), egui::Id::unique("info-path"), Sense::click());
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    p.rect_filled(r.shrink2(Vec2::new(6.0, 3.0)), 8.0, Color32::from_white_alpha(10));
                }
                reveal |= resp.clicked();
                if resp.hovered() { Color32::WHITE } else { fg }
            } else {
                fg
            };
            if i > 0 {
                p.line_segment([Pos2::new(d.left() + 48.0, ry), Pos2::new(d.right() - 14.0, ry)], Stroke::new(1.0, Color32::from_white_alpha(14)));
            }
            let at = Pos2::new(d.left() + 24.0, r.center().y);
            let ink = Color32::from_gray(200);
            if i == 0 && !video && self.motion.contains_key(&path) {
                crate::grid::paint_live_badge(&p, at, 8.5, ink);
            } else if i == 0 && crate::grid::is_gif(&path) {
                p.rect_stroke(Rect::from_center_size(at, Vec2::new(19.0, 15.0)), 3.5, Stroke::new(1.2, ink), egui::StrokeKind::Inside);
                p.text(at, Align2::CENTER_CENTER, "GIF", FontId::new(7.5, FontFamily::Name("bold".into())), ink);
            } else {
                p.text(at, Align2::CENTER_CENTER, *glyph, icon_font(16.0), ink);
            }
            let tw = d.width() - 64.0;
            let lay = |s: &String| p.layout_no_wrap(s.clone(), FontId::proportional(crate::theme::TEXT_LABEL), fg);
            // (the device's row is the last)
            let g = if i > 0 && i + 1 == rows.len() && !cam_alts.is_empty() {
                // the longest that fits whole (else the shortest, cut)
                cam_alts.iter().map(lay).find(|g| g.size().x <= tw).unwrap_or_else(|| lay(cam_alts.last().unwrap()))
            } else {
                lay(a)
            };
            let g = elide_galley(ui, g, tw);
            if b.is_empty() {
                p.galley(Pos2::new(d.left() + 48.0, r.center().y - g.size().y / 2.0), g, fg);
            } else {
                p.galley(Pos2::new(d.left() + 48.0, r.top() + 9.0), g, fg);
                let g = elide_galley(ui, p.layout_no_wrap(b.clone(), FontId::proportional(crate::theme::TEXT_NOTE), dim), tw);
                p.galley(Pos2::new(d.left() + 48.0, r.top() + 30.0), g, dim);
            }
            ry += h;
        }
        if reveal {
            self.reveal();
        }
    }
}

//! The photo / video viewer: drawing the media, Live Photos and GIFs, the grid lift, selection, and the bottom bar.

use super::*;

/// While what is dragged out is still being made.
const MAKING: &str = "Getting it ready, keep holding";

/// `paint_tex` at a strength.
fn paint_faded(p: &egui::Painter, tex: TextureId, center: Pos2, size: Vec2, angle: f32, a: f32) {
    let mut mesh = Mesh::with_texture(tex);
    mesh.add_rect_with_uv(Rect::from_center_size(center, size), full_uv(), Color32::WHITE.gamma_multiply(a));
    if angle.abs() > 1e-5 {
        mesh.rotate(Rot2::from_angle(angle), center);
    }
    p.add(Shape::mesh(mesh));
}

impl App {
    /// Height of the info sheet on screen now.
    pub(super) fn sheet_h(&self, canvas: Rect) -> f32 {
        (self.info.value.max(0.0) * self.info_h).min(canvas.height() * 0.72)
    }

    pub(super) fn viewer(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, canvas: Rect) {
        // details of the current item (date for the top bar, the info sheet)
        for i in self.info_loader.poll() {
            if self.info_cache.len() > 400 {
                self.info_cache.clear();
            }
            self.info_cache.insert(i.path.clone(), i);
        }
        if let Some(cur) = self.current().cloned() {
            let sheet_up = self.info.target > 0.5 || self.info.value > 0.02;
            if self.info_asked.as_ref() != Some(&cur) && (!self.skimming() || sheet_up) {
                // neighbours first: the current one is read first (newest wins).
                // With the sheet up two each side, so a swipe never waits.
                let reach: &[isize] = if sheet_up { &[2, -2, 1, -1] } else { &[1, -1] };
                for &d in reach {
                    let j = self.idx as isize + d;
                    if let Some(n) = (j >= 0).then(|| self.files.get(j as usize)).flatten() {
                        if !self.info_cache.contains_key(n) {
                            self.info_loader.request(n);
                        }
                    }
                }
                if !self.info_cache.contains_key(&cur) {
                    self.info_loader.request(&cur);
                }
                self.info_asked = Some(cur);
            }
        }
        self.viewer_media(ctx, ui, canvas);
        self.draw_lift(ctx);
        if self.hero.is_some() || self.mode != Mode::Viewer || self.current().is_none() {
            return;
        }
        if self.ed.t.value < 0.02 && self.edit.is_none() {
            self.info_sheet(ctx, ui, canvas);
            self.top_bar(ui, canvas);
        }
        self.draw_menu(ui, canvas);
        self.draw_pages(ui, self.last_full, true);
    }

    pub(super) fn viewer_media(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, canvas: Rect) {
        self.loader.pump();
        self.check_drive(ctx);
        self.schedule();
        self.slide_w = canvas.width() + SLIDE_GAP;
        if self.current().is_none() {
            centered(ui, canvas, "Nothing to show. Open a photo or video with ZimaView.");
            return;
        }
        let path = self.current().cloned().unwrap();
        self.edit_springs(ctx);
        self.ed_last = None;
        self.apply_trim_now();
        // the filmstrip and controls use the whole area; the photo is fitted
        // above the info sheet as it slides up
        let full_canvas = canvas;
        let canvas = Rect::from_min_max(canvas.min, Pos2::new(canvas.right(), canvas.bottom() - self.sheet_h(canvas)));
        let bar = self.bar_rect(full_canvas);
        let resp = ui.interact(canvas, egui::Id::unique("canvas"), Sense::click_and_drag());

        // zoom works on the layout size, so it also works before decode and on videos
        let img = self.layout(&path, canvas);
        // (the full picture may have just replaced the thumbnail: the zoom
        // follows before this frame's pinch uses it)
        let mut resized = img.is_some_and(|(size, _)| self.carry_zoom(&path, size));

        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        self.zoom_glide(canvas, img, dt);
        // glide after a touchpad pan (eases out like a flicked page)
        if self.pan_vel != Vec2::ZERO {
            if self.view.scale.is_none() || self.pan_vel.length() < 15.0 {
                self.pan_vel = Vec2::ZERO;
            } else {
                let dt = ctx.input(|i| i.stable_dt).min(0.05);
                self.view.pan += self.pan_vel * dt;
                self.pan_vel *= self.pan_g.decay(tune::GLIDE_PAN, dt);
                self.snap_view = true;
            }
        }

        if !self.viewer_page_up() && self.edit.is_none() {
            self.wheel(ctx, canvas, bar, img);
            self.touchpad(canvas, bar, img);
            self.gestures(ctx, &resp, canvas, img);
        } else {
            self.tp_events.clear();
        }
        if self.hero.is_some() {
            // a pinch/swipe just closed it: draw the shrink from this frame on
            // (never one frame of the full-size photo in between)
            self.library(ui, canvas);
            self.draw_hero(ui, canvas);
            return;
        }

        // Input may have changed the photo: resolve what to draw only now,
        // so the slide offset and the drawn photo always match.
        let Some(path) = self.current().cloned() else { return };
        let missing = self.is_missing(&path);
        let (main, message) = match self.loader.get(&path) {
            Some(Slot::Ready(t, s)) => (Some((t.id(), Vec2::new(s[0] as f32, s[1] as f32))), None),
            // unplugged drive: no error text, the thumbnail stands in
            Some(Slot::Unsupported(_)) | Some(Slot::Failed(_)) if missing => (None, None),
            Some(Slot::Unsupported(m)) | Some(Slot::Failed(m)) => (None, Some(m.clone())),
            _ => (None, None),
        };
        let img = self.layout(&path, canvas);

        // displayed zoom follows the logical one with a spring
        if let Some((size, fit)) = img {
            resized |= self.carry_zoom(&path, size);
            let target = self.view.scale.unwrap_or(fit);
            self.clamp_pan(canvas, size);
            // a wheel stretch ends when the scrolling pauses (no lift is reported)
            if self.pan_over_src.is_some_and(|(s, t)| s == Src::Wheel && t.elapsed() > Duration::from_millis(120)) {
                self.release_pan_over();
            }
            if self.view.scale.is_none() {
                self.release_pan_over();
                for s in &mut self.band {
                    s.set(0.0);
                }
            }
            let pan = self.view.pan;
            if self.snap_view || resized || self.last_canvas != canvas.size() {
                self.disp_scale.set(target);
                self.disp_pan[0].set(pan.x);
                self.disp_pan[1].set(pan.y);
                self.snap_view = false;
            } else {
                self.disp_scale.target = target;
                self.disp_pan[0].target = pan.x;
                self.disp_pan[1].target = pan.y;
            }
            self.last_canvas = canvas.size();
        }

        let painter = ui.painter_at(canvas);
        let x0 = self.slide.value;
        let w = self.slide_w;
        for d in [-3isize, -2, -1, 1, 2, 3] {
            let off = x0 + d as f32 * w;
            if off.abs() < w - 1.0 {
                if let Some(p) = self.files.get((self.idx as isize + d) as usize).cloned() {
                    self.draw_still(&painter, &p, canvas, canvas.center() + Vec2::new(off, 0.0));
                }
            }
        }
        let center = canvas.center() + Vec2::new(x0, 0.0);
        // zoom/pan plus the pinch-out-to-close shrink
        let po = self.pinch_out.value;
        let pan = (Vec2::new(self.disp_pan[0].value, self.disp_pan[1].value) + Vec2::new(self.band[0].value, self.band[1].value)) * po
            + Vec2::new(self.pinch_pan[0].value, self.pinch_pan[1].value);
        let shown = img.map(|(s, _)| s * self.disp_scale.value * po);
        let ang = self.disp_angle(&path);
        self.last_shown = shown.map(|s| Rect::from_center_size(center + pan, bbox(s, ang)));
        self.last_shown_sz = shown;
        let zoom = img.map_or(1.0, |(_, fit)| self.disp_scale.value * po / fit.max(1e-6));
        self.ed_view = (canvas, center + pan, zoom);
        let edited = self.edit_shows(&path);
        if missing && main.is_none() {
            // drive unplugged: the cached thumbnail, fitted and zoomable like
            // the real thing (videos too: no player, no error)
            match (self.thumb(&path), shown) {
                (Some((t, _, _)), Some(sz)) => paint_tex(&painter, t, center + pan, sz, ang, full_uv()),
                _ => {
                    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    painter.text(center, Align2::CENTER_CENTER, name, FontId::proportional(crate::theme::TEXT_SUBTITLE), Color32::from_gray(150));
                }
            }
            if self.vid_path.as_ref() == Some(&path) {
                self.stop_video();
            }
            if tv_video::is_video_path(&path) {
                self.draw_offline_controls(ctx, ui, full_canvas, None);
            }
            self.draw_missing_badge(ui, full_canvas);
            self.bottom_bar(ctx, ui, full_canvas, bar);
            return;
        }
        if tv_video::is_video_path(&path) {
            if self.vid_rot.is_some() {
                self.draw_video_turning(ctx, &painter, center + pan, shown, &path);
            } else {
                self.draw_video(ctx, ui, &painter, full_canvas, center + pan, shown, &path);
            }
            self.edit_overlay(ui, full_canvas, bar);
            return;
        }
        match (main, message) {
            (Some((tex, size)), _) if edited => {
                let at = self.paint_edited(&painter, &path, tex, edit::UV_FULL, size, self.rot.value, canvas, center + pan, zoom, Color32::WHITE);
                self.ed_last = Some(at);
                if let Some((t, a)) = self.loader.veil(&path) {
                    self.paint_edited(&painter, &path, t, edit::UV_FULL, size, self.rot.value, canvas, center + pan, zoom, Color32::WHITE.gamma_multiply(a));
                }
                if crate::grid::is_gif(&path) && self.live_still.as_ref() != Some(&path) && !self.skimming() && !self.loader.is_writing(&path) {
                    self.play_gif(&path);
                }
                if self.live_still.as_ref() == Some(&path) {
                    self.draw_live_edited(ctx, &painter, &path, tex, size);
                }
            }
            (Some((tex, size)), _) => {
                paint_tex(&painter, tex, center + pan, shown.unwrap_or(size), self.rot.value, full_uv());
                // a snap's text and stickers fading in or out
                if let Some((t, a)) = self.loader.veil(&path) {
                    paint_faded(&painter, t, center + pan, shown.unwrap_or(size), self.rot.value, a);
                }
                // a GIF plays (looping) over its first frame once settled on
                if crate::grid::is_gif(&path) && self.live_still.as_ref() != Some(&path) && !self.skimming() && !self.loader.is_writing(&path) {
                    self.play_gif(&path);
                }
                if self.live_still.as_ref() == Some(&path) {
                    self.draw_live(ctx, &painter, tex, center + pan, shown.unwrap_or(size), self.rot.value);
                }
                if crate::grid::is_gif(&path) {
                    self.gif_spinner(ui, center + pan);
                }
                if self.view.scale.is_some() {
                    let pct = format!("{:.0}%", self.disp_scale.value * 100.0);
                    let a = self.chrome.value.clamp(0.0, 1.0);
                    let at = Pos2::new(canvas.right() - 14.0, bar.top() - 8.0 + (1.0 - a) * BAR_H * 0.6);
                    painter.text(at, Align2::RIGHT_BOTTOM, pct, FontId::proportional(crate::theme::TEXT_NOTE), Color32::from_gray(170).gamma_multiply(a));
                }
            }
            (None, Some(m)) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                painter.text(center - Vec2::new(0.0, 14.0), Align2::CENTER_CENTER, name, FontId::proportional(crate::theme::TEXT_SUBTITLE), Color32::from_gray(200));
                painter.text(center + Vec2::new(0.0, 14.0), Align2::CENTER_CENTER, m, FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(130));
            }
            (None, None) if edited && self.thumb_raw(&path).is_some() => {
                // (its own thumbnail: the edited one is already turned and cropped)
                let (t, ts, _) = self.thumb_raw(&path).unwrap();
                let at = self.paint_edited(&painter, &path, t, edit::UV_FULL, ts * 64.0, self.rot.value, canvas, center + pan, zoom, Color32::WHITE);
                self.ed_last = Some(at);
            }
            (None, None) => {
                // still decoding: the thumbnail at the photo's real on-screen size
                if let (Some((t, _, _)), Some(sz)) = (self.thumb(&path), shown) {
                    paint_tex(&painter, t, center + pan, sz, self.rot.value, full_uv());
                    // a GIF doesn't wait for its still: it starts playing over the thumbnail
                    if crate::grid::is_gif(&path) {
                        if self.live_still.as_ref() != Some(&path) && !self.skimming() && !self.loader.is_writing(&path) {
                            self.play_gif(&path);
                        }
                        if self.live_still.as_ref() == Some(&path) {
                            self.draw_live(ctx, &painter, t, center + pan, sz, self.rot.value);
                        }
                        self.gif_spinner(ui, center + pan);
                    }
                } else {
                    ui.put(Rect::from_center_size(center, Vec2::splat(24.0)), egui::Spinner::new().color(Color32::from_gray(120)));
                }
            }
        }
        if missing {
            // decoded before the drive went away: still shown, still flagged
            self.draw_missing_badge(ui, full_canvas);
        }

        self.edit_overlay(ui, full_canvas, bar);
    }

    /// The filmstrip, or (editing) edit mode's controls in its place; the
    /// strip comes back as editing ends.
    pub(super) fn edit_overlay(&mut self, ui: &mut egui::Ui, full_canvas: Rect, bar: Rect) {
        let ctx = ui.ctx().clone();
        let t = self.ed.t.value;
        // editing: the filmstrip drops away quickly (and comes back after)
        let k = (t * 2.2).clamp(0.0, 1.0);
        if k < 0.999 {
            let keep = self.chrome.value;
            self.chrome.value *= 1.0 - k;
            self.bottom_bar(&ctx, ui, full_canvas.translate(Vec2::new(0.0, 0.0)), bar.translate(Vec2::new(0.0, 70.0 * k * k)));
            self.chrome.value = keep;
        }
        // a Live Photo's motion / a GIF: its trim bar while editing
        let cur = self.current().cloned();
        let live_edit = cur.as_ref().is_some_and(|p| !tv_video::is_video_path(p) && self.live_still.as_ref() == Some(p) && self.edit.as_ref().is_some_and(|m| m.timed && m.path == *p));
        if live_edit && t > 0.01 {
            let p = cur.unwrap();
            self.live_controls.trim = self.edit_of(&p).trim;
            self.live_controls.trim_edit = self.edit.is_some();
            self.live_controls.fade = t.clamp(0.0, 1.0);
            self.live_controls.poke(&ctx);
            let mut crect = full_canvas;
            crect.set_bottom(full_canvas.bottom() - 92.0 * t.clamp(0.0, 1.0));
            if let Some(v) = self.live_player.as_mut() {
                let out = self.live_controls.ui(ui, v, crect);
                let dur = v.state().duration;
                self.trim_from_controls(out.trim_drag, out.trim_commit, dur);
            }
        }
        if t > 0.01 {
            let at = self.ed_last.take();
            self.edit_chrome(ui, full_canvas, at.as_ref());
            self.ed_last = at;
        }
    }

    /// GIF / Live Photo motion with the item's edit: its frame from the
    /// player's texture, turned and cropped like the still under it.
    pub(super) fn draw_live_edited(&mut self, ctx: &egui::Context, painter: &egui::Painter, path: &Path, still: TextureId, still_size: Vec2) {
        let (canvas, center, zoom) = self.ed_view;
        let Some(p) = self.live_player.as_mut() else { return };
        let st = p.state();
        let (eof, err) = (st.eof, st.error.is_some());
        let stopping = self.live_stopping;
        let showing = p.has_frame() && !eof && !err && !stopping;
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        self.live_fade = (self.live_fade + if showing { dt / 0.18 } else { -dt / 0.3 }).clamp(0.0, 1.0);
        let vs = st.video_size.map(|[w, h]| Vec2::new(w as f32, h as f32)).unwrap_or(still_size);
        // render at about the size it shows
        let px = (vs * (canvas.width() / vs.x.max(1.0)).min(canvas.height() / vs.y.max(1.0)) * zoom * ctx.pixels_per_point()).min(vs);
        p.paint_offscreen(painter, canvas, [px.x as i32, px.y as i32]);
        let frame = p.frame_texture();
        let base = if crate::grid::is_gif(path) { self.rot.value } else { 0.0 };
        if let (Some((_, uv)), Some((_, tex))) = (frame, self.live_tex) {
            let fade = self.live_fade;
            self.paint_edited(painter, path, tex, uv, vs, base, canvas, center, zoom, Color32::WHITE.gamma_multiply(fade));
            if fade < 1.0 {
                self.paint_edited(painter, path, still, edit::UV_FULL, still_size, self.rot.value, canvas, center, zoom, Color32::WHITE.gamma_multiply(1.0 - fade));
            }
        }
        if (eof || err || stopping) && self.live_fade <= 0.0 && !crate::grid::is_gif(path) && self.edit.is_none() {
            self.stop_live();
        } else {
            ctx.request_repaint();
        }
    }

    /// On-screen rotation of `p`: photos turn by the spring; videos only while
    /// being turned (mpv shows the written orientation itself).
    pub(super) fn disp_angle(&self, p: &Path) -> f32 {
        if tv_video::is_video_path(p) && self.vid_rot.is_none() {
            0.0
        } else {
            self.rot.value
        }
    }

    /// A video being turned: capture its frame, spin it with the photo spring
    /// while the new orientation is written, reload the player at the same
    /// position behind the still and swap back once it has a frame.
    pub(super) fn draw_video_turning(&mut self, ctx: &egui::Context, painter: &egui::Painter, center: Pos2, shown: Option<Vec2>, path: &Path) {
        let live = self.vid_path.as_deref() == Some(path);
        let thumb = self.thumb(path).map(|(t, _, _)| t);
        let Some(vr) = self.vid_rot.as_mut() else { return };
        if vr.tex.is_none() {
            let snap = self.video.as_mut().filter(|_| live).and_then(|v| v.take_snapshot());
            let has_frame = live && self.video.as_ref().is_some_and(|v| v.has_frame());
            if let Some(img) = snap {
                let h = ctx.load_texture("video-turn", img, egui::TextureOptions::LINEAR);
                vr.tex = Some((h.id(), Some(h)));
            } else if !has_frame || vr.waited > 4 {
                // nothing playing yet: turn the poster thumbnail instead
                match thumb {
                    Some(t) => vr.tex = Some((t, None)),
                    None if vr.waited > 30 => vr.tex = Some((TextureId::default(), None)),
                    None => {}
                }
            }
            vr.waited += 1;
            if vr.tex.is_none() {
                // keep painting the live frame: the copy is made in this paint
                if let (Some(v), Some(s), true) = (self.video.as_mut(), shown, live) {
                    v.paint(painter, Rect::from_center_size(center, s));
                }
                ctx.request_repaint();
                return;
            }
            // the still is ready: release the file, start the spin, write
            let pending = std::mem::take(&mut vr.pending);
            self.stop_video();
            self.rot.target += pending as f32 * FRAC_PI_2;
            if pending != 0 {
                self.queue_rotation(path.to_path_buf(), pending);
            }
        }
        let writing = self.loader.is_writing(path);
        let settled = (self.rot.value - self.rot.target).abs() < 0.002 && self.rot.velocity.abs() < 0.05;
        if self.video.is_none() && !writing && settled {
            // no player (libmpv missing): nothing to swap back to
            self.vid_rot = None;
            self.rot.set(0.0);
            return;
        }
        let Some(vr) = self.vid_rot.as_mut() else { return };
        if let (false, false, Some(v)) = (vr.reloading, writing, self.video.as_mut()) {
            let pos = vr.pos;
            vr.reloading = true;
            v.load_at(path, true, Some(pos));
            self.vid_path = Some(path.to_path_buf());
        }
        let Some(vr) = self.vid_rot.as_mut() else { return };
        let (tex, reloading) = (vr.tex.as_ref().map(|t| t.0), vr.reloading);
        if reloading {
            if let Some(v) = self.video.as_mut() {
                // the reloaded file must report the orientation the still
                // turned to (mpv's size and rotate arrive as separate events)
                let quarter = ((self.rot.target / FRAC_PI_2).round() as i32).rem_euclid(2) == 1;
                let want_wide = if quarter { vr.size.y > vr.size.x } else { vr.size.x > vr.size.y };
                let square = (vr.size.x - vr.size.y).abs() < 1.0;
                let oriented = v.state().video_size.is_some_and(|[w, h]| square || w == h || (w > h) == want_wide);
                let ready = v.has_frame() && oriented;
                let full = shown.map(|s| Rect::from_center_size(center, bbox(s, self.rot.value)));
                if ready && settled {
                    vr.swap += 1;
                    if let Some(r) = full {
                        // full size under the still: its frame is rendered before the still goes
                        v.paint(painter, r);
                    }
                    if vr.swap >= 2 {
                        // the player shows the new orientation at exactly the size the
                        // still ended at (loaded paused so the position is exact)
                        if !vr.paused {
                            v.play();
                        }
                        self.vid_rot = None;
                        self.rot.set(0.0);
                        ctx.request_repaint();
                        // never paint the still again: its angle was just reset
                        return;
                    }
                } else {
                    vr.swap = 0;
                    // decode behind the still (a 1 px target, re-rendered full size on the swap)
                    v.paint(painter, Rect::from_center_size(center, Vec2::splat(1.0)));
                }
            }
        }
        if let (Some(t), Some(s)) = (tex, shown) {
            if t != TextureId::default() {
                paint_tex(painter, t, center, s, self.rot.value, full_uv());
            }
        }
        ctx.request_repaint();
    }

    /// Live Photo pairs from the library list; opened from Explorer, the
    /// folder's motion halves leave the filmstrip (their still plays them).
    pub(super) fn sync_motion(&mut self) {
        // the library list arrives even if the Gallery was never shown
        // (opened straight into a photo from Explorer)
        self.gallery.pump();
        let items = self.gallery.items.clone();
        let src = std::sync::Arc::as_ptr(&items) as *const () as usize;
        if src == self.motion_src || items.is_empty() {
            return;
        }
        self.motion_src = src;
        self.motion = items.iter().filter_map(|m| Some((m.path.clone(), m.motion.clone()?))).collect();
        if !matches!(self.source, Source::Folder) || self.files.is_empty() {
            return;
        }
        let halves: std::collections::HashSet<&PathBuf> = self.motion.values().collect();
        let cur = self.current().cloned();
        if !self.files.iter().any(|f| halves.contains(f) && Some(f) != cur.as_ref()) {
            return;
        }
        let keep: Vec<PathBuf> = self.files.iter().filter(|f| !halves.contains(f) || Some(*f) == cur.as_ref()).cloned().collect();
        self.idx = cur.and_then(|c| keep.iter().position(|f| *f == c)).unwrap_or(0);
        self.files = keep;
        self.strip.set(self.idx as f32);
        self.info_asked = None;
    }

    /// Press and hold on the photo: after `HOLD_PLAY` a Live Photo plays,
    /// and moving from there lifts a small copy off under the pointer: the
    /// file is dragged out of the app (dropped as a copy anywhere that takes
    /// files). Moving before then makes it an ordinary drag.
    pub(super) fn hold(&mut self, ctx: &egui::Context, resp: &egui::Response) {
        let busy = self.touches.len() >= 2 || self.info_live.is_some() || self.swipe_live.is_some() || self.slide_live.is_some();
        let pos = ctx.pointer_latest_pos();
        if !resp.is_pointer_button_down_on() || busy {
            self.hold = None;
            return;
        }
        let Some(pos) = pos else { return };
        let Some(path) = self.current().cloned() else { return };
        if self.hold.is_none() {
            if !ctx.input(|i| i.pointer.any_pressed()) {
                return; // this press already stopped being a hold
            }
            self.hold_used = false;
            self.hold = Some(Hold { at: Instant::now(), origin: pos, path: path.clone(), played: false, rx: None, ghost: None, lift: None, handoff: false, files: None, out: None, told: false });
        }
        let Some(h) = self.hold.as_mut() else { return };
        let moved = pos.distance(h.origin) > 8.0;
        if h.path != path || (!h.played && moved) {
            self.hold = None;
            return;
        }
        ctx.request_repaint();
        let el = h.at.elapsed().as_secs_f32();
        let video = tv_video::is_video_path(&path);
        if !h.played && el >= tune::HOLD_PLAY {
            h.played = true;
            // the picture for the drag, made while the hold goes on
            let long = (tune::LIFT_SIZE * ctx.pixels_per_point()).round() as u32;
            // (a drag takes a snap's text and stickers along, unless Alt is held)
            let alt = ctx.input(|i| i.modifiers.alt);
            if !video || (self.loader.plain(&path) && !alt) {
                let (tx, rx) = channel();
                let (p, c, e) = (path.clone(), ctx.clone(), self.edits.get(&path));
                std::thread::spawn(move || {
                    // as it looks: an edited one turned and cropped
                    let g = if video {
                        export::ghost_of(&p, &e, long)
                    } else {
                        let img = if alt { loader::decode_dynamic(&p) } else { loader::decode_shown(&p) };
                        img.ok().map(|i| {
                            let i = i.into_rgba8();
                            let i = if e.shapes() { super::dup::bake(&i, &e) } else { i };
                            crate::share::ghost(&i, long)
                        })
                    };
                    let _ = tx.send(g);
                    c.request_repaint();
                });
                h.rx = Some(rx);
            } else if self.vid_path.as_ref() == Some(&path) {
                if let Some(v) = self.video.as_mut() {
                    v.request_snapshot();
                }
            }
            self.hold_used = true;
            if video && self.vid_path.as_ref() == Some(&path) {
                self.begin_fast(false);
            }
            if self.motion.contains_key(&path) && self.live_still.as_ref() != Some(&path) {
                self.play_live();
            }
        }
        let Some(h) = self.hold.as_mut() else { return };
        // held still: just the Live Photo; moved once held: it lifts off and drags
        if h.played && h.lift.is_none() && moved {
            h.lift = Some(Instant::now());
            // what goes out: a copy as it looks (edits baked in) without
            // the file's details (place, time, camera, faces), made now
            let e = self.edits.get(&path);
            let item = export::dragged(&path, self.motion.get(&path), e, ctx.input(|i| i.modifiers.alt));
            h.files = Some(export::exports(self.data_dir.clone(), vec![item], ctx.clone()));
        }
        let Some(h) = self.hold.as_mut() else { return };
        if let Some(o) = h.files.as_ref().and_then(|rx| rx.try_recv().ok()) {
            h.out = Some(o);
            h.files = None;
        }
        // (a video's copy takes some seconds: it can't be dropped before that)
        if !h.told && h.files.is_some() && h.lift.is_some_and(|l| l.elapsed().as_secs_f32() > 0.6) {
            h.told = true;
            self.toast(MAKING);
        }
        let Some(h) = self.hold.as_mut() else { return };
        if h.lift.is_some()
            && h.ghost.is_none() {
                if let Some(rx) = &h.rx {
                    if let Ok(g) = rx.try_recv() {
                        h.ghost = Some(g);
                    }
                } else if video {
                    let long = (tune::LIFT_SIZE * ctx.pixels_per_point()).round() as u32;
                    let snap = self.video.as_mut().filter(|_| self.vid_path.as_ref() == Some(&path)).and_then(|v| v.take_snapshot());
                    if let Some(s) = snap {
                        let rgba = image::RgbaImage::from_raw(s.resolution()[0] as u32, s.resolution()[1] as u32, s.as_raw().to_vec());
                        h.ghost = Some(rgba.map(|i| crate::share::ghost(&i, long)));
                    }
                }
                // never wait long for the picture
                if h.ghost.is_none() && h.lift.is_some_and(|l| l.elapsed().as_secs_f32() > tune::LIFT_T + 0.5) {
                    h.ghost = Some(None);
                }
            }
        let Some(h) = self.hold.as_mut() else { return };
        if h.ghost.is_some() && h.out.is_some() && h.lift.is_some_and(|l| l.elapsed().as_secs_f32() >= tune::LIFT_T) && !h.handoff {
            // one frame without the in-app copy first: the system's drag
            // picture takes over from it (the app doesn't redraw during the drag)
            h.handoff = true;
            return;
        }
        if h.handoff {
            let h = self.hold.take().unwrap();
            let img = h.ghost.flatten();
            let (files, failed, kept) = h.out.unwrap_or_else(|| (vec![h.path.clone()], 0, 1));
            if failed > 0 {
                self.toast("Couldn't include its edits or stickers");
            } else if kept > 0 {
                self.toast("Couldn't remove its details");
            }
            // the system runs the drag from here until the drop
            let r = crate::share::drag_out(self.hwnd, &files, img.as_ref());
            self.release_after_drag = true;
            self.touches.clear();
            self.touch_last = None;
            if let Err(e) = r {
                self.toast(format!("Couldn't drag: {e}"));
            }
        }
    }

    /// Cells a grid lifted off: they fly into a stack under the pointer
    /// (each a little offset and turned, so several read as a pile), then
    /// the system drag takes the files out of the app.
    /// The grid on top (a page's, or the Gallery's), if a grid shows.
    pub(super) fn key_grid(&mut self) -> Option<&mut MediaGrid> {
        match self.top_page() {
            Some(i) => Some(&mut self.pages[i].grid),
            None if self.mode == Mode::Library && self.tab == Tab::Gallery => Some(&mut self.gallery.grid),
            None => None,
        }
    }

    /// The grid on top that is in selection mode, if any.
    pub(super) fn sel_grid(&mut self) -> Option<&mut MediaGrid> {
        let g = match self.top_page() {
            Some(i) => &mut self.pages[i].grid,
            None if self.mode == Mode::Library && self.tab == Tab::Gallery => &mut self.gallery.grid,
            None => return None,
        };
        g.selecting.then_some(g)
    }

    /// Delete / rotate asked by a grid's selection.
    pub(super) fn pump_selection(&mut self) {
        let accent = self.accent;
        self.gallery.grid.accent = accent;
        // (from the Trash or the Locked Folder, a delete is for good)
        let mut reqs = Vec::new();
        reqs.extend(self.gallery.grid.sel_req.take().map(|r| (r, false)));
        for p in self.pages.iter_mut() {
            p.grid.accent = accent;
            let hard = matches!(p.kind, pages::PageKind::Trash | pages::PageKind::Locked);
            reqs.extend(p.grid.sel_req.take().map(|r| (r, hard)));
        }
        for (r, hard) in reqs {
            match r {
                SelAction::Delete(items) => self.ask_delete(items, hard),
                SelAction::Rotate(items) => self.rotate_items(items),
            }
        }
        let done = self.sel_del_rx.as_ref().and_then(|(rx, step)| rx.try_recv().ok().map(|r| (r, *step)));
        if let Some(((gone, snap, n, failed), step)) = done {
            self.sel_del_rx = None;
            // pages hold their own lists: drop what went (the gallery reloads)
            let went: std::collections::HashSet<PathBuf> = gone.iter().cloned().collect();
            let ids = std::mem::take(&mut self.sel_vanished);
            for p in self.pages.iter_mut() {
                let keep: Vec<tv_people::MediaRef> = p.base.iter().filter(|m| !(ids.contains(&m.id) && went.contains(&m.path))).cloned().collect();
                if keep.len() != p.base.len() {
                    p.base = keep.into();
                    let all: Vec<tv_people::MediaRef> = p.grid.all_items().iter().filter(|m| !(ids.contains(&m.id) && went.contains(&m.path))).cloned().collect();
                    p.grid.set_items(all.into());
                }
            }
            self.gallery.grid.exit_selection();
            for p in self.pages.iter_mut() {
                p.grid.exit_selection();
            }
            let _ = self.lib_tx.send(());
            let k = |n: usize| tv_people::thousands(n as u32);
            let msg = if failed > 0 {
                format!("Moved {} to the Recycle Bin, {} couldn't be", k(n), k(failed))
            } else if n == 1 {
                "Moved 1 item to the Recycle Bin".to_string()
            } else {
                format!("Moved {} items to the Recycle Bin", k(n))
            };
            if gone.is_empty() {
                self.history.drop_step(step);
                self.toast(msg);
            } else {
                self.toast_filled(step, msg, Undo::DeleteMany { gone, snap, n });
            }
        }
    }

    /// A selection's Rotate: a quarter turn right each, kept as an edit like
    /// the viewer's R (the files are never rewritten; Revert takes it off).
    pub(super) fn rotate_items(&mut self, items: Vec<tv_people::MediaRef>) {
        let (items, away): (Vec<_>, Vec<_>) = items.into_iter().partition(|m| std::fs::metadata(&m.path).is_ok());
        if items.is_empty() {
            self.toast("Drive not detected");
            return;
        }
        // they turn in their cells until their turned thumbnails are in
        self.gallery.grid.spin(&items, 1, &self.cache);
        for p in self.pages.iter_mut() {
            p.grid.spin(&items, 1, &self.cache);
        }
        let mut edits = Vec::new();
        for m in &items {
            let before = self.edits.get(&m.path);
            let after = edit::turned(before, true);
            self.store_edit(&m.path, after);
            edits.push((m.path.clone(), before, after));
        }
        let k = |n: usize| tv_people::thousands(n as u32);
        let n = items.len();
        let mut msg = if n == 1 { "Rotated 1 item".to_string() } else { format!("Rotated {} items", k(n)) };
        if !away.is_empty() {
            msg += &format!(" (drive not detected for {})", k(away.len()));
        }
        self.toast_undo(msg, Undo::RotateMany { edits });
    }

    /// Asks before a selection goes to the Recycle Bin.
    pub(super) fn sel_delete_dialog(&mut self, ui: &mut egui::Ui, full: Rect) {
        let hard = self.sel_delete_hard;
        let ask = self.sel_delete.as_ref().map(|items| {
            let what = tv_people::items(items.len() as u32);
            crate::confirm::Ask {
                title: if hard { format!("Move {what} to the Recycle Bin?") } else { format!("Move {what} to Trash?") },
                lines: if hard { vec![("Their Takeout .json files go with them if nothing else uses them.".into(), crate::confirm::Line::Note)] } else { Vec::new() },
                cancel: "Cancel",
                go: "Delete",
                danger: true,
                keys: true,
            }
        });
        match self.sel_del_card.show(ui, full, ask, self.accent) {
            Some(crate::confirm::Answer::Go) if !hard => {
                if let Some(items) = self.sel_delete.take() {
                    let ids = items.iter().map(|m| m.id).collect();
                    self.bin(ids, items, true, None);
                }
            }
            Some(crate::confirm::Answer::Go) => {
                if let Some(items) = self.sel_delete.take() {
                    // they shrink away now; the rest close up once they're gone
                    let ids: Vec<i64> = items.iter().map(|m| m.id).collect();
                    self.gallery.grid.vanish(&ids);
                    for p in self.pages.iter_mut() {
                        p.grid.vanish(&ids);
                    }
                    self.sel_vanished = ids;
                    self.delete_items(items);
                }
            }
            Some(_) => self.sel_delete = None,
            None => {}
        }
    }

    /// Off the UI thread: the files (with their own .json and a Live
    /// Photo's video) to the Recycle Bin, their rows out of the library,
    /// both kept for Undo.
    pub(super) fn delete_items(&mut self, items: Vec<tv_people::MediaRef>) {
        let (tx, rx) = channel();
        let (db, c) = (self.data_dir.join("library.db"), self.ctx.clone());
        std::thread::spawn(move || {
            let conn = tv_core::db::open(&db).ok();
            let (mut gone, mut snap, mut n, mut failed) = (Vec::new(), Vec::new(), 0, 0);
            for chunk in items.chunks(100) {
                let mut files: Vec<PathBuf> = Vec::new();
                for m in chunk {
                    for f in std::iter::once(&m.path).chain(m.motion.as_ref()) {
                        if let Some(cn) = &conn {
                            snap.extend(tv_core::db::snapshot(cn, f).ok().flatten());
                        }
                        if f.exists() {
                            files.extend(tv_core::files::companions(f));
                            files.push(f.clone());
                        }
                    }
                }
                if trash::delete_all(&files).is_ok() {
                    gone.extend(files);
                    n += chunk.len();
                } else {
                    for m in chunk {
                        let mut ok = true;
                        for f in std::iter::once(&m.path).chain(m.motion.as_ref()) {
                            match ops::delete(f) {
                                Ok(g) => gone.extend(g),
                                Err(_) => ok = false,
                            }
                        }
                        if ok { n += 1 } else { failed += 1 }
                    }
                }
                if let Some(cn) = &conn {
                    for m in chunk {
                        for f in std::iter::once(&m.path).chain(m.motion.as_ref()) {
                            let _ = tv_core::db::sync_file(cn, f);
                        }
                    }
                }
            }
            let _ = tx.send((gone, snap, n, failed));
            c.request_repaint();
        });
        // (one already running is given up on: its step would wait for ever)
        if let Some((_, old)) = self.sel_del_rx.take() {
            self.history.drop_step(old);
        }
        self.sel_del_rx = Some((rx, self.history.reserve()));
    }

    /// The layout size changes when the full image replaces the thumbnail:
    /// keep the on-screen size, zoomed or not (only the scale is relative),
    /// also mid-pinch: the zoom carries through thumbnail -> photo / video.
    /// True if it changed while at fit (the view snaps to the new fit).
    fn carry_zoom(&mut self, path: &Path, size: Vec2) -> bool {
        let mut resized = false;
        let same = self.last_size_path.as_deref() == Some(path);
        if self.last_size != size && self.last_size != Vec2::ZERO && same {
            if let Some(s) = self.view.scale.as_mut() {
                let k = self.last_size.x.max(self.last_size.y) / size.x.max(size.y).max(1.0);
                *s *= k;
                self.disp_scale.value *= k;
                self.disp_scale.target *= k;
            } else {
                resized = true;
            }
        }
        self.last_size = size;
        if !same {
            self.last_size_path = Some(path.to_path_buf());
        }
        resized
    }

    pub(super) fn grid_lift(&mut self, ctx: &egui::Context) {
        let mut req = self.gallery.grid.lift_req.take();
        for p in self.pages.iter_mut() {
            if let Some(r) = p.grid.lift_req.take() {
                req = Some(r);
            }
        }
        if let (Some(items), None) = (req, self.grid_lift.as_ref()) {
            if !items.is_empty() {
                let (tx, rx) = channel();
                let long = (tune::LIFT_SIZE * ctx.pixels_per_point()).round() as u32;
                let (first, c) = (items[0].0.path.clone(), ctx.clone());
                let e = self.edits.get(&first);
                std::thread::spawn(move || {
                    let _ = tx.send(export::ghost_of(&first, &e, long));
                    c.request_repaint();
                });
                // what goes out: edited ones as their edited copies (made now)
                let alt = ctx.input(|i| i.modifiers.alt);
                let list = items.iter().map(|(m, _)| export::dragged(&m.path, m.motion.as_ref(), self.edits.get(&m.path), alt)).collect();
                let files = export::exports(self.data_dir.clone(), list, ctx.clone());
                let mut items: Vec<LiftItem> = items.into_iter().map(|(m, r)| LiftItem { id: m.id, path: m.path.clone(), motion: m.motion.clone(), thumb: m.thumb.clone(), from: r, home: r }).collect();
                // out of a look: the look itself shrinks into the carried
                // copy (no way back into its cell first), and its cell
                // fades in dimmed like the others
                let mut from_look = None;
                if let Some(pk) = self.peek.take() {
                    if items[0].id == pk.item_id() {
                        items[0].from = Some(pk.rect);
                        from_look = Some(pk.item_id());
                    }
                }
                self.gallery.grid.hide_cell = None;
                for p in self.pages.iter_mut() {
                    p.grid.hide_cell = None;
                }
                self.lift_from_look = from_look;
                self.grid_lift = Some(GridLift {
                    items,
                    start: Instant::now(),
                    rx,
                    ghost: None,
                    handoff: false,
                    back: None,
                    files,
                    alt,
                    told: false,
                    out: None,
                });
            }
        }
        let ids: Vec<i64> = self.grid_lift.as_ref().map(|l| l.items.iter().map(|i| i.id).collect()).unwrap_or_default();
        // the look's cell fading in dimmed; all of them going dark quickly
        // once let go, for the copies to land in
        let fade_in = self.grid_lift.as_ref().and_then(|l| Some((self.lift_from_look?, (l.start.elapsed().as_secs_f32() / 0.18).min(1.0))));
        let dark = self.grid_lift.as_ref().and_then(|l| l.back).map_or(0.0, |(t0, _)| (t0.elapsed().as_secs_f32() / 0.08).min(1.0));
        self.gallery.grid.lifted.clone_from(&ids);
        self.gallery.grid.lift_in = fade_in;
        self.gallery.grid.lift_dark = dark;
        for p in self.pages.iter_mut() {
            p.grid.lifted.clone_from(&ids);
            p.grid.lift_in = fade_in;
            p.grid.lift_dark = dark;
        }
        let Some(l) = self.grid_lift.as_mut() else { return };
        // let go inside the window: nothing dropped, the stack flies home
        if !ctx.input(|i| i.pointer.primary_down()) && !l.handoff && l.back.is_none() {
            let at = ctx.pointer_latest_pos().unwrap_or(Pos2::ZERO);
            l.back = Some((Instant::now(), at));
            for i in l.items.iter_mut() {
                i.from = i.home;
            }
        }
        if let Some((t0, _)) = l.back {
            if t0.elapsed().as_secs_f32() >= 0.28 {
                self.grid_lift = None;
                ctx.request_repaint();
                return;
            }
        }
        // (a video's copy takes some seconds: it can't be dropped before that)
        let wait = !l.told && l.out.is_none() && l.back.is_none() && l.start.elapsed().as_secs_f32() > 0.6 && !ctx.pointer_latest_pos().is_some_and(|p| ctx.content_rect().shrink(2.0).contains(p));
        if wait {
            l.told = true;
            self.toast(MAKING);
        }
        let Some(l) = self.grid_lift.as_mut() else { return };
        // Alt pressed or let go on the way out: the other files instead
        let alt = ctx.input(|i| i.modifiers.alt);
        if alt != l.alt && !l.handoff && l.back.is_none() {
            l.alt = alt;
            let list = l.items.iter().map(|i| export::dragged(&i.path, i.motion.as_ref(), self.edits.get(&i.path), alt)).collect();
            l.files = export::exports(self.data_dir.clone(), list, ctx.clone());
            l.out = None;
        }
        if l.out.is_none() {
            if let Ok(o) = l.files.try_recv() {
                l.out = Some(o);
            }
        }
        if l.ghost.is_none() {
            if let Ok(g) = l.rx.try_recv() {
                l.ghost = Some(g);
            } else if l.start.elapsed().as_secs_f32() > tune::LIFT_T + 0.5 {
                l.ghost = Some(None); // never wait long for the picture
            }
        }
        let k = (l.start.elapsed().as_secs_f32() / tune::LIFT_T).clamp(0.0, 1.0);
        if l.handoff {
            let (paths, failed, kept) = l.out.clone().unwrap_or_else(|| (l.items.iter().map(|i| i.path.clone()).collect(), 0, l.items.len()));
            let img = l.ghost.take().flatten();
            if failed > 0 {
                self.toast(format!("Couldn't include the edits or stickers of {}", tv_people::items(failed as u32)));
            } else if kept > 0 {
                self.toast(format!("Couldn't remove the details of {}", tv_people::items(kept as u32)));
            }
            // the system runs the drag from here until the drop
            let r = crate::share::drag_out(self.hwnd, &paths, img.as_ref());
            self.release_after_drag = true;
            self.touches.clear();
            self.touch_last = None;
            match r {
                // dropped nowhere: the stack comes back from the cursor to its cells
                Ok(false) => {
                    let ppp = ctx.pixels_per_point();
                    let at = crate::share::cursor_in(self.hwnd).map(|(x, y)| Pos2::new(x / ppp, y / ppp)).or(ctx.pointer_latest_pos()).unwrap_or(Pos2::ZERO);
                    if let Some(l) = self.grid_lift.as_mut() {
                        l.handoff = false;
                        l.ghost = Some(None);
                        l.back = Some((Instant::now(), at));
                        for i in l.items.iter_mut() {
                            i.from = i.home;
                        }
                    }
                    ctx.request_repaint();
                }
                Ok(true) => self.grid_lift = None,
                Err(e) => {
                    self.grid_lift = None;
                    self.toast(format!("Couldn't drag: {e}"));
                }
            }
            return;
        }
        // the app carries the stack itself while the pointer is in the
        // window; once it leaves, the system's drag takes over (one frame
        // without the in-app copies, then its picture)
        let inside = ctx.pointer_latest_pos().is_some_and(|p| ctx.content_rect().shrink(2.0).contains(p));
        if k >= 1.0 && l.ghost.is_some() && l.out.is_some() && !inside && l.back.is_none() {
            l.handoff = true;
            ctx.request_repaint();
            return;
        }
        let Some(ptr) = l.back.map(|b| b.1).or(ctx.pointer_latest_pos()) else { return };
        let mut e = 1.0 - (1.0 - k).powi(3);
        if let Some((t0, _)) = l.back {
            // home again: the lift played backwards
            let f = (t0.elapsed().as_secs_f32() / 0.28).clamp(0.0, 1.0);
            e *= 1.0 - f * f * (3.0 - 2.0 * f);
        }
        let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("grid-lift")));
        let n = l.items.len();
        let items: Vec<(usize, Rect, ThumbKey)> = l.items.iter().enumerate().filter_map(|(j, i)| Some((j, i.from?, i.thumb.clone()))).take(60).collect();
        // the first item ends on top; past the 4th they fly in and fade
        // away, so what's carried is a stack of the last four picked
        for (j, from, key) in items.into_iter().rev() {
            let Thumb::Ready { id, size, .. } = self.cache.get(&key) else { continue };
            let to = size * (tune::LIFT_SIZE / size.x.max(size.y).max(1.0));
            let sz = from.size() + (to - from.size()) * e;
            let slot = j.min(3);
            let fade = if j >= 4 { (1.0 - e * 1.15).max(0.0) } else { 1.0 };
            if fade <= 0.0 {
                continue;
            }
            let off = Vec2::new(slot as f32 * 4.0, slot as f32 * 3.0) * e;
            let ang = if slot == 0 { 0.0 } else { (if slot % 2 == 1 { 0.06 } else { -0.05 }) * e };
            let c = from.center() + (ptr - from.center()) * e + off;
            // the cell's crop opens out to the whole picture as it lifts
            let cover = tv_thumbs::cover_uv(size, from.size(), 0.4);
            let uv = Rect::from_min_max(cover.min + (Pos2::ZERO - cover.min) * e, cover.max + (Pos2::new(1.0, 1.0) - cover.max) * e);
            p.rect_filled(Rect::from_center_size(c + Vec2::new(0.0, 4.0), bbox(sz, ang)).expand(2.0), 10.0 * e, Color32::from_black_alpha((90.0 * e * fade) as u8));
            // from a cell's corners to the ones it has outside the window
            let radius = 6.0 + (tune::LIFT_SIZE * tune::LIFT_ROUND - 6.0) * e;
            paint_rounded(&p, id, c, sz, ang, uv, radius, Color32::WHITE.gamma_multiply(fade));
        }
        if n > 1 {
            // how many, on the stack's corner (let go: it fades where it is)
            let (c, a) = match l.back {
                Some((t0, _)) => (ptr + Vec2::new(tune::LIFT_SIZE * 0.45, -tune::LIFT_SIZE * 0.45), 1.0 - (t0.elapsed().as_secs_f32() / 0.1).min(1.0)),
                None => (ptr + Vec2::new(tune::LIFT_SIZE * 0.45, -tune::LIFT_SIZE * 0.45) * e, 1.0),
            };
            if a > 0.0 {
                p.circle_filled(c, 12.0, self.accent.gamma_multiply(a));
                p.text(c, Align2::CENTER_CENTER, n.to_string(), FontId::new(crate::theme::TEXT_NOTE, FontFamily::Name("bold".into())), Color32::BLACK.gamma_multiply(a));
            }
        }
        ctx.request_repaint();
    }

    /// Space or a press held on a video: 2x until let go.
    pub(super) fn begin_fast(&mut self, key: bool) {
        let (Some(path), Some(v)) = (self.vid_path.clone(), self.video.as_mut()) else { return };
        if self.fast.is_some() {
            return;
        }
        let was_paused = v.state().paused;
        v.set_property("speed", "2");
        v.play();
        self.fast = Some(Fast { key, was_paused, path });
    }

    pub(super) fn end_fast(&mut self) {
        let Some(f) = self.fast.take() else { return };
        if let Some(v) = self.video.as_mut() {
            v.set_property("speed", "1");
            if f.was_paused && self.vid_path.as_ref() == Some(&f.path) {
                v.pause();
            }
        }
    }

    /// Ends a press-held 2x once the press is over (or became a drag), and
    /// one for a video no longer shown.
    pub(super) fn check_fast(&mut self, ctx: &egui::Context) {
        let Some(f) = &self.fast else { return };
        let gone = self.vid_path.as_ref() != Some(&f.path) || self.mode != Mode::Viewer;
        let over = !f.key && (!ctx.input(|i| i.pointer.primary_down()) || self.hold.as_ref().is_none_or(|h| h.lift.is_some()));
        if gone || over {
            self.end_fast();
        }
    }

    /// The copy lifting off the photo towards the pointer.
    pub(super) fn draw_lift(&mut self, ctx: &egui::Context) {
        let Some(h) = self.hold.as_ref() else { return };
        let Some(l) = h.lift.filter(|_| !h.handoff) else { return };
        let (Some(rect), Some(sz), Some(ptr)) = (self.last_shown, self.last_shown_sz, ctx.pointer_latest_pos()) else { return };
        let path = h.path.clone();
        let photo = !tv_video::is_video_path(&path);
        let bare = self.loader.bare(&path).map(|t| t.0);
        let tex = match self.loader.get(&path) {
            Some(Slot::Ready(t, _)) if photo => Some(t.id()),
            _ => bare.or_else(|| self.thumb(&path).map(|t| t.0)),
        };
        let Some(tex) = tex else { return };
        // a snap's text and stickers come (or go, with Alt) as it lifts, if
        // what is dragged out has them and the viewer doesn't show them
        let turn_to = if self.loader.plain(&path) != ctx.input(|i| i.modifiers.alt) {
            if photo { self.loader.other(&path) } else { bare.and_then(|_| self.thumb(&path)).map(|t| t.0) }
        } else {
            None
        };
        let k = (l.elapsed().as_secs_f32() / tune::LIFT_T).clamp(0.0, 1.0);
        let e = 1.0 - (1.0 - k).powi(3);
        let to = sz * (tune::LIFT_SIZE / sz.x.max(sz.y).max(1.0));
        let size = sz + (to - sz) * e;
        let c = rect.center() + (ptr - rect.center()) * e;
        let ang = if tv_video::is_video_path(&path) { 0.0 } else { self.rot.value };
        let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("lift")));
        p.rect_filled(Rect::from_center_size(c + Vec2::new(0.0, 4.0), bbox(size, ang)).expand(2.0), 10.0 * e, Color32::from_black_alpha((90.0 * e) as u8));
        let radius = tune::LIFT_SIZE * tune::LIFT_ROUND * e;
        paint_rounded(&p, tex, c, size, ang, full_uv(), radius, Color32::WHITE);
        if let Some(t) = turn_to {
            paint_rounded(&p, t, c, size, ang, full_uv(), radius, Color32::WHITE.gamma_multiply(e));
        }
        ctx.request_repaint();
    }

    /// Before each frame: lift touch contacts whose end never arrived (a lost
    /// finger-up otherwise leaves egui and the gestures thinking a second
    /// finger is held for good): a finger down reports every input frame,
    /// so one silent for half a second while another moves is gone. Also the
    /// button release the system drag loop swallowed.
    pub(super) fn fix_touches(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let log = std::env::var_os("TV_TOUCH_LOG");
        let mut lines = String::new();
        for e in &raw.events {
            if let egui::Event::Touch { device_id, id, phase, pos, .. } = e {
                if log.is_some() {
                    lines += &format!("{:?} {} {:?} {:.0},{:.0}\n", Instant::now(), id.0, phase, pos.x, pos.y);
                }
                match phase {
                    egui::TouchPhase::Start | egui::TouchPhase::Move => {
                        self.raw_touches.insert(id.0, (*device_id, *pos, Instant::now()));
                    }
                    _ => {
                        self.raw_touches.remove(&id.0);
                    }
                }
            }
        }
        let fresh = self.raw_touches.values().any(|t| t.2.elapsed() < Duration::from_millis(100));
        let gone: Vec<(u64, egui::TouchDeviceId, Pos2)> = if fresh {
            self.raw_touches.iter().filter(|(_, t)| t.2.elapsed() > Duration::from_millis(500)).map(|(id, (d, p, _))| (*id, *d, *p)).collect()
        } else {
            Vec::new()
        };
        for (id, device_id, pos) in gone {
            if log.is_some() {
                lines += &format!("{:?} {id} lost: lifted\n", Instant::now());
            }
            self.raw_touches.remove(&id);
            raw.events.push(egui::Event::Touch { device_id, id: egui::TouchId(id), phase: egui::TouchPhase::Cancel, pos, force: None });
        }
        if std::mem::take(&mut self.release_after_drag) {
            let (down, pos) = ctx.input(|i| (i.pointer.primary_down(), i.pointer.latest_pos()));
            if down {
                if let Some(pos) = pos {
                    raw.events.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() });
                }
                raw.events.push(egui::Event::PointerGone);
            }
        }
        if let (Some(f), false) = (log, lines.is_empty()) {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
                let _ = f.write_all(lines.as_bytes());
            }
        }
    }

    /// Play the current Live Photo's motion once over the still.
    pub(super) fn play_live(&mut self) {
        let Some(still) = self.current().cloned() else { return };
        let Some(m) = self.motion.get(&still).cloned() else { return };
        if self.live_player.is_none() {
            match crate::app::new_player(&self.ctx) {
                Ok(p) => self.live_player = Some(p),
                Err(e) => {
                    self.toast(format!("Can't play: {e}"));
                    return;
                }
            }
        }
        let from = self.edit_of(&still).trim.map(|t| t.0);
        if let Some(p) = self.live_player.as_mut() {
            p.set_muted(false);
            p.set_loop(false);
            p.load_at(&m, false, from);
        }
        self.live_still = Some(still);
        self.live_fade = 0.0;
        self.live_stopping = false;
    }

    /// The badge's tap (and Space's): plays the motion once; while playing,
    /// fades back to the still.
    pub(super) fn tap_live(&mut self) {
        let cur = self.current().cloned();
        if self.live_still.is_some() && self.live_still == cur && !self.live_stopping {
            self.live_stopping = true;
        } else {
            self.play_live();
        }
    }

    /// Play a GIF over its still, looping (the Live Photo player; muted).
    pub(super) fn play_gif(&mut self, path: &Path) {
        if self.live_player.is_none() {
            match crate::app::new_player(&self.ctx) {
                Ok(p) => self.live_player = Some(p),
                Err(_) => return,
            }
        }
        let from = self.edit_of(path).trim.map(|t| t.0);
        if let Some(p) = self.live_player.as_mut() {
            p.set_muted(true);
            p.set_loop(true);
            p.load_at(path, false, from);
        }
        self.live_still = Some(path.to_path_buf());
        self.live_fade = 0.0;
        self.live_stopping = false;
    }

    pub(super) fn stop_live(&mut self) {
        if let Some(p) = self.live_player.as_mut() {
            p.stop();
        }
        self.live_still = None;
        self.live_fade = 0.0;
        self.live_stopping = false;
    }

    /// The motion over the still at `rect` (fades in on its first frame, back
    /// out to the still at the end).
    pub(super) fn draw_live(&mut self, ctx: &egui::Context, painter: &egui::Painter, tex: TextureId, center: Pos2, size: Vec2, angle: f32) {
        let Some(p) = self.live_player.as_mut() else { return };
        let st = p.state();
        let (eof, err) = (st.eof, st.error.is_some());
        let stopping = self.live_stopping;
        let showing = p.has_frame() && !eof && !err && !stopping;
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        self.live_fade = (self.live_fade + if showing { dt / 0.18 } else { -dt / 0.3 }).clamp(0.0, 1.0);
        let rect = p.fit_rect(Rect::from_center_size(center, bbox(size, angle)));
        p.paint(painter, rect);
        // the still on top, fading out over the video (and back in at the end)
        let mut mesh = Mesh::with_texture(tex);
        mesh.add_rect_with_uv(Rect::from_center_size(center, size), full_uv(), Color32::WHITE.gamma_multiply(1.0 - self.live_fade));
        if angle.abs() > 1e-5 {
            mesh.rotate(Rot2::from_angle(angle), center);
        }
        painter.add(Shape::mesh(mesh));
        if (eof || err || stopping) && self.live_fade <= 0.0 {
            self.stop_live();
        } else {
            ctx.request_repaint();
        }
    }

    /// A GIF opened but not playing yet: a spinner over it (only once it has
    /// taken a moment, so a quick one never shows it).
    pub(super) fn gif_spinner(&mut self, ui: &mut egui::Ui, c: Pos2) {
        if self.hero.is_some() {
            return;
        }
        let playing = self.live_player.as_ref().is_some_and(|p| p.has_frame()) && self.live_fade > 0.5;
        let id = egui::Id::unique("gif-wait");
        let now = ui.input(|i| i.time);
        let since = ui.ctx().data_mut(|d| {
            let v: &mut (Option<PathBuf>, f64) = d.get_temp_mut_or_default(id);
            if v.0.as_ref() != self.current() {
                *v = (self.current().cloned(), now);
            }
            v.1
        });
        if playing || now - since < 0.25 {
            if !playing {
                ui.ctx().request_repaint_after(Duration::from_millis(60));
            }
            return;
        }
        ui.put(Rect::from_center_size(c, Vec2::splat(28.0)), egui::Spinner::new().size(28.0).color(Color32::from_gray(225)));
    }

    pub(super) fn stop_video(&mut self) {
        if let Some(p) = self.video.as_mut() {
            p.stop();
        }
        self.vid_path = None;
        self.vid_chrome = 1.0;
    }

    /// The player only plays the current viewer item; anything else stops it.
    pub(super) fn sync_video(&mut self) {
        let keep = self.mode == Mode::Viewer && self.vid_path.is_some() && self.current() == self.vid_path.as_ref();
        if self.vid_path.is_some() && !keep {
            self.stop_video();
        }
    }

    /// Current item is a video: mpv frame (thumbnail until the first frame
    /// arrives, so there is never a black flash), playback controls above
    /// the filmstrip.
    /// Layout size of `p` and its fit scale on `canvas`.
    pub(super) fn layout(&mut self, p: &Path, canvas: Rect) -> Option<(Vec2, f32)> {
        let s = self.media_size(p)?;
        let ang = self.disp_angle(p);
        Some((s, fit_media(p, s, ang, canvas.size())))
    }

    /// `shown`: on-screen size (zoom and pinch applied); the poster thumbnail
    /// and the playing video use the same rect, so starting playback never jumps.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_video(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, painter: &egui::Painter, canvas: Rect, center: Pos2, shown: Option<Vec2>, path: &Path) {
        if self.video.is_none() && self.vid_err.is_none() {
            match crate::app::new_player(ctx) {
                Ok(mut p) => {
                    p.set_loop(self.looping);
                    self.video = Some(p);
                }
                Err(e) => self.vid_err = Some(e),
            }
        }
        let plain = self.loader.plain(path);
        if plain {
            let at = self.edit_of(path).trim.map_or(0.0, |t| t.0);
            self.loader.want_poster(path, at);
        }
        let bare = self.loader.bare(path).map(|(t, s)| (t, s / 64.0, 1.0));
        if let Some(v) = self.video.as_mut() {
            v.hide_overlay(plain);
            if self.vid_path.as_deref() != Some(path) {
                // it starts as what stands in for it until its first frame
                v.overlay_now(bare.is_none());
            }
        }
        let thumb = bare.filter(|_| !self.edits.get(path).shapes()).or_else(|| self.thumb(path));
        let thumb_rect = shown.map(|s| Rect::from_center_size(center, s));
        // drawn through the edit: its own thumbnail, not the edited one (turned twice)
        let raw = if self.edit_shows(path) { bare.or_else(|| self.thumb_raw(path)) } else { None };
        let draw_thumb = |painter: &egui::Painter| {
            if let (Some((t, _, _)), Some(r)) = (thumb, thumb_rect) {
                painter.image(t, r, full_uv(), Color32::WHITE);
            }
        };
        if self.video.is_none() {
            draw_thumb(painter);
            let msg = format!("Video unavailable: {}", self.vid_err.as_deref().unwrap_or("player failed"));
            painter.text(center, Align2::CENTER_CENTER, msg, FontId::proportional(crate::theme::TEXT_LABEL), Color32::from_gray(200));
            self.vid_chrome = 1.0;
            return;
        }
        if self.vid_path.as_deref() != Some(path) && !self.skimming() && !self.loader.is_writing(path) {
            // trimmed: it opens on its trim's first frame (never the file's)
            let from = self.edit_of(path).trim.map(|t| t.0);
            self.video.as_mut().unwrap().load_at(path, false, from);
            self.vid_path = Some(path.to_path_buf());
        }
        if self.vid_path.as_deref() != Some(path) {
            draw_thumb(painter);
            // skimming the strip over it: its bar shows (nothing loaded yet)
            if self.skimming() {
                self.draw_offline_controls(ctx, ui, canvas, None);
            }
            return;
        }
        if self.edit_shows(path) {
            // edited: rendered into the player's texture, drawn turned and cropped
            let (cv, c, zoom) = self.ed_view;
            let ppp = ctx.pixels_per_point();
            let player = self.video.as_mut().unwrap();
            let vs = player.state().video_size.map(|[w, h]| Vec2::new(w as f32, h as f32));
            let src = vs.or(raw.map(|(_, s, _)| s * 64.0)).unwrap_or(Vec2::splat(64.0));
            let px = (src * (cv.width() / src.x.max(1.0)).min(cv.height() / src.y.max(1.0)) * zoom.max(1.0) * ppp).min(src);
            player.paint_offscreen(painter, canvas, [px.x as i32, px.y as i32]);
            let frame = player.frame_texture().filter(|_| player.has_frame());
            let at = match (frame, self.vid_tex, raw) {
                (Some((_, uv)), Some((_, tex)), _) => Some(self.paint_edited(painter, path, tex, uv, src, 0.0, cv, c, zoom, Color32::WHITE)),
                (_, _, Some((t, s, _))) => Some(self.paint_edited(painter, path, t, edit::UV_FULL, s * 64.0, 0.0, cv, c, zoom, Color32::WHITE)),
                _ => None,
            };
            self.ed_last = at;
        } else {
            let player = self.video.as_mut().unwrap();
            let slot = Rect::from_center_size(center, canvas.size());
            let r = thumb_rect.unwrap_or_else(|| player.fit_rect(slot));
            player.paint(painter, r);
            if !player.has_frame() {
                draw_thumb(painter);
            }
        }
        // swiping away fades the controls out with the distance; they fade in
        // (never pop) whenever they start being drawn
        let slide_fade = (1.0 - self.slide.value.abs() / (0.3 * self.slide_w.max(1.0))).clamp(0.0, 1.0);
        if slide_fade <= 0.0 || self.confirm {
            return;
        }
        if !self.controls_prev {
            // just came on screen: show, then hide after a second of no movement
            self.controls.poke_for(ctx, 1.2);
        }
        self.controls_now = true;
        self.controls.fade = self.vid_ui.value.clamp(0.0, 1.0) * slide_fade;
        if self.bar_hot {
            self.controls.poke(ctx);
        }
        // only B hides the video bar (and then the cursor too)
        self.controls.hidden = self.b_hidden;
        self.controls.hide_cursor = self.b_hidden;
        self.controls.scrim = false;
        let editing = self.edit.as_ref().is_some_and(|m| m.path == path);
        // editing: a tap on the picture is edit mode's own (it plays / pauses)
        self.controls.click_to_pause = !editing;
        self.controls.trim = self.edit_of(path).trim;
        self.controls.trim_edit = editing;
        // the trim bar keeps its full width: play is the picture, mute is up top
        self.controls.buttons = false;
        if editing {
            self.controls.hidden = false;
            self.controls.poke(ctx);
        }
        // controls ride just above the filmstrip (editing: above the ruler)
        let mut crect = canvas;
        let et = self.ed.t.value.clamp(0.0, 1.0);
        crect.set_bottom(canvas.bottom() - (BAR_H * self.chrome.value.clamp(0.0, 1.0)).max(92.0 * et));
        // one gradient behind the controls and the filmstrip (no hard edge between them)
        let k = self.vid_chrome.max(self.chrome.value).clamp(0.0, 1.0) * self.controls.fade.max(self.chrome.value).clamp(0.0, 1.0);
        if k > 0.01 && !self.b_hidden {
            let top = crect.bottom() - 120.0;
            let mut m = Mesh::default();
            m.colored_vertex(Pos2::new(canvas.left(), top), Color32::from_black_alpha(0));
            m.colored_vertex(Pos2::new(canvas.right(), top), Color32::from_black_alpha(0));
            m.colored_vertex(canvas.left_bottom(), Color32::from_black_alpha((110.0 * k) as u8));
            m.colored_vertex(canvas.right_bottom(), Color32::from_black_alpha((110.0 * k) as u8));
            m.add_triangle(0, 1, 2);
            m.add_triangle(1, 3, 2);
            painter.add(Shape::mesh(m));
        }
        let out = self.controls.ui(ui, self.video.as_mut().unwrap(), crect);
        if editing {
            let dur = self.video.as_ref().unwrap().state().duration;
            self.trim_from_controls(out.trim_drag, out.trim_commit, dur);
        }
        self.bar_len = self.video.as_ref().unwrap().state().duration;
        self.bar_shown = self.controls.fade * out.chrome_opacity;
        // only real playback fades the UI (not the controls' own fade-in while loading)
        let st = self.video.as_ref().unwrap().state();
        self.vid_chrome = if st.loaded && !st.paused && !st.eof { out.chrome_opacity } else { 1.0 };
        if out.double_clicked_video {
            let on = !self.fullscreen;
            self.set_fullscreen(ctx, on);
        }
        // right-click: the "..." menu at the cursor
        // (nor the one Windows sends when a held finger lifts)
        if let Some(p) = out.secondary_clicked_video.filter(|_| !crate::touch::recent(ctx)) {
            if self.hero.is_none() && !self.confirm {
                self.menu_at = Some(p);
                self.menu.reset();
                self.menu.open = true;
            }
        }
    }

    /// A video whose drive is unplugged: its seek bar still shows (its
    /// length if it was read before), with nothing to play.
    /// `ghost`: the bar of the video the strip just left, fading out at this
    /// opacity (its own length, nothing more to it).
    pub(super) fn draw_offline_controls(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, canvas: Rect, ghost: Option<f32>) {
        if self.video.is_none() && self.vid_err.is_none() {
            match crate::app::new_player(ctx) {
                Ok(p) => self.video = Some(p),
                Err(e) => self.vid_err = Some(e),
            }
        }
        if self.video.is_none() || self.confirm {
            return;
        }
        let slide_fade = (1.0 - self.slide.value.abs() / (0.3 * self.slide_w.max(1.0))).clamp(0.0, 1.0);
        if slide_fade <= 0.0 {
            return;
        }
        let len = match ghost {
            Some(_) => self.bar_len,
            None => match &self.source {
                Source::People { idents, .. } => idents.get(self.idx).and_then(|i| self.durations.known(i)).unwrap_or(0.0),
                Source::Folder => 0.0,
            },
        };
        self.controls.offline_len = Some(len);
        match ghost {
            Some(g) => self.controls.fade = g,
            None => {
                self.bar_len = len;
                self.controls_now = true;
                self.controls.fade = self.vid_ui.value.clamp(0.0, 1.0) * slide_fade;
            }
        }
        self.controls.hidden = self.b_hidden;
        self.controls.hide_cursor = false;
        self.controls.click_to_pause = false;
        self.controls.scrim = false;
        let mut crect = canvas;
        crect.set_bottom(canvas.bottom() - BAR_H * self.chrome.value.clamp(0.0, 1.0));
        let out = self.controls.ui(ui, self.video.as_mut().unwrap(), crect);
        if ghost.is_none() {
            self.bar_shown = self.controls.fade * out.chrome_opacity;
        }
        self.controls.offline_len = None;
        self.vid_chrome = 1.0;
    }

    /// A photo that is not the current one (swipe neighbours): fit, no zoom.
    pub(super) fn draw_still(&mut self, painter: &egui::Painter, p: &Path, canvas: Rect, center: Pos2) {
        let angle = self.loader.turns(p) as f32 * FRAC_PI_2;
        match self.loader.get(p) {
            Some(Slot::Ready(t, s)) => {
                let size = Vec2::new(s[0] as f32, s[1] as f32);
                let shown = size * fit_for(size, angle, canvas.size());
                paint_tex(painter, t.id(), center, shown, angle, full_uv());
                if let Some((t, a)) = self.loader.veil(p) {
                    paint_faded(painter, t, center, shown, angle, a);
                }
            }
            _ => {
                // (a video whose text and stickers are hidden: without them)
                let bare = self.loader.bare(p).filter(|_| !self.edits.get(p).shapes()).map(|(t, s)| (t, s / 64.0, 1.0));
                if let Some((t, s, _)) = bare.or_else(|| self.thumb(p)) {
                    let big = s * 64.0;
                    paint_tex(painter, t, center, big * fit_for(big, angle, canvas.size()), angle, full_uv());
                }
            }
        }
    }

    pub(super) fn bar_rect(&self, canvas: Rect) -> Rect {
        Rect::from_min_max(Pos2::new(canvas.left(), canvas.bottom() - BAR_H), canvas.right_bottom())
    }

    /// The current item is a snap with text or stickers over it (known once
    /// it's read), shown or hidden.
    pub(super) fn on_overlay(&self) -> bool {
        self.current().is_some_and(|c| self.loader.has_overlay(c) || (self.vid_path.as_ref() == Some(c) && self.video.as_ref().is_some_and(|v| v.has_overlay())))
    }

    /// Filmstrip of the folder, floating over the bottom of the photo.
    pub(super) fn bottom_bar(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, canvas: Rect, bar: Rect) {
        // moved off a video: its bar fades out rather than vanishing
        if !self.controls_now && self.bar_ghost > 0.01 && self.mode == Mode::Viewer {
            let g = self.bar_ghost;
            self.draw_offline_controls(ctx, ui, canvas, Some(g));
            self.bar_ghost = (g - ui.input(|i| i.stable_dt).min(0.05) / 0.22).max(0.0);
            ctx.request_repaint();
        }
        self.strip_cells.clear();
        let t = self.chrome.value.clamp(0.0, 1.0);
        let n = self.files.len();
        if t <= 0.01 || n == 0 {
            return;
        }
        // hiding only fades the strip (it doesn't slide away)
        let p = ui.painter_at(canvas);
        self.strip_expand.target = if self.scrubbing() { 0.0 } else { 1.0 };
        let expand = self.strip_expand.value.clamp(0.0, 1.0);

        // soft scrim so thumbnails read on bright photos (videos draw one
        // taller gradient behind their controls instead)
        let on_video = self.current().is_some_and(|f| tv_video::is_video_path(f));
        let mut m = Mesh::default();
        let top = Color32::from_black_alpha(0);
        let bot = Color32::from_black_alpha((90.0 * t) as u8);
        m.colored_vertex(bar.left_top() - Vec2::new(0.0, 30.0), top);
        m.colored_vertex(bar.right_top() - Vec2::new(0.0, 30.0), top);
        m.colored_vertex(bar.left_bottom(), bot);
        m.colored_vertex(bar.right_bottom(), bot);
        m.add_triangle(0, 1, 2);
        m.add_triangle(1, 3, 2);
        if !on_video {
            p.add(Shape::mesh(m));
        }

        let pos = self.strip.value;
        let max = (n - 1) as f32;
        let a = pos.floor().clamp(0.0, max) as usize;
        // only what fits on screen (plus a little): fast scrubbing never
        // queues thumbnails for cells that are already gone
        let reach = (canvas.width() / STEP / 2.0).ceil() as usize + 6;
        let lo = a.saturating_sub(reach);
        let hi = (a + reach + 1).min(n);
        // request thumbnails centre-outwards: nearest are served first
        let mut th: HashMap<usize, (TextureId, Vec2, f32)> = HashMap::new();
        for d in 0..=reach {
            for i in [a.checked_add(d), if d > 0 { a.checked_sub(d) } else { None }].into_iter().flatten() {
                if (lo..hi).contains(&i) {
                    let p = self.files[i].clone();
                    if let Some(x) = self.thumb(&p) {
                        th.insert(i, x);
                    }
                }
            }
        }
        // a cell just added (a saved frame) grows in, pushing the rest aside
        let now_i = Instant::now();
        self.strip_new.retain(|_, t0| now_i.duration_since(*t0) < Duration::from_millis(400));
        let grow: Vec<f32> = (lo..hi)
            .map(|i| {
                self.strip_new.get(&self.files[i]).map_or(1.0, |t0| {
                    let f = (now_i.duration_since(*t0).as_secs_f32() / 0.4).clamp(0.0, 1.0);
                    1.0 - (1.0 - f).powi(3)
                })
            })
            .collect();
        if !self.strip_new.is_empty() {
            ctx.request_repaint();
        }
        let widths: Vec<f32> = (lo..hi)
            .map(|i| {
                // while scrubbing every cell is the same; at rest the current
                // one opens to its real shape with room around it
                let k = (1.0 - (i as f32 - pos).abs()).clamp(0.0, 1.0) * expand;
                let odd = self.strip_turns.get(&self.files[i]).is_some_and(|q| q.rem_euclid(2) == 1);
                let aspect = th.get(&i).map(|(_, s, _)| if odd { s.y / s.x } else { s.x / s.y }).unwrap_or(1.0);
                let ex = (THUMB_H * aspect).clamp(CELL_W, THUMB_H * 1.8);
                (CELL_W + (ex - CELL_W) * k + STRIP_SPACE * k) * grow[i - lo]
            })
            .collect();
        let mut xs = vec![0.0f32; widths.len()];
        for j in 1..widths.len() {
            xs[j] = xs[j - 1] + widths[j - 1] / 2.0 + CELL_GAP * grow[j] + widths[j] / 2.0;
        }
        let ja = a - lo;
        let anchor = if pos < 0.0 {
            xs[0] + pos * STEP
        } else if pos > max {
            xs[ja] + (pos - max) * STEP
        } else if ja + 1 < xs.len() {
            xs[ja] + (xs[ja + 1] - xs[ja]) * (pos - a as f32)
        } else {
            xs[ja]
        };
        let cy = bar.center().y + 4.0;
        let mut live_cells: Vec<(PathBuf, bool, Rect)> = Vec::new();
        let mut snap_cells: Vec<(PathBuf, bool, Rect)> = Vec::new();
        for (j, i) in (lo..hi).enumerate() {
            let w = widths[j] - STRIP_SPACE * (1.0 - (i as f32 - pos).abs()).clamp(0.0, 1.0) * expand;
            let cx = canvas.center().x + xs[j] - anchor;
            let r = Rect::from_center_size(Pos2::new(cx, cy), Vec2::new(w.max(0.0), THUMB_H * grow[j]));
            if !r.intersects(canvas) || grow[j] < 0.02 {
                continue;
            }
            self.strip_cells.push((i, r));
            let f = &self.files[i];
            match th.get(&i) {
                Some(&(tex, s, alpha)) => {
                    p.rect_filled(r, 5.0, Color32::from_gray(34).gamma_multiply(t));
                    let q = self.strip_turns.get(f).map_or(0, |q| q.rem_euclid(4));
                    if q == 0 {
                        let uv = crop_uv(s, r.size());
                        p.add(Shape::Rect(RectShape::filled(r, 5.0, Color32::WHITE.gamma_multiply(t * alpha)).with_texture(tex, uv)));
                    } else {
                        // rotation written but the new thumbnail isn't made yet
                        p.add(Shape::mesh(turned_cell(tex, s, r, q, Color32::WHITE.gamma_multiply(t * alpha))));
                    }
                    if loader::is_video(f) {
                        p.text(r.right_bottom() - Vec2::new(8.0, 8.0), Align2::CENTER_CENTER, I_PLAY, icon_font(10.0), Color32::WHITE.gamma_multiply(t));
                    }
                    if self.motion.contains_key(f) {
                        live_cells.push((f.clone(), i == self.idx, r));
                    } else if crate::snaps::has_overlay(ctx, f) {
                        snap_cells.push((f.clone(), i == self.idx, r));
                    }
                }
                _ => {
                    p.rect_filled(r, 5.0, Color32::from_gray(34).gamma_multiply(t));
                    if loader::is_video(f) {
                        p.text(r.center(), Align2::CENTER_CENTER, I_PLAY, icon_font(12.0), Color32::from_gray(190).gamma_multiply(t));
                    }
                }
            }
        }

        // input: drag/fling (touch or mouse) and click a thumbnail
        let resp = ui.interact(bar, egui::Id::unique("strip"), Sense::click_and_drag());
        // Live Photo badges: in the corner like a video's play mark; on the
        // current photo it rises above the thumbnail and becomes a play-once
        // button (registered after the strip so it gets the click)
        let mut play = false;
        for (f, cur, r) in live_cells {
            let k = crate::anim::animate_bool(ctx, egui::Id::unique(("live-badge", &f)), cur && !self.scrubbing(), crate::anim::SETTLE);
            let playing = cur && self.live_still.as_ref() == Some(&f) && !self.live_stopping;
            let on = crate::anim::animate_bool(ctx, egui::Id::unique(("live-on", &f)), playing, crate::anim::QUICK);
            let col = lerp_col(Color32::WHITE, LIVE_ON, on);
            let e = 1.0 - (1.0 - k).powi(3);
            let from = r.right_bottom() - Vec2::new(8.0, 8.0);
            let to = Pos2::new(r.center().x, r.top() - 20.0);
            let c = from + (to - from) * e;
            let rad = 5.0 + 9.0 * e;
            if e > 0.01 {
                p.circle_filled(c, rad + 2.0, Color32::from_black_alpha((191.0 * e * t) as u8));
            }
            crate::grid::paint_live_badge(&p, c, rad * if e > 0.5 { 0.62 } else { 1.0 }, col.gamma_multiply(t));
            if cur && k > 0.6 && t > 0.5 {
                let b = ui.interact(Rect::from_center_size(c, Vec2::splat(rad * 2.0 + 6.0)), egui::Id::unique("live-play"), Sense::click());
                if b.hovered() {
                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                }
                play |= b.clicked();
            }
        }
        if play {
            self.tap_live();
        }
        // a snap's ghost likewise: on the current one it's the button that
        // hides its text and stickers (solid and yellow while they show)
        let mut toggle = false;
        for (f, cur, r) in snap_cells {
            let k = crate::anim::animate_bool(ctx, egui::Id::unique(("snap-badge", &f)), cur && !self.scrubbing() && self.on_overlay(), crate::anim::SETTLE);
            let shown = !self.loader.plain(&f);
            let on = crate::anim::animate_bool(ctx, egui::Id::unique(("snap-on", &f)), shown, crate::anim::QUICK);
            let e = 1.0 - (1.0 - k).powi(3);
            // (beside a video's play mark)
            let from = r.right_bottom() - Vec2::new(if loader::is_video(&f) { 21.0 } else { 8.0 }, 8.0);
            let c = from + (Pos2::new(r.center().x, r.top() - 20.0) - from) * e;
            let rad = 5.0 + 9.0 * e;
            if e > 0.01 {
                p.circle_filled(c, rad + 2.0, Color32::from_black_alpha((191.0 * e * t) as u8));
            }
            let col = lerp_col(Color32::WHITE, LIVE_ON, on * e.clamp(0.0, 1.0));
            crate::snaps::paint_ghost(&p, c, 5.5 + 3.5 * e, col.gamma_multiply(t), on);
            if cur && k > 0.6 && t > 0.5 {
                let b = ui.interact(Rect::from_center_size(c, Vec2::splat(rad * 2.0 + 6.0)), egui::Id::unique("snap-toggle"), Sense::click());
                if b.hovered() {
                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                }
                crate::tip::tip(ui, &b, if shown { "Hide text and stickers" } else { "Show text and stickers" });
                toggle |= b.clicked();
            }
        }
        if toggle {
            self.run(Action::Overlays);
        }
        if resp.drag_started() {
            self.strip_live = Some(Src::Drag);
        }
        if resp.dragged() && self.strip_live == Some(Src::Drag) {
            self.strip_move(-resp.drag_delta().x / STEP);
        }
        if resp.drag_stopped() && self.strip_live == Some(Src::Drag) {
            let v = ctx.input(|i| i.pointer.velocity().x);
            self.release_strip(-v / STEP, false);
        }
        if resp.clicked() {
            if let Some(pt) = resp.interact_pointer_pos() {
                if let Some(&(i, _)) = self.strip_cells.iter().find(|(_, r)| r.x_range().contains(pt.x)) {
                    self.set_idx(i, false);
                    self.strip.target = i as f32;
                }
            }
        }
    }
}

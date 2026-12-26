//! Playback chrome: auto-fading bottom bar, center play badge, scrubbing,
//! keyboard shortcuts. Pure egui painting, no widgets with their own styling,
//! so it looks the same in the app and the demo.

use crate::player::VideoPlayer;
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CursorIcon, FontId, Key, Pos2, Rect, Sense, Shape, Stroke,
};

/// What the host should know after [`Controls::ui`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ControlsOutput {
    /// 0..=1 opacity of the playback chrome this frame. Use it for the
    /// viewer's own top bar so everything fades together.
    pub chrome_opacity: f32,
    /// The user clicked the video area itself (not a control).
    pub clicked_video: bool,
    /// The user double-clicked the video area (host may toggle fullscreen).
    pub double_clicked_video: bool,
    /// Right-clicked the video area, here (host opens its menu).
    pub secondary_clicked_video: Option<egui::Pos2>,
    /// Trimming: a handle moved to this range (None: no change this frame).
    pub trim_drag: Option<(f64, f64)>,
    /// Trimming: a handle was let go (one undo step).
    pub trim_commit: bool,
}

/// State for the playback chrome. Keep one per viewer.
pub struct Controls {
    /// "B": hide all chrome until toggled back.
    pub hidden: bool,
    /// Seconds of no pointer/keyboard activity before the chrome fades out.
    pub idle_hide_secs: f64,
    /// Click on the video toggles play/pause.
    pub click_to_pause: bool,
    /// Handle keyboard shortcuts (Space/K, J/L, Shift+arrows, , . M Up/Down, B).
    /// Plain Left/Right are left to the host for prev/next.
    pub keyboard: bool,
    /// Frame-accurate seeks while dragging (otherwise keyframe seeks).
    pub exact_scrub: bool,
    /// Dark gradient behind the bar (off when the host draws its own).
    pub scrim: bool,
    /// Hide the mouse cursor over the video while the chrome is hidden.
    pub hide_cursor: bool,
    /// Frame preview above the seek bar on hover.
    pub hover_preview: bool,
    /// Play/pause and mute buttons beside the seek bar (off: the bar spans
    /// the width; the center icon, a click and the keys still play/pause).
    pub buttons: bool,
    /// Host fade (0..=1) multiplied into everything drawn: lets the host fade
    /// the controls with its own UI (swiping away, opening). Below 0.5 the
    /// bar takes no input.
    pub fade: f32,
    /// Nothing loaded (its drive is unplugged): the bar still shows, with
    /// this length.
    pub offline_len: Option<f64>,
    /// The part that plays (a trim): the bar spans just this, its times
    /// count from its start. Changing it animates the bar to fit.
    pub trim: Option<(f64, f64)>,
    /// Trimming: the bar grows into a strip of frames with a handle at each
    /// end of `trim` and a playhead.
    pub trim_edit: bool,
    /// The range the bar spans now (eased towards the trim or the whole).
    view: Option<(f64, f64)>,
    view_path: Option<std::path::PathBuf>,
    /// 0..1: how far into trimming the bar has grown.
    edit_k: f32,
    /// Which trim handle is held: 0 start, 1 end.
    trim_grab: Option<u8>,
    strip: Option<Strip>,
    last_activity: f64,
    last_pointer: Option<Pos2>,
    scrub: Option<f64>,
    resume_after_scrub: bool,
    /// Seek bar rect from the last frame (for host-side touchpad scrubbing).
    track: Option<Rect>,
    preview: Option<Preview>,
    /// A host-driven (touchpad) scrub is in progress.
    nudging: bool,
}

/// Hover previews: one background libmpv frame grabber, small frames cached
/// per time bucket. Shows the nearest cached frame while the exact one decodes.
struct Preview {
    tx: std::sync::mpsc::Sender<(std::path::PathBuf, f64, i64)>,
    rx: std::sync::mpsc::Receiver<(std::path::PathBuf, i64, Option<crate::RgbaFrame>)>,
    path: Option<std::path::PathBuf>,
    frames: std::collections::BTreeMap<i64, Option<egui::TextureHandle>>,
    /// Bucket under the pointer and since when (requests wait for the pointer to settle).
    want: Option<(i64, f64)>,
}

impl Preview {
    fn new(ctx: &egui::Context) -> Self {
        let (tx, jobs) = std::sync::mpsc::channel::<(std::path::PathBuf, f64, i64)>();
        let (done, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            // decoded in a helper process: a libmpv crash on some file can't take the app down
            let mut grabber = crate::RemoteGrabber::new(true);
            while let Ok(mut job) = jobs.recv() {
                // only the newest request matters
                while let Ok(j) = jobs.try_recv() {
                    job = j;
                }
                let frame = grabber.grab(&job.0, Some(200), job.1.max(0.0)).ok();
                if done.send((job.0, job.2, frame)).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
        });
        Self {
            tx,
            rx,
            path: None,
            frames: Default::default(),
            want: None,
        }
    }

    /// Texture for time `t` of `path` (or the nearest one already decoded).
    fn get(
        &mut self,
        ctx: &egui::Context,
        path: &std::path::Path,
        t: f64,
        dur: f64,
    ) -> Option<egui::TextureHandle> {
        if self.path.as_deref() != Some(path) {
            self.path = Some(path.to_path_buf());
            self.frames.clear();
        }
        while let Ok((p, b, f)) = self.rx.try_recv() {
            if self.path.as_deref() != Some(p.as_path()) {
                continue;
            }
            let tex = f.map(|f| {
                let img = egui::ColorImage::from_rgba_unmultiplied(
                    [f.width as usize, f.height as usize],
                    &f.pixels,
                );
                ctx.load_texture(format!("tv-preview-{b}"), img, egui::TextureOptions::LINEAR)
            });
            self.frames.insert(b, tex);
        }
        // ~120 buckets over the video, at least half a second apart
        let step = (dur / 120.0).max(0.5);
        let b = (t / step).round() as i64;
        if !self.frames.contains_key(&b) {
            // debounce: only decode where the pointer rests for a moment
            let now = ctx.input(|i| i.time);
            match self.want {
                Some((w, since)) if w == b => {
                    if now - since >= 0.07 {
                        self.want = None;
                        self.frames.insert(b, None);
                        let _ = self.tx.send((path.to_path_buf(), b as f64 * step, b));
                    } else {
                        ctx.request_repaint_after(std::time::Duration::from_millis(30));
                    }
                }
                _ => {
                    self.want = Some((b, now));
                    ctx.request_repaint_after(std::time::Duration::from_millis(80));
                }
            }
        }
        if let Some(Some(t)) = self.frames.get(&b) {
            return Some(t.clone());
        }
        let below = self
            .frames
            .range(..b)
            .rev()
            .find_map(|(k, v)| v.as_ref().map(|t| (b - k, t)));
        let above = self
            .frames
            .range(b..)
            .find_map(|(k, v)| v.as_ref().map(|t| (k - b, t)));
        match (below, above) {
            (Some(x), Some(y)) => Some(if x.0 <= y.0 { x.1.clone() } else { y.1.clone() }),
            (Some(x), None) | (None, Some(x)) => Some(x.1.clone()),
            _ => None,
        }
    }
}

/// The frames along the trimming bar, grabbed in the background.
struct Strip {
    path: std::path::PathBuf,
    frames: Vec<Option<egui::TextureHandle>>,
    born: Vec<f64>,
    rx: std::sync::mpsc::Receiver<(usize, Option<crate::RgbaFrame>)>,
}

const STRIP_N: usize = 12;

impl Strip {
    fn new(ctx: &egui::Context, path: &std::path::Path, dur: f64) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let (p, c) = (path.to_path_buf(), ctx.clone());
        std::thread::spawn(move || {
            let mut g = crate::RemoteGrabber::new(true);
            for i in 0..STRIP_N {
                let t = (i as f64 + 0.5) / STRIP_N as f64 * dur;
                let f = g.grab(&p, Some(160), t).ok();
                if tx.send((i, f)).is_err() {
                    return;
                }
                c.request_repaint();
            }
        });
        Strip { path: path.to_path_buf(), frames: vec![None; STRIP_N], born: vec![0.0; STRIP_N], rx }
    }

    fn pump(&mut self, ctx: &egui::Context, now: f64) {
        while let Ok((i, f)) = self.rx.try_recv() {
            if let Some(f) = f {
                let img = egui::ColorImage::from_rgba_unmultiplied([f.width as usize, f.height as usize], &f.pixels);
                self.frames[i] = Some(ctx.load_texture(format!("trim-strip-{i}"), img, egui::TextureOptions::LINEAR));
                self.born[i] = now;
            }
        }
    }
}

impl Default for Controls {
    fn default() -> Self {
        Self {
            hidden: false,
            idle_hide_secs: 2.5,
            click_to_pause: true,
            keyboard: true,
            exact_scrub: true,
            scrim: true,
            hide_cursor: true,
            hover_preview: true,
            buttons: true,
            fade: 1.0,
            last_activity: f64::NEG_INFINITY,
            last_pointer: None,
            scrub: None,
            resume_after_scrub: false,
            track: None,
            preview: None,
            nudging: false,
            offline_len: None,
            trim: None,
            trim_edit: false,
            view: None,
            view_path: None,
            edit_k: 0.0,
            trim_grab: None,
            strip: None,
        }
    }
}

const BAR_H: f32 = 56.0;
const SCRIM_H: f32 = 140.0;
const SIDE: f32 = 20.0;

impl Controls {
    /// Marks user activity (shows the chrome). Call when the host handles
    /// input that should wake the UI.
    pub fn poke(&mut self, ctx: &egui::Context) {
        self.last_activity = ctx.input(|i| i.time);
    }

    /// Hides the chrome at once (playback started): pointer movement brings it
    /// back.
    pub fn hide_now(&mut self) {
        self.last_activity = f64::NEG_INFINITY;
    }

    /// Shows the chrome now and lets it hide after `secs` of no activity
    /// (instead of the usual idle time), e.g. when a video comes on screen.
    pub fn poke_for(&mut self, ctx: &egui::Context, secs: f64) {
        self.last_activity = ctx.input(|i| i.time) - (self.idle_hide_secs - secs).max(0.0);
    }

    /// Is a scrub drag in progress?
    pub fn scrubbing(&self) -> bool {
        self.scrub.is_some()
    }

    /// The seek bar as drawn last frame (None while the chrome is hidden).
    pub fn track_rect(&self) -> Option<Rect> {
        self.track
    }

    /// Scrub by a horizontal distance in points (touchpad / wheel over the
    /// seek bar). Keyframe seeks while moving; call [`Self::end_nudge`] after.
    pub fn nudge(&mut self, ctx: &egui::Context, player: &mut VideoPlayer, dx: f32) {
        self.nudge_with(ctx, player, dx, 0.6, 1.5);
    }

    /// [`Self::nudge`] with the feel set by the host: `gain` 1 moves the
    /// playhead as far along the track as the fingers moved; fast moves (per
    /// frame) get up to `accel` times more, eased in.
    pub fn nudge_with(&mut self, ctx: &egui::Context, player: &mut VideoPlayer, dx: f32, gain: f32, accel: f32) {
        let st = player.state();
        let (Some(track), true) = (self.track, st.duration > 0.0) else {
            return;
        };
        let (va, vb) = self.view.unwrap_or((0.0, st.duration));
        let dur = (vb - va).max(1e-3);
        let base = self.scrub.unwrap_or(st.position);
        if self.scrub.is_none() {
            self.resume_after_scrub = !st.paused && !st.eof;
            player.pause();
        }
        self.nudging = true;
        // gentle acceleration: slow swipes scrub finely, fast ones cover a
        // little more time (the per-frame distance is the swipe speed)
        let fast = ((dx.abs() - 6.0) / 40.0).clamp(0.0, 1.0);
        let gain = (gain * (1.0 + accel * fast * fast * (3.0 - 2.0 * fast))) as f64;
        let t = (base + dx as f64 * gain / track.width().max(1.0) as f64 * dur).clamp(va, vb);
        // exact frames (not the nearest keyframe) so the video really scrubs
        player.seek(t, true);
        self.scrub = Some(t);
        self.poke(ctx);
    }

    /// Finish a [`Self::nudge`] scrub: exact seek, resume if it was playing.
    pub fn end_nudge(&mut self, player: &mut VideoPlayer) {
        if !self.nudging {
            return;
        }
        self.nudging = false;
        if let Some(t) = self.scrub.take() {
            player.seek(t, true);
            if self.resume_after_scrub {
                player.play();
            }
        }
    }

    /// Draws the chrome over `rect` (the whole viewer area, not just the
    /// fitted video) and handles its input. Call after painting the video.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        player: &mut VideoPlayer,
        rect: Rect,
    ) -> ControlsOutput {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        let mut out = ControlsOutput::default();

        // --- activity tracking ---
        let (pointer, any_press, scroll) = ctx.input(|i| {
            (
                i.pointer.hover_pos(),
                i.pointer.any_pressed(),
                i.smooth_scroll_delta != egui::Vec2::ZERO,
            )
        });
        if let Some(p) = pointer {
            if rect.contains(p)
                && (self.last_pointer.is_none_or(|lp| lp.distance(p) > 0.5)
                    || any_press
                    || scroll)
            {
                self.last_activity = now;
            }
        }
        self.last_pointer = pointer;

        if self.keyboard {
            self.keys(&ctx, player, now);
        }

        let st = player.state().clone();
        let bar_rect = Rect::from_min_max(pos2(rect.left(), rect.bottom() - BAR_H), rect.max);
        let over_bar = pointer.is_some_and(|p| bar_rect.expand(8.0).contains(p));
        let idle = now - self.last_activity > self.idle_hide_secs;
        let want = !self.hidden
            && (self.trim_edit || st.paused || st.eof || self.scrub.is_some() || over_bar || !idle || !st.loaded);
        let fade = self.fade.clamp(0.0, 1.0);
        let raw =
            tv_anim::animate_bool(&ctx, ui.make_persistent_id("tv-video-chrome"), want, tv_anim::STANDARD);
        // the host's own fade is not "playback hid the UI"
        out.chrome_opacity = raw;
        let opacity = raw * fade;
        if want && !st.paused && !idle && !self.hidden {
            let left = self.idle_hide_secs - (now - self.last_activity);
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(left.max(0.05)));
        }

        // --- video area click ---
        let area = ui.interact(rect, ui.make_persistent_id("tv-video-area"), Sense::click());
        // (the right button only: a held finger is the 2x hold, not a menu)
        if area.clicked_by(egui::PointerButton::Secondary) && !area.long_touched() {
            out.secondary_clicked_video = area.interact_pointer_pos();
        }
        if area.double_clicked() {
            out.double_clicked_video = true;
        } else if area.clicked() {
            out.clicked_video = true;
            self.last_activity = now;
            if self.click_to_pause {
                player.toggle_pause();
                if !player.state().paused {
                    // clicking play gets the chrome out of the way at once;
                    // moving the mouse brings it back
                    self.hide_now();
                }
            }
        }
        if self.hide_cursor && !want && opacity < 0.01 && area.hovered() {
            ctx.set_cursor_icon(CursorIcon::None);
        }

        let painter = ui.painter_at(rect);

        // --- center badge (paused / ended / loading / error) ---
        let badge_a = tv_anim::animate_bool(&ctx, ui.make_persistent_id("tv-video-badge"), !self.hidden && st.loaded && (st.paused || st.eof) && self.scrub.is_none(), tv_anim::STANDARD) * fade;
        if badge_a > 0.0 {
            // just the glyph (no disc), with a soft shadow to read on bright frames
            let c = rect.center();
            let k = 0.85 + 0.15 * badge_a;
            let w = white(badge_a);
            for (off, a) in [(vec2(0.0, 2.0), 0.28), (vec2(0.0, 1.0), 0.35)] {
                let sh = Color32::from_black_alpha((255.0 * a * badge_a) as u8);
                glyph(&painter, c + off, if st.eof { I_REPLAY } else { I_PLAY }, 40.0 * k, sh);
            }
            glyph(&painter, c, if st.eof { I_REPLAY } else { I_PLAY }, 40.0 * k, w);
        }
        if let Some(err) = &st.error {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                format!("Can't play this video\n{err}"),
                FontId::proportional(15.0),
                white(0.85),
            );
        } else if !player.has_frame() && st.path.is_some() && !st.loaded {
            tv_anim::progress_ring(&painter, rect.center(), 16.0, None, now, white(0.7), 1.0);
            ctx.request_repaint();
        }

        if opacity <= 0.0 || fade < 0.5 {
            self.track = None;
            return out;
        }

        // --- bottom scrim ---
        if self.scrim {
            scrim(&painter, rect, opacity);
        }

        // --- bar ---
        let y = bar_rect.center().y;
        let font = FontId::proportional(13.0);
        let col = white(opacity);

        // play / pause
        let pp_rect = Rect::from_center_size(pos2(rect.left() + SIDE + 16.0, y), vec2(36.0, 36.0));
        let (t0, t1);
        if self.buttons {
            let pp = ui.interact(
                pp_rect,
                ui.make_persistent_id("tv-video-pp"),
                Sense::click(),
            );
            if pp.hovered() {
                painter.circle_filled(
                    pp_rect.center(),
                    18.0,
                    Color32::from_white_alpha((28.0 * opacity) as u8),
                );
            }
            glyph(&painter, pp_rect.center(), if st.paused || st.eof { I_PLAY } else { I_PAUSE }, 16.0, col);
            if pp.clicked() {
                player.toggle_pause();
                self.last_activity = now;
            }

            // mute
            let mute_rect =
                Rect::from_center_size(pos2(rect.right() - SIDE - 16.0, y), vec2(36.0, 36.0));
            let mute = ui.interact(
                mute_rect,
                ui.make_persistent_id("tv-video-mute"),
                Sense::click(),
            );
            if mute.hovered() {
                painter.circle_filled(
                    mute_rect.center(),
                    18.0,
                    Color32::from_white_alpha((28.0 * opacity) as u8),
                );
                let dy = ctx.input(|i| i.smooth_scroll_delta.y);
                if dy != 0.0 {
                    player.set_volume(st.volume + dy as f64 * 0.1);
                    if st.muted {
                        player.set_muted(false);
                    }
                }
            }
            glyph(&painter, mute_rect.center(), speaker_glyph(st.muted || st.volume <= 0.0, st.volume), 16.0, col);
            if mute.clicked() {
                player.set_muted(!st.muted);
            }
            t0 = pp_rect.right() + 10.0;
            t1 = mute_rect.left() - 10.0;
        } else {
            t0 = rect.left() + SIDE;
            t1 = rect.right() - SIDE;
        }

        // times
        let shown_pos = self.scrub.unwrap_or(st.position);
        let full = match self.offline_len {
            Some(d) if !st.loaded => d,
            _ => st.duration,
        }
        .max(0.0);
        // the span the bar shows: the trim (eased in when it changes), or
        // the whole while trimming
        let trim = self.trim.filter(|(a, b)| b > a && full > 0.0).map(|(a, b)| (a.max(0.0), b.min(full)));
        let target = if self.trim_edit { (0.0, full) } else { trim.unwrap_or((0.0, full)) };
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        let ease = 1.0 - (-dt * 13.0).exp();
        if self.view_path != st.path || self.view.is_none() || full <= 0.0 {
            self.view_path = st.path.clone();
            self.view = Some(target);
            self.edit_k = if self.trim_edit { 1.0 } else { 0.0 };
            self.strip = None;
        }
        let (mut va, mut vb) = self.view.unwrap_or(target);
        va += (target.0 - va) * ease as f64;
        vb += (target.1 - vb) * ease as f64;
        if (va - target.0).abs() < 1e-3 && (vb - target.1).abs() < 1e-3 {
            (va, vb) = target;
        } else {
            ctx.request_repaint();
        }
        self.view = Some((va, vb));
        let ek = if self.trim_edit { 1.0 } else { 0.0 };
        self.edit_k += (ek - self.edit_k) * (1.0 - (-dt * 11.0).exp());
        if (self.edit_k - ek).abs() < 0.002 {
            self.edit_k = ek;
        } else {
            ctx.request_repaint();
        }
        let edit_k = self.edit_k;
        let dur = (vb - va).max(0.0);
        let left_txt = fmt_time((shown_pos - va).clamp(0.0, dur), dur);
        let right_txt = fmt_time(dur, dur);
        let tw = ui
            .fonts_mut(|f| {
                f.layout_no_wrap(right_txt.clone(), font.clone(), col)
                    .size()
                    .x
            })
            .max(34.0);
        painter.text(
            pos2(t0, y),
            Align2::LEFT_CENTER,
            &left_txt,
            font.clone(),
            col,
        );
        painter.text(
            pos2(t1, y),
            Align2::RIGHT_CENTER,
            &right_txt,
            font.clone(),
            white(opacity * 0.75),
        );

        // seek track
        let track = Rect::from_min_max(
            pos2(t0 + tw + 14.0, y - 12.0),
            pos2(t1 - tw - 14.0, y + 12.0),
        );
        self.track = (track.width() > 20.0 && dur > 0.0).then_some(track);
        if track.width() > 20.0 && dur > 0.0 {
            let resp = ui.interact(
                track.expand2(vec2(10.0 * edit_k, 38.0 * edit_k)),
                ui.make_persistent_id("tv-video-seek"),
                Sense::click_and_drag(),
            );
            let to_time =
                |x: f32| va + (((x - track.left()) / track.width()).clamp(0.0, 1.0) as f64) * dur;
            let (ta, tb) = trim.unwrap_or((0.0, full));
            let x_of = |t: f64| track.left() + ((t - va) / dur.max(1e-6)) as f32 * track.width();
            // trimming: a press near a handle moves it (and shows that frame)
            if self.trim_edit && edit_k > 0.5 {
                if resp.drag_started() || (resp.is_pointer_button_down_on() && self.trim_grab.is_none() && self.scrub.is_none()) {
                    if let Some(p) = ctx.input(|i| i.pointer.press_origin()) {
                        let (da, db) = ((p.x - x_of(ta)).abs(), (p.x - x_of(tb)).abs());
                        if da.min(db) < 16.0 {
                            self.trim_grab = Some(if da <= db { 0 } else { 1 });
                            player.pause();
                        }
                    }
                }
                if let (Some(h), Some(p)) = (self.trim_grab, ctx.input(|i| i.pointer.interact_pos())) {
                    let t = to_time(p.x);
                    let r = if h == 0 { (t.min(tb - 0.1).max(0.0), tb) } else { (ta, t.max(ta + 0.1).min(full)) };
                    if Some(r) != trim {
                        player.seek(if h == 0 { r.0 } else { r.1 }, false);
                    }
                    out.trim_drag = Some(r);
                    self.last_activity = now;
                    if !ctx.input(|i| i.pointer.primary_down()) {
                        self.trim_grab = None;
                        player.seek(if h == 0 { r.0 } else { r.1 }, true);
                        out.trim_commit = true;
                    }
                }
            } else {
                self.trim_grab = None;
            }
            let to_time = |x: f32| {
                let t = to_time(x);
                if self.trim_edit { t.clamp(ta, tb) } else { t }
            };
            if self.trim_grab.is_some() {
                // the handle has the drag
            } else if resp.drag_started() || (resp.is_pointer_button_down_on() && self.scrub.is_none()) {
                self.resume_after_scrub = !st.paused && !st.eof;
                player.pause();
                self.scrub = Some(st.position);
            }
            if let (Some(p), true) = (resp.interact_pointer_pos(), self.scrub.is_some()) {
                let t = to_time(p.x);
                if self.scrub.is_none_or(|s| (s - t).abs() > 1e-3) {
                    player.seek(t, self.exact_scrub);
                }
                self.scrub = Some(t);
                self.last_activity = now;
            }
            if self.scrub.is_some()
                && self.trim_grab.is_none()
                && !self.nudging
                && !resp.is_pointer_button_down_on()
                && !resp.dragged()
            {
                if let Some(t) = self.scrub.take() {
                    player.seek(t, true);
                    if self.resume_after_scrub {
                        player.play();
                    }
                }
            }

            // twice as thick while scrubbing (drag, touchpad or wheel); no knob,
            // the played part ends in a straight vertical edge
            let th = tv_anim::animate_bool(&ctx, ui.make_persistent_id("tv-video-track"), self.scrub.is_some(), tv_anim::QUICK);
            let thin = 6.0 * (1.0 + th);
            // trimming: the bar grows into a strip of frames, less round
            let thickness = thin + (40.0 - thin) * edit_k;
            let frac = ((shown_pos - va) / dur.max(1e-6)).clamp(0.0, 1.0) as f32;
            let line =
                Rect::from_center_size(pos2(track.center().x, y), vec2(track.width(), thickness));
            let rounding = thin / 2.0 + (5.0 - thin / 2.0) * edit_k;
            painter.rect_filled(
                line,
                rounding,
                Color32::from_white_alpha((70.0 * opacity) as u8),
            );
            let mut played = line;
            played.set_right(line.left() + line.width() * frac);
            if edit_k > 0.01 {
                if let Some(path) = st.path.clone() {
                    if self.strip.as_ref().is_none_or(|s| s.path != path) && full > 0.0 {
                        self.strip = Some(Strip::new(&ctx, &path, full));
                    }
                }
                let lp = painter.with_clip_rect(line.intersect(painter.clip_rect()));
                if let Some(s) = self.strip.as_mut() {
                    s.pump(&ctx, now);
                    let w = line.width() / STRIP_N as f32;
                    for (i, f) in s.frames.iter().enumerate() {
                        let Some(tex) = f else { continue };
                        // each frame fades in once the bar has grown
                        let a = ((edit_k - 0.45) / 0.55).clamp(0.0, 1.0) * ((now - s.born[i]) as f32 / 0.25).clamp(0.0, 1.0);
                        if a < 1.0 {
                            ctx.request_repaint();
                        }
                        let cell = Rect::from_min_size(pos2(line.left() + w * i as f32, line.top()), vec2(w + 0.5, line.height()));
                        let ts = tex.resolution_vec2();
                        let (cw, ch) = (cell.width() / cell.height(), ts.x / ts.y.max(1.0));
                        let uv = if ch > cw {
                            let u = cw / ch;
                            Rect::from_min_max(pos2(0.5 - u / 2.0, 0.0), pos2(0.5 + u / 2.0, 1.0))
                        } else {
                            let v = ch / cw;
                            Rect::from_min_max(pos2(0.0, 0.5 - v / 2.0), pos2(1.0, 0.5 + v / 2.0))
                        };
                        lp.image(tex.id(), cell, uv, white(a * opacity));
                    }
                }
                // outside the trim dims
                let (xa, xb) = (x_of(ta).clamp(line.left(), line.right()), x_of(tb).clamp(line.left(), line.right()));
                let dim = Color32::from_black_alpha((150.0 * edit_k * opacity) as u8);
                lp.rect_filled(Rect::from_min_max(line.min, pos2(xa, line.bottom())), 0.0, dim);
                lp.rect_filled(Rect::from_min_max(pos2(xb, line.top()), line.max), 0.0, dim);
                let keep = Rect::from_min_max(pos2(xa, line.top()), pos2(xb, line.bottom()));
                painter.rect_stroke(keep, 3.0, Stroke::new(2.0, white(edit_k * opacity)), egui::StrokeKind::Inside);
            }
            let mut clip = line.expand(1.0);
            clip.set_right(played.right());
            painter
                .with_clip_rect(clip.intersect(painter.clip_rect()))
                .rect_filled(line, rounding, white(opacity * (1.0 - edit_k)));
            if edit_k > 0.01 {
                // the handles drop in from above: lollipops on stems down the strip
                let pop = ((edit_k - 0.25) / 0.75).clamp(0.0, 1.0);
                let pop = 1.0 - (1.0 - pop).powi(3);
                let drop = (1.0 - pop) * -26.0;
                for t in [ta, tb] {
                    let x = x_of(t).clamp(line.left(), line.right());
                    let top = line.top() - 16.0 + drop;
                    let stem = Rect::from_min_max(pos2(x - 2.0, top), pos2(x + 2.0, line.bottom()));
                    let sh = Color32::from_black_alpha((110.0 * pop * opacity) as u8);
                    painter.rect_filled(stem.expand(1.0), 2.0, sh);
                    painter.circle_filled(pos2(x, top), 7.5, sh);
                    painter.rect_filled(stem, 2.0, white(pop * opacity));
                    painter.circle_filled(pos2(x, top), 6.5, white(pop * opacity));
                }
                // the playhead: a thin pill just past the strip's edges
                let xp = line.left() + line.width() * frac;
                let ph = Rect::from_min_max(pos2(xp - 1.75, line.top() - 5.0), pos2(xp + 1.75, line.bottom() + 5.0));
                painter.rect_filled(ph.expand(1.0), 3.0, Color32::from_black_alpha((120.0 * edit_k * opacity) as u8));
                painter.rect_filled(ph, 2.5, white(edit_k * opacity));
                // the length it will have
                painter.text(
                    pos2(track.center().x, line.top() - 15.0 + drop * 0.5),
                    Align2::CENTER_BOTTOM,
                    format!("{:.1}s", tb - ta),
                    FontId::new(14.0, egui::FontFamily::Proportional),
                    white(edit_k * opacity),
                );
            }
            // hover preview position
            if let (Some(p), true) = (pointer, resp.hovered() && self.scrub.is_none() && edit_k < 0.01) {
                let hx = p.x.clamp(line.left(), line.right());
                let mut ghost = line;
                ghost.set_right(hx);
                if hx > played.right() {
                    let mut clip = line.expand(1.0);
                    clip.set_left(played.right());
                    clip.set_right(hx);
                    painter
                        .with_clip_rect(clip.intersect(painter.clip_rect()))
                        .rect_filled(
                            line,
                            rounding,
                            Color32::from_white_alpha((60.0 * opacity) as u8),
                        );
                }
                let tip = fmt_time(to_time(p.x), dur);
                painter.text(
                    pos2(hx, line.top() - 12.0),
                    Align2::CENTER_BOTTOM,
                    tip,
                    font.clone(),
                    col,
                );
                if self.hover_preview {
                    if let Some(path) = st.path.clone() {
                        let pv = self.preview.get_or_insert_with(|| Preview::new(&ctx));
                        if let Some(tex) = pv.get(&ctx, &path, to_time(p.x), dur) {
                            let s = tex.resolution_vec2();
                            let size = s * (160.0 / s.x.max(s.y).max(1.0));
                            let half = size.x / 2.0 + 4.0;
                            let cx = hx.clamp(rect.left() + half, rect.right() - half);
                            let r = Rect::from_center_size(
                                pos2(cx, line.top() - 34.0 - size.y / 2.0),
                                size,
                            );
                            painter.rect_filled(
                                r.expand(2.0),
                                6.0,
                                Color32::from_black_alpha((200.0 * opacity) as u8),
                            );
                            painter.add(Shape::Rect(
                                egui::epaint::RectShape::filled(r, 5.0, white(opacity))
                                    .with_texture(
                                        tex.id(),
                                        Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
                                    ),
                            ));
                        }
                    }
                }
            }
            if resp.hovered() || self.scrub.is_some() {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            }
        }
        out
    }

    fn keys(&mut self, ctx: &egui::Context, player: &mut VideoPlayer, now: f64) {
        let mut wake = false;
        ctx.input(|i| {
            for ev in &i.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = ev
                {
                    wake = true;
                    match key {
                        Key::Space | Key::K => player.toggle_pause(),
                        Key::J => player.seek_relative(-10.0),
                        Key::L => player.seek_relative(10.0),
                        Key::ArrowLeft if modifiers.shift => player.seek_relative(-5.0),
                        Key::ArrowRight if modifiers.shift => player.seek_relative(5.0),
                        Key::Comma => player.frame_step(false),
                        Key::Period => player.frame_step(true),
                        Key::M => {
                            let m = player.state().muted;
                            player.set_muted(!m)
                        }
                        Key::ArrowUp => {
                            let v = player.state().volume;
                            player.set_volume(v + 5.0)
                        }
                        Key::ArrowDown => {
                            let v = player.state().volume;
                            player.set_volume(v - 5.0)
                        }
                        Key::B => self.hidden = !self.hidden,
                        Key::Home => player.seek(0.0, true),
                        _ => wake = false,
                    }
                }
            }
        });
        if wake {
            self.last_activity = now;
        }
    }
}

/// Convenience: paints the video letterboxed into `rect` and the chrome on top.
pub fn video_ui(
    ui: &mut egui::Ui,
    player: &mut VideoPlayer,
    controls: &mut Controls,
    rect: Rect,
) -> ControlsOutput {
    let fitted = player.fit_rect(rect);
    player.paint(ui.painter(), fitted);
    controls.ui(ui, player, rect)
}

pub fn fmt_time(t: f64, total: f64) -> String {
    let s = t.max(0.0).floor() as u64;
    if total >= 3600.0 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn white(a: f32) -> Color32 {
    Color32::from_white_alpha((255.0 * a.clamp(0.0, 1.0)) as u8)
}

fn scrim(painter: &egui::Painter, rect: Rect, a: f32) {
    let h = SCRIM_H.min(rect.height());
    let top = rect.bottom() - h;
    let mut mesh = egui::Mesh::default();
    let steps = 8;
    for k in 0..=steps {
        let t = k as f32 / steps as f32;
        let yy = top + h * t;
        let alpha = (t * t * (3.0 - 2.0 * t)) * 0.62 * a;
        let c = Color32::from_black_alpha((255.0 * alpha) as u8);
        mesh.colored_vertex(pos2(rect.left(), yy), c);
        mesh.colored_vertex(pos2(rect.right(), yy), c);
        if k > 0 {
            let b = (k * 2) as u32;
            mesh.add_triangle(b - 2, b - 1, b);
            mesh.add_triangle(b - 1, b + 1, b);
        }
    }
    painter.add(Shape::mesh(mesh));
}

/// Segoe Fluent Icons (or MDL2 Assets) glyphs, as in the rest of the app.
const I_PLAY: &str = "\u{E768}";
const I_PAUSE: &str = "\u{E769}";
const I_REPLAY: &str = "\u{E72C}";
const I_MUTE: &str = "\u{E74F}";
const I_VOL: [&str; 3] = ["\u{E993}", "\u{E994}", "\u{E995}"];

fn glyph(p: &egui::Painter, c: Pos2, g: &str, size: f32, col: Color32) {
    p.text(c, Align2::CENTER_CENTER, g, FontId::new(size, egui::FontFamily::Name("icons".into())), col);
}

/// The speaker: crossed out when muted, else with one to three waves.
fn speaker_glyph(muted: bool, volume: f64) -> &'static str {
    if muted {
        I_MUTE
    } else if volume <= 33.0 {
        I_VOL[0]
    } else if volume <= 66.0 {
        I_VOL[1]
    } else {
        I_VOL[2]
    }
}

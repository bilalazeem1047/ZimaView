//! Zoom, pan, swipe and pinch: the mouse wheel, the touchpad and drags in the viewer.

use super::*;

impl App {
    /// How far a zoomed photo can move from centre each way.
    pub(super) fn pan_max(&self, canvas: Rect, size: Vec2) -> Vec2 {
        let Some(s) = self.view.scale else { return Vec2::ZERO };
        ((bbox(size, self.rot.target) * s - canvas.size()) * 0.5).max(Vec2::ZERO)
    }

    /// A gesture begins on the photo: note which edges it already rests at.
    pub(super) fn begin_zoom_gesture(&mut self, canvas: Rect, img: Option<(Vec2, f32)>) {
        self.zg = None;
        let (Some(_), Some((size, _))) = (self.view.scale, img) else { return };
        let max = self.pan_max(canvas, size);
        let p = self.view.pan;
        let e = 0.75;
        self.zg = Some(ZoomGesture {
            edge: [p.x >= max.x - e, p.x <= -max.x + e, p.y >= max.y - e, p.y <= -max.y + e],
            start_pan: p,
            acc: Vec2::ZERO,
            decided: false,
        });
    }

    /// Move a zoomed photo by `d`. Returns true when the gesture instead
    /// left the photo (it now pages / opens the info card / closes).
    pub(super) fn zoomed_move(&mut self, d: Vec2, pinching: bool, src: Src) -> bool {
        // (a gesture that zoomed in from fit pans freely, edges included)
        let mut g = self.zg.unwrap_or(ZoomGesture { edge: [false; 4], start_pan: self.view.pan, acc: Vec2::ZERO, decided: true });
        g.acc += d;
        if pinching {
            g.decided = true;
        }
        if !g.decided && g.acc.length() > 6.0 {
            g.decided = true;
            let a = g.acc;
            let info_up = self.info.target > 0.5 || self.info.value > 0.02;
            let exit = if a.x.abs() > a.y.abs() {
                (a.x > 0.0 && g.edge[0]) || (a.x < 0.0 && g.edge[1])
            } else {
                (a.y > 0.0 && (g.edge[2] || info_up)) || (a.y < 0.0 && g.edge[3])
            };
            if exit {
                // undo the little it moved and hand the move on
                self.view.pan = g.start_pan;
                self.pan_over = Vec2::ZERO;
                self.snap_view = true;
                self.zg = Some(g);
                let now = Instant::now();
                if a.x.abs() > a.y.abs() {
                    self.slide_live = Some(src);
                    self.slide_base = None;
                    self.slide_turn = Vec2::ZERO;
                    let dx = if src == Src::Pad { a.x * tune::TP_SLIDE_GAIN } else { a.x };
                    self.slide_move(dx);
                    if src == Src::Wheel {
                        self.wheel_hist.clear();
                        self.wheel_hist.push((now, a.x));
                    }
                } else if a.y < 0.0 || info_up {
                    self.info_live = Some(src);
                    self.info_hist.clear();
                    self.info_move(a.y);
                    if src == Src::Wheel {
                        self.info_hist.push((now, a.y));
                    }
                } else {
                    self.swipe_live = Some(src);
                    self.swipe = true;
                    self.swipe_dy = 0.0;
                    self.swipe_move(a);
                }
                return true;
            }
        }
        self.zg = Some(g);
        // pan, stretching past the edges (where they are at this zoom)
        let max = self
            .view
            .scale
            .map(|s| ((bbox(self.last_size, self.rot.target) * s - self.last_canvas) * 0.5).max(Vec2::ZERO))
            .unwrap_or(Vec2::ZERO);
        let raw = self.view.pan + self.pan_over + d;
        let p = raw.clamp(-max, max);
        self.pan_over = raw - p;
        self.view.pan = p;
        self.snap_view = true;
        if self.pan_over != Vec2::ZERO || self.pan_over_src.is_some() {
            let b = rubber(self.pan_over);
            self.band[0].set(b.x);
            self.band[1].set(b.y);
        }
        if self.pan_over != Vec2::ZERO {
            self.pan_over_src = Some((src, Instant::now()));
        }
        false
    }

    /// Let go of a stretched zoomed photo: it springs back to its edge.
    pub(super) fn release_pan_over(&mut self) {
        self.pan_over = Vec2::ZERO;
        self.pan_over_src = None;
        for s in &mut self.band {
            s.target = 0.0;
        }
    }

    pub(super) fn clamp_pan(&mut self, canvas: Rect, size: Vec2) {
        let Some(s) = self.view.scale else {
            self.view.pan = Vec2::ZERO;
            return;
        };
        let shown = bbox(size, self.rot.target) * s;
        let max = ((shown - canvas.size()) * 0.5).max(Vec2::ZERO);
        let p = self.view.pan.clamp(-max, max);
        // a glide stops at the edge it runs into, with a little bounce
        if p.x != self.view.pan.x {
            self.band[0].velocity += self.pan_vel.x * 0.6;
            self.pan_vel.x = 0.0;
        }
        if p.y != self.view.pan.y {
            self.band[1].velocity += self.pan_vel.y * 0.6;
            self.pan_vel.y = 0.0;
        }
        self.view.pan = p;
    }

    /// Zoom about a screen point, keeping that point fixed on the image.
    pub(super) fn zoom_at(&mut self, canvas: Rect, fit: f32, factor: f32, at: Pos2) {
        let old = self.view.scale.unwrap_or(fit);
        let new = (old * factor).clamp(fit.min(0.05), 32.0);
        let anchor = at - canvas.center() - self.view.pan;
        self.view.pan -= anchor * (new / old - 1.0);
        self.view.scale = if (new - fit).abs() < 1e-3 || new < fit { None } else { Some(new) };
        if self.view.scale.is_none() {
            self.view.pan = Vec2::ZERO;
        }
    }

    /// After a finger lifts, Windows moves the mouse cursor to where it
    /// was, which would leave a hover look (and a tooltip) stuck there.
    /// Until a real mouse or the touchpad moves, mouse moves are dropped
    /// and the pointer counts as gone. Input that has a finger in it
    /// passes untouched, so taps and drags work as before.
    pub(super) fn hover_gate(&mut self, raw: &mut egui::RawInput) {
        let mut touch = false;
        for e in &raw.events {
            if let egui::Event::Touch { id, phase, .. } = e {
                touch = true;
                match phase {
                    egui::TouchPhase::Start => {
                        if !self.fingers.contains(&id.0) {
                            self.fingers.push(id.0);
                        }
                    }
                    egui::TouchPhase::End | egui::TouchPhase::Cancel => self.fingers.retain(|f| *f != id.0),
                    egui::TouchPhase::Move => {}
                }
            }
        }
        if touch || !self.fingers.is_empty() || tv_touchpad::mouse_now() {
            self.pointer_gone = false;
            return;
        }
        raw.events.retain(|e| !matches!(e, egui::Event::PointerMoved(_)));
        if !self.pointer_gone {
            self.pointer_gone = true;
            raw.events.push(egui::Event::PointerGone);
        }
    }

    /// A card open over everything that takes all input.
    pub(super) fn overlay_open(&self) -> bool {
        self.settings_open || self.picker.open || self.lock.typing() || self.meta.flyout_open() || self.placing.is_some()
    }

    /// How far up Set Location is, 0..1.
    pub(super) fn place_up(&self) -> f32 {
        self.placing.as_ref().map_or(0.0, |p| p.shown())
    }

    /// Mouse wheel and touchpad scrolling. Over the photo: a wheel notch
    /// zooms, a touchpad swipe drags the photo sideways (or pans when
    /// zoomed). Over the filmstrip: both scrub it, snapping to a photo.
    pub(super) fn wheel(&mut self, ctx: &egui::Context, canvas: Rect, bar: Rect, img: Option<(Vec2, f32)>) {
        let now = Instant::now();
        let pointer = ctx.pointer_latest_pos().unwrap_or(canvas.center());
        let events: Vec<(MouseWheelUnit, Vec2, egui::Modifiers)> = ctx.input(|i| {
            i.raw
                .events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::MouseWheel { unit, delta, modifiers, .. } => Some((*unit, *delta, *modifiers)),
                    _ => None,
                })
                .collect()
        });
        for (unit, delta, mods) in events {
            if mods.ctrl || mods.command || self.confirm {
                continue; // ctrl+wheel arrives as zoom_delta
            }
            let notch = match unit {
                MouseWheelUnit::Page => true,
                MouseWheelUnit::Point => false,
                MouseWheelUnit::Line => {
                    let frac = delta.x.fract() != 0.0 || delta.y.fract() != 0.0;
                    if frac {
                        self.wheel_frac_at = Some(now);
                    }
                    !frac && self.wheel_frac_at.is_none_or(|t| now - t > Duration::from_millis(400))
                }
            };
            let gap = (now - self.wheel_last).as_secs_f32();
            self.wheel_last = now;
            let pts = match unit {
                MouseWheelUnit::Point => delta,
                MouseWheelUnit::Line => delta * tune::LINE_PTS,
                MouseWheelUnit::Page => delta * canvas.height(),
            };
            if gap > 0.18 || self.wheel_target.is_none() {
                // touchpad swipes up/down are always the photo's (escape, info),
                // even over the filmstrip or the seek bar
                let vertical = !notch && pts.y.abs() > pts.x.abs();
                let on_strip = !vertical && self.chrome.value > 0.5 && bar.contains(pointer);
                let on_track = !vertical
                    && self.vid_path.is_some()
                    && self.controls.track_rect().is_some_and(|r| r.expand2(Vec2::new(0.0, 10.0)).contains(pointer));
                self.wheel_target = Some(if on_track {
                    WheelTarget::Scrub
                } else if on_strip {
                    WheelTarget::Strip
                } else {
                    WheelTarget::Media
                });
                self.slide_vel = 0.0;
                self.strip_vel = 0.0;
                if !notch {
                    self.begin_zoom_gesture(canvas, img);
                }
            }
            match self.wheel_target {
                Some(WheelTarget::Scrub) => {
                    if let Some(p) = self.video.as_mut() {
                        // a wheel notch = 2% of the bar; a touchpad scrubs the way
                        // the fingers move sideways (up/down does nothing here)
                        let d = if notch {
                            let d = if pts.x.abs() >= pts.y.abs() { -pts.x } else { -pts.y };
                            d.signum() * self.controls.track_rect().map_or(10.0, |r| r.width() * 0.02)
                        } else {
                            pts.x
                        };
                        if d != 0.0 {
                            self.controls.nudge_with(ctx, p, d, tune::SCRUB_GAIN, tune::SCRUB_ACCEL);
                        }
                    }
                }
                Some(WheelTarget::Strip) => {
                    if notch {
                        let steps = -(delta.y + delta.x).signum() * (delta.y + delta.x).abs().round().max(1.0);
                        let n = self.files.len();
                        let t = (self.strip.target.round() + steps).clamp(0.0, (n - 1) as f32);
                        self.strip_live = None;
                        self.set_idx(t as usize, false);
                        self.strip.target = t;
                        self.scrub_at = Some(now);
                    } else {
                        let d = pts.x;
                        if self.strip_live != Some(Src::Wheel) {
                            self.wheel_hist.clear();
                        }
                        self.strip_live = Some(Src::Wheel);
                        self.strip_move(-d / STEP);
                        self.wheel_hist.push((now, -d / STEP));
                    }
                }
                Some(WheelTarget::Media) => {
                    let info_up = self.info.target > 0.5 || self.info.value > 0.02;
                    if notch {
                        if let (Some((_, fit)), false) = (img, info_up) {
                            self.zoom_at(canvas, fit, 1.2f32.powf(delta.y + delta.x), pointer);
                        }
                    } else if self.view.scale.is_some() && self.slide_live.is_none() && self.swipe_live.is_none() && self.info_live.is_none() {
                        self.zoomed_move(pts, false, Src::Wheel);
                    } else if self.info_live == Some(Src::Wheel)
                        || (self.slide_live.is_none()
                            && self.swipe_live.is_none()
                            && self.info_live.is_none()
                            && pts.y.abs() > pts.x.abs()
                            && (pts.y < 0.0 || self.info.target > 0.5 || self.info.value > 0.02))
                    {
                        // up opens the info sheet; while it is up, down closes it
                        if self.info_live != Some(Src::Wheel) {
                            self.info_hist.clear();
                        }
                        self.info_live = Some(Src::Wheel);
                        self.info_move(pts.y);
                        self.info_hist.push((now, pts.y));
                    } else if self.swipe_live == Some(Src::Wheel) || (self.slide_live.is_none() && pts.y > 0.0 && pts.y > pts.x.abs() * 1.2) {
                        self.swipe_live = Some(Src::Wheel);
                        self.swipe = true;
                        self.swipe_move(pts);
                    } else if pts.x.abs() > pts.y.abs() || self.slide_live.is_some() {
                        if self.slide_live != Some(Src::Wheel) {
                            self.wheel_hist.clear();
                        }
                        self.slide_live = Some(Src::Wheel);
                        self.slide_base = None;
                        self.slide_turn = Vec2::ZERO;
                        self.slide_move(pts.x);
                        self.wheel_hist.push((now, pts.x));
                    }
                }
                None => {}
            }
        }
        // Windows sends touchpad scrolls as plain wheel messages with no
        // finger-down/lift info, so a short silence counts as release. The
        // release velocity only counts movement from the last 100 ms: a
        // finger that stopped and is still resting gives none.
        let quiet = self.wheel_last.elapsed() > Duration::from_millis(45);
        if quiet && self.wheel_target == Some(WheelTarget::Scrub) && self.tp_target != Some(WheelTarget::Scrub) {
            if let Some(p) = self.video.as_mut() {
                self.controls.end_nudge(p);
            }
        }
        if quiet && self.swipe_live == Some(Src::Wheel) && self.wheel_last.elapsed() > Duration::from_millis(120) {
            self.release_swipe();
        }
        if quiet && self.info_live == Some(Src::Wheel) && self.wheel_last.elapsed() > Duration::from_millis(120) {
            // movement in the 100 ms before the fingers went quiet
            let cutoff = self.info_hist.last().map_or(now, |e| e.0) - Duration::from_millis(100);
            let moved: f32 = self.info_hist.iter().filter(|(t, _)| *t >= cutoff).map(|(_, d)| d).sum();
            self.info_hist.clear();
            self.release_info(moved / 0.1);
        }
        if quiet && (self.slide_live == Some(Src::Wheel) || self.strip_live == Some(Src::Wheel)) {
            let cutoff = now - Duration::from_millis(100);
            let moved: f32 = self.wheel_hist.iter().filter(|(t, _)| *t >= cutoff).map(|(_, d)| d).sum();
            let v = moved / 0.1;
            self.wheel_hist.clear();
            if self.slide_live == Some(Src::Wheel) {
                self.release_slide(v);
            } else {
                self.release_strip(v, true);
            }
        }
        self.wheel_hist.retain(|(t, _)| now.duration_since(*t) < Duration::from_millis(300));
    }

    /// Precision touchpad (DirectManipulation): the photo or filmstrip
    /// follows the fingers exactly and is released the moment they lift.
    pub(super) fn touchpad(&mut self, canvas: Rect, bar: Rect, img: Option<(Vec2, f32)>) {
        fn major(v: Vec2) -> f32 {
            if v.x.abs() >= v.y.abs() {
                v.x
            } else {
                v.y
            }
        }
        for e in std::mem::take(&mut self.tp_events) {
            match e {
                TpEvent::Begin { pos } => {
                    if self.confirm {
                        self.tp_target = None;
                        continue;
                    }
                    let on_strip = self.chrome.value > 0.5 && bar.contains(pos);
                    let on_track = self.vid_path.is_some()
                        && self.controls.track_rect().is_some_and(|r| r.expand2(Vec2::new(0.0, 10.0)).contains(pos));
                    self.tp_target = Some(if on_track {
                        WheelTarget::Scrub
                    } else if on_strip {
                        WheelTarget::Strip
                    } else {
                        WheelTarget::Media
                    });
                    self.tp_at = pos;
                    self.tp_acc = Vec2::ZERO;
                    self.tp_locked = false;
                    self.info_hist.clear();
                    self.tp_scale_acc = 1.0;
                    self.tp_pinched = false;
                    self.zoom_vel = 0.0;
                    // zoomed in, or not yet settled back at fit (zoom still
                    // easing out, or springing back from a rubber-band of a
                    // zoomed pinch): this pinch never escapes
                    let settling = img.is_some_and(|(_, fit)| self.disp_scale.value > fit * 1.01);
                    self.tp_started_zoomed = self.view.scale.is_some() || settling || (self.tp_started_zoomed && self.pinch_out.value < 0.995);
                    self.pan_vel = Vec2::ZERO;
                    self.swipe_live = None;
                    self.begin_zoom_gesture(canvas, img);
                    if on_track {
                        continue;
                    }
                    // fingers down catch whatever is still gliding
                    if on_strip {
                        self.strip_live = Some(Src::Pad);
                        self.strip.target = self.strip.value;
                        self.strip.velocity = 0.0;
                    } else if self.view.scale.is_none() && self.slide.value.abs() > 0.5 {
                        self.slide_live = Some(Src::Pad);
                        self.slide_base = None;
                        self.slide_turn = Vec2::ZERO;
                        self.slide.target = self.slide.value;
                        self.slide.velocity = 0.0;
                    }
                }
                TpEvent::Pan { delta, scale } => {
                    // Over the filmstrip or seek bar the first few points decide:
                    // sideways scrubs them, up/down is the photo's (escape, info).
                    let mut delta = delta;
                    if matches!(self.tp_target, Some(WheelTarget::Scrub | WheelTarget::Strip)) && !self.tp_locked {
                        self.tp_acc += delta;
                        if self.tp_acc.length() < 6.0 {
                            continue;
                        }
                        self.tp_locked = true;
                        if self.tp_acc.y.abs() > self.tp_acc.x.abs() {
                            if self.strip_live == Some(Src::Pad) {
                                self.release_strip(0.0, true);
                            }
                            self.tp_target = Some(WheelTarget::Media);
                            delta = self.tp_acc;
                            self.tp_acc = Vec2::ZERO;
                        } else {
                            delta = Vec2::new(self.tp_acc.x, 0.0);
                        }
                    }
                    match self.tp_target {
                    Some(WheelTarget::Scrub) => {
                        if let Some(p) = self.video.as_mut() {
                            // the playhead follows the fingers sideways
                            if delta.x != 0.0 {
                                self.controls.nudge_with(&self.ctx, p, delta.x, tune::SCRUB_GAIN, tune::SCRUB_ACCEL);
                            }
                        }
                    }
                    Some(WheelTarget::Strip) => {
                        self.strip_live = Some(Src::Pad);
                        self.strip_move(-delta.x * tune::TP_STRIP_GAIN / STEP);
                    }
                    Some(WheelTarget::Media) => {
                        // Pinch and pan arrive together in one gesture and are both
                        // applied every event (zoom about the fingers, then move).
                        self.tp_acc += delta;
                        self.tp_scale_acc *= scale;
                        if self.tp_scale_acc.ln().abs() > 0.035 {
                            self.tp_pinched = true;
                        }
                        let pinching = self.tp_pinched;
                        if pinching {
                            // a swipe that turns into a pinch lets go of what it
                            // started (it springs back) and becomes the zoom
                            if self.slide_live == Some(Src::Pad) {
                                self.slide_live = None;
                                self.slide.target = 0.0;
                            }
                            if self.swipe_live == Some(Src::Pad) {
                                self.swipe_live = None;
                                self.swipe = false;
                                self.swipe_dy = 0.0;
                                self.pinch_out.target = 1.0;
                                for s in &mut self.pinch_pan {
                                    s.target = 0.0;
                                }
                            }
                            if self.info_live == Some(Src::Pad) {
                                self.release_info(0.0);
                            }
                        }
                        let at = self.touch_anchor.unwrap_or(self.tp_at);
                        // no zooming while the info card is up
                        let info_up = self.info.target > 0.5 && self.info_live.is_none();
                        if (scale - 1.0).abs() > 1e-4 && self.slide_live.is_none() && self.swipe_live.is_none() && self.info_live.is_none() && !info_up {
                            if let Some((_, fit)) = img {
                                let shrinking = self.pinch_out.value < 0.999;
                                if self.view.scale.is_none() && (scale < 1.0 || shrinking) {
                                    // Below fit the photo follows the fingers. A pinch that
                                    // began zoomed in only rubber-bands (stiffer, never
                                    // closes); one that began at fit escapes on lift.
                                    let stiff = self.tp_started_zoomed || !self.can_escape();
                                    let s = if stiff { scale.powf(0.45) } else { scale };
                                    let lo = if stiff { 0.6 } else { 0.25 };
                                    let v = (self.pinch_out.value * s).clamp(lo, 1.0);
                                    self.pinch_out.set(v);
                                    if v >= 1.0 && scale > 1.0 {
                                        self.zoom_at(canvas, fit, scale, at);
                                    }
                                } else {
                                    self.zoom_at(canvas, fit, scale, at);
                                }
                                // zoomed in at any point of this gesture: pinching back
                                // out only rubber-bands, it never closes
                                if self.view.scale.is_some_and(|s| s > fit * 1.02) {
                                    self.tp_started_zoomed = true;
                                }
                                self.snap_view = true;
                            }
                        }
                        if delta != Vec2::ZERO {
                            let info_up = self.info.target > 0.5 || self.info.value > 0.02;
                            if self.info_live.is_some() {
                                self.info_move(delta.y);
                            } else if self.swipe_live.is_some() {
                                self.swipe_move(delta);
                            } else if self.pinch_out.value < 0.999 {
                                for (s, d) in self.pinch_pan.iter_mut().zip([delta.x, delta.y]) {
                                    s.set(s.value + d);
                                }
                            } else if self.slide_live == Some(Src::Pad) {
                                if !self.slide_turn(delta, Src::Pad) {
                                    self.slide_move(delta.x * tune::TP_SLIDE_GAIN);
                                }
                            } else if self.view.scale.is_some() {
                                // any direction, any time, also mid-pinch (off an
                                // edge it was already at, it pages / opens / closes)
                                self.zoomed_move(delta, pinching, Src::Pad);
                            } else if !pinching
                                && !self.tp_started_zoomed
                                && self.tp_acc.length() > 6.0
                                && ((-self.tp_acc.y > self.tp_acc.x.abs() * 1.2) || (info_up && self.tp_acc.y.abs() > self.tp_acc.x.abs()))
                            {
                                // up opens the info sheet; while it is up, down closes it
                                self.info_live = Some(Src::Pad);
                                self.info_move(self.tp_acc.y);
                            } else if !pinching
                                && !self.tp_started_zoomed
                                && self.tp_acc.length() > 6.0
                                && self.tp_acc.y > self.tp_acc.x.abs() * 1.2
                            {
                                // a clear swipe down at fit starts closing
                                self.swipe_live = Some(Src::Pad);
                                self.swipe = true;
                                self.swipe_dy = 0.0;
                                self.swipe_move(self.tp_acc);
                            } else if !pinching && self.tp_acc.length() > 6.0 && self.tp_acc.x.abs() > self.tp_acc.y.abs() * 0.6 {
                                // a clear sideways swipe at fit pages photos
                                self.slide_live = Some(Src::Pad);
                                self.slide_base = None;
                                self.slide_turn = Vec2::ZERO;
                                self.slide_move(self.tp_acc.x * tune::TP_SLIDE_GAIN);
                            }
                        }
                    }
                    None => {}
                    }
                }
                TpEvent::Lift { velocity } => {
                    if self.info_live == Some(Src::Pad) {
                        self.release_info(velocity.y);
                    }
                    if self.tp_target == Some(WheelTarget::Scrub) {
                        if let Some(p) = self.video.as_mut() {
                            self.controls.end_nudge(p);
                        }
                    }
                    if self.strip_live == Some(Src::Pad) {
                        self.release_strip(-major(velocity) * tune::TP_STRIP_GAIN / STEP, true);
                    }
                    if self.slide_live == Some(Src::Pad) {
                        self.release_slide(velocity.x * tune::TP_SLIDE_GAIN);
                    }
                    if self.swipe_live == Some(Src::Pad) {
                        self.release_swipe();
                    }
                    // a zoomed photo keeps gliding the way it was thrown
                    // (one stretched past an edge springs back instead)
                    let stretched = self.pan_over != Vec2::ZERO;
                    if self.pan_over_src.is_some_and(|(s, _)| s == Src::Pad) {
                        self.release_pan_over();
                    }
                    if self.tp_target == Some(WheelTarget::Media) && self.view.scale.is_some() && self.pinch_out.value >= 0.999 {
                        let v = velocity.clamp(Vec2::splat(-6000.0), Vec2::splat(6000.0));
                        if !stretched && v.length() > 60.0 {
                            self.pan_vel = v;
                            self.pan_g.start();
                        }
                        // and keeps zooming the way it was pinched (also
                        // while an edge springs back)
                        if let Some(z) = self.tp_zoom_release.filter(|z| self.tp_pinched && z.abs() > 0.4) {
                            self.zoom_vel = z.clamp(-8.0, 8.0);
                            self.zoom_g.start();
                            self.zoom_anchor = self.touch_anchor.unwrap_or(self.tp_at);
                        }
                    }
                    self.release_pinch();
                }
                TpEvent::End => {
                    if self.tp_target == Some(WheelTarget::Scrub) {
                        if let Some(p) = self.video.as_mut() {
                            self.controls.end_nudge(p);
                        }
                    }
                    if self.strip_live == Some(Src::Pad) {
                        self.release_strip(0.0, true);
                    }
                    if self.slide_live == Some(Src::Pad) {
                        self.release_slide(0.0);
                    }
                    if self.swipe_live == Some(Src::Pad) {
                        self.release_swipe();
                    }
                    if self.info_live == Some(Src::Pad) {
                        self.release_info(0.0);
                    }
                    if self.pan_over_src.is_some_and(|(s, _)| s == Src::Pad) {
                        self.release_pan_over();
                    }
                    self.release_pinch();
                    self.tp_target = None;
                }
            }
        }
    }

    /// Info sheet follows the fingers (`dy` > 0 = down = closing).
    pub(super) fn info_move(&mut self, dy: f32) {
        let h = self.info_h.max(80.0);
        let v = self.info.value - dy / h;
        // a little give past fully open
        let v = if v > 1.0 { 1.0 + (v - 1.0) * 0.5 } else { v };
        self.info.set(v.clamp(0.0, 1.08));
    }

    /// Let go of the sheet: a flick decides, otherwise whichever is nearer.
    pub(super) fn release_info(&mut self, vel: f32) {
        self.info_live = None;
        let open = if vel < -350.0 {
            true
        } else if vel > 350.0 {
            false
        } else {
            self.info.value > 0.4
        };
        self.info.target = if open { 1.0 } else { 0.0 };
    }

    /// Swipes during the open animation act on the photo flying open (never
    /// on the grid behind it): down pulls it back toward its cell, letting go
    /// finishes opening or closes it.
    /// Read the precision touchpad (DirectManipulation). In the viewer its
    /// raw events drive the photo gestures; everywhere else they become
    /// point-precise wheel events at about 1:1 with the fingers, plus a
    /// momentum tail from the real lift velocity, so grids, lists, sheets and
    /// the map all scroll the same way (see `tune`).
    pub(super) fn touchpad_input(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let now = Instant::now();
        let dt = now.duration_since(self.tp_last).as_secs_f32().min(0.05);
        self.tp_last = now;
        let Some(tp) = self.tp.as_mut() else { return };
        tp.set_enabled(!self.confirm);
        let evs = tp.poll(ctx.pixels_per_point());
        // a pinch's speed at the lift, for the zoom to glide on
        let mut zoom_release = None;
        for e in &evs {
            match e {
                TpEvent::Begin { .. } => {
                    self.tp_zoom_hist.clear();
                    self.tp_zoom_vel = 0.0;
                }
                TpEvent::Pan { scale, .. } if (scale - 1.0).abs() > 1e-4 => {
                    self.tp_zoom_hist.push((now, scale.max(1e-3).ln()));
                    self.tp_zoom_hist.retain(|(t, _)| now.duration_since(*t) < Duration::from_millis(300));
                }
                TpEvent::Lift { .. } => {
                    zoom_release = Some(zoom_speed(&self.tp_zoom_hist, now));
                    self.tp_zoom_hist.clear();
                }
                _ => {}
            }
        }
        self.tp_zoom_release = zoom_release;
        if self.mode == Mode::Viewer && !self.viewer_page_up() && !self.overlay_open() {
            self.tp_scroll.begin();
            self.tp_events = evs;
            return;
        }
        self.tp_events.clear();
        let modifiers = ctx.input(|i| i.modifiers);
        let wheel = |delta: Vec2, phase: egui::TouchPhase, source: egui::MouseWheelSource| egui::Event::MouseWheel {
            unit: MouseWheelUnit::Point,
            delta,
            modifiers,
            phase,
            source,
        };
        for e in evs {
            match e {
                TpEvent::Begin { .. } => {
                    // DirectManipulation can report a short "gesture" of its
                    // own right after a lift (recentring): only fingers that
                    // move, or stay down, stop the glide
                    self.tp_down = Some(now);
                    raw.events.push(wheel(Vec2::ZERO, egui::TouchPhase::Start, egui::MouseWheelSource::Trackpad));
                }
                TpEvent::Pan { delta, scale } => {
                    if self.tp_down.take().is_some() {
                        self.tp_scroll.begin();
                    }
                    if (scale - 1.0).abs() > 1e-4 {
                        raw.events.push(egui::Event::Zoom(scale));
                    }
                    let d = self.tp_scroll.pan(delta, dt);
                    if d != Vec2::ZERO {
                        raw.events.push(wheel(d, egui::TouchPhase::Move, egui::MouseWheelSource::Trackpad));
                    }
                }
                TpEvent::Lift { velocity } => {
                    if self.tp_down.take().is_none() || velocity.length() > tune::MOMENTUM_MIN {
                        self.tp_scroll.lift(velocity);
                    }
                    if let Some(v) = zoom_release.filter(|v| v.abs() > 0.4) {
                        self.tp_zoom_vel = v.clamp(-8.0, 8.0);
                        self.tp_zoom_g.start();
                    }
                    raw.events.push(wheel(Vec2::ZERO, egui::TouchPhase::End, egui::MouseWheelSource::Trackpad));
                }
                TpEvent::End => self.tp_down = None,
            }
        }
        if self.tp_down.is_some_and(|t| now.duration_since(t) > Duration::from_millis(120)) {
            // fingers resting on the pad catch the glide
            self.tp_down = None;
            self.tp_scroll.begin();
        }
        if let Some(d) = self.tp_scroll.momentum(dt) {
            raw.events.push(wheel(d, egui::TouchPhase::Move, egui::MouseWheelSource::Momentum));
        }
        // a pinch's zoom carries on a little after the lift (a grid steps
        // through its cell sizes); fingers down again stop it
        if self.tp_zoom_vel != 0.0 {
            if self.tp_down.is_some() {
                self.tp_zoom_vel = 0.0;
            } else {
                raw.events.push(egui::Event::Zoom((self.tp_zoom_vel * dt).exp()));
                self.tp_zoom_vel *= self.tp_zoom_g.decay(tune::GLIDE_ZOOM, dt);
                if self.tp_zoom_vel.abs() < 0.15 {
                    self.tp_zoom_vel = 0.0;
                }
                ctx.request_repaint();
            }
        }
    }

    pub(super) fn hero_gesture(&mut self) {
        let wheel = std::mem::take(&mut self.hero_wheel);
        if self.hero.is_none() {
            // landed mid-gesture: the viewer takes the rest of it from here
            if !self.hero_tp.is_empty() {
                let mut evs = std::mem::take(&mut self.hero_tp);
                if self.mode == Mode::Viewer {
                    evs.append(&mut self.tp_events);
                    self.tp_events = evs;
                }
            }
        } else if self.hero.as_ref().is_some_and(|h| !h.closing) && self.hero_live.is_none() {
            // remember where the gesture going on began
            for e in &self.tp_events {
                match e {
                    TpEvent::Begin { .. } => self.hero_tp = vec![*e],
                    TpEvent::End => self.hero_tp.clear(),
                    _ => {}
                }
            }
            let pinch = self.tp_events.iter().any(|e| matches!(e, TpEvent::Pan { scale, .. } if (scale - 1.0).abs() > 0.004));
            if pinch && !self.hero_tp.is_empty() {
                // the photo lands now and the pinch zooms it from here
                self.hero = None;
                self.fade.set(1.0);
                let mut evs = std::mem::take(&mut self.hero_tp);
                evs.extend(self.tp_events.drain(..).filter(|e| !matches!(e, TpEvent::Begin { .. })));
                self.tp_events = evs;
                return;
            }
        } else {
            self.hero_tp.clear();
        }
        let tp = if self.hero.is_some() { std::mem::take(&mut self.tp_events) } else { Vec::new() };
        let now = Instant::now();
        let span = 0.6 * self.last_full.height().max(1.0);
        let Some(h) = self.hero.as_mut() else {
            self.hero_live = None;
            return;
        };
        if h.closing {
            self.hero_live = None;
            return;
        }
        let mut release: Option<f32> = None;
        let mut moves: Vec<(Src, Vec2)> = wheel.into_iter().map(|d| (Src::Wheel, d)).collect();
        for e in tp {
            match e {
                TpEvent::Pan { delta, .. } => moves.push((Src::Pad, delta)),
                TpEvent::Lift { velocity } if self.hero_live == Some(Src::Pad) => release = Some(velocity.y),
                TpEvent::End if self.hero_live == Some(Src::Pad) => release = Some(release.unwrap_or(0.0)),
                _ => {}
            }
        }
        for (src, d) in moves {
            if self.hero_live.is_none() {
                if d.y > 0.0 && d.y > d.x.abs() {
                    self.hero_live = Some(src);
                    self.hero_hist.clear();
                } else {
                    continue;
                }
            }
            if self.hero_live != Some(src) {
                continue;
            }
            h.t.set((h.t.value - d.y / span).clamp(0.0, 1.0));
            self.hero_hist.push((now, d.y));
        }
        if self.hero_live == Some(Src::Wheel) && self.hero_wheel_last.is_some_and(|t| t.elapsed() > Duration::from_millis(120)) {
            let cutoff = self.hero_hist.last().map_or(now, |e| e.0) - Duration::from_millis(100);
            release = Some(self.hero_hist.iter().filter(|(t, _)| *t >= cutoff).map(|(_, d)| d).sum::<f32>() / 0.1);
        }
        if let Some(v) = release {
            self.hero_live = None;
            self.hero_hist.clear();
            if h.t.value < 0.85 || v > 300.0 {
                h.closing = true;
                h.t.target = 0.0;
            } else {
                h.t.target = 1.0;
            }
        }
    }

    pub(super) fn slide_move(&mut self, dx: f32) {
        let n = self.files.len();
        let edge = (self.slide.value + dx > 0.0 && self.idx == 0) || (self.slide.value + dx < 0.0 && self.idx + 1 >= n);
        let dx = if edge { dx * 0.3 } else { dx };
        let w = self.slide_w;
        self.slide.value += dx;
        // past halfway the neighbour becomes current (by mouse or finger one
        // swipe pages at most one item; lift and swipe again for the next)
        let base = *self.slide_base.get_or_insert(self.idx);
        let one = !matches!(self.slide_live, Some(Src::Pad | Src::Wheel));
        while self.slide.value < -0.5 * w && self.idx + 1 < n && (!one || self.idx < base + 1) {
            self.set_idx(self.idx + 1, true);
        }
        while self.slide.value > 0.5 * w && self.idx > 0 && (!one || self.idx + 1 > base) {
            self.set_idx(self.idx - 1, true);
        }
        self.slide.value = self.slide.value.clamp(-0.6 * w, 0.6 * w);
        self.slide.target = self.slide.value;
        self.slide.velocity = 0.0;
    }

    pub(super) fn release_slide(&mut self, vel: f32) {
        // the touchpad glides through as many photos as the throw carries
        let pad = matches!(self.slide_live, Some(Src::Pad | Src::Wheel));
        self.slide_live = None;
        let (v, w, n) = (self.slide.value, self.slide_w, self.files.len() as isize);
        let vel = vel.clamp(-12000.0, 12000.0);
        // project where the flick would coast to (a touchpad throw, damped)
        let coast = if pad { tune::glide_distance(vel, tune::GLIDE_PAN) * tune::TP_FLICK } else { vel * 0.35 };
        let mut k = (-(v + coast) / w).round() as isize;
        // a short swipe is enough: an eighth of the width, or any real flick
        if k == 0 && (v < -0.12 * w || (vel < -350.0 && v < 0.0)) {
            k = 1;
        } else if k == 0 && (v > 0.12 * w || (vel > 350.0 && v > 0.0)) {
            k = -1;
        }
        // by mouse or finger: one swipe, one item (swipe again, even
        // mid-glide, for the next)
        let base = self.slide_base.take().unwrap_or(self.idx) as isize;
        let at = self.idx as isize;
        let k = if pad { k } else { k.clamp(base - 1 - at, base + 1 - at).clamp(-1, 1) };
        let k = k.clamp(-at, n - 1 - at);
        for _ in 0..k.abs() {
            self.go(k.signum());
        }
        self.slide.target = 0.0;
        self.slide.velocity = if k == 0 { 0.0 } else { vel };
    }

    pub(super) fn strip_move(&mut self, d: f32) {
        let max = (self.files.len().max(1) - 1) as f32;
        let v = self.strip.value;
        let d = if (v + d < 0.0) || (v + d > max) { d * 0.3 } else { d };
        self.strip.value = (v + d).clamp(-1.0, max + 1.0);
        self.strip.target = self.strip.value;
        self.strip.velocity = 0.0;
        self.strip_coast = false;
        let r = self.strip.value.round().clamp(0.0, max) as usize;
        if r != self.idx {
            self.set_idx(r, false);
            self.scrub_at = Some(Instant::now());
        }
    }

    /// `glide`: a touchpad throw (its friction grows as it goes).
    pub(super) fn release_strip(&mut self, vel: f32, glide: bool) {
        self.strip_live = None;
        let max = (self.files.len().max(1) - 1) as f32;
        // coast like a flicked list: ~0.35 s of glide at the release speed
        let vel = vel.clamp(-160.0, 160.0);
        let coast = if glide { tune::glide_distance(vel, tune::GLIDE_PAN) } else { vel * 0.35 };
        let t = (self.strip.value + coast).round().clamp(0.0, max);
        // the viewer follows the strip through every item it passes
        // (`follow_strip`), not straight to where it will land
        self.strip.target = t;
        self.strip.velocity = vel;
        self.strip_coast = true;
        self.follow_strip();
    }

    /// A sideways swipe at fit that turns clearly up or down becomes that
    /// gesture instead (up: info, down: close); the photo in view stays.
    pub(super) fn slide_turn(&mut self, d: Vec2, src: Src) -> bool {
        self.slide_turn = self.slide_turn * 0.8 + d;
        let t = self.slide_turn;
        if self.view.scale.is_some() || t.y.abs() < 20.0 || t.y.abs() < t.x.abs() * 3.0 {
            return false;
        }
        self.slide_live = None;
        self.slide_base = None;
        self.slide.target = 0.0;
        self.slide.velocity = 0.0;
        let info_up = self.info.target > 0.5 || self.info.value > 0.02;
        if t.y < 0.0 || info_up {
            self.info_live = Some(src);
            self.info_move(t.y);
        } else {
            self.swipe_live = Some(src);
            self.swipe = true;
            self.swipe_dy = 0.0;
            self.swipe_move(t);
        }
        true
    }

    /// Each frame: a coasting filmstrip takes the viewer through each item
    /// as it passes the middle.
    pub(super) fn follow_strip(&mut self) {
        if !self.strip_coast || self.strip_live.is_some() {
            self.strip_coast = false;
            return;
        }
        let max = (self.files.len().max(1) - 1) as f32;
        let r = self.strip.value.round().clamp(0.0, max) as usize;
        if r != self.idx {
            let t = self.strip.target;
            self.set_idx(r, false);
            self.strip.target = t;
            self.scrub_at = Some(Instant::now());
        }
        if (self.strip.value - self.strip.target).abs() < 0.02 && self.strip.velocity.abs() < 0.05 {
            self.strip_coast = false;
        }
    }

    /// In the viewer, each frame: a pinched zoom gliding on after the lift.
    pub(super) fn zoom_glide(&mut self, canvas: Rect, img: Option<(Vec2, f32)>, dt: f32) {
        if self.zoom_vel == 0.0 {
            return;
        }
        let Some((_, fit)) = img else {
            self.zoom_vel = 0.0;
            return;
        };
        self.zoom_at(canvas, fit, (self.zoom_vel * dt).exp(), self.zoom_anchor);
        self.snap_view = true;
        self.ctx.request_repaint();
        self.zoom_vel *= self.zoom_g.decay(tune::GLIDE_ZOOM, dt);
        // (back at fit, or barely moving: done)
        if self.zoom_vel.abs() < 0.15 || self.view.scale.is_none() {
            self.zoom_vel = 0.0;
        }
    }

    /// Fingers left after pinching a fitted photo smaller: close it, or spring back.
    pub(super) fn release_pinch(&mut self) {
        if self.pinch_out.value >= 0.999 || self.swipe_live.is_some() {
            return;
        }
        if self.pinch_out.value < PINCH_CLOSE && !self.tp_started_zoomed && self.can_escape() {
            self.close_viewer();
        } else {
            self.pinch_out.target = 1.0;
            for s in &mut self.pinch_pan {
                s.target = 0.0;
            }
        }
    }

    /// Pinch zoom, drag (pan when zoomed, swipe otherwise), click to hide
    /// the UI, double-click to zoom.
    pub(super) fn gestures(&mut self, ctx: &egui::Context, resp: &egui::Response, canvas: Rect, img: Option<(Vec2, f32)>) {
        let pointer = ctx.pointer_latest_pos().unwrap_or(canvas.center());
        let (zoom_delta, multi, vel) = ctx.input(|i| (i.zoom_delta(), i.multi_touch(), i.pointer.velocity()));
        if self.confirm {
            return;
        }
        self.hold(ctx, resp);
        if let Some((_, fit)) = img {
            // two-finger touchscreen gestures arrive as touchpad events (see
            // `touch_events`); this is ctrl+wheel
            let info_up = self.info.target > 0.5 || self.info.value > 0.02;
            if multi.is_none() && self.touches.len() < 2 && (zoom_delta - 1.0).abs() > 1e-4 && !info_up {
                self.zoom_at(canvas, fit, zoom_delta, pointer);
                self.snap_view = true;
            }
        }
        // Mouse / one-finger drag at fit, like the touchpad: the first few
        // points decide. Sideways pages, down closes, up opens the info sheet
        // (down closes it again while it is up). A press held long enough
        // to drag the file out isn't one.
        let armed = self.hold.as_ref().is_some_and(|h| h.played);
        if multi.is_none() && self.touches.len() < 2 && !armed {
            if resp.drag_started() {
                self.drag_acc = Vec2::ZERO;
                self.drag_axis = false;
                self.begin_zoom_gesture(canvas, img);
            }
            if resp.dragged() {
                let d = resp.drag_delta();
                let leaving = self.info_live == Some(Src::Drag) || self.swipe_live == Some(Src::Drag) || self.slide_live == Some(Src::Drag);
                if self.view.scale.is_some() && !leaving {
                    if self.zoomed_move(d, false, Src::Drag) {
                        self.drag_axis = true;
                    }
                } else if !self.drag_axis {
                    self.drag_acc += d;
                    if self.drag_acc.length() > 6.0 {
                        self.drag_axis = true;
                        let a = self.drag_acc;
                        let info_up = self.info.target > 0.5 || self.info.value > 0.02;
                        if a.y.abs() > a.x.abs() * 1.2 && (a.y < 0.0 || info_up) {
                            self.info_live = Some(Src::Drag);
                            self.info_move(a.y);
                        } else if a.y.abs() > a.x.abs() * 1.2 {
                            self.swipe_live = Some(Src::Drag);
                            self.swipe = true;
                            self.swipe_dy = 0.0;
                            self.swipe_move(a);
                        } else {
                            self.slide_live = Some(Src::Drag);
                            self.slide_base = None;
                            self.slide_turn = Vec2::ZERO;
                            self.slide_move(a.x);
                        }
                    }
                } else if self.info_live == Some(Src::Drag) {
                    self.info_move(d.y);
                } else if self.swipe_live == Some(Src::Drag) {
                    self.swipe_move(d);
                } else if self.slide_live == Some(Src::Drag) && !self.slide_turn(d, Src::Drag) {
                    self.slide_move(d.x);
                }
            }
        }
        if resp.drag_stopped() {
            if self.pan_over_src.is_some_and(|(s, _)| s == Src::Drag) {
                self.release_pan_over();
            }
            if self.slide_live == Some(Src::Drag) {
                self.release_slide(vel.x);
            }
            if self.info_live == Some(Src::Drag) {
                self.release_info(vel.y);
            }
            if self.swipe_live == Some(Src::Drag) {
                // a quick flick down closes even if it was short
                if vel.y > 900.0 {
                    self.swipe_dy = self.swipe_dy.max(0.2 * self.last_full.height());
                }
                self.release_swipe();
            }
            self.drag_axis = false;
        }
        // right-click: the "..." menu, at the cursor. A held finger opens it
        // too, unless the hold did something (a Live Photo playing, 2x)
        let hold_did = self.hold_used && self.current().is_some_and(|p| self.motion.contains_key(p) || tv_video::is_video_path(p));
        let held_menu = resp.long_touched() && !hold_did;
        if (held_menu || crate::touch::right_clicked(ctx, resp)) && self.hero.is_none() {
            self.menu_at = resp.interact_pointer_pos();
            self.menu.reset();
            self.menu.open = true;
            return;
        }
        if resp.clicked() && self.hold_used {
            // the press was a hold (played the Live Photo / dragged out)
            return;
        }
        if resp.clicked() && (self.info.target > 0.5 || self.menu.open) {
            // a click on the photo puts the sheet / menu away
            self.info.target = 0.0;
            self.menu.open = false;
            return;
        }
        if resp.double_clicked() {
            self.pending_click = None;
            if let Some((_, fit)) = img {
                if self.view.scale.is_some() {
                    self.view = View::default();
                } else {
                    // 100%, or twice the fit for photos smaller than the window
                    let target = if fit < 0.95 { 1.0 } else { fit * 2.0 };
                    self.zoom_at(canvas, fit, target / fit, pointer);
                }
            }
        } else if resp.clicked() {
            // wait to see whether this becomes a double-click
            self.pending_click = Some(Instant::now());
        }
    }
}

/// A pinch's speed at the lift (ln scale per second) from its last 80 ms
/// before the fingers' last move.
fn zoom_speed(hist: &[(Instant, f32)], now: Instant) -> f32 {
    let Some(&(last, _)) = hist.last() else { return 0.0 };
    if now.duration_since(last) > Duration::from_millis(120) {
        return 0.0;
    }
    let w = 0.08;
    hist.iter().filter(|(t, _)| last.duration_since(*t).as_secs_f32() <= w).map(|(_, l)| l).sum::<f32>() / w
}

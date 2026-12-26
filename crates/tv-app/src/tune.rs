//! How scrolling and gestures feel, in one place.
//!
//! The precision touchpad is read through DirectManipulation everywhere
//! (finger-down, finger-lift, real velocity). Outside the photo viewer its
//! moves are turned into point-precise wheel events at about 1:1 with the
//! fingers, plus a momentum tail that starts from the real lift velocity and
//! decays exponentially (see `TpScroll`). Grids, the map and sheets all read
//! those events, so they share one feel.

use eframe::egui::Vec2;

/// A mouse wheel notch in a grid or list, in points (animated, not a jump).
pub const NOTCH_PTS: f32 = 110.0;
/// One "line" of precision-touchpad scrolling when it arrives as wheel
/// messages (DirectManipulation unavailable): Windows already accelerates it.
pub const FRACT_LINE_PTS: f32 = 28.0;
/// Viewer wheel line, for the gestures that still read raw wheel lines.
pub const LINE_PTS: f32 = 50.0;

/// Touchpad scroll gain at slow speeds: the content follows the fingers.
pub const TP_GAIN: f32 = 1.0;
/// Extra gain reached only on fast flicks (so long distances need fewer
/// swipes), eased in between these finger speeds (points/s).
pub const TP_ACCEL: f32 = 0.35;
pub const TP_ACCEL_FROM: f32 = 900.0;
pub const TP_ACCEL_TO: f32 = 4000.0;
/// Momentum after the fingers lift: decay rate per second (higher stops
/// sooner; iOS "normal" is about 2), and the speeds where it starts / stops.
pub const MOMENTUM_DECAY: f32 = 2.6;
pub const MOMENTUM_MIN: f32 = 90.0;
/// Glides after a touchpad lift (viewer pan and zoom, filmstrip, paging,
/// grid zoom): friction starts light and grows exponentially, so a throw
/// keeps its start and then settles. (Friction per second at the lift,
/// seconds for it to grow e-fold.)
pub const GLIDE_PAN: (f32, f32) = (2.0, 0.25);
pub const GLIDE_ZOOM: (f32, f32) = (3.0, 0.25);

/// Time since a glide's lift; `decay` gives a frame's speed factor.
#[derive(Default, Clone, Copy)]
pub struct Glide {
    t: f32,
}

impl Glide {
    pub fn start(&mut self) {
        self.t = 0.0;
    }

    pub fn decay(&mut self, f: (f32, f32), dt: f32) -> f32 {
        let k = f.0 * (self.t / f.1).exp();
        self.t += dt;
        (-k * dt).exp()
    }
}

/// How far a glide that starts at speed `v` goes.
pub fn glide_distance(v: f32, f: (f32, f32)) -> f32 {
    let (mut g, mut x, mut s, dt) = (Glide::default(), 0.0, 1.0f32, 1.0 / 240.0);
    while s > 0.01 {
        x += s * dt;
        s *= g.decay(f, dt);
    }
    v * x
}

/// Springs that finish a touch or touchpad gesture (they carry the
/// finger's speed, so they are part of how touch feels).
/// Viewer zoom and pan settling after a pinch or drag.
pub const VIEWER_ZOOM: crate::anim::Feel = crate::anim::Feel { response: 0.34, damping: 1.0 };
/// A pinch below fitted size, and the rubber band at the edges, letting go.
pub const PINCH_BACK: crate::anim::Feel = crate::anim::Feel { response: 0.36, damping: 1.0 };
/// A swipe to the next or previous photo settling.
pub const SWIPE: crate::anim::Feel = crate::anim::Feel { response: 0.42, damping: 1.0 };
/// The filmstrip settling on an item.
pub const STRIP: crate::anim::Feel = crate::anim::Feel { response: 0.38, damping: 1.0 };
/// A sheet pulled down and let go.
pub const SHEET_DRAG: crate::anim::Feel = crate::anim::Feel { response: 0.34, damping: 1.0 };
/// Grid cells moving to their new place after a pinch changes columns.
pub const GRID_ZOOM: crate::anim::Feel = crate::anim::Feel { response: 0.34, damping: 1.0 };
pub const MOMENTUM_STOP: f32 = 25.0;
pub const MOMENTUM_MAX: f32 = 6000.0;

/// Viewer: one comfortable swipe pages one photo; the filmstrip glides.
pub const TP_SLIDE_GAIN: f32 = 2.2;
/// Viewer: how far a touchpad flick carries on past the fingers (1 = the
/// full glide). Lower pages fewer photos per throw.
pub const TP_FLICK: f32 = 0.4;
pub const TP_STRIP_GAIN: f32 = 1.15;
/// Video seek from horizontal scrolling over the track: 1 = the playhead
/// moves as far as the fingers; fast moves get up to (1 + accel) times that.
pub const SCRUB_GAIN: f32 = 0.6;
pub const SCRUB_ACCEL: f32 = 1.5;

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Touchpad gain for a finger speed (points/s): 1:1 when slow, a little more on flicks.
pub fn tp_gain(speed: f32) -> f32 {
    TP_GAIN + TP_ACCEL * smoothstep(TP_ACCEL_FROM, TP_ACCEL_TO, speed)
}

/// Turns DirectManipulation moves into wheel deltas with a momentum tail.
#[derive(Default)]
pub struct TpScroll {
    /// Momentum velocity (points/s); zero when none.
    pub vel: Vec2,
    /// Smoothed finger speed, for the gain.
    speed: f32,
}

impl TpScroll {
    /// Fingers landed: any momentum stops (like touching a gliding list).
    pub fn begin(&mut self) {
        self.vel = Vec2::ZERO;
        self.speed = 0.0;
    }

    /// A finger move of `d` points over `dt` seconds: the wheel delta to send.
    pub fn pan(&mut self, d: Vec2, dt: f32) -> Vec2 {
        self.vel = Vec2::ZERO;
        let v = d.length() / dt.max(1.0 / 240.0);
        self.speed += (v - self.speed) * 0.35;
        d * tp_gain(self.speed)
    }

    /// Fingers lifted at `velocity` (points/s): start the momentum tail.
    pub fn lift(&mut self, velocity: Vec2) {
        let v = velocity * tp_gain(velocity.length());
        self.vel = if v.length() < MOMENTUM_MIN {
            Vec2::ZERO
        } else if v.length() > MOMENTUM_MAX {
            v.normalized() * MOMENTUM_MAX
        } else {
            v
        };
    }

    /// The momentum delta for this frame (None once it has stopped).
    pub fn momentum(&mut self, dt: f32) -> Option<Vec2> {
        if self.vel == Vec2::ZERO {
            return None;
        }
        let d = self.vel * dt;
        self.vel *= (-MOMENTUM_DECAY * dt).exp();
        if self.vel.length() < MOMENTUM_STOP {
            self.vel = Vec2::ZERO;
        }
        Some(d)
    }
}

/// Press and hold on a photo: after this long (s) a Live Photo plays, and
/// moving the pointer lifts a copy off to drag out of the app.
pub const HOLD_PLAY: f32 = 0.25;
/// How long the copy takes to shrink to the pointer (s).
pub const LIFT_T: f32 = 0.14;
/// Long side of the dragged copy (points).
pub const LIFT_SIZE: f32 = 150.0;
/// Its rounded corners, as part of its long side.
pub const LIFT_ROUND: f32 = 0.07;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_moves_are_one_to_one() {
        assert!((tp_gain(200.0) - 1.0).abs() < 1e-6);
        assert!(tp_gain(5000.0) <= 1.0 + TP_ACCEL + 1e-6);
    }

    #[test]
    fn momentum_decays_and_stops() {
        let mut s = TpScroll::default();
        s.lift(Vec2::new(0.0, 1500.0));
        let mut total = 0.0;
        let mut frames = 0;
        while let Some(d) = s.momentum(1.0 / 60.0) {
            total += d.y;
            frames += 1;
            assert!(frames < 400);
        }
        // a 1500 pt/s flick glides roughly v/decay
        assert!(total > 400.0 && total < 700.0, "{total}");
        s.lift(Vec2::new(0.0, 40.0));
        assert!(s.momentum(1.0 / 60.0).is_none());
    }
}

//! Spring physics for every animation in the app. A spring keeps its
//! velocity when its target changes, so interrupted gestures stay fluid.
//! With Windows' "Animation effects" off, springs jump to their target.
//! Also the shared progress ring (the app's one spinner).

use std::sync::atomic::{AtomicBool, Ordering};

/// How a spring moves: seconds for one undamped swing (smaller is
/// snappier), and damping (1.0 no overshoot, under 1.0 a little bounce).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Feel {
    pub response: f32,
    pub damping: f32,
}

/// Switches, menus, small pop-ups.
pub const QUICK: Feel = Feel { response: 0.22, damping: 0.9 };
/// Cards that grow in with a hint of bounce (confirm cards, flyouts).
pub const POP: Feel = Feel { response: 0.28, damping: 0.86 };
/// Bars, chrome, fades of controls.
pub const STANDARD: Feel = Feel { response: 0.34, damping: 1.0 };
/// Larger things settling: sidebar, info panel, pushes between pages.
pub const SETTLE: Feel = Feel { response: 0.36, damping: 1.0 };
/// Sheets and whole-screen moves.
pub const SHEET: Feel = Feel { response: 0.42, damping: 1.0 };
/// Rotating a photo: a little overshoot at the end of the turn.
pub const TURN: Feel = Feel { response: 0.42, damping: 0.92 };
/// Selection ticks popping in.
pub const BOUNCE: Feel = Feel { response: 0.36, damping: 0.76 };
/// Following a slider or drag closely.
pub const TRACK: Feel = Feel { response: 0.12, damping: 1.0 };

static REDUCED: AtomicBool = AtomicBool::new(false);

/// Windows' "Animation effects" setting (off: reduced motion).
pub fn set_reduced_motion(on: bool) {
    REDUCED.store(on, Ordering::Relaxed);
}

pub fn reduced_motion() -> bool {
    REDUCED.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug)]
pub struct Spring {
    pub value: f32,
    pub velocity: f32,
    pub target: f32,
    stiffness: f32,
    damping: f32,
    eps: f32,
}

impl Spring {
    /// `response`: seconds for one undamped oscillation (smaller = snappier).
    /// `damping_ratio`: 1.0 = no overshoot, 0.8 = a hint of bounce.
    /// `eps`: distance that counts as arrived (in the value's own units).
    pub fn new(value: f32, response: f32, damping_ratio: f32, eps: f32) -> Self {
        let k = (std::f32::consts::TAU / response).powi(2);
        Spring { value, velocity: 0.0, target: value, stiffness: k, damping: 2.0 * damping_ratio * k.sqrt(), eps }
    }

    /// A spring with one of the named feels.
    pub fn with(value: f32, feel: Feel, eps: f32) -> Self {
        Self::new(value, feel.response, feel.damping, eps)
    }

    /// Jump to `v` with no motion.
    pub fn set(&mut self, v: f32) {
        self.value = v;
        self.target = v;
        self.velocity = 0.0;
    }

    pub fn settled(&self) -> bool {
        (self.value - self.target).abs() <= self.eps && self.velocity.abs() <= self.eps * 10.0
    }

    /// Advance by `dt` seconds. Returns true while still moving.
    pub fn step(&mut self, dt: f32) -> bool {
        if self.settled() || reduced_motion() {
            self.value = self.target;
            self.velocity = 0.0;
            return false;
        }
        let mut left = dt.min(0.1);
        while left > 0.0 {
            let h = left.min(1.0 / 240.0);
            let a = -self.stiffness * (self.value - self.target) - self.damping * self.velocity;
            self.velocity += a * h;
            self.value += self.velocity * h;
            left -= h;
        }
        true
    }
}

#[derive(Clone, Copy)]
struct Kept {
    s: Spring,
    at: f64,
}

/// A spring egui keeps under `id`, moved toward `target` each frame this
/// is called. The first call starts it at the target.
pub fn animate(ctx: &egui::Context, id: egui::Id, target: f32, feel: Feel, eps: f32) -> f32 {
    let now = ctx.input(|i| i.time);
    let (v, moving) = ctx.data_mut(|d| {
        let k = d.get_temp_mut_or_insert_with(id, || Kept { s: Spring::with(target, feel, eps), at: now });
        k.s.target = target;
        // (after a quiet spell the gap is long: count it as one frame)
        let gap = (now - k.at) as f32;
        k.at = now;
        let moving = k.s.step(if gap > 0.1 { 1.0 / 60.0 } else { gap });
        (k.s.value, moving)
    });
    if moving {
        ctx.request_repaint();
    }
    v
}

/// 0 to 1 as `on` turns on, back to 0 as it turns off.
pub fn animate_bool(ctx: &egui::Context, id: egui::Id, on: bool, feel: Feel) -> f32 {
    animate(ctx, id, if on { 1.0 } else { 0.0 }, feel, 0.002).clamp(0.0, 1.0)
}

/// The app's one progress ring: a faint track with the done part over it
/// (`frac`), or a turning arc while how much is done isn't known (None).
/// `t` fades the track with the rest of its card.
pub fn progress_ring(pc: &egui::Painter, c: egui::Pos2, rad: f32, frac: Option<f32>, now: f64, col: egui::Color32, t: f32) {
    use egui::{Color32, Shape, Stroke, Vec2};
    pc.circle_stroke(c, rad, Stroke::new(2.5, Color32::from_white_alpha(28).gamma_multiply(t)));
    let (a0, sweep) = match frac {
        Some(f) => (-std::f32::consts::FRAC_PI_2, f.clamp(0.02, 1.0) * std::f32::consts::TAU),
        None => ((now * 5.0) as f32, 1.6),
    };
    let k = ((sweep / 0.15) as usize).max(2);
    let pts: Vec<egui::Pos2> = (0..=k).map(|i| c + Vec2::angled(a0 + sweep * i as f32 / k as f32) * rad).collect();
    pc.add(Shape::line(pts, Stroke::new(2.5, col)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settles_on_target() {
        let mut s = Spring::new(0.0, 0.4, 1.0, 0.001);
        s.target = 1.0;
        let mut t = 0.0;
        while s.step(1.0 / 60.0) {
            t += 1.0 / 60.0;
            assert!(t < 3.0, "spring never settled");
        }
        assert_eq!(s.value, 1.0);
        assert!(t > 0.2);
    }

    #[test]
    fn every_feel_settles() {
        for f in [QUICK, POP, STANDARD, SETTLE, SHEET, TURN, BOUNCE, TRACK] {
            let mut s = Spring::with(0.0, f, 0.002);
            s.target = 1.0;
            let mut t = 0.0;
            while s.step(1.0 / 60.0) {
                t += 1.0 / 60.0;
                assert!(t < 3.0, "{f:?} never settled");
            }
        }
    }
}

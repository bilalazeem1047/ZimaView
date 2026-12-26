//! Two-finger pan / zoom recognition from the raw touchpad fingers, after
//! the user's TrackEngine plugin (FGestureTracker).
//!
//! Each step the fingers' motion is split into the translation both fingers
//! share and the spread (half the change in their separation). Both are
//! low-pass filtered as signed velocities, so sensor jitter cancels instead
//! of adding up, and give one ratio R = spread / (translation + spread),
//! 0 = pure pan, 1 = pure zoom. Smoothstep curves turn R into a pan weight
//! and a zoom weight that glide toward their targets; the output is pan and
//! zoom scaled by them. No discrete state: a pan can turn into a zoom (and
//! back) exactly as easily as the other way round, and circling fingers
//! (whose spread wobbles while they travel) stay a pan.

use std::time::Instant;

type V = [f32; 2];

fn sub(a: V, b: V) -> V {
    [a[0] - b[0], a[1] - b[1]]
}
fn add(a: V, b: V) -> V {
    [a[0] + b[0], a[1] + b[1]]
}
fn mul(a: V, k: f32) -> V {
    [a[0] * k, a[1] * k]
}
fn dot(a: V, b: V) -> f32 {
    a[0] * b[0] + a[1] * b[1]
}
fn len(a: V) -> f32 {
    dot(a, a).sqrt()
}
fn lerp(a: V, b: V, t: f32) -> V {
    add(a, mul(sub(b, a), t))
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    if e1 <= e0 {
        return if x < e0 { 0.0 } else { 1.0 };
    }
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

struct Pair {
    centroid: V,
    shared: V,
    spread: f32,
}

fn decompose(a0: V, b0: V, a1: V, b1: V) -> Pair {
    let (va, vb) = (sub(a1, a0), sub(b1, b0));
    let centroid = mul(add(va, vb), 0.5);
    let axis_raw = sub(a0, b0);
    let l = len(axis_raw);
    if l < 1e-6 {
        return Pair { centroid, shared: centroid, spread: 0.0 };
    }
    let axis = mul(axis_raw, 1.0 / l);
    let perp = [-axis[1], axis[0]];
    let (ax_a, ax_b) = (dot(va, axis), dot(vb, axis));
    let (pe_a, pe_b) = (dot(va, perp), dot(vb, perp));
    // along the axis only motion both fingers make the same way is translation
    let shared_ax = if ax_a * ax_b > 0.0 { ax_a.signum() * ax_a.abs().min(ax_b.abs()) } else { 0.0 };
    // across it, opposite motion is rotation (ignored); the average is translation
    let shared = add(mul(axis, shared_ax), mul(perp, (pe_a + pe_b) * 0.5));
    let spread = (len(sub(a1, b1)) - l) * 0.5;
    Pair { centroid, shared, spread }
}

/// Tuning, in the fingers' own unit (mm on the pad).
pub struct Tuning {
    /// Net movement before anything is applied.
    pub threshold: f32,
    /// Pan / zoom balance: above 1 favours zoom, below 1 pan.
    pub balance: f32,
    /// 0..1, how gradual the crossfade between pan and zoom is.
    pub smoothness: f32,
    /// Filtered speed (unit/s) below which R is held (fingers resting).
    pub min_speed: f32,
}

/// TrackEngine's defaults; its units are pad widths, here mm on a ~100 mm pad.
pub const TUNING: Tuning = Tuning { threshold: 2.0, balance: 0.75, smoothness: 1.0, min_speed: 3.0 };

fn target_weights(r: f32, smooth: f32) -> (f32, f32) {
    // pan only -> zoom fades in around 0.3 -> both -> pan fades out around 0.7 -> zoom only
    let w = 0.02 + 0.23 * smooth.clamp(0.0, 1.0);
    let zoom = smoothstep(0.30 - w, 0.30 + w, r);
    let pan = 1.0 - smoothstep(0.70 - w, 0.70 + w, r);
    (pan, zoom)
}

#[derive(Default)]
pub struct Tracker {
    decided: bool,
    started: Option<(V, V, Instant)>,
    prev: Option<(u32, u32, V, V)>,
    last_t: Option<Instant>,
    filt_shared: V,
    filt_spread: f32,
    ratio: f32,
    pub pan_w: f32,
    pub zoom_w: f32,
}

impl Tracker {
    pub fn reset(&mut self) {
        *self = Tracker { ratio: 0.5, ..Default::default() };
    }

    /// Two fingers (ordered by id). Returns (pan, zoom as ln(scale)).
    pub fn process(&mut self, f: [(u32, V); 2], now: Instant, t: &Tuning) -> (V, f32) {
        let (a, b) = (f[0].1, f[1].1);
        let same = self.prev.is_some_and(|(ia, ib, _, _)| ia == f[0].0 && ib == f[1].0);
        if !same {
            if !self.decided {
                self.started = Some((a, b, now));
            }
            self.prev = Some((f[0].0, f[1].0, a, b));
            self.filt_shared = [0.0; 2];
            self.filt_spread = 0.0;
            self.last_t = Some(now);
            return ([0.0; 2], 0.0);
        }
        let (_, _, pa, pb) = self.prev.unwrap();
        let dt = self.last_t.map_or(0.016, |l| now.duration_since(l).as_secs_f32()).clamp(0.002, 0.05);
        self.last_t = Some(now);
        let m = decompose(pa, pb, a, b);
        let (old, cur) = (len(sub(pa, pb)), len(sub(a, b)));
        let zl = if old > 1e-4 && cur > 1e-4 { (cur / old).ln() } else { 0.0 };
        self.prev = Some((f[0].0, f[1].0, a, b));

        if !self.decided {
            let Some((sa, sb, st)) = self.started else {
                self.started = Some((a, b, now));
                return ([0.0; 2], 0.0);
            };
            // net movement since they landed: jitter cancels, only intent remains
            if len(sub(a, sa)).max(len(sub(b, sb))) < t.threshold {
                return ([0.0; 2], 0.0);
            }
            let net = decompose(sa, sb, a, b);
            let ws = net.spread.abs() * t.balance;
            self.ratio = ws / (len(net.shared) + ws).max(1e-9);
            (self.pan_w, self.zoom_w) = target_weights(self.ratio, t.smoothness);
            let (s0, s1) = (len(sub(sa, sb)), len(sub(a, b)));
            let nzl = if s0 > 1e-4 && s1 > 1e-4 { (s1 / s0).ln() } else { 0.0 };
            let el = now.duration_since(st).as_secs_f32().max(0.01);
            self.filt_shared = mul(net.shared, 1.0 / el);
            self.filt_spread = net.spread / el;
            self.decided = true;
            return self.emit(net.centroid, net.shared, nzl);
        }

        // signed velocity filters: jitter averages out, real motion does not
        let alpha = 1.0 - (-dt / 0.06).exp();
        self.filt_shared = lerp(self.filt_shared, mul(m.shared, 1.0 / dt), alpha);
        self.filt_spread += (m.spread / dt - self.filt_spread) * alpha;
        let pan = len(self.filt_shared);
        let sep = self.filt_spread.abs();
        if pan + sep > t.min_speed {
            let ws = sep * t.balance;
            self.ratio = ws / (pan + ws).max(1e-9);
        }
        let (tp, tz) = target_weights(self.ratio, t.smoothness);
        // the weights glide toward their targets
        let tau = 0.015 + 0.12 * t.smoothness;
        let wa = 1.0 - (-dt / tau).exp();
        self.pan_w += (tp - self.pan_w) * wa;
        self.zoom_w += (tz - self.zoom_w) * wa;
        self.emit(m.centroid, m.shared, zl)
    }

    /// Pan follows the raw centre while zoom is off and the shared
    /// translation as zoom fades in (a pinch's own drift isn't also a pan).
    fn emit(&self, centroid: V, shared: V, zl: f32) -> (V, f32) {
        (mul(lerp(centroid, shared, self.zoom_w), self.pan_w), zl * self.zoom_w)
    }
}

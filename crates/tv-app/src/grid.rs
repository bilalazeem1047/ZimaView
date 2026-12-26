//! The one media grid. The Gallery, person pages, month pages and the map's
//! results sheet all draw through `MediaGrid`, so they look and move the same:
//! month sections with centred headers, a sticky header that springs into a
//! bold title and is pushed off by the next month, pinch / Ctrl+wheel to
//! change the column count (a cross-fade anchored on the item under the
//! pointer), notch-smooth wheel and 1:1 touchpad scrolling, and the cell
//! rects the viewer's open / close animation flies between.

use crate::anim::Spring;
use crate::tune;
use eframe::egui::{self, Align2, Color32, FontFamily, FontId, Pos2, Rect, Sense, TouchPhase, Vec2};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use tv_people::MediaRef;
use tv_thumbs::{Thumb, ThumbCache};

pub const GAP: f32 = 3.0;
pub const PAD: f32 = 14.0;
const HEADER_H: f32 = 46.0;
/// Past this many selected, ticks come and go at once (no spring each).
const MANY_SELECTED: usize = 400;
/// Height of the pinned month bar.
const PIN_H: f32 = 44.0;
/// Target cell sizes, smallest to largest (pinch moves between them).
const SIZES: [f32; 6] = [54.0, 82.0, 124.0, 180.0, 260.0, 420.0];
const DEFAULT_LEVEL: usize = 2;
/// One past the sizes: a single column at any window width, each picture
/// in its own shape.
const SINGLE: usize = SIZES.len();
const LEVELS: usize = SIZES.len() + 1;

thread_local! {
    static HIRES: std::cell::RefCell<crate::hires::HiRes> = std::cell::RefCell::new(crate::hires::HiRes::new());
}
/// Pinch this far (factor) to change the column count.
const PINCH_STEP: f32 = 1.22;

pub const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December",
];
const I_CHEVRON: &str = "\u{E76C}";

/// (year, month 1-12) of a unix time read as wall-clock time (pass MediaRef::local).
pub fn year_month(t: i64) -> (i64, u32) {
    let (y, m) = tv_people::data::year_month(t);
    (y as i64, m)
}

/// "This Month" for the current month, "December" in the current year,
/// "June 2025" otherwise.
pub fn month_label((y, m): (i64, u32), this_year: i64) -> String {
    let name = MONTHS[(m.clamp(1, 12) - 1) as usize];
    if (y, m) == this_month() {
        "This Month".to_string()
    } else if y == this_year {
        name.to_string()
    } else {
        format!("{name} {y}")
    }
}

fn this_month() -> (i64, u32) {
    use chrono::Datelike;
    let n = chrono::Local::now();
    (n.year() as i64, n.month())
}

fn this_year() -> i64 {
    crate::info::this_year() as i64
}

/// "0:04", "12:30", "1:02:03".
pub fn fmt_duration(secs: f64) -> String {
    let t = secs.round().max(0.0) as u64;
    let (h, m, s) = (t / 3600, (t / 60) % 60, t % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

// ------------------------------------------------------------ video lengths

const DUR_FILE: &str = "video-lengths.tsv";

/// Video lengths by library ident, shared by every grid. Read in the
/// background (MP4/MOV header, else ffmpeg in the frame helper) and kept in
/// `data/video-lengths.tsv`.
pub struct Durations {
    /// Trimmed items: their kept length, by path (shown on the badge).
    pub trimmed: HashMap<PathBuf, f64>,
    map: HashMap<String, Option<f64>>,
    tx: Sender<(String, PathBuf)>,
    rx: Receiver<(String, Option<f64>)>,
}

impl Durations {
    /// Starts empty: the saved lengths are read on the worker (never on the
    /// window's thread, so a file opened from Explorer shows at once) and
    /// arrive through `pump`.
    pub fn new(ctx: &egui::Context, data: &Path) -> Self {
        let (tx, rx) = duration_worker(ctx.clone(), data.to_path_buf());
        Durations { trimmed: HashMap::new(), map: HashMap::new(), tx, rx }
    }

    /// The length already read for this item, if any.
    pub fn known(&self, ident: &str) -> Option<f64> {
        self.map.get(ident).copied().flatten()
    }

    pub fn pump(&mut self) {
        while let Ok((id, d)) = self.rx.try_recv() {
            self.map.insert(id, d);
        }
    }

    /// Seconds, 0 until it has been read.
    fn get(&mut self, m: &MediaRef) -> f64 {
        if let Some(d) = (!self.trimmed.is_empty()).then(|| self.trimmed.get(&m.path)).flatten() {
            return *d;
        }
        let tx = &self.tx;
        self.map
            .entry(m.ident.clone())
            .or_insert_with(|| {
                let _ = tx.send((m.ident.clone(), m.path.clone()));
                None
            })
            .unwrap_or(0.0)
    }
}

/// Newest request first: what is on screen now is read before what scrolled past.
fn duration_worker(ctx: egui::Context, data: PathBuf) -> (Sender<(String, PathBuf)>, Receiver<(String, Option<f64>)>) {
    let (tx, jobs) = channel::<(String, PathBuf)>();
    let (done, rx) = channel();
    std::thread::spawn(move || {
        use std::io::Write;
        // the lengths read before, handed over first
        let known: HashMap<String, f64> = std::fs::read_to_string(data.join(DUR_FILE))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (k, v) = l.rsplit_once('\t')?;
                Some((k.to_string(), v.parse::<f64>().ok()?))
            })
            .collect();
        for (k, v) in &known {
            if done.send((k.clone(), Some(*v))).is_err() {
                return;
            }
        }
        if !known.is_empty() {
            ctx.request_repaint();
        }
        let mut probe: Option<tv_video::RemoteGrabber> = None;
        let mut stack: Vec<(String, PathBuf)> = Vec::new();
        loop {
            if stack.is_empty() {
                match jobs.recv() {
                    Ok(j) => stack.push(j),
                    Err(_) => return,
                }
            }
            while let Ok(j) = jobs.try_recv() {
                stack.push(j);
            }
            let Some((ident, p)) = stack.pop() else { continue };
            // asked for before the saved lengths had arrived
            if let Some(v) = known.get(&ident) {
                if done.send((ident, Some(*v))).is_err() {
                    return;
                }
                continue;
            }
            let mut d = if tv_core::mp4::is_mp4_family(&p) { tv_core::mp4::duration(&p) } else { None };
            if d.is_none() {
                d = probe.get_or_insert_with(|| tv_video::RemoteGrabber::new(true)).duration(&p);
            }
            if let Some(secs) = d {
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(data.join(DUR_FILE)) {
                    let _ = writeln!(f, "{ident}\t{secs:.3}");
                }
            }
            if done.send((ident, d)).is_err() {
                return;
            }
            ctx.request_repaint();
        }
    });
    (tx, rx)
}

/// A GIF (by its name: they play as motion, still counted as photos).
pub fn is_gif(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("gif"))
}

// ----------------------------------------------------------- hover preview

/// One muted player shared by every grid: the cell under the pointer plays
/// after a short hover (loaded meanwhile).
struct Preview {
    player: Option<tv_video::VideoPlayer>,
    /// (grid, item) it is for.
    owner: Option<(&'static str, i64)>,
    /// When the pointer reached the cell.
    start: f64,
    playing: bool,
    /// Played to its end (no loop): back to the thumbnail until the pointer leaves.
    ended: bool,
    /// Frames shown in a row since it was loaded (a stale frame of the last
    /// file never counts).
    ready: u32,
    /// How much of the video shows over the thumbnail, and the loading ring.
    fade: f32,
    spin: f32,
    /// Frame it was last drawn (not drawn for a frame: it stops).
    pass: u64,
    /// Its file can't be reached (drive unplugged): a warning instead of a ring.
    missing: bool,
    /// Its edit (drawn through it).
    edit: Option<PreviewEdit>,
    /// The cell was held for a look last frame.
    held: bool,
}

thread_local! {
    static PREVIEW: std::cell::RefCell<Preview> = const {
        std::cell::RefCell::new(Preview { player: None, owner: None, start: 0.0, playing: false, ended: false, ready: 0, fade: 0.0, spin: 0.0, pass: 0, missing: false, edit: None, held: false })
    };
}

/// The selection's count pill: how many, or Select All when none.
fn sel_label(n: usize) -> String {
    match n {
        0 => "Select All".to_string(),
        1 => "1 Selected".to_string(),
        _ => format!("{} Selected", tv_people::thousands(n as u32)),
    }
}

/// An edited item's edit, as its hover preview plays it (turned, mirrored,
/// straightened, cropped, trimmed), by the item's own path (a Live Photo's
/// still: its motion plays with it, as in the viewer).
#[derive(Clone, Copy, PartialEq)]
pub struct PreviewEdit {
    pub quarter: u8,
    pub flip: bool,
    /// Degrees clockwise.
    pub angle: f32,
    pub crop: [f32; 4],
    /// Plays only from..to (seconds).
    pub trim: Option<(f64, f64)>,
}

impl PreviewEdit {
    /// Changes the picture (not just the playing range).
    pub fn shapes(&self) -> bool {
        self.flip || !self.quarter.is_multiple_of(4) || self.angle.abs() > 1e-4 || self.crop != [0.0, 0.0, 1.0, 1.0]
    }
}

/// Draws a frame through its edit, covering `cell`: (painter, frame texture,
/// the frame's corners in it, its size in pixels, the edit, cell).
pub type PreviewPaint = fn(&egui::Painter, egui::TextureId, [Pos2; 4], Vec2, &PreviewEdit, Rect);

thread_local! {
    /// Edited videos (by path), and how to draw them.
    static PREVIEW_EDITS: std::cell::RefCell<(HashMap<PathBuf, PreviewEdit>, Option<PreviewPaint>)> = std::cell::RefCell::new((HashMap::new(), None));
    /// The motion players' frame textures (glow), as the app registered them.
    static MOTION_TEX: std::cell::RefCell<HashMap<eframe::glow::Texture, egui::TextureId>> = std::cell::RefCell::new(HashMap::new());
}

/// The edited videos (see `PreviewEdit`) and how to draw one.
pub fn set_preview_edits(edits: HashMap<PathBuf, PreviewEdit>, paint: PreviewPaint) {
    PREVIEW_EDITS.with(|t| *t.borrow_mut() = (edits, Some(paint)));
}

/// The offscreen textures of every motion player the grids own (to
/// register), those that have one yet.
pub fn motion_glow_textures() -> Vec<eframe::glow::Texture> {
    let mut v = Vec::new();
    PREVIEW.with(|pv| v.extend(pv.borrow().player.as_ref().and_then(|p| p.frame_texture()).map(|(t, _)| t)));
    LOOPS.with(|ls| v.extend(ls.borrow().slots.iter().filter_map(|s| s.player.as_ref()?.frame_texture()).map(|(t, _)| t)));
    v
}

/// How the app registered a motion player's texture (None: not yet).
pub fn motion_tex(g: eframe::glow::Texture) -> Option<egui::TextureId> {
    MOTION_TEX.with(|m| m.borrow().get(&g).copied())
}

pub fn set_motion_tex(g: eframe::glow::Texture, id: egui::TextureId) {
    MOTION_TEX.with(|m| m.borrow_mut().insert(g, id));
}

/// Draws a player's frame covering `rect` (cropped to it) with rounded
/// corners: rendered offscreen at about the size it shows, then drawn as a
/// rounded textured rect (the player's own paint can only clip square, which
/// it still does until the app has registered the player's texture).
pub fn paint_rounded(painter: &egui::Painter, p: &mut tv_video::VideoPlayer, rect: Rect, radius: impl Into<egui::CornerRadius>) {
    let vs = p.state().video_size.map(|[w, h]| Vec2::new(w as f32, h as f32)).filter(|v| v.x > 0.0 && v.y > 0.0).unwrap_or(rect.size());
    let k = (rect.width() / vs.x).max(rect.height() / vs.y);
    // the render's size: what shows, in half-octave steps (a growing rect
    // doesn't resize the target every frame), never above the video's own
    let s = (k * painter.ctx().pixels_per_point()).max(1e-3);
    let s = 2f32.powf((s.log2() * 2.0).ceil() / 2.0).min(1.0);
    let px = [((vs.x * s).round() as i32).max(1), ((vs.y * s).round() as i32).max(1)];
    let reg = p.frame_texture_for(px).and_then(|(g, c)| motion_tex(g).map(|t| (t, c)));
    let Some((tex, c)) = reg else {
        p.paint(&painter.with_clip_rect(rect.intersect(painter.clip_rect())), Rect::from_center_size(rect.center(), vs * k));
        return;
    };
    p.paint_offscreen(painter, rect, px);
    // the part of the frame the rect shows (cover fit, centred), in the
    // texture (rows are bottom-up there)
    let (kx, ky) = ((rect.width() / rect.height().max(1e-3) * vs.y / vs.x).min(1.0), (rect.height() / rect.width().max(1e-3) * vs.x / vs.y).min(1.0));
    let (u, v) = (c[1].x, c[0].y);
    let uv = Rect::from_min_max(Pos2::new((1.0 - kx) / 2.0 * u, (1.0 - (1.0 - ky) / 2.0) * v), Pos2::new((1.0 + kx) / 2.0 * u, (1.0 - ky) / 2.0 * v));
    painter.add(egui::Shape::Rect(egui::epaint::RectShape::filled(rect, radius, Color32::WHITE).with_texture(tex, uv)));
}

/// Hover this long on a cell before it plays (it loads meanwhile).
const PREVIEW_DELAY: f64 = 0.15;
/// A press held this long (seconds) starts to grow its cell: moving from
/// then on drags the item out instead of scrolling.
const GROW_AT: f32 = 0.12;
/// …with a mouse or touchpad: later, so a touchpad's tap-and-drag (the
/// finger resting a moment after the second tap) still sweeps a selection.
const GROW_AT_MOUSE: f32 = 0.22;

/// When a press starts to grow, for the pointer in use now.
fn grow_at() -> f32 {
    if tv_touchpad::mouse_now() {
        GROW_AT_MOUSE
    } else {
        GROW_AT
    }
}
/// …and this long opens the look (the cell grew for the time between).
const PEEK_AT: f32 = 0.34;
/// How much bigger the held cell grows before the look opens.
pub(crate) const GROW: f32 = 0.07;

/// Draw the preview's frame covering `cell` (cropped to it, with its corners).
fn paint_preview(painter: &egui::Painter, cell: Rect, radius: impl Into<egui::CornerRadius>) {
    PREVIEW.with(|pv| {
        let mut pv = pv.borrow_mut();
        let edit = pv.edit;
        let Some(p) = pv.player.as_mut() else { return };
        let vs = p.state().video_size.map(|[w, h]| Vec2::new(w as f32, h as f32)).filter(|v| v.x > 0.0 && v.y > 0.0).unwrap_or(cell.size());
        // edited: rendered into the player's texture, drawn through the edit
        let draw = PREVIEW_EDITS.with(|t| t.borrow().1);
        if let (Some(e), Some(draw)) = (edit.filter(|e| e.shapes()), draw) {
            let ppp = painter.ctx().pixels_per_point();
            let px = (vs * (cell.width() / vs.x).max(cell.height() / vs.y) * ppp * 1.6).min(vs);
            p.paint_offscreen(painter, cell, [px.x as i32, px.y as i32]);
            let frame = p.frame_texture().filter(|_| p.has_frame());
            if let Some((tex, uv)) = frame.and_then(|(g, uv)| motion_tex(g).map(|t| (t, uv))) {
                draw(&painter.with_clip_rect(cell.intersect(painter.clip_rect())), tex, uv, vs, &e, cell);
            }
            return;
        }
        paint_rounded(painter, p, cell, radius);
    });
}

/// Where the playing hover preview is (seconds), if one is playing.
fn preview_pos() -> Option<f64> {
    PREVIEW.with(|pv| {
        let pv = pv.borrow();
        if !pv.playing || pv.ended {
            return None;
        }
        // (a trimmed one counts from its trim's start)
        let from = pv.edit.and_then(|e| e.trim).map_or(0.0, |t| t.0);
        pv.player.as_ref().map(|p| (p.state().position - from).max(0.0))
    })
}

// --------------------------------------------------------------- loop slots

/// Most GIF cells looping in place at once.
const MAX_LOOPS: usize = 6;

/// A GIF cell looping in place (cells wider than a third of the screen): its
/// own muted player, from a small pool that is reused.
struct LoopSlot {
    player: Option<tv_video::VideoPlayer>,
    /// (grid, item) it plays for; None: free.
    key: Option<(&'static str, i64)>,
    path: PathBuf,
    /// How much of the video shows over the thumbnail (snaps to 1 once it has
    /// a frame; fades to 0 when the cells get small again).
    fade: f32,
    ready: u32,
    out: bool,
    /// Frame it was last drawn (not drawn for a frame: it stops), stepped, painted.
    pass: u64,
    stepped: u64,
    painted: u64,
}

#[derive(Default)]
struct LoopPool {
    slots: Vec<LoopSlot>,
    /// Items that can't loop (file out of reach, no player), and when it was found.
    miss: HashMap<i64, f64>,
}

thread_local! {
    static LOOPS: std::cell::RefCell<LoopPool> = std::cell::RefCell::new(LoopPool::default());
}

/// Whether item `id` of grid `salt` has a loop slot.
fn loop_has(salt: &'static str, id: i64) -> bool {
    LOOPS.with(|ls| ls.borrow().slots.iter().any(|s| s.key == Some((salt, id))))
}

/// A GIF cell's loop in place: the share of the video over the thumbnail
/// (None: no slot). `claim`: the cell wants to loop now; `calm`: scrolling
/// is slow enough to start one (slots already playing carry on regardless).
fn loop_cell(ctx: &egui::Context, salt: &'static str, m: &MediaRef, claim: bool, calm: bool) -> Option<f32> {
    let pass = ctx.cumulative_pass_nr();
    LOOPS.with(|ls| {
        let mut ls = ls.borrow_mut();
        let ls = &mut *ls;
        let at = match ls.slots.iter().position(|s| s.key == Some((salt, m.id))) {
            Some(i) => i,
            None => {
                if !claim || !calm {
                    return None;
                }
                let now = ctx.input(|i| i.time);
                if ls.miss.get(&m.id).is_some_and(|t| now - *t < 5.0) {
                    return None;
                }
                let free = ls.slots.iter().position(|s| s.key.is_none()).or_else(|| {
                    (ls.slots.len() < MAX_LOOPS).then(|| {
                        ls.slots.push(LoopSlot { player: None, key: None, path: PathBuf::new(), fade: 0.0, ready: 0, out: false, pass: 0, stepped: 0, painted: 0 });
                        ls.slots.len() - 1
                    })
                });
                let Some(i) = free else {
                    // all taken: one a scrolled-away cell let go of is free next frame
                    if ls.slots.iter().any(|s| s.pass != pass) {
                        ctx.request_repaint();
                    }
                    return None;
                };
                // (an edit that reshapes the picture, or a file out of reach, doesn't loop)
                let edit = PREVIEW_EDITS.with(|t| t.borrow().0.get(&m.path).copied());
                if is_held(&m.path) || m.motion.as_deref().is_some_and(is_held) || edit.is_some_and(|e| e.shapes()) || std::fs::metadata(&m.path).is_err() {
                    ls.miss.insert(m.id, now);
                    return None;
                }
                let s = &mut ls.slots[i];
                if s.player.is_none() {
                    match crate::app::new_player(ctx) {
                        Ok(p) => s.player = Some(p),
                        Err(_) => {
                            ls.miss.insert(m.id, now);
                            return None;
                        }
                    }
                }
                let trim = edit.and_then(|e| e.trim);
                if let Some(p) = s.player.as_mut() {
                    p.set_muted(true);
                    p.set_loop(true);
                    p.load_range(&m.path, false, trim.map(|t| t.0), trim.map(|t| t.1));
                }
                s.key = Some((salt, m.id));
                s.path = m.path.clone();
                s.fade = 0.0;
                s.ready = 0;
                s.out = false;
                s.stepped = 0;
                s.painted = 0;
                i
            }
        };
        let s = &mut ls.slots[at];
        s.pass = pass;
        if s.stepped != pass {
            s.stepped = pass;
            let dt = ctx.input(|i| i.stable_dt).min(0.05);
            let Some(p) = s.player.as_mut() else { return None };
            p.poll();
            let st = p.state();
            let frame = p.has_frame() && st.loaded && st.video_size.is_some() && st.path.as_deref() == Some(s.path.as_path());
            s.ready = if frame { s.ready.saturating_add(1) } else if s.ready >= 2 { s.ready } else { 0 };
            if claim {
                s.out = false;
                s.fade = if s.ready >= 2 { 1.0 } else { 0.0 };
            } else {
                // the cells got small: back to the thumbnail (its first frame)
                s.out = true;
                s.fade = (s.fade - dt / 0.22).max(0.0);
            }
            // (keeps the frames coming)
            ctx.request_repaint();
        }
        Some(s.fade)
    })
}

/// Draw a cell's loop slot covering `rect` (once a frame, whichever layer
/// of a zoom gets there first).
fn loop_paint(painter: &egui::Painter, salt: &'static str, id: i64, rect: Rect, radius: impl Into<egui::CornerRadius>) {
    let pass = painter.ctx().cumulative_pass_nr();
    LOOPS.with(|ls| {
        let mut ls = ls.borrow_mut();
        if let Some(s) = ls.slots.iter_mut().find(|s| s.key == Some((salt, id)) && s.painted != pass) {
            s.painted = pass;
            if let Some(p) = s.player.as_mut() {
                paint_rounded(painter, p, rect, radius);
            }
        }
    });
}

thread_local! {
    /// Files being written: no player opens them.
    static HELD: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn is_held(p: &Path) -> bool {
    HELD.with(|h| h.borrow().iter().any(|x| x == p))
}

/// Keep players off `files` (empty: all free again); the previews and loops
/// playing now let go.
pub fn hold_files(files: Vec<PathBuf>) {
    if !files.is_empty() {
        LOOPS.with(|ls| {
            for s in ls.borrow_mut().slots.iter_mut() {
                s.key = None;
                s.fade = 0.0;
                s.ready = 0;
                s.out = false;
                if let Some(p) = s.player.as_mut() {
                    p.stop();
                }
            }
        });
        PREVIEW.with(|pv| {
            let mut pv = pv.borrow_mut();
            pv.owner = None;
            pv.playing = false;
            pv.ended = false;
            pv.fade = 0.0;
            pv.ready = 0;
            if let Some(p) = pv.player.as_mut() {
                p.stop();
            }
        });
    }
    HELD.with(|h| *h.borrow_mut() = files);
}

/// The player showing item `id`'s GIF in a cell (a loop slot, else the hover
/// preview), handed over for good: the viewer opening out of the cell keeps
/// it playing. The grid makes a new one when it needs one.
pub fn take_motion_player(id: i64) -> Option<tv_video::VideoPlayer> {
    let slot = LOOPS.with(|ls| {
        let mut ls = ls.borrow_mut();
        let s = ls.slots.iter_mut().find(|s| s.key.is_some_and(|k| k.1 == id) && s.fade > 0.0 && s.player.as_ref().is_some_and(|p| p.has_frame()))?;
        s.key = None;
        s.fade = 0.0;
        s.ready = 0;
        s.out = false;
        s.player.take()
    });
    if slot.is_some() {
        return slot;
    }
    PREVIEW.with(|pv| {
        let mut pv = pv.borrow_mut();
        if !pv.owner.is_some_and(|o| o.1 == id) || pv.fade <= 0.0 || !pv.player.as_ref().is_some_and(|p| p.has_frame()) {
            return None;
        }
        pv.owner = None;
        pv.playing = false;
        pv.ended = false;
        pv.fade = 0.0;
        pv.ready = 0;
        pv.edit = None;
        pv.player.take()
    })
}

/// A player the viewer no longer needs: the hover preview takes it if it has none.
pub fn give_preview_player(mut p: tv_video::VideoPlayer) {
    p.stop();
    PREVIEW.with(|pv| {
        let mut pv = pv.borrow_mut();
        if pv.player.is_none() {
            pv.player = Some(p);
        }
    });
}

/// The size sort's icon: bars from long to short, an arrow down beside them.
fn paint_size_sort(p: &egui::Painter, c: Pos2, a: f32, col: Color32) {
    let h = 2.4 * a;
    let left = c.x - 8.0 * a;
    for (j, w) in [13.0f32, 9.0, 5.0].iter().enumerate() {
        let y = c.y - 5.5 * a + j as f32 * 5.5 * a;
        p.rect_filled(Rect::from_min_size(Pos2::new(left, y - h / 2.0), Vec2::new(w * a, h)), h / 2.0, col);
    }
    let x = c.x + 8.0 * a;
    let st = egui::Stroke::new(1.6 * a, col);
    p.line_segment([Pos2::new(x, c.y - 7.0 * a), Pos2::new(x, c.y + 6.5 * a)], st);
    p.line_segment([Pos2::new(x - 3.2 * a, c.y + 3.5 * a), Pos2::new(x, c.y + 7.0 * a)], st);
    p.line_segment([Pos2::new(x + 3.2 * a, c.y + 3.5 * a), Pos2::new(x, c.y + 7.0 * a)], st);
}

/// How much of a hover preview is showing right now (0: none).
pub fn preview_shown() -> f32 {
    PREVIEW.with(|pv| {
        let pv = pv.borrow();
        if pv.owner.is_some() { pv.fade } else { 0.0 }
    })
}

/// The viewer opening out of a previewing cell: keep the preview going this
/// frame and draw it into `rect` (the thumbnail crossfades over it).
pub fn preview_paint_into(ctx: &egui::Context, painter: &egui::Painter, rect: Rect, radius: impl Into<egui::CornerRadius>) {
    PREVIEW.with(|pv| pv.borrow_mut().pass = ctx.cumulative_pass_nr());
    paint_preview(painter, rect, radius);
}

/// Whether the hover preview is item `id`'s (in any grid) right now.
pub fn preview_is(id: i64) -> bool {
    PREVIEW.with(|pv| pv.borrow().owner.is_some_and(|o| o.1 == id))
}

/// Whether item `id`'s motion plays in a grid (a loop slot or the hover preview).
pub fn motion_is(id: i64) -> bool {
    preview_is(id) || LOOPS.with(|ls| ls.borrow().slots.iter().any(|s| s.key.is_some_and(|k| k.1 == id)))
}

/// How much of item `id`'s motion shows over its thumbnail (0: none): its loop
/// slot's if it has one, else the hover preview's.
pub fn motion_shown(id: i64) -> f32 {
    let slot = LOOPS.with(|ls| ls.borrow().slots.iter().find(|s| s.key.is_some_and(|k| k.1 == id)).map(|s| s.fade));
    slot.unwrap_or_else(preview_shown)
}

/// Like `preview_paint_into`, for item `id`'s motion wherever it plays (a loop
/// slot, else the hover preview).
pub fn motion_paint_into(ctx: &egui::Context, painter: &egui::Painter, rect: Rect, radius: impl Into<egui::CornerRadius>, id: i64) {
    let pass = ctx.cumulative_pass_nr();
    let radius: egui::CornerRadius = radius.into();
    let done = LOOPS.with(|ls| {
        let mut ls = ls.borrow_mut();
        let Some(s) = ls.slots.iter_mut().find(|s| s.key.is_some_and(|k| k.1 == id)) else { return false };
        s.pass = pass;
        s.painted = pass;
        if let Some(p) = s.player.as_mut() {
            paint_rounded(painter, p, rect, radius);
        }
        true
    });
    if !done {
        preview_paint_into(ctx, painter, rect, radius);
    }
}

/// Call once a frame, after the grids: a preview no grid drew this frame stops.
pub fn preview_tick(ctx: &egui::Context) {
    let pass = ctx.cumulative_pass_nr();
    // a loop no cell drew this frame (scrolled away, page closed), or one
    // that has faded back to its thumbnail, stops and frees its slot
    LOOPS.with(|ls| {
        for s in ls.borrow_mut().slots.iter_mut().filter(|s| s.key.is_some() && (s.pass != pass || (s.out && s.fade <= 0.0))) {
            s.key = None;
            s.fade = 0.0;
            s.ready = 0;
            s.out = false;
            if let Some(p) = s.player.as_mut() {
                p.stop();
            }
        }
    });
    PREVIEW.with(|pv| {
        let mut pv = pv.borrow_mut();
        if pv.owner.is_some() && pv.pass != pass {
            pv.owner = None;
            pv.playing = false;
            if let Some(p) = pv.player.as_mut() {
                p.stop();
            }
        }
    });
}

/// A held cell's size `held` seconds into the press: still until `GROW_AT`,
/// then easing up to `1 + GROW` by `PEEK_AT`.
fn grow_scale(held: f64) -> f32 {
    let g = grow_at();
    let f = ((held as f32 - g) / (PEEK_AT - g)).clamp(0.0, 1.0);
    let f = if crate::anim::reduced_motion() { f.round() } else { f };
    1.0 + GROW * (1.0 - (1.0 - f).powi(3))
}

// ------------------------------------------------------------------ layout

/// A section the host gives (instead of months): its length, key, label,
/// and whether its header has a chevron (`GridEvent::Month((key, 0))`).
pub struct GroupHead {
    pub len: usize,
    pub key: i64,
    pub label: String,
    pub chevron: bool,
}

/// A month: items `start..end` (newest first).
struct Section {
    start: usize,
    end: usize,
    ym: (i64, u32),
    label: String,
    /// Its header has a chevron (when the grid's headers do).
    chev: bool,
}

/// Each item's row in its section, and x (packed layouts).
type Packed = (Arc<[u32]>, Arc<[f32]>);

/// Geometry for one column count. Content y starts at 0 at the top of the
/// scrolled content (above the first header sits `top_pad`).
#[derive(Clone)]
struct Layout {
    cols: usize,
    /// Cell width; `cell_h` its height (the same, but in the single column).
    cell: f32,
    cell_h: f32,
    single: bool,
    /// x of the first column, relative to the area's left.
    left: f32,
    /// Content y of each section's header (shared: the layout is cloned every frame).
    ys: Arc<[f32]>,
    total: f32,
    /// A section's short rows sit in the middle (see `MediaGrid::center_rows`).
    center: bool,
    /// Sets flowed side by side (see `MediaGrid::sets`): each item's row in
    /// its section and x (relative to the area's left).
    packed: Option<Packed>,
}

impl Layout {
    fn new(secs: &[Section], width: f32, size: f32, top: f32, bottom: f32) -> Self {
        let w = (width - PAD * 2.0).max(40.0);
        let cols = ((w + GAP) / (size + GAP)).floor().max(1.0) as usize;
        let cell = (w - GAP * (cols as f32 - 1.0)) / cols as f32;
        Self::build(secs, cols, cell, cell, false, top, bottom)
    }

    /// The single column: full width, each row most of the view's height.
    fn single(secs: &[Section], width: f32, height: f32, top: f32, bottom: f32) -> Self {
        let w = (width - PAD * 2.0).max(40.0);
        let h = (height * 0.82).min(w * 1.3).max(120.0);
        Self::build(secs, 1, w, h, true, top, bottom)
    }

    fn build(secs: &[Section], cols: usize, cell: f32, cell_h: f32, single: bool, top: f32, bottom: f32) -> Self {
        let mut ys = Vec::with_capacity(secs.len());
        let mut y = top;
        for s in secs {
            ys.push(y);
            let rows = (s.end - s.start).div_ceil(cols);
            y += HEADER_H + rows as f32 * (cell_h + GAP);
        }
        Layout { cols, cell, cell_h, single, left: PAD, ys: ys.into(), total: y + PAD + bottom, center: false, packed: None }
    }

    /// Sets (`starts`: where each begins, as item indexes) flowed along the
    /// rows one after another, a gap between sets; a set that fits in a row
    /// isn't split over two. Each row centred.
    fn packed(secs: &[Section], starts: &[usize], width: f32, size: f32, top: f32, bottom: f32) -> Self {
        let w = (width - PAD * 2.0).max(40.0);
        let cols = ((w + GAP) / (size + GAP)).floor().max(1.0) as usize;
        let cell = (w - GAP * (cols as f32 - 1.0)) / cols as f32;
        let n = secs.last().map_or(0, |s| s.end);
        let mut rows = vec![0u32; n];
        let mut xs = vec![0f32; n];
        let set_gap = (cell * 0.4).max(GAP * 3.0);
        let mut ys = Vec::with_capacity(secs.len());
        let mut y = top;
        for s in secs {
            ys.push(y);
            let (mut row, mut x) = (0u32, 0f32);
            let mut row_start = s.start;
            let mut set_ends: Vec<usize> = starts.iter().copied().filter(|&b| b > s.start && b < s.end).collect();
            set_ends.push(s.end);
            let mut i = s.start;
            // centre the row ending before `end`, `x` wide
            let centre = |xs: &mut [f32], a: usize, b: usize, x: f32| {
                let off = ((w - x) / 2.0).max(0.0);
                for v in &mut xs[a..b] {
                    *v += off;
                }
            };
            for end in set_ends {
                let len = end - i;
                let span = len as f32 * (cell + GAP) - GAP;
                if x > 0.0 && x + set_gap + span > w + 0.5 {
                    centre(&mut xs, row_start, i, x);
                    row += 1;
                    x = 0.0;
                    row_start = i;
                } else if x > 0.0 {
                    x += set_gap;
                }
                while i < end {
                    if x > 0.0 && x + cell > w + 0.5 {
                        centre(&mut xs, row_start, i, x - GAP);
                        row += 1;
                        x = 0.0;
                        row_start = i;
                    }
                    rows[i] = row;
                    xs[i] = x;
                    x += cell + GAP;
                    i += 1;
                }
                x -= GAP;
            }
            if i > row_start {
                centre(&mut xs, row_start, i, x);
            }
            let nrows = if s.end > s.start { row as usize + 1 } else { 0 };
            y += HEADER_H + nrows as f32 * (cell + GAP);
        }
        Layout { cols, cell, cell_h: cell, single: false, left: PAD, ys: ys.into(), total: y + PAD + bottom, center: false, packed: Some((rows.into(), xs.into())) }
    }

    /// The items in row `row` of section `s`.
    fn row_items(&self, secs: &[Section], s: usize, row: usize) -> std::ops::Range<usize> {
        if self.packed.is_some() {
            return self.packed_row(secs, s, row);
        }
        let a = (secs[s].start + row * self.cols).min(secs[s].end);
        a..(a + self.cols).min(secs[s].end)
    }

    /// Items `i` of section `s` in row `row` (packed).
    fn packed_row(&self, secs: &[Section], s: usize, row: usize) -> std::ops::Range<usize> {
        let Some((rows, _)) = &self.packed else { return 0..0 };
        let sec = &secs[s];
        let a = sec.start + rows[sec.start..sec.end].partition_point(|r| (*r as usize) < row);
        let b = sec.start + rows[sec.start..sec.end].partition_point(|r| (*r as usize) <= row);
        a..b
    }

    /// Content-space rect of item `i` in section `s` (x relative to the area's left).
    /// How far row `row` of section `s` sits in from the left (centred rows).
    fn row_in(&self, secs: &[Section], s: usize, row: usize) -> f32 {
        if !self.center {
            return 0.0;
        }
        let n = secs[s].end - secs[s].start;
        let in_row = n.saturating_sub(row * self.cols).min(self.cols);
        (self.cols - in_row) as f32 * (self.cell + GAP) / 2.0
    }

    fn cell_rect(&self, secs: &[Section], s: usize, i: usize) -> Rect {
        if let Some((rows, xs)) = &self.packed {
            let min = Pos2::new(self.left + xs[i], self.ys[s] + HEADER_H + rows[i] as f32 * (self.cell_h + GAP));
            return Rect::from_min_size(min, Vec2::new(self.cell, self.cell_h));
        }
        let k = i - secs[s].start;
        let (row, col) = (k / self.cols, k % self.cols);
        let min = Pos2::new(self.left + self.row_in(secs, s, row) + col as f32 * (self.cell + GAP), self.ys[s] + HEADER_H + row as f32 * (self.cell_h + GAP));
        Rect::from_min_size(min, Vec2::new(self.cell, self.cell_h))
    }

    /// Section containing content y (the last one whose header is at or above it).
    fn section_at(&self, y: f32) -> usize {
        self.ys.partition_point(|sy| *sy <= y).saturating_sub(1)
    }

    /// Item under a content-space point, if any.
    fn item_at(&self, secs: &[Section], p: Pos2) -> Option<usize> {
        if secs.is_empty() {
            return None;
        }
        let s = self.section_at(p.y);
        let y = p.y - self.ys[s] - HEADER_H;
        if self.packed.is_some() {
            if y < 0.0 || y % (self.cell_h + GAP) > self.cell_h {
                return None;
            }
            return self.packed_row(secs, s, (y / (self.cell_h + GAP)) as usize).find(|&i| self.cell_rect(secs, s, i).contains(p));
        }
        let x = p.x - self.left - if y >= 0.0 { self.row_in(secs, s, (y / (self.cell_h + GAP)) as usize) } else { 0.0 };
        if y < 0.0 || x < 0.0 {
            return None;
        }
        let (row, col) = ((y / (self.cell_h + GAP)) as usize, (x / (self.cell + GAP)) as usize);
        if col >= self.cols || x - col as f32 * (self.cell + GAP) > self.cell || y - row as f32 * (self.cell_h + GAP) > self.cell_h {
            return None;
        }
        let i = secs[s].start + row * self.cols + col;
        (i < secs[s].end).then_some(i)
    }

    /// Nearest item to a content-space point (for anchoring a pinch).
    fn nearest(&self, secs: &[Section], p: Pos2) -> Option<usize> {
        if secs.is_empty() {
            return None;
        }
        let s = self.section_at(p.y);
        let y = (p.y - self.ys[s] - HEADER_H).max(0.0);
        let row = (y / (self.cell_h + GAP)) as usize;
        if self.packed.is_some() {
            let sec = &secs[s];
            if sec.end == sec.start {
                return None;
            }
            let last = self.packed.as_ref().map_or(0, |p| p.0[sec.end - 1] as usize);
            return self.packed_row(secs, s, row.min(last)).min_by(|a, b| {
                let d = |i: usize| (self.cell_rect(secs, s, i).center().x - p.x).abs();
                d(*a).total_cmp(&d(*b))
            });
        }
        let col = (((p.x - self.left) / (self.cell + GAP)).max(0.0) as usize).min(self.cols - 1);
        let i = secs[s].start + row * self.cols + col;
        Some(i.min(secs[s].end - 1))
    }

    fn section_of(secs: &[Section], i: usize) -> usize {
        secs.partition_point(|s| s.end <= i)
    }
}

/// Screen transform of a layer during the column change: `p -> anchor + (p - anchor) * scale + shift`.
#[derive(Clone, Copy)]
struct Xf {
    anchor: Pos2,
    scale: f32,
    shift: Vec2,
}

impl Xf {
    const ID: Xf = Xf { anchor: Pos2::ZERO, scale: 1.0, shift: Vec2::ZERO };
    fn apply(&self, p: Pos2) -> Pos2 {
        self.anchor + (p - self.anchor) * self.scale + self.shift
    }
    fn rect(&self, r: Rect) -> Rect {
        Rect::from_min_max(self.apply(r.min), self.apply(r.max))
    }
    fn inverse_y(&self, y: f32) -> f32 {
        self.anchor.y + (y - self.shift.y - self.anchor.y) / self.scale
    }
}

/// The old layout fading out while the column count changes.
struct ZoomFx {
    old: Layout,
    old_scroll: f32,
    /// Screen centre of the anchor item in the old and the new layout.
    a_old: Pos2,
    a_new: Pos2,
    t: Spring,
}

// -------------------------------------------------------------------- grid

pub struct GridOpts {
    /// Month headers end in a chevron and are clickable (`GridEvent::Month`).
    pub chevrons: bool,
    /// Space above the first month (a page header drawn by the host).
    pub top_pad: f32,
    /// Downward scrolling at the very top is reported as `GridOut::pull`
    /// instead of scrolling (a sheet follows it to dismiss).
    pub pullable: bool,
    /// Background behind the grid (the open / close hole is drawn in it).
    pub bg: Color32,
    /// Right-click menu entry on a cell (`GridEvent::Context`).
    pub context_label: Option<&'static str>,
    /// Sort and photo / video buttons at the top right (the gallery puts
    /// them in its search bar instead).
    pub tools: bool,
}

impl Default for GridOpts {
    fn default() -> Self {
        GridOpts { chevrons: false, top_pad: 0.0, pullable: false, bg: Color32::BLACK, context_label: None, tools: false }
    }
}

pub enum GridEvent {
    /// A cell was clicked: item index and its screen rect.
    Open { index: usize, rect: Rect },
    /// A month header's chevron was clicked.
    Month((i64, u32)),
    /// The right-click menu entry was chosen for this item.
    Context(usize),
}

/// What the selection's buttons (or keys) asked of the host.
pub enum SelAction {
    Delete(Vec<MediaRef>),
    Rotate(Vec<MediaRef>),
}

/// A sideways drag sweeping cells into (or out of) the selection.
struct Sweep {
    anchor: usize,
    /// began on a selected cell: the sweep deselects
    deselect: bool,
    /// the selection before the sweep (cells it leaves go back to this)
    base: std::collections::HashSet<i64>,
    /// the range it covers now
    lo: usize,
    hi: usize,
}

const I_CHECK: &str = "\u{E73E}";
const I_CLOSE: &str = "\u{E711}";
const I_DELETE: &str = "\u{E74D}";
const I_ROTATE: &str = "\u{E7AD}";
const I_PHOTO: &str = "\u{E722}";
const I_VIDEO: &str = "\u{E714}";
const I_PEOPLE: &str = "\u{E716}";
const I_MORE: &str = "\u{E712}";
const I_WARN: &str = "\u{E7BA}";

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Sort {
    #[default]
    Date,
    Size,
}

/// What a grid shows of the items it was given: the order, photos and / or
/// videos, and (a search) only these ids.
#[derive(Clone)]
pub struct View {
    pub sort: Sort,
    pub photos: bool,
    pub videos: bool,
    pub only: Option<Arc<std::collections::HashSet<i64>>>,
}

impl Default for View {
    fn default() -> Self {
        View { sort: Sort::Date, photos: true, videos: true, only: None }
    }
}

impl View {
    pub fn keeps(&self, m: &MediaRef) -> bool {
        (if m.is_video { self.videos } else { self.photos }) && self.only.as_ref().is_none_or(|o| o.contains(&m.id))
    }
    fn is_all(&self) -> bool {
        self.sort == Sort::Date && self.photos && self.videos && self.only.is_none()
    }
}

#[derive(Default)]
pub struct GridOut {
    pub event: Option<GridEvent>,
    /// Downward drag at the top (points this frame), see `GridOpts::pullable`.
    pub pull: f32,
    /// A touchpad gesture ended this frame (fingers lifted).
    pub released: bool,
}

pub struct MediaGrid {
    /// What the host gave; `items` is what the view keeps of it, in order.
    all: Arc<[MediaRef]>,
    items: Arc<[MediaRef]>,
    view: View,
    secs: Vec<Section>,
    pub opts: GridOpts,
    level: usize,
    lay: Option<Layout>,
    lay_key: (u32, usize),
    /// The single column's pictures in their own shape (0: square crops).
    fit: Spring,
    /// Cells big enough for full-quality pictures; `hires_ask`: and
    /// scrolling has slowed enough to load them.
    hires_on: bool,
    hires_ask: bool,
    /// Cells wide enough for GIFs to loop in place; `loop_calm`: and
    /// scrolling has slowed enough to start more.
    loop_on: bool,
    loop_calm: bool,
    /// Picture sizes seen while fitting (the viewer flies to / from the picture, not the row).
    shapes: HashMap<i64, Vec2>,
    /// Content offset at the top of the area.
    scroll: f32,
    /// Where it was scrolled last frame, and when it last moved: hover
    /// previews wait for scrolling to come to a stop.
    pv_scroll: f32,
    moved_at: f64,
    /// The item under the pointer when the scroll began: its preview keeps
    /// going until the pointer leaves it.
    scroll_cell: Option<i64>,
    /// Smooth wheel-notch destination.
    target: Option<f32>,
    area: Rect,
    /// Item drawn as an empty cell (the viewer flies out of / into it).
    pub hole: Option<usize>,
    /// The pinned month sits this much lower (a banner above it).
    pub pin_drop: f32,
    reveal: Option<usize>,
    zoom: Option<ZoomFx>,
    pinch: f32,
    /// Pinned header: its section and the spring into the bold title.
    pin_sec: Option<usize>,
    pin: Spring,
    /// Where the pinned title is drawn (clicks there go to its month).
    pin_rect: Rect,
    /// Scroll indicator opacity, and when it last moved.
    bar: Spring,
    bar_drag: Option<f32>,
    last_move: f64,
    /// The host is moving a sheet with this grid's pull: every vertical
    /// scroll goes to it until it settles.
    pub pulling: bool,
    /// Where the wheel / touchpad scrolls this grid, if more than its area
    /// (a sheet's pill above it).
    pub wheel_rect: Option<Rect>,
    /// Pulled past the top by this much (rubber band; a pullable grid
    /// scrolled down when the gesture began doesn't pull its sheet).
    over: f32,
    /// The current gesture began at the top: pulling down may move the sheet.
    gest_top: bool,
    wheel_last: f64,
    pub interactive: bool,
    /// Wheel / touchpad scrolling is not taken (clicks still are).
    pub wheel_off: bool,
    /// Glide after a drag (touchscreen / mouse), points/s.
    fling: f32,
    /// Touchpad scrolling that arrives as plain wheel messages (no finger
    /// lift is reported): recent moves, to glide on once they stop.
    pad_hist: Vec<(f64, f32)>,
    /// Right-click menu: the item, where it opened, when.
    ctx_item: Option<(usize, Pos2, f64)>,
    salt: &'static str,
    /// Months whose chevron is turned down (expanded by the host).
    pub expanded: std::collections::HashSet<(i64, u32)>,
    /// A content change being animated: where items (by id) and month
    /// headers sat before, and when it started.
    morph: Option<Morph>,
    morph_t: f32,
    /// A press on a cell: held still for `HOLD_PLAY` it arms, and moving
    /// from there lifts the cell off to be dragged out of the app.
    press: Option<Press>,
    /// The press that lifted cells is still down: it doesn't scroll.
    lift_drag: bool,
    /// Cells to lift off (asked this frame); the host animates them into a
    /// stack under the pointer and runs the drag. One today; a selection
    /// will hand over several.
    /// Items to drag out, the held one first, with where each flies into
    /// the stack from (None: dragged along but not drawn flying).
    pub lift_req: Option<Vec<(MediaRef, Option<Rect>)>>,
    /// Items (by id) being dragged out: drawn faded in place.
    pub lifted: Vec<i64>,
    /// Selection mode: on, the picked items (by id), the spring that grows
    /// the circles and buttons in, and each cell's own spring while it moves.
    pub selecting: bool,
    pub selected: std::collections::HashSet<i64>,
    /// The order they were picked in (oldest first).
    sel_order: Vec<i64>,
    /// A "..." among the selection's buttons (the person page's): where it
    /// was clicked, for the host to hang its menu from.
    pub sel_more: bool,
    pub sel_more_hit: Option<Rect>,
    /// That "..." was a right-click on the selection: the menu hangs at the cursor.
    pub sel_more_cursor: bool,
    /// Picking items to add somewhere: always selecting, only ✕ (which
    /// asks the host to close, `pick_closed`).
    pub pick: bool,
    pub pick_closed: bool,
    /// The person page's Only Them toggle: the items with no one else in
    /// them (None: no such button).
    pub solo: Option<Arc<std::collections::HashSet<i64>>>,
    sel_t: Spring,
    sel_k: HashMap<i64, Spring>,
    sweep: Option<Sweep>,
    /// Asked of the host this frame.
    pub sel_req: Option<SelAction>,
    /// The app's accent (selection circles).
    pub accent: Color32,
    /// Cells turning in place (by id): the angle's spring and the thumbnail
    /// it turns (the new one, already upright on disk, takes over after).
    turns: HashMap<i64, (Spring, tv_thumbs::ThumbKey, Option<egui::TextureId>)>,
    /// Cells shrinking away (deleted): gone until the list drops them, then
    /// the rest glide together.
    vanish: HashMap<i64, Spring>,
    /// The next new list glides into place (things coming back).
    pub morph_next: bool,
    /// The cell previewing this frame: index, video share, loading ring.
    pv_cell: Option<(usize, f32, f32)>,
    pv_missing: bool,
    last_now: f64,
    /// Sections given by the host instead of months (each one's length
    /// and key); their headers are left empty for the host to draw on
    /// (`head_rects`).
    groups: Option<Vec<GroupHead>>,
    /// Group headers on screen this frame: (section, screen rect).
    pub head_rects: Vec<(usize, Rect)>,
    /// No selection buttons / count at the top right (the host has its own).
    pub no_sel_ui: bool,
    /// Picking: cells not picked are greyed out (fading as they flip).
    pub dim_off: bool,
    /// Each section's rows that aren't full sit in the middle.
    pub center_rows: bool,
    /// Items in sets (item id to set): each set its own section, kept
    /// together whatever the filters and order.
    pub sets: Option<Arc<HashMap<i64, usize>>>,
    /// Where each set begins among the items shown.
    set_starts: Vec<usize>,
    /// This item's cell draws empty (the host shows its picture elsewhere,
    /// growing out of it).
    pub hide_cell: Option<i64>,
    /// The cell a look was dragged out of: its dimmed copy fading in (0..1).
    pub lift_in: Option<(i64, f32)>,
    /// Lifted cells going dark (0..1) for their copies to fly back into.
    pub lift_dark: f32,
    /// Item id -> a face's box (0..1 of the picture): the cell shows that
    /// face zoomed in, sharp (cut from the photo itself).
    pub faces: Option<Arc<HashMap<i64, [f32; 4]>>>,
    /// Item id -> a short label in a pill at the cell's bottom left (the
    /// face review's accuracy ratings).
    pub corner_tags: Option<Arc<HashMap<i64, String>>>,
    /// Holding a cell peeks at it (`peeking`) instead of lifting it off.
    pub peek_hold: bool,
    peek: Option<usize>,
    /// The card it's on is moving: no hover preview (a running one stops).
    pub no_preview: bool,
}

struct Press {
    at: f64,
    origin: Pos2,
    index: usize,
    armed: bool,
}

struct Morph {
    cells: HashMap<i64, Rect>,
    heads: HashMap<(i64, u32), f32>,
    start: f64,
}

const MORPH_SECS: f64 = 0.38;

impl MediaGrid {
    pub fn new(salt: &'static str, opts: GridOpts) -> Self {
        MediaGrid {
            all: Arc::from(Vec::new()),
            items: Arc::from(Vec::new()),
            view: View::default(),
            secs: Vec::new(),
            opts,
            level: DEFAULT_LEVEL,
            lay: None,
            lay_key: (0, 0),
            fit: Spring::with(0.0, crate::anim::POP, 0.002),
            hires_on: false,
            hires_ask: false,
            loop_on: false,
            loop_calm: false,
            shapes: HashMap::new(),
            scroll: 0.0,
            pv_scroll: 0.0,
            moved_at: 0.0,
            scroll_cell: None,
            target: None,
            area: Rect::NOTHING,
            hole: None,
            pin_drop: 0.0,
            reveal: None,
            zoom: None,
            pinch: 1.0,
            pin_sec: None,
            pin: Spring::with(0.0, crate::anim::STANDARD, 0.002),
            pin_rect: Rect::NOTHING,
            bar: Spring::with(0.0, crate::anim::STANDARD, 0.01),
            bar_drag: None,
            last_move: -10.0,
            pulling: false,
            wheel_rect: None,
            over: 0.0,
            gest_top: true,
            wheel_last: -10.0,
            interactive: true,
            fling: 0.0,
            pad_hist: Vec::new(),
            ctx_item: None,
            salt,
            expanded: Default::default(),
            morph: None,
            morph_t: 1.0,
            press: None,
            wheel_off: false,
            lift_drag: false,
            lift_req: None,
            lifted: Vec::new(),
            selecting: false,
            selected: Default::default(),
            sel_order: Vec::new(),
            sel_more: false,
            sel_more_hit: None,
            sel_more_cursor: false,
            pick: false,
            pick_closed: false,
            solo: None,
            sel_t: Spring::with(0.0, crate::anim::BOUNCE, 0.001),
            sel_k: HashMap::new(),
            sweep: None,
            sel_req: None,
            accent: Color32::from_rgb(10, 132, 255),
            turns: HashMap::new(),
            vanish: HashMap::new(),
            morph_next: false,
            pv_cell: None,
            pv_missing: false,
            last_now: 0.0,
            groups: None,
            head_rects: Vec::new(),
            no_sel_ui: false,
            dim_off: false,
            center_rows: false,
            sets: None,
            set_starts: Vec::new(),
            hide_cell: None,
            lift_in: None,
            lift_dark: 0.0,
            faces: None,
            corner_tags: None,
            peek_hold: false,
            peek: None,
            no_preview: false,
        }
    }

    /// How selected an item looks now, 0..1.
    fn sel_value(&self, id: i64) -> f32 {
        match self.sel_k.get(&id) {
            Some(s) => s.value,
            None => self.selected.contains(&id) as u8 as f32,
        }
    }

    fn set_sel(&mut self, id: i64, on: bool) {
        if on == self.selected.contains(&id) {
            return;
        }
        let cur = self.sel_value(id);
        if on {
            self.selected.insert(id);
            self.sel_order.push(id);
        } else {
            self.selected.remove(&id);
            self.sel_order.retain(|x| *x != id);
        }
        let s = self.sel_k.entry(id).or_insert_with(|| Spring::with(cur, crate::anim::BOUNCE, 0.002));
        s.target = on as u8 as f32;
    }

    /// Selection mode from the start, nothing picked yet (a picker).
    /// Selection mode on, nothing picked yet.
    pub fn start_selecting(&mut self) {
        self.enter_selection();
    }

    pub fn start_picking(&mut self) {
        self.pick = true;
        self.enter_selection();
    }

    /// A right-click at `p`: the item there is selected (entering selection
    /// mode) and the selection's "..." menu opens at the cursor.
    pub fn right_click_at(&mut self, p: Pos2) {
        if !self.sel_more || self.pick || !self.interactive {
            return;
        }
        if let Some(Hit::Cell(i)) = self.hit(p) {
            if let Some(id) = self.items.get(i).map(|m| m.id) {
                if !self.selecting {
                    self.enter_selection();
                }
                if !self.selected.contains(&id) {
                    self.set_sel(id, true);
                }
                self.sel_more_hit = Some(Rect::from_min_size(p, Vec2::ZERO));
                self.sel_more_cursor = true;
            }
        }
    }

    fn enter_selection(&mut self) {
        self.selecting = true;
        self.sel_t.target = 1.0;
        self.ctx_item = None;
    }

    /// Leave selection mode (everything deselects with it).
    pub fn exit_selection(&mut self) {
        if self.pick {
            // a picker doesn't leave selection: it closes
            self.pick_closed = true;
            return;
        }
        self.selecting = false;
        self.sel_t.target = 0.0;
        self.sweep = None;
        if self.selected.len() > MANY_SELECTED {
            // (thousands, after Ctrl+A: their ticks just go)
            self.selected.clear();
            self.sel_order.clear();
            self.sel_k.clear();
            return;
        }
        let ids: Vec<i64> = self.selected.iter().copied().collect();
        for id in ids {
            self.set_sel(id, false);
        }
    }

    /// Ctrl+A: every item shown is selected (selection mode starts).
    pub fn select_all(&mut self) {
        if !self.interactive || self.items.is_empty() {
            return;
        }
        if !self.selecting {
            self.enter_selection();
        }
        let ids: Vec<i64> = self.items.iter().map(|m| m.id).filter(|id| !self.selected.contains(id)).collect();
        if ids.len() <= MANY_SELECTED {
            for id in ids {
                self.set_sel(id, true);
            }
        } else {
            // (thousands: ticked at once, no spring each)
            self.selected.extend(ids.iter().copied());
            self.sel_order.extend(ids);
        }
    }

    /// Arrow keys: a wheel notch up (-1) or down (1), eased like the wheel.
    pub fn key_scroll(&mut self, notches: f32) {
        if !self.interactive {
            return;
        }
        self.fling = 0.0;
        let base = self.target.unwrap_or(self.scroll);
        self.target = Some((base + notches * tune::NOTCH_PTS).clamp(0.0, self.max_scroll()));
    }

    /// The selected items, in grid order.
    pub fn selected_items(&self) -> Vec<MediaRef> {
        self.items.iter().filter(|m| self.selected.contains(&m.id)).cloned().collect()
    }

    /// Delete / R from the keyboard.
    pub fn request(&mut self, delete: bool) {
        if self.selecting && !self.pick && !self.selected.is_empty() {
            let items = self.selected_items();
            self.sel_req = Some(if delete { SelAction::Delete(items) } else { SelAction::Rotate(items) });
        }
    }

    /// A sweep now covers `anchor..=to`.
    fn sweep_to(&mut self, to: usize) {
        let Some(sw) = self.sweep.as_ref() else { return };
        let (lo, hi) = (sw.anchor.min(to), sw.anchor.max(to));
        if (lo, hi) == (sw.lo, sw.hi) {
            return;
        }
        let (a, b) = (lo.min(sw.lo), hi.max(sw.hi));
        let deselect = sw.deselect;
        let changes: Vec<(i64, bool)> = (a..=b.min(self.items.len().saturating_sub(1)))
            .map(|i| {
                let id = self.items[i].id;
                let want = if (lo..=hi).contains(&i) { !deselect } else { self.sweep.as_ref().is_some_and(|s| s.base.contains(&id)) };
                (id, want)
            })
            .collect();
        for (id, want) in changes {
            self.set_sel(id, want);
        }
        if let Some(sw) = self.sweep.as_mut() {
            sw.lo = lo;
            sw.hi = hi;
        }
    }

    /// The selection's buttons at the top right: ✕ leaves, and delete and
    /// rotate to its left act on the whole selection. They grow in and out
    /// on a spring.
    fn sel_buttons(&mut self, ui: &mut egui::Ui, area: Rect) {
        let s = self.sel_t.value.max(0.0);
        if s <= 0.001 || self.no_sel_ui {
            return;
        }
        let painter = ui.painter_at(area);
        let icons = FontFamily::Name("icons".into());
        let c0 = Pos2::new(area.right() - 30.0, area.top() + 30.0);
        let any = !self.selected.is_empty();
        let mut btns = vec![(I_CLOSE, c0, true)];
        if !self.pick {
            btns.push((I_ROTATE, c0 - Vec2::new(92.0, 0.0), any));
            btns.push((I_DELETE, c0 - Vec2::new(46.0, 0.0), any));
            if self.sel_more {
                btns.push((I_MORE, c0 - Vec2::new(138.0, 0.0), any));
            }
        }
        let span = self.sel_span();
        let mut hit = [false; 4];
        for (k, (glyph, c, enabled)) in btns.iter().enumerate() {
            let resp = ui.interact(Rect::from_center_size(*c, Vec2::splat(38.0)), egui::Id::unique(("grid-sel", self.salt, k)), if self.selecting { Sense::click_and_drag() } else { Sense::hover() });
            let bg = if resp.hovered() && *enabled { crate::theme::RAISED_HOT } else { crate::theme::RAISED };
            painter.circle_filled(*c + Vec2::new(0.0, 1.5 * s), 19.0 * s, Color32::from_black_alpha(60));
            painter.circle_filled(*c, 18.0 * s, bg);
            let fg = match (*enabled, *glyph == I_DELETE) {
                (false, _) => Color32::from_gray(110),
                (true, true) => crate::theme::DANGER_TEXT,
                (true, false) => Color32::from_gray(240),
            };
            painter.text(*c, Align2::CENTER_CENTER, *glyph, FontId::new((15.0 * s).max(0.5), icons.clone()), fg);
            hit[k] = self.selecting && *enabled && resp.clicked();
            if k == 3 && hit[k] {
                self.sel_more_hit = Some(Rect::from_center_size(*c, Vec2::splat(38.0)));
                self.sel_more_cursor = false;
            }
        }
        // how many, in a pill left of the buttons
        let n = self.selected.len();
        let label = sel_label(n);
        let g = painter.layout_no_wrap(label, FontId::new((14.0 * s).max(0.5), FontFamily::Name("bold".into())), Color32::from_gray(240));
        let pill = Rect::from_center_size(Pos2::new(c0.x - span - 28.0 * s - g.size().x / 2.0 - 12.0 * s, c0.y), Vec2::new(g.size().x + 24.0 * s, 36.0 * s));
        // a click: clear the picks (still selecting), or pick everything when none
        let pr = ui.interact(pill, egui::Id::unique(("grid-sel-count", self.salt)), if self.selecting { Sense::click_and_drag() } else { Sense::hover() });
        painter.rect_filled(pill, 18.0 * s, if pr.hovered() { crate::theme::RAISED_HOT } else { crate::theme::RAISED });
        if self.selecting && pr.clicked() {
            let ids: Vec<i64> = if n > 0 { self.selected.iter().copied().collect() } else { self.items.iter().map(|m| m.id).collect() };
            for id in ids {
                self.set_sel(id, n == 0);
            }
        }
        painter.galley(pill.center() - g.size() / 2.0, g, Color32::from_gray(240));
        if hit[0] {
            self.exit_selection();
        } else if hit[1] {
            self.request(false);
        } else if hit[2] {
            self.request(true);
        }
    }

    /// The size-sort toggle and the photo / video toggles (the sidebar's
    /// look), the last one centred on `right`. `alpha` grows them in and out
    /// (they give way to the selection's buttons). `over`: drawn over photos,
    /// so off buttons get a backdrop.
    pub fn tools(&mut self, ui: &mut egui::Ui, right: Pos2, alpha: f32, live: bool, over: bool) {
        if alpha <= 0.001 {
            return;
        }
        let painter = ui.painter().clone();
        let icons = FontFamily::Name("icons".into());
        let step = 44.0;
        let now = ui.input(|i| i.time);
        let mut view = self.view.clone();
        let mut changed = false;
        let on_fill = crate::theme::CHROME.lerp_to_gamma(self.accent, 0.2);
        // 0 sort by size, 3 only them (person pages), 1 photos, 2 videos
        let kinds: Vec<usize> = if self.solo.is_some() { vec![0, 3, 1, 2] } else { vec![0, 1, 2] };
        let n = kinds.len();
        for (slot, &k) in kinds.iter().enumerate() {
            let c = right - Vec2::new(step * (n - 1 - slot) as f32, 0.0);
            let r = Rect::from_center_size(c, Vec2::splat(38.0 * alpha));
            let resp = if live { Some(ui.interact(r, egui::Id::unique(("grid-tool", self.salt, k)), Sense::click_and_drag())) } else { None };
            let hot = resp.as_ref().is_some_and(|r| r.hovered());
            let on = match k {
                0 => view.sort == Sort::Size,
                1 => view.photos,
                // Not Just Them: on (everyone) by default, off is Only Them
                3 => view.only.is_none(),
                _ => view.videos,
            };
            if on {
                painter.rect_filled(r, 8.0 * alpha, on_fill);
            } else if over {
                painter.rect_filled(r, 8.0 * alpha, self.opts.bg.gamma_multiply(0.75));
            }
            if hot && !on {
                painter.rect_filled(r, 8.0 * alpha, Color32::from_white_alpha(12));
            }
            let fg = if on { self.accent } else { Color32::from_gray(170) };
            match k {
                0 => paint_size_sort(&painter, c, alpha, fg),
                3 => {
                    painter.text(c, Align2::CENTER_CENTER, I_PEOPLE, FontId::new((16.0 * alpha).max(0.5), icons.clone()), fg);
                }
                _ => {
                    let glyph = if k == 1 { I_PHOTO } else { I_VIDEO };
                    painter.text(c, Align2::CENTER_CENTER, glyph, FontId::new((16.0 * alpha).max(0.5), icons.clone()), fg);
                }
            }
            if resp.is_some_and(|r| r.clicked()) {
                match k {
                    3 => {
                        view.only = if on { self.solo.clone() } else { None };
                        changed = true;
                    }
                    0 => {
                        view.sort = if on { Sort::Date } else { Sort::Size };
                        changed = true;
                    }
                    // never both off
                    1 if !view.photos || view.videos => {
                        view.photos = !view.photos;
                        changed = true;
                    }
                    2 if !view.videos || view.photos => {
                        view.videos = !view.videos;
                        changed = true;
                    }
                    _ => {}
                }
            }
        }
        if changed {
            self.set_view(view, now);
        }
    }

    /// The hovered cell's motion (video, Live Photo, GIF): it loads at once
    /// and plays muted in the cell once the pointer has been on that cell for
    /// `PREVIEW_DELAY` (a ring shows if it's still loading then); it plays
    /// once, crossfading in from the thumbnail and back at the end.
    /// Returns the cell's index, the video's share and the ring's.
    fn preview(&mut self, ui: &egui::Ui, hovered: Option<usize>, now: f64) -> Option<(usize, f32, f32)> {
        // a held cell's look plays its motion too (also by touch, with no hover)
        let held = self.peek.is_some();
        let hovered = self.peek.or(hovered).filter(|_| !self.no_preview);
        let want = hovered.and_then(|i| {
            let m = self.items.get(i)?;
            if self.vanish.contains_key(&m.id) || self.turns.contains_key(&m.id) {
                return None;
            }
            // (a GIF already looping in its cell plays on there: no restart)
            if is_gif(&m.path) && loop_has(self.salt, m.id) {
                return None;
            }
            let path = if m.is_video || is_gif(&m.path) { m.path.clone() } else { m.motion.clone()? };
            (!is_held(&m.path) && !is_held(&path)).then(|| (i, m.id, path, m.path.clone()))
        });
        let ctx = ui.ctx().clone();
        let salt = self.salt;
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        let hole_id = self.hole.and_then(|h| self.items.get(h)).map(|m| m.id);
        PREVIEW.with(|pv| {
            let mut pv = pv.borrow_mut();
            let Some((i, id, path, item)) = want.filter(|w| self.hole != Some(w.0)) else {
                // (the viewer opening out of it keeps it a moment: see preview_paint_into)
                let opening = hole_id.is_some() && pv.owner == hole_id.map(|h| (salt, h));
                if pv.owner.is_some_and(|o| o.0 == salt) {
                    pv.held = false;
                }
                if pv.owner.is_some_and(|o| o.0 == salt) && !opening {
                    pv.owner = None;
                    pv.playing = false;
                    if let Some(p) = pv.player.as_mut() {
                        p.stop();
                    }
                }
                return None;
            };
            // a new hold on one that already played to its end: from the top
            // (reloaded, so frames are sure to come again)
            let again = held && !pv.held && pv.ended;
            pv.held = held;
            if pv.owner != Some((salt, id)) || again {
                if pv.player.is_none() {
                    match crate::app::new_player(&ctx) {
                        Ok(mut p) => {
                            p.set_muted(true);
                            pv.player = Some(p);
                        }
                        Err(_) => return None,
                    }
                }
                // one stat per hover: an unplugged drive gets a warning, not a load
                let missing = std::fs::metadata(&path).is_err();
                pv.missing = missing;
                // the item's edit, as the viewer shows it (trimmed: just that part)
                let edit = PREVIEW_EDITS.with(|t| t.borrow().0.get(&item).copied());
                let trim = edit.and_then(|e| e.trim);
                if let Some(p) = pv.player.as_mut() {
                    if missing {
                        p.stop();
                    } else {
                        // a GIF loops; a video or Live Photo plays once
                        p.set_loop(is_gif(&path));
                        p.load_range(&path, true, trim.map(|t| t.0), trim.map(|t| t.1));
                    }
                }
                pv.edit = edit;
                pv.owner = Some((salt, id));
                pv.start = now;
                pv.playing = false;
                pv.ended = false;
                pv.ready = 0;
                pv.fade = 0.0;
                pv.spin = 0.0;
            }
            pv.pass = ctx.cumulative_pass_nr();
            let (start, mut playing, mut ended) = (pv.start, pv.playing, pv.ended);
            let missing = pv.missing;
            let Some(p) = pv.player.as_mut() else { return None };
            // held (hold-to-preview): with its sound; hovered: muted
            let mute = !held;
            if p.state().muted != mute {
                p.set_muted(mute);
            }
            p.poll();
            let st = p.state();
            let frame = p.has_frame() && st.loaded && st.video_size.is_some() && st.path.as_deref() == Some(path.as_path());
            let eof = st.eof;
            let due = now - start >= PREVIEW_DELAY;
            let mut ready = pv.ready;
            ready = if frame { ready.saturating_add(1) } else if ready >= 2 && pv.playing { ready } else { 0 };
            let p = pv.player.as_mut().unwrap();
            // some files show no frame until they play: once due, play anyway
            // (it only fades in once a frame of this file is up)
            if due && !playing && !ended && !missing {
                p.play();
                playing = true;
            }
            let gif = is_gif(&path);
            if playing && eof && !gif {
                ended = true;
            }
            // quick in, a little slower back to the thumbnail (a GIF snaps)
            let show = playing && !ended && ready >= 2;
            let fade = if gif {
                if show { 1.0 } else { 0.0 }
            } else if show {
                (pv.fade + dt / 0.12).min(1.0)
            } else {
                (pv.fade - dt / 0.22).max(0.0)
            };
            let spin = if due && ready < 2 && !ended { (pv.spin + dt / 0.12).min(1.0) } else { (pv.spin - dt / 0.12).max(0.0) };
            if missing {
                // just the warning fading in, then nothing to redraw
                if !due {
                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(PREVIEW_DELAY - (now - start)));
                } else if spin < 1.0 {
                    ctx.request_repaint();
                }
            } else if !due && ready < 2 {
                // the player only decodes into frames that get painted: keep
                // painting while it loads so it's ready by the time it's due
                ctx.request_repaint();
            } else if !due {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(PREVIEW_DELAY - (now - start)));
            } else if show || fade > 0.0 || spin > 0.0 || (!playing && !ended) {
                ctx.request_repaint();
            }
            pv.playing = playing;
            pv.ended = ended;
            pv.ready = ready;
            pv.fade = fade;
            pv.spin = spin;
            Some((i, fade, spin))
        })
    }

    /// Room above the first month (re-lays out when it changes).
    pub fn set_top_pad(&mut self, p: f32) {
        if (self.opts.top_pad - p).abs() > 0.01 {
            self.opts.top_pad = p;
            self.lay = None;
            self.zoom = None;
        }
    }

    /// From the ✕'s centre to the leftmost selection button's.
    fn sel_span(&self) -> f32 {
        if self.pick {
            0.0
        } else if self.sel_more {
            138.0
        } else {
            92.0
        }
    }

    /// How far selection mode is in (0..1, its buttons growing in).
    pub fn sel_amount(&self) -> f32 {
        self.sel_t.value.clamp(0.0, 1.0)
    }

    /// Left edge of the selection's count pill (its widest, fully in).
    pub fn sel_left(&self, ui: &egui::Ui) -> f32 {
        let label = sel_label(self.selected.len());
        let w = ui.painter().layout_no_wrap(label, FontId::new(crate::theme::TEXT_LABEL, FontFamily::Name("bold".into())), Color32::WHITE).size().x;
        self.area.right() - 30.0 - self.sel_span() - 28.0 - w - 24.0
    }

    pub fn items(&self) -> &Arc<[MediaRef]> {
        &self.items
    }

    /// New contents (keeps the scroll position and column count).
    pub fn set_items(&mut self, items: Arc<[MediaRef]>) {
        self.all = items;
        let shown = self.shown();
        // deleted cells that shrank away: the rest glide together
        let ids: std::collections::HashSet<i64> = if self.vanish.is_empty() { Default::default() } else { shown.iter().map(|m| m.id).collect() };
        let left = self.vanish.keys().any(|id| !ids.contains(id));
        // (still there: the delete failed, they grow back)
        for (id, s) in self.vanish.iter_mut() {
            if ids.contains(id) {
                s.target = 1.0;
            }
        }
        self.vanish.retain(|id, _| ids.contains(id));
        if left || std::mem::take(&mut self.morph_next) {
            let now = self.last_now;
            self.morph_to(shown, now);
        } else {
            self.show_items(shown);
        }
    }

    /// Turn these cells in place by `d` quarter turns (the files are being
    /// rotated; their new thumbnails take over once ready).
    /// `cache`: what each shows now, so the turned thumbnail is known when
    /// it takes over.
    pub fn spin(&mut self, items: &[MediaRef], d: i32, cache: &ThumbCache) {
        for m in items {
            let e = self.turns.entry(m.id).or_insert_with(|| (Spring::with(0.0, crate::anim::TURN, 0.002), m.thumb.clone(), cache.override_id(&m.thumb)));
            e.0.target += d as f32 * std::f32::consts::FRAC_PI_2;
        }
    }

    /// Shrink these cells away (they are being deleted).
    pub fn vanish(&mut self, ids: &[i64]) {
        for id in ids {
            let mut s = Spring::with(1.0, crate::anim::STANDARD, 0.004);
            s.target = 0.0;
            self.vanish.insert(*id, s);
        }
    }

    /// Its items are in the host's groups (their order stays).
    pub fn grouped(&self) -> bool {
        self.groups.is_some()
    }

    /// Everything the host gave (before sorting and filtering).
    pub fn all_items(&self) -> &Arc<[MediaRef]> {
        &self.all
    }

    pub fn view(&self) -> &View {
        &self.view
    }

    /// These items now have someone else in them: out of Only Them (at once,
    /// if it's showing).
    pub fn drop_from_solo(&mut self, ids: &[i64], now: f64) {
        let Some(solo) = self.solo.as_ref() else { return };
        if !ids.iter().any(|id| solo.contains(id)) {
            return;
        }
        let mut s: std::collections::HashSet<i64> = (**solo).clone();
        for id in ids {
            s.remove(id);
        }
        let s = Arc::new(s);
        self.solo = Some(s.clone());
        if self.view.only.is_some() {
            let mut v = self.view.clone();
            v.only = Some(s);
            self.morph_next = true;
            self.set_view(v, now);
        }
    }

    /// A new order / filter: the cells glide to their new places.
    pub fn set_view(&mut self, view: View, now: f64) {
        self.view = view;
        let shown = self.shown();
        self.morph_to(shown, now);
    }

    /// What to show: the view's items, or (with `sets`) each set together
    /// as its own section, the sets in the view's order.
    fn shown(&mut self) -> Arc<[MediaRef]> {
        let Some(sets) = self.sets.clone() else { return self.viewed() };
        let mut by: Vec<(usize, Vec<MediaRef>)> = Vec::new();
        let mut at: HashMap<usize, usize> = HashMap::new();
        for m in self.all.iter().filter(|m| self.view.keeps(m)) {
            let Some(&s) = sets.get(&m.id) else { continue };
            let k = *at.entry(s).or_insert_with(|| {
                by.push((s, Vec::new()));
                by.len() - 1
            });
            by[k].1.push(m.clone());
        }
        match self.view.sort {
            Sort::Size => by.sort_by(|a, b| b.1[0].size.cmp(&a.1[0].size).then(a.0.cmp(&b.0))),
            Sort::Date => by.sort_by(|a, b| {
                let t = |v: &Vec<MediaRef>| v.iter().map(|m| m.taken).max().unwrap_or(0);
                t(&b.1).cmp(&t(&a.1)).then(a.0.cmp(&b.0))
            }),
        }
        // one section: the sets flow along the rows, a gap between them
        let mut items = Vec::new();
        let mut starts = Vec::new();
        for (_, v) in by {
            if v.len() < 2 {
                continue;
            }
            starts.push(items.len());
            items.extend(v);
        }
        let label = if self.view.sort == Sort::Size { "Largest First" } else { "Newest First" };
        self.groups = Some(vec![GroupHead { len: items.len(), key: 0, label: label.to_string(), chevron: false }]);
        self.set_starts = starts;
        items.into()
    }

    /// The host's items as the view keeps them.
    fn viewed(&self) -> Arc<[MediaRef]> {
        if self.view.is_all() {
            return self.all.clone();
        }
        let mut v: Vec<MediaRef> = self.all.iter().filter(|m| self.view.keeps(m)).cloned().collect();
        if self.view.sort == Sort::Size {
            v.sort_by(|a, b| b.size.cmp(&a.size).then(b.taken.cmp(&a.taken)));
        }
        v.into()
    }

    /// Month headers are clickable (the chevron) only in date order.
    fn chev(&self) -> bool {
        self.opts.chevrons && self.view.sort == Sort::Date
    }

    fn show_items(&mut self, items: Arc<[MediaRef]>) {
        let year = this_year();
        let mut secs = Vec::new();
        let mut i = 0;
        if let Some(groups) = &self.groups {
            for GroupHead { len: n, key, label, chevron } in groups {
                let end = (i + n).min(items.len());
                // (a group with nothing shown keeps its header when it opens)
                if end > i || *chevron {
                    secs.push(Section { start: i, end, ym: (*key, 0), label: label.clone(), chev: *chevron });
                }
                i = end;
            }
            if i < items.len() {
                secs.push(Section { start: i, end: items.len(), ym: (i64::MIN, 0), label: String::new(), chev: false });
            }
            i = items.len();
        }
        if self.groups.is_none() && self.view.sort == Sort::Size && !items.is_empty() {
            secs.push(Section { start: 0, end: items.len(), ym: (0, 0), label: "Largest First".to_string(), chev: true });
            i = items.len();
        }
        while i < items.len() {
            // month of the local date where it was taken, not of UTC
            let ym = year_month(items[i].local);
            let mut j = i;
            while j < items.len() && year_month(items[j].local) == ym {
                j += 1;
            }
            secs.push(Section { start: i, end: j, ym, label: month_label(ym, year), chev: true });
            i = j;
        }
        // picks that are gone (deleted) leave the selection
        let ids: std::collections::HashSet<i64> = items.iter().map(|m| m.id).collect();
        self.selected.retain(|id| ids.contains(id));
        self.sel_k.retain(|id, _| ids.contains(id));
        self.sweep = None;
        // a held cell follows its item, or is let go
        if let Some(id) = self.press.as_ref().map(|p| self.items.get(p.index).map(|m| m.id)) {
            let at = id.and_then(|id| items.iter().position(|m| m.id == id));
            match (at, self.press.as_mut()) {
                (Some(i), Some(p)) => {
                    p.index = i;
                    self.peek = self.peek.map(|_| i);
                }
                _ => {
                    self.press = None;
                    self.peek = None;
                }
            }
        }
        self.items = items;
        // the pinned month is an index into `secs`: stay on the same month,
        // or a shorter list leaves it out of range
        self.pin_sec = self.pin_sec.and_then(|s| {
            let ym = self.secs.get(s)?.ym;
            secs.iter().position(|x| x.ym == ym)
        });
        self.secs = secs;
        self.lay = None;
        self.zoom = None;
    }

    /// Like `set_items`, but items glide from where they were to their new
    /// places and new ones fade in (a month expanding in place).
    pub fn set_items_animated(&mut self, items: Arc<[MediaRef]>, now: f64) {
        self.all = items;
        let shown = self.shown();
        self.morph_to(shown, now);
    }

    /// Back to month sections (after `set_groups`), gliding from how it was.
    pub fn set_items_dated(&mut self, items: Arc<[MediaRef]>, now: f64) {
        self.groups = None;
        self.set_items_animated(items, now);
    }

    /// Contents in the host's own groups (`groups`: each one's length and
    /// key, in order), gliding from how they were.
    pub fn set_groups(&mut self, items: Arc<[MediaRef]>, groups: Vec<GroupHead>, now: f64) {
        self.groups = Some(groups);
        self.set_items_animated(items, now);
    }

    /// Item `index` is being turned (its file rewritten): the thumbnail it
    /// still shows, and by how many quarter turns (clockwise) it is drawn turned.
    pub fn old_turn(&self, index: usize) -> Option<(tv_thumbs::ThumbKey, i32)> {
        let m = self.items.get(index)?;
        let (s, old, _) = self.turns.get(&m.id)?;
        Some((old.clone(), (s.target / std::f32::consts::FRAC_PI_2).round() as i32))
    }

    /// Columns the grid shows now (0 before its first layout).
    pub fn cols(&self) -> usize {
        self.lay.as_ref().map_or(0, |l| l.cols)
    }

    /// A pinch is changing the cell size.
    pub fn zooming(&self) -> bool {
        self.zoom.is_some()
    }

    /// The cell held down for a look: its item and where it is (grown).
    pub fn peeking(&self) -> Option<(usize, Rect)> {
        let i = self.peek?;
        let lay = self.lay.as_ref()?;
        let s = Layout::section_of(&self.secs, i);
        let r = lay.cell_rect(&self.secs, s, i).translate(Vec2::new(self.area.left(), self.area.top() - self.scroll));
        Some((i, Rect::from_center_size(r.center(), r.size() * (1.0 + GROW))))
    }

    fn morph_to(&mut self, items: Arc<[MediaRef]>, now: f64) {
        if let Some(lay) = self.lay.as_ref().filter(|_| self.zoom.is_none()) {
            let mut cells = HashMap::new();
            for (si, sec) in self.secs.iter().enumerate() {
                for i in sec.start..sec.end {
                    cells.insert(self.items[i].id, lay.cell_rect(&self.secs, si, i));
                }
            }
            let heads = self.secs.iter().zip(lay.ys.iter()).map(|(s, y)| (s.ym, *y)).collect();
            let key = self.lay_key;
            self.show_items(items);
            // same width and level: lay out now so the morph starts this frame
            self.lay = Some(self.layout_for(self.area.width(), self.level));
            self.lay_key = key;
            self.morph = Some(Morph { cells, heads, start: now });
        } else {
            self.show_items(items);
        }
    }

    /// Scroll so item `index` is on screen next frame (the viewer closing into it).
    pub fn reveal(&mut self, index: usize) {
        self.reveal = Some(index);
    }

    /// Content offset at the top, as drawn (negative while rubber-banding).
    pub fn scroll(&self) -> f32 {
        self.scroll - self.band()
    }

    /// The rubber band's visible stretch for the raw overscroll.
    fn band(&self) -> f32 {
        const L: f32 = 150.0;
        L * (1.0 - 1.0 / (1.0 + self.over * 0.55 / L))
    }

    /// May a downward move now pull the sheet (instead of scrolling)?
    fn may_pull(&self, d: f32) -> bool {
        self.opts.pullable && (self.pulling || (self.gest_top && self.scroll <= 0.5 && d > 0.0))
    }

    /// Stretched well past the top and still pulling down: the sheet takes
    /// over from the rubber band (where it is, so nothing jumps).
    fn band_hands_over(&mut self, d: f32, out: &mut GridOut) -> bool {
        if !self.opts.pullable || self.pulling || d <= 0.0 || self.scroll > 0.5 || self.over < 60.0 {
            return false;
        }
        out.pull += self.band() + d;
        self.over = 0.0;
        self.gest_top = true;
        true
    }

    /// Follow the fingers by `d` (down positive): scroll, stretching past the top.
    fn move_by(&mut self, d: f32) {
        let mut d = d;
        if self.opts.pullable && (self.over > 0.0 || (self.scroll <= 0.0 && d > 0.0)) {
            let o = self.over + d;
            if o >= 0.0 {
                self.over = o;
                return;
            }
            self.over = 0.0;
            d = o;
        }
        self.set_scroll(self.scroll - d);
    }

    /// Screen rect of item `index` if it is on screen (None mid column change).
    pub fn rect_of(&self, index: usize) -> Option<Rect> {
        let lay = self.lay.as_ref()?;
        if self.zoom.is_some() || index >= self.items.len() {
            return None;
        }
        let s = Layout::section_of(&self.secs, index);
        let r = lay.cell_rect(&self.secs, s, index).translate(Vec2::new(self.area.left(), self.area.top() - self.scroll));
        let r = match self.items.get(index).and_then(|m| self.shapes.get(&m.id)).filter(|_| self.fit.value > 0.001) {
            Some(size) => {
                let f = self.fit.value.clamp(0.0, 1.0);
                let k = (r.width() / size.x).min(r.height() / size.y);
                let fr = Rect::from_center_size(r.center(), *size * k);
                Rect::from_min_max(r.min + (fr.min - r.min) * f, r.max + (fr.max - r.max) * f)
            }
            None => r,
        };
        r.intersects(self.area).then_some(r)
    }

    fn layout_for(&self, width: f32, level: usize) -> Layout {
        if level >= SINGLE {
            return Layout::single(&self.secs, width, self.area.height(), self.opts.top_pad, 0.0);
        }
        if self.sets.is_some() {
            return Layout::packed(&self.secs, &self.set_starts, width, SIZES[level], self.opts.top_pad, 0.0);
        }
        let mut l = Layout::new(&self.secs, width, SIZES[level], self.opts.top_pad, 0.0);
        l.center = self.center_rows;
        l
    }

    /// What the layout depends on (the height too, in the single column).
    fn key_for(&self, width: f32, level: usize) -> (u32, usize) {
        let h = if level >= SINGLE { (self.area.height() * 2.0) as usize * 16 } else { 0 };
        ((width * 2.0) as u32, level + h)
    }

    fn max_scroll(&self) -> f32 {
        self.lay.as_ref().map(|l| (l.total - self.area.height()).max(0.0)).unwrap_or(0.0)
    }

    fn set_scroll(&mut self, s: f32) {
        self.scroll = s.clamp(0.0, self.max_scroll());
    }

    /// Draw into `area`. `cache` gives thumbnails, `durations` video lengths.
    pub fn ui(&mut self, ui: &mut egui::Ui, area: Rect, cache: &mut ThumbCache, durations: &mut Durations) -> GridOut {
        let mut out = GridOut::default();
        let now = ui.input(|i| i.time);
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        self.area = area;
        self.head_rects.clear();
        if self.items.is_empty() && self.groups.as_ref().is_none_or(|g| g.is_empty()) {
            // nothing in it: still pulled down (a sheet goes) by a drag or a
            // two-finger scroll
            self.lay = None;
            self.scroll = 0.0;
            self.over = 0.0;
            if self.opts.pullable && self.interactive {
                let resp = ui.interact(area, egui::Id::unique(("media-grid", self.salt)), Sense::click_and_drag());
                let wheel_area = self.wheel_rect.unwrap_or(area);
                let still = now - self.wheel_last < 0.2;
                if !self.wheel_off && (still || ui.input(|i| i.pointer.hover_pos()).is_some_and(|p| wheel_area.contains(p))) {
                    self.input(ui, &mut out, now);
                    self.over = 0.0;
                }
                if resp.drag_started() {
                    self.gest_top = true;
                }
                if resp.dragged() && self.may_pull(resp.drag_delta().y) {
                    out.pull += resp.drag_delta().y;
                }
                if resp.drag_stopped() {
                    out.released = true;
                }
            }
            return out;
        }
        self.last_now = now;
        self.morph_t = 1.0;
        if let Some(m) = &self.morph {
            let t = ((now - m.start) / MORPH_SECS).clamp(0.0, 1.0) as f32;
            if t >= 1.0 {
                self.morph = None;
            } else {
                // ease out
                self.morph_t = 1.0 - (1.0 - t).powi(3);
                ui.ctx().request_repaint();
            }
        }
        let key = self.key_for(area.width(), self.level);
        if self.lay.is_none() || self.lay_key != key {
            // keep the item at the top in place across a resize
            let keep = self.lay.as_ref().and_then(|l| l.nearest(&self.secs, Pos2::new(PAD, self.scroll + HEADER_H)));
            let lay = self.layout_for(area.width(), self.level);
            if let (Some(i), Some(_)) = (keep, self.lay.as_ref()) {
                let s = Layout::section_of(&self.secs, i);
                let y = lay.cell_rect(&self.secs, s, i).top() - HEADER_H;
                self.lay = Some(lay);
                self.set_scroll(if self.scroll > 1.0 { y } else { 0.0 });
            } else {
                self.lay = Some(lay);
            }
            self.lay_key = key;
        }
        if let Some(i) = self.reveal.take() {
            if i < self.items.len() {
                let lay = self.lay.as_ref().unwrap();
                let s = Layout::section_of(&self.secs, i);
                let r = lay.cell_rect(&self.secs, s, i);
                let (top, bottom) = (self.scroll + PIN_H, self.scroll + area.height());
                if r.top() < top || r.bottom() > bottom {
                    self.set_scroll(r.center().y - area.height() / 2.0);
                    self.target = None;
                }
            }
        }

        let resp = ui.interact(area, egui::Id::unique(("media-grid", self.salt)), if self.interactive { Sense::click_and_drag() } else { Sense::hover() });
        let hover = if self.interactive { ui.input(|i| i.pointer.hover_pos()).filter(|p| area.contains(*p)) } else { None };
        let wheel_area = self.wheel_rect.unwrap_or(area);
        // a scroll that began here stays here when the sheet moves out from
        // under the pointer
        let still = now - self.wheel_last < 0.2;
        if self.interactive && !self.wheel_off && (still || ui.input(|i| i.pointer.hover_pos()).is_some_and(|p| wheel_area.contains(p))) {
            self.input(ui, &mut out, now);
        }
        self.scrollbar(ui, &resp, area, now);
        // press and hold a cell, then move: it lifts off to be dragged out
        let mut hold_click = false;
        let (pressed, down, ppos) = ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.pointer.interact_pos()));
        if !down {
            self.lift_drag = false;
        }
        if self.interactive && self.zoom.is_none() && self.bar_drag.is_none() {
            if pressed && resp.hovered() {
                self.press = ppos.and_then(|p| match self.hit(p) {
                    Some(Hit::Cell(i)) => Some(Press { at: now, origin: p, index: i, armed: false }),
                    _ => None,
                });
            }
            if let Some(pr) = self.press.as_mut() {
                match ppos {
                    _ if !down => {
                        // a hold let go where it was: the look ends, no click
                        hold_click = pr.armed;
                        self.press = None;
                    }
                    Some(p) => {
                        let held = (now - pr.at) as f32;
                        // growing or open: it lifts off when moved (else a drag scrolls)
                        let grown = pr.armed || (!self.peek_hold && held >= grow_at());
                        // once growing, only leaving its own cell (as laid
                        // out) counts as moving
                        let moved = match self.lay.as_ref().filter(|_| grown && !self.peek_hold) {
                            Some(lay) => {
                                let s = Layout::section_of(&self.secs, pr.index);
                                let cell = lay.cell_rect(&self.secs, s, pr.index).translate(Vec2::new(area.left(), area.top() - self.scroll));
                                !cell.contains(p)
                            }
                            None => p.distance(pr.origin) > 4.0,
                        };
                        if !grown && moved {
                            self.press = None; // an ordinary drag (scrolls)
                        } else if !pr.armed && (now - pr.at) as f32 >= tune::HOLD_PLAY && self.peek_hold {
                            // held: a look at the whole picture until let go
                            pr.armed = true;
                            self.peek = Some(pr.index);
                        } else if pr.armed && self.peek_hold {
                            // peeking: moving doesn't lift it off
                        } else if !pr.armed && !moved && held >= PEEK_AT && !self.peek_hold {
                            // held: a look at the whole item (its motion plays)
                            // until let go; selection starts only with a
                            // right-click or a sideways swipe
                            pr.armed = true;
                            self.peek = Some(pr.index);
                        } else if grown && moved && !self.peek_hold {
                            // moved while it opens or is open: no look, it
                            // lifts off to be dragged out instead
                            let i = pr.index;
                            self.press = None;
                            self.peek = None;
                            self.lift_drag = true;
                            if let Some(m) = self.items.get(i) {
                                let mut req = vec![(m.clone(), self.rect_of(i))];
                                // held on one of a selection: the whole selection
                                // goes, the on-screen ones flying into the stack
                                if self.selecting && self.selected.contains(&m.id) && self.selected.len() > 1 {
                                    let many = self.selected.len() > 50;
                                    let area = self.area;
                                    for (j, o) in self.items.iter().enumerate() {
                                        if j == i || !self.selected.contains(&o.id) {
                                            continue;
                                        }
                                        let r = self.rect_of(j).filter(|r| !many || r.intersects(area));
                                        req.push((o.clone(), r));
                                    }
                                    // the held one on top, the nearest ones behind it
                                    let at: HashMap<i64, usize> = self.items.iter().enumerate().map(|(k, m)| (m.id, k)).collect();
                                    req[1..].sort_by_key(|(m, _)| at.get(&m.id).map_or(usize::MAX, |k| k.abs_diff(i)));
                                }
                                self.lift_req = Some(req);
                            }
                        }
                        ui.ctx().request_repaint();
                    }
                    None => self.press = None,
                }
            }
        } else {
            self.press = None;
        }
        if self.press.is_none() {
            self.peek = None;
        }
        // (a press already growing its cell neither scrolls nor sweeps)
        let armed = self.lift_drag || self.press.as_ref().is_some_and(|p| p.armed || (!self.peek_hold && (now - p.at) as f32 >= grow_at()));
        // a sideways drag that starts on a cell sweeps cells into the selection
        if self.interactive && self.bar_drag.is_none() && !armed && self.zoom.is_none() && resp.drag_started() {
            let origin = ui.input(|i| i.pointer.press_origin());
            if let (Some(o), Some(p)) = (origin, ppos) {
                let d = p - o;
                if d.length() > 4.0 && d.x.abs() > d.y.abs() * 1.2 {
                    if let Some(Hit::Cell(i)) = self.hit(o) {
                        self.enter_selection();
                        self.press = None;
                        let deselect = self.selected.contains(&self.items[i].id);
                        self.sweep = Some(Sweep { anchor: i, deselect, base: self.selected.clone(), lo: usize::MAX, hi: 0 });
                        self.sweep_to(i);
                    }
                }
            }
        }
        if self.sweep.is_some() {
            if !down || resp.drag_stopped() {
                let sw = self.sweep.take();
                // a sweep that took everything off: selection mode ends
                if sw.is_some_and(|s| s.deselect) && self.selected.is_empty() && !self.pick {
                    self.exit_selection();
                }
            } else if let Some(p) = ppos {
                // near the top or bottom edge: scroll along
                let edge = 56.0;
                let v = if p.y < area.top() + edge {
                    -(area.top() + edge - p.y) / edge
                } else if p.y > area.bottom() - edge {
                    (p.y - (area.bottom() - edge)) / edge
                } else {
                    0.0
                };
                if v != 0.0 {
                    self.set_scroll(self.scroll + v.clamp(-1.0, 1.0) * 900.0 * ui.input(|i| i.stable_dt).min(0.05));
                    ui.ctx().request_repaint();
                }
                let q = Pos2::new(p.x.clamp(area.left() + 1.0, area.right() - 1.0), p.y.clamp(area.top() + 1.0, area.bottom() - 1.0));
                let content = Pos2::new(q.x - area.left(), q.y - area.top() + self.scroll);
                if let Some(i) = self.lay.as_ref().and_then(|l| l.nearest(&self.secs, content)) {
                    self.sweep_to(i);
                }
            }
        }
        // dragging the content (touchscreen, or the mouse) scrolls it, then glides
        if self.interactive && self.bar_drag.is_none() && !armed && self.sweep.is_none() {
            if resp.drag_started() {
                self.fling = 0.0;
                self.target = None;
                self.gest_top = self.scroll <= 0.5;
            }
            if resp.dragged() {
                let d = resp.drag_delta().y;
                if self.may_pull(d) {
                    out.pull += d;
                } else if self.band_hands_over(d, &mut out) {
                } else {
                    self.move_by(d);
                    self.last_move = now;
                }
            }
            if resp.drag_stopped() {
                out.released = true;
                if !self.pulling {
                    let v = ui.input(|i| i.pointer.velocity().y);
                    self.fling = if v.abs() > tune::MOMENTUM_MIN { v.clamp(-tune::MOMENTUM_MAX, tune::MOMENTUM_MAX) } else { 0.0 };
                }
            }
        }
        // wheel-message touchpad scrolling stopped: glide on like a drag
        if let Some(&(last, _)) = self.pad_hist.last() {
            if now - last > 0.06 {
                let v: f32 = self.pad_hist.iter().filter(|(t, _)| last - t <= 0.1).map(|(_, d)| d).sum::<f32>() / 0.1;
                self.pad_hist.clear();
                if v.abs() > tune::MOMENTUM_MIN && self.fling == 0.0 {
                    self.fling = v.clamp(-tune::MOMENTUM_MAX, tune::MOMENTUM_MAX);
                }
            } else {
                ui.ctx().request_repaint();
            }
        }
        if self.fling != 0.0 {
            self.set_scroll(self.scroll - self.fling * dt);
            self.fling *= (-tune::MOMENTUM_DECAY * dt).exp();
            if self.fling.abs() < tune::MOMENTUM_STOP || self.scroll <= 0.0 || self.scroll >= self.max_scroll() {
                self.fling = 0.0;
            }
            self.last_move = now;
            ui.ctx().request_repaint();
        }

        // momentum-free animation of wheel notches
        if let Some(t) = self.target {
            let t = t.clamp(0.0, self.max_scroll());
            let k = 1.0 - (-dt * 16.0).exp();
            let s = self.scroll + (t - self.scroll) * k;
            if (s - t).abs() < 0.5 {
                self.scroll = t;
                self.target = None;
            } else {
                self.scroll = s;
                ui.ctx().request_repaint();
            }
            self.last_move = now;
        }
        self.set_scroll(self.scroll);
        // the rubber band springs back once nothing holds it
        if self.over > 0.0 && !resp.dragged() && now - self.wheel_last > 0.08 {
            self.over *= (-dt * 13.0).exp();
            if self.over < 0.3 {
                self.over = 0.0;
            }
            ui.ctx().request_repaint();
        }

        let mut moving = false;
        if let Some(z) = &mut self.zoom {
            moving |= z.t.step(dt);
            if z.t.value >= 0.999 && z.t.settled() {
                self.zoom = None;
            }
        }
        moving |= self.pin.step(dt);
        moving |= self.sel_t.step(dt);
        self.fit.target = if self.level >= SINGLE { 1.0 } else { 0.0 };
        moving |= self.fit.step(dt);
        // full-quality pictures once a column is wider than a fifth of the screen
        {
            let screen = ui.ctx().input(|i| i.viewport().monitor_size).map(|s| s.x).filter(|w| *w > 0.0).unwrap_or(ui.ctx().content_rect().width());
            // (faces are zoomed in: always cut from the photo)
            self.hires_on = (self.faces.is_some() || self.lay.as_ref().is_some_and(|l| l.cell > screen / 5.0)) && self.zoom.is_none();
            // fast scrolling loads nothing (what's already there still shows)
            let still = now - self.moved_at >= 0.12 || (self.scroll - self.pv_scroll).abs() < 6.0;
            self.hires_ask = self.hires_on && still && self.morph.is_none();
            if self.hires_on {
                HIRES.with(|h| h.borrow_mut().pump(ui.ctx(), now));
            }
            // GIFs loop in place once a column is wider than a third of the screen
            self.loop_on = self.faces.is_none() && self.zoom.is_none() && self.morph.is_none() && self.lay.as_ref().is_some_and(|l| l.cell > screen / 3.0);
            self.loop_calm = still;
            if (self.hires_on || self.loop_on) && !still {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(130));
            }
        }
        for (s, _, _) in self.turns.values_mut() {
            moving |= s.step(dt);
        }
        for s in self.vanish.values_mut() {
            moving |= s.step(dt);
        }
        for s in self.sel_k.values_mut() {
            moving |= s.step(dt);
        }
        self.sel_k.retain(|_, s| !s.settled());
        self.bar.target = if now - self.last_move < 0.9 || self.bar_drag.is_some() { 1.0 } else { 0.0 };
        moving |= self.bar.step(dt);
        if self.bar.target > 0.5 && self.bar_drag.is_none() {
            // wake once, when it's time for the bar to fade
            let left = (0.9 - (now - self.last_move)).max(0.0) + 0.01;
            ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(left));
        }

        // draw
        let painter = ui.painter_at(area);
        let hovered = hover.and_then(|p| self.hit(p)).and_then(|h| if let Hit::Cell(i) = h { Some(i) } else { None });
        let lay = self.lay.clone().unwrap();
        if let Some(z) = &self.zoom {
            let t = z.t.value.clamp(0.0, 1.0);
            let k = lay.cell / z.old.cell;
            let old_xf = Xf { anchor: z.a_old, scale: 1.0 + (k - 1.0) * t, shift: (z.a_new - z.a_old) * t };
            let new_xf = Xf { anchor: z.a_new, scale: 1.0 / k + (1.0 - 1.0 / k) * t, shift: (z.a_old - z.a_new) * (1.0 - t) };
            let (old, old_scroll) = (z.old.clone(), z.old_scroll);
            self.draw_layer(&painter, &old, old_scroll, old_xf, 1.0 - t, cache, durations, None);
            self.draw_layer(&painter, &lay, self.scroll, new_xf, t, cache, durations, None);
        } else {
            let s = self.scroll();
            // the hover preview: under the cell while it loads (the player
            // opens its file only once it paints), over it once playing
            let scrolling_input = ui.input(|i| i.smooth_scroll_delta() != Vec2::ZERO || i.events.iter().any(|e| matches!(e, egui::Event::MouseWheel { .. })));
            const STILL: f64 = 0.12;
            let hov_id = hovered.and_then(|i| self.items.get(i)).map(|m| m.id);
            if (self.scroll - self.pv_scroll).abs() > 0.01 || scrolling_input {
                if now - self.moved_at >= STILL {
                    self.scroll_cell = hov_id;
                } else if self.scroll_cell != hov_id {
                    self.scroll_cell = None;
                }
                self.moved_at = now;
            }
            self.pv_scroll = self.scroll;
            let still = now - self.moved_at >= STILL || (self.scroll_cell.is_some() && self.scroll_cell == hov_id);
            if !still {
                ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(STILL - (now - self.moved_at) + 0.005));
            }
            // (and not while the check boxes are still animating away)
            let live = still && resp.hovered() && !self.selecting && self.sel_t.value <= 0.002 && self.sel_k.is_empty() && self.morph.is_none() && self.bar_drag.is_none() && self.lifted.is_empty();
            self.pv_cell = self.preview(ui, hovered.filter(|_| live), now);
            self.pv_missing = self.pv_cell.is_some() && PREVIEW.with(|pv| pv.borrow().missing);
            self.draw_layer(&painter, &lay, s, Xf::ID, 1.0, cache, durations, hovered);
        }
        self.draw_pinned(&painter, area);
        self.draw_bar(&painter, area);
        self.sel_buttons(ui, area);
        if self.opts.tools {
            let a = 1.0 - self.sel_t.value.clamp(0.0, 1.0);
            let live = self.interactive && !self.selecting;
            self.tools(ui, Pos2::new(area.right() - 30.0, area.top() + 30.0), a, live, true);
        }

        // clicks
        // (a held finger is a look, not a right-click)
        let held = self.peek.is_some() || self.press.as_ref().is_some_and(|p| p.armed);
        if self.interactive && self.zoom.is_none() {
            if resp.clicked() && !hold_click {
                if let Some(p) = resp.interact_pointer_pos() {
                    match self.hit(p) {
                        Some(Hit::Cell(i)) if self.selecting => {
                            let id = self.items[i].id;
                            let on = !self.selected.contains(&id);
                            self.set_sel(id, on);
                            // the last one unpicked: selection mode ends
                            if !on && self.selected.is_empty() && !self.pick {
                                self.exit_selection();
                            }
                        }
                        Some(Hit::Cell(i)) => {
                            if let Some(r) = self.rect_of(i) {
                                out.event = Some(GridEvent::Open { index: i, rect: r });
                            }
                        }
                        Some(Hit::Header(s)) if self.chev() && self.secs[s].chev => out.event = Some(GridEvent::Month(self.secs[s].ym)),
                        _ => {}
                    }
                }
            }
            // right-click on the selection: its "..." menu, at the cursor
            // (outside selection mode: that one item is selected first)
            let menu_click = !held && crate::touch::right_clicked(ui.ctx(), &resp);
            if self.sel_more && !self.pick && menu_click {
                if let Some(p) = resp.interact_pointer_pos() {
                    self.right_click_at(p);
                }
            }
            if let Some(label) = self.opts.context_label {
                if menu_click {
                    let at = resp.interact_pointer_pos();
                    self.ctx_item = at.and_then(|p| self.hit(p)).and_then(|h| if let Hit::Cell(i) = h { Some(i) } else { None }).zip(at).map(|(i, p)| (i, p, now));
                }
                if let Some((i, at, t0)) = self.ctx_item {
                    // the same look as the viewer's "..." menu, growing from the click
                    let t = (((now - t0) / 0.16) as f32).clamp(0.0, 1.0);
                    let t = 1.0 - (1.0 - t).powi(3);
                    let (w, row, pad) = (236.0, 34.0, 6.0);
                    let k = 0.92 + 0.08 * t;
                    let screen = ui.ctx().content_rect();
                    let x = at.x.min(screen.right() - w - 8.0);
                    let y = at.y.min(screen.bottom() - row - pad * 2.0 - 8.0);
                    let card = Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, row + pad * 2.0) * k);
                    let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique(("grid-ctx", self.salt)));
                    let p = ui.ctx().layer_painter(layer);
                    p.rect_filled(card.translate(Vec2::new(0.0, 4.0)).expand(2.0), 12.0, Color32::from_black_alpha((70.0 * t) as u8));
                    p.rect(card, crate::theme::R_MENU, crate::theme::MENU.gamma_multiply(t), egui::Stroke::new(1.0, Color32::from_white_alpha((18.0 * t) as u8)), egui::StrokeKind::Inside);
                    let r = Rect::from_min_size(Pos2::new(card.left() + 5.0, card.top() + pad * k), Vec2::new(card.width() - 10.0, row * k));
                    let item = egui::Area::new(egui::Id::unique(("grid-ctx-row", self.salt)))
                        .order(egui::Order::Foreground)
                        .fixed_pos(r.min)
                        .show(ui.ctx(), |ui| {
                            // the whole card swallows presses, the row on top
                            ui.interact(card, egui::Id::unique(("grid-ctx-card", self.salt)), Sense::click_and_drag());
                            ui.allocate_rect(Rect::from_min_size(r.min, r.size()), Sense::click_and_drag())
                        });
                    let row_resp = item.inner;
                    if row_resp.hovered() {
                        p.rect_filled(r, 6.0, Color32::from_white_alpha((20.0 * t) as u8));
                    }
                    p.text(Pos2::new(r.left() + 12.0, r.center().y), Align2::LEFT_CENTER, label, FontId::proportional(crate::theme::TEXT_LABEL), Color32::from_gray(235).gamma_multiply(t));
                    if t < 1.0 {
                        ui.ctx().request_repaint();
                    }
                    if row_resp.clicked() {
                        out.event = Some(GridEvent::Context(i));
                        self.ctx_item = None;
                    } else if ui.input(|i| i.key_pressed(egui::Key::Escape))
                        || (ui.input(|i| i.pointer.any_pressed()) && !ui.input(|i| i.pointer.interact_pos()).is_some_and(|q| card.contains(q)) && !menu_click)
                    {
                        self.ctx_item = None;
                    }
                }
            }
        }
        if moving {
            ui.ctx().request_repaint();
        }
        out
    }

    fn input(&mut self, ui: &egui::Ui, out: &mut GridOut, now: f64) {
        let (events, zoom) = ui.input(|i| (i.events.clone(), i.zoom_delta()));
        let h = self.area.height();
        for e in &events {
            let egui::Event::MouseWheel { unit, delta, modifiers, source, phase } = e else { continue };
            if *phase == TouchPhase::End || *phase == TouchPhase::Cancel {
                out.released = true;
            }
            if modifiers.ctrl || modifiers.command {
                continue; // zoom_delta
            }
            let momentum = *source == egui::MouseWheelSource::Momentum;
            if momentum {
                self.wheel_last = now;
            }
            let d = match unit {
                egui::MouseWheelUnit::Point => delta.y,
                egui::MouseWheelUnit::Line => {
                    let notch = *source == egui::MouseWheelSource::Wheel
                        || (*source == egui::MouseWheelSource::Unknown && delta.x == 0.0 && (delta.y - delta.y.round()).abs() < 1e-3);
                    if notch && !self.pulling {
                        let base = self.target.unwrap_or(self.scroll);
                        self.target = Some((base - delta.y * tune::NOTCH_PTS).clamp(0.0, self.max_scroll()));
                        self.last_move = now;
                        continue;
                    }
                    let d = delta.y * tune::FRACT_LINE_PTS;
                    if !self.pulling {
                        self.pad_hist.push((now, d));
                    }
                    d
                }
                egui::MouseWheelUnit::Page => delta.y * h,
            };
            // fingers landing: a gesture that begins at the top may pull the sheet
            if *phase == TouchPhase::Start && !momentum {
                self.gest_top = self.scroll <= 0.5;
            }
            if d == 0.0 {
                continue;
            }
            self.fling = 0.0;
            if !momentum {
                // a new gesture: may it pull the sheet? only if it starts at the top
                if *phase == TouchPhase::Start || now - self.wheel_last > 0.15 {
                    self.gest_top = self.scroll <= 0.5;
                }
                self.wheel_last = now;
            }
            if !momentum && self.may_pull(d) {
                out.pull += d;
                self.target = None;
                continue;
            }
            if !momentum && self.band_hands_over(d, out) {
                continue;
            }
            if momentum && self.pulling {
                continue;
            }
            self.target = None;
            if momentum {
                self.set_scroll(self.scroll - d);
            } else {
                self.move_by(d);
            }
            self.last_move = now;
        }
        // pinch: change the column count around the pointer
        if (zoom - 1.0).abs() > 1e-4 {
            self.pinch *= zoom;
            if let Some(p) = ui.input(|i| i.pointer.hover_pos()) {
                if self.pinch > PINCH_STEP {
                    self.pinch = 1.0;
                    self.change_level(1, p);
                } else if self.pinch < 1.0 / PINCH_STEP {
                    self.pinch = 1.0;
                    self.change_level(-1, p);
                }
            }
        }
    }

    /// Bigger (`dir` 1) or smaller (-1) cells, keeping the item under `p` under it.
    fn change_level(&mut self, dir: i32, p: Pos2) {
        let Some(old) = self.lay.clone() else { return };
        let mut level = self.level as i32;
        let w = self.area.width();
        let new = loop {
            level += dir;
            if level < 0 || level >= LEVELS as i32 {
                return;
            }
            let l = self.layout_for(w, level as usize);
            if l.cols != old.cols || l.single != old.single {
                break l;
            }
        };
        let content = |q: Pos2, scroll: f32| Pos2::new(q.x - self.area.left(), q.y - self.area.top() + scroll);
        let Some(i) = old.nearest(&self.secs, content(p, self.scroll)) else { return };
        let s = Layout::section_of(&self.secs, i);
        let ro = old.cell_rect(&self.secs, s, i);
        let rn = new.cell_rect(&self.secs, s, i);
        // where in the old cell the pointer is, kept for the new one
        let f = ((content(p, self.scroll) - ro.min) / ro.size()).clamp(Vec2::ZERO, Vec2::splat(1.0));
        let new_scroll = rn.top() + f.y * rn.height() - (p.y - self.area.top());
        let a_old = ro.center() + Vec2::new(self.area.left(), self.area.top() - self.scroll);
        let old_scroll = self.scroll;
        self.level = level as usize;
        self.lay_key = self.key_for(w, self.level);
        self.lay = Some(new);
        self.set_scroll(new_scroll);
        self.target = None;
        let lay = self.lay.as_ref().unwrap();
        let a_new = lay.cell_rect(&self.secs, s, i).center() + Vec2::new(self.area.left(), self.area.top() - self.scroll);
        // carry on from a column change still fading
        let mut t = Spring::with(0.0, crate::tune::GRID_ZOOM, 0.002);
        t.target = 1.0;
        self.zoom = Some(ZoomFx { old, old_scroll, a_old, a_new, t });
    }

    fn hit(&self, p: Pos2) -> Option<Hit> {
        let lay = self.lay.as_ref()?;
        // the pinned month bar sits over the cells
        if let Some(s) = self.pin_sec {
            if self.pin_rect.expand(6.0).contains(p) && self.pin.value > 0.3 {
                return Some(Hit::Header(s));
            }
        }
        let q = Pos2::new(p.x - self.area.left(), p.y - self.area.top() + self.scroll);
        if let Some(i) = lay.item_at(&self.secs, q) {
            return Some(Hit::Cell(i));
        }
        let s = lay.section_at(q.y);
        (q.y >= lay.ys[s] && q.y < lay.ys[s] + HEADER_H).then_some(Hit::Header(s))
    }

    /// The pinned bar's y offset from the area top (negative while the next
    /// month's header pushes it off).
    fn pin_offset(&self, lay: &Layout) -> f32 {
        let Some(s) = self.pin_sec else { return 0.0 };
        match lay.ys.get(s + 1) {
            Some(next) => (next - self.scroll - PIN_H - self.pin_drop).min(0.0),
            None => 0.0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_layer(
        &mut self,
        painter: &egui::Painter,
        lay: &Layout,
        scroll: f32,
        xf: Xf,
        alpha: f32,
        cache: &mut ThumbCache,
        durations: &mut Durations,
        _hovered: Option<usize>,
    ) {
        if alpha <= 0.002 {
            return;
        }
        let area = self.area;
        let origin = Vec2::new(area.left(), area.top() - scroll);
        let (y0, y1) = (xf.inverse_y(area.top()) - area.top() + scroll, xf.inverse_y(area.bottom()) - area.top() + scroll);
        let (y0, y1) = (y0.min(y1), y0.max(y1));
        let first = lay.section_at(y0);
        let pinned = self.pin_sec;
        let bold = FontFamily::Name("bold".into());
        // cells this small (by the layer's own level, not the size mid-zoom)
        // make do with the small thumbnails; faces are zoomed into, so not them
        let small = !lay.single && self.faces.is_none() && lay.cell < SIZES[2] && lay.cell * painter.ctx().pixels_per_point() <= tv_thumbs::SMALL_SIDE as f32;
        let thumb_of: fn(&mut ThumbCache, &tv_thumbs::ThumbKey) -> Thumb = if small { ThumbCache::get_small } else { ThumbCache::get };
        for s in first..self.secs.len() {
            let sy = lay.ys[s];
            if sy > y1 {
                break;
            }
            // header (hidden under its pinned copy)
            if sy + HEADER_H > y0 && !(xf.scale == 1.0 && pinned == Some(s) && sy < scroll + 1.0) {
                let hy = match self.morph.as_ref().and_then(|m| m.heads.get(&self.secs[s].ym)) {
                    Some(old) => old + (sy - old) * self.morph_t,
                    None => sy,
                };
                if self.groups.is_some() {
                    // the label in a pill, centred (the pinned month's look);
                    // the host draws its buttons in the rest of the row
                    if alpha >= 0.5 {
                        let hr = Rect::from_min_size(Pos2::new(lay.left, hy), Vec2::new(area.width() - lay.left * 2.0, HEADER_H));
                        self.head_rects.push((s, xf.rect(hr.translate(origin))));
                    }
                    let size = 15.0 * xf.scale.sqrt();
                    let c = xf.apply(Pos2::new(area.center().x - area.left(), hy + HEADER_H - 14.0) + origin);
                    let w = painter.layout_no_wrap(self.secs[s].label.clone(), FontId::new(size, bold.clone()), Color32::WHITE).size().x
                        + if self.chev() && self.secs[s].chev { size * 0.7 + 6.0 } else { 0.0 };
                    let pill = Rect::from_center_size(Pos2::new(c.x, c.y - size * 0.55), Vec2::new(w + 24.0, size + 12.0));
                    painter.rect_filled(pill, pill.height() / 2.0, Color32::from_white_alpha(16).gamma_multiply(alpha));
                    self.header_text(painter, s, c, size, bold.clone(), Color32::from_gray(235).gamma_multiply(alpha));
                } else {
                let c = xf.apply(Pos2::new(area.center().x - area.left(), hy + HEADER_H - 14.0) + origin);
                self.header_text(painter, s, c, 15.0 * xf.scale.sqrt(), FontFamily::Proportional, Color32::from_gray(215).gamma_multiply(alpha));
                }
            }
            let sec = &self.secs[s];
            let n = sec.end - sec.start;
            let rows = match &lay.packed {
                Some((rw, _)) if n > 0 => rw[sec.end - 1] as usize + 1,
                Some(_) => 0,
                None => n.div_ceil(lay.cols),
            };
            let pitch = lay.cell_h + GAP;
            // mid-morph a cell may still be on screen from its old place
            let slack = if self.morph.is_some() { area.height() } else { 0.0 };
            let r0 = ((y0 - slack - sy - HEADER_H) / pitch).floor().max(0.0) as usize;
            let r1 = (((y1 + slack - sy - HEADER_H) / pitch).ceil().max(0.0) as usize).min(rows);
            for row in r0..r1 {
                for i in lay.row_items(&self.secs, s, row) {
                    let mut cr = lay.cell_rect(&self.secs, s, i);
                    let mut alpha = alpha;
                    if let Some(m) = &self.morph {
                        let k = self.morph_t;
                        match m.cells.get(&self.items[i].id) {
                            Some(old) => cr = Rect::from_min_size(old.min + (cr.min - old.min) * k, cr.size()),
                            None => {
                                // new: fades and grows in where it lands
                                alpha *= k;
                                cr = Rect::from_center_size(cr.center(), cr.size() * (0.85 + 0.15 * k));
                            }
                        }
                    }
                    let r = xf.rect(cr.translate(origin));
                    if !r.intersects(area) {
                        continue;
                    }
                    if self.hole == Some(i) {
                        painter.rect_filled(r, 2.0, self.opts.bg);
                        // its thumbnail kept loaded: it's what shows the frame the viewer lands
                        let _ = thumb_of(cache, &self.items[i].thumb);
                        continue;
                    }
                    let m = &self.items[i];
                    // held, ready to lift: pressed in a little (Review Faces);
                    // elsewhere it grows until the look opens
                    let r = match &self.press {
                        Some(p) if p.armed && p.index == i && self.peek_hold => Rect::from_center_size(r.center(), r.size() * 0.94),
                        Some(p) if p.index == i && !self.peek_hold => Rect::from_center_size(r.center(), r.size() * grow_scale(self.last_now - p.at)),
                        _ => r,
                    };
                    let alpha = if self.lifted.contains(&m.id) {
                        let fade_in = match self.lift_in {
                            Some((id, f)) if id == m.id => f,
                            _ => 1.0,
                        };
                        alpha * 0.3 * fade_in * (1.0 - self.lift_dark)
                    } else {
                        alpha
                    };
                    let white = Color32::WHITE.gamma_multiply(alpha);
                    // selected: a little smaller, with rounder corners
                    let k = self.sel_value(m.id);
                    let r = if k != 0.0 { Rect::from_center_size(r.center(), r.size() * (1.0 - 0.1 * k)) } else { r };
                    // deleted: shrinking into nothing
                    let r = match self.vanish.get(&m.id) {
                        Some(v) if v.value <= 0.01 => continue,
                        Some(v) => Rect::from_center_size(r.center(), r.size() * v.value.clamp(0.0, 1.0)),
                        None => r,
                    };
                    // the single column: the picture in its own shape, centred
                    // in its row (it grows into it from the square crop)
                    if self.hide_cell == Some(m.id) {
                        painter.rect_filled(r, 6.0, Color32::from_gray(24).gamma_multiply(alpha));
                        continue;
                    }
                    let thumb_now = thumb_of(cache, &m.thumb);
                    let r = match (self.fit.value > 0.001, &thumb_now) {
                        (true, Thumb::Ready { size, .. }) if size.x > 0.0 && size.y > 0.0 => {
                            if self.shapes.len() > 4096 {
                                self.shapes.clear();
                            }
                            self.shapes.insert(m.id, *size);
                            let f = self.fit.value.clamp(0.0, 1.0);
                            let k = (r.width() / size.x).min(r.height() / size.y);
                            let fr = Rect::from_center_size(r.center(), *size * k);
                            Rect::from_min_max(r.min + (fr.min - r.min) * f, r.max + (fr.max - r.max) * f)
                        }
                        _ => r,
                    };
                    let radius = (2.0 + 8.0 * k.clamp(0.0, 1.2)).min(r.width() / 2.0).max(0.0);
                    // turning in place: the old thumbnail turned, until the
                    // new upright one is ready (then whatever turn is left)
                    let mut turn = None;
                    if let Some((s, old, was)) = self.turns.get(&m.id) {
                        // the turned thumbnail is in: a rewritten file's new
                        // one, or the edited one standing in for it
                        // (by the override's id: a small thumbnail giving way to the
                        // 256 px one is not a new picture)
                        let changed = *old != m.thumb || cache.override_id(&m.thumb) != *was;
                        let fresh = matches!(thumb_of(cache, &m.thumb), Thumb::Ready { .. }) && changed;
                        if fresh && s.settled() {
                            self.turns.remove(&m.id);
                        } else if fresh {
                            turn = Some((s.value - s.target, m.thumb.clone()));
                        } else {
                            turn = Some((s.value, old.clone()));
                        }
                    }
                    if let Some((ang, key)) = turn {
                        if let Thumb::Ready { id, size, alpha: a } = thumb_of(cache, &key) {
                            // a square cell: shrink so the corners stay inside while it turns
                            let fit = 1.0 / (ang.cos().abs() + ang.sin().abs());
                            let uv = tv_thumbs::cover_uv(size, r.size(), 0.4);
                            let half = r.size() * 0.5 * fit;
                            let rot = egui::emath::Rot2::from_angle(ang);
                            let c = r.center();
                            let mut mesh = egui::Mesh::with_texture(id);
                            let tint = tv_thumbs::tint(a * alpha);
                            for (dx, dy, u) in [(-1.0, -1.0, uv.left_top()), (1.0, -1.0, uv.right_top()), (1.0, 1.0, uv.right_bottom()), (-1.0, 1.0, uv.left_bottom())] {
                                mesh.vertices.push(egui::epaint::Vertex { pos: c + rot * Vec2::new(dx * half.x, dy * half.y), uv: u, color: tint });
                            }
                            mesh.add_triangle(0, 1, 2);
                            mesh.add_triangle(0, 2, 3);
                            painter.add(egui::Shape::mesh(mesh));
                        }
                    } else {
                    painter.rect_filled(r, radius, Color32::from_gray(24).gamma_multiply(alpha));
                    // previewing: the video under the thumbnail, which fades
                    // off it (the player has to draw to load, so it always does)
                    // a big GIF loops in place the same way, from its own slot
                    // (it keeps its slot while the cells shrink, fading back)
                    let lp = if is_gif(&m.path) {
                        let want = self.loop_on && xf.scale == 1.0 && !self.lifted.contains(&m.id);
                        loop_cell(painter.ctx(), self.salt, m, want, self.loop_calm)
                    } else {
                        None
                    };
                    let pv = self.pv_cell.filter(|p| p.0 == i && xf.scale == 1.0 && lp.is_none());
                    if pv.is_some() {
                        paint_preview(painter, r, radius);
                    }
                    if lp.is_some() {
                        loop_paint(painter, self.salt, m.id, r, radius);
                    }
                    let alpha = match (pv, lp) {
                        (Some((_, f, _)), _) => alpha * (1.0 - f),
                        (_, Some(f)) => alpha * (1.0 - f),
                        _ => alpha,
                    };
                    if let Thumb::Ready { id, size, alpha: a } = thumb_now {
                        let face = self.faces.as_ref().and_then(|f| f.get(&m.id)).copied();
                        let uv = match face {
                            Some(f) => tv_thumbs::face_uv(f, size, r.size()),
                            None => tv_thumbs::cover_uv(size, r.size(), 0.4),
                        };
                        if radius > 2.5 {
                            painter.add(egui::Shape::Rect(egui::epaint::RectShape::filled(r, radius, tv_thumbs::tint(a * alpha)).with_texture(id, uv)));
                        } else {
                            painter.image(id, r, uv, tv_thumbs::tint(a * alpha));
                        }
                        // zoomed far in: the full picture over it, once scrolling slows
                        // (not over an edited one: the file's own picture isn't how it looks)
                        if self.hires_on && xf.scale == 1.0 && lp.is_none() && !self.lifted.contains(&m.id) && (face.is_some() || !cache.overridden(&m.thumb)) {
                            let side = (r.width().max(r.height()) * painter.ctx().pixels_per_point()).ceil() as u32;
                            let ask = self.hires_ask;
                            let now = self.last_now;
                            let got = match face {
                                // just the face's part, at the cell's size
                                Some(_) => {
                                    let key = format!("{}#{:.3},{:.3},{:.3},{:.3}", m.ident, uv.min.x, uv.min.y, uv.max.x, uv.max.y);
                                    HIRES.with(|h| h.borrow_mut().get_part(painter.ctx(), &key, &m.path, m.is_video, Some(uv), side, now, ask))
                                }
                                None => HIRES.with(|h| h.borrow_mut().get(painter.ctx(), &m.ident, &m.path, m.is_video, side, now, ask)),
                            };
                            if let Some((hid, hsize, fade)) = got {
                                let uv = if face.is_some() { Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)) } else { tv_thumbs::cover_uv(hsize, r.size(), 0.4) };
                                let tint = Color32::WHITE.gamma_multiply(alpha * fade);
                                if radius > 2.5 {
                                    painter.add(egui::Shape::Rect(egui::epaint::RectShape::filled(r, radius, tint).with_texture(hid, uv)));
                                } else {
                                    painter.image(hid, r, uv, tint);
                                }
                            }
                        }
                    }
                    }
                    // still loading once it was due: a ring, quickly in
                    // (a Live Photo turns its own badge instead)
                    let live_photo = m.motion.is_some() && !m.is_video && !is_gif(&m.path);
                    if let Some((_, _, spin)) = self.pv_cell.filter(|p| p.0 == i && p.2 > 0.0 && self.pv_missing) {
                        // its drive is unplugged
                        let size = (r.width() * 0.26).clamp(16.0, 34.0);
                        painter.text(r.center(), Align2::CENTER_CENTER, I_WARN, FontId::new(size, FontFamily::Name("icons".into())), Color32::from_rgb(255, 185, 0).gamma_multiply(spin));
                    } else if let Some((_, _, spin)) = self.pv_cell.filter(|p| p.0 == i && p.2 > 0.0 && !live_photo) {
                        let c = r.center();
                        let rad = (r.width() * 0.12).clamp(8.0, 16.0);
                        let t = self.last_now as f32 * 5.5;
                        let pts: Vec<Pos2> = (0..=24).map(|k| {
                            let a = t + k as f32 / 24.0 * 4.4;
                            c + Vec2::angled(a) * rad
                        }).collect();
                        painter.add(egui::Shape::line(pts, egui::Stroke::new(2.2, Color32::WHITE.gamma_multiply(spin))));
                    }
                    if self.dim_off && self.sel_t.value > 0.001 {
                        let d = (1.0 - k).clamp(0.0, 1.0) * self.sel_t.value.clamp(0.0, 1.0);
                        if d > 0.002 {
                            painter.rect_filled(r, 6.0, Color32::from_rgba_unmultiplied(18, 18, 22, (165.0 * d * alpha) as u8));
                        }
                    }
                    let st = self.sel_t.value;
                    if st > 0.001 && r.width() > 20.0 {
                        // the selection circle at the top left: an outline on
                        // every cell, filled (with a check) once picked
                        let rad = (r.width() * 0.11).clamp(6.0, 10.5);
                        let c = r.left_top() + Vec2::splat(rad + 6.0);
                        let ro = rad * st.max(0.0);
                        painter.circle_filled(c, ro, Color32::from_black_alpha((60.0 * alpha) as u8));
                        painter.circle_stroke(c, ro, egui::Stroke::new(1.6, white));
                        let f = (k * st).max(0.0);
                        if f > 0.001 {
                            painter.circle_filled(c, (rad + 0.8) * f, tv_people::deep(self.accent, false).gamma_multiply(alpha));
                            painter.circle_stroke(c, (rad + 0.8) * f, egui::Stroke::new(1.6, white));
                            painter.text(c, Align2::CENTER_CENTER, I_CHECK, FontId::new((rad * 1.05 * f).max(0.5), FontFamily::Name("icons".into())), white);
                        }
                    }
                    // badges grow with the cells: as set at the smallest size,
                    // 3.5x at the largest (follows the zoom smoothly)
                    let bk = 1.0 + 2.5 * ((r.width() - SIZES[0]) / (SIZES[SIZES.len() - 1] - SIZES[0])).clamp(0.0, 1.0);
                    if is_gif(&m.path) && r.width() > 40.0 {
                        let br = r.right_bottom();
                        let mut sh = egui::Mesh::default();
                        let clear = Color32::from_black_alpha(0);
                        sh.colored_vertex(br - Vec2::new(r.width() * 0.6, r.height() * 0.45), clear);
                        sh.colored_vertex(Pos2::new(br.x, br.y - r.height() * 0.45), clear);
                        sh.colored_vertex(br, Color32::from_black_alpha((70.0 * alpha) as u8));
                        sh.colored_vertex(Pos2::new(br.x - r.width() * 0.6, br.y), clear);
                        sh.add_triangle(0, 1, 2);
                        sh.add_triangle(0, 2, 3);
                        painter.add(egui::Shape::mesh(sh));
                        let size = 10.0 * bk;
                        let g = painter.layout_no_wrap("GIF".to_string(), FontId::new(size, bold.clone()), white);
                        let pad = Vec2::new(8.0, 2.0) * bk;
                        let pill = Rect::from_min_size(br - Vec2::new(6.0, 4.0) * bk - g.size() - pad, g.size() + pad);
                        painter.rect_stroke(pill, 3.0 * bk, egui::Stroke::new(1.3 * bk, white), egui::StrokeKind::Inside);
                        painter.galley(pill.center() - g.size() / 2.0, g, white);
                    }
                    if m.is_video && r.width() > 40.0 {
                        let d = durations.get(m);
                        // the faintest shade in the corner so the length reads on bright frames
                        let br = r.right_bottom();
                        let mut sh = egui::Mesh::default();
                        let clear = Color32::from_black_alpha(0);
                        sh.colored_vertex(br - Vec2::new(r.width() * 0.6, r.height() * 0.45), clear);
                        sh.colored_vertex(Pos2::new(br.x, br.y - r.height() * 0.45), clear);
                        sh.colored_vertex(br, Color32::from_black_alpha((70.0 * alpha) as u8));
                        sh.colored_vertex(Pos2::new(br.x - r.width() * 0.6, br.y), clear);
                        sh.add_triangle(0, 1, 2);
                        sh.add_triangle(0, 2, 3);
                        painter.add(egui::Shape::mesh(sh));
                        // 00:00 until the real length is read, then the numbers change
                        let size = 11.0 * bk;
                        // previewing: what's left, counting down
                        let d = match self.pv_cell.filter(|p| p.0 == i) {
                            Some(_) => preview_pos().map_or(d, |pos| (d - pos).max(0.0)),
                            None => d,
                        };
                        painter.text(br - Vec2::new(6.0, 4.0) * bk, Align2::RIGHT_BOTTOM, fmt_duration(d), FontId::new(size, bold.clone()), white);
                    }
                    // the top of what sits at the bottom left
                    let mut left_top = r.bottom();
                    if let Some(tag) = self.corner_tags.as_ref().and_then(|t| t.get(&m.id)).filter(|_| r.width() > 40.0) {
                        let g = painter.layout_no_wrap(tag.clone(), FontId::new(10.5 * bk, bold.clone()), white);
                        let pad = Vec2::new(7.0, 2.5) * bk;
                        let pill = Rect::from_min_size(r.left_bottom() + Vec2::new(5.0, -4.0) * bk - Vec2::new(0.0, g.size().y + pad.y * 2.0), g.size() + pad * 2.0);
                        painter.rect_filled(pill, pill.height() / 2.0, Color32::from_black_alpha((150.0 * alpha) as u8));
                        painter.galley(pill.min + pad, g, white);
                        left_top = pill.top();
                    }
                    if r.width() > 40.0 && crate::snaps::has_overlay(painter.ctx(), &m.path) {
                        // a snap's ghost: the bottom left corner (above a tag there)
                        let rad = 5.5 * bk;
                        let c = Pos2::new(r.left() + rad + 6.0 * bk, left_top - rad - 6.0 * bk);
                        painter.circle_filled(c, (rad + 5.0 * bk) * 0.9, Color32::from_black_alpha((40.0 * alpha) as u8));
                        crate::snaps::paint_ghost(painter, c, rad, white, 1.0);
                    }
                    if self.view.sort == Sort::Size && r.width() > 40.0 {
                        // sorted by size: each one's size at the top right
                        let tr = r.right_top();
                        // wide enough behind 5-6 characters, even on small cells
                        let gw = (11.0 * bk * 0.62 * 6.0 + 12.0 * bk) * 1.6;
                        let (sw, shh) = (gw.max(r.width() * 0.6).min(r.width()), (11.0 * bk * 2.6).max(r.height() * 0.45).min(r.height()));
                        let mut sh = egui::Mesh::default();
                        let clear = Color32::from_black_alpha(0);
                        sh.colored_vertex(Pos2::new(tr.x - sw, tr.y), clear);
                        sh.colored_vertex(tr, Color32::from_black_alpha((90.0 * alpha) as u8));
                        sh.colored_vertex(Pos2::new(tr.x, tr.y + shh), clear);
                        sh.colored_vertex(tr + Vec2::new(-sw, shh), clear);
                        sh.add_triangle(0, 1, 2);
                        sh.add_triangle(0, 2, 3);
                        painter.add(egui::Shape::mesh(sh));
                        let size = 11.0 * bk;
                        painter.text(tr + Vec2::new(-6.0, 4.0) * bk, Align2::RIGHT_TOP, crate::info::size_badge(m.size), FontId::new(size, bold.clone()), white);
                    }
                    if m.motion.is_some() && r.width() > 40.0 {
                        let rad = 5.0 * bk;
                        let c = r.right_bottom() - Vec2::splat(rad + 6.0 * bk);
                        // a soft shade so it reads on bright photos
                        painter.circle_filled(c, (rad + 5.0 * bk) * 0.9, Color32::from_black_alpha((40.0 * alpha) as u8));
                        // turns while it's still loading, yellow while it plays
                        let (fade, spin) = self.pv_cell.filter(|p| p.0 == i).map(|p| (p.1, p.2)).unwrap_or((0.0, 0.0));
                        let col = white.lerp_to_gamma(Color32::from_rgb(255, 204, 0).gamma_multiply(alpha), fade);
                        let rot = if spin > 0.0 && !self.pv_missing { self.last_now as f32 * 1.2 } else { 0.0 };
                        paint_live_badge_turned(painter, c, rad, col, rot);
                    }
                }
            }
        }
    }

    /// A month header: label (and chevron) centred on `c` (its baseline-ish centre).
    fn header_text(&self, painter: &egui::Painter, s: usize, c: Pos2, size: f32, family: FontFamily, color: Color32) {
        let g = painter.layout_no_wrap(self.secs[s].label.clone(), FontId::new(size, family), color);
        if self.chev() && self.secs[s].chev {
            let ch = painter.layout_no_wrap(I_CHEVRON.to_string(), FontId::new(size * 0.7, FontFamily::Name("icons".into())), color);
            let w = g.size().x + 6.0 + ch.size().x;
            let left = c.x - w / 2.0;
            painter.galley(Pos2::new(left, c.y - g.size().y), g.clone(), color);
            // turns from > to v while its month is expanded
            let ym = self.secs[s].ym;
            let turn = crate::anim::animate_bool(painter.ctx(), egui::Id::unique((self.salt, "chev", ym)), self.expanded.contains(&ym), crate::anim::STANDARD);
            let cc = Pos2::new(left + g.size().x + 6.0 + ch.size().x / 2.0, c.y - g.size().y / 2.0 - 1.0);
            let ang = turn * std::f32::consts::FRAC_PI_2;
            let half = ch.size() / 2.0;
            let pos = cc - egui::emath::Rot2::from_angle(ang) * half;
            painter.add(egui::epaint::TextShape::new(pos, ch, color).with_angle(ang));
        } else {
            painter.galley(Pos2::new(c.x - g.size().x / 2.0, c.y - g.size().y), g, color);
        }
    }

    /// The sticky month: once a header scrolls past the top it springs into a
    /// bolder title pinned there, until the next month's header pushes it off.
    fn draw_pinned(&mut self, painter: &egui::Painter, area: Rect) {
        if self.groups.is_some() {
            self.pin_sec = None;
            self.pin_rect = Rect::NOTHING;
            return;
        }
        let Some(lay) = self.lay.clone() else { return };
        let sec = (self.scroll > lay.ys.first().copied().unwrap_or(0.0) + 0.5).then(|| lay.section_at(self.scroll));
        if sec != self.pin_sec {
            // a new month reaching the top springs in from the plain header
            if sec.is_some() {
                self.pin.value = 0.0;
                self.pin.velocity = 0.0;
            }
            self.pin_sec = sec.or(self.pin_sec);
            if sec.is_none() {
                self.pin.target = 0.0;
            }
        }
        if sec.is_some() {
            self.pin.target = 1.0;
        } else if self.pin.value < 0.01 {
            self.pin_sec = None;
        }
        self.pin_rect = Rect::NOTHING;
        let Some(s) = self.pin_sec else { return };
        let p = self.pin.value.clamp(0.0, 1.0);
        let fade = if sec.is_some() { 1.0 } else { p };
        if fade <= 0.01 {
            return;
        }
        let off = self.pin_offset(&lay);
        let top = area.top() + off + self.pin_drop;
        let size = 15.0 + 3.5 * p;
        let family = if p > 0.35 { FontFamily::Name("bold".into()) } else { FontFamily::Proportional };
        let color = Color32::from_gray((215.0 + 40.0 * p) as u8).gamma_multiply(fade);
        // from where the plain header sat (just above the top) to its pinned spot
        let y = top + PIN_H / 2.0 + size * 0.62 - (1.0 - p) * 6.0;
        // a backdrop right behind the words, so they read over photos
        let w = painter.layout_no_wrap(self.secs[s].label.clone(), FontId::new(size, family.clone()), color).size().x
            + if self.chev() { size * 0.7 + 6.0 } else { 0.0 };
        let pill = Rect::from_center_size(Pos2::new(area.center().x, y - size * 0.55), Vec2::new(w + 24.0, size + 12.0));
        let a = fade * p;
        // one plain backdrop at 75% opacity, no gradient
        painter.rect_filled(pill, pill.height() / 2.0, self.opts.bg.gamma_multiply(0.75 * a));
        self.pin_rect = pill;
        self.header_text(painter, s, Pos2::new(area.center().x, y), size, family, color);
    }

    fn scrollbar(&mut self, ui: &egui::Ui, resp: &egui::Response, area: Rect, now: f64) {
        let Some(lay) = &self.lay else { return };
        let max = self.max_scroll();
        if max <= 0.0 {
            return;
        }
        let track = Rect::from_min_max(Pos2::new(area.right() - 14.0, area.top() + 4.0), Pos2::new(area.right(), area.bottom() - 4.0));
        let _ = lay;
        let press = ui.input(|i| i.pointer.primary_pressed());
        if press && resp.hovered() {
            if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
                if track.contains(p) && self.bar.value > 0.2 {
                    let (thumb, _) = self.bar_thumb(track, max);
                    // grab the thumb where it was pressed, or jump the thumb's centre there
                    let grab = if thumb.contains(p) { p.y - thumb.top() } else { thumb.height() / 2.0 };
                    self.bar_drag = Some(grab);
                }
            }
        }
        if let Some(grab) = self.bar_drag {
            if !ui.input(|i| i.pointer.primary_down()) {
                self.bar_drag = None;
            } else if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
                let (thumb, room) = self.bar_thumb(track, max);
                let f = ((p.y - grab - track.top()) / room.max(1.0)).clamp(0.0, 1.0);
                let _ = thumb;
                self.target = None;
                self.set_scroll(f * max);
                self.last_move = now;
            }
        }
        if ui.input(|i| i.pointer.hover_pos()).is_some_and(|p| track.contains(p)) {
            self.last_move = self.last_move.max(now - 0.3);
        }
    }

    /// The scroll thumb rect and the distance it can travel.
    fn bar_thumb(&self, track: Rect, max: f32) -> (Rect, f32) {
        let total = max + self.area.height();
        let h = (track.height() * self.area.height() / total).clamp(36.0, track.height());
        let room = track.height() - h;
        let y = track.top() + room * (self.scroll / max).clamp(0.0, 1.0);
        (Rect::from_min_size(Pos2::new(track.right() - 9.0, y), Vec2::new(5.0, h)), room)
    }

    fn draw_bar(&self, painter: &egui::Painter, area: Rect) {
        let a = self.bar.value.clamp(0.0, 1.0);
        let max = self.max_scroll();
        if a <= 0.01 || max <= 0.0 {
            return;
        }
        let track = Rect::from_min_max(Pos2::new(area.right() - 14.0, area.top() + 4.0), Pos2::new(area.right(), area.bottom() - 4.0));
        let (thumb, _) = self.bar_thumb(track, max);
        let w = if self.bar_drag.is_some() { 7.0 } else { 5.0 };
        let thumb = Rect::from_min_size(Pos2::new(track.right() - 4.0 - w, thumb.top()), Vec2::new(w, thumb.height()));
        painter.rect_filled(thumb, w / 2.0, Color32::from_white_alpha((120.0 * a) as u8));
    }
}

enum Hit {
    Cell(usize),
    Header(usize),
}

/// The Live Photo mark: a dot, a ring and a dotted outer ring, drawn (no
/// font glyph fits). `r` is the outer radius.
pub fn paint_live_badge(p: &egui::Painter, c: Pos2, r: f32, col: Color32) {
    paint_live_badge_turned(p, c, r, col, 0.0);
}

/// The Live Photo badge, its ring of dots turned by `rot` radians.
pub fn paint_live_badge_turned(p: &egui::Painter, c: Pos2, r: f32, col: Color32, rot: f32) {
    let w = (r * 0.16).max(1.0);
    p.circle_filled(c, r * 0.28, col);
    p.circle_stroke(c, r * 0.6, egui::Stroke::new(w, col));
    let n = 16;
    for k in 0..n {
        let a = rot + k as f32 / n as f32 * std::f32::consts::TAU;
        p.circle_filled(c + Vec2::angled(a) * r, w * 0.75, col);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months() {
        assert_eq!(year_month(0), (1970, 1));
        assert_eq!(year_month(1_764_892_800), (2025, 12)); // 2025-12-05
        assert_eq!(year_month(951_782_400), (2000, 2)); // 2000-02-29
    }

    #[test]
    fn labels_skip_this_year() {
        assert_eq!(month_label((1999, 12), 1999), "December");
        assert_eq!(month_label((2025, 6), 2026), "June 2025");
    }

    #[test]
    fn durations() {
        assert_eq!(fmt_duration(4.4), "00:04");
        assert_eq!(fmt_duration(750.0), "12:30");
        assert_eq!(fmt_duration(3723.0), "1:02:03");
    }

    fn secs(sizes: &[usize]) -> Vec<Section> {
        let mut v = Vec::new();
        let mut s = 0;
        for (k, n) in sizes.iter().enumerate() {
            v.push(Section { start: s, end: s + n, ym: (2020, k as u32 + 1), label: String::new(), chev: true });
            s += n;
        }
        v
    }

    #[test]
    fn layout_hits_and_rects_agree() {
        let secs = secs(&[5, 12, 1]);
        let lay = Layout::new(&secs, 4.0 * 100.0 + 3.0 * GAP + 2.0 * PAD, 100.0, 0.0, 0.0);
        assert_eq!(lay.cols, 4);
        for i in 0..18 {
            let s = Layout::section_of(&secs, i);
            let r = lay.cell_rect(&secs, s, i);
            assert_eq!(lay.item_at(&secs, r.center()), Some(i), "item {i}");
        }
        // the gap after the last cell of a short row is empty
        let r = lay.cell_rect(&secs, 0, 4);
        assert_eq!(lay.item_at(&secs, r.center() + Vec2::new(103.0, 0.0)), None);
        assert_eq!(Layout::section_of(&secs, 5), 1);
        assert_eq!(Layout::section_of(&secs, 17), 2);
    }
}

/// The whole picture at about `side` pixels (a held cell's peek): loading it
/// now if it isn't (the thumbnail shows meanwhile).
pub fn hires_full(ctx: &egui::Context, m: &MediaRef, side: u32, now: f64) -> Option<(egui::TextureId, Vec2, f32)> {
    HIRES.with(|h| {
        let mut h = h.borrow_mut();
        h.pump(ctx, now);
        h.get(ctx, &m.ident, &m.path, m.is_video, side, now, true)
    })
}

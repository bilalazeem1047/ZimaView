//! Edit mode: mirror, quarter turns, straighten, crop and trim. Edits are
//! never written into the file: they live in `<data>/edits.tsv` and are
//! applied when the item is shown (Revert takes them off). Duplicate
//! (see `dup.rs`) bakes them into a new file.

use super::*;
use crate::shortcuts::{self, Cmd};

/// One item's edits. Crop is a window on the turned picture (0..1 of its
/// width / height); straightening zooms in just enough to keep it filled.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) struct Edit {
    pub flip: bool,
    /// Quarter turns clockwise.
    pub quarter: u8,
    /// Straighten, degrees clockwise (-45..45).
    pub angle: f32,
    pub crop: [f32; 4],
    /// Plays only from..to (seconds): videos, Live Photo motion, GIFs.
    pub trim: Option<(f64, f64)>,
}

impl Default for Edit {
    fn default() -> Self {
        Edit { flip: false, quarter: 0, angle: 0.0, crop: [0.0, 0.0, 1.0, 1.0], trim: None }
    }
}

impl Edit {
    pub fn is_none(&self) -> bool {
        *self == Edit::default()
    }

    /// Changes the picture (not just the playing range).
    pub fn shapes(&self) -> bool {
        self.flip || !self.quarter.is_multiple_of(4) || self.angle.abs() > 1e-4 || self.crop != [0.0, 0.0, 1.0, 1.0]
    }
}

/// Every item's edits, by path.
pub(super) struct Edits {
    map: HashMap<PathBuf, Edit>,
    file: PathBuf,
}

impl Edits {
    pub fn load(dir: &Path) -> Self {
        let file = dir.join("edits.tsv");
        let mut map = HashMap::new();
        for line in std::fs::read_to_string(&file).unwrap_or_default().lines() {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 9 {
                continue;
            }
            let num = |i: usize| f[i].parse::<f32>().unwrap_or(0.0);
            let trim = match (f.get(9).and_then(|s| s.parse::<f64>().ok()), f.get(10).and_then(|s| s.parse::<f64>().ok())) {
                (Some(a), Some(b)) if b > a => Some((a, b)),
                _ => None,
            };
            let e = Edit { flip: f[1] == "1", quarter: f[2].parse().unwrap_or(0) % 4, angle: num(3), crop: [num(4), num(5), num(6), num(7)], trim };
            if !e.is_none() {
                map.insert(PathBuf::from(f[0]), e);
            }
            let _ = num(8);
        }
        Edits { map, file }
    }

    pub fn all(&self) -> impl Iterator<Item = (&PathBuf, &Edit)> {
        self.map.iter()
    }

    pub fn get(&self, p: &Path) -> Edit {
        self.map.get(p).copied().unwrap_or_default()
    }

    /// Store (none: forget) and write the file in the background.
    pub fn set(&mut self, p: &Path, e: Edit) {
        if e.is_none() {
            self.map.remove(p);
        } else {
            self.map.insert(p.to_path_buf(), e);
        }
        let mut out = String::new();
        for (p, e) in &self.map {
            let (a, b) = e.trim.map_or((String::new(), String::new()), |(a, b)| (format!("{a:.3}"), format!("{b:.3}")));
            out += &format!(
                "{}\t{}\t{}\t{:.3}\t{:.5}\t{:.5}\t{:.5}\t{:.5}\t0\t{a}\t{b}\n",
                p.display(),
                e.flip as u8,
                e.quarter,
                e.angle,
                e.crop[0],
                e.crop[1],
                e.crop[2],
                e.crop[3]
            );
        }
        let file = self.file.clone();
        std::thread::spawn(move || {
            let tmp = file.with_extension("tmp");
            if std::fs::write(&tmp, out).is_ok() {
                let _ = std::fs::rename(&tmp, &file);
            }
        });
    }
}

/// How an item is drawn: the turn (radians, the file's own and the edit's),
/// mirror (-1..1, animated), straighten (radians) and crop.
#[derive(Clone, Copy)]
pub(super) struct Look {
    pub turn: f32,
    pub flip: f32,
    pub angle: f32,
    pub crop: [f32; 4],
}

/// Where a look lands on screen.
pub(super) struct Placed {
    /// The source picture's corners (top-left, top-right, bottom-right,
    /// bottom-left) on screen.
    pub corners: [Pos2; 4],
    /// The crop on screen.
    pub crop: Rect,
    /// Screen points per frame pixel.
    pub s: f32,
    /// The frame's size in pixels.
    pub o: Vec2,
}

fn rot(v: Vec2, a: f32) -> Vec2 {
    let (s, c) = a.sin_cos();
    Vec2::new(v.x * c - v.y * s, v.x * s + v.y * c)
}

/// The turned picture's frame: the box around `src` turned by `turn`.
pub(super) fn frame_size(src: Vec2, turn: f32) -> Vec2 {
    let (s, c) = (turn.sin().abs(), turn.cos().abs());
    Vec2::new(src.x * c + src.y * s, src.x * s + src.y * c)
}

/// How much straightening has to zoom in so the crop stays covered.
pub(super) fn cover(src: Vec2, l: &Look) -> f32 {
    let o = frame_size(src, l.turn);
    let c = l.crop;
    let mut k = 1.0f32;
    for (x, y) in [(c[0], c[1]), (c[2], c[1]), (c[2], c[3]), (c[0], c[3])] {
        let d = Vec2::new(x * o.x, y * o.y) - o / 2.0;
        let d = rot(rot(d, -l.angle), -l.turn);
        k = k.max(2.0 * d.x.abs() / src.x.max(1.0)).max(2.0 * d.y.abs() / src.y.max(1.0));
    }
    k
}

/// Place `src` (pixels, upright as decoded) by `l` into `area` around
/// `center`. `t`: 0 shows the crop filling the area (times `zoom`), 1 the
/// whole frame (editing), in between a blend.
pub(super) fn place(src: Vec2, l: &Look, area: Rect, center: Pos2, zoom: f32, t: f32) -> Placed {
    let o = frame_size(src, l.turn);
    let k = cover(src, l);
    let c = Rect::from_min_max(Pos2::new(l.crop[0] * o.x, l.crop[1] * o.y), Pos2::new(l.crop[2] * o.x, l.crop[3] * o.y));
    let f = Rect::from_min_size(Pos2::ZERO, o);
    let v = lerp_rect(c, f, t);
    let s = (area.width() / v.width().max(1.0)).min(area.height() / v.height().max(1.0)) * zoom;
    let vc = v.center();
    let screen = |p: Pos2| center + (p - vc) * s;
    let h = src / 2.0;
    let corners = [Vec2::new(-h.x, -h.y), Vec2::new(h.x, -h.y), Vec2::new(h.x, h.y), Vec2::new(-h.x, h.y)].map(|p| {
        let mut q = rot(p, l.turn);
        q.x *= l.flip;
        let q = rot(q, l.angle) * k;
        screen(Pos2::new(o.x / 2.0, o.y / 2.0) + q)
    });
    Placed { corners, crop: Rect::from_min_max(screen(c.min), screen(c.max)), s, o }
}

/// A hover preview's frame (`src` pixels; `uv`: its corners in `tex`) as
/// its edit shows it, the crop covering `cell`.
fn paint_preview_edited(p: &egui::Painter, tex: TextureId, uv: [Pos2; 4], src: Vec2, e: &crate::grid::PreviewEdit, cell: Rect) {
    let l = Look { turn: e.quarter as f32 * FRAC_PI_2, flip: if e.flip { -1.0 } else { 1.0 }, angle: e.angle.to_radians(), crop: e.crop };
    let o = frame_size(src, l.turn);
    let v = Vec2::new((e.crop[2] - e.crop[0]) * o.x, (e.crop[3] - e.crop[1]) * o.y).max(Vec2::splat(1.0));
    // fitted inside, then zoomed until it covers
    let (fx, fy) = (cell.width() / v.x, cell.height() / v.y);
    let zoom = fx.max(fy) / fx.min(fy).max(1e-6);
    let at = place(src, &l, cell, cell.center(), zoom, 0.0);
    paint_placed(p, tex, &at, uv, Color32::WHITE);
}

/// A placed crop drawn turned by `resid` (radians) about its centre, sized
/// to fit `area` at every angle on the way (so it lands where `at` is).
fn paint_turning(p: &egui::Painter, tex: TextureId, at: &Placed, uv: [Pos2; 4], resid: f32, area: Rect, tint: Color32) {
    // the crop's corners in the texture: the source quad is a parallelogram
    // on screen, so each point is c0 + s (c1 - c0) + t (c3 - c0)
    let (c0, ex, ey) = (at.corners[0], at.corners[1] - at.corners[0], at.corners[3] - at.corners[0]);
    let det = ex.x * ey.y - ex.y * ey.x;
    if det.abs() < 1e-6 {
        return;
    }
    let tex_at = |q: Pos2| {
        let d = q - c0;
        let s = (d.x * ey.y - d.y * ey.x) / det;
        let t = (ex.x * d.y - ex.y * d.x) / det;
        uv[0] + (uv[1] - uv[0]) * s + (uv[3] - uv[0]) * t
    };
    let cr = at.crop;
    let (w, h) = (cr.width().max(1.0), cr.height().max(1.0));
    let (sn, cs) = (resid.sin().abs(), resid.cos().abs());
    let (bw, bh) = (w * cs + h * sn, w * sn + h * cs);
    let f = (area.width() / bw).min(area.height() / bh) / (area.width() / w).min(area.height() / h);
    let mid = cr.center();
    let mut m = Mesh::with_texture(tex);
    for q in [cr.left_top(), cr.right_top(), cr.right_bottom(), cr.left_bottom()] {
        m.vertices.push(egui::epaint::Vertex { pos: mid + rot(q - mid, resid) * f, uv: tex_at(q), color: tint });
    }
    m.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    p.add(Shape::mesh(m));
}

/// The picture as a quad (uv: the source's corners in the texture).
pub(super) fn paint_placed(p: &egui::Painter, tex: TextureId, at: &Placed, uv: [Pos2; 4], tint: Color32) {
    let mut m = Mesh::with_texture(tex);
    for k in 0..4 {
        m.vertices.push(egui::epaint::Vertex { pos: at.corners[k], uv: uv[k], color: tint });
    }
    m.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    p.add(Shape::mesh(m));
}

pub(super) const UV_FULL: [Pos2; 4] = [Pos2::new(0.0, 0.0), Pos2::new(1.0, 0.0), Pos2::new(1.0, 1.0), Pos2::new(0.0, 1.0)];

/// What a drag in edit mode is moving.
#[derive(Clone, Copy, PartialEq)]
enum Grab {
    /// Crop edges: which of left, top, right, bottom follow the pointer.
    Crop([bool; 4]),
    /// The crop window itself.
    Move,
    Straighten,
}

/// Edit mode on one item.
pub(super) struct EditMode {
    pub path: PathBuf,
    /// As it was when edit mode opened.
    pub before: Edit,
    pub cur: Edit,
    /// Undo / redo within edit mode: every committed step (and the sound
    /// on or off by then, once it was switched: None = left as it was).
    hist: Vec<(Edit, Option<bool>)>,
    at: usize,
    grab: Option<(Grab, Edit, Pos2)>,
    /// Plays (videos, Live Photos, GIFs): trimming shows.
    pub timed: bool,
    /// Esc with changes: asking whether to keep them (since when).
    pub ask: Option<f64>,
}

/// Edit mode's springs and the current item's look.
pub(super) struct EditAnim {
    /// 0 viewing, 1 editing.
    pub t: Spring,
    /// The edit's quarter turns (radians) and mirror, eased.
    pub turn: Spring,
    pub flip: Spring,
    pub angle: Spring,
    /// Which item the springs belong to.
    pub path: Option<PathBuf>,
}

impl EditAnim {
    pub fn new() -> Self {
        EditAnim {
            t: Spring::with(0.0, crate::anim::SETTLE, 0.001),
            turn: Spring::with(0.0, crate::anim::TURN, 0.0005),
            flip: Spring::with(1.0, crate::anim::STANDARD, 0.001),
            angle: Spring::with(0.0, crate::anim::TRACK, 0.0002),
            path: None,
        }
    }
}

const RULER_PX_PER_DEG: f32 = 9.0;
const AMBER: Color32 = Color32::from_rgb(224, 150, 24);

impl App {
    /// The edit the current item is shown with (edit mode's, while in it).
    pub(super) fn edit_of(&self, p: &Path) -> Edit {
        match &self.edit {
            Some(m) if m.path == p => m.cur,
            _ => self.edits.get(p),
        }
    }

    /// Whether `p` is drawn through the edit path (edited, or being edited).
    pub(super) fn edit_shows(&self, p: &Path) -> bool {
        self.edit.as_ref().is_some_and(|m| m.path == p) || self.edit_of(p).shapes() || self.ed.t.value > 0.001 && self.ed.path.as_deref() == Some(p)
            // still turning (or flipping) back to none: drawn the edited way until it lands
            || self.ed.path.as_deref() == Some(p) && !(self.ed.turn.settled() && self.ed.flip.settled() && self.ed.angle.settled())
    }

    /// Keep the springs on the current item (jump on a new one).
    pub(super) fn edit_springs(&mut self, ctx: &egui::Context) {
        let cur = self.current().cloned();
        let e = cur.as_ref().map(|p| self.edit_of(p)).unwrap_or_default();
        let turn = e.quarter as f32 * FRAC_PI_2;
        let flip = if e.flip { -1.0 } else { 1.0 };
        let angle = e.angle.to_radians();
        if self.ed.path != cur {
            self.ed.path = cur;
            // a quarter turn more or less: the nearer way round
            self.ed.turn.set(turn);
            self.ed.flip.set(flip);
            self.ed.angle.set(angle);
        } else {
            // turning: keep going the same way (3 -> 0 is one more quarter, not three back)
            let mut tgt = turn;
            while tgt - self.ed.turn.target > std::f32::consts::PI {
                tgt -= std::f32::consts::TAU;
            }
            while self.ed.turn.target - tgt > std::f32::consts::PI {
                tgt += std::f32::consts::TAU;
            }
            self.ed.turn.target = tgt;
            self.ed.flip.target = flip;
            self.ed.angle.target = angle;
        }
        self.ed.t.target = if self.edit.is_some() { 1.0 } else { 0.0 };
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        let mut moving = false;
        for s in [&mut self.ed.t, &mut self.ed.turn, &mut self.ed.flip, &mut self.ed.angle] {
            moving |= s.step(dt);
        }
        if moving {
            ctx.request_repaint();
        }
    }

    /// The look of `p` right now (`base_turn`: the file's own turn).
    pub(super) fn look_of(&self, p: &Path, base_turn: f32) -> Look {
        let e = self.edit_of(p);
        let mine = self.ed.path.as_deref() == Some(p);
        Look {
            turn: base_turn + if mine { self.ed.turn.value } else { e.quarter as f32 * FRAC_PI_2 },
            flip: if mine { self.ed.flip.value } else if e.flip { -1.0 } else { 1.0 },
            angle: if mine { self.ed.angle.value } else { e.angle.to_radians() },
            crop: e.crop,
        }
    }

    /// Where the picture goes: in the viewer `canvas` (zoomed, panned), or
    /// while editing the room left between the bars.
    pub(super) fn edit_area(&self, canvas: Rect, timed: bool) -> Rect {
        let bottom = if timed { 190.0 } else { 128.0 };
        Rect::from_min_max(canvas.min + Vec2::new(36.0, 84.0), canvas.max - Vec2::new(36.0, bottom))
    }

    /// Draw `tex` for `p` with its edit (photos, GIF stills, video frames).
    /// Returns where it landed.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_edited(&self, painter: &egui::Painter, p: &Path, tex: TextureId, uv: [Pos2; 4], src: Vec2, base_turn: f32, canvas: Rect, center: Pos2, zoom: f32, tint: Color32) -> Placed {
        let l = self.look_of(p, base_turn);
        let mine = self.ed.path.as_deref() == Some(p);
        let t = if mine { self.ed.t.value.clamp(0.0, 1.0) } else { 0.0 };
        let timed = self.edit.as_ref().map_or(tv_video::is_video_path(p), |m| m.timed);
        let ea = self.edit_area(canvas, timed);
        let area = lerp_rect(canvas, ea, t);
        let c = center + (ea.center() - center) * t;
        let z = zoom + (1.0 - zoom) * t;
        // turning while viewing: the picture as it will be (cropped) turns as
        // one piece about its own centre, never its crop sliding over it
        let resid = if mine && t <= 0.001 { self.ed.turn.value - self.ed.turn.target } else { 0.0 };
        if resid.abs() > 1e-4 {
            let end = Look { turn: base_turn + self.ed.turn.target, ..l };
            let at = place(src, &end, area, c, z, 0.0);
            paint_turning(&painter.with_clip_rect(canvas.intersect(painter.clip_rect())), tex, &at, uv, resid, area, tint);
            return at;
        }
        let at = place(src, &l, area, c, z, t);
        // showing the crop only; editing, the whole picture around it
        let clip = lerp_rect(at.crop.intersect(canvas), canvas, t);
        let pc = painter.with_clip_rect(clip.intersect(painter.clip_rect()));
        paint_placed(&pc, tex, &at, uv, tint);
        if t > 0.001 {
            // outside the crop dims
            let dim = Color32::from_black_alpha((150.0 * t) as u8);
            let cr = at.crop;
            for r in [
                Rect::from_min_max(clip.min, Pos2::new(clip.max.x, cr.min.y)),
                Rect::from_min_max(Pos2::new(clip.min.x, cr.max.y), clip.max),
                Rect::from_min_max(Pos2::new(clip.min.x, cr.min.y), Pos2::new(cr.min.x, cr.max.y)),
                Rect::from_min_max(Pos2::new(cr.max.x, cr.min.y), Pos2::new(clip.max.x, cr.max.y)),
            ] {
                if r.is_positive() {
                    pc.rect_filled(r, 0.0, dim);
                }
            }
        }
        at
    }

    // ------------------------------------------------------------ mode

    /// E (or the pencil): edit mode on the current item.
    pub(super) fn enter_edit(&mut self) {
        if self.edit.is_some() || self.mode != Mode::Viewer || self.hero.is_some() {
            return;
        }
        let Some(p) = self.current().cloned() else { return };
        if self.is_missing(&p) {
            self.toast("Drive not detected");
            return;
        }
        let timed = tv_video::is_video_path(&p) || crate::grid::is_gif(&p) || self.motion.contains_key(&p);
        let e = self.edits.get(&p);
        self.menu.open = false;
        self.info.target = 0.0;
        self.view = View::default();
        self.snap_view = true;
        if let Some(v) = self.video.as_mut().filter(|_| self.vid_path.as_ref() == Some(&p)) {
            v.pause();
        }
        // a Live Photo's motion (or a GIF) plays under its trim bar
        if timed && !tv_video::is_video_path(&p) && self.live_still.as_ref() != Some(&p) {
            if crate::grid::is_gif(&p) {
                self.play_gif(&p);
            } else {
                self.play_live();
            }
        }
        // while editing, a Live Photo's motion loops like a GIF
        if let Some(v) = self.live_player.as_mut().filter(|_| self.live_still.as_ref() == Some(&p)) {
            v.set_loop(true);
            // (it opened at its trim's start: a loop now goes by the trim being edited)
            v.set_property("start", "none");
        }
        if let Some(v) = self.video.as_mut().filter(|_| self.vid_path.as_ref() == Some(&p)) {
            v.set_property("start", "none");
        }
        self.live_stopping = false;
        self.edit = Some(EditMode { path: p, before: e, cur: e, hist: vec![(e, None)], at: 0, grab: None, timed, ask: None });
        self.edit_card.reset();
    }

    /// Done (or Esc): keep the edits, back to viewing. Undoable as one step.
    pub(super) fn leave_edit(&mut self) {
        let Some(m) = self.edit.take() else { return };
        if m.cur != m.before {
            self.store_edit(&m.path, m.cur);
            self.push_undo(Undo::Edit { path: m.path.clone(), before: m.before, after: m.cur });
        }
        self.live_play_once(&m.path);
        self.apply_trim_now();
    }

    /// Out of edit mode a Live Photo's motion plays once again (to its end).
    fn live_play_once(&mut self, p: &Path) {
        if crate::grid::is_gif(p) || tv_video::is_video_path(p) {
            return;
        }
        if let Some(v) = self.live_player.as_mut().filter(|_| self.live_still.as_deref() == Some(p)) {
            v.set_loop(false);
        }
        self.trim_hold = false;
    }

    /// Edit mode: play / pause what's being edited (Space, or a click on the
    /// picture). Played again from its end, it starts at the trim's start.
    pub(super) fn edit_toggle_play(&mut self) {
        let Some(p) = self.edit.as_ref().filter(|m| m.timed).map(|m| m.path.clone()) else { return };
        let player = if tv_video::is_video_path(&p) {
            self.video.as_mut().filter(|_| self.vid_path.as_ref() == Some(&p))
        } else {
            self.live_player.as_mut().filter(|_| self.live_still.as_ref() == Some(&p))
        };
        if let Some(v) = player {
            v.toggle_pause();
        }
        self.apply_trim_now();
    }

    /// Put an item's edit (undo / redo / I and O outside edit mode).
    pub(super) fn set_edit(&mut self, p: &Path, e: Edit) {
        self.store_edit(p, e);
        if let Some(m) = self.edit.as_mut().filter(|m| m.path == p) {
            m.cur = e;
        }
        self.apply_trim_now();
    }

    /// Esc again (or Discard): leave without keeping this session's changes.
    pub(super) fn discard_edit(&mut self) {
        if let Some(m) = self.edit.take() {
            self.live_play_once(&m.path);
            self.apply_trim_now();
        }
    }

    /// Keep an item's edit, and what shows it elsewhere: the badge's length
    /// and (a trimmed start) the grid thumbnail.
    pub(super) fn store_edit(&mut self, p: &Path, e: Edit) {
        let old = self.edits.get(p);
        self.edits.set(p, e);
        self.edit_shown(p, &e, thumb_key(p, &old) != thumb_key(p, &e));
    }

    /// Badge length and thumbnail for an item's trim (`thumb`: redo the thumbnail).
    pub(super) fn edit_shown(&mut self, p: &Path, e: &Edit, thumb: bool) {
        self.sync_preview_turns();
        match e.trim {
            Some((a, b)) => {
                self.durations.trimmed.insert(p.to_path_buf(), b - a);
            }
            None => {
                self.durations.trimmed.remove(p);
            }
        }
        if !thumb {
            return;
        }
        match thumb_key(p, e) {
            None => self.cache.set_override(p, None),
            Some(key) => {
                let (tx, path, dir, e) = (self.trim_thumb_tx.clone(), p.to_path_buf(), self.data_dir.join("edit-thumbs"), *e);
                std::thread::spawn(move || {
                    let _ = tx.send((path.clone(), key, edit_thumb(&dir, &path, &e, key)));
                });
            }
        }
    }

    /// Hover previews play edited items (videos, GIFs, Live Photos' motion)
    /// as the viewer shows them: turned, mirrored, cropped and trimmed.
    fn sync_preview_turns(&self) {
        let edits = self.edits.all().map(|(p, e)| (p.clone(), crate::grid::PreviewEdit { quarter: e.quarter % 4, flip: e.flip, angle: e.angle, crop: e.crop, trim: e.trim })).collect();
        crate::grid::set_preview_edits(edits, paint_preview_edited);
    }

    /// R (outside edit mode): a quarter turn kept as an edit, so Revert
    /// takes it off again.
    pub(super) fn rotate_edit(&mut self, d: i32) {
        let Some(p) = self.current().cloned() else { return };
        if self.is_missing(&p) {
            self.toast("Drive not detected");
            return;
        }
        let e = self.edits.get(&p);
        let e2 = turned(e, d > 0);
        self.view = View::default();
        self.store_edit(&p, e2);
        self.push_undo(Undo::Edit { path: p, before: e, after: e2 });
    }

    /// H (outside edit mode): mirror it left to right, kept as an edit
    /// (undone like R's turns).
    pub(super) fn flip_edit(&mut self) {
        let Some(p) = self.current().cloned() else { return };
        if self.is_missing(&p) {
            self.toast("Drive not detected");
            return;
        }
        let e = self.edits.get(&p);
        let e2 = Edit { flip: !e.flip, crop: [1.0 - e.crop[2], e.crop[1], 1.0 - e.crop[0], e.crop[3]], ..e };
        self.store_edit(&p, e2);
        self.push_undo(Undo::Edit { path: p, before: e, after: e2 });
    }

    /// Trimmed-start thumbnails as they're made.
    pub(super) fn pump_trim_thumbs(&mut self) {
        while let Ok((p, key, img)) = self.trim_thumb_rx.try_recv() {
            // still the same edit (not undone meanwhile)
            if thumb_key(&p, &self.edits.get(&p)) == Some(key) {
                if let Some(img) = img {
                    self.cache.set_override(&p, Some(img));
                    self.over_keys.insert(p.clone(), key);
                }
            }
        }
    }

    /// At start: every trimmed item's badge and thumbnail.
    pub(super) fn edits_shown_all(&mut self) {
        let all: Vec<(PathBuf, Edit)> = self.edits.all().map(|(p, e)| (p.clone(), *e)).collect();
        for (p, e) in all {
            self.edit_shown(&p, &e, true);
        }
    }

    /// The trim bar's handles moved / were let go.
    pub(super) fn trim_from_controls(&mut self, drag: Option<(f64, f64)>, commit: bool, dur: f64) {
        let Some(m) = self.edit.as_mut() else { return };
        if let Some((a, b)) = drag {
            m.cur.trim = if a <= 0.01 && b >= dur - 0.01 { None } else { Some((a, b)) };
        }
        if commit {
            let e = m.cur;
            self.commit(e);
        }
    }

    /// A committed step in edit mode.
    fn commit(&mut self, e: Edit) {
        let Some(m) = self.edit.as_mut() else { return };
        m.cur = e;
        if m.hist.get(m.at).map(|h| h.0) == Some(e) {
            return;
        }
        let sound = m.hist.get(m.at).and_then(|h| h.1);
        m.hist.truncate(m.at + 1);
        m.hist.push((e, sound));
        m.at = m.hist.len() - 1;
    }

    /// Sound off (`muted`) or on, as a step of its own: undone and redone
    /// like a turn or a mirror.
    fn commit_mute(&mut self, muted: bool) {
        let Some(m) = self.edit.as_mut() else { return };
        // the steps before it had the sound as it was until now
        for h in m.hist[..=m.at].iter_mut() {
            h.1.get_or_insert(!muted);
        }
        let e = m.cur;
        m.hist.truncate(m.at + 1);
        m.hist.push((e, Some(muted)));
        m.at = m.hist.len() - 1;
        self.set_edit_muted(muted);
    }

    /// Whether the edited item's sound is off (None: nothing playing with sound).
    fn edit_muted(&self) -> Option<bool> {
        let path = &self.edit.as_ref()?.path;
        if crate::grid::is_gif(path) {
            return None;
        }
        if tv_video::is_video_path(path) {
            self.video.as_ref().filter(|_| self.vid_path.as_ref() == Some(path)).map(|v| v.state().muted)
        } else {
            self.live_player.as_ref().filter(|_| self.live_still.as_ref() == Some(path)).map(|v| v.state().muted)
        }
    }

    /// The edited item's player (its video, or its Live Photo's motion).
    fn set_edit_muted(&mut self, muted: bool) {
        let Some(path) = self.edit.as_ref().map(|m| m.path.clone()) else { return };
        let player = if tv_video::is_video_path(&path) {
            self.video.as_mut().filter(|_| self.vid_path.as_ref() == Some(&path))
        } else {
            self.live_player.as_mut().filter(|_| self.live_still.as_ref() == Some(&path))
        };
        if let Some(v) = player {
            if v.state().muted != muted {
                v.set_muted(muted);
            }
        }
    }

    fn edit_undo(&mut self, redo: bool) {
        let Some(m) = self.edit.as_mut() else { return };
        if redo && m.at + 1 < m.hist.len() {
            m.at += 1;
        } else if !redo && m.at > 0 {
            m.at -= 1;
        } else {
            return;
        }
        let (e, sound) = m.hist[m.at];
        m.cur = e;
        if let Some(muted) = sound {
            self.set_edit_muted(muted);
        }
    }

    /// Keys while editing. True: taken.
    pub(super) fn edit_key(&mut self, k: Key, mods: egui::Modifiers) -> bool {
        if self.edit.is_none() {
            return false;
        }
        let cur = self.edit.as_ref().unwrap().cur;
        let binds = self.binds.clone();
        let is = |c: Cmd| binds.hit(c, k, mods, shortcuts::EDIT);
        match k {
            Key::Escape if !mods.command => {
                let m = self.edit.as_mut().unwrap();
                if m.ask.is_some() || m.cur == m.before {
                    self.discard_edit();
                } else {
                    m.ask = Some(self.ctx.input(|i| i.time));
                }
            }
            Key::Enter if !mods.command => self.leave_edit(),
            _ if is(Cmd::EditDone) => self.leave_edit(),
            // asked whether to keep them: Space keeps them too
            Key::Space if self.edit.as_ref().is_some_and(|m| m.ask.is_some()) => self.leave_edit(),
            _ if is(Cmd::Redo) => self.edit_undo(true),
            _ if is(Cmd::Undo) => self.edit_undo(false),
            _ if is(Cmd::RotateBack) => self.commit(turned(cur, false)),
            _ if is(Cmd::Rotate) => self.commit(turned(cur, true)),
            _ if is(Cmd::Flip) => self.commit(Edit { flip: !cur.flip, crop: [1.0 - cur.crop[2], cur.crop[1], 1.0 - cur.crop[0], cur.crop[3]], ..cur }),
            _ if is(Cmd::Mute) => {
                if let Some(muted) = self.edit_muted() {
                    self.commit_mute(!muted);
                }
            }
            _ if is(Cmd::TrimStart) => self.trim_here(true),
            _ if is(Cmd::TrimEnd) => self.trim_here(false),
            // the viewer's other keys wait until editing is done
            _ => {}
        }
        true
    }

    /// The playing item and where it is: (duration, position).
    fn play_state(&self, p: &Path) -> Option<(f64, f64)> {
        let st = if tv_video::is_video_path(p) {
            (self.vid_path.as_deref() == Some(p)).then_some(())?;
            self.video.as_ref()?.state()
        } else {
            (self.live_still.as_deref() == Some(p)).then_some(())?;
            self.live_player.as_ref()?.state()
        };
        (st.duration > 0.0).then_some((st.duration, st.position))
    }

    /// I / O: the trim starts / ends where it's playing (edit mode open or not).
    pub(super) fn trim_here(&mut self, start: bool) {
        let Some(p) = self.current().cloned() else { return };
        let Some((dur, pos)) = self.play_state(&p) else {
            if tv_video::is_video_path(&p) || crate::grid::is_gif(&p) {
                self.toast("Play it first, then trim");
            }
            return;
        };
        let e = self.edit_of(&p);
        let (a, b) = e.trim.unwrap_or((0.0, dur));
        let (a, b) = if start { (pos.min(b - 0.1).max(0.0), b) } else { (a, pos.max(a + 0.1).min(dur)) };
        let trim = if a <= 0.01 && b >= dur - 0.01 { None } else { Some((a, b)) };
        let e2 = Edit { trim, ..e };
        if self.edit.as_ref().is_some_and(|m| m.path == p) {
            self.commit(e2);
        } else {
            self.store_edit(&p, e2);
            self.push_undo(Undo::Edit { path: p.clone(), before: e, after: e2 });
            self.toast(if start { "Trim start set" } else { "Trim end set" });
        }
    }

    /// Keep the players inside their trims.
    pub(super) fn apply_trim_now(&mut self) {
        let Some(p) = self.current().cloned() else { return };
        let editing = self.edit.as_ref().is_some_and(|m| m.path == p);
        let video = tv_video::is_video_path(&p);
        let gif = crate::grid::is_gif(&p);
        // a Live Photo being edited loops (inside its trim)
        let live_edit = editing && !video && !gif;
        let trim = self.edit_of(&p).trim;
        if trim.is_none() {
            return;
        }
        let looping = self.looping;
        let player = if video {
            self.video.as_mut().filter(|_| self.vid_path.as_ref() == Some(&p))
        } else {
            self.live_player.as_mut().filter(|_| self.live_still.as_ref() == Some(&p))
        };
        let Some(v) = player else { return };
        let st = v.state();
        if !st.loaded || st.seeking || st.duration <= 0.0 {
            return;
        }
        let (a, b) = trim.unwrap_or((0.0, st.duration));
        // played again after it stopped at the end: from the start handle
        if self.trim_hold && !st.paused {
            self.trim_hold = false;
            if st.position >= b - 0.05 {
                v.seek(a, true);
                return;
            }
        }
        if st.position < a - 0.08 && !(editing && st.paused) {
            v.seek(a, true);
        } else if st.position >= b && !st.paused {
            if gif || live_edit || (looping && video) || editing {
                v.seek(a, true);
            } else if !video {
                // a Live Photo's motion ends at its trim
                self.live_stopping = true;
            } else {
                v.pause();
                v.seek(b, true);
                self.trim_hold = true;
            }
        }
    }

    // ------------------------------------------------------------ chrome

    /// Edit mode's controls over the picture: Revert at the top left; mirror,
    /// turn and Done at the top right; crop handles on the picture; the
    /// straighten ruler (and the trim bar) where the filmstrip was.
    pub(super) fn edit_chrome(&mut self, ui: &mut egui::Ui, canvas: Rect, placed: Option<&Placed>) {
        let t = self.ed.t.value.clamp(0.0, 1.0);
        if t <= 0.01 {
            return;
        }
        let Some(m) = self.edit.as_ref() else { return };
        let cur = m.cur;
        let live = m.grab.is_none() || ui.input(|i| i.pointer.primary_down());
        let p = ui.painter_at(canvas);
        let now_ptr = ui.input(|i| i.pointer.interact_pos());
        let fg = Color32::from_gray(240).gamma_multiply(t);
        let mut next: Option<Edit> = None;
        let mut done = false;
        let mut play_tap = false;

        // ---- top: Revert (amber), and mirror / turn / Done
        let y = canvas.top() + 34.0 + (1.0 - t) * -20.0;
        if !cur.is_none() {
            let g = p.layout_no_wrap("Revert".into(), FontId::new(crate::theme::TEXT_LABEL, FontFamily::Name("bold".into())), Color32::PLACEHOLDER);
            let r = Rect::from_min_size(Pos2::new(canvas.left() + 18.0, y - 17.0), Vec2::new(g.size().x + 32.0, 34.0));
            let resp = ui.interact(r, egui::Id::unique("ed-revert"), Sense::click());
            let bg = if resp.hovered() { Color32::from_rgb(240, 168, 40) } else { AMBER };
            p.rect_filled(r, 17.0, bg.gamma_multiply(t));
            p.galley(r.center() - g.size() / 2.0, g, Color32::from_rgb(30, 20, 0).gamma_multiply(t));
            if resp.clicked() {
                next = Some(Edit::default());
            }
        }
        let g = p.layout_no_wrap("Done".into(), FontId::new(crate::theme::TEXT_LABEL, FontFamily::Name("bold".into())), Color32::PLACEHOLDER);
        let done_r = Rect::from_min_size(Pos2::new(canvas.right() - 18.0 - g.size().x - 32.0, y - 17.0), Vec2::new(g.size().x + 32.0, 34.0));
        let resp = ui.interact(done_r, egui::Id::unique("ed-done"), Sense::click());
        p.rect_filled(done_r, 17.0, tv_people::deep(self.accent, resp.hovered()).gamma_multiply(t));
        p.galley(done_r.center() - g.size() / 2.0, g, Color32::WHITE.gamma_multiply(t));
        if resp.clicked() {
            done = true;
        }
        let btn = |ui: &mut egui::Ui, c: Pos2, id: &str| -> egui::Response {
            let r = Rect::from_center_size(c, Vec2::splat(38.0));
            let resp = ui.interact(r, egui::Id::unique(("ed-btn", id)), Sense::click());
            p.circle_filled(c, 18.0, Color32::from_rgb(if resp.hovered() { 62 } else { 40 }, if resp.hovered() { 62 } else { 40 }, if resp.hovered() { 70 } else { 46 }).gamma_multiply(t));
            resp
        };
        let c_rot = Pos2::new(done_r.left() - 30.0, y);
        let c_flip = Pos2::new(done_r.left() - 76.0, y);
        if btn(ui, c_rot, "rot").clicked() {
            next = Some(turned(cur, true));
        }
        p.text(c_rot, Align2::CENTER_CENTER, "\u{E7AD}", icon_font(15.0), fg);
        if btn(ui, c_flip, "flip").clicked() {
            next = Some(Edit { flip: !cur.flip, crop: [1.0 - cur.crop[2], cur.crop[1], 1.0 - cur.crop[0], cur.crop[3]], ..cur });
        }
        paint_flip_icon(&p, c_flip, fg);
        // sound on / off, left of mirror (videos and Live Photos; GIFs have none)
        let path = m.path.clone();
        let sound = m.timed && !crate::grid::is_gif(&path);
        let muted = if tv_video::is_video_path(&path) {
            self.video.as_ref().filter(|_| self.vid_path.as_ref() == Some(&path)).map(|v| v.state().muted)
        } else {
            self.live_player.as_ref().filter(|_| self.live_still.as_ref() == Some(&path)).map(|v| v.state().muted)
        };
        if let (true, Some(muted)) = (sound, muted) {
            let c_mute = Pos2::new(done_r.left() - 122.0, y);
            if btn(ui, c_mute, "mute").clicked() {
                self.commit_mute(!muted);
            }
            p.text(c_mute, Align2::CENTER_CENTER, if muted { "\u{E74F}" } else { "\u{E995}" }, icon_font(15.0), fg);
        }

        // ---- crop handles on the picture
        if let Some(at) = placed {
            let cr = at.crop;
            let white = Color32::WHITE.gamma_multiply(t);
            p.rect_stroke(cr, 0.0, Stroke::new(1.0, Color32::from_white_alpha((200.0 * t) as u8)), egui::StrokeKind::Middle);
            let grabbing = matches!(self.edit.as_ref().and_then(|m| m.grab), Some((Grab::Crop(_) | Grab::Move | Grab::Straighten, _, _)));
            if grabbing {
                // thirds while adjusting
                for k in 1..3 {
                    let fx = cr.left() + cr.width() * k as f32 / 3.0;
                    let fy = cr.top() + cr.height() * k as f32 / 3.0;
                    p.line_segment([Pos2::new(fx, cr.top()), Pos2::new(fx, cr.bottom())], Stroke::new(1.0, Color32::from_white_alpha((90.0 * t) as u8)));
                    p.line_segment([Pos2::new(cr.left(), fy), Pos2::new(cr.right(), fy)], Stroke::new(1.0, Color32::from_white_alpha((90.0 * t) as u8)));
                }
            }
            let arm = 18.0f32.min(cr.width() / 3.0).min(cr.height() / 3.0);
            let w = 3.5;
            for (corner, dx, dy) in [(cr.left_top(), 1.0, 1.0), (cr.right_top(), -1.0, 1.0), (cr.right_bottom(), -1.0, -1.0), (cr.left_bottom(), 1.0, -1.0)] {
                let c = corner + Vec2::new(-dx, -dy) * (w / 2.0);
                p.line_segment([c, c + Vec2::new(dx * arm, 0.0)], Stroke::new(w, white));
                p.line_segment([c, c + Vec2::new(0.0, dy * arm)], Stroke::new(w, white));
            }
            for mid in [Pos2::new(cr.center().x, cr.top()), Pos2::new(cr.center().x, cr.bottom())] {
                p.line_segment([mid - Vec2::new(arm * 0.6, 0.0), mid + Vec2::new(arm * 0.6, 0.0)], Stroke::new(w, white));
            }
            for mid in [Pos2::new(cr.left(), cr.center().y), Pos2::new(cr.right(), cr.center().y)] {
                p.line_segment([mid - Vec2::new(0.0, arm * 0.6), mid + Vec2::new(0.0, arm * 0.6)], Stroke::new(w, white));
            }
            // dragging the crop: edges and corners resize, inside moves it
            let area = cr.expand(22.0);
            let resp = ui.interact(area, egui::Id::unique("ed-crop"), Sense::click_and_drag());
            // a tap on the picture plays / pauses it (videos, Live Photos, GIFs)
            if resp.clicked() {
                play_tap = true;
            }
            let hit = |q: Pos2| -> Option<Grab> {
                let near = |a: f32, b: f32| (a - b).abs() < 22.0;
                let e = [near(q.x, cr.left()), near(q.y, cr.top()), near(q.x, cr.right()), near(q.y, cr.bottom())];
                let inside_x = q.x > cr.left() - 22.0 && q.x < cr.right() + 22.0;
                let inside_y = q.y > cr.top() - 22.0 && q.y < cr.bottom() + 22.0;
                let e = [e[0] && inside_y, e[1] && inside_x, e[2] && inside_y, e[3] && inside_x];
                if e.iter().any(|x| *x) {
                    Some(Grab::Crop(e))
                } else if cr.contains(q) {
                    Some(Grab::Move)
                } else {
                    None
                }
            };
            if let Some(q) = ui.input(|i| i.pointer.hover_pos()) {
                match hit(q) {
                    Some(Grab::Crop(e)) if (e[0] || e[2]) && (e[1] || e[3]) => ui.ctx().set_cursor_icon(if e[0] == e[1] { CursorIcon::ResizeNwSe } else { CursorIcon::ResizeNeSw }),
                    Some(Grab::Crop(e)) if e[0] || e[2] => ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal),
                    Some(Grab::Crop(_)) => ui.ctx().set_cursor_icon(CursorIcon::ResizeVertical),
                    Some(Grab::Move) => ui.ctx().set_cursor_icon(CursorIcon::Grab),
                    _ => {}
                }
            }
            if resp.drag_started() {
                if let (Some(q), Some(g)) = (ui.input(|i| i.pointer.press_origin()), ui.input(|i| i.pointer.press_origin()).and_then(hit)) {
                    if let Some(m) = self.edit.as_mut() {
                        m.grab = Some((g, cur, q));
                    }
                }
            }
            if let (Some((g, start, q0)), Some(q)) = (self.edit.as_ref().and_then(|m| m.grab), now_ptr) {
                let d = (q - q0) / (at.s.max(1e-3));
                let (dx, dy) = (d.x / at.o.x.max(1.0), d.y / at.o.y.max(1.0));
                let mut c = start.crop;
                let min = 0.06;
                match g {
                    Grab::Crop(e) => {
                        if e[0] {
                            c[0] = (start.crop[0] + dx).clamp(0.0, c[2] - min);
                        }
                        if e[2] {
                            c[2] = (start.crop[2] + dx).clamp(c[0] + min, 1.0);
                        }
                        if e[1] {
                            c[1] = (start.crop[1] + dy).clamp(0.0, c[3] - min);
                        }
                        if e[3] {
                            c[3] = (start.crop[3] + dy).clamp(c[1] + min, 1.0);
                        }
                        let _ = live;
                    }
                    Grab::Move => {
                        let (w, h) = (c[2] - c[0], c[3] - c[1]);
                        let x = (start.crop[0] + dx).clamp(0.0, 1.0 - w);
                        let y = (start.crop[1] + dy).clamp(0.0, 1.0 - h);
                        c = [x, y, x + w, y + h];
                    }
                    _ => {}
                }
                if matches!(g, Grab::Crop(_) | Grab::Move) {
                    if let Some(m) = self.edit.as_mut() {
                        m.cur.crop = c;
                    }
                }
            }
        }

        // ---- the straighten ruler, rising where the filmstrip was
        let rw = 560.0f32.min(canvas.width() - 80.0);
        let ry = canvas.bottom() - 52.0 + (1.0 - t) * 60.0;
        let ruler = Rect::from_center_size(Pos2::new(canvas.center().x, ry), Vec2::new(rw, 44.0));
        let ang = self.edit.as_ref().map_or(0.0, |m| m.cur.angle);
        let rp = p.with_clip_rect(ruler.expand2(Vec2::new(0.0, 20.0)));
        for d in -45..=45 {
            let x = ruler.center().x + (d as f32 - ang) * RULER_PX_PER_DEG;
            if x < ruler.left() || x > ruler.right() {
                continue;
            }
            let edge = 1.0 - ((x - ruler.center().x).abs() / (rw / 2.0)).powi(3);
            let major = d % 15 == 0;
            let mid = d % 5 == 0;
            let h = if major { 14.0 } else if mid { 10.0 } else { 6.0 };
            let a = if major { 230.0 } else if mid { 170.0 } else { 110.0 } * edge * t;
            rp.line_segment([Pos2::new(x, ry + 2.0 - h / 2.0), Pos2::new(x, ry + 2.0 + h / 2.0)], Stroke::new(1.2, Color32::from_white_alpha(a as u8)));
            if major {
                rp.text(Pos2::new(x, ry + 16.0), Align2::CENTER_CENTER, format!("{d}"), FontId::proportional(crate::theme::TEXT_CAPTION), Color32::from_gray(150).gamma_multiply(edge * t));
            }
        }
        let accent = tv_people::deep(self.accent, false);
        p.line_segment([Pos2::new(ruler.center().x, ry - 12.0), Pos2::new(ruler.center().x, ry + 10.0)], Stroke::new(2.0, accent.gamma_multiply(t)));
        let label = if ang.abs() < 0.05 { "STRAIGHTEN".to_string() } else { format!("{ang:+.1}\u{00B0}") };
        p.text(Pos2::new(ruler.center().x, ry - 22.0), Align2::CENTER_CENTER, label, FontId::new(crate::theme::TEXT_NOTE, FontFamily::Name("bold".into())), Color32::from_gray(200).gamma_multiply(t));
        let rr = ui.interact(ruler, egui::Id::unique("ed-ruler"), Sense::click_and_drag());
        if rr.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        }
        if rr.double_clicked() {
            next = Some(Edit { angle: 0.0, ..cur });
        } else if rr.drag_started() {
            if let (Some(m), Some(q)) = (self.edit.as_mut(), ui.input(|i| i.pointer.press_origin())) {
                m.grab = Some((Grab::Straighten, cur, q));
            }
        }
        if let (Some((Grab::Straighten, start, q0)), Some(q)) = (self.edit.as_ref().and_then(|m| m.grab), now_ptr) {
            let mut a = (start.angle - (q.x - q0.x) / RULER_PX_PER_DEG).clamp(-45.0, 45.0);
            if a.abs() < 0.4 {
                a = 0.0; // a little catch at level
            }
            if let Some(m) = self.edit.as_mut() {
                m.cur.angle = a;
            }
        }


        // Esc with changes: keep them or not
        let ask = self.edit.as_ref().is_some_and(|m| m.ask.is_some()).then(|| crate::confirm::Ask {
            title: "Save your changes?".into(),
            lines: Vec::new(),
            cancel: "Discard",
            go: "Save",
            danger: false,
            // (edit_key takes Esc, Enter and Space)
            keys: false,
        });
        match self.edit_card.show(ui, canvas, ask, self.accent) {
            Some(crate::confirm::Answer::Go) => done = true,
            Some(crate::confirm::Answer::Cancel) => {
                self.discard_edit();
                return;
            }
            // a tap beside it: back to editing
            Some(crate::confirm::Answer::Outside) => {
                if let Some(m) = self.edit.as_mut() {
                    m.ask = None;
                }
            }
            None => {}
        }

        // a drag let go: one undo step
        if !ui.input(|i| i.pointer.primary_down()) {
            if let Some(m) = self.edit.as_mut() {
                if m.grab.take().is_some() {
                    let e = m.cur;
                    self.commit(e);
                }
            }
        }
        if let Some(e) = next {
            self.commit(e);
        }
        if play_tap {
            self.edit_toggle_play();
        }
        if done {
            self.leave_edit();
        }
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
}

/// What an item's grid thumbnail depends on (None: its own thumbnail).
pub(super) fn thumb_key(p: &Path, e: &Edit) -> Option<u64> {
    let start = if tv_video::is_video_path(p) { e.trim.map_or(0.0, |t| t.0) } else { 0.0 };
    if !e.shapes() && start <= 0.05 {
        return None;
    }
    let mut h = 0xcbf29ce484222325u64;
    let s = format!("{}|{}|{}|{:.3}|{:?}|{:.2}", p.to_string_lossy().to_lowercase(), e.flip, e.quarter, e.angle, e.crop, start);
    for b in s.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    Some(h)
}

/// The item as its edit shows it (a video from its trimmed start), small,
/// as its grid thumbnail. Kept on disk under `dir` by `key`.
fn edit_thumb(dir: &Path, p: &Path, e: &Edit, key: u64) -> Option<egui::ColorImage> {
    // kept by the edit and by the file's own version: a file changed since
    // (turned by another app, replaced) never shows an old picture
    let meta = std::fs::metadata(p).ok()?;
    let at = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    let file = dir.join(format!("{key:016x}-{at:x}-{:x}.jpg", meta.len()));
    let img = match image::open(&file) {
        Ok(i) => i.to_rgba8(),
        Err(_) => {
            let src = if tv_video::is_video_path(p) {
                let at = e.trim.map_or(0.0, |t| t.0);
                let f = tv_video::RemoteGrabber::new(false).grab(p, Some(640), at).ok()?;
                loader::with_overlay(p, image::RgbaImage::from_raw(f.width, f.height, f.pixels)?.into()).into_rgba8()
            } else {
                let d = loader::decode_shown(p).ok()?;
                d.thumbnail(1024, 1024).to_rgba8()
            };
            let img = super::dup::bake(&src, e);
            let _ = std::fs::create_dir_all(dir);
            let _ = image::DynamicImage::ImageRgba8(img.clone()).to_rgb8().save(&file);
            img
        }
    };
    Some(egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw()))
}

/// `e` a quarter turn more as it looks (`cw`: clockwise). The mirror comes
/// after the turn, so a mirrored picture turns the other way underneath.
pub(super) fn turned(e: Edit, cw: bool) -> Edit {
    let d = if cw != e.flip { 1 } else { 3 };
    Edit { quarter: (e.quarter + d) % 4, crop: turn_crop(e.crop, cw), ..e }
}

/// The crop after a quarter turn: the same part of the picture.
fn turn_crop(c: [f32; 4], cw: bool) -> [f32; 4] {
    if cw {
        [1.0 - c[3], c[0], 1.0 - c[1], c[2]]
    } else {
        [c[1], 1.0 - c[2], c[3], 1.0 - c[0]]
    }
}

/// Two triangles facing each other across a dashed line.
fn paint_flip_icon(p: &egui::Painter, c: Pos2, col: Color32) {
    let (w, h) = (6.0, 7.0);
    p.add(Shape::convex_polygon(vec![c + Vec2::new(-2.5, -h), c + Vec2::new(-2.5, h), c + Vec2::new(-2.5 - w, h)], col, Stroke::NONE));
    p.add(Shape::convex_polygon(vec![c + Vec2::new(2.5, -h), c + Vec2::new(2.5 + w, h), c + Vec2::new(2.5, h)], Color32::TRANSPARENT, Stroke::new(1.3, col)));
    for k in 0..4 {
        let y = c.y - h - 1.0 + k as f32 * 4.5;
        p.line_segment([Pos2::new(c.x, y), Pos2::new(c.x, y + 2.5)], Stroke::new(1.2, col));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn straight_crop_needs_no_zoom() {
        let l = Look { turn: 0.0, flip: 1.0, angle: 0.0, crop: [0.0, 0.0, 1.0, 1.0] };
        assert!((cover(Vec2::new(400.0, 300.0), &l) - 1.0).abs() < 1e-4);
    }

    #[test]
    fn straightening_zooms_in() {
        let l = Look { turn: 0.0, flip: 1.0, angle: 10f32.to_radians(), crop: [0.0, 0.0, 1.0, 1.0] };
        let k = cover(Vec2::new(400.0, 300.0), &l);
        // the textbook figure for a centred full crop
        let a = 10f32.to_radians();
        let want = ((400.0 * a.cos() + 300.0 * a.sin()) / 400.0).max((400.0 * a.sin() + 300.0 * a.cos()) / 300.0);
        assert!((k - want).abs() < 1e-3, "{k} vs {want}");
    }

    #[test]
    fn quarter_turn_swaps_the_frame() {
        let o = frame_size(Vec2::new(400.0, 300.0), FRAC_PI_2);
        assert!((o.x - 300.0).abs() < 1e-3 && (o.y - 400.0).abs() < 1e-3);
        let l = Look { turn: FRAC_PI_2, flip: 1.0, angle: 0.0, crop: [0.0, 0.0, 1.0, 1.0] };
        let at = place(Vec2::new(400.0, 300.0), &l, Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 400.0)), Pos2::new(150.0, 200.0), 1.0, 0.0);
        // the source's top-left lands at the top right after a clockwise turn
        assert!((at.corners[0] - Pos2::new(300.0, 0.0)).length() < 1e-2, "{:?}", at.corners);
    }

    #[test]
    fn crop_turns_with_the_picture() {
        let c = [0.1, 0.2, 0.5, 0.6];
        let back = turn_crop(turn_crop(c, true), false);
        for k in 0..4 {
            assert!((back[k] - c[k]).abs() < 1e-6);
        }
        let mut x = c;
        for _ in 0..4 {
            x = turn_crop(x, true);
        }
        for k in 0..4 {
            assert!((x[k] - c[k]).abs() < 1e-6);
        }
    }

    #[test]
    fn edits_round_trip() {
        let dir = std::env::temp_dir().join(format!("tv-edits-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut e = Edits::load(&dir);
        let p = PathBuf::from(r"C:\x\a b.mp4");
        let ed = Edit { flip: true, quarter: 3, angle: -4.5, crop: [0.1, 0.0, 0.9, 1.0], trim: Some((1.5, 4.0)) };
        e.set(&p, ed);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let back = Edits::load(&dir).get(&p);
        assert_eq!(back.flip, ed.flip);
        assert_eq!(back.quarter, ed.quarter);
        assert!((back.angle - ed.angle).abs() < 1e-3);
        assert_eq!(back.trim, ed.trim);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

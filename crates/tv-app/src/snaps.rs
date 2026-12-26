//! Snaps with text and stickers (tv_core::snapchat): which ones have them,
//! for the badge on thumbnails, and the badge itself.

use eframe::egui::{self, Color32, Pos2, Vec2};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Default)]
struct Dir {
    /// The overlay files in it, by name.
    overlays: HashSet<String>,
    /// Read, or being read, since the last `refresh`.
    read: bool,
}

static DIRS: Mutex<Option<HashMap<PathBuf, Dir>>> = Mutex::new(None);

/// `p` is a snap with an overlay beside it. A folder's files are listed once,
/// in the background (false until then), never looked up per item.
pub fn has_overlay(ctx: &egui::Context, p: &Path) -> bool {
    let Some(o) = tv_core::snapchat::overlay_of(p) else { return false };
    let (Some(dir), Some(name)) = (o.parent(), o.file_name().and_then(|n| n.to_str())) else { return false };
    let mut g = DIRS.lock().unwrap();
    let dirs = g.get_or_insert_with(HashMap::new);
    if !dirs.contains_key(dir) {
        dirs.insert(dir.to_path_buf(), Dir::default());
    }
    let d = dirs.get_mut(dir).unwrap();
    if !d.read {
        d.read = true;
        let (dir, ctx) = (dir.to_path_buf(), ctx.clone());
        std::thread::spawn(move || {
            // (its drive unplugged: what was known stays)
            let Ok(it) = std::fs::read_dir(&dir) else { return };
            let all = it.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| tv_core::snapchat::is_overlay(n)).collect();
            if let Some(d) = DIRS.lock().unwrap().as_mut().and_then(|m| m.get_mut(&dir)) {
                d.overlays = all;
            }
            ctx.request_repaint();
        });
    }
    d.overlays.contains(name)
}

/// The library changed: the folders are listed again when next asked about.
pub fn refresh() {
    if let Some(m) = DIRS.lock().unwrap().as_mut() {
        m.values_mut().for_each(|d| d.read = false);
    }
}

/// The badge: a little ghost, `r` half its height. `fill` 1: solid (its text
/// and stickers show), 0: only its outline (hidden).
pub fn paint_ghost(p: &egui::Painter, c: Pos2, r: f32, col: Color32, fill: f32) {
    let w = r * 0.8;
    let mut pts = Vec::with_capacity(34);
    // round head, then along the wavy hem from right to left
    for k in 0..=14 {
        let a = std::f32::consts::PI * (1.0 + k as f32 / 14.0);
        pts.push(c + Vec2::new(0.0, -r * 0.2) + Vec2::angled(a) * w);
    }
    for k in 0..=18 {
        let t = k as f32 / 18.0;
        let hem = (t * 3.0 * std::f32::consts::PI).sin().abs();
        pts.push(c + Vec2::new(w * (1.0 - 2.0 * t), r * (0.68 + 0.3 * hem)));
    }
    if fill > 0.0 {
        let ink = col.gamma_multiply(fill);
        let mut m = egui::Mesh::default();
        m.colored_vertex(c, ink);
        for q in &pts {
            m.colored_vertex(*q, ink);
        }
        let n = pts.len() as u32;
        for k in 0..n {
            m.add_triangle(0, 1 + k, 1 + (k + 1) % n);
        }
        p.add(egui::Shape::mesh(m));
    }
    p.add(egui::Shape::closed_line(pts, egui::Stroke::new((r * 0.16).max(1.0), col)));
    let eye = col.lerp_to_gamma(Color32::from_black_alpha((col.a() as f32 * 0.85) as u8), fill);
    for x in [-0.3, 0.3] {
        p.circle_filled(c + Vec2::new(x * r, -r * 0.18), (r * 0.15).max(0.8), eye);
    }
}

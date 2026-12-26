//! People tab. Takeout gives person names per photo (no face boxes), so this
//! groups by those labels; no face detection.
//!
//! This crate draws the people index only (round covers, names, counts).
//! Clicking a person emits `PeopleEvent::OpenPerson` with where the cover,
//! name and count sit on screen; the host opens the person page (a sheet with
//! the shared media grid) and flies those three elements into its header.
//!
//! Host contract (see `PeopleView::ui`): call `ThumbCache::begin_frame` once
//! per frame before this.

pub mod covers;
pub mod data;

pub use data::{items, thousands, MediaRef, Person};

use data::{Library, Prefs};
use egui::text::{LayoutJob, TextWrapping};
use egui::{pos2, vec2, Align2, Color32, FontId, Id, Pos2, Rect, Sense, TextureHandle, Ui, Vec2};
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use tv_thumbs::ThumbCache;

/// Everything the viewer needs to open an item with a shared-element
/// transition (grow from `from_rect`, showing `from_uv` of `thumb` until the
/// full image decodes) and to page through a list of media.
pub struct OpenRequest {
    pub media: MediaRef,
    /// The list it pages through, newest first. `list[index] == media`.
    pub list: Arc<[MediaRef]>,
    pub index: usize,
    /// Screen-space rect of the grid cell that was clicked.
    pub from_rect: Rect,
    /// Part of the thumbnail visible in that cell (square crop).
    pub from_uv: Rect,
    /// The cell's thumbnail texture and its pixel size, if loaded.
    pub thumb: Option<(TextureHandle, Vec2)>,
}

/// Where a person's card elements sit on screen (for the shared-element
/// flight into the person page header and back).
#[derive(Clone, Copy, Debug)]
pub struct CardRects {
    /// The round cover.
    pub avatar: Rect,
    /// Centre of the name line and of the item count line.
    pub name: Pos2,
    pub count: Pos2,
}

/// A person's cover: the one the user picked (if any) and the one shown.
#[derive(Clone)]
pub struct CoverChoice {
    pub name: String,
    pub picked: Option<String>,
    pub media: Option<MediaRef>,
}

pub enum PeopleEvent {
    OpenPerson { id: i64, from: CardRects },
    /// "Show this Group": the media with all of these people in it.
    ShowGroup(Vec<i64>),
    /// The closed eye beside it: hide these people.
    Hide(Vec<i64>),
    /// A right-click on a cover (now picked): the picked people's menu, at `at`.
    Menu { at: Pos2 },
}

const PAD: f32 = 28.0;
const CARD_MIN: f32 = 132.0;
const CARD_GAP: f32 = 22.0;
/// Card text sizes (the page header grows from these).
pub const NAME_SIZE: f32 = 15.0;
pub const COUNT_SIZE: f32 = 12.5;

pub struct PeopleView {
    db: PathBuf,
    prefs_path: PathBuf,
    prefs: Prefs,
    rx: Option<Receiver<Result<Library, String>>>,
    lib: Option<Library>,
    error: Option<String>,
    /// Person whose cover, name and count are not drawn (they are flying
    /// to / sitting in the open person page).
    pub hidden: Option<i64>,
    /// False while something covers the tab (no hover, no clicks).
    pub interactive: bool,
    /// Wheel / touchpad scrolling (off for a moment after a scroll closed
    /// a page over it; clicks still work).
    pub scroll_ok: bool,
    /// The covers; `covers.selected`: people picked for a group (in the
    /// order they were picked).
    pub covers: covers::Covers,
    /// The accent (picked rings, the group button).
    pub accent: Color32,
}

impl PeopleView {
    /// `data_dir` is the app data folder (holds library.db; people.json is written there).
    pub fn new(ctx: &egui::Context, data_dir: PathBuf) -> Self {
        let mut v = Self::idle(data_dir);
        v.reload(ctx);
        v
    }

    /// Nothing read yet: `reload` starts it (the app does that once the
    /// library is first needed).
    pub fn idle(data_dir: PathBuf) -> Self {
        PeopleView {
            db: data_dir.join("library.db"),
            prefs_path: data_dir.join("people.json"),
            prefs: Prefs::default(),
            rx: None,
            lib: None,
            error: None,
            hidden: None,
            interactive: true,
            scroll_ok: true,
            covers: covers::Covers::new("people-index"),
            accent: Color32::from_rgb(10, 132, 255),
        }
    }

    /// Re-read library.db (after a rescan).
    pub fn reload(&mut self, ctx: &egui::Context) {
        self.prefs = Prefs::load(&self.prefs_path);
        let c = ctx.clone();
        self.rx = Some(data::spawn_load(self.db.clone(), self.prefs_path.clone(), move || c.request_repaint()));
    }

    pub fn people(&self) -> &[Person] {
        self.lib.as_ref().map(|l| l.people.as_slice()).unwrap_or(&[])
    }

    /// Someone, hidden or not.
    pub fn person(&self, id: i64) -> Option<&Person> {
        self.people().iter().chain(self.hidden_people()).find(|p| p.id == id)
    }

    /// The card of a person as drawn last frame (None if off screen / not drawn).
    pub fn card_rects(&self, id: i64) -> Option<CardRects> {
        self.covers.card_rects(id)
    }

    /// Make `ident` this person's cover (kept in people.json by name).
    pub fn set_cover(&mut self, person_id: i64, ident: &str) {
        let Some(lib) = &mut self.lib else { return };
        let Some(p) = lib.people.iter_mut().find(|p| p.id == person_id) else { return };
        p.cover = p.media.iter().find(|m| m.ident == ident).cloned();
        let name = p.name.clone();
        self.prefs.covers.insert(name, ident.to_string());
        let _ = self.prefs.save(&self.prefs_path);
    }

    /// This person's cover as it is now (for `restore_cover`).
    pub fn cover_choice(&self, person_id: i64) -> Option<CoverChoice> {
        let p = self.lib.as_ref()?.people.iter().find(|p| p.id == person_id)?;
        Some(CoverChoice { name: p.name.clone(), picked: self.prefs.covers.get(&p.name).cloned(), media: p.cover.clone() })
    }

    /// Put a cover back as `cover_choice` found it.
    pub fn restore_cover(&mut self, person_id: i64, was: &CoverChoice) {
        match &was.picked {
            Some(ident) => self.prefs.covers.insert(was.name.clone(), ident.clone()),
            None => self.prefs.covers.remove(&was.name),
        };
        let _ = self.prefs.save(&self.prefs_path);
        if let Some(p) = self.lib.as_mut().and_then(|l| l.people.iter_mut().find(|p| p.id == person_id)) {
            p.cover = was.media.clone();
        }
    }

    /// People hidden from the app.
    pub fn hidden_people(&self) -> &[Person] {
        self.lib.as_ref().map(|l| l.hidden.as_slice()).unwrap_or(&[])
    }

    /// Hide a person from the app (kept in people.json by name).
    pub fn hide(&mut self, person_id: i64) {
        let Some(lib) = &mut self.lib else { return };
        let Some(i) = lib.people.iter().position(|p| p.id == person_id) else { return };
        let p = lib.people.remove(i);
        if !self.prefs.hidden.contains(&p.name) {
            self.prefs.hidden.push(p.name.clone());
        }
        lib.hidden.push(p);
        data::sort_people(&mut lib.hidden);
        let _ = self.prefs.save(&self.prefs_path);
    }

    /// Bring a hidden person back.
    pub fn unhide(&mut self, person_id: i64) {
        let Some(lib) = &mut self.lib else { return };
        let Some(i) = lib.hidden.iter().position(|p| p.id == person_id) else { return };
        let p = lib.hidden.remove(i);
        self.prefs.hidden.retain(|n| n != &p.name);
        lib.people.push(p);
        data::sort_people(&mut lib.people);
        let _ = self.prefs.save(&self.prefs_path);
    }

    /// Take the people list once it has loaded (the info sheet needs it
    /// even when the People tab has not been shown).
    pub fn poll(&mut self, thumbs: &mut ThumbCache) {
        if let Some(rx) = &self.rx {
            if let Ok(r) = rx.try_recv() {
                self.rx = None;
                match r {
                    Ok(lib) => {
                        for p in &lib.people {
                            if let Some(c) = &p.cover {
                                thumbs.prefetch(&c.thumb);
                            }
                        }
                        self.lib = Some(lib);
                        self.error = None;
                    }
                    Err(e) => self.error = Some(e),
                }
            }
        }
    }

    /// Draw the tab into `ui`'s available rect.
    pub fn ui(&mut self, ui: &mut Ui, thumbs: &mut ThumbCache) -> Option<PeopleEvent> {
        self.poll(thumbs);
        let rect = ui.available_rect_before_wrap();
        ui.allocate_rect(rect, Sense::hover());
        // its own ui for the scroll area: the parent's space was just taken
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).id_salt("people-index"));
        child.set_clip_rect(rect.intersect(ui.clip_rect()));
        self.index_page(&mut child, thumbs)
    }

    fn index_page(&mut self, ui: &mut Ui, thumbs: &mut ThumbCache) -> Option<PeopleEvent> {
        let rect = ui.max_rect();
        let visuals = ui.visuals().clone();
        let strong = visuals.strong_text_color();
        let weak = visuals.weak_text_color();
        let phase = ((ui.input(|i| i.time) * 2.4).sin() * 0.5 + 0.5) as f32;
        let interactive = self.interactive;

        let Some(lib) = &self.lib else {
            if let Some(e) = &self.error {
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    format!("Could not read the library.\n{e}"),
                    FontId::proportional(15.0),
                    weak,
                );
                return None;
            }
            // skeleton while loading
            let g = card_grid(rect.width());
            for i in 0..(g.cols * 2) {
                let r = g.card(rect.min, i).0;
                ui.painter().circle_filled(r.center(), r.width() / 2.0, skeleton(ui, phase));
            }
            ui.ctx().request_repaint();
            return None;
        };
        if lib.people.is_empty() {
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                "No people yet.\nGoogle Photos face labels appear here after the library scan.",
                FontId::proportional(15.0),
                weak,
            );
            return None;
        }

        let total = lib.total;
        let count = lib.people.len();
        let accent = self.accent;
        self.covers.skip = self.hidden;
        let lay = covers::Layout { pad: PAD, card_min: CARD_MIN, gap: CARD_GAP, top: 116.0, name: NAME_SIZE, count: COUNT_SIZE, min_cols: 2 };
        let frame = covers::Frame { interactive, wheel: self.scroll_ok, extra_wheel: Vec2::ZERO, accent, alpha: 1.0 };
        let ev = self.covers.ui(ui, thumbs, &lib.people, &lay, &frame, |painter, origin| {
            painter.text(origin + vec2(PAD, 30.0), Align2::LEFT_TOP, "People", FontId::proportional(32.0), strong);
            painter.text(origin + vec2(PAD + 1.0, 74.0), Align2::LEFT_TOP, format!("{count} people · {} photos and videos", thousands(total)), FontId::proportional(14.0), weak);
        });
        let mut need_repaint = false;
        let mut open = None;
        match ev {
            Some(covers::CoverEvent::Open { id, from }) => open = Some(PeopleEvent::OpenPerson { id, from }),
            Some(covers::CoverEvent::Menu { at }) => open = Some(PeopleEvent::Menu { at }),
            None => {}
        }
        // Show this Group (and ✕), at the top right while people are picked
        let gt = tv_anim::animate_bool(ui.ctx(), Id::unique("people-group-t"), !self.covers.selected.is_empty(), tv_anim::STANDARD);
        let mut group = None;
        let mut hide = None;
        if gt > 0.001 {
            let painter = ui.painter_at(rect);
            let bold = FontId::new(14.0, egui::FontFamily::Name("bold".into()));
            let n = self.covers.selected.len();
            let label = "Show this Group".to_string();
            let g = painter.layout_no_wrap(label, bold, Color32::PLACEHOLDER);
            let y = rect.top() + 46.0 + (1.0 - gt) * -12.0;
            let x_btn = Rect::from_center_size(pos2(rect.right() - PAD - 18.0, y), vec2(36.0, 36.0));
            // hide (a closed eye) between it and the ✕
            let h_btn = x_btn.translate(vec2(-44.0, 0.0));
            let br = Rect::from_min_max(pos2(h_btn.left() - 8.0 - g.size().x - 36.0, y - 18.0), pos2(h_btn.left() - 8.0, y + 18.0));
            let live = interactive && gt > 0.5;
            // a group is two or more
            let ok = n > 1;
            let r1 = ui.interact(br, Id::unique("people-group"), if live && ok { Sense::click() } else { Sense::hover() });
            let r2 = ui.interact(x_btn, Id::unique("people-group-x"), if live { Sense::click() } else { Sense::hover() });
            let r3 = ui.interact(h_btn, Id::unique("people-group-hide"), if live { Sense::click() } else { Sense::hover() });
            let fill = if !ok { Color32::from_rgb(52, 52, 58) } else { deep(accent, r1.hovered()) };
            painter.rect_filled(br.translate(vec2(0.0, 1.5)), 18.0, Color32::from_black_alpha((60.0 * gt) as u8));
            painter.rect_filled(br, 18.0, fill.gamma_multiply(gt));
            painter.galley(br.center() - g.size() / 2.0, g, if ok { Color32::WHITE } else { Color32::from_gray(120) }.gamma_multiply(gt));
            painter.circle_filled(x_btn.center(), 18.0, Color32::from_gray(if r2.hovered() { 66 } else { 48 }).gamma_multiply(gt));
            painter.text(x_btn.center(), Align2::CENTER_CENTER, "\u{E711}", FontId::new(12.0, egui::FontFamily::Name("icons".into())), Color32::from_gray(225).gamma_multiply(gt));
            painter.circle_filled(h_btn.center(), 18.0, Color32::from_gray(if r3.hovered() { 66 } else { 48 }).gamma_multiply(gt));
            painter.text(h_btn.center(), Align2::CENTER_CENTER, "\u{ED1A}", FontId::new(14.0, egui::FontFamily::Name("icons".into())), Color32::from_gray(225).gamma_multiply(gt));
            if r3.clicked() {
                hide = Some(std::mem::take(&mut self.covers.selected));
            }
            if r1.clicked() && ok {
                group = Some(self.covers.selected.clone());
            }
            if r2.clicked() || (live && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))) {
                self.covers.selected.clear();
            }
            if gt < 1.0 {
                need_repaint = true;
            }
        }
        if let Some(g) = group {
            return Some(PeopleEvent::ShowGroup(g));
        }
        if let Some(h) = hide {
            return Some(PeopleEvent::Hide(h));
        }
        if need_repaint {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
        }
        open
    }
}

/// One line of text, cut with "…" to `width`.
pub fn elide(ui: &Ui, text: &str, font: FontId, color: Color32, width: f32) -> Arc<egui::Galley> {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = TextWrapping { max_width: width.max(10.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
    ui.painter().layout_job(job)
}

pub fn initials(name: &str) -> String {
    name.split_whitespace().filter_map(|w| w.chars().next()).take(2).flat_map(|c| c.to_uppercase()).collect()
}

/// Muted fill used under images that are still loading.
fn skeleton(ui: &Ui, phase: f32) -> Color32 {
    let v = ui.visuals();
    let a = v.faint_bg_color;
    let b = v.extreme_bg_color;
    a.lerp_to_gamma(b, 0.35 + 0.25 * phase)
}

/// Card grid for the index page.
struct CardGrid {
    cols: usize,
    w: f32,
}

fn card_grid(width: f32) -> CardGrid {
    let avail = (width - 2.0 * PAD).max(CARD_MIN);
    let cols = (((avail + CARD_GAP) / (CARD_MIN + CARD_GAP)).floor() as usize).max(2);
    let w = (avail - CARD_GAP * (cols - 1) as f32) / cols as f32;
    CardGrid { cols, w }
}

impl CardGrid {
    /// (cover rect, y of the name line) for card `i`.
    fn card(&self, origin: Pos2, i: usize) -> (Rect, f32) {
        let (row, col) = (i / self.cols, i % self.cols);
        let h = self.w + 52.0;
        let min = origin + vec2(PAD + col as f32 * (self.w + CARD_GAP), 116.0 + row as f32 * (h + CARD_GAP));
        let cover = Rect::from_min_size(min, Vec2::splat(self.w));
        (cover, cover.bottom() + 10.0)
    }
}

/// The accent, deeper and richer: checkboxes, picked rings and the main
/// button of a card (Add, Unhide, Show this Group). `lift` lightens it
/// (hovered).
pub fn deep(accent: Color32, lift: bool) -> Color32 {
    let mut h = egui::ecolor::Hsva::from(accent);
    h.s = if h.s < 0.08 { h.s } else { 0.81 };
    h.v = if lift { 0.91 } else { 0.84 };
    Color32::from(h)
}

use crate::anim::Spring;
use crate::grid::{Durations, GridEvent, GridOpts, MediaGrid, SelAction};
use crate::sheet::{Fit, Sheet};
use crate::tune;
use crate::loader::{self, Loader, Slot};
use crate::ops::{self, Turn};
use crate::register;
use std::collections::HashMap;
use tv_people::{OpenRequest, PeopleEvent, PeopleView};
use tv_thumbs::{Thumb, ThumbCache, ThumbKey};
use tv_touchpad::TpEvent;
use eframe::egui::{
    self, epaint::RectShape, Align2, Color32, CursorIcon, FontFamily, FontId, Key, Mesh, MouseWheelUnit, Pos2, Rect,
    ResizeDirection, Sense, Shape, Stroke, TextureId, Vec2, ViewportCommand,
};
use eframe::egui::emath::Rot2;

mod pages;
mod edit;
mod dup;
mod menu;
mod meta;
mod export;
mod peek;
mod locked;
mod trash_page;
mod picker;
mod place;
mod search;
mod info_sheet;
mod actions;
mod settings;
mod scan;
mod gestures;
mod health;
mod history;
pub(crate) mod ai;
mod ai_settings;
mod faces_ui;
mod viewer;
mod dupes;
mod devices_page;
use pages::{GridRef, Page};
use std::f32::consts::FRAC_PI_2;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

const SIDEBAR_W: f32 = 52.0;
const TITLE_H: f32 = 36.0;
const EDGE: f32 = 6.0;
/// Gap between the window chrome and the inset content card (Zen look).
const GAP: f32 = 6.0;
const RADIUS: f32 = 10.0;
const BTN_W: f32 = 46.0;

/// Window chrome: title bar and sidebar share this one colour.
const CHROME: Color32 = crate::theme::CHROME;
const CARD: Color32 = Color32::from_rgb(15, 15, 18);
const BG: Color32 = Color32::from_rgb(8, 8, 10);

// filmstrip
const THUMB_H: f32 = 54.0;
const CELL_W: f32 = 34.0;
const CELL_GAP: f32 = 3.0;
const STEP: f32 = CELL_W + CELL_GAP;
const BAR_H: f32 = 96.0;
/// Extra room either side of the current filmstrip cell.
const STRIP_SPACE: f32 = 20.0;

/// Space between neighbouring photos while swiping.
const SLIDE_GAP: f32 = 32.0;

// Segoe Fluent Icons / MDL2 Assets codepoints (present in both fonts)
const I_MIN: &str = "\u{E921}";
const I_MAX: &str = "\u{E922}";
const I_RESTORE: &str = "\u{E923}";
const I_CLOSE: &str = "\u{E8BB}";
const I_GALLERY: &str = "\u{E80A}";
const I_PEOPLE: &str = "\u{E716}";
const I_MAP: &str = "\u{E707}";
const I_SETTINGS: &str = "\u{E713}";
const I_PLAY: &str = "\u{E768}";
const I_REFRESH: &str = "\u{E72C}";
const I_WARNING: &str = "\u{E7BA}";
const I_BACK: &str = "\u{E72B}";
const I_DELETE: &str = "\u{E74D}";
const I_MORE: &str = "\u{E712}";
const I_VIDEO: &str = "\u{E714}";
const I_CAMERA: &str = "\u{E722}";
const I_SIZE: &str = "\u{E799}";
/// Sheet behind the info panel, and its row cards.
const SHEET: Color32 = Color32::from_rgb(22, 22, 26);
const ROW: Color32 = crate::theme::ROW;
/// Windows' warning amber.
const AMBER: Color32 = Color32::from_rgb(255, 185, 0);

pub(crate) fn icon_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("icons".into()))
}

/// Segoe UI for text and Segoe Fluent Icons for glyphs, when present.
fn setup_fonts(ctx: &egui::Context) {
    let mut defs = egui::FontDefinitions::default();
    let dir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into()) + r"\Fonts\";
    if let Ok(b) = std::fs::read(dir.clone() + "segoeui.ttf") {
        defs.font_data.insert("segoe".into(), std::sync::Arc::new(egui::FontData::from_owned(b)));
        defs.families.entry(FontFamily::Proportional).or_default().insert(0, "segoe".into());
    }
    let icons = std::fs::read(dir.clone() + "SegoeIcons.ttf").or_else(|_| std::fs::read(dir + "segmdl2.ttf"));
    let family = match icons {
        Ok(b) => {
            defs.font_data.insert("icons".into(), std::sync::Arc::new(egui::FontData::from_owned(b)));
            vec!["icons".to_string()]
        }
        Err(_) => defs.families.get(&FontFamily::Proportional).cloned().unwrap_or_default(),
    };
    defs.families.insert(FontFamily::Name("icons".into()), family);
    // "bold": Segoe UI Bold (gallery video lengths)
    let mut bold = defs.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    if let Ok(b) = std::fs::read(std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into()) + r"\Fonts\segoeuib.ttf") {
        defs.font_data.insert("segoe-bold".into(), std::sync::Arc::new(egui::FontData::from_owned(b)));
        bold.insert(0, "segoe-bold".into());
    }
    defs.families.insert(FontFamily::Name("bold".into()), bold);
    ctx.set_fonts(defs);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Opened from Explorer: just the photo, filmstrip, collapsed title bar.
    Viewer,
    /// The app proper: sidebar with Gallery / People / Map.
    Library,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Gallery,
    People,
    Map,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Src {
    Wheel,
    Drag,
    /// DirectManipulation touchpad: real finger-down/lift.
    Pad,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WheelTarget {
    Media,
    Strip,
    /// The video seek bar: horizontal scrolling scrubs.
    Scrub,
}
/// Pinching a fitted photo below this fraction of its size closes it on lift.
const PINCH_CLOSE: f32 = 0.82;

enum ScanJob {
    All,
    Root(i64),
    Add(PathBuf),
    /// root id, its new location
    Move(i64, PathBuf),
    /// just these folders of a root (files changed there); none: all of it
    Dirs(i64, Vec<PathBuf>),
}

enum LibAct {
    Rescan(i64),
    Edit(i64),
    /// ask before taking the folder out of the library
    Remove(i64),
    Dedupe(i64),
    /// hide the folder's items from the app (or show them again)
    Hide(i64, bool),
    Add,
    All,
    Dupes,
}

enum DedupeMsg {
    Progress(usize, usize),
    /// What went to the Trash, why it stopped early, and the run's step.
    Done(crate::library::Deduped, Option<String>, u64),
}

const WARN_YELLOW: Color32 = crate::theme::WARN;

/// A sidebar button's backing: `on_fill` while it's the open one, else a
/// faint fill that fades in under the mouse (never for a finger).
fn side_fill(ui: &egui::Ui, p: &egui::Painter, r: Rect, resp: &egui::Response, on: bool, on_fill: Color32, alpha: f32) {
    if on {
        p.rect_filled(r, crate::theme::R_CONTROL, on_fill.gamma_multiply(alpha));
        return;
    }
    let h = crate::anim::animate_bool(ui.ctx(), resp.id.with("hover"), resp.hovered(), crate::anim::QUICK);
    if h > 0.01 {
        p.rect_filled(r, crate::theme::R_CONTROL, Color32::from_white_alpha(12).gamma_multiply(alpha * h));
    }
}

/// A plain button in the Settings flyout.
#[allow(clippy::too_many_arguments)]
fn flyout_btn(ui: &mut egui::Ui, pc: &egui::Painter, r: Rect, text: &str, font: FontId, t: f32, enabled: bool, id: egui::Id, tip: &str) -> bool {
    let resp = ui.interact(r, id, if enabled { Sense::click() } else { Sense::hover() });
    crate::tip::tip(ui, &resp, tip);
    let a = if enabled { if resp.hovered() { 26 } else { 14 } } else { 7 };
    pc.rect_filled(r, 8.0, Color32::from_white_alpha(a).gamma_multiply(t));
    pc.text(r.center(), Align2::CENTER_CENTER, text, font, Color32::from_gray(if enabled { 230 } else { 95 }).gamma_multiply(t));
    enabled && resp.clicked()
}

/// A progress ring: `frac` of it in `col`, or a turning arc when unknown.
use tv_anim::progress_ring;

/// Building the thumbnail cache from Settings.
enum ThumbMsg {
    Progress(usize, usize),
    /// the drive these files are on is gone; the build waits for it
    Waiting(Option<std::path::PathBuf>),
    /// (made, couldn't be read)
    Done(usize, usize),
}

/// Reads the cache's size, count and what the library still lacks (in the
/// background; the answer arrives on the returned channel).
fn thumb_stats(dir: &std::path::Path, ctx: &egui::Context) -> Receiver<Option<(u64, usize, usize)>> {
    let (tx, rx) = channel();
    let (dir, c) = (dir.to_path_buf(), ctx.clone());
    std::thread::spawn(move || {
        let _ = tx.send(thumb_stats_now(&dir));
        c.request_repaint();
    });
    rx
}

/// None: the cache or the library couldn't be read.
fn thumb_stats_now(dir: &std::path::Path) -> Option<(u64, usize, usize)> {
    let items = crate::gallery::load_any(&dir.join("library.db"), false, false).ok()?;
    tv_thumbs::cache_stats(dir, &items.iter().map(|m| m.thumb.id()).collect()).ok()
}

fn fmt_bytes(b: u64) -> String {
    let b = b as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.0} MB", b / 1e6)
    } else {
        format!("{:.0} KB", b / 1e3)
    }
}

/// Background library rescan progress.
enum ScanMsg {
    /// (folder, folders, files) so far in the root being scanned
    Progress(usize, usize, usize),
    /// now scanning this root
    Root(i64),
    /// (done, items): a re-rooted folder's stored data following it
    Carry(usize, usize),
    /// `moved`: items changed their paths in the library
    Done { added_geo: usize, summary: String, changed: usize, quiet: bool, health: Option<tv_core::health::Report>, moved: bool },
    /// changing a folder's location didn't work
    MoveFailed { e: String, moved: bool },
    Failed(String),
    MapUpdated,
}

#[derive(Clone, Copy)]
enum Action {
    Delete,
    Copy,
    Info,
    Loop,
    AddPeople,
    Lock,
    SaveFrame,
    Duplicate,
    /// A snap's text and stickers, hidden or shown.
    Overlays,
}

/// Where a deleted item sat in the viewer's list (to put it back).
#[derive(Clone)]
pub(super) struct Spot {
    path: PathBuf,
    idx: usize,
    /// Library id and thumbnail ident in the viewer's list.
    lib: Option<(i64, String)>,
    key: Option<ThumbKey>,
}

/// A change that can be undone (see `history`).
#[derive(Clone)]
enum Undo {
    Delete {
        /// What went to the Recycle Bin (the file and maybe its .json).
        gone: Vec<PathBuf>,
        idx: usize,
        /// Library id and thumbnail ident in the viewer's list.
        lib: Option<(i64, String)>,
        key: Option<ThumbKey>,
        /// Its library.db rows (dates, place, people) as they were: the
        /// file's, and a Live Photo's motion half.
        snap: Vec<tv_core::db::RowSnap>,
    },
    Rotate { path: PathBuf, d: i32 },
    /// A selection deleted from a grid: its files and library rows.
    DeleteMany { gone: Vec<PathBuf>, snap: Vec<tv_core::db::RowSnap>, n: usize },
    /// A selection turned from a grid: each item's edit before and after.
    RotateMany { edits: Vec<(PathBuf, edit::Edit, edit::Edit)> },
    /// An item's edits (edit mode, I / O, Revert).
    Edit { path: PathBuf, before: edit::Edit, after: edit::Edit },
    /// Faces auto-added (sure guesses), run `batch`: undone, not redone.
    AutoAdd { batch: i64 },
    /// Items moved into the Trash (`on`) or restored from it. `items`: the
    /// ones known (pages gain them back); `spot`: a viewer item's place.
    Bin { ids: Vec<i64>, items: Vec<tv_people::MediaRef>, on: bool, spot: Option<Spot> },
    /// A video's sound switched off (`muted`) or on in the viewer.
    Mute { path: PathBuf, muted: bool },
    /// Items moved into (`on`) or out of the Locked Folder; `spot`: a viewer
    /// item's place.
    Lock { items: Vec<tv_people::MediaRef>, on: bool, spot: Option<Spot> },
    /// People put on items or taken off them, and faces named.
    People(history::PeopleStep),
    /// A person's cover picked.
    Cover(history::CoverStep),
    /// People hidden.
    Hide { ids: Vec<i64> },
    /// New files (duplicates, a saved frame) as (original, new); `gone` and
    /// `snap`: what to bring back once they are taken back.
    Made { what: &'static str, made: Vec<(PathBuf, PathBuf)>, gone: Vec<PathBuf>, snap: Vec<tv_core::db::RowSnap> },
    /// "Keep" in the health report; `added`: the rows it made.
    Kept { kind: tv_core::health::Kind, items: Vec<(usize, tv_core::health::Item)>, added: Vec<String> },
    /// Loose .json files deleted from the health report.
    Jsons { items: Vec<(usize, tv_core::health::Item)>, files: Vec<PathBuf> },
    /// Duplicates moved to the Trash.
    Dedupe { done: std::sync::Arc<std::sync::Mutex<crate::library::Deduped>> },
    /// A new date or place written into these items' files; `way` takes it
    /// back, `edit` does it again.
    Meta { ids: Vec<i64>, edit: meta::Edit, way: std::sync::Arc<meta::Way> },
}

impl Undo {
    /// What it did, for the toast after Ctrl+Z or Ctrl+Shift+Z.
    fn label(&self) -> String {
        let items = |n: usize| tv_people::items(n as u32);
        match self {
            Undo::Delete { .. } => "Moved to Recycle Bin".into(),
            Undo::DeleteMany { n, .. } => format!("Moved {} to Recycle Bin", items(*n)),
            Undo::Rotate { d, .. } => match d {
                1 => "Rotated right".into(),
                -1 => "Rotated left".into(),
                _ => "Rotated 180\u{00B0}".into(),
            },
            Undo::RotateMany { edits } => format!("Rotated {}", items(edits.len())),
            Undo::Edit { .. } => "Edit".into(),
            Undo::AutoAdd { .. } => "Faces added automatically".into(),
            Undo::Bin { ids, on: true, .. } => format!("Moved {} to Trash", items(ids.len())),
            Undo::Bin { ids, on: false, .. } => format!("Restored {} from Trash", items(ids.len())),
            Undo::Mute { muted: true, .. } => "Muted".into(),
            Undo::Mute { muted: false, .. } => "Unmuted".into(),
            Undo::Lock { items: v, on: true, .. } => format!("Moved {} to Locked Folder", items(v.len())),
            Undo::Lock { items: v, on: false, .. } => format!("Moved {} out of Locked Folder", items(v.len())),
            Undo::People(s) => s.label.clone(),
            Undo::Cover(_) => "Cover changed".into(),
            Undo::Hide { ids } if ids.len() == 1 => "Hid 1 person".into(),
            Undo::Hide { ids } => format!("Hid {} people", ids.len()),
            Undo::Made { what, made, .. } if made.len() == 1 => (*what).into(),
            Undo::Made { what, made, .. } => format!("{what} {}", items(made.len())),
            Undo::Kept { items: v, .. } => format!("Kept {}", items(v.len())),
            Undo::Jsons { files, .. } => format!("Deleted {} .json file{}", files.len(), if files.len() == 1 { "" } else { "s" }),
            Undo::Dedupe { .. } => "Duplicates moved to Trash".into(),
            Undo::Meta { edit: meta::Edit::Date(_), .. } => "Date changed".into(),
            Undo::Meta { edit: meta::Edit::Place(..), .. } => "Location changed".into(),
        }
    }
}

/// Where the viewer's navigation list came from.
enum Source {
    /// Opened from Explorer: the file's folder.
    Folder,
    /// Opened from a person's grid: their media, newest first.
    People { ids: Vec<i64>, idents: Vec<String> },
}

/// Grow/shrink between a grid cell and the fitted photo.
struct Hero {
    from_rect: Rect,
    from_uv: Rect,
    /// 0 = at the cell, 1 = fitted on screen.
    t: Spring,
    closing: bool,
    thumb: Option<(egui::TextureHandle, Vec2)>,
    /// Closing from a pinch: the on-screen rect it starts from, and the
    /// backdrop opacity it had (the gallery was already showing through).
    to_rect: Option<Rect>,
    bg: f32,
    /// No cell to shrink into (the map's sheet scrolled or closed): settle
    /// slightly smaller in place while fading out instead.
    fade: bool,
    /// Opened out of a playing hover preview: the video shows under the
    /// thumbnail, which fades in over it as it flies open. Closing: the
    /// frame the viewer was showing (a video, a Live Photo's motion, a GIF)
    /// fades into the thumbnail as it shrinks.
    vid: f32,
}

/// A video being turned: a still of its frame spins like a photo (same
/// spring) while the new orientation is written, then the player comes back
/// at the same position, already showing the new orientation.
struct VidRot {
    /// The frame shown while turning: a snapshot of the player's frame, or the
    /// thumbnail when there was no frame yet. None until it is captured.
    tex: Option<(TextureId, Option<egui::TextureHandle>)>,
    /// Quarter turns asked for before the still was ready (not written yet).
    pending: i32,
    /// Layout size before turning (the video as it was displayed).
    size: Vec2,
    /// Where to resume, and whether it was paused.
    pos: f64,
    paused: bool,
    /// Frames waited for the snapshot.
    waited: u32,
    /// The player is loading the rewritten file behind the still.
    reloading: bool,
    /// Frames the reloaded player has been ready in the new orientation; the
    /// still stays on top for the first so the live frame is already drawn.
    swap: u8,
}

/// Library thumbnail key for a file, from its current size and mtime.
fn library_key(ident: &str, p: &Path) -> Option<ThumbKey> {
    let md = std::fs::metadata(p).ok()?;
    let mtime = md.modified().ok()?.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    Some(ThumbKey::new(ident, p, md.len(), mtime))
}

fn lerp_rect(a: Rect, b: Rect, t: f32) -> Rect {
    Rect::from_min_max(a.min + (b.min - a.min) * t, a.max + (b.max - a.max) * t)
}

/// One gesture on a zoomed photo. A move that heads off an edge the photo
/// was already resting at (or an axis where it fits) leaves the zoomed photo
/// the way it would at fit: sideways pages, up opens the info card, down
/// closes. Any other move pans it, stretching past the edges.
#[derive(Clone, Copy)]
struct ZoomGesture {
    /// Already at the edge, per direction of the move: right, left, down, up.
    edge: [bool; 4],
    start_pan: Vec2,
    acc: Vec2,
    decided: bool,
}

/// The rubber band's visible stretch for a raw overshoot: follows the
/// fingers at half speed at first, giving way more slowly the further it goes.
fn rubber(v: Vec2) -> Vec2 {
    const L: f32 = 320.0;
    let f = |x: f32| x.signum() * L * (1.0 - 1.0 / (1.0 + x.abs() * 0.5 / L));
    Vec2::new(f(v.x), f(v.y))
}

/// Zoom state. `scale` None = fit to window.
#[derive(Default, Clone, Copy)]
struct View {
    scale: Option<f32>,
    /// Offset of the image centre from the canvas centre, in points.
    pan: Vec2,
}

pub struct App {
    ctx: egui::Context,
    last_full: Rect,
    mode: Mode,
    tab: Tab,
    /// Tab the viewer returns to when it was opened from the library.
    ret_tab: Tab,
    gallery: crate::gallery::Gallery,
    search: search::Search,
    map: tv_map::MapView,
    files: Vec<PathBuf>,
    idx: usize,
    loader: Loader,
    /// Shared SSD-backed thumbnail cache (filmstrip, People, later Gallery).
    cache: ThumbCache,
    /// Thumbnail key per file in the current list (stat once, not per frame).
    keys: HashMap<PathBuf, ThumbKey>,
    people: PeopleView,
    /// Where the viewer's list came from.
    source: Source,
    hero: Option<Hero>,
    data_dir: PathBuf,
    /// The window's place and size, written to data\window.
    place: crate::window::Keeper,
    lib_rx: Receiver<()>,
    lib_tx: Sender<()>,

    view: View,
    disp_scale: Spring,
    disp_pan: [Spring; 2],
    snap_view: bool,
    last_canvas: Vec2,
    /// Displayed rotation of the current photo, radians.
    rot: Spring,

    /// Horizontal offset of the current photo while swiping, points.
    slide: Spring,
    slide_live: Option<Src>,
    slide_vel: f32,
    slide_w: f32,

    /// Filmstrip position as a fractional index.
    strip: Spring,
    strip_live: Option<Src>,
    strip_vel: f32,
    strip_cells: Vec<(usize, Rect)>,
    scrub_at: Option<Instant>,

    wheel_last: Instant,
    wheel_frac_at: Option<Instant>,
    wheel_target: Option<WheelTarget>,

    fullscreen: bool,
    maximized: bool,
    sidebar_open: bool,
    sidebar: Spring,
    titlebar: Spring,
    tb_hot: bool,
    bar_hot: bool,
    /// Last pointer position inside the window (for edge reveal when the
    /// pointer slips onto the 1 px window border in fullscreen).
    last_ptr: Option<Pos2>,
    /// Recent touchpad deltas (time, amount) for release velocity.
    wheel_hist: Vec<(Instant, f32)>,
    /// Precision touchpad via DirectManipulation (None: wheel fallback).
    tp: Option<tv_touchpad::TouchpadInput>,
    tp_events: Vec<TpEvent>,
    tp_target: Option<WheelTarget>,
    tp_at: Pos2,
    /// libmpv player, created on the first video (None until then / on error).
    video: Option<tv_video::VideoPlayer>,
    vid_err: Option<String>,
    /// A video rotation in progress (see VidRot).
    vid_rot: Option<VidRot>,
    /// Edit Metadata: its flyout and the edit running.
    meta: meta::Meta,
    /// File the player has loaded.
    vid_path: Option<PathBuf>,
    controls: tv_video::Controls,
    /// The trim bar for a Live Photo's motion / a GIF in edit mode.
    live_controls: tv_video::Controls,
    /// Trimmed-start thumbnails being made, and whether the saved edits'
    /// badges / thumbnails have been put up yet.
    trim_thumb_tx: Sender<(PathBuf, u64, Option<egui::ColorImage>)>,
    trim_thumb_rx: Receiver<(PathBuf, u64, Option<egui::ColorImage>)>,
    edits_up: bool,
    /// Stopped at a trim's end: playing again starts from the trim's start.
    trim_hold: bool,
    /// Video chrome opacity last frame (1 when no video): playback fades the UI.
    vid_chrome: f32,
    border_done: bool,
    fs_applied: bool,
    chrome_on: bool,
    chrome: Spring,
    pending_click: Option<Instant>,
    confirm: bool,
    /// The "are you sure?" cards: viewer delete, selection delete,
    /// duplicates, leaving an edit.
    del_card: crate::confirm::Confirm,
    sel_del_card: crate::confirm::Confirm,
    dedupe_card: crate::confirm::Confirm,
    pub(super) edit_card: crate::confirm::Confirm,
    fade: Spring,
    toast: Option<(String, Instant)>,
    /// Where the toast was last drawn.
    toast_rect: Rect,

    rot_tx: Sender<(PathBuf, i32)>,
    rot_rx: Receiver<(PathBuf, i32, Result<(), String>)>,

    /// Pinch below fit (1 = normal size); under PINCH_CLOSE on lift closes.
    pinch_out: Spring,
    /// Where the fingers dragged the photo while pinching it out.
    pinch_pan: [Spring; 2],
    /// Chrome hidden with B (hides the cursor too); a click only hides the bar.
    b_hidden: bool,
    /// Quarter turns written (or being written) that the filmstrip thumbnail
    /// doesn't show yet; drawn rotated until the new thumbnail is made.
    strip_turns: HashMap<PathBuf, i32>,
    /// When the current item last changed (fast skimming loads thumbnails only).
    last_nav: Instant,
    /// Glide after a touchpad pan of a zoomed photo, points/s.
    pan_vel: Vec2,
    /// Touchpad pinch samples: (when, ln of the scale step), for its release speed.
    tp_zoom_hist: Vec<(Instant, f32)>,
    /// Outside the viewer: a pinch's zoom still gliding (ln scale per second).
    tp_zoom_vel: f32,
    /// This frame's pinch release speed, if fingers lifted.
    tp_zoom_release: Option<f32>,
    /// In the viewer: the zoom still gliding after a pinch (ln scale per
    /// second), about this point.
    zoom_vel: f32,
    zoom_anchor: Pos2,
    /// The filmstrip coasting after a fling: the viewer steps through each
    /// item it passes.
    strip_coast: bool,
    /// The item a sideways swipe started on (by mouse or finger it pages at
    /// most one away).
    slide_base: Option<usize>,
    /// Recent movement of a sideways swipe (leaky), to tell when it turns
    /// up or down.
    slide_turn: Vec2,
    /// How long the pan, viewer zoom and grid zoom glides have run.
    pan_g: tune::Glide,
    zoom_g: tune::Glide,
    tp_zoom_g: tune::Glide,
    /// A zoomed photo pushed past its edges (raw; drawn as a rubber band),
    /// by which input and when last.
    pan_over: Vec2,
    pan_over_src: Option<(Src, Instant)>,
    /// The stretch as drawn: follows the fingers, springs back on release
    /// (the same spring as the pinch rubber band).
    band: [Spring; 2],
    /// The gesture moving a zoomed photo (see `ZoomGesture`).
    zg: Option<ZoomGesture>,
    /// This touchpad gesture so far: summed movement and pinch scale, and
    /// whether it began zoomed in (then pinching out only rubber-bands).
    tp_acc: Vec2,
    tp_scale_acc: f32,
    tp_started_zoomed: bool,
    /// This touchpad gesture has pinched: from then on it zooms and pans
    /// together (never pages, opens the info card or closes).
    tp_pinched: bool,
    /// Over the filmstrip/seek bar: the gesture's direction has been decided.
    tp_locked: bool,
    /// 0 while the filmstrip is scrubbed (all cells equal), 1 at rest.
    strip_expand: Spring,
    /// Where the current photo was drawn last frame (pinch-out close starts there).
    last_shown: Option<Rect>,
    /// Swipe-down-to-close: who is dragging (None once released), whether
    /// the photo is still away (until it has sprung back), distance so far.
    swipe_live: Option<Src>,
    swipe: bool,
    swipe_dy: f32,
    /// Touchscreen fingers down (id -> position), the two-finger centroid and
    /// spread last frame, and recent centroid moves (release velocity).
    touches: HashMap<u64, Pos2>,
    touch_last: Option<(Pos2, f32)>,
    touch_hist: Vec<(Instant, Vec2)>,
    /// Zoom anchor for synthesized touchscreen pinches (the finger centroid).
    touch_anchor: Option<Pos2>,
    /// Where the pointer was when the bar was hidden; moving away shows it again.
    hide_anchor: Option<Pos2>,
    /// Size the current photo was laid out with last frame, and which photo.
    last_size: Vec2,
    last_size_path: Option<PathBuf>,
    /// Keeps library.db's WAL files alive for the read-only readers.
    _db_keep: Option<tv_core::db::Connection>,
    /// The library (gallery, people, map, faces, folder watching) has been
    /// started. A file opened from Explorer shows first; the library starts
    /// only once something needs it (see `start_library`).
    lib_started: bool,
    /// When the library and people are read again (writes since).
    reload_due: Option<f64>,
    /// The window had focus last frame (Windows' animation setting is
    /// read again each time it comes back).
    was_focused: bool,
    /// The user's own changes to library.db, written off the window's thread.
    writer: crate::writer::Writer,
    /// The Locked Folder's items, read before its page opens.
    locked_rx: Option<Receiver<Vec<tv_people::MediaRef>>>,
    /// The Trash's items, read before its page opens (or refreshes).
    trash_rx: Option<Receiver<Vec<tv_people::MediaRef>>>,
    /// Files in the Trash beside one opened from Explorer: left out of its
    /// filmstrip once known.
    binned_rx: Option<Receiver<Vec<PathBuf>>>,
    /// What to refresh once each of those writes is done.
    after_write: HashMap<u64, AfterWrite>,
    /// Viewer deletes running on a worker: where the item was in the list,
    /// its library id and thumbnail key (for Undo, or to put it back).
    del_rx: Vec<DeleteJob>,
    /// library.db opened (and upgraded) off the window's thread.
    keep_rx: Option<Receiver<Option<tv_core::db::Connection>>>,
    /// Start-up timing for data\startup.log: ms to the first frame, then
    /// done once the first picture (or the gallery) is showing.
    startup: (Option<f64>, bool),
    scan_rx: Option<Receiver<ScanMsg>>,
    scan_prog: (usize, usize, usize),
    /// (done, items) while a re-rooted folder's data is carried over
    scan_carry: Option<(usize, usize)>,
    /// the accent in use, and the user's own pick (None follows Windows)
    accent: Color32,
    accent_pick: Option<Color32>,
    accent_read: f64,
    accent_focus: bool,
    settings_open: bool,
    /// the keyboard shortcuts, and the chip in Settings waiting for a key
    binds: std::rc::Rc<crate::shortcuts::Binds>,
    key_set: Option<(crate::shortcuts::Cmd, usize)>,
    /// Settings > General's "Check for updates": an `UPDATE_*` of settings.rs.
    #[cfg(windows)]
    update_check: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// Thumbnail cache on disk: (bytes, thumbnails), being read, last read.
    /// (bytes, thumbnails, library items still without one); None until
    /// counted, or when it couldn't be read.
    thumbs_stats: Option<(u64, usize, usize)>,
    thumbs_stats_rx: Option<Receiver<Option<(u64, usize, usize)>>>,
    thumbs_pause: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thumbs_stats_at: f64,
    /// Building the cache from Settings: (done, total) so far.
    thumbs_build: Option<Receiver<ThumbMsg>>,
    thumbs_wait: Option<std::path::PathBuf>,
    /// Settings > Library: counts per folder, being read, last read
    lib_stats: crate::library::Stats,
    lib_stats_rx: Option<Receiver<crate::library::Stats>>,
    lib_stats_at: f64,
    lib_stats_epoch: u64,
    /// the root the running scan is on
    scan_root_id: Option<i64>,
    /// set by a thread when the phone backup agent changed library.db
    ext_changed: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// the folder picker: (folder to move or None to add, picked)
    pick_rx: Option<Receiver<(Option<i64>, Option<PathBuf>)>>,
    dedupe_ask: Option<crate::library::DupPlan>,
    dedupe_rx: Option<Receiver<DedupeMsg>>,
    dedupe_root: Option<i64>,
    dedupe_prog: (usize, usize),
    /// A grid's selection waiting for Delete to be confirmed, then going.
    sel_delete: Option<Vec<tv_people::MediaRef>>,
    /// That selection goes to the Recycle Bin (from the Trash or the
    /// Locked Folder), not the Trash.
    sel_delete_hard: bool,
    /// Settings: 0 main, 1 Hidden People; the push between them.
    settings_page: u8,
    settings_push: Spring,
    /// Hidden People pushed over Privacy.
    settings_push2: Spring,
    /// Each settings page's body: how far it's scrolled, how tall it was
    /// last frame, and its fling speed after a finger lets go.
    settings_scroll: [(f32, f32, f32); 7],
    devices: devices_page::DevState,
    /// Settings › Hidden People: its covers (and the ones picked to unhide).
    hidden_covers: tv_people::covers::Covers,
    /// A person page opened from Hidden People: closing it goes back there.
    hidden_return: Option<u64>,
    /// The People tab's right-click menu, and where it opened.
    people_menu: crate::popmenu::PopMenu,
    people_menu_at: Pos2,
    /// Wheel / touchpad scrolling taken from the frame while a card is open
    /// over everything (nothing behind it scrolls): the card's to use.
    overlay_wheel: Vec2,
    /// Fingers on the screen now, and whether the pointer was sent away
    /// after the last one lifted (see `hover_gate`).
    fingers: Vec<u64>,
    pointer_gone: bool,
    /// People being brought back (their covers shrink away first), since when.
    unhiding: Vec<(i64, f64)>,
    /// A person page's "..." menu: the page, where it opened, when.
    person_menu: crate::popmenu::PopMenu,
    /// The person page's selection "..." menu, the page it's on and where.
    sel_menu: crate::popmenu::PopMenu,
    sel_menu_page: u64,
    sel_menu_at: Pos2,
    sel_menu_cursor: bool,
    /// Where the viewer's "..." menu opened by right-click (None: its button).
    menu_at: Option<Pos2>,
    /// A sidebar tab clicked, switched to at the start of the next frame.
    tab_next: Option<Tab>,
    /// Edits kept beside the files, edit mode, and its springs.
    edits: edit::Edits,
    edit: Option<edit::EditMode>,
    ed: edit::EditAnim,
    /// The players' own textures, registered with the painter (edited
    /// videos / GIFs are drawn from them, turned and cropped).
    vid_tex: Option<(eframe::glow::Texture, TextureId)>,
    live_tex: Option<(eframe::glow::Texture, TextureId)>,
    /// This frame's viewer canvas, the item's centre and its zoom over fit
    /// (for drawing edited videos / motion) and where the edited picture
    /// landed (edit mode's handles go on it).
    ed_view: (Rect, Pos2, f32),
    ed_last: Option<edit::Placed>,
    /// Which edit each edited thumbnail shows (its `thumb_key`): one made
    /// for an earlier edit isn't this one's shape.
    over_keys: HashMap<PathBuf, u64>,
    /// The info card's People being edited (minus badges), for this item.
    info_edit: Option<PathBuf>,
    /// An Escape press to play next frame (the open tab clicked again).
    esc_next: bool,
    /// The viewer's menu: open last frame, and whether opening it paused the video.
    menu_was_open: bool,
    menu_paused: bool,
    /// "Set Location" is up, and its own map (made the first time).
    placing: Option<place::Placing>,
    place_map: Option<Box<tv_map::MapView>>,
    /// Edits the health report has been read again after, and that reading.
    health_seen: u64,
    health_rx: Option<Receiver<tv_core::health::Report>>,
    /// Video frames being saved: file, its video, when asked, size last seen.
    frames_pending: Vec<(PathBuf, PathBuf, Instant, u64, i64, Option<std::sync::mpsc::Receiver<()>>, u64)>,
    /// The viewer video's sound as last seen (switching it is undoable).
    mute_seen: Option<(PathBuf, bool)>,
    /// Saved frames and the video each came from (they line up after it).
    frame_of: HashMap<PathBuf, PathBuf>,
    /// Cells new in the filmstrip, growing in since then.
    strip_new: HashMap<PathBuf, Instant>,
    picker: picker::Picker,
    /// The library item copied last, if it was just one (Paste People).
    copied: Option<tv_people::MediaRef>,
    lock: locked::Lock,
    person_menu_page: u64,
    person_menu_at: Pos2,
    /// A scan the folder watcher started (no toast, no progress shown).
    scan_quiet: bool,
    /// Library folders being watched for new files, and what they report.
    watched: HashMap<i64, (PathBuf, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
    watch_tx: Sender<crate::library::WatchMsg>,
    watch_rx: Receiver<crate::library::WatchMsg>,
    /// Drive epoch the watched folders were last matched against (0: redo).
    watch_epoch: u64,
    /// Drive epoch the viewer last checked its current file against.
    drive_epoch: u64,
    /// Changed folders per root, since when (a scan runs once it's quiet).
    #[allow(clippy::type_complexity)]
    watch_pending: HashMap<i64, (std::collections::HashSet<PathBuf>, bool, Instant)>,
    /// A multi-item delete on its way (off the UI thread), and its step.
    #[allow(clippy::type_complexity)]
    sel_del_rx: Option<(Receiver<(Vec<PathBuf>, Vec<tv_core::db::RowSnap>, usize, usize)>, u64)>,
    /// Ids shrinking away while a selection is deleted.
    sel_vanished: Vec<i64>,
    thumbs_prog: (usize, usize),
    /// The sidebar ring's last progress (kept while it fades out).
    work_frac: Option<f32>,
    /// Library's thumbnail cache trash was clicked: asking first.
    ask_thumbs_del: bool,
    /// a folder the trash on its Library row asks about: id, path, files, connected
    ask_remove_root: Option<(i64, String, usize, bool)>,
    /// What hidden folders held when pages and the viewer last followed.
    hidden_seen: std::sync::Arc<crate::library::Hidden>,
    /// the removal running: (folder name, result)
    remove_rx: Option<Receiver<(String, Result<usize, String>)>>,
    settings_anim: Spring,
    health: health::HealthUi,
    ai: ai::AiState,
    face_review: faces_ui::FaceReview,
    face_named_rx: Option<Receiver<()>>,
    /// Faces guessed as each person and not yet confirmed (the picker's
    /// Review Suggested shows only when there are some).
    sugg_left: HashMap<String, usize>,
    sugg_rx: Option<Receiver<(String, usize)>>,
    /// Review Duplicates looking (done, of how many files to read).
    dupes_rx: Option<Receiver<dupes::DupesMsg>>,
    dupes_prog: (usize, usize),
    dupes_stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Tells an update this window is working (see `at_work`).
    #[cfg(windows)]
    busy_mark: crate::update::BusyMark,
    /// The page pushed over Settings last (1 Hidden People, 2 Smart Features).
    settings_sub: u8,

    map_rx: Option<Receiver<ScanMsg>>,
    /// Viewer items whose file is not there (drive unplugged): stat once per
    /// item, shown from the thumbnail cache. Cleared when the drive comes or goes.
    missing: HashMap<PathBuf, bool>,
    /// Last re-check of the current item's file.

    /// Info sheet (swipe up): 0 closed .. 1 open, who drags it, its height
    /// as laid out last frame, recent moves for the release velocity.
    info: Spring,
    info_live: Option<Src>,
    info_h: f32,
    info_hist: Vec<(Instant, f32)>,
    info_loader: crate::info::InfoLoader,
    /// Details of the current item (None until read).
    info_asked: Option<PathBuf>,
    /// Small offline map in the sheet (made on first use).
    mini_map: Option<tv_map::MapView>,
    /// Video controls fade (0 while not drawn, so they always fade in).
    vid_ui: Spring,
    /// The "..." menu and the button it hangs from.
    menu: crate::popmenu::PopMenu,
    /// Videos repeat when they end (remembered in the data folder).
    looping: bool,
    /// Live Photos: still -> its motion half (from the library).
    motion: HashMap<PathBuf, PathBuf>,
    /// Which gallery list `motion` was built from.
    motion_src: usize,
    /// Plays a Live Photo's motion once over the still.
    live_player: Option<tv_video::VideoPlayer>,
    /// The still whose motion is playing.
    live_still: Option<PathBuf>,
    live_fade: f32,
    /// The Live Photo was stopped: fading back to the still.
    live_stopping: bool,
    /// A press held on the photo: plays a Live Photo, then lifts a copy to
    /// drag out of the app.
    hold: Option<Hold>,
    /// A grid cell held for a look (see `peek.rs`).
    peek: Option<peek::Peek>,
    /// The item whose look the current lift came out of.
    lift_from_look: Option<i64>,
    /// The look's dimmed backdrop (0..1), fading on its own once the look
    /// became a drag.
    peek_dim: f32,
    /// Cells lifted off a grid, flying into a stack under the pointer
    /// before the system drag takes them out of the app.
    grid_lift: Option<GridLift>,
    /// A video playing at 2x while space or a press is held on it.
    fast: Option<Fast>,
    /// Space went down on a video (a tap pauses / plays, a hold goes 2x).
    space_at: Option<Instant>,
    /// Touchpad / touch events of the gesture going on while a photo flies
    /// open (handed to the viewer when it lands or a pinch starts).
    hero_tp: Vec<TpEvent>,
    /// The current press already did something as a hold (no click on release).
    hold_used: bool,
    /// Last shown size of the current item (unrotated), for the lift.
    last_shown_sz: Option<Vec2>,
    hwnd: isize,
    /// Touch contacts egui has been told about (id -> device), to lift ones
    /// whose end Windows never delivered.
    raw_touches: HashMap<u64, (egui::TouchDeviceId, Pos2, Instant)>,
    /// A drag out of the app just ended inside the system drag loop, which
    /// swallowed the button release.
    release_after_drag: bool,
    menu_btn: Rect,
    /// Undo and redo.
    history: history::History,
    /// Swipes during the open animation drive the hero, not the grid.
    hero_live: Option<Src>,
    hero_wheel: Vec<Vec2>,
    hero_wheel_last: Option<Instant>,
    hero_hist: Vec<(Instant, f32)>,
    /// Video controls drawn last frame / this frame.
    controls_prev: bool,
    controls_now: bool,
    /// The video bar fading out after the strip moved off a video (how much
    /// shows, and the length it showed).
    bar_ghost: f32,
    bar_len: f64,
    bar_shown: f32,
    /// Messages from worker threads (copy) shown as toasts.
    note_tx: Sender<String>,
    note_rx: Receiver<String>,
    /// Mouse / one-finger drag in the viewer: movement so far, and whether
    /// its direction (page, close, info) has been decided.
    drag_acc: Vec2,
    drag_axis: bool,
    /// Sheets over the library or the viewer (person, month, places).
    pages: Vec<Page>,
    /// Last time library wheel input was held back (see `library`).
    wheel_block: f64,
    /// The current wheel / touchpad scroll began over a page, and when the
    /// last of it arrived.
    wheel_on_page: bool,
    wheel_seen: f64,
    /// A scroll that began on the map (not on its places sheet) is going on.
    map_wheel: bool,
    /// The touchpad gesture going on began with no page open (fingers
    /// landed after it went): it scrolls the tab at once.
    wheel_fresh: bool,
    page_seq: u64,
    /// The grid the viewer was opened from and closes back into.
    ret_grid: GridRef,
    /// Viewers waiting under a photo opened from one of their pages.
    outer: Vec<Outer>,
    /// Layout of the last info sheet that had its details (has map, people,
    /// rows height): the skeleton of the next keeps it, so nothing jumps.
    info_shape: (bool, usize, f32),
    /// Date and time last shown in the top bar, kept until the next item's
    /// details are read (no blank frame between two photos).
    shown_date: Option<(String, String)>,
    /// Video lengths for every grid.
    durations: Durations,
    facts: crate::facts::Facts,
    /// Touchpad moves turned into scrolling outside the viewer, with momentum.
    tp_scroll: tune::TpScroll,
    tp_last: Instant,
    /// Fingers landed and have not moved yet.
    tp_down: Option<Instant>,
    /// Details read for items, by path (swiping back is instant).
    info_cache: HashMap<PathBuf, crate::info::Info>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, open: Option<PathBuf>) -> Self {
        let ctx = &cc.egui_ctx;
        setup_fonts(ctx);
        ctx.options_mut(|o| {
            // Ctrl+Q toggles the sidebar instead of quitting; Ctrl+/- belong to the photo.
            o.quit_shortcuts.clear();
            o.zoom_with_keyboard = false;
        });
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = BG;
        visuals.window_fill = CHROME;
        visuals.window_corner_radius = 8.into();
        visuals.menu_corner_radius = 8.into();
        ctx.set_visuals(visuals);

        // opened from Explorer: the folder's files, with the thumbnail keys
        // the listing already gives (no file is opened to stat it)
        let mut listed_keys = HashMap::new();
        let (mode, files, idx) = match open {
            Some(p) => {
                let sibs = tv_core::files::siblings_meta(&p);
                for s in &sibs {
                    if let Some((size, mtime)) = s.meta {
                        listed_keys.insert(s.path.clone(), ThumbKey::for_listed(&s.path, size, mtime));
                    }
                }
                let files: Vec<PathBuf> = sibs.into_iter().map(|s| s.path).collect();
                let idx = files.iter().position(|f| *f == p).unwrap_or(0);
                (Mode::Viewer, files, idx)
            }
            None => (Mode::Library, Vec::new(), 0),
        };

        let data_dir = tv_core::db::default_dir();
        let edits_dir = data_dir.clone();
        let binds = std::rc::Rc::new(crate::shortcuts::Binds::load(&data_dir));
        let (trim_thumb_tx, trim_thumb_rx) = channel();
        let looping = std::fs::read_to_string(data_dir.join("loop")).map_or(true, |v| v.trim() != "0");
        let cache = ThumbCache::new(ctx, &data_dir)
            .or_else(|_| ThumbCache::new(ctx, &std::env::temp_dir().join("ZimaView")))
            .expect("thumbnail cache");
        cache.set_provider(Some(crate::loader::video_thumb_provider()));
        let (lib_tx, lib_rx) = channel();
        let (wtx, wrx) = channel();
        {
            let c = ctx.clone();
            crate::library::start_drive_monitor(move || c.request_repaint());
        }

        let info_db = data_dir.join("library.db");
        let (note_tx, note_rx) = channel();

        // Rotations are written one at a time, in order, off the UI thread.
        let (rot_tx, jobs) = channel::<(PathBuf, i32)>();
        let (done_tx, rot_rx) = channel();
        let c = ctx.clone();
        std::thread::spawn(move || {
            for (p, d) in jobs {
                let _one_writer = meta::FILE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
                let before = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
                let r = ops::rotate(&p, if d > 0 { Turn::Cw } else { Turn::Ccw }).map_err(|e| e.to_string());
                if r.is_ok() {
                    ops::bump_mtime(&p, before);
                }
                if done_tx.send((p, d, r)).is_err() {
                    return;
                }
                c.request_repaint();
            }
        });

        // libmpv (a large DLL) read in the background before the first video
        // or hover preview needs it: at once for a video opened from
        // Explorer, else after the first picture has had the disk to itself
        let first_video = matches!(mode, Mode::Viewer) && files.get(idx).is_some_and(|p| tv_video::is_video_path(p));
        let _ = std::thread::Builder::new().name("libmpv-preload".into()).spawn(move || {
            if !first_video {
                std::thread::sleep(Duration::from_millis(1500));
            }
            tv_video::preload();
        });
        let mut app = App {
            ctx: ctx.clone(),
            last_full: Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 820.0)),
            mode,
            tab: Tab::Gallery,
            ret_tab: Tab::Gallery,
            gallery: crate::gallery::Gallery::idle(&data_dir, CARD),
            search: search::Search::new(),
            map: tv_map::MapView::new(ctx, &tv_map::default_map_dir()),
            files,
            idx,
            loader: {
                crate::loader::set_video_overlays();
                Loader::new(ctx.clone())
            },
            cache,
            keys: listed_keys,
            people: PeopleView::idle(data_dir.clone()),
            source: Source::Folder,
            hero: None,
            place: crate::window::Keeper::new(crate::window::load(&data_dir)),
            data_dir,
            lib_rx,
            lib_tx,
            view: View::default(),
            disp_scale: Spring::with(1.0, tune::VIEWER_ZOOM, 0.0003),
            disp_pan: [Spring::with(0.0, tune::VIEWER_ZOOM, 0.05), Spring::with(0.0, tune::VIEWER_ZOOM, 0.05)],
            snap_view: true,
            last_canvas: Vec2::ZERO,
            rot: Spring::with(0.0, crate::anim::TURN, 0.0005),
            slide: Spring::with(0.0, tune::SWIPE, 0.25),
            slide_live: None,
            slide_vel: 0.0,
            slide_w: 1000.0,
            strip: Spring::with(idx as f32, tune::STRIP, 0.0005),
            strip_live: None,
            strip_vel: 0.0,
            strip_cells: Vec::new(),
            scrub_at: None,

            wheel_last: Instant::now(),
            wheel_frac_at: None,
            wheel_target: None,
            fullscreen: false,
            maximized: false,
            sidebar_open: true,
            sidebar: Spring::with(1.0, crate::anim::SETTLE, 0.001),
            titlebar: Spring::with(0.0, crate::anim::STANDARD, 0.002),
            tb_hot: false,
            bar_hot: false,
            last_ptr: None,
            wheel_hist: Vec::new(),
            tp: None,
            tp_events: Vec::new(),
            tp_target: None,
            tp_at: Pos2::ZERO,
            video: None,
            vid_err: None,
            vid_rot: None,
            meta: meta::Meta::new(),
            vid_path: None,
            live_controls: {
                let mut c = tv_video::Controls::default();
                c.keyboard = false;
                c.click_to_pause = false;
                c.hover_preview = false;
                c.scrim = false;
                c
            },
            trim_thumb_tx,
            trim_thumb_rx,
            edits_up: false,
            trim_hold: false,
            controls: {
                let mut c = tv_video::Controls::default();
                c.keyboard = false;
                c.click_to_pause = false;
                c.buttons = false;
                c
            },
            vid_chrome: 1.0,
            border_done: false,
            fs_applied: false,
            chrome_on: true,
            chrome: Spring::with(1.0, crate::anim::STANDARD, 0.002),
            pending_click: None,
            confirm: false,
            del_card: crate::confirm::Confirm::new("del_card"),
            sel_del_card: crate::confirm::Confirm::new("sel_del_card"),
            dedupe_card: crate::confirm::Confirm::new("dedupe_card"),
            edit_card: crate::confirm::Confirm::new("edit_card"),
            fade: Spring::with(1.0, crate::anim::SETTLE, 0.002),
            toast: None,
            toast_rect: Rect::NOTHING,
            rot_tx,
            rot_rx,
            pinch_out: Spring::with(1.0, tune::PINCH_BACK, 0.001),
            pinch_pan: [Spring::with(0.0, tune::PINCH_BACK, 0.05), Spring::with(0.0, tune::PINCH_BACK, 0.05)],
            b_hidden: false,
            strip_turns: HashMap::new(),
            last_nav: Instant::now(),
            pan_vel: Vec2::ZERO,
            tp_zoom_hist: Vec::new(),
            tp_zoom_vel: 0.0,
            tp_zoom_release: None,
            zoom_vel: 0.0,
            zoom_anchor: Pos2::ZERO,
            strip_coast: false,
            slide_base: None,
            slide_turn: Vec2::ZERO,
            pan_g: tune::Glide::default(),
            zoom_g: tune::Glide::default(),
            tp_zoom_g: tune::Glide::default(),
            pan_over: Vec2::ZERO,
            pan_over_src: None,
            band: [Spring::with(0.0, tune::PINCH_BACK, 0.05), Spring::with(0.0, tune::PINCH_BACK, 0.05)],
            zg: None,
            tp_acc: Vec2::ZERO,
            tp_scale_acc: 1.0,
            tp_started_zoomed: false,
            tp_pinched: false,
            tp_locked: false,
            strip_expand: Spring::with(1.0, crate::anim::STANDARD, 0.002),
            last_shown: None,
            swipe_live: None,
            swipe: false,
            swipe_dy: 0.0,
            touches: HashMap::new(),
            touch_last: None,
            touch_hist: Vec::new(),
            touch_anchor: None,
            hide_anchor: None,
            last_size: Vec2::ZERO,
            last_size_path: None,
            _db_keep: None,
            lib_started: false,
            reload_due: None,
            was_focused: false,
            keep_rx: None,
            del_rx: Vec::new(),
            writer: crate::writer::Writer::new(tv_core::db::default_dir().join("library.db"), ctx.clone()),
            after_write: HashMap::new(),
            locked_rx: None,
            trash_rx: None,
            binned_rx: None,
            startup: (None, false),
            scan_rx: None,
            scan_prog: (0, 0, 0),
            scan_carry: None,
            accent: crate::accent::FALLBACK,
            accent_pick: None,
            accent_read: -10.0,
            accent_focus: false,
            settings_open: false,
            binds,
            key_set: None,
            #[cfg(windows)]
            update_check: Default::default(),
            thumbs_stats: None,
            thumbs_stats_rx: None,
            thumbs_pause: Default::default(),
            thumbs_stats_at: -10.0,
            thumbs_build: None,
            thumbs_wait: None,
            lib_stats: Default::default(),
            lib_stats_rx: None,
            lib_stats_at: -10.0,
            lib_stats_epoch: 0,
            scan_root_id: None,
            ext_changed: None,
            pick_rx: None,
            dedupe_ask: None,
            dedupe_rx: None,
            dedupe_root: None,
            dedupe_prog: (0, 0),
            sel_delete: None,
            sel_delete_hard: false,
            settings_page: 0,
            settings_push: Spring::with(0.0, crate::anim::SETTLE, 0.001),
            settings_push2: Spring::with(0.0, crate::anim::SETTLE, 0.001),
            settings_scroll: [(0.0, 0.0, 0.0); 7],
            devices: devices_page::DevState::default(),
            hidden_covers: tv_people::covers::Covers::new("hidden-people"),
            hidden_return: None,
            people_menu: crate::popmenu::PopMenu::new("people-menu"),
            people_menu_at: Pos2::ZERO,
            overlay_wheel: Vec2::ZERO,
            fingers: Vec::new(),
            pointer_gone: false,
            unhiding: Vec::new(),
            person_menu: crate::popmenu::PopMenu::new("person-menu"),
            sel_menu: crate::popmenu::PopMenu::new("sel-menu"),
            sel_menu_page: 0,
            sel_menu_at: Pos2::ZERO,
            sel_menu_cursor: false,
            menu_at: None,
            tab_next: None,
            edits: edit::Edits::load(&edits_dir),
            edit: None,
            ed: edit::EditAnim::new(),
            vid_tex: None,
            live_tex: None,
            ed_view: (Rect::NOTHING, Pos2::ZERO, 1.0),
            ed_last: None,
            over_keys: HashMap::new(),
            info_edit: None,
            esc_next: false,
            menu_was_open: false,
            menu_paused: false,
            placing: None,
            place_map: None,
            health_seen: 0,
            health_rx: None,
            frames_pending: Vec::new(),
            mute_seen: None,
            frame_of: HashMap::new(),
            strip_new: HashMap::new(),
            lock: locked::Lock::new(),
            picker: picker::Picker::new(),
            copied: None,
            person_menu_page: 0,
            person_menu_at: Pos2::ZERO,
            scan_quiet: false,
            watched: HashMap::new(),
            watch_tx: wtx,
            watch_rx: wrx,
            watch_epoch: 0,
            drive_epoch: 0,
            watch_pending: HashMap::new(),
            sel_del_rx: None,
            sel_vanished: Vec::new(),
            thumbs_prog: (0, 0),
            work_frac: None,
            ask_thumbs_del: false,
            ask_remove_root: None,
            hidden_seen: Default::default(),
            remove_rx: None,
            settings_anim: Spring::with(0.0, crate::anim::POP, 0.002),
            health: health::HealthUi::new(),
            ai: ai::AiState::new(),
            face_review: faces_ui::FaceReview::new(),
            face_named_rx: None,
            sugg_left: HashMap::new(),
            sugg_rx: None,
            dupes_rx: None,
            dupes_prog: (0, 0),
            dupes_stop: Default::default(),
            #[cfg(windows)]
            busy_mark: Default::default(),
            settings_sub: 1,

            map_rx: None,
            missing: HashMap::new(),
            info: Spring::with(0.0, crate::anim::SETTLE, 0.001),
            info_live: None,
            info_h: 360.0,
            info_hist: Vec::new(),
            info_loader: crate::info::InfoLoader::new(info_db, ctx.clone()),
            info_asked: None,
            mini_map: {
                let mut m = tv_map::MapView::new(ctx, &tv_map::default_map_dir());
                m.show_heat = false;
                m.plain_pointer = true;
                Some(m)
            },
            vid_ui: Spring::with(0.0, crate::anim::STANDARD, 0.002),
            menu: crate::popmenu::PopMenu::new("viewer-menu"),
            looping,
            motion: HashMap::new(),
            motion_src: 0,
            live_player: None,
            live_still: None,
            live_fade: 0.0,
            live_stopping: false,
            hold: None,
            peek: None,
            lift_from_look: None,
            peek_dim: 0.0,
            grid_lift: None,
            fast: None,
            space_at: None,
            hero_tp: Vec::new(),
            hold_used: false,
            last_shown_sz: None,
            hwnd: 0,
            raw_touches: HashMap::new(),
            release_after_drag: false,
            menu_btn: Rect::NOTHING,
            history: history::History::new(),
            hero_live: None,
            hero_wheel: Vec::new(),
            hero_wheel_last: None,
            hero_hist: Vec::new(),
            controls_prev: false,
            controls_now: false,
            bar_ghost: 0.0,
            bar_len: 0.0,
            bar_shown: 0.0,
            note_tx,
            note_rx,
            drag_acc: Vec2::ZERO,
            drag_axis: false,
            pages: Vec::new(),
            wheel_block: -10.0,
            wheel_on_page: false,
            wheel_seen: -10.0,
            map_wheel: false,
            wheel_fresh: false,
            page_seq: 0,
            ret_grid: GridRef::Gallery,
            outer: Vec::new(),
            info_shape: (true, 0, 156.0),
            shown_date: None,
            durations: Durations::new(ctx, &tv_core::db::default_dir()),
            facts: crate::facts::Facts::new(ctx, &tv_core::db::default_dir()),
            tp_scroll: tune::TpScroll::default(),
            tp_last: Instant::now(),
            tp_down: None,
            info_cache: HashMap::new(),
        };
        // launched on its own: the library is what shows, so start it now
        if app.mode == Mode::Library {
            app.start_library();
        } else {
            app.read_binned_siblings();
        }
        app
    }

    /// Starts everything the library needs, once: library.db opened and
    /// upgraded off the window's thread (the gallery, people and map read
    /// it after that, see `pump_keep`), the one-off time-zone backfill, faces
    /// and folder watching. A file opened from Explorer skips all of it
    /// until the library is shown or something in the viewer needs it.
    fn start_library(&mut self) {
        if self.lib_started {
            return;
        }
        self.lib_started = true;
        frame_note("library started");
        let db_path = self.data_dir.join("library.db");
        if !db_path.exists() {
            // nothing indexed yet: the views show their empty states
            self.gallery.reload(&self.ctx);
            self.people.reload(&self.ctx);
            return;
        }
        let (keep_tx, keep_rx) = channel();
        self.keep_rx = Some(keep_rx);
        let (tx, c) = (self.lib_tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            // schema upgrades (new columns) before anything reads the library
            let _ = keep_tx.send(tv_core::db::open(&db_path).ok());
            c.request_repaint();
            let Ok(mut conn) = tv_core::db::open(&db_path) else { return };
            // a folder's change of location that was interrupted
            if db_path.parent().is_some_and(|d| tv_backup::finish_root_moves(d, &mut |_, _| {}).is_ok_and(|n| n > 0)) {
                let _ = tx.send(());
                c.request_repaint();
            }
            if let Ok(Some(r)) = tv_core::tz::migrate(&mut conn) {
                if r.updated > 0 || r.exif_backfilled > 0 {
                    let _ = tx.send(());
                    c.request_repaint();
                }
            }
            // places read from the files themselves (iPhone photos), once
            if tv_core::scan::migrate_gps(&mut conn).unwrap_or(false) {
                let _ = tx.send(());
                c.request_repaint();
            }
            // Trash entries for files no longer in the library
            let _ = tv_core::db::tidy_binned(&conn);
            // Takeout's Locked Folder, in exports indexed before it was read
            if tv_core::scan::index_locked_folders(&mut conn).unwrap_or(false) {
                let _ = tx.send(());
                c.request_repaint();
            }
        });
    }

    /// One line in data\startup.log per launch: how long until the first
    /// frame, and until the first picture (opened from Explorer) or the
    /// gallery (launched on its own) was showing.
    fn log_startup(&mut self) {
        if self.startup.1 {
            return;
        }
        let ms = crate::STARTED.get().map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
        let first = *self.startup.0.get_or_insert(ms);
        let (ready, what) = match self.mode {
            Mode::Viewer => {
                let cur = self.current().cloned();
                let video = cur.as_deref().is_some_and(tv_video::is_video_path);
                let ready = match &cur {
                    Some(_) if video => self.video.as_ref().is_some_and(|v| v.has_frame()),
                    Some(p) => matches!(self.loader.get(p), Some(Slot::Ready(..) | Slot::Failed(_) | Slot::Unsupported(_))),
                    None => true,
                };
                let ext = cur.as_deref().and_then(|p| p.extension()).map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
                (ready, format!("opened .{ext}: picture"))
            }
            Mode::Library => (!self.gallery.is_loading(), "library: gallery".to_string()),
        };
        // gave up waiting (a drive that's asleep, an error): not logged
        if ms > 60_000.0 {
            self.startup.1 = true;
            return;
        }
        if !ready {
            return;
        }
        self.startup.1 = true;
        use std::io::Write;
        let log = self.data_dir.join("startup.log");
        if std::fs::metadata(&log).is_ok_and(|m| m.len() > 64 << 10) {
            let _ = std::fs::remove_file(&log);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
            let _ = writeln!(f, "{}  first frame {first:.0} ms  {what} {ms:.0} ms", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
        }
    }

    /// Writes to library.db that finished: what shows them reads them again
    /// (or the error shows).
    fn pump_writes(&mut self) {
        for (job, r) in self.writer.finished() {
            let after = self.after_write.remove(&job);
            // (a write that failed takes its history step with it)
            let ok = r.is_ok();
            self.history.written(job, ok);
            if let Err(e) = r {
                if let Some(AfterWrite::BinPath { spot, step, .. }) = after {
                    self.history.drop_step(step);
                    self.toast(format!("Couldn't move to Trash: {e}"));
                    self.put_back(spot);
                    continue;
                }
                self.toast(match after {
                    Some(AfterWrite::Locked) => format!("Couldn't change the Locked Folder: {e}"),
                    Some(AfterWrite::Binned) => format!("Couldn't change the Trash: {e}"),
                    Some(AfterWrite::Hidden { on: true, .. }) => format!("Couldn't hide the folder: {e}"),
                    Some(AfterWrite::Hidden { on: false, .. }) => format!("Couldn't show the folder: {e}"),
                    _ => format!("Couldn't change people: {e}"),
                });
            }
            frame_note("library write finished");
            match after {
                Some(AfterWrite::People { paths }) => {
                    let _ = self.lib_tx.send(());
                    for p in paths {
                        if self.info_cache.contains_key(&p) {
                            self.info_loader.request(&p);
                        }
                    }
                }
                Some(AfterWrite::Locked) => {
                    let _ = self.lib_tx.send(());
                    let _ = self.map.load_library(&tv_map::default_db());
                }
                Some(AfterWrite::Binned) => {
                    let _ = self.lib_tx.send(());
                    let _ = self.map.load_library(&tv_map::default_db());
                    self.refresh_trash();
                    self.lib_stats_at = -10.0;
                }
                Some(AfterWrite::Hidden { root, on }) => {
                    if ok {
                        // (until the folders are counted again)
                        if let Some(ri) = self.lib_stats.roots.iter_mut().find(|r| r.id == root) {
                            ri.hidden = on;
                        }
                        let _ = self.lib_tx.send(());
                        let _ = self.map.load_library(&tv_map::default_db());
                    }
                    self.lib_stats_rx = None;
                    self.lib_stats_at = -10.0;
                }
                Some(AfterWrite::BinPath { spot, motion, id, step }) => {
                    let found = *id.lock().unwrap();
                    match found {
                        Some(id) => {
                            if self.lib_started {
                                let _ = self.lib_tx.send(());
                                let _ = self.map.load_library(&tv_map::default_db());
                            }
                            self.toast_filled(step, "Moved 1 item to Trash", Undo::Bin { ids: vec![id], items: Vec::new(), on: true, spot: Some(spot) });
                        }
                        // not in the library: there's no Trash for it
                        None => self.spawn_recycle(spot, motion, step),
                    }
                }
                None => {}
            }
        }
    }

    /// library.db is open and upgraded: the views read it now.
    fn pump_keep(&mut self) {
        let Some(conn) = self.keep_rx.as_ref().and_then(|rx| rx.try_recv().ok()) else { return };
        self.keep_rx = None;
        self._db_keep = conn;
        let ctx = self.ctx.clone();
        self.gallery.reload(&ctx);
        self.people.reload(&ctx);
        let _ = self.map.load_library(&tv_map::default_db());
    }

    /// Layout size of `p` before (and after) its pixels arrive: the decoded
    /// photo, the playing video, else the thumbnail's aspect scaled up.
    fn media_size(&mut self, p: &Path) -> Option<Vec2> {
        if let Some(Slot::Ready(_, s)) = self.loader.get(p) {
            return Some(Vec2::new(s[0] as f32, s[1] as f32));
        }
        let video = tv_video::is_video_path(p);
        if let (true, Some(vr)) = (video && self.current().map(|c| c.as_path()) == Some(p), self.vid_rot.as_ref()) {
            // turning: the size it had before, the spin angle does the rest
            return Some(vr.size);
        }
        if video && self.vid_path.as_deref() == Some(p) {
            if let Some([w, h]) = self.video.as_ref().and_then(|v| v.state().video_size) {
                return Some(Vec2::new(w as f32, h as f32));
            }
        }
        // before decode: the thumbnail's aspect. Everything is fitted to the window,
        // so the absolute size doesn't matter and nothing waits on the file.
        self.thumb(p).map(|(_, s, _)| s * 64.0)
    }

    /// Thumbnail key for a file in the current list; stats it once.
    fn key_of(&mut self, p: &Path) -> Option<ThumbKey> {
        if let Some(k) = self.keys.get(p) {
            return Some(k.clone());
        }
        let k = ThumbKey::for_file(p)?;
        self.keys.insert(p.to_path_buf(), k.clone());
        Some(k)
    }

    /// Thumbnail texture for `p`, requesting it if missing.
    fn thumb(&mut self, p: &Path) -> Option<(TextureId, Vec2, f32)> {
        let k = self.key_of(p)?;
        match self.cache.get(&k) {
            Thumb::Ready { id, size, alpha } => Some((id, size, alpha)),
            _ => None,
        }
    }

    /// The file's own thumbnail, never the edited one standing in for it
    /// (for drawing through the edit, which would turn and crop it twice).
    fn thumb_raw(&mut self, p: &Path) -> Option<(TextureId, Vec2, f32)> {
        let k = self.key_of(p)?;
        match self.cache.get_raw(&k) {
            Thumb::Ready { id, size, alpha } => Some((id, size, alpha)),
            _ => None,
        }
    }

    /// A file was rotated or deleted: new thumbnail key, refresh library.db
    /// (thumbnails there are keyed on size/mtime), then reload People.
    fn file_changed(&mut self, p: &Path) {
        self.info_cache.remove(p);
        self.info_asked = None;
        // an edited item's own thumbnail is made again from the new file
        let e = self.edits.get(p);
        if edit::thumb_key(p, &e).is_some() {
            self.edit_shown(p, &e, true);
        }
        if let Some(k) = self.keys.remove(p) {
            self.cache.forget(&k);
        }
        if let Source::People { idents, .. } = &self.source {
            if let Some(i) = self.files.iter().position(|f| f == p) {
                if let Some(k) = library_key(&idents[i], p) {
                    self.keys.insert(p.to_path_buf(), k);
                }
            }
        }
        let db = self.data_dir.join("library.db");
        if !db.exists() {
            return;
        }
        let (path, tx, ctx) = (p.to_path_buf(), self.lib_tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            if let Ok(c) = tv_core::db::open(&db) {
                if let Ok(true) = tv_core::db::sync_file(&c, &path) {
                    let _ = tx.send(());
                    ctx.request_repaint();
                }
            }
        });
    }

    /// `new` was made from `src` (a saved frame, a duplicate): the library
    /// dates it with `src` (plus `offset` s) and keeps it as its own item.
    pub(super) fn mark_derived(&self, new: &Path, src: &Path, offset: i64) {
        let db = self.data_dir.join("library.db");
        if !db.exists() {
            return;
        }
        let (new, src, tx, ctx) = (new.to_path_buf(), src.to_path_buf(), self.lib_tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            if let Ok(c) = tv_core::db::open(&db) {
                if tv_core::db::add_derived(&c, &new, &src, offset).is_ok() {
                    let _ = tx.send(());
                    ctx.request_repaint();
                }
            }
        });
    }

    // ---------------------------------------------------------------- opening, closing and moving through the viewer

    /// Open item `index` of the whole library (Gallery order) in the viewer.
    fn open_library_item(&mut self, index: usize, from_rect: Rect, back: Tab) {
        let list = self.gallery.grid.items().clone();
        let Some(media) = list.get(index).cloned() else { return };
        let thumb = self.cache.texture(&media.thumb);
        let from_uv = thumb
            .as_ref()
            .map(|(_, s)| tv_thumbs::cover_uv(*s, from_rect.size(), 0.4))
            .unwrap_or_else(full_uv);
        self.ret_tab = back;
        self.ret_grid = GridRef::Gallery;
        self.open_from_people(OpenRequest { media, list, index, from_rect, from_uv, thumb });
    }

    fn open_from_people(&mut self, r: OpenRequest) {
        self.files = r.list.iter().map(|m| m.path.clone()).collect();
        self.missing.clear();
        self.keys = r.list.iter().map(|m| (m.path.clone(), m.thumb.clone())).collect();
        self.source = Source::People {
            ids: r.list.iter().map(|m| m.id).collect(),
            idents: r.list.iter().map(|m| m.ident.clone()).collect(),
        };
        self.idx = r.index.min(self.files.len().saturating_sub(1));
        self.vid_rot = None;
        self.view = View::default();
        self.snap_view = true;
        self.slide.set(0.0);
        self.strip.set(self.idx as f32);
        self.strip_live = None;
        self.slide_live = None;
        let turns = self.current().map(|p| self.loader.turns(p)).unwrap_or(0);
        self.rot.set(turns as f32 * FRAC_PI_2);
        self.chrome_on = true;
        self.b_hidden = false;
        // the bar and video controls fade in once it has flown open
        self.chrome.set(0.0);
        self.vid_ui.set(0.0);
        self.info.set(0.0);
        self.info_live = None;
        self.menu.open = false;
        self.pinch_out.set(1.0);
        self.pinch_pan[0].set(0.0);
        self.pinch_pan[1].set(0.0);
        self.mode = Mode::Viewer;
        self.fade.set(1.0);
        // a GIF playing in its cell (looping there, or hovered / held) keeps
        // playing: the viewer takes its player, the flight draws it, and
        // nothing reloads (the viewer plays a GIF only when it isn't already)
        if crate::grid::is_gif(&r.media.path) && self.current() == Some(&r.media.path) {
            let e = self.edits.get(&r.media.path);
            if !e.shapes() && e.trim.is_none() {
                if let Some(mut p) = crate::grid::take_motion_player(r.media.id) {
                    p.set_muted(true);
                    p.set_loop(true);
                    if let Some(old) = self.live_player.replace(p) {
                        crate::grid::give_preview_player(old);
                    }
                    self.live_still = Some(r.media.path.clone());
                    self.live_fade = 1.0;
                    self.live_stopping = false;
                }
            }
        }
        let mut t = Spring::with(0.0, crate::anim::SHEET, 0.001);
        t.target = 1.0;
        self.hero = Some(Hero { from_rect: r.from_rect, from_uv: r.from_uv, t, closing: false, thumb: r.thumb, to_rect: None, bg: 1.0, fade: false, vid: crate::grid::preview_shown() });
    }

    /// The viewer shows a player's frame for the current item (not its
    /// thumbnail): a video, or a Live Photo's motion or a GIF playing. Not
    /// for an edited one (its frame isn't drawn as the edit shows it here).
    fn frame_showing(&self) -> bool {
        let Some(p) = self.current() else { return false };
        if self.edits.get(p).shapes() {
            return false;
        }
        let video = self.vid_path.as_ref() == Some(p) && self.video.as_ref().is_some_and(|v| v.has_frame());
        let live = self.live_still.as_ref() == Some(p) && self.live_fade > 0.5 && !self.live_stopping && self.live_player.as_ref().is_some_and(|v| v.has_frame());
        video || live
    }

    /// Leave the viewer: shrink back into the People or Gallery grid, or go to Gallery.
    fn close_viewer(&mut self) {
        self.confirm = false;
        if self.hero.is_some() {
            return;
        }
        self.menu.open = false;
        self.info_live = None;
        self.info.set(0.0);
        // a pinch-out close carries on from where the fingers left the photo,
        // with the backdrop as faded as it already was
        let pinched = self.pinch_out.value < 0.999 || self.pinch_pan[1].value.abs() > 0.5;
        let (to_rect, bg) = if pinched { (self.last_shown, self.escape_bg()) } else { (None, 1.0) };
        // an edited item shrinks from exactly where its edited picture sits
        // (turned, cropped), never from the original's shape
        // (when it flies as that shape: its edited thumbnail is made, or the
        // edit only turns or flips it)
        let edited_at = self.current().cloned().filter(|p| {
            let e = self.edits.get(p);
            let made = self.key_of(p).is_some_and(|k| self.cache.overridden(&k)) && self.over_keys.get(p).copied() == edit::thumb_key(p, &e);
            self.edit_shows(p) && (made || (e.crop == [0.0, 0.0, 1.0, 1.0] && e.angle.abs() < 1e-4))
        }).and(self.ed_last.as_ref().map(|a| a.crop));
        let to_rect = if pinched { to_rect } else { edited_at.filter(|r| r.is_positive()) };
        self.swipe = false;
        self.swipe_live = None;
        self.pinch_out.set(1.0);
        self.pinch_pan[0].set(0.0);
        self.pinch_pan[1].set(0.0);
        match &self.source {
            Source::People { .. } if !self.files.is_empty() => {
                // back into the grid it came from: the gallery or a page's
                let g = self.ret_grid;
                let i = self.ret_index();
                let alive = self.grid_mut(g).map(|grid| grid.reveal(i)).is_some();
                let cell = self.grid_rect(g, i);
                let from = cell.unwrap_or_else(|| Rect::from_center_size(self.last_full.center(), Vec2::splat(80.0)));
                let mut t = Spring::with(1.0, crate::anim::SETTLE, 0.001);
                t.target = 0.0;
                let thumb = self.current().cloned().and_then(|p| self.key_of(&p)).and_then(|k| self.cache.texture_raw(&k));
                // a frame on screen (playing or not) shrinks away as itself first
                let vid = if self.frame_showing() { 1.0 } else { 0.0 };
                if let Some(v) = self.video.as_mut() {
                    v.pause();
                }
                if let Some(v) = self.live_player.as_mut() {
                    v.pause();
                }
                self.hero = Some(Hero { from_rect: from, from_uv: full_uv(), t, closing: true, thumb, to_rect, bg, fade: !alive, vid });
                self.tab = self.ret_tab;
            }
            _ => {
                self.tab = Tab::Gallery;
                self.set_mode(Mode::Library);
            }
        }
    }

    /// Leave the viewer for the Map tab, flown to this place, with the
    /// photos around it picked (their sheet opens).
    fn open_in_map(&mut self, lat: f64, lon: f64) {
        self.info.set(0.0);
        self.info_live = None;
        self.menu.open = false;
        self.stop_video();
        self.close_places_page();
        self.map.focus_and_pick(lon, lat, 16.0);
        self.tab = Tab::Map;
        self.set_mode(Mode::Library);
    }

    /// This person's page, sliding up over the viewer.
    fn open_person(&mut self, id: i64, from: tv_people::CardRects) {
        self.menu.open = false;
        if let Some(p) = self.video.as_mut() {
            p.pause();
        }
        self.open_person_page(id, Some(from), true);
    }

    /// Top of the viewer, fading with the filmstrip: back at the left, the
    /// date and time in the middle, "..." and delete at the right.
    fn top_bar(&mut self, ui: &mut egui::Ui, canvas: Rect) {
        let a = self.chrome.value.clamp(0.0, 1.0);
        if a <= 0.01 {
            return;
        }
        let live = a > 0.5 && !self.confirm;
        let top = canvas.top() + self.titlebar.value.clamp(0.0, 1.0) * TITLE_H;
        let p = ui.painter_at(canvas);
        // soft scrim so it reads on bright photos
        let mut m = Mesh::default();
        let dark = Color32::from_black_alpha((110.0 * a) as u8);
        m.colored_vertex(Pos2::new(canvas.left(), canvas.top()), dark);
        m.colored_vertex(Pos2::new(canvas.right(), canvas.top()), dark);
        m.colored_vertex(Pos2::new(canvas.left(), top + 96.0), Color32::TRANSPARENT);
        m.colored_vertex(Pos2::new(canvas.right(), top + 96.0), Color32::TRANSPARENT);
        m.add_triangle(0, 1, 2);
        m.add_triangle(1, 3, 2);
        p.add(Shape::mesh(m));

        let y = top + 30.0;
        let back = Rect::from_center_size(Pos2::new(canvas.left() + 32.0, y), Vec2::splat(40.0));
        let del = Rect::from_center_size(Pos2::new(canvas.right() - 32.0, y), Vec2::splat(40.0));
        let rot = Rect::from_center_size(Pos2::new(canvas.right() - 78.0, y), Vec2::splat(40.0));
        let more = Rect::from_center_size(Pos2::new(canvas.right() - 124.0, y), Vec2::splat(40.0));
        let mut clicked = None;
        // opened straight from Explorer: back goes to the gallery, and says so
        let back_glyph = if matches!(self.source, Source::Folder) && self.outer.is_empty() { I_GALLERY } else { I_BACK };
        let btns = vec![(back, back_glyph, "Back"), (more, I_MORE, "More"), (del, I_DELETE, "Delete"), (rot, "\u{E70F}", "Edit")];
        for (i, (r, glyph, tip)) in btns.into_iter().enumerate() {
            let resp = if live { Some(ui.interact(r, egui::Id::unique(("topbtn", i)), Sense::click())) } else { None };
            // no hover look: only while pressed (and the open menu's button)
            let hot = resp.as_ref().is_some_and(|r| r.is_pointer_button_down_on()) || (i == 1 && self.menu.open);
            if hot {
                p.circle_filled(r.center(), 19.0, Color32::from_white_alpha((34.0 * a) as u8));
            }
            // a faint shadow keeps white glyphs readable on white
            p.text(r.center() + Vec2::new(0.0, 1.0), Align2::CENTER_CENTER, glyph, icon_font(16.0), Color32::from_black_alpha((120.0 * a) as u8));
            // delete in red, as in selection mode
            let ink = if i == 2 { crate::theme::DANGER_TEXT } else { Color32::from_gray(240) };
            p.text(r.center(), Align2::CENTER_CENTER, glyph, icon_font(16.0), ink.gamma_multiply(a));
            if let Some(resp) = resp {
                if resp.clicked() {
                    clicked = Some(i);
                }
                crate::tip::tip(ui, &resp, tip);
            }
        }
        self.menu_btn = more;

        let cur = self.current().cloned();
        let read = cur.as_ref().and_then(|c| self.info_cache.get(c));
        if let Some(local) = read.and_then(|i| i.local) {
            self.shown_date = Some((crate::info::date_text(local, crate::info::this_year()), crate::info::time_text(local)));
        } else if read.is_some() {
            self.shown_date = None; // read: it has no date
        }
        // until the next item's details are read the last date stays (no blank frame)
        if let Some((date, time)) = &self.shown_date {
            let cx = canvas.center().x;
            for (off, col) in [(1.0, Color32::from_black_alpha((110.0 * a) as u8)), (0.0, Color32::from_gray(245).gamma_multiply(a))] {
                p.text(Pos2::new(cx, y - 9.0 + off), Align2::CENTER_CENTER, date, FontId::new(crate::theme::TEXT_SUBTITLE, FontFamily::Name("bold".into())), col);
            }
            p.text(Pos2::new(cx, y + 11.0), Align2::CENTER_CENTER, time, FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(200).gamma_multiply(a));
        }
        match clicked {
            Some(0) => self.close_viewer(),
            Some(1) => {
                self.menu.open = !self.menu.open;
                self.menu_at = None;
            }
            Some(2) => self.run(Action::Delete),
            Some(3) => self.enter_edit(),
            _ => {}
        }
    }

    /// The "..." menu under its button (also how videos get rotate etc.).
    fn draw_menu(&mut self, ui: &mut egui::Ui, canvas: Rect) {
        self.saved_frames(ui.ctx());
        self.watch_mute();
        // the menu pauses a playing video; closing it plays on
        let open = self.menu.open;
        if open != self.menu_was_open {
            self.menu_was_open = open;
            if let Some(v) = self.video.as_mut() {
                let st = v.state();
                if open && st.loaded && !st.paused && !st.eof {
                    v.pause();
                    self.menu_paused = true;
                } else if !open && std::mem::take(&mut self.menu_paused) {
                    v.play();
                }
            }
        }
        if !self.menu.visible() {
            return;
        }
        let video = self.current().is_some_and(|c| tv_video::is_video_path(c)).then_some(self.looping);
        let item = self.viewer_item();
        let locked = item.as_ref().is_some_and(|x| x.1);
        let binds = self.binds.clone();
        let (acts, rows) = menu::rows(menu::For { viewer: true, binds: Some(&binds), video, locked, paste: self.paste_from(), ..Default::default() }.of(item.iter().map(|x| &x.0)));
        // under its button, or at the cursor (right-click on the photo)
        let anchor = self.menu_at.unwrap_or(Pos2::new(self.menu_btn.right(), self.menu_btn.bottom() + 6.0));
        let accent = self.accent;
        let picked = self.menu.show(ui, canvas, anchor, self.menu_at.is_none(), menu::WIDTH, &rows, accent);
        // right-clicked elsewhere while open: closed, and open again there
        if let Some(p) = self.menu.take_reopen() {
            self.menu_at = Some(p);
            self.menu.open = true;
            self.menu_was_open = true;
        }
        if let Some(a) = picked.and_then(|i| acts.get(i).copied().flatten()) {
            if a == menu::MenuAct::Loop {
                // a switch: the menu stays
                self.menu.open = true;
            }
            self.viewer_menu_act(a);
        }
    }

    /// A row of the viewer's menu picked.
    fn viewer_menu_act(&mut self, a: menu::MenuAct) {
        use menu::MenuAct as M;
        let act = match a {
            M::Copy => Action::Copy,
            M::Duplicate => Action::Duplicate,
            M::Lock | M::Unlock => Action::Lock,
            M::Delete => Action::Delete,
            M::SaveFrame => Action::SaveFrame,
            M::Loop => Action::Loop,
            M::AddPeople => Action::AddPeople,
            M::EditDate | M::EditPlace | M::PastePeople => {
                self.menu.open = false;
                let Some((m, _)) = self.viewer_item() else {
                    self.toast("This item isn't in the library");
                    return;
                };
                match a {
                    M::EditDate => self.date_flyout(vec![m]),
                    M::PastePeople => self.paste_people(vec![m]),
                    _ => self.ask_place(vec![m]),
                }
                return;
            }
            // (selection menus only)
            M::UseAsCover | M::NotThisPerson | M::MoveToSomeoneElse | M::Restore | M::Recycle => return,
        };
        self.run(act);
    }

    /// The library item open in the viewer, and whether it is locked.
    pub(super) fn viewer_item(&self) -> Option<(tv_people::MediaRef, bool)> {
        let path = self.current()?;
        let locked = self.pages.iter().filter(|p| matches!(p.kind, pages::PageKind::Locked)).find_map(|p| p.base.iter().find(|m| &m.path == path));
        if let Some(m) = locked {
            return Some((m.clone(), true));
        }
        let listed = || self.pages.iter().find_map(|p| p.base.iter().find(|m| &m.path == path));
        self.gallery.items.iter().find(|m| &m.path == path).or_else(listed).map(|m| (m.clone(), false))
    }

    /// Backdrop opacity behind the photo while it is being pinched or swiped
    /// away (1 = black, lower = the grid shows through).
    fn escape_bg(&self) -> f32 {
        if self.swipe {
            let h = self.last_full.height().max(1.0);
            1.0 - 0.75 * (self.pinch_pan[1].value / (0.3 * h)).clamp(0.0, 1.0)
        } else if self.tp_started_zoomed {
            1.0
        } else {
            pinch_backdrop(self.pinch_out.value)
        }
    }

    /// Swipe-down-to-close: the first 20% of the window height moves the photo
    /// and shrinks it to 85%, further only moves it.
    fn swipe_move(&mut self, d: Vec2) {
        let h = self.last_full.height().max(1.0);
        self.swipe_dy = (self.swipe_dy + d.y).max(0.0);
        if !self.can_escape() {
            // nowhere to go back to: it only gives a little and springs back
            let dy = rubber(Vec2::new(0.0, self.swipe_dy * 0.5)).y;
            self.pinch_out.set(1.0 - 0.03 * (dy / (0.2 * h)).min(1.0));
            self.pinch_pan[0].set(self.pinch_pan[0].value + d.x * 0.3);
            self.pinch_pan[1].set(dy);
            return;
        }
        let k = (self.swipe_dy / (0.2 * h)).min(1.0);
        self.pinch_out.set(1.0 - 0.15 * k);
        self.pinch_pan[0].set(self.pinch_pan[0].value + d.x);
        self.pinch_pan[1].set(self.swipe_dy);
    }

    /// Opened from Explorer (double-click): no gesture or Esc goes back to
    /// the gallery, only the button at the top left.
    fn can_escape(&self) -> bool {
        !(matches!(self.source, Source::Folder) && self.outer.is_empty())
    }

    /// Let go of a swipe down: past 20% closes, otherwise it springs back.
    fn release_swipe(&mut self) {
        if self.swipe_live.take().is_none() {
            return;
        }
        if self.swipe_dy >= 0.2 * self.last_full.height() && self.can_escape() {
            self.close_viewer();
        } else {
            self.pinch_out.target = 1.0;
            for s in &mut self.pinch_pan {
                s.target = 0.0;
            }
        }
        self.swipe_dy = 0.0;
    }

    /// Shared-element transition between a grid cell and the fitted photo.
    fn draw_hero(&mut self, ui: &mut egui::Ui, full: Rect) {
        let Some(path) = self.current().cloned() else { return };
        let main = match self.loader.get(&path) {
            Some(Slot::Ready(t, s)) => Some((t.id(), Vec2::new(s[0] as f32, s[1] as f32))),
            _ => None,
        };
        let key = self.key_of(&path);
        let cached = key.as_ref().and_then(|k| self.cache.texture(k)).map(|(h, s)| (h.id(), s));
        // its own thumbnail (to turn by hand; the edited one is turned already)
        let raw = key.as_ref().and_then(|k| self.cache.texture_raw(k)).map(|(h, s)| (h.id(), s));
        // an edited item flies as its edited thumbnail (turned, cropped as the
        // viewer shows it); else the picture turned by what's turned on
        // screen but not in its pixels (quarter turns, clockwise)
        let e = self.edits.get(&path);
        // (only one made for this very edit: a turn just pressed isn't in it yet)
        // (a trimmed start too: it flies as its trim's first frame, the one the player lands on)
        let over = (e.shapes() || e.trim.is_some()) && key.as_ref().is_some_and(|k| self.cache.overridden(k)) && self.over_keys.get(&path).copied() == edit::thumb_key(&path, &e);
        let edit_q = if e.shapes() && !over { e.quarter as i32 } else { 0 };
        // (mirrored after the turn, as the viewer draws it)
        let mirror = e.flip && !over;
        let main_q = self.loader.turns(&path) + edit_q;
        // its file being turned (from a grid): the grid still shows the old
        // thumbnail turned, until the new one is made
        let at = self.ret_index();
        let old = match self.ret_grid {
            GridRef::Gallery => self.gallery.grid.old_turn(at),
            GridRef::Page(i) => self.pages.get(i).and_then(|p| p.grid.old_turn(at)),
        };
        let old_tex = old.as_ref().and_then(|(k, q)| self.cache.texture_raw(k).map(|(h, s)| (h.id(), s, *q)));
        let grid_q = old.as_ref().map_or(0, |o| o.1);
        // a video sits where the player puts it (upright), turned as its edit
        // turns it (the player's size doesn't know about the edit)
        let video = tv_video::is_video_path(&path);
        let layout = if over || !video { None } else { self.media_size(&path).map(|s| if edit_q % 2 != 0 { Vec2::new(s.y, s.x) } else { s }) };
        let cell = self.grid_rect(self.ret_grid, at);
        // a snap whose text and stickers are hidden flies with them, as its
        // thumbnail has them, and without them on top: that one fades in
        // towards the viewer and out towards the grid
        // (not when it only fades away, with no cell to land in)
        let bare = self.loader.bare(&path).filter(|_| !self.hero.as_ref().is_some_and(|h| h.fade));
        let main = if bare.is_some() && !video { self.loader.other(&path).zip(main).map(|(t, m)| (t, m.1)) } else { main };
        let veil = self.loader.veil(&path);
        let Some(h) = self.hero.as_mut() else { return };
        let (tex, q) = match (over, main, cached, old_tex) {
            (true, _, Some(c), _) => (Some(c), 0),
            (false, Some(m), _, _) => (Some(m), main_q),
            (false, None, _, Some((id, s, q))) => (Some((id, s)), q + edit_q),
            (false, None, _, None) if raw.is_some() => (raw, edit_q),
            _ => (h.thumb.as_ref().map(|(t, s)| (t.id(), *s)), grid_q + edit_q),
        };
        let q = q.rem_euclid(4);
        let turn = |v: Vec2| if q % 2 == 1 { Vec2::new(v.y, v.x) } else { v };
        let t = h.t.value;
        let a = t.clamp(0.0, 1.0);
        ui.painter().rect_filled(full, 0.0, BG.gamma_multiply(a * h.bg));
        let Some((id, size)) = tex else { return };
        if h.closing {
            if let (Some(r), false) = (cell, h.fade) {
                h.from_rect = r;
            }
            h.from_uv = if h.fade { full_uv() } else { tv_thumbs::cover_uv(turn(size), h.from_rect.size(), 0.4) };
        }
        // grow to where the real photo/video will sit: the picture as turned
        let lsize = layout.unwrap_or_else(|| turn(size));
        let fitted = h.to_rect.unwrap_or_else(|| Rect::from_center_size(full.center(), lsize * fit_media(&path, lsize, 0.0, full.size())));
        if h.fade {
            h.from_rect = Rect::from_center_size(fitted.center(), fitted.size() * 0.85);
        }
        let r = lerp_rect(h.from_rect, fitted, t);
        let uv = lerp_rect(h.from_uv, full_uv(), a);
        let radius = (6.0 * (1.0 - a)) as u8;
        let mut tint = if h.fade { Color32::WHITE.gamma_multiply(a) } else { Color32::WHITE };
        // the frame that was showing, under the thumbnail: opening, the hover
        // preview's fades into the first frame as it grows; closing, the
        // viewer's fades into the thumbnail as it shrinks
        // (a hidden snap's text and stickers are quicker: half the way)
        let quick = if h.closing { (2.0 * a - 1.0).max(0.0) } else { (2.0 * a).min(1.0) };
        let k = h.vid * if h.closing && bare.is_some() { quick } else if h.closing { a } else { 1.0 - a };
        // opened out of a GIF that keeps playing (the viewer holds its player):
        // it fills the flight at full strength, the thumbnail never over it
        let took = !h.closing && q == 0 && !mirror && self.live_still.as_ref() == Some(&path) && crate::grid::is_gif(&path) && self.live_player.as_ref().is_some_and(|v| v.has_frame());
        if took {
            if let Some(v) = self.live_player.as_mut() {
                crate::grid::paint_rounded(ui.painter(), v, r, radius);
            }
            tint = Color32::TRANSPARENT;
            ui.ctx().request_repaint();
        } else if k > 0.004 {
            let pc = ui.painter().with_clip_rect(r);
            if !h.closing {
                crate::grid::preview_paint_into(ui.ctx(), &pc, r, radius);
            } else if q == 0 && !mirror {
                // the whole frame, of which the cell shows the uv part
                let (fw, fh) = (r.width() / uv.width().max(1e-6), r.height() / uv.height().max(1e-6));
                let whole = Rect::from_min_size(Pos2::new(r.min.x - uv.min.x * fw, r.min.y - uv.min.y * fh), Vec2::new(fw, fh));
                let player = if self.vid_path.as_ref() == Some(&path) { self.video.as_mut() } else { self.live_player.as_mut() };
                if let Some(v) = player {
                    v.paint(&pc, whole);
                }
            }
            tint = tint.gamma_multiply(1.0 - k);
            ui.ctx().request_repaint();
        } else if !h.closing {
            h.vid = 0.0;
        }
        let put = |id: TextureId, tint: Color32| {
            if q == 0 && !mirror {
                ui.painter().add(Shape::Rect(RectShape::filled(r, radius, tint).with_texture(id, uv)));
            } else {
                // the picture as it lies in the texture, turned into place: the
                // shown part (uv, as seen) mapped back into the texture
                let back = |p: Pos2| match q {
                    1 => Pos2::new(p.y, 1.0 - p.x),
                    2 => Pos2::new(1.0 - p.x, 1.0 - p.y),
                    _ => Pos2::new(1.0 - p.y, p.x),
                };
                let tuv = Rect::from_two_pos(back(uv.min), back(uv.max));
                let mut mesh = egui::Mesh::with_texture(id);
                mesh.add_rect_with_uv(Rect::from_center_size(r.center(), turn(r.size())), tuv, tint);
                mesh.rotate(egui::emath::Rot2::from_angle(q as f32 * FRAC_PI_2), r.center());
                if mirror {
                    for v in &mut mesh.vertices {
                        v.pos.x = 2.0 * r.center().x - v.pos.x;
                    }
                }
                ui.painter().add(Shape::mesh(mesh));
            }
        };
        put(id, tint);
        // (closing with the player's own frame underneath: that is without them already)
        if let Some((b, bs)) = bare.filter(|_| !(h.closing && k > 0.004)) {
            let on = quick * (1.0 - veil.map_or(0.0, |v| v.1));
            let tint = Color32::WHITE.gamma_multiply(on);
            if over {
                // the edited thumbnail is turned and cropped already, this isn't
                let l = edit::Look { turn: e.quarter as f32 * FRAC_PI_2, flip: if e.flip { -1.0 } else { 1.0 }, angle: e.angle.to_radians(), crop: e.crop };
                let whole = Vec2::new(r.width() / uv.width().max(1e-6), r.height() / uv.height().max(1e-6));
                let whole = Rect::from_min_size(r.min - uv.min.to_vec2() * whole, whole);
                edit::paint_placed(&ui.painter().with_clip_rect(r), b, &edit::place(bs, &l, whole, whole.center(), 1.0, 0.0), edit::UV_FULL, tint);
            } else {
                put(b, tint);
            }
        } else if let Some((t, x)) = veil.filter(|_| !over) {
            put(t, tint.gamma_multiply(x));
        }
    }

    /// What a photo opened from a grid grows out of / shrinks back into:
    /// the library, or the pages of the viewer it was opened over.
    fn draw_behind(&mut self, ui: &mut egui::Ui, full: Rect) {
        if self.outer.is_empty() {
            self.library(ui, full);
        } else {
            ui.painter().rect_filled(full, 0.0, BG);
            self.draw_parked_pages(ui, full);
        }
    }

    /// The photo opened from a page over the viewer has closed: back to that
    /// viewer, its info sheet open as it was, the pages on top again.
    fn restore_outer(&mut self) {
        let Some(o) = self.outer.pop() else { return };
        let lvl = self.outer.len() + 1;
        for p in self.pages.iter_mut().filter(|p| p.parked == lvl) {
            p.parked = 0;
        }
        self.files = o.files;
        self.idx = o.idx.min(self.files.len().saturating_sub(1));
        self.keys = o.keys;
        self.source = o.source;
        self.ret_grid = o.ret_grid;
        self.ret_tab = o.ret_tab;
        self.missing.clear();
        self.mode = Mode::Viewer;
        self.vid_rot = None;
        self.view = View::default();
        self.snap_view = true;
        self.slide.set(0.0);
        self.strip.set(self.idx as f32);
        let turns = self.current().map(|p| self.loader.turns(p)).unwrap_or(0);
        self.rot.set(turns as f32 * FRAC_PI_2);
        self.info.set(o.info);
        self.info_asked = None;
        self.chrome.set(1.0);
        self.pinch_out.set(1.0);
        self.pinch_pan[0].set(0.0);
        self.pinch_pan[1].set(0.0);
    }

    /// Where the viewer's item sits in the grid it came from (a new date may
    /// have moved it there).
    fn ret_index(&self) -> usize {
        let grid = match self.ret_grid {
            GridRef::Gallery => Some(&self.gallery.grid),
            GridRef::Page(i) => self.pages.get(i).map(|p| &p.grid),
        };
        let (Some(grid), Source::People { ids, .. }) = (grid, &self.source) else { return self.idx };
        let Some(&id) = ids.get(self.idx) else { return self.idx };
        if grid.items().get(self.idx).is_some_and(|m| m.id == id) {
            return self.idx;
        }
        grid.items().iter().position(|m| m.id == id).unwrap_or(self.idx)
    }

    fn current(&self) -> Option<&PathBuf> {
        self.files.get(self.idx)
    }

    /// The file is not reachable (its drive is unplugged). One stat per item;
    /// `check_drive` clears the answers when the drive comes or goes.
    fn is_missing(&mut self, p: &Path) -> bool {
        if let Some(&m) = self.missing.get(p) {
            return m;
        }
        let m = std::fs::metadata(p).is_err();
        self.missing.insert(p.to_path_buf(), m);
        m
    }

    /// Cheap periodic re-check (one stat of the current item every 2 s while
    /// the viewer is drawn): a drive plugged in or pulled out flips it, and
    /// then every item is checked again as it is shown.
    fn check_drive(&mut self, ctx: &egui::Context) {
        let Some(cur) = self.current().cloned() else { return };
        let was = self.is_missing(&cur);
        let epoch = crate::library::drive_epoch();
        if epoch != self.drive_epoch {
            self.drive_epoch = epoch;
            let now = std::fs::metadata(&cur).is_err();
            if now != was {
                let stale: Vec<PathBuf> = self.missing.keys().cloned().collect();
                self.missing.clear();
                // decodes that failed (or are about to) while it was away
                for p in stale {
                    if !matches!(self.loader.get(&p), Some(Slot::Ready(..))) {
                        self.loader.forget(&p);
                    }
                }
                if now && self.vid_path.as_ref() == Some(&cur) {
                    self.stop_video();
                }
                self.missing.insert(cur.clone(), now);
            }
        }
        // (the drive monitor wakes the app when drives come or go)
        let _ = ctx;
    }

    /// Amber warning at the top right (below the top bar's buttons), about a
    /// filmstrip thumbnail in size.
    fn draw_missing_badge(&self, ui: &mut egui::Ui, canvas: Rect) {
        let size = CELL_W + 6.0;
        let top = canvas.top() + 62.0 + self.titlebar.value.clamp(0.0, 1.0) * TITLE_H;
        let r = Rect::from_min_size(Pos2::new(canvas.right() - size - 16.0, top), Vec2::splat(size));
        let painter = ui.painter_at(canvas);
        // a soft dark disc keeps it readable on bright photos
        painter.circle_filled(r.center(), size * 0.62, Color32::from_black_alpha(90));
        painter.text(r.center(), Align2::CENTER_CENTER, I_WARNING, icon_font(size * 0.62), AMBER);
    }

    // ---------------------------------------------------------------- chrome

    fn resize_edges(&self, ctx: &egui::Context, ui: &mut egui::Ui) {
        if self.fullscreen || self.maximized {
            return;
        }
        let r = ctx.content_rect();
        let zones = [
            (Rect::from_min_max(r.left_top(), Pos2::new(r.left() + EDGE * 2.0, r.top() + EDGE * 2.0)), ResizeDirection::NorthWest, CursorIcon::ResizeNorthWest),
            (Rect::from_min_max(Pos2::new(r.right() - EDGE * 2.0, r.top()), Pos2::new(r.right(), r.top() + EDGE * 2.0)), ResizeDirection::NorthEast, CursorIcon::ResizeNorthEast),
            (Rect::from_min_max(Pos2::new(r.left(), r.bottom() - EDGE * 2.0), Pos2::new(r.left() + EDGE * 2.0, r.bottom())), ResizeDirection::SouthWest, CursorIcon::ResizeSouthWest),
            (Rect::from_min_max(Pos2::new(r.right() - EDGE * 2.0, r.bottom() - EDGE * 2.0), r.right_bottom()), ResizeDirection::SouthEast, CursorIcon::ResizeSouthEast),
            (Rect::from_min_max(r.left_top(), Pos2::new(r.right(), r.top() + EDGE)), ResizeDirection::North, CursorIcon::ResizeVertical),
            (Rect::from_min_max(Pos2::new(r.left(), r.bottom() - EDGE), r.right_bottom()), ResizeDirection::South, CursorIcon::ResizeVertical),
            (Rect::from_min_max(r.left_top(), Pos2::new(r.left() + EDGE, r.bottom())), ResizeDirection::West, CursorIcon::ResizeHorizontal),
            (Rect::from_min_max(Pos2::new(r.right() - EDGE, r.top()), r.right_bottom()), ResizeDirection::East, CursorIcon::ResizeHorizontal),
        ];
        for (i, (rect, dir, icon)) in zones.into_iter().enumerate() {
            let resp = ui.interact(rect, egui::Id::unique(("edge", i)), Sense::drag());
            if resp.hovered() {
                ctx.set_cursor_icon(icon);
            }
            if resp.drag_started() {
                ctx.send_viewport_cmd(ViewportCommand::BeginResize(dir));
            }
        }
    }

    /// The title bar always auto-hides and reveals on hover (Zen compact).
    fn titlebar_pinned(&self) -> bool {
        false
    }

    /// Edge hover: title bar at the top, filmstrip at the bottom.
    fn update_hover(&mut self, ctx: &egui::Context, full: Rect) {
        let ptr = ctx.input(|i| i.pointer.latest_pos());
        if ptr.is_some() {
            self.last_ptr = ptr;
        }
        // In fullscreen/maximized the pointer can slip off the client area
        // at the very edge; remember where it left.
        let edge_exit = if ptr.is_none() && (self.fullscreen || self.maximized) { self.last_ptr } else { None };

        let reach = if self.tb_hot { TITLE_H } else { 3.0 };
        let top = match (ptr, edge_exit) {
            (Some(p), _) => p.y <= full.top() + reach && full.x_range().contains(p.x),
            (None, Some(p)) => p.y <= full.top() + 24.0,
            _ => false,
        };
        self.tb_hot = top && !self.confirm;
        self.titlebar.target = if self.titlebar_pinned() || self.tb_hot { 1.0 } else { 0.0 };

        let reach = if self.bar_hot { BAR_H + 14.0 } else { BAR_H * 0.75 };
        let bottom = match (ptr, edge_exit) {
            (Some(p), _) => p.y >= full.bottom() - reach,
            (None, Some(p)) => p.y >= full.bottom() - 24.0,
            _ => false,
        };
        self.bar_hot = self.mode == Mode::Viewer && bottom && !self.confirm && self.placing.is_none();
        // a playing video fades the UI out with its own controls; only B
        // hides a video's bar (a click on a video plays/pauses it)
        let on_video = self.current().is_some_and(|p| tv_video::is_video_path(p));
        let on = if on_video { !self.b_hidden } else { self.chrome_on };
        let show = (on && self.vid_chrome > 0.5) || self.bar_hot || self.strip_live.is_some() || self.menu.open;
        // escaping (swipe down / pinch out), flying open and the info sheet
        // hide everything; cancelling an escape brings it back
        let escaping = self.swipe || self.swipe_live.is_some() || self.pinch_out.value < 0.995;
        let info_up = self.info.target > 0.5 || self.info_live.is_some();
        let hide = self.hero.is_some() || escaping || info_up;
        self.chrome.target = if show && !hide { 1.0 } else { 0.0 };
        // (only while the video controls are on screen: anywhere else this
        // would restart their fade-in every frame and keep the app redrawing)
        self.vid_ui.target = if hide || !self.controls_prev { 0.0 } else { 1.0 };
    }

    /// Win11 draws a 1 px accent border on undecorated windows; it eats the
    /// pointer at the screen edge in fullscreen. Turn it off.
    fn strip_border(&mut self, frame: &eframe::Frame) {
        if self.border_done {
            return;
        }
        self.border_done = true;
        #[cfg(windows)]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            #[link(name = "dwmapi")]
            extern "system" {
                fn DwmSetWindowAttribute(hwnd: *mut core::ffi::c_void, attr: u32, value: *const core::ffi::c_void, size: u32) -> i32;
            }
            const DWMWA_BORDER_COLOR: u32 = 34;
            const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
            if let Ok(h) = frame.window_handle() {
                if let RawWindowHandle::Win32(w) = h.as_raw() {
                    let v = DWMWA_COLOR_NONE;
                    unsafe {
                        DwmSetWindowAttribute(w.hwnd.get() as *mut _, DWMWA_BORDER_COLOR, &v as *const u32 as *const _, 4);
                    }
                    let c = self.ctx.clone();
                    self.hwnd = w.hwnd.get();
                    crate::share::show_drag_images(self.hwnd);
                    self.tp = tv_touchpad::TouchpadInput::install(w.hwnd.get(), Box::new(move || c.request_repaint()));
                    // last time's place is on a screen no longer there: back on this one
                    {
                        use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONULL};
                        // SAFETY: a valid window handle from eframe.
                        if unsafe { MonitorFromWindow(windows::Win32::Foundation::HWND(w.hwnd.get() as *mut _), MONITOR_DEFAULTTONULL) }.is_invalid() {
                            self.ctx.send_viewport_cmd(ViewportCommand::OuterPosition(Pos2::new(64.0, 64.0)));
                        }
                    }
                    if let Some(f) = std::env::var_os("TV_DEBUG_LOG") {
                        let _ = std::fs::write(f, format!("touchpad: {}\n", if self.tp.is_some() { "directmanipulation" } else { "wheel fallback" }));
                    }
                }
            }
        }
    }

    fn titlebar(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, full: Rect) {
        // Set Location over the viewer (not in fullscreen): it comes in with
        // the card, which sits under it
        let held = if self.mode == Mode::Viewer && !self.fullscreen { self.place_up() } else { 0.0 };
        let t = self.titlebar.value.max(held).clamp(0.0, 1.0);
        if t <= 0.01 {
            return;
        }
        let bar = Rect::from_min_size(full.left_top(), Vec2::new(full.width(), TITLE_H)).translate(Vec2::new(0.0, -(1.0 - t) * TITLE_H));
        let p = ui.painter_at(full);
        let a = if self.titlebar_pinned() { 1.0 } else { t };
        p.rect_filled(bar, 0.0, CHROME.gamma_multiply(a));

        let fg = Color32::from_gray(225).gamma_multiply(a);
        let clicked = |ui: &mut egui::Ui, r: Rect, id: &str, glyph: &str, size: f32, danger: bool, tip: &str| -> bool {
            let resp = ui.interact(r, egui::Id::unique(("tb", id)), Sense::click());
            crate::tip::tip(ui, &resp, tip);
            if resp.hovered() {
                p.rect_filled(r, 0.0, if danger { Color32::from_rgb(196, 43, 28) } else { Color32::from_white_alpha(16) });
            }
            p.text(r.center(), Align2::CENTER_CENTER, glyph, icon_font(size), fg);
            resp.clicked()
        };

        // window buttons (right)
        let slot = |i: f32| Rect::from_min_size(Pos2::new(bar.right() - BTN_W * i, bar.top()), Vec2::new(BTN_W, TITLE_H));
        if clicked(ui, slot(1.0), "close", I_CLOSE, 10.0, true, "Close") {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        let max_glyph = if self.maximized || self.fullscreen { I_RESTORE } else { I_MAX };
        let max_tip = if self.maximized || self.fullscreen { "Restore Down" } else { "Maximize" };
        if clicked(ui, slot(2.0), "max", max_glyph, 10.0, false, max_tip) {
            if self.fullscreen {
                self.set_fullscreen(ctx, false);
            } else {
                self.maximized = !self.maximized;
                ctx.send_viewport_cmd(ViewportCommand::Maximized(self.maximized));
            }
        }
        if clicked(ui, slot(3.0), "min", I_MIN, 10.0, false, "Minimize") {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        }
        let drag_end = bar.right() - BTN_W * 3.0;

        // left: the title
        let mut x = bar.left();
        let title = match self.mode {
            Mode::Viewer => {
                x += 16.0;
                match self.current() {
                    Some(p) => format!(
                        "{}     {} / {}",
                        p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                        self.idx + 1,
                        self.files.len()
                    ),
                    None => register::APP_NAME.to_string(),
                }
            }
            Mode::Library => {
                // the sidebar button (Ctrl+Q), then the title
                let sb = Rect::from_min_size(Pos2::new(bar.left(), bar.top()), Vec2::new(44.0, TITLE_H));
                // (not while Set Location is up: nothing under it takes input)
                if clicked(ui, sb, "sidebar", "\u{E700}", 12.0, false, "Sidebar") && self.placing.is_none() {
                    self.sidebar_open = !self.sidebar_open;
                }
                x += 52.0;
                register::APP_NAME.to_string()
            }
        };
        let title_rect = Rect::from_min_max(Pos2::new(x, bar.top()), Pos2::new(drag_end - 8.0, bar.bottom()));
        let galley = ui.painter().layout(title, FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(200).gamma_multiply(a), title_rect.width().max(10.0));
        let galley = elide_galley(ui, galley, title_rect.width());
        p.with_clip_rect(title_rect).galley(Pos2::new(x, bar.center().y - galley.size().y / 2.0), galley, Color32::WHITE);

        // drag / double-click to maximize on the empty part
        let drag_rect = Rect::from_min_max(Pos2::new(x, bar.top() + EDGE), Pos2::new(drag_end, bar.bottom()));
        let resp = ui.interact(drag_rect, egui::Id::unique("tb_drag"), Sense::click_and_drag());
        self.window_drag(ctx, &resp);
    }

    /// Empty chrome (title bar, sidebar): drag moves the window, double-click
    /// maximizes or restores.
    fn window_drag(&mut self, ctx: &egui::Context, resp: &egui::Response) {
        if self.fullscreen {
            return;
        }
        if resp.double_clicked() {
            self.maximized = !self.maximized;
            ctx.send_viewport_cmd(ViewportCommand::Maximized(self.maximized));
        } else if resp.drag_started() {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
    }

    // ---------------------------------------------------------------- library

    fn library(&mut self, ui: &mut egui::Ui, full: Rect) {
        if let Some(t) = self.tab_next.take() {
            self.tab = t;
        }
        let p = ui.painter_at(full);
        p.rect_filled(full, 0.0, CHROME);
        self.sidebar.target = if self.sidebar_open { 1.0 } else { 0.0 };
        let th = if self.titlebar_pinned() { TITLE_H } else { TITLE_H * self.titlebar.value.clamp(0.0, 1.0) };
        let sv = self.sidebar.value.clamp(0.0, 1.0);
        let sw = SIDEBAR_W * sv;
        let card = Rect::from_min_max(Pos2::new(full.left() + sw.max(GAP), full.top() + th.max(GAP)), full.right_bottom() - Vec2::splat(GAP));
        p.rect_filled(card, RADIUS, CARD);

        let free = self.mode == Mode::Library && !self.confirm && self.hero.is_none() && self.top_page().is_none() && !self.overlay_open();
        // a scroll that pulled a page away doesn't carry on into the tab
        // beneath: wheel input waits for a pause after the page is gone
        // ... and a scroll that began on a page stays the page's even once
        // the pointer is off it (the page slid away under it)
        let mut page_scroll = false;
        // clicks work at once; only the wheel waits
        let mut wheel_free = free;
        {
            let now = ui.input(|i| i.time);
            let wheel = ui.input(|i| i.raw.events.iter().any(|e| matches!(e, egui::Event::MouseWheel { .. } | egui::Event::Zoom(_))));
            // (fingers down start a new gesture: it goes to what's under them)
            let fingers = ui.input(|i| i.raw.events.iter().any(|e| matches!(e, egui::Event::MouseWheel { phase: egui::TouchPhase::Start, .. })));
            if wheel {
                if now - self.wheel_seen > 0.2 || fingers {
                    let at = ui.input(|i| i.pointer.hover_pos());
                    let pc = self.page_canvas(full, false);
                    self.wheel_on_page = at.is_some_and(|p| {
                        self.pages.iter().any(|g| !g.over_viewer && g.parked == 0 && g.tab == self.tab && !g.sheet.closing() && g.sheet.rect(pc).contains(p))
                    });
                }
                self.wheel_seen = now;
            }
            if self.wheel_on_page && now - self.wheel_seen < 0.25 {
                page_scroll = true;
                ui.ctx().request_repaint_after(Duration::from_millis(60));
            }
            self.map_wheel = self.tab == Tab::Map && now - self.wheel_seen < 0.25 && !self.wheel_on_page;
            let page_here = self.pages.iter().any(|p| !p.over_viewer && p.tab == self.tab);
            // fingers that land on the touchpad once the page is going (or
            // gone) start a scroll of the tab's own: it isn't held back
            let page_open = self.pages.iter().any(|p| !p.over_viewer && p.tab == self.tab && !p.sheet.closing());
            if page_open {
                self.wheel_fresh = false;
            }
            if ui.input(|i| i.raw.events.iter().any(|e| matches!(e, egui::Event::MouseWheel { phase: egui::TouchPhase::Start, .. }))) {
                self.wheel_fresh = !page_open;
            }
            if page_here || (wheel && !self.wheel_fresh && now - self.wheel_block < 0.25) {
                self.wheel_block = now;
            }
            if (now - self.wheel_block < 0.25 && (page_here || !self.wheel_fresh)) || page_scroll {
                wheel_free = false;
                ui.ctx().request_repaint_after(Duration::from_millis(60));
            }
        }
        if self.tab == Tab::People {
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(card));
            child.set_clip_rect(card);
            self.people.interactive = free && !self.people_menu.open;
            self.people.scroll_ok = wheel_free;
            self.people.accent = self.accent;
            let mut ev = self.people.ui(&mut child, &mut self.cache);
            // the right-click menu: Show this Group (two or more), Hide
            if !free || self.people.covers.selected.is_empty() {
                self.people_menu.reset();
            }
            let n = self.people.covers.selected.len();
            let rows = [
                crate::popmenu::Row::Item { icon: Some("\u{E716}"), label: "Show this Group", keys: "", danger: false, switch: None, checked: false, disabled: n < 2 },
                crate::popmenu::Row::Item { icon: Some("\u{ED1A}"), label: if n > 1 { "Hide these People" } else { "Hide this Person" }, keys: "", danger: false, switch: None, checked: false, disabled: false },
            ];
            match self.people_menu.show(ui, full, self.people_menu_at, false, 220.0, &rows, self.accent) {
                Some(0) => ev = Some(PeopleEvent::ShowGroup(self.people.covers.selected.clone())),
                Some(1) => ev = Some(PeopleEvent::Hide(std::mem::take(&mut self.people.covers.selected))),
                _ => {}
            }
            // a right-click elsewhere while it's open: that cover, and the menu again
            if let Some(p) = self.people_menu.take_reopen() {
                if self.people.covers.pick_at(p) {
                    ev = Some(PeopleEvent::Menu { at: p });
                }
            }
            match ev {
                Some(PeopleEvent::OpenPerson { id, from }) if free => self.open_person_page(id, Some(from), false),
                Some(PeopleEvent::ShowGroup(ids)) if free => self.open_group_page(ids),
                Some(PeopleEvent::Hide(ids)) if free => {
                    let names: Vec<String> = ids.iter().filter_map(|id| self.people.person(*id).map(|p| p.name.clone())).collect();
                    for id in &ids {
                        self.people.hide(*id);
                    }
                    let who = if names.len() == 1 { format!("{} is", names[0]) } else { format!("{} people are", names.len()) };
                    self.toast_undo(format!("{who} hidden. Settings \u{203A} Privacy \u{203A} Hidden People brings them back."), Undo::Hide { ids });
                }
                Some(PeopleEvent::Menu { at }) if free => {
                    self.people_menu.open = true;
                    self.people_menu_at = at;
                }
                _ => {}
            }
        } else if self.tab == Tab::Gallery {
            // the search bar on top. Searching (or typing) it stays there
            // with the grid below it; otherwise it scrolls away with the grid
            let pinned = !self.search.text.is_empty() || self.search.focused || self.search.focus_pending();
            self.search.pinned_now = pinned;
            let body = if pinned {
                self.gallery.grid.set_top_pad(0.0);
                Rect::from_min_max(Pos2::new(card.left(), card.top() + search::BAR_H), card.max)
            } else {
                self.gallery.grid.set_top_pad(search::BAR_H);
                card
            };
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(body));
            child.set_clip_rect(body);
            self.durations.pump();
            self.gallery.grid.interactive = free;
            self.gallery.grid.wheel_off = !wheel_free;
            if let Some(pk) = self.gallery.ui(&mut child, &mut self.cache, &mut self.durations) {
                if free {
                    self.open_library_item(pk.index, pk.rect, Tab::Gallery);
                }
            }
            self.gallery_sel_menu(ui, full);
            if !self.gallery.items.is_empty() && self.gallery.grid.items().is_empty() {
                ui.painter().text(body.center() - Vec2::new(0.0, 40.0), Align2::CENTER_CENTER, "No results", FontId::proportional(crate::theme::TEXT_SUBTITLE), Color32::from_gray(140));
            }
            // (it slides down into place when it pins from scrolled away)
            let away = self.gallery.grid.scroll().clamp(0.0, search::BAR_H + 20.0);
            self.search.pin.target = if pinned { 1.0 } else { 0.0 };
            if !pinned {
                self.search.pin.set(0.0);
            }
            if self.search.pin.step(ui.input(|i| i.stable_dt).min(0.05)) {
                ui.ctx().request_repaint();
            }
            let y = card.top() - away * (1.0 - self.search.pin.value);
            let bar = Rect::from_min_size(Pos2::new(card.left(), y), Vec2::new(card.width(), search::BAR_H));
            if bar.bottom() > card.top() + 1.0 {
                let mut bar_ui = ui.new_child(egui::UiBuilder::new().max_rect(card));
                bar_ui.set_clip_rect(card);
                if pinned {
                    // a backdrop so the grid doesn't show behind it
                    bar_ui.painter().rect_filled(Rect::from_min_max(bar.min, Pos2::new(bar.max.x, bar.max.y.max(card.top() + search::BAR_H))), egui::CornerRadius { nw: RADIUS as u8, ne: RADIUS as u8, sw: 0, se: 0 }, CARD);
                }
                self.search_bar(&mut bar_ui, bar, free);
            }
        } else if self.tab == Tab::Map {
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(card));
            child.set_clip_rect(card);
            // the places sheet covers part of the map: keep the selection
            // centred in the rest (follows the sheet as it slides)
            let pc = self.page_canvas(full, false);
            let sheet = self.places_sheet(pc);
            // (a sheet sliding away covers nothing: the map hovers at once)
            let open = self.pages.iter().any(|p| matches!(p.kind, pages::PageKind::Places) && !p.over_viewer && p.tab == self.tab && !p.sheet.closing());
            self.map.covered = if !open || self.map_wheel { None } else { sheet.map(|s| s.0) };
            // the rest of a scroll that belongs to the sheet doesn't move the map
            self.map.wheel_off = page_scroll;
            // the room it leaves grows and shrinks with the sheet (beside the
            // map it slides up at a fixed x, so ease by how far up it is)
            let vis = match sheet {
                Some((s, t)) if pc.width() > pc.height() => {
                    let x = card.right() + (s.left().clamp(card.left() + 1.0, card.right()) - card.right()) * t;
                    Rect::from_min_max(card.min, Pos2::new(x, card.bottom()))
                }
                Some((s, _)) => Rect::from_min_max(card.min, Pos2::new(card.right(), s.top().clamp(card.top() + 1.0, card.bottom()))),
                None => card,
            };
            self.map.center_offset = vis.center() - card.center();
            // while the card moves: the circle alone
            self.map.quiet = self.pages.iter().any(|p| matches!(p.kind, pages::PageKind::Places) && !p.over_viewer && p.tab == self.tab && p.sheet.moving());
            // over a card (not one going away), the toast or a dialog, the
            // pointer is the ordinary one
            let at = ui.input(|i| i.pointer.hover_pos());
            self.map.plain_pointer = self.mode != Mode::Library
                || self.hero.is_some()
                || self.confirm
                || self.overlay_open()
                || self.health.open
                || self.sel_delete.is_some()
                || self.dedupe_ask.is_some()
                || [&self.menu, &self.people_menu, &self.person_menu, &self.sel_menu].iter().any(|m| m.up(ui.ctx()))
                || at.is_some_and(|q| {
                    self.toast.is_some() && self.toast_rect.contains(q)
                        || self.pages.iter().any(|g| !g.over_viewer && g.parked == 0 && g.tab == self.tab && !g.sheet.closing() && g.sheet.rect(pc).contains(q))
                });
            let r = self.map.show_in(&mut child, card);
            let places_only = self.top_page().is_none_or(|i| matches!(self.pages[i].kind, pages::PageKind::Places));
            if self.mode == Mode::Library && !self.confirm && self.hero.is_none() && places_only {
                if let Some(p) = &r.picked {
                    self.open_places_page(p);
                } else if r.clicked_empty {
                    self.close_places_page();
                }
            }
        }

        if sv > 0.01 {
            let x0 = full.left() - (1.0 - sv) * SIDEBAR_W;
            let side = Rect::from_min_max(Pos2::new(x0, full.top() + th), Pos2::new(x0 + SIDEBAR_W, full.bottom()));
            self.sidebar(ui, side, sv);
        }
        self.draw_pages(ui, full, false);
    }

    fn sidebar(&mut self, ui: &mut egui::Ui, rect: Rect, alpha: f32) {
        // empty sidebar space moves the window like the title bar (Zen);
        // the buttons below are added later, so they win where they sit
        let bg = ui.interact(rect, egui::Id::unique("side_drag"), Sense::click_and_drag());
        self.window_drag(ui.ctx(), &bg);
        let p = ui.painter_at(rect);
        let items = [(Tab::Gallery, I_GALLERY, "Gallery"), (Tab::People, I_PEOPLE, "People"), (Tab::Map, I_MAP, "Map")];
        for (i, (tab, glyph, label)) in items.into_iter().enumerate() {
            let r = Rect::from_min_size(Pos2::new(rect.left() + 7.0, rect.top() + GAP + i as f32 * 46.0), Vec2::new(38.0, 38.0));
            let resp = ui.interact(r, egui::Id::unique(("tab", i)), Sense::click());
            crate::tip::tip(ui, &resp, label);
            let active = self.tab == tab;
            side_fill(ui, &p, r, &resp, active, CHROME.lerp_to_gamma(self.accent, 0.2), alpha);
            let c = if active { self.accent } else { Color32::from_gray(170) };
            p.text(r.center(), Align2::CENTER_CENTER, glyph, icon_font(16.0), c.gamma_multiply(alpha));
            if resp.clicked() && self.tab == tab {
                // the open tab again: like Escape (closes the page, menu,
                // selection or search on top)
                self.esc_next = true;
                ui.ctx().request_repaint();
            } else if resp.clicked() {
                // switched next frame: this one's tab is already drawn, and
                // its pages (drawn after) would vanish from over it
                self.tab_next = Some(tab);
                ui.ctx().request_repaint();
            }
        }
        // the Trash, above the Locked Folder
        let r = Rect::from_min_size(Pos2::new(rect.left() + 7.0, rect.bottom() - 138.0), Vec2::new(38.0, 38.0));
        let resp = ui.interact(r, egui::Id::unique("trash"), Sense::click());
        crate::tip::tip(ui, &resp, "Trash");
        let open = self.pages.iter().any(|p| matches!(p.kind, pages::PageKind::Trash) && !p.sheet.closing());
        side_fill(ui, &p, r, &resp, open, CHROME.lerp_to_gamma(self.accent, 0.2), alpha);
        p.text(r.center(), Align2::CENTER_CENTER, "\u{E74D}", icon_font(16.0), if open { self.accent } else { Color32::from_gray(170) }.gamma_multiply(alpha));
        if resp.clicked() {
            if open {
                for pg in self.pages.iter_mut().filter(|p| matches!(p.kind, pages::PageKind::Trash)) {
                    pg.sheet.close();
                }
            } else {
                self.open_trash();
            }
        }
        // the Locked Folder, just above settings
        let r = Rect::from_min_size(Pos2::new(rect.left() + 7.0, rect.bottom() - 92.0), Vec2::new(38.0, 38.0));
        let resp = ui.interact(r, egui::Id::unique("locked"), Sense::click());
        crate::tip::tip(ui, &resp, "Locked Folder");
        let open = self.pages.iter().any(|p| matches!(p.kind, pages::PageKind::Locked) && !p.sheet.closing());
        side_fill(ui, &p, r, &resp, open, CHROME.lerp_to_gamma(self.accent, 0.2), alpha);
        p.text(r.center(), Align2::CENTER_CENTER, "\u{E72E}", icon_font(16.0), if open { self.accent } else { Color32::from_gray(170) }.gamma_multiply(alpha));
        if resp.clicked() {
            if open {
                for pg in self.pages.iter_mut().filter(|p| matches!(p.kind, pages::PageKind::Locked)) {
                    pg.sheet.close();
                }
            } else {
                self.open_locked();
            }
        }
        // settings: rescan, accent colour, register as the default viewer
        let r = Rect::from_min_size(Pos2::new(rect.left() + 7.0, rect.bottom() - 46.0), Vec2::new(38.0, 38.0));
        let resp = ui.interact(r, egui::Id::unique("settings"), Sense::click());
        crate::tip::tip(ui, &resp, "Settings");
        side_fill(ui, &p, r, &resp, self.settings_open, Color32::from_white_alpha(12), alpha);
        // while slow work runs (Settings' or on its own), the least done of
        // it shows in a ring in place of the gear (crossfading back after)
        let work = self.background_work();
        let w = crate::anim::animate_bool(ui.ctx(), egui::Id::unique("settings_work"), work.is_some(), crate::anim::STANDARD);
        if w < 1.0 {
            p.text(r.center(), Align2::CENTER_CENTER, I_SETTINGS, icon_font(16.0), Color32::from_gray(170).gamma_multiply(alpha * (1.0 - w)));
        }
        if w > 0.0 {
            if let Some(f) = work {
                self.work_frac = f;
            }
            let now = ui.input(|i| i.time);
            progress_ring(&p, r.center(), 9.0, self.work_frac, now, self.accent.gamma_multiply(alpha * w), alpha * w);
            ui.ctx().request_repaint_after(Duration::from_millis(30));
        }
        if resp.clicked() {
            self.settings_open = !self.settings_open;
            if self.settings_open {
                // fresh numbers each time it opens
                self.lib_stats_at = -10.0;
                self.thumbs_stats_at = -10.0;
                self.ai.counts_at = -10.0;
            }
        }
    }

    // ---------------------------------------------------------------- overlays

    fn delete_dialog(&mut self, ui: &mut egui::Ui, full: Rect) {
        let bins = self.confirm && self.viewer_bins();
        let ask = self.confirm.then(|| {
            let name = self.current().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            crate::confirm::Ask {
                title: if bins { "Move 1 item to Trash?" } else { "Move 1 item to the Recycle Bin?" }.into(),
                lines: vec![(middle_ellipsis(&name, 44), crate::confirm::Line::Detail)],
                cancel: "Cancel",
                go: "Delete",
                danger: true,
                // (the viewer's keys take Enter and Esc, and Y and N)
                keys: false,
            }
        });
        match self.del_card.show(ui, full, ask, self.accent) {
            Some(crate::confirm::Answer::Go) => self.delete(),
            Some(_) => self.confirm = false,
            None => {}
        }
    }

    fn draw_toast(&mut self, ui: &mut egui::Ui, full: Rect, ctx: &egui::Context) {
        let Some((msg, at)) = &self.toast else { return };
        // an undoable one stays a little longer and has an Undo button
        let undoable = self.history.undo.iter().any(|s| s.at == *at);
        // (an auto-add stays long enough to be read and undone)
        let auto = self.history.undo.iter().any(|s| s.at == *at && matches!(s.u, Some(Undo::AutoAdd { .. })));
        let step_at = *at;
        let life = if auto { 20.0 } else if undoable { 5.5 } else { 3.5 };
        let age = at.elapsed().as_secs_f32();
        if age >= life {
            self.toast = None;
            return;
        }
        let a = (life - age).min(1.0).min(age * 6.0);
        let lift = if self.mode == Mode::Viewer { BAR_H * self.chrome.value.clamp(0.0, 1.0) } else { 0.0 };
        let pos = Pos2::new(full.center().x, full.bottom() - 36.0 - lift);
        let galley = ui.painter().layout_no_wrap(msg.clone(), FontId::proportional(crate::theme::TEXT_BODY), Color32::WHITE.gamma_multiply(a));
        let undo_g = undoable.then(|| ui.painter().layout_no_wrap("Undo".into(), FontId::new(crate::theme::TEXT_BODY, FontFamily::Name("bold".into())), self.accent.gamma_multiply(a)));
        let extra = undo_g.as_ref().map_or(0.0, |g| g.size().x + 26.0);
        let r = Rect::from_center_size(pos, galley.size() + Vec2::new(28.0 + extra, 16.0));
        self.toast_rect = r;
        ui.painter().rect_filled(r, crate::theme::R_MENU, crate::theme::MENU.gamma_multiply(a));
        ui.painter().galley(r.min + Vec2::new(14.0, 8.0), galley, Color32::WHITE);
        if let Some(g) = undo_g {
            let br = Rect::from_min_max(Pos2::new(r.right() - extra - 4.0, r.top() + 3.0), Pos2::new(r.right() - 3.0, r.bottom() - 3.0));
            let resp = ui.interact(br, egui::Id::unique("toast_undo"), Sense::click_and_drag());
            if resp.hovered() {
                ui.painter().rect_filled(br, 8.0, Color32::from_white_alpha((20.0 * a) as u8));
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            ui.painter().galley(Pos2::new(br.center().x - g.size().x / 2.0, br.center().y - g.size().y / 2.0), g, self.accent);
            if resp.clicked() {
                self.undo_toast(step_at);
            }
        }
        // every frame while it fades in or out; asleep while it just sits there
        let hold = life - age - 1.0;
        if age < 1.0 / 6.0 || hold <= 0.0 {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_secs_f32(hold));
        }
    }
}

/// Backdrop opacity while a photo is pinched below its fitted size
/// (the grid behind shows through more the smaller it gets).
fn pinch_backdrop(po: f32) -> f32 {
    ((po - 0.6) / 0.4).clamp(0.0, 1.0)
}

fn full_uv() -> Rect {
    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0))
}

/// Bounding box of a `size` rectangle rotated by `angle`.
fn bbox(size: Vec2, angle: f32) -> Vec2 {
    let (s, c) = (angle.sin().abs(), angle.cos().abs());
    Vec2::new(size.x * c + size.y * s, size.x * s + size.y * c)
}

/// Scale that fits `size` rotated by `angle` into `canvas`. Small photos are
/// enlarged too: the thumbnail shown before decode has the same rect.
fn fit_for(size: Vec2, angle: f32, canvas: Vec2) -> f32 {
    let b = bbox(size, angle);
    (canvas.x / b.x.max(1.0)).min(canvas.y / b.y.max(1.0))
}

/// Fit scale for the viewer (photos and videos alike fill the window).
fn fit_media(_p: &Path, size: Vec2, angle: f32, canvas: Vec2) -> f32 {
    fit_for(size, angle, canvas)
}

/// Texture quad of unrotated `size` centred on `center`, rotated by `angle`.
/// A viewer set aside while a photo opened from one of its pages is shown.
struct Outer {
    files: Vec<PathBuf>,
    idx: usize,
    keys: HashMap<PathBuf, ThumbKey>,
    source: Source,
    ret_grid: GridRef,
    ret_tab: Tab,
    info: f32,
}

struct GridLift {
    items: Vec<LiftItem>,
    start: Instant,
    rx: Receiver<Option<image::RgbaImage>>,
    ghost: Option<Option<image::RgbaImage>>,
    handoff: bool,
    /// Let go inside the window: flying back home since then, from there.
    back: Option<(Instant, Pos2)>,
    /// The files that go (edited ones as edited copies), being made; then made.
    files: Receiver<(Vec<PathBuf>, usize, usize)>,
    out: Option<(Vec<PathBuf>, usize, usize)>,
    /// Those are the ones for a drag with Alt held (see `export::dragged`).
    alt: bool,
    /// Said that they're still being made.
    told: bool,
}

struct LiftItem {
    id: i64,
    path: PathBuf,
    motion: Option<PathBuf>,
    thumb: ThumbKey,
    /// None: dragged along, not drawn (off screen in a big selection).
    from: Option<Rect>,
    /// Its cell, where it flies back to (`from` is the look's rect when
    /// it was dragged out of one).
    home: Option<Rect>,
}

struct Fast {
    /// held with space (else a press on the video)
    key: bool,
    was_paused: bool,
    path: PathBuf,
}

struct Hold {
    at: Instant,
    origin: Pos2,
    path: PathBuf,
    played: bool,
    /// The picture for the drag, being made.
    rx: Option<Receiver<Option<image::RgbaImage>>>,
    /// Ready (`Some(None)`: none could be made, the system's icon is used).
    ghost: Option<Option<image::RgbaImage>>,
    /// When the copy started lifting off.
    lift: Option<Instant>,
    /// Lifted: the system drag starts next frame.
    handoff: bool,
    /// The files that go (edited ones as edited copies), being made once
    /// it lifts; then made (and how many couldn't be).
    files: Option<Receiver<(Vec<PathBuf>, usize, usize)>>,
    out: Option<(Vec<PathBuf>, usize, usize)>,
    /// Said that they're still being made.
    told: bool,
}

/// A Live Photo's button while its motion plays.
const LIVE_ON: Color32 = Color32::from_rgb(255, 204, 0);

fn lerp_col(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()), l(a.a(), b.a()))
}

/// `paint_tex` with rounded corners.
#[allow(clippy::too_many_arguments)]
fn paint_rounded(p: &egui::Painter, tex: TextureId, center: Pos2, size: Vec2, angle: f32, uv: Rect, radius: f32, tint: Color32) {
    let r = RectShape::filled(Rect::from_center_size(center, size), radius, tint).with_texture(tex, uv);
    p.add(Shape::Rect(r.with_angle(angle).with_round_to_pixels(false)));
}

fn paint_tex(p: &egui::Painter, tex: TextureId, center: Pos2, size: Vec2, angle: f32, uv: Rect) {
    let mut mesh = Mesh::with_texture(tex);
    mesh.add_rect_with_uv(Rect::from_center_size(center, size), uv, Color32::WHITE);
    if angle.abs() > 1e-5 {
        mesh.rotate(Rot2::from_angle(angle), center);
    }
    p.add(Shape::mesh(mesh));
}

/// A filmstrip cell showing `tex` turned `q` quarter turns clockwise, centre-cropped.
fn turned_cell(tex: TextureId, size: Vec2, r: Rect, q: i32, tint: Color32) -> Mesh {
    let shown = if q % 2 == 1 { Vec2::new(size.y, size.x) } else { size };
    let uv = crop_uv(shown, r.size());
    // a point of the turned image -> the same point of the texture
    let back = |u: f32, v: f32| match q {
        1 => Pos2::new(v, 1.0 - u),
        2 => Pos2::new(1.0 - u, 1.0 - v),
        _ => Pos2::new(1.0 - v, u),
    };
    let mut m = Mesh::with_texture(tex);
    for (pt, (u, v)) in [
        (r.left_top(), (uv.min.x, uv.min.y)),
        (r.right_top(), (uv.max.x, uv.min.y)),
        (r.right_bottom(), (uv.max.x, uv.max.y)),
        (r.left_bottom(), (uv.min.x, uv.max.y)),
    ] {
        m.vertices.push(egui::epaint::Vertex { pos: pt, uv: back(u, v), color: tint });
    }
    m.add_triangle(0, 1, 2);
    m.add_triangle(0, 2, 3);
    m
}

/// UV rect that centre-crops a texture of `tex` size to the aspect of `cell`.
fn crop_uv(tex: Vec2, cell: Vec2) -> Rect {
    let (ta, ca) = (tex.x / tex.y, cell.x / cell.y);
    if ta > ca {
        let w = ca / ta;
        Rect::from_min_max(Pos2::new(0.5 - w / 2.0, 0.0), Pos2::new(0.5 + w / 2.0, 1.0))
    } else {
        let h = ta / ca;
        Rect::from_min_max(Pos2::new(0.0, 0.5 - h / 2.0), Pos2::new(1.0, 0.5 + h / 2.0))
    }
}

/// Windows' "Animation effects" (Settings > Accessibility > Visual
/// effects). Off: every spring jumps to where it's going.
#[cfg(windows)]
fn animations_on() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS};
    let mut on: i32 = 1;
    // SAFETY: the setting is a BOOL written into `on`, which outlives the call.
    let ok = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some(&mut on as *mut i32 as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) };
    ok.is_err() || on != 0
}

#[cfg(not(windows))]
fn animations_on() -> bool {
    true
}

fn middle_ellipsis(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_string();
    }
    let keep = (max - 1) / 2;
    let head: String = chars[..keep].iter().collect();
    let tail: String = chars[chars.len() - keep..].iter().collect();
    format!("{head}â¦{tail}")
}

/// Re-lay out a single-line title, cutting it with "â¦" when it doesn't fit.
fn elide_galley(ui: &egui::Ui, g: std::sync::Arc<egui::Galley>, width: f32) -> std::sync::Arc<egui::Galley> {
    if g.size().x <= width || width < 20.0 {
        return g;
    }
    let text = g.text().to_string();
    let color = g.rows.first().and_then(|r| r.glyphs.first()).map(|_| Color32::from_gray(200)).unwrap_or(Color32::GRAY);
    let mut chars: Vec<char> = text.chars().collect();
    while chars.len() > 4 {
        chars.pop();
        let s: String = chars.iter().collect::<String>() + "â¦";
        let ng = ui.painter().layout_no_wrap(s, FontId::proportional(crate::theme::TEXT_BODY), color);
        if ng.size().x <= width {
            return ng;
        }
    }
    g
}

fn centered(ui: &mut egui::Ui, canvas: Rect, text: &str) {
    ui.painter_at(canvas).text(canvas.center(), Align2::CENTER_CENTER, text, FontId::proportional(crate::theme::TEXT_SUBTITLE), Color32::from_gray(170));
}

impl eframe::App for App {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // never end in the middle of a file being written
        meta::wait_for_writers();
        self.place.flush(&self.data_dir, None);
        #[cfg(windows)]
        crate::update::mark_done();
    }

    /// While a photo flies open (and for the rest of that gesture) wheel and
    /// touchpad-scroll events belong to it: the grid behind must not scroll.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        self.hover_gate(raw);
        self.fix_touches(ctx, raw);
        self.touchpad_input(ctx, raw);
        if std::mem::take(&mut self.esc_next) {
            for pressed in [true, false] {
                raw.events.push(egui::Event::Key { key: Key::Escape, physical_key: None, pressed, repeat: false, modifiers: Default::default() });
            }
        }
        // Ctrl+V in a text field: the clipboard's text
        if ctx.text_edit_focused() {
            let paste = raw.events.iter().any(|e| matches!(e, egui::Event::Key { key: Key::V, pressed: true, modifiers, .. } if modifiers.command && !modifiers.alt));
            if paste && !raw.events.iter().any(|e| matches!(e, egui::Event::Paste(_))) {
                if let Some(t) = crate::clip::get_text() {
                    raw.events.push(egui::Event::Paste(t));
                }
            }
        }
        // a card over everything (people picker, settings, the PIN pad) keeps
        // the scrolling: nothing behind it moves
        self.overlay_wheel = Vec2::ZERO;
        // Set Location: the wheel, keys and fingers are its map's alone
        if let Some(p) = self.placing.as_mut() {
            p.take_input(raw);
            return;
        }
        if self.overlay_open() {
            let h = self.last_full.height();
            let sink = &mut self.overlay_wheel;
            raw.events.retain(|e| match e {
                egui::Event::MouseWheel { unit, delta, modifiers, .. } if !modifiers.ctrl && !modifiers.command => {
                    *sink += match unit {
                        MouseWheelUnit::Point => *delta,
                        MouseWheelUnit::Line => *delta * tune::LINE_PTS,
                        MouseWheelUnit::Page => *delta * h,
                    };
                    false
                }
                egui::Event::MouseWheel { .. } | egui::Event::Zoom(_) => false,
                _ => true,
            });
            return;
        }
        let absorbing = self.hero.is_some() || self.hero_wheel_last.is_some_and(|t| t.elapsed() < Duration::from_millis(180));
        if !absorbing {
            return;
        }
        let h = self.last_full.height();
        let (sink, last) = (&mut self.hero_wheel, &mut self.hero_wheel_last);
        raw.events.retain(|e| match e {
            egui::Event::MouseWheel { unit, delta, modifiers, .. } if !modifiers.ctrl && !modifiers.command => {
                sink.push(match unit {
                    MouseWheelUnit::Point => *delta,
                    MouseWheelUnit::Line => *delta * tune::LINE_PTS,
                    MouseWheelUnit::Page => *delta * h,
                });
                *last = Some(Instant::now());
                false
            }
            _ => true,
        });
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [BG.r() as f32 / 255.0, BG.g() as f32 / 255.0, BG.b() as f32 / 255.0, 1.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        crate::touch::note(&ctx);
        let mut slow = SlowFrame::start(self.data_dir.join("slow-frames.log"), self.busy_names());
        self.strip_border(frame);
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        self.maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(self.maximized));
        if let Some(fs) = ctx.input(|i| i.viewport().fullscreen) {
            self.fullscreen = fs;
        }
        // no resize hit-band at the screen edge while fullscreen
        if self.fs_applied != self.fullscreen {
            self.fs_applied = self.fullscreen;
            ctx.send_viewport_cmd(ViewportCommand::Resizable(!self.fullscreen));
            // Re-sending Decorations makes egui-winit re-evaluate the
            // undecorated drop shadow, whose hack shifts the client area
            // down 1 px and leaves a dead line at the top in fullscreen.
            ctx.send_viewport_cmd(ViewportCommand::Decorations(false));
        }
        self.cache.begin_frame();
        // the players' textures, once they have them (edited items draw from them)
        for (slot, tex) in [(0, self.video.as_ref().and_then(|v| v.frame_texture())), (1, self.live_player.as_ref().and_then(|v| v.frame_texture()))] {
            let Some((t, _)) = tex else { continue };
            let have = if slot == 0 { &mut self.vid_tex } else { &mut self.live_tex };
            if have.map(|h| h.0) != Some(t) {
                *have = Some((t, frame.register_native_glow_texture(t)));
            }
        }
        // and the grids' motion players' (the rounded previews and edited
        // videos draw from them)
        // (and the viewer's, which may hold one a grid played: the opening flight draws it rounded)
        let held = self.live_player.as_ref().and_then(|v| v.frame_texture()).map(|(t, _)| t);
        for t in crate::grid::motion_glow_textures().into_iter().chain(held) {
            if crate::grid::motion_tex(t).is_none() {
                crate::grid::set_motion_tex(t, frame.register_native_glow_texture(t));
            }
        }
        // the library starts when it shows, or when the viewer needs it
        // (its menu, the info sheet, a picker or a page)
        if !self.lib_started && (self.mode == Mode::Library || self.menu.open || self.info.value > 0.01 || self.picker.open || !self.pages.is_empty()) {
            self.start_library();
        }
        self.pump_keep();
        self.map.pump();
        self.log_startup();
        self.place.track(&ctx);
        let now_t = ctx.input(|i| i.time);
        self.place.flush(&self.data_dir, Some(now_t));
        let focused = ctx.input(|i| i.focused);
        if focused && !self.was_focused {
            crate::anim::set_reduced_motion(!animations_on());
        }
        self.was_focused = focused;
        while self.lib_rx.try_recv().is_ok() {
            // (a file opened from Explorer changed: nothing to reload until
            // the library has started)
            if self.lib_started {
                self.reload_due.get_or_insert(now_t + 0.15);
            }
        }
        // many writes in a row (Auto-add names a dozen people): one reload
        // after them, and never two reading the library at once
        // (between two queued metadata edits will do)
        if self.reload_due.is_some_and(|t| now_t >= t) && !self.meta.writing() && !self.gallery.is_loading() {
            self.reload_due = None;
            frame_note("library and people reloaded");
            self.people.reload(&ctx);
            self.gallery.reload(&ctx);
        }
        if let Some(t) = self.reload_due.filter(|_| !self.meta.writing()) {
            ctx.request_repaint_after(Duration::from_secs_f64((t - now_t).max(0.02)));
        }
        self.pump_rotations();
        self.pump_meta(&ctx);
        self.pump_health(&ctx);
        self.hold_close(&ctx);
        self.pump_scan(&ctx);
        self.pump_external(&ctx);
        self.pump_agent_status(&ctx);
        self.pump_ai(&ctx);
        self.pump_face_named();
        self.pump_auto_add();
        self.pump_library(&ctx);
        self.follow_hidden();
        self.pump_facts(&ctx);
        self.pump_watch(&ctx);
        self.pump_selection();
        self.pump_delete();
        self.pump_writes();
        self.pump_locked_page();
        self.pump_trash();
        self.pump_thumbs();
        self.pump_history();
        self.pump_dupes();
        if !self.edits_up {
            self.edits_up = true;
            self.edits_shown_all();
        }
        self.pump_trim_thumbs();
        slow.pumps = Some(slow.t0.elapsed());
        self.update_accent(&ctx);
        while let Ok(m) = self.note_rx.try_recv() {
            self.toast(m);
        }
        self.keys(&ctx);
        self.sync_video();
        self.sync_motion();
        if self.live_still.is_some() && (self.mode != Mode::Viewer || self.current() != self.live_still.as_ref()) {
            self.stop_live();
        }
        if self.tp_scroll.vel != Vec2::ZERO {
            ctx.request_repaint();
        }
        self.touch_events(&ctx);
        self.hero_gesture();

        let full = ctx.content_rect();
        self.last_full = full;
        if let Some(at) = self.pending_click {
            if at.elapsed() > Duration::from_millis(260) {
                // a click hides the bar; moving the mouse brings it back
                self.pending_click = None;
                if self.chrome_on {
                    self.chrome_on = false;
                    self.hide_anchor = ctx.pointer_latest_pos();
                }
            }
        }
        self.unhide_on_move(&ctx);
        self.update_hover(&ctx, full);
        // Set Location is up: what's under it is drawn without the pointer
        let card_up = self.placing.is_some();
        let pointer = card_up.then(|| ctx.input_mut(|i| std::mem::take(&mut i.pointer)));
        // the swipe-away state ends once the photo has sprung back
        if self.swipe && self.swipe_live.is_none() && self.pinch_out.value > 0.999 && self.pinch_pan[1].value.abs() < 0.5 {
            self.swipe = false;
        }
        let mut moving = false;
        let [pan_x, pan_y] = &mut self.disp_pan;
        let [pp_x, pp_y] = &mut self.pinch_pan;
        let [b_x, b_y] = &mut self.band;
        for s in [
            pan_x,
            pan_y,
            pp_x,
            pp_y,
            b_x,
            b_y,
            &mut self.pinch_out,
            &mut self.disp_scale,
            &mut self.rot,
            &mut self.slide,
            &mut self.strip,
            &mut self.sidebar,
            &mut self.titlebar,
            &mut self.chrome,
            &mut self.fade,
            &mut self.strip_expand,
            &mut self.info,
            &mut self.vid_ui,
            &mut self.settings_anim,
        ] {
            moving |= s.step(dt);
        }
        self.follow_strip();
        if let Some(h) = self.hero.as_mut() {
            if self.hero_live.is_none() {
                moving |= h.t.step(dt);
            } else {
                moving = true;
            }
            if h.closing && h.t.value < 0.01 {
                self.hero = None;
                if !self.outer.is_empty() {
                    self.restore_outer();
                } else {
                    self.mode = Mode::Library;
                }
                self.fade.set(1.0);
            } else if !h.closing && h.t.settled() && self.hero_live.is_none() {
                self.hero = None;
            }
        }
        // the grid cell the viewer flies out of / back into stays empty
        // (decided after the flight's step: the frame it lands, the cell is back)
        let flying = self.hero.is_some() || (self.mode == Mode::Viewer && self.escape_bg() < 0.999);
        let hole = (flying && matches!(self.source, Source::People { .. })).then(|| self.ret_index());
        self.gallery.grid.hole = None;
        for p in self.pages.iter_mut() {
            p.grid.hole = None;
        }
        if let Some(g) = self.grid_mut(self.ret_grid) {
            g.hole = hole;
        }
        self.controls_now = false;

        match self.mode {
            Mode::Viewer if self.hero.is_some() => {
                // the grid stays underneath while the photo grows/shrinks
                self.loader.pump();
                self.schedule();
                self.draw_behind(ui, full);
                self.draw_hero(ui, full);
            }
            Mode::Viewer => {
                // pinching out to leave: the grid it returns to fades in behind
                let po = self.pinch_out.value;
                let _ = po;
                let escaping = self.escape_bg() < 0.999 && matches!(self.source, Source::People { .. });
                if escaping {
                    let (g, i) = (self.ret_grid, self.ret_index());
                    if let Some(grid) = self.grid_mut(g) {
                        grid.reveal(i);
                    }
                    self.tab = self.ret_tab;
                    self.draw_behind(ui, full);
                    ui.painter().rect_filled(full, 0.0, BG.gamma_multiply(self.escape_bg()));
                } else {
                    ui.painter().rect_filled(full, 0.0, BG);
                }
                self.viewer(&ctx, ui, full);
            }
            Mode::Library => self.library(ui, full),
        }
        // a snap left (its flight home or the slide over): not hidden any more
        if self.hero.is_none() {
            let cur = (self.mode == Mode::Viewer).then(|| self.current().cloned()).flatten();
            if self.mode == Mode::Library || (self.slide_live.is_none() && self.slide.value.abs() < 0.5) {
                self.loader.leave_plain(cur.as_deref());
            }
        }
        // back in the library: full-size photos (up to 5, each up to
        // 8192 px) leave the GPU instead of waiting for the next viewer
        if self.mode == Mode::Library && self.hero.is_none() && self.outer.is_empty() && !self.loader.is_empty() {
            self.loader.retain(&[]);
        }
        // controls not drawn this frame start from transparent next time
        if !self.controls_now {
            self.vid_ui.set(0.0);
        } else {
            self.bar_ghost = self.bar_shown;
        }
        self.controls_prev = self.controls_now;
        let f = self.fade.value.clamp(0.0, 1.0);
        if f < 0.999 {
            let c = if self.mode == Mode::Viewer { BG } else { CHROME };
            ui.painter().rect_filled(full, 0.0, c.gamma_multiply(1.0 - f));
        }
        // (over Set Location they are drawn after it)
        if !card_up {
            self.titlebar(&ctx, ui, full);
            self.resize_edges(&ctx, ui);
        }
        self.grid_lift(&ctx);
        self.grid_peek(ui, full);
        self.check_fast(&ctx);
        if self.fast.is_some() && self.mode == Mode::Viewer {
            // a small "2x" while it lasts
            let r = Rect::from_center_size(Pos2::new(full.center().x, full.top() + 64.0), Vec2::new(64.0, 28.0));
            let p = ui.painter();
            p.rect_filled(r, 14.0, Color32::from_black_alpha(150));
            // "2x" and two small triangles (the bold font has no glyph for
            // them), centred as one group
            let g = p.layout_no_wrap("2x".into(), FontId::new(crate::theme::TEXT_BODY, FontFamily::Name("bold".into())), Color32::WHITE);
            let (gap, w, h) = (6.0, 7.0, 9.0);
            let x = r.center().x - (g.size().x + gap + w * 2.0) / 2.0;
            let tx = x + g.size().x + gap;
            p.galley(Pos2::new(x, r.center().y - g.size().y / 2.0), g, Color32::WHITE);
            for k in 0..2 {
                let l = tx + k as f32 * w;
                let pts = vec![Pos2::new(l, r.center().y - h / 2.0), Pos2::new(l + w, r.center().y), Pos2::new(l, r.center().y + h / 2.0)];
                p.add(Shape::convex_polygon(pts, Color32::WHITE, Stroke::NONE));
            }
        }
        self.settings_flyout(ui, full);
        self.health_flyout(ui, full);
        self.draw_picker(ui, full);
        self.draw_date_flyout(ui, full);
        self.draw_pin_pad(ui, full);
        self.dedupe_dialog(ui, full);
        self.scan_dialog(ui, full);
        self.sel_delete_dialog(ui, full);
        self.delete_dialog(ui, full);
        if let Some(pointer) = pointer {
            ctx.input_mut(|i| i.pointer = pointer);
        }
        self.place_card(ui, full);
        if card_up {
            self.titlebar(&ctx, ui, full);
            self.resize_edges(&ctx, ui);
        }
        self.draw_toast(ui, full, &ctx);
        // a hover preview no grid drew this frame stops
        crate::grid::preview_tick(&ctx);

        let live = self.slide_live.is_some()
            || self.strip_live.is_some()
            || self.scrubbing()
            || self.controls.scrubbing()
            || self.tp.as_ref().is_some_and(|t| t.active());
        if moving || live || self.pan_vel != Vec2::ZERO {
            ctx.request_repaint();
        } else if self.mode == Mode::Viewer && self.skimming() {
            // decodes / video start once the skimming settles
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if self.pending_click.is_some() {
            ctx.request_repaint_after(Duration::from_millis(30));
        }
        // text fields' Ctrl+C / Ctrl+X: onto the system clipboard here
        let copied: Vec<String> = ctx.output(|o| o.commands.iter().filter_map(|c| if let egui::OutputCommand::CopyText(t) = c { Some(t.clone()) } else { None }).collect());
        for t in copied {
            crate::clip::set_text(&t);
        }
        // an update waits while anything is running
        #[cfg(windows)]
        {
            let on = self.at_work();
            self.busy_mark.set(on);
        }
    }
}

thread_local! {
    /// What was done on the window's thread this frame (for the slow-frame log).
    static FRAME_WORK: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Notes work done this frame, for the slow-frame log (once per kind).
/// What follows a write to library.db once it's done (see `writer.rs`).
pub(crate) enum AfterWrite {
    /// People changed on these items: People, the gallery and the info card
    /// read them again.
    People { paths: Vec<PathBuf> },
    /// Items went into or out of the Locked Folder.
    Locked,
    /// Items went into or out of the Trash.
    Binned,
    /// A library folder was hidden (`on`) or shown.
    Hidden { root: i64, on: bool },
    /// The viewer's item (opened from Explorer) into the Trash by its path:
    /// its id once found (none: not in the library, so the Recycle Bin).
    BinPath { spot: Spot, motion: Option<PathBuf>, id: std::sync::Arc<std::sync::Mutex<Option<i64>>>, step: u64 },
}

/// A viewer delete finished on its worker.
pub(super) struct Deleted {
    path: PathBuf,
    /// A Live Photo's motion half, and how deleting it went.
    motion: Option<(PathBuf, Result<Vec<PathBuf>, String>)>,
    /// Every file moved to the Recycle Bin (with its Takeout .json).
    result: Result<Vec<PathBuf>, String>,
    snap: Vec<tv_core::db::RowSnap>,
}

/// (its receiver, the item's place in the list, and its step in the history)
type DeleteJob = (Receiver<Deleted>, usize, Option<(i64, String)>, Option<ThumbKey>, u64);

/// Threads writing files that no field of `App` follows.
static WORKING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Held by such a thread while it works.
pub(crate) struct Working(egui::Context);

impl Working {
    pub(crate) fn new(ctx: &egui::Context) -> Self {
        WORKING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Working(ctx.clone())
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        WORKING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        // a frame that sees it gone
        self.0.request_repaint();
    }
}

/// A libmpv player, noted for the slow-frame log (making one loads the
/// DLL the first time, unless it was preloaded).
pub(crate) fn new_player(ctx: &egui::Context) -> Result<tv_video::VideoPlayer, String> {
    frame_note("video player made");
    tv_video::VideoPlayer::new(ctx)
}

/// This worker thread yields to the window (slow work that may run long).
pub(crate) fn background_thread() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

pub(crate) fn frame_note(what: &'static str) {
    FRAME_WORK.with(|w| {
        let mut w = w.borrow_mut();
        if !w.contains(&what) {
            w.push(what);
        }
    });
}

/// The app's memory in use (working set), in MB.
fn mem_mb() -> u64 {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut m: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        m.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut m, m.cb) != 0 {
            return (m.WorkingSetSize / (1 << 20)) as u64;
        }
    }
    0
}

/// A frame that took long (over 50 ms: a visible stutter) leaves a line in
/// data\slow-frames.log: when, how long, how much of it the background
/// results took to take in, and what was running.
struct SlowFrame {
    t0: std::time::Instant,
    pumps: Option<Duration>,
    log: PathBuf,
    busy: String,
}

impl SlowFrame {
    fn start(log: PathBuf, busy: String) -> Self {
        SlowFrame { t0: std::time::Instant::now(), pumps: None, log, busy }
    }
}

impl Drop for SlowFrame {
    fn drop(&mut self) {
        let ms = self.t0.elapsed().as_secs_f64() * 1000.0;
        if ms < 50.0 {
            FRAME_WORK.with(|w| w.borrow_mut().clear());
            return;
        }
        use std::io::Write;
        // kept small: started over past 1 MB
        if std::fs::metadata(&self.log).is_ok_and(|m| m.len() > 1 << 20) {
            let _ = std::fs::remove_file(&self.log);
        }
        let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.log) else { return };
        let pumps = self.pumps.map_or("-".to_string(), |d| format!("{:.0}", d.as_secs_f64() * 1000.0));
        let did = FRAME_WORK.with(|w| std::mem::take(&mut *w.borrow_mut()));
        let did = if did.is_empty() { "-".to_string() } else { did.join(", ") };
        let _ = writeln!(
            f,
            "{}  frame {ms:.0} ms  (taking in results {pumps} ms)  running: {}  this frame: {did}  memory: {} MB",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            self.busy,
            mem_mb()
        );
    }
}

impl App {
    /// Is anything running that closing the app would cut short (or lose)?
    /// An update waits for it.
    fn at_work(&self) -> bool {
        // the library, its scans and clean-ups
        self.scan_rx.is_some()
            || self.map_rx.is_some()
            || self.health_rx.is_some()
            || self.dedupe_rx.is_some()
            || self.dupes_rx.is_some()
            || self.remove_rx.is_some()
            || self.sel_del_rx.is_some()
            || !self.del_rx.is_empty()
            || !self.after_write.is_empty()
            || self.thumbs_build.is_some()
            // smart features
            || self.face_named_rx.is_some()
            || self.ai.job.is_some()
            || self.ai.auto_rx.is_some()
            || self.ai.auto_undo_rx.is_some()
            || self.ai.detect_rx.is_some()
            || self.ai_data_busy()
            // files being written
            || self.meta.busy()
            || !self.frames_pending.is_empty()
            || !self.strip_turns.is_empty()
            // duplicates, copies and exports, undo and redo of file changes
            || WORKING.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    /// Media facts: what arrived, what's still unread, and whether the person
    /// is too busy for the disk to be.
    fn pump_facts(&mut self, ctx: &egui::Context) {
        self.facts.pump();
        if !self.gallery.items.is_empty() {
            let items = self.gallery.items.clone();
            self.facts.want(ctx, &items);
        }
        let playing = self.video.as_ref().is_some_and(|v| {
            let st = v.state();
            st.loaded && !st.paused && !st.eof
        });
        let moved = self.tp_scroll.vel != Vec2::ZERO || ctx.input(|i| i.pointer.any_down() || i.events.iter().any(|e| matches!(e, egui::Event::MouseWheel { .. } | egui::Event::Touch { .. })));
        self.facts.watch(self.mode == Mode::Viewer || playing, moved, self.gallery.grid.scroll());
    }

    /// What's working in the background now (for the slow-frame log).
    fn busy_names(&self) -> String {
        let mut v = Vec::new();
        if self.scan_rx.is_some() {
            v.push("library scan");
        }
        if self.ai.job.is_some() {
            v.push("smart features job");
        }
        if self.ai.auto_rx.is_some() {
            v.push("auto-add");
        }
        if self.thumbs_build.is_some() {
            v.push("thumbnail build");
        }
        if self.dupes_rx.is_some() || self.dedupe_rx.is_some() {
            v.push("duplicates");
        }
        if self.lib_started && self.gallery.is_loading() {
            v.push("library loading");
        }
        if !self.del_rx.is_empty() {
            v.push("delete");
        }
        if !self.after_write.is_empty() {
            v.push("library write");
        }
        if self.video.is_some() {
            v.push("video");
        }
        if v.is_empty() {
            "nothing".into()
        } else {
            v.join(", ")
        }
    }
}

//! Face review: faces found by Auto Detect Faces (or every unconfirmed
//! face, from Settings), on a page like a person's: the shared page grid,
//! each cell zoomed in on its face, grouped by who they look like under a
//! name pill that opens like a month (one row each until then). Picked
//! (ticked) means "is them": untick the ones that aren't and Confirm.
//! Unknown faces that look alike are grouped under "Add more": type a name
//! (someone new, or someone already in People) and Add. Hold a cell to see
//! the whole photo. The picker page's Suggested shows the same for one
//! person (their guessed faces), its Add confirming them.

use super::history::{FaceOp, FaceStep, PeopleStep};
use super::pages::PageKind;
use super::*;
use crate::grid::GroupHead;
use std::sync::Arc;
use tv_ai::store;
use tv_people::MediaRef;

/// A photo's faces: its ident, and each face's id and box.
type PhotoFaces = (String, Vec<(i64, [f32; 4])>);

/// The "Add more" header's key: the unknown groups open under it.
const ADD_MORE: i64 = i64::MIN + 2;

#[derive(Clone)]
pub(super) struct RFace {
    pub id: i64,
    /// Its cell's id in the grid (the face first shown there: a different
    /// face of the photo picked for it keeps the cell).
    pub cell: i64,
    pub media: String,
    pub rect: [f32; 4],
    pub guess: Option<String>,
    pub cluster: Option<i64>,
    /// How close the guess is (cosine to the person's faces).
    pub sim: Option<f32>,
}

/// A guess's closeness as an accuracy rating, 0.0-10.0: a cosine of 0.20
/// (no likeness) is 0, 0.70 and up (as sure as matching gets) is 10.
pub(super) fn accuracy(sim: f32) -> f32 {
    ((sim - 0.20) / 0.50 * 10.0).clamp(0.0, 10.0)
}

/// A group on the page: faces guessed as one person, or alike unknown faces.
#[derive(Clone)]
enum Group {
    Guess(String, Vec<RFace>),
    Unknown(i64, Vec<RFace>),
}

impl Group {
    fn faces(&self) -> &[RFace] {
        match self {
            Group::Guess(_, v) | Group::Unknown(_, v) => v,
        }
    }

    /// The grid's key for its section (stable while it's on screen).
    fn key(&self) -> i64 {
        match self {
            // a guess group: its first face, so names never clash with clusters
            Group::Guess(_, v) => v.first().map(|f| f.id).unwrap_or(0) * 2,
            Group::Unknown(k, _) => k * 2 + 1,
        }
    }
}

#[derive(Default)]
pub(super) struct FaceReview {
    pub faces: Vec<RFace>,
    /// Names typed for groups of unknown faces.
    names: HashMap<i64, String>,
    /// The group whose name field shows people's names to pick from.
    ac: Option<i64>,
    rx: Option<Receiver<Vec<RFace>>>,
    pub loading: bool,
    /// The page it is shown on (its id; 0: none).
    pub page: u64,
    /// Only this person's guessed faces (the picker's Suggested).
    pub only: Option<String>,
    /// The grid's sections in order: a group, or None for "Add more".
    heads: Vec<Option<Group>>,
    /// Columns the sections were cut to (a closed group shows one row).
    cols: usize,
    /// Faces unticked ("not them"); every other face counts as ticked,
    /// shown or not (a closed group shows only its first row).
    off: std::collections::HashSet<i64>,
    /// Holding a cell: the photo it is of, where the cell is, its face; and
    /// how far the whole photo has grown out of it (0..1).
    peek: Option<(MediaRef, Rect, [f32; 4])>,
    peek_t: f32,
    /// The held cell (its id), and whether one was held last frame.
    peek_cell: i64,
    peek_held: bool,
    /// The other faces in the held photo (its ident; id, box), read when held.
    others: Option<PhotoFaces>,
    others_rx: Option<Receiver<PhotoFaces>>,
    /// The other face the pointer is over (released there: it's them).
    peek_pick: Option<(i64, [f32; 4])>,
    /// Which faces it was asked for (None: all), to read them again.
    ids: Option<Vec<i64>>,
    /// Read again after naming (the guesses may have changed).
    refresh: Option<Receiver<Vec<RFace>>>,
    /// The next read says nothing about new faces (an Undo's).
    pub quiet: bool,
}

impl FaceReview {
    pub fn new() -> Self {
        FaceReview::default()
    }
}

/// A rounded button in the accent colour (the picker's Add): true when clicked.
#[allow(clippy::too_many_arguments)]
pub(super) fn accent_btn(ui: &mut egui::Ui, p: &egui::Painter, r: Rect, label: &str, on: bool, accent: Color32, id: egui::Id, a: f32) -> bool {
    let g = p.layout_no_wrap(label.to_string(), FontId::new(crate::theme::TEXT_LABEL, FontFamily::Name("bold".into())), Color32::WHITE);
    let resp = ui.interact(r, id, if on { Sense::click() } else { Sense::hover() });
    let bg = if !on { crate::theme::OFF } else { tv_people::deep(accent, resp.hovered()) };
    p.rect_filled(r.translate(Vec2::new(0.0, 1.5)), r.height() / 2.0, Color32::from_black_alpha((60.0 * a) as u8));
    p.rect_filled(r, r.height() / 2.0, bg.gamma_multiply(a));
    p.galley(r.center() - g.size() / 2.0, g, if on { Color32::WHITE } else { Color32::from_gray(120) }.gamma_multiply(a));
    on && resp.clicked()
}

/// Width of a button with `label` (bold, as `accent_btn`).
pub(super) fn btn_width(p: &egui::Painter, label: &str) -> f32 {
    p.layout_no_wrap(label.to_string(), FontId::new(crate::theme::TEXT_LABEL, FontFamily::Name("bold".into())), Color32::WHITE).size().x + 40.0
}

impl App {
    /// The page the review is shown on, if it's still open.
    pub(super) fn faces_page(&self) -> Option<usize> {
        let id = self.face_review.page;
        self.pages.iter().rposition(|p| p.id == id && id != 0 && !p.sheet.closing())
    }

    /// `ids`: these faces; None: every face not confirmed yet.
    /// `from_settings`: closing the page goes back to Settings.
    pub(super) fn open_face_review(&mut self, ids: Option<Vec<i64>>, from_settings: bool) {
        // this launch's auto-add may run now (`pump_auto_add`)
        self.ai.review_opened = true;
        // one faces page at a time
        for p in self.pages.iter_mut().filter(|p| matches!(p.kind, PageKind::Faces { .. })) {
            p.sheet.close();
        }
        let over_viewer = self.mode == Mode::Viewer;
        let i = self.push_page(PageKind::Faces { from_settings }, Arc::from(Vec::new()), Fit::Full, over_viewer);
        let g = &mut self.pages[i].grid;
        g.start_picking();
        g.peek_hold = true;
        g.no_sel_ui = true;
        g.dim_off = true;
        // some photos' faces: the new faces open too (not tucked into "Add more")
        if ids.is_some() {
            g.expanded.insert((ADD_MORE, 0));
        }
        let id = self.pages[i].id;
        self.load_review(ids, id, None);
    }

    /// The picker page's Suggested: that person's guessed faces, in the
    /// same page (its own grid set aside until Manual Selection).
    pub(super) fn suggest_faces(&mut self, page: usize, name: &str) {
        let Some(p) = self.pages.get_mut(page) else { return };
        let opts = GridOpts { chevrons: false, top_pad: 64.0, pullable: true, bg: crate::sheet::COLOR, context_label: None, tools: false };
        let mut g = MediaGrid::new("page-suggest", opts);
        g.start_picking();
        g.peek_hold = true;
        g.dim_off = true;
        g.pin_drop = 44.0;
        g.interactive = p.grid.interactive;
        let manual = std::mem::replace(&mut p.grid, g);
        if let PageKind::Pick { other, suggest, .. } = &mut p.kind {
            *other = Some(Box::new(manual));
            *suggest = true;
        }
        let id = p.id;
        self.load_review(None, id, Some(name.to_string()));
    }

    /// Back from Suggested to the picker's own grid, as it was.
    pub(super) fn manual_faces(&mut self, page: usize) {
        let Some(p) = self.pages.get_mut(page) else { return };
        if let PageKind::Pick { other, suggest, .. } = &mut p.kind {
            if let Some(g) = other.take() {
                p.grid = *g;
            }
            *suggest = false;
        }
        if self.face_review.page == p.id {
            self.face_review = FaceReview::default();
        }
    }

    /// Read the faces to review (in the background) for the page `page_id`.
    fn load_review(&mut self, ids: Option<Vec<i64>>, page_id: u64, only: Option<String>) {
        let rx = self.read_review(ids.clone(), only.clone());
        self.face_review = FaceReview { rx: Some(rx), loading: true, page: page_id, only, ids, ..Default::default() };
    }

    /// The faces nobody has named (only `ids`; only those guessed as `only`),
    /// read in the background.
    fn read_review(&self, ids: Option<Vec<i64>>, only: Option<String>) -> Receiver<Vec<RFace>> {
        let (data, ctx) = (self.data_dir.clone(), self.ctx.clone());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let Ok(c) = store::open(&data) else { return };
            let rows = store::faces_where(&c, "name IS NULL", &[]).unwrap_or_default();
            let want: Option<std::collections::HashSet<i64>> = ids.map(|v| v.into_iter().collect());
            let off = crate::library::hidden_media(&data.join("library.db")).idents;
            let out: Vec<RFace> = rows
                .into_iter()
                .filter(|f| !off.contains(&f.media))
                .filter(|f| want.as_ref().is_none_or(|w| w.contains(&f.id)))
                .filter(|f| only.as_ref().is_none_or(|n| f.guess.as_deref() == Some(n.as_str())))
                .map(|f| RFace { id: f.id, cell: f.id, media: f.media, rect: f.rect, guess: f.guess, cluster: f.cluster, sim: f.sim })
                .collect();
            let _ = tx.send(out);
            ctx.request_repaint();
        });
        rx
    }

    /// A folder was hidden or shown: the open review and the picker's
    /// suggestion counts are read again.
    pub(super) fn reread_faces(&mut self) {
        if self.face_review.page != 0 && self.pages.iter().any(|p| p.id == self.face_review.page) {
            self.face_review.quiet = true;
            self.face_review.refresh = Some(self.read_review(self.face_review.ids.clone(), self.face_review.only.clone()));
        }
        let picks: Vec<String> = self.pages.iter().filter_map(|p| match &p.kind {
            PageKind::Pick { name, .. } => Some(name.clone()),
            _ => None,
        }).collect();
        for n in picks {
            self.count_suggestions(&n);
        }
    }

    /// How many faces are guessed as `name` and not yet confirmed (counted in
    /// the background into `sugg_left`).
    pub(super) fn count_suggestions(&mut self, name: &str) {
        let (data, ctx, name) = (self.data_dir.clone(), self.ctx.clone(), name.to_string());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let off = crate::library::hidden_media(&data.join("library.db")).idents;
            let n = store::open(&data).ok().and_then(|c| store::faces_where(&c, "name IS NULL AND guess = ?1", &[&name]).ok()).map_or(0, |v| v.iter().filter(|f| !off.contains(&f.media)).count());
            let _ = tx.send((name, n));
            ctx.request_repaint();
        });
        self.sugg_rx = Some(rx);
    }

    fn review_groups(faces: &[RFace]) -> Vec<Group> {
        let mut guessed: Vec<(String, Vec<RFace>)> = Vec::new();
        let mut unknown: Vec<(i64, Vec<RFace>)> = Vec::new();
        for f in faces {
            if let Some(g) = &f.guess {
                match guessed.iter_mut().find(|x| &x.0 == g) {
                    Some(x) => x.1.push(f.clone()),
                    None => guessed.push((g.clone(), vec![f.clone()])),
                }
            } else {
                let k = f.cluster.unwrap_or(-f.id);
                match unknown.iter_mut().find(|x| x.0 == k) {
                    Some(x) => x.1.push(f.clone()),
                    None => unknown.push((k, vec![f.clone()])),
                }
            }
        }
        guessed.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
        unknown.sort_by_key(|u| std::cmp::Reverse(u.1.len()));
        guessed.into_iter().map(|(n, v)| Group::Guess(n, v)).chain(unknown.into_iter().map(|(k, v)| Group::Unknown(k, v))).collect()
    }

    /// The page's grid shows the faces left to review (gliding from how it
    /// was): each group's first row, or all of it once its pill is opened;
    /// the unknown groups under "Add more".
    pub(super) fn review_sync(&mut self, now: f64) {
        let Some(pi) = self.faces_page() else { return };
        self.review_capture(pi);
        let by_ident: HashMap<&str, &MediaRef> = self.gallery.items.iter().map(|m| (m.ident.as_str(), m)).collect();
        // faces of photos no longer in the library aren't shown
        let faces: Vec<RFace> = self.face_review.faces.iter().filter(|f| by_ident.contains_key(f.media.as_str())).cloned().collect();
        let groups = Self::review_groups(&faces);
        let single = self.face_review.only.is_some();
        let grid = &mut self.pages[pi].grid;
        let cols = match grid.cols() {
            0 => 6,
            c => c,
        };
        self.face_review.cols = cols;
        let mut items = Vec::with_capacity(faces.len());
        let mut boxes = HashMap::with_capacity(faces.len());
        let mut tags = HashMap::new();
        let mut heads = Vec::with_capacity(groups.len() + 1);
        let mut order: Vec<Option<Group>> = Vec::with_capacity(groups.len() + 1);
        let more_open = grid.expanded.contains(&(ADD_MORE, 0));
        let unknown = groups.iter().filter(|g| matches!(g, Group::Unknown(..))).count();
        let mut more_done = false;
        for g in &groups {
            if let Group::Unknown(..) = g {
                if !more_done {
                    // the unknown groups wait inside "Add more" at the end
                    more_done = true;
                    heads.push(GroupHead { len: 0, key: ADD_MORE, label: format!("Add more  {}", tv_people::thousands(unknown as u32)), chevron: true });
                    order.push(None);
                }
                if !more_open {
                    continue;
                }
            }
            let all = g.faces();
            let open = single || grid.expanded.contains(&(g.key(), 0));
            let shown = if open { all.len() } else { all.len().min(cols) };
            for f in &all[..shown] {
                // a cell a face: its id is the cell's
                let mut m = (*by_ident[f.media.as_str()]).clone();
                m.id = f.cell;
                boxes.insert(f.cell, f.rect);
                if let (Some(s), true) = (f.sim.filter(|_| f.guess.is_some() || single), self.ai.show_acc) {
                    tags.insert(f.cell, format!("{:.1}", accuracy(s)));
                }
                items.push(m);
            }
            let who = match g {
                Group::Guess(name, _) => name.clone(),
                Group::Unknown(..) => "Someone new".to_string(),
            };
            let label = format!("{who}  {}", tv_people::thousands(all.len() as u32));
            heads.push(GroupHead { len: shown, key: g.key(), label, chevron: !single && all.len() > cols });
            order.push(Some(g.clone()));
        }
        // ticked unless set aside
        for m in &items {
            if self.face_review.off.contains(&m.id) {
                grid.selected.remove(&m.id);
            } else {
                grid.selected.insert(m.id);
            }
        }
        grid.faces = Some(Arc::new(boxes));
        grid.corner_tags = (!tags.is_empty()).then(|| Arc::new(tags));
        if single {
            // one person (the picker's Suggested): no name pill, by month
            items.sort_by(|a, b| b.taken.cmp(&a.taken).then(a.id.cmp(&b.id)));
            grid.set_items_dated(items.into(), now);
        } else {
            grid.set_groups(items.into(), heads, now);
        }
        self.face_review.heads = order;
    }

    /// What is ticked on the page now, into `off` (faces not shown keep theirs).
    fn review_capture(&mut self, pi: usize) {
        // (grid ids are cells)
        let Some(p) = self.pages.get(pi) else { return };
        if p.id != self.face_review.page {
            return;
        }
        for m in p.grid.items().iter() {
            if p.grid.selected.contains(&m.id) {
                self.face_review.off.remove(&m.id);
            } else {
                self.face_review.off.insert(m.id);
            }
        }
    }

    /// A pill was clicked: that person's faces (or "Add more") open or close.
    pub(super) fn faces_toggle(&mut self, page: usize, ym: (i64, u32), now: f64) {
        self.review_capture(page);
        if let Some(p) = self.pages.get_mut(page) {
            if !p.grid.expanded.remove(&ym) {
                p.grid.expanded.insert(ym);
            }
        }
        self.review_sync(now);
    }

    /// The suggested faces ticked on the picker page: they are that person
    /// (the unticked aren't). True when there were any.
    pub(super) fn confirm_suggested(&mut self, page: usize) -> bool {
        let Some(name) = self.face_review.only.clone() else { return false };
        self.review_capture(page);
        let off = &self.face_review.off;
        let on: Vec<RFace> = self.face_review.faces.iter().filter(|f| !off.contains(&f.cell)).cloned().collect();
        let not_them: Vec<(i64, String)> = self.face_review.faces.iter().filter(|f| off.contains(&f.cell)).map(|f| (f.id, name.clone())).collect();
        if on.is_empty() && not_them.is_empty() {
            return false;
        }
        self.name_faces(&on, &name, &not_them);
        // (until it has looked again: maybe more of them now)
        self.face_review.loading = true;
        true
    }

    /// The review's own parts, drawn over its page's grid: the count, each
    /// group's buttons beside its pill, and the held cell's photo.
    pub(super) fn faces_page_ui(&mut self, ui: &mut egui::Ui, pi: usize, area: Rect, canvas: Rect, interactive: bool) {
        let now = ui.input(|i| i.time);
        let Some(page) = self.pages.get(pi) else { return };
        if page.id != self.face_review.page || page.sheet.closing() {
            return;
        }
        if let Some(rx) = &self.face_review.rx {
            if let Ok(v) = rx.try_recv() {
                self.face_review.rx = None;
                self.face_review.loading = false;
                self.face_review.faces = v;
                self.review_sync(now);
            }
        }
        if let Some(Ok(v)) = self.face_review.refresh.as_ref().map(|rx| rx.try_recv()) {
            self.face_review.refresh = None;
            self.face_review.loading = false;
            // faces already shown keep their cells (and ticks)
            let cells: HashMap<i64, i64> = self.face_review.faces.iter().map(|f| (f.id, f.cell)).collect();
            let mut added = v.iter().filter(|f| !cells.contains_key(&f.id)).count();
            if std::mem::take(&mut self.face_review.quiet) {
                added = 0;
            }
            self.face_review.faces = v.into_iter().map(|mut f| {
                if let Some(c) = cells.get(&f.id) {
                    f.cell = *c;
                }
                f
            }).collect();
            self.review_sync(now);
            match self.face_review.only.clone() {
                // their suggestions all done: back to picking by hand
                Some(name) if self.face_review.faces.is_empty() => {
                    self.sugg_left.insert(name, 0);
                    self.manual_faces(pi);
                    return;
                }
                Some(name) if added > 0 => self.toast(format!("{} more suggestion{} for {name}", added, if added == 1 { "" } else { "s" })),
                None if added > 0 => self.toast(format!("{} new suggestion{}", added, if added == 1 { "" } else { "s" })),
                _ => {}
            }
        }
        // a pinch changed the columns: one row a closed group again
        let page = &self.pages[pi];
        let cols = page.grid.cols();
        if cols > 0 && cols != self.face_review.cols && !page.grid.zooming() && !self.face_review.loading {
            self.review_sync(now);
        }
        self.review_capture(pi);
        let page = &self.pages[pi];
        let single = self.face_review.only.clone();
        let clip = area.intersect(canvas);
        let painter = ui.painter_at(clip);
        let sc = page.grid.scroll();
        let n = self.face_review.faces.len();
        let k = tv_people::thousands(n as u32);
        match &single {
            None => {
                // the title, then how many (scrolls with the content)
                let y = area.top() + 22.0 - sc;
                painter.text(Pos2::new(area.center().x, y), Align2::CENTER_CENTER, "Faces", FontId::new(crate::theme::TEXT_TITLE, FontFamily::Name("bold".into())), Color32::from_gray(235));
                let sub = if self.face_review.loading {
                    "Loading\u{2026}".to_string()
                } else if n == 1 {
                    "1 face".to_string()
                } else {
                    format!("{k} faces")
                };
                painter.text(Pos2::new(area.center().x, y + 22.0), Align2::CENTER_CENTER, sub, FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(140));
            }
            Some(name) if n == 0 => {
                let what = if self.face_review.loading { "Looking for suggestions\u{2026}".to_string() } else { format!("No suggestions for {name} right now") };
                painter.text(area.center(), Align2::CENTER_CENTER, what, FontId::proportional(crate::theme::TEXT_LABEL), Color32::from_gray(130));
            }
            Some(_) => {}
        }

        // ---- each group's buttons, at the ends of its pill's row
        let heads = if single.is_some() { Vec::new() } else { page.grid.head_rects.clone() };
        let order = self.face_review.heads.clone();
        let off = self.face_review.off.clone();
        let accent = self.accent;
        let mut confirm: Option<(Vec<RFace>, String)> = None;
        let mut not_them: Vec<(i64, String)> = Vec::new();
        let mut skip: Vec<i64> = Vec::new();
        for (s, hr) in heads {
            let Some(Some(g)) = order.get(s) else { continue };
            let head = Rect::from_min_max(Pos2::new(hr.left(), hr.bottom() - 40.0), Pos2::new(hr.right(), hr.bottom() - 6.0));
            if !head.intersects(clip) {
                continue;
            }
            let on: Vec<RFace> = g.faces().iter().filter(|f| !off.contains(&f.cell)).cloned().collect();
            match g {
                Group::Guess(name, faces) => {
                    // Confirm Selection at the left: the ticked ones (shown or not)
                    // are them, the rest aren't (none ticked: none of them are)
                    let label = "Confirm Selection";
                    let br = Rect::from_min_size(Pos2::new(head.left(), head.center().y - 17.0), Vec2::new(btn_width(&painter, label), 34.0));
                    if accent_btn(ui, &painter, br, label, interactive, accent, egui::Id::unique(("fp_ok", g.key())), 1.0) {
                        not_them.extend(faces.iter().filter(|f| off.contains(&f.cell)).map(|f| (f.id, name.clone())));
                        confirm = Some((on.clone(), name.clone()));
                    }
                }
                Group::Unknown(kk, faces) => {
                    // [name    ] Add at the left; Skip at the right
                    let typed = self.face_review.names.get(kk).map(|s| s.trim().to_string()).unwrap_or_default();
                    let field = Rect::from_min_size(Pos2::new(head.left(), head.center().y - 16.0), Vec2::new(((head.width() - 200.0) / 2.0 - 90.0).clamp(80.0, 190.0), 32.0));
                    let ar = Rect::from_min_size(Pos2::new(field.right() + 8.0, head.center().y - 17.0), Vec2::new(btn_width(&painter, "Add"), 34.0));
                    let add = accent_btn(ui, &painter, ar, "Add", interactive && !typed.is_empty() && !on.is_empty(), accent, egui::Id::unique(("fp_add", *kk)), 1.0);
                    let sw = painter.layout_no_wrap("Skip".to_string(), FontId::proportional(crate::theme::TEXT_BODY), Color32::WHITE).size().x + 22.0;
                    let sr = Rect::from_min_max(Pos2::new(head.right() - sw, head.top() + 2.0), Pos2::new(head.right(), head.bottom() - 2.0));
                    if flyout_btn(ui, &painter, sr, "Skip", FontId::proportional(crate::theme::TEXT_BODY), 1.0, interactive, egui::Id::unique(("fp_skip", *kk)), "") {
                        skip.extend(faces.iter().map(|f| f.id));
                    }
                    painter.rect_filled(field, 8.0, Color32::from_white_alpha(14));
                    let mut s = self.face_review.names.get(kk).cloned().unwrap_or_default();
                    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(field.shrink2(Vec2::new(10.0, 6.0))));
                    child.set_clip_rect(clip);
                    let te = egui::TextEdit::singleline(&mut s)
                        .id(egui::Id::unique(("fp_name", *kk)))
                        .frame(egui::Frame::NONE)
                        .hint_text("Name")
                        .font(FontId::proportional(crate::theme::TEXT_BODY))
                        .text_color(Color32::from_gray(235))
                        .interactive(interactive)
                        .desired_width(field.width() - 20.0);
                    let resp = child.add(te);
                    let entered = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    self.face_review.names.insert(*kk, s);
                    // typing: the people (hidden ones too) whose names match, under
                    // the field; picking one names the ticked faces them
                    if resp.has_focus() {
                        self.face_review.ac = Some(*kk);
                    } else if self.face_review.ac == Some(*kk) && !ui.input(|i| i.pointer.any_down() || i.pointer.any_released()) {
                        self.face_review.ac = None;
                    }
                    if self.face_review.ac == Some(*kk) && !typed.is_empty() {
                        let q = typed.to_lowercase();
                        let mut hits: Vec<(String, bool)> = self
                            .people
                            .people()
                            .iter()
                            .map(|p| (p.name.clone(), false))
                            .chain(self.people.hidden_people().iter().map(|p| (p.name.clone(), true)))
                            .filter(|(n, _)| n.to_lowercase().contains(&q))
                            .collect();
                        // names starting with it first
                        hits.sort_by_key(|(n, _)| !n.to_lowercase().starts_with(&q));
                        hits.truncate(6);
                        if !hits.is_empty() {
                            let fp = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique(("fp_ac_layer", *kk))));
                            let w = field.width().max(200.0);
                            let list = Rect::from_min_size(Pos2::new(field.left(), field.bottom() + 4.0), Vec2::new(w, hits.len() as f32 * 30.0 + 8.0));
                            fp.rect_filled(list.translate(Vec2::new(0.0, 2.0)), 10.0, Color32::from_black_alpha(70));
                            fp.rect_filled(list, 10.0, crate::theme::RAISED);
                            for (j, (n, hidden)) in hits.iter().enumerate() {
                                let row = Rect::from_min_size(Pos2::new(list.left() + 4.0, list.top() + 4.0 + j as f32 * 30.0), Vec2::new(w - 8.0, 30.0));
                                let rr = ui.interact(row, egui::Id::unique(("fp_ac", *kk, j)), Sense::click());
                                if rr.hovered() {
                                    fp.rect_filled(row, 7.0, Color32::from_white_alpha(20));
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                let gray = if *hidden { 150 } else { 235 };
                                fp.text(Pos2::new(row.left() + 10.0, row.center().y), Align2::LEFT_CENTER, n, FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(gray));
                                if *hidden {
                                    fp.text(Pos2::new(row.right() - 14.0, row.center().y), Align2::CENTER_CENTER, "\u{ED1A}", FontId::new(12.0, FontFamily::Name("icons".into())), Color32::from_gray(150));
                                }
                                if rr.clicked() && !on.is_empty() {
                                    confirm = Some((on.clone(), n.clone()));
                                    self.face_review.ac = None;
                                }
                            }
                        }
                    }
                    if (add || entered) && !typed.is_empty() && !on.is_empty() {
                        confirm = Some((on.clone(), typed));
                    }
                }
            }
        }

        // ---- holding a cell: the whole photo grows out of it
        self.face_peek(ui, pi, canvas);

        if let Some((faces, name)) = confirm {
            self.name_faces(&faces, &name, &not_them);
        } else if !skip.is_empty() {
            self.face_review.faces.retain(|f| !skip.contains(&f.id));
            self.review_sync(now);
        }
    }

    /// While a cell is held, its whole photo (uncropped) springs out of it
    /// (the cell itself empty meanwhile); let go and it shrinks back into
    /// it. Once it's out, the photo's other faces get dotted rings: let go
    /// over one and that face is the one for this cell (and this person).
    fn face_peek(&mut self, ui: &mut egui::Ui, pi: usize, canvas: Rect) {
        let now = ui.input(|i| i.time);
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        let Some(page) = self.pages.get(pi) else { return };
        let held = page.grid.peeking();
        if let Some((i, cell)) = held {
            if let Some(m) = page.grid.items().get(i).cloned() {
                let face = page.grid.faces.as_ref().and_then(|f| f.get(&m.id).copied()).unwrap_or([0.0, 0.0, 1.0, 1.0]);
                self.face_review.peek_cell = m.id;
                // the photo's other faces, read once per photo
                let have = self.face_review.others.as_ref().is_some_and(|o| o.0 == m.ident);
                if !have && self.face_review.others_rx.is_none() {
                    let (data, ident, ctx) = (self.data_dir.clone(), m.ident.clone(), ui.ctx().clone());
                    let (tx, rx) = channel();
                    std::thread::spawn(move || {
                        let v = store::open(&data).ok().and_then(|c| store::faces_where(&c, "media = ?1", &[&ident]).ok()).unwrap_or_default();
                        let _ = tx.send((ident, v.into_iter().map(|f| (f.id, f.rect)).collect()));
                        ctx.request_repaint();
                    });
                    self.face_review.others_rx = Some(rx);
                }
                self.face_review.peek = Some((m, cell, face));
            }
        }
        if let Some(rx) = &self.face_review.others_rx {
            if let Ok(o) = rx.try_recv() {
                self.face_review.others = Some(o);
                self.face_review.others_rx = None;
            }
        }
        // let go over another face: that one is them
        let released = self.face_review.peek_held && held.is_none();
        self.face_review.peek_held = held.is_some();
        if released {
            if let Some((id, rect)) = self.face_review.peek_pick.take() {
                self.review_swap(pi, self.face_review.peek_cell, id, rect);
                if let Some(pk) = self.face_review.peek.as_mut() {
                    pk.2 = rect;
                }
            }
        }
        // ease toward held / let go
        let target = if held.is_some() { 1.0 } else { 0.0 };
        let k0 = self.face_review.peek_t;
        let k = k0 + (target - k0) * (1.0 - (-dt * 14.0).exp());
        let k = if (k - target).abs() < 0.002 { target } else { k };
        self.face_review.peek_t = k;
        if k != target {
            ui.ctx().request_repaint();
        }
        // the cell stays empty while its picture is out of it
        let hide = (k > 0.0).then_some(self.face_review.peek_cell);
        if let Some(p) = self.pages.get_mut(pi) {
            p.grid.hide_cell = hide;
        }
        if k <= 0.0 {
            self.face_review.peek = None;
            self.face_review.peek_pick = None;
            return;
        }
        let Some((m, cell, face)) = self.face_review.peek.clone() else { return };
        let e = 1.0 - (1.0 - k).powi(3);
        let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("fp_peek"));
        let pp = ui.ctx().layer_painter(layer);
        pp.rect_filled(canvas, 0.0, Color32::from_black_alpha((150.0 * e) as u8));
        let side = (canvas.width().max(canvas.height()) * ui.ctx().pixels_per_point()) as u32;
        let (tex, size) = match crate::grid::hires_full(ui.ctx(), &m, side, now) {
            Some((id, size, fade)) if fade >= 1.0 => (Some(id), size),
            _ => match self.cache.get(&m.thumb) {
                Thumb::Ready { id, size, .. } => (Some(id), size),
                _ => (None, Vec2::splat(1.0)),
            },
        };
        let Some(tex) = tex else { return };
        // where it lands: the whole photo, as big as fits
        let room = canvas.shrink(32.0);
        let s = (room.width() / size.x).min(room.height() / size.y);
        let to = Rect::from_center_size(room.center(), size * s);
        // from the cell's face crop to the whole picture
        let from_uv = tv_thumbs::face_uv(face, size, cell.size());
        let full_uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        let lerp_r = |a: Rect, b: Rect| Rect::from_min_max(a.min + (b.min - a.min) * e, a.max + (b.max - a.max) * e);
        let rect = lerp_r(cell, to);
        let uv = lerp_r(from_uv, full_uv);
        let radius = (4.0 + 8.0 * e) as u8;
        pp.rect_filled(rect.translate(Vec2::new(0.0, 6.0)).expand(4.0), radius, Color32::from_black_alpha((70.0 * e) as u8));
        pp.add(Shape::Rect(RectShape::filled(rect, radius, Color32::WHITE).with_texture(tex, uv)));

        // the other faces, once it's (nearly) all out: dotted rings
        self.face_review.peek_pick = None;
        if held.is_none() || e < 0.85 {
            return;
        }
        let ring_a = ((e - 0.85) / 0.15).clamp(0.0, 1.0);
        let mine = self.face_review.faces.iter().find(|f| f.cell == self.face_review.peek_cell).map(|f| f.id);
        let Some(others) = self.face_review.others.as_ref().filter(|o| o.0 == m.ident) else { return };
        let pointer = ui.input(|i| i.pointer.latest_pos());
        let mut pick = None;
        for (id, r) in others.1.iter() {
            if Some(*id) == mine {
                continue;
            }
            let c = to.min + Vec2::new((r[0] + r[2] / 2.0) * to.width(), (r[1] + r[3] / 2.0) * to.height());
            let rad = (r[2] * to.width()).max(r[3] * to.height()) * 0.62 + 4.0;
            let over = pointer.is_some_and(|p| p.distance(c) <= rad);
            if over {
                pick = Some((*id, *r));
            }
            let col = if over { self.accent } else { Color32::WHITE };
            let st = Stroke::new(if over { 3.0 } else { 2.0 }, col.gamma_multiply(ring_a));
            // dashes round the face
            let n = 28;
            for j in 0..n {
                if j % 2 == 1 {
                    continue;
                }
                let a0 = j as f32 / n as f32 * std::f32::consts::TAU;
                let a1 = (j + 1) as f32 / n as f32 * std::f32::consts::TAU;
                let pts: Vec<Pos2> = (0..=4).map(|t| c + Vec2::angled(a0 + (a1 - a0) * t as f32 / 4.0) * rad).collect();
                pp.add(Shape::line(pts, st));
            }
            if over {
                pp.circle_filled(c, rad, self.accent.gamma_multiply(0.18 * ring_a));
            }
        }
        if !others.1.iter().any(|(id, _)| Some(*id) != mine) {
            return;
        }
        // a hint under the photo
        let hint = if pick.is_some() { "Let go to use this face" } else { "Let go over another face to use it instead" };
        let hp = Pos2::new(to.center().x, (to.bottom() + 18.0).min(canvas.bottom() - 14.0));
        let g = pp.layout_no_wrap(hint.to_string(), FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(235));
        pp.rect_filled(Rect::from_center_size(hp, g.size() + Vec2::new(24.0, 12.0)), 13.0, Color32::from_black_alpha((170.0 * ring_a) as u8));
        pp.galley(hp - g.size() / 2.0, g, Color32::from_gray(235).gamma_multiply(ring_a));
        self.face_review.peek_pick = pick;
    }

    /// The cell `cell` shows face `id` (box `rect`) instead: it is the one
    /// guessed as this person, the face it showed isn't them. Kept in
    /// ai.db at once; the cell's crop follows straight away.
    fn review_swap(&mut self, pi: usize, cell: i64, id: i64, rect: [f32; 4]) {
        let Some(i) = self.face_review.faces.iter().position(|f| f.cell == cell) else { return };
        let old = self.face_review.faces[i].clone();
        if old.id == id {
            return;
        }
        // that face shown in a cell of its own already: it moves here
        let dup = self.face_review.faces.iter().position(|f| f.id == id);
        let name = old.guess.clone().or_else(|| self.face_review.only.clone());
        self.face_review.faces[i] = RFace { id, cell, media: old.media.clone(), rect, guess: name.clone(), cluster: old.cluster, sim: Some(1.0) };
        if let Some(d) = dup {
            self.face_review.faces.remove(d);
        }
        if let Some(p) = self.pages.get_mut(pi) {
            let mut boxes: HashMap<i64, [f32; 4]> = p.grid.faces.as_ref().map(|f| (**f).clone()).unwrap_or_default();
            boxes.insert(cell, rect);
            p.grid.faces = Some(Arc::new(boxes));
        }
        if dup.is_some() {
            let now = self.ctx.input(|i| i.time);
            self.review_sync(now);
        }
        if let Some(name) = name {
            // (on its worker, noting how both rows were)
            let faces = FaceStep::new(FaceOp::Swap { old: old.id, new: id, name });
            let (f, data) = (faces.clone(), self.data_dir.clone());
            std::thread::spawn(move || {
                let _ = f.run(&data, false);
            });
            self.push_undo(Undo::People(PeopleStep { label: "Changed a suggested face".into(), changes: Vec::new(), pages: Vec::new(), notes: Default::default(), faces: Some(faces) }));
        }
    }

    /// These faces are `name`: tagged on their photos (a new person is made
    /// when nobody has that name yet), and the rest guessed again.
    fn name_faces(&mut self, faces: &[RFace], name: &str, not_them: &[(i64, String)]) {
        let ids: Vec<i64> = faces.iter().map(|f| f.id).collect();
        let medias: std::collections::HashSet<&str> = faces.iter().map(|f| f.media.as_str()).collect();
        let items: Vec<tv_people::MediaRef> = self.gallery.items.iter().filter(|m| medias.contains(m.ident.as_str())).cloned().collect();
        // an existing person's name as they spell it
        let name = self.people.people().iter().chain(self.people.hidden_people()).find(|p| p.name.eq_ignore_ascii_case(name)).map(|p| p.name.clone()).unwrap_or_else(|| name.to_string());
        let (mut step, job) = self.people_change(&items, std::slice::from_ref(&name), None);
        let gone: std::collections::HashSet<i64> = ids.iter().copied().chain(not_them.iter().map(|x| x.0)).collect();
        self.face_review.faces.retain(|f| !gone.contains(&f.id));
        let now = self.ctx.input(|i| i.time);
        self.review_sync(now);
        let msg = {
            let k = |n: usize| if n == 1 { "1 face".to_string() } else { format!("{} faces", tv_people::thousands(n as u32)) };
            match (faces.len(), not_them.len()) {
                (0, n) => format!("{} marked as not {name}", k(n)),
                (f, _) => format!("{} named {name}", k(f)),
            }
        };
        let faces = FaceStep::new(FaceOp::Named { ids, name, not_them: not_them.to_vec() });
        self.run_faces(faces.clone(), false);
        step.faces = Some(faces);
        self.toast_people(msg, step, job);
    }

    /// After naming: faces read again (Only Them, covers).
    pub(super) fn pump_face_named(&mut self) {
        if self.face_named_rx.as_ref().is_some_and(|rx| rx.try_recv().is_ok()) {
            self.face_named_rx = None;
            // Smart Features' numbers (what's learned) count again
            self.ai.counts_at = -10.0;
            if !std::mem::take(&mut self.ai.skip_auto) {
                self.auto_add_faces();
            }
            self.load_faces();
            // naming taught it more of them: the review shows what it guesses now
            if self.face_review.page != 0 && self.pages.iter().any(|p| p.id == self.face_review.page) {
                self.face_review.refresh = Some(self.read_review(self.face_review.ids.clone(), self.face_review.only.clone()));
            }
            let picks: Vec<String> = self.pages.iter().filter_map(|p| match &p.kind {
                PageKind::Pick { name, .. } => Some(name.clone()),
                _ => None,
            }).collect();
            for n in picks {
                self.count_suggestions(&n);
            }
        }
        if let Some(Ok((name, n))) = self.sugg_rx.as_ref().map(|rx| rx.try_recv()) {
            self.sugg_rx = None;
            self.sugg_left.insert(name, n);
        }
    }
}

/// Two choices in one pill, the chosen one lit (the light slides between
/// them): a click on either, or a drag across, picks it.
#[allow(clippy::too_many_arguments)]
pub(super) fn segmented(ui: &mut egui::Ui, p: &egui::Painter, at: Pos2, labels: [&str; 2], chosen: usize, live: bool, id: egui::Id, a: f32) -> (Rect, Option<usize>) {
    let font = FontId::new(crate::theme::TEXT_LABEL, FontFamily::Name("bold".into()));
    let ws: Vec<f32> = labels.iter().map(|l| p.layout_no_wrap(l.to_string(), font.clone(), Color32::WHITE).size().x + 28.0).collect();
    let r = Rect::from_min_size(at, Vec2::new(ws[0] + ws[1] + 6.0, 36.0));
    let halves = [Rect::from_min_size(r.min + Vec2::new(3.0, 3.0), Vec2::new(ws[0], 30.0)), Rect::from_min_size(r.min + Vec2::new(3.0 + ws[0], 3.0), Vec2::new(ws[1], 30.0))];
    let resp = ui.interact(r, id, if live { Sense::click_and_drag() } else { Sense::hover() });
    let x = crate::anim::animate(ui.ctx(), id.with("slide"), chosen as f32, crate::anim::STANDARD, 0.001);
    p.rect_filled(r.translate(Vec2::new(0.0, 1.5)), 18.0, Color32::from_black_alpha((60.0 * a) as u8));
    p.rect_filled(r, 18.0, crate::theme::RAISED.gamma_multiply(a));
    // the light, between the two
    let lit = Rect::from_min_max(halves[0].min + (halves[1].min - halves[0].min) * x, halves[0].max + (halves[1].max - halves[0].max) * x);
    p.rect_filled(lit, 15.0, Color32::from_rgb(78, 78, 88).gamma_multiply(a));
    for (k, l) in labels.iter().enumerate() {
        let on = 1.0 - (x - k as f32).abs().min(1.0);
        let g = Color32::from_gray((150.0 + 95.0 * on) as u8).gamma_multiply(a);
        p.text(halves[k].center(), Align2::CENTER_CENTER, *l, font.clone(), g);
    }
    let mut pick = None;
    if live && (resp.clicked() || resp.dragged()) {
        if let Some(pos) = resp.interact_pointer_pos() {
            let k = if pos.x < halves[1].left() { 0 } else { 1 };
            if k != chosen {
                pick = Some(k);
            }
        }
    }
    if resp.hovered() && live {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    (r, pick)
}

/// Guesses rated this or above (see `accuracy`) are confirmed without asking.
pub(super) const AUTO_ADD_MIN: f32 = 9.5;

impl App {
    /// Confirms every guess rated `AUTO_ADD_MIN` or above (hidden people too;
    /// never a face rejected for that person, or one an Undo took back from
    /// them), as if ticked and confirmed: named in ai.db (in the background,
    /// guessing again after, until none is left that sure), then added to
    /// the person in the library. Each run can be undone (`undo_auto_add`).
    pub(super) fn auto_add_faces(&mut self) {
        if self.ai.auto_rx.is_some() || self.ai.auto_undo_rx.is_some() || !self.data_dir.join("ai.db").exists() {
            return;
        }
        let (data, ctx) = (self.data_dir.clone(), self.ctx.clone());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            crate::app::background_thread();
            let _ = tx.send(auto_add_run(&data));
            ctx.request_repaint();
        });
        self.ai.auto_rx = Some(rx);
    }

    /// Every frame: this launch's run once a face review has been opened
    /// (and the library is in, so its toast and Undo are seen), a run's
    /// photos added to people, an Undo finished. Runs after face jobs and
    /// after naming faces start on their own (`pump_ai`, `pump_face_named`).
    pub(super) fn pump_auto_add(&mut self) {
        self.pump_detect();
        // (the library first: the photos are added to people from it)
        if self.gallery.items.is_empty() {
            return;
        }
        if !self.ai.auto_started && self.ai.review_opened {
            self.ai.auto_started = true;
            self.auto_add_faces();
        }
        if let Some((people, hidden)) = self.ai.auto_undo_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.ai.auto_undo_rx = None;
            for (name, medias) in group_by_name(people) {
                let mut items = self.items_of(&medias);
                items.extend(hidden.iter().filter(|m| medias.contains(&m.ident)).cloned());
                if !items.is_empty() {
                    self.edit_people(&items, None, Some(&name));
                }
            }
            self.toast("Auto-add undone: those faces are suggestions again");
            self.ai.skip_auto = true;
            self.after_naming();
        }
        let Some((batch, added)) = self.ai.auto_rx.as_ref().and_then(|rx| rx.try_recv().ok()) else { return };
        self.ai.auto_rx = None;
        if added.is_empty() {
            return;
        }
        let total = added.len();
        let by = self.apply_auto_add(batch, added);
        let k = |n: usize| if n == 1 { "1 face".to_string() } else { format!("{} faces", tv_people::thousands(n as u32)) };
        let msg = if by.len() <= 3 {
            let who: Vec<String> = by.iter().map(|b| format!("{} to {}", k(b.1.len()), b.0)).collect();
            format!("Auto-added {}", who.join(", "))
        } else {
            format!("Auto-added {} for {} people", k(total), by.len())
        };
        self.toast_undo(msg, Undo::AutoAdd { batch });
        // (it ran until none was left that sure: no run again for this)
        self.ai.skip_auto = true;
        self.after_naming();
    }

    /// Adds run `batch`'s named faces to their people in the library (and
    /// notes them for its Undo): the faces grouped by name.
    fn apply_auto_add(&mut self, batch: i64, added: Vec<(String, String)>) -> Vec<(String, Vec<String>)> {
        let by = group_by_name(added);
        // which person additions this run made, for Undo (written to ai.db
        // on a worker, not here)
        let mut notes: Vec<(String, String)> = Vec::new();
        for (name, medias) in &by {
            // as they spell it; only photos they're not on yet are added (and
            // so taken off again by an Undo)
            let person = self.people.people().iter().chain(self.people.hidden_people()).find(|p| p.name.eq_ignore_ascii_case(name));
            let had: std::collections::HashSet<i64> = person.map(|p| p.media.iter().map(|m| m.id).collect()).unwrap_or_default();
            let name = person.map(|p| p.name.clone()).unwrap_or_else(|| name.clone());
            let items: Vec<tv_people::MediaRef> = self.items_of(medias).into_iter().filter(|m| !had.contains(&m.id)).collect();
            if items.is_empty() {
                continue;
            }
            notes.extend(items.iter().map(|m| (name.clone(), m.ident.clone())));
            self.edit_people(&items, Some(&name), None);
        }
        let data = self.data_dir.clone();
        std::thread::spawn(move || {
            if let Ok(c) = store::open(&data) {
                for (name, ident) in &notes {
                    let _ = store::note_auto_person(&c, batch, name, ident);
                }
            }
        });
        by
    }

    /// Takes auto-add run `batch` back (the toast's Undo, Ctrl+Z, or
    /// Smart Features' Undo last auto-add).
    pub(super) fn undo_auto_add(&mut self, batch: i64) {
        if self.ai.auto_undo_rx.is_some() {
            return;
        }
        // (its step goes, however it was asked for)
        self.history.undo.retain(|s| !matches!(s.u, Some(Undo::AutoAdd { batch: b }) if b == batch));
        let (data, ctx) = (self.data_dir.clone(), self.ctx.clone());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            crate::app::background_thread();
            let mut people = Vec::new();
            if let Ok(c) = store::open(&data) {
                people = store::undo_auto(&c, batch).unwrap_or_default();
                if let Ok(all) = store::all_faces(&c) {
                    let _ = store::set_guesses(&c, &tv_ai::people::label(&all));
                }
            }
            // (added before their folder was hidden: not in the gallery now)
            let db = data.join("library.db");
            let off = crate::library::hidden_media(&db).ids;
            let mut hidden = Vec::new();
            if !off.is_empty() {
                hidden = crate::gallery::load_any(&db, false, false).unwrap_or_default();
                hidden.retain(|m| off.contains(&m.id));
            }
            let _ = tx.send((people, hidden));
            ctx.request_repaint();
        });
        self.ai.auto_undo_rx = Some(rx);
    }

    /// Auto Detect Faces found faces `ids`: sure guesses are auto-added
    /// first (as `auto_add_faces`), then the review opens for those still
    /// to decide on; none left: a toast says so instead of an empty page.
    pub(super) fn detect_review(&mut self, ids: Vec<i64>) {
        let (data, ctx) = (self.data_dir.clone(), self.ctx.clone());
        // (not while another run or an Undo is writing ai.db)
        let auto = self.ai.auto_rx.is_none() && self.ai.auto_undo_rx.is_none();
        let (tx, rx) = channel();
        let want: std::collections::HashSet<i64> = ids.iter().copied().collect();
        std::thread::spawn(move || {
            crate::app::background_thread();
            let (batch, added) = if auto { auto_add_run(&data) } else { (0, Vec::new()) };
            let left = store::open(&data)
                .ok()
                .and_then(|c| store::faces_where(&c, "name IS NULL", &[]).ok())
                .unwrap_or_default()
                .into_iter()
                .filter(|f| want.contains(&f.id))
                .count();
            let _ = tx.send((batch, added, left));
            ctx.request_repaint();
        });
        self.ai.detect_rx = Some((rx, ids));
    }

    fn pump_detect(&mut self) {
        let Some((batch, added, left)) = self.ai.detect_rx.as_ref().and_then(|(rx, _)| rx.try_recv().ok()) else { return };
        let Some((_, ids)) = self.ai.detect_rx.take() else { return };
        let n = |n: usize, one: &str, many: &str| if n == 1 { format!("1 {one}") } else { format!("{} {many}", tv_people::thousands(n as u32)) };
        let ran = !added.is_empty();
        if ran {
            let by = self.apply_auto_add(batch, added);
            let items: std::collections::HashSet<&String> = by.iter().flat_map(|b| b.1.iter()).collect();
            let rest = if left == 0 { "None left to review.".to_string() } else { format!("{} left to review.", tv_people::thousands(left as u32)) };
            let msg = format!("{} auto-added to {}. {rest}", n(items.len(), "item", "items"), n(by.len(), "person", "people"));
            self.toast_undo(msg, Undo::AutoAdd { batch });
            // (it ran until none was left that sure: no run again for this)
            self.ai.skip_auto = true;
            self.after_naming();
        }
        if left > 0 {
            self.open_face_review(Some(ids), false);
        } else if !ran {
            self.toast(format!("Found {} \u{00B7} all already named", n(ids.len(), "face", "faces")));
        }
    }

    /// The library's items for these idents.
    fn items_of(&self, medias: &[String]) -> Vec<tv_people::MediaRef> {
        let want: std::collections::HashSet<&str> = medias.iter().map(|m| m.as_str()).collect();
        self.gallery.items.iter().filter(|m| want.contains(m.ident.as_str())).cloned().collect()
    }

    /// As after naming by hand: faces, review and counts read again.
    fn after_naming(&mut self) {
        let (tx, rx) = channel();
        let _ = tx.send(());
        self.face_named_rx = Some(rx);
    }
}

/// One auto-add run on ai.db (see `App::auto_add_faces`): its id, and each
/// face's (person, media) named.
fn auto_add_run(data: &std::path::Path) -> (i64, Vec<(String, String)>) {
    let batch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    let mut added: Vec<(String, String)> = Vec::new();
    let Ok(c) = store::open(data) else { return (batch, added) };
    let undone = store::auto_undone(&c);
    // (hidden folders' faces wait until they're shown: only then can their
    // photos be given the person)
    let off = crate::library::hidden_media(&data.join("library.db")).idents;
    let Ok(mut all) = store::all_faces(&c) else { return (batch, added) };
    // guesses only between rounds (in memory); the slow grouping of unknown
    // faces runs once, at the end
    for _ in 0..5 {
        let known = tv_ai::people::Known::new(&all);
        let sure: Vec<(usize, String)> = all
            .iter()
            .enumerate()
            .filter(|(_, f)| f.name.is_none() && !off.contains(&f.media))
            .filter_map(|(i, f)| known.best(&f.v, f.taken, &f.rejected).map(|(g, s)| (i, g, s)))
            .filter(|(i, g, s)| accuracy(*s) >= AUTO_ADD_MIN &&!undone.contains(&(all[*i].id, g.clone())))
            .map(|(i, g, _)| (i, g))
            .collect();
        if sure.is_empty() {
            break;
        }
        for (i, g) in sure {
            let f = &mut all[i];
            let _ = store::set_face_name(&c, f.id, Some(&g));
            let _ = store::note_auto_face(&c, batch, f.id, &g);
            added.push((g.clone(), f.media.clone()));
            f.name = Some(g);
        }
    }
    // more samples of them: the rest may be guessed better now
    if !added.is_empty() {
        let _ = store::set_guesses(&c, &tv_ai::people::label(&all));
    }
    (batch, added)
}

/// (name, media) pairs, by name in first-seen order.
fn group_by_name(v: Vec<(String, String)>) -> Vec<(String, Vec<String>)> {
    let mut by: Vec<(String, Vec<String>)> = Vec::new();
    for (name, media) in v {
        match by.iter_mut().find(|b| b.0 == name) {
            Some(b) => b.1.push(media),
            None => by.push((name, vec![media])),
        }
    }
    by
}

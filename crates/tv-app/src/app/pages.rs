//! Pages: sheets that slide up over the library or the viewer, each with the
//! shared media grid as its body: a person's media, one month of the whole
//! library, or the photos around a place on the map.

use super::menu::MenuAct;
use super::*;
use tv_people::{CardRects, MediaRef};

/// Avatar size in the person page header, and where it sits below the pill.
const AVATAR: f32 = 112.0;
const AVATAR_TOP: f32 = 18.0;
const NAME_SIZE: f32 = 26.0;
const COUNT_SIZE: f32 = 14.0;
const PERSON_TOP: f32 = AVATAR_TOP + AVATAR + 86.0;
const PLACES_TOP: f32 = 44.0;

pub(super) enum PageKind {
    Person {
        id: i64,
        name: String,
        count: usize,
        cover: Option<MediaRef>,
        /// Where the cover, name and count flew in from (and fly back to).
        from: Option<CardRects>,
        /// Opened from the info sheet: fly back to the stored rects, not the People tab.
        from_info: bool,
    },
    Places,
    /// The library in selection mode, picking items to add to a person.
    Pick {
        name: String,
        /// Showing their suggested faces (Suggested), the picker's own grid
        /// set aside in `other` until Manual Selection.
        suggest: bool,
        other: Option<Box<MediaGrid>>,
    },
    /// The Locked Folder, opened with its PIN.
    Locked,
    /// The Trash: deleted items, until restored or moved to the Recycle Bin.
    Trash,
    /// People picked together on the People tab: what has all of them in it.
    Group { title: String },
    /// Faces to review (Auto Detect Faces, or Settings' Review Faces).
    Faces {
        /// Opened from Settings: closing it goes back there.
        from_settings: bool,
    },
}

pub(super) struct Page {
    pub kind: PageKind,
    pub sheet: Sheet,
    pub grid: MediaGrid,
    /// Drawn over the viewer (opened from its info sheet) instead of the library.
    pub over_viewer: bool,
    /// Set aside under a photo opened from it (nesting level, 0: not): hidden
    /// and inert until that photo closes back into it.
    pub parked: usize,
    /// The library tab a library page belongs to: it waits, hidden, while
    /// another tab is shown and is back as it was on returning.
    pub tab: Tab,
    pub id: u64,
    /// The page's own items (a person's, a place's); expanded months add
    /// the rest of the library's items from those months.
    pub base: std::sync::Arc<[MediaRef]>,
    /// Items (and a person's cover) that left because their library folder
    /// was hidden: back when it's shown.
    pub stash: Vec<MediaRef>,
    pub cover_away: Option<MediaRef>,
}

/// Which grid the viewer was opened from (and closes back into).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum GridRef {
    Gallery,
    Page(usize),
}

enum PageAction {
    Open { page: usize, index: usize, rect: Rect },
    Month { page: usize, ym: (i64, u32) },
    /// A person's pill on the faces page: their faces open / close.
    FaceGroup { page: usize, ym: (i64, u32) },
    Cover { person: i64, ident: String },
    Hide { page: usize, person: i64 },
    /// Open the picker page over a person page.
    Pick { person: i64, name: String, over_viewer: bool },
    /// The picker's Add: these items to that person, then it closes.
    AddPicked { page: usize, name: String },
    /// The picker's Suggested: that person's guessed faces, in the same page.
    Suggest { page: usize, name: String },
    /// Back to picking by hand.
    Manual { page: usize },
    /// The selection's "..." menu on a person page.
    SelMenu { page: usize, person: i64, name: String, act: MenuAct },
    /// The selection's "..." on another page: Add People / (un)lock.
    SelMenuOther { page: usize, act: MenuAct },
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

impl App {
    pub(super) fn push_page(&mut self, kind: PageKind, items: std::sync::Arc<[MediaRef]>, fit: Fit, over_viewer: bool) -> usize {
        let (top_pad, chevrons, tools) = match &kind {
            PageKind::Person { .. } => (PERSON_TOP, true, true),
            PageKind::Places => (PLACES_TOP, true, true),
            PageKind::Pick { .. } => (64.0, true, false),
            PageKind::Locked | PageKind::Trash | PageKind::Group { .. } | PageKind::Faces { .. } => (PLACES_TOP + 16.0, true, false),
        };
        let opts = GridOpts { chevrons, top_pad, pullable: true, bg: crate::sheet::COLOR, context_label: None, tools };
        let salt: &'static str = match &kind {
            PageKind::Person { .. } => "page-person",
            PageKind::Places => "page-places",
            PageKind::Pick { .. } => "page-pick",
            PageKind::Locked => "page-locked",
            PageKind::Trash => "page-trash",
            PageKind::Group { .. } => "page-group",
            PageKind::Faces { .. } => "page-faces",
        };
        let mut grid = MediaGrid::new(salt, opts);
        match &kind {
            PageKind::Person { .. } => grid.sel_more = true,
            PageKind::Pick { .. } | PageKind::Faces { .. } => grid.start_picking(),
            PageKind::Places | PageKind::Locked | PageKind::Trash | PageKind::Group { .. } => grid.sel_more = true,
        }
        grid.set_items(items.clone());
        self.page_seq += 1;
        self.pages.push(Page { kind, sheet: Sheet::open(fit), grid, over_viewer, parked: 0, tab: self.tab, id: self.page_seq, base: items, stash: Vec::new(), cover_away: None });
        self.pages.len() - 1
    }

    /// A person's page, sliding up. `from`: where their cover / name / count
    /// are on screen (they fly into the header).
    pub(super) fn open_person_page(&mut self, id: i64, from: Option<CardRects>, over_viewer: bool) {
        self.people.poll(&mut self.cache);
        let Some(p) = self.people.person(id) else { return };
        let kind = PageKind::Person {
            id,
            name: p.name.clone(),
            count: p.media.len(),
            cover: p.cover.clone(),
            from,
            from_info: over_viewer,
        };
        let items = p.media.clone();
        // Only Them: their items with no one else in them
        let mut n: std::collections::HashMap<i64, u32> = std::collections::HashMap::new();
        for q in self.people.people().iter().chain(self.people.hidden_people()) {
            for m in q.media.iter() {
                *n.entry(m.id).or_default() += 1;
            }
        }
        let mut solo: std::collections::HashSet<i64> = items.iter().filter(|m| n.get(&m.id).copied().unwrap_or(0) <= 1).map(|m| m.id).collect();
        // …and no one else's face in them (when faces were looked for)
        let name = p.name.clone();
        self.solo_by_faces(&mut solo, &items, &[name]);
        let i = self.push_page(kind, items, Fit::Full, over_viewer);
        self.pages[i].grid.solo = Some(std::sync::Arc::new(solo));
    }

    /// The People tab's picked group: every item with all of them in it.
    /// Its Not Just Them button, off, leaves out items with anyone else.
    pub(super) fn open_group_page(&mut self, ids: Vec<i64>) {
        self.people.poll(&mut self.cache);
        let mut per: std::collections::HashMap<i64, u32> = std::collections::HashMap::new();
        for q in self.people.people().iter().chain(self.people.hidden_people()) {
            for m in q.media.iter() {
                *per.entry(m.id).or_default() += 1;
            }
        }
        let people: Vec<&tv_people::Person> = ids.iter().filter_map(|id| self.people.person(*id)).collect();
        let Some(first) = people.first() else { return };
        let others: Vec<std::collections::HashSet<i64>> = people[1..].iter().map(|p| p.media.iter().map(|m| m.id).collect()).collect();
        let items: Vec<MediaRef> = first.media.iter().filter(|m| others.iter().all(|o| o.contains(&m.id))).cloned().collect();
        let names: Vec<&str> = people.iter().map(|p| p.name.as_str()).collect();
        let title = match names.len() {
            1 => names[0].to_string(),
            n => format!("{} & {}", names[..n - 1].join(", "), names[n - 1]),
        };
        let n = people.len() as u32;
        let mut solo: std::collections::HashSet<i64> = items.iter().filter(|m| per.get(&m.id).copied().unwrap_or(0) <= n).map(|m| m.id).collect();
        let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        self.solo_by_faces(&mut solo, &items, &names);
        let i = self.push_page(PageKind::Group { title }, items.into(), Fit::Full, false);
        self.pages[i].grid.solo = Some(std::sync::Arc::new(solo));
    }

    /// A person page opened from the info card: that person's avatar and
    /// name fly between the card and the page, so the card doesn't draw them.
    pub(super) fn info_person_page(&self) -> Option<i64> {
        // (one parked under a photo opened from it isn't flying anywhere)
        self.pages.iter().rev().filter(|p| p.parked == 0).find_map(|p| match p.kind {
            PageKind::Person { id, from_info: true, .. } => Some(id),
            _ => None,
        })
    }

    /// The photos around a place picked on the map (replaces an open one).
    pub(super) fn open_places_page(&mut self, picked: &tv_map::Picked) {
        let want: std::collections::HashSet<i64> = picked.ids.iter().copied().collect();
        let items: Vec<MediaRef> = self.gallery.items.iter().filter(|m| want.contains(&m.id)).cloned().collect();
        if items.is_empty() {
            return;
        }
        self.map.center_on(picked.lon, picked.lat);
        if let Some(p) = self.pages.iter_mut().rev().find(|p| matches!(p.kind, PageKind::Places) && !p.over_viewer && !p.sheet.closing()) {
            p.base = items.into();
            p.grid.expanded.clear();
            p.grid.set_items(p.base.clone());
            return;
        }
        self.push_page(PageKind::Places, items.into(), Fit::Half, false);
    }

    /// The chevron on a page's month: expand it in place to the whole
    /// library's items from that month (merged by date), or back.
    fn toggle_month(&mut self, page: usize, ym: (i64, u32), now: f64) {
        let lib = self.gallery.items.clone();
        let Some(p) = self.pages.get_mut(page) else { return };
        if !p.grid.expanded.remove(&ym) {
            p.grid.expanded.insert(ym);
        }
        let mut seen: std::collections::HashSet<i64> = p.base.iter().map(|m| m.id).collect();
        let mut all: Vec<MediaRef> = p.base.to_vec();
        if !p.grid.expanded.is_empty() {
            for m in lib.iter() {
                if p.grid.expanded.contains(&crate::grid::year_month(m.local)) && seen.insert(m.id) {
                    all.push(m.clone());
                }
            }
            // the library's order: newest first
            all.sort_by(|a, b| b.taken.cmp(&a.taken).then(a.id.cmp(&b.id)));
        }
        p.grid.set_items_animated(all.into(), now);
    }

    pub(super) fn close_places_page(&mut self) {
        for p in self.pages.iter_mut().filter(|p| matches!(p.kind, PageKind::Places)) {
            p.sheet.close();
        }
        self.map.set_selection(None);
    }

    /// The open places page, if any (the map leaves room for it): where it
    /// is, and how far up (0..1).
    pub(super) fn places_sheet(&self, canvas: Rect) -> Option<(Rect, f32)> {
        self.pages
            .iter()
            .find(|p| matches!(p.kind, PageKind::Places) && !p.over_viewer && p.tab == self.tab)
            .map(|p| (p.sheet.rect(canvas), p.sheet.progress(canvas)))
    }

    /// Topmost page still open on the layer being shown (viewer or library).
    pub(super) fn top_page(&self) -> Option<usize> {
        let viewer = self.mode == Mode::Viewer;
        self.pages.iter().rposition(|p| p.over_viewer == viewer && p.parked == 0 && (viewer || p.tab == self.tab) && !p.sheet.closing())
    }

    /// A page is up over the viewer: the viewer takes no input.
    pub(super) fn viewer_page_up(&self) -> bool {
        self.pages.iter().any(|p| p.over_viewer && p.parked == 0 && !p.sheet.closing())
    }

    pub(super) fn grid_mut(&mut self, g: GridRef) -> Option<&mut MediaGrid> {
        match g {
            GridRef::Gallery => Some(&mut self.gallery.grid),
            GridRef::Page(i) => self.pages.get_mut(i).map(|p| &mut p.grid),
        }
    }

    pub(super) fn grid_rect(&self, g: GridRef, index: usize) -> Option<Rect> {
        match g {
            GridRef::Gallery => self.gallery.grid.rect_of(index),
            GridRef::Page(i) => self.pages.get(i).and_then(|p| p.grid.rect_of(index)),
        }
    }

    /// Where pages slide up: the window below the title bar (library), or all of it (viewer).
    pub(super) fn page_canvas(&self, full: Rect, over_viewer: bool) -> Rect {
        if over_viewer {
            return full;
        }
        // the library layer leaves the title bar and the sidebar showing
        let th = if self.titlebar_pinned() { TITLE_H } else { TITLE_H * self.titlebar.value.clamp(0.0, 1.0) };
        let sw = SIDEBAR_W * self.sidebar.value.clamp(0.0, 1.0);
        Rect::from_min_max(Pos2::new(full.left() + sw.max(GAP), full.top() + th.max(GAP)), full.max)
    }

    /// Draw the pages of one layer, oldest first.
    pub(super) fn draw_pages(&mut self, ui: &mut egui::Ui, full: Rect, over_viewer: bool) {
        self.draw_pages_at(ui, full, over_viewer, 0);
    }

    /// The pages a photo was opened from, as the backdrop it opens / closes over.
    pub(super) fn draw_parked_pages(&mut self, ui: &mut egui::Ui, full: Rect) {
        let lvl = self.outer.len();
        self.draw_pages_at(ui, full, true, lvl);
    }

    fn draw_pages_at(&mut self, ui: &mut egui::Ui, full: Rect, over_viewer: bool, parked: usize) {
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        let tab = self.tab;
        let shown = |p: &Page| p.over_viewer == over_viewer && p.parked == parked && (over_viewer || p.tab == tab);
        let top = self.pages.iter().rposition(|p| shown(p) && !p.sheet.closing());
        let live = parked == 0 && self.hero.is_none() && !self.confirm && !self.overlay_open() && (over_viewer || self.mode == Mode::Library);
        let mut actions = Vec::new();
        let mut moving = false;
        let mut hidden_person = None;
        let mut faces_page = None;
        let mut back_to_settings = false;
        let canvas = self.page_canvas(full, over_viewer);
        let paste = self.paste_from();
        for i in 0..self.pages.len() {
            if !shown(&self.pages[i]) {
                continue;
            }
            let interactive = live && top == Some(i);
            let card_now = match &self.pages[i].kind {
                PageKind::Person { id, from_info: false, .. } => self.people.card_rects(*id),
                _ => None,
            };
            let page = &mut self.pages[i];
            let pid = egui::Id::unique(("page", page.id));
            let p = page.sheet.progress(canvas);
            if page.sheet.fit == Fit::Full && p > 0.0 {
                ui.painter().rect_filled(canvas, 0.0, Color32::from_black_alpha((110.0 * p) as u8));
            }
            let r = page.sheet.rect(canvas);
            // clicks and drags on the sheet stay on it (one going away lets
            // them through to what it uncovers)
            if !page.sheet.closing() {
                ui.interact(r, pid.with("bg"), Sense::click_and_drag());
            }
            let r = if interactive { page.sheet.draw(ui, canvas, pid) } else { draw_static(ui, &page.sheet, canvas) };
            let area = Rect::from_min_max(Pos2::new(r.left(), r.top() + crate::sheet::PILL_ZONE), r.max);
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(area));
            child.set_clip_rect(area.intersect(canvas));
            page.grid.interactive = interactive;
            page.grid.no_preview = matches!(page.kind, PageKind::Places) && page.sheet.moving();
            page.grid.pulling = page.sheet.pulling();
            page.grid.wheel_rect = Some(r);
            // a scroll that began on the map stays the map's
            page.grid.wheel_off = self.map_wheel && page.tab == Tab::Map;
            let out = page.grid.ui(&mut child, area, &mut self.cache, &mut self.durations);
            if interactive {
                page.sheet.pull(out.pull);
            }
            moving |= page.sheet.step(dt, canvas, out.released);
            match out.event {
                Some(GridEvent::Open { index, rect }) if interactive => actions.push(PageAction::Open { page: i, index, rect }),
                Some(GridEvent::Month(ym)) if interactive => actions.push(if matches!(page.kind, PageKind::Faces { .. } | PageKind::Pick { suggest: true, .. }) { PageAction::FaceGroup { page: i, ym } } else { PageAction::Month { page: i, ym } }),
                Some(GridEvent::Context(index)) => {
                    if let PageKind::Person { id, .. } = &page.kind {
                        if let Some(m) = page.grid.items().get(index) {
                            actions.push(PageAction::Cover { person: *id, ident: m.ident.clone() });
                        }
                    }
                }
                _ => {}
            }
            // headers scroll with the content
            let sc = page.grid.scroll();
            let painter = ui.painter_at(area.intersect(canvas));
            // the selection's "...": hangs its menu below it (or at the cursor)
            if let Some(b) = page.grid.sel_more_hit.take() {
                self.sel_menu.open = true;
                self.sel_menu_page = page.id;
                self.sel_menu_cursor = page.grid.sel_more_cursor;
                self.sel_menu_at = if self.sel_menu_cursor { b.min } else { Pos2::new(b.right(), b.bottom() + 6.0) };
            }
            if self.sel_menu_page == page.id && !matches!(page.kind, PageKind::Person { .. } | PageKind::Pick { .. }) {
                if page.sheet.closing() || !page.grid.selecting {
                    self.sel_menu.reset();
                }
                let binds = self.binds.clone();
                let (acts, rows) = if matches!(page.kind, PageKind::Trash) {
                    menu::trash_rows()
                } else {
                    // (the labels' look at the selection: only while it shows)
                    let picked = page.grid.items().iter().filter(|m| self.sel_menu.visible() && page.grid.selected.contains(&m.id));
                    menu::rows(menu::For { binds: Some(&binds), locked: matches!(page.kind, PageKind::Locked), paste, ..Default::default() }.of(picked))
                };
                let accent = self.accent;
                let from_right = !self.sel_menu_cursor || self.sel_menu_at.x + menu::WIDTH > canvas.right() - 8.0;
                if let Some(act) = self.sel_menu.show(ui, canvas, self.sel_menu_at, from_right, menu::WIDTH, &rows, accent).and_then(|k| acts.get(k).copied().flatten()) {
                    actions.push(PageAction::SelMenuOther { page: i, act });
                }
                if let Some(p) = self.sel_menu.take_reopen() {
                    page.grid.right_click_at(p);
                }
            }
            match &mut page.kind {
                PageKind::Person { id, name, count, cover, from, from_info } => {
                    if let (Some(c), false) = (card_now, *from_info) {
                        *from = Some(c);
                    }
                    if !*from_info {
                        hidden_person = Some(*id);
                    }
                    let cx = area.center().x;
                    let av = Rect::from_center_size(Pos2::new(cx, area.top() + AVATAR_TOP + AVATAR / 2.0 - sc), Vec2::splat(AVATAR));
                    let name_c = Pos2::new(cx, av.bottom() + 30.0);
                    let count_c = Pos2::new(cx, name_c.y + 28.0);
                    // what the photo / video / Only Them filters leave of their own items
                    let shown_n = {
                        let v = page.grid.view();
                        if v.photos && v.videos && v.only.is_none() { *count } else { page.base.iter().filter(|m| v.keeps(m)).count() }
                    };
                    let count_text = tv_people::items(shown_n as u32);
                    let cover = cover.clone();
                    let name = name.clone();
                    match from {
                        Some(f) if p < 0.999 => {
                            // shared elements: from the card to the header, following the sheet
                            let e = p.clamp(0.0, 1.0);
                            let avr = lerp_rect(f.avatar, av, e);
                            let nc = f.name + (name_c - f.name) * e;
                            let cc = f.count + (count_c - f.count) * e;
                            let fp = ui.painter().clone();
                            paint_avatar(&fp, &mut self.cache, cover.as_ref(), &name, avr, 1.0);
                            paint_name(&fp, &name, nc, lerp(tv_people::NAME_SIZE, NAME_SIZE, e), e, 1.0);
                            fp.text(cc, Align2::CENTER_CENTER, &count_text, FontId::proportional(lerp(tv_people::COUNT_SIZE, COUNT_SIZE, e)), Color32::from_gray(150));
                        }
                        _ => {
                            let a = if from.is_none() { p } else { 1.0 };
                            paint_avatar(&painter, &mut self.cache, cover.as_ref(), &name, av, a);
                            // scrolled up past the top: the name shrinks into a pill held
                            // there (the pinned month drops below it)
                            let pin_y = area.top() + 30.0;
                            if name_c.y >= pin_y {
                                paint_name(&painter, &name, name_c, NAME_SIZE, 1.0, a);
                                page.grid.pin_drop = 0.0;
                            } else {
                                let k = ((pin_y - name_c.y) / 40.0).clamp(0.0, 1.0);
                                let size = lerp(NAME_SIZE, 15.0, k);
                                let c = Pos2::new(cx, pin_y);
                                let w = painter.layout_no_wrap(name.clone(), FontId::new(size, FontFamily::Name("bold".into())), Color32::WHITE).size().x;
                                let pill = Rect::from_center_size(c, Vec2::new(w + 28.0, lerp(size + 12.0, 34.0, k)));
                                painter.rect_filled(pill, pill.height() / 2.0, Color32::from_black_alpha((190.0 * k * a) as u8));
                                paint_name(&painter, &name, c, size, 1.0, a);
                                page.grid.pin_drop = 44.0 * k;
                            }
                            painter.text(count_c, Align2::CENTER_CENTER, &count_text, FontId::proportional(COUNT_SIZE), Color32::from_gray(150).gamma_multiply(a));
                            // "..." after the count: the person's menu
                            if !*from_info && !page.sheet.closing() {
                                let w = painter.layout_no_wrap(count_text.clone(), FontId::proportional(COUNT_SIZE), Color32::WHITE).size().x;
                                let br = Rect::from_center_size(Pos2::new(count_c.x + w / 2.0 + 20.0, count_c.y), Vec2::splat(30.0));
                                if self.person_menu_page != page.id {
                                    self.person_menu.reset();
                                }
                                let resp = self.person_menu.button(ui, &painter, br, "\u{E712}", 13.0, Color32::from_gray(200).gamma_multiply(a), interactive);
                                if resp.is_some_and(|r| r.clicked()) {
                                    self.person_menu_page = page.id;
                                }
                                self.person_menu_at = Pos2::new(br.left(), br.bottom() + 4.0);
                            }
                        }
                    }
                    // + at the top left: pick more of their photos from the library
                    if !page.sheet.closing() && !page.grid.selecting {
                        let c = Pos2::new(area.left() + 30.0, area.top() + 30.0);
                        let fp = ui.painter_at(area);
                        let resp = ui.interact(Rect::from_center_size(c, Vec2::splat(38.0)), pid.with("plus"), if interactive { Sense::click_and_drag() } else { Sense::hover() });
                        let a = p.clamp(0.0, 1.0);
                        fp.circle_filled(c + Vec2::new(0.0, 1.5), 19.0, Color32::from_black_alpha((60.0 * a) as u8));
                        fp.circle_filled(c, 18.0, if resp.hovered() { crate::theme::RAISED_HOT } else { crate::theme::RAISED }.gamma_multiply(a));
                        fp.text(c, Align2::CENTER_CENTER, "\u{E710}", icon_font(15.0), Color32::from_gray(240).gamma_multiply(a));
                        if resp.clicked() {
                            actions.push(PageAction::Pick { person: *id, name: name.clone(), over_viewer: page.over_viewer });
                        }
                    }
                    if self.sel_menu_page == page.id {
                        if page.sheet.closing() || !page.grid.selecting {
                            self.sel_menu.reset();
                        }
                        let one = page.grid.selected.len() == 1;
                        let picked = page.grid.items().iter().filter(|m| self.sel_menu.visible() && page.grid.selected.contains(&m.id));
                        let binds = self.binds.clone();
                        let (acts, rows) = menu::rows(menu::For { binds: Some(&binds), person: Some(one), paste, ..Default::default() }.of(picked));
                        let accent = self.accent;
                        let from_right = !self.sel_menu_cursor || self.sel_menu_at.x + menu::WIDTH > canvas.right() - 8.0;
                        if let Some(act) = self.sel_menu.show(ui, canvas, self.sel_menu_at, from_right, menu::WIDTH, &rows, accent).and_then(|k| acts.get(k).copied().flatten()) {
                            actions.push(PageAction::SelMenu { page: i, person: *id, name: name.clone(), act });
                        }
                        if let Some(p) = self.sel_menu.take_reopen() {
                            page.grid.right_click_at(p);
                        }
                    }
                    // the menu, growing out of the "..." button
                    if self.person_menu_page == page.id && !*from_info {
                        if page.sheet.closing() {
                            self.person_menu.reset();
                        }
                        let rows = [crate::popmenu::Row::Item { disabled: false, icon: Some("\u{ED1A}"), label: "Hide Person", keys: "", danger: false, switch: None, checked: false }];
                        let accent = self.accent;
                        if self.person_menu.show(ui, canvas, self.person_menu_at, false, 200.0, &rows, accent) == Some(0) {
                            actions.push(PageAction::Hide { page: i, person: *id });
                        }
                    }
                }
                PageKind::Pick { name, suggest, .. } => {
                    if page.grid.pick_closed {
                        page.grid.pick_closed = false;
                        page.sheet.close();
                    }
                    // at the top left: Add (once something is picked), or on their
                    // suggestions Confirm Selection (always: none ticked says none are them)
                    let n = page.grid.selected.len();
                    let s = page.grid.sel_amount();
                    let fp = ui.painter_at(area);
                    let label = if *suggest { "Confirm Selection" } else { "Add" };
                    let br = Rect::from_min_size(Pos2::new(area.left() + 14.0, area.top() + 12.0), Vec2::new(faces_ui::btn_width(&fp, label), 36.0));
                    if faces_ui::accent_btn(ui, &fp, br, label, interactive && (*suggest || n > 0), self.accent, pid.with("add"), s) {
                        actions.push(PageAction::AddPicked { page: i, name: name.clone() });
                    }
                    // beside it: picking by hand, or their suggested faces (only
                    // while there are some)
                    let none_left = !*suggest && self.sugg_left.get(name.as_str()) == Some(&0);
                    let b2 = if none_left {
                        br
                    } else {
                        let (b2, pick) = faces_ui::segmented(ui, &fp, Pos2::new(br.right() + 10.0, br.top()), ["Manual Selection", "Review Suggested"], *suggest as usize, interactive, pid.with("mode"), s);
                        match pick {
                            Some(0) => actions.push(PageAction::Manual { page: i }),
                            Some(_) => actions.push(PageAction::Suggest { page: i, name: name.clone() }),
                            None => {}
                        }
                        b2
                    };
                    if *suggest {
                        faces_page = Some((i, area, interactive));
                    }
                    // what this is for, at the top in the middle
                    let title = if *suggest { format!("Suggestions for {name}") } else { format!("Adding to {name}") };
                    // (between the switcher and the count pill: never over either)
                    let (lo, hi) = (b2.right() + 14.0, page.grid.sel_left(ui) - 14.0);
                    let room = (hi - lo - 28.0).min(area.width() * 0.5);
                    if room > 50.0 {
                        let tg = tv_people::elide(ui, &title, FontId::new(crate::theme::TEXT_SUBTITLE, FontFamily::Name("bold".into())), Color32::from_gray(230), room);
                        // on its own pill at the top (in the middle when it fits there);
                        // the pinned month sits below it
                        let ta = s.max(p);
                        let w = tg.size().x + 28.0;
                        let cx = area.center().x.clamp(lo + w / 2.0, (hi - w / 2.0).max(lo + w / 2.0));
                        let pill = Rect::from_center_size(Pos2::new(cx, br.center().y), Vec2::new(w, 34.0));
                        fp.rect_filled(pill, 17.0, Color32::from_black_alpha((190.0 * ta) as u8));
                        fp.galley(Pos2::new(cx - tg.size().x / 2.0, br.center().y - tg.size().y / 2.0), tg, Color32::from_gray(230).gamma_multiply(ta));
                    }
                    page.grid.pin_drop = 44.0;
                }
                PageKind::Locked => {
                    // a lock and the name, then how many
                    let y = area.top() + 22.0 - sc;
                    let title = "Locked Folder";
                    let f = FontId::new(crate::theme::TEXT_TITLE, FontFamily::Name("bold".into()));
                    let g = painter.layout_no_wrap(title.to_string(), f, Color32::from_gray(235));
                    let x0 = area.center().x - (g.size().x + 24.0) / 2.0;
                    painter.text(Pos2::new(x0 + 8.0, y), Align2::CENTER_CENTER, "\u{E72E}", icon_font(15.0), self.accent);
                    painter.galley(Pos2::new(x0 + 24.0, y - g.size().y / 2.0), g, Color32::from_gray(235));
                    let n = page.base.len();
                    let t = tv_people::items(n as u32);
                    painter.text(Pos2::new(area.center().x, y + 22.0), Align2::CENTER_CENTER, t, FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(140));
                    if n == 0 {
                        painter.text(area.center(), Align2::CENTER_CENTER, "Nothing here yet. Select items and choose \u{201C}Move to Locked Folder\u{201D}.", FontId::proportional(crate::theme::TEXT_LABEL), Color32::from_gray(130));
                    }
                }
                PageKind::Trash => {
                    // a bin and the name, then how many
                    let y = area.top() + 22.0 - sc;
                    let f = FontId::new(crate::theme::TEXT_TITLE, FontFamily::Name("bold".into()));
                    let g = painter.layout_no_wrap("Trash".to_string(), f, Color32::from_gray(235));
                    let x0 = area.center().x - (g.size().x + 24.0) / 2.0;
                    painter.text(Pos2::new(x0 + 8.0, y), Align2::CENTER_CENTER, "\u{E74D}", icon_font(15.0), self.accent);
                    painter.galley(Pos2::new(x0 + 24.0, y - g.size().y / 2.0), g, Color32::from_gray(235));
                    let n = page.base.len();
                    let t = tv_people::items(n as u32);
                    painter.text(Pos2::new(area.center().x, y + 22.0), Align2::CENTER_CENTER, t, FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(140));
                    if n == 0 {
                        painter.text(area.center(), Align2::CENTER_CENTER, "Trash is empty.", FontId::proportional(crate::theme::TEXT_LABEL), Color32::from_gray(130));
                    }
                }
                PageKind::Group { title } => {
                    // the names, then how many (as the filters leave them)
                    let y = area.top() + 22.0 - sc;
                    let g = tv_people::elide(ui, title, FontId::new(crate::theme::TEXT_TITLE, FontFamily::Name("bold".into())), Color32::from_gray(235), area.width() - 220.0);
                    painter.galley(Pos2::new(area.center().x - g.size().x / 2.0, y - g.size().y / 2.0), g, Color32::from_gray(235));
                    let v = page.grid.view();
                    let n = if v.photos && v.videos && v.only.is_none() { page.base.len() } else { page.base.iter().filter(|m| v.keeps(m)).count() };
                    let t = tv_people::items(n as u32);
                    painter.text(Pos2::new(area.center().x, y + 22.0), Align2::CENTER_CENTER, t, FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(140));
                    if page.base.is_empty() {
                        painter.text(area.center(), Align2::CENTER_CENTER, "No photos or videos with all of them together", FontId::proportional(crate::theme::TEXT_LABEL), Color32::from_gray(130));
                    }
                }
                PageKind::Faces { from_settings } => {
                    // Esc (a picking grid closes rather than leaving selection)
                    if page.grid.pick_closed {
                        page.grid.pick_closed = false;
                        page.sheet.close();
                    }
                    faces_page = Some((i, area, interactive));
                    // closing: back to Settings › Smart Features, where it was opened
                    if page.sheet.closing() && *from_settings {
                        *from_settings = false;
                        back_to_settings = true;
                    }
                }
                PageKind::Places => {
                    // the place's own items (expanded months don't count)
                    let t = tv_people::thousands(page.base.len() as u32);
                    painter.text(Pos2::new(area.center().x, area.top() + 18.0 - sc), Align2::CENTER_CENTER, t, FontId::new(crate::theme::TEXT_SUBTITLE, FontFamily::Name("bold".into())), Color32::from_gray(225));
                }
            }
        }
        // the faces page's names and buttons, over its grid
        if let Some((i, area, interactive)) = faces_page {
            self.faces_page_ui(ui, i, area, canvas, interactive);
        }
        // a hidden person's page, opened from Settings › Hidden People,
        // closing: back there
        if let Some(rid) = self.hidden_return {
            match self.pages.iter().find(|p| p.id == rid) {
                Some(p) if !p.sheet.closing() => {}
                _ => {
                    self.hidden_return = None;
                    self.settings_open = true;
                    self.settings_page = settings::SET_HIDDEN;
                    self.settings_sub = settings::SET_PRIVACY;
                    self.settings_push.set(1.0);
                    self.settings_push2.set(1.0);
                }
            }
        }
        if back_to_settings {
            self.settings_open = true;
            self.settings_page = settings::SET_SMART;
            self.settings_sub = settings::SET_SMART;
            self.settings_push.set(1.0);
            self.settings_push2.set(0.0);
        }
        if !over_viewer {
            self.people.hidden = hidden_person;
        }
        // drop pages that have slid away
        let mut i = 0;
        while i < self.pages.len() {
            // (a page on a hidden tab that was already sliding away just goes)
            let pg = &self.pages[i];
            let hidden_closing = !over_viewer && !pg.over_viewer && pg.tab != tab && pg.sheet.closing();
            if (pg.over_viewer == over_viewer && pg.sheet.gone()) || hidden_closing {
                if matches!(self.pages[i].kind, PageKind::Places) {
                    self.map.set_selection(None);
                }
                // its card shows again from the very next frame (no gap
                // between the cover landing and the card coming back)
                if let PageKind::Person { id, from_info: false, .. } = self.pages[i].kind {
                    if !over_viewer && self.people.hidden == Some(id) {
                        self.people.hidden = None;
                    }
                }
                self.pages.remove(i);
                self.ret_grid = match self.ret_grid {
                    GridRef::Page(j) if j == i => GridRef::Gallery,
                    GridRef::Page(j) if j > i => GridRef::Page(j - 1),
                    g => g,
                };
                for a in actions.iter_mut() {
                    if let PageAction::Open { page, .. } | PageAction::Month { page, .. } | PageAction::FaceGroup { page, .. } | PageAction::Hide { page, .. } | PageAction::AddPicked { page, .. } | PageAction::Suggest { page, .. } | PageAction::Manual { page } | PageAction::SelMenu { page, .. } | PageAction::SelMenuOther { page, .. } = a {
                        if *page > i {
                            *page -= 1;
                        }
                    }
                }
            } else {
                i += 1;
            }
        }
        if moving {
            ui.ctx().request_repaint();
        }
        for a in actions {
            match a {
                PageAction::Open { page, index, rect } => self.open_from_page(page, index, rect),
                PageAction::Month { page, ym } => self.toggle_month(page, ym, ui.input(|i| i.time)),
                PageAction::FaceGroup { page, ym } => self.faces_toggle(page, ym, ui.input(|i| i.time)),
                PageAction::Hide { page, person } => {
                    let name = self.people.person(person).map(|p| p.name.clone()).unwrap_or_default();
                    self.people.hide(person);
                    if let Some(p) = self.pages.get_mut(page) {
                        // no card to fly back to: it just slides away
                        if let PageKind::Person { from, .. } = &mut p.kind {
                            *from = None;
                        }
                        p.sheet.close();
                    }
                    self.toast_undo(format!("{name} is hidden. Settings \u{203A} Privacy \u{203A} Hidden People brings them back."), Undo::Hide { ids: vec![person] });
                }
                PageAction::Pick { person, name, over_viewer } => {
                    let have: std::collections::HashSet<i64> = self.people.person(person).map(|p| p.media.iter().map(|m| m.id).collect()).unwrap_or_default();
                    let items: Vec<MediaRef> = self.gallery.items.iter().filter(|m| !have.contains(&m.id)).cloned().collect();
                    self.count_suggestions(&name);
                    self.push_page(PageKind::Pick { name, suggest: false, other: None }, items.into(), Fit::Full, over_viewer);
                }
                PageAction::Suggest { page, name } => self.suggest_faces(page, &name),
                PageAction::Manual { page } => self.manual_faces(page),
                PageAction::AddPicked { page, name } => {
                    let Some(p) = self.pages.get(page) else { continue };
                    if matches!(p.kind, PageKind::Pick { suggest: true, .. }) {
                        // Suggested: the ticked faces are them, the rest aren't; then
                        // any it guesses now, or back to picking by hand
                        if !self.confirm_suggested(page) {
                            self.sugg_left.insert(name.clone(), 0);
                            self.manual_faces(page);
                        }
                        continue;
                    }
                    let sel = &p.grid.selected;
                    let items: Vec<MediaRef> = p.grid.all_items().iter().filter(|m| sel.contains(&m.id)).cloned().collect();
                    let (step, job) = self.people_change(&items, std::slice::from_ref(&name), None);
                    let what = tv_people::items(items.len() as u32);
                    self.toast_people(format!("Added {what} to {name}"), step, job);
                    if let Some(p) = self.pages.get_mut(page) {
                        p.sheet.close();
                    }
                }
                PageAction::SelMenu { page, person, name, act } => {
                    let Some(p) = self.pages.get(page) else { continue };
                    let sel = p.grid.selected.clone();
                    let items: Vec<MediaRef> = p.grid.all_items().iter().filter(|m| sel.contains(&m.id)).cloned().collect();
                    match act {
                        MenuAct::UseAsCover => {
                            if let Some(m) = items.first() {
                                self.use_as_cover(person, m.ident.clone());
                            }
                        }
                        MenuAct::NotThisPerson => {
                            let (step, job) = self.people_change(&items, &[], Some(&name));
                            let what = tv_people::items(items.len() as u32);
                            let msg = if items.len() == 1 { format!("Marked as not {name}") } else { format!("Marked {what} as not {name}") };
                            self.toast_people(msg, step, job);
                        }
                        MenuAct::MoveToSomeoneElse => self.open_picker(items, Some((person, name)), Vec::new()),
                        MenuAct::AddPeople => self.open_picker(items, None, vec![person]),
                        _ => self.sel_other(items, act, false),
                    }
                    if matches!(act, MenuAct::UseAsCover | MenuAct::NotThisPerson) {
                        if let Some(p) = self.pages.get_mut(page) {
                            p.grid.exit_selection();
                        }
                    }
                }
                PageAction::SelMenuOther { page, act } => {
                    let Some(p) = self.pages.get(page) else { continue };
                    let locked = matches!(p.kind, PageKind::Locked);
                    let sel = p.grid.selected.clone();
                    let items: Vec<MediaRef> = p.grid.all_items().iter().filter(|m| sel.contains(&m.id)).cloned().collect();
                    self.sel_other(items, act, locked);
                }
                PageAction::Cover { person, ident } => self.use_as_cover(person, ident),
            }
        }
    }

    /// A cell in a page was clicked: open the viewer on that page's list.
    fn open_from_page(&mut self, page: usize, index: usize, rect: Rect) {
        if self.hero.is_some() {
            return;
        }
        if self.pages[page].over_viewer {
            // a photo opened from a page over the viewer: the viewer as it is
            // (its photo, info sheet, these pages) waits underneath and comes
            // back when this photo closes into the page
            self.stop_video();
            self.stop_live();
            self.outer.push(Outer {
                files: std::mem::take(&mut self.files),
                idx: self.idx,
                keys: std::mem::take(&mut self.keys),
                source: std::mem::replace(&mut self.source, Source::Folder),
                ret_grid: self.ret_grid,
                ret_tab: self.ret_tab,
                info: self.info.target,
            });
            let lvl = self.outer.len();
            for p in self.pages.iter_mut().filter(|p| p.over_viewer && p.parked == 0) {
                p.parked = lvl;
            }
        }
        let list = self.pages[page].grid.items().clone();
        let Some(media) = list.get(index).cloned() else { return };
        let thumb = self.cache.texture(&media.thumb);
        let from_uv = thumb.as_ref().map(|(_, s)| tv_thumbs::cover_uv(*s, rect.size(), 0.4)).unwrap_or_else(full_uv);
        self.ret_grid = GridRef::Page(page);
        self.ret_tab = self.tab;
        self.open_from_people(OpenRequest { media, list, index, from_rect: rect, from_uv, thumb });
    }
}

impl App {
    /// This item becomes the person's cover (undoable).
    pub(super) fn use_as_cover(&mut self, person: i64, ident: String) {
        let before = self.people.cover_choice(person);
        self.people.set_cover(person, &ident);
        let pin: super::ai::PinBefore = Default::default();
        self.find_cover_face(person, Some(pin.clone()));
        let cover = self.pages.iter().filter(|p| matches!(p.kind, PageKind::Person { id, .. } if id == person)).find_map(|p| p.grid.items().iter().find(|m| m.ident == ident).cloned());
        self.set_page_cover(person, cover);
        if let Some(before) = before.filter(|b| b.media.as_ref().is_none_or(|m| m.ident != ident)) {
            self.toast_undo("Cover changed", Undo::Cover(super::history::CoverStep { person, ident, before, pin }));
        }
    }

    /// Open pages of this person show this cover.
    pub(super) fn set_page_cover(&mut self, person: i64, media: Option<MediaRef>) {
        for p in self.pages.iter_mut() {
            if let PageKind::Person { id, cover, .. } = &mut p.kind {
                if *id == person {
                    *cover = media.clone();
                }
            }
        }
    }

    /// These people's pages slide away (they are hidden again).
    pub(super) fn close_person_pages(&mut self, ids: &[i64]) {
        for p in self.pages.iter_mut() {
            if let PageKind::Person { id, from, .. } = &mut p.kind {
                if ids.contains(id) {
                    *from = None;
                    p.sheet.close();
                }
            }
        }
    }

    /// A row of a selection menu picked, for these items (`locked`: they are
    /// in the Locked Folder). The person page's own rows are handled there.
    pub(super) fn sel_other(&mut self, items: Vec<MediaRef>, act: MenuAct, locked: bool) {
        match act {
            MenuAct::Copy => self.copy_items(items),
            MenuAct::Duplicate => self.duplicate_items(items),
            MenuAct::EditDate => self.date_flyout(items),
            MenuAct::EditPlace => self.ask_place(items),
            // (locked ones have no Trash: for good)
            MenuAct::Delete => self.ask_delete(items, locked),
            MenuAct::AddPeople => self.open_picker(items, None, Vec::new()),
            MenuAct::PastePeople => self.paste_people(items),
            MenuAct::Lock => self.lock_items(items),
            MenuAct::Unlock => self.set_locked(&items, false),
            MenuAct::Restore => {
                let ids = items.iter().map(|m| m.id).collect();
                self.bin(ids, items, false, None);
            }
            MenuAct::Recycle => self.ask_delete(items, true),
            MenuAct::UseAsCover | MenuAct::NotThisPerson | MenuAct::MoveToSomeoneElse | MenuAct::SaveFrame | MenuAct::Loop => {}
        }
    }

    /// The Gallery's selection "..." and its menu.
    pub(super) fn gallery_sel_menu(&mut self, ui: &mut egui::Ui, canvas: Rect) {
        const GALLERY: u64 = u64::MAX;
        if let Some(b) = self.gallery.grid.sel_more_hit.take() {
            self.sel_menu.open = true;
            self.sel_menu_page = GALLERY;
            self.sel_menu_cursor = self.gallery.grid.sel_more_cursor;
            self.sel_menu_at = if self.sel_menu_cursor { b.min } else { Pos2::new(b.right(), b.bottom() + 6.0) };
        }
        if self.sel_menu_page != GALLERY {
            return;
        }
        if !self.gallery.grid.selecting {
            self.sel_menu.reset();
        }
        let paste = if self.sel_menu.visible() { self.paste_from() } else { None };
        let grid = &self.gallery.grid;
        let picked = grid.all_items().iter().filter(|m| self.sel_menu.visible() && grid.selected.contains(&m.id));
        let binds = self.binds.clone();
        let (acts, rows) = menu::rows(menu::For { binds: Some(&binds), paste, ..Default::default() }.of(picked));
        let accent = self.accent;
        let from_right = !self.sel_menu_cursor || self.sel_menu_at.x + menu::WIDTH > canvas.right() - 8.0;
        let picked = self.sel_menu.show(ui, canvas, self.sel_menu_at, from_right, menu::WIDTH, &rows, accent).and_then(|k| acts.get(k).copied().flatten());
        if let Some(p) = self.sel_menu.take_reopen() {
            self.gallery.grid.right_click_at(p);
        }
        if let Some(act) = picked {
            let sel = self.gallery.grid.selected.clone();
            let items: Vec<MediaRef> = self.gallery.grid.all_items().iter().filter(|m| sel.contains(&m.id)).cloned().collect();
            self.sel_other(items, act, false);
        }
    }
}

/// A sheet that is not the top one: background only, no pill input.
fn draw_static(ui: &mut egui::Ui, sheet: &Sheet, canvas: Rect) -> Rect {
    let r = sheet.rect(canvas);
    let round = egui::CornerRadius { nw: 14, ne: 14, sw: 0, se: 0 };
    ui.painter().rect_filled(r, round, crate::sheet::COLOR);
    ui.painter().rect_filled(Rect::from_center_size(Pos2::new(r.center().x, r.top() + 11.0), Vec2::new(38.0, 5.0)), 3.0, Color32::from_white_alpha(70));
    r
}

/// A round cover photo (or the person's initials while there is none).
pub(super) fn paint_avatar(p: &egui::Painter, cache: &mut ThumbCache, cover: Option<&MediaRef>, name: &str, r: Rect, alpha: f32) {
    p.circle_filled(r.center(), r.width() / 2.0, ROW.gamma_multiply(alpha));
    match cover.map(|c| (c, cache.get(&c.thumb))) {
        Some((c, Thumb::Ready { id, size, alpha: a })) => {
            let edited = cache.overridden(&c.thumb);
            let (id, uv) = tv_thumbs::avatar_tex(&c.thumb, name, id, size, Vec2::splat(1.0), 0.38, edited);
            let radius = (r.width() / 2.0).min(255.0) as u8;
            p.add(Shape::Rect(RectShape::filled(r, radius, tv_thumbs::tint(a * alpha)).with_texture(id, uv)));
        }
        _ => {
            p.text(r.center(), Align2::CENTER_CENTER, tv_people::initials(name), FontId::proportional(r.width() * 0.3), Color32::from_gray(150).gamma_multiply(alpha));
        }
    }
}

/// The name, cross-fading from regular (`bold` 0) to bold (1).
fn paint_name(p: &egui::Painter, name: &str, c: Pos2, size: f32, bold: f32, alpha: f32) {
    let fg = Color32::from_gray(240);
    if bold < 1.0 {
        p.text(c, Align2::CENTER_CENTER, name, FontId::proportional(size), fg.gamma_multiply(alpha * (1.0 - bold)));
    }
    if bold > 0.0 {
        p.text(c, Align2::CENTER_CENTER, name, FontId::new(size, FontFamily::Name("bold".into())), fg.gamma_multiply(alpha * bold));
    }
}

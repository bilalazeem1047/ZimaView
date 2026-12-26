//! The Settings flyout: a list of pages (General, Library, Smart Features,
//! Privacy), each pushed over it; Privacy's Hidden People over Privacy.

use super::*;
#[cfg(windows)]
use std::sync::atomic::Ordering;

/// The icon of a Google Photos Takeout folder: four half-disc blades, `r`
/// half its width.
fn paint_pinwheel(p: &egui::Painter, c: Pos2, r: f32, col: Color32) {
    for blade in 0..4 {
        let pts = (0..=12)
            .map(|k| {
                // blade 0: the half circle right of the line from c straight up
                let a = std::f32::consts::PI * (k as f32 / 12.0 - 0.5);
                let mut v = Vec2::new(a.cos(), a.sin() - 1.0) * (r / 2.0);
                for _ in 0..blade {
                    v = Vec2::new(-v.y, v.x);
                }
                c + v
            })
            .collect();
        p.add(Shape::closed_line(pts, Stroke::new(1.2, col)));
    }
}

/// Settings pages (`settings_page`).
pub(super) const SET_MAIN: u8 = 0;
pub(super) const SET_HIDDEN: u8 = 1;
pub(super) const SET_SMART: u8 = 2;
pub(super) const SET_GENERAL: u8 = 3;
pub(super) const SET_LIBRARY: u8 = 4;
pub(super) const SET_PRIVACY: u8 = 5;
pub(super) const SET_DEVICES: u8 = 6;

/// Where "Check for updates" is (`App::update_check`; 0: not asked yet).
#[cfg(windows)]
const UPDATE_CHECKING: u8 = 1;
#[cfg(windows)]
const UPDATE_DOWNLOADING: u8 = 2;
#[cfg(windows)]
const UPDATE_CURRENT: u8 = 3;
/// Waiting, for the tray menu to put in.
#[cfg(windows)]
const UPDATE_IN_TRAY: u8 = 4;
/// Waiting, for the next start (no tray agent).
#[cfg(windows)]
const UPDATE_AT_START: u8 = 5;
#[cfg(windows)]
const UPDATE_FAILED: u8 = 6;

/// The page a settings page goes back to.
pub(super) fn settings_parent(page: u8) -> u8 {
    if page == SET_HIDDEN {
        SET_PRIVACY
    } else {
        SET_MAIN
    }
}

/// What the main page asked for.
enum MainAct {
    Close,
    Open(u8),
}

impl App {
    /// Windows' accent (re-read every few seconds so a change there shows up)
    /// unless the user picked their own.
    pub(super) fn update_accent(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        if self.accent_read < -5.0 {
            self.accent_pick = crate::accent::load(&self.data_dir);
        }
        // Windows' accent can only change while you're in Settings, so it's
        // read again when the window gets focus back (not on a timer)
        let focused = ctx.input(|i| i.focused);
        let refocused = focused && !self.accent_focus;
        self.accent_focus = focused;
        if let Some(c) = self.accent_pick {
            self.accent = c;
        } else if refocused || self.accent_read < 0.0 {
            self.accent_read = now.max(0.0);
            self.accent = crate::accent::windows().unwrap_or(crate::accent::FALLBACK);
        }
        if self.accent_read < -5.0 {
            self.accent_read = now;
        }
        self.map.accent = self.accent;
    }

    pub(super) fn set_accent(&mut self, pick: Option<Color32>) {
        self.accent_pick = pick;
        self.accent_read = -1.0; // re-read Windows' now if following it
        crate::accent::save(&self.data_dir, pick);
    }

    /// Delete the thumbnail cache: from now on thumbnails are only made as
    /// they're scrolled to (no building ahead after rescans either).
    pub(super) fn delete_thumbs(&mut self) {
        let _ = std::fs::write(self.data_dir.join(crate::warm::ON_DEMAND), "");
        let (dir, c) = (self.data_dir.clone(), self.ctx.clone());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            // a background build sees the flag and stops; give it a moment
            std::thread::sleep(Duration::from_millis(300));
            let _ = tv_thumbs::clear_cache(&dir);
            let _ = tx.send(thumb_stats_now(&dir));
            c.request_repaint();
        });
        self.thumbs_stats = self.thumbs_stats.map(|(_, n, missing)| (0, 0, missing.max(n)));
        self.thumbs_stats_rx = Some(rx);
        self.toast("Thumbnail cache deleted. Thumbnails are now built as you scroll.");
    }

    /// The least done of the work running on a Settings page: None when
    /// idle; Some(None) for work without a total yet (it turns).
    pub(super) fn page_work(&self, page: u8) -> Option<Option<f32>> {
        let fr = |(d, n): (usize, usize)| (n > 0).then(|| (d as f32 / n as f32).clamp(0.0, 1.0));
        let mut v: Vec<Option<f32>> = Vec::new();
        match page {
            SET_LIBRARY => {
                if self.scan_rx.is_some() && !self.scan_quiet {
                    v.push(fr(self.scan_carry.unwrap_or((self.scan_prog.0, self.scan_prog.1))));
                }
                if self.dedupe_rx.is_some() {
                    v.push(fr(self.dedupe_prog));
                }
                if self.thumbs_build.is_some() {
                    v.push(fr(self.thumbs_prog));
                }
                if self.dupes_rx.is_some() {
                    v.push(fr(self.dupes_prog));
                }
            }
            SET_DEVICES => {
                if let Some(st) = self.agent_job().filter(|s| s.job != "smart") {
                    v.push(fr((st.done as usize, st.total as usize)));
                }
            }
            SET_SMART => {
                if let Some(st) = self.agent_job().filter(|s| s.job == "smart") {
                    v.push(fr((st.done as usize, st.total as usize)));
                }
                if let Some(j) = &self.ai.job {
                    v.push(fr((j.done.load(std::sync::atomic::Ordering::Relaxed), j.total.load(std::sync::atomic::Ordering::Relaxed))));
                }
                if self.ai_data_busy() {
                    v.push(None);
                }
            }
            _ => {}
        }
        v.into_iter().reduce(least)
    }

    /// The least done of all the work Settings has running (see `page_work`).
    pub(super) fn settings_work(&self) -> Option<Option<f32>> {
        [SET_GENERAL, SET_LIBRARY, SET_DEVICES, SET_SMART, SET_PRIVACY].into_iter().filter_map(|pg| self.page_work(pg)).reduce(least)
    }

    /// As `settings_work`, plus the slow work that starts on its own: the
    /// quiet rescan, Auto-add and its Undo, guessing again after naming, and
    /// metadata being changed (shown in place of the Settings gear; work with
    /// a total wins).
    pub(super) fn background_work(&self) -> Option<Option<f32>> {
        let quiet = (self.scan_rx.is_some() && self.scan_quiet) || self.ai.auto_rx.is_some() || self.ai.auto_undo_rx.is_some() || self.face_named_rx.is_some();
        let (done, total, _) = self.meta.progress();
        let edits = self.meta.busy().then(|| (total > 0).then(|| done as f32 / total as f32));
        // (and old files being read, unless their drive is away)
        let facts = self.facts.progress().filter(|_| !self.facts.drive_away()).map(|(d, n)| Some(d as f32 / n.max(1) as f32));
        self.settings_work().into_iter().chain(edits).chain(facts).reduce(least).or(quiet.then_some(None))
    }

    /// Build every thumbnail the cache doesn't have yet (new media after a
    /// rescan, the rest of a build a drive dropping out cut short).
    pub(super) fn build_thumbs(&mut self) {
        let _ = std::fs::remove_file(self.data_dir.join(crate::warm::ON_DEMAND));
        let (dir, c) = (self.data_dir.clone(), self.ctx.clone());
        let (tx, rx) = channel();
        let pause = self.thumbs_pause.clone();
        pause.store(false, std::sync::atomic::Ordering::Relaxed);
        std::thread::spawn(move || {
            let mut res = (0, 0);
            // hidden folders' too: what isn't listed here is thrown away
            if let Ok(items) = crate::gallery::load_any(&dir.join("library.db"), false, false) {
                let keys = items.iter().map(|m| m.thumb.clone()).collect();
                let provider = Some(crate::loader::video_thumb_provider());
                let progress = |d: usize, n: usize| {
                    let _ = tx.send(ThumbMsg::Progress(d, n));
                    c.request_repaint();
                };
                // paused: the workers wait here; a delete meanwhile stops it
                let stop = || {
                    while pause.load(std::sync::atomic::Ordering::Relaxed) && !dir.join(crate::warm::ON_DEMAND).exists() {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    dir.join(crate::warm::ON_DEMAND).exists()
                };
                let waiting = |d: Option<&std::path::Path>| {
                    let _ = tx.send(ThumbMsg::Waiting(d.map(|d| d.to_path_buf())));
                    c.request_repaint();
                };
                res = tv_thumbs::warm(&dir, keys, provider, 4, &progress, &stop, &waiting).unwrap_or_default();
            }
            let _ = tx.send(ThumbMsg::Done(res.0, res.1));
            c.request_repaint();
        });
        self.thumbs_prog = (0, 0);
        self.thumbs_build = Some(rx);
    }

    pub(super) fn pump_thumbs(&mut self) {
        let mut done = None;
        if let Some(rx) = &self.thumbs_build {
            while let Ok(m) = rx.try_recv() {
                match m {
                    ThumbMsg::Progress(d, n) => self.thumbs_prog = (d, n),
                    ThumbMsg::Waiting(w) => self.thumbs_wait = w,
                    ThumbMsg::Done(made, failed) => done = Some((made, failed)),
                }
            }
        }
        if let Some((made, failed)) = done {
            self.thumbs_build = None;
            self.thumbs_wait = None;
            self.thumbs_stats_at = -10.0;
            let k = |n: usize| tv_people::thousands(n as u32);
            self.toast(if failed > 0 { format!("Thumbnails built: {} \u{00B7} {} couldn't be read", k(made), k(failed)) } else { format!("Thumbnails built: {}", k(made)) });
        }
    }

    /// The settings flyout, centred over the window: a list of pages, each
    /// pushed over it (iOS style: in from the right, the one under it moves
    /// a little left). Privacy's Hidden People is pushed over Privacy.
    pub(super) fn settings_flyout(&mut self, ui: &mut egui::Ui, full: Rect) {
        self.settings_anim.target = if self.settings_open { 1.0 } else { 0.0 };
        // the main page's row for metadata being changed: its height (followed
        // while closed too, so it never opens on a stale one)
        let edits = crate::anim::animate_bool(ui.ctx(), egui::Id::unique("set_meta_row"), self.meta.busy(), crate::anim::STANDARD).clamp(0.0, 1.0);
        // and the one for old files being read
        let reading = crate::anim::animate_bool(ui.ctx(), egui::Id::unique("set_facts_row"), self.facts.progress().is_some(), crate::anim::STANDARD).clamp(0.0, 1.0);
        let t = self.settings_anim.value.clamp(0.0, 1.0);
        // a shortcut chip only waits while its page is the one in use
        if !self.settings_open || self.settings_page != SET_GENERAL {
            self.key_set = None;
        }
        if t <= 0.01 && !self.settings_open {
            // opens on its main page next time
            self.settings_page = SET_MAIN;
            self.settings_push.set(0.0);
            self.settings_push2.set(0.0);
            self.devices.close();
            return;
        }
        let ctx = ui.ctx().clone();
        let now_t = ctx.input(|i| i.time);
        // the numbers the pages show are read in the background from the
        // moment it opens (nothing waits for them)
        self.refresh_ai_counts(now_t);
        self.devices_tick(&ctx, now_t);
        let p = ui.painter_at(full);
        p.rect_filled(full, 0.0, Color32::from_black_alpha((crate::theme::SCRIM_ALPHA * t) as u8));
        let backdrop = ui.interact(full, egui::Id::unique("set_back"), Sense::click_and_drag());
        if let Some(rx) = &self.lib_stats_rx {
            if let Ok(v) = rx.try_recv() {
                self.lib_stats = v;
                self.lib_stats_rx = None;
            }
        } else if self.lib_stats_at < 0.0 || self.lib_stats_epoch != crate::library::drive_epoch() {
            // read on opening, after scans / de-duplicating, and when drives come or go
            self.lib_stats_at = now_t;
            self.lib_stats_epoch = crate::library::drive_epoch();
            let (db, c2) = (self.data_dir.join("library.db"), ctx.clone());
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                if let Ok(s) = crate::library::stats(&db) {
                    let _ = tx.send(s);
                    c2.request_repaint();
                }
            });
            self.lib_stats_rx = Some(rx);
        }
        let w = 460.0_f32.min(full.width() - 32.0);
        // tall enough for the Library page (its folders) and Hidden People
        let conn_h = if self.lib_stats.roots.iter().any(|r| r.connected) { 24.0 } else { 0.0 };
        let lib_h = 62.0 + 20.0 + 26.0 + conn_h + 52.0 * self.lib_stats.roots.len().max(1) as f32 + 2.0 + 34.0 + 24.0 + 22.0 + 46.0 + 34.0 + 20.0;
        let h = lib_h.max(520.0).max(self.ai.page_h).min(full.height() - 24.0);
        // a later change of height (the Smart page's grew) eases, never snaps
        let h = crate::anim::animate(&ctx, egui::Id::unique("set_card_h"), h, crate::anim::STANDARD, 0.5);
        let card = Rect::from_center_size(full.center(), Vec2::new(w, h) * (0.94 + 0.06 * t));
        p.rect(card, crate::theme::R_CARD, crate::theme::CARD.gamma_multiply(t), Stroke::new(1.0, Color32::from_white_alpha((20.0 * t) as u8)), egui::StrokeKind::Inside);
        let pc = p.with_clip_rect(card);
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        let page = self.settings_page;
        // level 1: the page over the list; level 2: Hidden People over Privacy
        if page != SET_MAIN {
            self.settings_sub = if page == SET_HIDDEN { SET_PRIVACY } else { page };
        }
        self.settings_push.target = if page != SET_MAIN { 1.0 } else { 0.0 };
        self.settings_push2.target = if page == SET_HIDDEN { 1.0 } else { 0.0 };
        if self.settings_push.step(dt) | self.settings_push2.step(dt) {
            ctx.request_repaint();
        }
        let (push, push2) = (self.settings_push.value, self.settings_push2.value);
        let main = card.translate(Vec2::new(-push * card.width() * 0.3, 0.0));
        let act = self.settings_main(ui, &pc, main, t, edits, reading);
        // the Smart page's height is known only once it's laid out: done out
        // of sight on opening, so the card is its full height from the start
        if self.ai.page_h <= 0.0 && !(push > 0.001 && self.settings_sub == SET_SMART) {
            let r = card.translate(Vec2::new(card.width() * 2.0, 0.0));
            self.smart_page(ui, &pc.with_clip_rect(Rect::NOTHING), r, t);
        }
        if push > 0.001 {
            let r = card.translate(Vec2::new((1.0 - push) * card.width() - push2 * card.width() * 0.3, 0.0));
            match self.settings_sub {
                SET_SMART => self.smart_page(ui, &pc, r, t),
                SET_GENERAL => self.general_page(ui, &pc, r, t),
                SET_LIBRARY => self.library_page(ui, &pc, r, t),
                SET_DEVICES => self.devices_page(ui, &pc, r, t),
                _ => self.privacy_page(ui, &pc, r, t),
            }
        }
        if push2 > 0.001 {
            let r = card.translate(Vec2::new((1.0 - push2) * card.width(), 0.0));
            self.hidden_people_page(ui, &pc, r, t);
        }

        if !self.settings_open {
            return; // fading out
        }
        match act {
            Some(MainAct::Close) => self.settings_open = false,
            Some(MainAct::Open(pg)) => self.settings_page = pg,
            None => {}
        }
        // a click beside the card closes it (not while the PIN pad is up)
        if backdrop.clicked() && !card.contains(backdrop.interact_pointer_pos().unwrap_or(card.center())) && !self.lock.typing() {
            self.settings_open = false;
        }
    }

    /// A page's body scrolls under its title row when it doesn't fit: the
    /// wheel, the touchpad, or a finger or the mouse dragging it (a finger
    /// let go keeps going for a moment). Gives how far it's scrolled, a
    /// painter clipped to the body, and the clip to hand to
    /// `page_scroll_end`; widgets made in between are clipped to the body.
    pub(super) fn page_scroll_begin(&mut self, ui: &mut egui::Ui, p: &egui::Painter, page: Rect, key: u8, live: bool) -> (f32, egui::Painter, Rect) {
        let body = Rect::from_min_max(Pos2::new(page.left(), page.top() + 54.0), page.max).intersect(p.clip_rect());
        let (mut scroll, content, mut fling) = self.settings_scroll[key as usize];
        let drag = ui.interact(body, egui::Id::unique(("set_scroll", key)), if live { Sense::drag() } else { Sense::hover() });
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        if live {
            if drag.dragged() {
                scroll -= drag.drag_delta().y;
                fling = 0.0;
            }
            if drag.drag_stopped() {
                fling = -ui.input(|i| i.pointer.velocity().y);
            }
            if ui.input(|i| i.pointer.hover_pos()).is_some_and(|q| body.contains(q)) && self.overlay_wheel.y != 0.0 {
                scroll -= self.overlay_wheel.y;
                fling = 0.0;
            }
        }
        if fling.abs() > tune::MOMENTUM_MIN && !crate::anim::reduced_motion() {
            scroll += fling * dt;
            fling *= (-tune::MOMENTUM_DECAY * dt).exp();
            ui.ctx().request_repaint();
        } else {
            fling = 0.0;
        }
        let max = (content - page.height()).max(0.0);
        if scroll <= 0.0 || scroll >= max {
            fling = 0.0;
        }
        scroll = scroll.clamp(0.0, max);
        self.settings_scroll[key as usize] = (scroll, content, fling);
        let old = ui.clip_rect();
        ui.set_clip_rect(body.intersect(old));
        (scroll, p.with_clip_rect(body), old)
    }

    /// After a page's body: `y` is where it ended (as drawn, scrolled).
    /// Puts the clip back and, when it scrolls, a thin bar at the right.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn page_scroll_end(&mut self, ui: &mut egui::Ui, p: &egui::Painter, page: Rect, key: u8, y: f32, old_clip: Rect, t: f32) {
        ui.set_clip_rect(old_clip);
        let s = &mut self.settings_scroll[key as usize];
        s.1 = y + s.0 - page.top() + 20.0;
        let max = s.1 - page.height();
        if max > 0.5 {
            let track = Rect::from_min_max(Pos2::new(page.right() - 6.0, page.top() + 58.0), Pos2::new(page.right() - 3.0, page.bottom() - 8.0));
            let len = (track.height() * page.height() / s.1).max(24.0);
            let top = track.top() + (s.0 / max).clamp(0.0, 1.0) * (track.height() - len);
            p.rect_filled(Rect::from_min_size(Pos2::new(track.left(), top), Vec2::new(track.width(), len)), 1.5, Color32::from_white_alpha((60.0 * t) as u8));
        }
    }

    /// A page's title row: ‹ back and the title. True: back was clicked.
    pub(super) fn settings_head(ui: &mut egui::Ui, p: &egui::Painter, page: Rect, t: f32, title: &str, live: bool, salt: &str) -> bool {
        let back = Rect::from_min_size(page.min + Vec2::new(10.0, 12.0), Vec2::new(34.0, 34.0));
        let rb = ui.interact(back, egui::Id::unique(("set_page_back", salt)), if live { Sense::click() } else { Sense::hover() });
        if rb.hovered() {
            p.circle_filled(back.center(), 16.0, Color32::from_white_alpha(18));
        }
        p.text(back.center(), Align2::CENTER_CENTER, "\u{E76B}", icon_font(14.0), Color32::from_gray(235).gamma_multiply(t));
        p.text(Pos2::new(back.right() + 6.0, back.center().y), Align2::LEFT_CENTER, title, FontId::proportional(crate::theme::TEXT_TITLE), Color32::WHITE.gamma_multiply(t));
        live && rb.clicked()
    }

    /// The main page: ✕ and the title, then a row for each page.
    fn settings_main(&mut self, ui: &mut egui::Ui, pc: &egui::Painter, page: Rect, t: f32, edits: f32, reading: f32) -> Option<MainAct> {
        let live = self.settings_page == SET_MAIN && !self.lock.typing();
        let p = pc.with_clip_rect(page.intersect(pc.clip_rect()));
        let fg = |g: u8| Color32::from_gray(g).gamma_multiply(t);
        let mut act = None;
        // ✕ at the left of the title
        let x = Rect::from_min_size(page.min + Vec2::new(10.0, 12.0), Vec2::new(34.0, 34.0));
        let rx = ui.interact(x, egui::Id::unique("set_close"), if live { Sense::click() } else { Sense::hover() });
        if rx.hovered() {
            p.circle_filled(x.center(), 16.0, Color32::from_white_alpha(18));
        }
        p.text(x.center(), Align2::CENTER_CENTER, "\u{E711}", icon_font(13.0), fg(235));
        p.text(Pos2::new(x.right() + 6.0, x.center().y), Align2::LEFT_CENTER, "Settings", FontId::proportional(crate::theme::TEXT_TITLE), fg(255));
        if live && rx.clicked() {
            act = Some(MainAct::Close);
        }
        let smart_sub = if self.ai.job.is_some() { "Working\u{2026}" } else { "Faces \u{00B7} Search by description \u{00B7} Text in photos" };
        let rows: [(u8, &str, &str, &str); 5] = [
            (SET_GENERAL, "\u{E713}", "General", "Default app \u{00B7} Shortcuts \u{00B7} Accent colour \u{00B7} Keyboard shortcuts"),
            (SET_LIBRARY, "\u{E8B7}", "Library", "Folders \u{00B7} Thumbnail cache"),
            (SET_DEVICES, "\u{E8EA}", "Connected devices", "Phone backup \u{00B7} Backup drive"),
            (SET_SMART, "\u{E945}", "Smart Features", smart_sub),
            (SET_PRIVACY, "\u{E72E}", "Privacy", "Hidden people \u{00B7} Locked Folder PIN"),
        ];
        let (l, r) = (page.left() + 16.0, page.right() - 16.0);
        let hp = p;
        let (scroll, p, clip) = self.page_scroll_begin(ui, &hp, page, SET_MAIN, live);
        let mut y = page.top() + 62.0 - scroll;
        // while metadata is being changed: how far it is (nothing to click)
        if edits > 0.0 {
            let row = Rect::from_min_size(Pos2::new(l, y), Vec2::new(r - l, 56.0 * edits));
            let pr = p.with_clip_rect(row.intersect(p.clip_rect()));
            let a = t * edits;
            pr.rect_filled(row, 10.0, Color32::from_white_alpha(10).gamma_multiply(a));
            let (done, total, noun) = self.meta.progress();
            let mid = row.top() + 28.0;
            let f = (total > 0).then(|| done as f32 / total as f32);
            progress_ring(&pr, Pos2::new(row.left() + 22.0, mid), 8.0, f, ui.input(|i| i.time), self.accent.gamma_multiply(a), a);
            let text = format!("{done}/{total} {noun} changed");
            pr.text(Pos2::new(row.left() + 46.0, mid), Align2::LEFT_CENTER, text, FontId::proportional(crate::theme::TEXT_SUBTITLE), Color32::from_gray(240).gamma_multiply(a));
            y += (56.0 + 8.0) * edits;
            if self.meta.busy() {
                ui.ctx().request_repaint_after(Duration::from_millis(30));
            }
        }
        if reading > 0.0 {
            let row = Rect::from_min_size(Pos2::new(l, y), Vec2::new(r - l, 56.0 * reading));
            let pr = p.with_clip_rect(row.intersect(p.clip_rect()));
            let a = t * reading;
            pr.rect_filled(row, 10.0, Color32::from_white_alpha(10).gamma_multiply(a));
            let (done, total) = self.facts.counted();
            let mid = row.top() + 28.0;
            let f = (total > 0).then(|| done as f32 / total as f32);
            progress_ring(&pr, Pos2::new(row.left() + 22.0, mid), 8.0, f, ui.input(|i| i.time), self.accent.gamma_multiply(a), a);
            pr.text(Pos2::new(row.left() + 46.0, mid), Align2::LEFT_CENTER, self.facts.status(), FontId::proportional(crate::theme::TEXT_SUBTITLE), Color32::from_gray(240).gamma_multiply(a));
            let count = format!("{} / {}", tv_people::thousands(done as u32), tv_people::thousands(total as u32));
            pr.text(Pos2::new(row.right() - 14.0, mid), Align2::RIGHT_CENTER, count, FontId::proportional(crate::theme::TEXT_NOTE), Color32::from_gray(140).gamma_multiply(a));
            y += (56.0 + 8.0) * reading;
            if self.facts.progress().is_some() {
                ui.ctx().request_repaint_after(Duration::from_millis(if self.facts.drive_away() { 1000 } else { 30 }));
            }
        }
        for (pg, icon, title, sub) in rows {
            let row = Rect::from_min_size(Pos2::new(l, y), Vec2::new(r - l, 56.0));
            let resp = ui.interact(row, egui::Id::unique(("set_row", pg)), if live { Sense::click() } else { Sense::hover() });
            p.rect_filled(row, 10.0, Color32::from_white_alpha(if resp.hovered() { 20 } else { 10 }).gamma_multiply(t));
            p.text(Pos2::new(row.left() + 22.0, row.center().y), Align2::CENTER_CENTER, icon, icon_font(15.0), self.accent.gamma_multiply(t));
            p.text(Pos2::new(row.left() + 46.0, row.center().y - 9.0), Align2::LEFT_CENTER, title, FontId::proportional(crate::theme::TEXT_SUBTITLE), fg(240));
            p.text(Pos2::new(row.left() + 46.0, row.center().y + 10.0), Align2::LEFT_CENTER, sub, FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
            // that page's least done work, left of the arrow
            if let Some(f) = self.page_work(pg) {
                progress_ring(&p, Pos2::new(row.right() - 42.0, row.center().y), 8.0, f, ui.input(|i| i.time), self.accent.gamma_multiply(t), t);
                ui.ctx().request_repaint_after(Duration::from_millis(30));
            }
            p.text(Pos2::new(row.right() - 18.0, row.center().y), Align2::CENTER_CENTER, "\u{E76C}", icon_font(11.0), fg(160));
            if live && resp.clicked() {
                act = Some(MainAct::Open(pg));
            }
            y += 56.0 + 8.0;
        }
        self.page_scroll_end(ui, &hp, page, SET_MAIN, y - 8.0, clip, t);
        act
    }

    /// Settings › General: the default app, shortcuts to ZimaView, Appearance
    /// (the accent colour), the keyboard shortcuts and updates.
    fn general_page(&mut self, ui: &mut egui::Ui, pc: &egui::Painter, page: Rect, t: f32) {
        pc.rect_filled(page, crate::theme::R_CARD, crate::theme::CARD.gamma_multiply(t));
        let p = pc.with_clip_rect(page.intersect(pc.clip_rect()));
        let live = self.settings_page == SET_GENERAL;
        let back = Self::settings_head(ui, &p, page, t, "General", live, "general");
        let fg = |g: u8| Color32::from_gray(g).gamma_multiply(t);
        let (l, r) = (page.left() + 20.0, page.right() - 20.0);
        let hp = p;
        let (scroll, p, clip) = self.page_scroll_begin(ui, &hp, page, SET_GENERAL, live);
        let mut y = page.top() + 62.0 - scroll;

        // ---- default app
        p.text(Pos2::new(l, y), Align2::LEFT_TOP, "Default app", FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
        y += 20.0;
        p.text(Pos2::new(l, y), Align2::LEFT_TOP, "Open items from Explorer in ZimaView", FontId::proportional(crate::theme::TEXT_LABEL), fg(230));
        y += 26.0;
        let b = Rect::from_min_size(Pos2::new(l, y), Vec2::new(160.0, 32.0));
        let register = flyout_btn(ui, &p, b, "Set Default App", FontId::proportional(crate::theme::TEXT_BODY), t, live, egui::Id::unique("set_register"), "");
        y += 32.0 + 30.0;

        // ---- shortcuts to ZimaView
        p.text(Pos2::new(l, y), Align2::LEFT_TOP, "Shortcuts", FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
        y += 22.0;
        let font = FontId::proportional(crate::theme::TEXT_BODY);
        let bw = |s: &str| p.layout_no_wrap(s.into(), font.clone(), Color32::WHITE).size().x + 36.0;
        let (sa, sb) = ("Start Menu Shortcut", "Desktop Shortcut");
        let (wa, wb) = (bw(sa), bw(sb));
        let b = Rect::from_min_size(Pos2::new(l, y), Vec2::new(wa, 32.0));
        let start_menu = flyout_btn(ui, &p, b, sa, font.clone(), t, live, egui::Id::unique("set_lnk_start"), "");
        // side by side when they fit, else one under the other
        let side = l + wa + 10.0 + wb <= r;
        if !side {
            y += 32.0 + 10.0;
        }
        let b = Rect::from_min_size(Pos2::new(if side { l + wa + 10.0 } else { l }, y), Vec2::new(wb, 32.0));
        let desktop = flyout_btn(ui, &p, b, sb, font, t, live, egui::Id::unique("set_lnk_desk"), "");
        y += 32.0 + 30.0;

        // ---- appearance: the accent colour
        p.text(Pos2::new(l, y), Align2::LEFT_TOP, "Appearance", FontId::new(crate::theme::TEXT_SUBTITLE, FontFamily::Name("bold".into())), fg(235));
        y += 28.0;
        p.text(Pos2::new(l, y), Align2::LEFT_TOP, "Accent colour", FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
        y += 22.0;
        let win = crate::accent::windows().unwrap_or(crate::accent::FALLBACK);
        let mut picked: Option<Option<Color32>> = None;
        let n = crate::accent::PRESETS.len() + 1;
        let step = ((r - l) / n as f32).min(38.0);
        for i in 0..n {
            let c = if i == 0 { win } else { crate::accent::PRESETS[i - 1] };
            let pick = if i == 0 { None } else { Some(c) };
            let cc = Pos2::new(l + 14.0 + i as f32 * step, y + 14.0);
            let hit = Rect::from_center_size(cc, Vec2::splat(30.0));
            let resp = ui.interact(hit, egui::Id::unique(("set_sw", i)), if live { Sense::click() } else { Sense::hover() });
            let on = self.accent_pick == pick;
            p.circle_filled(cc, if resp.hovered() { 12.5 } else { 11.5 }, c.gamma_multiply(t));
            if i == 0 {
                // a tiny window mark: this one follows Windows
                for (dx, dy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                    p.rect_filled(Rect::from_center_size(cc + Vec2::new(dx, dy) * 2.6, Vec2::splat(4.0)), 0.5, Color32::from_black_alpha((150.0 * t) as u8));
                }
            }
            if on {
                p.circle_stroke(cc, 15.5, Stroke::new(2.0, fg(235)));
            }
            if resp.clicked() {
                picked = Some(pick);
            }
        }
        y += 40.0;
        // any colour: drag along the hues
        let strip = Rect::from_min_max(Pos2::new(l + 2.0, y), Pos2::new(r - 2.0, y + 14.0));
        let segs = 48;
        let mut mesh = egui::Mesh::default();
        for i in 0..=segs {
            let f = i as f32 / segs as f32;
            let x = strip.left() + f * strip.width();
            let c = crate::accent::from_hue(f).gamma_multiply(t);
            mesh.colored_vertex(Pos2::new(x, strip.top()), c);
            mesh.colored_vertex(Pos2::new(x, strip.bottom()), c);
            if i > 0 {
                let k = (i * 2) as u32;
                mesh.add_triangle(k - 2, k - 1, k);
                mesh.add_triangle(k - 1, k, k + 1);
            }
        }
        p.add(Shape::mesh(mesh));
        let hs = ui.interact(strip.expand2(Vec2::new(4.0, 6.0)), egui::Id::unique("set_hue"), if live { Sense::click_and_drag() } else { Sense::hover() });
        if let Some(c) = self.accent_pick.filter(|c| !crate::accent::PRESETS.contains(c)) {
            let x = strip.left() + crate::accent::hue(c) * strip.width();
            let k = Pos2::new(x, strip.center().y);
            p.circle_filled(k, 9.0, c.gamma_multiply(t));
            p.circle_stroke(k, 9.0, Stroke::new(2.0, fg(240)));
        }
        if hs.clicked() || hs.dragged() {
            if let Some(pos) = hs.interact_pointer_pos() {
                let f = ((pos.x - strip.left()) / strip.width()).clamp(0.0, 0.999);
                picked = Some(Some(crate::accent::from_hue(f)));
            }
        }
        y = strip.bottom() + 30.0;

        // ---- keyboard shortcuts
        p.text(Pos2::new(l, y), Align2::LEFT_TOP, "Keyboard shortcuts", FontId::new(crate::theme::TEXT_SUBTITLE, FontFamily::Name("bold".into())), fg(235));
        y += 28.0;
        let sense = if live { Sense::click() } else { Sense::hover() };
        let row = Rect::from_min_size(Pos2::new(l, y), Vec2::new(r - l, 34.0));
        let menus = ui.interact(row, egui::Id::unique("set_key_menus"), sense);
        p.text(Pos2::new(l, row.center().y), Align2::LEFT_CENTER, "Show in context menus", FontId::proportional(crate::theme::TEXT_LABEL), fg(230));
        let sw = Rect::from_center_size(Pos2::new(r - 20.0, row.center().y), Vec2::new(40.0, 22.0));
        super::devices_page::switch(ui, &p, sw, self.binds.in_menus, egui::Id::unique("set_key_menus_sw"), self.accent, t);
        y += 34.0 + 8.0;
        let binds = self.binds.clone();
        let font = FontId::proportional(crate::theme::TEXT_BODY);
        // the chip clicked, and the one waiting for a key
        let mut chip_hit = None;
        let mut waiting = Rect::NOTHING;
        let mut group = "";
        for info in &crate::shortcuts::TABLE {
            if info.group != group {
                group = info.group;
                y += 6.0;
                p.text(Pos2::new(l, y), Align2::LEFT_TOP, group, FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
                y += 20.0;
            }
            let mid = y + 17.0;
            p.text(Pos2::new(l, mid), Align2::LEFT_CENTER, info.label, FontId::proportional(crate::theme::TEXT_LABEL), fg(230));
            let mut texts: Vec<String> = binds.chords(info.cmd).iter().map(|c| c.label()).collect();
            if texts.is_empty() {
                texts.push("Not set".into());
            }
            // right to left, so they end at the right edge in order
            let mut x = r;
            for (slot, text) in texts.iter().enumerate().rev() {
                let wait = self.key_set == Some((info.cmd, slot));
                let text = if wait { "Press a key" } else { text.as_str() };
                let w = (p.layout_no_wrap(text.into(), font.clone(), Color32::WHITE).size().x + 20.0).max(34.0);
                let chip = Rect::from_min_size(Pos2::new(x - w, mid - 14.0), Vec2::new(w, 28.0));
                x -= w + 6.0;
                if flyout_btn(ui, &p, chip, text, font.clone(), t, live, egui::Id::unique(("set_key", info.id, slot)), "") {
                    chip_hit = Some((info.cmd, slot));
                }
                if wait {
                    waiting = chip.intersect(p.clip_rect());
                    p.rect_stroke(chip, 8.0, Stroke::new(1.5, self.accent.gamma_multiply(t)), egui::StrokeKind::Outside);
                }
            }
            y += 34.0;
        }
        y += 14.0;
        let b = Rect::from_min_size(Pos2::new(l, y), Vec2::new(160.0, 32.0));
        let reset = flyout_btn(ui, &p, b, "Reset to Defaults", font, t, live && !binds.is_default(), egui::Id::unique("set_key_reset"), "");
        y += 32.0;
        #[cfg(windows)]
        {
            y = self.update_row(ui, &p, Rect::from_min_max(Pos2::new(l, y + 30.0), Pos2::new(r, y + 30.0)), t, live);
        }
        self.page_scroll_end(ui, &hp, page, SET_GENERAL, y, clip, t);

        if !live {
            return;
        }
        if back {
            self.settings_page = SET_MAIN;
        }
        // a press anywhere but on the waiting chip stops the wait
        if self.key_set.is_some() && ui.input(|i| i.pointer.any_pressed() && !i.pointer.interact_pos().is_some_and(|q| waiting.contains(q))) {
            self.key_set = None;
        }
        if let Some(hit) = chip_hit {
            self.key_set = (self.key_set != Some(hit)).then_some(hit);
        }
        if menus.clicked() {
            let b = std::rc::Rc::make_mut(&mut self.binds);
            b.in_menus = !b.in_menus;
            b.save(&self.data_dir);
        }
        if reset {
            std::rc::Rc::make_mut(&mut self.binds).reset();
            self.binds.save(&self.data_dir);
            self.key_set = None;
        }
        if let Some(pick) = picked {
            self.set_accent(pick);
        }
        if start_menu || desktop {
            let tx = self.note_tx.clone();
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                let msg = match register::add_shortcut(desktop) {
                    Ok(_) if desktop => "Added to the desktop".to_string(),
                    Ok(_) => "Added to the Start menu".to_string(),
                    Err(e) => format!("Couldn't add the shortcut: {e}"),
                };
                let _ = tx.send(msg);
                ctx.request_repaint();
            });
        }
        if register {
            match register::register() {
                Ok(()) => {
                    register::open_default_apps_settings();
                    self.toast("Registered. In Settings, click Set default at the top.");
                }
                Err(e) => self.toast(format!("Registration failed: {e}")),
            }
        }
    }

    /// The version, how the last check went, and "Check for updates", from
    /// the top of `at` across its width. Returns where the row ends.
    #[cfg(windows)]
    fn update_row(&mut self, ui: &mut egui::Ui, p: &egui::Painter, at: Rect, t: f32, live: bool) -> f32 {
        let fg = |g: u8| Color32::from_gray(g).gamma_multiply(t);
        let state = self.update_check.load(Ordering::Acquire);
        let note = match state {
            UPDATE_CHECKING => "Checking\u{2026}",
            UPDATE_DOWNLOADING => "Downloading update\u{2026}",
            UPDATE_CURRENT => "Up to date",
            UPDATE_IN_TRAY => "Update ready in the tray menu",
            UPDATE_AT_START => "Update ready. It goes in next time ZimaView starts.",
            UPDATE_FAILED => "Couldn't check. Try again.",
            _ => "",
        };
        let font = FontId::proportional(crate::theme::TEXT_BODY);
        let label = "Check for updates";
        let w = p.layout_no_wrap(label.into(), font.clone(), Color32::WHITE).size().x + 36.0;
        let b = Rect::from_min_size(Pos2::new(at.right() - w, at.top() + 2.0), Vec2::new(w, 32.0));
        p.text(at.min, Align2::LEFT_TOP, concat!("ZimaView ", env!("CARGO_PKG_VERSION")), FontId::proportional(crate::theme::TEXT_LABEL), fg(230));
        // (wraps short of the button)
        let note = p.layout(note.into(), FontId::proportional(crate::theme::TEXT_NOTE), fg(140), b.left() - 10.0 - at.left());
        let bottom = b.bottom().max(at.top() + 20.0 + note.size().y);
        p.galley(Pos2::new(at.left(), at.top() + 20.0), note, fg(140));
        let busy = matches!(state, UPDATE_CHECKING | UPDATE_DOWNLOADING);
        if flyout_btn(ui, p, b, label, font, t, live && !busy, egui::Id::unique("set_update"), "") {
            self.check_for_updates(ui.ctx());
        }
        bottom
    }

    /// Check on a thread of its own, which may take as long as a download.
    #[cfg(windows)]
    fn check_for_updates(&mut self, ctx: &egui::Context) {
        let (state, ctx) = (self.update_check.clone(), ctx.clone());
        state.store(UPDATE_CHECKING, Ordering::Release);
        ctx.request_repaint();
        let spawned = std::thread::Builder::new().name("update-check".into()).spawn(move || {
            let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let app = crate::update::app_dir()?;
                let downloading = || {
                    state.store(UPDATE_DOWNLOADING, Ordering::Release);
                    ctx.request_repaint();
                };
                let found = crate::online::check(&app, &downloading);
                if let Err(e) = &found {
                    crate::update::log(&app, &format!("check: {e:#}"));
                }
                found.ok()
            }));
            let now = match checked {
                Ok(Some(crate::online::Check::Current)) => UPDATE_CURRENT,
                Ok(Some(crate::online::Check::Ready { .. })) if crate::agent::sys::agent_window().is_some() => UPDATE_IN_TRAY,
                Ok(Some(crate::online::Check::Ready { .. })) => UPDATE_AT_START,
                // (a panic is in crash.log)
                _ => UPDATE_FAILED,
            };
            state.store(now, Ordering::Release);
            ctx.request_repaint();
        });
        if let Err(e) = spawned {
            if let Some(app) = crate::update::app_dir() {
                crate::update::log(&app, &format!("check: {e}"));
            }
            self.update_check.store(UPDATE_FAILED, Ordering::Release);
        }
    }

    /// Settings › Privacy: Hidden People, and the Locked Folder's PIN.
    fn privacy_page(&mut self, ui: &mut egui::Ui, pc: &egui::Painter, page: Rect, t: f32) {
        pc.rect_filled(page, crate::theme::R_CARD, crate::theme::CARD.gamma_multiply(t));
        let p = pc.with_clip_rect(page.intersect(pc.clip_rect()));
        let live = self.settings_page == SET_PRIVACY && !self.lock.typing();
        let back = Self::settings_head(ui, &p, page, t, "Privacy", live, "privacy");
        let fg = |g: u8| Color32::from_gray(g).gamma_multiply(t);
        let (l, r) = (page.left() + 16.0, page.right() - 16.0);
        let hp = p;
        let (scroll, p, clip) = self.page_scroll_begin(ui, &hp, page, SET_PRIVACY, live);
        let mut y = page.top() + 62.0 - scroll;
        let n_hidden = self.people.hidden_people().len();
        let has_pin = self.pin_saved().is_some();
        let rows = [
            ("\u{ED1A}", "Hidden People", if n_hidden == 0 { "Nobody is hidden".to_string() } else { format!("{} hidden", tv_people::thousands(n_hidden as u32)) }, true),
            (
                "\u{E72E}",
                if has_pin { "Change Locked Folder PIN" } else { "Set Locked Folder PIN" },
                if has_pin { "Your current PIN first, then the new one twice".to_string() } else { "4 digits to open your Locked Folder".to_string() },
                false,
            ),
        ];
        let mut hit = [false; 2];
        for (i, (icon, title, sub, more)) in rows.iter().enumerate() {
            let row = Rect::from_min_size(Pos2::new(l, y), Vec2::new(r - l, 56.0));
            let resp = ui.interact(row, egui::Id::unique(("set_priv", i)), if live { Sense::click() } else { Sense::hover() });
            p.rect_filled(row, 10.0, Color32::from_white_alpha(if resp.hovered() { 20 } else { 10 }).gamma_multiply(t));
            p.text(Pos2::new(row.left() + 22.0, row.center().y), Align2::CENTER_CENTER, *icon, icon_font(15.0), self.accent.gamma_multiply(t));
            p.text(Pos2::new(row.left() + 46.0, row.center().y - 9.0), Align2::LEFT_CENTER, *title, FontId::proportional(crate::theme::TEXT_SUBTITLE), fg(240));
            p.text(Pos2::new(row.left() + 46.0, row.center().y + 10.0), Align2::LEFT_CENTER, sub, FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
            if *more {
                p.text(Pos2::new(row.right() - 18.0, row.center().y), Align2::CENTER_CENTER, "\u{E76C}", icon_font(11.0), fg(160));
            }
            hit[i] = live && resp.clicked();
            y += 56.0 + 8.0;
        }
        self.page_scroll_end(ui, &hp, page, SET_PRIVACY, y - 8.0, clip, t);
        if back {
            self.settings_page = SET_MAIN;
        }
        if hit[0] {
            self.settings_page = SET_HIDDEN;
            self.hidden_covers.selected.clear();
        }
        if hit[1] {
            self.change_pin();
        }
    }

    /// Settings › Library: the folders, then the thumbnail cache.
    fn library_page(&mut self, ui: &mut egui::Ui, pc: &egui::Painter, page: Rect, t: f32) {
        pc.rect_filled(page, crate::theme::R_CARD, crate::theme::CARD.gamma_multiply(t));
        let pc = &pc.with_clip_rect(page.intersect(pc.clip_rect()));
        let live = self.settings_page == SET_LIBRARY;
        let back = Self::settings_head(ui, pc, page, t, "Library", live, "library");
        let ctx = ui.ctx().clone();
        let now_t = ctx.input(|i| i.time);
        let (l, r) = (page.left() + 20.0, page.right() - 20.0);
        let hp = pc;
        let (scroll, body_p, clip) = self.page_scroll_begin(ui, hp, page, SET_LIBRARY, live && !self.ask_thumbs_del && self.ask_remove_root.is_none());
        let pc = &body_p;
        let mut y = page.top() + 62.0 - scroll;
        let fg = |g: u8| Color32::from_gray(g).gamma_multiply(t);

        // ---- library folders
        let scanning = self.scan_rx.is_some();
        // a scan, a de-duplicate and a removal each run alone; only the buttons
        // that would collide with the running one are greyed
        let heavy = self.dedupe_rx.is_some() || self.remove_rx.is_some() || self.ask_remove_root.is_some();
        let busy = scanning || heavy || !live;
        pc.text(Pos2::new(l, y), Align2::LEFT_TOP, "Folders", FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
        y += 20.0;
        let k = |n: usize| tv_people::thousands(n as u32);
        let mut tot = format!("{} files \u{00B7} {} folders", k(self.lib_stats.files), k(self.lib_stats.folders));
        if self.lib_stats.dups > 0 {
            tot += &format!(" \u{00B7} {} duplicates", k(self.lib_stats.dups));
        }
        pc.text(Pos2::new(l, y), Align2::LEFT_TOP, tot, FontId::proportional(crate::theme::TEXT_LABEL), fg(235));
        y += 26.0;
        // the Connected Devices folders (backup drive, staging, Camera Roll) after the others
        let mut roots = self.lib_stats.roots.clone();
        roots.sort_by_key(|ri| ri.connected);
        let mut act: Option<LibAct> = None;
        if roots.is_empty() {
            pc.text(Pos2::new(l, y + 14.0), Align2::LEFT_CENTER, "No folders yet. Add an extracted Google Photos Takeout folder.", FontId::proportional(crate::theme::TEXT_BODY), fg(150));
            y += 52.0;
        }
        let mut conn_label = false;
        for ri in &roots {
            if ri.connected && !conn_label {
                conn_label = true;
                y += 4.0;
                pc.text(Pos2::new(l, y), Align2::LEFT_TOP, "Connected Devices", FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
                y += 20.0;
            }
            let row = Rect::from_min_size(Pos2::new(l, y), Vec2::new(r - l, 46.0));
            pc.rect_filled(row, 10.0, Color32::from_white_alpha(10).gamma_multiply(t));
            // hidden, as last asked for (a write still going counts)
            let hidden = self
                .after_write
                .iter()
                .filter_map(|(job, a)| match a {
                    AfterWrite::Hidden { root, on } if *root == ri.id => Some((*job, *on)),
                    _ => None,
                })
                .max()
                .map_or(ri.hidden, |x| x.1);
            // a hidden row's icon and text are dimmed, its buttons not
            let dim = t * (1.0 - 0.55 * crate::anim::animate_bool(&ctx, egui::Id::unique(("lib_dim", ri.id)), hidden, crate::anim::QUICK).clamp(0.0, 1.0));
            // buttons, right to left
            let mut bx = row.right() - 8.0;
            // the red trash: takes the folder out of the library (after a confirm)
            {
                let tr = Rect::from_min_max(Pos2::new(bx - 30.0, row.center().y - 15.0), Pos2::new(bx, row.center().y + 15.0));
                bx -= 36.0;
                let can = live && !heavy && !(scanning && self.scan_root_id == Some(ri.id));
                let rd = ui.interact(tr, egui::Id::unique(("lib_btn", ri.id, "trash")), if can { Sense::click() } else { Sense::hover() });
                crate::tip::tip(ui, &rd, "Remove this folder from ZimaView");
                let c = if !can { Color32::from_rgb(96, 46, 44) } else if rd.hovered() { Color32::from_rgb(214, 64, 64) } else { Color32::from_rgb(190, 52, 52) };
                pc.rect_filled(tr, 8.0, c.gamma_multiply(t));
                pc.text(tr.center(), Align2::CENTER_CENTER, "\u{E74D}", icon_font(14.0), Color32::from_white_alpha(if can { 255 } else { 120 }).gamma_multiply(t));
                if rd.hovered() && can {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if can && rd.clicked() {
                    act = Some(LibAct::Remove(ri.id));
                }
            }
            let mut btn = |ui: &mut egui::Ui, w: f32, text: &str, font: FontId, enabled: bool, tip: &str, salt: &str| {
                let br = Rect::from_min_max(Pos2::new(bx - w, row.center().y - 15.0), Pos2::new(bx, row.center().y + 15.0));
                bx -= w + 6.0;
                flyout_btn(ui, pc, br, text, font, t, enabled, egui::Id::unique(("lib_btn", ri.id, salt)), tip)
            };
            let scan_row = scanning && self.scan_root_id == Some(ri.id);
            if btn(ui, 30.0, I_REFRESH, icon_font(13.0), !busy && ri.online, "Rescan this folder", "scan") {
                act = Some(LibAct::Rescan(ri.id));
            }
            let (eye, eye_tip) = if hidden { ("\u{ED1A}", "Show this folder's items") } else { ("\u{E890}", "Hide this folder's items") };
            if btn(ui, 30.0, eye, icon_font(13.0), live && !heavy, eye_tip, "hide") {
                act = Some(LibAct::Hide(ri.id, !hidden));
            }
            if ri.dups > 0 {
                let label = format!("De-duplicate {}", k(ri.dups));
                let w = pc.layout_no_wrap(label.clone(), FontId::proportional(crate::theme::TEXT_BODY), Color32::WHITE).size().x + 20.0;
                if btn(ui, w, &label, FontId::proportional(crate::theme::TEXT_BODY), live && !heavy && !scan_row && ri.online, "Remove this folder's copies of items a folder above it also has", "dedupe") {
                    act = Some(LibAct::Dedupe(ri.id));
                }
            }
            let ic = Pos2::new(row.left() + 20.0, row.center().y);
            let scan_here = scanning && self.scan_root_id == Some(ri.id);
            let dedupe_here = self.dedupe_rx.is_some() && self.dedupe_root == Some(ri.id);
            let sub = if scan_here {
                let (d, n, f) = self.scan_prog;
                let (d, n) = self.scan_carry.unwrap_or((d, n));
                progress_ring(pc, ic, 9.0, (n > 0).then(|| d as f32 / n as f32), now_t, self.accent.gamma_multiply(t), t);
                ctx.request_repaint_after(Duration::from_millis(30));
                if self.scan_carry.is_some() {
                    format!("Updating {} / {} items", k(d), k(n))
                } else if n > 0 {
                    format!("Scanning {} / {} folders \u{00B7} {} files", k(d), k(n), k(f))
                } else {
                    "Starting\u{2026}".into()
                }
            } else if dedupe_here {
                let (d, n) = self.dedupe_prog;
                progress_ring(pc, ic, 9.0, (n > 0).then(|| d as f32 / n as f32), now_t, self.accent.gamma_multiply(t), t);
                ctx.request_repaint_after(Duration::from_millis(30));
                format!("Moving duplicates {} / {}", k(d), k(n))
            } else if !ri.online {
                pc.text(ic, Align2::CENTER_CENTER, I_WARNING, icon_font(15.0), WARN_YELLOW.gamma_multiply(dim));
                format!("Not connected \u{00B7} {} files \u{00B7} {} folders", k(ri.files), k(ri.folders))
            } else {
                use crate::library::RootKind;
                let col = self.accent.gamma_multiply(dim);
                let glyph = |g: &str| {
                    pc.text(ic, Align2::CENTER_CENTER, g, icon_font(15.0), col);
                };
                match ri.kind {
                    RootKind::Phone => glyph("\u{E8EA}"),
                    RootKind::Laptop => glyph("\u{E7F8}"),
                    RootKind::Folder => glyph("\u{E8B7}"),
                    RootKind::Snaps => crate::snaps::paint_ghost(pc, ic, 7.5, col, 0.0),
                    RootKind::Takeout => paint_pinwheel(pc, ic, 7.5, col),
                }
                format!("{} files \u{00B7} {} folders", k(ri.files), k(ri.folders))
            };
            let sub = if hidden { sub + " \u{00B7} Hidden" } else { sub };
            let tx0 = row.left() + 40.0;
            // the path: click to change the folder's location
            let px = tx0;
            let room = ((bx - px) / 6.6).max(8.0) as usize;
            let edit_r = Rect::from_min_max(Pos2::new(tx0 - 6.0, row.top()), Pos2::new(bx.max(tx0), row.top() + 30.0));
            // moving is a scan, and one runs at a time
            let er = ui.interact(edit_r, egui::Id::unique(("lib_btn", ri.id, "edit")), if !busy { Sense::click() } else { Sense::hover() });
            crate::tip::tip(ui, &er, "Change this folder's location");
            if er.hovered() && !busy {
                pc.rect_filled(edit_r, 8.0, Color32::from_white_alpha(14).gamma_multiply(t));
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if !busy && er.clicked() {
                act = Some(LibAct::Edit(ri.id));
            }
            let pr = pc.with_clip_rect(Rect::from_min_max(Pos2::new(tx0, row.top()), Pos2::new(bx, row.bottom())).intersect(pc.clip_rect()));
            pr.text(Pos2::new(px, row.center().y - 8.0), Align2::LEFT_CENTER, middle_ellipsis(&ri.path, room), FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(235).gamma_multiply(dim));
            pr.text(Pos2::new(tx0, row.center().y + 10.0), Align2::LEFT_CENTER, sub, FontId::proportional(crate::theme::TEXT_NOTE), Color32::from_gray(140).gamma_multiply(dim));
            y += 52.0;
        }
        y += 2.0;
        // under the folders' own buttons, at the right: Rescan Library (under
        // their rescans), then Add folder (under their edits)
        let mid = y + 15.0;
        let add =Rect::from_min_max(Pos2::new(r - 8.0 - 30.0, mid - 15.0), Pos2::new(r - 8.0, mid + 15.0));
        if flyout_btn(ui, pc, add, "\u{E8F4}", icon_font(14.0), t, !busy && self.pick_rx.is_none(), egui::Id::unique("lib_add"), "Add folder: an extracted Google Photos Takeout folder") {
            act = Some(LibAct::Add);
        }
        let all = add.translate(Vec2::new(-36.0, 0.0));
        if flyout_btn(ui, pc, all, I_REFRESH, icon_font(13.0), t, !busy && !roots.is_empty(), egui::Id::unique("lib_all"), "Rescan Library: find new, changed and removed items in every folder") {
            act = Some(LibAct::All);
        }
        // at the left: Find Duplicates (byte-for-byte the same files); while
        // looking, a ring with a stop in it
        let finding = self.dupes_rx.is_some();
        let mut stop_dupes = false;
        // while looking: ring and x/y in front of the (greyed) button
        let mut dx = l;
        if finding {
            let (d, n) = self.dupes_prog;
            let ic = Pos2::new(l + 13.0, mid);
            let sr = ui.interact(Rect::from_center_size(ic, Vec2::splat(28.0)), egui::Id::unique("lib_dupes_stop"), if live { Sense::click() } else { Sense::hover() });
            if sr.hovered() {
                pc.circle_filled(ic, 14.0, Color32::from_white_alpha(18));
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            progress_ring(pc, ic, 11.0, (n > 0).then(|| d as f32 / n as f32), now_t, self.accent.gamma_multiply(t), t);
            pc.rect_filled(Rect::from_center_size(ic, Vec2::splat(7.0)), 1.5, fg(if sr.hovered() { 255 } else { 220 }));
            stop_dupes = sr.clicked();
            ctx.request_repaint_after(Duration::from_millis(30));
            let txt = if n > 0 { format!("{}/{}", k(d), k(n)) } else { "\u{2026}".to_string() };
            let g = pc.layout_no_wrap(txt, FontId::proportional(crate::theme::TEXT_BODY), fg(220));
            let gw = g.size().x;
            pc.galley(Pos2::new(l + 32.0, mid - g.size().y / 2.0), g, fg(220));
            dx = l + 32.0 + gw + 12.0;
        }
        let label = "Find Duplicates".to_string();
        if stop_dupes {
            self.stop_dupes();
        }
        let dw = pc.layout_no_wrap(label.clone(), FontId::proportional(crate::theme::TEXT_BODY), Color32::WHITE).size().x + 24.0;
        let dr = Rect::from_min_max(Pos2::new(dx, mid - 15.0), Pos2::new(dx + dw, mid + 15.0));
        if flyout_btn(ui, pc, dr, &label, FontId::proportional(crate::theme::TEXT_BODY), t, !busy && !finding && !roots.is_empty(), egui::Id::unique("lib_dupes"), "Files that are byte-for-byte the same, side by side") {
            act = Some(LibAct::Dupes);
        }
        y += 30.0 + 24.0;

        // ---- thumbnail cache
        let on_demand = crate::warm::on_demand();
        let now = now_t;
        if let Some(rx) = &self.thumbs_stats_rx {
            if let Ok(v) = rx.try_recv() {
                self.thumbs_stats = v;
                self.thumbs_stats_rx = None;
            }
        } else if self.thumbs_stats_at < 0.0 || (self.thumbs_build.is_some() && now - self.thumbs_stats_at > 5.0) {
            // on opening and after changes; every few seconds only while a build runs
            self.thumbs_stats_at = now;
            self.thumbs_stats_rx = Some(thumb_stats(&self.data_dir, &ctx));
        }
        pc.text(Pos2::new(l, y), Align2::LEFT_TOP, "Thumbnail cache", FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
        y += 22.0;
        let (bytes, n, missing) = self.thumbs_stats.unwrap_or_default();
        // not counted yet isn't empty, and nor is a cache that can't be read
        let counting = self.thumbs_stats.is_none() && self.thumbs_stats_rx.is_some();
        let unread = self.thumbs_stats.is_none() && !counting;
        let building = self.thumbs_build.is_some();
        let line = if building {
            let (d, tot) = self.thumbs_prog;
            let what = if let Some(w) = &self.thumbs_wait {
                format!("{} disconnected \u{00B7} waiting at", w.display())
            } else if self.thumbs_pause.load(std::sync::atomic::Ordering::Relaxed) {
                "Paused".into()
            } else {
                "Building\u{2026}".into()
            };
            format!("{what} {} / {}", tv_people::thousands(d as u32), tv_people::thousands(tot as u32))
        } else if counting {
            "Counting\u{2026}".to_string()
        } else if unread {
            "Couldn't read the thumbnail cache".to_string()
        } else if n == 0 {
            "No thumbnails stored".to_string()
        } else {
            format!("{} \u{00B7} {} thumbnails", fmt_bytes(bytes), tv_people::thousands(n as u32))
        };
        let line = if !building && missing > 0 { format!("{line} \u{00B7} {} without one", tv_people::thousands(missing as u32)) } else { line };
        let stats_x = if building { l + 38.0 } else { l };
        let mut pause_hit = false;
        let paused = self.thumbs_pause.load(std::sync::atomic::Ordering::Relaxed);
        if building {
            // progress circle, with pause / play in its middle
            let (d, tot) = self.thumbs_prog;
            let ic = Pos2::new(l + 14.0, y + 14.0);
            let pr = ui.interact(Rect::from_center_size(ic, Vec2::splat(30.0)), egui::Id::unique("set_th_pause"), if live { Sense::click() } else { Sense::hover() });
            if pr.hovered() {
                pc.circle_filled(ic, 13.0, Color32::from_white_alpha(18).gamma_multiply(t));
            }
            pc.text(ic, Align2::CENTER_CENTER, if paused { "\u{E768}" } else { "\u{E769}" }, icon_font(10.0), fg(235));
            pause_hit = pr.clicked();
            progress_ring(pc, ic, 13.0, (tot > 0).then(|| d as f32 / tot as f32), now, self.accent.gamma_multiply(t), t);
            ctx.request_repaint_after(Duration::from_millis(30));
        }
        let line_x = if building && self.thumbs_wait.is_some() {
            pc.text(Pos2::new(stats_x + 8.0, y + 9.0), Align2::CENTER_CENTER, I_WARNING, icon_font(14.0), WARN_YELLOW.gamma_multiply(t));
            stats_x + 22.0
        } else {
            stats_x
        };
        pc.text(Pos2::new(line_x, y), Align2::LEFT_TOP, line, FontId::proportional(crate::theme::TEXT_LABEL), fg(235));
        let path = self.data_dir.join("thumbs.db");
        let shown = path.display().to_string();
        let path_g = pc.layout_no_wrap(middle_ellipsis(&shown, 56), FontId::proportional(crate::theme::TEXT_NOTE), fg(130));
        pc.galley(Pos2::new(stats_x, y + 21.0), path_g, fg(130));
        y += 46.0;
        // Build New (Build once deleted), and a red trash beside it (as on
        // Smart Features); greyed while building
        let build_label = if on_demand { "Build" } else { "Build New" };
        let live_btns = live && !self.ask_thumbs_del && self.ask_remove_root.is_none();
        let bw = pc.layout_no_wrap(build_label.to_string(), FontId::proportional(crate::theme::TEXT_BODY), Color32::WHITE).size().x + 32.0;
        let br = Rect::from_min_size(Pos2::new(l, y), Vec2::new(bw.max(96.0), 32.0));
        let mut hit = [false; 2];
        hit[1] = flyout_btn(ui, pc, br, build_label, FontId::proportional(crate::theme::TEXT_BODY), t, (missing > 0 || unread) && !building && live_btns, egui::Id::unique("set_th_build"), "");
        if n > 0 {
            let tr = Rect::from_min_size(Pos2::new(br.right() + 8.0, y), Vec2::splat(32.0));
            let on = live_btns && !building;
            let resp = ui.interact(tr, egui::Id::unique("set_th_trash"), if on { Sense::click() } else { Sense::hover() });
            pc.rect_filled(tr, 8.0, Color32::from_white_alpha(if !on { 7 } else if resp.hovered() { 26 } else { 14 }).gamma_multiply(t));
            if resp.hovered() && on {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let red = if on { crate::theme::DANGER_TEXT } else { Color32::from_rgb(110, 70, 70) };
            pc.text(tr.center(), Align2::CENTER_CENTER, "\u{E74D}", icon_font(14.0), red.gamma_multiply(t));
            if resp.clicked() && on {
                self.ask_thumbs_del = true;
            }
        }
        self.page_scroll_end(ui, hp, page, SET_LIBRARY, y + 32.0, clip, t);
        // the trash asks first (over the whole page, not scrolled)
        let pc = hp;
        if self.ask_thumbs_del {
            let lines = vec!["Every stored thumbnail is deleted. From then on they're made as you scroll, and Build New makes them all again.".to_string()];
            let btns = [("Cancel".to_string(), false), (format!("Delete ({})", fmt_bytes(bytes)), true)];
            if let Some(i) = Self::sm_card(ui, pc, page, t, live, "Delete the thumbnail cache?", lines, &btns, "th_del") {
                self.ask_thumbs_del = false;
                hit[0] = i == 1;
            }
        }

        // the folder trash asks first too
        if let Some((id, path, files, conn)) = self.ask_remove_root.clone() {
            let mut lines = vec![format!(
                "Remove {path}? Its {} photos and videos leave ZimaView, with their faces, people, search data, edits and Trash state. Adding the folder back means scanning it and redoing all of that. Files on disk aren't touched.",
                tv_people::thousands(files as u32)
            )];
            if conn {
                lines.push("Phone backup will add it again on the next backup.".to_string());
            }
            let btns = [("Cancel".to_string(), false), ("Remove".to_string(), true)];
            if let Some(i) = Self::sm_card(ui, pc, page, t, live, "Remove this folder?", lines, &btns, "lib_rm") {
                self.ask_remove_root = None;
                if i == 1 {
                    self.start_remove_root(id, &path);
                }
            }
        }

        if !live {
            return;
        }
        if back {
            self.settings_page = SET_MAIN;
        }
        match act {
            Some(LibAct::Remove(id)) => {
                if let Some(ri) = self.lib_stats.roots.iter().find(|r| r.id == id) {
                    self.ask_remove_root = Some((id, ri.path.clone(), ri.files, ri.connected));
                }
            }
            Some(LibAct::Rescan(id)) => self.start_scan(ScanJob::Root(id)),
            Some(LibAct::Edit(id)) => self.pick_folder(Some(id)),
            Some(LibAct::Dedupe(id)) => self.ask_dedupe(id),
            Some(LibAct::Hide(id, on)) => {
                let job = self.writer.send(Box::new(move |c| tv_core::db::set_root_hidden(c, id, on)));
                self.after_write.insert(job, AfterWrite::Hidden { root: id, on });
            }
            Some(LibAct::Add) => self.pick_folder(None),
            Some(LibAct::All) => self.start_rescan(),
            Some(LibAct::Dupes) => self.find_dupes(),
            None => {}
        }
        if hit[0] {
            self.delete_thumbs();
        }
        if hit[1] {
            self.build_thumbs();
        }
        if pause_hit {
            self.thumbs_pause.fetch_xor(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Settings › Hidden People: everyone hidden, by cover and name, drawn
    /// like the People tab. A click opens their page; picked ones come
    /// back with Unhide (their covers shrink away first).
    pub(super) fn hidden_people_page(&mut self, ui: &mut egui::Ui, pc: &egui::Painter, page: Rect, t: f32) {
        let now = ui.input(|i| i.time);
        pc.rect_filled(page, crate::theme::R_CARD, crate::theme::CARD.gamma_multiply(t));
        let p = pc.with_clip_rect(page.intersect(pc.clip_rect()));
        let live = self.settings_page == SET_HIDDEN && !self.lock.typing();
        // back
        let back = Rect::from_min_size(page.min + Vec2::new(10.0, 12.0), Vec2::new(34.0, 34.0));
        let rb = ui.interact(back, egui::Id::unique("hp_back"), if live { Sense::click() } else { Sense::hover() });
        if rb.hovered() {
            p.circle_filled(back.center(), 16.0, Color32::from_white_alpha(18));
        }
        p.text(back.center(), Align2::CENTER_CENTER, "\u{E76B}", icon_font(14.0), Color32::from_gray(235).gamma_multiply(t));
        p.text(Pos2::new(back.right() + 6.0, back.center().y), Align2::LEFT_CENTER, "Hidden People", FontId::proportional(crate::theme::TEXT_TITLE), Color32::WHITE.gamma_multiply(t));
        let body = Rect::from_min_max(Pos2::new(page.left() + 16.0, page.top() + 60.0), Pos2::new(page.right() - 16.0, page.bottom() - 12.0));
        // finished shrinking: back in the People tab
        let done: Vec<i64> = self.unhiding.iter().filter(|(_, t0)| now - t0 >= 0.26).map(|(id, _)| *id).collect();
        for id in done {
            self.people.unhide(id);
            self.unhiding.retain(|(i, _)| *i != id);
        }
        let hidden: Vec<(i64, String, Option<tv_people::MediaRef>)> = self.people.hidden_people().iter().map(|p| (p.id, p.name.clone(), p.cover.clone())).collect();
        if hidden.is_empty() {
            p.text(Pos2::new(body.left() + 4.0, body.top() + 8.0), Align2::LEFT_TOP, "Nobody is hidden.", FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(150).gamma_multiply(t));
            p.text(Pos2::new(body.left() + 4.0, body.top() + 30.0), Align2::LEFT_TOP, "Hide someone with \u{2026} on their cover in their page.", FontId::proportional(crate::theme::TEXT_NOTE), Color32::from_gray(120).gamma_multiply(t));
            return;
        }
        // a little People tab: a click opens them; holding one, a right-click
        // or a sideways drag picks; Unhide at the bottom
        let body = Rect::from_min_max(body.min, Pos2::new(body.right(), body.bottom() - 52.0));
        let shown: Vec<tv_people::Person> = self.people.hidden_people().iter().filter(|h| !self.unhiding.iter().any(|(u, _)| *u == h.id)).cloned().collect();
        // picking: a ✕ at the top right stops it
        let xt = crate::anim::animate_bool(ui.ctx(), egui::Id::unique("hp_x_t"), !self.hidden_covers.selected.is_empty(), crate::anim::QUICK);
        let x_btn = Rect::from_center_size(Pos2::new(page.right() - 16.0 - 17.0, back.center().y), Vec2::splat(34.0));
        let rx = ui.interact(x_btn, egui::Id::unique("hp_x"), if live && xt > 0.5 { Sense::click() } else { Sense::hover() });
        if xt > 0.01 {
            p.circle_filled(x_btn.center(), 17.0, Color32::from_gray(if rx.hovered() { 66 } else { 48 }).gamma_multiply(t * xt));
            p.text(x_btn.center(), Align2::CENTER_CENTER, "\u{E711}", icon_font(12.0), Color32::from_gray(225).gamma_multiply(t * xt));
            if xt < 1.0 {
                ui.ctx().request_repaint();
            }
        }
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(body));
        child.set_clip_rect(body.intersect(pc.clip_rect()));
        let lay = tv_people::covers::Layout { pad: 0.0, card_min: 92.0, gap: 14.0, top: 6.0, name: crate::theme::TEXT_BODY, count: crate::theme::TEXT_NOTE, min_cols: 1 };
        let frame = tv_people::covers::Frame { interactive: live, wheel: true, extra_wheel: self.overlay_wheel, accent: self.accent, alpha: t };
        let ev = self.hidden_covers.ui(&mut child, &mut self.cache, &shown, &lay, &frame, |_, _| {});
        let n = self.hidden_covers.selected.len();
        let label = if n > 1 { format!("Unhide {n} People") } else { "Unhide".to_string() };
        let g = p.layout_no_wrap(label, FontId::new(crate::theme::TEXT_LABEL, FontFamily::Name("bold".into())), Color32::PLACEHOLDER);
        let br = Rect::from_min_size(Pos2::new(page.right() - 16.0 - g.size().x - 40.0, page.bottom() - 14.0 - 38.0), Vec2::new(g.size().x + 40.0, 38.0));
        let on = n > 0 && live;
        let resp = ui.interact(br, egui::Id::unique("hp_unhide"), if on { Sense::click() } else { Sense::hover() });
        let bg = if !on { crate::theme::OFF } else { tv_people::deep(self.accent, resp.hovered()) };
        p.rect_filled(br, 19.0, bg.gamma_multiply(t));
        p.galley(br.center() - g.size() / 2.0, g, if on { Color32::WHITE } else { Color32::from_gray(120) }.gamma_multiply(t));
        if !self.unhiding.is_empty() {
            ui.ctx().request_repaint();
        }
        if !live {
            return;
        }
        if resp.clicked() && on {
            for id in std::mem::take(&mut self.hidden_covers.selected) {
                self.unhiding.push((id, now));
            }
        }
        if rx.clicked() {
            self.hidden_covers.selected.clear();
        }
        // a click (nobody picked): their page, over the tab; closing it
        // comes back here
        if let Some(tv_people::covers::CoverEvent::Open { id, .. }) = ev {
            self.settings_open = false;
            self.open_person_page(id, None, false);
            self.hidden_return = self.pages.last().map(|p| p.id);
        }
        if rb.clicked() {
            self.settings_page = SET_PRIVACY;
        }
    }
}

/// Of two progresses, the less done (one without a total yet counts as least).
fn least(a: Option<f32>, b: Option<f32>) -> Option<f32> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        _ => None,
    }
}

//! Settings › Smart Features: the models, and the jobs that need them,
//! each started here by hand (nothing runs in the background). Each feature
//! downloads and deletes its own models; the GPU runtime both need comes
//! with whichever is downloaded first.

use super::ai::{JobKind, Pack};
use super::*;
use std::sync::atomic::Ordering;

/// What each download is, roughly (MB of 1024 KB): the models, and the
/// GPU runtime the first download brings.
const SEARCH_MB: u32 = 380;
const FACES_MB: u32 = 276;
const RUNTIME_MB: u32 = 24;

enum SAct {
    Download(Pack),
    Delete(Pack),
    Clip,
    Seed,
    ScanAll,
    Review,
    Ocr,
    Stop,
}

/// KB as MB, for "x / y MB".
fn mb(kb: usize) -> String {
    let m = kb as f64 / 1024.0;
    if m < 10.0 {
        format!("{m:.1}")
    } else {
        format!("{m:.0}")
    }
}

fn mb_bytes(b: u64) -> String {
    mb((b / 1024) as usize)
}

impl App {
    pub(super) fn smart_page(&mut self, ui: &mut egui::Ui, pc: &egui::Painter, page: Rect, t: f32) {
        let now = ui.input(|i| i.time);
        self.refresh_ai_counts(now);
        self.pump_ai_data();
        pc.rect_filled(page, crate::theme::R_CARD, crate::theme::CARD.gamma_multiply(t));
        let p = pc.with_clip_rect(page.intersect(pc.clip_rect()));
        let live = self.settings_page == 2;
        let asking = self.ai.confirm_delete.is_some() || self.ai.ask_del.is_some() || self.ai.ask_data.is_some();
        // the page under a question takes no clicks
        let live_page = live && !asking;
        let fg = |g: u8| Color32::from_gray(g).gamma_multiply(t);
        // back
        let back = Rect::from_min_size(page.min + Vec2::new(10.0, 12.0), Vec2::new(34.0, 34.0));
        let rb = ui.interact(back, egui::Id::unique("sm_back"), if live_page { Sense::click() } else { Sense::hover() });
        if rb.hovered() {
            p.circle_filled(back.center(), 16.0, Color32::from_white_alpha(18));
        }
        p.text(back.center(), Align2::CENTER_CENTER, "\u{E76B}", icon_font(14.0), fg(235));
        p.text(Pos2::new(back.right() + 6.0, back.center().y), Align2::LEFT_CENTER, "Smart Features", FontId::proportional(crate::theme::TEXT_TITLE), Color32::WHITE.gamma_multiply(t));
        // the content scrolls under the title when it doesn't fit
        let hp = p;
        let (scroll, p, clip) = self.page_scroll_begin(ui, &hp, page, 2, live_page);
        let l = page.left() + 20.0;
        let mut y = page.top() + 62.0 - scroll;
        let k = |n: i64| tv_people::thousands(n.max(0) as u32);
        let (clip_n, faces_n, named, looked, people, ocr_n) = self.ai.counts;
        let ex = self.ai.extra;
        let seed_total = self.ai.seed_total;
        // until the counts arrive (read in the background) they show as loading
        let known = self.ai.counts_known;
        let items = self.gallery.items.len() as i64;
        let photos = self.gallery.items.iter().filter(|m| !m.is_video).count() as i64;
        let (miss_clip, miss_faces) = self.ai.missing.clone();
        let job = self.ai.job.as_ref().map(|j| (j.kind, j.done.load(Ordering::Relaxed) as i64, j.total.load(Ordering::Relaxed) as i64));
        // a running job's note (whose faces, which language), after its numbers
        let note = self.ai.job.as_ref().map(|j| j.note.lock().unwrap().clone()).filter(|s| !s.is_empty());
        let busy = job.is_some() || self.ai_data_busy();
        let running = |kinds: &[JobKind]| job.filter(|j| kinds.contains(&j.0));
        let mut act: Option<SAct> = None;
        // the runtime is listed first among what's missing
        let runtime_missing = miss_clip.first().is_some_and(|f| f == "onnxruntime.dll");
        let dl_mb = |models: u32| models + if runtime_missing { RUNTIME_MB } else { 0 };
        // any of a feature's model files there (its model can be deleted)
        let has_any = |miss: &[String], pack: Pack| miss.iter().filter(|f| f.as_str() != "onnxruntime.dll").count() < pack.files().len();
        let accent = self.accent;

        // ---- the parts: a section's heading (a red trash at the right when
        // there's something to delete), a line of numbers (a ring before an
        // x/y), a button as wide as the page
        let heading = |y: &mut f32, title: &str| {
            p.text(Pos2::new(l, *y), Align2::LEFT_TOP, title, FontId::new(crate::theme::TEXT_LABEL, FontFamily::Name("bold".into())), fg(235));
            *y += 30.0;
        };
        // a line of numbers; `of`: a ring before it. While its job runs
        // (`run`) the ring has a stop in it: true when that's clicked
        let stat = |ui: &mut egui::Ui, y: &mut f32, text: String, of: Option<(i64, i64)>, run: bool| -> bool {
            let mut stop = false;
            let x = match of {
                Some((d, n)) => {
                    let f = if n > 0 { (d as f32 / n as f32).clamp(0.0, 1.0) } else { 0.0 };
                    let c = Pos2::new(l + 7.0, *y + 9.0);
                    if run {
                        let resp = ui.interact(Rect::from_center_size(c, Vec2::splat(22.0)), egui::Id::unique(("sm_stop", *y as i64)), if live_page { Sense::click() } else { Sense::hover() });
                        if resp.hovered() && live_page {
                            p.circle_filled(c, 10.5, Color32::from_white_alpha(20).gamma_multiply(t));
                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                        }
                        p.rect_filled(Rect::from_center_size(c, Vec2::splat(4.5)), 1.0, fg(if resp.hovered() { 255 } else { 225 }));
                        stop = resp.clicked() && live_page;
                    }
                    p.circle_stroke(c, 6.5, Stroke::new(2.2, Color32::from_white_alpha(30).gamma_multiply(t)));
                    if f > 0.0 {
                        let pts: Vec<Pos2> = (0..=32).map(|j| c + Vec2::angled(-std::f32::consts::FRAC_PI_2 + j as f32 / 32.0 * f * std::f32::consts::TAU) * 6.5).collect();
                        p.add(Shape::line(pts, Stroke::new(2.2, accent.gamma_multiply(t))));
                    }
                    l + 22.0
                }
                None => l,
            };
            p.text(Pos2::new(x, *y + 9.0), Align2::LEFT_CENTER, text, FontId::proportional(crate::theme::TEXT_BODY), fg(220));
            *y += 24.0;
            stop
        };
        let button = |ui: &mut egui::Ui, y: &mut f32, label: &str, enabled: bool, id: &str, trash: bool| -> (bool, bool) {
            *y += 2.0;
            let w = p.layout_no_wrap(label.to_string(), FontId::proportional(crate::theme::TEXT_BODY), Color32::WHITE).size().x + 32.0;
            let br = Rect::from_min_size(Pos2::new(l, *y), Vec2::new(w.max(96.0), 32.0));
            let hit = flyout_btn(ui, &p, br, label, FontId::proportional(crate::theme::TEXT_BODY), t, enabled && live_page, egui::Id::unique(("sm_btn", id)), "");
            let mut del = false;
            if trash {
                let tr = Rect::from_min_size(Pos2::new(br.right() + 8.0, *y), Vec2::splat(32.0));
                let on = live_page && !busy;
                let resp = ui.interact(tr, egui::Id::unique(("sm_trash", id)), if on { Sense::click() } else { Sense::hover() });
                p.rect_filled(tr, 8.0, Color32::from_white_alpha(if !on { 7 } else if resp.hovered() { 26 } else { 14 }).gamma_multiply(t));
                if resp.hovered() && on {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                let red = if on { crate::theme::DANGER_TEXT } else { Color32::from_rgb(110, 70, 70) };
                p.text(tr.center(), Align2::CENTER_CENTER, "\u{E74D}", icon_font(14.0), red.gamma_multiply(t));
                del = resp.clicked() && on;
            }
            *y += 32.0 + 18.0;
            (hit, del)
        };
        // a job's numbers while it runs, else the counts
        let with_note = |kinds: &[JobKind], s: String| -> String {
            match (running(kinds), &note) {
                (Some(_), Some(n)) => format!("{s} \u{00B7} {n}"),
                _ => s,
            }
        };
        let live_of = |kinds: &[JobKind], d: i64, n: i64| -> (i64, i64) {
            match running(kinds) {
                Some((_, jd, jn)) if jn > 0 => (jd, jn),
                _ => (d, n),
            }
        };
        // "x/y items read", or "All y items read" once there's nothing left
        // (and nothing running)
        let of = |d: i64, n: i64, what: &str, kinds: &[JobKind]| -> String {
            if n > 0 && d >= n && running(kinds).is_none() { format!("All {} {what}", k(n)) } else { format!("{}/{} {what}", k(d), k(n)) }
        };

        // ---- search by description
        let trash = clip_n > 0 || has_any(&miss_clip, Pack::Search);
        heading(&mut y, "Search by description");
        if !miss_clip.is_empty() || running(&[JobKind::Download(Pack::Search)]).is_some() {
            let dl = [JobKind::Download(Pack::Search)];
            match running(&dl) {
                Some((_, d, n)) => {
                    if stat(ui, &mut y, if n > 0 { format!("{}/{} MB downloaded", mb(d as usize), mb(n as usize)) } else { "Starting download\u{2026}".into() }, Some((d, n.max(1))), true) {
                        act = Some(SAct::Stop);
                    }
                }
                None => {
                    stat(ui, &mut y, "Model not downloaded".into(), None, false);
                }
            }
            let label = String::from(&format!("Download ({} MB)", dl_mb(SEARCH_MB)));
            if button(ui, &mut y, &label, !busy, "search_dl", false).0 {
                act = Some(SAct::Download(Pack::Search));
            }
        }
        let (d, n) = live_of(&[JobKind::Clip], clip_n - ex.hidden_clip, items);
        if stat(ui, &mut y, if known { with_note(&[JobKind::Clip], of(d, n, "items indexed", &[JobKind::Clip])) } else { "Counting\u{2026}".into() }, Some((d, n)), running(&[JobKind::Clip]).is_some()) {
            act = Some(SAct::Stop);
        }
        let label = String::from("Build New");
        let (go, del) = button(ui, &mut y, &label, !busy && miss_clip.is_empty() && clip_n - ex.hidden_clip < items, "clip", trash);
        if go {
            act = Some(SAct::Clip);
        }
        if del {
            self.ai.ask_del = Some(0);
        }
        y += 10.0;

        // ---- faces
        let trash = faces_n > 0 || looked > 0 || has_any(&miss_faces, Pack::Faces);
        heading(&mut y, "Faces");
        let have_models = miss_faces.is_empty();
        if !have_models || running(&[JobKind::Download(Pack::Faces)]).is_some() {
            let dl = [JobKind::Download(Pack::Faces)];
            match running(&dl) {
                Some((_, d, n)) => {
                    if stat(ui, &mut y, if n > 0 { format!("{}/{} MB downloaded", mb(d as usize), mb(n as usize)) } else { "Starting download\u{2026}".into() }, Some((d, n.max(1))), true) {
                        act = Some(SAct::Stop);
                    }
                }
                None => {
                    stat(ui, &mut y, "Models not downloaded".into(), None, false);
                }
            }
            let label = String::from(&format!("Download ({} MB)", dl_mb(FACES_MB)));
            if button(ui, &mut y, &label, !busy, "faces_dl", false).0 {
                act = Some(SAct::Download(Pack::Faces));
            }
        }
        if known {
            stat(ui, &mut y, format!("{} people learned", k(people)), None, false);
            stat(ui, &mut y, format!("{} suggestions unconfirmed", k(faces_n - named)), None, false);
        } else {
            stat(ui, &mut y, "Counting\u{2026}".into(), None, false);
        }
        if button(ui, &mut y, "Review Suggested Faces", !busy && faces_n > named, "review", false).0 {
            act = Some(SAct::Review);
        }
        // the last auto-add, while it can be taken back
        if let Some((batch, n)) = ex.last_auto {
            y -= 8.0;
            let label = format!("Undo last auto-add ({})", k(n));
            if button(ui, &mut y, &label, !busy && self.ai.auto_undo_rx.is_none(), "auto_undo", false).0 {
                self.undo_auto_add(batch);
                self.ai.extra.last_auto = None;
            }
        }
        // Show accuracy: a checkbox under it
        {
            y -= 8.0;
            let row = Rect::from_min_size(Pos2::new(l, y), Vec2::new(150.0, 24.0));
            let resp = ui.interact(row, egui::Id::unique("sm_acc"), if live_page { Sense::click() } else { Sense::hover() });
            let on = self.ai.show_acc;
            let bx = Rect::from_center_size(Pos2::new(l + 8.0, row.center().y), Vec2::splat(16.0));
            if on {
                p.rect_filled(bx, 4.0, accent.gamma_multiply(t));
                p.text(bx.center(), Align2::CENTER_CENTER, "\u{E73E}", icon_font(10.0), Color32::WHITE.gamma_multiply(t));
            } else {
                p.rect_stroke(bx, 4.0, Stroke::new(1.4, Color32::from_gray(if resp.hovered() { 200 } else { 150 }).gamma_multiply(t)), egui::StrokeKind::Inside);
            }
            p.text(Pos2::new(l + 24.0, row.center().y), Align2::LEFT_CENTER, "Show accuracy", FontId::proportional(crate::theme::TEXT_BODY), fg(220));
            if resp.hovered() && live_page {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if resp.clicked() && live_page {
                self.ai.show_acc = !on;
                let f = self.data_dir.join("show-accuracy");
                let _ = if self.ai.show_acc { std::fs::write(&f, "") } else { std::fs::remove_file(&f) };
                if self.faces_page().is_some() {
                    self.review_sync(now);
                }
            }
            y += 24.0 + 16.0;
        }
        // one place for Learn Assigned Faces, and Scan All Items once every
        // assigned face is learned (back to Learn when new ones are assigned)
        let scan = [JobKind::FaceScan, JobKind::FaceSelection];
        let learning = running(&[JobKind::FaceSeed]).is_some();
        let learn_slot = learning || (running(&scan).is_none() && (!known || ex.seeded < seed_total));
        let (go, del) = if learn_slot {
            // a resumed run counts on from what was learned before
            let (d, n) = match running(&[JobKind::FaceSeed]) {
                Some((_, jd, jn)) if jn > 0 => ((seed_total - jn).max(0) + jd, seed_total),
                _ => (ex.seeded, seed_total),
            };
            let stop = stat(ui, &mut y, if known { with_note(&[JobKind::FaceSeed], of(d, n, "items learned", &[JobKind::FaceSeed])) } else { "Counting\u{2026}".into() }, Some((d, n)), learning);
            let label = String::from("Learn Assigned Faces");
            let (go, del) = button(ui, &mut y, &label, !busy && have_models && seed_total > 0, "seed", trash);
            (if stop { Some(SAct::Stop) } else { go.then_some(SAct::Seed) }, del)
        } else {
            let (d, n) = live_of(&scan, looked - ex.hidden_looked, photos);
            let stop = stat(ui, &mut y, of(d, n, "items scanned for faces", &scan), Some((d, n)), running(&scan).is_some());
            let label = String::from("Scan All Items");
            let (go, del) = button(ui, &mut y, &label, !busy && have_models && people > 0 && looked - ex.hidden_looked < photos, "scan", trash);
            (if stop { Some(SAct::Stop) } else { go.then_some(SAct::ScanAll) }, del)
        };
        if go.is_some() {
            act = go;
        }
        if del {
            self.ai.ask_del = Some(1);
        }
        y += 10.0;

        // ---- text (Windows' own OCR: nothing to download)
        heading(&mut y, "Search by OCR text");
        let (d, n) = live_of(&[JobKind::Ocr], ocr_n - ex.hidden_ocr, photos);
        if stat(ui, &mut y, if known { with_note(&[JobKind::Ocr], of(d, n, "items read", &[JobKind::Ocr])) } else { "Counting\u{2026}".into() }, Some((d, n)), running(&[JobKind::Ocr]).is_some()) {
            act = Some(SAct::Stop);
        }
        let label = String::from("Read All Photos");
        let (go, del) = button(ui, &mut y, &label, !busy && ocr_n - ex.hidden_ocr < photos, "ocr", ocr_n > 0);
        if go {
            act = Some(SAct::Ocr);
        }
        if del {
            self.ai.ask_del = Some(2);
        }
        if job.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
        // (the card grows to fit, up to the window; past that it scrolls)
        self.ai.page_h = y + scroll - page.top();
        self.page_scroll_end(ui, &hp, page, 2, y - 20.0, clip, t);

        // ---- the questions before a Delete
        if let Some(pack) = self.ai.confirm_delete {
            if let Some(a) = self.delete_question(ui, &p, page, t, live, pack, clip_n, faces_n, named) {
                act = Some(a);
            }
        } else if let Some(what) = self.ai.ask_data {
            self.data_question(ui, &p, page, t, live, what, clip_n, faces_n, named, ocr_n);
        } else if let Some(what) = self.ai.ask_del {
            let model = match what {
                0 => has_any(&miss_clip, Pack::Search),
                1 => has_any(&miss_faces, Pack::Faces),
                _ => false,
            };
            let data = match what {
                0 => clip_n > 0,
                1 => faces_n > 0 || looked > 0,
                _ => ocr_n > 0,
            };
            self.delete_choice(ui, &p, page, t, live, what, data, model);
        }
        if !live {
            return;
        }
        if rb.clicked() {
            self.settings_page = 0;
            self.ai.confirm_delete = None;
            self.ai.ask_del = None;
            self.ai.ask_data = None;
        }
        match act {
            Some(SAct::Download(pack)) => self.download_models(pack),
            Some(SAct::Delete(pack)) => {
                self.ai.confirm_delete = None;
                self.delete_models(pack);
            }
            Some(SAct::Clip) => self.build_clip_index(),
            Some(SAct::Seed) => self.seed_faces(),
            Some(SAct::ScanAll) => {
                let items = self.gallery.items.to_vec();
                self.detect_faces(items, true);
            }
            Some(SAct::Review) => {
                self.settings_open = false;
                self.open_face_review(None, true);
            }
            Some(SAct::Ocr) => self.build_ocr(),
            Some(SAct::Stop) => self.stop_ai_job(),
            None => {}
        }
    }

    /// About how much a feature's data takes (0 search, 1 faces, 2 text).
    fn data_bytes(&self, what: u8) -> u64 {
        let e = self.ai.extra;
        (match what {
            0 => e.clip_b,
            1 => e.faces_b,
            _ => e.ocr_b,
        })
        .max(0) as u64
    }

    /// A card in the middle of the page, the page dimmed under it: a title,
    /// lines of text, and a row of buttons (label, red) sharing its width.
    /// Returns the button clicked; a click beside the card is the first.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn sm_card(ui: &mut egui::Ui, p: &egui::Painter, page: Rect, t: f32, live: bool, title: &str, lines: Vec<String>, btns: &[(String, bool)], salt: &str) -> Option<usize> {
        p.rect_filled(page, 14.0, Color32::from_black_alpha(150).gamma_multiply(t));
        let w = (page.width() - 40.0).min(420.0);
        let wrap = w - 40.0;
        let galleys: Vec<_> = lines.into_iter().map(|s| p.layout(s, FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(215).gamma_multiply(t), wrap)).collect();
        let body_h: f32 = galleys.iter().map(|g| g.size().y + 10.0).sum();
        // the first two buttons share a row; any more get a row each, full width
        let rows = btns.len().saturating_sub(2) + 1;
        let h = 20.0 + 26.0 + body_h + 12.0 + rows as f32 * 42.0 - 8.0 + 20.0;
        let card = Rect::from_center_size(page.center(), Vec2::new(w, h));
        let back = ui.interact(page, egui::Id::unique((salt, "back")), if live { Sense::click() } else { Sense::hover() });
        let card_hit = ui.interact(card, egui::Id::unique((salt, "card")), Sense::click());
        p.rect_filled(card, crate::theme::R_MENU, crate::theme::RAISED.gamma_multiply(t));
        p.rect_stroke(card, 12.0, Stroke::new(1.0, Color32::from_white_alpha(22).gamma_multiply(t)), egui::StrokeKind::Inside);
        let mut y = card.top() + 20.0;
        p.text(Pos2::new(card.left() + 20.0, y), Align2::LEFT_TOP, title, FontId::proportional(crate::theme::TEXT_TITLE), Color32::WHITE.gamma_multiply(t));
        y += 26.0;
        for g in galleys {
            let gh = g.size().y;
            p.galley(Pos2::new(card.left() + 20.0, y), g, Color32::WHITE);
            y += gh + 10.0;
        }
        y += 12.0;
        // the buttons share the card's width
        let n = btns.len().clamp(1, 2) as f32;
        let bw = (w - 40.0 - 8.0 * (n - 1.0)) / n;
        let mut out = None;
        for (i, (label, red)) in btns.iter().enumerate() {
            let br = if i < 2 {
                Rect::from_min_size(Pos2::new(card.left() + 20.0 + i as f32 * (bw + 8.0), y), Vec2::new(bw, 34.0))
            } else {
                Rect::from_min_size(Pos2::new(card.left() + 20.0, y + (i - 1) as f32 * 42.0), Vec2::new(w - 40.0, 34.0))
            };
            if *red {
                let rd = ui.interact(br, egui::Id::unique((salt, i)), if live { Sense::click() } else { Sense::hover() });
                let c = if rd.hovered() { Color32::from_rgb(214, 64, 64) } else { Color32::from_rgb(190, 52, 52) };
                p.rect_filled(br, 8.0, c.gamma_multiply(t));
                p.text(br.center(), Align2::CENTER_CENTER, label, FontId::proportional(crate::theme::TEXT_BODY), Color32::WHITE.gamma_multiply(t));
                if rd.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                if rd.clicked() {
                    out = Some(i);
                }
            } else if flyout_btn(ui, p, br, label, FontId::proportional(crate::theme::TEXT_BODY), t, live, egui::Id::unique((salt, i)), "") {
                out = Some(i);
            }
        }
        if live && out.is_none() && back.clicked() && !card_hit.hovered() {
            out = Some(0);
        }
        if live { out } else { None }
    }

    /// The trash on a feature: what to delete (its data, its model), or not.
    #[allow(clippy::too_many_arguments)]
    fn delete_choice(&mut self, ui: &mut egui::Ui, p: &egui::Painter, page: Rect, t: f32, live: bool, what: u8, data: bool, model: bool) {
        let data_mb = format!("{} MB", mb_bytes(self.data_bytes(what)));
        let model_mb = match what {
            0 => Some(Pack::Search),
            1 => Some(Pack::Faces),
            _ => None,
        }
        .map(|pk| {
            let (own, rt) = self.models_size(pk);
            format!("{} MB", mb_bytes(own + rt))
        })
        .unwrap_or_default();
        let (title, lines) = match what {
            0 => ("Delete search data?", {
                let mut v = Vec::new();
                if data {
                    v.push("Delete Data removes the index of your items. Searching by description then needs Build New again.".to_string());
                }
                if model {
                    v.push("Delete Model removes the downloaded model. Searching by description then needs it downloaded again.".to_string());
                }
                v
            }),
            1 => ("Delete face data?", {
                let mut v = Vec::new();
                if data {
                    v.push("Delete Data removes the faces found, the suggestions and the faces you confirmed in review.".to_string());
                }
                if model {
                    v.push("Delete Model removes the downloaded face models. Face features then need them downloaded again.".to_string());
                }
                v
            }),
            _ => ("Delete text read from photos?", vec!["\"Quoted\" searches stop finding words in your photos until you run Read All Photos again.".to_string()]),
        };
        let mut btns: Vec<(String, bool)> = vec![("Cancel".to_string(), false)];
        let mut kinds = vec![0u8];
        if what == 2 {
            btns.push((format!("Delete ({data_mb})"), true));
            kinds.push(1);
        } else {
            if data {
                btns.push((format!("Delete Data ({data_mb})"), true));
                kinds.push(2);
            }
            if model {
                btns.push((format!("Delete Model ({model_mb})"), true));
                kinds.push(3);
            }
        }
        let Some(i) = Self::sm_card(ui, p, page, t, live, title, lines, &btns, "sm_choice") else { return };
        self.ai.ask_del = None;
        match kinds[i] {
            1 => self.delete_ai_data(what),
            2 => self.ai.ask_data = Some(what),
            3 => self.ai.confirm_delete = Some(if what == 0 { Pack::Search } else { Pack::Faces }),
            _ => {}
        }
    }

    /// Before deleting a feature's data: what it affects and what you'd redo.
    #[allow(clippy::too_many_arguments)]
    fn data_question(&mut self, ui: &mut egui::Ui, p: &egui::Painter, page: Rect, t: f32, live: bool, what: u8, clip_n: i64, faces_n: i64, named: i64, ocr_n: i64) {
        let k = |n: i64| tv_people::thousands(n.max(0) as u32);
        let (title, lines) = match what {
            0 => (
                "Delete the search index?",
                vec![
                    format!("The index of {} items is deleted. Searching by description finds nothing until you run Build New again, which looks at every item once more.", k(clip_n)),
                    "The model stays, and your usual search and \"quoted\" text search aren't affected.".to_string(),
                ],
            ),
            1 => (
                "Delete the face data?",
                vec![
                    format!("The {} faces found, the suggestions and the {} you confirmed in face review are deleted. Only Them and face-centred covers stop working until faces are found again.", k(faces_n), k(named)),
                    "To get them back: Learn Assigned Faces, Scan All Items, then Review Suggested Faces again.".to_string(),
                    "People on your items (from Takeout and the ones you added yourself) aren't touched, and the models stay.".to_string(),
                ],
            ),
            _ => ("Delete the text read from photos?", vec![format!("The text read from {} items is deleted. Read All Photos reads it again.", k(ocr_n))]),
        };
        let btns = [("Cancel".to_string(), false), (format!("Delete ({} MB)", mb_bytes(self.data_bytes(what))), true)];
        let Some(i) = Self::sm_card(ui, p, page, t, live, title, lines, &btns, "sm_data") else { return };
        self.ai.ask_data = None;
        if i == 1 {
            self.delete_ai_data(what);
        }
    }

    /// Before deleting `pack`'s models: what it frees, what stops working
    /// and what would have to be done again.
    #[allow(clippy::too_many_arguments)]
    fn delete_question(&mut self, ui: &mut egui::Ui, p: &egui::Painter, page: Rect, t: f32, live: bool, pack: Pack, clip_n: i64, faces_n: i64, named: i64) -> Option<SAct> {
        let k = |n: i64| tv_people::thousands(n.max(0) as u32);
        let (own, rt) = self.models_size(pack);
        let (title, mut lines) = match pack {
            Pack::Search => (
                "Delete the search model?",
                vec![
                    format!("Search by description stops working until you download the model again ({SEARCH_MB} MB)."),
                    if clip_n > 0 {
                        format!("Your index of {} items is kept, so you won't need to build it again. Your usual search and \"quoted\" text search aren't affected.", k(clip_n))
                    } else {
                        "Your usual search and \"quoted\" text search aren't affected.".to_string()
                    },
                ],
            ),
            Pack::Faces => (
                "Delete the face models?",
                vec![
                    format!("Learn Assigned Faces, Scan All Items and Auto Detect Faces stop working until you download the models again ({FACES_MB} MB)."),
                    if faces_n > 0 {
                        format!("The {} faces found and the {} you confirmed are kept, along with Only Them and face-centred covers, so nothing needs redoing after a new download.", k(faces_n), k(named))
                    } else {
                        "No faces have been found yet, so nothing else is lost.".to_string()
                    },
                ],
            ),
        };
        if rt > 0 {
            let other = match pack {
                Pack::Search => "the face models",
                Pack::Faces => "the search model",
            };
            lines.push(format!("The GPU runtime goes too, since {other} aren't downloaded either. Whichever you download next brings it back ({RUNTIME_MB} MB more)."));
        }
        let btns = [("Cancel".to_string(), false), (format!("Delete Model ({} MB)", mb_bytes(own + rt)), true)];
        let i = Self::sm_card(ui, p, page, t, live, title, lines, &btns, "sm_model")?;
        if i == 1 {
            return Some(SAct::Delete(pack));
        }
        self.ai.confirm_delete = None;
        None
    }
}

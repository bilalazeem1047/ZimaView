//! The Locked Folder: items kept out of the Gallery, People, the map and
//! search, shown only after a 4-digit PIN. Takeout's own "Locked Folder"
//! items start there. Locking marks items in library.db (every copy of the
//! file); the files themselves stay where they are.

use super::*;
use pages::PageKind;
use tv_people::MediaRef;

const PIN_FILE: &str = "locked-pin.txt";
const PIN_LEN: usize = 4;

#[derive(Clone, PartialEq)]
enum Step {
    /// Choosing a new PIN.
    Create,
    /// The same again (the first try kept here).
    Confirm(String),
    Unlock,
}

/// What a PIN typed right goes on to do.
enum Then {
    Open,
    Lock(Vec<MediaRef>),
    /// Settings › Privacy: the current PIN, then a new one twice.
    Change,
    /// An Undo (or redo) that puts locked items in plain view.
    Replay { id: u64, redo: bool },
}

struct Pad {
    step: Step,
    typed: String,
    then: Then,
    /// A wrong PIN: the dots shake (seconds since).
    shake: Option<f64>,
    closing: bool,
}

pub(super) struct Lock {
    pad: Option<Pad>,
    t: Spring,
}

impl Lock {
    pub fn new() -> Self {
        Lock { pad: None, t: Spring::with(0.0, crate::anim::POP, 0.002) }
    }
    /// The keypad has the keyboard.
    pub fn typing(&self) -> bool {
        self.pad.as_ref().is_some_and(|p| !p.closing)
    }
}

/// A stable hash of the PIN (FNV-1a, salted and stretched). Four digits is a
/// door, not a safe: this keeps it out of plain sight in the file.
fn hash(salt: u64, pin: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ salt;
    for _ in 0..20_000 {
        for b in pin.bytes().chain(salt.to_le_bytes()) {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

impl App {
    pub(super) fn pin_saved(&self) -> Option<(u64, u64)> {
        let s = std::fs::read_to_string(self.data_dir.join(PIN_FILE)).ok()?;
        let (a, b) = s.trim().split_once(' ')?;
        Some((u64::from_str_radix(a, 16).ok()?, u64::from_str_radix(b, 16).ok()?))
    }

    fn save_pin(&self, pin: &str) -> bool {
        let salt = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(7) ^ std::process::id() as u64;
        std::fs::write(self.data_dir.join(PIN_FILE), format!("{salt:x} {:x}", hash(salt, pin))).is_ok()
    }

    fn start_pad(&mut self, then: Then) {
        let step = if self.pin_saved().is_some() { Step::Unlock } else { Step::Create };
        self.lock.pad = Some(Pad { step, typed: String::new(), then, shake: None, closing: false });
        self.lock.t.target = 1.0;
    }

    /// Settings › Privacy: change the PIN (or set one when there is none).
    pub(super) fn change_pin(&mut self) {
        self.start_pad(Then::Change);
    }

    /// The sidebar's Locked Folder button: the PIN (or a new one), then the folder.
    pub(super) fn open_locked(&mut self) {
        if self.pages.iter().any(|p| matches!(p.kind, PageKind::Locked) && !p.sheet.closing()) {
            return;
        }
        self.start_pad(Then::Open);
    }

    /// The PIN, then step `id` of the history is replayed.
    pub(super) fn ask_pin_for_step(&mut self, id: u64, redo: bool) {
        self.start_pad(Then::Replay { id, redo });
    }

    /// Move to the Locked Folder (a PIN is made first, the first time).
    pub(super) fn lock_items(&mut self, items: Vec<MediaRef>) {
        if items.is_empty() {
            return;
        }
        if self.pin_saved().is_none() {
            self.start_pad(Then::Lock(items));
        } else {
            self.set_locked(&items, true);
        }
    }

    /// Lock / unlock in the library, then everything that shows items follows.
    pub(super) fn set_locked(&mut self, items: &[MediaRef], on: bool) {
        let ids: Vec<i64> = items.iter().map(|m| m.id).collect();
        // written on the library's worker; the gallery and map re-read it
        // after (`pump_writes`), the pages change now
        let w_ids = ids.clone();
        let job = self.writer.send(Box::new(move |c| tv_core::db::set_locked(c, &w_ids, on)));
        self.after_write.insert(job, crate::app::AfterWrite::Locked);
        let what = tv_people::items(items.len() as u32);
        // locked from the viewer: it leaves the viewer too (and where it was
        // is kept, for Undo)
        let mut spot = None;
        if on && self.current().is_some_and(|c| items.iter().any(|m| &m.path == c)) {
            spot = self.viewer_spot();
            self.drop_current();
        }
        let msg = if on { format!("Moved {what} to Locked Folder") } else { format!("Moved {what} out of Locked Folder") };
        self.toast_undo(msg, Undo::Lock { items: items.to_vec(), on, spot });
        self.history.link_write(job);
        let gone: std::collections::HashSet<i64> = ids.into_iter().collect();
        for p in self.pages.iter_mut() {
            let locked_page = matches!(p.kind, PageKind::Locked);
            if p.grid.selecting && !p.grid.pick {
                p.grid.exit_selection();
            }
            // the items leave the pages they were on (and the Locked page gains them)
            let base: Vec<MediaRef> = if locked_page == on {
                if !on {
                    continue;
                }
                let mut v: Vec<MediaRef> = p.base.to_vec();
                let have: std::collections::HashSet<i64> = v.iter().map(|m| m.id).collect();
                v.extend(items.iter().filter(|m| !have.contains(&m.id) && !self.hidden_seen.ids.contains(&m.id)).cloned());
                v.sort_by(|a, b| b.taken.cmp(&a.taken).then(a.id.cmp(&b.id)));
                v
            } else {
                p.base.iter().filter(|m| !gone.contains(&m.id)).cloned().collect()
            };
            if base.len() == p.base.len() {
                continue;
            }
            if let PageKind::Person { count, .. } = &mut p.kind {
                *count = base.len();
            }
            p.base = base.into();
            p.grid.morph_next = true;
            let b = p.base.clone();
            p.grid.set_items(b);
        }
        if self.gallery.grid.selecting {
            self.gallery.grid.exit_selection();
        }
    }

    /// Read on a worker; the page slides up once its items are in
    /// (`pump_locked_page`).
    fn open_locked_page(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel();
        let (db, ctx) = (self.data_dir.join("library.db"), self.ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(crate::gallery::load_where(&db, true).unwrap_or_default());
            ctx.request_repaint();
        });
        self.locked_rx = Some(rx);
    }

    pub(super) fn pump_locked_page(&mut self) {
        let Some(items) = self.locked_rx.as_ref().and_then(|rx| rx.try_recv().ok()) else { return };
        self.locked_rx = None;
        self.push_page(PageKind::Locked, items.into(), Fit::Full, false);
    }

    /// The keypad: a PIN to make (twice) or to type.
    pub(super) fn draw_pin_pad(&mut self, ui: &mut egui::Ui, full: Rect) {
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        if self.lock.t.step(dt) {
            ui.ctx().request_repaint();
        }
        let t = self.lock.t.value.clamp(0.0, 1.0);
        if self.lock.pad.as_ref().is_some_and(|p| p.closing) && t <= 0.01 {
            self.lock.pad = None;
        }
        let Some(pad) = self.lock.pad.as_mut() else { return };
        let live = !pad.closing;
        let now = ui.input(|i| i.time);
        let p = ui.painter_at(full);
        p.rect_filled(full, 0.0, Color32::from_black_alpha((crate::theme::SCRIM_ALPHA * t) as u8));
        let back = ui.interact(full, egui::Id::unique("pin_back"), Sense::click_and_drag());
        let key = 64.0;
        let gap = 18.0;
        let w = 3.0 * key + 2.0 * gap + 56.0;
        let h = 150.0 + 4.0 * key + 3.0 * gap + 34.0;
        let card = Rect::from_center_size(full.center(), Vec2::new(w, h) * (0.94 + 0.06 * t));
        p.rect(card, crate::theme::R_CARD, crate::theme::CARD.gamma_multiply(t), Stroke::new(1.0, Color32::from_white_alpha((20.0 * t) as u8)), egui::StrokeKind::Inside);
        let fg = Color32::from_gray(240).gamma_multiply(t);
        p.text(Pos2::new(card.center().x, card.top() + 34.0), Align2::CENTER_CENTER, "\u{E72E}", icon_font(20.0), self.accent.gamma_multiply(t));
        let changing = matches!(pad.then, Then::Change);
        let (title, sub) = match (&pad.step, changing) {
            (Step::Create, true) => ("New PIN", "Choose 4 new digits"),
            (Step::Create, false) => ("Set a PIN", "4 digits to open your Locked Folder"),
            (Step::Confirm(_), _) => ("Confirm PIN", "Type it again"),
            (Step::Unlock, true) => ("Change PIN", "Enter your current PIN"),
            (Step::Unlock, false) => ("Locked Folder", "Enter your PIN"),
        };
        p.text(Pos2::new(card.center().x, card.top() + 66.0), Align2::CENTER_CENTER, title, FontId::new(crate::theme::TEXT_TITLE, FontFamily::Name("bold".into())), fg);
        p.text(Pos2::new(card.center().x, card.top() + 88.0), Align2::CENTER_CENTER, sub, FontId::proportional(crate::theme::TEXT_BODY), Color32::from_gray(150).gamma_multiply(t));
        // the dots (a wrong PIN shakes them)
        let mut dx = 0.0;
        if let Some(s) = pad.shake {
            let e = (now - s) as f32;
            if e < 0.45 {
                dx = (e * 55.0).sin() * 12.0 * (1.0 - e / 0.45);
                ui.ctx().request_repaint();
            } else {
                pad.shake = None;
            }
        }
        let cy = card.top() + 122.0;
        for k in 0..PIN_LEN {
            let c = Pos2::new(card.center().x + (k as f32 - 1.5) * 24.0 + dx, cy);
            if k < pad.typed.len() {
                p.circle_filled(c, 6.0, fg);
            } else {
                p.circle_stroke(c, 6.0, Stroke::new(1.5, Color32::from_gray(130).gamma_multiply(t)));
            }
        }
        // the keys: 1-9, then 0 and delete
        let mut press: Option<char> = None;
        let top = card.top() + 150.0;
        for k in 0..12 {
            let (row, col) = (k / 3, k % 3);
            let label = match k {
                0..=8 => char::from(b'1' + k as u8),
                9 => continue,
                10 => '0',
                _ => '<',
            };
            let c = Pos2::new(card.center().x + (col as f32 - 1.0) * (key + gap), top + key / 2.0 + row as f32 * (key + gap));
            let r = Rect::from_center_size(c, Vec2::splat(key));
            let resp = if live { Some(ui.interact(r, egui::Id::unique(("pin_key", k)), Sense::click())) } else { None };
            let down = resp.as_ref().is_some_and(|r| r.is_pointer_button_down_on());
            let hot = resp.as_ref().is_some_and(|r| r.hovered());
            if label == '<' {
                if hot {
                    p.circle_filled(c, key / 2.0, Color32::from_white_alpha(10));
                }
                p.text(c, Align2::CENTER_CENTER, "\u{E750}", icon_font(18.0), fg);
            } else {
                let fill = if down { Color32::from_gray(90) } else if hot { Color32::from_gray(62) } else { Color32::from_gray(48) };
                p.circle_filled(c, key / 2.0, fill.gamma_multiply(t));
                p.text(c, Align2::CENTER_CENTER, label.to_string(), FontId::new(24.0, FontFamily::Proportional), fg);
            }
            if resp.is_some_and(|r| r.clicked()) {
                press = Some(label);
            }
        }
        // the keyboard too
        if live {
            ui.input_mut(|i| {
                for (k, c) in [
                    (Key::Num0, '0'), (Key::Num1, '1'), (Key::Num2, '2'), (Key::Num3, '3'), (Key::Num4, '4'),
                    (Key::Num5, '5'), (Key::Num6, '6'), (Key::Num7, '7'), (Key::Num8, '8'), (Key::Num9, '9'),
                    (Key::Backspace, '<'), (Key::Escape, 'x'),
                ] {
                    if i.consume_key(egui::Modifiers::NONE, k) {
                        press = Some(c);
                    }
                }
            });
        }
        let outside = back.clicked() && !card.contains(back.interact_pointer_pos().unwrap_or(card.center()));
        if live && (outside || press == Some('x')) {
            pad.closing = true;
            self.lock.t.target = 0.0;
            return;
        }
        match press {
            Some('<') => {
                pad.typed.pop();
            }
            Some(d) if d.is_ascii_digit() && pad.typed.len() < PIN_LEN => pad.typed.push(d),
            _ => {}
        }
        if pad.typed.len() < PIN_LEN || !live {
            return;
        }
        let typed = std::mem::take(&mut pad.typed);
        let done = match pad.step.clone() {
            Step::Create => {
                pad.step = Step::Confirm(typed);
                false
            }
            Step::Confirm(first) if first == typed => true,
            Step::Confirm(_) => {
                // didn't match: start over
                pad.step = Step::Create;
                pad.shake = Some(now);
                false
            }
            Step::Unlock => {
                let ok = self.pin_saved().is_some_and(|(salt, h)| hash(salt, &typed) == h);
                if !ok {
                    if let Some(pad) = self.lock.pad.as_mut() {
                        pad.shake = Some(now);
                    }
                } else if let Some(pad) = self.lock.pad.as_mut().filter(|p| matches!(p.then, Then::Change)) {
                    // the right PIN: now the new one
                    pad.step = Step::Create;
                    return;
                }
                ok
            }
        };
        if !done {
            return;
        }
        let Some(pad) = self.lock.pad.as_mut() else { return };
        let then = std::mem::replace(&mut pad.then, Then::Open);
        let created = matches!(pad.step, Step::Confirm(_));
        pad.closing = true;
        self.lock.t.target = 0.0;
        if created {
            if let Step::Confirm(pin) = pad.step.clone() {
                if !self.save_pin(&pin) {
                    self.toast("Couldn't save the PIN".to_string());
                    return;
                }
            }
        }
        match then {
            Then::Open => self.open_locked_page(),
            Then::Lock(items) => self.set_locked(&items, true),
            Then::Change => self.toast("Locked Folder PIN changed".to_string()),
            Then::Replay { id, redo } => self.replay_step(id, redo),
        }
    }
}

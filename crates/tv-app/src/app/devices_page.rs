//! Settings > Connected devices: phone backup on or off, the phones seen,
//! the backup drive, what waits on the laptop, recent runs. Everything that
//! can block (backup.db, the drive, the phones list, the folder picker, the
//! registry, the agent) runs on a background thread; the page only draws
//! the last snapshot and sends requests.

use super::settings::SET_DEVICES;
use super::*;
use crate::agent::sys;
use std::sync::atomic::{AtomicU32, Ordering};
use tv_backup::store::{self, Config, Device, Run, Spread, Status, CAMERA_KEY};
use tv_backup::drive;

/// A phone from backup.db, and whether it is plugged in now.
#[derive(Clone)]
pub(super) struct Phone {
    pub dev: Device,
    pub connected: bool,
    /// The agent is probing or counting it right now.
    pub checking: bool,
    /// How far that count is, 0 to 1, once there is something to measure.
    pub check: Option<f32>,
}

/// Everything the page shows, read in the background.
#[derive(Clone, Default)]
pub(super) struct Snap {
    /// A full read has arrived.
    pub loaded: bool,
    full: bool,
    epoch: u64,
    pub cfg: Config,
    pub phones: Vec<Phone>,
    /// The backup folder, when the drive is plugged in.
    pub drive_here: Option<PathBuf>,
    pub drive_free: u64,
    /// (items, bytes) waiting on the laptop.
    pub staged: (u64, u64),
    /// Where each device's media lives (phone, laptop, drive).
    pub spreads: std::collections::HashMap<i64, Spread>,
    pub runs: Vec<Run>,
    /// The agent's running job.
    pub status: Option<Status>,
    /// The agent is running.
    pub agent: bool,
}

/// A finished background action.
struct Done {
    toast: Option<String>,
    /// It wrote something (the next read must come after it).
    write: bool,
    /// The folder picker is closed.
    pick_done: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Ask {
    Baseline(i64),
    Forget(i64),
}

/// What the page body asked for.
enum DevAct {
    Toggle(bool),
    Camera(bool),
    Open(i64),
    /// Choose the backup drive folder.
    Choose,
    /// Change the laptop folder.
    Staging,
    Cancel,
    /// An agent command.
    Send(String),
    Toast(String),
    /// An import from this phone to "laptop" or "drive": ask about the scan first.
    AskScan(i64, &'static str),
}

/// The open "scan for faces?" question.
struct ScanAsk {
    id: i64,
    to: &'static str,
    /// The drive's name.
    label: String,
}

/// What a diagram line's dashes show.
#[derive(Clone, Copy)]
enum Fill {
    Idle,
    /// Its job runs: (done, total).
    At(u64, u64),
    /// Just ended complete.
    Full,
}

/// The last progress seen on a line (egui temp memory).
#[derive(Clone, Copy)]
struct Seen {
    total: u64,
    /// Ended complete: stay full until then.
    until: Option<f64>,
}

/// Lit dashes of a running line of `n`: one from the start, never all.
fn filled(done: u64, total: u64, n: usize) -> usize {
    if n < 2 {
        return 0;
    }
    let k = if total == 0 { 0 } else { (done.min(total) as u128 * (n as u128 - 1) / total as u128) as usize };
    (1 + k).min(n - 1)
}

/// `running`: the line's job (`kind`) is under way for this device.
fn line_fill(ctx: &egui::Context, id: egui::Id, kind: &str, device: i64, running: bool, snap: &Snap) -> Fill {
    let now = ctx.input(|i| i.time);
    let seen: Option<Seen> = ctx.data(|d| d.get_temp(id));
    // a move's last files leave the laptop before its job ends: keep following it
    let follow = running || seen.is_some_and(|s| s.until.is_none());
    if let Some(job) = snap.status.as_ref().filter(|s| follow && s.job == kind && s.device.is_none_or(|d| d == device)) {
        ctx.data_mut(|d| d.insert_temp(id, Seen { total: job.total, until: None }));
        return Fill::At(job.done, job.total);
    }
    let Some(seen) = seen else { return Fill::Idle };
    let until = seen.until.or_else(|| {
        let run = snap.runs.iter().find(|r| r.kind == kind && (r.device_id == Some(device) || (kind == "move" && r.device_id.is_none())));
        let complete = seen.total > 0 && run.is_some_and(|r| r.finished.is_some() && r.copied + r.skipped + r.failed >= seen.total);
        complete.then(|| {
            ctx.request_repaint_after(Duration::from_millis(1520));
            now + 1.5
        })
    });
    match until {
        Some(u) if now < u => {
            ctx.data_mut(|d| d.insert_temp(id, Seen { until: Some(u), ..seen }));
            Fill::Full
        }
        _ => {
            ctx.data_mut(|d| d.remove::<Seen>(id));
            Fill::Idle
        }
    }
}

/// What the phone sheet asked for.
enum SheetAct {
    Close,
    Mode(i64, i64),
    Backup(i64),
    Baseline(i64),
    Forget(i64),
}

pub(super) struct DevState {
    pub snap: Snap,
    rx: Option<Receiver<Snap>>,
    /// When the last read started.
    at: f64,
    /// Bumped when a write finishes: reads started before it are dropped.
    epoch: u64,
    /// Writes under way: reads that arrive meanwhile are dropped.
    pending: std::sync::Arc<AtomicU32>,
    act_tx: Sender<Done>,
    act_rx: Receiver<Done>,
    picking: bool,
    /// The phone whose sheet is open.
    sheet: Option<i64>,
    /// The last one (the sheet fades out over it).
    last: i64,
    ask: Option<Ask>,
    scan_ask: Option<ScanAsk>,
    scan_card: crate::confirm::Confirm,
    /// The agent's running job (any kind), kept current by a thread.
    agent_st: std::sync::Arc<std::sync::Mutex<Option<Status>>>,
    agent_poll: bool,
}

impl Default for DevState {
    fn default() -> Self {
        let (act_tx, act_rx) = channel();
        DevState {
            snap: Snap::default(),
            rx: None,
            at: -10.0,
            epoch: 0,
            pending: Default::default(),
            act_tx,
            act_rx,
            picking: false,
            sheet: None,
            last: 0,
            ask: None,
            scan_ask: None,
            scan_card: crate::confirm::Confirm::new("scan_card"),
            agent_st: Default::default(),
            agent_poll: false,
        }
    }
}

impl DevState {
    /// Settings closed: forget what is running, read again on opening.
    pub fn close(&mut self) {
        self.snap.status = None;
        self.at = -10.0;
        self.sheet = None;
        self.ask = None;
        self.scan_ask = None;
        self.scan_card.reset();
    }
}

/// "3 Dec".
fn day(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0).map(|d| d.with_timezone(&chrono::Local).format("%-d %b").to_string()).unwrap_or_default()
}

fn phone_sub(ph: &Phone) -> String {
    let mut parts = Vec::new();
    if ph.connected {
        parts.push("Connected".to_string());
    }
    parts.push(match ph.dev.last_backup {
        Some(ts) => format!("Last backup {}", day(ts)),
        None => "Never backed up".into(),
    });
    match ph.dev.mode {
        1 => parts.push("Automatic".into()),
        2 => parts.push("Off".into()),
        _ => {}
    }
    parts.join(" \u{00B7} ")
}

/// One line of the Recent list, and what follows it in the warning colour.
fn run_line(r: &Run, phones: &[Phone], running: bool) -> (String, String) {
    let date = day(r.finished.unwrap_or(r.started));
    let main = if r.kind == "move" {
        if r.copied > 0 { format!("{date} \u{00B7} Moved {} to drive", r.copied) } else { format!("{date} \u{00B7} Nothing moved") }
    } else {
        let who = r.device_id.and_then(|id| phones.iter().find(|p| p.dev.id == id)).map(|p| p.dev.name.clone()).unwrap_or_else(|| "Phone".into());
        let wher = if r.dest == "laptop" { "on laptop" } else { "to drive" };
        let what = if r.copied > 0 {
            format!("{} {wher}", r.copied)
        } else if r.failed > 0 {
            "Nothing copied".into()
        } else {
            "Nothing new".into()
        };
        format!("{date} \u{00B7} {who} \u{00B7} {what}")
    };
    let warn = if r.failed > 0 {
        format!(" \u{00B7} {} failed", r.failed)
    } else if r.finished.is_none() {
        if running { " \u{00B7} Running".into() } else { " \u{00B7} Didn't finish".into() }
    } else {
        String::new()
    };
    (main, warn)
}

/// The numbers the page shows. `full` also looks at the phones and the
/// drive; the light read is only the agent's job.
fn read_snap(dir: &Path, full: bool, epoch: u64) -> Snap {
    let mut s = Snap { epoch, full, ..Default::default() };
    s.agent = sys::agent_window().is_some();
    let Ok(st) = store::open(dir) else {
        s.loaded = full;
        return s;
    };
    // the page shows backups and moves; indexing has its own page
    s.status = if s.agent { st.status().ok().flatten().filter(|x| x.job != "smart") } else { None };
    if !full {
        return s;
    }
    s.cfg = st.config().unwrap_or_default();
    // the agent keeps this list; opening every phone here each second would
    // slow a running copy
    let here: Vec<String> = if s.agent {
        st.connected().unwrap_or_default()
    } else {
        Vec::new()
    };
    let checking = if s.agent { st.checking().unwrap_or_default() } else { Vec::new() };
    let progress = if s.agent { st.check_progress().ok().flatten() } else { None };
    s.phones = st
        .devices()
        .unwrap_or_default()
        .into_iter()
        .map(|d| Phone {
            connected: here.contains(&d.key),
            checking: checking.contains(&d.key),
            check: progress.as_ref().filter(|(k, _)| *k == d.key).map(|(_, v)| *v as f32 / 1000.0),
            dev: d,
        })
        .collect();
    s.staged = st.staged_totals().unwrap_or((0, 0));
    for ph in &s.phones {
        if let Ok(sp) = st.device_spread(ph.dev.id) {
            s.spreads.insert(ph.dev.id, sp);
        }
    }
    s.runs = st.runs(8).unwrap_or_default();
    if let Some(d) = &s.cfg.drive {
        s.drive_here = drive::locate(d);
        s.drive_free = s.drive_here.as_ref().and_then(|p| drive::free_bytes(p).ok()).unwrap_or(0);
    }
    s.loaded = true;
    s
}

/// A switch: the knob slides, the track takes the accent.
pub(super) fn switch(ui: &mut egui::Ui, p: &egui::Painter, r: Rect, on: bool, id: egui::Id, accent: Color32, t: f32) {
    let k = crate::anim::animate_bool(ui.ctx(), id, on, crate::anim::QUICK);
    let bg = crate::theme::OFF.lerp_to_gamma(tv_people::deep(accent, false), k);
    p.rect_filled(r, r.height() / 2.0, bg.gamma_multiply(t));
    let x = r.left() + 11.0 + k * (r.width() - 22.0);
    p.circle_filled(Pos2::new(x, r.center().y), 8.0, Color32::WHITE.gamma_multiply(t));
}

impl App {
    /// The agent's running job as last read by the status thread: None when
    /// idle or no agent. Never touches the database.
    pub(super) fn agent_job(&self) -> Option<Status> {
        self.devices.agent_st.lock().ok().and_then(|g| g.clone())
    }

    /// Starts (once) a thread that reads the agent's status from backup.db
    /// every 2 s while the agent runs, and wakes the window only when it
    /// changed. Settings' ring and the gear read it, open or not.
    pub(super) fn pump_agent_status(&mut self, ctx: &egui::Context) {
        if self.devices.agent_poll {
            return;
        }
        self.devices.agent_poll = true;
        let (shared, dir, ctx) = (self.devices.agent_st.clone(), self.data_dir.clone(), ctx.clone());
        let _ = std::thread::Builder::new().name("agent-status".into()).spawn(move || loop {
            let st = if sys::agent_window().is_some() { store::open(&dir).ok().and_then(|s| s.status().ok().flatten()) } else { None };
            if let Ok(mut g) = shared.lock() {
                if *g != st {
                    *g = st;
                    ctx.request_repaint();
                }
            }
            std::thread::sleep(Duration::from_secs(2));
        });
    }

    /// Read backup.db and friends in the background: on opening and every
    /// second while the page shows. Never two reads at once.
    pub(super) fn devices_tick(&mut self, ctx: &egui::Context, now: f64) {
        let mut toasts = Vec::new();
        {
            let d = &mut self.devices;
            while let Ok(m) = d.act_rx.try_recv() {
                if m.write {
                    d.pending.fetch_sub(1, Ordering::SeqCst);
                    d.epoch += 1;
                }
                if m.pick_done {
                    d.picking = false;
                }
                d.at = -10.0;
                toasts.extend(m.toast);
            }
            if let Some(rx) = &d.rx {
                if let Ok(s) = rx.try_recv() {
                    d.rx = None;
                    if s.epoch == d.epoch && d.pending.load(Ordering::SeqCst) == 0 {
                        if s.full {
                            d.snap = s;
                        } else {
                            d.snap.status = s.status;
                            d.snap.agent = s.agent;
                        }
                    } else {
                        d.at = -10.0;
                    }
                }
            }
        }
        for m in toasts {
            self.toast(m);
        }
        if !self.settings_open {
            return;
        }
        let shown = self.settings_sub == SET_DEVICES && self.settings_push.value > 0.001;
        // oftener while a phone is being checked, for its ring
        let iv = if self.devices.snap.phones.iter().any(|p| p.checking) { 0.25 } else { 1.0 };
        let d = &mut self.devices;
        // off the page the agent's job comes from the status thread
        if !shown && d.snap.loaded {
            return;
        }
        if d.rx.is_none() {
            if now - d.at >= iv || (!d.snap.loaded && shown) {
                d.at = now;
                let (tx, rx) = channel();
                let (dir, c, epoch, full) = (self.data_dir.clone(), ctx.clone(), d.epoch, shown || !d.snap.loaded);
                std::thread::spawn(move || {
                    let _ = tx.send(read_snap(&dir, full, epoch));
                    c.request_repaint();
                });
                d.rx = Some(rx);
            } else {
                ctx.request_repaint_after(Duration::from_secs_f64((d.at + iv - now).clamp(0.02, iv)));
            }
        }
    }

    /// Run `f` on a thread; its answer is a toast. Reads wait for it.
    fn dev_spawn(&mut self, f: impl FnOnce() -> Option<String> + Send + 'static) {
        self.devices.pending.fetch_add(1, Ordering::SeqCst);
        let (tx, c) = (self.devices.act_tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let toast = f();
            let _ = tx.send(Done { toast, write: true, pick_done: false });
            c.request_repaint();
        });
    }

    fn dev_set_enabled(&mut self, on: bool) {
        self.devices.snap.cfg.enabled = on;
        let dir = self.data_dir.clone();
        self.dev_spawn(move || {
            let r = (|| -> anyhow::Result<()> {
                let st = store::open(&dir)?;
                let mut cfg = st.config()?;
                cfg.enabled = on;
                st.set_config(&cfg)?;
                // the agent stays either way (the tray and updates)
                sys::register_all(on)?;
                if sys::agent_window().is_some() {
                    sys::send("reload");
                } else {
                    sys::start_agent();
                }
                Ok(())
            })();
            r.err().map(|_| "Couldn't change phone backup".to_string())
        });
    }

    fn dev_set_camera(&mut self, on: bool) {
        self.devices.snap.cfg.camera_roll = on;
        let dir = self.data_dir.clone();
        self.dev_spawn(move || {
            let r = (|| -> anyhow::Result<()> {
                let st = store::open(&dir)?;
                let mut cfg = st.config()?;
                cfg.camera_roll = on;
                st.set_config(&cfg)?;
                if on {
                    st.camera_device()?;
                    sys::register_all(cfg.enabled)?;
                }
                if sys::agent_window().is_some() {
                    sys::send("reload");
                } else if on {
                    sys::start_agent();
                }
                Ok(())
            })();
            r.err().map(|_| "Couldn't change Camera Roll backup".to_string())
        });
    }

    fn dev_set_mode(&mut self, id: i64, mode: i64) {
        if let Some(p) = self.devices.snap.phones.iter_mut().find(|p| p.dev.id == id) {
            p.dev.mode = mode;
        }
        let dir = self.data_dir.clone();
        self.dev_spawn(move || store::open(&dir).and_then(|s| s.set_mode(id, mode)).err().map(|_| "Couldn't save that".to_string()));
    }

    fn dev_forget(&mut self, id: i64) {
        self.devices.snap.phones.retain(|p| p.dev.id != id);
        let dir = self.data_dir.clone();
        self.dev_spawn(move || store::open(&dir).and_then(|s| s.forget(id)).err().map(|_| "Couldn't forget it".to_string()));
    }

    /// Send a command to the agent (it can take a moment to answer).
    fn dev_send(&mut self, cmd: String) {
        self.dev_spawn(move || (!sys::send(&cmd)).then(|| "Phone backup isn't running".to_string()));
    }

    /// Pick a folder, then `apply` it, all on a thread.
    fn dev_pick(&mut self, title: &'static str, apply: impl FnOnce(&Path, &store::Store) -> anyhow::Result<Option<String>> + Send + 'static) {
        self.devices.picking = true;
        let (dir, hwnd, tx, c) = (self.data_dir.clone(), self.hwnd, self.devices.act_tx.clone(), self.ctx.clone());
        let pending = self.devices.pending.clone();
        std::thread::spawn(move || {
            let Some(folder) = crate::library::pick_folder(hwnd, title) else {
                let _ = tx.send(Done { toast: None, write: false, pick_done: true });
                c.request_repaint();
                return;
            };
            pending.fetch_add(1, Ordering::SeqCst);
            let r = store::open(&dir).and_then(|s| apply(&folder, &s));
            let toast = match r {
                Ok(t) => t,
                Err(_) => Some("Couldn't use that folder".to_string()),
            };
            let _ = tx.send(Done { toast, write: true, pick_done: true });
            c.request_repaint();
        });
    }

    fn dev_choose_drive(&mut self) {
        self.dev_pick("Choose a backup folder on the drive", |folder, st| {
            let dr = drive::choose(folder)?;
            let mut cfg = st.config()?;
            cfg.drive = Some(dr);
            st.set_config(&cfg)?;
            sys::send("reload");
            Ok(Some("Backup drive set".to_string()))
        });
    }

    fn dev_change_staging(&mut self) {
        if self.devices.snap.staged.0 > 0 {
            self.toast("Move what's waiting first");
            return;
        }
        self.dev_pick("Choose a folder on this laptop", |folder, st| {
            if st.staged_totals()?.0 > 0 {
                return Ok(Some("Move what's waiting first".to_string()));
            }
            let mut cfg = st.config()?;
            cfg.staging = folder.to_path_buf();
            st.set_config(&cfg)?;
            sys::send("reload");
            Ok(None)
        });
    }

    /// Import as asked, with the answer about the scan.
    fn scan_answer(&mut self, scan: bool) {
        if let Some(a) = self.devices.scan_ask.take() {
            self.dev_send(format!("backup?d={}&to={}&scan={}", a.id, a.to, u8::from(scan)));
        }
    }

    /// The scan question takes every key while it's up: Enter scans, Esc
    /// drops the import. False when it isn't up.
    pub(super) fn scan_ask_key(&mut self, k: egui::Key) -> bool {
        if self.devices.scan_ask.is_none() {
            return false;
        }
        match k {
            egui::Key::Enter => self.scan_answer(true),
            egui::Key::Escape => self.devices.scan_ask = None,
            _ => {}
        }
        true
    }

    /// "Scan for faces after importing?", over the whole window.
    pub(super) fn scan_dialog(&mut self, ui: &mut egui::Ui, full: Rect) {
        use crate::confirm::{Answer, Line};
        // the page closed or the phone was unplugged: nothing to ask about
        let gone = self.devices.scan_ask.as_ref().is_some_and(|a| {
            !self.settings_open || self.settings_page != SET_DEVICES || self.lock.typing() || !self.devices.snap.phones.iter().any(|ph| ph.dev.id == a.id && ph.connected)
        });
        if gone {
            self.devices.scan_ask = None;
        }
        let ask = self.devices.scan_ask.as_ref().map(|a| {
            let mut lines = vec![("Also reads text and indexes for search.".to_string(), Line::Note)];
            if a.to == "drive" {
                lines.push((format!("The export to {} starts after the scan.", a.label), Line::Note));
            }
            crate::confirm::Ask { title: "Scan for faces after importing?".into(), lines, cancel: "Don't scan", go: "Scan", danger: false, keys: false }
        });
        match self.devices.scan_card.show(ui, full, ask, self.accent) {
            Some(Answer::Go) => self.scan_answer(true),
            Some(Answer::Cancel) => self.scan_answer(false),
            Some(Answer::Outside) => self.devices.scan_ask = None,
            None => {}
        }
    }

    /// Settings > Connected devices.
    pub(super) fn devices_page(&mut self, ui: &mut egui::Ui, pc: &egui::Painter, page: Rect, t: f32) {
        pc.rect_filled(page, crate::theme::R_CARD, crate::theme::CARD.gamma_multiply(t));
        let p = pc.with_clip_rect(page.intersect(pc.clip_rect()));
        let page_live = self.settings_page == SET_DEVICES && !self.lock.typing();
        let ctx = ui.ctx().clone();
        let snap = self.devices.snap.clone();
        // the phone sheet and the confirm dim the page under them
        let sheet_k = crate::anim::animate_bool(&ctx, egui::Id::unique("dev_sheet_fade"), self.devices.sheet.is_some() && self.devices.ask.is_none(), crate::anim::QUICK);
        let live = page_live && self.devices.sheet.is_none() && self.devices.ask.is_none() && self.devices.scan_ask.is_none();
        let back = Self::settings_head(ui, &p, page, t, "Connected devices", live, "devices");
        let hp = p;
        let (scroll, p, clip) = self.page_scroll_begin(ui, &hp, page, SET_DEVICES, live);
        let y0 = page.top() + 62.0 - scroll;
        let (y, act) = if snap.loaded { self.devices_body(ui, &p, page, t, live, &snap, y0) } else { (y0, None) };
        self.page_scroll_end(ui, &hp, page, SET_DEVICES, y, clip, t);

        // the phone's sheet
        if let Some(id) = self.devices.sheet {
            self.devices.last = id;
        }
        let mut sheet_act = None;
        if sheet_k > 0.01 {
            match snap.phones.iter().find(|ph| ph.dev.id == self.devices.last) {
                Some(ph) => sheet_act = self.device_sheet(ui, &hp, page, t * sheet_k, page_live && self.devices.sheet.is_some() && self.devices.ask.is_none(), &snap, ph),
                None => self.devices.sheet = None,
            }
        }
        // asking first
        if let Some(ask) = self.devices.ask {
            let id = match ask {
                Ask::Baseline(i) | Ask::Forget(i) => i,
            };
            let name = snap.phones.iter().find(|ph| ph.dev.id == id).map(|ph| ph.dev.name.clone()).unwrap_or_else(|| "this phone".into());
            let (title, lines, btns) = match ask {
                Ask::Baseline(_) => (
                    "Skip what's on it now?".to_string(),
                    vec![format!("Everything on {name} now is counted as already backed up. Only what you take from now on is copied.")],
                    [("Cancel".to_string(), false), ("Skip".to_string(), false)],
                ),
                Ask::Forget(_) => (
                    format!("Forget {name}?"),
                    vec!["It looks new the next time you plug it in. Photos already copied stay where they are.".to_string()],
                    [("Cancel".to_string(), false), ("Forget".to_string(), true)],
                ),
            };
            if let Some(i) = Self::sm_card(ui, &hp, page, t, page_live, &title, lines, &btns, "dev_ask") {
                self.devices.ask = None;
                if i == 1 {
                    match ask {
                        Ask::Baseline(id) => {
                            self.dev_send(format!("baseline?d={id}"));
                            self.toast("Skipping what's on the phone");
                        }
                        Ask::Forget(id) => {
                            self.devices.sheet = None;
                            self.dev_forget(id);
                        }
                    }
                }
            }
        }

        if !page_live {
            return;
        }
        if back {
            self.settings_page = settings::SET_MAIN;
            self.devices.sheet = None;
            self.devices.ask = None;
        }
        match act {
            Some(DevAct::Toggle(on)) => self.dev_set_enabled(on),
            Some(DevAct::Camera(on)) => self.dev_set_camera(on),
            Some(DevAct::Open(id)) => self.devices.sheet = Some(id),
            Some(DevAct::Choose) => self.dev_choose_drive(),
            Some(DevAct::Staging) => self.dev_change_staging(),
            Some(DevAct::Cancel) => self.dev_send("cancel".into()),
            Some(DevAct::Send(cmd)) => self.dev_send(cmd),
            Some(DevAct::Toast(m)) => self.toast(m),
            Some(DevAct::AskScan(id, to)) => {
                let label = snap.cfg.drive.as_ref().map(|d| d.label.clone()).unwrap_or_default();
                self.devices.scan_ask = Some(ScanAsk { id, to, label });
            }
            None => {}
        }
        match sheet_act {
            Some(SheetAct::Close) => self.devices.sheet = None,
            Some(SheetAct::Mode(id, m)) => self.dev_set_mode(id, m),
            Some(SheetAct::Backup(id)) => {
                self.devices.sheet = None;
                self.dev_send(format!("backup?d={id}"));
            }
            Some(SheetAct::Baseline(id)) => self.devices.ask = Some(Ask::Baseline(id)),
            Some(SheetAct::Forget(id)) => self.devices.ask = Some(Ask::Forget(id)),
            None => {}
        }
    }

    /// The page's rows, top to bottom. Gives where they end and what was asked.
    #[allow(clippy::too_many_arguments)]
    fn devices_body(&self, ui: &mut egui::Ui, p: &egui::Painter, page: Rect, t: f32, live: bool, snap: &Snap, mut y: f32) -> (f32, Option<DevAct>) {
        let ctx = ui.ctx().clone();
        let now_t = ctx.input(|i| i.time);
        let fg = |g: u8| Color32::from_gray(g).gamma_multiply(t);
        let (l, r) = (page.left() + 16.0, page.right() - 16.0);
        let mut act = None;
        let label = |p: &egui::Painter, y: &mut f32, text: &str| {
            p.text(Pos2::new(l + 2.0, *y), Align2::LEFT_TOP, text, FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
            *y += 22.0;
        };

        // ---- a running job
        if let Some(st) = &snap.status {
            let row = Rect::from_min_size(Pos2::new(l, y), Vec2::new(r - l, 64.0));
            p.rect_filled(row, 10.0, Color32::from_white_alpha(10).gamma_multiply(t));
            let cancel = Rect::from_min_size(Pos2::new(row.right() - 8.0 - 76.0, row.center().y - 16.0), Vec2::new(76.0, 32.0));
            if flyout_btn(ui, p, cancel, "Cancel", FontId::proportional(crate::theme::TEXT_BODY), t, live, egui::Id::unique("dev_cancel"), "") {
                act = Some(DevAct::Cancel);
            }
            let who = st.device.and_then(|id| snap.phones.iter().find(|ph| ph.dev.id == id)).map(|ph| ph.dev.name.clone()).unwrap_or_else(|| "phone".into());
            let title = if st.job == "move" { format!("Moving to {}", snap.cfg.drive.as_ref().map(|d| d.label.as_str()).unwrap_or("drive")) } else { format!("Backing up {who}") };
            let tx = row.left() + 14.0;
            let room = Rect::from_min_max(Pos2::new(tx, row.top()), Pos2::new(cancel.left() - 8.0, row.bottom()));
            let pr = p.with_clip_rect(room.intersect(p.clip_rect()));
            pr.text(Pos2::new(tx, row.top() + 11.0), Align2::LEFT_TOP, title, FontId::proportional(crate::theme::TEXT_LABEL), fg(240));
            let bar = Rect::from_min_size(Pos2::new(tx, row.top() + 35.0), Vec2::new(room.right() - tx - 4.0, 4.0));
            p.rect_filled(bar, 2.0, Color32::from_white_alpha(28).gamma_multiply(t));
            let col = self.accent.gamma_multiply(t);
            let sub = if st.total > 0 {
                let f = crate::anim::animate(&ctx, egui::Id::unique("dev_bar"), (st.done as f32 / st.total as f32).clamp(0.0, 1.0), crate::anim::STANDARD, 0.001);
                p.rect_filled(Rect::from_min_size(bar.min, Vec2::new(bar.width() * f, 4.0)), 2.0, col);
                if st.note.is_empty() { format!("{} of {}", st.done, st.total) } else { format!("{} of {} \u{00B7} {}", st.done, st.total, st.note) }
            } else {
                // how much is not known yet: a piece slides along
                let ph = ((now_t * 0.8) % 1.0) as f32;
                let w = bar.width() * 0.3;
                let x = bar.left() + ph * (bar.width() - w);
                p.rect_filled(Rect::from_min_size(Pos2::new(x, bar.top()), Vec2::new(w, 4.0)), 2.0, col);
                ctx.request_repaint_after(Duration::from_millis(30));
                if st.note.is_empty() { "Starting\u{2026}".to_string() } else { st.note.clone() }
            };
            pr.text(Pos2::new(tx, row.top() + 44.0), Align2::LEFT_TOP, sub, FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
            y += 64.0 + 12.0;
        }

        // ---- toggles: Camera Roll first, then phones
        let can = live && self.devices.pending.load(Ordering::SeqCst) == 0;
        let toggle_row = |ui: &mut egui::Ui, y: f32, id: &'static str, title: &str, sub: &str, glyph: &str, on: bool| -> bool {
            let row = Rect::from_min_size(Pos2::new(l, y), Vec2::new(r - l, 56.0));
            let resp = ui.interact(row, egui::Id::unique(id), if can { Sense::click() } else { Sense::hover() });
            p.rect_filled(row, 10.0, Color32::from_white_alpha(if resp.hovered() && can { 20 } else { 10 }).gamma_multiply(t));
            p.text(Pos2::new(row.left() + 22.0, row.center().y), Align2::CENTER_CENTER, glyph, icon_font(15.0), self.accent.gamma_multiply(t));
            let pr = p.with_clip_rect(Rect::from_min_max(row.min, Pos2::new(row.right() - 64.0, row.bottom())).intersect(p.clip_rect()));
            pr.text(Pos2::new(row.left() + 46.0, row.center().y - 9.0), Align2::LEFT_CENTER, title, FontId::proportional(crate::theme::TEXT_SUBTITLE), fg(240));
            pr.text(Pos2::new(row.left() + 46.0, row.center().y + 10.0), Align2::LEFT_CENTER, sub, FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
            let sw = Rect::from_center_size(Pos2::new(row.right() - 14.0 - 20.0, row.center().y), Vec2::new(40.0, 22.0));
            switch(ui, p, sw, on, egui::Id::unique((id, "sw")), self.accent, t);
            can && resp.clicked()
        };
        if toggle_row(ui, y, "dev_camera", "Camera Roll Backup", "Move this PC's camera photos to your backup drive", "\u{E722}", snap.cfg.camera_roll) {
            act = Some(DevAct::Camera(!snap.cfg.camera_roll));
        }
        y += 56.0 + 8.0;
        if toggle_row(ui, y, "dev_toggle", "Phone backup", "Ask to back up when a phone is plugged in", "\u{E8EA}", snap.cfg.enabled) {
            act = Some(DevAct::Toggle(!snap.cfg.enabled));
        }
        y += 56.0 + 22.0;

        // ---- the Camera Roll's diagram
        if snap.cfg.camera_roll {
            if let Some(cam) = snap.phones.iter().find(|ph| ph.dev.key == CAMERA_KEY) {
                label(p, &mut y, &cam.dev.name);
                y += self.device_diagram(ui, p, (l, r), y, t, live, snap, cam, &mut act) + 22.0;
            }
        }

        // ---- phones
        label(p, &mut y, "Phones");
        let listed: Vec<&Phone> = snap.phones.iter().filter(|ph| ph.dev.key != CAMERA_KEY).collect();
        if listed.is_empty() {
            p.text(Pos2::new(l + 2.0, y + 4.0), Align2::LEFT_TOP, "Plug in a phone to see it here.", FontId::proportional(crate::theme::TEXT_BODY), fg(150));
            y += 30.0;
        }
        for ph in listed {
            y += self.device_diagram(ui, p, (l, r), y, t, live, snap, ph, &mut act) + 6.0;
            let row = Rect::from_min_size(Pos2::new(l, y), Vec2::new(r - l, 56.0));
            let resp = ui.interact(row, egui::Id::unique(("dev_phone", ph.dev.id)), if live { Sense::click() } else { Sense::hover() });
            p.rect_filled(row, 10.0, Color32::from_white_alpha(if resp.hovered() { 20 } else { 10 }).gamma_multiply(t));
            p.text(Pos2::new(row.left() + 22.0, row.center().y), Align2::CENTER_CENTER, "\u{E8EA}", icon_font(15.0), if ph.connected { self.accent } else { Color32::from_gray(120) }.gamma_multiply(t));
            let pr = p.with_clip_rect(Rect::from_min_max(row.min, Pos2::new(row.right() - 34.0, row.bottom())).intersect(p.clip_rect()));
            pr.text(Pos2::new(row.left() + 46.0, row.center().y - 9.0), Align2::LEFT_CENTER, &ph.dev.name, FontId::proportional(crate::theme::TEXT_SUBTITLE), fg(240));
            pr.text(Pos2::new(row.left() + 46.0, row.center().y + 10.0), Align2::LEFT_CENTER, phone_sub(ph), FontId::proportional(crate::theme::TEXT_NOTE), fg(140));
            p.text(Pos2::new(row.right() - 18.0, row.center().y), Align2::CENTER_CENTER, "\u{E76C}", icon_font(11.0), fg(160));
            if live && resp.clicked() {
                act = Some(DevAct::Open(ph.dev.id));
            }
            y += 56.0 + 18.0;
        }
        y += 4.0;

        // ---- recent
        label(p, &mut y, "Recent");
        if snap.runs.is_empty() {
            p.text(Pos2::new(l + 2.0, y), Align2::LEFT_TOP, "Nothing yet.", FontId::proportional(crate::theme::TEXT_BODY), fg(130));
            y += 24.0;
        }
        for (i, run) in snap.runs.iter().enumerate() {
            let (main, warn) = run_line(run, &snap.phones, snap.status.is_some() && i == 0);
            let g = p.layout_no_wrap(main, FontId::proportional(crate::theme::TEXT_BODY), fg(200));
            let w = g.size().x;
            p.galley(Pos2::new(l + 2.0, y), g, fg(200));
            if !warn.is_empty() {
                let g = p.layout_no_wrap(warn, FontId::proportional(crate::theme::TEXT_BODY), crate::theme::WARN.gamma_multiply(t));
                p.galley(Pos2::new(l + 2.0 + w, y), g, crate::theme::WARN.gamma_multiply(t));
            }
            y += 24.0;
        }
        (y, act)
    }

    /// The phone, laptop, drive diagram of one device (the Camera Roll has
    /// only laptop and drive). Gives its height.
    #[allow(clippy::too_many_arguments)]
    fn device_diagram(&self, ui: &mut egui::Ui, p: &egui::Painter, (l, r): (f32, f32), y: f32, t: f32, live: bool, snap: &Snap, ph: &Phone, act: &mut Option<DevAct>) -> f32 {
        const H: f32 = 78.0;
        let dev = &ph.dev;
        let id = dev.id;
        let cam = dev.key == CAMERA_KEY;
        let sp = snap.spreads.get(&id).cloned().unwrap_or_default();
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        let w = r - l;
        let card = Rect::from_min_size(Pos2::new(l, y), Vec2::new(w, H));
        p.rect_filled(card, 10.0, Color32::from_white_alpha(6).gamma_multiply(t));
        let cy = y + 10.0 + 20.0;
        let cx = |k: f32| l + w * (0.17 + 0.33 * k);
        // the camera has no phone: its laptop and drive sit centred in the card
        let (xp, xl, xd) = if cam { (cx(0.0), cx(0.5), cx(1.5)) } else { (cx(0.0), cx(1.0), cx(2.0)) };
        // where the media is now
        let up = cam || ph.connected;
        let drive_up = snap.drive_here.is_some();
        let phone_on = up && !cam && sp.phone.is_some_and(|(n, _)| n > 0);
        // a phone that is unplugged still has files waiting on the laptop
        let waiting = sp.laptop.0 > 0;
        let laptop_on = waiting;
        let drive_on = up && !phone_on && !laptop_on && sp.drive > 0;
        let busy = snap.status.is_some();
        let job = snap.status.as_ref();
        let run_pl = job.is_some_and(|s| s.job == "backup" && s.device == Some(id));
        let run_ld = job.is_some_and(|s| s.job == "move" && s.device.is_none_or(|d| d == id) && sp.laptop.0 > 0);
        let fill_pl = line_fill(&ctx, egui::Id::unique(("dg_run_pl", id)), "backup", id, run_pl, snap);
        let fill_ld = line_fill(&ctx, egui::Id::unique(("dg_run_ld", id)), "move", id, run_ld, snap);
        let grey = |k: f32| Color32::from_gray(120).gamma_multiply(k * t);
        let tone = |on: bool, k: f32| if on { self.accent.gamma_multiply(k * t) } else { grey(k) };
        // unplugged: phone and its line grey; laptop and drive stay normal while files wait on the laptop (and the drive is there)
        let move_ok = drive_up && waiting;
        let (kp, kl) = if up { (1.0, 1.0) } else { (0.55, if waiting { 1.0 } else { 0.55 }) };
        let kd = if up || move_ok { if drive_up { 1.0 } else { 0.5 } } else { 0.4 };

        // tips: the folders the lines and the drive stand for
        let tip_pl = snap.cfg.staging.display().to_string();
        let tip_ld = match (&snap.cfg.drive, &snap.drive_here) {
            (None, _) => "No drive chosen".to_string(),
            (Some(_), Some(path)) => path.display().to_string(),
            (Some(d), None) => d.rel.clone(),
        };
        let tip_d = match (&snap.cfg.drive, &snap.drive_here) {
            (None, _) => "No drive chosen".to_string(),
            (Some(d), Some(path)) => format!("{}\n{}\n{} free", d.label, path.display(), fmt_bytes(snap.drive_free)),
            (Some(d), None) => format!("{}\n{}\nNot connected", d.label, d.rel),
        };

        // a dotted line between two icons: click target, hover, progress
        let line = |ui: &mut egui::Ui, x0: f32, x1: f32, key: &'static str, enabled: bool, fill: Fill, k: f32, tipt: &str| -> bool {
            let hit = Rect::from_min_max(Pos2::new(x0 + 24.0, cy - 18.0), Pos2::new(x1 - 24.0, cy + 18.0));
            let resp = ui.interact(hit, egui::Id::unique((key, id)), if enabled { Sense::click() } else { Sense::hover() });
            let hot = enabled && resp.hovered();
            if hot {
                p.rect_filled(hit, 10.0, Color32::from_white_alpha(14).gamma_multiply(t));
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            }
            let rest = if hot { Stroke::new(2.4, Color32::from_gray(210).gamma_multiply(t)) } else { Stroke::new(1.8, Color32::from_gray(95).gamma_multiply(k * t)) };
            // 3 px dashes, 4 px gaps, from the source side
            let (a, b) = (x0 + 30.0, x1 - 30.0);
            let n = ((b - a + 4.0) / 7.0).max(0.0) as usize;
            let lit = match fill {
                Fill::Idle => 0,
                Fill::At(done, total) => filled(done, total, n),
                Fill::Full => n,
            };
            for i in 0..n {
                let x = a + i as f32 * 7.0;
                let stroke = if i < lit { Stroke::new(2.4, self.accent.gamma_multiply(t)) } else { rest };
                p.line_segment([Pos2::new(x, cy), Pos2::new(x + 3.0, cy)], stroke);
            }
            let held = crate::tip::press_tip(ui, &resp, tipt);
            crate::tip::tip(ui, &resp, tipt);
            enabled && resp.clicked() && !held
        };
        // an icon in a round hit target
        let icon = |ui: &mut egui::Ui, x: f32, key: &'static str, glyph: &str, on: bool, enabled: bool, k: f32, tipt: &str| -> bool {
            let hit = Rect::from_center_size(Pos2::new(x, cy), Vec2::splat(40.0));
            let resp = ui.interact(hit, egui::Id::unique((key, id)), if enabled { Sense::click() } else { Sense::hover() });
            let hot = enabled && resp.hovered();
            if hot {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            }
            let a = if on { 34 } else if hot { 26 } else { 12 };
            let fill = if on { self.accent } else { Color32::WHITE };
            p.circle_filled(hit.center(), 20.0, fill.gamma_multiply(a as f32 / 255.0 * if hot && on { 1.4 } else { 1.0 } * k * t));
            p.text(hit.center(), Align2::CENTER_CENTER, glyph, icon_font(22.0), tone(on, k));
            let held = crate::tip::press_tip(ui, &resp, tipt);
            crate::tip::tip(ui, &resp, tipt);
            enabled && resp.clicked() && !held
        };

        if !cam {
            if line(ui, xp, xl, "dg_pl", live && !self.devices.picking, fill_pl, kp, &tip_pl) {
                *act = Some(DevAct::Staging);
            }
            icon(ui, xp, "dg_p", "\u{E8EA}", phone_on, false, kp, "");
            // a ring around the phone while it is being looked at: turning until
            // there is something to measure, then filling from the top
            let looking = ph.connected && ph.checking && !run_pl;
            let (seen, eased) = (egui::Id::unique(("dg_check", id)), egui::Id::unique(("dg_check_arc", id)));
            let done = match ph.check.filter(|&v| looking && v > 0.0) {
                Some(v) => {
                    // (never back within one check)
                    let top = ctx.data_mut(|d| {
                        let top = d.get_temp_mut_or(seen, 0.0_f32);
                        *top = top.max(v);
                        *top
                    });
                    Some(ctx.animate_value_with_time(eased, top, 0.25))
                }
                None => {
                    // the next one starts from nothing
                    ctx.data_mut(|d| d.remove::<f32>(seen));
                    ctx.animate_value_with_time(eased, 0.0, 0.0);
                    None
                }
            };
            if looking {
                let turn = std::f32::consts::TAU;
                let (from, sweep) = match done {
                    Some(f) => {
                        p.circle_stroke(Pos2::new(xp, cy), 23.0, Stroke::new(2.2, self.accent.gamma_multiply(0.22 * kp * t)));
                        (-turn / 4.0, f * turn)
                    }
                    None => {
                        ctx.request_repaint_after(Duration::from_millis(30));
                        ((now / 0.9).fract() as f32 * turn, 0.75 * turn)
                    }
                };
                let pts: Vec<Pos2> = (0..=48).map(|j| Pos2::new(xp, cy) + Vec2::angled(from + j as f32 / 48.0 * sweep) * 23.0).collect();
                p.add(egui::Shape::line(pts, Stroke::new(2.2, self.accent.gamma_multiply(kp * t))));
            }
        }
        if line(ui, xl, xd, "dg_ld", live && !self.devices.picking, fill_ld, if drive_up && (up || waiting) { 1.0 } else { 0.4 }, &tip_ld) {
            *act = Some(DevAct::Choose);
        }
        if !cam && icon(ui, xl, "dg_l", "\u{E7F8}", laptop_on, live && ph.connected && snap.agent && !busy, kl, "") {
            // nothing to ask when the phone is known to have nothing new
            *act = Some(match sp.phone {
                Some((0, _)) => DevAct::Send(format!("backup?d={id}&to=laptop")),
                _ => DevAct::AskScan(id, "laptop"),
            });
        } else if cam {
            icon(ui, xl, "dg_l", "\u{E7F8}", laptop_on, false, kl, "");
        }
        let phone_new = ph.connected && sp.phone.is_some_and(|(n, _)| n > 0);
        if icon(ui, xd, "dg_d", "\u{EDA2}", drive_on, live && !busy, kd, &tip_d) {
            let label = snap.cfg.drive.as_ref().map(|d| d.label.clone());
            *act = Some(match label {
                None => DevAct::Choose,
                Some(lb) if !drive_up => DevAct::Toast(format!("Plug in {lb} first")),
                // new photos: import them, then everything of this phone goes over
                Some(_) if !cam && phone_new => DevAct::AskScan(id, "drive"),
                Some(_) if sp.laptop.0 > 0 => DevAct::Send(format!("move?d={id}")),
                // (the Camera Roll row is never asked)
                Some(_) if phone_new => DevAct::Send(format!("backup?d={id}&to=drive")),
                Some(_) => DevAct::Toast("Nothing to move".into()),
            });
        }

        // captions
        let cap = |x: f32, text: String, k: f32| {
            let pr = p.with_clip_rect(Rect::from_center_size(Pos2::new(x, cy + 34.0), Vec2::new(w * 0.31, 20.0)).intersect(p.clip_rect()));
            pr.text(Pos2::new(x, cy + 24.0), Align2::CENTER_TOP, text, FontId::proportional(crate::theme::TEXT_NOTE), Color32::from_gray(150).gamma_multiply(k * t));
        };
        if !cam {
            cap(
                xp,
                if !ph.connected {
                    "Not connected".into()
                } else if run_pl {
                    "Copying".into()
                } else if ph.checking {
                    "Checking".into()
                } else {
                    match sp.phone {
                        Some((n, _)) if n > 0 => format!("{n} new"),
                        Some(_) => "Up to date".into(),
                        None if dev.mode == 2 => "Off".into(),
                        None if dev.kind == "iphone" => "Unlock phone".into(),
                        None => "Connected".into(),
                    }
                },
                kp,
            );
        }
        let folder = if cam { "Camera Roll".to_string() } else { snap.cfg.staging.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "Laptop".into()) };
        cap(xl, if sp.laptop.0 > 0 { format!("{} waiting", sp.laptop.0) } else { middle_ellipsis(&folder, 18) }, kl);
        cap(
            xd,
            match &snap.cfg.drive {
                None => "Choose".into(),
                Some(_) if !drive_up => "Not connected".into(),
                Some(_) => format!("{} free", fmt_bytes(snap.drive_free)),
            },
            kd,
        );
        H
    }

    /// A phone's sheet: when it is plugged in, back up now, skip, forget.
    #[allow(clippy::too_many_arguments)]
    fn device_sheet(&self, ui: &mut egui::Ui, p: &egui::Painter, page: Rect, t: f32, live: bool, snap: &Snap, ph: &Phone) -> Option<SheetAct> {
        let id = ph.dev.id;
        p.rect_filled(page, 14.0, Color32::from_black_alpha(150).gamma_multiply(t));
        let w = (page.width() - 40.0).min(420.0);
        // what this kind of phone needs set up, under its name
        let tip = match ph.dev.kind.as_str() {
            "iphone" => Some("Set Settings \u{203A} Photos \u{203A} Transfer to Mac or PC to Keep Originals. Photos only in iCloud aren't copied."),
            "android" => Some("Pick File transfer on the phone when you plug it in."),
            _ => None,
        };
        let tip = tip.map(|s| p.layout(s.to_string(), FontId::proportional(crate::theme::TEXT_NOTE), Color32::from_gray(150).gamma_multiply(t), w - 40.0));
        let tip_h = tip.as_ref().map_or(0.0, |g| g.size().y + 12.0);
        let h = 20.0 + 28.0 + 22.0 + tip_h + 26.0 + 36.0 + 16.0 + 3.0 * 42.0 - 8.0 + 20.0;
        let card = Rect::from_center_size(page.center(), Vec2::new(w, h));
        let backdrop = ui.interact(page, egui::Id::unique("dev_sheet_back"), if live { Sense::click() } else { Sense::hover() });
        let card_hit = ui.interact(card, egui::Id::unique("dev_sheet_card"), Sense::click());
        p.rect_filled(card, crate::theme::R_MENU, crate::theme::RAISED.gamma_multiply(t));
        p.rect_stroke(card, 12.0, Stroke::new(1.0, Color32::from_white_alpha(22).gamma_multiply(t)), egui::StrokeKind::Inside);
        let (l, r) = (card.left() + 20.0, card.right() - 20.0);
        let mut out = None;
        // title, and a close at the right
        let x = Rect::from_min_size(Pos2::new(card.right() - 14.0 - 32.0, card.top() + 12.0), Vec2::splat(32.0));
        let rx = ui.interact(x, egui::Id::unique("dev_sheet_x"), if live { Sense::click() } else { Sense::hover() });
        if rx.hovered() {
            p.circle_filled(x.center(), 15.0, Color32::from_white_alpha(18).gamma_multiply(t));
        }
        p.text(x.center(), Align2::CENTER_CENTER, "\u{E711}", icon_font(12.0), Color32::from_gray(220).gamma_multiply(t));
        if rx.clicked() && live {
            out = Some(SheetAct::Close);
        }
        let mut y = card.top() + 20.0;
        let tp = p.with_clip_rect(Rect::from_min_max(card.min, Pos2::new(x.left(), card.bottom())).intersect(p.clip_rect()));
        tp.text(Pos2::new(l, y), Align2::LEFT_TOP, &ph.dev.name, FontId::proportional(crate::theme::TEXT_TITLE), Color32::WHITE.gamma_multiply(t));
        y += 28.0;
        tp.text(Pos2::new(l, y), Align2::LEFT_TOP, phone_sub(ph), FontId::proportional(crate::theme::TEXT_NOTE), Color32::from_gray(140).gamma_multiply(t));
        y += 22.0;
        if let Some(g) = tip {
            p.galley(Pos2::new(l, y), g, Color32::from_gray(150).gamma_multiply(t));
            y += tip_h;
        }
        p.text(Pos2::new(l, y), Align2::LEFT_TOP, "When plugged in", FontId::proportional(crate::theme::TEXT_NOTE), Color32::from_gray(140).gamma_multiply(t));
        y += 26.0;
        // Ask / Automatic / Off
        let n = 3.0;
        let bw = (r - l - 8.0 * (n - 1.0)) / n;
        for (i, name) in ["Ask", "Automatic", "Off"].iter().enumerate() {
            let br = Rect::from_min_size(Pos2::new(l + i as f32 * (bw + 8.0), y), Vec2::new(bw, 36.0));
            if ph.dev.mode == i as i64 {
                p.rect_filled(br, 8.0, tv_people::deep(self.accent, false).gamma_multiply(t));
                p.text(br.center(), Align2::CENTER_CENTER, *name, FontId::proportional(crate::theme::TEXT_BODY), Color32::WHITE.gamma_multiply(t));
            } else if flyout_btn(ui, p, br, name, FontId::proportional(crate::theme::TEXT_BODY), t, live, egui::Id::unique(("dev_mode", i)), "") {
                out = Some(SheetAct::Mode(id, i as i64));
            }
        }
        y += 36.0 + 16.0;
        let can = live && ph.connected && snap.agent && snap.status.is_none();
        let wide = |y: f32| Rect::from_min_size(Pos2::new(l, y), Vec2::new(r - l, 34.0));
        if flyout_btn(ui, p, wide(y), "Back up now", FontId::proportional(crate::theme::TEXT_BODY), t, can, egui::Id::unique("dev_now"), "") {
            out = Some(SheetAct::Backup(id));
        }
        y += 42.0;
        if flyout_btn(ui, p, wide(y), "Skip what's on it now", FontId::proportional(crate::theme::TEXT_BODY), t, can, egui::Id::unique("dev_skip"), "") {
            out = Some(SheetAct::Baseline(id));
        }
        y += 42.0;
        let br = wide(y);
        let rd = ui.interact(br, egui::Id::unique("dev_forget"), if live { Sense::click() } else { Sense::hover() });
        let c = if rd.hovered() { Color32::from_rgb(214, 64, 64) } else { Color32::from_rgb(190, 52, 52) };
        p.rect_filled(br, 8.0, c.gamma_multiply(t));
        p.text(br.center(), Align2::CENTER_CENTER, "Forget", FontId::proportional(crate::theme::TEXT_BODY), Color32::WHITE.gamma_multiply(t));
        if rd.hovered() && live {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if rd.clicked() && live {
            out = Some(SheetAct::Forget(id));
        }
        if live && out.is_none() && backdrop.clicked() && !card_hit.hovered() {
            out = Some(SheetAct::Close);
        }
        if live { out } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashes_fill_but_never_all_while_running() {
        assert_eq!((filled(0, 0, 0), filled(1, 2, 1), filled(5, 5, 2)), (0, 0, 1));
        assert_eq!(filled(0, 10, 11), 1);
        assert_eq!(filled(0, 0, 11), 1);
        assert_eq!(filled(5, 10, 11), 6);
        assert_eq!(filled(10, 10, 11), 10);
        assert_eq!(filled(99, 10, 11), 10);
    }
}

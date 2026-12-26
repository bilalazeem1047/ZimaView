//! The background agent (`ZimaView.exe --agent`): a hidden window that hears
//! phones and drives arrive, a tray icon, toasts, and a worker for the jobs.
//! With phone backup off it is only the tray icon and the look for updates.
//! The window thread does no slow work; see `jobs` for that.

mod jobs;
mod notify;
pub(crate) mod sys;

use anyhow::{Context, Result};
use jobs::{BackupTo, Done, Job, Jobs, Outcome};
use notify::{items, size_text, Notifier};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tv_backup::store::{self, Config, Store};
use tv_backup::{drive, wpd};
use windows::core::{w, GUID, PCWSTR};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{SetCurrentProcessExplicitAppUserModelID, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, NOTIFY_ICON_MESSAGE};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Tray icon callback.
const MSG_TRAY: u32 = WM_APP + 1;
/// Posted by the worker: progress changed.
pub(super) const MSG_JOB_PROGRESS: u32 = WM_APP + 2;
/// Posted by the worker: a job finished (result is in the channel).
pub(super) const MSG_JOB_DONE: u32 = WM_APP + 3;
/// The update process ended; its exit code is in `wparam`.
const MSG_UPDATE_EXIT: u32 = WM_APP + 4;
/// The look for a release ended; `wparam` is 1 when it failed.
const MSG_CHECKED: u32 = WM_APP + 5;

const T_WPD: usize = 1;
const T_USB: usize = 2;
const T_UNLOCK: usize = 3;
const T_VOL: usize = 4;
const T_START: usize = 5;
const T_CAMERA: usize = 6;
/// Is a new build waiting? (Repeats.)
const T_UPDATE: usize = 7;
/// The update found something busy: try again.
const T_RETRY: usize = 8;
/// Look for a release on the internet. Set again when a look ends.
const T_ONLINE: usize = 9;

const HOUR_MS: u32 = 60 * 60 * 1000;

/// The tray menu's update entry.
const MENU_UPDATE: usize = 5;

const WPD_GUID: GUID = GUID::from_u128(0x6AC27878_A6FA_4155_BA85_F98F491D4F33);
const USB_GUID: GUID = GUID::from_u128(0xA5DCBF10_6530_11D2_901F_00C04FB951ED);

const LOG_MAX: u64 = 1 << 20;
static LOG_FILE: OnceLock<PathBuf> = OnceLock::new();
static LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Add a short line with the time to `agent.log` (kept near 1 MB).
pub(crate) fn log(msg: &str) {
    let Some(p) = LOG_FILE.get() else { return };
    let _g = LOG_LOCK.lock();
    if std::fs::metadata(p).map(|m| m.len() > LOG_MAX).unwrap_or(false) {
        if let Ok(b) = std::fs::read(p) {
            let _ = std::fs::write(p, shrink(b));
        }
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), msg.replace('\n', " "));
    }
}

/// Keep the last half of a log, from a line start.
fn shrink(b: Vec<u8>) -> Vec<u8> {
    let mut cut = b.len() / 2;
    while cut < b.len() && b[cut - 1] != b'\n' {
        cut += 1;
    }
    b[cut..].to_vec()
}

/// A command from a toast button, the tray or the GUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cmd {
    /// `backup?d=3`, with `&to=laptop|drive` and `&scan=1|0` (scan for faces
    /// after? Without it: not asked).
    Backup(i64, BackupTo, Option<bool>),
    Baseline(i64),
    Later(i64),
    Never(i64),
    /// `move` (all that waits) or `move?d=3` (one device's files).
    Move(Option<i64>),
    MoveLater,
    /// "Scan for Faces": faces, text and search vectors for what waits.
    Scan,
    Cancel,
    Reload,
    /// AutoPlay picked "Back up photos": back up every phone plugged in now.
    BackupAll,
    /// Stop the agent only.
    Quit,
    /// Tray "Quit": the gallery window and its helpers too.
    QuitAll,
    /// An update wants the agent gone; refused while anything runs.
    UpdateQuit,
    Open,
}

/// `backup?d=3`, `move`, ... (the scheme is already gone).
pub(crate) fn parse_cmd(s: &str) -> Option<Cmd> {
    let s = s.trim();
    let (name, query) = s.split_once('?').unwrap_or((s, ""));
    let arg = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(k));
    let id = arg("d=").and_then(|v| v.parse::<i64>().ok());
    // a `d=` that isn't a number must not widen `move` to everything
    let id_bad = arg("d=").is_some() && id.is_none();
    let to = match arg("to=").map(|v| v.to_ascii_lowercase()).as_deref() {
        None => BackupTo::Auto,
        Some("laptop") => BackupTo::Laptop,
        Some("drive") => BackupTo::Drive,
        Some(_) => return None,
    };
    let scan = match arg("scan=") {
        None => None,
        Some("1") => Some(true),
        Some("0") => Some(false),
        Some(_) => return None,
    };
    Some(match name.to_ascii_lowercase().as_str() {
        "backup" => Cmd::Backup(id?, to, scan),
        "baseline" => Cmd::Baseline(id?),
        "later" => Cmd::Later(id?),
        "never" => Cmd::Never(id?),
        "move" if id_bad => return None,
        "move" => Cmd::Move(id),
        "move-later" => Cmd::MoveLater,
        "scan" => Cmd::Scan,
        "cancel" => Cmd::Cancel,
        "reload" => Cmd::Reload,
        "backup-all" => Cmd::BackupAll,
        "quit" => Cmd::Quit,
        "quit-all" => Cmd::QuitAll,
        "update-quit" => Cmd::UpdateQuit,
        "open" => Cmd::Open,
        _ => return None,
    })
}

/// When a finished import's files go on to the drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Export {
    No,
    Now,
    AfterScan,
}

/// What follows an import: (scan what came, the export). `asked`: the answer to
/// "scan for faces?"; `new`: something was copied; `waits`: files of the phone
/// are on the laptop. Only the drive icon (`to`) asks for an export.
fn after_import(to: BackupTo, asked: Option<bool>, new: bool, on_laptop: bool, waits: bool, drive_here: bool, cancelled: bool) -> (bool, Export) {
    let scan = asked == Some(true) && new && !cancelled;
    let export = match to == BackupTo::Drive && on_laptop && waits && drive_here && !cancelled {
        false => Export::No,
        true if scan => Export::AfterScan,
        true => Export::Now,
    };
    (scan, export)
}

/// The backup question's toast, and the "Checking" one it replaces.
fn ask_tag(id: i64) -> String {
    format!("ask-{id}")
}

fn checking_title(name: &str) -> String {
    format!("Checking {name}")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct Agent {
    hwnd: HWND,
    store: Store,
    cfg: Config,
    jobs: Jobs,
    notifier: Notifier,
    /// Phones Windows lists right now.
    connected: Vec<wpd::WpdDevice>,
    /// Phone keys already dealt with for this connection (no second toast).
    handled: HashSet<String>,
    /// iPhones waiting to be unlocked: key and tries so far.
    locked: Vec<(String, u32)>,
    /// Backups asked for while the phone was locked: key and tries; they
    /// start once it unlocks.
    unlock_backup: HashMap<String, u32>,
    /// Where those backups were asked to go, and the scan answer.
    unlock_to: HashMap<String, (BackupTo, Option<bool>)>,
    /// Phone keys being looked at (probe or count), for the Devices page.
    checking: HashSet<String>,
    /// Phones to ask about once their count is in: key, and backed up before.
    asking: HashMap<String, bool>,
    /// PnP ids whose protocol is in the log for this connection.
    logged: HashSet<String>,
    /// USB ids seen arriving, to check that a phone came up as a media device.
    usb_pending: Vec<(u16, u16)>,
    /// Phone keys behind the tray menu's "Back up" entries.
    menu_keys: Vec<String>,
    taskbar_msg: u32,
    progress_err: bool,
    /// The tray tip as last set.
    tip: String,
    /// A new build waits beside the exe: the icon has a dot.
    update: bool,
    /// The update process is running.
    update_running: bool,
    /// It found something busy: it is tried again until that ends.
    update_waiting: bool,
    update_cancelled: bool,
}

thread_local! {
    static AGENT: RefCell<Option<Agent>> = const { RefCell::new(None) };
}

fn with_agent<R>(f: impl FnOnce(&mut Agent) -> R) -> Option<R> {
    AGENT.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

/// `--agent`: run until Quit.
pub(crate) fn run() {
    if let Err(e) = run_inner() {
        log(&format!("agent stopped: {e:#}"));
    }
    // don't wait for a worker thread stuck in a driver call
    std::process::exit(0);
}

fn run_inner() -> Result<()> {
    let data_dir = tv_core::db::default_dir();
    let _ = std::fs::create_dir_all(&data_dir);
    let _ = LOG_FILE.set(data_dir.join("agent.log"));

    // one agent per user session
    let name = wide(&crate::update::scoped("Local\\MyPhotos.Agent"));
    let mutex = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }.context("mutex")?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Ok(());
    }
    let _mutex = mutex;
    unsafe { SetCurrentProcessExplicitAppUserModelID(PCWSTR(wide(sys::AUMID).as_ptr()))? };
    let _com = wpd::com_init()?;

    let store = store::open(&data_dir)?;
    let cfg = store.config()?;
    log("agent started");
    let _ = store.set_checking(&[]);
    let _ = store.set_check_progress(None);
    register(cfg.enabled);
    if cfg.enabled {
        replay(&store);
    }

    let hwnd = create_window()?;
    let (notifier, err) = Notifier::new();
    if let Some(e) = err {
        log(&e);
    }
    let taskbar_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    let jobs = Jobs::start(hwnd, data_dir.clone());
    let mut agent = Agent {
        hwnd,
        store,
        cfg,
        jobs,
        notifier,
        connected: Vec::new(),
        handled: HashSet::new(),
        locked: Vec::new(),
        unlock_backup: HashMap::new(),
        unlock_to: HashMap::new(),
        checking: HashSet::new(),
        asking: HashMap::new(),
        logged: HashSet::new(),
        usb_pending: Vec::new(),
        menu_keys: Vec::new(),
        taskbar_msg,
        progress_err: false,
        tip: String::new(),
        update: crate::update::app_dir().is_some_and(|d| crate::update::ready(&d)),
        update_running: false,
        update_waiting: false,
        update_cancelled: false,
    };
    agent.tray(NIM_ADD, "ZimaView");
    let _notes = register_notifications(hwnd);
    unsafe { SetTimer(Some(hwnd), T_START, 1500, None) };
    // Camera Roll Backup looks again every 10 minutes while it is on
    unsafe { SetTimer(Some(hwnd), T_CAMERA, 10 * 60 * 1000, None) };
    unsafe { SetTimer(Some(hwnd), T_UPDATE, 10 * 1000, None) };
    unsafe { SetTimer(Some(hwnd), T_ONLINE, 60 * 1000, None) };
    AGENT.with(|a| *a.borrow_mut() = Some(agent));

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    AGENT.with(|a| a.borrow_mut().take());
    log("agent stopped");
    Ok(())
}

fn register(phone_backup: bool) {
    if let Err(e) = sys::register_all(phone_backup) {
        log(&format!("registry: {e:#}"));
    }
}

/// Finish moves cut short.
fn replay(store: &Store) {
    match tv_backup::replay_journal(store) {
        Ok(0) => {}
        Ok(n) => log(&format!("replayed {n} moves")),
        Err(e) => log(&format!("replay: {e:#}")),
    }
}

fn create_window() -> Result<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let class = wide(&sys::class_name());
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst.into(), lpszClassName: PCWSTR(class.as_ptr()), ..Default::default() };
        if RegisterClassW(&wc) == 0 {
            anyhow::bail!("RegisterClassW failed");
        }
        // top level (not HWND_MESSAGE), never shown: volume arrival is only broadcast to these
        Ok(CreateWindowExW(WS_EX_TOOLWINDOW, PCWSTR(class.as_ptr()), w!("ZimaView agent"), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst.into()), None)?)
    }
}

/// Ask for arrival and removal of phones (WPD) and USB devices.
fn register_notifications(hwnd: HWND) -> Vec<HDEVNOTIFY> {
    let mut out = Vec::new();
    for g in [WPD_GUID, USB_GUID] {
        let f = DEV_BROADCAST_DEVICEINTERFACE_W {
            dbcc_size: std::mem::size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
            dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
            dbcc_classguid: g,
            ..Default::default()
        };
        match unsafe { RegisterDeviceNotificationW(HANDLE(hwnd.0), &f as *const _ as *const core::ffi::c_void, DEVICE_NOTIFY_WINDOW_HANDLE) } {
            Ok(h) => out.push(h),
            Err(e) => log(&format!("device notifications: {e}")),
        }
    }
    out
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        MSG_TRAY => {
            let m = (lp.0 as u32) & 0xffff;
            if m == WM_LBUTTONUP || m == WM_RBUTTONUP {
                show_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_DEVICECHANGE => {
            with_agent(|a| unsafe { a.device_change(wp.0 as u32, lp.0 as *const DEV_BROADCAST_HDR) });
            LRESULT(1)
        }
        WM_TIMER => {
            let id = wp.0;
            if id != T_UNLOCK && id != T_CAMERA && id != T_UPDATE {
                unsafe {
                    let _ = KillTimer(Some(hwnd), id);
                }
            }
            with_agent(|a| a.timer(id));
            LRESULT(0)
        }
        WM_COPYDATA => {
            let cds = lp.0 as *const COPYDATASTRUCT;
            if cds.is_null() || unsafe { (*cds).dwData } != sys::COPY_TAG {
                return LRESULT(0);
            }
            let bytes = unsafe { std::slice::from_raw_parts((*cds).lpData as *const u8, (*cds).cbData as usize) };
            let text = String::from_utf8_lossy(bytes).into_owned();
            // the updater reads the answer: 2 is "busy", also when the state is in use
            if parse_cmd(&text) == Some(Cmd::UpdateQuit) {
                return LRESULT(with_agent(|a| a.update_quit()).unwrap_or(2));
            }
            // (0: refused, as phone backup is off)
            LRESULT(isize::from(with_agent(|a| a.command(&text)) != Some(false)))
        }
        MSG_JOB_PROGRESS => {
            with_agent(|a| a.on_progress());
            LRESULT(0)
        }
        MSG_JOB_DONE => {
            with_agent(|a| a.on_done());
            LRESULT(0)
        }
        MSG_UPDATE_EXIT => {
            with_agent(|a| a.update_exit(wp.0 as i32));
            LRESULT(0)
        }
        MSG_CHECKED => {
            with_agent(|a| a.set_timer(T_ONLINE, if wp.0 == 0 { 6 * HOUR_MS } else { HOUR_MS }));
            LRESULT(0)
        }
        WM_CLOSE => {
            with_agent(|a| a.shutdown());
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        m if with_agent(|a| a.taskbar_msg == m && m != 0).unwrap_or(false) => {
            with_agent(|a| a.tray(NIM_ADD, "ZimaView"));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// A line under the update entry, and one above "Open ZimaView".
fn separator_before(entries: &[(usize, String)], i: usize) -> bool {
    const OPEN: usize = 1;
    i > 0 && (entries[i].0 == OPEN || entries[i - 1].0 == MENU_UPDATE)
}

/// The app icon with a dot, made once and kept for the process's life.
fn update_icon() -> Option<HICON> {
    static ICON: OnceLock<Option<isize>> = OnceLock::new();
    let h = ICON.get_or_init(|| {
        use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        // the tray's real size: this process isn't DPI aware, so ask as one that is
        let n = unsafe {
            let was = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let n = GetSystemMetrics(SM_CXSMICON);
            SetThreadDpiAwarenessContext(was);
            n.max(16) as u32
        };
        let base = image::load_from_memory(include_bytes!("../../assets/zimaview.png")).ok()?;
        let base = image::imageops::resize(&base.into_rgba8(), n, n, image::imageops::FilterType::Lanczos3);
        let accent = crate::accent::windows().unwrap_or(crate::accent::FALLBACK);
        let mut png = std::io::Cursor::new(Vec::new());
        dotted(base, [accent.r(), accent.g(), accent.b()]).write_to(&mut png, image::ImageFormat::Png).ok()?;
        let icon = unsafe { CreateIconFromResourceEx(png.get_ref(), true, 0x0003_0000, n as i32, n as i32, LR_DEFAULTCOLOR) };
        icon.map_err(|e| log(&format!("update icon: {e}"))).ok().map(|i| i.0 as isize)
    });
    h.map(|h| HICON(h as *mut core::ffi::c_void))
}

/// A round dot at the lower right, with a clear ring cut around it so it
/// reads on a light or a dark taskbar.
fn dotted(mut img: image::RgbaImage, color: [u8; 3]) -> image::RgbaImage {
    let n = img.width() as f32;
    let r = n * 0.45 / 2.0;
    let ring = r + (n / 14.0).max(1.0);
    let c = n - r;
    for (x, y, p) in img.enumerate_pixels_mut() {
        // how much of the pixel lies in the dot, and in the ring around it
        let (mut dot, mut cut) = (0.0f32, 0.0f32);
        for s in 0..16 {
            let dx = x as f32 + (s % 4) as f32 / 4.0 + 0.125 - c;
            let dy = y as f32 + (s / 4) as f32 / 4.0 + 0.125 - c;
            let d = dx.hypot(dy);
            dot += f32::from(u8::from(d <= r)) / 16.0;
            cut += f32::from(u8::from(d <= ring)) / 16.0;
        }
        if cut == 0.0 {
            continue;
        }
        let under = f32::from(p[3]) / 255.0 * (1.0 - cut);
        let alpha = under + dot;
        if alpha > 0.0 {
            for k in 0..3 {
                p[k] = ((f32::from(p[k]) * under + f32::from(color[k]) * dot) / alpha).round() as u8;
            }
        }
        p[3] = (alpha * 255.0).round() as u8;
    }
    img
}

/// The tray's popup menu. Built under the state borrow, run without it (the
/// menu pumps messages), then the choice is handled.
fn show_menu(hwnd: HWND) {
    const OPEN: usize = 1;
    const QUIT: usize = 2;
    const CANCEL: usize = 3;
    const MOVE: usize = 4;
    const BACKUP: usize = 100;
    let Some(entries) = with_agent(|a| a.menu_entries()) else { return };
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, (id, text)) in entries.iter().enumerate() {
            if separator_before(&entries, i) {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            }
            let t = wide(text);
            let _ = AppendMenuW(menu, MF_STRING, *id, PCWSTR(t.as_ptr()));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, Some(0), hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        let id = cmd.0 as usize;
        if id == 0 {
            return;
        }
        with_agent(|a| match id {
            OPEN => {
                a.command("open");
            }
            QUIT => {
                a.command("quit-all");
            }
            CANCEL => {
                a.command("cancel");
            }
            MOVE => {
                a.command("move");
            }
            MENU_UPDATE => a.update_clicked(),
            n if n >= BACKUP => {
                if let Some(k) = a.menu_keys.get(n - BACKUP).cloned() {
                    a.start_backup(&k, BackupTo::Auto, None);
                }
            }
            _ => {}
        });
    }
}

impl Agent {
    fn toast(&self, tag: &str, title: &str, lines: &[String], buttons: &[(&str, String)]) {
        if let Err(e) = self.notifier.show(tag, title, lines, buttons) {
            log(&format!("toast failed: {e:#}"));
        }
    }

    fn set_timer(&self, id: usize, ms: u32) {
        unsafe { SetTimer(Some(self.hwnd), id, ms, None) };
    }

    /// Add, update or (re)create the tray icon.
    fn tray(&mut self, op: NOTIFY_ICON_MESSAGE, tip: &str) {
        if op != NIM_DELETE {
            self.tip = tip.to_string();
        }
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let plain = || LoadIconW(Some(hinst.into()), PCWSTR(1 as *const u16)).or_else(|_| LoadIconW(None, IDI_APPLICATION)).unwrap_or_default();
            let icon = self.update.then(update_icon).flatten().unwrap_or_else(plain);
            let mut nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: 1,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                uCallbackMessage: MSG_TRAY,
                hIcon: icon,
                ..Default::default()
            };
            for (d, c) in nid.szTip.iter_mut().zip(tip.encode_utf16().take(127)) {
                *d = c;
            }
            if !Shell_NotifyIconW(op, &nid).as_bool() && op == NIM_ADD {
                log("tray icon not added");
            }
        }
    }

    fn drive_here(&self) -> Option<PathBuf> {
        self.cfg.drive.as_ref().and_then(drive::locate)
    }

    fn menu_entries(&mut self) -> Vec<(usize, String)> {
        let mut v = Vec::new();
        self.menu_keys.clear();
        if self.update {
            let text = if self.update_waiting { "Update when idle (click to cancel)" } else { "Update ZimaView" };
            v.push((MENU_UPDATE, text.into()));
        }
        if !self.cfg.enabled {
            v.push((1, "Open ZimaView".into()));
            v.push((2, "Quit".into()));
            return v;
        }
        for d in &self.connected {
            v.push((100 + self.menu_keys.len(), format!("Back up {}", d.name.replace('&', "&&"))));
            self.menu_keys.push(d.info().key);
        }
        let (n, _) = self.store.staged_totals().unwrap_or((0, 0));
        if let (Some(d), true) = (&self.cfg.drive, n > 0) {
            if self.drive_here().is_some() {
                v.push((4, format!("Move to {}", d.label.replace('&', "&&"))));
            }
        }
        if self.jobs.cancellable() {
            v.push((3, "Cancel".into()));
        }
        v.push((1, "Open ZimaView".into()));
        v.push((2, "Quit".into()));
        v
    }

    fn shutdown(&mut self) {
        // whatever happens below (a worker stuck on a phone read), leave soon
        let _ = std::thread::Builder::new().name("agent-exit".into()).spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(5));
            log("agent stopped (forced)");
            std::process::exit(0);
        });
        self.keep_scans();
        // (before waiting on the worker: it may be stuck reading a phone)
        self.asking.clear();
        self.notifier.check_retain(|_| false);
        self.jobs.shutdown();
        let _ = self.store.clear_status();
        let _ = self.store.set_checking(&[]);
        let _ = self.store.set_check_progress(None);
        self.notifier.end_progress();
        self.tray(NIM_DELETE, "");
    }

    /// Look for a waiting build, and show or drop the dot.
    fn check_update(&mut self) {
        let ready = crate::update::app_dir().is_some_and(|d| crate::update::ready(&d));
        if ready != self.update {
            self.update = ready;
            let tip = self.tip.clone();
            self.tray(NIM_MODIFY, &tip);
        }
    }

    /// Look for a release on a thread of its own; what it stages is found by
    /// `check_update`.
    fn check_online(&self) {
        let hwnd = self.hwnd.0 as isize;
        let spawned = std::thread::Builder::new().name("agent-online".into()).spawn(move || {
            let checked = std::panic::catch_unwind(|| crate::update::app_dir().map_or(Ok(crate::online::Check::Current), |d| crate::online::check(&d, &|| {})));
            let failed = match checked {
                Ok(Ok(found)) => {
                    if found == (crate::online::Check::Ready { staged: true }) {
                        log("update: downloaded");
                    }
                    false
                }
                Ok(Err(e)) => {
                    log(&format!("update check: {e:#}"));
                    true
                }
                Err(_) => {
                    log("update check: stopped unexpectedly");
                    true
                }
            };
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut core::ffi::c_void)), MSG_CHECKED, WPARAM(usize::from(failed)), LPARAM(0));
            }
        });
        if let Err(e) = spawned {
            log(&format!("update check: {e}"));
            self.set_timer(T_ONLINE, HOUR_MS);
        }
    }

    fn update_clicked(&mut self) {
        if self.update_waiting {
            self.update_waiting = false;
            self.update_cancelled = true;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), T_RETRY);
            }
            log("update: cancelled");
        } else {
            self.update_cancelled = false;
            self.run_update();
        }
    }

    /// Start `--apply-update` and hear how it ended.
    fn run_update(&mut self) {
        if self.update_running {
            return;
        }
        let mut child = match sys::start_detached(&["--apply-update"]) {
            Ok(c) => c,
            Err(e) => {
                self.update_waiting = false;
                log(&format!("update: {e}"));
                return;
            }
        };
        let hwnd = self.hwnd.0 as isize;
        let waiter = std::thread::Builder::new().name("agent-update".into()).spawn(move || {
            let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut core::ffi::c_void)), MSG_UPDATE_EXIT, WPARAM(code as usize), LPARAM(0));
            }
        });
        self.update_running = waiter.is_ok();
    }

    /// 2 is busy: try again in a while. Anything else ends the wait.
    fn update_exit(&mut self, code: i32) {
        self.update_running = false;
        self.update_waiting = code == 2 && !self.update_cancelled;
        if self.update_waiting {
            self.set_timer(T_RETRY, 5000);
        } else {
            self.check_update();
        }
    }

    /// The `update-quit` command: 2 and nothing changes while there is work,
    /// else leave as Quit does and answer 1.
    fn update_quit(&mut self) -> isize {
        // a result not yet taken in may queue more work
        self.on_done();
        let unlock = self.locked.iter().any(|(k, _)| self.unlock_backup.contains_key(k));
        if self.jobs.busy() || unlock {
            return 2;
        }
        log("command update-quit");
        self.close();
        1
    }

    /// WM_DEVICECHANGE.
    unsafe fn device_change(&mut self, event: u32, hdr: *const DEV_BROADCAST_HDR) {
        let arrival = event == DBT_DEVICEARRIVAL;
        if !self.cfg.enabled || hdr.is_null() || !(arrival || event == DBT_DEVICEREMOVECOMPLETE) {
            return;
        }
        match unsafe { (*hdr).dbch_devicetype } {
            t if t == DBT_DEVTYP_VOLUME => {
                if arrival {
                    self.set_timer(T_VOL, 1500);
                }
            }
            t if t == DBT_DEVTYP_DEVICEINTERFACE => {
                let di = hdr as *const DEV_BROADCAST_DEVICEINTERFACE_W;
                let guid = unsafe { std::ptr::read_unaligned(std::ptr::addr_of!((*di).dbcc_classguid)) };
                if guid == WPD_GUID {
                    self.set_timer(T_WPD, 2000);
                } else if guid == USB_GUID && arrival {
                    let name = unsafe { device_name(di, (*hdr).dbch_size) };
                    if let (Some(v), Some(p)) = wpd::parse_vid_pid(&name) {
                        if !self.usb_pending.contains(&(v, p)) {
                            self.usb_pending.push((v, p));
                        }
                        self.set_timer(T_USB, 8000);
                    }
                }
            }
            _ => {}
        }
    }

    fn timer(&mut self, id: usize) {
        match id {
            T_UPDATE => self.check_update(),
            T_ONLINE => self.check_online(),
            T_RETRY if self.update_waiting => self.run_update(),
            // the rest is phone backup's
            _ if !self.cfg.enabled => {}
            T_START => {
                self.scan();
                self.check_move();
                self.camera_job();
            }
            T_WPD => self.scan(),
            T_VOL => {
                self.check_move();
                self.camera_job();
            }
            T_CAMERA => self.camera_job(),
            T_USB => self.check_usb(),
            T_UNLOCK => self.recheck_locked(),
            _ => {}
        }
    }

    fn set_checking(&mut self, key: &str, on: bool) {
        let changed = if on { self.checking.insert(key.to_string()) } else { self.checking.remove(key) };
        if changed {
            self.save_checking();
        }
    }

    fn save_checking(&self) {
        let _ = self.store.set_checking(&self.checking.iter().cloned().collect::<Vec<_>>());
    }

    /// "Scan for Faces" while files wait for a scan, else nothing.
    fn scan_buttons(&self) -> Vec<(&'static str, String)> {
        let waits = self.store.smart_wait().is_ok_and(|w| !w.is_empty());
        waits.then(notify::scan_button).into_iter().collect()
    }

    /// Put files (back) on the list of what waits for a scan; false when that failed.
    fn keep_scan(&self, root: &Path, rels: &[String]) -> bool {
        self.store.add_smart_wait(root, rels).map_err(|e| log(&format!("smart wait: {e:#}"))).is_ok()
    }

    /// Before quitting: scans not finished can be asked for again.
    fn keep_scans(&self) {
        for (root, rels) in self.jobs.smart_jobs() {
            self.keep_scan(&root, &rels);
        }
    }

    /// The move that waited for a scan; false when there is none to do now.
    fn export_after_scan(&self, device: Option<i64>) -> bool {
        let Some(id) = device else { return false };
        let waits = self.store.device_spread(id).is_ok_and(|s| s.laptop.0 > 0);
        if !waits || self.drive_here().is_none() {
            return false;
        }
        self.jobs.submit(Job::Move(Some(id)));
        true
    }

    fn scan_finished(&self) {
        let (n, _) = self.store.staged_totals().unwrap_or((0, 0));
        let drive = self.cfg.drive.as_ref().filter(|_| n > 0 && self.drive_here().is_some());
        let (lines, buttons) = match drive {
            Some(d) => (vec![format!("Export {} to {}?", items(n), d.label)], vec![("Export to Drive", "move".to_string())]),
            None => (Vec::new(), Vec::new()),
        };
        self.toast("import", "Scan finished", &lines, &buttons);
    }

    /// Read the phones Windows lists and deal with new arrivals.
    fn refresh_connected(&mut self) {
        // a test copy leaves the phones to the real agent
        if crate::update::scratch().is_some() {
            return;
        }
        match wpd::listing() {
            Ok(mut l) => {
                // a name the phone gave before beats a generic one
                let known = self.store.devices().unwrap_or_default();
                for d in l.devices.iter_mut().filter(|d| store::generic_name(&d.name)) {
                    if let Some(k) = known.iter().find(|k| k.key == d.info().key) {
                        d.name = k.name.clone();
                    }
                }
                self.connected = l.devices.clone();
                // the protocol of each device, once per connection
                let ids: HashSet<String> = l.devices.iter().chain(&l.skipped).map(|d| d.pnp_id.clone()).collect();
                self.logged.retain(|k| ids.contains(k));
                for (d, left) in l.devices.iter().map(|d| (d, false)).chain(l.skipped.iter().map(|d| (d, true))) {
                    if self.logged.insert(d.pnp_id.clone()) {
                        let proto = if d.protocol.is_empty() { "unknown" } else { d.protocol.as_str() };
                        log(&format!("device {:?}: protocol {proto}{}", d.name, if left { ", a drive (ignored)" } else { "" }));
                    }
                }
                // a drive an older version saved as a phone, with nothing taken from it
                for key in l.skipped_keys() {
                    match self.store.forget_if_empty(&key) {
                        Ok(true) => log(&format!("forgot {key}: it is a drive, not a phone")),
                        Ok(false) => {}
                        Err(e) => log(&format!("forget {key}: {e:#}")),
                    }
                }
            }
            Err(e) => log(&format!("devices: {e:#}")),
        }
        let present: HashSet<String> = self.connected.iter().map(|d| d.info().key).collect();
        let _ = self.store.set_connected(&present.iter().cloned().collect::<Vec<_>>());
        self.handled.retain(|k| present.contains(k));
        self.locked.retain(|(k, _)| present.contains(k));
        self.unlock_backup.retain(|k, _| present.contains(k));
        self.unlock_to.retain(|k, _| present.contains(k));
        self.asking.retain(|k, _| present.contains(k));
        self.notifier.check_retain(|k| present.contains(k));
        let n = self.checking.len();
        self.checking.retain(|k| present.contains(k));
        if self.checking.len() != n {
            self.save_checking();
        }
        // a phone that left has no count any more
        for d in self.store.devices().unwrap_or_default() {
            if d.counted_at.is_some() && !present.contains(&d.key) {
                let _ = self.store.clear_counts(d.id);
            }
        }
    }

    /// Camera Roll Backup: look for new photos (when the toggle is on).
    fn camera_job(&self) {
        if self.cfg.enabled && self.cfg.camera_roll {
            self.jobs.submit(Job::CameraRoll);
        }
    }

    fn scan(&mut self) {
        self.refresh_connected();
        for d in self.connected.clone() {
            let key = d.info().key;
            if self.handled.contains(&key) {
                continue;
            }
            self.handled.insert(key.clone());
            let known = self.store.devices().map(|v| v.iter().any(|x| x.key == key)).unwrap_or(false);
            let dev = match self.store.upsert_device(&d.info()) {
                Ok(x) => x,
                Err(e) => {
                    log(&format!("device {}: {e:#}", d.name));
                    continue;
                }
            };
            log(&format!("phone {} ({}), mode {}", d.name, if known { "known" } else { "new" }, dev.mode));
            if dev.mode == 2 {
                continue;
            }
            if dev.mode == 0 {
                self.show_checking(&dev, &d.name);
            }
            if d.kind == "iphone" {
                // a locked or untrusted iPhone lists nothing
                self.set_checking(&key, true);
                self.jobs.submit(Job::Probe(key));
            } else {
                self.decide(&d, known);
            }
        }
    }

    /// The phone is ready: back up, or ask.
    fn decide(&mut self, d: &wpd::WpdDevice, known: bool) {
        let Ok(Some(dev)) = self.store.devices().map(|v| v.into_iter().find(|x| x.key == d.info().key)) else { return };
        if dev.mode != 0 {
            self.drop_asking(&dev.key);
        }
        match dev.mode {
            1 => {
                self.jobs.submit(Job::Backup(dev.key.clone(), BackupTo::Auto, None));
            }
            0 => {
                // count first (the Devices page shows it too), ask when it's in;
                // a count already queued answers this as well
                self.asking.insert(dev.key.clone(), known);
                self.set_checking(&dev.key, true);
                self.show_checking(&dev, &d.name);
                self.jobs.submit(Job::Count(dev.key.clone()));
            }
            _ => {}
        }
    }

    /// The toast that stands where the question will be.
    fn show_checking(&mut self, dev: &store::Device, name: &str) {
        if let Err(e) = self.notifier.check_show(&dev.key, &ask_tag(dev.id), &checking_title(name)) {
            log(&format!("toast failed: {e:#}"));
        }
    }

    /// No question is coming for this phone (any more).
    fn drop_asking(&mut self, key: &str) {
        self.asking.remove(key);
        self.notifier.check_retain(|k| k != key);
    }

    /// The phone's row, while it is still one to ask about.
    fn asks(&self, key: &str) -> Option<store::Device> {
        self.store.devices().ok()?.into_iter().find(|x| x.key == key && x.mode == 0)
    }

    /// Its count is in (or failed: `counted` false): the question, when one
    /// was waiting for it, or that there is nothing to ask about.
    fn ask(&mut self, key: &str, counted: bool) {
        let Some(&known) = self.asking.get(key) else { return };
        let found = self.connected.iter().find(|d| d.info().key == key).cloned();
        let (Some(d), Some(dev)) = (found, self.asks(key)) else {
            self.drop_asking(key);
            return;
        };
        self.asking.remove(key);
        self.notifier.check_forget(key);
        // only a count that just succeeded can say "none" (an unknown one asks)
        if counted && dev.new_count == Some(0) {
            self.toast(&ask_tag(dev.id), &format!("Nothing new on {}", d.name), &[], &[]);
            return;
        }
        let title = if known { format!("Back up new photos from {}?", d.name) } else { format!("Back up photos from {}?", d.name) };
        let mut buttons = vec![("Back up", format!("backup?d={}", dev.id)), ("Not now", format!("later?d={}", dev.id))];
        if !known {
            buttons.push(("Never for this phone", format!("never?d={}", dev.id)));
        }
        self.toast(&ask_tag(dev.id), &title, &[], &buttons);
    }

    fn recheck_locked(&mut self) {
        for (k, tries) in self.locked.iter_mut() {
            *tries += 1;
            if *tries <= 12 {
                self.jobs.submit(Job::Probe(k.clone()));
            }
        }
        self.locked.retain(|(_, t)| *t < 12);
        if self.locked.is_empty() {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), T_UNLOCK);
            }
        }
    }

    /// A known Android phone showed up on USB but not as a media device.
    fn check_usb(&mut self) {
        let pending = std::mem::take(&mut self.usb_pending);
        self.refresh_connected();
        let known = self.store.devices().unwrap_or_default();
        // by maker id only: a phone's product id changes with its USB mode
        for (v, _) in pending {
            let listed = self.connected.iter().any(|d| d.usb_vid == Some(v));
            if listed {
                continue;
            }
            if let Some(d) = known.iter().find(|d| d.kind == "android" && d.mode != 2 && d.usb_vid == Some(u32::from(v))) {
                self.toast(&format!("usb-{}", d.id), &format!("{} is only charging. On the phone, pick File transfer.", d.name), &[], &[]);
            }
        }
    }

    /// Offer to move what waits on the laptop when the drive is here.
    fn check_move(&mut self) {
        // nor on top of an import's own toasts while its scan runs
        if self.jobs.active() || !self.jobs.smart_jobs().is_empty() {
            return;
        }
        let Ok((n, bytes)) = self.store.staged_totals() else { return };
        let Some(d) = self.cfg.drive.clone() else { return };
        if n == 0 || drive::locate(&d).is_none() {
            return;
        }
        log(&format!("{n} staged, {} here", d.label));
        self.toast("move", &format!("Export {} ({}) to {}?", items(n), size_text(bytes), d.label), &[], &[("Export to Drive", "move".into()), ("Later", "move-later".into())]);
    }

    fn start_backup(&mut self, key: &str, to: BackupTo, scan: Option<bool>) {
        if !self.connected.iter().any(|d| d.info().key == key) {
            self.refresh_connected();
        }
        let Some(d) = self.connected.iter().find(|d| d.info().key == key).cloned() else {
            self.toast("gone", "The phone isn't connected.", &[], &[]);
            return;
        };
        self.handled.insert(key.to_string());
        self.drop_asking(key);
        if self.jobs.submit(Job::Backup(key.to_string(), to, scan)) {
            log(&format!("queued backup of {}", d.name));
        }
    }

    /// Phone backup was turned off: stop its work and forget the phones. The
    /// tray icon and the updates stay.
    fn stop_backup(&mut self) {
        self.keep_scans();
        self.jobs.cancel();
        for id in [T_WPD, T_USB, T_UNLOCK, T_VOL, T_START] {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), id);
            }
        }
        self.connected.clear();
        self.handled.clear();
        self.locked.clear();
        self.unlock_backup.clear();
        self.unlock_to.clear();
        self.checking.clear();
        self.asking.clear();
        self.logged.clear();
        self.usb_pending.clear();
        self.menu_keys.clear();
        self.notifier.check_retain(|_| false);
        self.notifier.end_progress();
        let _ = self.store.set_connected(&[]);
        let _ = self.store.set_checking(&[]);
        let _ = self.store.set_check_progress(None);
        let _ = self.store.clear_status();
        // a phone not looked at any more has no count
        for d in self.store.devices().unwrap_or_default() {
            if d.counted_at.is_some() {
                let _ = self.store.clear_counts(d.id);
            }
        }
        self.tray(NIM_MODIFY, "ZimaView");
    }

    /// A command from a toast button, the tray or the GUI. False: refused.
    fn command(&mut self, text: &str) -> bool {
        let Some(cmd) = parse_cmd(text) else {
            log(&format!("unknown command {text:?}"));
            return true;
        };
        if !self.cfg.enabled && !matches!(cmd, Cmd::Reload | Cmd::Quit | Cmd::QuitAll | Cmd::UpdateQuit | Cmd::Open) {
            return false;
        }
        log(&format!("command {text}"));
        match cmd {
            Cmd::Backup(id, to, scan) => match self.store.device(id) {
                // this PC's Camera Roll: look for photos (and move them on request)
                Ok(Some(d)) if d.key == store::CAMERA_KEY => {
                    self.jobs.submit(Job::CameraRoll);
                    if to == BackupTo::Drive && self.drive_here().is_some() {
                        self.jobs.submit(Job::Move(Some(id)));
                    }
                }
                Ok(Some(d)) => self.start_backup(&d.key, to, scan),
                _ => log(&format!("no phone {id}")),
            },
            Cmd::Baseline(id) => match self.store.device(id) {
                Ok(Some(d)) => {
                    self.jobs.submit(Job::Baseline(d.key));
                }
                _ => log(&format!("no phone {id}")),
            },
            Cmd::Later(_) | Cmd::MoveLater => {}
            Cmd::Never(id) => {
                if let Err(e) = self.store.set_mode(id, 2) {
                    log(&format!("set mode: {e:#}"));
                }
                if let Ok(Some(d)) = self.store.device(id) {
                    self.drop_asking(&d.key);
                }
            }
            Cmd::Move(only) => {
                // one device: nothing to do when none of its files wait
                let waits = only.is_none_or(|id| self.store.device_spread(id).map(|s| s.laptop.0 > 0).unwrap_or(false));
                if waits {
                    self.jobs.submit(Job::Move(only));
                } else {
                    log("nothing of that device waits on the laptop");
                }
            }
            Cmd::Cancel => self.jobs.cancel(),
            Cmd::Scan => {
                let waiting = self.store.smart_wait().unwrap_or_default();
                if waiting.is_empty() {
                    log("nothing waits for a scan");
                    return true;
                }
                for w in waiting {
                    self.jobs.submit(Job::Smart { root: w.root, rels: w.rels, then_move: None });
                }
                if let Err(e) = self.store.clear_smart_wait() {
                    log(&format!("smart wait: {e:#}"));
                }
            }
            Cmd::BackupAll => {
                self.refresh_connected();
                let infos: Vec<_> = self.connected.iter().map(|d| d.info()).collect();
                if infos.is_empty() {
                    self.toast("gone", "No phone found. Unlock it and pick File transfer or Trust.", &[], &[]);
                }
                for info in infos {
                    // a phone the agent hasn't met yet gets its row first
                    if let Err(e) = self.store.upsert_device(&info) {
                        log(&format!("device: {e:#}"));
                    }
                    self.start_backup(&info.key, BackupTo::Auto, None);
                }
            }
            Cmd::Reload => {
                let was = self.cfg.enabled;
                match self.store.config() {
                    Ok(c) => self.cfg = c,
                    Err(e) => log(&format!("config: {e:#}")),
                }
                match (was, self.cfg.enabled) {
                    (true, false) => {
                        register(false);
                        self.stop_backup();
                    }
                    (false, true) => {
                        register(true);
                        if !self.jobs.busy() {
                            replay(&self.store);
                        }
                        // as at start: phones, what waits, the Camera Roll
                        self.set_timer(T_START, 500);
                    }
                    (true, true) => {
                        self.set_timer(T_WPD, 500);
                        self.set_timer(T_VOL, 500);
                        self.camera_job();
                    }
                    (false, false) => {}
                }
            }
            Cmd::Quit => self.close(),
            Cmd::QuitAll => self.quit_all(),
            Cmd::UpdateQuit => {
                self.update_quit();
            }
            Cmd::Open => open_gallery(),
        }
        true
    }

    /// Tray Quit: stop the job, ask the gallery window (and what it started)
    /// to close, end what has not left after a few seconds, then leave. The
    /// waiting is on a thread, so the window keeps answering meanwhile.
    fn quit_all(&self) {
        static QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if QUITTING.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.keep_scans();
        self.jobs.cancel();
        let hwnd = self.hwnd.0 as isize;
        let spawned = std::thread::Builder::new().name("agent-quit".into()).spawn(move || {
            // (a window writing into a video finishes that file first)
            let forced = sys::quit_others(std::time::Duration::from_secs(60));

            if forced > 0 {
                log(&format!("quit: ended {forced} processes that did not close"));
            }
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut core::ffi::c_void)), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        });
        if spawned.is_err() {
            self.close();
        }
    }

    /// Leave through WM_CLOSE so the window proc is not inside this borrow.
    fn close(&self) {
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    fn on_progress(&mut self) {
        if !self.cfg.enabled {
            return;
        }
        let live = match self.jobs.live.lock() {
            Ok(l) => l.clone(),
            Err(_) => return,
        };
        if let Some(Job::Count(key)) = &live.job {
            // only its own toast; the mode may have been changed in Settings
            if self.asks(key).is_none() {
                self.drop_asking(key);
            } else if live.total > 0 {
                self.notifier.check_update(key, &checking_title(&live.who), live.done as f64 / live.total as f64);
            }
            return;
        }
        let title = match live.job {
            Some(Job::Backup(..)) => format!("Backing up {}", live.who),
            Some(Job::Move(_)) => format!("Moving to {}", live.who),
            Some(Job::Smart { .. }) => {
                // silent: the tray tip only
                self.tray(NIM_MODIFY, "Indexing for search");
                return;
            }
            _ => return,
        };
        let (value, text) = if live.total > 0 { (Some(live.done as f64 / live.total as f64), format!("{} of {}", live.done, live.total)) } else { (None, String::new()) };
        let tip = if live.total > 0 { format!("{title}: {text}") } else { title.clone() };
        self.tray(NIM_MODIFY, &tip);
        let status = if live.note.is_empty() { "Copying" } else { live.note.as_str() };
        if let Err(e) = self.notifier.progress(&title, status, value, &text) {
            if !self.progress_err {
                self.progress_err = true;
                log(&format!("progress toast: {e:#}"));
            }
        }
    }

    fn on_done(&mut self) {
        while let Ok(Done { job, out }) = self.jobs.done.try_recv() {
            self.notifier.end_progress();
            self.tray(NIM_MODIFY, "ZimaView");
            // a job ending after phone backup was turned off: no toast, no
            // follow-up, only what still waits for a scan is kept
            if !self.cfg.enabled {
                match (job, out) {
                    (Job::Smart { root, rels, .. }, _) => {
                        self.keep_scan(&root, &rels);
                    }
                    (_, Outcome::Backup { summary, .. }) => {
                        let rels: Vec<String> = summary.rels.into_iter().filter(|r| !tv_backup::plan::is_locked_rel(r)).collect();
                        if !rels.is_empty() {
                            self.keep_scan(&summary.root, &rels);
                        }
                    }
                    _ => {}
                }
                continue;
            }
            if let Job::Count(key) = &job {
                self.set_checking(key, false);
                // whatever it found, or if it failed
                self.ask(key, matches!(out, Outcome::Count));
            }
            match out {
                Outcome::Locked { name } => {
                    let Job::Backup(key, to, scan) = job else { continue };
                    self.unlock_to.insert(key.clone(), (to, scan));
                    let n = {
                        let n = self.unlock_backup.entry(key.clone()).or_insert(0);
                        *n += 1;
                        *n
                    };
                    if n == 1 {
                        self.toast(&format!("unlock-{key}"), &format!("Unlock {name} to start the backup."), &[], &[]);
                    }
                    if n <= 12 && !self.locked.iter().any(|(k, _)| *k == key) {
                        self.locked.push((key, 0));
                        self.set_timer(T_UNLOCK, 5000);
                    }
                }
                Outcome::Probe { ready } => {
                    let Job::Probe(key) = job else { continue };
                    self.on_probe(&key, ready);
                }
                Outcome::Baseline { name, count } => {
                    self.toast("end", &format!("Skipping {} on {name}.", items(count as u64)), &[], &[]);
                }
                Outcome::Backup { name, device_id, dest, summary } => {
                    let (mut to, mut asked) = (BackupTo::Auto, None);
                    // nothing left to take: don't read a phone we may call safe to unplug
                    let all = summary.failed == 0 && summary.no_room == 0 && !summary.cancelled;
                    if all {
                        let _ = self.store.set_counts(device_id, 0, 0);
                    }
                    if let Job::Backup(key, t, scan) = &job {
                        self.unlock_backup.remove(key);
                        self.unlock_to.remove(key);
                        (to, asked) = (*t, *scan);
                        // what is left on the phone now
                        if !all {
                            self.jobs.submit(Job::Count(key.clone()));
                        }
                    }
                    let waits = self.store.device_spread(device_id).map(|s| s.laptop.0 > 0).unwrap_or(false);
                    let here = self.drive_here().is_some();
                    // hidden photos stay out of faces, search and text
                    let scan_rels: Vec<String> = summary.rels.iter().filter(|r| !tv_backup::plan::is_locked_rel(r)).cloned().collect();
                    let (scan_now, export) = after_import(to, asked, !scan_rels.is_empty(), dest.laptop, waits, here, summary.cancelled);
                    // declined or not asked: they wait for the button
                    let offer = !scan_now && !scan_rels.is_empty() && self.keep_scan(&summary.root, &scan_rels);
                    if dest.laptop && summary.copied > 0 {
                        let moving = (export != Export::No).then_some((dest.label.as_str(), export == Export::AfterScan));
                        let (title, line, buttons) = notify::imported(&name, &summary, moving, offer, (here && export == Export::No).then_some(device_id));
                        self.toast("import", title, &[line], &buttons);
                    } else {
                        let (title, mut lines) = notify::backup_end(&name, &dest.label, dest.laptop, &summary);
                        if dest.straight && summary.copied > 0 {
                            lines = notify::with_line(lines, "The laptop was too full, so they went straight to the drive.".into());
                        }
                        let buttons = if dest.laptop || scan_now { Vec::new() } else { self.scan_buttons() };
                        self.toast("end", &title, &lines, &buttons);
                    }
                    // thumbnails first; a move that follows goes ahead of the rest of them
                    if !summary.rels.is_empty() {
                        self.jobs.submit(Job::Thumbs { root: summary.root.clone(), rels: summary.rels.clone() });
                    }
                    if scan_now {
                        // the move waits for it: a waiting move would make the scan yield
                        let then_move = (export == Export::AfterScan).then_some(device_id);
                        self.jobs.submit(Job::Smart { root: summary.root.clone(), rels: scan_rels, then_move });
                    }
                    if export == Export::Now {
                        self.jobs.submit(Job::Move(Some(device_id)));
                    }
                }
                Outcome::Move { label, summary } => {
                    let (title, lines) = notify::move_end(&label, &summary);
                    self.toast("end", &title, &lines, &self.scan_buttons());
                }
                // quiet: the Devices page reads the counts from backup.db
                Outcome::Count => {}
                Outcome::Camera { summary } => {
                    if summary.is_some_and(|s| s.staged > 0) {
                        self.check_move();
                    }
                }
                Outcome::Smart { yielded, cancelled } => {
                    let Job::Smart { root, rels, then_move } = job else { continue };
                    if cancelled {
                        self.keep_scan(&root, &rels);
                    } else if yielded {
                        // stopped for a backup, a move or a count: carry on after it
                        self.jobs.submit(Job::Smart { root, rels, then_move });
                    } else if !self.export_after_scan(then_move) && self.jobs.smart_jobs().is_empty() {
                        self.scan_finished();
                    }
                }
                Outcome::Thumbs { yielded } => {
                    if let (true, Job::Thumbs { root, rels }) = (yielded, job) {
                        self.jobs.submit(Job::Thumbs { root, rels });
                    }
                }
                Outcome::Failed(e) if matches!(job, Job::Smart { .. }) => {
                    log(&format!("indexing failed: {e}"));
                    if let Job::Smart { root, rels, then_move } = job {
                        self.keep_scan(&root, &rels);
                        // a failed scan doesn't hold the export back
                        if then_move.is_some() && !self.export_after_scan(then_move) && self.jobs.smart_jobs().is_empty() {
                            self.scan_finished();
                        }
                    }
                }
                // quiet jobs: the phone left or is locked, or the roll is unreadable
                Outcome::Failed(e) if matches!(job, Job::Count(_) | Job::CameraRoll | Job::Thumbs { .. }) => log(&format!("{job:?} failed: {e}")),
                Outcome::Failed(e) => {
                    log(&format!("{job:?} failed: {e}"));
                    match job {
                        Job::Probe(key) => self.on_probe(&key, false),
                        Job::Move(_) => self.toast("end", "Couldn't finish.", &[e], &self.scan_buttons()),
                        _ => self.toast("end", "Couldn't finish.", &[e], &[]),
                    }
                }
            }
        }
    }

    fn on_probe(&mut self, key: &str, ready: bool) {
        // `decide` sets it again if a count follows
        self.set_checking(key, false);
        // the probe may have just learnt the phone's name
        if let Some(c) = self.connected.iter_mut().find(|d| d.info().key == key).filter(|d| store::generic_name(&d.name)) {
            if let Some(k) = self.store.devices().unwrap_or_default().into_iter().find(|k| k.key == key) {
                c.name = k.name;
            }
        }
        let Some(d) = self.connected.iter().find(|d| d.info().key == key).cloned() else { return };
        if ready {
            self.locked.retain(|(k, _)| k != key);
            // a backup was asked for while it was locked: start it now
            if self.unlock_backup.contains_key(key) {
                let (to, scan) = self.unlock_to.get(key).copied().unwrap_or((BackupTo::Auto, None));
                self.start_backup(key, to, scan);
                return;
            }
            let known = self.store.devices().map(|v| v.iter().any(|x| x.key == key && x.last_backup.is_some())).unwrap_or(false);
            self.decide(&d, known);
            return;
        }
        // locked: "Unlock" says it now, and `decide` shows "Checking" again
        self.drop_asking(key);
        if !self.locked.iter().any(|(k, _)| k == key) {
            self.locked.push((key.to_string(), 0));
            self.toast(&format!("unlock-{key}"), &format!("Unlock {} and tap Trust.", d.name), &[], &[]);
            self.set_timer(T_UNLOCK, 5000);
        }
    }
}

/// Start the gallery (no arguments).
fn open_gallery() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).spawn();
    }
}

/// The device path inside a DEV_BROADCAST_DEVICEINTERFACE_W.
unsafe fn device_name(di: *const DEV_BROADCAST_DEVICEINTERFACE_W, size: u32) -> String {
    let head = std::mem::offset_of!(DEV_BROADCAST_DEVICEINTERFACE_W, dbcc_name);
    let n = (size as usize).saturating_sub(head) / 2;
    let p = unsafe { (di as *const u8).add(head) } as *const u16;
    let s: Vec<u16> = (0..n).map(|i| unsafe { std::ptr::read_unaligned(p.add(i)) }).take_while(|&c| c != 0).collect();
    String::from_utf16_lossy(&s)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_parse() {
        assert_eq!(parse_cmd("backup?d=3"), Some(Cmd::Backup(3, BackupTo::Auto, None)));
        assert_eq!(parse_cmd("backup?d=3&to=laptop"), Some(Cmd::Backup(3, BackupTo::Laptop, None)));
        assert_eq!(parse_cmd("backup?to=DRIVE&d=3"), Some(Cmd::Backup(3, BackupTo::Drive, None)));
        assert_eq!(parse_cmd("backup?d=3&to=cloud"), None);
        assert_eq!(parse_cmd("backup?d=3&to=drive&scan=1"), Some(Cmd::Backup(3, BackupTo::Drive, Some(true))));
        assert_eq!(parse_cmd("backup?d=3&to=laptop&scan=0"), Some(Cmd::Backup(3, BackupTo::Laptop, Some(false))));
        assert_eq!(parse_cmd("backup?d=3&scan=yes"), None);
        assert_eq!(parse_cmd("backup?d=3&scan="), None);
        assert_eq!(parse_cmd("move?d=5"), Some(Cmd::Move(Some(5))));
        assert_eq!(parse_cmd("move?d=x"), None);
        assert_eq!(parse_cmd("Never?d=12"), Some(Cmd::Never(12)));
        assert_eq!(parse_cmd("later?x=1&d=7"), Some(Cmd::Later(7)));
        assert_eq!(parse_cmd("baseline?d=4"), Some(Cmd::Baseline(4)));
        assert_eq!(parse_cmd("baseline"), None);
        assert_eq!(parse_cmd("backup"), None);
        assert_eq!(parse_cmd("backup?d=x"), None);
        assert_eq!(parse_cmd("move"), Some(Cmd::Move(None)));
        assert_eq!(parse_cmd("move-later"), Some(Cmd::MoveLater));
        assert_eq!(parse_cmd("scan"), Some(Cmd::Scan));
        assert_eq!(parse_cmd("cancel"), Some(Cmd::Cancel));
        assert_eq!(parse_cmd("reload"), Some(Cmd::Reload));
        assert_eq!(parse_cmd("quit"), Some(Cmd::Quit));
        assert_eq!(parse_cmd("quit-all"), Some(Cmd::QuitAll));
        assert_eq!(parse_cmd("update-quit"), Some(Cmd::UpdateQuit));
        assert_eq!(parse_cmd("open"), Some(Cmd::Open));
        assert_eq!(parse_cmd("format"), None);
    }

    #[test]
    fn the_update_entry_has_its_own_line() {
        let list = |ids: &[usize]| ids.iter().map(|&i| (i, String::new())).collect::<Vec<_>>();
        let lines = |ids: &[usize]| (0..ids.len()).filter(|&i| separator_before(&list(ids), i)).collect::<Vec<_>>();
        assert_eq!(lines(&[MENU_UPDATE, 100, 1, 2]), [1, 2]);
        assert_eq!(lines(&[MENU_UPDATE, 1, 2]), [1]);
        assert_eq!(lines(&[100, 1, 2]), [1]);
        assert_eq!(lines(&[1, 2]), [] as [usize; 0]);
    }

    #[test]
    fn the_dot_is_cut_out_of_the_icon() {
        let icon = dotted(image::RgbaImage::from_pixel(32, 32, image::Rgba([10, 20, 30, 255])), [200, 100, 50]);
        assert_eq!(icon.get_pixel(0, 0).0, [10, 20, 30, 255]);
        assert_eq!(icon.get_pixel(24, 24).0, [200, 100, 50, 255]);
        // the ring, just outside the dot
        assert_eq!(icon.get_pixel(16, 24).0[3], 0);
    }

    #[test]
    fn what_follows_an_import() {
        use BackupTo::{Auto, Drive, Laptop};
        for to in [Auto, Laptop, Drive] {
            for asked in [None, Some(false), Some(true)] {
                for here in [false, true] {
                    let scan = asked == Some(true);
                    let export = match (to == Drive && here, scan) {
                        (false, _) => Export::No,
                        (true, true) => Export::AfterScan,
                        (true, false) => Export::Now,
                    };
                    assert_eq!(after_import(to, asked, true, true, true, here, false), (scan, export), "{to:?} {asked:?} {here}");
                }
            }
        }
        // nothing copied: what already waited goes at once
        assert_eq!(after_import(Drive, Some(true), false, true, true, true, false), (false, Export::Now));
        // nothing waits, or it went straight to the drive
        assert_eq!(after_import(Drive, Some(true), true, true, false, true, false), (true, Export::No));
        assert_eq!(after_import(Drive, Some(true), true, false, false, true, false), (true, Export::No));
        // cancelled partway: neither
        assert_eq!(after_import(Drive, Some(true), true, true, true, true, true), (false, Export::No));
    }

    #[test]
    fn log_keeps_the_last_half_from_a_line_start() {
        let b = b"aaaa\nbbbb\ncccc\ndddd\n".to_vec();
        let s = shrink(b);
        assert!(s.ends_with(b"dddd\n"));
        assert!(s.starts_with(b"cccc") || s.starts_with(b"bbbb") || s.starts_with(b"dddd"));
        assert!(s.len() < 20);
    }
}

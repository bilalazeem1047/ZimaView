//! Updating itself: a finished build waits in `update\` beside the exe (see
//! build.ps1) and is swapped in from the tray menu or at the next start.
//! The files here are checked and moved; the processes are closed first.

use crate::agent::sys;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows_sys::Win32::Security::Cryptography::{BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash, BCryptHashData, BCRYPT_SHA256_ALG_HANDLE};
use windows_sys::Win32::System::Threading::{CreateMutexW, OpenMutexW, ReleaseMutex, WaitForSingleObject, PROCESS_SYNCHRONIZE};

const EXE: &str = "ZimaView.exe";
const MUTEX: &str = "Local\\ZimaView.Update";
const LOG_MAX: u64 = 1 << 20;

/// The value of `ZIMAVIEW_SCRATCH`: a test copy, which keeps to its own
/// window and mutex names and leaves the registry alone.
pub(crate) fn scratch() -> Option<String> {
    std::env::var("ZIMAVIEW_SCRATCH").ok().filter(|v| !v.is_empty())
}

/// A window class or mutex name, kept apart for a test copy.
pub(crate) fn scoped(name: &str) -> String {
    match scratch() {
        Some(s) => format!("{name}-{s}"),
        None => name.to_string(),
    }
}

/// The folder of the running exe (as it was started, so still right after a swap).
pub(crate) fn app_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

/// One file of a staged build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub hash: String,
    pub size: u64,
    pub name: String,
}

/// The manifest: `<sha256> <size> <name>` per line. Only plain .exe and .dll
/// names get through, so a manifest can't reach data\ or out of the folder.
pub(crate) fn parse(text: &str) -> Option<Vec<Entry>> {
    let mut out: Vec<Entry> = Vec::new();
    for line in text.lines() {
        let mut parts = line.split(' ');
        let (hash, size, name) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() || hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        if size.is_empty() || !size.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let low = name.to_ascii_lowercase();
        if !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) || !(low.ends_with(".exe") || low.ends_with(".dll")) {
            return None;
        }
        if out.iter().any(|e| e.name.eq_ignore_ascii_case(name)) {
            return None;
        }
        out.push(Entry { hash: hash.into(), size: size.parse().ok()?, name: name.into() });
    }
    (!out.is_empty()).then_some(out)
}

/// Is a build waiting? One metadata call, as every start asks.
pub(crate) fn ready(app: &Path) -> bool {
    std::fs::metadata(app.join("update").join("ready")).is_ok()
}

fn staged(app: &Path, name: &str) -> PathBuf {
    app.join("update").join(format!("{name}.new"))
}

/// SHA-256 of everything `from` gives, a piece at a time.
pub(crate) fn digest(mut from: impl io::Read) -> Option<[u8; 32]> {
    let mut hash = std::ptr::null_mut();
    if unsafe { BCryptCreateHash(BCRYPT_SHA256_ALG_HANDLE, &mut hash, std::ptr::null_mut(), 0, std::ptr::null(), 0, 0) } < 0 {
        return None;
    }
    let mut buf = vec![0u8; 1 << 20];
    let mut out = [0u8; 32];
    let whole = loop {
        match from.read(&mut buf) {
            Ok(0) => break unsafe { BCryptFinishHash(hash, out.as_mut_ptr(), out.len() as u32, 0) } >= 0,
            Ok(n) => {
                if unsafe { BCryptHashData(hash, buf.as_ptr(), n as u32, 0) } < 0 {
                    break false;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break false,
        }
    };
    unsafe { BCryptDestroyHash(hash) };
    whole.then_some(out)
}

/// `digest` as the manifest writes it.
pub(crate) fn sha256(data: impl io::Read) -> Option<String> {
    digest(data).map(|d| d.iter().map(|b| format!("{b:02x}")).collect())
}

/// Does the file at `p` have the entry's size and hash?
pub(crate) fn matches(p: &Path, e: &Entry) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.len() == e.size) && std::fs::File::open(p).ok().and_then(sha256).as_deref() == Some(e.hash.as_str())
}

/// Every staged file is whole. After a swap cut short, a file already moved
/// in counts too.
pub(crate) fn verify(app: &Path, entries: &[Entry]) -> bool {
    let cut_short = app.join("update").join("swapping").exists();
    entries.iter().all(|e| matches(&staged(app, &e.name), e) || (cut_short && matches(&app.join(&e.name), e)))
}

/// Move the staged files in, the old ones to `previous\`. All or nothing:
/// an error puts back what this call moved. `ZimaView.exe` goes last, so
/// there is an exe to start for as long as possible.
pub(crate) fn swap(app: &Path, entries: &[Entry]) -> io::Result<()> {
    let update = app.join("update");
    let previous = app.join("previous");
    let swapping = update.join("swapping");
    let cut_short = swapping.exists();
    std::fs::create_dir_all(&previous)?;
    if !cut_short {
        for f in std::fs::read_dir(&previous)?.flatten() {
            // one still in use stays; if it is in the way, its rename fails
            let _ = std::fs::remove_file(f.path());
        }
        std::fs::write(&swapping, b"")?;
    }
    let mut order: Vec<&Entry> = entries.iter().collect();
    order.sort_by_key(|e| e.name.eq_ignore_ascii_case(EXE));
    // (from, to) of every rename made, to take back in reverse
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut go = || -> io::Result<()> {
        for e in &order {
            let installed = app.join(&e.name);
            if cut_short && matches(&installed, e) {
                continue;
            }
            let new = staged(app, &e.name);
            if installed.exists() {
                let old = previous.join(format!("{}.old", e.name));
                std::fs::rename(&installed, &old)?;
                moved.push((installed.clone(), old));
            }
            std::fs::rename(&new, &installed)?;
            moved.push((new, installed));
        }
        // still here, the build would be offered (and applied) for ever
        std::fs::remove_file(update.join("ready"))
    };
    let result = go();
    match &result {
        Ok(()) => {
            // (says a staged build was downloaded: gone with `ready`)
            let _ = std::fs::remove_file(update.join("build"));
            let _ = std::fs::remove_file(&swapping);
        }
        Err(_) => {
            for (from, to) in moved.iter().rev() {
                let _ = std::fs::rename(to, from);
            }
            // an earlier, cut-short swap stays marked, so it can still be finished
            if !cut_short {
                let _ = std::fs::remove_file(&swapping);
            }
        }
    }
    result
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The mutex held while staging or swapping (build.ps1 takes it too).
pub(crate) struct Lock(HANDLE);

impl Lock {
    /// Waits up to `ms`. One left behind by a holder that crashed is ours.
    pub(crate) fn take(ms: u32) -> Option<Lock> {
        Lock::named(MUTEX, ms)
    }

    /// `take` for another mutex, scoped the same way.
    pub(crate) fn named(name: &str, ms: u32) -> Option<Lock> {
        let h = unsafe { CreateMutexW(std::ptr::null(), 0, wide(&scoped(name)).as_ptr()) };
        if h.is_null() {
            return None;
        }
        let got = unsafe { WaitForSingleObject(h, ms) };
        if got == WAIT_OBJECT_0 || got == WAIT_ABANDONED {
            return Some(Lock(h));
        }
        unsafe { CloseHandle(h) };
        None
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

/// Wait for whoever is staging or swapping to finish.
pub(crate) fn wait_free(limit: Duration) {
    drop(Lock::take(limit.as_millis() as u32));
}

fn busy_name(pid: u32) -> Vec<u16> {
    wide(&format!("Local\\ZimaView.Busy.{pid}"))
}

/// Held by a window process while it works, so an update leaves it be.
#[derive(Default)]
pub(crate) struct BusyMark(Option<HANDLE>);

impl BusyMark {
    /// Creates or closes the mark, on a change only.
    pub(crate) fn set(&mut self, on: bool) {
        match (on, self.0) {
            (true, None) => {
                let h = unsafe { CreateMutexW(std::ptr::null(), 0, busy_name(std::process::id()).as_ptr()) };
                self.0 = (!h.is_null()).then_some(h);
            }
            (false, Some(h)) => {
                unsafe { CloseHandle(h) };
                self.0 = None;
            }
            _ => {}
        }
    }
}

impl Drop for BusyMark {
    fn drop(&mut self) {
        self.set(false);
    }
}

/// Is that process working?
pub(crate) fn busy(pid: u32) -> bool {
    exists(&busy_name(pid))
}

fn window_name(pid: u32) -> Vec<u16> {
    wide(&format!("Local\\ZimaView.Window.{pid}"))
}

/// Says this process is a gallery or viewer, from before its window is up,
/// so an update doesn't take it for a helper. Never closed: it goes with
/// the process.
pub(crate) fn mark_window() {
    unsafe { CreateMutexW(std::ptr::null(), 0, window_name(std::process::id()).as_ptr()) };
}

fn done_name(pid: u32) -> Vec<u16> {
    wide(&format!("Local\\ZimaView.Done.{pid}"))
}

/// Says this window process has saved everything and only has to end. Its
/// way out can hang in a driver; from here on an update may end it.
pub(crate) fn mark_done() {
    unsafe { CreateMutexW(std::ptr::null(), 0, done_name(std::process::id()).as_ptr()) };
}

fn done(pid: u32) -> bool {
    exists(&done_name(pid))
}

fn has_window_mark(pid: u32) -> bool {
    exists(&window_name(pid))
}

fn exists(name: &[u16]) -> bool {
    // (any access right will do: the question is only whether it exists)
    let h = unsafe { OpenMutexW(PROCESS_SYNCHRONIZE, 0, name.as_ptr()) };
    if h.is_null() {
        return false;
    }
    unsafe { CloseHandle(h) };
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// At start-up: an open window is left alone.
    Start,
    /// Asked for from the tray: open windows are closed (and reopened).
    Tray,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Swapped. `was_open`: a window was closed for it.
    Done { was_open: bool },
    /// Something is working: later.
    Busy,
    /// The staged files don't check out; they aren't offered again.
    Bad,
    /// Nothing changed. `was_open`: a window was closed all the same.
    Failed { was_open: bool },
    /// Someone else is staging or swapping.
    Taken,
}

/// Add a line to `update.log` (started over past 1 MB).
pub(crate) fn log(app: &Path, msg: &str) {
    use std::io::Write;
    let p = app.join("update.log");
    if std::fs::metadata(&p).is_ok_and(|m| m.len() > LOG_MAX) {
        let _ = std::fs::remove_file(&p);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), msg.replace('\n', " "));
    }
}

/// Processes without a window get 2 s to leave and are then ended. False:
/// one of them is a ZimaView just opened, and nothing was ended.
fn end_helpers(helpers: &[u32]) -> bool {
    let left = wait_end(helpers, Duration::from_secs(2));
    // one marked or showing a window by now is a ZimaView just opened, not a helper
    let shown = sys::window_pids(&left);
    if left.iter().any(|&p| (has_window_mark(p) || shown.contains(&p)) && !done(p)) {
        return false;
    }
    for &pid in &left {
        sys::terminate(pid);
    }
    wait_end(&left, Duration::from_secs(2));
    true
}

/// `--quit`, for the installer: this folder's agent and windows are asked to
/// leave and work is not interrupted. Only helpers are ever ended. True once
/// no process of this folder is left.
pub(crate) fn quit(limit: Duration) -> bool {
    let Some(app) = app_dir() else { return false };
    // (an update under way is not a helper to end halfway through its swap)
    let Some(_lock) = Lock::take(limit.as_millis() as u32) else { return false };
    let pids = running_from(&app);
    if pids.iter().any(|&p| busy(p)) {
        return false;
    }
    let agent = sys::agent_pid().filter(|p| pids.contains(p));
    // (the agent refuses while it has work)
    if agent.is_some() && sys::send_raw("update-quit", 10_000) != Some(1) {
        return false;
    }
    // each window is asked once, one still starting as soon as it shows
    let asked = std::cell::RefCell::new(Vec::new());
    let stayed = wait_until(limit, || {
        let left = running_from(&app);
        let mut asked = asked.borrow_mut();
        let new: Vec<u32> = sys::window_pids(&left).into_iter().filter(|&p| !asked.contains(&p) && !busy(p)).collect();
        sys::close_windows_of(&new);
        asked.extend(new);
        let shown = sys::window_pids(&left);
        left.into_iter().filter(|&p| Some(p) == agent || ((shown.contains(&p) || has_window_mark(p)) && !done(p))).collect()
    });
    if !stayed.is_empty() {
        return false;
    }
    let helpers = running_from(&app);
    !helpers.iter().any(|&p| busy(p)) && end_helpers(&helpers) && running_from(&app).is_empty()
}

/// Close what runs from this folder and swap the staged build in.
pub(crate) fn apply(mode: Mode) -> Outcome {
    let Some(app) = app_dir() else { return Outcome::Failed { was_open: false } };
    let Some(_lock) = Lock::take(0) else {
        log(&app, &format!("{mode:?}: another update is under way"));
        return Outcome::Taken;
    };
    let out = apply_locked(&app, mode);
    log(&app, &format!("{mode:?}: {out:?}"));
    out
}

/// The processes (not this one) running the exe in `app`.
fn running_from(app: &Path) -> Vec<u32> {
    let folder = |p: &Path| std::fs::canonicalize(p).ok().map(|p| p.to_string_lossy().to_lowercase());
    let Some(want) = folder(app) else { return Vec::new() };
    sys::processes()
        .into_iter()
        .filter(|(_, path)| {
            let p = Path::new(path);
            p.file_name().is_some_and(|n| n.eq_ignore_ascii_case(EXE)) && p.parent().and_then(folder).as_ref() == Some(&want)
        })
        .map(|(pid, _)| pid)
        .collect()
}

/// Wait up to `limit` for these to end; returns what is left.
fn wait_end(pids: &[u32], limit: Duration) -> Vec<u32> {
    wait_until(limit, || sys::still_running(pids))
}

/// Ask `left` until it names nobody, for up to `limit`; returns its last answer.
fn wait_until(limit: Duration, left: impl Fn() -> Vec<u32>) -> Vec<u32> {
    let t0 = Instant::now();
    let mut now = left();
    while !now.is_empty() && t0.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(100));
        now = left();
    }
    now
}

fn apply_locked(app: &Path, mode: Mode) -> Outcome {
    let manifest = app.join("update").join("ready");
    let entries = std::fs::read_to_string(&manifest).ok().and_then(|t| parse(&t)).filter(|e| verify(app, e));
    let Some(entries) = entries else {
        let _ = std::fs::rename(&manifest, app.join("update").join("bad"));
        return Outcome::Bad;
    };
    let pids = running_from(app);
    // (one that is done and stuck on its way out counts as a helper)
    let windows: Vec<u32> = sys::window_pids(&pids).into_iter().filter(|&p| !done(p)).collect();
    // one still starting has no window yet: nothing to close it by
    if pids.iter().any(|p| !windows.contains(p) && has_window_mark(*p) && !done(*p)) {
        return Outcome::Busy;
    }
    if (mode == Mode::Start && !windows.is_empty()) || pids.iter().any(|&p| busy(p)) {
        return Outcome::Busy;
    }
    // (only this folder's agent: another copy's is none of our business)
    let agent = sys::agent_pid().filter(|p| pids.contains(p));
    if agent.is_some() && sys::send_raw("update-quit", 10_000) != Some(1) {
        return Outcome::Busy;
    }
    sys::close_windows_of(&windows);
    let mut leaving = windows.clone();
    leaving.extend(agent);
    let stayed = wait_until(Duration::from_secs(60), || sys::still_running(&leaving).into_iter().filter(|&p| !done(p)).collect());
    let was_open = !windows.is_empty() && !stayed.iter().any(|p| windows.contains(p));
    if !stayed.is_empty() {
        return Outcome::Failed { was_open };
    }
    let helpers: Vec<u32> = pids.iter().copied().filter(|p| !leaving.contains(p) || done(*p)).collect();
    if !end_helpers(&helpers) {
        return Outcome::Failed { was_open };
    }
    match swap(app, &entries) {
        Ok(()) => Outcome::Done { was_open },
        Err(e) => {
            log(app, &format!("swap: {e}"));
            Outcome::Failed { was_open }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn entry(name: &str, content: &str) -> Entry {
        Entry { hash: sha256(content.as_bytes()).unwrap(), size: content.len() as u64, name: name.into() }
    }

    /// An installed app with a staged build of `files` (each holds "new <name>").
    fn staged_app(tag: &str, files: &[&str]) -> (PathBuf, Vec<Entry>) {
        let app = std::env::temp_dir().join(format!("tv-update-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&app);
        std::fs::create_dir_all(app.join("update")).unwrap();
        std::fs::create_dir_all(app.join("data")).unwrap();
        std::fs::write(app.join("data").join("library.db"), "mine").unwrap();
        let entries: Vec<Entry> = files
            .iter()
            .map(|f| {
                std::fs::write(app.join(f), format!("old {f}")).unwrap();
                std::fs::write(staged(&app, f), format!("new {f}")).unwrap();
                entry(f, &format!("new {f}"))
            })
            .collect();
        std::fs::write(app.join("update").join("ready"), "x").unwrap();
        (app, entries)
    }

    fn read(p: PathBuf) -> String {
        std::fs::read_to_string(p).unwrap_or_default()
    }

    #[test]
    fn sha256_is_sha256() {
        assert_eq!(sha256(&b"abc"[..]).as_deref(), Some(ABC));
    }

    #[test]
    fn manifests_parse() {
        let good = format!("{ABC} 3 ZimaView.exe\r\n{ABC} 12 libmpv-2.dll\n");
        let e = parse(&good).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[1], Entry { hash: ABC.into(), size: 12, name: "libmpv-2.dll".into() });
        assert_eq!(parse(""), None);
        for bad in [
            "nonsense".to_string(),
            format!("{ABC} 3 ZimaView.exe extra"),
            format!("{ABC} x ZimaView.exe"),
            format!("{ABC} +3 ZimaView.exe"),
            format!("{} 3 ZimaView.exe", ABC.to_uppercase()),
            format!("{ABC} 3 ..\\x.exe"),
            format!("{ABC} 3 ../x.exe"),
            format!("{ABC} 3 data"),
            format!("{ABC} 3 a.exe\n{ABC} 3 A.EXE"),
            format!("{ABC} 3 a.exe\n\n{ABC} 3 b.exe"),
        ] {
            assert_eq!(parse(&bad), None, "{bad}");
        }
    }

    #[test]
    fn staged_files_are_checked() {
        let (app, e) = staged_app("verify", &["a.dll", "ZimaView.exe"]);
        assert!(verify(&app, &e));
        let mut wrong = e.clone();
        wrong[0].size += 1;
        assert!(!verify(&app, &wrong));
        let mut wrong = e.clone();
        wrong[0].hash = ABC.into();
        assert!(!verify(&app, &wrong));
        std::fs::remove_file(staged(&app, "a.dll")).unwrap();
        assert!(!verify(&app, &e));
        let _ = std::fs::remove_dir_all(&app);
    }

    #[test]
    fn half_staged_is_not_ready() {
        let (app, _) = staged_app("half", &["ZimaView.exe"]);
        assert!(ready(&app));
        std::fs::rename(app.join("update").join("ready"), app.join("update").join("ready.part")).unwrap();
        assert!(!ready(&app));
        let _ = std::fs::remove_dir_all(&app);
    }

    #[test]
    fn swap_moves_the_files() {
        let (app, e) = staged_app("swap", &["ZimaView.exe", "a.dll"]);
        std::fs::create_dir_all(app.join("previous")).unwrap();
        std::fs::write(app.join("previous").join("gone.dll.old"), "older").unwrap();
        std::fs::write(app.join("update").join("build"), "5").unwrap();
        swap(&app, &e).unwrap();
        assert!(!app.join("update").join("build").exists());
        for f in ["ZimaView.exe", "a.dll"] {
            assert_eq!(read(app.join(f)), format!("new {f}"));
            assert_eq!(read(app.join("previous").join(format!("{f}.old"))), format!("old {f}"));
        }
        assert!(!app.join("previous").join("gone.dll.old").exists());
        assert!(!ready(&app) && !app.join("update").join("swapping").exists());
        assert_eq!(read(app.join("data").join("library.db")), "mine");
        let _ = std::fs::remove_dir_all(&app);
    }

    #[test]
    fn a_failed_swap_puts_the_files_back() {
        let (app, e) = staged_app("back", &["a.dll", "b.dll"]);
        std::fs::remove_file(staged(&app, "b.dll")).unwrap();
        assert!(swap(&app, &e).is_err());
        assert_eq!(read(app.join("a.dll")), "old a.dll");
        assert_eq!(read(app.join("b.dll")), "old b.dll");
        assert_eq!(read(staged(&app, "a.dll")), "new a.dll");
        assert!(ready(&app) && !app.join("update").join("swapping").exists());
        let _ = std::fs::remove_dir_all(&app);
    }

    #[test]
    fn a_cut_short_swap_is_finished() {
        let (app, e) = staged_app("cut", &["a.dll", "b.dll", "ZimaView.exe"]);
        // a.dll went in; b.dll was set aside and its new one not yet moved
        std::fs::create_dir_all(app.join("previous")).unwrap();
        std::fs::write(app.join("update").join("swapping"), "").unwrap();
        std::fs::rename(app.join("a.dll"), app.join("previous").join("a.dll.old")).unwrap();
        std::fs::rename(staged(&app, "a.dll"), app.join("a.dll")).unwrap();
        std::fs::rename(app.join("b.dll"), app.join("previous").join("b.dll.old")).unwrap();
        assert!(verify(&app, &e));
        swap(&app, &e).unwrap();
        for f in ["a.dll", "b.dll", "ZimaView.exe"] {
            assert_eq!(read(app.join(f)), format!("new {f}"));
            assert_eq!(read(app.join("previous").join(format!("{f}.old"))), format!("old {f}"));
        }
        assert!(!ready(&app) && !app.join("update").join("swapping").exists());
        let _ = std::fs::remove_dir_all(&app);
    }

    #[test]
    fn a_window_process_is_marked() {
        let me = std::process::id();
        mark_window();
        assert!(has_window_mark(me));
    }

    #[test]
    fn busy_marks_come_and_go() {
        let me = std::process::id();
        let mut m = BusyMark::default();
        assert!(!busy(me));
        m.set(true);
        m.set(true);
        assert!(busy(me));
        m.set(false);
        assert!(!busy(me));
    }
}

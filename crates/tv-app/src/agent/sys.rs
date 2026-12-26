//! Windows plumbing for the agent: the registry entries (toast identity,
//! `myphotos-agent:` links, start at login), finding the agent's window and
//! sending it commands.

use anyhow::{Context, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_COPYDATA};

/// Toast identity (AppUserModelID).
pub(crate) const AUMID: &str = "MyPhotos.Agent";
/// Class of the agent's hidden window.
pub(crate) const CLASS: &str = "MyPhotosAgent";
/// Link scheme the toast buttons use.
pub(crate) const SCHEME: &str = "myphotos-agent";
/// Tag in `COPYDATASTRUCT.dwData` so only our messages are taken.
pub(crate) const COPY_TAG: usize = 0x4d50_4131;

const RUN_VALUE: &str = "ZimaView agent";
/// Run values of earlier builds (MyPhotos, then "Zima View" with a space); removed so login starts one agent.
const OLD_RUN_VALUES: [&str; 2] = ["MyPhotos agent", "Zima View agent"];
const AUTOPLAY_ROOT: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\AutoplayHandlers";
const AUTOPLAY_HANDLER: &str = "MyPhotosBackupPhotos";
const AUTOPLAY_PROGID: &str = "MyPhotos.AutoPlayBackup";
const AUTOPLAY_VERB: &str = "backup";
/// Phone arrival events: MTP image/video sources, and WPD sources by content type
/// (image `EF2107D5-...`, video `9261B03C-...`).
const AUTOPLAY_EVENTS: [&str; 5] = [
    r"WPD\ImageSource",
    r"WPD\ImageSourceAutoPlay",
    r"WPD\VideoSource",
    r"Wpd\Source\{EF2107D5-A52A-4243-A26B-62D4176D7603}",
    r"Wpd\Source\{9261B03C-3D78-4519-85E3-02C5E1F50BB9}",
];
const ICON_PNG: &[u8] = include_bytes!("../../assets/zimaview.png");

fn exe_path() -> Result<String> {
    Ok(std::env::current_exe().context("exe path")?.to_string_lossy().into_owned())
}

/// Write the toast identity, the link scheme and the start-at-login entry,
/// and put in or take out the AutoPlay entries as phone backup is on or off.
/// Touches HKCU, so only the real agent and the Settings page call it.
pub(crate) fn register_all(phone_backup: bool) -> Result<()> {
    if crate::update::scratch().is_some() {
        return Ok(());
    }
    use winreg::enums::*;
    use winreg::RegKey;
    let exe = exe_path()?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    let (k, _) = hkcu.create_subkey(format!(r"Software\Classes\AppUserModelId\{AUMID}"))?;
    k.set_value("DisplayName", &"ZimaView")?;
    if let Some(icon) = icon_file(&exe) {
        k.set_value("IconUri", &icon)?;
    }

    let (k, _) = hkcu.create_subkey(format!(r"Software\Classes\{SCHEME}"))?;
    k.set_value("", &"URL:ZimaView agent")?;
    k.set_value("URL Protocol", &"")?;
    let (c, _) = k.create_subkey(r"shell\open\command")?;
    c.set_value("", &format!("\"{exe}\" --agent-uri \"%1\""))?;

    let (k, _) = hkcu.create_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")?;
    for old in OLD_RUN_VALUES {
        let _ = k.delete_value(old);
    }
    k.set_value(RUN_VALUE, &format!("\"{exe}\" --agent"))?;

    if !phone_backup {
        unregister_autoplay();
        return Ok(());
    }
    // AutoPlay fallback: the ProgID the handler invokes, the handler, and its events.
    let (c, _) = hkcu.create_subkey(format!(r"Software\Classes\{AUTOPLAY_PROGID}\shell\{AUTOPLAY_VERB}\command"))?;
    c.set_value("", &format!("\"{exe}\" --agent-uri {SCHEME}:backup-all"))?;
    let (k, _) = hkcu.create_subkey(format!(r"{AUTOPLAY_ROOT}\Handlers\{AUTOPLAY_HANDLER}"))?;
    k.set_value("Action", &"Back up photos")?;
    k.set_value("Provider", &"ZimaView")?;
    k.set_value("DefaultIcon", &format!("{exe},0"))?;
    k.set_value("InvokeProgID", &AUTOPLAY_PROGID)?;
    k.set_value("InvokeVerb", &AUTOPLAY_VERB)?;
    for ev in AUTOPLAY_EVENTS {
        let (k, _) = hkcu.create_subkey(format!(r"{AUTOPLAY_ROOT}\EventHandlers\{ev}"))?;
        k.set_value(AUTOPLAY_HANDLER, &"")?;
    }
    Ok(())
}

/// The toast icon: a png in `icons\` beside the exe.
fn icon_file(exe: &str) -> Option<String> {
    let dir = std::path::Path::new(exe).parent()?.join("icons");
    std::fs::create_dir_all(&dir).ok()?;
    let p = dir.join("agent.png");
    if std::fs::read(&p).ok().as_deref() != Some(ICON_PNG) {
        std::fs::write(&p, ICON_PNG).ok()?;
    }
    Some(p.to_string_lossy().into_owned())
}

/// Stop starting at login and drop the AutoPlay entries, where they are this
/// exe's (another copy's stay). Used by `--unregister`.
pub(crate) fn unregister_run() {
    if crate::update::scratch().is_some() {
        return;
    }
    use winreg::enums::*;
    use winreg::RegKey;
    if let Ok(k) = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Run", KEY_ALL_ACCESS) {
        for name in [RUN_VALUE].into_iter().chain(OLD_RUN_VALUES) {
            if k.get_value::<String, _>(name).is_ok_and(|c| crate::register::runs_this(&c)) {
                let _ = k.delete_value(name);
            }
        }
    }
    if crate::register::key_runs_this(&format!(r"Software\Classes\{AUTOPLAY_PROGID}\shell\{AUTOPLAY_VERB}\command")) {
        unregister_autoplay();
    }
}

/// Remove the toast identity and the link scheme, if the scheme is this
/// exe's (the identity has no command of its own). Used by `--unregister`.
pub(crate) fn unregister_identity() {
    if crate::update::scratch().is_some() {
        return;
    }
    use winreg::enums::*;
    use winreg::RegKey;
    if !crate::register::key_runs_this(&format!(r"Software\Classes\{SCHEME}\shell\open\command")) {
        return;
    }
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let _ = hkcu.delete_subkey_all(format!(r"Software\Classes\AppUserModelId\{AUMID}"));
    let _ = hkcu.delete_subkey_all(format!(r"Software\Classes\{SCHEME}"));
}

/// Remove the AutoPlay handler, its event entries and its ProgID.
fn unregister_autoplay() {
    use winreg::enums::*;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    for ev in AUTOPLAY_EVENTS {
        if let Ok(k) = hkcu.open_subkey_with_flags(format!(r"{AUTOPLAY_ROOT}\EventHandlers\{ev}"), KEY_ALL_ACCESS) {
            let _ = k.delete_value(AUTOPLAY_HANDLER);
        }
    }
    let _ = hkcu.delete_subkey_all(format!(r"{AUTOPLAY_ROOT}\Handlers\{AUTOPLAY_HANDLER}"));
    let _ = hkcu.delete_subkey_all(format!(r"Software\Classes\{AUTOPLAY_PROGID}"));
}

/// The agent's window class (a test copy's has its own).
pub(crate) fn class_name() -> String {
    crate::update::scoped(CLASS)
}

/// The agent's window, if it is running.
pub(crate) fn agent_window() -> Option<HWND> {
    unsafe { FindWindowW(PCWSTR(wide(&class_name()).as_ptr()), PCWSTR::null()).ok() }
}

/// The process behind the agent's window.
pub(crate) fn agent_pid() -> Option<u32> {
    let mut pid = 0u32;
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(agent_window()?, Some(&mut pid)) };
    (pid != 0).then_some(pid)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Send a command (`backup?d=3`, `move`, ...) to the running agent.
pub(crate) fn send(cmd: &str) -> bool {
    send_raw(cmd, 3000).is_some_and(|r| r != 0)
}

/// `send`, with the agent's own answer (None: no agent, or no answer in time).
pub(crate) fn send_raw(cmd: &str, timeout_ms: u32) -> Option<usize> {
    let hwnd = agent_window()?;
    let bytes = cmd.as_bytes();
    let cds = COPYDATASTRUCT { dwData: COPY_TAG, cbData: bytes.len() as u32, lpData: bytes.as_ptr() as *mut core::ffi::c_void };
    let mut res = 0usize;
    let r = unsafe {
        SendMessageTimeoutW(hwnd, WM_COPYDATA, WPARAM(0), LPARAM(&cds as *const COPYDATASTRUCT as isize), SMTO_ABORTIFHUNG, timeout_ms, Some(&mut res))
    };
    (r.0 != 0).then_some(res)
}

/// Start the agent as its own process.
pub(crate) fn start_agent() {
    // `--started`: only a plain `--agent` (the login entry) applies a waiting
    // update, not one started by a window or a link
    let _ = start_detached(&["--agent", "--started"]);
}

/// Start this exe (by the path it was started from, so the new one after a
/// swap) on its own, outliving this process.
pub(crate) fn start_detached<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> std::io::Result<std::process::Child> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    std::process::Command::new(std::env::current_exe()?).args(args).creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP).spawn()
}

/// The command inside a `myphotos-agent:` link.
pub(crate) fn strip_scheme(uri: &str) -> &str {
    let u = uri.trim().trim_matches('"');
    let rest = match u.get(..SCHEME.len() + 1) {
        Some(h) if h[..SCHEME.len()].eq_ignore_ascii_case(SCHEME) && h.ends_with(':') => &u[SCHEME.len() + 1..],
        _ => u,
    };
    rest.trim_start_matches('/').trim_end_matches('/')
}

/// `--agent-uri`: pass the link's command to the agent, starting it if needed.
pub(crate) fn relay(uri: &str) {
    let cmd = strip_scheme(uri);
    if cmd.is_empty() {
        return;
    }
    let t0 = std::time::Instant::now();
    let mut started = false;
    loop {
        // any answer will do: a refused command is not asked again
        if send_raw(cmd, 3000).is_some() {
            return;
        }
        // nothing to stop, and no reason to wake it up for that
        if cmd.starts_with("quit") {
            return;
        }
        if !started && agent_window().is_none() {
            start_agent();
            started = true;
        }
        if t0.elapsed() > std::time::Duration::from_secs(5) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// Process ids of the other ZimaView (or old MyPhotos) processes of this user: the gallery
/// window, its video helpers and the thumbnail builder (not this one).
pub(crate) fn other_instances() -> Vec<u32> {
    let me = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
    processes().into_iter().filter(|(_, path)| is_app_image(&image_name(path), me.as_deref())).map(|(pid, _)| pid).collect()
}

/// Every other process that can be asked: its id and its exe's full path.
pub(crate) fn processes() -> Vec<(u32, String)> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::ProcessStatus::EnumProcesses;
    use windows_sys::Win32::System::Threading::{GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
    let mut ids = vec![0u32; 4096];
    let mut got = 0u32;
    if unsafe { EnumProcesses(ids.as_mut_ptr(), (ids.len() * 4) as u32, &mut got) } == 0 {
        return Vec::new();
    }
    ids.truncate(got as usize / 4);
    let own = unsafe { GetCurrentProcessId() };
    let mut out = Vec::new();
    for pid in ids {
        if pid == 0 || pid == own {
            continue;
        }
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if h.is_null() {
            continue;
        }
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) } != 0;
        unsafe { CloseHandle(h) };
        if ok {
            out.push((pid, String::from_utf16_lossy(&buf[..len as usize])));
        }
    }
    out
}

/// Is this image name one of ours: either exe name, or this process's own name.
fn is_app_image(name: &str, me: Option<&str>) -> bool {
    name == "zimaview.exe" || name == "myphotos.exe" || Some(name) == me
}

/// The file name of a path, lower case.
fn image_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_lowercase()
}

/// Ask every window of these processes to close (the normal way: the app
/// saves its place and exits).
pub(crate) fn close_windows_of(pids: &[u32]) {
    use windows_core::BOOL;
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE};
    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> BOOL {
        let pids = unsafe { &*(lp.0 as *const Vec<u32>) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pids.contains(&pid) {
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        BOOL(1)
    }
    let v = pids.to_vec();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&v as *const Vec<u32> as isize));
    }
}

/// Which of these processes have a window on screen (or minimized).
pub(crate) fn window_pids(pids: &[u32]) -> Vec<u32> {
    use windows_core::BOOL;
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible};
    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> BOOL {
        let (pids, found) = unsafe { &mut *(lp.0 as *mut (&[u32], Vec<u32>)) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pids.contains(&pid) && !found.contains(&pid) && unsafe { IsWindowVisible(hwnd) }.as_bool() {
            found.push(pid);
        }
        BOOL(1)
    }
    let mut state: (&[u32], Vec<u32>) = (pids, Vec::new());
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut state as *mut (&[u32], Vec<u32>) as isize));
    }
    state.1
}

/// Which of these processes are still running.
pub(crate) fn still_running(pids: &[u32]) -> Vec<u32> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    pids.iter()
        .copied()
        .filter(|&pid| {
            let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            if h.is_null() {
                return false;
            }
            let gone = unsafe { WaitForSingleObject(h, 0) } == 0;
            unsafe { CloseHandle(h) };
            !gone
        })
        .collect()
}

/// The last resort for a process that did not leave when asked.
pub(crate) fn terminate(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 0);
            CloseHandle(h);
        }
    }
}

/// End every other ZimaView process: close their windows and give them
/// `grace` to finish (saving, writing), then end what is left. Returns how
/// many had to be ended by force. Blocks, so call it off the window thread.
pub(crate) fn quit_others(grace: std::time::Duration) -> usize {
    let pids = other_instances();
    if pids.is_empty() {
        return 0;
    }
    close_windows_of(&pids);
    let t0 = std::time::Instant::now();
    let mut left = pids;
    while !left.is_empty() && t0.elapsed() < grace {
        std::thread::sleep(std::time::Duration::from_millis(100));
        left = still_running(&left);
    }
    for &pid in &left {
        terminate(pid);
    }
    left.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_is_stripped() {
        assert_eq!(strip_scheme("myphotos-agent:backup?d=3"), "backup?d=3");
        assert_eq!(strip_scheme("\"MyPhotos-Agent://move/\""), "move");
        assert_eq!(strip_scheme("quit"), "quit");
        assert_eq!(strip_scheme(""), "");
    }

    #[test]
    fn image_names_are_file_names() {
        assert_eq!(image_name(r"C:\Apps\MyPhotos.exe"), "myphotos.exe");
        assert_eq!(image_name("MyPhotos.EXE"), "myphotos.exe");
    }

    #[test]
    fn both_app_names_match() {
        assert_eq!(image_name(r"C:\Apps\ZimaView.exe"), "zimaview.exe");
        assert!(is_app_image("zimaview.exe", None));
        assert!(is_app_image("myphotos.exe", None));
        assert!(is_app_image("other.exe", Some("other.exe")));
        assert!(!is_app_image("notepad.exe", Some("zimaview.exe")));
    }

    #[test]
    fn this_test_process_is_not_listed() {
        // the test exe is not named ZimaView.exe, so nothing matches it either
        assert!(!other_instances().contains(&std::process::id()));
    }
}

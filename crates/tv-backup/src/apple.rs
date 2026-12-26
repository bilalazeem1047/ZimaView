//! The name set on an iPhone or iPad, from Apple's local device service
//! (usbmuxd, installed with iTunes or Apple Devices). No pairing needed.
//! Any trouble just gives no name.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{CM_Get_Device_IDW, CM_Get_Parent, CM_Locate_DevNodeW, CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const MUX_PORT: u16 = 27015;
const LOCKDOWN_PORT: u16 = 62078;
const MAX_REPLY: usize = 1 << 20;
/// How long a resolved name is reused (listing runs for every job).
const KEEP: Duration = Duration::from_secs(600);

static NAMES: Mutex<Option<HashMap<String, (String, Instant)>>> = Mutex::new(None);

/// The service's process, and the app that starts its own.
const SERVICE: &str = "AppleMobileDeviceProcess.exe";
const ITUNES: &str = "iTunes.exe";
/// Each of: starting it, and the phone showing up in it.
const START_WAIT: Duration = Duration::from_secs(15);
/// The Store app's service only starts from inside its package.
const START: &str = "$ErrorActionPreference='Stop'; $p=Get-AppxPackage AppleInc.iTunes; if(!$p){exit 2}; \
    Invoke-CommandInDesktopPackage -PackageFamilyName $p.PackageFamilyName -AppId iTunes -Command (Join-Path $p.InstallLocation 'AMDS64\\AppleMobileDeviceProcess.exe')";

#[derive(Debug, PartialEq, Eq)]
struct MuxDevice {
    id: u32,
    udid: String,
}

/// A name per Apple WPD device (by PnP id), None when it can't be told.
/// `apple`: how many are plugged in.
pub(crate) fn device_names(pnp_ids: &[String], apple: usize) -> Vec<Option<String>> {
    let mut guard = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    let cache = guard.get_or_insert_with(HashMap::new);
    cache.retain(|_, (_, at)| at.elapsed() < KEEP);
    let mut mux: Option<Vec<MuxDevice>> = None;
    pnp_ids
        .iter()
        .map(|pnp| {
            if let Some((name, _)) = cache.get(pnp) {
                return Some(name.clone());
            }
            // asked at most once per listing
            let list = mux.get_or_insert_with(|| list_devices().unwrap_or_default());
            let dev = pick(&segments(pnp), list, apple)?;
            let name = read_name(dev.id)?;
            cache.insert(pnp.clone(), (name.clone(), Instant::now()));
            Some(name)
        })
        .collect()
}

/// The name of one iPhone, starting iTunes' device service (and leaving it
/// running) when nothing serves it. `apple`: how many Apple devices are plugged in.
/// Can take half a minute.
pub fn name_starting_service(pnp_id: &str, apple: usize) -> Option<String> {
    let ids = [pnp_id.to_string()];
    let ask = || device_names(&ids, apple).pop().flatten();
    if let Some(name) = ask() {
        return Some(name);
    }
    // up already (or starting, or the user's): nothing to start
    if connect_mux().is_some() {
        return None;
    }
    if processes()?.iter().any(|(_, n)| n.eq_ignore_ascii_case(SERVICE) || n.eq_ignore_ascii_case(ITUNES)) {
        return None;
    }
    if !start_service() {
        return None;
    }
    let t0 = Instant::now();
    while t0.elapsed() < START_WAIT {
        std::thread::sleep(Duration::from_millis(500));
        if let Some(name) = ask() {
            return Some(name);
        }
    }
    None
}

fn start_service() -> bool {
    powershell(START, &[], START_WAIT) == Some(0)
}

/// Run a Windows PowerShell script with no window; its exit code, None when it
/// couldn't run or took longer than `wait`.
pub(crate) fn powershell(script: &str, env: &[(&str, &OsStr)], wait: Duration) -> Option<i32> {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let powershell = std::path::Path::new(&root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut child = Command::new(powershell)
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .envs(env.iter().copied())
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let t0 = Instant::now();
    while t0.elapsed() < wait {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

/// The UDID of the iPhone behind this WPD device, from Apple's device service
/// (None when it isn't running or can't tell which).
pub(crate) fn udid(pnp_id: &str) -> Option<String> {
    let mux = list_devices()?;
    let apple = usize::from(mux.len() == 1);
    pick(&segments(pnp_id), &mux, apple).map(|d| d.udid.clone())
}

/// `udid`, starting iTunes' device service first when nothing serves it
/// (after a restart of the computer, say). Can take half a minute.
pub(crate) fn udid_starting_service(pnp_id: &str) -> Option<String> {
    if let Some(u) = udid(pnp_id) {
        return Some(u);
    }
    let up = || processes().is_none_or(|l| l.iter().any(|(_, n)| n.eq_ignore_ascii_case(SERVICE) || n.eq_ignore_ascii_case(ITUNES)));
    if connect_mux().is_some() || up() || !start_service() {
        return None;
    }
    let t0 = Instant::now();
    while t0.elapsed() < START_WAIT {
        std::thread::sleep(Duration::from_millis(500));
        if let Some(u) = udid(pnp_id) {
            return Some(u);
        }
    }
    None
}

/// (pid, exe name) of every process.
fn processes() -> Option<Vec<(u32, String)>> {
    // SAFETY: the entry carries its size, and the snapshot is closed below
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut out = Vec::new();
        let mut more = Process32FirstW(snap, &mut e);
        while more != 0 {
            let end = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            out.push((e.th32ProcessID, String::from_utf16_lossy(&e.szExeFile[..end])));
            more = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
        Some(out)
    }
}

/// The mux device behind a WPD device: its UDID is in the device's instance id
/// or its parent's. With one of each there is nothing to mix up.
fn pick<'a>(segments: &[String], mux: &'a [MuxDevice], apple: usize) -> Option<&'a MuxDevice> {
    let plain = |s: &str| s.replace('-', "").to_ascii_lowercase();
    mux.iter()
        .find(|d| segments.iter().any(|s| plain(s) == plain(&d.udid)))
        .or_else(|| if apple == 1 && mux.len() == 1 { mux.first() } else { None })
}

/// `\\?\usb#vid..#serial#{guid}` -> `usb\vid..\serial`.
fn instance_id(pnp: &str) -> Option<String> {
    let s = pnp.strip_prefix(r"\\?\")?;
    let s = s.rfind("#{").map_or(s, |i| &s[..i]);
    Some(s.replace('#', "\\"))
}

/// The last part of the parent's and of the device's own instance id.
fn segments(pnp: &str) -> Vec<String> {
    let Some(id) = instance_id(pnp) else { return Vec::new() };
    let last = |s: &str| s.rsplit('\\').next().unwrap_or(s).to_string();
    let mut out = Vec::new();
    let w: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
    let (mut node, mut parent) = (0u32, 0u32);
    let mut buf = [0u16; 512];
    // SAFETY: `w` is NUL terminated and `buf`'s length is passed with it
    unsafe {
        if CM_Locate_DevNodeW(&mut node, w.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) == CR_SUCCESS
            && CM_Get_Parent(&mut parent, node, 0) == CR_SUCCESS
            && CM_Get_Device_IDW(parent, buf.as_mut_ptr(), buf.len() as u32, 0) == CR_SUCCESS
        {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            out.push(last(&String::from_utf16_lossy(&buf[..end])));
        }
    }
    out.push(last(&id));
    out
}

fn connect_mux() -> Option<TcpStream> {
    let addr = SocketAddr::from(([127, 0, 0, 1], MUX_PORT));
    let s = TcpStream::connect_timeout(&addr, Duration::from_millis(300)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    s.set_write_timeout(Some(Duration::from_secs(1))).ok()?;
    Some(s)
}

fn read_body(s: &mut impl Read, len: usize) -> Option<String> {
    if len > MAX_REPLY {
        return None;
    }
    let mut b = vec![0u8; len];
    s.read_exact(&mut b).ok()?;
    String::from_utf8(b).ok()
}

fn plist(body: &str) -> String {
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>{body}</dict></plist>\n")
}

/// One usbmuxd message and its reply: 16-byte header (length, version 1,
/// type 8 = plist, tag), then XML.
fn mux_call(s: &mut TcpStream, message: &str, extra: &str) -> Option<String> {
    let xml = plist(&format!(
        "<key>ClientVersionString</key><string>ZimaView</string><key>ProgName</key><string>ZimaView</string>\
         <key>kLibUSBMuxVersion</key><integer>3</integer><key>MessageType</key><string>{message}</string>{extra}"
    ));
    let mut out = Vec::with_capacity(16 + xml.len());
    for v in [16 + xml.len() as u32, 1, 8, 1] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(xml.as_bytes());
    s.write_all(&out).ok()?;
    let mut head = [0u8; 16];
    s.read_exact(&mut head).ok()?;
    let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
    read_body(s, len.checked_sub(16)?)
}

fn list_devices() -> Option<Vec<MuxDevice>> {
    let reply = mux_call(&mut connect_mux()?, "ListDevices", "")?;
    Some(parse_devices(&reply))
}

/// Ask the phone's lockdown service (through the mux) for its name.
fn read_name(id: u32) -> Option<String> {
    let mut s = connect_mux()?;
    // the mux wants the port in network byte order
    let port = LOCKDOWN_PORT.swap_bytes();
    let reply = mux_call(&mut s, "Connect", &format!("<key>DeviceID</key><integer>{id}</integer><key>PortNumber</key><integer>{port}</integer>"))?;
    if value(&reply, "Number")? != "0" {
        return None;
    }
    let xml = plist("<key>Label</key><string>ZimaView</string><key>Request</key><string>GetValue</string><key>Key</key><string>DeviceName</string>");
    s.write_all(&(xml.len() as u32).to_be_bytes()).ok()?;
    s.write_all(xml.as_bytes()).ok()?;
    let mut len = [0u8; 4];
    s.read_exact(&mut len).ok()?;
    let reply = read_body(&mut s, u32::from_be_bytes(len) as usize)?;
    let name = value(&reply, "Value")?.trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// The phones on a cable in a ListDevices reply. Each one's `Properties` dict
/// is flat and holds everything needed.
fn parse_devices(xml: &str) -> Vec<MuxDevice> {
    xml.split("<key>Properties</key>")
        .skip(1)
        .filter_map(|chunk| {
            let p = chunk.split("</dict>").next()?;
            if value(p, "ConnectionType")? != "USB" {
                return None;
            }
            Some(MuxDevice { id: value(p, "DeviceID")?.parse().ok()?, udid: value(p, "SerialNumber")? })
        })
        .collect()
}

/// The string or integer after `<key>key</key>`.
fn value(xml: &str, key: &str) -> Option<String> {
    let (_, rest) = xml.split_once(&format!("<key>{key}</key>"))?;
    let rest = rest.trim_start();
    for tag in ["string", "integer"] {
        if let Some(r) = rest.strip_prefix(&format!("<{tag}>")) {
            return r.split_once(&format!("</{tag}>")).map(|(v, _)| unescape(v));
        }
    }
    None
}

/// XML entities back to characters; an unknown one stays as it is.
fn unescape(s: &str) -> String {
    let mut parts = s.split('&');
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let known = part.split_once(';').and_then(|(name, rest)| {
            let c = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                _ => {
                    let n = name.strip_prefix('#')?;
                    let code = match n.strip_prefix('x') {
                        Some(h) => u32::from_str_radix(h, 16).ok()?,
                        None => n.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((c, rest))
        });
        match known {
            Some((c, rest)) => {
                out.push(c);
                out.push_str(rest);
            }
            None => {
                out.push('&');
                out.push_str(part);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "<plist version=\"1.0\"><dict><key>DeviceList</key><array>\
        <dict><key>DeviceID</key><integer>3</integer><key>Properties</key><dict>\
        <key>ConnectionType</key><string>USB</string><key>DeviceID</key><integer>3</integer>\
        <key>SerialNumber</key><string>00000000-000AAAABBBBCCCCD</string></dict></dict>\
        <dict><key>DeviceID</key><integer>4</integer><key>Properties</key><dict>\
        <key>ConnectionType</key><string>Network</string><key>DeviceID</key><integer>4</integer>\
        <key>SerialNumber</key><string>11111111-000AAAABBBBCCCCD</string></dict></dict>\
        </array></dict></plist>";

    #[test]
    fn reads_the_cabled_devices() {
        assert_eq!(parse_devices(LIST), vec![MuxDevice { id: 3, udid: "00000000-000AAAABBBBCCCCD".into() }]);
        for bad in ["", "<key>Properties</key>", "<key>Properties</key><key>ConnectionType</key><string>USB", "&"] {
            assert!(parse_devices(bad).is_empty());
        }
    }

    #[test]
    fn values_and_entities() {
        let x = "<key>Value</key>\n\t<string>Sam&#8217;s &amp; Kim&#x2019;s &lt;iPhone&gt; &nope; &</string>";
        assert_eq!(value(x, "Value").unwrap(), "Sam\u{2019}s & Kim\u{2019}s <iPhone> &nope; &");
        assert_eq!(value("<key>Number</key><integer>0</integer>", "Number").unwrap(), "0");
        assert_eq!(value("<key>Value</key><true/>", "Value"), None);
        assert_eq!(value(x, "Other"), None);
    }

    /// Live: may start Apple's service.
    #[test]
    #[ignore]
    fn names_connected_iphones() {
        let _com = crate::wpd::com_init().unwrap();
        let phones: Vec<_> = crate::wpd::devices().unwrap().into_iter().filter(|d| d.kind == "iphone").collect();
        for d in &phones {
            println!("{}: {:?}", d.name, name_starting_service(&d.pnp_id, phones.len()));
        }
        let left = processes().unwrap().iter().any(|(_, n)| n.eq_ignore_ascii_case(SERVICE));
        println!("service process running afterwards: {left}");
    }

    #[test]
    fn matches_by_udid_or_the_only_pair() {
        let mux = vec![MuxDevice { id: 1, udid: "00000000-000AAAABBBBCCCCD".into() }, MuxDevice { id: 2, udid: "ffff".into() }];
        let seg = |s: &str| vec![s.to_string()];
        assert_eq!(pick(&seg("00000000000aaaabbbbccccd"), &mux, 2).map(|d| d.id), Some(1));
        assert_eq!(pick(&seg("other"), &mux, 1), None);
        assert_eq!(pick(&seg("other"), &mux[..1], 2), None);
        assert_eq!(pick(&seg("other"), &mux[..1], 1).map(|d| d.id), Some(1));
        assert_eq!(instance_id(r"\\?\usb#vid_05ac&pid_12a8&mi_00#7&1&0&0000#{6ac27878}").unwrap(), r"usb\vid_05ac&pid_12a8&mi_00\7&1&0&0000");
        assert_eq!(instance_id("nonsense"), None);
    }
}

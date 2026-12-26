//! The iPhone's hidden photos. The USB (WPD) listing leaves them out; Apple's
//! file service (AFC) has them and the photo database that says which they are.
//! Apple's library only loads inside the iTunes package, so a helper run of
//! this exe in there does the reading and answers through files in a folder.
//! Nothing on the phone is ever written, and it is never paired.

use crate::apple;
use crate::plan;
use crate::source::{DeviceInfo, PhoneObj, PhoneSource};
use anyhow::{anyhow, bail, Context};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_void, CStr, CString};
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Wanted {
    path: String,
    size: u64,
}

#[derive(Serialize, Deserialize)]
struct Request {
    udid: String,
    /// list | pull
    op: String,
    files: Vec<Wanted>,
}

#[derive(Serialize, Deserialize)]
struct Item {
    path: String,
    name: String,
    size: u64,
    date: Option<i64>,
    /// Shared by a Live Photo's still and clip.
    group: String,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Reply {
    error: Option<String>,
    /// Hidden items with no file on the phone (only in iCloud).
    missing: u64,
    items: Vec<Item>,
    /// Indexes of the asked files that couldn't be copied.
    failed: Vec<usize>,
}

// ---- the helper, inside the iTunes package ----

const UTF8: u32 = 0x0800_0100;
const USB: i32 = 1;
/// AFC open mode: read only.
const READ: u64 = 1;
const CHUNK: usize = 1 << 20;

type Ref = *mut c_void;

macro_rules! api {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        #[allow(non_snake_case)]
        struct Api {
            $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }

        impl Api {
            /// `cf`, `md`: the loaded CoreFoundation and MobileDevice.
            unsafe fn load(cf: HMODULE, md: HMODULE) -> anyhow::Result<Api> {
                Ok(Api {
                    $($name: {
                        let name = concat!(stringify!($name), "\0");
                        let lib = if name.starts_with("CF") { cf } else { md };
                        let p = GetProcAddress(lib, name.as_ptr()).ok_or_else(|| anyhow!("{} is missing", stringify!($name)))?;
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(p)
                    },)*
                })
            }
        }
    };
}

api! {
    CFStringCreateWithCString: fn(Ref, *const c_char, u32) -> Ref;
    CFStringGetCString: fn(Ref, *mut c_char, isize, u32) -> u8;
    CFArrayGetCount: fn(Ref) -> isize;
    CFArrayGetValueAtIndex: fn(Ref, isize) -> Ref;
    AMDCreateDeviceList: fn() -> Ref;
    AMDeviceGetInterfaceType: fn(Ref) -> i32;
    AMDeviceCopyDeviceIdentifier: fn(Ref) -> Ref;
    AMDeviceConnect: fn(Ref) -> i32;
    AMDeviceDisconnect: fn(Ref) -> i32;
    AMDeviceIsPaired: fn(Ref) -> i32;
    AMDeviceValidatePairing: fn(Ref) -> i32;
    AMDeviceStartSession: fn(Ref) -> i32;
    AMDeviceStopSession: fn(Ref) -> i32;
    AMDeviceSecureStartService: fn(Ref, Ref, Ref, *mut Ref) -> i32;
    AMDServiceConnectionGetSocket: fn(Ref) -> i32;
    AMDServiceConnectionGetSecureIOContext: fn(Ref) -> Ref;
    AFCConnectionOpen: fn(isize, u32, *mut Ref) -> i32;
    AFCConnectionSetSecureContext: fn(Ref, Ref) -> i32;
    AFCConnectionClose: fn(Ref) -> i32;
    AFCFileRefOpen: fn(Ref, *const c_char, u64, *mut u64) -> i32;
    AFCFileRefRead: fn(Ref, u64, *mut u8, *mut usize) -> i32;
    AFCFileRefClose: fn(Ref, u64) -> i32;
    AFCFileInfoOpen: fn(Ref, *const c_char, *mut Ref) -> i32;
    AFCKeyValueRead: fn(Ref, *mut *const c_char, *mut *const c_char) -> i32;
    AFCKeyValueClose: fn(Ref) -> i32;
}

fn check(what: &str, rc: i32) -> anyhow::Result<()> {
    if rc != 0 {
        bail!("{what} failed (0x{rc:x})");
    }
    Ok(())
}

fn load_library(path: &Path) -> anyhow::Result<HMODULE> {
    let w: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: `w` is NUL terminated
    let h = unsafe { LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
    if h.is_null() {
        bail!("couldn't load Apple's library: {}", std::io::Error::last_os_error());
    }
    Ok(h)
}

/// An open AFC connection to the phone.
struct Afc {
    api: Api,
    conn: Ref,
}

impl Afc {
    fn open(itunes: &Path, udid: &str) -> anyhow::Result<Afc> {
        let amd = itunes.join("AMDS64");
        let path = std::env::var_os("PATH").unwrap_or_default();
        let dirs = [itunes.to_path_buf(), amd.clone()].into_iter().chain(std::env::split_paths(&path));
        std::env::set_var("PATH", std::env::join_paths(dirs)?);
        let cf = load_library(&itunes.join("CoreFoundation.dll"))?;
        let md = load_library(&amd.join("MobileDevice.dll"))?;
        // SAFETY: the signatures are Apple's, the handles stay loaded, and
        // every pointer passed below is checked or outlives its call
        unsafe {
            let api = Api::load(cf, md)?;
            let dev = find(&api, udid)?;
            check("connecting", (api.AMDeviceConnect)(dev))?;
            // never pairs: that would ask on the phone
            if (api.AMDeviceIsPaired)(dev) != 1 {
                bail!("the phone isn't paired with this computer");
            }
            check("checking the pairing", (api.AMDeviceValidatePairing)(dev))?;
            check("starting a session", (api.AMDeviceStartSession)(dev))?;
            let name = (api.CFStringCreateWithCString)(std::ptr::null_mut(), c"com.apple.afc".as_ptr(), UTF8);
            let mut service: Ref = std::ptr::null_mut();
            let rc = (api.AMDeviceSecureStartService)(dev, name, std::ptr::null_mut(), &mut service);
            (api.AMDeviceStopSession)(dev);
            (api.AMDeviceDisconnect)(dev);
            check("starting the file service", rc)?;
            let socket = (api.AMDServiceConnectionGetSocket)(service) as isize;
            let mut conn: Ref = std::ptr::null_mut();
            check("opening the file service", (api.AFCConnectionOpen)(socket, 0, &mut conn))?;
            let secure = (api.AMDServiceConnectionGetSecureIOContext)(service);
            if !secure.is_null() {
                check("securing the file service", (api.AFCConnectionSetSecureContext)(conn, secure))?;
            }
            Ok(Afc { api, conn })
        }
    }

    /// Stream a file off the phone, opened read only.
    fn copy(&self, from: &str, out: &mut dyn Write) -> anyhow::Result<()> {
        let from = CString::new(from)?;
        let mut h = 0u64;
        // SAFETY: the path is NUL terminated, `buf`'s length goes with it
        unsafe {
            check("opening a file", (self.api.AFCFileRefOpen)(self.conn, from.as_ptr(), READ, &mut h))?;
            let mut buf = vec![0u8; CHUNK];
            let r = loop {
                let mut n = buf.len();
                if let Err(e) = check("reading a file", (self.api.AFCFileRefRead)(self.conn, h, buf.as_mut_ptr(), &mut n)) {
                    break Err(e);
                }
                if n == 0 {
                    break Ok(());
                }
                if let Err(e) = out.write_all(&buf[..n.min(CHUNK)]) {
                    break Err(e.into());
                }
            };
            (self.api.AFCFileRefClose)(self.conn, h);
            r
        }
    }

    /// The file's size; None when there is no such file.
    fn size(&self, path: &str) -> Option<u64> {
        let path = CString::new(path).ok()?;
        let mut dict: Ref = std::ptr::null_mut();
        // SAFETY: the returned strings are NUL terminated and live until the
        // dictionary is closed
        unsafe {
            if (self.api.AFCFileInfoOpen)(self.conn, path.as_ptr(), &mut dict) != 0 {
                return None;
            }
            let mut size = None;
            loop {
                let (mut k, mut v) = (std::ptr::null(), std::ptr::null());
                if (self.api.AFCKeyValueRead)(dict, &mut k, &mut v) != 0 || k.is_null() || v.is_null() {
                    break;
                }
                if CStr::from_ptr(k).to_bytes() == b"st_size" {
                    size = CStr::from_ptr(v).to_str().ok().and_then(|s| s.parse().ok());
                }
            }
            (self.api.AFCKeyValueClose)(dict);
            size
        }
    }
}

impl Drop for Afc {
    fn drop(&mut self) {
        // SAFETY: opened in `open`, closed once
        unsafe { (self.api.AFCConnectionClose)(self.conn) };
    }
}

fn plain_udid(s: &str) -> String {
    s.replace('-', "").to_ascii_lowercase()
}

/// The cabled device with this UDID.
unsafe fn find(api: &Api, udid: &str) -> anyhow::Result<Ref> {
    let list = (api.AMDCreateDeviceList)();
    let n = if list.is_null() { 0 } else { (api.CFArrayGetCount)(list) };
    for i in 0..n {
        let dev = (api.CFArrayGetValueAtIndex)(list, i);
        if (api.AMDeviceGetInterfaceType)(dev) != USB {
            continue;
        }
        let id = (api.AMDeviceCopyDeviceIdentifier)(dev);
        let mut buf = [0 as c_char; 128];
        if id.is_null() || (api.CFStringGetCString)(id, buf.as_mut_ptr(), buf.len() as isize, UTF8) == 0 {
            continue;
        }
        if plain_udid(&CStr::from_ptr(buf.as_ptr()).to_string_lossy()) == plain_udid(udid) {
            return Ok(dev);
        }
    }
    bail!("Apple's library doesn't see the phone on the cable")
}

/// The name the copy gets: the one it was taken or saved under when that is the
/// same kind of file, made fit for Windows.
fn file_name(original: Option<&str>, stored: &str) -> String {
    let ext = |s: &str| s.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    let clean = |s: &str| {
        let last = s.rsplit(['/', '\\']).next().unwrap_or(s);
        let s: String = last.chars().map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c }).collect();
        s.trim_end_matches(['.', ' ']).to_string()
    };
    original.map(clean).filter(|o| ext(o) == ext(stored)).unwrap_or_else(|| clean(stored))
}

/// The database copies hold the whole library's details: gone when this is.
struct DbCopy(PathBuf);

impl Drop for DbCopy {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(self.0.join(format!("Photos.sqlite{suffix}")));
        }
    }
}

type Row = (Option<String>, Option<String>, Option<String>, Option<f64>, Option<i64>);

fn hidden_rows(afc: &Afc, dir: &Path) -> anyhow::Result<Vec<Row>> {
    let _gone = DbCopy(dir.to_path_buf());
    for (name, needed) in [("Photos.sqlite", true), ("Photos.sqlite-wal", false)] {
        let from = format!("/PhotoData/{name}");
        if !needed && afc.size(&from).is_none() {
            continue;
        }
        let mut f = std::fs::File::create(dir.join(name))?;
        afc.copy(&from, &mut f).context("copying the photo database")?;
    }
    // (dropped before `_gone`)
    let c = rusqlite::Connection::open(dir.join("Photos.sqlite"))?;
    let mut st = c.prepare(
        "SELECT a.ZDIRECTORY, a.ZFILENAME, b.ZORIGINALFILENAME, a.ZDATECREATED, a.ZKINDSUBTYPE \
         FROM ZASSET a LEFT JOIN ZADDITIONALASSETATTRIBUTES b ON b.ZASSET = a.Z_PK WHERE a.ZHIDDEN = 1 AND a.ZTRASHEDSTATE = 0",
    )?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<_, _>>()?;
    Ok(rows)
}

fn list_hidden(afc: &Afc, dir: &Path, reply: &mut Reply) -> anyhow::Result<()> {
    /// Apple's dates count from 2001.
    const EPOCH_2001: i64 = 978_307_200;
    /// ZKINDSUBTYPE of a Live Photo.
    const LIVE: i64 = 2;
    for (folder, file, original, date, subtype) in hidden_rows(afc, dir)? {
        let (Some(folder), Some(file)) = (folder, file) else {
            reply.missing += 1;
            continue;
        };
        let path = format!("/{folder}/{file}");
        let size = (folder.starts_with("DCIM/") && !path.contains("..")).then(|| afc.size(&path)).flatten();
        let Some(size) = size else {
            reply.missing += 1;
            continue;
        };
        let name = file_name(original.as_deref(), &file);
        let date = date.map(|d| d as i64 + EPOCH_2001);
        let stem = file.rsplit_once('.').map_or(file.as_str(), |(s, _)| s);
        let group = format!("{folder}/{stem}");
        if subtype == Some(LIVE) {
            let clip = format!("/{folder}/{stem}.MOV");
            if let Some(size) = afc.size(&clip).filter(|_| clip != path) {
                let stem = name.rsplit_once('.').map_or(name.as_str(), |(s, _)| s);
                reply.items.push(Item { path: clip, name: format!("{stem}.MOV"), size, date, group: group.clone() });
            }
        }
        reply.items.push(Item { path, name, size, date, group });
    }
    // a dropped connection looks like missing files: don't pass it off as that
    if reply.missing > 0 && afc.size("/DCIM").is_none() {
        bail!("lost the connection to the phone");
    }
    Ok(())
}

fn serve(dir: &Path, itunes: &Path) -> anyhow::Result<Reply> {
    let request: Request = serde_json::from_slice(&std::fs::read(dir.join("request.json"))?)?;
    let afc = Afc::open(itunes, &request.udid)?;
    let mut reply = Reply::default();
    match request.op.as_str() {
        "list" => list_hidden(&afc, dir, &mut reply)?,
        "pull" => {
            for (i, w) in request.files.iter().enumerate() {
                let to = dir.join(format!("{i}.bin"));
                if std::fs::File::create(&to).map_err(anyhow::Error::from).and_then(|mut f| afc.copy(&w.path, &mut f)).is_err() {
                    let _ = std::fs::remove_file(&to);
                    reply.failed.push(i);
                }
            }
        }
        _ => bail!("unknown request"),
    }
    Ok(reply)
}

/// `ZimaView.exe --iphone-hidden <dir> <iTunes folder>`: answer `<dir>/request.json`
/// in `<dir>/result.json`. Ends when `<dir>/go` is taken away.
pub fn helper_main(dir: &Path, itunes: &Path) -> i32 {
    let go = dir.join("go");
    // the only way the caller has to stop this process
    std::thread::spawn(move || loop {
        if !go.exists() {
            std::process::exit(2);
        }
        std::thread::sleep(Duration::from_secs(1));
    });
    let reply = std::panic::catch_unwind(|| serve(dir, itunes))
        .unwrap_or_else(|_| Err(anyhow!("the helper stopped unexpectedly")))
        .unwrap_or_else(|e| Reply { error: Some(format!("{e:#}")), ..Default::default() });
    // written last and all at once: its appearing is the answer
    let part = dir.join("result.part");
    let written = serde_json::to_vec(&reply)
        .map_err(anyhow::Error::from)
        .and_then(|b| Ok(std::fs::write(&part, b)?))
        .and_then(|_| Ok(std::fs::rename(&part, dir.join("result.json"))?));
    i32::from(written.is_err() || reply.error.is_some())
}

// ---- the caller's side ----

/// Give up on a helper that has written nothing for this long.
const QUIET: Duration = Duration::from_secs(45);
const LAUNCH_WAIT: Duration = Duration::from_secs(15);
/// One run of the helper pulls at most this much.
const BATCH_BYTES: u64 = 512 << 20;
const BATCH_FILES: usize = 50;
const LAUNCH: &str = "$ErrorActionPreference='Stop'; $p=Get-AppxPackage AppleInc.iTunes; if(!$p){exit 2}; \
    Invoke-CommandInDesktopPackage -PackageFamilyName $p.PackageFamilyName -AppId iTunes -Command $env:ZV_EXE \
    -Args ('--iphone-hidden \"' + $env:ZV_DIR + '\" \"' + $p.InstallLocation + '\"')";
const ID_PREFIX: &str = "afc:";

/// Files pulled and waiting to be read, in `dir` as `<index>.bin`.
struct Batch {
    dir: PathBuf,
    paths: Vec<String>,
    failed: Vec<usize>,
}

#[derive(Default)]
struct State {
    /// What is about to be read, in order.
    wanted: Vec<Wanted>,
    batch: Option<Batch>,
    runs: u32,
    /// A whole pull failed: the rest would only time out one by one.
    broken: bool,
}

/// The hidden photos of one iPhone.
pub struct Hidden {
    pnp_id: String,
    base: PathBuf,
    state: RefCell<State>,
    problem: RefCell<Option<String>>,
    unavailable: Cell<bool>,
    missing: Cell<u64>,
}

impl Hidden {
    pub fn new(pnp_id: &str, data_dir: &Path) -> Hidden {
        let base = data_dir.join("hidden-tmp");
        // the helper starts elsewhere
        let base = std::path::absolute(&base).unwrap_or(base);
        // left by a crash: private copies
        let _ = std::fs::remove_dir_all(&base);
        Hidden { pnp_id: pnp_id.to_string(), base, state: Default::default(), problem: Default::default(), unavailable: Cell::new(false), missing: Cell::new(0) }
    }

    /// What went wrong, if anything did.
    pub fn problem(&self) -> Option<String> {
        self.problem.borrow().clone()
    }

    /// There is no way to ask here (no iTunes, or its service isn't running):
    /// worth a log line, not a message.
    pub fn unavailable(&self) -> bool {
        self.unavailable.get()
    }

    /// Hidden items of the last listing that have no file on the phone.
    pub fn missing(&self) -> u64 {
        self.missing.get()
    }

    /// Run the helper once; returns its folder and answer.
    fn run(&self, op: &str, files: Vec<Wanted>) -> anyhow::Result<(PathBuf, Reply)> {
        let Some(udid) = apple::udid_starting_service(&self.pnp_id) else {
            self.unavailable.set(true);
            bail!("Apple's device service isn't running");
        };
        let n = {
            let mut s = self.state.borrow_mut();
            s.runs += 1;
            s.runs
        };
        let dir = self.base.join(n.to_string());
        let r = self.ask(&dir, &Request { udid, op: op.to_string(), files });
        // without `go` a helper still there ends
        let _ = std::fs::remove_file(dir.join("go"));
        match r {
            Ok(reply) => Ok((dir, reply)),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(e)
            }
        }
    }

    fn ask(&self, dir: &Path, request: &Request) -> anyhow::Result<Reply> {
        std::fs::create_dir_all(dir)?;
        std::fs::write(dir.join("request.json"), serde_json::to_vec(request)?)?;
        std::fs::write(dir.join("go"), [])?;
        let exe = std::env::current_exe()?;
        match apple::powershell(LAUNCH, &[("ZV_EXE", exe.as_os_str()), ("ZV_DIR", dir.as_os_str())], LAUNCH_WAIT) {
            Some(0) => {}
            Some(2) => {
                self.unavailable.set(true);
                bail!("iTunes isn't installed");
            }
            _ => bail!("couldn't start the helper"),
        }
        // the launch gives no handle: wait for the answer while files grow
        let result = dir.join("result.json");
        let (mut size, mut since) = (0, Instant::now());
        while !result.exists() {
            std::thread::sleep(Duration::from_millis(100));
            // (asked file by file: a listing's sizes lag for files being written)
            let now: u64 = std::fs::read_dir(dir)?.flatten().filter_map(|e| std::fs::metadata(e.path()).ok()).map(|m| m.len()).sum();
            if now != size {
                (size, since) = (now, Instant::now());
            } else if since.elapsed() > QUIET {
                let _ = std::fs::remove_file(dir.join("go"));
                std::thread::sleep(Duration::from_millis(1500));
                bail!("the helper didn't answer");
            }
        }
        let reply: Reply = serde_json::from_slice(&std::fs::read(&result)?)?;
        if let Some(e) = &reply.error {
            bail!("{e}");
        }
        Ok(reply)
    }

    /// The hidden photos and videos; empty (see `problem`) when they can't be asked for.
    pub fn list(&self) -> Vec<PhoneObj> {
        let (dir, reply) = match self.run("list", Vec::new()) {
            Ok(r) => r,
            Err(e) => {
                *self.problem.borrow_mut() = Some(format!("{e:#}"));
                return Vec::new();
            }
        };
        let _ = std::fs::remove_dir_all(dir);
        self.missing.set(reply.missing);
        reply
            .items
            .into_iter()
            .map(|i| PhoneObj {
                key: format!("{}|{}", i.name, i.size),
                folder: format!("{}{}", plan::HIDDEN_FOLDER, i.group),
                name: i.name,
                size: i.size,
                date: i.date,
                id: format!("{ID_PREFIX}{}", i.path),
            })
            .collect()
    }

    fn prepare(&self, objs: &[&PhoneObj]) {
        self.state.borrow_mut().wanted =
            objs.iter().filter_map(|o| Some(Wanted { path: o.id.strip_prefix(ID_PREFIX)?.to_string(), size: o.size })).collect();
    }

    fn drop_batch(&self) {
        if let Some(b) = self.state.borrow_mut().batch.take() {
            let _ = std::fs::remove_dir_all(b.dir);
        }
    }

    /// This file and the wanted ones after it, up to a batch's limits.
    fn pull(&self, path: &str, size: u64) -> anyhow::Result<()> {
        self.drop_batch();
        let mut files = vec![Wanted { path: path.to_string(), size }];
        {
            let s = self.state.borrow();
            if s.broken {
                bail!("couldn't be read from the phone");
            }
            let mut bytes = size;
            let after = s.wanted.iter().position(|w| w.path == path).map_or(s.wanted.len(), |i| i + 1);
            for w in &s.wanted[after..] {
                bytes = bytes.saturating_add(w.size);
                if files.len() >= BATCH_FILES || bytes > BATCH_BYTES {
                    break;
                }
                files.push(w.clone());
            }
        }
        let paths = files.iter().map(|w| w.path.clone()).collect();
        match self.run("pull", files) {
            Ok((dir, reply)) => {
                self.state.borrow_mut().batch = Some(Batch { dir, paths, failed: reply.failed });
                Ok(())
            }
            Err(e) => {
                self.state.borrow_mut().broken = true;
                *self.problem.borrow_mut() = Some(format!("{e:#}"));
                Err(e)
            }
        }
    }

    fn read(&self, obj: &PhoneObj, out: &mut dyn Write) -> anyhow::Result<u64> {
        let path = obj.id.strip_prefix(ID_PREFIX).context("not a hidden item")?;
        // (index in the batch, its file, failed, last)
        let find = || {
            let s = self.state.borrow();
            let b = s.batch.as_ref()?;
            let i = b.paths.iter().position(|p| p == path)?;
            let (file, failed) = (b.dir.join(format!("{i}.bin")), b.failed.contains(&i));
            (failed || file.exists()).then_some((file, failed, i + 1 == b.paths.len()))
        };
        let (file, failed, last) = match find() {
            Some(f) => f,
            None => {
                self.pull(path, obj.size)?;
                find().context("couldn't be read from the phone")?
            }
        };
        let r = if failed {
            Err(anyhow!("couldn't be read from the phone"))
        } else {
            std::fs::File::open(&file).and_then(|mut f| std::io::copy(&mut f, out)).map_err(Into::into)
        };
        let _ = std::fs::remove_file(&file);
        if last {
            self.drop_batch();
        }
        r
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// A phone, plus its hidden photos when it has a way to them (an iPhone).
pub struct WithHidden<S: PhoneSource> {
    pub inner: S,
    pub hidden: Option<Hidden>,
}

impl<S: PhoneSource> PhoneSource for WithHidden<S> {
    fn info(&self) -> DeviceInfo {
        self.inner.info()
    }

    fn list(&self) -> anyhow::Result<Vec<PhoneObj>> {
        let mut out = self.inner.list()?;
        // nothing listed: the phone is locked
        if let Some(h) = self.hidden.as_ref().filter(|_| !out.is_empty()) {
            out.extend(h.list());
        }
        Ok(out)
    }

    fn read(&self, obj: &PhoneObj, out: &mut dyn Write) -> anyhow::Result<u64> {
        match &self.hidden {
            Some(h) if obj.id.starts_with(ID_PREFIX) => h.read(obj, out),
            _ => self.inner.read(obj, out),
        }
    }

    fn prepare(&self, objs: &[&PhoneObj]) {
        self.inner.prepare(objs);
        if let Some(h) = &self.hidden {
            h.prepare(objs);
        }
    }
}

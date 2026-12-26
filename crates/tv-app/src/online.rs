//! Updates from the public releases. A signed list of files is fetched, and
//! what differs is downloaded and staged in `update\` for update.rs to swap
//! in. In that order: the signature, the list, each file's size and hash.

use crate::update::{self, Entry, Lock};
use anyhow::{bail, ensure, Context, Result};
use std::ffi::c_void;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::Networking::WinHttp::*;
use windows_sys::Win32::Security::Cryptography::{BCryptDestroyKey, BCryptImportKeyPair, BCryptVerifySignature, BCRYPT_ECCPUBLIC_BLOB, BCRYPT_ECDSA_P256_ALG_HANDLE, BCRYPT_ECDSA_PUBLIC_P256_MAGIC, BCRYPT_KEY_HANDLE};

/// The owner's release key, x then y. All zeros: never check.
pub(crate) const PUBLIC_KEY: [u8; 64] = [
    0x3e, 0x3d, 0xf4, 0xd4, 0x8a, 0xa5, 0xf8, 0x82,
    0xb5, 0x42, 0x63, 0xa9, 0x63, 0xf0, 0xc9, 0x5f,
    0x04, 0x58, 0x79, 0x03, 0x96, 0x91, 0x1f, 0x15,
    0x87, 0x9e, 0xc9, 0x7a, 0xbf, 0x49, 0x4e, 0xcf,
    0x54, 0x4f, 0x7c, 0x75, 0xf3, 0xde, 0x74, 0xbb,
    0x53, 0x2b, 0xb9, 0xc6, 0x65, 0xf6, 0x8b, 0x65,
    0xbc, 0xaf, 0xe7, 0x52, 0x29, 0xc6, 0xab, 0xc3,
    0x10, 0x8d, 0x66, 0xb0, 0x06, 0xeb, 0x7f, 0xd9,
];

const RELEASES: &str = "https://github.com/bilalazeem1047/ZimaView/releases";
/// Longest update.txt or update.sig taken.
const TEXT_MAX: u64 = 64 * 1024;
/// Longest one download may take.
const GET_MAX: Duration = Duration::from_secs(30 * 60);
/// Held for a whole check: the agent and a window share the `.part` names.
const CHECK_MUTEX: &str = "Local\\ZimaView.Check";
/// Longest wait for the other process's check.
const CHECK_WAIT: Duration = Duration::from_secs(35 * 60);

/// A published release, from its update.txt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Release {
    pub version: String,
    pub build: u64,
    pub files: Vec<Entry>,
}

/// When this exe was built. A developer build counts as newer than anything.
fn own_build() -> u64 {
    option_env!("ZIMAVIEW_BUILD").and_then(|s| s.parse().ok()).unwrap_or(u64::MAX)
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// update.txt: three header lines, then the manifest. LF only.
pub(crate) fn parse(text: &str) -> Option<Release> {
    if !text.is_ascii() || text.contains('\r') {
        return None;
    }
    let rest = text.strip_prefix("zimaview 1\n")?;
    let (line, rest) = rest.split_once('\n')?;
    let version = line.strip_prefix("version ")?;
    // (it goes into the download address)
    if version.is_empty() || version.len() > 20 || !version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let (line, rest) = rest.split_once('\n')?;
    let build = line.strip_prefix("build ").filter(|b| digits(b))?.parse().ok()?;
    Some(Release { version: version.into(), build, files: update::parse(rest)? })
}

/// update.sig: r then s as 128 hex characters, one line end allowed.
fn signature(sig: &str) -> Option<[u8; 64]> {
    let sig = sig.strip_suffix("\r\n").or_else(|| sig.strip_suffix('\n')).unwrap_or(sig);
    if sig.len() != 128 || !sig.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 64];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&sig[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Is `sig` the key's signature over exactly these bytes? (ECDSA P-256, SHA-256.)
pub(crate) fn verify(text: &[u8], sig: &str, key: &[u8; 64]) -> bool {
    let (Some(sig), Some(hash)) = (signature(sig), update::digest(text)) else { return false };
    let mut blob = Vec::with_capacity(72);
    blob.extend_from_slice(&BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes());
    blob.extend_from_slice(&32u32.to_le_bytes());
    blob.extend_from_slice(key);
    let mut handle: BCRYPT_KEY_HANDLE = null_mut();
    let imported = unsafe { BCryptImportKeyPair(BCRYPT_ECDSA_P256_ALG_HANDLE, null_mut(), BCRYPT_ECCPUBLIC_BLOB, &mut handle, blob.as_ptr(), blob.len() as u32, 0) };
    if imported < 0 {
        return false;
    }
    let status = unsafe { BCryptVerifySignature(handle, null(), hash.as_ptr(), hash.len() as u32, sig.as_ptr(), sig.len() as u32, 0) };
    unsafe { BCryptDestroyKey(handle) };
    status == 0
}

/// Newer than this exe, and than whatever was rolled back from (`hold`).
pub(crate) fn newer(release_build: u64, own_build: u64, hold: u64) -> bool {
    release_build > own_build && release_build > hold
}

/// The number in a file of `update\`.
fn number(p: &Path) -> io::Result<u64> {
    let text = std::fs::read_to_string(p)?;
    text.trim_start_matches('\u{feff}').trim().parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not a number"))
}

/// `update\hold`, written by a rollback (0 without one).
fn hold(update: &Path) -> Result<u64> {
    match number(&update.join("hold")) {
        Ok(n) => Ok(n),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e).context("update\\hold"),
    }
}

/// May this build be staged over what is in `update\`? Not during a swap, nor
/// over a local build (no `build` beside `ready`) or a download as new.
fn may_stage(update: &Path, build: u64) -> bool {
    let absent = |name: &str| matches!(update.join(name).try_exists(), Ok(false));
    absent("swapping") && (absent("ready") || number(&update.join("build")).is_ok_and(|n| n < build))
}

/// Where the releases are. Only a test copy may point elsewhere.
fn base() -> String {
    if update::scratch().is_some() {
        if let Ok(url) = std::env::var("ZIMAVIEW_UPDATE_URL") {
            if !url.is_empty() {
                return url.trim_end_matches('/').to_string();
            }
        }
    }
    RELEASES.to_string()
}

/// How a check ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    /// Nothing newer (or a developer build, which doesn't look).
    Current,
    /// A build waits in `update\`. `staged`: this check put it there.
    Ready { staged: bool },
}

/// Look for a newer release and stage it. `downloading` is called when the
/// downloads start. One check at a time: a later one waits for the first.
pub(crate) fn check(app: &Path, downloading: &dyn Fn()) -> Result<Check> {
    let _one = Lock::named(CHECK_MUTEX, CHECK_WAIT.as_millis() as u32).context("another check is still running")?;
    match look(app, downloading) {
        Ok(true) => Ok(Check::Ready { staged: true }),
        Ok(false) if update::ready(app) => Ok(Check::Ready { staged: false }),
        Ok(false) => Ok(Check::Current),
        // (what already waits is still good)
        Err(e) if update::ready(app) => {
            update::log(app, &format!("check: {e:#}"));
            Ok(Check::Ready { staged: false })
        }
        Err(e) => Err(e),
    }
}

/// Fetch the newest release's list and stage it. True: something was staged.
fn look(app: &Path, downloading: &dyn Fn()) -> Result<bool> {
    let own = own_build();
    if PUBLIC_KEY == [0; 64] || own == u64::MAX {
        return Ok(false);
    }
    let base = base();
    let text = get_text(&format!("{base}/latest/download/update.txt"))?;
    let sig = get_text(&format!("{base}/latest/download/update.sig"))?;
    let sig = std::str::from_utf8(&sig).context("update.sig")?;
    ensure!(verify(&text, sig, &PUBLIC_KEY), "update.txt: the signature doesn't match");
    let release = std::str::from_utf8(&text).ok().and_then(parse).context("update.txt: not understood")?;
    stage(app, &base, &release, own, downloading)
}

/// Files removed when dropped (those renamed away by then are not there).
struct Parts(Vec<PathBuf>);

impl Drop for Parts {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn stage(app: &Path, base: &str, release: &Release, own: u64, downloading: &dyn Fn()) -> Result<bool> {
    let update = app.join("update");
    let wanted = || -> Result<bool> { Ok(newer(release.build, own, hold(&update)?) && may_stage(&update, release.build)) };
    if !wanted()? {
        return Ok(false);
    }
    let files: Vec<&Entry> = release.files.iter().filter(|e| !update::matches(&app.join(&e.name), e)).collect();
    if files.is_empty() {
        return Ok(false);
    }
    std::fs::create_dir_all(&update)?;
    downloading();
    let mut parts = Parts(Vec::new());
    for e in &files {
        // (the name is a plain one: update::parse lets nothing else through)
        let part = update.join(format!("{}.part", e.name));
        parts.0.push(part.clone());
        let url = format!("{base}/download/v{}/{}", release.version, e.name);
        let mut file = std::fs::File::create(&part).with_context(|| e.name.clone())?;
        get(&url, e.size, &mut file).with_context(|| e.name.clone())?;
        drop(file);
        ensure!(update::matches(&part, e), "{}: wrong size or hash", e.name);
    }
    let _lock = Lock::take(60_000).context("another update is under way")?;
    // a local build or a rollback may have come meanwhile
    if !wanted()? {
        return Ok(false);
    }
    put(&update, release.build, &files)?;
    Ok(true)
}

/// Remove a file that may not be there.
fn remove(p: &Path) -> Result<()> {
    match std::fs::remove_file(p) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e).with_context(|| p.display().to_string()),
        _ => Ok(()),
    }
}

/// Stage the downloads as build.ps1 does: `ready` goes first and comes back
/// last. The mutex is held.
fn put(update: &Path, build: u64, files: &[&Entry]) -> Result<()> {
    remove(&update.join("ready"))?;
    for f in std::fs::read_dir(update)?.flatten() {
        if f.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("new")) {
            remove(&f.path())?;
        }
    }
    remove(&update.join("bad"))?;
    let new = |e: &Entry| update.join(format!("{}.new", e.name));
    let part = update.join("ready.part");
    let go = || -> Result<()> {
        let mut manifest = String::new();
        for e in files {
            std::fs::rename(update.join(format!("{}.part", e.name)), new(e))?;
            manifest.push_str(&format!("{} {} {}\n", e.hash, e.size, e.name));
        }
        std::fs::write(update.join("build"), build.to_string())?;
        std::fs::write(&part, manifest)?;
        std::fs::rename(&part, update.join("ready"))?;
        Ok(())
    };
    let result = go();
    if result.is_err() {
        drop(Parts(files.iter().map(|e| new(e)).chain([part.clone(), update.join("build")]).collect()));
    }
    result
}

/// (https, host, port, path) of an address. Plain http only to this machine.
fn split(url: &str) -> Option<(bool, &str, u16, &str)> {
    let (secure, rest) = match url.strip_prefix("https://") {
        Some(r) => (true, r),
        None => (false, url.strip_prefix("http://")?),
    };
    let slash = rest.find('/')?;
    let (server, path) = rest.split_at(slash);
    let (host, port) = match server.split_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (server, if secure { 443 } else { 80 }),
    };
    let plain_name = !host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    (plain_name && (secure || host == "127.0.0.1")).then_some((secure, host, port, path))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A WinHTTP handle, closed when dropped.
struct Net(*mut c_void);

impl Drop for Net {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn net(handle: *mut c_void) -> io::Result<Net> {
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(Net(handle))
}

fn done(ok: i32) -> io::Result<()> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// GET `url` into `out`; an answer other than 200, or longer than `max`, is an
/// error. Returns the length.
fn get(url: &str, max: u64, out: &mut dyn Write) -> Result<u64> {
    let (secure, host, port, path) = split(url).context("address not allowed")?;
    let started = Instant::now();
    // (dropped in reverse: the request first, the session last)
    let session = net(unsafe { WinHttpOpen(wide("ZimaView").as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0) })?;
    done(unsafe { WinHttpSetTimeouts(session.0, 20_000, 20_000, 30_000, 30_000) })?;
    let server = net(unsafe { WinHttpConnect(session.0, wide(host).as_ptr(), port, 0) })?;
    let flags = if secure { WINHTTP_FLAG_SECURE } else { 0 };
    let request = net(unsafe { WinHttpOpenRequest(server.0, wide("GET").as_ptr(), wide(path).as_ptr(), null(), null(), null(), flags) })?;
    // never from https to http; a test's http address may not redirect at all
    let policy: u32 = if secure { WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP } else { WINHTTP_OPTION_REDIRECT_POLICY_NEVER };
    done(unsafe { WinHttpSetOption(request.0, WINHTTP_OPTION_REDIRECT_POLICY, (&policy as *const u32).cast(), 4) })?;
    done(unsafe { WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) })?;
    done(unsafe { WinHttpReceiveResponse(request.0, null_mut()) })?;
    let (mut status, mut len) = (0u32, 4u32);
    done(unsafe { WinHttpQueryHeaders(request.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, null(), (&mut status as *mut u32).cast(), &mut len, null_mut()) })?;
    ensure!(status == 200, "the server answered {status}");
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let mut got = 0u32;
        done(unsafe { WinHttpReadData(request.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut got) })?;
        if got == 0 {
            return Ok(total);
        }
        total += u64::from(got);
        ensure!(total <= max, "longer than expected");
        if started.elapsed() > GET_MAX {
            bail!("took too long");
        }
        out.write_all(&buf[..got as usize])?;
    }
}

fn get_text(url: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    get(url, TEXT_MAX, &mut out).with_context(|| url.rsplit('/').next().unwrap_or(url).to_string())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    /// A throwaway key's signature over `MESSAGE`.
    const KEY: &str = "c9f06befba3bfd50f25a27be038bc10383dfb0d38a03f08d78c945b3d9cbe2b9869a1b508bccf18935630987ce0b2d3f655cde6ce1151f35b6732f05e286391e";
    const SIG: &str = "950c27f7c7e16903aec1da0fb1696a2954bab37b2766e8845df87ea68d45ff32f30f8120035caa662a21eba665c5d5117f91e71fd637a150d64f3b2a8964216b";
    const MESSAGE: &str = "zimaview 1\nversion 1.0.0\nbuild 1766760000\nba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad 3 ZimaView.exe\n";

    #[test]
    fn releases_parse() {
        let r = parse(MESSAGE).unwrap();
        assert_eq!((r.version.as_str(), r.build), ("1.0.0", 1766760000));
        assert_eq!(r.files, [Entry { hash: HASH.into(), size: 3, name: "ZimaView.exe".into() }]);
        let file = format!("{HASH} 3 ZimaView.exe\n");
        for bad in [
            String::new(),
            file.clone(),
            format!("zimaview 2\nversion 1.0.0\nbuild 5\n{file}"),
            format!("zimaview 1\nversion 1.0.0-rc\nbuild 5\n{file}"),
            format!("zimaview 1\nversion \nbuild 5\n{file}"),
            format!("zimaview 1\nversion {}\nbuild 5\n{file}", "1".repeat(21)),
            format!("zimaview 1\nversion 1.0.0\nbuild +5\n{file}"),
            format!("zimaview 1\nbuild 5\nversion 1.0.0\n{file}"),
            "zimaview 1\nversion 1.0.0\nbuild 5\n".to_string(),
            format!("zimaview 1\nversion 1.0.0\nbuild 5\n{HASH} 3 ..\\x.exe\n"),
            MESSAGE.replace('\n', "\r\n"),
        ] {
            assert_eq!(parse(&bad), None, "{bad}");
        }
    }

    #[test]
    fn signatures_are_checked() {
        let mut key = [0u8; 64];
        for (i, b) in key.iter_mut().enumerate() {
            *b = u8::from_str_radix(&KEY[i * 2..i * 2 + 2], 16).unwrap();
        }
        assert!(verify(MESSAGE.as_bytes(), SIG, &key));
        assert!(verify(MESSAGE.as_bytes(), &format!("{SIG}\n"), &key));
        assert!(!verify(MESSAGE.as_bytes(), &format!("{SIG}\n\n"), &key));
        assert!(!verify(MESSAGE.as_bytes(), &SIG[2..], &key));
        let mut message = MESSAGE.as_bytes().to_vec();
        message[20] ^= 1;
        assert!(!verify(&message, SIG, &key));
        let flipped = format!("8{}", &SIG[1..]);
        assert!(!verify(MESSAGE.as_bytes(), &flipped, &key));
        let mut wrong = key;
        wrong[5] ^= 1;
        assert!(!verify(MESSAGE.as_bytes(), SIG, &wrong));
    }

    #[test]
    fn only_newer_releases() {
        assert!(newer(11, 10, 0));
        assert!(!newer(10, 10, 0));
        assert!(!newer(9, 10, 0));
        assert!(!newer(11, 10, 11));
        assert!(newer(12, 10, 11));
        assert!(!newer(12, u64::MAX, 0));
    }

    #[test]
    fn a_local_build_is_not_replaced() {
        let update = std::env::temp_dir().join(format!("tv-online-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&update);
        std::fs::create_dir_all(&update).unwrap();
        assert!(may_stage(&update, 10));
        std::fs::write(update.join("ready"), "x").unwrap();
        assert!(!may_stage(&update, 10));
        std::fs::write(update.join("build"), "9").unwrap();
        assert!(may_stage(&update, 10));
        assert!(!may_stage(&update, 9));
        std::fs::write(update.join("swapping"), "").unwrap();
        assert!(!may_stage(&update, 10));
        let _ = std::fs::remove_dir_all(&update);
    }

    #[test]
    fn plain_http_is_for_this_machine_only() {
        assert_eq!(split("https://github.com/a/b"), Some((true, "github.com", 443, "/a/b")));
        assert_eq!(split("http://127.0.0.1:8000/x"), Some((false, "127.0.0.1", 8000, "/x")));
        for bad in ["http://github.com/a", "http://127.0.0.1.example/a", "http://127.0.0.1@example.com/a", "ftp://127.0.0.1/a", "https://github.com"] {
            assert_eq!(split(bad), None, "{bad}");
        }
    }
}

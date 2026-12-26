//! Ctrl+C: files onto the clipboard, the way Explorer copies them
//! (CF_HDROP, so they paste as files in Explorer, chat apps, mail), plus the
//! picture itself (CF_DIB) for a single still, so it pastes into editors too.

use std::path::PathBuf;

/// The CF_HDROP block: DROPFILES { pFiles = 20, pt, fNC, fWide = 1 }, then each
/// path NUL ended and one more NUL after the last.
#[cfg(windows)]
fn drop_files(paths: &[PathBuf]) -> std::io::Result<Vec<u8>> {
    use std::os::windows::ffi::OsStrExt;
    let mut drop = Vec::new();
    for v in [20u32, 0, 0, 0, 1] {
        drop.extend_from_slice(&v.to_le_bytes());
    }
    for p in paths {
        for u in std::path::absolute(p)?.as_os_str().encode_wide().chain([0]) {
            drop.extend_from_slice(&u.to_le_bytes());
        }
    }
    drop.extend_from_slice(&[0, 0]);
    Ok(drop)
}

/// Copies `paths` (and `pixels`, RGBA, if given). Runs on any thread.
#[cfg(windows)]
pub fn copy(paths: &[PathBuf], pixels: Option<&image::RgbaImage>) -> anyhow::Result<()> {
    use windows_sys::Win32::Foundation::{GlobalFree, HANDLE};
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData};
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    const CF_DIB: u32 = 8;
    const CF_HDROP: u32 = 15;

    // a movable global block holding `bytes`; the clipboard owns it once set
    let global = |bytes: &[u8]| -> anyhow::Result<HANDLE> {
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
            anyhow::ensure!(!h.is_null(), "out of memory");
            let p = GlobalLock(h) as *mut u8;
            if p.is_null() {
                GlobalFree(h);
                anyhow::bail!("GlobalLock failed");
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
            GlobalUnlock(h);
            Ok(h)
        }
    };

    let drop = drop_files(paths)?;
    // "copy, not move" for Explorer's paste
    let effect = 1u32.to_le_bytes();
    // bottom-up 32-bit BGRA DIB
    let dib = pixels.map(|img| {
        let (w, h) = img.dimensions();
        let mut d = Vec::with_capacity(40 + (w * h * 4) as usize);
        for v in [40u32, w] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d.extend_from_slice(&(h as i32).to_le_bytes());
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&32u16.to_le_bytes());
        for v in [0u32, w * h * 4, 0, 0, 0, 0] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        for row in img.as_raw().chunks_exact(w as usize * 4).rev() {
            for px in row.chunks_exact(4) {
                d.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        }
        d
    });

    // another app may hold the clipboard for a moment
    let mut opened = false;
    for _ in 0..10 {
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            opened = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    anyhow::ensure!(opened, "the clipboard is busy");
    let r = (|| -> anyhow::Result<()> {
        unsafe {
            EmptyClipboard();
            let h = global(&drop)?;
            if SetClipboardData(CF_HDROP, h).is_null() {
                GlobalFree(h);
                anyhow::bail!("couldn't put the file on the clipboard");
            }
            let name: Vec<u16> = "Preferred DropEffect".encode_utf16().chain([0]).collect();
            let fmt = RegisterClipboardFormatW(name.as_ptr());
            if fmt != 0 {
                let h = global(&effect)?;
                if SetClipboardData(fmt, h).is_null() {
                    GlobalFree(h);
                }
            }
            if let Some(d) = &dib {
                let h = global(d)?;
                if SetClipboardData(CF_DIB, h).is_null() {
                    GlobalFree(h);
                }
            }
        }
        Ok(())
    })();
    unsafe { CloseClipboard() };
    r
}

#[cfg(not(windows))]
pub fn copy(_paths: &[PathBuf], _pixels: Option<&image::RgbaImage>) -> anyhow::Result<()> {
    anyhow::bail!("copying isn't supported here")
}

/// Plain text to the clipboard (text fields: this build has no clipboard of egui's own).
#[cfg(windows)]
pub fn set_text(text: &str) -> bool {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    const CF_UNICODETEXT: u32 = 13;
    let w: Vec<u16> = text.encode_utf16().chain([0]).collect();
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return false;
        }
        EmptyClipboard();
        let h = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
        let mut ok = false;
        if !h.is_null() {
            let p = GlobalLock(h) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                GlobalUnlock(h);
                ok = !SetClipboardData(CF_UNICODETEXT, h).is_null();
            }
            if !ok {
                GlobalFree(h);
            }
        }
        CloseClipboard();
        ok
    }
}

/// Plain text from the clipboard.
#[cfg(windows)]
pub fn get_text() -> Option<String> {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let h = GetClipboardData(CF_UNICODETEXT);
        let mut out = None;
        if !h.is_null() {
            let p = GlobalLock(h) as *const u16;
            if !p.is_null() {
                let mut n = 0;
                while *p.add(n) != 0 && n < 1 << 20 {
                    n += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)));
                GlobalUnlock(h);
            }
        }
        CloseClipboard();
        out
    }
}

#[cfg(not(windows))]
pub fn set_text(_text: &str) -> bool {
    false
}

#[cfg(not(windows))]
pub fn get_text() -> Option<String> {
    None
}

//! Thumbnails for the whole library made ahead of time, so nothing has to
//! load while browsing. `ZimaView.exe --build-thumbs` does every missing
//! one; the app starts it in the background (`--background`: low CPU and
//! disk priority, two workers) at launch and after a rescan, so new photos
//! are covered too. Only one runs at a time.

use std::io::Write;

const LOCK: &str = "thumbs-warm.lock";

/// Set when the user deleted the cache: thumbnails are then only made as
/// they're scrolled to, never ahead of time.
pub const ON_DEMAND: &str = "thumbs-ondemand";

pub fn on_demand() -> bool {
    tv_core::db::default_dir().join(ON_DEMAND).exists()
}

pub fn run(background: bool) {
    if background && on_demand() {
        return;
    }
    #[cfg(windows)]
    if background {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetPriorityClass, PROCESS_MODE_BACKGROUND_BEGIN};
        unsafe { SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_BEGIN) };
    }
    let dir = tv_core::db::default_dir();
    // held open without sharing: a second copy can't open it and leaves
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0);
    }
    let Ok(_lock) = opts.open(dir.join(LOCK)) else {
        println!("already running");
        return;
    };
    // hidden folders' too: what isn't listed here is thrown away
    let items = match crate::gallery::load_any(&dir.join("library.db"), false, false) {
        Ok(v) => v,
        Err(e) => {
            println!("no library: {e}");
            return;
        }
    };
    let keys = items.iter().map(|m| m.thumb.clone()).collect();
    let provider = Some(crate::loader::video_thumb_provider());
    let threads = if background { 2 } else { 4 };
    let t = std::time::Instant::now();
    let progress = |done: usize, total: usize| {
        if done == 0 || done.is_multiple_of(200) || done == total {
            println!("{done}/{total} {:.0}s", t.elapsed().as_secs_f32());
            let _ = std::io::stdout().flush();
        }
    };
    // a delete in the app stops a background build
    let stop = || background && dir.join(ON_DEMAND).exists();
    match tv_thumbs::warm(&dir, keys, provider, threads, &progress, &stop, &|_| {}) {
        Ok((made, failed)) => println!("done: {made} made, {failed} failed, {:.0}s", t.elapsed().as_secs_f32()),
        Err(e) => println!("error: {e:#}"),
    }
}

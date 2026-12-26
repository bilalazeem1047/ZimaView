#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
mod agent;
mod anim;
mod app;
mod clip;
mod info;
mod gallery;
mod grid;
mod sheet;
mod tune;
mod loader;
mod ops;
mod register;
mod accent;
mod share;
mod snaps;
mod shortcuts;
mod heic_out;
mod warm;
mod library;
mod popmenu;
mod facts;
mod hires;
mod writer;
mod theme;
mod confirm;
mod tip;
mod touch;
#[cfg(windows)]
mod online;
#[cfg(windows)]
mod update;
mod window;

use eframe::egui;
use std::path::PathBuf;

/// When the process started (for data\startup.log).
pub static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // build.ps1 asks a new build whether it starts at all
    if args.first().is_some_and(|a| a == "--check") {
        return Ok(());
    }
    STARTED.get_or_init(std::time::Instant::now);
    // a build waiting goes in before a plain start or the agent's (a file
    // being opened does none of this)
    #[cfg(windows)]
    if (args.is_empty() || args.iter().eq(["--agent"])) && update::app_dir().is_some_and(|d| update::ready(&d)) {
        match update::apply(update::Mode::Start) {
            update::Outcome::Done { .. } => {
                let _ = agent::sys::start_detached(&args);
                return Ok(());
            }
            update::Outcome::Taken => {
                update::wait_free(std::time::Duration::from_secs(20));
                let _ = agent::sys::start_detached(&args);
                return Ok(());
            }
            _ => {}
        }
    }
    match args.first().map(String::as_str) {
        Some("--register") => {
            if register::register().is_ok() {
                register::open_default_apps_settings();
            }
            return Ok(());
        }
        Some(a) if a.starts_with("--frame-server") => {
            tv_video::run_frame_server(a.ends_with("=fast"));
            return Ok(());
        }
        Some("--scan-server") => {
            tv_ai::server::run_scan_server();
            // the graphics driver's unload code can hang
            #[cfg(windows)]
            unsafe {
                use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
                TerminateProcess(GetCurrentProcess(), 0);
            }
            return Ok(());
        }
        // reads the iPhone's hidden photos from inside the iTunes package: no window
        #[cfg(windows)]
        Some("--iphone-hidden") => {
            let (Some(dir), Some(itunes)) = (args.get(1), args.get(2)) else { std::process::exit(1) };
            std::process::exit(tv_backup::hidden::helper_main(dir.as_ref(), itunes.as_ref()));
        }
        #[cfg(windows)]
        Some("--agent") => {
            agent::run();
            return Ok(());
        }
        #[cfg(windows)]
        Some("--apply-update") => {
            // the agent reads the exit code; whatever was closed comes back
            let restart = |was_open: bool| {
                let args: &[&str] = if was_open { &[] } else { &["--agent"] };
                let _ = agent::sys::start_detached(args);
            };
            let code = match update::apply(update::Mode::Tray) {
                update::Outcome::Done { was_open } => {
                    restart(was_open);
                    0
                }
                update::Outcome::Failed { was_open } => {
                    restart(was_open);
                    1
                }
                update::Outcome::Busy => 2,
                update::Outcome::Bad => 3,
                update::Outcome::Taken => 4,
            };
            std::process::exit(code);
        }
        // the installer's: the agent and windows of this folder leave
        #[cfg(windows)]
        Some("--quit") => {
            let gone = update::quit(std::time::Duration::from_secs(20));
            std::process::exit(if gone { 0 } else { 1 });
        }
        #[cfg(windows)]
        Some("--agent-uri") => {
            if let Some(u) = args.get(1) {
                agent::sys::relay(u);
            }
            return Ok(());
        }
        Some("--build-thumbs") => {
            warm::run(args.get(1).is_some_and(|a| a == "--background"));
            return Ok(());
        }
        Some("--unregister") => {
            let _ = register::unregister();
            #[cfg(windows)]
            {
                agent::sys::unregister_run();
                agent::sys::unregister_identity();
            }
            return Ok(());
        }
        _ => {}
    }
    let open = args.iter().find(|a| !a.starts_with("--")).map(PathBuf::from);
    // the window's thread (drawing, scrolling, animations) comes before the
    // background work (thumbnails, search index, faces), so that work can't
    // make frames late while it keeps every core busy
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
    // an update must not take this process for a helper while it starts
    #[cfg(windows)]
    update::mark_window();
    // keep Explorer's file icons current (only if the user registered the app)
    std::thread::spawn(register::refresh_icons);
    // the tray agent isn't running (quit from the tray, or not started at
    // login yet): start it
    #[cfg(windows)]
    std::thread::spawn(|| {
        if agent::sys::agent_window().is_none() {
            agent::sys::start_agent();
        }
    });
    // copies an update set aside (still running then): gone once they can be
    std::thread::spawn(|| {
        let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.to_path_buf())) else { return };
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().to_lowercase();
            if (n.starts_with("zimaview.old") || n.starts_with("myphotos.old")) && n.ends_with(".exe") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    });

    // where and how big it was last time
    let place = window::load(&tv_core::db::default_dir());
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(register::APP_NAME)
        .with_inner_size(place.map_or(egui::Vec2::new(1280.0, 820.0), |p| p.size))
        .with_min_inner_size([480.0, 320.0])
        .with_decorations(false)
        .with_icon(app_icon());
    if let Some(p) = place {
        viewport = viewport.with_position(p.pos).with_maximized(p.maximized);
    }
    log_panics();
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    let run = std::panic::AssertUnwindSafe(move || eframe::run_native(register::APP_NAME, options, Box::new(move |cc| Ok(Box::new(app::App::new(cc, open))))));
    let end = match std::panic::catch_unwind(run) {
        Ok(end) => end,
        // unwinding on out of main runs the same unload code as below, which
        // can deadlock and leave a frozen window
        Err(_panic) => {
            #[cfg(windows)]
            unsafe {
                use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
                TerminateProcess(GetCurrentProcess(), 101);
            }
            std::panic::resume_unwind(_panic)
        }
    };
    // everything is saved and the window is gone. The normal way out runs the
    // unload code of libmpv and the graphics driver, which can hang after a
    // video and leave this process behind (an update then waits for it)
    #[cfg(windows)]
    if end.is_ok() {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        unsafe { TerminateProcess(GetCurrentProcess(), 0) };
    }
    end
}

/// Every panic also goes to crash.log (the window has no console). Only logs:
/// worker panics are caught elsewhere on purpose.
fn log_panics() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        let dir = tv_core::db::default_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("crash.log")) {
            let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            let thread = std::thread::current();
            let trace = std::backtrace::Backtrace::force_capture();
            let _ = writeln!(f, "{time} [{}] {info}\n{trace}", thread.name().unwrap_or("unnamed"));
        }
        before(info);
    }));
}

/// The app icon (Fluent "Screenshot", a viewfinder) for the window and taskbar.
fn app_icon() -> egui::IconData {
    image::load_from_memory(include_bytes!("../assets/zimaview.png"))
        .map(|i| {
            let i = i.into_rgba8();
            egui::IconData { width: i.width(), height: i.height(), rgba: i.into_raw() }
        })
        .unwrap_or_default()
}

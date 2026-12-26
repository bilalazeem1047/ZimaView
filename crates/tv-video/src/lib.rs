//! Video playback for ZimaView.
//!
//! libmpv (loaded at runtime from `libmpv-2.dll`) decodes everything ffmpeg
//! can, HEVC included, without Microsoft's paid extensions. Frames are
//! rendered by mpv straight into eframe's OpenGL context through an egui
//! paint callback, so video composites with the rest of the UI.
//!
//! ```ignore
//! // once (needs the glow renderer):
//! let mut player = tv_video::VideoPlayer::new(&cc.egui_ctx)?;
//! let mut controls = tv_video::Controls::default();
//! player.load(path, false);
//! // every frame while the video is on screen:
//! let out = tv_video::video_ui(ui, &mut player, &mut controls, rect);
//! top_bar_opacity = out.chrome_opacity;
//! ```

mod controls;
mod ffi;
mod player;
mod server;
mod still;
mod wic;

pub use server::{run_frame_server, RemoteGrabber};
pub use wic::{decode as decode_heif, is_heif};

pub use controls::{fmt_time, video_ui, Controls, ControlsOutput};
pub use player::{set_overlays, Overlay, PlaybackState, VideoPlayer};
pub use still::{decode_frame, FrameGrabber, RgbaFrame};

/// File extensions this crate should be used for.
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "3gp", "3g2", "mkv", "webm", "avi", "wmv", "mts", "m2ts", "ts", "mpg",
    "mpeg", "flv",
];

/// Loads libmpv now (on the calling thread), so the first player made on
/// the window's thread doesn't wait for the DLL to be read from disk.
/// False if it can't be loaded.
pub fn preload() -> bool {
    ffi::api().is_ok()
}

pub fn is_video_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTENSIONS.iter().any(|v| v.eq_ignore_ascii_case(e)))
}

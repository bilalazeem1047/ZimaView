//! `VideoPlayer`: one mpv instance whose frames are drawn into egui via a
//! glow paint callback (render to an offscreen FBO, then blit).

use crate::ffi::{self, Api};
use eframe::egui;
use eframe::egui_glow;
use eframe::glow::{self, HasContext};
use std::ffi::{c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Snapshot of what mpv reports. Updated by [`VideoPlayer::poll`]
/// (called automatically by [`VideoPlayer::paint`]).
#[derive(Clone, Debug, Default)]
pub struct PlaybackState {
    /// The file most recently passed to [`VideoPlayer::load`].
    pub path: Option<PathBuf>,
    /// True once mpv has opened the file (duration etc. known).
    pub loaded: bool,
    /// Seconds.
    pub position: f64,
    /// Seconds; 0 until known.
    pub duration: f64,
    pub paused: bool,
    /// Playback reached the end (the last frame stays on screen).
    pub eof: bool,
    /// A seek is in progress.
    pub seeking: bool,
    /// Display size in pixels after rotation, once the first frame is decoded.
    pub video_size: Option<[u32; 2]>,
    /// Frames per second the file says it has (0 until known).
    pub fps: f64,
    /// 0..=100
    pub volume: f64,
    pub muted: bool,
    /// Hardware decoder in use ("no" for software).
    pub hwdec: String,
    /// Set when the file could not be played.
    pub error: Option<String>,
}

const OBS_TIME: u64 = 1;
const OBS_DURATION: u64 = 2;
const OBS_PAUSE: u64 = 3;
const OBS_DW: u64 = 4;
const OBS_DH: u64 = 5;
const OBS_EOF: u64 = 6;
const OBS_VOLUME: u64 = 7;
const OBS_MUTE: u64 = 8;
const OBS_SEEKING: u64 = 9;
const OBS_ROTATE: u64 = 10;
const OBS_HWDEC: u64 = 11;
const OBS_FPS: u64 = 12;

/// A picture drawn over every frame of a video.
pub struct Overlay {
    pub size: [u32; 2],
    /// RGBA, colours multiplied by alpha, top row first.
    pub pixels: Vec<u8>,
}

/// How the app finds a video's overlay: whether it may have one (asked on
/// the UI thread, by its name), its picture (read on a thread of its own),
/// and where that sits (video size, overlay size -> x, y, w, h in parts of
/// the video).
#[derive(Clone, Copy)]
pub struct Overlays {
    may: fn(&Path) -> bool,
    load: fn(&Path) -> Option<Overlay>,
    place: fn((u32, u32), (u32, u32)) -> [f32; 4],
}

static OVERLAYS: std::sync::OnceLock<Overlays> = std::sync::OnceLock::new();

pub fn set_overlays(may: fn(&Path) -> bool, load: fn(&Path) -> Option<Overlay>, place: fn((u32, u32), (u32, u32)) -> [f32; 4]) {
    let _ = OVERLAYS.set(Overlays { may, load, place });
}

struct SendPtr<T>(*mut T);
unsafe impl<T> Send for SendPtr<T> {}

/// State touched from the paint callback (GL thread = UI thread).
struct Gl {
    api: &'static Api,
    mpv: SendPtr<ffi::Handle>,
    render: SendPtr<ffi::RenderCtx>,
    repaint: SendPtr<egui::Context>,
    gl: Option<Arc<glow::Context>>,
    fbo: Option<glow::Framebuffer>,
    tex: Option<glow::Texture>,
    tex_size: [i32; 2],
    rendered: [i32; 2],
    has_frame: bool,
    failed: Option<String>,
    /// File waiting for the render context (vo=libmpv needs it before loading).
    pending: Option<CString>,
    pending_paused: bool,
    /// Native video size, used to cap the render resolution.
    video_px: [i32; 2],
    /// Copy the displayed frame on the next paint (see `request_snapshot`).
    snap_req: bool,
    snap: Option<egui::ColorImage>,
    /// Render into the FBO only (the host draws its texture itself, see
    /// [`VideoPlayer::frame_texture`]), at this size in pixels.
    offscreen: Option<[i32; 2]>,
    /// The file's overlay is still being read: no frame shows until it is.
    over_wait: bool,
    over: Option<Overlay>,
    over_hidden: bool,
    /// How much of the overlay shows (fading to or from hidden).
    over_a: f32,
    /// Counts the files opened (an overlay read for an earlier one is dropped).
    file: u64,
    over_gl: Option<OverGl>,
    /// Draw the same frame again (the overlay came, went or was hidden).
    redraw: bool,
}

/// The overlay's program and texture.
struct OverGl {
    program: glow::Program,
    vao: glow::VertexArray,
    tex: glow::Texture,
    /// The `file` whose overlay the texture holds.
    of: u64,
}

impl Gl {
    /// The size frames are rendered at, at most: the video's own (or its
    /// overlay's, whose text is finer than an old video; hidden too, so
    /// hiding it changes nothing else).
    fn cap(&self) -> [i32; 2] {
        let [w, h] = self.video_px;
        match self.over.as_ref().filter(|_| w > 0 && h > 0) {
            Some(o) if o.size[0] as i32 > w => [o.size[0] as i32, (h as i64 * o.size[0] as i64 / w as i64) as i32],
            _ => [w, h],
        }
    }

    fn showing(&self) -> bool {
        self.has_frame && !self.over_wait
    }

    /// The overlay over the frame just rendered (`rw` x `rh`, in our FBO).
    unsafe fn draw_over(&mut self, gl: &glow::Context, fbo: glow::Framebuffer, rw: i32, rh: i32) -> Result<(), String> {
        let (Some(o), Some(how)) = (self.over.as_ref().filter(|_| self.over_a > 0.0), OVERLAYS.get()) else { return Ok(()) };
        unsafe {
            if self.over_gl.is_none() {
                self.over_gl = Some(OverGl::new(gl)?);
            }
            let g = self.over_gl.as_mut().unwrap();
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(g.tex));
            if g.of != self.file {
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    o.size[0] as i32,
                    o.size[1] as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&o.pixels)),
                );
                g.of = self.file;
            }
            let [x, y, w, h] = (how.place)((rw as u32, rh as u32), (o.size[0], o.size[1]));
            let mut view = [0i32; 4];
            gl.get_parameter_i32_slice(glow::VIEWPORT, &mut view);
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.viewport(0, 0, rw, rh);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::CULL_FACE);
            gl.disable(glow::DEPTH_TEST);
            gl.enable(glow::BLEND);
            gl.blend_equation(glow::FUNC_ADD);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.use_program(Some(g.program));
            gl.uniform_1_i32(gl.get_uniform_location(g.program, "tex").as_ref(), 0);
            gl.uniform_4_f32(gl.get_uniform_location(g.program, "at").as_ref(), x, y, w, h);
            gl.uniform_1_f32(gl.get_uniform_location(g.program, "k").as_ref(), self.over_a);
            gl.bind_vertex_array(Some(g.vao));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            gl.bind_vertex_array(None);
            gl.use_program(None);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.disable(glow::BLEND);
            gl.viewport(view[0], view[1], view[2], view[3]);
        }
        Ok(())
    }
}

impl OverGl {
    unsafe fn new(gl: &glow::Context) -> Result<OverGl, String> {
        let v = egui_glow::ShaderVersion::get(gl);
        if !v.is_new_shader_interface() {
            return Err("old OpenGL".into());
        }
        let head = format!("{}\n{}", v.version_declaration(), if v.is_embedded() { "precision mediump float;\n" } else { "" });
        // (the frame's rows are bottom-up, the overlay's top-down)
        let vs = "uniform vec4 at; out vec2 uv; void main() { uv = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1)); vec2 p = at.xy + uv * at.zw; gl_Position = vec4(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0); }";
        let fs = "uniform sampler2D tex; uniform float k; in vec2 uv; out vec4 color; void main() { color = texture(tex, uv) * k; }";
        unsafe {
            let program = gl.create_program()?;
            for (kind, src) in [(glow::VERTEX_SHADER, vs), (glow::FRAGMENT_SHADER, fs)] {
                let s = gl.create_shader(kind)?;
                gl.shader_source(s, &format!("{head}{src}"));
                gl.compile_shader(s);
                if !gl.get_shader_compile_status(s) {
                    return Err(gl.get_shader_info_log(s));
                }
                gl.attach_shader(program, s);
                gl.delete_shader(s);
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                return Err(gl.get_program_info_log(program));
            }
            let (vao, tex) = (gl.create_vertex_array()?, gl.create_texture()?);
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            for (k, x) in [(glow::TEXTURE_MIN_FILTER, glow::LINEAR), (glow::TEXTURE_MAG_FILTER, glow::LINEAR), (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE), (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE)] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, k, x as i32);
            }
            Ok(OverGl { program, vao, tex, of: 0 })
        }
    }
}

/// A video player bound to an egui context. Cheap to keep around; reuse one
/// instance and call [`load`](Self::load) for each new file.
pub struct VideoPlayer {
    api: &'static Api,
    mpv: *mut ffi::Handle,
    shared: Arc<Mutex<Gl>>,
    state: PlaybackState,
    rotate: i64,
    raw_size: [i64; 2],
    ctx_box: *mut egui::Context,
}

impl VideoPlayer {
    /// Creates the mpv instance. Fails if libmpv-2.dll cannot be loaded.
    pub fn new(ctx: &egui::Context) -> Result<Self, String> {
        let api = ffi::api()?;
        unsafe {
            let mpv = (api.create)();
            if mpv.is_null() {
                return Err("mpv_create failed".into());
            }
            let opts: &[(&str, &str)] = &[
                ("vo", "libmpv"),
                ("hwdec", "auto-safe"),
                ("keep-open", "yes"),
                ("idle", "yes"),
                ("terminal", "no"),
                ("config", "no"),
                ("osc", "no"),
                ("load-scripts", "no"),
                ("ytdl", "no"),
                ("input-default-bindings", "no"),
                ("input-vo-keyboard", "no"),
                ("osd-level", "0"),
                ("audio-display", "no"),
                ("hr-seek", "yes"),
                ("hr-seek-framedrop", "yes"),
                ("video-timing-offset", "0"),
                ("demuxer-max-bytes", "64MiB"),
                // HDR (recent iPhones shoot HLG / Dolby Vision): the same
                // Hable curve the thumbnails are tone mapped with. mpv's
                // default (BT.2390) keeps highlights near full brightness,
                // which on an SDR screen reads as blown-out whites.
                ("tone-mapping", "hable"),
                ("hdr-compute-peak", "no"),
            ];
            for (k, v) in opts {
                let (k, v) = (cstr(k), cstr(v));
                (api.set_option_string)(mpv, k.as_ptr(), v.as_ptr());
            }
            let rc = (api.initialize)(mpv);
            if rc < 0 {
                (api.terminate_destroy)(mpv);
                return Err(format!("mpv_initialize: {}", api.err(rc)));
            }
            let obs: &[(u64, &str, i32)] = &[
                (OBS_TIME, "time-pos", ffi::FORMAT_DOUBLE),
                (OBS_DURATION, "duration", ffi::FORMAT_DOUBLE),
                (OBS_PAUSE, "pause", ffi::FORMAT_FLAG),
                (OBS_DW, "video-params/dw", ffi::FORMAT_INT64),
                (OBS_DH, "video-params/dh", ffi::FORMAT_INT64),
                (OBS_EOF, "eof-reached", ffi::FORMAT_FLAG),
                (OBS_VOLUME, "volume", ffi::FORMAT_DOUBLE),
                (OBS_MUTE, "mute", ffi::FORMAT_FLAG),
                (OBS_SEEKING, "seeking", ffi::FORMAT_FLAG),
                (OBS_ROTATE, "video-params/rotate", ffi::FORMAT_INT64),
                (OBS_HWDEC, "hwdec-current", ffi::FORMAT_STRING),
                (OBS_FPS, "container-fps", ffi::FORMAT_DOUBLE),
            ];
            for (id, name, fmt) in obs {
                let n = cstr(name);
                (api.observe_property)(mpv, *id, n.as_ptr(), *fmt);
            }
            let ctx_box = Box::into_raw(Box::new(ctx.clone()));
            (api.set_wakeup_callback)(mpv, Some(request_repaint), ctx_box.cast());

            let shared = Arc::new(Mutex::new(Gl {
                api,
                mpv: SendPtr(mpv),
                render: SendPtr(std::ptr::null_mut()),
                repaint: SendPtr(ctx_box),
                gl: None,
                fbo: None,
                tex: None,
                tex_size: [0, 0],
                rendered: [0, 0],
                has_frame: false,
                failed: None,
                pending: None,
                pending_paused: false,
                video_px: [0, 0],
                snap_req: false,
                snap: None,
                offscreen: None,
                over_wait: false,
                over: None,
                over_hidden: false,
                over_a: 1.0,
                file: 0,
                over_gl: None,
                redraw: false,
            }));
            Ok(Self {
                api,
                mpv,
                shared,
                state: PlaybackState {
                    volume: 100.0,
                    ..Default::default()
                },
                rotate: 0,
                raw_size: [0, 0],
                ctx_box,
            })
        }
    }

    /// Opens a file. Playback starts on the next paint unless `paused`.
    pub fn load(&mut self, path: &Path, paused: bool) {
        self.load_at(path, paused, None);
    }

    /// Opens a file at `start` seconds (frame-exact), e.g. to resume after a reload.
    pub fn load_at(&mut self, path: &Path, paused: bool, start: Option<f64>) {
        self.load_range(path, paused, start, None);
    }

    /// Opens a file to play only `start`..`end` seconds (a trim): its first
    /// frame shown is the one at `start`, and it ends at `end`.
    pub fn load_range(&mut self, path: &Path, paused: bool, start: Option<f64>, end: Option<f64>) {
        let start = start
            .filter(|s| *s > 0.0)
            .map(|s| format!("{s:.3}"))
            .unwrap_or_else(|| "none".into());
        self.set_string("start", &start);
        let end = end.map(|s| format!("{s:.3}")).unwrap_or_else(|| "none".into());
        self.set_string("end", &end);
        let c = cstr(&path.to_string_lossy());
        self.state = PlaybackState {
            path: Some(path.to_path_buf()),
            volume: self.state.volume,
            muted: self.state.muted,
            paused,
            ..Default::default()
        };
        self.rotate = 0;
        self.raw_size = [0, 0];
        let mut g = self.shared.lock().unwrap();
        g.has_frame = false;
        g.video_px = [0, 0];
        g.file += 1;
        g.over = None;
        g.over_wait = false;
        if let Some(how) = OVERLAYS.get().filter(|h| (h.may)(path)) {
            g.over_wait = true;
            let (file, shared, p) = (g.file, self.shared.clone(), path.to_path_buf());
            let ctx = unsafe { (*self.ctx_box).clone() };
            let load = how.load;
            std::thread::spawn(move || {
                let o = std::panic::catch_unwind(|| load(&p)).ok().flatten();
                let mut g = shared.lock().unwrap();
                if g.file == file {
                    g.over = o;
                    g.over_wait = false;
                    g.redraw = true;
                    drop(g);
                    ctx.request_repaint();
                }
            });
        }
        if g.render.0.is_null() {
            g.pending = Some(c);
            g.pending_paused = paused;
        } else {
            drop(g);
            self.set_flag("pause", paused);
            self.command(&["loadfile", &path.to_string_lossy(), "replace"]);
        }
    }

    /// Stops playback and releases the file (keeps the player for reuse).
    pub fn stop(&mut self) {
        self.shared.lock().unwrap().pending = None;
        self.command(&["stop"]);
        self.state = PlaybackState {
            volume: self.state.volume,
            muted: self.state.muted,
            ..Default::default()
        };
        self.shared.lock().unwrap().has_frame = false;
    }

    pub fn state(&self) -> &PlaybackState {
        &self.state
    }

    pub fn play(&mut self) {
        if self.state.eof {
            self.seek(0.0, true);
        }
        self.set_flag("pause", false);
        self.state.paused = false;
    }

    pub fn pause(&mut self) {
        self.set_flag("pause", true);
        self.state.paused = true;
    }

    pub fn toggle_pause(&mut self) {
        if self.state.paused || self.state.eof {
            self.play()
        } else {
            self.pause()
        }
    }

    /// Absolute seek in seconds. `exact` = frame-accurate (slower);
    /// use `false` while dragging a scrubber, `true` on release.
    pub fn seek(&mut self, seconds: f64, exact: bool) {
        let t = format!("{:.3}", seconds.max(0.0));
        let mode = if exact {
            "absolute+exact"
        } else {
            "absolute+keyframes"
        };
        self.command(&["seek", &t, mode]);
        self.state.position = seconds;
        self.state.eof = false;
    }

    /// Degrees clockwise the video is turned for display (its rotation
    /// metadata, as a phone records it). [`Self::save_frame`] writes the
    /// frame as stored, without this turn.
    pub fn rotation(&self) -> i64 {
        self.rotate.rem_euclid(360)
    }

    /// The frame on screen, at the video's own size, written to `path`
    /// (the format follows its extension). Done in the background: the file
    /// appears shortly after.
    pub fn save_frame(&mut self, path: &std::path::Path) {
        self.set_string("screenshot-jpeg-quality", "95");
        self.command(&["screenshot-to-file", &path.to_string_lossy(), "video"]);
    }

    /// Relative seek in seconds (keyboard arrows).
    pub fn seek_relative(&mut self, delta: f64) {
        let target = (self.state.position + delta).clamp(0.0, self.state.duration.max(0.0));
        self.seek(target, true);
    }

    /// One frame forward/back (pauses).
    pub fn frame_step(&mut self, forward: bool) {
        self.command(&[if forward {
            "frame-step"
        } else {
            "frame-back-step"
        }]);
        self.state.paused = true;
    }

    pub fn set_volume(&mut self, volume: f64) {
        let v = volume.clamp(0.0, 100.0);
        self.set_double("volume", v);
        self.state.volume = v;
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.set_flag("mute", muted);
        self.state.muted = muted;
    }

    pub fn set_loop(&mut self, looping: bool) {
        self.set_string("loop-file", if looping { "inf" } else { "no" });
    }

    /// Sets any mpv property (escape hatch, e.g. `"speed"`, `"2"`).
    pub fn set_property(&mut self, name: &str, value: &str) {
        self.set_string(name, value);
    }

    /// `rect` shrunk to the video's aspect ratio, centered.
    pub fn fit_rect(&self, rect: egui::Rect) -> egui::Rect {
        match self.state.video_size {
            Some([w, h]) if w > 0 && h > 0 => {
                let scale = (rect.width() / w as f32).min(rect.height() / h as f32);
                egui::Rect::from_center_size(
                    rect.center(),
                    egui::vec2(w as f32 * scale, h as f32 * scale),
                )
            }
            _ => rect,
        }
    }

    /// Drains mpv events into [`state`](Self::state). Non-blocking.
    pub fn poll(&mut self) {
        loop {
            let ev = unsafe { &*(self.api.wait_event)(self.mpv, 0.0) };
            match ev.event_id {
                ffi::EVENT_NONE => break,
                ffi::EVENT_FILE_LOADED => {
                    self.state.loaded = true;
                    self.state.error = None;
                }
                ffi::EVENT_END_FILE => {
                    if !ev.data.is_null() {
                        let ef = unsafe { &*(ev.data as *const ffi::EventEndFile) };
                        if ef.reason == ffi::END_FILE_REASON_ERROR {
                            self.state.error = Some(self.api.err(ef.error));
                        }
                    }
                }
                ffi::EVENT_PROPERTY_CHANGE => unsafe {
                    self.on_property(ev.reply_userdata, &*(ev.data as *const ffi::EventProperty))
                },
                ffi::EVENT_SHUTDOWN => break,
                _ => {}
            }
        }
        let g = self.shared.lock().unwrap();
        if let Some(e) = &g.failed {
            if self.state.error.is_none() {
                self.state.error = Some(e.clone());
            }
        }
    }

    unsafe fn on_property(&mut self, id: u64, p: &ffi::EventProperty) {
        let none = p.format == ffi::FORMAT_NONE || p.data.is_null();
        let d = || {
            if none {
                0.0
            } else {
                unsafe { *(p.data as *const f64) }
            }
        };
        let f = || !none && unsafe { *(p.data as *const i32) } != 0;
        let i = || {
            if none {
                0
            } else {
                unsafe { *(p.data as *const i64) }
            }
        };
        match id {
            OBS_TIME => self.state.position = d(),
            OBS_DURATION => self.state.duration = d(),
            OBS_PAUSE => self.state.paused = f(),
            OBS_EOF => self.state.eof = f(),
            OBS_VOLUME => self.state.volume = d(),
            OBS_MUTE => self.state.muted = f(),
            OBS_SEEKING => self.state.seeking = f(),
            OBS_FPS => self.state.fps = d(),
            OBS_HWDEC => {
                self.state.hwdec = if none {
                    String::new()
                } else {
                    let s = unsafe { *(p.data as *const *const std::ffi::c_char) };
                    if s.is_null() {
                        String::new()
                    } else {
                        unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
                    }
                }
            }
            OBS_DW => self.raw_size[0] = i(),
            OBS_DH => self.raw_size[1] = i(),
            OBS_ROTATE => self.rotate = i(),
            _ => {}
        }
        if matches!(id, OBS_DW | OBS_DH | OBS_ROTATE) {
            let [w, h] = self.raw_size;
            self.state.video_size = if w > 0 && h > 0 {
                Some(if self.rotate % 180 == 90 {
                    [h as u32, w as u32]
                } else {
                    [w as u32, h as u32]
                })
            } else {
                None
            };
            let mut g = self.shared.lock().unwrap();
            g.video_px = self
                .state
                .video_size
                .map(|[w, h]| [w as i32, h as i32])
                .unwrap_or([0, 0]);
        }
    }

    /// Draws the current frame stretched into `rect` (use [`fit_rect`](Self::fit_rect)
    /// first for letterboxing). Also polls events. Call every frame while visible.
    pub fn paint(&mut self, painter: &egui::Painter, rect: egui::Rect) {
        self.poll();
        self.fade_overlay(painter.ctx());
        self.shared.lock().unwrap().offscreen = None;
        let shared = self.shared.clone();
        let cb = egui_glow::CallbackFn::new(move |info, p| {
            let mut g = shared.lock().unwrap();
            unsafe { g.paint(&info, p) };
        });
        painter.add(egui::PaintCallback {
            rect,
            callback: Arc::new(cb),
        });
    }

    /// Render the current frame into the player's own texture at `px`
    /// pixels, drawing nothing: the host shows it with
    /// [`frame_texture`](Self::frame_texture) (turned, mirrored, cropped as it
    /// likes). `area`: any visible rect (where the render runs).
    pub fn paint_offscreen(&mut self, painter: &egui::Painter, area: egui::Rect, px: [i32; 2]) {
        self.poll();
        self.fade_overlay(painter.ctx());
        self.shared.lock().unwrap().offscreen = Some([px[0].max(1), px[1].max(1)]);
        let shared = self.shared.clone();
        let cb = egui_glow::CallbackFn::new(move |info, p| {
            let mut g = shared.lock().unwrap();
            unsafe { g.paint(&info, p) };
        });
        painter.add(egui::PaintCallback {
            rect: area,
            callback: Arc::new(cb),
        });
    }

    /// The texture [`paint_offscreen`](Self::paint_offscreen) renders into
    /// (register it once with the app's painter) and the corners of the
    /// frame in it: top-left, top-right, bottom-right, bottom-left. None
    /// before the first frame.
    pub fn frame_texture(&self) -> Option<(glow::Texture, [egui::Pos2; 4])> {
        let g = self.shared.lock().unwrap();
        let tex = g.tex?;
        let ([rw, rh], [nw, nh]) = (g.rendered, g.tex_size);
        if !g.showing() || rw <= 0 || rh <= 0 || nw <= 0 || nh <= 0 {
            return None;
        }
        // GL rows are bottom-up: the frame's top is at v = rh / nh
        let (u, v) = (rw as f32 / nw as f32, rh as f32 / nh as f32);
        Some((tex, [egui::pos2(0.0, v), egui::pos2(u, v), egui::pos2(u, 0.0), egui::pos2(0.0, 0.0)]))
    }

    /// Like [`frame_texture`](Self::frame_texture), for the frame the next
    /// [`paint_offscreen`](Self::paint_offscreen) at `px` will render (the
    /// size it will have, not the last one: a changing size has no stale
    /// frame). None before the first frame.
    pub fn frame_texture_for(&self, px: [i32; 2]) -> Option<(glow::Texture, [egui::Pos2; 4])> {
        let g = self.shared.lock().unwrap();
        let tex = g.tex?;
        let (dw, dh) = (px[0].max(1), px[1].max(1));
        let [vw, vh] = g.cap();
        // (as the render does: never above the video's own size)
        let (rw, rh) = if vw > 0 && vh > 0 && (dw > vw || dh > vh) {
            let s = (vw as f32 / dw as f32).min(vh as f32 / dh as f32);
            (((dw as f32 * s).round() as i32).max(1), ((dh as f32 * s).round() as i32).max(1))
        } else {
            (dw, dh)
        };
        let [mut nw, mut nh] = g.tex_size;
        if !g.showing() || nw <= 0 || nh <= 0 {
            return None;
        }
        // (the target grows in 256px steps)
        if rw > nw || rh > nh {
            nw = ((rw.max(nw) + 255) / 256) * 256;
            nh = ((rh.max(nh) + 255) / 256) * 256;
        }
        let (u, v) = (rw as f32 / nw as f32, rh as f32 / nh as f32);
        Some((tex, [egui::pos2(0.0, v), egui::pos2(u, v), egui::pos2(u, 0.0), egui::pos2(0.0, 0.0)]))
    }

    /// Ask for a copy of the frame on screen; it is taken during the next
    /// [`paint`](Self::paint) (needs a frame) and read with [`take_snapshot`](Self::take_snapshot).
    pub fn request_snapshot(&mut self) {
        let mut g = self.shared.lock().unwrap();
        g.snap_req = true;
        g.snap = None;
    }

    /// The frame copied for [`request_snapshot`](Self::request_snapshot), as displayed
    /// (rotation applied), at the size it was rendered on screen.
    pub fn take_snapshot(&mut self) -> Option<egui::ColorImage> {
        self.shared.lock().unwrap().snap.take()
    }

    /// Whether a decoded frame is available to show (false right after `load`).
    pub fn has_frame(&self) -> bool {
        self.shared.lock().unwrap().showing()
    }

    /// The video has text and stickers over it (shown or hidden).
    pub fn has_overlay(&self) -> bool {
        self.shared.lock().unwrap().over.is_some()
    }

    /// Show the frames without their overlay, or with it again (it fades).
    pub fn hide_overlay(&mut self, on: bool) {
        self.shared.lock().unwrap().over_hidden = on;
    }

    /// The overlay is all there, or gone, from the next frame (no fade): for
    /// a file about to be opened, as what stands in for it shows it.
    pub fn overlay_now(&mut self, shown: bool) {
        self.shared.lock().unwrap().over_a = if shown { 1.0 } else { 0.0 };
    }

    /// The overlay's fade, a step each painted frame.
    fn fade_overlay(&self, ctx: &egui::Context) {
        const FADE: f32 = 0.08;
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        let mut g = self.shared.lock().unwrap();
        let to = if g.over_hidden { 0.0 } else { 1.0 };
        if g.over_a == to || g.over.is_none() || !g.showing() {
            return;
        }
        g.over_a = if to > g.over_a { (g.over_a + dt / FADE).min(1.0) } else { (g.over_a - dt / FADE).max(0.0) };
        g.redraw = true;
        ctx.request_repaint();
    }

    fn command(&self, args: &[&str]) {
        let owned: Vec<CString> = args.iter().map(|a| cstr(a)).collect();
        let mut ptrs: Vec<*const std::ffi::c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe { (self.api.command_async)(self.mpv, 0, ptrs.as_mut_ptr()) };
    }

    fn set_flag(&self, name: &str, v: bool) {
        let n = cstr(name);
        let mut x: i32 = v as i32;
        unsafe {
            // queued, not waited on: mpv's core can be busy opening a file
            // (a slow drive) and the UI must never wait for it
            (self.api.set_property_async)(
                self.mpv,
                0,
                n.as_ptr(),
                ffi::FORMAT_FLAG,
                (&mut x as *mut i32).cast(),
            )
        };
    }

    fn set_double(&self, name: &str, v: f64) {
        let n = cstr(name);
        let mut x = v;
        unsafe {
            // queued, not waited on: mpv's core can be busy opening a file
            // (a slow drive) and the UI must never wait for it
            (self.api.set_property_async)(
                self.mpv,
                0,
                n.as_ptr(),
                ffi::FORMAT_DOUBLE,
                (&mut x as *mut f64).cast(),
            )
        };
    }

    fn set_string(&self, name: &str, v: &str) {
        let n = cstr(name);
        let s = cstr(v);
        let mut p = s.as_ptr();
        unsafe {
            // queued, not waited on: mpv's core can be busy opening a file
            // (a slow drive) and the UI must never wait for it
            (self.api.set_property_async)(
                self.mpv,
                0,
                n.as_ptr(),
                ffi::FORMAT_STRING,
                (&mut p as *mut *const std::ffi::c_char).cast(),
            )
        };
    }
}

impl Gl {
    unsafe fn paint(&mut self, info: &egui::PaintCallbackInfo, painter: &egui_glow::Painter) {
        if self.mpv.0.is_null() || self.failed.is_some() {
            return;
        }
        let gl = painter.gl().clone();
        if self.render.0.is_null() {
            if let Err(e) = unsafe { self.create_render(&gl) } {
                self.failed = Some(e);
                return;
            }
        }
        let api = self.api;
        let ppp = info.pixels_per_point;
        let r = info.viewport;
        let screen_h = info.screen_size_px[1] as f32;
        let (dx0, dx1) = (
            (r.min.x * ppp).round() as i32,
            (r.max.x * ppp).round() as i32,
        );
        let (dy0, dy1) = (
            (screen_h - r.max.y * ppp).round() as i32,
            (screen_h - r.min.y * ppp).round() as i32,
        );
        let (dw, dh) = match self.offscreen {
            Some([w, h]) => (w, h),
            None => (dx1 - dx0, dy1 - dy0),
        };
        if dw <= 0 || dh <= 0 {
            return;
        }
        // Render at display resolution, but never above the video's own size
        // (the blit upscales); keeps zoom animations cheap.
        let [vw, vh] = self.cap();
        let (rw, rh) = if vw > 0 && vh > 0 && (dw > vw || dh > vh) {
            let s = (vw as f32 / dw as f32).min(vh as f32 / dh as f32);
            (
                ((dw as f32 * s).round() as i32).max(1),
                ((dh as f32 * s).round() as i32).max(1),
            )
        } else {
            (dw, dh)
        };

        if std::env::var_os("TV_VIDEO_DEBUG").is_some() {
            let mut sc = [0i32; 4];
            unsafe { gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut sc) };
            eprintln!("dst=({dx0},{dy0})-({dx1},{dy1}) render={rw}x{rh} video={vw}x{vh} scissor={sc:?} clip={:?}", info.clip_rect);
        }
        let flags = unsafe { (api.render_context_update)(self.render.0) };
        let new_frame = flags & ffi::RENDER_UPDATE_FRAME != 0;
        if new_frame {
            self.has_frame = true;
        }
        unsafe { self.ensure_target(&gl, rw, rh) };
        let Some(fbo) = self.fbo else { return };

        let prev_draw = unsafe { gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING) };
        let prev_read = unsafe { gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING) };
        let prev_draw = fb_from_raw(prev_draw);
        let prev_read = fb_from_raw(prev_read);

        if new_frame || self.rendered != [rw, rh] || (self.redraw && self.has_frame) {
            self.redraw = false;
            let scissor = unsafe { gl.is_enabled(glow::SCISSOR_TEST) };
            let mut scissor_box = [0i32; 4];
            unsafe { gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut scissor_box) };
            unsafe {
                // Hand mpv a neutral GL state; egui_glow restores its own after the callback.
                gl.disable(glow::SCISSOR_TEST);
                gl.disable(glow::BLEND);
                gl.disable(glow::CULL_FACE);
                gl.disable(glow::DEPTH_TEST);
                gl.color_mask(true, true, true, true);
                gl.bind_vertex_array(None);
                gl.use_program(None);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, None);
                gl.bind_buffer(glow::ARRAY_BUFFER, None);
                gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            }
            let mut fbo_desc = ffi::OpenGlFbo {
                fbo: fbo.0.get() as i32,
                w: rw,
                h: rh,
                internal_format: 0,
            };
            let mut flip: i32 = 1;
            let mut block: i32 = 0;
            let mut params = [
                ffi::RenderParam {
                    ty: ffi::RENDER_PARAM_OPENGL_FBO,
                    data: (&mut fbo_desc as *mut ffi::OpenGlFbo).cast(),
                },
                ffi::RenderParam {
                    ty: ffi::RENDER_PARAM_FLIP_Y,
                    data: (&mut flip as *mut i32).cast(),
                },
                ffi::RenderParam {
                    ty: ffi::RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                    data: (&mut block as *mut i32).cast(),
                },
                ffi::RenderParam {
                    ty: ffi::RENDER_PARAM_INVALID,
                    data: std::ptr::null_mut(),
                },
            ];
            unsafe {
                (api.render_context_render)(self.render.0, params.as_mut_ptr());
                (api.render_context_report_swap)(self.render.0);
            }
            if let Err(e) = unsafe { self.draw_over(&gl, fbo, rw, rh) } {
                eprintln!("overlay: {e}");
                self.over = None;
            }
            // mpv moves the scissor box; restore it or the blit gets clipped.
            unsafe {
                let [x, y, w, h] = scissor_box;
                gl.scissor(x, y, w, h);
                if scissor {
                    gl.enable(glow::SCISSOR_TEST);
                }
            }
            self.rendered = [rw, rh];
        }

        if self.showing() && self.offscreen.is_none() {
            unsafe {
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, prev_draw);
                // FLIP_Y=1 makes mpv write bottom-up like GL expects, so a
                // straight blit is upright. (Flipped blits misbehave on some drivers.)
                gl.blit_framebuffer(
                    0,
                    0,
                    rw,
                    rh,
                    dx0,
                    dy0,
                    dx1,
                    dy1,
                    glow::COLOR_BUFFER_BIT,
                    glow::LINEAR,
                );
            }
        }
        if self.showing() && self.snap_req {
            self.snap_req = false;
            let (w, h) = (rw.max(1) as usize, rh.max(1) as usize);
            let mut px = vec![0u8; w * h * 4];
            unsafe {
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
                gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
                gl.read_pixels(
                    0,
                    0,
                    w as i32,
                    h as i32,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelPackData::Slice(Some(&mut px)),
                );
            }
            // GL rows are bottom-up
            let mut top = Vec::with_capacity(px.len());
            for row in px.chunks_exact(w * 4).rev() {
                top.extend(row.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2], 255]));
            }
            self.snap = Some(egui::ColorImage::from_rgba_unmultiplied([w, h], &top));
        }
        if self.has_frame && std::env::var("TV_VIDEO_DEBUG").is_ok_and(|v| v == "2") {
            // Per-frame probe: sample a 3x3 grid in our FBO and on screen.
            unsafe {
                let mut fb_sum = 0u32;
                let mut sc_sum = 0u32;
                for gy in 1..4 {
                    for gx in 1..4 {
                        let mut a = [0u8; 4];
                        let mut b = [0u8; 4];
                        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
                        gl.read_pixels(
                            rw * gx / 4,
                            rh * gy / 4,
                            1,
                            1,
                            glow::RGBA,
                            glow::UNSIGNED_BYTE,
                            glow::PixelPackData::Slice(Some(&mut a)),
                        );
                        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, prev_draw);
                        gl.read_pixels(
                            dx0 + dw * gx / 4,
                            dy0 + dh * gy / 4,
                            1,
                            1,
                            glow::RGBA,
                            glow::UNSIGNED_BYTE,
                            glow::PixelPackData::Slice(Some(&mut b)),
                        );
                        fb_sum += a[0] as u32 + a[1] as u32 + a[2] as u32;
                        sc_sum += b[0] as u32 + b[1] as u32 + b[2] as u32;
                    }
                }
                eprintln!("probe new={new_frame} fbo={fb_sum} screen={sc_sum}");
            }
        }
        unsafe {
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, prev_read);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, prev_draw);
        }
    }

    unsafe fn create_render(&mut self, gl: &Arc<glow::Context>) -> Result<(), String> {
        let api = self.api;
        let api_type = cstr("opengl");
        let mut init = ffi::OpenGlInitParams {
            get_proc_address: ffi::get_proc_address,
            get_proc_address_ctx: std::ptr::null_mut(),
        };
        let mut params = [
            ffi::RenderParam {
                ty: ffi::RENDER_PARAM_API_TYPE,
                data: api_type.as_ptr() as *mut c_void,
            },
            ffi::RenderParam {
                ty: ffi::RENDER_PARAM_OPENGL_INIT_PARAMS,
                data: (&mut init as *mut ffi::OpenGlInitParams).cast(),
            },
            ffi::RenderParam {
                ty: ffi::RENDER_PARAM_INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        let mut rc: *mut ffi::RenderCtx = std::ptr::null_mut();
        let err = unsafe { (api.render_context_create)(&mut rc, self.mpv.0, params.as_mut_ptr()) };
        if err < 0 || rc.is_null() {
            return Err(format!("mpv_render_context_create: {}", api.err(err)));
        }
        unsafe {
            (api.render_context_set_update_callback)(
                rc,
                Some(request_repaint),
                self.repaint.0.cast(),
            )
        };
        self.render = SendPtr(rc);
        self.gl = Some(gl.clone());
        if let Some(path) = self.pending.take() {
            let n = cstr("pause");
            let mut x = self.pending_paused as i32;
            let cmd = [cstr("loadfile"), path, cstr("replace")];
            let mut ptrs: Vec<*const std::ffi::c_char> = cmd.iter().map(|c| c.as_ptr()).collect();
            ptrs.push(std::ptr::null());
            unsafe {
                (api.set_property)(
                    self.mpv.0,
                    n.as_ptr(),
                    ffi::FORMAT_FLAG,
                    (&mut x as *mut i32).cast(),
                );
                (api.command_async)(self.mpv.0, 0, ptrs.as_mut_ptr());
            }
        }
        Ok(())
    }

    unsafe fn ensure_target(&mut self, gl: &glow::Context, w: i32, h: i32) {
        if self.fbo.is_some() && w <= self.tex_size[0] && h <= self.tex_size[1] {
            return;
        }
        // Grow in 256px steps so resize animations don't reallocate every frame.
        let nw = ((w.max(self.tex_size[0]) + 255) / 256) * 256;
        let nh = ((h.max(self.tex_size[1]) + 255) / 256) * 256;
        unsafe {
            let prev_tex = gl.get_parameter_i32(glow::TEXTURE_BINDING_2D);
            let prev_fb = gl.get_parameter_i32(glow::FRAMEBUFFER_BINDING);
            let tex = match self.tex {
                Some(t) => t,
                None => match gl.create_texture() {
                    Ok(t) => t,
                    Err(e) => {
                        self.failed = Some(e);
                        return;
                    }
                },
            };
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                nw,
                nh,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            let fbo = match self.fbo {
                Some(f) => f,
                None => match gl.create_framebuffer() {
                    Ok(f) => f,
                    Err(e) => {
                        self.failed = Some(e);
                        return;
                    }
                },
            };
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(tex),
                0,
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, fb_from_raw(prev_fb));
            gl.bind_texture(glow::TEXTURE_2D, tex_from_raw(prev_tex));
            self.tex = Some(tex);
            self.fbo = Some(fbo);
            self.tex_size = [nw, nh];
            self.rendered = [0, 0];
        }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        let mut g = self.shared.lock().unwrap();
        unsafe {
            // The render context must go before the core, with the GL context
            // current (eframe keeps it current on the UI thread).
            if !g.render.0.is_null() {
                (self.api.render_context_free)(g.render.0);
                g.render = SendPtr(std::ptr::null_mut());
            }
            if let Some(gl) = g.gl.take() {
                if let Some(f) = g.fbo.take() {
                    gl.delete_framebuffer(f);
                }
                if let Some(t) = g.tex.take() {
                    gl.delete_texture(t);
                }
                if let Some(o) = g.over_gl.take() {
                    gl.delete_program(o.program);
                    gl.delete_vertex_array(o.vao);
                    gl.delete_texture(o.tex);
                }
            }
            g.mpv = SendPtr(std::ptr::null_mut());
            (self.api.terminate_destroy)(self.mpv);
            drop(Box::from_raw(self.ctx_box));
        }
    }
}

unsafe extern "C" fn request_repaint(ctx: *mut c_void) {
    if !ctx.is_null() {
        unsafe { (*(ctx as *const egui::Context)).request_repaint() };
    }
}

fn cstr(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap()
}

fn fb_from_raw(id: i32) -> Option<glow::Framebuffer> {
    std::num::NonZeroU32::new(id as u32).map(glow::NativeFramebuffer)
}

fn tex_from_raw(id: i32) -> Option<glow::Texture> {
    std::num::NonZeroU32::new(id as u32).map(glow::NativeTexture)
}

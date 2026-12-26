//! CPU-side frame grabs through libmpv's software renderer: HEIC/HEIF
//! stills (ffmpeg handles iPhone tile grids) and video poster frames for
//! thumbnails. No GL needed, safe to call from worker threads.

use crate::ffi;
use std::ffi::{c_void, CString};
use std::path::Path;
use std::time::{Duration, Instant};

const RENDER_PARAM_SW_SIZE: i32 = 17;
const RENDER_PARAM_SW_FORMAT: i32 = 18;
const RENDER_PARAM_SW_STRIDE: i32 = 19;
const RENDER_PARAM_SW_POINTER: i32 = 20;

/// Decoded RGBA8 image, rows top to bottom, tightly packed.
#[derive(Clone, Debug)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Decodes one frame of `path` as RGBA (one-off; see [`FrameGrabber`] for batches).
///
/// * `max_side`: longest side of the result (aspect kept); `None` = native size.
/// * `at_seconds`: position for videos (ignored for stills).
///
/// Works for anything ffmpeg reads: HEIC/HEIF/AVIF stills (iPhone tile grids
/// included), every video format, also JPEG/PNG.
pub fn decode_frame(
    path: &Path,
    max_side: Option<u32>,
    at_seconds: f64,
) -> Result<RgbaFrame, String> {
    FrameGrabber::new()?.grab(path, max_side, at_seconds)
}

/// A reusable decoder: keep one per worker thread to skip mpv start-up per file.
/// `Send`, not `Sync`.
/// HDR to SDR (BT.709): to linear light, BT.2020 to BT.709 primaries,
/// Hable tone curve, back to BT.709 video levels.
const HDR_TO_SDR: &str = "lavfi=[zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p]";

pub struct FrameGrabber {
    // Field order = drop order: the render context must go before the core.
    render: RenderGuard,
    mpv: Mpv,
}

unsafe impl Send for FrameGrabber {}

impl FrameGrabber {
    pub fn new() -> Result<Self, String> {
        let api = ffi::api()?;
        let mpv = Mpv::new(api)?;
        for (k, v) in [
            ("vo", "libmpv"),
            ("hwdec", "no"),
            ("audio", "no"),
            ("pause", "yes"),
            ("keep-open", "yes"),
            ("idle", "yes"),
            ("image-display-duration", "inf"),
            ("hr-seek", "yes"),
            // libmpv's software renderer crashes on rotated video (portrait phone
            // clips): grab unrotated and turn the pixels here instead
            ("video-rotate", "no"),
            ("terminal", "no"),
            ("config", "no"),
            ("load-scripts", "no"),
            ("ytdl", "no"),
            ("osd-level", "0"),
            ("sub-auto", "no"),
            ("audio-file-auto", "no"),
            ("demuxer-readahead-secs", "0"),
            // Frame threading delays the first output by one frame per thread.
            ("vd-lavc-threads", "1"),
            ("video-latency-hacks", "yes"),
        ] {
            mpv.opt(k, v);
        }
        let rc = unsafe { (api.initialize)(mpv.h) };
        if rc < 0 {
            return Err(format!("mpv_initialize: {}", api.err(rc)));
        }
        let sw = CString::new("sw").unwrap();
        let mut params = [
            ffi::RenderParam {
                ty: ffi::RENDER_PARAM_API_TYPE,
                data: sw.as_ptr() as *mut c_void,
            },
            ffi::RenderParam {
                ty: ffi::RENDER_PARAM_INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        let mut rctx: *mut ffi::RenderCtx = std::ptr::null_mut();
        let rc = unsafe { (api.render_context_create)(&mut rctx, mpv.h, params.as_mut_ptr()) };
        if rc < 0 || rctx.is_null() {
            return Err(format!("mpv sw render: {}", api.err(rc)));
        }
        Ok(Self {
            render: RenderGuard { api, ctx: rctx },
            mpv,
        })
    }

    /// Length of a video in seconds (opens it, reads the container, closes it).
    pub fn probe_duration(&mut self, path: &Path) -> Option<f64> {
        let api = self.mpv.api;
        let mpv = &self.mpv;
        mpv.set_str("start", "none");
        let p = CString::new(path.to_string_lossy().as_ref()).ok()?;
        let cmd = [CString::new("loadfile").unwrap(), p];
        let mut ptrs: Vec<*const std::ffi::c_char> = cmd.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe { (api.command_async)(mpv.h, 0, ptrs.as_mut_ptr()) };
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut ended = false;
        let mut out = None;
        while Instant::now() < deadline {
            let ev = unsafe { &*(api.wait_event)(mpv.h, 0.05) };
            match ev.event_id {
                ffi::EVENT_FILE_LOADED => {
                    out = mpv
                        .get_f64("duration")
                        .filter(|d| d.is_finite() && *d > 0.0);
                    break;
                }
                ffi::EVENT_END_FILE | ffi::EVENT_SHUTDOWN => {
                    ended = true;
                    break;
                }
                _ => {}
            }
        }
        let stop = [CString::new("stop").unwrap()];
        let mut ptrs: Vec<*const std::ffi::c_char> = stop.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe { (api.command_async)(mpv.h, 0, ptrs.as_mut_ptr()) };
        let t = Instant::now();
        while !ended && t.elapsed() < Duration::from_secs(2) {
            let ev = unsafe { &*(api.wait_event)(mpv.h, 0.05) };
            if ev.event_id == ffi::EVENT_END_FILE || ev.event_id == ffi::EVENT_SHUTDOWN {
                break;
            }
        }
        out
    }

    /// `false`: seek to the nearest keyframe only (much faster for previews).
    pub fn set_precise(&mut self, precise: bool) {
        self.mpv
            .set_str("hr-seek", if precise { "yes" } else { "no" });
    }

    /// See [`decode_frame`].
    pub fn grab(
        &mut self,
        path: &Path,
        max_side: Option<u32>,
        at_seconds: f64,
    ) -> Result<RgbaFrame, String> {
        self.grab_sized(path, Size::Long(max_side), at_seconds)
    }

    /// Like [`grab`](Self::grab), but sized for a thumbnail: the short side
    /// becomes `short` (never upscaled) with the long side capped at `long_cap`.
    /// Rendering straight at that size is far cheaper than a full frame.
    pub fn grab_short(
        &mut self,
        path: &Path,
        short: u32,
        long_cap: u32,
        at_seconds: f64,
    ) -> Result<RgbaFrame, String> {
        self.grab_sized(path, Size::Short(short, long_cap), at_seconds)
    }

    fn grab_sized(
        &mut self,
        path: &Path,
        size: Size,
        at_seconds: f64,
    ) -> Result<RgbaFrame, String> {
        let max_side = match size {
            Size::Long(m) => m,
            Size::Short(_, cap) => Some(cap),
        };
        // HEIF stills: ffmpeg returns only the preview item of tiled grids.
        if crate::wic::is_heif(path) {
            if let Ok(f) = crate::wic::decode(path, max_side) {
                return Ok(f);
            }
        }
        let api = self.mpv.api;
        let mpv = &self.mpv;
        mpv.set_str(
            "start",
            &if at_seconds > 0.0 {
                format!("{at_seconds:.3}")
            } else {
                "none".into()
            },
        );
        // the HDR filter of the last file, if any, isn't this one's
        mpv.set_str("vf", "");
        let mut tonemapped = false;
        unsafe { (api.render_context_update)(self.render.ctx) };
        let p = CString::new(path.to_string_lossy().as_ref()).map_err(|e| e.to_string())?;
        let cmd = [CString::new("loadfile").unwrap(), p];
        let mut ptrs: Vec<*const std::ffi::c_char> = cmd.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe { (api.command_async)(mpv.h, 0, ptrs.as_mut_ptr()) };

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut loaded = false;
        let mut ended = false;
        let dbg = std::env::var_os("TV_VIDEO_DEBUG").is_some();
        let t0 = Instant::now();
        let result = loop {
            if Instant::now() > deadline {
                break Err("timed out decoding frame".into());
            }
            let ev = unsafe { &*(api.wait_event)(mpv.h, if loaded { 0.005 } else { 0.05 }) };
            match ev.event_id {
                ffi::EVENT_FILE_LOADED => {
                    loaded = true;
                    if dbg {
                        eprintln!("  loaded {:?}", t0.elapsed())
                    }
                }
                ffi::EVENT_END_FILE if !ev.data.is_null() => {
                    let ef = unsafe { &*(ev.data as *const ffi::EventEndFile) };
                    if ef.reason == ffi::END_FILE_REASON_ERROR {
                        ended = true;
                        break Err(api.err(ef.error));
                    }
                }
                ffi::EVENT_SHUTDOWN => break Err("mpv shut down".into()),
                _ => {}
            }
            if !loaded {
                continue;
            }
            let flags = unsafe { (api.render_context_update)(self.render.ctx) };
            if flags & ffi::RENDER_UPDATE_FRAME == 0 {
                continue;
            }
            let (Some(w), Some(h)) = (
                mpv.get_i64("video-params/dw"),
                mpv.get_i64("video-params/dh"),
            ) else {
                continue;
            };
            if w <= 0 || h <= 0 || (at_seconds > 0.0 && mpv.get_flag("seeking")) {
                continue;
            }
            // HDR (iPhone HLG, Dolby Vision / PQ): the software renderer
            // shows the raw signal, blown out and oversaturated. Tone-map it
            // to SDR in a filter and wait for the filtered frame.
            if !tonemapped && matches!(mpv.get_str("video-dec-params/gamma").as_deref(), Some("hlg" | "pq")) {
                tonemapped = true;
                mpv.set_str("vf", HDR_TO_SDR);
                continue;
            }
            if dbg {
                eprintln!(
                    "  frame {:?} gamma={:?} prim={:?} matrix={:?} sig-peak={:?}",
                    t0.elapsed(),
                    mpv.get_str("video-dec-params/gamma"),
                    mpv.get_str("video-dec-params/primaries"),
                    mpv.get_str("video-dec-params/colormatrix"),
                    mpv.get_f64("video-params/sig-peak"),
                )
            }
            let rot = mpv
                .get_i64("video-dec-params/rotate")
                .or_else(|| mpv.get_i64("video-params/rotate"))
                .unwrap_or(0);
            let (ow, oh) = out_dims(w, h, size);
            break unsafe { grab(api, self.render.ctx, ow as i32, oh as i32) }
                .map(|f| turn(f, rot));
        };
        let stop = [CString::new("stop").unwrap()];
        let mut ptrs: Vec<*const std::ffi::c_char> = stop.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe { (api.command_async)(mpv.h, 0, ptrs.as_mut_ptr()) };
        // Drain until idle so the next grab starts clean.
        let t = Instant::now();
        while !ended && t.elapsed() < Duration::from_secs(2) {
            let ev = unsafe { &*(api.wait_event)(mpv.h, 0.05) };
            if ev.event_id == ffi::EVENT_END_FILE || ev.event_id == ffi::EVENT_SHUTDOWN {
                break;
            }
        }
        if dbg {
            eprintln!("  stopped {:?}", t0.elapsed())
        }
        result
    }
}
#[derive(Clone, Copy)]
enum Size {
    /// Long side at most this (None = native size).
    Long(Option<u32>),
    /// Short side this (never upscaled), long side at most `.1`.
    Short(u32, u32),
}

fn out_dims(w: i64, h: i64, size: Size) -> (i64, i64) {
    let (short, long) = (w.min(h).max(1) as f64, w.max(h).max(1) as f64);
    let s = match size {
        Size::Long(Some(m)) if long > m as f64 => m as f64 / long,
        Size::Long(_) => 1.0,
        Size::Short(sh, cap) => (sh as f64 / short).min(1.0).min(cap as f64 / long),
    };
    (
        ((w as f64 * s).round() as i64).max(1),
        ((h as f64 * s).round() as i64).max(1),
    )
}

/// Rotates `f` clockwise by `deg` (a multiple of 90).
fn turn(f: RgbaFrame, deg: i64) -> RgbaFrame {
    let q = (deg.rem_euclid(360) / 90) as u32;
    if q == 0 {
        return f;
    }
    let (w, h) = (f.width as usize, f.height as usize);
    let (nw, nh) = if q % 2 == 1 { (h, w) } else { (w, h) };
    let mut out = vec![0u8; f.pixels.len()];
    for y in 0..h {
        for x in 0..w {
            let (nx, ny) = match q {
                1 => (h - 1 - y, x),
                2 => (w - 1 - x, h - 1 - y),
                _ => (y, w - 1 - x),
            };
            let s = (y * w + x) * 4;
            let d = (ny * nw + nx) * 4;
            out[d..d + 4].copy_from_slice(&f.pixels[s..s + 4]);
        }
    }
    RgbaFrame {
        width: nw as u32,
        height: nh as u32,
        pixels: out,
    }
}

unsafe fn grab(
    api: &ffi::Api,
    ctx: *mut ffi::RenderCtx,
    w: i32,
    h: i32,
) -> Result<RgbaFrame, String> {
    let stride = (w as usize * 4).div_ceil(64) * 64;
    // 64-byte aligned buffer.
    let mut buf = vec![0u8; stride * h as usize + 64];
    let off = buf.as_ptr().align_offset(64);
    let mut size = [w, h];
    let fmt = CString::new("rgb0").unwrap();
    let mut stride_v = stride;
    let mut params = [
        ffi::RenderParam {
            ty: RENDER_PARAM_SW_SIZE,
            data: size.as_mut_ptr().cast(),
        },
        ffi::RenderParam {
            ty: RENDER_PARAM_SW_FORMAT,
            data: fmt.as_ptr() as *mut c_void,
        },
        ffi::RenderParam {
            ty: RENDER_PARAM_SW_STRIDE,
            data: (&mut stride_v as *mut usize).cast(),
        },
        ffi::RenderParam {
            ty: RENDER_PARAM_SW_POINTER,
            data: unsafe { buf.as_mut_ptr().add(off) }.cast(),
        },
        ffi::RenderParam {
            ty: ffi::RENDER_PARAM_INVALID,
            data: std::ptr::null_mut(),
        },
    ];
    let rc = unsafe { (api.render_context_render)(ctx, params.as_mut_ptr()) };
    if rc < 0 {
        return Err(format!("mpv sw render: {}", api.err(rc)));
    }
    let mut pixels = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h as usize {
        let row = &buf[off + y * stride..off + y * stride + w as usize * 4];
        for px in row.chunks_exact(4) {
            pixels.extend_from_slice(&[px[0], px[1], px[2], 255]);
        }
    }
    Ok(RgbaFrame {
        width: w as u32,
        height: h as u32,
        pixels,
    })
}

struct Mpv {
    api: &'static ffi::Api,
    h: *mut ffi::Handle,
}

impl Mpv {
    fn new(api: &'static ffi::Api) -> Result<Self, String> {
        let h = unsafe { (api.create)() };
        if h.is_null() {
            return Err("mpv_create failed".into());
        }
        Ok(Self { api, h })
    }
    fn opt(&self, k: &str, v: &str) {
        let (k, v) = (CString::new(k).unwrap(), CString::new(v).unwrap());
        unsafe { (self.api.set_option_string)(self.h, k.as_ptr(), v.as_ptr()) };
    }
    fn set_str(&self, name: &str, v: &str) {
        let (n, v) = (CString::new(name).unwrap(), CString::new(v).unwrap());
        unsafe { (self.api.set_property_string)(self.h, n.as_ptr(), v.as_ptr()) };
    }
    fn get_i64(&self, name: &str) -> Option<i64> {
        let n = CString::new(name).unwrap();
        let mut v: i64 = 0;
        let rc = unsafe {
            (self.api.get_property)(
                self.h,
                n.as_ptr(),
                ffi::FORMAT_INT64,
                (&mut v as *mut i64).cast(),
            )
        };
        (rc >= 0).then_some(v)
    }
    fn get_str(&self, name: &str) -> Option<String> {
        let n = CString::new(name).unwrap();
        let p = unsafe { (self.api.get_property_string)(self.h, n.as_ptr()) };
        if p.is_null() {
            return None;
        }
        let s = unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().into_owned();
        unsafe { (self.api.free)(p.cast()) };
        Some(s)
    }
    fn get_f64(&self, name: &str) -> Option<f64> {
        let n = CString::new(name).unwrap();
        let mut v: f64 = 0.0;
        let rc = unsafe {
            (self.api.get_property)(
                self.h,
                n.as_ptr(),
                ffi::FORMAT_DOUBLE,
                (&mut v as *mut f64).cast(),
            )
        };
        (rc >= 0).then_some(v)
    }
    fn get_flag(&self, name: &str) -> bool {
        let n = CString::new(name).unwrap();
        let mut v: i32 = 0;
        let rc = unsafe {
            (self.api.get_property)(
                self.h,
                n.as_ptr(),
                ffi::FORMAT_FLAG,
                (&mut v as *mut i32).cast(),
            )
        };
        rc >= 0 && v != 0
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        unsafe { (self.api.terminate_destroy)(self.h) };
    }
}

struct RenderGuard {
    api: &'static ffi::Api,
    ctx: *mut ffi::RenderCtx,
}

impl Drop for RenderGuard {
    fn drop(&mut self) {
        unsafe { (self.api.render_context_free)(self.ctx) };
    }
}

#[cfg(test)]
mod tests {
    use super::{out_dims, Size};

    #[test]
    fn thumbnail_dims() {
        // short side to 256, both orientations, never upscaled, long side capped
        assert_eq!(out_dims(1920, 1080, Size::Short(256, 1024)), (455, 256));
        assert_eq!(out_dims(1080, 1920, Size::Short(256, 1024)), (256, 455));
        assert_eq!(out_dims(200, 100, Size::Short(256, 1024)), (200, 100));
        assert_eq!(out_dims(8000, 1000, Size::Short(256, 1024)), (1024, 128));
        assert_eq!(out_dims(1920, 1080, Size::Long(Some(960))), (960, 540));
        assert_eq!(out_dims(1920, 1080, Size::Long(None)), (1920, 1080));
    }
}

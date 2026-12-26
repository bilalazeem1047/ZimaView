//! Duplicate (Ctrl+D): a new file beside the original with its edits baked
//! in (turn, mirror, straighten, crop, trim). The copy has no edits of its
//! own, so it's smaller when trimmed / cropped and has nothing to revert.
//! Photos are resampled here; videos and GIFs go through ffmpeg.

use super::edit::{cover, frame_size, Edit, Look};
use super::*;
use tv_people::MediaRef;

/// A free name beside `p`: "name (edited).ext", "name (edited 2).ext", ...
fn free_name(p: &Path, ext: &str, edited: bool) -> PathBuf {
    let dir = p.parent().map(|d| d.to_path_buf()).unwrap_or_default();
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "copy".into());
    let tag = if edited { "edited" } else { "copy" };
    let mut out = dir.join(format!("{stem} ({tag}).{ext}"));
    let mut k = 2;
    while out.exists() {
        out = dir.join(format!("{stem} ({tag} {k}).{ext}"));
        k += 1;
    }
    out
}

/// Same date as the original, so it sorts next to it.
fn keep_time(from: &Path, to: &Path) {
    if let Ok(t) = std::fs::metadata(from).and_then(|m| m.modified()) {
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(to) {
            let _ = f.set_modified(t);
        }
    }
}

fn look(e: &Edit) -> Look {
    Look { turn: e.quarter as f32 * FRAC_PI_2, flip: if e.flip { -1.0 } else { 1.0 }, angle: e.angle.to_radians(), crop: e.crop }
}

/// The photo with its edit, at the source's own resolution.
fn bake_photo(src: &Path, e: &Edit, over: Option<&image::RgbaImage>) -> Result<image::RgbaImage, String> {
    let mut img = loader::decode_dynamic(src).map_err(|_| "Couldn't read the photo".to_string())?.into_rgba8();
    if let Some(o) = over {
        tv_thumbs::overlay::blend(&mut img, o);
    }
    if !e.shapes() {
        return Ok(img);
    }
    Ok(bake(&img, e))
}

/// `img` with the edit's turn, mirror, straighten and crop.
pub(super) fn bake(img: &image::RgbaImage, e: &Edit) -> image::RgbaImage {
    let (sw, sh) = img.dimensions();
    let sv = Vec2::new(sw as f32, sh as f32);
    let l = look(e);
    let o = frame_size(sv, l.turn);
    let k = cover(sv, &l);
    let c = l.crop;
    // one output pixel per source pixel
    let ow = (((c[2] - c[0]) * o.x / k).round() as u32).max(1);
    let oh = (((c[3] - c[1]) * o.y / k).round() as u32).max(1);
    let (sa, ca) = l.angle.sin_cos();
    let (st, ct) = l.turn.sin_cos();
    let mut out = image::RgbaImage::new(ow, oh);
    let raw = img.as_raw();
    let px = |x: i32, y: i32| -> [f32; 4] {
        let x = x.clamp(0, sw as i32 - 1) as usize;
        let y = y.clamp(0, sh as i32 - 1) as usize;
        let i = (y * sw as usize + x) * 4;
        [raw[i] as f32, raw[i + 1] as f32, raw[i + 2] as f32, raw[i + 3] as f32]
    };
    for y in 0..oh {
        for x in 0..ow {
            // frame point -> source point (the inverse of edit::place)
            let fx = c[0] * o.x + (x as f32 + 0.5) * k - o.x / 2.0;
            let fy = c[1] * o.y + (y as f32 + 0.5) * k - o.y / 2.0;
            let (mut dx, dy) = ((fx * ca + fy * sa) / k, (-fx * sa + fy * ca) / k);
            dx *= l.flip;
            let (qx, qy) = (dx * ct + dy * st, -dx * st + dy * ct);
            let (u, v) = (qx + sv.x / 2.0 - 0.5, qy + sv.y / 2.0 - 0.5);
            let (x0, y0) = (u.floor(), v.floor());
            let (ax, ay) = (u - x0, v - y0);
            let (x0, y0) = (x0 as i32, y0 as i32);
            let (p00, p10, p01, p11) = (px(x0, y0), px(x0 + 1, y0), px(x0, y0 + 1), px(x0 + 1, y0 + 1));
            let mut o4 = [0u8; 4];
            for ch in 0..4 {
                let top = p00[ch] + (p10[ch] - p00[ch]) * ax;
                let bot = p01[ch] + (p11[ch] - p01[ch]) * ax;
                o4[ch] = (top + (bot - top) * ay).round().clamp(0.0, 255.0) as u8;
            }
            out.put_pixel(x, y, image::Rgba(o4));
        }
    }
    out
}

fn ffmpeg() -> std::process::Command {
    let mut cmd = std::process::Command::new("ffmpeg");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000 | 0x0000_4000); // no window, below normal priority
    }
    cmd
}

/// ffmpeg's filter for an edit (`w`, `h`: the source as it plays, upright).
fn video_filter(e: &Edit, w: f32, h: f32) -> String {
    let mut f: Vec<String> = Vec::new();
    match e.quarter % 4 {
        1 => f.push("transpose=1".into()),
        2 => f.push("transpose=1,transpose=1".into()),
        3 => f.push("transpose=2".into()),
        _ => {}
    }
    if e.flip {
        f.push("hflip".into());
    }
    let l = look(e);
    let o = frame_size(Vec2::new(w, h), l.turn);
    let k = cover(Vec2::new(w, h), &l);
    let c = e.crop;
    let even = |v: f32| ((v / 2.0).floor() * 2.0).max(2.0) as i64;
    if e.angle.abs() > 1e-3 {
        // straighten: turn about the centre, zoomed so no corner shows
        f.push(format!("scale={}:{}", even(o.x * k), even(o.y * k)));
        f.push(format!("rotate={:.6}:ow={}:oh={}:c=black", l.angle, even(o.x * k), even(o.y * k)));
        // the crop in the zoomed frame, then back to the source's resolution
        let (cw, ch) = (even((c[2] - c[0]) * o.x * k), even((c[3] - c[1]) * o.y * k));
        f.push(format!("crop={cw}:{ch}:{}:{}", (c[0] * o.x * k) as i64, (c[1] * o.y * k) as i64));
        f.push(format!("scale={}:{}", even(cw as f32 / k), even(ch as f32 / k)));
    } else if c != [0.0, 0.0, 1.0, 1.0] {
        f.push(format!("crop={}:{}:{}:{}", even((c[2] - c[0]) * o.x), even((c[3] - c[1]) * o.y), (c[0] * o.x) as i64, (c[1] * o.y) as i64));
    }
    if f.is_empty() {
        "null".into()
    } else {
        f.join(",")
    }
}

/// A snap's overlay placed on a clear picture of `w` x `h`, as a PNG holds it
/// (colours not multiplied by alpha).
fn overlay_layer(over: &image::RgbaImage, w: u32, h: u32) -> image::RgbaImage {
    let mut i = image::RgbaImage::new(w, h);
    tv_thumbs::overlay::blend(&mut i, over);
    for image::Rgba([r, g, b, a]) in i.pixels_mut().filter(|p| p.0[3] != 0) {
        for c in [r, g, b] {
            *c = ((*c as u32 * 255 + *a as u32 / 2) / *a as u32).min(255) as u8;
        }
    }
    i
}

fn run(mut cmd: std::process::Command) -> Result<(), String> {
    match cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).output() {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            Err(err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("ffmpeg failed").to_string())
        }
        Err(_) => Err("Duplicating videos needs ffmpeg installed".into()),
    }
}

/// The extension an edited copy of `src` gets.
pub(super) fn edited_ext(src: &Path, e: &Edit) -> &'static str {
    let ext = src.extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
    if is_heic(src) && (turn_only(e) || crate::heic_out::available()) {
        "heic"
    } else if crate::grid::is_gif(src) {
        "gif"
    } else if tv_video::is_video_path(src) {
        "mp4"
    } else if matches!(ext.as_str(), "png" | "webp" | "bmp" | "tif" | "tiff") {
        "png"
    } else {
        "jpg"
    }
}

fn is_heic(src: &Path) -> bool {
    matches!(src.extension().map(|x| x.to_string_lossy().to_lowercase()).as_deref(), Some("heic" | "heif"))
}

/// The edit only turns the picture by quarters (a HEIC keeps its pixels).
fn turn_only(e: &Edit) -> bool {
    !e.flip && e.angle == 0.0 && e.crop == [0.0, 0.0, 1.0, 1.0]
}

/// Tells the library `new` is being made from `src`: the copy of a locked
/// item is then locked from the moment a scan can see it.
fn register(db: &Path, new: &Path, src: &Path) -> anyhow::Result<()> {
    if !db.exists() {
        return Ok(());
    }
    tv_core::db::add_derived(&tv_core::db::open(db)?, new, src, 0)
}

/// Write the duplicate; returns where. `naming` hears the name before
/// anything is written there.
fn make(src: &Path, e: &Edit, size: Option<Vec2>, naming: &dyn Fn(&Path)) -> Result<PathBuf, String> {
    let ext = src.extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
    if e.is_none() {
        let out = free_name(src, &ext, false);
        naming(&out);
        std::fs::copy(src, &out).map_err(|e| e.to_string())?;
        keep_time(src, &out);
        return Ok(out);
    }
    let out = free_name(src, edited_ext(src, e), true);
    naming(&out);
    write_edited(src, e, size, None, &out)?;
    Ok(out)
}

/// `src` with its edit baked in, written to `out` (its extension from
/// `edited_ext`). `size`: a video's size as it plays (upright), if known.
/// `over`: a snap's text and stickers, drawn in under the edit.
pub(super) fn write_edited(src: &Path, e: &Edit, size: Option<Vec2>, over: Option<&image::RgbaImage>, out: &Path) -> Result<(), String> {
    let video = tv_video::is_video_path(src);
    let gif = crate::grid::is_gif(src);
    if video || gif {
        let size = size.or_else(|| {
            // not played yet: its size from a frame
            if !e.shapes() && over.is_none() {
                return Some(Vec2::splat(2.0));
            }
            let f = tv_video::RemoteGrabber::new(false).grab(src, None, 0.0).ok()?;
            Some(Vec2::new(f.width as f32, f.height as f32))
        });
        let (w, h) = size.map(|s| (s.x, s.y)).ok_or("Play it once first, then duplicate")?;
        let vf = if e.shapes() { video_filter(e, w, h) } else { "null".into() };
        let out = out.to_path_buf();
        let mut cmd = ffmpeg();
        cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
        if let Some((a, b)) = e.trim {
            cmd.args(["-ss", &format!("{a:.3}"), "-to", &format!("{b:.3}")]);
        }
        cmd.arg("-i").arg(src);
        // the snap's overlay as a picture the size of the video, beside the copy
        let layer = match over {
            Some(o) => {
                let f = out.with_extension("overlay.png");
                overlay_layer(o, w as u32, h as u32).save(&f).map_err(|e| e.to_string())?;
                cmd.arg("-i").arg(&f);
                Some(f)
            }
            None => None,
        };
        if gif {
            cmd.args(["-filter_complex", &format!("[0:v]{vf},split[a][b];[a]palettegen=stats_mode=diff[p];[b][p]paletteuse=dither=sierra2_4a"), "-loop", "0"]);
        } else {
            if layer.is_some() {
                cmd.args(["-filter_complex", &format!("[0:v:0][1:v]overlay=0:0,{vf},crop=trunc(iw/2)*2:trunc(ih/2)*2[v]"), "-map", "[v]"]);
            } else {
                cmd.args(["-vf", &vf, "-map", "0:v:0"]);
            }
            cmd.args(["-map", "0:a:0?", "-c:v", "libx264", "-crf", "18", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart", "-map_metadata", "0"]);
        }
        cmd.arg(&out);
        let res = run(cmd);
        if let Some(f) = layer {
            let _ = std::fs::remove_file(f);
        }
        if let Err(err) = res {
            let _ = std::fs::remove_file(&out);
            return Err(err);
        }
        keep_time(src, &out);
        return Ok(());
    }
    if edited_ext(src, e) == "heic" {
        let out = out.to_path_buf();
        let res = if turn_only(e) {
            // just turned: the same picture with its turn changed (nothing re-encoded)
            std::fs::copy(src, &out).map_err(|e| e.to_string()).and_then(|_| {
                (0..e.quarter % 4).try_for_each(|_| tv_core::heif_orient::rotate(&out, true).map(|_| ()).map_err(|e| e.to_string()))
            })
        } else {
            bake_photo(src, e, over).and_then(|img| crate::heic_out::write(&img, &out))
        };
        if let Err(err) = res {
            let _ = std::fs::remove_file(&out);
            return Err(err);
        }
        keep_time(src, &out);
        return Ok(());
    }
    let img = bake_photo(src, e, over)?;
    let png = edited_ext(src, e) == "png";
    let out = out.to_path_buf();
    let res = if png {
        img.save(&out).map_err(|e| e.to_string())
    } else {
        let rgb = image::DynamicImage::ImageRgba8(img).to_rgb8();
        std::fs::File::create(&out)
            .map_err(|e| e.to_string())
            .and_then(|f| image::codecs::jpeg::JpegEncoder::new_with_quality(std::io::BufWriter::new(f), 95).encode_image(&rgb).map_err(|e| e.to_string()))
    };
    if let Err(err) = res {
        let _ = std::fs::remove_file(&out);
        return Err(err);
    }
    keep_time(src, &out);
    Ok(())
}

/// The copies of `work`, each in the library (`made`) before the next;
/// returns what to say, and the (original, copy) pairs.
fn duplicate_all(db: &Path, work: &[(PathBuf, Edit)], made: &dyn Fn()) -> (String, Vec<(PathBuf, PathBuf)>) {
    let mut done = 0;
    let mut copies = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    for (src, e) in work {
        let r = std::fs::metadata(src).map_err(|_| "drive not detected".to_string()).and_then(|_| {
            let new = make(src, e, None, &|out| {
                let _ = register(db, out, src);
            })?;
            register(db, &new, src).map_err(|e| e.to_string())?;
            Ok(new)
        });
        match r {
            Ok(new) => {
                done += 1;
                copies.push((src.clone(), new));
                made();
            }
            Err(e) => failed.push(format!("{}: {e}", src.file_name().unwrap_or_default().to_string_lossy())),
        }
    }
    let msg = match failed.first() {
        None if done == 1 => "Duplicated".into(),
        None => format!("Duplicated {}", tv_people::items(done)),
        Some(first) if failed.len() == 1 => format!("Couldn't duplicate {first}"),
        Some(first) => format!("Couldn't duplicate {}, first {first}", tv_people::items(failed.len() as u32)),
    };
    (msg, copies)
}

impl App {
    /// Ctrl+D: duplicate the viewer's item in the background; it slides into
    /// the filmstrip right after the original once written.
    pub(super) fn duplicate(&mut self) {
        let Some(src) = self.current().cloned() else { return };
        if self.is_missing(&src) {
            self.toast("Drive not detected");
            return;
        }
        if self.edit.is_some() {
            self.leave_edit();
        }
        let e = self.edits.get(&src);
        let size = if tv_video::is_video_path(&src) {
            self.video.as_ref().filter(|_| self.vid_path.as_ref() == Some(&src)).and_then(|v| v.state().video_size).map(|[w, h]| Vec2::new(w as f32, h as f32))
        } else if crate::grid::is_gif(&src) {
            self.media_size(&src)
        } else {
            None
        };
        let db = self.data_dir.join("library.db");
        self.toast(if e.is_none() { "Duplicating..." } else { "Saving a copy with your edits..." });
        let step = self.history.reserve();
        self.later(move || {
            let r = make(&src, &e, size, &|out| {
                let _ = register(&db, out, &src);
            });
            // it joins the filmstrip after its original
            Box::new(move |app: &mut App| match r {
                Err(e) => {
                    app.history.drop_step(step);
                    app.toast(format!("Couldn't duplicate: {e}"));
                }
                Ok(out) => {
                    app.mark_derived(&out, &src, 0);
                    if app.mode == Mode::Viewer {
                        app.insert_after(&src, out.clone());
                    }
                    app.toast_filled(step, "Duplicated", Undo::Made { what: "Duplicated", made: vec![(src, out)], gone: Vec::new(), snap: Vec::new() });
                }
            })
        });
    }

    /// Duplicate a selection: one after another on a worker, one toast.
    pub(super) fn duplicate_items(&mut self, items: Vec<MediaRef>) {
        if items.is_empty() {
            return;
        }
        let work: Vec<(PathBuf, Edit)> = items.into_iter().map(|m| (m.path.clone(), self.edits.get(&m.path))).collect();
        let (ctx, reload) = (self.ctx.clone(), self.lib_tx.clone());
        let db = self.data_dir.join("library.db");
        self.toast("Duplicating...");
        let step = self.history.reserve();
        self.later(move || {
            let (msg, made) = duplicate_all(&db, &work, &|| {
                let _ = reload.send(());
                ctx.request_repaint();
            });
            // the whole selection is one step
            Box::new(move |app: &mut App| {
                if made.is_empty() {
                    app.history.drop_step(step);
                    app.toast(msg);
                } else {
                    app.toast_filled(step, msg, Undo::Made { what: "Duplicated", made, gone: Vec::new(), snap: Vec::new() });
                }
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_edit_keeps_every_pixel() {
        let dir = std::env::temp_dir().join(format!("tv-dup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.png");
        let mut img = image::RgbaImage::new(4, 2);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgba([x as u8 * 60, y as u8 * 100, 7, 255]);
        }
        img.save(&p).unwrap();
        // a quarter turn: 2 x 4, the source's bottom-left at the top-left
        let e = Edit { quarter: 1, ..Edit::default() };
        let out = bake_photo(&p, &e, None).unwrap();
        assert_eq!(out.dimensions(), (2, 4));
        assert_eq!(out.get_pixel(0, 0).0, [0, 100, 7, 255]);
        assert_eq!(out.get_pixel(1, 3).0, [180, 0, 7, 255]);
        // mirrored: the right column first
        let e = Edit { flip: true, ..Edit::default() };
        let out = bake_photo(&p, &e, None).unwrap();
        assert_eq!(out.get_pixel(0, 0).0, [180, 0, 7, 255]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filter_for_a_turned_crop() {
        let e = Edit { quarter: 1, crop: [0.0, 0.0, 0.5, 1.0], ..Edit::default() };
        assert_eq!(video_filter(&e, 1920.0, 1080.0), "transpose=1,crop=540:1920:0:0");
    }
}

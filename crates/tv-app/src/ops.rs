//! File operations that change the user's files: rotate and delete.

use std::path::{Path, PathBuf};
use tv_core::{files, jpeg_orient};

pub enum Turn {
    Cw,
    Ccw,
}

/// What the file really is, from its first bytes (Takeout has .png files that are JPEGs).
fn sniff(p: &Path) -> anyhow::Result<[u8; 16]> {
    use std::io::Read;
    let mut b = [0u8; 16];
    let mut f = std::fs::File::open(p)?;
    let _ = f.read(&mut b)?;
    Ok(b)
}

/// How a file can be turned, decided from its first bytes (never the extension).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RotateKind {
    Jpeg,
    Webp,
    Heif,
    Mp4,
    /// GIF: every frame turned, palettes and timing kept.
    Gif,
    /// PNG: its pixels turned exactly as stored (same colour type, depth,
    /// palette and colour profile), so it stays about the same size.
    Png,
    /// BMP/TIFF: lossless formats, re-encoded rotated.
    Reencode(image::ImageFormat),
}

pub fn rotate_kind(p: &Path) -> anyhow::Result<RotateKind> {
    let b = sniff(p)?;
    if b[0] == 0xFF && b[1] == 0xD8 {
        return Ok(RotateKind::Jpeg);
    }
    if &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return Ok(RotateKind::Webp);
    }
    if &b[4..8] == b"ftyp" || &b[4..8] == b"moov" || &b[4..8] == b"wide" || &b[4..8] == b"mdat" {
        let brand = &b[8..12];
        if matches!(brand, b"avif" | b"avis") {
            anyhow::bail!("Rotating AVIF photos isn't supported yet");
        }
        if matches!(brand, b"heic" | b"heix" | b"mif1" | b"msf1" | b"heim" | b"heis" | b"hevc" | b"hevx") {
            return Ok(RotateKind::Heif);
        }
        return Ok(RotateKind::Mp4);
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return Ok(RotateKind::Gif);
    }
    if b.starts_with(&[0x89, b'P', b'N', b'G']) {
        return Ok(RotateKind::Png);
    }
    match image::guess_format(&b) {
        Ok(f @ (image::ImageFormat::Bmp | image::ImageFormat::Tiff)) => Ok(RotateKind::Reencode(f)),
        Ok(f) => anyhow::bail!("Rotating {f:?} files isn't supported yet"),
        Err(_) => anyhow::bail!("Unrecognised file type"),
    }
}

/// Lossless quarter turn. JPEG and WebP get their EXIF orientation changed,
/// HEIC its `irot` property, MP4/MOV their display matrix (no pixel data is
/// touched); PNG/BMP/TIFF are lossless anyway and are re-encoded rotated.
pub fn rotate(p: &Path, turn: Turn) -> anyhow::Result<()> {
    let cw = matches!(turn, Turn::Cw);
    // a snap's text and stickers turn with it, or neither does
    let Some(over) = tv_core::snapchat::overlay_of(p).filter(|o| o.is_file()) else { return rotate_file(p, cw) };
    rotate_file(&over, cw).map_err(|e| anyhow::anyhow!("its text and stickers can't be turned ({e})"))?;
    rotate_file(p, cw).inspect_err(|_| {
        let _ = rotate_file(&over, !cw);
    })
}

fn rotate_file(p: &Path, cw: bool) -> anyhow::Result<()> {
    let orient = if cw { jpeg_orient::rotate_cw } else { jpeg_orient::rotate_ccw };
    let fmt = match rotate_kind(p)? {
        RotateKind::Jpeg => {
            jpeg_orient::update(p, orient)?;
            return Ok(());
        }
        RotateKind::Webp => {
            tv_core::webp_orient::update(p, orient)?;
            return Ok(());
        }
        RotateKind::Heif => {
            // the rewritten copy must still decode before it replaces the original
            tv_core::heif_orient::rotate_verified(p, cw, |tmp| {
                tv_video::decode_heif(tmp, Some(64)).map(|_| ()).map_err(|e| anyhow::anyhow!(e))
            })?;
            return Ok(());
        }
        RotateKind::Mp4 => {
            tv_core::mp4::rotate(p, cw)?;
            return Ok(());
        }
        RotateKind::Gif => return write_via_tmp(p, |tmp| rotate_gif(p, tmp, cw)),
        RotateKind::Png => return write_via_tmp(p, |tmp| rotate_png(p, tmp, cw)),
        RotateKind::Reencode(f) => f,
    };
    let img = image::ImageReader::open(p)?.with_guessed_format()?.decode()?;
    let img = if cw { img.rotate90() } else { img.rotate270() };
    let tmp = p.with_file_name(format!("{}.tvtmp", p.file_name().unwrap_or_default().to_string_lossy()));
    if let Err(e) = img.save_with_format(&tmp, fmt) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    std::fs::rename(&tmp, p)?;
    Ok(())
}

/// Write the turned copy beside the file, then swap it in.
fn write_via_tmp(p: &Path, write: impl FnOnce(&Path) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let tmp = p.with_file_name(format!("{}.tvtmp", p.file_name().unwrap_or_default().to_string_lossy()));
    if let Err(e) = write(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, p)?;
    Ok(())
}

/// A `w`x`h` buffer of `bpp`-byte pixels, turned a quarter (it comes out `h`x`w`).
fn turn_pixels(src: &[u8], w: usize, h: usize, bpp: usize, cw: bool) -> Vec<u8> {
    let mut out = vec![0u8; src.len()];
    // out is h wide, w tall
    for ny in 0..w {
        for nx in 0..h {
            let (x, y) = if cw { (ny, h - 1 - nx) } else { (w - 1 - ny, nx) };
            let s = (y * w + x) * bpp;
            let d = (ny * h + nx) * bpp;
            out[d..d + bpp].copy_from_slice(&src[s..s + bpp]);
        }
    }
    out
}

fn rotate_png(p: &Path, out: &Path, cw: bool) -> anyhow::Result<()> {
    let mut dec = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(p)?));
    dec.set_transformations(png::Transformations::IDENTITY);
    let mut reader = dec.read_info()?;
    let info = reader.info().clone();
    if info.animation_control.is_some() {
        anyhow::bail!("Rotating animated PNGs isn't supported yet");
    }
    let mut buf = vec![0u8; reader.output_buffer_size().ok_or_else(|| anyhow::anyhow!("PNG too large"))?];
    let frame = reader.next_frame(&mut buf)?;
    let (w, h, line) = (frame.width as usize, frame.height as usize, frame.line_size);
    let bits = info.bits_per_pixel();
    let turned = if bits >= 8 {
        let bpp = bits / 8;
        let mut packed = Vec::with_capacity(w * h * bpp);
        for row in buf.chunks(line).take(h) {
            packed.extend_from_slice(&row[..w * bpp]);
        }
        turn_pixels(&packed, w, h, bpp, cw)
    } else {
        // 1/2/4-bit: one byte per pixel to turn, packed again after (rows start on a byte)
        let mask = (1u16 << bits) as u8 - 1;
        let mut px = Vec::with_capacity(w * h);
        for row in buf.chunks(line).take(h) {
            for x in 0..w {
                let bit = x * bits;
                px.push((row[bit / 8] >> (8 - bits - bit % 8)) & mask);
            }
        }
        let t = turn_pixels(&px, w, h, 1, cw);
        let (nw, nh) = (h, w);
        let nline = (nw * bits).div_ceil(8);
        let mut packed = vec![0u8; nline * nh];
        for y in 0..nh {
            for x in 0..nw {
                let bit = x * bits;
                packed[y * nline + bit / 8] |= t[y * nw + x] << (8 - bits - bit % 8);
            }
        }
        packed
    };
    let mut ninfo = info;
    ninfo.width = h as u32;
    ninfo.height = w as u32;
    ninfo.interlaced = false;
    if let Some(d) = ninfo.pixel_dims.as_mut() {
        std::mem::swap(&mut d.xppu, &mut d.yppu);
    }
    let file = std::io::BufWriter::new(std::fs::File::create(out)?);
    let mut enc = png::Encoder::with_info(file, ninfo)?;
    enc.set_compression(png::Compression::High);
    let mut wr = enc.write_header()?;
    wr.write_image_data(&turned)?;
    wr.finish()?;
    Ok(())
}

fn rotate_gif(p: &Path, out: &Path, cw: bool) -> anyhow::Result<()> {
    let mut opts = gif::DecodeOptions::new();
    opts.set_color_output(gif::ColorOutput::Indexed);
    opts.set_memory_limit(gif::MemoryLimit::Unlimited);
    let mut dec = opts.read_info(std::io::BufReader::new(std::fs::File::open(p)?))?;
    let (cw_, ch) = (dec.width(), dec.height());
    let global = dec.global_palette().map(|g| g.to_vec()).unwrap_or_default();
    let repeat = dec.repeat();
    let file = std::io::BufWriter::new(std::fs::File::create(out)?);
    let mut enc = gif::Encoder::new(file, ch, cw_, &global)?;
    enc.set_repeat(repeat)?;
    while let Some(f) = dec.read_next_frame()? {
        let mut nf = f.clone();
        let (l, t, w, h) = (f.left, f.top, f.width, f.height);
        // where the frame's box lands on the turned canvas
        if cw {
            nf.left = ch.saturating_sub(t + h);
            nf.top = l;
        } else {
            nf.left = t;
            nf.top = cw_.saturating_sub(l + w);
        }
        nf.width = h;
        nf.height = w;
        nf.interlaced = false;
        nf.buffer = std::borrow::Cow::Owned(turn_pixels(&f.buffer, w as usize, h as usize, 1, cw));
        enc.write_frame(&nf)?;
    }
    Ok(())
}
/// Thumbnails are keyed on size + mtime in whole seconds. Rotating twice
/// within a second (same size) would reuse the first rotation's thumbnail,
/// so make sure the mtime's second moves on after every write.
pub fn bump_mtime(p: &Path, before: Option<std::time::SystemTime>) {
    let secs = |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let Some(before) = before else { return };
    let Ok(now) = std::fs::metadata(p).and_then(|m| m.modified()) else { return };
    if secs(now) <= secs(before) {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs(before) + 1);
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(p) {
            let _ = f.set_modified(t);
        }
    }
}

/// Send the file (and its Takeout sidecar, if no other file uses it) to the Recycle Bin.
pub fn delete(p: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut gone = vec![p.to_path_buf()];
    gone.extend(files::companions(p));
    trash::delete_all(&gone)?;
    Ok(gone)
}

/// Undo a [`delete`]: put the files back from the Recycle Bin (the newest
/// deletion of each path).
pub fn restore(gone: &[PathBuf]) -> anyhow::Result<()> {
    // fast: straight out of the drive's $Recycle.Bin (listing the whole bin
    // through the shell takes ages when it is full)
    let left = restore_direct(gone);
    if left.is_empty() {
        return Ok(());
    }
    restore_shell(&left)
}

/// One $I record: (original path, deleted at, the $R item beside it).
fn read_info(i_file: &Path) -> Option<(PathBuf, u64, PathBuf)> {
    let b = std::fs::read(i_file).ok()?;
    if b.len() < 24 {
        return None;
    }
    let ver = u64::from_le_bytes(b[0..8].try_into().ok()?);
    let when = u64::from_le_bytes(b[16..24].try_into().ok()?);
    let units: Vec<u16> = match ver {
        2 if b.len() >= 28 => {
            let n = u32::from_le_bytes(b[24..28].try_into().ok()?) as usize;
            b.get(28..28 + n * 2)?.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect()
        }
        1 => b.get(24..24 + 520)?.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect(),
        _ => return None,
    };
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    let orig = PathBuf::from(String::from_utf16_lossy(&units[..end]));
    let name = i_file.file_name()?.to_string_lossy().into_owned();
    let r = i_file.with_file_name(format!("$R{}", name.get(2..)?));
    Some((orig, when, r))
}

/// Move what it can back from $Recycle.Bin; returns the paths it couldn't.
fn restore_direct(gone: &[PathBuf]) -> Vec<PathBuf> {
    use std::collections::HashMap;
    let key = |p: &Path| p.to_string_lossy().to_lowercase();
    let want: std::collections::HashSet<String> = gone.iter().map(|p| key(p)).collect();
    // newest record per original path
    let mut found: HashMap<String, (u64, PathBuf, PathBuf)> = HashMap::new();
    let mut roots: Vec<PathBuf> = gone.iter().filter_map(|p| p.ancestors().last().map(Path::to_path_buf)).collect();
    roots.sort();
    roots.dedup();
    for root in roots {
        let Ok(sids) = std::fs::read_dir(root.join("$Recycle.Bin")) else { continue };
        for sid in sids.flatten() {
            let Ok(rd) = std::fs::read_dir(sid.path()) else { continue };
            for e in rd.flatten() {
                if !e.file_name().to_string_lossy().starts_with("$I") {
                    continue;
                }
                let Some((orig, when, r)) = read_info(&e.path()) else { continue };
                let k = key(&orig);
                if want.contains(&k) && found.get(&k).is_none_or(|(w, _, _)| when > *w) {
                    found.insert(k, (when, r, e.path()));
                }
            }
        }
    }
    let mut left = Vec::new();
    for g in gone {
        match found.get(&key(g)) {
            Some((_, r, i)) if !g.exists() && std::fs::rename(r, g).is_ok() => {
                let _ = std::fs::remove_file(i);
            }
            _ => left.push(g.clone()),
        }
    }
    left
}

fn restore_shell(gone: &[PathBuf]) -> anyhow::Result<()> {
    use trash::os_limited;
    let items = os_limited::list()?;
    let mut pick: Vec<trash::TrashItem> = Vec::new();
    for g in gone {
        let best = items
            .iter()
            .filter(|i| i.original_path() == *g)
            .max_by_key(|i| i.time_deleted)
            .cloned();
        match best {
            Some(i) => pick.push(i),
            None => anyhow::bail!("{} is no longer in the Recycle Bin", g.file_name().unwrap_or_default().to_string_lossy()),
        }
    }
    os_limited::restore_all(pick)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageDecoder;

    fn dims_oriented(p: &Path) -> (u32, u32) {
        let mut d = image::ImageReader::open(p).unwrap().with_guessed_format().unwrap().into_decoder().unwrap();
        let o = d.orientation().unwrap();
        let mut img = image::DynamicImage::from_decoder(d).unwrap();
        img.apply_orientation(o);
        (img.width(), img.height())
    }

    #[test]
    fn real_jpeg_rotates_losslessly() {
        let p = std::env::temp_dir().join(format!("tvrot-{}.jpg", std::process::id()));
        image::RgbImage::from_fn(40, 20, |x, _| image::Rgb([x as u8 * 6, 0, 0])).save(&p).unwrap();
        let before = std::fs::read(&p).unwrap();
        rotate(&p, Turn::Cw).unwrap();
        assert_eq!(dims_oriented(&p), (20, 40));
        rotate(&p, Turn::Cw).unwrap();
        assert_eq!(dims_oriented(&p), (40, 20));
        rotate(&p, Turn::Ccw).unwrap();
        assert_eq!(dims_oriented(&p), (20, 40));
        // entropy-coded data is byte-identical
        let after = std::fs::read(&p).unwrap();
        let sos = |b: &[u8]| b.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
        assert_eq!(&before[sos(&before)..], &after[sos(&after)..]);
    }

    #[test]
    fn jpeg_named_png_rotates() {
        let d = std::env::temp_dir().join(format!("tvrot-fake-{}.jpg", std::process::id()));
        image::RgbImage::from_fn(40, 20, |x, _| image::Rgb([x as u8 * 6, 0, 0])).save(&d).unwrap();
        let p = d.with_extension("png");
        std::fs::rename(&d, &p).unwrap();
        rotate(&p, Turn::Cw).unwrap();
        assert_eq!(dims_oriented(&p), (20, 40));
        let _ = std::fs::remove_file(&p);
    }

    /// Real iPhone HEIC (TV_TEST_HEIC), copied to temp: the original is
    /// never touched.
    fn real_heic_copy() -> Option<PathBuf> {
        let src: PathBuf = std::env::var_os("TV_TEST_HEIC")?.into();
        let p = std::env::temp_dir().join(format!("tvrot-real-{}.heic", std::process::id()));
        std::fs::copy(src, &p).ok()?;
        Some(p)
    }

    #[test]
    fn real_heic_rotates_losslessly_and_decodes() {
        let Some(p) = real_heic_copy() else { return };
        assert_eq!(rotate_kind(&p).unwrap(), RotateKind::Heif);
        let before = std::fs::read(&p).unwrap();
        let dims = |p: &Path| {
            let f = tv_video::decode_heif(p, None).unwrap();
            (f.width, f.height)
        };
        let (w, h) = dims(&p);
        assert!(w.max(h) > 1000, "full-resolution decode, got {w}x{h}");
        rotate(&p, Turn::Cw).unwrap();
        assert_eq!(dims(&p), (h, w));
        rotate(&p, Turn::Cw).unwrap();
        assert_eq!(dims(&p), (w, h));
        rotate(&p, Turn::Ccw).unwrap();
        rotate(&p, Turn::Ccw).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), before);
        // The path for files with no irot of their own: a new property is
        // appended and every offset after it shifts. It must still decode.
        let out = tv_core::heif_orient::rotated_with_new_irot(&before, true).unwrap();
        assert_eq!(out.len(), before.len() + 9);
        std::fs::write(&p, &out).unwrap();
        assert_eq!(dims(&p), (h, w));
        let out = tv_core::heif_orient::rotated_with_new_irot(&out, true).unwrap();
        std::fs::write(&p, &out).unwrap();
        assert_eq!(dims(&p), (w, h));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn delete_then_undo() {
        let p = std::env::temp_dir().join(format!("tvdel-{}.jpg", std::process::id()));
        std::fs::write(&p, b"not really a jpeg").unwrap();
        let gone = delete(&p).unwrap();
        assert!(!p.exists());
        restore(&gone).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"not really a jpeg");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn webp_rotates_losslessly() {
        let p = std::env::temp_dir().join(format!("tvrot-{}.webp", std::process::id()));
        image::RgbaImage::from_fn(40, 20, |x, _| image::Rgba([x as u8 * 6, 0, 0, 255])).save(&p).unwrap();
        rotate(&p, Turn::Cw).unwrap();
        assert_eq!(dims_oriented(&p), (20, 40));
        rotate(&p, Turn::Cw).unwrap();
        assert_eq!(dims_oriented(&p), (40, 20));
        rotate(&p, Turn::Ccw).unwrap();
        assert_eq!(dims_oriented(&p), (20, 40));
        let _ = std::fs::remove_file(&p);
    }
}

#[cfg(test)]
mod rot_tests {
    use super::*;

    #[test]
    fn png_and_gif_turn_exactly() {
        let dir = std::env::temp_dir().join(format!("tvrot{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // PNG, RGB 8-bit: 3x2
        let img = image::RgbImage::from_fn(3, 2, |x, y| image::Rgb([x as u8 * 50, y as u8 * 100, 7]));
        let p = dir.join("a.png");
        img.save(&p).unwrap();
        rotate(&p, Turn::Cw).unwrap();
        let r = image::open(&p).unwrap().to_rgb8();
        assert_eq!(r.dimensions(), (2, 3));
        assert_eq!(r, image::imageops::rotate90(&img));
        rotate(&p, Turn::Ccw).unwrap();
        assert_eq!(image::open(&p).unwrap().to_rgb8(), img);
        // 1-bit grayscale 5x3
        let g = dir.join("b.png");
        {
            let mut e = png::Encoder::new(std::io::BufWriter::new(std::fs::File::create(&g).unwrap()), 5, 3);
            e.set_color(png::ColorType::Grayscale);
            e.set_depth(png::BitDepth::One);
            let mut w = e.write_header().unwrap();
            w.write_image_data(&[0b10100000, 0b01000000, 0b00001000]).unwrap();
        }
        let before = image::open(&g).unwrap().to_luma8();
        rotate(&g, Turn::Cw).unwrap();
        assert_eq!(image::open(&g).unwrap().to_luma8(), image::imageops::rotate90(&before));
        // GIF, 2 frames, 4x2
        let gp = dir.join("c.gif");
        {
            let mut e = gif::Encoder::new(std::fs::File::create(&gp).unwrap(), 4, 2, &[0, 0, 0, 255, 255, 255]).unwrap();
            for k in 0..2u8 {
                let mut f = gif::Frame::default();
                f.width = 4;
                f.height = 2;
                f.buffer = std::borrow::Cow::Owned(vec![k, 1 - k, 0, 1, 1, 0, 0, k]);
                e.write_frame(&f).unwrap();
            }
        }
        let first = image::open(&gp).unwrap().to_rgba8();
        rotate(&gp, Turn::Cw).unwrap();
        assert_eq!(image::open(&gp).unwrap().to_rgba8(), image::imageops::rotate90(&first));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

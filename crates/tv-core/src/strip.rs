//! Copies of photos and videos made to share: what the file says about
//! where, when and with what it was taken (EXIF, GPS, XMP with its face
//! regions, comments, QuickTime metadata, file times) is taken out; the
//! picture itself is never re-encoded. The original is only read.

use anyhow::{bail, ensure, Context};
use std::path::Path;

/// Writes `src` to `out` without its metadata. Formats with nothing to
/// strip (GIF, BMP) are copied as they are; Err for any it can't clean.
pub fn copy_stripped(src: &Path, out: &Path) -> anyhow::Result<()> {
    let ext = src.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if crate::mp4::is_mp4_family(src) {
        std::fs::copy(src, out).context("copy")?;
        return strip_mp4_in_place(out).inspect_err(|_| {
            let _ = std::fs::remove_file(out);
        });
    }
    let b = std::fs::read(src).context("read")?;
    let clean = if b.starts_with(&[0xFF, 0xD8]) {
        jpeg(&b)?
    } else if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        png(&b)?
    } else if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        webp(&b)?
    } else if matches!(ext.as_str(), "heic" | "heif" | "avif" | "hif") && b.get(4..8) == Some(b"ftyp") {
        heif(&b)?
    } else if b.starts_with(b"GIF8") || b.starts_with(b"BM") {
        b
    } else {
        bail!("can't remove the details of a .{ext} file");
    };
    std::fs::write(out, clean).context("write")?;
    Ok(())
}

/// The TIFF block of a JPEG's EXIF: only its orientation, so the copy
/// still shows upright.
fn orientation_tiff(o: u16) -> Vec<u8> {
    let mut v = b"II*\0".to_vec();
    v.extend_from_slice(&8u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&0x0112u16.to_le_bytes());
    v.extend_from_slice(&3u16.to_le_bytes());
    v.extend_from_slice(&1u32.to_le_bytes());
    v.extend_from_slice(&o.to_le_bytes());
    v.extend_from_slice(&[0, 0]);
    v.extend_from_slice(&0u32.to_le_bytes());
    v
}

/// EXIF orientation in a TIFF block (`b[base..]`).
fn orientation(b: &[u8], base: usize) -> Option<u16> {
    let le = match b.get(base..base + 2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_ = |o: usize| b.get(base + o..base + o + 2).map(|s| if le { u16::from_le_bytes([s[0], s[1]]) } else { u16::from_be_bytes([s[0], s[1]]) });
    let u32_ = |o: usize| b.get(base + o..base + o + 4).map(|s| if le { u32::from_le_bytes([s[0], s[1], s[2], s[3]]) } else { u32::from_be_bytes([s[0], s[1], s[2], s[3]]) });
    let ifd = u32_(4)? as usize;
    let n = u16_(ifd)? as usize;
    (0..n.min(512)).find_map(|k| {
        let off = ifd + 2 + k * 12;
        (u16_(off)? == 0x0112).then(|| u16_(off + 8)).flatten()
    })
}

/// JPEG: keeps the picture's own segments (tables, frame, scans), JFIF,
/// the colour profile and Adobe's colour marker; drops EXIF, XMP, IPTC,
/// comments, other APPn and anything after the picture (e.g. a second,
/// HDR picture carrying its own metadata).
fn jpeg(b: &[u8]) -> anyhow::Result<Vec<u8>> {
    ensure!(b.len() > 4 && b[0] == 0xFF && b[1] == 0xD8, "not a JPEG");
    let mut out = vec![0xFF, 0xD8];
    let mut orient = None;
    let mut exif_at = 2usize;
    let mut i = 2;
    loop {
        ensure!(i + 2 <= b.len(), "JPEG ends early");
        ensure!(b[i] == 0xFF, "corrupt JPEG marker at {i}");
        let m = b[i + 1];
        if m == 0xFF {
            i += 1;
            continue;
        }
        if m == 0xD9 {
            out.extend_from_slice(&[0xFF, 0xD9]);
            break;
        }
        if (0xD0..=0xD7).contains(&m) || m == 0x01 {
            out.extend_from_slice(&b[i..i + 2]);
            i += 2;
            continue;
        }
        ensure!(i + 4 <= b.len(), "JPEG ends early");
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        ensure!(len >= 2 && i + 2 + len <= b.len(), "corrupt JPEG segment");
        let seg = &b[i..i + 2 + len];
        let body = &seg[4..];
        let keep = match m {
            0xE0 => body.starts_with(b"JFIF\0") || body.starts_with(b"JFXX\0"),
            0xE1 => {
                if body.starts_with(b"Exif\0\0") && orient.is_none() {
                    orient = orientation(body, 6);
                }
                false
            }
            0xE2 => body.starts_with(b"ICC_PROFILE\0"),
            0xEE => true, // Adobe: how the colours are stored
            0xE3..=0xEF | 0xFE => false,
            _ => true,
        };
        if keep {
            out.extend_from_slice(seg);
            if m == 0xE0 {
                exif_at = out.len();
            }
        }
        i += 2 + len;
        if m == 0xDA {
            // the scan's data runs to the next marker that isn't a byte
            // stuffing (FF 00) or a restart (FF D0..D7)
            let s = i;
            while i + 1 < b.len() && !(b[i] == 0xFF && b[i + 1] != 0 && !(0xD0..=0xD7).contains(&b[i + 1])) {
                i += 1;
            }
            ensure!(i + 1 < b.len(), "JPEG ends in its picture data");
            out.extend_from_slice(&b[s..i]);
        }
    }
    if let Some(o) = orient.filter(|o| *o != 1 && *o <= 8) {
        let t = orientation_tiff(o);
        let mut seg = vec![0xFF, 0xE1];
        seg.extend_from_slice(&((2 + 6 + t.len()) as u16).to_be_bytes());
        seg.extend_from_slice(b"Exif\0\0");
        seg.extend_from_slice(&t);
        out.splice(exif_at..exif_at, seg);
    }
    Ok(out)
}

/// PNG: drops text, EXIF and time chunks.
fn png(b: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = b[..8].to_vec();
    let mut i = 8;
    while i + 12 <= b.len() {
        let len = u32::from_be_bytes(b[i..i + 4].try_into().unwrap()) as usize;
        let end = i + 12 + len;
        ensure!(end <= b.len(), "corrupt PNG chunk");
        let ty = &b[i + 4..i + 8];
        if !matches!(ty, b"eXIf" | b"tEXt" | b"zTXt" | b"iTXt" | b"tIME") {
            out.extend_from_slice(&b[i..end]);
        }
        i = end;
        if ty == b"IEND" {
            break;
        }
    }
    Ok(out)
}

/// WebP: drops the EXIF and XMP chunks (and their flags).
fn webp(b: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = b"RIFF\0\0\0\0WEBP".to_vec();
    let mut i = 12;
    while i + 8 <= b.len() {
        let len = u32::from_le_bytes(b[i + 4..i + 8].try_into().unwrap()) as usize;
        let end = (i + 8 + len + (len & 1)).min(b.len());
        ensure!(i + 8 + len <= b.len(), "corrupt WebP chunk");
        let id = &b[i..i + 4];
        if id == b"VP8X" && len >= 1 {
            let at = out.len();
            out.extend_from_slice(&b[i..end]);
            out[at + 8] &= !(0x08 | 0x04);
        } else if id != b"EXIF" && id != b"XMP " {
            out.extend_from_slice(&b[i..end]);
        }
        i = end;
    }
    let size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    Ok(out)
}

/// HEIC / AVIF: the Exif item becomes an empty EXIF (keeping only its
/// orientation) and XMP items blank, both in place: nothing moves, so
/// every offset in the file stays right.
fn heif(b: &[u8]) -> anyhow::Result<Vec<u8>> {
    let ranges = crate::heif_orient::metadata_ranges(b)?;
    let mut out = b.to_vec();
    for r in ranges {
        let s = &b[r.clone()];
        let blank: Vec<u8> = if looks_exif(s) {
            // Exif item: 4-byte offset to the TIFF header, then the TIFF
            let hdr = u32::from_be_bytes(s[0..4].try_into().unwrap()) as usize;
            let mut t = 4 + hdr;
            if s.get(t..t + 6) == Some(b"Exif\0\0") {
                t += 6;
            }
            let o = orientation(s, t).filter(|o| *o != 1 && *o <= 8);
            let mut v = 0u32.to_be_bytes().to_vec();
            v.extend(orientation_tiff(o.unwrap_or(1)));
            if o.is_none() {
                // no entries at all
                v.truncate(4 + 8);
                v.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
            }
            v
        } else {
            // XMP: an empty packet, padded with spaces as XMP allows
            b"<x:xmpmeta xmlns:x='adobe:ns:meta/'/>".to_vec()
        };
        let d = &mut out[r];
        if blank.len() <= d.len() {
            d[..blank.len()].copy_from_slice(&blank);
            let pad = if blank.first() == Some(&b'<') { b' ' } else { 0 };
            d[blank.len()..].fill(pad);
        } else {
            d.fill(0);
        }
    }
    Ok(out)
}

/// An Exif item (rather than XMP text).
fn looks_exif(s: &[u8]) -> bool {
    if s.len() < 12 {
        return false;
    }
    let hdr = u32::from_be_bytes(s[0..4].try_into().unwrap()) as usize;
    let mut t = 4 + hdr;
    if s.get(t..t + 6) == Some(b"Exif\0\0") {
        t += 6;
    }
    matches!(s.get(t..t + 2), Some(b"II") | Some(b"MM"))
}

/// MP4 / MOV, in place on a copy: user data and metadata boxes (place,
/// device, software, XMP) become `free` boxes of the same size, and the
/// creation and modification times are zeroed. The picture and sound are
/// left byte for byte.
pub fn strip_mp4_in_place(p: &Path) -> anyhow::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    const XMP_UUID: [u8; 16] = [0xBE, 0x7A, 0xCF, 0xCB, 0x97, 0xA9, 0x42, 0xE8, 0x9C, 0x71, 0x99, 0x94, 0x91, 0xE3, 0xAF, 0xAC];
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(p)?;
    let len = f.metadata()?.len();
    let mut pos = 0u64;
    let mut moov = false;
    while pos + 8 <= len {
        f.seek(SeekFrom::Start(pos))?;
        let mut h = [0u8; 32];
        let n = f.read(&mut h)?;
        ensure!(n >= 8, "short box header");
        let mut size = u32::from_be_bytes(h[0..4].try_into().unwrap()) as u64;
        let mut hdr = 8u64;
        if size == 1 {
            size = u64::from_be_bytes(h[8..16].try_into().unwrap());
            hdr = 16;
        } else if size == 0 {
            size = len - pos;
        }
        ensure!(size >= hdr && pos + size <= len, "corrupt box");
        let ty: [u8; 4] = h[4..8].try_into().unwrap();
        match &ty {
            b"moov" => {
                ensure!(size <= 256 << 20, "metadata too large");
                let mut m = vec![0u8; (size - hdr) as usize];
                f.seek(SeekFrom::Start(pos + hdr))?;
                f.read_exact(&mut m)?;
                clean_container(&mut m, 0)?;
                f.seek(SeekFrom::Start(pos + hdr))?;
                f.write_all(&m)?;
                moov = true;
            }
            b"udta" | b"meta" => {
                f.seek(SeekFrom::Start(pos + 4))?;
                f.write_all(b"free")?;
            }
            b"uuid" if h.get(hdr as usize..hdr as usize + 16) == Some(&XMP_UUID[..]) => {
                f.seek(SeekFrom::Start(pos + 4))?;
                f.write_all(b"free")?;
            }
            _ => {}
        }
        pos += size;
    }
    ensure!(moov, "no moov box");
    f.flush()?;
    Ok(())
}

/// A `trak`'s handler type (`vide`, `soun`, `meta`…), `b` its body.
fn handler(b: &[u8]) -> Option<[u8; 4]> {
    let find = |b: &[u8], ty: &[u8; 4]| -> Option<std::ops::Range<usize>> {
        let mut i = 0;
        while i + 8 <= b.len() {
            let size = u32::from_be_bytes(b[i..i + 4].try_into().ok()?) as usize;
            if size < 8 || i + size > b.len() {
                return None;
            }
            if &b[i + 4..i + 8] == ty {
                return Some(i + 8..i + size);
            }
            i += size;
        }
        None
    };
    let mdia = find(b, b"mdia")?;
    let h = find(&b[mdia.clone()], b"hdlr")?;
    b[mdia.start + h.start + 8..].get(..4)?.try_into().ok()
}

/// Inside `moov` (and its `trak` / `mdia`): the boxes of `b` at depth `d`.
fn clean_container(b: &mut [u8], d: usize) -> anyhow::Result<()> {
    ensure!(d < 8, "boxes nested too deep");
    let mut i = 0usize;
    while i + 8 <= b.len() {
        let mut size = u32::from_be_bytes(b[i..i + 4].try_into().unwrap()) as usize;
        let mut hdr = 8;
        if size == 1 {
            ensure!(i + 16 <= b.len(), "short box");
            size = u64::from_be_bytes(b[i + 8..i + 16].try_into().unwrap()) as usize;
            hdr = 16;
        } else if size == 0 {
            size = b.len() - i;
        }
        ensure!(size >= hdr && i + size <= b.len(), "corrupt box");
        let ty: [u8; 4] = b[i + 4..i + 8].try_into().unwrap();
        let body = i + hdr..i + size;
        match &ty {
            b"udta" | b"meta" => b[i + 4..i + 8].copy_from_slice(b"free"),
            b"mvhd" | b"tkhd" | b"mdhd" => {
                // version 1: two 64-bit times; version 0: two 32-bit ones
                let s = body.start;
                let n = if b.get(s) == Some(&1) { 16 } else { 8 };
                if s + 4 + n <= body.end {
                    b[s + 4..s + 4 + n].fill(0);
                }
            }
            // a timed metadata track (an iPhone's detected faces, its
            // place over time): left out of the copy altogether
            b"trak" if handler(&b[body.clone()]) == Some(*b"meta") => b[i + 4..i + 8].copy_from_slice(b"free"),
            b"trak" | b"mdia" => clean_container(&mut b[body], d + 1)?,
            _ => {}
        }
        i += size;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(m: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![0xFF, m];
        v.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn jpeg_keeps_picture_and_orientation_only() {
        let mut exif = b"Exif\0\0".to_vec();
        exif.extend(orientation_tiff(6));
        exif.extend_from_slice(b"GPS secret");
        let mut j = vec![0xFF, 0xD8];
        j.extend(seg(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0"));
        j.extend(seg(0xE1, &exif));
        j.extend(seg(0xE1, b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta>faces</x:xmpmeta>"));
        j.extend(seg(0xE2, b"ICC_PROFILE\0\x01\x01colours"));
        j.extend(seg(0xFE, b"a comment"));
        j.extend(seg(0xDB, &[0; 65]));
        j.extend(seg(0xDA, &[1, 1, 0, 0, 63, 0]));
        j.extend_from_slice(&[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56]);
        j.extend_from_slice(&[0xFF, 0xD9]);
        j.extend_from_slice(b"trailing second picture with EXIF");
        let out = jpeg(&j).unwrap();
        let s = String::from_utf8_lossy(&out);
        assert!(!s.contains("secret") && !s.contains("faces") && !s.contains("comment") && !s.contains("trailing"));
        assert!(s.contains("ICC_PROFILE") && s.contains("JFIF"));
        assert!(out.ends_with(&[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56, 0xFF, 0xD9]));
        // the orientation survives, as a new EXIF after JFIF
        let at = out.windows(6).position(|w| w == b"Exif\0\0").unwrap();
        assert_eq!(orientation(&out, at + 6), Some(6));
        // stripping again changes nothing
        assert_eq!(jpeg(&out).unwrap(), out);
    }

    #[test]
    fn mp4_metadata_becomes_free() {
        fn bx(ty: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            v.extend_from_slice(ty);
            v.extend_from_slice(body);
            v
        }
        let mut mvhd = vec![0u8; 100];
        mvhd[4..12].copy_from_slice(&[9; 8]);
        let trak = bx(b"trak", &[bx(b"tkhd", &[0, 0, 0, 0, 7, 7, 7, 7, 7, 7, 7, 7, 1, 2]), bx(b"meta", b"loc")].concat());
        let moov = bx(b"moov", &[bx(b"mvhd", &mvhd), trak, bx(b"udta", b"\xA9xyz+24.8+067.0/")].concat());
        let file = [bx(b"ftyp", b"qt  "), moov, bx(b"mdat", b"frames")].concat();
        let dir = std::env::temp_dir().join(format!("tv-strip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.mov");
        std::fs::write(&p, &file).unwrap();
        strip_mp4_in_place(&p).unwrap();
        let out = std::fs::read(&p).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out.len(), file.len());
        let s = String::from_utf8_lossy(&out);
        assert!(!s.contains("udta") && !s.contains("meta") && s.contains("frames"));
        assert!(!out.windows(8).any(|w| w == [9; 8]) && !out.windows(8).any(|w| w == [7; 8]));
    }

    #[test]
    fn png_drops_text() {
        fn chunk(ty: &[u8; 4], d: &[u8]) -> Vec<u8> {
            let mut v = (d.len() as u32).to_be_bytes().to_vec();
            v.extend_from_slice(ty);
            v.extend_from_slice(d);
            v.extend_from_slice(&[0; 4]);
            v
        }
        let p = [b"\x89PNG\r\n\x1a\n".to_vec(), chunk(b"IHDR", &[0; 13]), chunk(b"tEXt", b"Location\0home"), chunk(b"IDAT", b"px"), chunk(b"IEND", b"")].concat();
        let out = png(&p).unwrap();
        assert!(!String::from_utf8_lossy(&out).contains("home") && out.len() == p.len() - 25);
    }
}

#[cfg(test)]
mod real_files {
    /// Strips each file listed in $TV_STRIP_FILES into $TV_STRIP_OUT and
    /// prints what EXIF is left. Run with --ignored --nocapture.
    #[test]
    #[ignore]
    fn strip_listed_files() {
        let (Ok(list), Ok(out)) = (std::env::var("TV_STRIP_FILES"), std::env::var("TV_STRIP_OUT")) else { return };
        for line in std::fs::read_to_string(list).unwrap().lines() {
            let p = std::path::Path::new(line.trim());
            let o = std::path::Path::new(&out).join(p.file_name().unwrap());
            let r = super::copy_stripped(p, &o);
            println!("{:?} {:?} before {:?} after {:?}", p.file_name().unwrap(), r, crate::exif::read(p).map(|e| e.gps), crate::exif::read(&o));
        }
    }
}

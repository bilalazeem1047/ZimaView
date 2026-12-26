//! Lossless JPEG rotation by editing the EXIF Orientation tag.
//! Pixels are never re-encoded. Common case: 2 bytes patched in place.

use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

const TAG_ORIENTATION: u16 = 0x0112;

/// Orientation after rotating the displayed image 90 degrees clockwise.
pub fn rotate_cw(o: u16) -> u16 {
    match o {
        1 => 6,
        6 => 3,
        3 => 8,
        8 => 1,
        2 => 7,
        7 => 4,
        4 => 5,
        5 => 2,
        _ => 6,
    }
}

pub fn rotate_ccw(o: u16) -> u16 {
    rotate_cw(rotate_cw(rotate_cw(o)))
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Tiff {
    /// Offset of the TIFF header within the file.
    base: usize,
    le: bool,
}

impl Tiff {
    fn u16(&self, b: &[u8], off: usize) -> Option<u16> {
        let s = b.get(self.base + off..self.base + off + 2)?;
        Some(if self.le { u16::from_le_bytes([s[0], s[1]]) } else { u16::from_be_bytes([s[0], s[1]]) })
    }
    fn u32(&self, b: &[u8], off: usize) -> Option<u32> {
        let s = b.get(self.base + off..self.base + off + 4)?;
        let a = [s[0], s[1], s[2], s[3]];
        Some(if self.le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) })
    }
    fn put16(&self, v: u16) -> [u8; 2] {
        if self.le { v.to_le_bytes() } else { v.to_be_bytes() }
    }
    fn put32(&self, v: u32) -> [u8; 4] {
        if self.le { v.to_le_bytes() } else { v.to_be_bytes() }
    }
}

#[derive(Debug, PartialEq)]
enum Found {
    /// Absolute file offset of the 2-byte orientation value, and current value.
    Tag { at: usize, value: u16 },
    /// Exif APP1 present but no orientation tag. `seg` = offset of the FF E1 marker.
    NoTag { seg: usize, seg_len: usize, tiff: Tiff },
    /// No Exif APP1. `insert_at` = where a new APP1 should go.
    NoExif { insert_at: usize },
}

fn scan(b: &[u8]) -> anyhow::Result<Found> {
    anyhow::ensure!(b.len() > 4 && b[0] == 0xFF && b[1] == 0xD8, "not a JPEG");
    let mut i = 2;
    let mut insert_at = 2;
    while i + 4 <= b.len() {
        anyhow::ensure!(b[i] == 0xFF, "corrupt JPEG marker at {i}");
        let marker = b[i + 1];
        if marker == 0xFF {
            i += 1;
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            break; // start of scan: no more metadata
        }
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        anyhow::ensure!(len >= 2 && i + 2 + len <= b.len(), "corrupt JPEG segment");
        if marker == 0xE0 {
            insert_at = i + 2 + len; // keep JFIF APP0 first
        }
        if marker == 0xE1 && b.get(i + 4..i + 10) == Some(b"Exif\0\0") {
            let base = i + 10;
            let le = match b.get(base..base + 2) {
                Some(b"II") => true,
                Some(b"MM") => false,
                _ => anyhow::bail!("bad TIFF header"),
            };
            let t = Tiff { base, le };
            let ifd0 = t.u32(b, 4).ok_or_else(|| anyhow::anyhow!("short exif"))? as usize;
            let n = t.u16(b, ifd0).ok_or_else(|| anyhow::anyhow!("short ifd"))? as usize;
            for e in 0..n {
                let off = ifd0 + 2 + e * 12;
                if t.u16(b, off) == Some(TAG_ORIENTATION) && t.u16(b, off + 2) == Some(3) {
                    let value = t.u16(b, off + 8).unwrap_or(1);
                    return Ok(Found::Tag { at: base + off + 8, value });
                }
            }
            return Ok(Found::NoTag { seg: i, seg_len: len, tiff: t });
        }
        i += 2 + len;
    }
    Ok(Found::NoExif { insert_at })
}

/// Camera "Make Model" from a JPEG's EXIF (IFD0 0x010F / 0x0110), e.g.
/// "Apple iPhone 12". The make is dropped when the model already names it.
pub fn camera(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut b = Vec::new();
    // EXIF (APP1) is near the start and at most 64 KB
    std::fs::File::open(path).ok()?.take(96 * 1024).read_to_end(&mut b).ok()?;
    if b.len() < 4 || b[0] != 0xFF || b[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i + 4 <= b.len() && b[i] == 0xFF {
        let marker = b[i + 1];
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        if marker == 0xE1 && b.get(i + 4..i + 10) == Some(b"Exif\0\0") {
            let base = i + 10;
            let le = match b.get(base..base + 2)? {
                b"II" => true,
                b"MM" => false,
                _ => return None,
            };
            let t = Tiff { base, le };
            let ifd0 = t.u32(&b, 4)? as usize;
            let n = t.u16(&b, ifd0)? as usize;
            let text = |tag: u16| -> Option<String> {
                (0..n.min(512)).find_map(|e| {
                    let off = ifd0 + 2 + e * 12;
                    if t.u16(&b, off)? != tag || t.u16(&b, off + 2)? != 2 {
                        return None;
                    }
                    let count = t.u32(&b, off + 4)? as usize;
                    // up to 4 bytes sit in the entry itself
                    let at = if count <= 4 { off + 8 } else { t.u32(&b, off + 8)? as usize };
                    let raw = b.get(base + at..base + at + count)?;
                    let s = String::from_utf8_lossy(raw).trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string();
                    (!s.is_empty()).then_some(s)
                })
            };
            return crate::mp4::device_name(text(0x010F), text(0x0110));
        }
        i += 2 + len;
    }
    None
}

/// Make / model from a TIFF block (`b[base..]` starts with II / MM).
pub fn tiff_camera(b: &[u8], base: usize) -> Option<String> {
    let le = match b.get(base..base + 2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let t = Tiff { base, le };
    let ifd0 = t.u32(b, 4)? as usize;
    let n = t.u16(b, ifd0)? as usize;
    let text = |tag: u16| -> Option<String> {
        (0..n.min(512)).find_map(|e| {
            let off = ifd0 + 2 + e * 12;
            if t.u16(b, off)? != tag || t.u16(b, off + 2)? != 2 {
                return None;
            }
            let count = t.u32(b, off + 4)? as usize;
            let at = if count <= 4 { off + 8 } else { t.u32(b, off + 8)? as usize };
            let raw = b.get(base + at..base + at + count)?;
            let s = String::from_utf8_lossy(raw).trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string();
            (!s.is_empty()).then_some(s)
        })
    };
    crate::mp4::device_name(text(0x010F), text(0x0110))
}

/// EXIF capture time: (the camera's local clock as if it were UTC, its UTC
/// offset in seconds from OffsetTimeOriginal / OffsetTime when recorded).
pub fn exif_time(path: &Path) -> Option<(i64, Option<i32>)> {
    use std::io::Read;
    let mut b = Vec::new();
    std::fs::File::open(path).ok()?.take(256 * 1024).read_to_end(&mut b).ok()?;
    if b.len() < 4 || b[0] != 0xFF || b[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i + 4 <= b.len() && b[i] == 0xFF {
        let marker = b[i + 1];
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        if marker == 0xE1 && b.get(i + 4..i + 10) == Some(b"Exif\0\0") {
            let base = i + 10;
            let le = match b.get(base..base + 2)? {
                b"II" => true,
                b"MM" => false,
                _ => return None,
            };
            let t = Tiff { base, le };
            let find = |ifd: usize, tag: u16| -> Option<(u16, u32, u32)> {
                let n = t.u16(&b, ifd)? as usize;
                (0..n.min(512)).find_map(|e| {
                    let off = ifd + 2 + e * 12;
                    (t.u16(&b, off)? == tag).then(|| Some((t.u16(&b, off + 2)?, t.u32(&b, off + 4)?, t.u32(&b, off + 8)?))).flatten()
                })
            };
            let ascii = |(ty, count, at): (u16, u32, u32)| -> Option<i64> {
                if ty != 2 || count < 19 {
                    return None;
                }
                let s = b.get(base + at as usize..base + at as usize + 19)?;
                parse_exif_time(std::str::from_utf8(s).ok()?)
            };
            // "+05:30" / "-04:00" (7 ASCII bytes with the NUL, stored out of line)
            let offset = |(ty, count, at): (u16, u32, u32)| -> Option<i32> {
                if ty != 2 || count < 6 {
                    return None;
                }
                let s = std::str::from_utf8(b.get(base + at as usize..base + at as usize + 6)?).ok()?;
                parse_offset(s)
            };
            let ifd0 = t.u32(&b, 4)? as usize;
            let exif = find(ifd0, 0x8769).map(|(_, _, off)| off as usize);
            let original = exif.and_then(|e| find(e, 0x9003)).and_then(ascii);
            let off = exif.and_then(|e| if original.is_some() { find(e, 0x9011) } else { find(e, 0x9010) }).and_then(offset);
            let off = off.or_else(|| exif.and_then(|e| find(e, 0x9010)).and_then(offset));
            let local = original.or_else(|| find(ifd0, 0x0132).and_then(ascii))?;
            return Some((local, off));
        }
        i += 2 + len;
    }
    None
}

/// "YYYY:MM:DD HH:MM:SS" to unix seconds.
pub(crate) fn parse_exif_time(s: &str) -> Option<i64> {
    let n = |r: std::ops::Range<usize>| s.get(r)?.trim().parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    if y < 1971 || !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    // days-from-civil (Howard Hinnant)
    let (yy, mm) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * mm + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se)
}

/// "+05:30" to seconds east of UTC.
pub(crate) fn parse_offset(s: &str) -> Option<i32> {
    let sign = match s.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let h: i32 = s.get(1..3)?.parse().ok()?;
    let m: i32 = s.get(4..6)?.parse().ok()?;
    (h <= 14 && m < 60).then_some(sign * (h * 3600 + m * 60))
}

#[test]
fn offsets_parse() {
    assert_eq!(parse_offset("+05:30"), Some(19_800));
    assert_eq!(parse_offset("-04:00"), Some(-14_400));
    assert_eq!(parse_offset("   :  "), None);
}

#[test]
fn exif_time_parses() {
    assert_eq!(parse_exif_time("2000:02:29 00:00:00"), Some(951_782_400));
    assert_eq!(parse_exif_time("0000:00:00 00:00:00"), None);
}

/// Current EXIF orientation (1 when absent).
pub fn read(path: &Path) -> anyhow::Result<u16> {
    let b = std::fs::read(path)?;
    Ok(match scan(&b)? {
        Found::Tag { value, .. } => value,
        _ => 1,
    })
}

/// Rewrites the file atomically (temp + rename) when the structure must change.
fn replace(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let tmp = path.with_extension("tvtmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(())
}

/// Set the orientation to `f(current)`. Returns the new value.
pub fn update(path: &Path, f: impl Fn(u16) -> u16) -> anyhow::Result<u16> {
    let b = std::fs::read(path)?;
    match scan(&b)? {
        Found::Tag { at, value } => {
            let new = f(value);
            let le = {
                // recover byte order from the value we read
                let raw = [b[at], b[at + 1]];
                u16::from_le_bytes(raw) == value && u16::from_be_bytes(raw) != value
            };
            let bytes = if le { new.to_le_bytes() } else { new.to_be_bytes() };
            let mut fh = OpenOptions::new().write(true).open(path)?;
            fh.seek(SeekFrom::Start(at as u64))?;
            fh.write_all(&bytes)?;
            fh.sync_all()?;
            Ok(new)
        }
        Found::NoTag { seg, seg_len, tiff } => {
            // Copy IFD0 to the end of the TIFF block with one more entry; old IFD0 becomes dead bytes.
            let new = f(1);
            let ifd0 = tiff.u32(&b, 4).unwrap() as usize;
            let n = tiff.u16(&b, ifd0).unwrap() as usize;
            let entries = &b[tiff.base + ifd0 + 2..tiff.base + ifd0 + 2 + n * 12];
            let next = &b[tiff.base + ifd0 + 2 + n * 12..tiff.base + ifd0 + 6 + n * 12];
            let seg_end = seg + 2 + seg_len;
            let mut tiff_block = b[tiff.base..seg_end].to_vec();
            if tiff_block.len() % 2 == 1 {
                tiff_block.push(0);
            }
            let new_ifd = tiff_block.len() as u32;
            let mut list: Vec<[u8; 12]> = entries.chunks(12).map(|c| c.try_into().unwrap()).collect();
            let mut e = [0u8; 12];
            e[0..2].copy_from_slice(&tiff.put16(TAG_ORIENTATION));
            e[2..4].copy_from_slice(&tiff.put16(3));
            e[4..8].copy_from_slice(&tiff.put32(1));
            e[8..10].copy_from_slice(&tiff.put16(new));
            list.push(e);
            list.sort_by_key(|e| if tiff.le { u16::from_le_bytes([e[0], e[1]]) } else { u16::from_be_bytes([e[0], e[1]]) });
            tiff_block.extend_from_slice(&tiff.put16(list.len() as u16));
            for e in &list {
                tiff_block.extend_from_slice(e);
            }
            tiff_block.extend_from_slice(next);
            tiff_block[4..8].copy_from_slice(&tiff.put32(new_ifd));
            let new_len = 2 + 6 + tiff_block.len();
            anyhow::ensure!(new_len <= 0xFFFF, "EXIF block too large to extend");
            let mut out = Vec::with_capacity(b.len() + 32);
            out.extend_from_slice(&b[..seg]);
            out.extend_from_slice(&[0xFF, 0xE1]);
            out.extend_from_slice(&(new_len as u16).to_be_bytes());
            out.extend_from_slice(b"Exif\0\0");
            out.extend_from_slice(&tiff_block);
            out.extend_from_slice(&b[seg_end..]);
            replace(path, &out)?;
            Ok(new)
        }
        Found::NoExif { insert_at } => {
            let new = f(1);
            let mut app1 = vec![0xFF, 0xE1, 0, 0];
            app1.extend_from_slice(b"Exif\0\0");
            app1.extend_from_slice(b"MM\0\x2A\0\0\0\x08"); // big endian, IFD0 at 8
            app1.extend_from_slice(&1u16.to_be_bytes());
            app1.extend_from_slice(&TAG_ORIENTATION.to_be_bytes());
            app1.extend_from_slice(&3u16.to_be_bytes());
            app1.extend_from_slice(&1u32.to_be_bytes());
            app1.extend_from_slice(&new.to_be_bytes());
            app1.extend_from_slice(&[0, 0]);
            app1.extend_from_slice(&0u32.to_be_bytes());
            let len = (app1.len() - 2) as u16;
            app1[2..4].copy_from_slice(&len.to_be_bytes());
            let mut out = Vec::with_capacity(b.len() + app1.len());
            out.extend_from_slice(&b[..insert_at]);
            out.extend_from_slice(&app1);
            out.extend_from_slice(&b[insert_at..]);
            replace(path, &out)?;
            Ok(new)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("tvjo-{}-{name}", std::process::id()));
        std::fs::write(&d, bytes).unwrap();
        d
    }

    // SOI, APP0 JFIF, (exif?), SOS, data, EOI
    fn jpeg(exif: Option<Vec<u8>>) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 16];
        v.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        if let Some(e) = exif {
            v.extend_from_slice(&[0xFF, 0xE1]);
            v.extend_from_slice(&((e.len() + 8) as u16).to_be_bytes());
            v.extend_from_slice(b"Exif\0\0");
            v.extend_from_slice(&e);
        }
        v.extend_from_slice(&[0xFF, 0xDA, 0, 2, 1, 2, 3, 0xFF, 0xD9]);
        v
    }

    fn tiff_le(entries: &[(u16, u16, u32, u32)]) -> Vec<u8> {
        let mut t = b"II\x2A\0\x08\0\0\0".to_vec();
        t.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, ty, n, v) in entries {
            t.extend_from_slice(&tag.to_le_bytes());
            t.extend_from_slice(&ty.to_le_bytes());
            t.extend_from_slice(&n.to_le_bytes());
            t.extend_from_slice(&v.to_le_bytes());
        }
        t.extend_from_slice(&0u32.to_le_bytes());
        t
    }

    #[test]
    fn camera_make_model() {
        // IFD0 at 8 with 2 entries (8+2+24+4 = 38): Make "Ab" inline, Model out of line at 38
        let mut e = tiff_le(&[(0x010F, 2, 3, u32::from_le_bytes(*b"Ab  ")), (0x0110, 2, 8, 38)]);
        e.extend_from_slice(b"Phone 7 ");
        let p = tmp("cam.jpg", &jpeg(Some(e)));
        assert_eq!(camera(&p).as_deref(), Some("Ab Phone 7"));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn group_table_cycles() {
        for o in 1..=8 {
            assert_eq!(rotate_cw(rotate_cw(rotate_cw(rotate_cw(o)))), o);
            assert_eq!(rotate_ccw(rotate_cw(o)), o);
        }
    }

    #[test]
    fn patch_in_place_le() {
        let p = tmp("a.jpg", &jpeg(Some(tiff_le(&[(0x010F, 2, 4, 0), (0x0112, 3, 1, 1)]))));
        let before = std::fs::read(&p).unwrap().len();
        assert_eq!(update(&p, rotate_cw).unwrap(), 6);
        assert_eq!(read(&p).unwrap(), 6);
        assert_eq!(update(&p, rotate_cw).unwrap(), 3);
        assert_eq!(std::fs::read(&p).unwrap().len(), before);
        // scan data untouched
        assert!(std::fs::read(&p).unwrap().ends_with(&[0xFF, 0xDA, 0, 2, 1, 2, 3, 0xFF, 0xD9]));
    }

    #[test]
    fn add_tag_to_existing_exif() {
        let p = tmp("b.jpg", &jpeg(Some(tiff_le(&[(0x010F, 2, 4, 0x41424344), (0x8769, 4, 1, 26)]))));
        assert_eq!(read(&p).unwrap(), 1);
        assert_eq!(update(&p, rotate_ccw).unwrap(), 8);
        assert_eq!(read(&p).unwrap(), 8);
        assert_eq!(update(&p, rotate_cw).unwrap(), 1);
        let b = std::fs::read(&p).unwrap();
        assert!(b.ends_with(&[0xFF, 0xDA, 0, 2, 1, 2, 3, 0xFF, 0xD9]));
        // original entries survive (Make value bytes still present)
        assert!(b.windows(4).any(|w| w == [0x44, 0x43, 0x42, 0x41]));
    }

    #[test]
    fn insert_exif_when_missing() {
        let p = tmp("c.jpg", &jpeg(None));
        assert_eq!(update(&p, rotate_cw).unwrap(), 6);
        assert_eq!(read(&p).unwrap(), 6);
        let b = std::fs::read(&p).unwrap();
        assert_eq!(&b[2..4], &[0xFF, 0xE0]); // JFIF stays first
    }
}

//! Minimal ISO-BMFF (MP4 / MOV / 3GP) reading: duration from `mvhd`, and
//! lossless rotation by rewriting the video track's `tkhd` display matrix
//! in place (no re-encode, file size unchanged).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

pub fn is_mp4_family(p: &Path) -> bool {
    let e = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    matches!(e.as_str(), "mp4" | "m4v" | "mov" | "3gp" | "3g2")
}

/// (absolute offset of the box payload, payload length, type)
fn boxes(buf: &[u8], base: u64) -> Vec<(u64, usize, [u8; 4])> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 8 <= buf.len() {
        let size = u32::from_be_bytes(buf[i..i + 4].try_into().unwrap()) as u64;
        let ty: [u8; 4] = buf[i + 4..i + 8].try_into().unwrap();
        let (hdr, size) = match size {
            1 if i + 16 <= buf.len() => (16usize, u64::from_be_bytes(buf[i + 8..i + 16].try_into().unwrap())),
            0 => (8, (buf.len() - i) as u64),
            s => (8, s),
        };
        if size < hdr as u64 || i as u64 + size > buf.len() as u64 {
            break;
        }
        out.push((base + (i + hdr) as u64, size as usize - hdr, ty));
        i += size as usize;
    }
    out
}

/// Reads the `moov` box: (absolute payload offset, bytes).
fn read_moov(f: &mut File) -> Option<(u64, Vec<u8>)> {
    let len = f.metadata().ok()?.len();
    let mut pos = 0u64;
    while pos + 8 <= len {
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8]).ok()?;
        let mut size = u32::from_be_bytes(h[0..4].try_into().unwrap()) as u64;
        let mut hdr = 8;
        if size == 1 {
            f.read_exact(&mut h[8..16]).ok()?;
            size = u64::from_be_bytes(h[8..16].try_into().unwrap());
            hdr = 16;
        } else if size == 0 {
            size = len - pos;
        }
        if size < hdr {
            return None;
        }
        if &h[4..8] == b"moov" {
            if size > 64 << 20 {
                return None;
            }
            let mut b = vec![0u8; (size - hdr) as usize];
            f.read_exact(&mut b).ok()?;
            return Some((pos + hdr, b));
        }
        pos += size;
    }
    None
}

fn child(moov: &[u8], base: u64, off: u64, len: usize, ty: &[u8; 4]) -> Option<(u64, usize)> {
    let s = (off - base) as usize;
    boxes(&moov[s..s + len], off).into_iter().find(|b| &b.2 == ty).map(|b| (b.0, b.1))
}

/// Length in seconds.
pub fn duration(p: &Path) -> Option<f64> {
    let mut f = File::open(p).ok()?;
    let (base, moov) = read_moov(&mut f)?;
    let (off, _) = boxes(&moov, base).into_iter().find(|b| &b.2 == b"mvhd").map(|b| (b.0, b.1))?;
    let m = &moov[(off - base) as usize..];
    let (scale, dur) = if m[0] == 1 {
        (u32::from_be_bytes(m[20..24].try_into().ok()?) as f64, u64::from_be_bytes(m[24..32].try_into().ok()?) as f64)
    } else {
        (u32::from_be_bytes(m[12..16].try_into().ok()?) as f64, u32::from_be_bytes(m[16..20].try_into().ok()?) as f64)
    };
    (scale > 0.0).then(|| dur / scale)
}

/// Turns the video track's display matrix a quarter turn (`cw` = clockwise).
pub fn rotate(p: &Path, cw: bool) -> anyhow::Result<()> {
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(p)?;
    let (base, moov) = read_moov(&mut f).ok_or_else(|| anyhow::anyhow!("no movie header"))?;
    let mut patched = 0;
    for (toff, tlen, ty) in boxes(&moov, base) {
        if &ty != b"trak" {
            continue;
        }
        let Some((moff, mlen)) = child(&moov, base, toff, tlen, b"mdia") else { continue };
        let Some((hoff, _)) = child(&moov, base, moff, mlen, b"hdlr") else { continue };
        let h = (hoff - base) as usize;
        if moov.get(h + 8..h + 12) != Some(b"vide") {
            continue;
        }
        let Some((koff, _)) = child(&moov, base, toff, tlen, b"tkhd") else { continue };
        let k = (koff - base) as usize;
        let mat = k + if moov[k] == 1 { 52 } else { 40 };
        let rd = |i: usize| i32::from_be_bytes(moov[mat + i * 4..mat + i * 4 + 4].try_into().unwrap()) as f64 / 65536.0;
        // current angle from the matrix (a = cos, b = sin)
        let angle = rd(1).atan2(rd(0));
        let step = if cw { std::f64::consts::FRAC_PI_2 } else { -std::f64::consts::FRAC_PI_2 };
        let q = ((angle + step) / std::f64::consts::FRAC_PI_2).round() as i64;
        let (c, s): (i32, i32) = match q.rem_euclid(4) {
            0 => (1, 0),
            1 => (0, 1),
            2 => (-1, 0),
            _ => (0, -1),
        };
        let fx = |v: i32| (v * 65536).to_be_bytes();
        let mut m = Vec::with_capacity(36);
        for v in [fx(c), fx(s), 0i32.to_be_bytes(), fx(-s), fx(c), 0i32.to_be_bytes(), 0i32.to_be_bytes(), 0i32.to_be_bytes(), (1i32 << 30).to_be_bytes()] {
            m.extend_from_slice(&v);
        }
        f.seek(SeekFrom::Start(base + mat as u64))?;
        f.write_all(&m)?;
        patched += 1;
    }
    anyhow::ensure!(patched > 0, "no video track found");
    f.flush()?;
    Ok(())
}

/// What search needs to know about a video, all from its `moov`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoFacts {
    pub duration: Option<f64>,
    /// Frames per second of the video track (average).
    pub fps: Option<f64>,
    /// The phone / camera that shot it ("Apple iPhone 15 Pro").
    pub device: Option<String>,
    /// Where it was shot (lat, lon, altitude), from ISO 6709 text.
    pub location: Option<(f64, f64, Option<f64>)>,
    /// Pixels as shown (the display matrix applied).
    pub size: Option<(u32, u32)>,
}

/// "+24.8607+067.0011+012.000/" (ISO 6709, decimal degrees) to (lat, lon, alt).
pub fn iso6709(s: &str) -> Option<(f64, f64, Option<f64>)> {
    let s = s.trim().trim_end_matches('/');
    let mut nums = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if (ch == '+' || ch == '-') && !cur.is_empty() {
            nums.push(cur.parse::<f64>().ok()?);
            cur.clear();
        }
        if !(ch.is_ascii_digit() || ch == '.' || ch == '+' || ch == '-') {
            break; // "CRSWGS_84" and the like
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        nums.push(cur.parse::<f64>().ok()?);
    }
    let (la, lo) = (*nums.first()?, *nums.get(1)?);
    ((la != 0.0 || lo != 0.0) && (-90.0..=90.0).contains(&la) && (-180.0..=180.0).contains(&lo)).then_some((la, lo, nums.get(2).copied()))
}

#[test]
fn iso6709_parses() {
    assert_eq!(iso6709("+24.8607+067.0011+012.000/"), Some((24.8607, 67.0011, Some(12.0))));
    assert_eq!(iso6709("-33.8688+151.2093/"), Some((-33.8688, 151.2093, None)));
    assert_eq!(iso6709("+00.0000+000.0000/"), None);
}

#[test]
fn tkhd_size_turns() {
    let mut k = vec![0u8; 84];
    let put = |k: &mut Vec<u8>, at: usize, v: u32| k[at..at + 4].copy_from_slice(&v.to_be_bytes());
    put(&mut k, 76, 1920 << 16);
    put(&mut k, 80, 1080 << 16);
    put(&mut k, 40, 0x10000);
    assert_eq!(shown_size(&k), Some((1920, 1080)));
    put(&mut k, 40, 0);
    put(&mut k, 44, 0x10000);
    assert_eq!(shown_size(&k), Some((1080, 1920)));
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// The boxes directly inside `buf` (relative payload offsets).
fn kids(buf: &[u8]) -> Vec<(usize, usize, [u8; 4])> {
    boxes(buf, 0).into_iter().map(|(o, l, t)| (o as usize, l, t)).collect()
}

fn kid<'a>(buf: &'a [u8], ty: &[u8; 4]) -> Option<&'a [u8]> {
    kids(buf).into_iter().find(|k| &k.2 == ty).map(|(o, l, _)| &buf[o..o + l])
}

/// Make + model as the photos show them: "iPhone 15 Pro", "Google Pixel 6"
/// (Apple's name left off its own products). Apps that write their name
/// there ("Layout from Instagram") are kept too: see [`is_app_name`].
pub fn device_name(make: Option<String>, model: Option<String>) -> Option<String> {
    let s = match (make, model) {
        (Some(m), Some(md)) if md.to_lowercase().starts_with(&m.to_lowercase()) => Some(md),
        (Some(m), Some(md)) => Some(format!("{m} {md}")),
        (a, b) => a.or(b),
    }?;
    clean_device(&s)
}

/// The shown form of a stored device name.
pub fn clean_device(s: &str) -> Option<String> {
    let s = s.trim();
    let s = s.strip_prefix("Apple ").unwrap_or(s);
    // "samsung …" and "SAMSUNG …" are the same phones
    let s = match s.get(..8) {
        Some(b) if b.eq_ignore_ascii_case("samsung ") => format!("Samsung {}", &s[8..]),
        _ => s.to_string(),
    };
    (!s.is_empty()).then_some(s)
}

/// Not a camera: an app, website or lab scanner that wrote its name into
/// the file (shown after the size, not as the device).
pub fn is_app_name(s: &str) -> bool {
    let l = s.to_lowercase();
    ["instagram", "layout from", ".com", "www.", "http", "snapseed", "picsart", "vsco", "photoshop", "lightroom", "facebook", "whatsapp", "editor", "noritsu", "better light", "samsung pixel"].iter().any(|k| l.contains(k))
}

/// A `tkhd`'s width and height (16.16), swapped when its matrix turns a quarter.
fn shown_size(k: &[u8]) -> Option<(u32, u32)> {
    let mat = if k.first() == Some(&1) { 52 } else { 40 };
    let (w, h) = (be32(k, mat + 36)? >> 16, be32(k, mat + 40)? >> 16);
    let (a, b) = (be32(k, mat)? as i32, be32(k, mat + 4)? as i32);
    (w > 0 && h > 0).then(|| if b.unsigned_abs() > a.unsigned_abs() { (h, w) } else { (w, h) })
}

pub fn facts(p: &Path) -> Option<VideoFacts> {
    let mut f = File::open(p).ok()?;
    let (_, moov) = read_moov(&mut f)?;
    let mut out = VideoFacts::default();
    if let Some(m) = kid(&moov, b"mvhd") {
        let (scale, dur) = if m.first() == Some(&1) {
            (be32(m, 20)? as f64, m.get(24..32).map(|s| u64::from_be_bytes(s.try_into().unwrap()))? as f64)
        } else {
            (be32(m, 12)? as f64, be32(m, 16)? as f64)
        };
        out.duration = (scale > 0.0).then(|| dur / scale);
    }
    // the video track's frame rate: samples over time in its own timescale
    for (o, l, t) in kids(&moov) {
        if &t != b"trak" {
            continue;
        }
        let Some(mdia) = kid(&moov[o..o + l], b"mdia") else { continue };
        let is_video = kid(mdia, b"hdlr").is_some_and(|h| h.get(8..12) == Some(b"vide"));
        if !is_video {
            continue;
        }
        out.size = kid(&moov[o..o + l], b"tkhd").and_then(shown_size);
        let scale = kid(mdia, b"mdhd").and_then(|m| if m.first() == Some(&1) { be32(m, 20) } else { be32(m, 12) });
        let stts = kid(mdia, b"minf").and_then(|m| kid(m, b"stbl")).and_then(|s| kid(s, b"stts"));
        if let (Some(scale), Some(st)) = (scale, stts) {
            // the typical frame length (weighted median): phones record a
            // variable rate, a few long frames shouldn't make 30 read as 27
            let n = be32(st, 4).unwrap_or(0) as usize;
            let mut runs: Vec<(u32, u64)> = Vec::new();
            for k in 0..n.min(1 << 20) {
                let (Some(c), Some(d)) = (be32(st, 8 + k * 8), be32(st, 12 + k * 8)) else { break };
                if c > 0 && d > 0 {
                    runs.push((d, c as u64));
                }
            }
            runs.sort_unstable();
            let total: u64 = runs.iter().map(|r| r.1).sum();
            let mut acc = 0;
            let mid = runs.iter().find(|r| {
                acc += r.1;
                acc * 2 >= total
            });
            if let (Some(&(d, _)), true) = (mid, total > 1 && scale > 0) {
                out.fps = Some(scale as f64 / d as f64);
            }
        }
        break;
    }
    // the device: QuickTime metadata keys (iPhones, Pixels), else udta ©mak / ©mod
    let (mut make, mut model) = (None, None);
    if let Some(meta) = kid(&moov, b"meta") {
        if let (Some(keys), Some(ilst)) = (kid(meta, b"keys"), kid(meta, b"ilst")) {
            let n = be32(keys, 4).unwrap_or(0) as usize;
            let mut names = Vec::new();
            let mut at = 8;
            for _ in 0..n.min(512) {
                let Some(sz) = be32(keys, at).map(|s| s as usize) else { break };
                if sz < 8 || at + sz > keys.len() {
                    break;
                }
                names.push(String::from_utf8_lossy(&keys[at + 8..at + sz]).to_lowercase());
                at += sz;
            }
            for (o, l, t) in kids(ilst) {
                let k = u32::from_be_bytes(t) as usize;
                let Some(name) = k.checked_sub(1).and_then(|k| names.get(k)) else { continue };
                let Some(data) = kid(&ilst[o..o + l], b"data") else { continue };
                let v = String::from_utf8_lossy(data.get(8..).unwrap_or_default()).trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string();
                if v.is_empty() {
                    continue;
                }
                if name.ends_with(".model") {
                    model = Some(v);
                } else if name.ends_with(".make") || name.ends_with(".manufacturer") {
                    make = Some(v);
                } else if name.ends_with(".location.iso6709") {
                    out.location = iso6709(&v);
                }
            }
        }
    }
    if let Some(udta) = kid(&moov, b"udta") {
        let text = |ty: &[u8; 4]| {
            kid(udta, ty).and_then(|b| {
                let n = b.get(0..2).map(|s| u16::from_be_bytes([s[0], s[1]]) as usize)?;
                let s = String::from_utf8_lossy(b.get(4..4 + n)?).trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string();
                (!s.is_empty()).then_some(s)
            })
        };
        if make.is_none() && model.is_none() {
            make = text(b"\xA9mak");
            model = text(b"\xA9mod");
        }
        if out.location.is_none() {
            out.location = text(b"\xA9xyz").and_then(|s| iso6709(&s));
        }
    }
    out.device = device_name(make, model);
    Some(out)
}

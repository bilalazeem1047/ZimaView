//! Lossless WebP rotation through the EXIF Orientation tag (like JPEG):
//! the image data is copied byte for byte; only the RIFF container changes.

use std::path::Path;

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// Chunks as (fourcc, payload).
fn chunks(b: &[u8]) -> anyhow::Result<Vec<([u8; 4], Vec<u8>)>> {
    anyhow::ensure!(b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP", "not a WebP file");
    let mut out = Vec::new();
    let mut i = 12;
    while i + 8 <= b.len() {
        let id: [u8; 4] = b[i..i + 4].try_into().unwrap();
        let n = le32(&b[i + 4..]) as usize;
        anyhow::ensure!(i + 8 + n <= b.len(), "truncated WebP chunk");
        out.push((id, b[i + 8..i + 8 + n].to_vec()));
        i += 8 + n + (n & 1);
    }
    Ok(out)
}

/// Offset of the TIFF header inside an EXIF payload (some writers prefix "Exif\0\0").
fn tiff_start(e: &[u8]) -> Option<usize> {
    if e.starts_with(b"Exif\0\0") {
        Some(6)
    } else if e.starts_with(b"II") || e.starts_with(b"MM") {
        Some(0)
    } else {
        None
    }
}

/// (offset of the orientation value in `e`, little endian, value)
fn find_orientation(e: &[u8]) -> Option<(usize, bool, u16)> {
    let t = tiff_start(e)?;
    let le = e.get(t..t + 2)? == b"II";
    let u16_ = |o: usize| e.get(o..o + 2).map(|s| if le { u16::from_le_bytes([s[0], s[1]]) } else { u16::from_be_bytes([s[0], s[1]]) });
    let u32_ = |o: usize| {
        e.get(o..o + 4).map(|s| {
            let a = [s[0], s[1], s[2], s[3]];
            if le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) }
        })
    };
    let ifd = t + u32_(t + 4)? as usize;
    let n = u16_(ifd)? as usize;
    (0..n).find_map(|k| {
        let off = ifd + 2 + k * 12;
        (u16_(off)? == 0x0112).then(|| Some((off + 8, le, u16_(off + 8)?))).flatten()
    })
}

fn minimal_exif(o: u16) -> Vec<u8> {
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

/// Canvas size and alpha of a simple (non-VP8X) WebP.
pub(crate) fn canvas(chs: &[([u8; 4], Vec<u8>)]) -> anyhow::Result<(u32, u32, bool)> {
    for (id, p) in chs {
        match id {
            b"VP8 " if p.len() >= 10 => {
                let w = u16::from_le_bytes([p[6], p[7]]) as u32 & 0x3fff;
                let h = u16::from_le_bytes([p[8], p[9]]) as u32 & 0x3fff;
                return Ok((w, h, false));
            }
            b"VP8L" if p.len() >= 5 => {
                let bits = le32(&p[1..5]);
                return Ok(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1, (bits >> 28) & 1 == 1));
            }
            _ => {}
        }
    }
    anyhow::bail!("no image data in WebP")
}

/// Set the orientation to `f(current)`. Returns the new value.
pub fn update(path: &Path, f: impl Fn(u16) -> u16) -> anyhow::Result<u16> {
    let b = std::fs::read(path)?;
    let mut chs = chunks(&b)?;
    anyhow::ensure!(!chs.iter().any(|c| &c.0 == b"ANIM"), "rotating animated WebP isn't supported");
    let cur = chs.iter().find(|c| &c.0 == b"EXIF").and_then(|c| find_orientation(&c.1)).map(|x| x.2).unwrap_or(1);
    let new = f(cur);
    // EXIF chunk: patch the tag in place, else replace/add a minimal one
    match chs.iter_mut().find(|c| &c.0 == b"EXIF") {
        Some(c) => match find_orientation(&c.1) {
            Some((at, le, _)) => c.1[at..at + 2].copy_from_slice(&if le { new.to_le_bytes() } else { new.to_be_bytes() }),
            None => c.1 = minimal_exif(new),
        },
        None => chs.push((*b"EXIF", minimal_exif(new))),
    }
    // the EXIF flag lives in VP8X; simple files get one
    match chs.iter_mut().find(|c| &c.0 == b"VP8X") {
        Some(x) => x.1[0] |= 0x08,
        None => {
            let (w, h, alpha) = canvas(&chs)?;
            let mut p = vec![0x08 | if alpha { 0x10 } else { 0 }, 0, 0, 0];
            p.extend_from_slice(&(w - 1).to_le_bytes()[..3]);
            p.extend_from_slice(&(h - 1).to_le_bytes()[..3]);
            chs.insert(0, (*b"VP8X", p));
        }
    }
    // EXIF belongs after the image data: keep it last (before XMP)
    let exif_i = chs.iter().position(|c| &c.0 == b"EXIF").unwrap();
    let exif = chs.remove(exif_i);
    let xmp_i = chs.iter().position(|c| &c.0 == b"XMP ").unwrap_or(chs.len());
    chs.insert(xmp_i, exif);

    let mut body = b"WEBP".to_vec();
    for (id, p) in &chs {
        body.extend_from_slice(id);
        body.extend_from_slice(&(p.len() as u32).to_le_bytes());
        body.extend_from_slice(p);
        if p.len() & 1 == 1 {
            body.push(0);
        }
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    let tmp = path.with_file_name(format!("{}.tvtmp", path.file_name().unwrap_or_default().to_string_lossy()));
    std::fs::write(&tmp, &out)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(new)
}

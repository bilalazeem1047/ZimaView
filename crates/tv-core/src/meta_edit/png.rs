//! PNG and WebP: only the metadata chunks change; image data is copied.

use super::{jpeg, tiff, wall, xmp, zone, Change};
use anyhow::{ensure, Context};
use miniz_oxide::deflate::compress_to_vec_zlib;
use miniz_oxide::inflate::decompress_to_vec_zlib_with_limit;

const SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
const XMP_KEY: &[u8] = b"XML:com.adobe.xmp";

fn crc32(parts: [&[u8]; 2]) -> u32 {
    let mut table = [0u32; 256];
    for (n, t) in table.iter_mut().enumerate() {
        *t = (0..8).fold(n as u32, |c, _| if c & 1 == 1 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 });
    }
    !parts.into_iter().flatten().fold(!0u32, |c, &x| table[((c ^ x as u32) & 0xFF) as usize] ^ (c >> 8))
}

fn chunk(ty: &[u8], data: &[u8]) -> Vec<u8> {
    let mut v = (data.len() as u32).to_be_bytes().to_vec();
    v.extend_from_slice(ty);
    v.extend_from_slice(data);
    v.extend_from_slice(&crc32([ty, data]).to_be_bytes());
    v
}

/// (type, data, the whole chunk) up to IEND, and where IEND ends.
#[allow(clippy::type_complexity)]
fn png_chunks(b: &[u8]) -> anyhow::Result<(Vec<(&[u8], &[u8], &[u8])>, usize)> {
    ensure!(b.starts_with(SIG), "not a PNG");
    let mut out = Vec::new();
    let mut i = 8;
    loop {
        let head = b.get(i..i + 8).context("PNG ends early")?;
        let len = u32::from_be_bytes(head[..4].try_into()?) as usize;
        let end = i.checked_add(12).and_then(|v| v.checked_add(len)).context("corrupt PNG chunk")?;
        ensure!(end <= b.len(), "corrupt PNG chunk");
        out.push((&b[i + 4..i + 8], &b[i + 8..i + 8 + len], &b[i..end]));
        i = end;
        if &head[4..8] == b"IEND" {
            return Ok((out, i));
        }
    }
}

pub(super) fn png_exif(b: &[u8]) -> Option<&[u8]> {
    let data = png_chunks(b).ok()?.0.into_iter().find(|c| c.0 == b"eXIf")?.1;
    Some(data.strip_prefix(b"Exif\0\0").unwrap_or(data))
}

fn inflate(z: &[u8]) -> anyhow::Result<Vec<u8>> {
    decompress_to_vec_zlib_with_limit(z, 32 << 20).map_err(|_| anyhow::anyhow!("unreadable compressed text"))
}

/// The XMP packet of a text chunk, blanked; None when it holds nothing old.
fn text_xmp(ty: &[u8], data: &[u8], ch: &Change) -> anyhow::Result<Option<Vec<u8>>> {
    let nul = |from: usize| data.get(from..).and_then(|d| d.iter().position(|&c| c == 0)).map(|p| p + from).context("corrupt PNG text");
    let k = nul(0)?;
    // where the text starts, and whether it is compressed
    let (at, packed) = match ty {
        b"tEXt" => (k + 1, false),
        b"zTXt" => (k + 2, true),
        _ => {
            let flag = *data.get(k + 1).context("corrupt PNG text")? == 1;
            (nul(nul(k + 3)? + 1)? + 1, flag)
        }
    };
    let text = data.get(at..).context("corrupt PNG text")?;
    let mut x = if packed { inflate(text)? } else { text.to_vec() };
    if !xmp::blank(&mut x, ch)? {
        return Ok(None);
    }
    let mut new = data[..at].to_vec();
    new.extend(if packed { compress_to_vec_zlib(&x, 6) } else { x });
    Ok(Some(new))
}

pub(super) fn png(b: &[u8], ch: &Change) -> anyhow::Result<Vec<u8>> {
    let (chunks, end) = png_chunks(b)?;
    ensure!(chunks.first().is_some_and(|c| c.0 == b"IHDR"), "PNG without a header");
    let has_exif = chunks.iter().any(|c| c.0 == b"eXIf");
    let mut added = false;
    let mut out = SIG.to_vec();
    for &(ty, data, all) in &chunks {
        if !has_exif && !added && (ty == b"IDAT" || ty == b"IEND") {
            out.extend(chunk(b"eXIf", &tiff::edit(&tiff::empty(), ch)?));
            added = true;
        }
        match ty {
            b"eXIf" => {
                let t = data.strip_prefix(b"Exif\0\0").unwrap_or(data);
                let new = [&data[..data.len() - t.len()], &tiff::edit(t, ch)?].concat();
                out.extend(chunk(ty, &new));
            }
            // last-modified, in UTC
            b"tIME" if ch.when.is_some() => {
                let w = super::When { utc: ch.when.map_or(0, |w| w.utc), off: 0 };
                let year: u16 = wall(w, "%Y").parse().context("date out of range")?;
                let mut d = year.to_be_bytes().to_vec();
                for f in ["%m", "%d", "%H", "%M", "%S"] {
                    d.push(wall(w, f).parse()?);
                }
                out.extend(chunk(ty, &d));
            }
            b"tEXt" | b"zTXt" | b"iTXt" => {
                let key = data.split(|&c| c == 0).next().unwrap_or_default();
                let name = String::from_utf8_lossy(key).to_ascii_lowercase();
                let date = matches!(name.as_str(), "creation time" | "date:create" | "date:modify" | "date:timestamp" | "date");
                // ImageMagick's copies of EXIF tags and whole profiles
                let profile = name.strip_prefix("raw profile type ").is_some_and(|p| p != "icc" && p != "icm");
                let old_tag = name.strip_prefix("exif:").is_some_and(|t| {
                    (ch.when.is_some() && ["datetime", "offsettime", "subsec", "gpsdate", "gpstime"].iter().any(|p| t.starts_with(p)))
                        || (ch.place.is_some() && t.starts_with("gps"))
                });
                if profile || old_tag {
                    continue;
                }
                if let (true, Some(w)) = (date, ch.when) {
                    let text = format!("{}{}", wall(w, "%Y-%m-%dT%H:%M:%S"), zone(w.off, ":"));
                    out.extend(chunk(b"tEXt", &[key, b"\0", text.as_bytes()].concat()));
                } else if key == XMP_KEY {
                    match text_xmp(ty, data, ch)? {
                        Some(new) => out.extend(chunk(ty, &new)),
                        None => out.extend_from_slice(all),
                    }
                } else {
                    out.extend_from_slice(all);
                }
            }
            _ => out.extend_from_slice(all),
        }
    }
    // (Samsung appends its own data, capture time included)
    let mut tail = b[end..].to_vec();
    jpeg::scrub_trailer(&mut tail, ch)?;
    out.extend(tail);
    let pixels = |b: &[u8]| png_chunks(b).map(|c| c.0.iter().filter(|c| c.0 == b"IDAT").flat_map(|c| c.2.to_vec()).collect::<Vec<u8>>());
    ensure!(pixels(&out)? == pixels(b)?, "image data changed");
    Ok(out)
}

type Chunk = ([u8; 4], Vec<u8>);

/// The chunks of a WebP and where its RIFF ends.
fn webp_chunks(b: &[u8]) -> anyhow::Result<(Vec<Chunk>, usize)> {
    ensure!(b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP", "not a WebP file");
    let end = (u32::from_le_bytes(b[4..8].try_into()?) as usize).checked_add(8).context("corrupt WebP")?;
    ensure!(end >= 12 && end <= b.len(), "truncated WebP");
    let mut out = Vec::new();
    let mut i = 12;
    while i + 8 <= end {
        let id: [u8; 4] = b[i..i + 4].try_into()?;
        let n = u32::from_le_bytes(b[i + 4..i + 8].try_into()?) as usize;
        ensure!(n <= end - i - 8, "truncated WebP chunk");
        out.push((id, b[i + 8..i + 8 + n].to_vec()));
        i += 8 + n + (n & 1);
    }
    ensure!(i >= end, "corrupt WebP");
    Ok((out, end))
}

fn tiff_at(e: &[u8]) -> usize {
    if e.starts_with(b"Exif\0\0") {
        6
    } else {
        0
    }
}

pub(super) fn webp_exif(b: &[u8]) -> Option<&[u8]> {
    // (borrowed from `b`, not the copied chunks)
    let mut i = 12;
    while i + 8 <= b.len() {
        let n = u32::from_le_bytes(b[i + 4..i + 8].try_into().ok()?) as usize;
        let data = b.get(i + 8..(i + 8).checked_add(n)?)?;
        if &b[i..i + 4] == b"EXIF" {
            return Some(&data[tiff_at(data)..]);
        }
        i += 8 + n + (n & 1);
    }
    None
}

pub(super) fn webp(b: &[u8], ch: &Change) -> anyhow::Result<Vec<u8>> {
    let (mut chunks, end) = webp_chunks(b)?;
    let mut had_exif = false;
    for (id, p) in &mut chunks {
        if id == b"EXIF" {
            had_exif = true;
            let t = tiff_at(p);
            let new = tiff::edit(&p[t..], ch)?;
            p.truncate(t);
            p.extend(new);
        } else if id == b"XMP " {
            xmp::blank(p, ch)?;
        }
    }
    if !had_exif {
        let at = chunks.iter().position(|c| &c.0 == b"XMP ").unwrap_or(chunks.len());
        chunks.insert(at, (*b"EXIF", tiff::edit(&tiff::empty(), ch)?));
    }
    // the EXIF flag lives in VP8X; simple files get one
    match chunks.iter_mut().find(|c| &c.0 == b"VP8X") {
        Some(x) => *x.1.first_mut().context("short VP8X")? |= 0x08,
        None => {
            let (w, h, alpha) = crate::webp_orient::canvas(&chunks)?;
            ensure!(w > 0 && h > 0, "bad WebP size");
            let mut p = vec![0x08 | if alpha { 0x10 } else { 0 }, 0, 0, 0];
            p.extend_from_slice(&(w - 1).to_le_bytes()[..3]);
            p.extend_from_slice(&(h - 1).to_le_bytes()[..3]);
            chunks.insert(0, (*b"VP8X", p));
        }
    }
    let mut body = b"WEBP".to_vec();
    for (id, p) in &chunks {
        body.extend_from_slice(id);
        body.extend_from_slice(&(p.len() as u32).to_le_bytes());
        body.extend_from_slice(p);
        if p.len() & 1 == 1 {
            body.push(0);
        }
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&u32::try_from(body.len()).context("WebP too large")?.to_le_bytes());
    out.extend(body);
    let mut tail = b[end..].to_vec();
    jpeg::scrub_trailer(&mut tail, ch)?;
    out.extend(tail);
    Ok(out)
}

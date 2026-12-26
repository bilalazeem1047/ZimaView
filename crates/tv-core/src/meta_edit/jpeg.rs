//! JPEG: the segments before the picture are rebuilt, the picture (SOS to
//! EOI) is byte for byte. What follows it (MPF pictures, gain maps, a Motion
//! Photo's video, Samsung's trailer) keeps its length, only its own old
//! dates and places are cleared, so everything that points into it still does.

use super::{tiff, video, xmp, Change};
use anyhow::{ensure, Context};
use std::collections::BTreeMap;
use std::ops::Range;

const EXIF: &[u8] = b"Exif\0\0";
const XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const XMP_EXT: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
const IRB: &[u8] = b"Photoshop 3.0\0";
const MPF: &[u8] = b"MPF\0";

struct Seg {
    marker: u8,
    /// The whole segment, marker included.
    all: Range<usize>,
}

impl Seg {
    fn body(&self) -> Range<usize> {
        (self.all.start + 4).min(self.all.end)..self.all.end
    }
}

/// The segments before the first scan, and where it starts.
fn head(b: &[u8]) -> anyhow::Result<(Vec<Seg>, usize)> {
    ensure!(b.len() > 4 && b[0] == 0xFF && b[1] == 0xD8, "not a JPEG");
    let mut out = Vec::new();
    let mut i = 2;
    loop {
        ensure!(i + 4 <= b.len(), "JPEG ends early");
        ensure!(b[i] == 0xFF, "corrupt JPEG marker at {i}");
        let m = b[i + 1];
        if m == 0xFF {
            i += 1;
        } else if m == 0xDA {
            return Ok((out, i));
        } else if (0xD0..=0xD7).contains(&m) || m == 0x01 {
            i += 2;
        } else {
            ensure!(m != 0xD9 && m != 0xD8 && m != 0, "JPEG with no picture");
            let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
            ensure!(len >= 2 && i + 2 + len <= b.len(), "corrupt JPEG segment");
            out.push(Seg { marker: m, all: i..i + 2 + len });
            i += 2 + len;
        }
    }
}

/// Just past the EOI of the picture whose first scan is at `sos`.
fn end_of_image(b: &[u8], sos: usize) -> anyhow::Result<usize> {
    let mut i = sos;
    loop {
        ensure!(i + 2 <= b.len(), "JPEG ends early");
        ensure!(b[i] == 0xFF, "corrupt JPEG marker at {i}");
        let m = b[i + 1];
        if m == 0xD9 {
            return Ok(i + 2);
        }
        if m == 0xFF {
            i += 1;
            continue;
        }
        if (0xD0..=0xD7).contains(&m) || m == 0x01 {
            i += 2;
            continue;
        }
        ensure!(i + 4 <= b.len(), "JPEG ends early");
        ensure!(m != 0xE1 && m != 0xED, "metadata inside the picture data");
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        ensure!(len >= 2 && i + 2 + len <= b.len(), "corrupt JPEG segment");
        i += 2 + len;
        if m == 0xDA {
            while i + 1 < b.len() && !(b[i] == 0xFF && b[i + 1] != 0 && !(0xD0..=0xD7).contains(&b[i + 1])) {
                i += 1;
            }
        }
    }
}

/// The first EXIF's TIFF block.
pub(super) fn exif(b: &[u8]) -> Option<&[u8]> {
    let (segs, _) = head(b).ok()?;
    let s = segs.iter().find(|s| s.marker == 0xE1 && b[s.body()].starts_with(EXIF))?;
    Some(&b[s.body()][EXIF.len()..])
}

fn segment(marker: u8, body: &[u8]) -> anyhow::Result<Vec<u8>> {
    ensure!(body.len() + 2 <= 0xFFFF, "EXIF block too large for a JPEG");
    let mut v = vec![0xFF, marker];
    v.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
    v.extend_from_slice(body);
    Ok(v)
}

/// XMP, extended XMP and IPTC of the picture starting at `b[0]`, in place.
fn blank_segments(b: &mut [u8], segs: &[Seg], ch: &Change) -> anyhow::Result<()> {
    // extended XMP: GUID -> (offset, where) of each piece
    let mut ext: BTreeMap<Vec<u8>, Vec<(usize, Range<usize>)>> = BTreeMap::new();
    let mut shop = Vec::new();
    for s in segs {
        let r = s.body();
        let body = &b[r.clone()];
        if s.marker == 0xE1 && body.starts_with(XMP) {
            xmp::blank(&mut b[r.start + XMP.len()..r.end], ch)?;
        } else if s.marker == 0xE1 && body.starts_with(XMP_EXT) {
            let h = XMP_EXT.len();
            ensure!(body.len() >= h + 40, "short extended XMP");
            let at = u32::from_be_bytes(body[h + 36..h + 40].try_into()?) as usize;
            ext.entry(body[h..h + 32].to_vec()).or_default().push((at, r.start + h + 40..r.end));
        } else if s.marker == 0xED && body.starts_with(IRB) {
            shop.push(r.start + IRB.len()..r.end);
        }
    }
    for (guid, mut parts) in ext {
        parts.sort_by_key(|p| p.0);
        let mut all = Vec::new();
        for (at, r) in &parts {
            ensure!(*at == all.len(), "extended XMP has pieces missing");
            all.extend_from_slice(&b[r.clone()]);
        }
        if !xmp::blank(&mut all, ch)? {
            continue;
        }
        scatter(b, parts.iter().map(|p| p.1.clone()), &all);
        // it is named after its own bytes
        let new: String = xmp::md5(&all).iter().map(|c| format!("{c:02X}")).collect();
        for (_, r) in &parts {
            // the name sits 40 bytes before each piece's data
            b[r.start - 40..r.start - 8].copy_from_slice(new.as_bytes());
        }
        for s in segs.iter().filter(|s| s.marker == 0xE1) {
            let r = s.body();
            if b[r.clone()].starts_with(XMP) {
                let mut i = r.start;
                while i + 32 <= r.end {
                    if b[i..i + 32] == guid[..] {
                        b[i..i + 32].copy_from_slice(new.as_bytes());
                    }
                    i += 1;
                }
            }
        }
    }
    if !shop.is_empty() {
        // one set of resources, however many segments it was cut into
        let mut all: Vec<u8> = shop.iter().flat_map(|r| b[r.clone()].to_vec()).collect();
        xmp::photoshop(&mut all, ch)?;
        scatter(b, shop.into_iter(), &all);
    }
    Ok(())
}

/// Puts `data` back into the ranges it was gathered from.
fn scatter(b: &mut [u8], parts: impl Iterator<Item = Range<usize>>, data: &[u8]) {
    let mut at = 0;
    for r in parts {
        let n = r.len();
        b[r].copy_from_slice(&data[at..at + n]);
        at += n;
    }
}

/// An embedded picture (its bytes keep their length): old values out.
fn scrub_picture(b: &mut [u8], segs: &[Seg], ch: &Change) -> anyhow::Result<()> {
    for s in segs {
        let r = s.body();
        if s.marker == 0xE1 && b[r.clone()].starts_with(EXIF) {
            tiff::scrub(&mut b[r.start + EXIF.len()..r.end], ch)?;
        }
    }
    blank_segments(b, segs, ch)
}

/// An EXIF thumbnail that carries metadata of its own.
pub(super) fn scrub_thumbnail(b: &mut [u8], ch: &Change) -> anyhow::Result<()> {
    match head(b) {
        Ok((segs, _)) => scrub_picture(b, &segs, ch),
        Err(_) => Ok(()),
    }
}

/// Whatever follows the picture: embedded videos and pictures, Samsung's
/// capture time. The length never changes.
pub(super) fn scrub_trailer(t: &mut [u8], ch: &Change) -> anyhow::Result<()> {
    let mut videos: Vec<Range<usize>> = Vec::new();
    let mut i = 4;
    while i + 4 <= t.len() {
        if &t[i..i + 4] == b"ftyp" {
            let s = i - 4;
            let size = u32::from_be_bytes(t[s..i].try_into()?);
            if (12..=256).contains(&size) {
                if let Some(n) = video::embedded_len(&t[s..]) {
                    video::scrub_embedded(&mut t[s..s + n], ch).context("the video inside this photo")?;
                    videos.push(s..s + n);
                    i = s + n + 4;
                    continue;
                }
            }
        }
        i += 1;
    }
    let mut i = 0;
    while i + 3 <= t.len() {
        if let Some(v) = videos.iter().find(|v| v.contains(&i)) {
            i = v.end;
            continue;
        }
        if t[i..i + 3] == [0xFF, 0xD8, 0xFF] {
            if let Ok((segs, sos)) = head(&t[i..]) {
                scrub_picture(&mut t[i..], &segs, ch)?;
                i += sos;
                continue;
            }
        }
        i += 1;
    }
    if let Some(w) = ch.when {
        // Samsung: "Image_UTC_Data" then milliseconds since 1970
        const KEY: &[u8] = b"Image_UTC_Data";
        let ms = format!("{:013}", w.utc.saturating_mul(1000).max(0));
        let mut i = 0;
        while i + KEY.len() + 13 <= t.len() {
            let v = i + KEY.len()..i + KEY.len() + 13;
            if &t[i..v.start] == KEY && t[v.clone()].iter().all(u8::is_ascii_digit) && ms.len() == 13 {
                t[v].copy_from_slice(ms.as_bytes());
            }
            i += 1;
        }
    }
    Ok(())
}

/// MPF offsets (from its own header) after the bytes between that header and
/// the end of the picture grew by `after`, the whole picture by `total`.
fn shift_mpf(body: &mut [u8], mpf_at: usize, sos: usize, len: usize, after: i64, total: i64) -> anyhow::Result<()> {
    let le = match body.get(0..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => anyhow::bail!("bad MPF header"),
    };
    let rd = |b: &[u8], at: usize, n: usize| -> anyhow::Result<u32> {
        let s = b.get(at..at + n).context("short MPF")?;
        Ok(s.iter().enumerate().fold(0, |a, (k, &c)| a | (c as u32) << (8 * if le { k } else { n - 1 - k })))
    };
    let ifd = rd(body, 4, 4)? as usize;
    let n = rd(body, ifd, 2)? as usize;
    ensure!(n <= 64, "bad MPF");
    for k in 0..n {
        let e = ifd + 2 + k * 12;
        if rd(body, e, 2)? != 0xB002 {
            continue;
        }
        let count = rd(body, e + 4, 4)? as usize;
        let at = rd(body, e + 8, 4)? as usize;
        ensure!(count % 16 == 0 && count <= 16 * 256 && at.checked_add(count).is_some_and(|end| end <= body.len()), "bad MPF entries");
        for m in (at..at + count).step_by(16) {
            let (size, off) = (rd(body, m + 4, 4)?, rd(body, m + 8, 4)?);
            let (field, value) = if off == 0 {
                (m + 4, (size != 0).then_some(size as i64 + total))
            } else {
                let target = mpf_at + off as usize;
                (m + 8, (target >= sos && target <= len).then_some(off as i64 + after))
            };
            let Some(value) = value else { continue };
            let value = u32::try_from(value).context("MPF offset out of range")?;
            body[field..field + 4].copy_from_slice(&if le { value.to_le_bytes() } else { value.to_be_bytes() });
        }
    }
    Ok(())
}

pub(super) fn rewrite(b: &[u8], ch: &Change) -> anyhow::Result<Vec<u8>> {
    let (segs, sos) = head(b)?;
    let eoi = end_of_image(b, sos)?;
    let mut out = vec![0xFF, 0xD8];
    let (mut had_exif, mut exif_at, mut done) = (false, 2, 2);
    // MPF headers: (where it was, where it is now)
    let mut mpf = Vec::new();
    for s in &segs {
        out.extend_from_slice(&b[done..s.all.start]);
        done = s.all.end;
        let body = &b[s.body()];
        if s.marker == 0xE1 && body.starts_with(EXIF) {
            had_exif = true;
            let new = [EXIF.to_vec(), tiff::edit(&body[EXIF.len()..], ch)?].concat();
            out.extend(segment(0xE1, &new)?);
            continue;
        }
        if s.marker == 0xE2 && body.starts_with(MPF) {
            mpf.push((s.all.start + 8, out.len() + 8, out.len() + 8..out.len() + s.all.len()));
        }
        out.extend_from_slice(&b[s.all.clone()]);
        // a new EXIF goes after JFIF
        if s.marker == 0xE0 {
            exif_at = out.len();
        }
    }
    out.extend_from_slice(&b[done..sos]);
    if !had_exif {
        let new = segment(0xE1, &[EXIF.to_vec(), tiff::edit(&tiff::empty(), ch)?].concat())?;
        for m in &mut mpf {
            if m.2.start >= exif_at {
                m.1 += new.len();
                m.2 = m.2.start + new.len()..m.2.end + new.len();
            }
        }
        out.splice(exif_at..exif_at, new);
    }
    let (new_segs, new_sos) = head(&out.iter().copied().chain(b[sos..eoi].iter().copied()).collect::<Vec<_>>())?;
    blank_segments(&mut out, &new_segs, ch)?;
    ensure!(new_sos == out.len(), "segments don't add up");
    out.extend_from_slice(&b[sos..eoi]);
    let new_eoi = out.len();
    let mut trailer = b[eoi..].to_vec();
    scrub_trailer(&mut trailer, ch)?;
    out.extend(trailer);
    for (old_at, new_at, r) in mpf {
        let after = (new_eoi as i64 - new_at as i64) - (eoi as i64 - old_at as i64);
        let total = new_eoi as i64 - eoi as i64;
        if after != 0 || total != 0 {
            shift_mpf(&mut out[r], old_at, sos, b.len(), after, total)?;
        }
    }
    // the picture itself, untouched
    ensure!(out[new_sos..new_eoi] == b[sos..eoi] && out.len() - new_eoi == b.len() - eoi, "picture data changed");
    Ok(out)
}

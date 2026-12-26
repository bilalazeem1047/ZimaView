//! Old dates and places in XMP and IPTC are blanked with spaces, at the same
//! length, so nothing around them moves. Every other property stays (Motion
//! Photo, gain map, depth…).

use super::{tiff, wall, zone, Change};
use anyhow::{ensure, Context};
use std::collections::HashMap;
use std::ops::Range;

const EXIF: &str = "http://ns.adobe.com/exif/1.0/";
const EXIF_EX: &str = "http://cipa.jp/exif/1.0/";
const XAP: &str = "http://ns.adobe.com/xap/1.0/";
const SHOP: &str = "http://ns.adobe.com/photoshop/1.0/";
const TIFF: &str = "http://ns.adobe.com/tiff/1.0/";
const DC: &str = "http://purl.org/dc/elements/1.1/";
const CORE: &str = "http://iptc.org/std/Iptc4xmpCore/1.0/xmlns/";
const EXT: &str = "http://iptc.org/std/Iptc4xmpExt/2008-02-29/";
const DM: &str = "http://ns.adobe.com/xmp/1.0/DynamicMedia/";
const DJI: &str = "http://www.dji.com/drone-dji/1.0/";

/// The usual prefixes, for packets that declare them elsewhere.
const USUAL: [(&str, &str); 11] =
    [("exif", EXIF), ("exifEX", EXIF_EX), ("xmp", XAP), ("xap", XAP), ("photoshop", SHOP), ("tiff", TIFF), ("dc", DC), ("Iptc4xmpCore", CORE), ("Iptc4xmpExt", EXT), ("xmpDM", DM), ("drone-dji", DJI)];

/// Is this property one that holds what is being changed?
fn old(ns: &str, name: &str, ch: &Change) -> bool {
    let (date, place) = (ch.when.is_some(), ch.place.is_some());
    let clock = |n: &str| n.starts_with("OffsetTime") || n.starts_with("SubSecTime") || n.starts_with("SubsecTime");
    match ns {
        EXIF | EXIF_EX => match name {
            "GPSTimeStamp" | "GPSDateStamp" => date || place,
            "DateTimeOriginal" | "DateTimeDigitized" => date,
            n if n.starts_with("GPS") => place,
            n => date && clock(n),
        },
        XAP => date && matches!(name, "CreateDate" | "ModifyDate" | "MetadataDate"),
        SHOP => (date && name == "DateCreated") || (place && matches!(name, "City" | "State" | "Country")),
        TIFF => date && name == "DateTime",
        DC => date && name == "date",
        CORE => place && matches!(name, "Location" | "CountryCode"),
        EXT => place && matches!(name, "LocationCreated" | "LocationShown"),
        DM => (date && name == "shotDate") || (place && name == "shotLocation"),
        DJI => {
            let n = name.to_ascii_lowercase();
            place && (n.starts_with("gps") || n.starts_with("latitude") || n.starts_with("longitude") || n.ends_with("altitude"))
        }
        _ => false,
    }
}

struct Tag {
    range: Range<usize>,
    name: String,
    /// (name, value, the whole `name="value"`)
    attrs: Vec<(String, Range<usize>, Range<usize>)>,
    closing: bool,
    empty: bool,
}

fn find(b: &[u8], from: usize, what: &[u8]) -> Option<usize> {
    b.get(from..)?.windows(what.len()).position(|w| w == what).map(|i| i + from)
}

/// The elements' tags of a packet, in order.
fn tags(b: &[u8]) -> anyhow::Result<Vec<Tag>> {
    let mut out = Vec::new();
    let mut i = 0;
    let space = |c: u8| c.is_ascii_whitespace();
    while let Some(s) = find(b, i, b"<") {
        let rest = &b[s..];
        let skip = [(&b"<!--"[..], &b"-->"[..]), (b"<![CDATA[", b"]]>"), (b"<?", b"?>"), (b"<!", b">")].into_iter().find(|(a, _)| rest.starts_with(a));
        if let Some((a, z)) = skip {
            i = find(b, s + a.len(), z).context("unfinished XMP")? + z.len();
            continue;
        }
        let closing = b.get(s + 1) == Some(&b'/');
        let mut p = s + 1 + closing as usize;
        let n0 = p;
        while p < b.len() && !space(b[p]) && b[p] != b'/' && b[p] != b'>' {
            p += 1;
        }
        let name = String::from_utf8_lossy(&b[n0..p]).into_owned();
        let mut attrs = Vec::new();
        let empty;
        loop {
            while p < b.len() && space(b[p]) {
                p += 1;
            }
            match b.get(p) {
                Some(b'>') => {
                    empty = false;
                    p += 1;
                    break;
                }
                Some(b'/') if b.get(p + 1) == Some(&b'>') => {
                    empty = true;
                    p += 2;
                    break;
                }
                Some(_) => {}
                None => anyhow::bail!("unfinished XMP"),
            }
            let a0 = p;
            while p < b.len() && !space(b[p]) && b[p] != b'=' && b[p] != b'>' {
                p += 1;
            }
            let an = String::from_utf8_lossy(&b[a0..p]).into_owned();
            while p < b.len() && space(b[p]) {
                p += 1;
            }
            ensure!(b.get(p) == Some(&b'='), "unreadable XMP");
            p += 1;
            while p < b.len() && space(b[p]) {
                p += 1;
            }
            let q = *b.get(p).context("unfinished XMP")?;
            ensure!(q == b'"' || q == b'\'', "unreadable XMP");
            let v0 = p + 1;
            let v1 = find(b, v0, &[q]).context("unfinished XMP")?;
            p = v1 + 1;
            attrs.push((an, v0..v1, a0..p));
        }
        out.push(Tag { range: s..p, name, attrs, closing, empty });
        i = p;
    }
    Ok(out)
}

/// Blanks the old properties of one packet. True when anything was.
pub(super) fn blank(b: &mut [u8], ch: &Change) -> anyhow::Result<bool> {
    // UTF-16 packets (allowed, hardly ever met) can't be read here
    let wide = b.starts_with(&[0xFF, 0xFE]) || b.starts_with(&[0xFE, 0xFF]) || b.starts_with(b"<\0") || b.starts_with(b"\0<");
    ensure!(!wide, "XMP in an unsupported encoding");
    let tags = tags(b)?;
    let mut ns: HashMap<String, String> = USUAL.iter().map(|(p, u)| (p.to_string(), u.to_string())).collect();
    for t in &tags {
        for (n, v, _) in &t.attrs {
            if let Some(p) = n.strip_prefix("xmlns:") {
                ns.insert(p.to_string(), String::from_utf8_lossy(&b[v.clone()]).into_owned());
            }
        }
    }
    let is_old = |q: &str| q.split_once(':').is_some_and(|(p, n)| ns.get(p).is_some_and(|u| old(u, n, ch)));
    let mut gone: Vec<Range<usize>> = Vec::new();
    let mut i = 0;
    while i < tags.len() {
        let t = &tags[i];
        if !t.closing && is_old(&t.name) {
            let mut end = t.range.end;
            if !t.empty {
                let mut depth = 1;
                while depth > 0 {
                    i += 1;
                    let u = tags.get(i).context("unfinished XMP element")?;
                    if u.name == t.name && !u.empty {
                        if u.closing {
                            depth -= 1;
                        } else {
                            depth += 1;
                        }
                    }
                    end = u.range.end;
                }
            }
            gone.push(t.range.start..end);
        } else {
            gone.extend(t.attrs.iter().filter(|a| is_old(&a.0)).map(|a| a.2.clone()));
        }
        i += 1;
    }
    for r in &gone {
        b[r.clone()].fill(b' ');
    }
    Ok(!gone.is_empty())
}

/// IPTC datasets (record 2): dates get the new digits, place names spaces.
fn iptc(b: &mut [u8], ch: &Change) -> anyhow::Result<bool> {
    let mut changed = false;
    let mut i = 0;
    while i < b.len() && b[i] == 0x1C {
        ensure!(i + 5 <= b.len(), "short IPTC");
        let (rec, ds) = (b[i + 1], b[i + 2]);
        let len = u16::from_be_bytes([b[i + 3], b[i + 4]]) as usize;
        ensure!(len < 0x8000 && i + 5 + len <= b.len(), "unsupported IPTC");
        let v = &mut b[i + 5..i + 5 + len];
        i += 5 + len;
        if rec != 2 {
            continue;
        }
        let new = match (ds, ch.when) {
            (55 | 62, Some(w)) => Some(wall(w, "%Y%m%d")),
            (60 | 63, Some(w)) => Some(format!("{}{}", wall(w, "%H%M%S"), zone(w.off, ""))),
            (26 | 27 | 90 | 92 | 95 | 100 | 101, _) if ch.place.is_some() => Some(String::new()),
            _ => None,
        };
        let Some(new) = new else { continue };
        // a date cut short (or longer) than it should be is just blanked
        let fits = new.len() == v.len() || (matches!(ds, 60 | 63) && v.len() == 6);
        let mut out = vec![b' '; v.len()];
        if fits {
            let n = v.len().min(new.len());
            out[..n].copy_from_slice(&new.as_bytes()[..n]);
        }
        changed |= v != out.as_slice();
        v.copy_from_slice(&out);
    }
    ensure!(b[i..].iter().all(|&c| c == 0), "unreadable IPTC");
    Ok(changed)
}

/// Photoshop's image resources (JPEG APP13): IPTC, and the copies of EXIF
/// and XMP it can hold.
pub(super) fn photoshop(b: &mut [u8], ch: &Change) -> anyhow::Result<()> {
    let mut i = 0;
    let mut digest_at = None;
    let mut new_digest = None;
    while i + 12 <= b.len() {
        ensure!(matches!(&b[i..i + 4], b"8BIM" | b"AgHg" | b"DCSR" | b"PHUT" | b"MeSa"), "unreadable Photoshop data");
        let id = u16::from_be_bytes([b[i + 4], b[i + 5]]);
        let name = (1 + b[i + 6] as usize + 1) & !1;
        let s = i + 6 + name;
        let size = b.get(s..s + 4).context("short Photoshop data")?;
        let size = u32::from_be_bytes(size.try_into()?) as usize;
        let data = s + 4..(s + 4).checked_add(size).context("short Photoshop data")?;
        ensure!(data.end <= b.len(), "short Photoshop data");
        match id {
            0x0404 => {
                if iptc(&mut b[data.clone()], ch)? {
                    new_digest = Some(md5(&b[data.clone()]));
                }
            }
            0x0422 => tiff::scrub(&mut b[data.clone()], ch)?,
            0x0424 => {
                blank(&mut b[data.clone()], ch)?;
            }
            0x0425 if size == 16 => digest_at = Some(data.clone()),
            _ => {}
        }
        i = data.end + (size & 1);
    }
    ensure!(b.get(i..).is_none_or(|t| t.iter().all(|&c| c == 0)), "unreadable Photoshop data");
    if let (Some(at), Some(d)) = (digest_at, new_digest) {
        b[at].copy_from_slice(&d);
    }
    Ok(())
}

/// MD5 (RFC 1321): the name of extended XMP, and IPTC's digest.
pub(super) fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 16] = [7, 12, 17, 22, 5, 9, 14, 20, 4, 11, 16, 23, 6, 10, 15, 21];
    let mut h: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    let mut m = data.to_vec();
    m.push(0x80);
    while m.len() % 64 != 56 {
        m.push(0);
    }
    m.extend_from_slice(&(data.len() as u64).wrapping_mul(8).to_le_bytes());
    for c in m.chunks_exact(64) {
        let [mut a, mut b, mut cc, mut d] = h;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & cc) | (!b & d), i),
                1 => ((d & b) | (!d & cc), (5 * i + 1) % 16),
                2 => (b ^ cc ^ d, (3 * i + 5) % 16),
                _ => (cc ^ (b | !d), (7 * i) % 16),
            };
            let k = (((i + 1) as f64).sin().abs() * 4294967296.0) as u32;
            let x = u32::from_le_bytes([c[g * 4], c[g * 4 + 1], c[g * 4 + 2], c[g * 4 + 3]]);
            let t = a.wrapping_add(f).wrapping_add(k).wrapping_add(x);
            a = d;
            d = cc;
            cc = b;
            b = b.wrapping_add(t.rotate_left(S[i / 16 * 4 + i % 4]));
        }
        for (h, v) in h.iter_mut().zip([a, b, cc, d]) {
            *h = h.wrapping_add(v);
        }
    }
    let mut out = [0; 16];
    for (o, v) in out.chunks_exact_mut(4).zip(h) {
        o.copy_from_slice(&v.to_le_bytes());
    }
    out
}

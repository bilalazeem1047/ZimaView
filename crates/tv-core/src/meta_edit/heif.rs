//! HEIC / AVIF. The Exif item is rewritten in place when its length holds,
//! else put in a new `mdat` at the end (its `iloc` extent pointed there, the
//! old bytes zeroed). XMP items are blanked in place. Nothing else moves.

use super::{jpeg, tiff, video, xmp, Change};
use crate::heif_orient::{children, parse, Heif, Loc};
use anyhow::{ensure, Context};
use std::ops::Range;

/// An item's extents as ranges of the file; None when they can't be edited
/// (kept outside the file or in a way this doesn't follow).
fn ranges(b: &[u8], h: &Heif, l: &Loc) -> Option<Vec<Range<usize>>> {
    if l.dref != 0 || l.method > 1 {
        return None;
    }
    let from = if l.method == 1 { h.idat?.body as u64 } else { 0 };
    l.extents
        .iter()
        .map(|e| {
            let s = from.checked_add(l.base)?.checked_add(e.offset)?;
            let end = s.checked_add(e.length)?;
            (e.length > 0 && end <= b.len() as u64).then_some(s as usize..end as usize)
        })
        .collect()
}

fn gather(b: &[u8], r: &[Range<usize>]) -> Vec<u8> {
    r.iter().flat_map(|r| b[r.clone()].to_vec()).collect()
}

fn scatter(b: &mut [u8], r: &[Range<usize>], data: &[u8]) {
    let mut at = 0;
    for r in r {
        b[r.clone()].copy_from_slice(&data[at..at + r.len()]);
        at += r.len();
    }
}

/// Where the TIFF header starts in an Exif item.
fn tiff_at(item: &[u8]) -> anyhow::Result<usize> {
    let hdr = u32::from_be_bytes(item.get(0..4).context("short Exif item")?.try_into()?) as usize;
    let mut t = hdr.checked_add(4).context("bad Exif item")?;
    if item.get(t..).is_some_and(|s| s.starts_with(b"Exif\0\0")) {
        t += 6;
    }
    ensure!(t <= item.len(), "bad Exif item");
    Ok(t)
}

fn items(h: &Heif, ty: &[u8; 4]) -> Vec<u32> {
    let mut v: Vec<u32> = h.types.iter().filter(|(_, t)| *t == ty).map(|x| *x.0).collect();
    v.sort_unstable();
    v
}

pub(super) fn exif(b: &[u8]) -> Option<&[u8]> {
    let h = parse(b).ok()?;
    let item = *items(&h, b"Exif").first()?;
    let r = ranges(b, &h, h.locs.iter().find(|l| l.item == item)?)?;
    // (an item in pieces isn't read; this writes into one)
    let data = b.get(r.first().filter(|_| r.len() == 1)?.clone())?;
    Some(&data[tiff_at(data).ok()?..])
}

/// Stores `v` in the `n` bytes at `at`.
fn put(b: &mut [u8], at: usize, n: usize, v: u64) -> Option<()> {
    if n < 8 && v >> (8 * n) != 0 {
        return None;
    }
    b.get_mut(at..at + n)?.copy_from_slice(&v.to_be_bytes()[8 - n..]);
    Some(())
}

/// None: no Exif item, or a layout that can't take the new one.
pub(super) fn rewrite(b: &[u8], ch: &Change) -> anyhow::Result<Option<Vec<u8>>> {
    let top = children(b, 0, b.len())?;
    if top.iter().any(|x| &x.ty == b"moov") {
        return Ok(None); // an image sequence
    }
    let h = parse(b)?;
    let exif_items = items(&h, b"Exif");
    if exif_items.is_empty() {
        return Ok(None);
    }
    let mut out = b.to_vec();
    // XMP (and any other text item that reads as XML)
    for item in items(&h, b"mime") {
        let Some(l) = h.locs.iter().find(|l| l.item == item) else { continue };
        let r = ranges(b, &h, l).context("metadata stored where it can't be edited")?;
        let mut data = gather(&out, &r);
        if data.iter().find(|c| !c.is_ascii_whitespace() && !matches!(c, 0xEF | 0xBB | 0xBF)) == Some(&b'<') && xmp::blank(&mut data, ch)? {
            scatter(&mut out, &r, &data);
        }
    }
    for item in exif_items {
        let l = h.locs.iter().find(|l| l.item == item).context("Exif item has no location")?;
        if l.method != 0 {
            return Ok(None);
        }
        let Some(r) = ranges(b, &h, l) else { return Ok(None) };
        let data = gather(&out, &r);
        let t = tiff_at(&data)?;
        let new = [&data[..t], &tiff::edit(&data[t..], ch)?].concat();
        if new.len() == data.len() {
            scatter(&mut out, &r, &new);
            continue;
        }
        let (1, Some(e)) = (l.extents.len(), l.extents.first()) else { return Ok(None) };
        // zeroing shared bytes would damage the other item
        let shared = h.locs.iter().filter(|o| o.item != item && o.method == 0).filter_map(|o| ranges(b, &h, o)).flatten().any(|o| o.start < r[0].end && r[0].start < o.end);
        if shared {
            return Ok(None);
        }
        // the last box may run "to the end": give it its size first
        let last = *children(&out, 0, out.len())?.last().context("empty file")?;
        if last.end != out.len() {
            return Ok(None);
        }
        if !last.large && out[last.start..last.start + 4] == [0; 4] {
            let Ok(size) = u32::try_from(last.end - last.start) else { return Ok(None) };
            out[last.start..last.start + 4].copy_from_slice(&size.to_be_bytes());
        }
        let at = out.len() as u64 + 8;
        let fitted = (|| {
            put(&mut out, e.len_at?, h.iloc_length_size, new.len() as u64)?;
            match (e.off_at, l.base_at) {
                (Some(o), _) => put(&mut out, o, h.iloc_offset_size, at.checked_sub(l.base)?),
                (None, Some(o)) => put(&mut out, o, h.iloc_base_size, at),
                (None, None) => None,
            }
        })();
        if fitted.is_none() {
            return Ok(None);
        }
        out[r[0].clone()].fill(0);
        let size = u32::try_from(new.len() + 8).context("Exif too large")?;
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(b"mdat");
        out.extend_from_slice(&new);
    }
    // a video or Samsung's data tucked into boxes of their own
    for x in &top {
        if matches!(&x.ty, b"mpvd" | b"sefd") {
            jpeg::scrub_trailer(&mut out[x.body..x.end], ch)?;
        } else if &x.ty == b"uuid" && out[x.body..x.end].starts_with(&video::XMP_UUID) {
            xmp::blank(&mut out[x.body + 16..x.end], ch)?;
        }
    }
    verify(b, &out, &h)?;
    Ok(Some(out))
}

/// Every item that isn't metadata reads as before.
fn verify(old: &[u8], new: &[u8], a: &Heif) -> anyhow::Result<()> {
    let n = parse(new)?;
    ensure!(n.locs.len() == a.locs.len(), "items lost");
    for l in &a.locs {
        if matches!(a.types.get(&l.item), Some(b"Exif" | b"mime")) {
            continue;
        }
        let m = n.locs.iter().find(|m| m.item == l.item).context("item lost")?;
        let same = match (ranges(old, a, l), ranges(new, &n, m)) {
            (Some(x), Some(y)) => gather(old, &x) == gather(new, &y),
            (None, None) => true,
            _ => false,
        };
        ensure!(same, "data of item {} changed", l.item);
    }
    Ok(())
}

//! Lossless HEIC/HEIF rotation through the `irot` item property.
//!
//! The coded picture (HEVC tiles, grid, thumbnails) is never touched: only
//! the `meta` box changes. When the primary item already has an `irot` that
//! nobody else needs, its single angle byte is patched. Otherwise a new
//! `irot` box is appended to `ipco` and associated in `ipma`; every byte
//! after that point moves, so each `iloc` file offset that points past it is
//! shifted to match. The EXIF Orientation tag (if any) is kept consistent
//! with the new angle, as iPhones write it.
//!
//! The new file is written next to the original, re-parsed and checked
//! (every item's data byte-identical, the EXIF item differing only in its
//! orientation value, the angle as expected), optionally decoded by the
//! caller, and only then renamed over the original.

use crate::jpeg_orient;
use anyhow::{anyhow, ensure, Context};
use std::collections::{HashMap, HashSet};
use std::path::Path;

fn be(b: &[u8], at: usize, n: usize) -> anyhow::Result<u64> {
    let s = b.get(at..at + n).ok_or_else(|| anyhow!("truncated HEIF at {at}"))?;
    Ok(s.iter().fold(0u64, |a, &x| (a << 8) | x as u64))
}

fn put_be(v: u64, n: usize) -> Vec<u8> {
    (0..n).rev().map(|i| (v >> (8 * i)) as u8).collect()
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Bx {
    pub(crate) ty: [u8; 4],
    /// Offset of the size field.
    pub(crate) start: usize,
    /// Offset of the payload (after size/type/largesize).
    pub(crate) body: usize,
    pub(crate) end: usize,
    /// Width of the size field (4, or 8 for largesize).
    pub(crate) large: bool,
}

pub(crate) fn children(b: &[u8], from: usize, to: usize) -> anyhow::Result<Vec<Bx>> {
    let mut out = Vec::new();
    let mut i = from;
    while i + 8 <= to {
        let size = be(b, i, 4)?;
        let ty: [u8; 4] = b[i + 4..i + 8].try_into().unwrap();
        let (body, size, large) = match size {
            1 => (i + 16, be(b, i + 8, 8)? as usize, true),
            0 => (i + 8, to - i, false),
            s => (i + 8, s as usize, false),
        };
        ensure!(size >= body - i && size <= to - i, "corrupt HEIF box {}", String::from_utf8_lossy(&ty));
        out.push(Bx { ty, start: i, body, end: i + size, large });
        i += size;
    }
    Ok(out)
}

fn find(v: &[Bx], ty: &[u8; 4]) -> Option<Bx> {
    v.iter().find(|x| &x.ty == ty).copied()
}

#[derive(Clone, Debug)]
struct Assoc {
    #[allow(dead_code)]
    essential: bool,
    index: u16,
    /// Offset of this association's bytes.
    at: usize,
}

#[derive(Clone, Debug)]
struct IpmaEntry {
    item: u32,
    /// Offset of the association-count byte.
    count_at: usize,
    assocs: Vec<Assoc>,
}

#[derive(Clone, Debug)]
pub(crate) struct Extent {
    /// Field offsets (None when the field has zero width).
    pub(crate) off_at: Option<usize>,
    pub(crate) offset: u64,
    pub(crate) len_at: Option<usize>,
    pub(crate) length: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct Loc {
    pub(crate) item: u32,
    pub(crate) method: u8,
    pub(crate) dref: u16,
    pub(crate) base_at: Option<usize>,
    pub(crate) base: u64,
    pub(crate) extents: Vec<Extent>,
}

pub(crate) struct Heif {
    meta: Bx,
    iprp: Bx,
    ipco: Bx,
    ipma: Bx,
    props: Vec<Bx>,
    ipma_flags: u32,
    ipma_entries: Vec<IpmaEntry>,
    primary: u32,
    pub(crate) types: HashMap<u32, [u8; 4]>,
    /// (from, type, to items)
    irefs: Vec<(u32, [u8; 4], Vec<u32>)>,
    pub(crate) iloc_offset_size: usize,
    pub(crate) iloc_length_size: usize,
    pub(crate) iloc_base_size: usize,
    pub(crate) locs: Vec<Loc>,
    pub(crate) idat: Option<Bx>,
}

pub(crate) fn parse(b: &[u8]) -> anyhow::Result<Heif> {
    let top = children(b, 0, b.len())?;
    let ftyp = find(&top, b"ftyp").ok_or_else(|| anyhow!("not a HEIF file"))?;
    let _ = ftyp;
    let meta = find(&top, b"meta").ok_or_else(|| anyhow!("HEIF without meta box"))?;
    let mk = children(b, meta.body + 4, meta.end)?;
    let pitm = find(&mk, b"pitm").ok_or_else(|| anyhow!("no primary item"))?;
    // a box cut short right at the end of the file has no version byte
    let byte = |at: usize| be(b, at, 1).map(|v| v as u8);
    let primary = if byte(pitm.body)? == 0 { be(b, pitm.body + 4, 2)? } else { be(b, pitm.body + 4, 4)? } as u32;

    let mut types = HashMap::new();
    if let Some(iinf) = find(&mk, b"iinf") {
        let skip = if byte(iinf.body)? == 0 { 2 } else { 4 };
        for e in children(b, iinf.body + 4 + skip, iinf.end)? {
            if &e.ty != b"infe" {
                continue;
            }
            let v = byte(e.body)?;
            if v < 2 {
                continue;
            }
            let (id, p) = if v == 2 { (be(b, e.body + 4, 2)?, e.body + 6) } else { (be(b, e.body + 4, 4)?, e.body + 8) };
            let ty: [u8; 4] = b.get(p + 2..p + 6).ok_or_else(|| anyhow!("short infe"))?.try_into().unwrap();
            types.insert(id as u32, ty);
        }
    }

    let mut irefs = Vec::new();
    if let Some(iref) = find(&mk, b"iref") {
        let w = if byte(iref.body)? == 0 { 2 } else { 4 };
        for r in children(b, iref.body + 4, iref.end)? {
            let from = be(b, r.body, w)? as u32;
            let n = be(b, r.body + w, 2)? as usize;
            let to = (0..n).map(|k| be(b, r.body + w + 2 + k * w, w).map(|x| x as u32)).collect::<anyhow::Result<Vec<_>>>()?;
            irefs.push((from, r.ty, to));
        }
    }

    let iprp = find(&mk, b"iprp").ok_or_else(|| anyhow!("no item properties"))?;
    let pk = children(b, iprp.body, iprp.end)?;
    let ipco = find(&pk, b"ipco").ok_or_else(|| anyhow!("no ipco"))?;
    let props = children(b, ipco.body, ipco.end)?;
    let ipma = find(&pk, b"ipma").ok_or_else(|| anyhow!("no ipma"))?;
    ensure!(pk.iter().filter(|x| &x.ty == b"ipma").count() == 1, "several ipma boxes");
    let v = byte(ipma.body)?;
    let ipma_flags = be(b, ipma.body + 1, 3)? as u32;
    let n = be(b, ipma.body + 4, 4)? as usize;
    let mut p = ipma.body + 8;
    let mut ipma_entries = Vec::with_capacity(n.min(1024));
    for _ in 0..n {
        let (item, w) = if v < 1 { (be(b, p, 2)?, 2) } else { (be(b, p, 4)?, 4) };
        p += w;
        let count_at = p;
        let c = be(b, p, 1)? as usize;
        p += 1;
        let mut assocs = Vec::with_capacity(c);
        for _ in 0..c {
            if ipma_flags & 1 != 0 {
                let x = be(b, p, 2)? as u16;
                assocs.push(Assoc { essential: x >> 15 != 0, index: x & 0x7FFF, at: p });
                p += 2;
            } else {
                let x = be(b, p, 1)? as u16;
                assocs.push(Assoc { essential: x >> 7 != 0, index: x & 0x7F, at: p });
                p += 1;
            }
        }
        ipma_entries.push(IpmaEntry { item: item as u32, count_at, assocs });
    }
    ensure!(p <= ipma.end, "corrupt ipma");

    let iloc = find(&mk, b"iloc").ok_or_else(|| anyhow!("no iloc"))?;
    let v = byte(iloc.body)?;
    ensure!(v <= 2, "unknown iloc version");
    let s1 = byte(iloc.body + 4)?;
    let s2 = byte(iloc.body + 5)?;
    let (osz, lsz, bsz) = ((s1 >> 4) as usize, (s1 & 15) as usize, (s2 >> 4) as usize);
    let isz = if v >= 1 { (s2 & 15) as usize } else { 0 };
    for s in [osz, lsz, bsz, isz] {
        ensure!(matches!(s, 0 | 4 | 8), "bad iloc field size");
    }
    let mut p = iloc.body + 6;
    let count = if v < 2 { let c = be(b, p, 2)?; p += 2; c } else { let c = be(b, p, 4)?; p += 4; c } as usize;
    let mut locs = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let item = if v < 2 { let c = be(b, p, 2)?; p += 2; c } else { let c = be(b, p, 4)?; p += 4; c } as u32;
        let mut method = 0u8;
        if v >= 1 {
            method = (be(b, p, 2)? & 15) as u8;
            p += 2;
        }
        let dref = be(b, p, 2)? as u16;
        p += 2;
        let base_at = (bsz > 0).then_some(p);
        let base = if bsz > 0 { be(b, p, bsz)? } else { 0 };
        p += bsz;
        let ne = be(b, p, 2)? as usize;
        p += 2;
        let mut extents = Vec::with_capacity(ne);
        for _ in 0..ne {
            p += isz;
            let off_at = (osz > 0).then_some(p);
            let offset = if osz > 0 { be(b, p, osz)? } else { 0 };
            p += osz;
            let len_at = (lsz > 0).then_some(p);
            let length = if lsz > 0 { be(b, p, lsz)? } else { 0 };
            p += lsz;
            extents.push(Extent { off_at, offset, len_at, length });
        }
        locs.push(Loc { item, method, dref, base_at, base, extents });
    }
    ensure!(p <= iloc.end, "corrupt iloc");
    let idat = find(&mk, b"idat");
    Ok(Heif {
        meta,
        iprp,
        ipco,
        ipma,
        props,
        ipma_flags,
        ipma_entries,
        primary,
        types,
        irefs,
        iloc_offset_size: osz,
        iloc_length_size: lsz,
        iloc_base_size: bsz,
        locs,
        idat,
    })
}

impl Heif {
    fn prop(&self, index: u16) -> Option<&Bx> {
        (index as usize).checked_sub(1).and_then(|i| self.props.get(i))
    }
    fn entry(&self, item: u32) -> Option<&IpmaEntry> {
        self.ipma_entries.iter().find(|e| e.item == item)
    }
    /// The primary item plus the items that describe it (thumbnails,
    /// auxiliary images such as depth or HDR gain maps): they turn together.
    fn group(&self) -> Vec<u32> {
        let mut g = vec![self.primary];
        for (from, ty, to) in &self.irefs {
            if matches!(ty, b"thmb" | b"auxl") && to.contains(&self.primary) && !g.contains(from) {
                g.push(*from);
            }
        }
        g
    }
    /// Bytes of an item (file or idat stored), concatenated.
    fn data(&self, b: &[u8], item: u32) -> Option<Vec<u8>> {
        let l = self.locs.iter().find(|l| l.item == item)?;
        if l.dref != 0 {
            return None;
        }
        let mut out = Vec::new();
        for e in &l.extents {
            let start = match l.method {
                0 => (l.base + e.offset) as usize,
                1 => self.idat?.body + (l.base + e.offset) as usize,
                _ => return None,
            };
            let len = if e.length == 0 && l.extents.len() == 1 {
                if l.method == 0 { b.len() - start } else { self.idat?.end - start }
            } else {
                e.length as usize
            };
            out.extend_from_slice(b.get(start..start + len)?);
        }
        Some(out)
    }
    /// Current quarter turns anticlockwise of the primary item, and whether
    /// a mirror is applied after the rotation.
    fn angle(&self, b: &[u8]) -> (u8, bool) {
        let mut a = 0;
        let mut mirror_after = false;
        if let Some(e) = self.entry(self.primary) {
            for x in &e.assocs {
                match self.prop(x.index).map(|p| p.ty) {
                    Some(t) if &t == b"irot" => a = b[self.prop(x.index).unwrap().body] & 3,
                    Some(t) if &t == b"imir" => mirror_after = true,
                    _ => {}
                }
            }
        }
        (a, mirror_after)
    }
}

/// EXIF Orientation for an upright-making rotation of `a` quarter turns anticlockwise.
fn exif_for(a: u8) -> u16 {
    match a & 3 {
        0 => 1,
        1 => 8,
        2 => 3,
        _ => 6,
    }
}

/// (absolute offset, little endian, value) of the EXIF orientation inside the Exif item.
fn exif_orientation(b: &[u8], h: &Heif) -> Option<(usize, bool, u16)> {
    let item = *h.types.iter().find(|(_, t)| *t == b"Exif")?.0;
    let l = h.locs.iter().find(|l| l.item == item)?;
    if l.method != 0 || l.dref != 0 || l.extents.len() != 1 {
        return None;
    }
    let start = (l.base + l.extents[0].offset) as usize;
    let len = l.extents[0].length as usize;
    let e = b.get(start..start + len)?;
    let hdr = be(e, 0, 4).ok()? as usize;
    let mut t = 4 + hdr;
    if e.get(t..t + 6) == Some(b"Exif\0\0") {
        t += 6;
    }
    let le = match e.get(t..t + 2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let rd16 = |o: usize| e.get(o..o + 2).map(|s| if le { u16::from_le_bytes([s[0], s[1]]) } else { u16::from_be_bytes([s[0], s[1]]) });
    let rd32 = |o: usize| {
        e.get(o..o + 4).map(|s| {
            let a = [s[0], s[1], s[2], s[3]];
            if le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) }
        })
    };
    let ifd0 = t + rd32(t + 4)? as usize;
    let n = rd16(ifd0)? as usize;
    (0..n.min(512)).find_map(|k| {
        let off = ifd0 + 2 + k * 12;
        (rd16(off)? == 0x0112 && rd16(off + 2)? == 3).then(|| (start + off + 8, le, rd16(off + 8).unwrap_or(1)))
    })
}

/// Current upright angle of the primary item, in quarter turns anticlockwise (`irot`).
pub fn read(path: &Path) -> anyhow::Result<u8> {
    let b = std::fs::read(path)?;
    let h = parse(&b)?;
    Ok(h.angle(&b).0)
}

/// Displayed pixel size of the primary image: its `ispe`, sides swapped
/// when `irot` turns it a quarter. HEIC has no EXIF size, and the image
/// crate cannot open it.
pub fn dims(path: &Path) -> Option<(u32, u32)> {
    let b = std::fs::read(path).ok()?;
    dims_of(&b)
}

fn dims_of(b: &[u8]) -> Option<(u32, u32)> {
    shown_size(b, &parse(b).ok()?)
}

fn shown_size(b: &[u8], h: &Heif) -> Option<(u32, u32)> {
    let e = h.entry(h.primary)?;
    let ispe = e.assocs.iter().filter_map(|x| h.prop(x.index)).find(|p| &p.ty == b"ispe")?;
    let (w, ht) = (be(b, ispe.body + 4, 4).ok()? as u32, be(b, ispe.body + 8, 4).ok()? as u32);
    (w > 0 && ht > 0).then(|| if h.angle(b).0 % 2 == 1 { (ht, w) } else { (w, ht) })
}

/// Rotate the displayed picture a quarter turn. See [`rotate_verified`].
pub fn rotate(path: &Path, cw: bool) -> anyhow::Result<u8> {
    rotate_verified(path, cw, |_| Ok(()))
}

/// Rotates and returns the new `irot` angle. `decode_check` gets the
/// rewritten temp file before it replaces the original; an error aborts
/// and leaves the original untouched.
pub fn rotate_verified(path: &Path, cw: bool, decode_check: impl FnOnce(&Path) -> anyhow::Result<()>) -> anyhow::Result<u8> {
    let b = std::fs::read(path)?;
    let (out, angle) = rotated(&b, cw)?;
    verify(&b, &out, angle).context("HEIF rewrite failed its check")?;
    let tmp = path.with_file_name(format!("{}.tvtmp", path.file_name().unwrap_or_default().to_string_lossy()));
    let res = (|| -> anyhow::Result<()> {
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&out)?;
            f.sync_all()?;
        }
        ensure!(std::fs::read(&tmp)? == out, "temp file read back differs");
        decode_check(&tmp)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res.map(|_| angle)
}

/// Every item's bytes unchanged (Exif: only the orientation), primary angle as expected.
fn verify(old: &[u8], new: &[u8], angle: u8) -> anyhow::Result<()> {
    let a = parse(old)?;
    let n = parse(new)?;
    ensure!(n.primary == a.primary, "primary item changed");
    ensure!(n.angle(new).0 == angle, "angle not written");
    let exif_at = exif_orientation(new, &n).map(|x| x.0);
    for l in &a.locs {
        let (Some(x), Some(y)) = (a.data(old, l.item), n.data(new, l.item)) else {
            ensure!(a.data(old, l.item).is_none() && n.data(new, l.item).is_none(), "item {} lost", l.item);
            continue;
        };
        if a.types.get(&l.item) == Some(b"Exif") {
            ensure!(x.len() == y.len(), "Exif size changed");
            let diff = x.iter().zip(&y).filter(|(p, q)| p != q).count();
            ensure!(diff <= 2 && (diff == 0 || exif_at.is_some()), "Exif changed beyond orientation");
        } else {
            ensure!(x == y, "data of item {} changed", l.item);
        }
    }
    // the coded stream after meta is untouched
    ensure!(old.len() - a.meta.end == new.len() - n.meta.end && old[a.meta.end..] == new[n.meta.end..] || exif_at.is_some(), "mdat changed");
    Ok(())
}

enum Edit {
    /// Overwrite in place.
    Set(usize, Vec<u8>),
    /// Insert before this offset.
    Insert(usize, Vec<u8>),
}

/// The rewritten file and the primary's new angle.
fn rotated(b: &[u8], cw: bool) -> anyhow::Result<(Vec<u8>, u8)> {
    rotated_opts(b, cw, false)
}

/// Test hook: always add a new `irot` property (the path files without one take).
#[doc(hidden)]
pub fn rotated_with_new_irot(b: &[u8], cw: bool) -> anyhow::Result<Vec<u8>> {
    let (out, angle) = rotated_opts(b, cw, true)?;
    verify(b, &out, angle)?;
    Ok(out)
}

fn rotated_opts(b: &[u8], cw: bool, force_new: bool) -> anyhow::Result<(Vec<u8>, u8)> {
    let h = parse(b)?;
    ensure!(h.entry(h.primary).is_some(), "primary item has no properties");
    let (cur, mirror_after) = h.angle(b);
    // anticlockwise quarter turns; a mirror after the rotation flips the sense
    let step: u8 = if cw != mirror_after { 3 } else { 1 };
    let new = (cur + step) & 3;
    let group = h.group();
    let mut edits: Vec<Edit> = Vec::new();

    let irot_of = |item: u32| -> Option<u16> {
        h.entry(item)?.assocs.iter().find(|x| h.prop(x.index).is_some_and(|p| &p.ty == b"irot")).map(|x| x.index)
    };
    let users = |index: u16| -> HashSet<u32> {
        h.ipma_entries.iter().filter(|e| e.assocs.iter().any(|x| x.index == index)).map(|e| e.item).collect()
    };

    let mut grow = 0usize; // bytes added inside ipco/ipma
    let mut ipco_grow = 0usize;
    let mut ipma_grow = 0usize;
    let existing = irot_of(h.primary);
    let only_ours = !force_new && existing.is_some_and(|i| users(i).iter().all(|u| group.contains(u)));
    if let (Some(i), true) = (existing, only_ours) {
        let p = h.prop(i).unwrap();
        edits.push(Edit::Set(p.body, vec![(b[p.body] & !3) | new]));
    } else {
        // a fresh irot property for our group
        let index = h.props.len() as u16 + 1;
        let wide = h.ipma_flags & 1 != 0;
        ensure!(index <= if wide { 0x7FFF } else { 0x7F }, "too many item properties");
        let mut irot = 9u32.to_be_bytes().to_vec();
        irot.extend_from_slice(b"irot");
        irot.push(new);
        edits.push(Edit::Insert(h.ipco.end, irot));
        ipco_grow += 9;
        for item in &group {
            let Some(e) = h.entry(*item) else { continue };
            let enc = |essential: bool| -> Vec<u8> {
                if wide { put_be(((essential as u64) << 15) | index as u64, 2) } else { put_be(((essential as u64) << 7) | index as u64, 1) }
            };
            if let Some(old) = e.assocs.iter().find(|x| h.prop(x.index).is_some_and(|p| &p.ty == b"irot")) {
                edits.push(Edit::Set(old.at, enc(true)));
            } else {
                ensure!(e.assocs.len() < 255, "too many associations");
                // transforms apply in order: clap, irot, imir
                let ty = |x: &Assoc| h.prop(x.index).map(|p| p.ty);
                let pos = e
                    .assocs
                    .iter()
                    .position(|x| ty(x).as_ref() == Some(b"imir"))
                    .unwrap_or(e.assocs.len());
                let at = e.assocs.get(pos).map(|x| x.at).unwrap_or_else(|| {
                    let last = e.assocs.last().map(|x| x.at + if wide { 2 } else { 1 });
                    last.unwrap_or(e.count_at + 1)
                });
                edits.push(Edit::Set(e.count_at, vec![e.assocs.len() as u8 + 1]));
                let bytes = enc(true);
                ipma_grow += bytes.len();
                edits.push(Edit::Insert(at, bytes));
            }
        }
        grow = ipco_grow + ipma_grow;
    }

    if grow > 0 {
        // Box sizes on the path to the insertions.
        let size = |x: &Bx, add: usize| -> anyhow::Result<Edit> {
            let total = (x.end - x.start + add) as u64;
            Ok(if x.large {
                Edit::Set(x.start + 8, put_be(total, 8))
            } else {
                ensure!(total <= u32::MAX as u64, "box too large");
                Edit::Set(x.start, put_be(total, 4))
            })
        };
        edits.push(size(&h.meta, grow)?);
        edits.push(size(&h.iprp, grow)?);
        edits.push(size(&h.ipco, ipco_grow)?);
        if ipma_grow > 0 {
            edits.push(size(&h.ipma, ipma_grow)?);
        }
        // Everything stored at or after the first insertion moves by `grow`
        // (both insertions sit inside iprp, which precedes nothing we point into
        // between them except ipma itself, which holds no item data).
        let ins = h.ipco.end.min(h.ipma.start);
        let fits = |v: u64, n: usize| n == 8 || v <= u32::MAX as u64;
        for l in &h.locs {
            if l.method != 0 || l.dref != 0 {
                continue;
            }
            if l.base != 0 && l.base as usize >= ins {
                let at = l.base_at.ok_or_else(|| anyhow!("iloc base"))?;
                let v = l.base + grow as u64;
                ensure!(fits(v, h.iloc_base_size), "offset overflow");
                edits.push(Edit::Set(at, put_be(v, h.iloc_base_size)));
                continue;
            }
            for e in &l.extents {
                if ((l.base + e.offset) as usize) < ins {
                    continue;
                }
                let at = e.off_at.ok_or_else(|| anyhow!("cannot move an extent without an offset field"))?;
                let v = e.offset + grow as u64;
                ensure!(fits(v, h.iloc_offset_size), "offset overflow");
                edits.push(Edit::Set(at, put_be(v, h.iloc_offset_size)));
            }
        }
    }

    // Keep EXIF consistent with the new angle.
    if let Some((at, le, old)) = exif_orientation(b, &h) {
        let v = if mirror_after || old > 8 || matches!(old, 2 | 4 | 5 | 7) {
            if cw { jpeg_orient::rotate_cw(old) } else { jpeg_orient::rotate_ccw(old) }
        } else {
            exif_for(new)
        };
        edits.push(Edit::Set(at, if le { v.to_le_bytes() } else { v.to_be_bytes() }.to_vec()));
    }

    // Apply: overwrites first (original coordinates), then insertions from the back.
    let mut out = b.to_vec();
    for e in &edits {
        if let Edit::Set(at, v) = e {
            out[*at..*at + v.len()].copy_from_slice(v);
        }
    }
    let mut ins: Vec<(usize, &Vec<u8>)> = edits.iter().filter_map(|e| if let Edit::Insert(a, v) = e { Some((*a, v)) } else { None }).collect();
    ins.sort_by_key(|x| std::cmp::Reverse(x.0));
    for (at, v) in ins {
        out.splice(at..at, v.iter().copied());
    }
    let _ = h.idat; // idat-relative offsets don't move
    Ok((out, new))
}

/// The camera (EXIF make / model) of a HEIC, reading only its `meta` box
/// and the EXIF item, not the picture.
pub fn camera(path: &Path) -> Option<String> {
    let (e, t) = exif_tiff(path)?;
    jpeg_orient::tiff_camera(&e, t)
}

/// Byte ranges (in `b`, the whole file) holding the Exif item and XMP or
/// other `mime` items: what [`crate::strip`] blanks before a file is shared.
pub fn metadata_ranges(b: &[u8]) -> anyhow::Result<Vec<std::ops::Range<usize>>> {
    let h = parse(b)?;
    let mut out = Vec::new();
    for (item, ty) in &h.types {
        if ty != b"Exif" && ty != b"mime" {
            continue;
        }
        let Some(l) = h.locs.iter().find(|l| l.item == *item) else { continue };
        ensure!(l.dref == 0, "metadata stored outside the file");
        for x in &l.extents {
            let s = match l.method {
                0 => (l.base + x.offset) as usize,
                1 => h.idat.ok_or_else(|| anyhow!("no idat"))?.body + (l.base + x.offset) as usize,
                _ => anyhow::bail!("unknown item storage"),
            };
            let len = if x.length == 0 { b.len().saturating_sub(s) } else { x.length as usize };
            ensure!(s + len <= b.len(), "metadata past the end of the file");
            out.push(s..s + len);
        }
    }
    Ok(out)
}

/// A HEIC's EXIF block and where its TIFF header starts in it, reading
/// only the `meta` box and the EXIF item, not the picture.
pub fn exif_tiff(path: &Path) -> Option<(Vec<u8>, usize)> {
    let mut f = std::fs::File::open(path).ok()?;
    let (head, h) = head_of(&mut f)?;
    exif_in(&mut f, &head, &h)
}

/// A picture's size as shown, and its EXIF block.
pub(crate) type SizeAndExif = (Option<(u32, u32)>, Option<(Vec<u8>, usize)>);

/// Both from one reading of the `meta` box.
pub(crate) fn size_and_exif<F: std::io::Read + std::io::Seek>(f: &mut F) -> Option<SizeAndExif> {
    let (head, h) = head_of(f)?;
    Some((shown_size(&head, &h), exif_in(f, &head, &h)))
}

/// `ftyp` and `meta` side by side, parsed.
fn head_of<F: std::io::Read + std::io::Seek>(f: &mut F) -> Option<(Vec<u8>, Heif)> {
    use std::io::SeekFrom;
    let len = f.seek(SeekFrom::End(0)).ok()?;
    // ftyp and meta (the first boxes) side by side: everything inside meta
    // is relative to it, and the EXIF item's file offset is read directly
    let mut pos = 0u64;
    let mut head: Vec<u8> = Vec::new();
    while pos + 8 <= len && pos < 4 << 20 {
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8]).ok()?;
        let mut size = u32::from_be_bytes(h[0..4].try_into().unwrap()) as u64;
        if size == 1 {
            f.read_exact(&mut h[8..16]).ok()?;
            size = u64::from_be_bytes(h[8..16].try_into().unwrap());
        } else if size == 0 {
            size = len - pos;
        }
        if size < 8 {
            return None;
        }
        let ty = [h[4], h[5], h[6], h[7]];
        if &ty == b"ftyp" || &ty == b"meta" {
            if size > 4 << 20 {
                return None;
            }
            let mut b = vec![0u8; size as usize];
            f.seek(SeekFrom::Start(pos)).ok()?;
            f.read_exact(&mut b).ok()?;
            head.extend_from_slice(&b);
            if &ty == b"meta" {
                break;
            }
        }
        pos += size;
    }
    let h = parse(&head).ok()?;
    Some((head, h))
}

/// The Exif item of a parsed head, and where its TIFF header starts.
fn exif_in<F: std::io::Read + std::io::Seek>(f: &mut F, head: &[u8], h: &Heif) -> Option<(Vec<u8>, usize)> {
    use std::io::SeekFrom;
    let item = *h.types.iter().find(|(_, t)| *t == b"Exif")?.0;
    let l = h.locs.iter().find(|l| l.item == item)?;
    if l.dref != 0 || l.extents.len() != 1 || l.extents[0].length > 1 << 20 {
        return None;
    }
    let e = match l.method {
        0 => {
            let mut e = vec![0u8; l.extents[0].length as usize];
            f.seek(SeekFrom::Start(l.base + l.extents[0].offset)).ok()?;
            f.read_exact(&mut e).ok()?;
            e
        }
        1 => {
            let idat = h.idat?;
            let s = idat.body + (l.base + l.extents[0].offset) as usize;
            head.get(s..s + l.extents[0].length as usize)?.to_vec()
        }
        _ => return None,
    };
    let hdr = be(&e, 0, 4).ok()? as usize;
    let mut t = 4 + hdr;
    if e.get(t..t + 6) == Some(b"Exif\0\0") {
        t += 6;
    }
    Some((e, t))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny synthetic HEIF: two items (primary 1, thumbnail 2 via thmb),
    /// an Exif item, data in mdat after meta, idat-stored item 4.
    fn synth(with_irot: bool, wide: bool) -> Vec<u8> {
        fn bx(ty: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            v.extend_from_slice(ty);
            v.extend_from_slice(body);
            v
        }
        fn full(ty: &[u8; 4], v: u8, flags: u32, body: &[u8]) -> Vec<u8> {
            let mut b = vec![v];
            b.extend_from_slice(&flags.to_be_bytes()[1..]);
            b.extend_from_slice(body);
            bx(ty, &b)
        }
        let infe = |id: u16, ty: &[u8; 4]| {
            let mut b = id.to_be_bytes().to_vec();
            b.extend_from_slice(&[0, 0]);
            b.extend_from_slice(ty);
            b.push(0);
            full(b"infe", 2, 0, &b)
        };
        let mut iinf_b = 4u16.to_be_bytes().to_vec();
        for (i, t) in [(1, b"hvc1"), (2, b"hvc1"), (3, b"Exif"), (4, b"grid")] {
            iinf_b.extend(infe(i, t));
        }
        let iinf = full(b"iinf", 0, 0, &iinf_b);
        let mut thmb = 2u16.to_be_bytes().to_vec();
        thmb.extend_from_slice(&1u16.to_be_bytes());
        thmb.extend_from_slice(&1u16.to_be_bytes());
        let iref = full(b"iref", 0, 0, &bx(b"thmb", &thmb));
        let mut ipco_b = bx(b"ispe", &[0, 0, 0, 0, 0, 0, 0, 40, 0, 0, 0, 20]);
        ipco_b.extend(bx(b"hvcC", &[1, 2, 3]));
        if with_irot {
            ipco_b.extend(bx(b"irot", &[3]));
        }
        let ipco = bx(b"ipco", &ipco_b);
        let a = |e: u16, i: u16| if wide { ((e << 15) | i).to_be_bytes().to_vec() } else { vec![((e << 7) | i) as u8] };
        let mut ipma_b = 2u32.to_be_bytes().to_vec();
        for item in [1u16, 2] {
            ipma_b.extend_from_slice(&item.to_be_bytes());
            let mut l = vec![a(0, 1), a(1, 2)];
            if with_irot {
                l.push(a(1, 3));
            }
            ipma_b.push(l.len() as u8);
            ipma_b.extend(l.concat());
        }
        let ipma = full(b"ipma", 0, wide as u32, &ipma_b);
        let iprp = bx(b"iprp", &[ipco, ipma].concat());
        let pitm = full(b"pitm", 0, 0, &1u16.to_be_bytes());
        let hdlr = full(b"hdlr", 0, 0, b"\0\0\0\0pict\0\0\0\0\0\0\0\0\0\0\0\0\0");
        let idat = bx(b"idat", &[9, 9, 9, 9]);
        // exif payload: header offset 0, then a big endian TIFF with orientation 6
        let mut exif = 0u32.to_be_bytes().to_vec();
        exif.extend_from_slice(b"MM\0\x2A\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0");
        let pix1 = b"PRIMARY-PIXELS-0123456789".to_vec();
        let pix2 = b"thumb".to_vec();
        let build_iloc = |mdat_body: u32| {
            let mut v = vec![0x44, 0x00]; // offset 4, length 4, base 0
            v.extend_from_slice(&4u16.to_be_bytes());
            let mut off = mdat_body;
            for (id, len) in [(1u16, pix1.len()), (2, pix2.len()), (3, exif.len())] {
                v.extend_from_slice(&id.to_be_bytes());
                v.extend_from_slice(&0u16.to_be_bytes());
                v.extend_from_slice(&1u16.to_be_bytes());
                v.extend_from_slice(&off.to_be_bytes());
                v.extend_from_slice(&(len as u32).to_be_bytes());
                off += len as u32;
            }
            // item 4 in idat: needs iloc v1 for construction method, so keep v0 and store it as file data too
            v.extend_from_slice(&4u16.to_be_bytes());
            v.extend_from_slice(&0u16.to_be_bytes());
            v.extend_from_slice(&1u16.to_be_bytes());
            v.extend_from_slice(&off.to_be_bytes());
            v.extend_from_slice(&4u32.to_be_bytes());
            full(b"iloc", 0, 0, &v)
        };
        let ftyp = bx(b"ftyp", b"heic\0\0\0\0mif1heic");
        let meta_len = |iloc: &Vec<u8>| 12 + [&hdlr, &pitm, &iinf, &iref, &iprp, &idat, iloc].iter().map(|x| x.len()).sum::<usize>();
        let probe = build_iloc(0);
        let mdat_body = (ftyp.len() + meta_len(&probe) + 8) as u32;
        let iloc = build_iloc(mdat_body);
        let meta = full(b"meta", 0, 0, &[hdlr.clone(), pitm.clone(), iinf.clone(), iref.clone(), iprp.clone(), idat.clone(), iloc].concat());
        let mdat = bx(b"mdat", &[pix1.clone(), pix2.clone(), exif.clone(), vec![7, 7, 7, 7]].concat());
        [ftyp, meta, mdat].concat()
    }

    fn check(b: &[u8], with_irot: bool, wide: bool) {
        let (o1, a1) = rotated(b, true).unwrap();
        verify(b, &o1, a1).unwrap();
        let h = parse(&o1).unwrap();
        assert_eq!(a1, if with_irot { 2 } else { 3 });
        // thumbnail turned with it
        let t = h.entry(2).unwrap().assocs.iter().find(|x| h.prop(x.index).unwrap().ty == *b"irot").unwrap();
        assert_eq!(o1[h.prop(t.index).unwrap().body] & 3, a1);
        assert_eq!(h.data(&o1, 1).unwrap(), b"PRIMARY-PIXELS-0123456789");
        assert_eq!(h.data(&o1, 4).unwrap(), [7, 7, 7, 7]);
        assert_eq!(exif_orientation(&o1, &h).unwrap().2, exif_for(a1));
        // and back
        let (o2, a2) = rotated(&o1, false).unwrap();
        verify(&o1, &o2, a2).unwrap();
        assert_eq!(a2, if with_irot { 3 } else { 0 });
        // four turns: stable size, angle back
        let mut cur = o2.clone();
        for _ in 0..4 {
            cur = rotated(&cur, true).unwrap().0;
        }
        assert_eq!(parse(&cur).unwrap().angle(&cur).0, a2);
        assert_eq!(cur.len(), o2.len());
        let _ = wide;
    }

    #[test]
    fn header_size_of_heif() {
        let p = std::env::temp_dir().join(format!("tvsize-{}.heic", std::process::id()));
        // ispe 40 x 20, with and without irot 3 (a quarter turn)
        for (irot, want) in [(false, (40, 20)), (true, (20, 40))] {
            std::fs::write(&p, synth(irot, false)).unwrap();
            assert_eq!(crate::exif::photo(&p).size, Some(want));
        }
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn synthetic_with_irot_patches_in_place() {
        let b = synth(true, false);
        let (o, _) = rotated(&b, true).unwrap();
        assert_eq!(o.len(), b.len());
        check(&b, true, false);
    }

    #[test]
    fn synthetic_without_irot_inserts_and_shifts() {
        for wide in [false, true] {
            let b = synth(false, wide);
            let (o, _) = rotated(&b, true).unwrap();
            assert_eq!(o.len(), b.len() + 9 + 2 * if wide { 2 } else { 1 });
            check(&b, false, wide);
        }
    }

    /// A real iPhone HEIC, from `TV_TEST_HEIC=path`. Never modified: tests
    /// work on a copy in temp.
    pub(crate) fn real_heic() -> Option<std::path::PathBuf> {
        std::env::var_os("TV_TEST_HEIC").map(Into::into)
    }

    #[test]
    fn real_heic_copy() {
        let Some(src) = real_heic() else { return };
        let p = std::env::temp_dir().join(format!("tvheic-{}.heic", std::process::id()));
        std::fs::copy(&src, &p).unwrap();
        let before = std::fs::read(&p).unwrap();
        let a0 = read(&p).unwrap();
        let a1 = rotate(&p, true).unwrap();
        assert_eq!(a1, (a0 + 3) & 3);
        assert_eq!(read(&p).unwrap(), a1);
        let mid = std::fs::read(&p).unwrap();
        verify(&before, &mid, a1).unwrap();
        rotate(&p, false).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), before, "cw then ccw restores the file exactly");
        let _ = std::fs::remove_file(&p);
    }
}

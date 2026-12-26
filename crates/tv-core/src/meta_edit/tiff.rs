//! The TIFF block inside EXIF (JPEG, PNG, WebP, HEIC). One primitive
//! rewrites an IFD with tags set and removed: untouched entries are copied
//! verbatim and nothing they point at moves (MakerNotes survive), and what
//! is replaced or removed is zeroed unless something else still uses it.

use super::{jpeg, wall, zone, Change};
use anyhow::{ensure, Context};
use std::collections::HashSet;
use std::ops::Range;

const DATE_TIME: u16 = 0x0132;
const EXIF_IFD: u16 = 0x8769;
const GPS_IFD: u16 = 0x8825;
const INTEROP_IFD: u16 = 0xA005;
const SUB_IFDS: u16 = 0x014A;
const ORIGINAL: u16 = 0x9003;
const DIGITIZED: u16 = 0x9004;
const OFFSETS: [u16; 3] = [0x9010, 0x9011, 0x9012];
/// TimeZoneOffset (TIFF/EP).
const ZONE_HOURS: u16 = 0x882A;
const THUMB_AT: u16 = 0x0201;
const THUMB_LEN: u16 = 0x0202;

fn subsec(tag: u16) -> bool {
    (0x9290..=0x9292).contains(&tag)
}

fn date_tag(tag: u16) -> bool {
    matches!(tag, DATE_TIME | ORIGINAL | DIGITIZED | ZONE_HOURS) || OFFSETS.contains(&tag) || subsec(tag)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Owner {
    Table(usize),
    Value(usize, u16),
    Other,
}

#[derive(Clone, Copy)]
struct Entry([u8; 12]);

/// A tag to write: its type, count and value in the block's byte order.
struct Set {
    tag: u16,
    ty: u16,
    count: u32,
    data: Vec<u8>,
}

struct Table {
    entries: Vec<Entry>,
    next: u32,
    /// Bytes the table takes now.
    len: usize,
}

struct Tiff {
    b: Vec<u8>,
    le: bool,
    /// Ranges no longer wanted: zeroed at the end, where nothing live is.
    garbage: Vec<Range<usize>>,
}

fn size_of(ty: u16) -> Option<usize> {
    Some(match ty {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 => 8,
        _ => return None,
    })
}

impl Tiff {
    fn new(b: &[u8]) -> anyhow::Result<Self> {
        let le = match b.get(0..2) {
            Some(b"II") => true,
            Some(b"MM") => false,
            _ => anyhow::bail!("bad TIFF header"),
        };
        let t = Tiff { b: b.to_vec(), le, garbage: Vec::new() };
        ensure!(t.u16(2) == Some(42), "bad TIFF header");
        Ok(t)
    }

    fn u16(&self, at: usize) -> Option<u16> {
        let s = self.b.get(at..at.checked_add(2)?)?;
        Some(if self.le { u16::from_le_bytes([s[0], s[1]]) } else { u16::from_be_bytes([s[0], s[1]]) })
    }
    fn u32(&self, at: usize) -> Option<u32> {
        let s = self.b.get(at..at.checked_add(4)?)?;
        let a = [s[0], s[1], s[2], s[3]];
        Some(if self.le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) })
    }
    fn p16(&self, v: u16) -> [u8; 2] {
        if self.le { v.to_le_bytes() } else { v.to_be_bytes() }
    }
    fn p32(&self, v: u32) -> [u8; 4] {
        if self.le { v.to_le_bytes() } else { v.to_be_bytes() }
    }

    fn tag(&self, e: &Entry) -> u16 {
        let a = [e.0[0], e.0[1]];
        if self.le { u16::from_le_bytes(a) } else { u16::from_be_bytes(a) }
    }
    fn ty(&self, e: &Entry) -> u16 {
        let a = [e.0[2], e.0[3]];
        if self.le { u16::from_le_bytes(a) } else { u16::from_be_bytes(a) }
    }
    fn word(&self, e: &Entry, at: usize) -> u32 {
        let a = [e.0[at], e.0[at + 1], e.0[at + 2], e.0[at + 3]];
        if self.le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) }
    }

    fn table(&self, at: usize) -> anyhow::Result<Table> {
        ensure!(at >= 8, "bad IFD offset");
        let n = self.u16(at).context("IFD outside the EXIF block")? as usize;
        ensure!(n <= 2000, "bad IFD");
        let end = at + 2 + n * 12;
        ensure!(end <= self.b.len(), "IFD runs past the EXIF block");
        let entries = self.b[at + 2..end].chunks_exact(12).map(|c| Entry(c.try_into().unwrap_or([0; 12]))).collect();
        let next = self.u32(end);
        Ok(Table { entries, next: next.unwrap_or(0), len: 2 + n * 12 + if next.is_some() { 4 } else { 0 } })
    }

    fn find(&self, t: &Table, tag: u16) -> Option<Entry> {
        t.entries.iter().find(|e| self.tag(e) == tag).copied()
    }

    /// Length of an entry's value, in or out of the entry.
    fn value_len(&self, e: &Entry) -> Option<usize> {
        size_of(self.ty(e))?.checked_mul(self.word(e, 4) as usize)
    }

    /// Where an entry's value lies when it isn't inside the entry.
    fn out_of_line(&self, e: &Entry) -> Option<Range<usize>> {
        let n = self.value_len(e)?;
        if n <= 4 {
            return None;
        }
        let at = self.word(e, 8) as usize;
        (at < self.b.len()).then(|| at..at.saturating_add(n).min(self.b.len()))
    }

    /// An entry's value bytes, wherever they are.
    fn value(&self, e: &Entry) -> Option<Vec<u8>> {
        let n = self.value_len(e)?;
        if n <= 4 {
            return Some(e.0[8..8 + n].to_vec());
        }
        let at = self.word(e, 8) as usize;
        self.b.get(at..at.checked_add(n)?).map(<[u8]>::to_vec)
    }

    fn longs(&self, e: &Entry) -> Vec<u32> {
        let Some(v) = self.value(e) else { return Vec::new() };
        match self.ty(e) {
            3 => v.chunks_exact(2).map(|c| if self.le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) } as u32).collect(),
            4 | 13 => v.chunks_exact(4).map(|c| {
                let a = [c[0], c[1], c[2], c[3]];
                if self.le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) }
            })
            .collect(),
            _ => Vec::new(),
        }
    }

    fn pointer(&self, t: &Table, tag: u16) -> Option<usize> {
        let at = *self.longs(&self.find(t, tag)?).first()? as usize;
        (at != 0).then_some(at)
    }

    /// Every byte range reachable from the IFDs at `roots`.
    fn reach(&self, mut roots: Vec<usize>) -> Vec<(Range<usize>, Owner)> {
        let mut out = vec![(0..8, Owner::Other)];
        let mut seen = HashSet::new();
        while let Some(at) = roots.pop() {
            if at == 0 || !seen.insert(at) || seen.len() > 64 {
                continue;
            }
            let Ok(t) = self.table(at) else { continue };
            out.push((at..at + t.len, Owner::Table(at)));
            for e in &t.entries {
                let tag = self.tag(e);
                if let Some(r) = self.out_of_line(e) {
                    out.push((r, Owner::Value(at, tag)));
                }
                if matches!(tag, EXIF_IFD | GPS_IFD | INTEROP_IFD | SUB_IFDS) {
                    roots.extend(self.longs(e).into_iter().map(|v| v as usize));
                }
            }
            for (start, len) in [(THUMB_AT, THUMB_LEN), (0x0111, 0x0117), (0x0144, 0x0145)] {
                if let (Some(a), Some(n)) = (self.find(&t, start), self.find(&t, len)) {
                    for (a, n) in self.longs(&a).into_iter().zip(self.longs(&n)) {
                        let a = (a as usize).min(self.b.len());
                        out.push((a..a.saturating_add(n as usize).min(self.b.len()), Owner::Other));
                    }
                }
            }
            roots.push(t.next as usize);
        }
        out
    }

    fn live(&self) -> Vec<(Range<usize>, Owner)> {
        self.reach(self.u32(4).map(|v| v as usize).into_iter().collect())
    }

    /// A whole sub-IFD goes.
    fn discard(&mut self, at: usize) {
        let gone: Vec<Range<usize>> = self.reach(vec![at]).into_iter().filter(|x| x.1 != Owner::Other).map(|x| x.0).collect();
        self.garbage.extend(gone);
    }

    fn append(&mut self, data: &[u8]) -> anyhow::Result<usize> {
        if self.b.len() % 2 == 1 {
            self.b.push(0);
        }
        let at = self.b.len();
        ensure!(at + data.len() < u32::MAX as usize, "EXIF block too large");
        self.b.extend_from_slice(data);
        Ok(at)
    }

    /// Rewrites the IFD at `at` (None: a new one) with `set` written and the
    /// tags `drop` names removed. Returns where the table now is; it stays
    /// put when it fits.
    fn rewrite(&mut self, at: Option<usize>, set: Vec<Set>, drop: &dyn Fn(u16) -> bool, next: Option<u32>) -> anyhow::Result<usize> {
        let old = match at {
            Some(at) => self.table(at)?,
            None => Table { entries: Vec::new(), next: 0, len: 0 },
        };
        let live = self.live();
        let shared = |r: &Range<usize>, me: Owner| live.iter().any(|(x, o)| *o != me && x.start < r.end && r.start < x.end);
        let mut out = Vec::new();
        for e in &old.entries {
            let tag = self.tag(e);
            if set.iter().any(|s| s.tag == tag) || drop(tag) {
                if let Some(r) = self.out_of_line(e) {
                    self.garbage.push(r);
                }
            } else {
                out.push(*e);
            }
        }
        for s in set {
            let mut e = [0u8; 12];
            e[0..2].copy_from_slice(&self.p16(s.tag));
            e[2..4].copy_from_slice(&self.p16(s.ty));
            e[4..8].copy_from_slice(&self.p32(s.count));
            if s.data.len() <= 4 {
                e[8..8 + s.data.len()].copy_from_slice(&s.data);
            } else {
                // over the old value when it's the same size and only this tag's
                let reuse = old.entries.iter().filter(|o| self.tag(o) == s.tag).find_map(|o| {
                    let r = self.out_of_line(o)?;
                    let me = Owner::Value(at.unwrap_or(0), s.tag);
                    (r.len() == s.data.len() && self.value_len(o) == Some(s.data.len()) && !shared(&r, me)).then_some(r)
                });
                let to = match reuse {
                    Some(r) => {
                        self.b[r.clone()].copy_from_slice(&s.data);
                        // it isn't garbage any more
                        self.garbage.retain(|g| *g != r);
                        r.start
                    }
                    None => self.append(&s.data)?,
                };
                e[8..12].copy_from_slice(&self.p32(to as u32));
            }
            out.push(Entry(e));
        }
        out.sort_by_key(|e| self.tag(e));
        let mut bytes = self.p16(u16::try_from(out.len()).context("IFD too large")?).to_vec();
        for e in &out {
            bytes.extend_from_slice(&e.0);
        }
        // (a table may stop at the very end of the block with no "next")
        let next = next.unwrap_or(old.next);
        if at.is_none() || old.len == 6 + old.entries.len() * 12 || next != 0 {
            bytes.extend_from_slice(&self.p32(next));
        }
        if let Some(at) = at {
            let room = at..at + old.len;
            if bytes.len() <= old.len && !shared(&room, Owner::Table(at)) {
                self.b[at..at + bytes.len()].copy_from_slice(&bytes);
                self.b[at + bytes.len()..room.end].fill(0);
                return Ok(at);
            }
            self.garbage.push(room);
        }
        if bytes.len() == 2 + out.len() * 12 {
            bytes.extend_from_slice(&[0; 4]);
        }
        self.append(&bytes)
    }

    fn finish(&mut self) {
        let live = self.live();
        for g in std::mem::take(&mut self.garbage) {
            for i in g.start..g.end.min(self.b.len()) {
                if !live.iter().any(|(r, _)| r.contains(&i)) {
                    self.b[i] = 0;
                }
            }
        }
    }

    /// Copies of an old value left in dead space by whatever wrote the file.
    fn sweep(&mut self, old: &[Vec<u8>]) {
        let live = self.live();
        for v in old.iter().filter(|v| v.len() >= 10 && v.iter().any(|&c| c != 0 && c != b' ')) {
            let mut i = 8;
            while i + v.len() <= self.b.len() {
                if self.b[i..i + v.len()] == v[..] && !live.iter().any(|(r, _)| r.start < i + v.len() && i < r.end) {
                    self.b[i..i + v.len()].fill(0);
                }
                i += 1;
            }
        }
    }

    fn ascii(&self, tag: u16, s: &str) -> Set {
        let mut data = s.as_bytes().to_vec();
        data.push(0);
        Set { tag, ty: 2, count: data.len() as u32, data }
    }

    fn long(&self, tag: u16, v: usize) -> Set {
        Set { tag, ty: 4, count: 1, data: self.p32(v as u32).to_vec() }
    }

    fn gps(&self, la: f64, lo: f64) -> Vec<Set> {
        let rat = |v: f64| {
            // whole ten-thousandths of a second: about 3 mm
            let u = (v.abs() * 36_000_000.0).round() as u64;
            let parts = [(u / 36_000_000, 1), (u % 36_000_000 / 600_000, 1), (u % 600_000, 10_000)];
            parts.iter().flat_map(|&(n, d)| [self.p32(n as u32), self.p32(d)].concat()).collect::<Vec<u8>>()
        };
        let name = |tag: u16, s: &[u8; 2]| Set { tag, ty: 2, count: 2, data: s.to_vec() };
        vec![
            Set { tag: 0, ty: 1, count: 4, data: vec![2, 3, 0, 0] },
            name(1, if la < 0.0 { b"S\0" } else { b"N\0" }),
            Set { tag: 2, ty: 5, count: 3, data: rat(la) },
            name(3, if lo < 0.0 { b"W\0" } else { b"E\0" }),
            Set { tag: 4, ty: 5, count: 3, data: rat(lo) },
        ]
    }

    /// The old date and position values, for [`Tiff::sweep`].
    fn old_values(&self, ch: &Change) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let Some(Ok(t0)) = self.u32(4).map(|v| self.table(v as usize)) else { return out };
        let mut tables = Vec::new();
        for at in [self.pointer(&t0, EXIF_IFD), Some(t0.next as usize)].into_iter().flatten() {
            tables.extend(self.table(at));
        }
        let gps = self.pointer(&t0, GPS_IFD).and_then(|at| self.table(at).ok());
        tables.push(t0);
        for t in &tables {
            for e in &t.entries {
                if ch.when.is_some() && matches!(self.tag(e), DATE_TIME | ORIGINAL | DIGITIZED) {
                    out.extend(self.value(e));
                }
            }
        }
        if let Some(g) = gps {
            for e in &g.entries {
                if (ch.place.is_some() && matches!(self.tag(e), 2 | 4)) || (ch.when.is_some() && self.tag(e) == 0x1D) {
                    out.extend(self.value(e));
                }
            }
        }
        out
    }

    /// `add`: write the new values; else only take the old ones out, in place.
    fn apply(&mut self, ch: &Change, add: bool) -> anyhow::Result<()> {
        let at0 = self.u32(4).context("short EXIF")? as usize;
        let t0 = self.table(at0)?;
        let old = self.old_values(ch);
        let exif = self.pointer(&t0, EXIF_IFD);
        let gps = self.pointer(&t0, GPS_IFD);
        let (when, place) = (ch.when, ch.place);
        let mut set0 = Vec::new();

        if let Some(w) = when {
            let date = wall(w, "%Y:%m:%d %H:%M:%S");
            if add {
                let off = zone(w.off, ":");
                let mut set = vec![self.ascii(ORIGINAL, &date), self.ascii(DIGITIZED, &date)];
                set.extend(OFFSETS.iter().map(|&t| self.ascii(t, &off)));
                let p = self.rewrite(exif, set, &|t| subsec(t) || t == ZONE_HOURS, None)?;
                set0.push(self.long(EXIF_IFD, p));
                set0.push(self.ascii(DATE_TIME, &date));
                for t in [ORIGINAL, DIGITIZED] {
                    if self.find(&t0, t).is_some() {
                        set0.push(self.ascii(t, &date));
                    }
                }
            } else if let Some(e) = exif {
                let p = self.rewrite(Some(e), Vec::new(), &date_tag, None)?;
                set0.push(self.long(EXIF_IFD, p));
            }
        }

        if let Some((la, lo)) = place {
            if add {
                let set = self.gps(la, lo);
                let p = self.rewrite(gps, set, &|_| true, Some(0))?;
                set0.push(self.long(GPS_IFD, p));
            } else if let Some(g) = gps {
                self.discard(g);
            }
        } else if let (Some(_), Some(g)) = (when, gps) {
            let p = self.rewrite(Some(g), Vec::new(), &|t| t == 0x07 || t == 0x1D, None)?;
            set0.push(self.long(GPS_IFD, p));
        }

        // the thumbnail's IFD: its own date and place go
        let mut next = t0.next;
        if next != 0 && next as usize != at0 {
            if let Ok(t1) = self.table(next as usize) {
                let mut set1 = Vec::new();
                if let Some(g) = self.pointer(&t1, GPS_IFD).filter(|_| place.is_some()) {
                    self.discard(g);
                }
                if let Some(e) = self.pointer(&t1, EXIF_IFD).filter(|e| when.is_some() && Some(*e) != exif) {
                    if self.table(e).is_ok() {
                        let p = self.rewrite(Some(e), Vec::new(), &date_tag, None)?;
                        set1.push(self.long(EXIF_IFD, p));
                    }
                }
                let gone = |t: u16| (when.is_some() && date_tag(t)) || (place.is_some() && t == GPS_IFD);
                next = self.rewrite(Some(next as usize), set1, &gone, None)? as u32;
                if let (Some(a), Some(n)) = (self.find(&t1, THUMB_AT), self.find(&t1, THUMB_LEN)) {
                    let a = self.longs(&a).first().copied().unwrap_or(0) as usize;
                    let n = self.longs(&n).first().copied().unwrap_or(0) as usize;
                    if let Some(thumb) = a.checked_add(n).and_then(|end| self.b.get_mut(a..end)) {
                        jpeg::scrub_thumbnail(thumb, ch)?;
                    }
                }
            }
        }

        let drop0 = |t: u16| (when.is_some() && (subsec(t) || t == ZONE_HOURS || (!add && date_tag(t)))) || (!add && place.is_some() && t == GPS_IFD);
        let p0 = self.rewrite(Some(at0), set0, &drop0, Some(next))?;
        let h = self.p32(p0 as u32);
        self.b[4..8].copy_from_slice(&h);
        self.finish();
        self.sweep(&old);
        Ok(())
    }
}

/// The block with the change written.
pub(super) fn edit(block: &[u8], ch: &Change) -> anyhow::Result<Vec<u8>> {
    let mut t = Tiff::new(block)?;
    t.apply(ch, true)?;
    Ok(t.b)
}

/// A block with no entries (big endian), for files with no EXIF.
pub(super) fn empty() -> Vec<u8> {
    b"MM\0\x2A\0\0\0\x08\0\0\0\0\0\0".to_vec()
}

/// Takes the old date / place out without changing the length: for the
/// extra pictures some files carry (thumbnails, MPF, gain maps).
pub(super) fn scrub(block: &mut [u8], ch: &Change) -> anyhow::Result<()> {
    let mut t = Tiff::new(block)?;
    t.apply(ch, false)?;
    ensure!(t.b.len() == block.len(), "couldn't clear an embedded picture's EXIF");
    block.copy_from_slice(&t.b);
    Ok(())
}

/// ((wall clock read as UTC, offset), (lat, lon)) of a block. Unlike
/// [`crate::exif::parse`] any year counts.
pub(super) fn read(block: &[u8]) -> (Option<(i64, Option<i32>)>, Option<(f64, f64)>) {
    let Ok(t) = Tiff::new(block) else { return (None, None) };
    let Some(Ok(t0)) = t.u32(4).map(|v| t.table(v as usize)) else { return (None, None) };
    let text = |tb: &Table, tag: u16| {
        let v = t.value(&t.find(tb, tag)?)?;
        Some(String::from_utf8_lossy(&v).trim_end_matches('\0').trim().to_string())
    };
    let date = |s: String| chrono::NaiveDateTime::parse_from_str(&s, "%Y:%m:%d %H:%M:%S").ok().map(|d| d.and_utc().timestamp());
    let exif = t.pointer(&t0, EXIF_IFD).and_then(|at| t.table(at).ok());
    let original = exif.as_ref().and_then(|e| text(e, ORIGINAL)).and_then(date);
    let off = exif.as_ref().and_then(|e| {
        let first = if original.is_some() { 0x9011 } else { 0x9010 };
        text(e, first).or_else(|| text(e, 0x9010)).and_then(|s| crate::jpeg_orient::parse_offset(&s))
    });
    let time = original.or_else(|| text(&t0, DATE_TIME).and_then(date)).map(|local| (local, off));
    let gps = t.pointer(&t0, GPS_IFD).and_then(|at| t.table(at).ok()).and_then(|g| {
        let deg = |tag: u16, ref_tag: u16, neg: char| {
            let e = t.find(&g, tag)?;
            let v = (t.ty(&e) == 5).then(|| t.value(&e))??;
            let mut out = 0.0;
            for (k, div) in [1.0, 60.0, 3600.0].into_iter().enumerate() {
                let c = v.get(k * 8..k * 8 + 8)?;
                let w = |c: &[u8]| {
                    let a = [c[0], c[1], c[2], c[3]];
                    if t.le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) }
                };
                let (n, d) = (w(&c[..4]), w(&c[4..]));
                if d != 0 {
                    out += n as f64 / d as f64 / div;
                }
            }
            Some(if text(&g, ref_tag).is_some_and(|r| r.starts_with(neg)) { -out } else { out })
        };
        Some((deg(2, 1, 'S')?, deg(4, 3, 'W')?))
    });
    (time, gps)
}

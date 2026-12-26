//! MP4 / MOV / 3GP. The `moov` is rebuilt in memory. Same shape: the changed
//! bytes are written where they are. Else the new one is appended and synced,
//! and only then is the old one turned into a zeroed `free` box: the media
//! data never moves, so chunk offsets stay right. Every byte overwritten is
//! remembered, so an error puts the file back as it was.
//!
//! Timed metadata tracks (Live Photos' `mebx`, GoPro's) keep their samples.

use super::{wall, xmp, zone, Change, Embed, How};
use anyhow::{bail, ensure, Context};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::SystemTime;

/// Seconds from 1904 to 1970.
const EPOCH_1904: i64 = 2_082_844_800;
pub(super) const XMP_UUID: [u8; 16] = [0xBE, 0x7A, 0xCF, 0xCB, 0x97, 0xA9, 0x42, 0xE8, 0x9C, 0x71, 0x99, 0x94, 0x91, 0xE3, 0xAF, 0xAC];
const MAX_MOOV: u64 = 256 << 20;

#[derive(Clone, Copy, Debug)]
struct Top {
    ty: [u8; 4],
    start: u64,
    hdr: u64,
    size: u64,
    /// Written with size 0: "to the end of the file".
    to_end: bool,
}

/// The top-level boxes, and whether they account for every byte.
fn tops<R: Read + Seek>(f: &mut R, len: u64) -> anyhow::Result<(Vec<Top>, bool)> {
    let mut out = Vec::new();
    let mut pos = 0u64;
    while pos + 8 <= len {
        f.seek(SeekFrom::Start(pos))?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8])?;
        let mut size = u32::from_be_bytes(h[0..4].try_into()?) as u64;
        let mut hdr = 8;
        let to_end = size == 0;
        if size == 1 {
            if pos + 16 > len {
                break;
            }
            f.read_exact(&mut h[8..16])?;
            size = u64::from_be_bytes(h[8..16].try_into()?);
            hdr = 16;
        } else if to_end {
            size = len - pos;
        }
        if size < hdr || size > len - pos {
            break;
        }
        out.push(Top { ty: h[4..8].try_into()?, start: pos, hdr, size, to_end });
        pos += size;
        ensure!(out.len() <= 100_000, "too many boxes");
    }
    Ok((out, pos == len))
}

fn read_at<R: Read + Seek>(f: &mut R, at: u64, n: u64) -> anyhow::Result<Vec<u8>> {
    ensure!(n <= MAX_MOOV, "metadata too large");
    let mut v = vec![0; n as usize];
    f.seek(SeekFrom::Start(at))?;
    f.read_exact(&mut v)?;
    Ok(v)
}

/// A box inside `moov`, taken apart where its contents matter.
struct Node {
    ty: [u8; 4],
    large: bool,
    /// Version and flags of a full box that holds boxes.
    prefix: Vec<u8>,
    body: Body,
    /// Padding after the last child (QuickTime ends `udta` with zeros).
    tail: Vec<u8>,
}

enum Body {
    Leaf(Vec<u8>),
    Kids(Vec<Node>),
}

impl Node {
    fn len(&self) -> usize {
        let inner = self.prefix.len()
            + self.tail.len()
            + match &self.body {
                Body::Leaf(v) => v.len(),
                Body::Kids(k) => k.iter().map(Node::len).sum(),
            };
        inner + if self.large || inner + 8 > u32::MAX as usize { 16 } else { 8 }
    }

    fn write(&self, out: &mut Vec<u8>) {
        let n = self.len();
        if self.large || n > u32::MAX as usize {
            out.extend_from_slice(&1u32.to_be_bytes());
            out.extend_from_slice(&self.ty);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        } else {
            out.extend_from_slice(&(n as u32).to_be_bytes());
            out.extend_from_slice(&self.ty);
        }
        out.extend_from_slice(&self.prefix);
        match &self.body {
            Body::Leaf(v) => out.extend_from_slice(v),
            Body::Kids(k) => k.iter().for_each(|k| k.write(out)),
        }
        out.extend_from_slice(&self.tail);
    }

    fn bytes(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(self.len());
        self.write(&mut v);
        v
    }

    fn kids(&self) -> &[Node] {
        match &self.body {
            Body::Kids(k) => k,
            Body::Leaf(_) => &[],
        }
    }

    /// The same boxes at the same places: only values differ.
    fn same_shape(&self, o: &Node) -> bool {
        self.ty == o.ty && self.len() == o.len() && self.kids().len() == o.kids().len() && self.kids().iter().zip(o.kids()).all(|(a, b)| a.same_shape(b))
    }
}

/// The boxes of `b`, and what is left after the last.
fn parse_kids(b: &[u8], under_ilst: bool, depth: usize) -> anyhow::Result<(Vec<Node>, Vec<u8>)> {
    ensure!(depth < 10, "boxes nested too deep");
    let mut out = Vec::new();
    let mut i = 0;
    while i + 8 <= b.len() {
        let mut size = u32::from_be_bytes(b[i..i + 4].try_into()?) as u64;
        let ty: [u8; 4] = b[i + 4..i + 8].try_into()?;
        let mut hdr = 8;
        if size == 1 && i + 16 <= b.len() {
            size = u64::from_be_bytes(b[i + 8..i + 16].try_into()?);
            hdr = 16;
        } else if size == 0 {
            if b[i..].iter().all(|&c| c == 0) {
                break;
            }
            size = (b.len() - i) as u64;
        }
        if size < hdr as u64 || size > (b.len() - i) as u64 {
            break;
        }
        out.push(parse_node(ty, hdr == 16, &b[i + hdr..i + size as usize], under_ilst, depth)?);
        i += size as usize;
    }
    let tail = b[i..].to_vec();
    // anything else here would be a box that can't be seen into
    ensure!(tail.iter().all(|&c| c == 0), "corrupt box");
    Ok((out, tail))
}

fn parse_node(ty: [u8; 4], large: bool, body: &[u8], in_ilst: bool, depth: usize) -> anyhow::Result<Node> {
    let mut prefix = Vec::new();
    // (ilst's children are named by number, each holding `data` boxes)
    let container = in_ilst || matches!(&ty, b"moov" | b"trak" | b"mdia" | b"udta" | b"meta" | b"ilst");
    if !container {
        return Ok(Node { ty, large, prefix, body: Body::Leaf(body.to_vec()), tail: Vec::new() });
    }
    let mut inner = body;
    // ISO's `meta` has version and flags before its boxes, QuickTime's none
    if &ty == b"meta" && body.get(4..8) != Some(b"hdlr") && body.len() >= 4 && body[..4] == [0; 4] {
        prefix = body[..4].to_vec();
        inner = &body[4..];
    }
    let (kids, tail) = parse_kids(inner, &ty == b"ilst", depth + 1)?;
    Ok(Node { ty, large, prefix, body: Body::Kids(kids), tail })
}

struct Edit<'a> {
    ch: &'a Change,
    /// Nothing may change length (a video inside a photo).
    fit: bool,
    /// The movie already has a place its readers look at.
    placed: bool,
}

/// `new` in exactly the room of `old`, or blanks.
fn fitted(old: &[u8], new: &str) -> Vec<u8> {
    let mut v = vec![b' '; old.len()];
    if new.len() <= old.len() {
        v[..new.len()].copy_from_slice(new.as_bytes());
    }
    v
}

impl Edit<'_> {
    fn text(&self, old: &[u8], new: &str) -> Vec<u8> {
        if self.fit {
            fitted(old, new)
        } else {
            new.as_bytes().to_vec()
        }
    }

    fn date(&self) -> Option<String> {
        self.ch.when.map(|w| format!("{}{}", wall(w, "%Y-%m-%dT%H:%M:%S"), zone(w.off, "")))
    }

    fn iso(&self) -> Option<String> {
        self.ch.place.map(|(la, lo)| format!("{la:+010.6}{lo:+011.6}/"))
    }

    fn times(&self, v: &mut [u8]) -> anyhow::Result<()> {
        let Some(w) = self.ch.when else { return Ok(()) };
        let t = w.utc.checked_add(EPOCH_1904).filter(|t| *t >= 0).context("videos can't hold a date before 1904")? as u64;
        let wide = v.first() == Some(&1);
        ensure!(v.first().is_some_and(|v| *v <= 1) && v.len() >= if wide { 20 } else { 12 }, "bad movie header");
        if wide {
            v[4..12].copy_from_slice(&t.to_be_bytes());
            v[12..20].copy_from_slice(&t.to_be_bytes());
        } else {
            let t = u32::try_from(t).context("this video can't hold a date after 2040")?.to_be_bytes();
            v[4..8].copy_from_slice(&t);
            v[8..12].copy_from_slice(&t);
        }
        Ok(())
    }

    /// QuickTime's string atom (`©day`, `©xyz`): length, language, text.
    fn udta_text(&self, v: &mut Vec<u8>, new: &str) {
        let n = v.get(0..2).map(|s| u16::from_be_bytes([s[0], s[1]]) as usize);
        match n {
            Some(n) if n + 4 <= v.len() => {
                let lang = [v[2], v[3]];
                let new = self.text(&v[4..4 + n], new);
                let mut out = (new.len() as u16).to_be_bytes().to_vec();
                out.extend_from_slice(&lang);
                out.extend(new);
                if self.fit {
                    out.resize(v.len(), 0);
                }
                *v = out;
            }
            // some writers leave the header out
            _ => *v = self.text(v, new),
        }
    }

    /// 3GPP location: fixed-point coordinates after a name. Kept its size.
    fn loci(&self, v: &mut [u8]) -> anyhow::Result<()> {
        let Some((la, lo)) = self.ch.place else { return Ok(()) };
        ensure!(v.len() >= 6, "short location box");
        let wide = v[6..].starts_with(&[0xFE, 0xFF]) || v[6..].starts_with(&[0xFF, 0xFE]);
        let end = if wide {
            v[8..].chunks_exact(2).position(|c| c == [0, 0]).map(|p| 8 + p * 2 + 2)
        } else {
            v[6..].iter().position(|&c| c == 0).map(|p| 6 + p + 1)
        };
        let end = end.context("bad location box")?;
        ensure!(end + 13 <= v.len(), "bad location box");
        // the old name, spaced out (in plain letters)
        let n = end - 6 - if wide { 2 } else { 1 };
        v[6..6 + n].fill(b' ');
        v[6 + n..end].fill(0);
        let fixed = |d: f64| ((d * 65536.0).round() as i32).to_be_bytes();
        v[end + 1..end + 5].copy_from_slice(&fixed(lo));
        v[end + 5..end + 9].copy_from_slice(&fixed(la));
        v[end + 9..end + 13].fill(0);
        for c in &mut v[end + 13..] {
            if *c != 0 {
                *c = b' ';
            }
        }
        Ok(())
    }

    /// A value stored under a metadata key or an iTunes name.
    fn keyed(&self, name: &str, v: &mut Vec<u8>) -> anyhow::Result<()> {
        let (date, place) = (self.ch.when.is_some(), self.ch.place.is_some());
        let new = if name.ends_with(".creationdate") || name == "\u{a9}day" {
            self.date().map(|d| if v.len() == 4 { d[..4].to_string() } else { d })
        } else if name.ends_with(".location.iso6709") || name == "\u{a9}xyz" {
            self.iso()
        } else if name.ends_with(".location.date") {
            match self.date() {
                Some(d) => Some(d),
                None => place.then(|| " ".repeat(v.len())),
            }
        } else if name.ends_with(".year") {
            self.ch.when.map(|w| wall(w, "%Y"))
        } else if name.contains(".location.") {
            place.then(|| " ".repeat(v.len()))
        } else {
            if (date || place) && v.windows(10).any(|w| w == b"<x:xmpmeta") {
                xmp::blank(v, self.ch)?;
            }
            None
        };
        if let Some(new) = new {
            *v = self.text(v, &new);
        }
        Ok(())
    }

    fn meta(&mut self, kids: &mut [Node], top: bool) -> anyhow::Result<()> {
        let mut names = Vec::new();
        if let Some(Body::Leaf(k)) = kids.iter().find(|n| &n.ty == b"keys").map(|n| &n.body) {
            let mut at = 8;
            while at + 8 <= k.len() {
                let size = u32::from_be_bytes(k[at..at + 4].try_into()?) as usize;
                ensure!(size >= 8 && size <= k.len() - at, "bad metadata keys");
                names.push(String::from_utf8_lossy(&k[at + 8..at + size]).to_lowercase());
                at += size;
            }
        }
        let Some(Body::Kids(list)) = kids.iter_mut().find(|n| &n.ty == b"ilst").map(|n| &mut n.body) else { return Ok(()) };
        for item in list {
            let index = u32::from_be_bytes(item.ty) as usize;
            let name = match index.checked_sub(1).and_then(|i| names.get(i)) {
                Some(n) => n.clone(),
                None => item.ty.iter().map(|&c| c as char).collect(),
            };
            self.placed |= top && name.ends_with(".location.iso6709");
            let Body::Kids(data) = &mut item.body else { continue };
            for d in data.iter_mut().filter(|d| &d.ty == b"data") {
                let Body::Leaf(v) = &mut d.body else { continue };
                ensure!(v.len() >= 8, "short metadata value");
                let mut value = v.split_off(8);
                self.keyed(&name, &mut value)?;
                v.extend(value);
            }
        }
        Ok(())
    }

    /// `parent` is the box `n` is in; `top`: not inside a track.
    fn node(&mut self, n: &mut Node, parent: &[u8; 4], top: bool) -> anyhow::Result<()> {
        let ty = n.ty;
        let top = top && &ty != b"trak";
        match &mut n.body {
            Body::Kids(k) => {
                if &ty == b"meta" {
                    // (only QuickTime's `meta` is where a place is looked for)
                    self.meta(k, top && n.prefix.is_empty())?;
                }
                for c in k.iter_mut().filter(|c| &c.ty != b"ilst") {
                    self.node(c, &ty, top)?;
                }
            }
            Body::Leaf(v) => match &ty {
                b"mvhd" | b"tkhd" | b"mdhd" => self.times(v)?,
                b"uuid" if v.starts_with(&XMP_UUID) => {
                    xmp::blank(&mut v[16..], self.ch)?;
                }
                _ if parent != b"udta" => {}
                b"\xA9day" => {
                    if let Some(d) = self.date() {
                        // some write just the year
                        let d = if v.get(0..2) == Some(&[0, 4]) { d[..4].to_string() } else { d };
                        self.udta_text(v, &d);
                    }
                }
                b"\xA9xyz" => {
                    if let Some(p) = self.iso() {
                        self.udta_text(v, &p);
                        self.placed |= top;
                    }
                }
                b"loci" => self.loci(v)?,
                b"yrrc" => {
                    if let (Some(w), true) = (self.ch.when, v.len() >= 6) {
                        v[4..6].copy_from_slice(&wall(w, "%Y").parse::<u16>()?.to_be_bytes());
                    }
                }
                b"XMP_" => {
                    xmp::blank(v, self.ch)?;
                }
                _ => {}
            },
        }
        Ok(())
    }

    /// Adds `moov/udta/©xyz` for a movie with no place of its own.
    fn add_place(&mut self, moov: &mut Node) {
        let (Some(p), false, false, Body::Kids(k)) = (self.iso(), self.placed, self.fit, &mut moov.body) else { return };
        let mut v = (p.len() as u16).to_be_bytes().to_vec();
        v.extend_from_slice(&[0x15, 0xC7]);
        v.extend_from_slice(p.as_bytes());
        let leaf = |ty: [u8; 4], body| Node { ty, large: false, prefix: Vec::new(), body, tail: Vec::new() };
        let atom = leaf(*b"\xA9xyz", Body::Leaf(v));
        match k.iter_mut().find(|n| &n.ty == b"udta") {
            Some(Node { body: Body::Kids(u), .. }) => u.push(atom),
            _ => k.push(leaf(*b"udta", Body::Kids(vec![atom]))),
        }
    }
}

/// A top-level box (header and body) rebuilt.
fn rebuild(b: &[u8], hdr: usize, edit: &mut Edit) -> anyhow::Result<(Node, Node)> {
    let ty: [u8; 4] = b[4..8].try_into()?;
    let parse = || parse_node(ty, hdr == 16, &b[hdr..], false, 0);
    let (old, mut new) = (parse()?, parse()?);
    edit.node(&mut new, b"    ", true)?;
    if &ty == b"moov" {
        edit.add_place(&mut new);
    }
    Ok((old, new))
}

/// Length of the MP4 at the start of `b` (inside a photo), if it is one.
pub(super) fn embedded_len(b: &[u8]) -> Option<usize> {
    let (t, _) = tops(&mut Cursor::new(b), b.len() as u64).ok()?;
    t.iter().any(|x| &x.ty == b"moov").then(|| t.last().map(|x| (x.start + x.size) as usize))?
}

/// The video inside a photo: rewritten without changing any length.
pub(super) fn scrub_embedded(b: &mut [u8], ch: &Change) -> anyhow::Result<()> {
    let (t, _) = tops(&mut Cursor::new(&*b), b.len() as u64)?;
    for x in t {
        if !matches!(&x.ty, b"moov" | b"meta" | b"udta" | b"uuid") {
            continue;
        }
        let r = x.start as usize..(x.start + x.size) as usize;
        let mut edit = Edit { ch, fit: true, placed: false };
        let (_, new) = rebuild(&b[r.clone()], x.hdr as usize, &mut edit)?;
        let new = new.bytes();
        ensure!(new.len() == r.len(), "embedded video changed size");
        b[r].copy_from_slice(&new);
    }
    Ok(())
}

/// Writes that can be taken back.
struct Journal<'a> {
    f: &'a File,
    len: u64,
    undo: Vec<(u64, Vec<u8>)>,
}

impl Journal<'_> {
    fn write(&mut self, at: u64, bytes: &[u8]) -> anyhow::Result<()> {
        let mut f = self.f;
        let keep = (self.len.saturating_sub(at) as usize).min(bytes.len());
        if keep > 0 {
            let mut old = vec![0; keep];
            f.seek(SeekFrom::Start(at))?;
            f.read_exact(&mut old)?;
            self.undo.push((at, old));
        }
        f.seek(SeekFrom::Start(at))?;
        f.write_all(bytes)?;
        Ok(())
    }

    /// Only the runs that differ.
    fn patch(&mut self, at: u64, old: &[u8], new: &[u8]) -> anyhow::Result<()> {
        let mut i = 0;
        while i < new.len() {
            if old[i] == new[i] {
                i += 1;
                continue;
            }
            let s = i;
            while i < new.len() && old[i] != new[i] {
                i += 1;
            }
            self.write(at + s as u64, &new[s..i])?;
        }
        Ok(())
    }

    fn roll_back(&mut self) -> anyhow::Result<()> {
        let mut f = self.f;
        for (at, old) in self.undo.drain(..).rev() {
            f.seek(SeekFrom::Start(at))?;
            f.write_all(&old)?;
        }
        f.set_len(self.len)?;
        f.sync_all()?;
        Ok(())
    }

    /// Turns a box into `free` space with nothing in it.
    fn free(&mut self, x: &Top) -> anyhow::Result<()> {
        self.write(x.start + 4, b"free")?;
        self.f.sync_all()?;
        let zeros = vec![0; 64 << 10];
        let (mut at, end) = (x.start + x.hdr, x.start + x.size);
        while at < end {
            let n = (end - at).min(zeros.len() as u64);
            self.write(at, &zeros[..n as usize])?;
            at += n;
        }
        self.f.sync_all()?;
        Ok(())
    }
}

/// Changes worked out before anything is written.
struct Plan {
    /// (offset, old, new) of boxes rewritten where they are.
    patches: Vec<(u64, Vec<u8>, Vec<u8>)>,
    /// A `moov` that has to go at the end, and the box it replaces.
    moved: Option<(Vec<u8>, Top)>,
    /// Size for a last box that was written "to the end of the file".
    close: Option<(u64, u32)>,
    /// Boxes to free: leftovers that still hold the old values.
    free: Vec<Top>,
}

/// None: a fragmented file.
fn plan(f: &mut File, len: u64, ch: &Change) -> anyhow::Result<Option<Plan>> {
    let (boxes, whole) = tops(f, len)?;
    if boxes.iter().any(|x| &x.ty == b"moof") {
        return Ok(None);
    }
    let moov = *boxes.iter().find(|x| &x.ty == b"moov").context("no movie header (or the file is cut short)")?;
    let mut p = Plan { patches: Vec::new(), moved: None, close: None, free: Vec::new() };
    for x in &boxes {
        let is_moov = x.start == moov.start;
        match &x.ty {
            // players read the first; a second is left from an edit cut short
            b"moov" if !is_moov => p.free.push(*x),
            b"moov" | b"meta" | b"udta" | b"uuid" => {
                let old = read_at(f, x.start, x.size)?;
                let mut edit = Edit { ch, fit: !is_moov, placed: false };
                let (tree, new) = rebuild(&old, x.hdr as usize, &mut edit)?;
                if is_moov && tree.kids().iter().any(|k| &k.ty == b"mvex") {
                    return Ok(None);
                }
                ensure!(!is_moov || !tree.kids().iter().any(|k| &k.ty == b"cmov"), "compressed movie header");
                let same = tree.same_shape(&new);
                let new = new.bytes();
                if new.len() == old.len() && same {
                    p.patches.push((x.start, old, new));
                } else {
                    ensure!(is_moov, "couldn't keep a box its size");
                    p.moved = Some((new, *x));
                }
            }
            b"free" | b"skip" if x.size <= 16 << 20 => {
                let b = read_at(f, x.start + x.hdr, x.size - x.hdr)?;
                if [&b"mvhd"[..], b"\xA9xyz", b"ISO6709"].iter().any(|m| b.windows(m.len()).any(|w| w == *m)) {
                    p.free.push(*x);
                }
            }
            _ => {}
        }
    }
    if p.moved.is_some() {
        ensure!(whole, "the file has unreadable data at its end");
        if let Some(last) = boxes.last().filter(|x| x.to_end) {
            let size = u32::try_from(last.size).context("a box runs to the end of the file and is too large to close")?;
            p.close = Some((last.start, size));
        }
    }
    Ok(Some(p))
}

fn apply(j: &mut Journal, p: &Plan) -> anyhow::Result<()> {
    for (at, old, new) in &p.patches {
        j.patch(*at, old, new)?;
    }
    if let Some((new, old)) = &p.moved {
        if let Some((at, size)) = p.close {
            j.write(at, &size.to_be_bytes())?;
        }
        j.write(j.len, new)?;
        j.f.sync_all()?;
        j.free(old)?;
    }
    for x in &p.free {
        j.free(x)?;
    }
    j.f.sync_all()?;
    Ok(())
}

/// The length, the box layout and every box but the media data: what a write
/// here can change. (Read, never kept.)
fn meta_hash(f: &File) -> anyhow::Result<u64> {
    use std::hash::Hasher;
    fn take(mut f: &File, at: u64, n: u64, h: &mut impl Hasher) -> anyhow::Result<()> {
        let mut buf = vec![0; 64 << 10];
        f.seek(SeekFrom::Start(at))?;
        let mut left = n;
        while left > 0 {
            let k = left.min(buf.len() as u64) as usize;
            f.read_exact(&mut buf[..k])?;
            h.write(&buf[..k]);
            left -= k as u64;
        }
        Ok(())
    }
    let len = f.metadata()?.len();
    let mut r = f;
    let boxes = tops(&mut r, len)?.0;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    h.write_u64(len);
    let mut end = 0;
    for x in &boxes {
        take(f, x.start, if &x.ty == b"mdat" { x.hdr } else { x.size }, &mut h)?;
        end = x.start + x.size;
    }
    take(f, end, len - end, &mut h)?;
    Ok(h.finish())
}

/// Puts back what `write` replaced: the old bytes where they were, then the
/// old length. `hashes`: `meta_hash` before and after that write; `times`:
/// the modified time to give it, and the one it has now.
pub(super) fn revert(p: &Path, journal: &[(u64, Vec<u8>)], old_len: u64, hashes: (u64, u64), times: (SystemTime, SystemTime)) -> anyhow::Result<()> {
    let f = std::fs::OpenOptions::new().read(true).write(true).open(p).context("open")?;
    ensure!(meta_hash(&f)? == hashes.1, super::back::CHANGED);
    let len = f.metadata()?.len();
    ensure!(len >= old_len, super::back::CHANGED);
    let mut j = Journal { f: &f, len, undo: Vec::new() };
    let mut run = || -> anyhow::Result<()> {
        // newest first: the old `moov` is whole again before the new one goes
        for (at, old) in journal.iter().rev() {
            j.write(*at, old)?;
            j.f.sync_data()?;
        }
        if len > old_len {
            let tail = read_at(&mut j.f, old_len, len - old_len)?;
            j.undo.push((old_len, tail));
            j.f.set_len(old_len)?;
        }
        j.f.sync_all()?;
        ensure!(meta_hash(j.f)? == hashes.0, "the old contents couldn't be rebuilt");
        j.f.set_modified(times.0).context("its modified time wasn't set")?;
        Ok(())
    };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut run)).unwrap_or_else(|_| Err(anyhow::anyhow!("couldn't understand this file")));
    if let Err(e) = res {
        if let Err(u) = j.roll_back() {
            bail!("{e:#}; and leaving the file as it was failed: {u:#}");
        }
        let _ = f.set_modified(times.1);
        return Err(e);
    }
    Ok(())
}

pub(super) fn write(p: &Path, ch: &Change, check: &dyn Fn(&Path) -> anyhow::Result<()>) -> anyhow::Result<(Embed, Option<How>)> {
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(p).context("open")?;
    let md = f.metadata()?;
    let (len, modified) = (md.len(), md.modified()?);
    let Some(plan) = plan(&mut f, len, ch)? else { return Ok((Embed::Unsupported, Some(How::Time))) };
    let was = meta_hash(&f)?;
    let left = std::cell::Cell::new(0);
    let mut j = Journal { f: &f, len, undo: Vec::new() };
    let done = || {
        let (time, place) = read(p);
        if let Some(w) = ch.when {
            ensure!(time.is_some_and(|t| t.0 == w.utc), "date not written");
        }
        if let Some((la, lo)) = ch.place {
            let zero = la.abs() < 1e-6 && lo.abs() < 1e-6; // read as "no place"
            ensure!(zero || place.is_some_and(|g| (g.0 - la).abs() < 1e-5 && (g.1 - lo).abs() < 1e-5), "place not written");
        }
        check(p)?;
        left.set(meta_hash(&f)?);
        Ok(())
    };
    // (a panic in the check must not skip putting the file back)
    let res = apply(&mut j, &plan).and_then(|()| std::panic::catch_unwind(std::panic::AssertUnwindSafe(done)).unwrap_or_else(|_| Err(anyhow::anyhow!("the check failed"))));
    if let Err(e) = res {
        if let Err(u) = j.roll_back() {
            bail!("{e:#}; and putting the file back failed: {u:#}");
        }
        let _ = f.set_modified(modified);
        return Err(e);
    }
    let how = How::Video { journal: std::mem::take(&mut j.undo), len, was, left: left.get() };
    Ok((Embed::Written, Some(how)))
}

/// Apple's local creation date when there is one, else `mvhd` (UTC).
pub(super) fn read(p: &Path) -> (Option<(i64, Option<i32>)>, Option<(f64, f64)>) {
    let place = crate::mp4::facts(p).and_then(|f| f.location).map(|l| (l.0, l.1));
    let time = (|| -> anyhow::Result<Option<(i64, Option<i32>)>> {
        let mut f = File::open(p)?;
        let len = f.metadata()?.len();
        let x = *tops(&mut f, len)?.0.iter().find(|x| &x.ty == b"moov").context("no moov")?;
        let b = read_at(&mut f, x.start, x.size)?;
        let moov = parse_node(*b"moov", x.hdr == 16, &b[x.hdr as usize..], false, 0)?;
        if let Some(meta) = moov.kids().iter().find(|k| &k.ty == b"meta") {
            let leaf = |ty: &[u8; 4]| meta.kids().iter().find(|k| &k.ty == ty);
            let mut index = None;
            if let Some(Body::Leaf(k)) = leaf(b"keys").map(|n| &n.body) {
                let (mut at, mut n) = (8, 1u32);
                while at + 8 <= k.len() {
                    let size = u32::from_be_bytes(k[at..at + 4].try_into()?) as usize;
                    ensure!(size >= 8 && size <= k.len() - at, "bad metadata keys");
                    if k[at + 8..at + size].ends_with(b".creationdate") {
                        index = Some(n);
                    }
                    at += size;
                    n += 1;
                }
            }
            let item = leaf(b"ilst").and_then(|l| l.kids().iter().find(|i| Some(u32::from_be_bytes(i.ty)) == index));
            if let Some(Body::Leaf(v)) = item.and_then(|i| i.kids().iter().find(|d| &d.ty == b"data")).map(|d| &d.body) {
                let s = String::from_utf8_lossy(v.get(8..).unwrap_or_default());
                let s = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
                if let Ok(d) = chrono::DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%z") {
                    return Ok(Some((d.timestamp(), Some(d.offset().local_minus_utc()))));
                }
            }
        }
        let Some(Body::Leaf(m)) = moov.kids().iter().find(|k| &k.ty == b"mvhd").map(|n| &n.body) else { return Ok(None) };
        let t = if m.first() == Some(&1) {
            u64::from_be_bytes(m.get(4..12).context("short mvhd")?.try_into()?)
        } else {
            u32::from_be_bytes(m.get(4..8).context("short mvhd")?.try_into()?) as u64
        };
        Ok((t > 0).then(|| ((t as i64).saturating_sub(EPOCH_1904), None)))
    })();
    (time.ok().flatten(), place)
}

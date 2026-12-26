//! The way back from a write, kept in memory only: just the bytes the write
//! replaced. A file is put back only while it is exactly as the write left it
//! (size, modified time and contents), and ends byte for byte as it was, with
//! its old modified time. On any error it is left as it was found.

use super::{replace, video};
use anyhow::{ensure, Context};
use std::collections::HashMap;
use std::hash::Hasher;
use std::path::Path;
use std::time::SystemTime;

pub(super) const CHANGED: &str = "changed since";

/// How to put one file back.
pub struct Back {
    /// Its modified time before the write.
    was: SystemTime,
    /// Size and modified time as the change left it (`seal`).
    left: Option<(u64, SystemTime)>,
    how: How,
}

pub(super) enum How {
    /// No byte was changed: only the modified time.
    Time,
    /// A photo or a .json, rebuilt from what it says now. `was` / `left`:
    /// the contents' hash before and after.
    Bytes { delta: Vec<Piece>, was: u64, left: u64 },
    /// A video, patched in place. `journal`: (offset, old bytes) in the order
    /// written; `len`: the old length. The hashes leave the media data out.
    Video { journal: Vec<(u64, Vec<u8>)>, len: u64, was: u64, left: u64 },
    /// A .json that didn't exist.
    Created { left: u64 },
}

/// The old bytes, in terms of the new ones.
pub(super) enum Piece {
    Copy { at: usize, len: usize },
    Data(Vec<u8>),
}

pub(super) fn hash(b: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    h.write(b);
    h.finish()
}

impl Back {
    pub(super) fn new(was: SystemTime, how: How) -> Back {
        Back { was, left: None, how }
    }

    /// Call once nothing more will be done to the file (its modified time
    /// set): this is the state `revert` accepts.
    pub fn seal(&mut self, p: &Path) {
        self.left = std::fs::metadata(p).ok().and_then(|m| Some((m.len(), m.modified().ok()?)));
    }

    /// The memory it holds, roughly.
    pub fn size(&self) -> usize {
        64 + match &self.how {
            How::Time | How::Created { .. } => 0,
            How::Bytes { delta, .. } => delta.iter().map(|p| std::mem::size_of::<Piece>() + if let Piece::Data(d) = p { d.len() } else { 0 }).sum(),
            How::Video { journal, .. } => journal.iter().map(|j| 32 + j.1.len()).sum(),
        }
    }
}

/// Modified time of an open or closed file, set.
pub(super) fn set_modified(p: &Path, t: SystemTime) -> std::io::Result<()> {
    std::fs::OpenOptions::new().write(true).open(p)?.set_modified(t)
}

/// Puts the file back as it was before the write `back` came from.
pub fn revert(p: &Path, back: &Back) -> anyhow::Result<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| put_back(p, back))).unwrap_or_else(|_| Err(anyhow::anyhow!("couldn't understand this file")))
}

fn put_back(p: &Path, back: &Back) -> anyhow::Result<()> {
    let (len, at) = back.left.context("it can't be told whether it changed since")?;
    let md = std::fs::metadata(p).context("it is not there (is its drive connected?)")?;
    ensure!(md.len() == len && md.modified()? == at, CHANGED);
    ensure!(!md.permissions().readonly(), "it is read-only");
    match &back.how {
        How::Time => set_modified(p, back.was).context("its modified time wasn't set")?,
        How::Bytes { delta, was, left } => {
            let now = std::fs::read(p).context("read")?;
            ensure!(hash(&now) == *left, CHANGED);
            let old = apply(&now, delta).filter(|old| hash(old) == *was).context("the old contents couldn't be rebuilt")?;
            // (the time goes on the temp file, so both arrive at once)
            replace(p, &old, &|tmp| Ok(set_modified(tmp, back.was)?))?;
        }
        How::Video { journal, len, was, left } => video::revert(p, journal, *len, (*was, *left), (back.was, at))?,
        How::Created { left } => {
            ensure!(hash(&std::fs::read(p).context("read")?) == *left, CHANGED);
            std::fs::remove_file(p).context("delete")?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- the delta

const BLOCK: usize = 512;
const PRIME: u64 = 0x0000_0100_0000_01B3;

fn rolling(b: &[u8]) -> u64 {
    b.iter().fold(0u64, |h, &c| h.wrapping_mul(PRIME).wrapping_add(c as u64))
}

/// How many leading bytes are the same.
fn common(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut k = 0;
    while k + 4096 <= n && a[k..k + 4096] == b[k..k + 4096] {
        k += 4096;
    }
    while k < n && a[k] == b[k] {
        k += 1;
    }
    k
}

/// `old` as runs of `new` and bytes of its own: the blocks of `new` are
/// indexed and looked for at every place of `old`, so what only moved (a
/// video inside a photo) isn't kept twice.
pub(super) fn delta(new: &[u8], old: &[u8]) -> Vec<Piece> {
    let mut index: HashMap<u64, usize> = HashMap::new();
    for (k, b) in new.chunks_exact(BLOCK).enumerate() {
        index.entry(rolling(b)).or_insert(k * BLOCK);
    }
    // the weight of the byte that leaves the window
    let top = (1..BLOCK).fold(1u64, |a, _| a.wrapping_mul(PRIME));
    let mut out = Vec::new();
    // (`from`: where the bytes not yet covered start)
    let (mut i, mut from) = (0, 0);
    let mut h = old.get(..BLOCK).map_or(0, rolling);
    while i + BLOCK <= old.len() {
        match index.get(&h).copied().filter(|&at| new[at..at + BLOCK] == old[i..i + BLOCK]) {
            Some(at) => {
                let mut before = 0;
                while before < at && before < i - from && new[at - before - 1] == old[i - before - 1] {
                    before += 1;
                }
                let len = BLOCK + common(&new[at + BLOCK..], &old[i + BLOCK..]);
                if i - before > from {
                    out.push(Piece::Data(old[from..i - before].to_vec()));
                }
                out.push(Piece::Copy { at: at - before, len: len + before });
                i += len;
                from = i;
                h = old.get(i..i + BLOCK).map_or(0, rolling);
            }
            None => {
                if let Some(&next) = old.get(i + BLOCK) {
                    h = h.wrapping_sub((old[i] as u64).wrapping_mul(top)).wrapping_mul(PRIME).wrapping_add(next as u64);
                }
                i += 1;
            }
        }
    }
    if from < old.len() {
        out.push(Piece::Data(old[from..].to_vec()));
    }
    out
}

pub(super) fn apply(new: &[u8], delta: &[Piece]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for p in delta {
        match p {
            Piece::Copy { at, len } => out.extend_from_slice(new.get(*at..at.checked_add(*len)?)?),
            Piece::Data(d) => out.extend_from_slice(d),
        }
    }
    Some(out)
}

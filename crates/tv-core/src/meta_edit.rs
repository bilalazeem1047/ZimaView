//! Writes a new date and / or place into the owner's original photos and
//! videos, and into Takeout .json files. After a write the old value is not
//! left behind; nothing is re-encoded. On any error the file is as it was.
//!
//! The type comes from the first bytes, never the name. Images are rebuilt
//! in `<name>.tvtmp`, checked and renamed over the original; videos are
//! patched in place (see [`video`]).

mod back;
mod heif;
mod jpeg;
mod json;
mod png;
mod tiff;
mod video;
mod xmp;

#[cfg(test)]
mod tests;

pub use back::{revert, Back};
pub use json::{create_sidecar, create_sidecar_back, write_sidecar, write_sidecar_back};

use anyhow::{bail, ensure, Context};
use back::How;
use std::io::{Read, Write};
use std::path::Path;

/// Wall clock = utc + off (seconds).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct When {
    pub utc: i64,
    pub off: i32,
}

/// What to set; `None` leaves that alone. `place` is (lat, lon).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Change {
    pub when: Option<When>,
    pub place: Option<(f64, f64)>,
}

/// `Unsupported`: the format has nowhere to put it (the file wasn't touched).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Embed {
    Written,
    Unsupported,
}

/// Larger images than this are refused rather than read into memory.
const MAX_IMAGE: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Jpeg,
    Png,
    Webp,
    Heif,
    Video,
    Other,
}

fn kind(p: &Path) -> anyhow::Result<Kind> {
    let mut h = Vec::new();
    std::fs::File::open(p)?.take(64).read_to_end(&mut h)?;
    let at = |r: std::ops::Range<usize>| h.get(r).unwrap_or_default();
    Ok(if at(0..3) == [0xFF, 0xD8, 0xFF] {
        Kind::Jpeg
    } else if at(0..8) == b"\x89PNG\r\n\x1a\n" {
        Kind::Png
    } else if at(0..4) == b"RIFF" && at(8..12) == b"WEBP" {
        Kind::Webp
    } else if at(4..8) == b"ftyp" {
        // the major brand, then the compatible ones (past the version)
        let size = at(0..4).iter().fold(0usize, |a, &c| (a << 8) | c as usize).min(h.len());
        let brands = at(8..12).chunks_exact(4).chain(at(16..size.max(16)).chunks_exact(4));
        let still = |b: &[u8]| matches!(b, b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"avif" | b"avis" | b"miaf");
        if at(8..12) == b"crx " {
            Kind::Other // Canon CR3
        } else if brands.into_iter().any(still) {
            Kind::Heif
        } else {
            Kind::Video
        }
    } else if matches!(at(4..8), b"moov" | b"mdat" | b"wide" | b"free" | b"skip" | b"pnot") {
        Kind::Video // QuickTime from before `ftyp`
    } else {
        Kind::Other
    })
}

fn validate(ch: &Change) -> anyhow::Result<()> {
    if let Some(w) = ch.when {
        ensure!(w.off.unsigned_abs() <= 18 * 3600 && w.off % 60 == 0, "bad UTC offset {}", w.off);
        let y = w.utc.checked_add(w.off as i64).and_then(|t| chrono::DateTime::from_timestamp(t, 0)).map(|d| chrono::Datelike::year(&d));
        ensure!(y.is_some_and(|y| (1..=9999).contains(&y)), "date out of range");
    }
    if let Some((la, lo)) = ch.place {
        ensure!((-90.0..=90.0).contains(&la) && (-180.0..=180.0).contains(&lo), "bad coordinates {la}, {lo}");
    }
    Ok(())
}

/// The wall clock of `w`, formatted.
fn wall(w: When, fmt: &str) -> String {
    chrono::DateTime::from_timestamp(w.utc + w.off as i64, 0).map(|d| d.format(fmt).to_string()).unwrap_or_default()
}

/// "+05:00" (`sep` = ":") or "+0500".
fn zone(off: i32, sep: &str) -> String {
    let m = off.unsigned_abs() / 60;
    format!("{}{:02}{sep}{:02}", if off < 0 { '-' } else { '+' }, m / 60, m % 60)
}

/// Sets the date / place in `p`. `check` gets the finished file (the temp
/// copy of an image, a video itself); an error from it undoes everything.
pub fn write_file(p: &Path, ch: &Change, check: &dyn Fn(&Path) -> anyhow::Result<()>) -> anyhow::Result<Embed> {
    write_file_back(p, ch, check).map(|r| r.0)
}

/// `write_file`, with the way back (see [`revert`]; `Back::seal` it once the
/// modified time is set). None: this write can't be taken back.
pub fn write_file_back(p: &Path, ch: &Change, check: &dyn Fn(&Path) -> anyhow::Result<()>) -> anyhow::Result<(Embed, Option<Back>)> {
    validate(ch)?;
    let was = std::fs::metadata(p).and_then(|m| m.modified()).context("read")?;
    // a bug met on a strange file must be an error, not a dead worker
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| write_any(p, ch, check))).unwrap_or_else(|_| Err(anyhow::anyhow!("couldn't understand this file")));
    done.map(|(embed, how)| (embed, how.map(|how| Back::new(was, how))))
}

fn write_any(p: &Path, ch: &Change, check: &dyn Fn(&Path) -> anyhow::Result<()>) -> anyhow::Result<(Embed, Option<How>)> {
    let kind = kind(p).context("read")?;
    if kind == Kind::Other {
        return Ok((Embed::Unsupported, Some(How::Time)));
    }
    if ch.when.is_none() && ch.place.is_none() {
        return Ok((Embed::Written, Some(How::Time)));
    }
    if kind == Kind::Video {
        return video::write(p, ch, check);
    }
    ensure!(std::fs::metadata(p)?.len() <= MAX_IMAGE, "file too large");
    ensure!(!std::fs::metadata(p)?.permissions().readonly(), "file is read-only");
    let old = std::fs::read(p).context("read")?;
    let new = match kind {
        Kind::Jpeg => Some(jpeg::rewrite(&old, ch)?),
        Kind::Png => Some(png::png(&old, ch)?),
        Kind::Webp => Some(png::webp(&old, ch)?),
        Kind::Heif => heif::rewrite(&old, ch)?,
        Kind::Video | Kind::Other => bail!("not an image"),
    };
    let Some(new) = new else { return Ok((Embed::Unsupported, Some(How::Time))) };
    if new == old {
        return Ok((Embed::Written, Some(How::Time)));
    }
    verify(kind, &new, ch).context("rewrite failed its check")?;
    // (worked out, and tried, before anything is written)
    let delta = back::delta(&new, &old);
    let how = (back::apply(&new, &delta).as_deref() == Some(&old[..])).then(|| How::Bytes { delta, was: back::hash(&old), left: back::hash(&new) });
    replace(p, &new, check)?;
    Ok((Embed::Written, how))
}

/// Temp file, synced and read back, then renamed over `p`.
fn replace(p: &Path, bytes: &[u8], check: &dyn Fn(&Path) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let tmp = p.with_file_name(format!("{}.tvtmp", p.file_name().context("no file name")?.to_string_lossy()));
    let res = (|| -> anyhow::Result<()> {
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        ensure!(std::fs::read(&tmp)? == bytes, "temp file read back differs");
        check(&tmp)?;
        std::fs::rename(&tmp, p)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// The first EXIF block of an image.
fn exif_block(kind: Kind, b: &[u8]) -> Option<&[u8]> {
    match kind {
        Kind::Jpeg => jpeg::exif(b),
        Kind::Png => png::png_exif(b),
        Kind::Webp => png::webp_exif(b),
        Kind::Heif => heif::exif(b),
        _ => None,
    }
}

/// The new EXIF says what was asked.
fn verify(kind: Kind, new: &[u8], ch: &Change) -> anyhow::Result<()> {
    let t = exif_block(kind, new).context("no EXIF after writing")?;
    let (time, gps) = tiff::read(t);
    if let Some(w) = ch.when {
        ensure!(time == Some((w.utc + w.off as i64, Some(w.off))), "date not written");
    }
    if let Some((la, lo)) = ch.place {
        ensure!(gps.is_some_and(|g| (g.0 - la).abs() < 1e-6 && (g.1 - lo).abs() < 1e-6), "place not written");
    }
    Ok(())
}

/// What the file now says: ((UTC seconds, offset), (lat, lon)). A time with
/// no offset written is the camera's wall clock (a video's: true UTC).
pub fn read_back(p: &Path) -> (Option<(i64, Option<i32>)>, Option<(f64, f64)>) {
    std::panic::catch_unwind(|| {
        let Ok(kind) = kind(p) else { return (None, None) };
        if kind == Kind::Video {
            return video::read(p);
        }
        if kind == Kind::Other || !std::fs::metadata(p).is_ok_and(|m| m.len() <= MAX_IMAGE) {
            return (None, None);
        }
        let Ok(b) = std::fs::read(p) else { return (None, None) };
        let Some(t) = exif_block(kind, &b) else { return (None, None) };
        let (time, gps) = tiff::read(t);
        (time.map(|(local, off)| (local - off.unwrap_or(0) as i64, off)), gps)
    })
    .unwrap_or((None, None))
}

//! Takeout .json files: the date and place fields only, in the order and
//! shape Google writes them; everything else stays.

use super::back::{self, How, Piece};
use super::{validate, Back, Change, When};
use anyhow::{ensure, Context};
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

fn set(o: &mut Map<String, Value>, ch: &Change) {
    if let Some(w) = ch.when {
        let utc = When { utc: w.utc, off: 0 };
        let time = o.entry("photoTakenTime").or_insert_with(|| json!({}));
        if !time.is_object() {
            *time = json!({});
        }
        time["timestamp"] = json!(w.utc.to_string());
        time["formatted"] = json!(super::wall(utc, "%b %-d, %Y, %-I:%M:%S %p UTC"));
    }
    if let Some((la, lo)) = ch.place {
        for key in ["geoData", "geoDataExif"] {
            o.insert(key.into(), json!({"latitude": la, "longitude": lo, "altitude": 0.0, "latitudeSpan": 0.0, "longitudeSpan": 0.0}));
        }
    }
}

/// What `sidecar::parse` will make of it.
fn check(bytes: &[u8], ch: &Change) -> anyhow::Result<()> {
    let s = crate::sidecar::parse(bytes)?;
    if let Some(w) = ch.when {
        // (0 is Takeout's "unknown")
        ensure!(w.utc == 0 || s.taken == Some(w.utc), "date not written");
    }
    if let Some((la, lo)) = ch.place {
        ensure!((la == 0.0 && lo == 0.0) || s.lat.zip(s.lon).is_some_and(|g| (g.0 - la).abs() < 1e-9 && (g.1 - lo).abs() < 1e-9), "place not written");
    }
    Ok(())
}

pub fn write_sidecar(json: &Path, ch: &Change) -> anyhow::Result<()> {
    write_sidecar_back(json, ch).map(drop)
}

/// `write_sidecar`, with the way back.
pub fn write_sidecar_back(json: &Path, ch: &Change) -> anyhow::Result<Back> {
    validate(ch)?;
    let was = std::fs::metadata(json).and_then(|m| m.modified()).context("read")?;
    let old = std::fs::read(json).context("read")?;
    let mut v: Value = serde_json::from_slice(&old).context("not a .json file")?;
    let o = v.as_object_mut().context("not a Takeout .json")?;
    set(o, ch);
    let mut new = serde_json::to_string_pretty(&v)?;
    if old.windows(2).any(|w| w == b"\r\n") {
        new = new.replace('\n', "\r\n");
    }
    if old.ends_with(b"\n") {
        new.push_str(if old.ends_with(b"\r\n") { "\r\n" } else { "\n" });
    }
    check(new.as_bytes(), ch)?;
    let left = back::hash(new.as_bytes());
    super::replace(json, new.as_bytes(), &|_| Ok(()))?;
    Ok(Back::new(was, How::Bytes { was: back::hash(&old), delta: vec![Piece::Data(old)], left }))
}

/// A new `<name>.supplemental-metadata.json` beside `media`; never over a
/// file that is there.
pub fn create_sidecar(media: &Path, ch: &Change) -> anyhow::Result<PathBuf> {
    create_sidecar_back(media, ch).map(|r| r.0)
}

/// `create_sidecar`, with the way back (deleting it).
pub fn create_sidecar_back(media: &Path, ch: &Change) -> anyhow::Result<(PathBuf, Back)> {
    validate(ch)?;
    let name = media.file_name().and_then(|n| n.to_str()).context("unreadable file name")?;
    let path = media.with_file_name(format!("{name}.supplemental-metadata.json"));
    let mut o = Map::new();
    o.insert("title".into(), json!(name));
    // the matcher lends this one to no other file
    o.insert("createdBy".into(), json!("ZimaView"));
    set(&mut o, ch);
    let bytes = serde_json::to_vec_pretty(&Value::Object(o))?;
    check(&bytes, ch)?;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).with_context(|| format!("create {}", path.display()))?;
    if let Err(e) = f.write_all(&bytes).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = std::fs::remove_file(&path);
        return Err(e.into());
    }
    // (deleted on the way back: no old time to give it)
    let back = Back::new(std::time::SystemTime::UNIX_EPOCH, How::Created { left: back::hash(&bytes) });
    Ok((path, back))
}

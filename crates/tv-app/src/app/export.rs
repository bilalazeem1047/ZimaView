//! Items leaving the app (dragged out, copied) leave as they look: an
//! edited one goes as a copy with its edit baked in, made in the data
//! folder's `exports` and kept for next time. The original is never touched.

use super::edit::Edit;
use super::*;

/// What leaves the app for `p` with edit `e`: `p` itself when unedited,
/// else its edited copy (made now if it isn't yet). `over`: a snap's text and
/// stickers are drawn into it too. Runs on any thread.
pub(super) fn exported(data: &Path, p: &Path, e: &Edit, over: bool) -> Result<PathBuf, String> {
    let over = over && tv_core::snapchat::overlay_of(p).is_some_and(|o| o.exists());
    if e.is_none() && !over {
        return Ok(p.to_path_buf());
    }
    let meta = std::fs::metadata(p).map_err(|_| "Drive not detected".to_string())?;
    let at = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    // one folder per file version and edit; inside, the file's own name
    let mut h = 0xcbf29ce484222325u64;
    let mut s = format!("{}|{at}|{}|{:?}", p.to_string_lossy().to_lowercase(), meta.len(), e);
    if over {
        s += "|overlay";
    }
    for b in s.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    let dir = data.join("exports").join(format!("{h:016x}"));
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "edited".into());
    let out = dir.join(format!("{stem}.{}", super::dup::edited_ext(p, e)));
    if out.exists() {
        return Ok(out);
    }
    let over = if over { tv_thumbs::overlay::load(p).map_err(|e| e.to_string())? } else { None };
    if e.is_none() && over.is_none() {
        return Ok(p.to_path_buf()); // nothing in it to draw
    }
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // written beside, then named: a half-written copy never goes out
    let part = dir.join(format!("part{}.{}", part_no(), super::dup::edited_ext(p, e)));
    super::dup::write_edited(p, e, None, over.as_ref(), &part)?;
    named(&part, &out)?;
    Ok(out)
}

/// A copy being written has a name of its own: the same one may be being
/// made twice at once (Alt pressed and let go during a drag).
fn part_no() -> u32 {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Give the finished copy its name (one made meanwhile is as good).
fn named(part: &Path, out: &Path) -> Result<(), String> {
    match std::fs::rename(part, out) {
        Err(_) if out.exists() => {
            let _ = std::fs::remove_file(part);
            Ok(())
        }
        r => r.map_err(|e| e.to_string()),
    }
}

/// What a drag out of the app hands over for `p` (as it looks, from
/// [`exported`]): a copy without the details the file holds about where,
/// when and on what it was taken, or the people in it (`crate::strip`),
/// ready to share. Made in the data folder's `shared`, under the file's own
/// name, with this moment as its file time.
pub(super) fn shared(data: &Path, p: &Path) -> Result<PathBuf, String> {
    let meta = std::fs::metadata(p).map_err(|_| "Drive not detected".to_string())?;
    let at = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    let mut h = 0xcbf29ce484222325u64;
    for b in format!("{}|{at}|{}|strip1", p.to_string_lossy().to_lowercase(), meta.len()).bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    let dir = data.join("shared").join(format!("{h:016x}"));
    let name = p.file_name().ok_or("no file name")?;
    let out = dir.join(name);
    if out.exists() {
        return Ok(out);
    }
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let part = dir.join(format!("part{}.{}", part_no(), p.extension().unwrap_or_default().to_string_lossy()));
    tv_core::strip::copy_stripped(p, &part).map_err(|e| e.to_string())?;
    named(&part, &out)?;
    Ok(out)
}

/// Copies shared more than a day ago: the place they were dropped has them.
fn tidy_shared(data: &Path) {
    let Ok(it) = std::fs::read_dir(data.join("shared")) else { return };
    for e in it.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|a| a.as_secs() > 24 * 3600);
        if old {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// What a drag takes along of an item: (file, its edit, with a snap's text
/// and stickers in it). With `alt` a snap goes without them, and a Live
/// Photo's video goes instead of its still.
pub(super) fn dragged(p: &Path, motion: Option<&PathBuf>, e: Edit, alt: bool) -> (PathBuf, Edit, bool) {
    match motion.filter(|_| alt) {
        Some(m) => (m.clone(), e, false),
        None => (p.to_path_buf(), e, !alt),
    }
}

/// The files to hand out for `items` (see [`dragged`]), made in the background:
/// (files, how many went without their edits, how many with their details
/// still in). Each that couldn't be made goes as it is.
pub(super) fn exports(data: PathBuf, items: Vec<(PathBuf, Edit, bool)>, ctx: egui::Context) -> Receiver<(Vec<PathBuf>, usize, usize)> {
    let (tx, rx) = channel();
    let working = Working::new(&ctx);
    std::thread::spawn(move || {
        let _working = working;
        tidy_shared(&data);
        let (mut no_edit, mut no_strip) = (0, 0);
        let out = items
            .into_iter()
            .map(|(p, e, over)| {
                let p = match exported(&data, &p, &e, over) {
                    Ok(o) => o,
                    Err(_) => {
                        no_edit += 1;
                        p
                    }
                };
                match shared(&data, &p) {
                    Ok(o) => o,
                    Err(_) => {
                        no_strip += 1;
                        p
                    }
                }
            })
            .collect();
        let _ = tx.send((out, no_edit, no_strip));
        ctx.request_repaint();
    });
    rx
}

/// The picture under the pointer while `p` is dragged out: as it looks
/// (its edit's turn, mirror and crop), `long` pixels on its long side.
pub(super) fn ghost_of(p: &Path, e: &Edit, long: u32) -> Option<image::RgbaImage> {
    let img = tv_thumbs::generate_thumbnail(p).ok()?;
    let img = if e.shapes() { super::dup::bake(&img, e) } else { img };
    Some(crate::share::ghost(&img, long))
}

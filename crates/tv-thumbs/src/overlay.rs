//! The text and stickers of a Snapchat snap: a transparent picture beside
//! it (`tv_core::snapchat::overlay_of`), drawn over the photo or video.

use image::{Rgba, RgbaImage};
use std::path::Path;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

/// The snap's overlay, colours multiplied by alpha. None: it has none, or
/// one nothing reads. An error is a file that is there but can't be opened.
pub fn load(snap: &Path) -> std::io::Result<Option<RgbaImage>> {
    let Some(p) = tv_core::snapchat::overlay_of(snap) else { return Ok(None) };
    match std::fs::read(p) {
        Ok(b) => Ok(decode(&b)),
        // (not an unplugged drive: the snap itself is still there)
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && snap.exists() => Ok(None),
        Err(e) => Err(e),
    }
}

fn picture(b: &[u8]) -> Option<image::DynamicImage> {
    use image::ImageDecoder;
    let mut d = image::ImageReader::new(std::io::Cursor::new(b)).with_guessed_format().ok()?.into_decoder().ok()?;
    let turn = d.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(d).ok()?;
    img.apply_orientation(turn);
    Some(img)
}

fn decode(b: &[u8]) -> Option<RgbaImage> {
    if b.get(4..8) != Some(b"SCOF".as_slice()) {
        return picture(b).map(|i| multiplied(i.into_rgba8()));
    }
    // Snapchat's own container: PNG layers, one after the other. Those
    // that would hide the snap (the picture itself, a mask) aren't drawn.
    let at: Vec<usize> = b.windows(PNG.len()).enumerate().filter(|(_, w)| *w == PNG).map(|(i, _)| i).collect();
    let mut layers = at.iter().filter_map(|&i| picture(&b[i..])).filter(|i| i.color().has_alpha()).map(|i| i.into_rgba8());
    // (text and stickers leave at least a tenth of the picture clear)
    let clear = |i: &RgbaImage| i.pixels().filter(|p| p.0[3] < 128).count() * 10 >= i.pixels().len();
    let mut all: Vec<RgbaImage> = layers.by_ref().filter(clear).map(multiplied).collect();
    all.sort_by_key(|i| std::cmp::Reverse(i.width()));
    let mut it = all.into_iter();
    let mut out = it.next()?;
    it.for_each(|l| blend(&mut out, &l));
    Some(out)
}

fn multiplied(mut i: RgbaImage) -> RgbaImage {
    for Rgba([r, g, b, a]) in i.pixels_mut() {
        for c in [r, g, b] {
            *c = ((*c as u32 * *a as u32 + 127) / 255) as u8;
        }
    }
    i
}

/// Where an overlay sits on a picture, in parts of it: (x, y, w, h). All of
/// it when the shapes agree, else as wide as it and centred (it was made for
/// the whole phone screen), what sticks out being cut off.
pub fn place((w, h): (u32, u32), (ow, oh): (u32, u32)) -> [f32; 4] {
    let r = (oh as f32 / ow.max(1) as f32) / (h as f32 / w.max(1) as f32).max(1e-6);
    if (r - 1.0).abs() <= 0.03 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    [0.0, (1.0 - r) / 2.0, 1.0, r]
}

/// Draw `over` (as `load` gives it) on `img`.
pub fn blend(img: &mut RgbaImage, over: &RgbaImage) {
    let (w, h) = img.dimensions();
    let [_, y, _, ph] = place((w, h), over.dimensions());
    let oh = ((ph * h as f32).round() as u32).max(1);
    let top = (y * h as f32).round() as i64;
    let sized;
    let over = if over.dimensions() == (w, oh) {
        over
    } else {
        sized = image::imageops::resize(over, w, oh, image::imageops::FilterType::Triangle);
        &sized
    };
    for (x, oy, p) in over.enumerate_pixels() {
        let ty = oy as i64 + top;
        if p.0[3] == 0 || ty < 0 || ty >= h as i64 {
            continue;
        }
        let q = img.get_pixel_mut(x, ty as u32);
        let k = 255 - p.0[3] as u32;
        for c in 0..4 {
            q.0[c] = (p.0[c] as u32 + (q.0[c] as u32 * k + 127) / 255).min(255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blends_where_it_belongs() {
        let base = || RgbaImage::from_pixel(90, 160, Rgba([200, 0, 0, 255]));
        let mut over = RgbaImage::new(180, 320);
        for (_, y, p) in over.enumerate_pixels_mut() {
            if y < 160 {
                *p = Rgba([0, 0, 128, 128]);
            }
        }
        let mut i = base();
        blend(&mut i, &over);
        assert_eq!(i.get_pixel(40, 20).0, [100, 0, 128, 255]);
        assert_eq!(i.get_pixel(40, 140).0, [200, 0, 0, 255]);
        // a 3:4 picture: the top and bottom of the overlay are cut
        let mut i = RgbaImage::from_pixel(90, 120, Rgba([200, 0, 0, 255]));
        blend(&mut i, &over);
        assert_eq!((i.get_pixel(5, 55).0[2], i.get_pixel(5, 65).0[2]), (128, 0));
    }
}

//! Thumbnail generation from the original file (slow path: HDD read + decode).

use image::metadata::Orientation;
use image::{DynamicImage, RgbaImage};
use std::path::Path;

/// Short side of stored thumbnails, in pixels.
pub const SHORT_SIDE: u32 = 256;
/// Short side of the small ones, for the most zoomed-out grid levels.
pub const SMALL_SIDE: u32 = 128;
/// Long side cap (panoramas).
pub const LONG_CAP: u32 = 1024;

pub enum GenError {
    /// File missing or drive unplugged. Not cached: retried next time.
    Io(String),
    /// Decoder could not handle the file. Cached until the file or app version changes.
    Decode(String),
}

impl GenError {
    pub fn message(&self) -> &str {
        match self {
            GenError::Io(m) | GenError::Decode(m) => m,
        }
    }
}

/// Optional extra generator (e.g. a video frame grabber from tv-video).
/// Called before the built-in fallbacks for files it claims.
pub type Provider = dyn Fn(&Path, u32) -> Option<RgbaImage> + Send + Sync;

fn ext_of(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

pub fn is_video(p: &Path) -> bool {
    matches!(
        ext_of(p).as_str(),
        "mp4" | "mov" | "m4v" | "3gp" | "avi" | "mkv" | "webm" | "mts" | "m2ts" | "wmv" | "mpg" | "mpeg"
    )
}

/// Target dimensions: short side = SHORT_SIDE (never upscaled), long side capped.
pub fn target_dims(w: u32, h: u32) -> (u32, u32) {
    let short = w.min(h).max(1);
    let long = w.max(h).max(1);
    let mut s = (SHORT_SIDE as f64 / short as f64).min(1.0);
    if long as f64 * s > LONG_CAP as f64 {
        s = LONG_CAP as f64 / long as f64;
    }
    (((w as f64 * s).round() as u32).max(1), ((h as f64 * s).round() as u32).max(1))
}

fn finish(mut img: DynamicImage, orient: Orientation) -> RgbaImage {
    let (tw, th) = target_dims(img.width(), img.height());
    if (tw, th) != (img.width(), img.height()) {
        img = img.resize_exact(tw, th, image::imageops::FilterType::Triangle);
    }
    img.apply_orientation(orient);
    img.into_rgba8()
}

fn io_err(e: std::io::Error) -> GenError {
    GenError::Io(e.to_string())
}

/// JPEG via DCT-domain downscaling: decodes at 1/2..1/8 size directly,
/// which is several times faster than a full decode for camera photos.
fn jpeg(bytes: &[u8]) -> Result<RgbaImage, GenError> {
    use jpeg_decoder::{Decoder, PixelFormat};
    let mut d = Decoder::new(bytes);
    d.read_info().map_err(|e| GenError::Decode(e.to_string()))?;
    let info = d.info().ok_or_else(|| GenError::Decode("no frame".into()))?;
    let (tw, th) = target_dims(info.width as u32, info.height as u32);
    d.scale(tw.min(u16::MAX as u32) as u16, th.min(u16::MAX as u32) as u16)
        .map_err(|e| GenError::Decode(e.to_string()))?;
    let px = d.decode().map_err(|e| GenError::Decode(e.to_string()))?;
    let info = d.info().ok_or_else(|| GenError::Decode("no frame".into()))?;
    let (w, h) = (info.width as u32, info.height as u32);
    let img = match info.pixel_format {
        PixelFormat::RGB24 => image::RgbImage::from_raw(w, h, px).map(DynamicImage::ImageRgb8),
        PixelFormat::L8 => image::GrayImage::from_raw(w, h, px).map(DynamicImage::ImageLuma8),
        PixelFormat::L16 => {
            let v: Vec<u16> = px.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
            image::ImageBuffer::<image::Luma<u16>, _>::from_raw(w, h, v).map(DynamicImage::ImageLuma16)
        }
        PixelFormat::CMYK32 => {
            let rgb: Vec<u8> = px
                .chunks_exact(4)
                .flat_map(|c| {
                    let k = c[3] as u32;
                    [(c[0] as u32 * k / 255) as u8, (c[1] as u32 * k / 255) as u8, (c[2] as u32 * k / 255) as u8]
                })
                .collect();
            image::RgbImage::from_raw(w, h, rgb).map(DynamicImage::ImageRgb8)
        }
    }
    .ok_or_else(|| GenError::Decode("bad buffer".into()))?;
    let orient = d.exif_data().and_then(Orientation::from_exif_chunk).unwrap_or(Orientation::NoTransforms);
    Ok(finish(img, orient))
}

fn generic(bytes: &[u8]) -> Result<RgbaImage, GenError> {
    use image::ImageDecoder;
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| GenError::Decode(e.to_string()))?;
    let mut dec = reader.into_decoder().map_err(|e| GenError::Decode(e.to_string()))?;
    let orient = dec.orientation().unwrap_or(Orientation::NoTransforms);
    let img = DynamicImage::from_decoder(dec).map_err(|e| GenError::Decode(e.to_string()))?;
    Ok(finish(img, orient))
}

/// Shrink a fallback-provided image (shell, provider) to the stored size.
fn fit(img: RgbaImage) -> RgbaImage {
    finish(DynamicImage::ImageRgba8(img), Orientation::NoTransforms)
}

pub fn generate(path: &Path, provider: Option<&Provider>) -> Result<RgbaImage, GenError> {
    let mut img = plain(path, provider)?;
    if let Some(over) = crate::overlay::load(path).map_err(io_err)? {
        crate::overlay::blend(&mut img, &over);
    }
    Ok(img)
}

/// Without a snap's text and stickers.
fn plain(path: &Path, provider: Option<&Provider>) -> Result<RgbaImage, GenError> {
    let ext = ext_of(path);
    // videos: the provider first (their first frame); stills: the provider
    // is the last resort, for what nothing else reads (see `last_resort`)
    if is_video(path) {
        if let Some(p) = provider {
            if let Some(img) = p(path, SHORT_SIDE) {
                return Ok(fit(img));
            }
        }
    }
    let last_resort = |e: GenError| -> Result<RgbaImage, GenError> {
        if is_video(path) {
            return Err(e);
        }
        provider.and_then(|p| p(path, SHORT_SIDE)).map(fit).ok_or(e)
    };
    let native = matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "jfif" | "png" | "gif" | "webp" | "bmp" | "tif" | "tiff"
    );
    if native {
        let bytes = std::fs::read(path).map_err(io_err)?;
        let r = if matches!(ext.as_str(), "jpg" | "jpeg" | "jfif") {
            jpeg(&bytes).or_else(|_| generic(&bytes))
        } else {
            generic(&bytes)
        };
        match r {
            Ok(img) => return Ok(img),
            // Mislabeled files (a HEIC saved as .jpg happens in Takeout): let the shell try.
            Err(e) => return crate::shell::thumbnail(path, SHORT_SIDE).map(fit).ok_or(e).or_else(last_resort),
        }
    }
    if !path.exists() {
        return Err(GenError::Io(format!("not found: {}", path.display())));
    }
    // HEIC/HEIF/AVIF and video: Windows shell thumbnail providers (the codecs
    // Microsoft Photos uses). Read-only; Explorer's own cache lives on C:.
    crate::shell::thumbnail(path, SHORT_SIDE)
        .map(fit)
        .ok_or_else(|| GenError::Decode(format!("no decoder for .{ext}")))
        .or_else(last_resort)
}

/// The small version of a stored thumbnail: short side SMALL_SIDE, never
/// upscaled. A box filter: fast, and enough from twice the size.
pub fn shrink(img: &RgbaImage) -> RgbaImage {
    let (w, h) = img.dimensions();
    let s = SMALL_SIDE as f64 / w.min(h).max(1) as f64;
    if s >= 1.0 {
        return img.clone();
    }
    image::imageops::thumbnail(img, ((w as f64 * s).round() as u32).max(1), ((h as f64 * s).round() as u32).max(1))
}

pub fn encode_jpeg(img: &RgbaImage, quality: u8) -> anyhow::Result<Vec<u8>> {
    let rgb = DynamicImage::ImageRgba8(img.clone()).into_rgb8();
    let mut out = Vec::with_capacity(24 * 1024);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode_image(&rgb)?;
    Ok(out)
}

pub fn decode_jpeg(bytes: &[u8]) -> anyhow::Result<RgbaImage> {
    Ok(image::load_from_memory_with_format(bytes, image::ImageFormat::Jpeg)?.into_rgba8())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dims() {
        assert_eq!(target_dims(4032, 3024), (341, 256));
        assert_eq!(target_dims(3024, 4032), (256, 341));
        assert_eq!(target_dims(100, 80), (100, 80));
        assert_eq!(target_dims(12000, 2000), (1024, 171));
    }

    #[test]
    fn jpeg_roundtrip_and_orientation() {
        let mut src = RgbaImage::new(800, 600);
        for (x, _, p) in src.enumerate_pixels_mut() {
            *p = image::Rgba([(x % 256) as u8, 10, 200, 255]);
        }
        let enc = {
            let rgb = DynamicImage::ImageRgba8(src).into_rgb8();
            let mut out = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90).encode_image(&rgb).unwrap();
            out
        };
        let t = jpeg(&enc).ok().unwrap();
        assert_eq!((t.width(), t.height()), (341, 256));
        let back = decode_jpeg(&encode_jpeg(&t, 82).unwrap()).unwrap();
        assert_eq!((back.width(), back.height()), (341, 256));
    }

    #[test]
    fn shrink_dims() {
        let dims = |w, h| shrink(&RgbaImage::new(w, h)).dimensions();
        assert_eq!(dims(341, 256), (171, 128));
        assert_eq!(dims(256, 341), (128, 171));
        assert_eq!(dims(1024, 171), (767, 128));
        assert_eq!(dims(100, 80), (100, 80));
    }
}

//! HEIF/HEIC stills through Windows Imaging Component (the "HEIF Image
//! Extensions" codec). libmpv's ffmpeg build doesn't assemble iPhone tile
//! grids: it hands back the 320x240 preview item instead of the 4032x3024
//! picture. WIC decodes the full grid and applies the `irot`/`imir`
//! transforms, so the result is already upright.

use crate::RgbaFrame;
use std::path::Path;

/// True for ISOBMFF image files (HEIC/HEIF/AVIF), by their first bytes.
pub fn is_heif(path: &Path) -> bool {
    use std::io::Read;
    let mut b = [0u8; 12];
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    if f.read_exact(&mut b).is_err() || &b[4..8] != b"ftyp" {
        return false;
    }
    matches!(
        &b[8..12],
        b"heic"
            | b"heix"
            | b"heim"
            | b"heis"
            | b"hevc"
            | b"hevx"
            | b"mif1"
            | b"msf1"
            | b"avif"
            | b"avis"
    )
}

#[cfg(windows)]
pub fn decode(path: &Path, max_side: Option<u32>) -> Result<RgbaFrame, String> {
    use std::cell::Cell;
    use windows::core::{Interface, HSTRING};
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };

    thread_local!(static COM: Cell<bool> = const { Cell::new(false) });
    COM.with(|c| {
        if !c.get() {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            c.set(true);
        }
    });
    let e = |e: windows::core::Error| format!("WIC: {}", e.message());
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).map_err(e)?;
        let p = HSTRING::from(path.to_string_lossy().replace('/', "\\"));
        let dec = factory
            .CreateDecoderFromFilename(&p, None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
            .map_err(e)?;
        let frame = dec.GetFrame(0).map_err(e)?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).map_err(e)?;
        if w == 0 || h == 0 {
            return Err("WIC: empty image".into());
        }
        let mut src: IWICBitmapSource = frame.cast().map_err(e)?;
        let (mut ow, mut oh) = (w, h);
        if let Some(m) = max_side.filter(|m| w.max(h) > *m) {
            let s = m as f64 / w.max(h) as f64;
            ow = ((w as f64 * s).round() as u32).max(1);
            oh = ((h as f64 * s).round() as u32).max(1);
            let sc = factory.CreateBitmapScaler().map_err(e)?;
            sc.Initialize(&src, ow, oh, WICBitmapInterpolationModeHighQualityCubic)
                .map_err(e)?;
            src = sc.cast().map_err(e)?;
        }
        let conv = factory.CreateFormatConverter().map_err(e)?;
        conv.Initialize(
            &src,
            &GUID_WICPixelFormat32bppRGBA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .map_err(e)?;
        let mut pixels = vec![0u8; ow as usize * oh as usize * 4];
        conv.CopyPixels(std::ptr::null(), ow * 4, &mut pixels)
            .map_err(e)?;
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }
        Ok(RgbaFrame {
            width: ow,
            height: oh,
            pixels,
        })
    }
}

#[cfg(not(windows))]
pub fn decode(_path: &Path, _max_side: Option<u32>) -> Result<RgbaFrame, String> {
    Err("WIC is Windows only".into())
}

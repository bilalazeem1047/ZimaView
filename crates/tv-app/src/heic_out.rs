//! Writing HEIC through Windows (its HEIF and HEVC Video Extensions), for
//! edited HEIC photos to leave the app as HEIC. Without the extensions
//! there is no writer and they leave as JPEG instead.

use std::path::Path;

/// Whether this PC can write HEIC (checked once, by writing a tiny one).
pub fn available() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("myphotos-heic-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("probe.heic");
        let img = image::RgbaImage::from_pixel(64, 64, image::Rgba([90, 120, 160, 255]));
        let ok = write(&img, &p).is_ok() && std::fs::metadata(&p).is_ok_and(|m| m.len() > 0);
        let _ = std::fs::remove_dir_all(&dir);
        ok
    })
}

/// `img` (upright) written to `out` as HEIC.
#[cfg(windows)]
pub fn write(img: &image::RgbaImage, out: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::GENERIC_WRITE;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
    let (w, h) = img.dimensions();
    // BGRA, as Windows takes it
    let mut px = img.as_raw().clone();
    for c in px.chunks_exact_mut(4) {
        c.swap(0, 2);
    }
    let name: Vec<u16> = out.as_os_str().encode_wide().chain(Some(0)).collect();
    let r = (|| -> windows::core::Result<()> {
        unsafe {
            // (already set up on this thread: fine either way)
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let enc = f.CreateEncoder(&GUID_ContainerFormatHeif, std::ptr::null())?;
            let bmp = f.CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppBGRA, w * 4, &px)?;
            let stream = f.CreateStream()?;
            stream.InitializeFromFilename(PCWSTR(name.as_ptr()), GENERIC_WRITE.0)?;
            enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            let mut props = None;
            enc.CreateNewFrame(&mut frame, &mut props)?;
            let frame = frame.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
            frame.Initialize(props.as_ref())?;
            frame.SetSize(w, h)?;
            let mut fmt = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut fmt)?;
            let src: IWICBitmapSource = if fmt == GUID_WICPixelFormat32bppBGRA {
                windows::core::Interface::cast(&bmp)?
            } else {
                WICConvertBitmapSource(&fmt, &bmp)?
            };
            frame.WriteSource(&src, std::ptr::null())?;
            frame.Commit()?;
            enc.Commit()?;
        }
        Ok(())
    })();
    r.map_err(|e| {
        let _ = std::fs::remove_file(out);
        e.message().to_string()
    })
}

#[cfg(not(windows))]
pub fn write(_img: &image::RgbaImage, _out: &Path) -> Result<(), String> {
    Err("not supported here".into())
}

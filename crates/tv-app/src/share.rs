//! Hold a photo or video, then drag it out of the app: the file goes along
//! the way Explorer drags it (drops into Explorer, chat apps, mail), always
//! as a copy, with a small picture of it under the cursor.


/// Runs the system drag loop until the drop or cancel (blocks). `img` is
/// the picture under the cursor (RGBA, its centre on the cursor). True if
/// it was dropped somewhere.
#[cfg(windows)]
pub fn drag_out(hwnd: isize, paths: &[std::path::PathBuf], img: Option<&image::RgbaImage>) -> anyhow::Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{COLORREF, HWND, POINT, SIZE};
    use windows::Win32::Graphics::Gdi::{CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS};
    use windows::Win32::System::Com::{CoCreateInstance, IDataObject, CLSCTX_INPROC_SERVER};
    use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_NONE};
    use windows::Win32::UI::Shell::{
        IDragSourceHelper, IShellItem, SHCreateItemFromParsingName, SHDoDragDrop, BHID_DataObject, CLSID_DragDropHelper, SHDRAGIMAGE,
    };

    anyhow::ensure!(!paths.is_empty(), "nothing to drag");
    unsafe {
        let obj: IDataObject = if paths.len() == 1 {
            let abs = std::path::absolute(&paths[0])?;
            let wide: Vec<u16> = abs.as_os_str().encode_wide().chain([0]).collect();
            let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None)?;
            item.BindToHandler(None, &BHID_DataObject)?
        } else {
            // several files, from any folders: the plain file list (CF_HDROP)
            // every drop target reads (Explorer, browsers, chat apps)
            use windows::Win32::Foundation::HGLOBAL;
            use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL};
            use windows::Win32::System::Ole::CF_HDROP;
            use windows::Win32::UI::Shell::SHCreateDataObject;
            use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
            let obj: IDataObject = SHCreateDataObject(None, None, None::<&IDataObject>)?;
            // DROPFILES { pFiles = 20, pt, fNC, fWide = 1 } then each path, double-NUL ended
            let mut drop: Vec<u8> = Vec::new();
            for v in [20u32, 0, 0, 0, 1] {
                drop.extend_from_slice(&v.to_le_bytes());
            }
            for p in paths {
                let abs = std::path::absolute(p)?;
                for u in abs.as_os_str().encode_wide().chain([0]) {
                    drop.extend_from_slice(&u.to_le_bytes());
                }
            }
            drop.extend_from_slice(&0u16.to_le_bytes());
            let h = GlobalAlloc(GMEM_MOVEABLE, drop.len());
            anyhow::ensure!(!h.is_null(), "out of memory");
            let ptr = GlobalLock(h) as *mut u8;
            anyhow::ensure!(!ptr.is_null(), "out of memory");
            std::ptr::copy_nonoverlapping(drop.as_ptr(), ptr, drop.len());
            GlobalUnlock(h);
            let fmt = FORMATETC { cfFormat: CF_HDROP.0, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
            let med = STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: HGLOBAL(h) }, pUnkForRelease: std::mem::ManuallyDrop::new(None) };
            // (the object owns the block from here)
            obj.SetData(&fmt, &med, true)?;
            obj
        };
        if let Some(img) = img {
            let (w, h) = (img.width() as i32, img.height() as i32);
            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            if let Ok(bmp) = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
                // premultiplied BGRA
                let out = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
                for (o, p) in out.chunks_exact_mut(4).zip(img.pixels()) {
                    let a = p[3] as u32;
                    let m = |c: u8| ((c as u32 * a + 127) / 255) as u8;
                    o.copy_from_slice(&[m(p[2]), m(p[1]), m(p[0]), p[3]]);
                }
                let helper: windows::core::Result<IDragSourceHelper> = CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER);
                let di = SHDRAGIMAGE {
                    sizeDragImage: SIZE { cx: w, cy: h },
                    ptOffset: POINT { x: w / 2, y: h / 2 },
                    hbmpDragImage: bmp,
                    crColorKey: COLORREF(0xFFFF_FFFF),
                };
                // the helper owns the bitmap once it takes it
                if helper.and_then(|hp| hp.InitializeFromBitmap(&di, &obj)).is_err() {
                    let _ = DeleteObject(bmp.into());
                }
            }
        }
        let effect = SHDoDragDrop(Some(HWND(hwnd as *mut _)), &obj, None, DROPEFFECT_COPY)?;
        Ok(effect != DROPEFFECT_NONE)
    }
}

/// Where the cursor is now, in the window's client pixels (also outside it).
#[cfg(windows)]
pub fn cursor_in(hwnd: isize) -> Option<(f32, f32)> {
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut p = POINT::default();
    unsafe {
        GetCursorPos(&mut p).ok()?;
        ScreenToClient(HWND(hwnd as *mut _), &mut p).ok().ok()?;
    }
    Some((p.x as f32, p.y as f32))
}

#[cfg(not(windows))]
pub fn cursor_in(_hwnd: isize) -> Option<(f32, f32)> {
    None
}

#[cfg(not(windows))]
pub fn drag_out(_hwnd: isize, _paths: &[std::path::PathBuf], _img: Option<&image::RgbaImage>) -> anyhow::Result<bool> {
    anyhow::bail!("not supported here")
}

/// `img` shrunk to fit `long` px on its long side, with rounded corners.
pub fn ghost(img: &image::RgbaImage, long: u32) -> image::RgbaImage {
    let (w, h) = (img.width().max(1), img.height().max(1));
    let k = long as f32 / w.max(h) as f32;
    let (nw, nh) = (((w as f32 * k).round() as u32).max(1), ((h as f32 * k).round() as u32).max(1));
    let mut out = image::imageops::resize(img, nw, nh, image::imageops::FilterType::Triangle);
    let r = (long as f32 * crate::tune::LIFT_ROUND).max(4.0);
    for (x, y, p) in out.enumerate_pixels_mut() {
        let cx = (x as f32 + 0.5).clamp(r, nw as f32 - r);
        let cy = (y as f32 + 0.5).clamp(r, nh as f32 - r);
        let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
        let cover = (r + 0.5 - d).clamp(0.0, 1.0);
        p[3] = (p[3] as f32 * cover) as u8;
    }
    out
}

/// Make the window a drop target that only shows the dragged picture (and
/// takes nothing): without it the picture of a drag started here hides
/// until the pointer leaves the window. Replaces winit's file-drop target,
/// which the app doesn't use. Call on the window's thread.
#[cfg(windows)]
pub fn show_drag_images(hwnd: isize) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Ole::{IDropTarget, RegisterDragDrop, RevokeDragDrop};
    let hwnd = HWND(hwnd as *mut _);
    let target: IDropTarget = drop_image::ShowOnly::new(hwnd).into();
    unsafe {
        let _ = RevokeDragDrop(hwnd);
        if let Err(e) = RegisterDragDrop(hwnd, &target) {
            eprintln!("drag images: {e}");
        }
    }
}

#[cfg(not(windows))]
pub fn show_drag_images(_hwnd: isize) {}

#[cfg(windows)]
mod drop_image {
    use windows::core::{implement, Ref, Result};
    use windows::Win32::Foundation::{HWND, POINT, POINTL};
    use windows::Win32::System::Com::{CoCreateInstance, IDataObject, CLSCTX_INPROC_SERVER};
    use windows::Win32::System::Ole::{IDropTarget, IDropTarget_Impl, DROPEFFECT, DROPEFFECT_NONE};
    use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
    use windows::Win32::UI::Shell::{CLSID_DragDropHelper, IDropTargetHelper};

    #[implement(IDropTarget)]
    pub struct ShowOnly {
        hwnd: HWND,
        helper: Option<IDropTargetHelper>,
    }

    impl ShowOnly {
        pub fn new(hwnd: HWND) -> Self {
            let helper = unsafe { CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER).ok() };
            ShowOnly { hwnd, helper }
        }
    }

    fn pt(p: &POINTL) -> POINT {
        POINT { x: p.x, y: p.y }
    }

    impl IDropTarget_Impl for ShowOnly_Impl {
        fn DragEnter(&self, obj: Ref<IDataObject>, _keys: MODIFIERKEYS_FLAGS, p: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
            unsafe {
                *effect = DROPEFFECT_NONE;
                if let (Some(h), Some(o)) = (&self.helper, obj.as_ref()) {
                    let _ = h.DragEnter(self.hwnd, o, &pt(p), DROPEFFECT_NONE);
                }
            }
            Ok(())
        }
        fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, p: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
            unsafe {
                *effect = DROPEFFECT_NONE;
                if let Some(h) = &self.helper {
                    let _ = h.DragOver(&pt(p), DROPEFFECT_NONE);
                }
            }
            Ok(())
        }
        fn DragLeave(&self) -> Result<()> {
            if let Some(h) = &self.helper {
                unsafe {
                    let _ = h.DragLeave();
                }
            }
            Ok(())
        }
        fn Drop(&self, obj: Ref<IDataObject>, _keys: MODIFIERKEYS_FLAGS, p: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
            unsafe {
                *effect = DROPEFFECT_NONE;
                if let (Some(h), Some(o)) = (&self.helper, obj.as_ref()) {
                    let _ = h.Drop(o, &pt(p), DROPEFFECT_NONE);
                }
            }
            Ok(())
        }
    }
}

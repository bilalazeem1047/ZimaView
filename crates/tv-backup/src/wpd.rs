//! Phones over USB through Windows Portable Devices (read only).
//!
//! COM: nothing here calls `CoInitializeEx`. The caller must initialize COM
//! (multithreaded apartment) on its thread first, for example with
//! [`com_init`] on the agent's worker thread, and keep the guard alive while
//! it uses this module.

use crate::source::{DeviceInfo, PhoneObj, PhoneSource};
use anyhow::{anyhow, bail, Context};
use std::io::Write;
use std::marker::PhantomData;
use windows::core::{w, IUnknown, GUID, PCWSTR, PWSTR};
use windows::Win32::Devices::PortableDevices::*;
use windows::Win32::Foundation::{GENERIC_READ, PROPERTYKEY};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IStream, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, STGM_READ,
};

/// SECURITY_IMPERSONATION << 16 as WPD expects it.
const QOS_IMPERSONATION: u32 = 2 << 16;
/// VT_DATE.
const VT_DATE: u16 = 7;
/// Objects fetched per `Next` call.
const BATCH: usize = 64;
/// Top-level phone folders worth scanning.
const MEDIA_FOLDERS: [&str; 3] = ["dcim", "pictures", "movies"];

/// Keeps COM initialized (MTA) on the thread that made it.
pub struct ComGuard(PhantomData<*const ()>);

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// Initialize COM as a multithreaded apartment on this thread.
pub fn com_init() -> anyhow::Result<ComGuard> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().context("CoInitializeEx")? };
    Ok(ComGuard(PhantomData))
}

/// A portable device Windows can see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WpdDevice {
    pub pnp_id: String,
    pub name: String,
    pub maker: String,
    pub model: String,
    pub serial: String,
    /// iphone | android | other
    pub kind: String,
    pub usb_vid: Option<u16>,
    pub usb_pid: Option<u16>,
    /// WPD_DEVICE_PROTOCOL (MTP, PTP, MSC...); empty when unknown.
    pub protocol: String,
}

/// What `listing` found: phones to use and mass-storage drives to leave alone.
#[derive(Debug, Clone, Default)]
pub struct Listing {
    pub devices: Vec<WpdDevice>,
    pub skipped: Vec<WpdDevice>,
}

impl Listing {
    /// Store keys a skipped drive could have been saved under (serial or PnP id).
    pub fn skipped_keys(&self) -> Vec<String> {
        let mut v = Vec::new();
        for d in &self.skipped {
            for k in [d.info().key, d.pnp_id.clone()] {
                if !v.contains(&k) {
                    v.push(k);
                }
            }
        }
        v
    }
}

/// A USB drive that WPD also lists (WpdFs): the protocol says MSC, or the PnP
/// id is a storage volume.
pub fn is_mass_storage(protocol: &str, pnp_id: &str) -> bool {
    if protocol.trim().to_ascii_lowercase().starts_with("msc") {
        return true;
    }
    let p = pnp_id.to_ascii_lowercase();
    p.contains("storage#volume") || (p.contains("wpdbusenumroot#umb") && (p.contains("usbstor") || p.contains("scsi")))
}

impl WpdDevice {
    /// Identity for the backup store: serial when known, else the PnP id.
    pub fn info(&self) -> DeviceInfo {
        DeviceInfo {
            key: if self.serial.is_empty() { self.pnp_id.clone() } else { self.serial.clone() },
            name: self.name.clone(),
            maker: self.maker.clone(),
            kind: self.kind.clone(),
            usb_vid: self.usb_vid.map(u32::from),
            usb_pid: self.usb_pid.map(u32::from),
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Copy a COM-allocated string and free it.
fn take_pwstr(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = unsafe { p.to_string().unwrap_or_default() };
    unsafe { CoTaskMemFree(Some(p.0 as *const core::ffi::c_void)) };
    s
}

/// Read a string with the usual "ask for the length, then fill" pattern.
fn sized_string(f: impl Fn(PWSTR, *mut u32) -> windows::core::Result<()>) -> String {
    let mut n = 0u32;
    if f(PWSTR::null(), &mut n).is_err() || n == 0 {
        return String::new();
    }
    let mut buf = vec![0u16; n as usize];
    if f(PWSTR(buf.as_mut_ptr()), &mut n).is_err() {
        return String::new();
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Parse `vid_xxxx` and `pid_xxxx` (any case) out of a PnP id.
pub fn parse_vid_pid(pnp: &str) -> (Option<u16>, Option<u16>) {
    fn hex_after(s: &str, tag: &str) -> Option<u16> {
        let i = s.find(tag)? + tag.len();
        let h = s.get(i..i + 4)?;
        u16::from_str_radix(h, 16).ok()
    }
    let l = pnp.to_ascii_lowercase();
    (hex_after(&l, "vid_"), hex_after(&l, "pid_"))
}

/// iphone | android | other, from the maker and model strings.
pub fn classify(maker: &str, model: &str) -> &'static str {
    const ANDROID: [&str; 17] = [
        "google", "samsung", "xiaomi", "oneplus", "motorola", "oppo", "vivo", "huawei", "sony", "nokia", "realme", "nothing", "lg", "lge", "htc", "asus", "android",
    ];
    let m = maker.to_lowercase();
    if m.contains("apple") {
        return "iphone";
    }
    let words: Vec<&str> = m.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    if words.iter().any(|w| ANDROID.contains(w)) || model.to_lowercase().contains("android") {
        return "android";
    }
    "other"
}

fn new_values() -> anyhow::Result<IPortableDeviceValues> {
    Ok(unsafe { CoCreateInstance(&PortableDeviceValues, None::<&IUnknown>, CLSCTX_INPROC_SERVER)? })
}

fn new_keys(keys: &[PROPERTYKEY]) -> anyhow::Result<IPortableDeviceKeyCollection> {
    let c: IPortableDeviceKeyCollection = unsafe { CoCreateInstance(&PortableDeviceKeyCollection, None::<&IUnknown>, CLSCTX_INPROC_SERVER)? };
    for k in keys {
        unsafe { c.Add(k)? };
    }
    Ok(c)
}

fn open_device(pnp_id: &str) -> anyhow::Result<IPortableDevice> {
    let info = new_values()?;
    unsafe {
        info.SetStringValue(&WPD_CLIENT_NAME, w!("ZimaView"))?;
        info.SetUnsignedIntegerValue(&WPD_CLIENT_MAJOR_VERSION, 1)?;
        info.SetUnsignedIntegerValue(&WPD_CLIENT_MINOR_VERSION, 0)?;
        info.SetUnsignedIntegerValue(&WPD_CLIENT_REVISION, 0)?;
        info.SetUnsignedIntegerValue(&WPD_CLIENT_SECURITY_QUALITY_OF_SERVICE, QOS_IMPERSONATION)?;
        info.SetUnsignedIntegerValue(&WPD_CLIENT_DESIRED_ACCESS, GENERIC_READ.0)?;
    }
    let dev: IPortableDevice = unsafe { CoCreateInstance(&PortableDeviceFTM, None::<&IUnknown>, CLSCTX_INPROC_SERVER)? };
    let id = wide(pnp_id);
    unsafe { dev.Open(PCWSTR(id.as_ptr()), &info).context("open device")? };
    Ok(dev)
}

fn get_string(v: &IPortableDeviceValues, key: &PROPERTYKEY) -> Option<String> {
    let p = unsafe { v.GetStringValue(key) }.ok()?;
    Some(take_pwstr(p))
}

/// A VT_DATE property as unix seconds.
fn get_date(v: &IPortableDeviceValues, key: &PROPERTYKEY) -> Option<i64> {
    let mut pv = unsafe { v.GetValue(key) }.ok()?;
    let out = unsafe {
        let inner = &pv.Anonymous.Anonymous;
        if inner.vt.0 == VT_DATE {
            let days = inner.Anonymous.date;
            // OLE date 25569.0 is 1970-01-01.
            Some(((days - 25569.0) * 86400.0).round() as i64)
        } else {
            None
        }
    };
    unsafe { let _ = PropVariantClear(&mut pv); }
    out
}

/// WPD_DEVICE_PROTOCOL (26d4979a-e643-4626-9e2b-736dc0c92fdc, 6).
const DEVICE_PROTOCOL: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0x26D4979A_E643_4626_9E2B_736DC0C92FDC), pid: 6 };

/// Model, serial and protocol from the DEVICE object; empty when the device won't open.
fn model_serial(pnp_id: &str) -> (String, String, String) {
    let go = || -> anyhow::Result<(String, String, String)> {
        let dev = open_device(pnp_id)?;
        let props = unsafe { dev.Content()?.Properties()? };
        let keys = new_keys(&[WPD_DEVICE_MODEL, WPD_DEVICE_SERIAL_NUMBER, DEVICE_PROTOCOL])?;
        let vals = unsafe { props.GetValues(WPD_DEVICE_OBJECT_ID, &keys)? };
        Ok((
            get_string(&vals, &WPD_DEVICE_MODEL).unwrap_or_default(),
            get_string(&vals, &WPD_DEVICE_SERIAL_NUMBER).unwrap_or_default(),
            get_string(&vals, &DEVICE_PROTOCOL).unwrap_or_default(),
        ))
    };
    go().unwrap_or_default()
}

/// Portable devices Windows currently sees, without USB drives. Needs COM initialized (MTA).
pub fn devices() -> anyhow::Result<Vec<WpdDevice>> {
    Ok(listing()?.devices)
}

/// Portable devices split into phones and mass-storage drives (skipped).
pub fn listing() -> anyhow::Result<Listing> {
    let mgr: IPortableDeviceManager = unsafe { CoCreateInstance(&PortableDeviceManager, None::<&IUnknown>, CLSCTX_INPROC_SERVER).context("portable device manager")? };
    let mut n = 0u32;
    unsafe { mgr.GetDevices(std::ptr::null_mut(), &mut n)? };
    if n == 0 {
        return Ok(Listing::default());
    }
    let mut ids = vec![PWSTR::null(); n as usize];
    unsafe { mgr.GetDevices(ids.as_mut_ptr(), &mut n)? };
    let ids: Vec<String> = ids.into_iter().take(n as usize).map(take_pwstr).collect();
    let mut out = Listing::default();
    for pnp_id in ids {
        if pnp_id.is_empty() {
            continue;
        }
        let w = wide(&pnp_id);
        let p = PCWSTR(w.as_ptr());
        let name = sized_string(|b, n| unsafe { mgr.GetDeviceFriendlyName(p, b, n) });
        let maker = sized_string(|b, n| unsafe { mgr.GetDeviceManufacturer(p, b, n) });
        let (model, serial, protocol) = model_serial(&pnp_id);
        let (usb_vid, usb_pid) = parse_vid_pid(&pnp_id);
        let kind = classify(&maker, &model).to_string();
        let skip = is_mass_storage(&protocol, &pnp_id);
        let d = WpdDevice { pnp_id, name, maker, model, serial, kind, usb_vid, usb_pid, protocol };
        if skip {
            out.skipped.push(d);
        } else {
            out.devices.push(d);
        }
    }
    // Windows says "Apple iPhone" for all of them: ask for the phone's own name
    let apple: Vec<String> = out.devices.iter().filter(|d| d.kind == "iphone").map(|d| d.pnp_id.clone()).collect();
    if !apple.is_empty() {
        let names = crate::apple::device_names(&apple, apple.len());
        for (d, name) in out.devices.iter_mut().filter(|d| d.kind == "iphone").zip(names) {
            d.name = name.unwrap_or_else(|| d.name.strip_prefix("Apple ").unwrap_or(&d.name).to_string());
        }
    }
    Ok(out)
}

/// Read-only view of one phone's media files.
pub struct WpdSource {
    info: DeviceInfo,
    content: IPortableDeviceContent,
    // Keeps the connection open for as long as the source lives.
    _device: IPortableDevice,
}

impl WpdSource {
    /// Open a device found by [`devices`]. Needs COM initialized (MTA) on this thread.
    pub fn open(dev: &WpdDevice) -> anyhow::Result<WpdSource> {
        let device = open_device(&dev.pnp_id)?;
        let content = unsafe { device.Content()? };
        Ok(WpdSource { info: dev.info(), content, _device: device })
    }

    /// For the log when a listing finds nothing: each storage and the names
    /// of what is at its top.
    pub fn outline(&self) -> String {
        let Ok(props) = (unsafe { self.content.Properties() }) else { return "no properties".into() };
        let Ok(keys) = new_keys(&[WPD_OBJECT_ORIGINAL_FILE_NAME, WPD_OBJECT_NAME]) else { return String::new() };
        let name_of = |id: &str| {
            unsafe { props.GetValues(PCWSTR(wide(id).as_ptr()), &keys) }
                .ok()
                .and_then(|v| get_string(&v, &WPD_OBJECT_ORIGINAL_FILE_NAME).filter(|s| !s.is_empty()).or_else(|| get_string(&v, &WPD_OBJECT_NAME)))
                .unwrap_or_else(|| "?".into())
        };
        let storages = match self.children("DEVICE") {
            Ok(s) => s,
            Err(e) => return format!("DEVICE: {e:#}"),
        };
        if storages.is_empty() {
            return "no storages (locked or not trusted?)".into();
        }
        storages
            .iter()
            .map(|s| match self.children(s) {
                Ok(top) => format!("{}: [{}]", name_of(s), top.iter().take(12).map(|t| name_of(t)).collect::<Vec<_>>().join(", ")),
                Err(e) => format!("{}: {e:#}", name_of(s)),
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Unlocked and trusted: the phone shows at least one storage (a locked
    /// or untrusted iPhone shows none). Cheap, unlike `list`.
    pub fn ready(&self) -> bool {
        self.children("DEVICE").is_ok_and(|c| !c.is_empty())
    }

    /// Object ids directly under `parent`, in batches of 64.
    fn children(&self, parent: &str) -> anyhow::Result<Vec<String>> {
        let w = wide(parent);
        let en = unsafe { self.content.EnumObjects(0, PCWSTR(w.as_ptr()), None::<&IPortableDeviceValues>)? };
        let mut out = Vec::new();
        loop {
            let mut buf = [PWSTR::null(); BATCH];
            let mut fetched = 0u32;
            let hr = unsafe { en.Next(&mut buf, &mut fetched) };
            if hr.is_err() {
                bail!("enumerate objects: {hr:?}");
            }
            for p in buf.iter().take(fetched as usize) {
                out.push(take_pwstr(*p));
            }
            if fetched == 0 {
                break;
            }
        }
        Ok(out)
    }

    /// Photos and videos under DCIM, Pictures and Movies of every storage.
    /// A locked or untrusted iPhone has no storages and gives an empty list.
    /// `step` hears how far along it is: it only goes up, and ends at 1.0.
    pub fn list_with(&self, step: &mut dyn FnMut(f32)) -> anyhow::Result<Vec<PhoneObj>> {
        let mut top_mark = 0.0_f32;
        let mut step = |f: f32| {
            top_mark = top_mark.max(f).min(1.0);
            step(top_mark);
        };
        let props = unsafe { self.content.Properties()? };
        let keys = new_keys(&[
            WPD_OBJECT_CONTENT_TYPE,
            WPD_OBJECT_ORIGINAL_FILE_NAME,
            WPD_OBJECT_NAME,
            WPD_OBJECT_SIZE,
            WPD_OBJECT_DATE_CREATED,
            WPD_OBJECT_DATE_MODIFIED,
            WPD_OBJECT_PERSISTENT_UNIQUE_ID,
        ])?;
        let device_id = unsafe { WPD_DEVICE_OBJECT_ID.to_string()? };
        let mut out = Vec::new();
        let storages = self.children(&device_id)?;
        // each level splits its parent's share evenly over its children
        let share = 1.0 / storages.len().max(1) as f32;
        for (i, storage) in storages.iter().enumerate() {
            let base = i as f32 * share;
            let tops = self.children(storage).unwrap_or_default();
            let part = share / tops.len().max(1) as f32;
            for (j, top) in tops.iter().enumerate() {
                self.list_top(top, &keys, &props, &mut out, (base + j as f32 * part, part), &mut step);
                step(base + (j + 1) as f32 * part);
            }
            step(base + share);
        }
        step(1.0);
        Ok(out)
    }

    /// A storage's top folder, walked when it can hold photos.
    fn list_top(&self, top: &str, keys: &IPortableDeviceKeyCollection, props: &IPortableDeviceProperties, out: &mut Vec<PhoneObj>, share: (f32, f32), step: &mut dyn FnMut(f32)) {
        let Ok(v) = (unsafe { props.GetValues(PCWSTR(wide(top).as_ptr()), keys) }) else { return };
        let ctype = unsafe { v.GetGuidValue(&WPD_OBJECT_CONTENT_TYPE) }.unwrap_or(GUID::zeroed());
        // (Apple's driver may not type its folders: walk anything that isn't a file we can't open)
        if ctype != WPD_CONTENT_TYPE_FOLDER && !(self.info.kind == "iphone" && ctype != WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT) {
            return;
        }
        let name = get_string(&v, &WPD_OBJECT_ORIGINAL_FILE_NAME).filter(|s| !s.is_empty()).or_else(|| get_string(&v, &WPD_OBJECT_NAME)).unwrap_or_default();
        // an iPhone's storage holds only photos and videos, and newer
        // iOS puts them in month folders ("202412__") instead of DCIM
        if self.info.kind != "iphone" && !MEDIA_FOLDERS.contains(&name.to_lowercase().as_str()) {
            return;
        }
        if let Err(e) = self.walk(top, &name, keys, props, out, share, step) {
            eprintln!("wpd: skipping folder {name}: {e}");
        }
    }

    /// `share`: where this folder starts on the way to 1.0, and how much is its.
    #[allow(clippy::too_many_arguments)]
    fn walk(&self, id: &str, folder: &str, keys: &IPortableDeviceKeyCollection, props: &IPortableDeviceProperties, out: &mut Vec<PhoneObj>, share: (f32, f32), step: &mut dyn FnMut(f32)) -> anyhow::Result<()> {
        let children = self.children(id)?;
        let (base, part) = (share.0, share.1 / children.len().max(1) as f32);
        for (i, child) in children.into_iter().enumerate() {
            self.visit(child, folder, keys, props, out, (base + i as f32 * part, part), step);
            step(base + (i + 1) as f32 * part);
        }
        Ok(())
    }

    /// One object in a folder: a file for the list, or a folder to walk.
    #[allow(clippy::too_many_arguments)]
    fn visit(&self, child: String, folder: &str, keys: &IPortableDeviceKeyCollection, props: &IPortableDeviceProperties, out: &mut Vec<PhoneObj>, share: (f32, f32), step: &mut dyn FnMut(f32)) {
        let Ok(v) = (unsafe { props.GetValues(PCWSTR(wide(&child).as_ptr()), keys) }) else { return };
        let ctype = unsafe { v.GetGuidValue(&WPD_OBJECT_CONTENT_TYPE) }.unwrap_or(GUID::zeroed());
        if ctype == WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT {
            return;
        }
        let name = get_string(&v, &WPD_OBJECT_ORIGINAL_FILE_NAME).filter(|s| !s.is_empty()).or_else(|| get_string(&v, &WPD_OBJECT_NAME)).unwrap_or_default();
        if name.is_empty() {
            return;
        }
        let path = if folder.is_empty() { name.clone() } else { format!("{folder}/{name}") };
        let size = unsafe { v.GetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE) }.unwrap_or(0);
        // a folder, or something with no extension and no size (a folder a driver didn't type)
        if ctype == WPD_CONTENT_TYPE_FOLDER || (size == 0 && !name.contains('.')) {
            if let Err(e) = self.walk(&child, &path, keys, props, out, share, step) {
                eprintln!("wpd: skipping folder {path}: {e}");
            }
            return;
        }
        let date = get_date(&v, &WPD_OBJECT_DATE_CREATED).or_else(|| get_date(&v, &WPD_OBJECT_DATE_MODIFIED));
        // name and size, not the persistent id: an iPhone hands out new ids
        // each time it is plugged in, and a month folder can be regrouped
        let key = format!("{name}|{size}");
        out.push(PhoneObj { key, folder: folder.to_string(), name, size, date, id: child });
    }
}

impl PhoneSource for WpdSource {
    fn info(&self) -> DeviceInfo {
        self.info.clone()
    }

    fn list(&self) -> anyhow::Result<Vec<PhoneObj>> {
        self.list_with(&mut |_| {})
    }

    fn read(&self, obj: &PhoneObj, out: &mut dyn Write) -> anyhow::Result<u64> {
        if obj.id.is_empty() {
            bail!("object {} has no device id", obj.name);
        }
        let res = unsafe { self.content.Transfer()? };
        let id = wide(&obj.id);
        let mut optimal = 0u32;
        let mut stream: Option<IStream> = None;
        unsafe { res.GetStream(PCWSTR(id.as_ptr()), &WPD_RESOURCE_DEFAULT, STGM_READ.0, &mut optimal, &mut stream)? };
        let stream = stream.ok_or_else(|| anyhow!("no stream for {}", obj.name))?;
        let mut buf = vec![0u8; (optimal as usize).clamp(64 << 10, 8 << 20)];
        let mut total = 0u64;
        loop {
            let mut got = 0u32;
            let hr = unsafe { stream.Read(buf.as_mut_ptr() as *mut core::ffi::c_void, buf.len() as u32, Some(&mut got)) };
            if hr.is_err() {
                bail!("read {}: {hr:?}", obj.name);
            }
            if got == 0 {
                break;
            }
            out.write_all(&buf[..got as usize])?;
            total += u64::from(got);
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vid_pid_parse() {
        let id = r"\\?\usb#VID_05AC&PID_12A8#00008110-001234567890801E#{6ac27878-a6fa-4155-ba85-f98f491d4f33}";
        assert_eq!(parse_vid_pid(id), (Some(0x05ac), Some(0x12a8)));
        assert_eq!(parse_vid_pid(r"\\?\usb#vid_18d1&pid_4ee1#abc"), (Some(0x18d1), Some(0x4ee1)));
        assert_eq!(parse_vid_pid("nothing here"), (None, None));
        assert_eq!(parse_vid_pid("vid_zz"), (None, None));
    }

    #[test]
    fn kind_classifier() {
        assert_eq!(classify("Apple Inc.", "iPhone"), "iphone");
        assert_eq!(classify("Google", "Pixel 8"), "android");
        assert_eq!(classify("Samsung Electronics Co., Ltd.", ""), "android");
        assert_eq!(classify("Nothing Technology Limited", "A065"), "android");
        assert_eq!(classify("Acme", "Android Device"), "android");
        assert_eq!(classify("Algorithmics", "Camera"), "other");
        assert_eq!(classify("", ""), "other");
    }

    #[test]
    fn info_key_prefers_serial() {
        let mut d = WpdDevice {
            pnp_id: "p".into(),
            name: "n".into(),
            maker: "m".into(),
            model: String::new(),
            serial: String::new(),
            kind: "other".into(),
            usb_vid: Some(1),
            usb_pid: None,
            protocol: String::new(),
        };
        assert_eq!(d.info().key, "p");
        d.serial = "S1".into();
        assert_eq!(d.info().key, "S1");
        assert_eq!(d.info().usb_vid, Some(1));
    }

    #[test]
    fn mass_storage_is_skipped_phones_are_kept() {
        assert!(is_mass_storage("MSC", "x"));
        assert!(is_mass_storage(" msc: USB mass storage", "x"));
        assert!(!is_mass_storage("MTP", r"\\?\usb#vid_18d1&pid_4ee1#abc#{6ac27878-a6fa-4155-ba85-f98f491d4f33}"));
        assert!(!is_mass_storage("PTP", r"\\?\usb#vid_05ac&pid_12a8#0000#{6ac27878}"));
        // protocol unknown: the PnP id decides
        assert!(is_mass_storage("", r"\\?\storage#volume#_??_usbstor#disk&ven_x#{53f5630d-b6bf-11d0-94f2-00a0c91efb8b}"));
        assert!(is_mass_storage("", r"\\?\wpdbusenumroot#umb#2&37c186b&0&_??_usbstor#disk&ven_sandisk#{6ac27878}"));
        assert!(!is_mass_storage("", r"\\?\wpdbusenumroot#umb#2&37c186b&0&_??_other#{6ac27878}"));
        assert!(!is_mass_storage("", r"\\?\usb#vid_18d1&pid_4ee1#abc"));
        let d = |pnp: &str, serial: &str| WpdDevice {
            pnp_id: pnp.into(),
            name: "n".into(),
            maker: String::new(),
            model: String::new(),
            serial: serial.into(),
            kind: "other".into(),
            usb_vid: None,
            usb_pid: None,
            protocol: "MSC".into(),
        };
        let l = Listing { devices: Vec::new(), skipped: vec![d("p1", "S1"), d("p2", "")] };
        assert_eq!(l.skipped_keys(), vec!["S1", "p1", "p2"]);
    }

    #[test]
    fn devices_returns_ok() {
        let _com = com_init().unwrap();
        assert!(devices().is_ok());
    }

    /// Prints the first levels of each phone's tree: id, content type, names.
    #[test]
    #[ignore]
    fn dump_phone_tree() {
        let _com = com_init().unwrap();
        for d in devices().unwrap() {
            println!("== {} ({})", d.name, d.pnp_id);
            let s = WpdSource::open(&d).unwrap();
            let props = unsafe { s.content.Properties().unwrap() };
            let keys = new_keys(&[WPD_OBJECT_CONTENT_TYPE, WPD_OBJECT_ORIGINAL_FILE_NAME, WPD_OBJECT_NAME, WPD_OBJECT_SIZE]).unwrap();
            fn dump(s: &WpdSource, props: &IPortableDeviceProperties, keys: &IPortableDeviceKeyCollection, id: &str, depth: usize) {
                let kids = match s.children(id) {
                    Ok(k) => k,
                    Err(e) => return println!("{}! children of {id}: {e:#}", "  ".repeat(depth)),
                };
                println!("{}({} children)", "  ".repeat(depth), kids.len());
                for (i, k) in kids.iter().enumerate() {
                    if i >= 6 {
                        println!("{}...", "  ".repeat(depth));
                        break;
                    }
                    let v = unsafe { props.GetValues(PCWSTR(wide(k).as_ptr()), keys) };
                    let (ct, of, nm) = match &v {
                        Ok(v) => (
                            format!("{:?}", unsafe { v.GetGuidValue(&WPD_OBJECT_CONTENT_TYPE) }.ok()),
                            get_string(v, &WPD_OBJECT_ORIGINAL_FILE_NAME).unwrap_or_default(),
                            get_string(v, &WPD_OBJECT_NAME).unwrap_or_default(),
                        ),
                        Err(e) => (format!("props err {e}"), String::new(), String::new()),
                    };
                    println!("{}- id={k} type={ct} orig={of:?} name={nm:?}", "  ".repeat(depth));
                    if depth < 3 {
                        dump(s, props, keys, k, depth + 1);
                    }
                }
            }
            dump(&s, &props, &keys, "DEVICE", 0);
        }
    }

    #[test]
    #[ignore]
    fn lists_connected_phones() {
        let _com = com_init().unwrap();
        for d in devices().unwrap() {
            println!("{d:#?}");
            match WpdSource::open(&d).and_then(|s| s.list()) {
                Ok(list) => println!("  {} media objects", list.len()),
                Err(e) => println!("  list failed: {e:#}"),
            }
        }
    }
}

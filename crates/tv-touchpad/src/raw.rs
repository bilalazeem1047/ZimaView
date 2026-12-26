//! The fingers on a precision touchpad, read straight from its HID reports
//! (Raw Input). Windows' own touchpad engine (DirectManipulation) reports a
//! pinch as a zoom about the cursor and drops any two-finger movement while
//! it lasts; the raw contacts still have it.
//!
//! Positions are in millimetres on the pad (from the device's physical
//! size when it reports one).

use std::collections::HashMap;
use std::time::{Duration, Instant};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HidP_GetCaps, HidP_GetUsageValue, HidP_GetUsages, HidP_GetValueCaps, HidP_Input, HIDP_CAPS, HIDP_STATUS_SUCCESS, HIDP_VALUE_CAPS,
    PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM};
use windows::Win32::UI::Input::{
    GetRawInputData, GetRawInputDeviceInfoW, RegisterRawInputDevices, HRAWINPUT, RAWINPUTDEVICE, RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER,
    RIDI_PREPARSEDDATA, RID_INPUT, RIM_TYPEHID,
};

const PAGE_DIGITIZER: u16 = 0x0D;
const PAGE_DESKTOP: u16 = 0x01;
const USAGE_TOUCHPAD: u16 = 0x05;
const USAGE_TIP: u16 = 0x42;
const USAGE_CONTACT_ID: u16 = 0x51;
const USAGE_CONTACT_COUNT: u16 = 0x54;
const USAGE_X: u16 = 0x30;
const USAGE_Y: u16 = 0x31;
/// A contact not reported for this long has gone.
const STALE: Duration = Duration::from_millis(120);

struct Finger {
    link: u16,
    x: (i32, i32),
    y: (i32, i32),
}

struct Device {
    pp: Vec<u8>,
    fingers: Vec<Finger>,
    size_mm: [f32; 2],
}

#[derive(Default)]
pub struct RawPad {
    devices: HashMap<isize, Option<Device>>,
    contacts: HashMap<u32, ([f32; 2], Instant)>,
    /// Hybrid reporting: contacts still to come in this frame's reports.
    remaining: u32,
    pub registered: bool,
}

/// Physical length in mm of a HID value's range, if the device says.
fn physical_mm(c: &HIDP_VALUE_CAPS) -> Option<f32> {
    let range = (c.PhysicalMax - c.PhysicalMin) as f32;
    if range <= 0.0 {
        return None;
    }
    let mut e = (c.UnitsExp & 0xF) as i32;
    if e > 7 {
        e -= 16;
    }
    let v = range * 10f32.powi(e);
    let mm = match c.Units & 0xF {
        1 => v * 10.0,  // SI linear: cm
        3 => v * 25.4,  // English linear: inch
        _ => return None,
    };
    (5.0..400.0).contains(&mm).then_some(mm)
}

impl RawPad {
    /// Ask for the touchpad's reports (while the window is in front).
    pub unsafe fn register(&mut self, hwnd: HWND) {
        let dev = RAWINPUTDEVICE { usUsagePage: PAGE_DIGITIZER, usUsage: USAGE_TOUCHPAD, dwFlags: RAWINPUTDEVICE_FLAGS(0), hwndTarget: hwnd };
        self.registered = RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32).is_ok();
    }

    unsafe fn device(handle: HANDLE) -> Option<Device> {
        let mut size = 0u32;
        GetRawInputDeviceInfoW(Some(handle), RIDI_PREPARSEDDATA, None, &mut size);
        if size == 0 {
            return None;
        }
        let mut pp = vec![0u8; size as usize];
        if GetRawInputDeviceInfoW(Some(handle), RIDI_PREPARSEDDATA, Some(pp.as_mut_ptr() as *mut _), &mut size) == u32::MAX {
            return None;
        }
        let ppd = PHIDP_PREPARSED_DATA(pp.as_ptr() as isize);
        let mut caps = HIDP_CAPS::default();
        if HidP_GetCaps(ppd, &mut caps) != HIDP_STATUS_SUCCESS {
            return None;
        }
        let mut n = caps.NumberInputValueCaps;
        let mut vc = vec![HIDP_VALUE_CAPS::default(); n as usize];
        if HidP_GetValueCaps(HidP_Input, vc.as_mut_ptr(), &mut n, ppd) != HIDP_STATUS_SUCCESS {
            return None;
        }
        vc.truncate(n as usize);
        let mut fingers: Vec<Finger> = Vec::new();
        let mut size_mm = [None, None];
        for c in vc.iter().filter(|c| c.UsagePage == PAGE_DESKTOP && !c.IsRange) {
            let usage = c.Anonymous.NotRange.Usage;
            if usage != USAGE_X && usage != USAGE_Y {
                continue;
            }
            let f = match fingers.iter_mut().position(|f| f.link == c.LinkCollection) {
                Some(i) => &mut fingers[i],
                None => {
                    fingers.push(Finger { link: c.LinkCollection, x: (0, 1), y: (0, 1) });
                    fingers.last_mut().unwrap()
                }
            };
            let r = (c.LogicalMin, c.LogicalMax.max(c.LogicalMin + 1));
            let k = if usage == USAGE_X { 0 } else { 1 };
            if k == 0 {
                f.x = r;
            } else {
                f.y = r;
            }
            if size_mm[k].is_none() {
                size_mm[k] = physical_mm(c);
            }
        }
        if fingers.is_empty() {
            return None;
        }
        let f = &fingers[0];
        let aspect = (f.y.1 - f.y.0) as f32 / (f.x.1 - f.x.0) as f32;
        let w = size_mm[0].unwrap_or(100.0);
        let h = size_mm[1].unwrap_or(w * aspect);
        Some(Device { pp, fingers, size_mm: [w, h] })
    }

    /// WM_INPUT: take the touchpad's contacts from the report(s).
    pub unsafe fn on_input(&mut self, lp: LPARAM) {
        let h = HRAWINPUT(lp.0 as *mut _);
        let hs = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        let mut size = 0u32;
        GetRawInputData(h, RID_INPUT, None, &mut size, hs);
        if size < hs + 8 {
            return;
        }
        let mut buf = vec![0u8; size as usize];
        if GetRawInputData(h, RID_INPUT, Some(buf.as_mut_ptr() as *mut _), &mut size, hs) == u32::MAX {
            return;
        }
        let head = std::ptr::read_unaligned(buf.as_ptr() as *const RAWINPUTHEADER);
        if head.dwType != RIM_TYPEHID.0 {
            return;
        }
        let key = head.hDevice.0 as isize;
        let dev = self.devices.entry(key).or_insert_with(|| Self::device(head.hDevice));
        let Some(dev) = dev.as_ref() else { return };
        let off = hs as usize;
        let rd = |i: usize| u32::from_le_bytes(buf[off + i..off + i + 4].try_into().unwrap()) as usize;
        let (each, count) = (rd(0), rd(4));
        let data = off + 8;
        let ppd = PHIDP_PREPARSED_DATA(dev.pp.as_ptr() as isize);
        let now = Instant::now();
        for r in 0..count {
            let start = data + r * each;
            if start + each > buf.len() {
                break;
            }
            let mut report = buf[start..start + each].to_vec();
            let mut v = 0u32;
            if HidP_GetUsageValue(HidP_Input, PAGE_DIGITIZER, None, USAGE_CONTACT_COUNT, &mut v, ppd, &report) == HIDP_STATUS_SUCCESS && v > 0 {
                self.remaining = v;
            }
            let take = (self.remaining as usize).min(dev.fingers.len());
            self.remaining -= take as u32;
            for f in &dev.fingers[..take] {
                let get = |page: u16, usage: u16| {
                    let mut v = 0u32;
                    (HidP_GetUsageValue(HidP_Input, page, Some(f.link), usage, &mut v, ppd, &report) == HIDP_STATUS_SUCCESS).then_some(v)
                };
                let (Some(id), Some(x), Some(y)) = (get(PAGE_DIGITIZER, USAGE_CONTACT_ID), get(PAGE_DESKTOP, USAGE_X), get(PAGE_DESKTOP, USAGE_Y)) else {
                    continue;
                };
                let mut usages = [0u16; 16];
                let mut n = usages.len() as u32;
                let tip = HidP_GetUsages(HidP_Input, PAGE_DIGITIZER, Some(f.link), usages.as_mut_ptr(), &mut n, ppd, &mut report) == HIDP_STATUS_SUCCESS
                    && usages[..n as usize].contains(&USAGE_TIP);
                if tip {
                    let nx = (x as i32 - f.x.0) as f32 / (f.x.1 - f.x.0) as f32;
                    let ny = (y as i32 - f.y.0) as f32 / (f.y.1 - f.y.0) as f32;
                    self.contacts.insert(id, ([nx * dev.size_mm[0], ny * dev.size_mm[1]], now));
                } else {
                    self.contacts.remove(&id);
                }
            }
        }
    }

    /// The fingers on the pad now: (contact id, position in mm), by id.
    pub fn fingers(&mut self) -> Vec<(u32, [f32; 2])> {
        self.contacts.retain(|_, (_, t)| t.elapsed() < STALE);
        let mut v: Vec<(u32, [f32; 2])> = self.contacts.iter().map(|(id, (p, _))| (*id, *p)).collect();
        v.sort_by_key(|(id, _)| *id);
        v
    }
}

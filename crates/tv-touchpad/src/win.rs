//! DirectManipulation backend.
//!
//! Setup (same recipe Chromium and Firefox use for precision touchpads):
//! a manually-updated DM viewport on the app window, a huge content rect
//! recentred after every gesture, and a window subclass that hands touchpad
//! contacts to DM on `DM_POINTERHITTEST`. We never render DM's transform; we
//! only read how it changed since the last frame.

use crate::TpEvent;
use egui::{Pos2, Vec2};
use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{implement, Interface, Ref};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::DirectManipulation::*;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Input::{GetCurrentInputMessageSource, IMDT_PEN, IMDT_TOUCH, INPUT_MESSAGE_SOURCE};
use windows::Win32::UI::Input::Pointer::{GetPointerInfo, GetPointerType, POINTER_INFO};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{GetMessageExtraInfo, KillTimer, SetTimer, DM_POINTERHITTEST, POINTER_INPUT_TYPE, PT_PEN, PT_TOUCH, PT_TOUCHPAD};

/// Viewport size in client pixels: larger than any window so the cursor
/// (the pinch centre) is always inside it.
const VIEW: f32 = 8192.0;
const CONTENT: f32 = 400_000.0;
const SUBCLASS_ID: usize = 0x7470_6164; // "tpad"

type Wake = Arc<dyn Fn() + Send + Sync>;

#[implement(IDirectManipulationViewportEventHandler)]
struct Handler {
    statuses: Arc<Mutex<Vec<DIRECTMANIPULATION_STATUS>>>,
    wake: Wake,
}

impl IDirectManipulationViewportEventHandler_Impl for Handler_Impl {
    fn OnViewportStatusChanged(
        &self,
        _viewport: Ref<IDirectManipulationViewport>,
        current: DIRECTMANIPULATION_STATUS,
        _previous: DIRECTMANIPULATION_STATUS,
    ) -> windows::core::Result<()> {
        if let Ok(mut s) = self.statuses.lock() {
            s.push(current);
        }
        (self.wake)();
        Ok(())
    }
    fn OnViewportUpdated(&self, _viewport: Ref<IDirectManipulationViewport>) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnContentUpdated(
        &self,
        _viewport: Ref<IDirectManipulationViewport>,
        _content: Ref<IDirectManipulationContent>,
    ) -> windows::core::Result<()> {
        (self.wake)();
        Ok(())
    }
}

/// Shared with the window subclass proc; boxed so its address is stable.
struct Hit {
    hwnd: HWND,
    viewport: IDirectManipulationViewport,
    enabled: Cell<bool>,
    manager: IDirectManipulationManager,
    /// DM switched off for the window: from a touchscreen / pen contact, or
    /// after the mouse and touchpad have been idle a moment, until they are
    /// used again. A touchscreen gesture that starts while DM is active has
    /// its second finger held back (its lift never reaches the app), and
    /// switching DM off once the fingers are down is too late.
    off: Cell<bool>,
    /// Last mouse / touchpad input.
    last_act: Cell<Instant>,
    /// Last touchscreen / pen input.
    last_touch: Cell<Option<Instant>>,
    /// A touchpad gesture is in progress (never switched off mid-gesture).
    busy: Cell<bool>,
    /// Cursor at the last touchpad contact, client pixels.
    pos: Cell<Option<(i32, i32)>>,
    /// Fingers were handed to DM since the last gesture ended. DM also
    /// reports a short "gesture" of its own after `recenter`; without a
    /// contact that is not the user's, and starting one would catch the
    /// glide the real lift just began.
    contact: Cell<bool>,
    /// The fingers as the pad itself reports them (see `raw`).
    raw: RefCell<crate::raw::RawPad>,
    wake: Wake,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Idle,
    Running,
    /// Lifted; waiting for DM to settle back to READY.
    Lifted,
}

pub struct TouchpadInput {
    manager: IDirectManipulationManager,
    update: IDirectManipulationUpdateManager,
    viewport: IDirectManipulationViewport,
    content: IDirectManipulationContent,
    cookie: u32,
    hit: Box<Hit>,
    statuses: Arc<Mutex<Vec<DIRECTMANIPULATION_STATUS>>>,
    phase: Phase,
    /// DM was off (touchscreen) at the last poll.
    was_off: bool,
    /// Last read transform: (scale, tx, ty).
    last: (f32, f32, f32),
    hist: Vec<(Instant, Vec2)>,
    /// The raw fingers last poll: their ids and centre (mm on the pad).
    raw_last: Option<(Vec<u32>, [f32; 2], f32)>,
    /// Pan / zoom recognition from the raw fingers.
    tracker: crate::gesture::Tracker,
    /// This gesture has pinched: DM drops all two-finger movement from then
    /// on, so the pan comes from the raw fingers.
    pinched: bool,
    /// Points per mm of finger travel, learnt from plain pans (DM's own
    /// speed and the user's scroll direction): sum(dm·raw), sum(raw·raw).
    cal: (f32, f32),
    /// The pad itself has reported fingers during this gesture (so its word
    /// on when they leave can be trusted over DM's).
    raw_seen: bool,
    /// Fingers were on the pad at the last poll.
    fingers_down: bool,
    /// DM ended its interaction (fingers resting, or an abrupt stop it took
    /// for a lift) but the pad still has fingers on it: the gesture goes on,
    /// panning from the raw fingers, until they really leave.
    held: bool,
    held_recentered: bool,
}

unsafe extern "system" fn subclass_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, data: usize) -> LRESULT {
    const WM_TIMER: u32 = 0x113;
    const WM_MOUSEMOVE: u32 = 0x200;
    const WM_MOUSEWHEEL: u32 = 0x20A;
    const WM_MOUSEHWHEEL: u32 = 0x20E;
    const WM_POINTERUPDATE: u32 = 0x245;
    const WM_POINTERDOWN: u32 = 0x246;
    const WM_POINTERUP: u32 = 0x247;
    const WM_INPUT: u32 = 0x00FF;
    if msg == WM_INPUT && data != 0 {
        let hit = &*(data as *const Hit);
        if let Ok(mut r) = hit.raw.try_borrow_mut() {
            r.on_input(lp);
        }
        // mid-gesture the pad's reports are what tell a real lift
        if hit.busy.get() {
            (hit.wake)();
        }
    }
    if data != 0
        && matches!(msg, WM_TIMER | WM_MOUSEMOVE | WM_MOUSEWHEEL | WM_MOUSEHWHEEL | WM_POINTERUPDATE | WM_POINTERDOWN | WM_POINTERUP | DM_POINTERHITTEST)
    {
        let hit = &*(data as *const Hit);
        match msg {
            WM_POINTERUPDATE | WM_POINTERDOWN | WM_POINTERUP => {
                let mut ty = POINTER_INPUT_TYPE::default();
                if GetPointerType((wp.0 & 0xffff) as u32, &mut ty).is_ok() && (ty == PT_TOUCH || ty == PT_PEN) {
                    hit.last_touch.set(Some(Instant::now()));
                    crate::saw_touch();
                    hit.set_on(false);
                }
            }
            WM_TIMER if wp.0 == TIMER_ID => {
                // the mouse / touchpad has been left alone: off, so the next
                // touchscreen gesture starts with DM out of the way
                if !hit.busy.get() && hit.last_act.get().elapsed() > IDLE_OFF {
                    hit.set_on(false);
                }
                return LRESULT(0);
            }
            WM_MOUSEMOVE | WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                // real mouse / touchpad input, not the mouse messages Windows
                // makes up from a finger (those would switch DM back on in
                // the middle of a touch gesture)
                let extra = GetMessageExtraInfo().0 as usize;
                let mut src = INPUT_MESSAGE_SOURCE::default();
                let from_touch = extra & 0xFFFF_FF00 == 0xFF51_5700
                    || (GetCurrentInputMessageSource(&mut src).is_ok() && (src.deviceType == IMDT_TOUCH || src.deviceType == IMDT_PEN))
                    || hit.last_touch.get().is_some_and(|t| t.elapsed() < Duration::from_millis(800));
                if !from_touch {
                    crate::saw_mouse();
                    hit.last_act.set(Instant::now());
                    hit.set_on(true);
                }
            }
            _ => hit.last_act.set(Instant::now()),
        }
    }
    if msg == DM_POINTERHITTEST && data != 0 {
        let hit = &*(data as *const Hit);
        let id = (wp.0 & 0xffff) as u32;
        let mut ty = POINTER_INPUT_TYPE::default();
        if hit.enabled.get() && GetPointerType(id, &mut ty).is_ok() && ty == PT_TOUCHPAD {
            let mut info = POINTER_INFO::default();
            if GetPointerInfo(id, &mut info).is_ok() {
                let mut p: POINT = info.ptPixelLocation;
                let _ = ScreenToClient(hit.hwnd, &mut p);
                hit.pos.set(Some((p.x, p.y)));
            }
            if hit.viewport.SetContact(id).is_ok() {
                hit.contact.set(true);
                (hit.wake)();
                return LRESULT(0);
            }
        }
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}

const TIMER_ID: usize = 0x7470_6964;
/// Points per mm of two-finger travel before any plain pan has shown DM's
/// own (content follows the fingers).
const DEFAULT_GAIN: f32 = 12.0;
const IDLE_OFF: Duration = Duration::from_millis(1500);

impl Hit {
    unsafe fn set_on(&self, on: bool) {
        if self.off.get() != on {
            return;
        }
        self.off.set(!on);
        if let Some(f) = std::env::var_os("TV_TOUCH_LOG") {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
                let _ = writeln!(f, "{:?} DM {}", Instant::now(), if on { "on" } else { "off" });
            }
        }
        if on {
            let _ = self.manager.Activate(self.hwnd);
            SetTimer(Some(self.hwnd), TIMER_ID, 500, None);
        } else {
            let _ = self.manager.Deactivate(self.hwnd);
            let _ = KillTimer(Some(self.hwnd), TIMER_ID);
        }
    }
}

impl TouchpadInput {
    /// Hooks the window. Call on the window's (UI) thread. `None` if
    /// DirectManipulation is unavailable; keep using wheel events then.
    pub fn install(hwnd: isize, wake: Box<dyn Fn() + Send + Sync>) -> Option<Self> {
        unsafe { Self::try_install(HWND(hwnd as *mut _), Arc::from(wake)).ok() }
    }

    unsafe fn try_install(hwnd: HWND, wake: Wake) -> windows::core::Result<Self> {
        // winit already initialised OLE (STA) on this thread; this is a no-op then.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let manager: IDirectManipulationManager = CoCreateInstance(&DirectManipulationManager, None, CLSCTX_INPROC_SERVER)?;
        let update: IDirectManipulationUpdateManager = manager.GetUpdateManager()?;
        let viewport: IDirectManipulationViewport =
            manager.CreateViewport(None::<&IDirectManipulationFrameInfoProvider>, hwnd)?;
        viewport.ActivateConfiguration(
            DIRECTMANIPULATION_CONFIGURATION_INTERACTION
                | DIRECTMANIPULATION_CONFIGURATION_TRANSLATION_X
                | DIRECTMANIPULATION_CONFIGURATION_TRANSLATION_Y
                | DIRECTMANIPULATION_CONFIGURATION_TRANSLATION_INERTIA
                // no rails: panning is free in every direction from the start
                | DIRECTMANIPULATION_CONFIGURATION_SCALING,
        )?;
        viewport.SetViewportOptions(DIRECTMANIPULATION_VIEWPORT_OPTIONS_MANUALUPDATE)?;
        let statuses = Arc::new(Mutex::new(Vec::new()));
        let handler: IDirectManipulationViewportEventHandler =
            Handler { statuses: statuses.clone(), wake: wake.clone() }.into();
        let cookie = viewport.AddEventHandler(Some(hwnd), &handler)?;
        let vr = RECT { left: 0, top: 0, right: VIEW as i32, bottom: VIEW as i32 };
        viewport.SetViewportRect(&vr)?;
        let content: IDirectManipulationContent = viewport.GetPrimaryContent()?;
        let cr = RECT { left: 0, top: 0, right: CONTENT as i32, bottom: CONTENT as i32 };
        content.SetContentRect(&cr)?;
        if let Ok(pc) = content.cast::<IDirectManipulationPrimaryContent>() {
            let _ = pc.SetZoomBoundaries(0.05, 20.0);
        }
        manager.Activate(hwnd)?;
        viewport.Enable()?;

        let hit = Box::new(Hit { hwnd, viewport: viewport.clone(), enabled: Cell::new(true), manager: manager.clone(), off: Cell::new(false), last_act: Cell::new(Instant::now()), last_touch: Cell::new(None), busy: Cell::new(false), pos: Cell::new(None), contact: Cell::new(false), raw: RefCell::new(Default::default()), wake });
        hit.raw.borrow_mut().register(hwnd);
        if !SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, &*hit as *const Hit as usize).as_bool() {
            let _ = viewport.RemoveEventHandler(cookie);
            let _ = manager.Deactivate(hwnd);
            return Err(windows::core::Error::from_thread());
        }
        let mut me = TouchpadInput {
            manager,
            update,
            viewport,
            content,
            cookie,
            hit,
            statuses,
            phase: Phase::Idle,
            was_off: false,
            last: (1.0, 0.0, 0.0),
            hist: Vec::new(),
            raw_last: None,
            tracker: Default::default(),
            pinched: false,
            cal: (0.0, 0.0),
            raw_seen: false,
            fingers_down: false,
            held: false,
            held_recentered: false,
        };
        me.recenter();
        SetTimer(Some(hwnd), TIMER_ID, 500, None);
        Ok(me)
    }

    /// While false, touchpad contacts are left to Windows (wheel messages),
    /// e.g. so egui scroll areas in other screens keep working.
    pub fn set_enabled(&self, on: bool) {
        self.hit.enabled.set(on);
    }

    /// Fingers are on the pad (or the gesture has not finished settling).
    pub fn active(&self) -> bool {
        self.phase != Phase::Idle
    }

    fn transform(&self) -> (f32, f32, f32) {
        let mut m = [0f32; 6];
        unsafe {
            let _ = self.content.GetContentTransform(&mut m);
        }
        (m[0], m[4], m[5])
    }

    /// Points per mm of finger travel (signed: the scroll direction).
    fn gain(&self) -> f32 {
        if self.cal.1 > 20.0 {
            (self.cal.0 / self.cal.1).clamp(-60.0, 60.0)
        } else {
            DEFAULT_GAIN
        }
    }

    /// Put the viewport back in the middle of the content at scale 1.
    fn recenter(&mut self) {
        let c = CONTENT * 0.5;
        let h = VIEW * 0.5;
        unsafe {
            let _ = self.viewport.ZoomToRect(c - h, c - h, c + h, c + h, false);
            let _ = self.update.Update(None::<&IDirectManipulationFrameInfoProvider>);
        }
        self.last = self.transform();
    }

    /// Call once per frame. Drains DM's state into events.
    pub fn poll(&mut self, pixels_per_point: f32) -> Vec<TpEvent> {
        let ppp = pixels_per_point.max(0.1);
        let mut out = Vec::new();
        // switched off for the touchscreen: a touchpad gesture cut off by it
        // ends here (DM won't report it any more), and the viewport starts
        // clean when it comes back
        if self.hit.off.get() {
            if self.phase != Phase::Idle {
                if self.phase == Phase::Running {
                    out.push(TpEvent::Lift { velocity: Vec2::ZERO });
                }
                out.push(TpEvent::End);
                self.phase = Phase::Idle;
                self.hist.clear();
            }
            self.hit.contact.set(false);
            self.was_off = true;
            return out;
        }
        if std::mem::take(&mut self.was_off) {
            self.recenter();
            if let Ok(mut s) = self.statuses.lock() {
                s.clear();
            }
        }
        unsafe {
            let _ = self.update.Update(None::<&IDirectManipulationFrameInfoProvider>);
        }
        let statuses: Vec<DIRECTMANIPULATION_STATUS> = self.statuses.lock().map(|mut s| s.drain(..).collect()).unwrap_or_default();
        let now = Instant::now();

        let begin = |me: &mut Self, out: &mut Vec<TpEvent>| {
            let (x, y) = me.hit.pos.get().unwrap_or((0, 0));
            out.push(TpEvent::Begin { pos: Pos2::new(x as f32 / ppp, y as f32 / ppp) });
            me.phase = Phase::Running;
            me.hist.clear();
            me.pinched = false;
            me.raw_last = None;
            me.tracker.reset();
            me.raw_seen = false;
            me.fingers_down = false;
            me.held = false;
            me.held_recentered = false;
        };

        for s in &statuses {
            if *s == DIRECTMANIPULATION_RUNNING && self.phase == Phase::Idle && self.hit.contact.get() {
                begin(self, &mut out);
            } else if *s == DIRECTMANIPULATION_RUNNING && self.held {
                // DM picked the resting fingers up again
                self.held = false;
                self.held_recentered = false;
                self.last = self.transform();
            }
        }
        // Fallback: a status callback missed but the viewport is moving.
        if self.phase == Phase::Idle && self.hit.contact.get() {
            if let Ok(s) = unsafe { self.viewport.GetStatus() } {
                if s == DIRECTMANIPULATION_RUNNING {
                    begin(self, &mut out);
                }
            }
        }

        if self.phase == Phase::Running {
            let (s, x, y) = self.transform();
            let (ls, lx, ly) = self.last;
            self.last = (s, x, y);
            let ratio = if ls.abs() > 1e-6 { s / ls } else { 1.0 };
            let pinching = (ratio - 1.0).abs() > 1e-4;
            // Pan = how the content point under the cursor (the pinch centre)
            // moved. A pure pinch about the cursor gives zero pan, so pinch and
            // two-finger pan mix freely in one gesture.
            let (cx, cy) = self.hit.pos.get().map(|(a, b)| (a as f32, b as f32)).unwrap_or((0.0, 0.0));
            let dm = if pinching {
                let k = s / ls;
                Vec2::new(k * (cx - lx) + x - cx, k * (cy - ly) + y - cy) / ppp
            } else {
                Vec2::new(x - lx, y - ly) / ppp
            };
            // the fingers' own movement (mm) and spread, from the pad's reports
            let fingers = self.hit.raw.try_borrow_mut().map(|mut r| r.fingers()).unwrap_or_default();
            self.fingers_down = !fingers.is_empty();
            self.raw_seen |= self.fingers_down;
            // TrackEngine's recognizer on the first two: pan and zoom blended
            // by how the fingers move now (circling stays a pan)
            let mut raw = None;
            if fingers.len() >= 2 {
                let two = [fingers[0], fingers[1]];
                let ids = vec![two[0].0, two[1].0];
                let c = [(two[0].1[0] + two[1].1[0]) / 2.0, (two[0].1[1] + two[1].1[1]) / 2.0];
                let cd = match &self.raw_last {
                    Some((lids, lc, _)) if *lids == ids => Some(Vec2::new(c[0] - lc[0], c[1] - lc[1])),
                    _ => None,
                };
                let (p, zl) = self.tracker.process(two, now, &crate::gesture::TUNING);
                raw = Some((Vec2::new(p[0], p[1]), zl, cd));
                self.raw_last = Some((ids, c, 0.0));
            } else {
                self.raw_last = None;
            }
            if pinching {
                // DM has locked into zooming: it reports no more movement
                self.pinched = true;
            }
            let raw_d = raw.and_then(|r| r.2);
            let (delta, ratio) = match raw {
                Some((p, zl, cd)) => {
                    // learn how DM maps finger travel to points from plain pans
                    if let Some(cd) = cd {
                        if !self.pinched && self.tracker.zoom_w < 0.1 && cd.length_sq() > 0.0 && dm != Vec2::ZERO {
                            self.cal.0 = self.cal.0 * 0.995 + dm.dot(cd);
                            self.cal.1 = self.cal.1 * 0.995 + cd.length_sq();
                        }
                    }
                    (p * self.gain(), zl.exp())
                }
                None => (dm, ratio),
            };
            let pinching = (ratio - 1.0).abs() > 1e-4;
            if let Some(f) = std::env::var_os("TV_TOUCH_LOG") {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
                    let _ = writeln!(
                        f,
                        "{:?} DM s={s:.4} ratio={ratio:.4} dm=({:.1},{:.1}) raw={:?} n={} gain={:.2} delta=({:.1},{:.1})",
                        now,
                        dm.x,
                        dm.y,
                        raw_d,
                        fingers.len(),
                        self.gain(),
                        delta.x,
                        delta.y
                    );
                }
            }
            if delta != Vec2::ZERO || pinching {
                out.push(TpEvent::Pan { delta, scale: ratio });
                self.hist.push((now, delta));
            }
            self.hist.retain(|(t, _)| now.duration_since(*t) < Duration::from_millis(300));
        }

        for s in &statuses {
            if *s == DIRECTMANIPULATION_INERTIA && self.phase == Phase::Running && self.raw_seen && self.fingers_down {
                // DM thinks they lifted (an abrupt stop) but they're still on the pad
                self.held = true;
                unsafe {
                    let _ = self.viewport.Stop();
                }
            } else if *s == DIRECTMANIPULATION_INERTIA && self.phase == Phase::Running {
                // Fingers lifted. We do our own momentum: stop DM's.
                out.push(TpEvent::Lift { velocity: crate::release_velocity(&self.hist, now, Duration::from_millis(80)) });
                self.phase = Phase::Lifted;
                unsafe {
                    let _ = self.viewport.Stop();
                }
            }
        }
        let settled = statuses.iter().any(|s| *s == DIRECTMANIPULATION_READY || *s == DIRECTMANIPULATION_ENABLED)
            || (self.phase != Phase::Idle
                && matches!(unsafe { self.viewport.GetStatus() }, Ok(s) if s == DIRECTMANIPULATION_READY || s == DIRECTMANIPULATION_ENABLED));
        if self.phase == Phase::Running && self.raw_seen && self.fingers_down && (settled || self.held) {
            // resting fingers: not a lift
            self.held = true;
            if settled && !self.held_recentered {
                self.held_recentered = true;
                self.recenter();
                if let Ok(mut s) = self.statuses.lock() {
                    s.clear();
                }
            }
        } else if self.phase == Phase::Running && self.held && !self.fingers_down {
            // the pad says they've really left now
            out.push(TpEvent::Lift { velocity: crate::release_velocity(&self.hist, now, Duration::from_millis(80)) });
            out.push(TpEvent::End);
            self.phase = Phase::Idle;
            self.hit.contact.set(false);
            self.held = false;
            self.hist.clear();
            self.recenter();
            if let Ok(mut s) = self.statuses.lock() {
                s.clear();
            }
        } else if settled && self.phase != Phase::Idle {
            if self.phase == Phase::Running {
                // Lifted without inertia (fingers stopped first).
                out.push(TpEvent::Lift { velocity: crate::release_velocity(&self.hist, now, Duration::from_millis(80)) });
            }
            out.push(TpEvent::End);
            self.phase = Phase::Idle;
            self.hit.contact.set(false);
            self.hist.clear();
            self.recenter();
            // recenter's own status changes are not a new gesture
            if let Ok(mut s) = self.statuses.lock() {
                s.clear();
            }
        }
        self.hit.busy.set(self.phase != Phase::Idle);
        out
    }
}

impl Drop for TouchpadInput {
    fn drop(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hit.hwnd), TIMER_ID);
            let _ = RemoveWindowSubclass(self.hit.hwnd, Some(subclass_proc), SUBCLASS_ID);
            let _ = self.viewport.RemoveEventHandler(self.cookie);
            let _ = self.viewport.Abandon();
            let _ = self.manager.Deactivate(self.hit.hwnd);
        }
    }
}

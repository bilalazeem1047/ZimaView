//! Minimal libmpv bindings, loaded at runtime from `libmpv-2.dll`.
//!
//! Loading at runtime (instead of linking an import lib) means the app still
//! starts when the DLL is missing; video just reports an error.

#![allow(dead_code)]

use libloading::Library;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::path::PathBuf;
use std::sync::OnceLock;

pub type Handle = c_void;
pub type RenderCtx = c_void;
pub type Callback = unsafe extern "C" fn(*mut c_void);

// mpv_format
pub const FORMAT_NONE: c_int = 0;
pub const FORMAT_STRING: c_int = 1;
pub const FORMAT_FLAG: c_int = 3;
pub const FORMAT_INT64: c_int = 4;
pub const FORMAT_DOUBLE: c_int = 5;

// mpv_event_id
pub const EVENT_NONE: c_int = 0;
pub const EVENT_SHUTDOWN: c_int = 1;
pub const EVENT_START_FILE: c_int = 6;
pub const EVENT_END_FILE: c_int = 7;
pub const EVENT_FILE_LOADED: c_int = 8;
pub const EVENT_VIDEO_RECONFIG: c_int = 17;
pub const EVENT_PLAYBACK_RESTART: c_int = 21;
pub const EVENT_PROPERTY_CHANGE: c_int = 22;

// mpv_end_file_reason
pub const END_FILE_REASON_ERROR: c_int = 4;

// mpv_render_param_type
pub const RENDER_PARAM_INVALID: c_int = 0;
pub const RENDER_PARAM_API_TYPE: c_int = 1;
pub const RENDER_PARAM_OPENGL_INIT_PARAMS: c_int = 2;
pub const RENDER_PARAM_OPENGL_FBO: c_int = 3;
pub const RENDER_PARAM_FLIP_Y: c_int = 4;
pub const RENDER_PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;

pub const RENDER_UPDATE_FRAME: u64 = 1;

#[repr(C)]
pub struct Event {
    pub event_id: c_int,
    pub error: c_int,
    pub reply_userdata: u64,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct EventProperty {
    pub name: *const c_char,
    pub format: c_int,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct EventEndFile {
    pub reason: c_int,
    pub error: c_int,
}

#[repr(C)]
pub struct RenderParam {
    pub ty: c_int,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct OpenGlInitParams {
    pub get_proc_address: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    pub get_proc_address_ctx: *mut c_void,
}

#[repr(C)]
pub struct OpenGlFbo {
    pub fbo: c_int,
    pub w: c_int,
    pub h: c_int,
    pub internal_format: c_int,
}

pub struct Api {
    _lib: Library,
    pub path: PathBuf,
    pub client_api_version: unsafe extern "C" fn() -> std::ffi::c_ulong,
    pub error_string: unsafe extern "C" fn(c_int) -> *const c_char,
    pub create: unsafe extern "C" fn() -> *mut Handle,
    pub initialize: unsafe extern "C" fn(*mut Handle) -> c_int,
    pub terminate_destroy: unsafe extern "C" fn(*mut Handle),
    pub set_option_string: unsafe extern "C" fn(*mut Handle, *const c_char, *const c_char) -> c_int,
    pub set_property: unsafe extern "C" fn(*mut Handle, *const c_char, c_int, *mut c_void) -> c_int,
    pub set_property_async: unsafe extern "C" fn(*mut Handle, u64, *const c_char, c_int, *mut c_void) -> c_int,
    pub set_property_string:
        unsafe extern "C" fn(*mut Handle, *const c_char, *const c_char) -> c_int,
    pub get_property: unsafe extern "C" fn(*mut Handle, *const c_char, c_int, *mut c_void) -> c_int,
    pub get_property_string: unsafe extern "C" fn(*mut Handle, *const c_char) -> *mut c_char,
    pub free: unsafe extern "C" fn(*mut c_void),
    pub command_async: unsafe extern "C" fn(*mut Handle, u64, *mut *const c_char) -> c_int,
    pub observe_property: unsafe extern "C" fn(*mut Handle, u64, *const c_char, c_int) -> c_int,
    pub wait_event: unsafe extern "C" fn(*mut Handle, f64) -> *mut Event,
    pub set_wakeup_callback: unsafe extern "C" fn(*mut Handle, Option<Callback>, *mut c_void),
    pub render_context_create:
        unsafe extern "C" fn(*mut *mut RenderCtx, *mut Handle, *mut RenderParam) -> c_int,
    pub render_context_set_update_callback:
        unsafe extern "C" fn(*mut RenderCtx, Option<Callback>, *mut c_void),
    pub render_context_update: unsafe extern "C" fn(*mut RenderCtx) -> u64,
    pub render_context_render: unsafe extern "C" fn(*mut RenderCtx, *mut RenderParam) -> c_int,
    pub render_context_report_swap: unsafe extern "C" fn(*mut RenderCtx),
    pub render_context_free: unsafe extern "C" fn(*mut RenderCtx),
}

impl Api {
    pub fn err(&self, code: c_int) -> String {
        unsafe {
            let p = (self.error_string)(code);
            if p.is_null() {
                format!("mpv error {code}")
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }
}

pub const DLL_NAME: &str = "libmpv-2.dll";

/// Places searched for libmpv, in order.
pub fn candidate_paths() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(p) = std::env::var_os("TV_MPV_DLL") {
        v.push(PathBuf::from(p));
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.to_path_buf()))
    {
        v.push(dir.join(DLL_NAME));
        v.push(dir.join("mpv").join(DLL_NAME));
    }
    v.push(PathBuf::from(DLL_NAME));
    v
}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

/// The process-wide libmpv API, loaded on first use.
pub fn api() -> Result<&'static Api, String> {
    API.get_or_init(load).as_ref().map_err(|e| e.clone())
}

fn load() -> Result<Api, String> {
    let mut errors = Vec::new();
    for path in candidate_paths() {
        if path.components().count() > 1 && !path.exists() {
            continue;
        }
        match unsafe { Library::new(&path) } {
            Ok(lib) => return unsafe { bind(lib, path) },
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }
    Err(format!("could not load {DLL_NAME} ({})", errors.join("; ")))
}

unsafe fn bind(lib: Library, path: PathBuf) -> Result<Api, String> {
    macro_rules! sym {
        ($name:literal) => {
            *lib.get(concat!($name, "\0").as_bytes())
                .map_err(|e| format!("{}: {e}", $name))?
        };
    }
    let api = Api {
        client_api_version: sym!("mpv_client_api_version"),
        error_string: sym!("mpv_error_string"),
        create: sym!("mpv_create"),
        initialize: sym!("mpv_initialize"),
        terminate_destroy: sym!("mpv_terminate_destroy"),
        set_option_string: sym!("mpv_set_option_string"),
        set_property: sym!("mpv_set_property"),
        set_property_async: sym!("mpv_set_property_async"),
        set_property_string: sym!("mpv_set_property_string"),
        get_property: sym!("mpv_get_property"),
        get_property_string: sym!("mpv_get_property_string"),
        free: sym!("mpv_free"),
        command_async: sym!("mpv_command_async"),
        observe_property: sym!("mpv_observe_property"),
        wait_event: sym!("mpv_wait_event"),
        set_wakeup_callback: sym!("mpv_set_wakeup_callback"),
        render_context_create: sym!("mpv_render_context_create"),
        render_context_set_update_callback: sym!("mpv_render_context_set_update_callback"),
        render_context_update: sym!("mpv_render_context_update"),
        render_context_render: sym!("mpv_render_context_render"),
        render_context_report_swap: sym!("mpv_render_context_report_swap"),
        render_context_free: sym!("mpv_render_context_free"),
        path,
        _lib: lib,
    };
    let ver = (api.client_api_version)();
    if (ver >> 16) < 2 {
        return Err(format!(
            "libmpv client API {}.{} is too old (need 2.x)",
            ver >> 16,
            ver & 0xffff
        ));
    }
    Ok(api)
}

/// OpenGL function loader handed to mpv (WGL on Windows).
pub unsafe extern "C" fn get_proc_address(_ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    #[cfg(windows)]
    {
        type WglGetProcAddress = unsafe extern "system" fn(*const c_char) -> *mut c_void;
        static GL: OnceLock<Option<(Library, WglGetProcAddress)>> = OnceLock::new();
        let gl = GL.get_or_init(|| unsafe {
            let lib = Library::new("opengl32.dll").ok()?;
            let f: WglGetProcAddress = *lib.get(b"wglGetProcAddress\0").ok()?;
            Some((lib, f))
        });
        let Some((lib, wgl)) = gl else {
            return std::ptr::null_mut();
        };
        let p = unsafe { wgl(name) };
        if !matches!(p as isize, -1..=3) {
            return p;
        }
        // GL 1.1 entry points are only exported by opengl32.dll itself.
        let bytes = unsafe { CStr::from_ptr(name) }.to_bytes_with_nul();
        match unsafe { lib.get::<*mut c_void>(bytes) } {
            Ok(s) => *s,
            Err(_) => std::ptr::null_mut(),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        std::ptr::null_mut()
    }
}

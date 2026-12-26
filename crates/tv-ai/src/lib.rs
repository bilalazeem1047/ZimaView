//! On-device AI for ZimaView. Nothing here runs by itself: the app calls
//! it only for a job the user started (Settings, or a selection's menu).
//!
//! - [`Runtime`]: ONNX Runtime loaded from `onnxruntime.dll` beside the
//!   exe, on the GPU through DirectML when it can (scans on the most
//!   powerful one there is), else on the CPU.
//! - [`clip`]: MobileCLIP2 image and text embeddings (semantic search).
//! - [`faces`]: SCRFD face detection and ArcFace face embeddings.
//! - [`store`]: the vectors, in `ai.db` next to the library.
//! - [`server`]: the helper process the scan models run in.

pub mod clip;
mod client;
pub mod faces;
pub mod ocr;
pub mod people;
pub mod server;
pub mod store;
pub mod vec;

use anyhow::{anyhow, Context};
pub(crate) use client::{ModelError, ScanSession};
#[doc(hidden)]
pub use client::{test_helper_pid, test_kill_helper};
use ort::session::builder::SessionBuilder;
use ort::session::Session;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Where the model files live: `<data>/models`.
pub fn models_dir(data: &Path) -> PathBuf {
    data.join("models")
}

/// The files each feature needs, relative to the models folder (the
/// runtime DLLs sit beside the exe instead).
pub const CLIP_FILES: &[&str] = &["clip/vision_model.onnx", "clip/text_model.onnx", "clip/preprocessor_config.json", "clip/tokenizer.json"];
pub const FACE_FILES: &[&str] = &["faces/det_10g.onnx", "faces/w600k_r50.onnx"];

/// The runtime DLLs, beside ZimaView.exe.
pub fn runtime_dll() -> Option<PathBuf> {
    // tests point at a runtime of their own
    if let Some(p) = std::env::var_os("TV_AI_ORT") {
        return Some(PathBuf::from(p));
    }
    Some(std::env::current_exe().ok()?.parent()?.join("onnxruntime.dll"))
}

/// The runtime DLLs get-models.ps1 puts beside the exe (both features need
/// them).
pub fn runtime_files() -> Vec<PathBuf> {
    let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) else { return Vec::new() };
    ["onnxruntime.dll", "DirectML.dll"].iter().map(|f| dir.join(f)).collect()
}

/// Which files of `files` are missing.
pub fn missing(models: &Path, files: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = files.iter().filter(|f| !models.join(f).is_file()).map(|f| f.to_string()).collect();
    if !runtime_dll().is_some_and(|p| p.is_file()) {
        out.insert(0, "onnxruntime.dll".into());
    }
    out
}

pub struct Runtime {
    env: ort::environment::Environment,
    /// Sessions run on the GPU (DirectML), else the CPU.
    gpu: bool,
}

static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

impl Runtime {
    /// Loads ONNX Runtime once per process (later calls get the same one).
    pub fn get() -> anyhow::Result<&'static Runtime> {
        RUNTIME
            .get_or_init(|| {
                let dll = runtime_dll().ok_or("can't find the app folder")?;
                if !dll.is_file() {
                    return Err("onnxruntime.dll is missing (run get-models.ps1)".to_string());
                }
                let env = ort::init_from(&dll).map_err(|e| e.to_string())?.with_name("ZimaView").build().map_err(|e| e.to_string())?;
                Ok(Runtime { env, gpu: true })
            })
            .as_ref()
            .map_err(|e| anyhow!("{e}"))
    }

    /// A model, on the GPU through DirectML when it can be, else on the CPU.
    /// On the screen's GPU (the first DXGI lists), which the app draws with
    /// anyway: DirectML's own default is the strongest, and a GPU switch
    /// (G-Helper) kills whatever process uses that one.
    pub fn session(&self, model: &Path) -> anyhow::Result<(Session, bool)> {
        if self.gpu {
            if let Ok(s) = self.dml(model, ort::ep::DirectML::default().with_device_id(0)) {
                return Ok((s, true));
            }
        }
        Ok((self.cpu(model)?, false))
    }

    /// A scan's model: on the strongest GPU that takes it, then as
    /// [`Runtime::session`]. Also the adapter, when one was picked.
    fn scan_session(&self, model: &Path) -> anyhow::Result<(Session, Option<Gpu>, bool)> {
        if self.gpu {
            for a in adapters() {
                if let Ok(s) = self.dml(model, ort::ep::DirectML::default().with_device_id(a.index)) {
                    return Ok((s, Some(a), true));
                }
            }
        }
        let (s, gpu) = self.session(model)?;
        Ok((s, None, gpu))
    }

    /// DirectML wants no memory pattern and one stream.
    fn dml(&self, model: &Path, ep: ort::ep::DirectML) -> anyhow::Result<Session> {
        let e = |e: ort::Error<SessionBuilder>| anyhow!(e.to_string());
        Session::builder(&self.env)
            .map_err(|e| anyhow!(e.to_string()))?
            .with_memory_pattern(false)
            .map_err(e)?
            .with_parallel_execution(false)
            .map_err(e)?
            .with_execution_providers([ep.build().error_on_failure()])
            .map_err(e)?
            .commit_from_file(model)
            .map_err(|e| anyhow!(e.to_string()))
    }

    fn cpu(&self, model: &Path) -> anyhow::Result<Session> {
        let e = |e: ort::Error<SessionBuilder>| anyhow!(e.to_string());
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
        Session::builder(&self.env)
            .map_err(|e| anyhow!(e.to_string()))?
            .with_intra_threads(threads)
            .map_err(e)?
            .commit_from_file(model)
            .map_err(|e| anyhow!(e.to_string()))
            .with_context(|| format!("loading {}", model.display()))
    }
}

/// A hardware graphics adapter.
#[derive(Clone, Debug)]
pub struct Gpu {
    pub name: String,
    pub luid: u64,
    /// DirectML's device id: the place in `EnumAdapters1` order.
    pub index: i32,
    /// Dedicated video memory, in bytes.
    pub vram: u64,
}

/// The GPUs there are now, strongest first (asked afresh each time: one can
/// be switched off or come back). Empty when DXGI won't say.
#[cfg(windows)]
pub fn adapters() -> Vec<Gpu> {
    dxgi_adapters().unwrap_or_default()
}

#[cfg(not(windows))]
pub fn adapters() -> Vec<Gpu> {
    Vec::new()
}

#[cfg(windows)]
fn dxgi_adapters() -> windows::core::Result<Vec<Gpu>> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory6, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE};
    let luid = |d: &DXGI_ADAPTER_DESC1| ((d.AdapterLuid.HighPart as u32 as u64) << 32) | d.AdapterLuid.LowPart as u64;
    unsafe {
        let f: IDXGIFactory6 = CreateDXGIFactory1()?;
        // the order DirectML counts in, which is not the preference order
        let mut order = Vec::new();
        while let Ok(a) = f.EnumAdapters1(order.len() as u32) {
            order.push(a.GetDesc1().ok().map(|d| luid(&d)));
        }
        let mut out: Vec<Gpu> = Vec::new();
        for i in 0.. {
            let Ok(a) = f.EnumAdapterByGpuPreference::<IDXGIAdapter1>(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE) else { break };
            let Ok(d) = a.GetDesc1() else { continue };
            let id = luid(&d);
            if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 || out.iter().any(|g| g.luid == id) {
                continue;
            }
            let Some(index) = order.iter().position(|&l| l == Some(id)) else { continue };
            let len = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
            out.push(Gpu { name: String::from_utf16_lossy(&d.Description[..len]), luid: id, index: index as i32, vram: d.DedicatedVideoMemory as u64 });
        }
        Ok(out)
    }
}

/// The error says the GPU was removed, hung, reset or had a driver fault
/// (DXGI_ERROR_DEVICE_*).
fn device_lost(msg: &str) -> bool {
    let m = msg.to_ascii_uppercase();
    ["887A0005", "887A0006", "887A0007", "887A0020"].iter().any(|c| m.contains(c))
}

/// A line in `<data>/scan-gpu.log` for a model at
/// `<data>/models/<feature>/<file>`. Failing to write it is no matter.
fn log_gpu(model: &Path, what: &str) {
    use std::io::Write;
    let (Some(models), Some(data)) = (model.ancestors().nth(2), model.ancestors().nth(3)) else { return };
    let name = model.strip_prefix(models).unwrap_or(model).to_string_lossy().replace('\\', "/");
    let path = data.join("scan-gpu.log");
    let full = std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024);
    let mut o = std::fs::OpenOptions::new();
    if full {
        o.write(true).truncate(true);
    } else {
        o.append(true);
    }
    if let Ok(mut f) = o.create(true).open(&path) {
        let _ = writeln!(f, "{} {name} {what}", now());
    }
}

/// Local date and time.
#[cfg(windows)]
fn now() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

#[cfg(not(windows))]
fn now() -> String {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0).to_string()
}

/// The name of a session's input or output (`i`-th).
pub(crate) fn input_name(s: &Session, i: usize) -> anyhow::Result<String> {
    s.inputs().get(i).map(|o| o.name().to_string()).ok_or_else(|| anyhow!("the model has no input {i}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_each_adapter_once() {
        let a = adapters();
        println!("adapters: {a:#?}");
        for (i, x) in a.iter().enumerate() {
            assert!(a[i + 1..].iter().all(|y| y.luid != x.luid && y.index != x.index), "{a:?}");
        }
    }

    #[test]
    fn knows_a_lost_device() {
        assert!(device_lost("DmlExecutionProvider: 887A0005 The GPU device instance has been suspended"));
        assert!(device_lost("HRESULT 0x887a0006"));
        assert!(device_lost("887a0007") && device_lost("887A0020"));
        assert!(!device_lost("Got invalid dimensions for input: index 0 Got: 32 Expected: 1"));
        assert!(!device_lost("887A0001"));
    }

    /// `TV_AI_ORT` and `TV_AI_MODELS` (a copy: the log goes beside it).
    #[test]
    #[ignore]
    fn scans_open_on_a_gpu() {
        let models = PathBuf::from(std::env::var_os("TV_AI_MODELS").expect("TV_AI_MODELS"));
        let grey = image::RgbImage::from_pixel(640, 640, image::Rgb([128, 128, 128]));
        let mut clip = clip::ClipImage::load(&models).unwrap();
        let v = clip.embed(&[grey.clone(), grey.clone()]).unwrap();
        assert_eq!(v.len(), 2);
        let mut det = faces::Detector::load(&models).unwrap();
        println!("faces in grey: {}", det.detect(&grey).unwrap().len());
        let rec = faces::Embedder::load(&models).unwrap();
        println!("gpu: clip {} det {} rec {}", clip.gpu, det.gpu, rec.gpu);
        print!("{}", std::fs::read_to_string(models.parent().unwrap().join("scan-gpu.log")).unwrap());
    }
}

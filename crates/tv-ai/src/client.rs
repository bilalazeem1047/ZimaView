//! A scan's session: the app's end of the helper in [`crate::server`]. One
//! helper for all scans of this process. When it dies, hangs or loses its
//! GPU it is started again and given the same input, so a scan goes on where
//! it was. If it won't work at all, the model runs here, on the
//! screen's GPU only.

use crate::server::{decode_reply, encode_request, hello, read_frame, run_model, write_frame, Out, Reply};
use crate::{device_lost, log_gpu, Runtime};
use anyhow::{anyhow, Context};
use ort::session::Session;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Failures in a row before a session gives up on the helper.
const TRIES: u32 = 5;
const HELLO_LIMIT: Duration = Duration::from_secs(30);
/// A model's first run in a helper (it opens then), and later ones.
const FIRST_LIMIT: Duration = Duration::from_secs(120);
const RUN_LIMIT: Duration = Duration::from_secs(60);

/// The model itself said no (not a helper or GPU that went away).
#[derive(Debug)]
pub(crate) struct ModelError(String);

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ModelError {}

/// A running helper. A thread does the pipe work, so a wait can time out.
struct Link {
    child: Arc<Mutex<Child>>,
    /// Dropping it closes the helper's stdin, which ends it.
    send: Sender<Arc<Vec<u8>>>,
    recv: Receiver<std::io::Result<Vec<u8>>>,
    /// Models that have run in it.
    ran: HashSet<PathBuf>,
}

/// The helper now running, outside the lock a run holds (for tests).
static LIVE: Mutex<Option<Arc<Mutex<Child>>>> = Mutex::new(None);

struct Shared {
    link: Option<Link>,
    /// Scan sessions there are; the helper goes with the last.
    users: usize,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { link: None, users: 0 });

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Link {
    fn start() -> anyhow::Result<Link> {
        let exe = match std::env::var_os("TV_AI_SERVER") {
            Some(p) => PathBuf::from(p),
            None => std::env::current_exe()?,
        };
        let mut cmd = Command::new(exe);
        cmd.arg("--scan-server").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
            cmd.creation_flags(0x0800_0000 | 0x0000_4000);
        }
        let mut child = cmd.spawn().context("starting the scan helper")?;
        let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
        let (send, requests) = channel::<Arc<Vec<u8>>>();
        let (replies, recv) = channel();
        // from here a failure drops the link, which ends the child
        let link = Link { child: Arc::new(Mutex::new(child)), send, recv, ran: HashSet::new() };
        let (mut stdin, mut stdout) = stdin.zip(stdout).context("no pipes to the scan helper")?;
        std::thread::Builder::new().name("scan-pipe".into()).spawn(move || {
            if replies.send(read_frame(&mut stdout)).is_err() {
                return;
            }
            for q in requests {
                let r = write_frame(&mut stdin, &q).and_then(|()| read_frame(&mut stdout));
                if replies.send(r).is_err() {
                    return;
                }
            }
        })?;
        // silent, gone already, or an app updated under this one
        if !matches!(link.recv.recv_timeout(HELLO_LIMIT), Ok(Ok(h)) if h == hello()) {
            link.kill();
            return Err(anyhow!("the scan helper didn't say hello"));
        }
        *lock(&LIVE) = Some(link.child.clone());
        Ok(link)
    }

    /// One request and its reply; None when the helper is no use any more.
    fn ask(&self, q: Arc<Vec<u8>>, limit: Duration) -> Option<Reply> {
        self.send.send(q).ok()?;
        decode_reply(&self.recv.recv_timeout(limit).ok()?.ok()?).ok()
    }

    /// Ends our own child, by its handle.
    fn kill(&self) {
        let mut c = lock(&self.child);
        let _ = c.kill();
        let _ = c.wait();
    }
}

impl Drop for Link {
    /// Stdin closes and the helper leaves by itself; one stuck in a driver
    /// is ended after a while.
    fn drop(&mut self) {
        let child = self.child.clone();
        lock(&LIVE).take_if(|c| Arc::ptr_eq(c, &child));
        if matches!(lock(&child).try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::spawn(move || {
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(10) {
                if !matches!(lock(&child).try_wait(), Ok(None)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let mut c = lock(&child);
            let _ = c.kill();
            let _ = c.wait();
        });
    }
}

/// What came of asking the helper.
enum Asked {
    Answered(Reply),
    /// It can't be used; the model runs in this process.
    GiveUp,
}

/// Sends `q` until a helper answers it, waiting 1, 2, 4 and 8 s between:
/// whatever kills a GPU's users cuts its power a moment later, so a quick
/// restart can land on that GPU again. `failed` is set if any try did.
fn ask(model: &Path, q: Vec<u8>, loads: bool, failed: &mut bool) -> Asked {
    let q = Arc::new(q);
    // held through the waits, so no other scan starts a helper meanwhile
    let mut shared = lock(&SHARED);
    for n in 0..TRIES {
        if n > 0 {
            std::thread::sleep(Duration::from_secs(1 << (n - 1)));
        }
        // taken out while in use: a link with a reply still due is never kept
        let mut link = match shared.link.take() {
            Some(l) => l,
            // never got going: no use trying again
            None => match Link::start() {
                Ok(l) => l,
                Err(_) => return Asked::GiveUp,
            },
        };
        let limit = if loads || !link.ran.contains(model) { FIRST_LIMIT } else { RUN_LIMIT };
        match link.ask(q.clone(), limit) {
            Some(r) if !r.lost => {
                if !loads && r.result.is_ok() {
                    link.ran.insert(model.to_path_buf());
                }
                shared.link = Some(link);
                return Asked::Answered(r);
            }
            _ => {
                link.kill();
                *failed = true;
            }
        }
    }
    Asked::GiveUp
}

/// A scan's session.
pub(crate) struct ScanSession {
    model: PathBuf,
    /// Set once the helper is given up: the model, in this process.
    local: Option<Session>,
    /// The adapter last logged.
    on: String,
    pub(crate) gpu: bool,
}

impl ScanSession {
    pub(crate) fn open(model: PathBuf) -> anyhow::Result<ScanSession> {
        lock(&SHARED).users += 1;
        let mut s = ScanSession { model, local: None, on: String::new(), gpu: false };
        s.exchange(None)?;
        Ok(s)
    }

    /// The model's outputs for its first input. An input is sent again until
    /// it has one answer; a [`ModelError`] comes back as it is.
    pub(crate) fn run(&mut self, shape: &[usize], data: &[f32]) -> anyhow::Result<Vec<Out>> {
        self.exchange(Some((shape, data)))
    }

    /// A run, or with no input a load.
    fn exchange(&mut self, input: Option<(&[usize], &[f32])>) -> anyhow::Result<Vec<Out>> {
        let mut failed = false;
        if self.local.is_none() {
            let path = self.model.to_str().context("the models folder's name isn't readable text")?;
            let q = encode_request(path, input);
            if let Asked::Answered(r) = ask(&self.model, q, input.is_none(), &mut failed) {
                if !r.on.is_empty() {
                    self.gpu = r.gpu;
                    self.moved(r.on, failed);
                }
                return r.result.map_err(|e| anyhow::Error::new(ModelError(e)));
            }
            self.open_local()?;
            self.moved(self.local_place(), failed);
        }
        let Some((shape, data)) = input else { return Ok(Vec::new()) };
        let s = self.local.as_mut().context("no session")?;
        match run_model(s, shape, data) {
            Ok(o) => Ok(o),
            // the GPU was reset: once more
            Err(e) if self.gpu && device_lost(&e) => {
                self.open_local()?;
                self.moved(self.local_place(), true);
                let s = self.local.as_mut().context("no session")?;
                run_model(s, shape, data).map_err(|e| anyhow!(e))
            }
            Err(e) => Err(anyhow::Error::new(ModelError(e))),
        }
    }

    fn open_local(&mut self) -> anyhow::Result<()> {
        // the old one first: it holds the old device
        self.local = None;
        // never a picked adapter in this process
        let (s, gpu) = Runtime::get()?.session(&self.model)?;
        (self.local, self.gpu) = (Some(s), gpu);
        Ok(())
    }

    fn local_place(&self) -> String {
        if self.gpu { "the screen's GPU" } else { "the CPU" }.into()
    }

    /// Logs where the model is, when that is news.
    fn moved(&mut self, to: String, failed: bool) {
        if self.on.is_empty() {
            log_gpu(&self.model, &format!("on {to}"));
        } else if failed || to != self.on {
            log_gpu(&self.model, &format!("lost {}, went on with {to}", self.on));
        }
        self.on = to;
    }
}

impl Drop for ScanSession {
    fn drop(&mut self) {
        let mut shared = lock(&SHARED);
        shared.users -= 1;
        if shared.users == 0 {
            shared.link = None;
        }
    }
}

/// For tests: the running helper's process id.
#[doc(hidden)]
pub fn test_helper_pid() -> Option<u32> {
    let c = lock(&LIVE).clone()?;
    let mut c = lock(&c);
    matches!(c.try_wait(), Ok(None)).then(|| c.id())
}

/// For tests: kills the running helper, as a GPU switch would.
#[doc(hidden)]
pub fn test_kill_helper() -> Option<u32> {
    let c = lock(&LIVE).clone()?;
    let mut c = lock(&c);
    if !matches!(c.try_wait(), Ok(None)) {
        return None;
    }
    c.kill().ok()?;
    c.wait().ok()?;
    Some(c.id())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Median of some runs, after one to warm up.
    fn time(mut f: impl FnMut()) -> Duration {
        f();
        let mut t: Vec<Duration> = (0..15)
            .map(|_| {
                let s = Instant::now();
                f();
                s.elapsed()
            })
            .collect();
        t.sort();
        t[t.len() / 2]
    }

    /// The helper's cost: the same model on the same adapter, through it and
    /// here. `TV_AI_ORT`, `TV_AI_MODELS` and a built scan_server example.
    #[test]
    #[ignore]
    fn times_the_helper() {
        let models = PathBuf::from(std::env::var_os("TV_AI_MODELS").expect("TV_AI_MODELS"));
        let exe = std::env::current_exe().unwrap();
        let server = exe.ancestors().map(|d| d.join("examples/scan_server.exe")).find(|p| p.is_file()).expect("build the scan_server example");
        std::env::set_var("TV_AI_SERVER", server);
        for (what, file, shape) in [("32-image batch", "clip/vision_model.onnx", [32, 3, 256, 256]), ("one detect", "faces/det_10g.onnx", [1, 3, 640, 640]), ("one fingerprint", "faces/w600k_r50.onnx", [1, 3, 112, 112])] {
            let data: Vec<f32> = (0..shape.iter().product::<usize>()).map(|i| (i % 255) as f32 / 255.0).collect();
            let model = models.join(file);
            let mut far = ScanSession::open(model.clone()).unwrap();
            let there = time(|| drop(far.run(&shape, &data).unwrap()));
            let (mut near, on, _) = Runtime::get().unwrap().scan_session(&model).unwrap();
            let here = time(|| drop(run_model(&mut near, &shape, &data).unwrap()));
            let on = on.map_or("default".into(), |a| a.name);
            assert_eq!(on, far.on);
            println!("{what}: helper {there:?}, in-process {here:?} ({:+.0}%) on {on}", (there.as_secs_f64() / here.as_secs_f64() - 1.0) * 100.0);
        }
    }
}

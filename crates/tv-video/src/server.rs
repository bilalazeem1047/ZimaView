//! Out-of-process frame grabbing. A crash inside libmpv/ffmpeg while
//! decoding some file (seen with hover previews) only takes down a helper
//! process, never the app: the client restarts it on the next request.
//!
//! The host exe runs [`run_frame_server`] when started with `--frame-server`.
//! Protocol: one request per line on stdin, `max_side \t seconds \t path`
//! (or `S \t short \t long_cap \t seconds \t path` for thumbnail sizing);
//! the reply on stdout is `width u32, height u32, len u32` (little endian)
//! then `len` RGBA bytes. `len = 0` means the grab failed.

use crate::{FrameGrabber, RgbaFrame};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// Serves frame requests on stdin/stdout until stdin closes.
pub fn run_frame_server(keyframes_only: bool) {
    let mut g = match FrameGrabber::new() {
        Ok(g) => g,
        Err(_) => return,
    };
    g.set_precise(!keyframes_only);
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { return };
        // "D <tab> path": the length in seconds as an f64 (NaN = unknown)
        if let Some(p) = line.strip_prefix("D\t") {
            let d = g.probe_duration(Path::new(p)).unwrap_or(f64::NAN);
            if out.write_all(&d.to_le_bytes()).is_err() || out.flush().is_err() {
                return;
            }
            continue;
        }
        // "S <tab> short <tab> long_cap <tab> seconds <tab> path": thumbnail-sized
        let r = if let Some(rest) = line.strip_prefix("S\t") {
            let mut it = rest.splitn(4, '\t');
            let (Some(s), Some(c), Some(t), Some(p)) = (it.next(), it.next(), it.next(), it.next())
            else {
                continue;
            };
            let (s, c) = (
                s.parse::<u32>().unwrap_or(256).max(1),
                c.parse::<u32>().unwrap_or(1024).max(1),
            );
            g.grab_short(Path::new(p), s, c, t.parse::<f64>().unwrap_or(0.0))
        } else {
            let mut it = line.splitn(3, '\t');
            let (Some(m), Some(t), Some(p)) = (it.next(), it.next(), it.next()) else {
                continue;
            };
            let max = m.parse::<u32>().ok().filter(|m| *m > 0);
            g.grab(Path::new(p), max, t.parse::<f64>().unwrap_or(0.0))
        };
        let ok = match r {
            Ok(f) => {
                out.write_all(&f.width.to_le_bytes()).is_ok()
                    && out.write_all(&f.height.to_le_bytes()).is_ok()
                    && out
                        .write_all(&(f.pixels.len() as u32).to_le_bytes())
                        .is_ok()
                    && out.write_all(&f.pixels).is_ok()
            }
            Err(_) => out.write_all(&[0u8; 12]).is_ok(),
        };
        if !ok || out.flush().is_err() {
            return;
        }
    }
}

/// Client side: a [`FrameGrabber`] running in a child process.
pub struct RemoteGrabber {
    keyframes_only: bool,
    child: Option<(Child, ChildStdin, BufReader<ChildStdout>)>,
}

impl RemoteGrabber {
    /// `keyframes_only`: seek to the nearest keyframe (fast, for previews).
    pub fn new(keyframes_only: bool) -> Self {
        Self {
            keyframes_only,
            child: None,
        }
    }

    fn spawn(&self) -> std::io::Result<(Child, ChildStdin, BufReader<ChildStdout>)> {
        let exe = std::env::current_exe()?;
        let mut cmd = Command::new(exe);
        cmd.arg(if self.keyframes_only {
            "--frame-server=fast"
        } else {
            "--frame-server"
        })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS: never steal time from playback
            cmd.creation_flags(0x0800_0000 | 0x0000_4000);
        }
        let mut c = cmd.spawn()?;
        let i = c.stdin.take().unwrap();
        let o = BufReader::new(c.stdout.take().unwrap());
        Ok((c, i, o))
    }

    pub fn grab(
        &mut self,
        path: &Path,
        max_side: Option<u32>,
        at_seconds: f64,
    ) -> Result<RgbaFrame, String> {
        self.call(path, &format!("{}\t{at_seconds:.3}", max_side.unwrap_or(0)))
    }

    /// Thumbnail-sized grab: short side `short` (never upscaled), long side
    /// at most `long_cap`, display rotation applied.
    pub fn grab_short(
        &mut self,
        path: &Path,
        short: u32,
        long_cap: u32,
        at_seconds: f64,
    ) -> Result<RgbaFrame, String> {
        self.call(path, &format!("S\t{short}\t{long_cap}\t{at_seconds:.3}"))
    }

    fn call(&mut self, path: &Path, head: &str) -> Result<RgbaFrame, String> {
        if self.child.is_none() {
            self.child = Some(self.spawn().map_err(|e| e.to_string())?);
        }
        let r = self.request(path, head);
        if r.is_err() {
            // the helper died (or the pipe broke): restart it next time
            if let Some((mut c, _, _)) = self.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
        r?
    }

    /// Length of a video in seconds (any format ffmpeg reads).
    pub fn duration(&mut self, path: &Path) -> Option<f64> {
        if self.child.is_none() {
            self.child = Some(self.spawn().ok()?);
        }
        let r = (|| -> Result<f64, String> {
            let (_, i, o) = self.child.as_mut().unwrap();
            let p = path.to_string_lossy();
            if p.contains('\n') {
                return Ok(f64::NAN);
            }
            writeln!(i, "D\t{p}").map_err(|e| e.to_string())?;
            i.flush().map_err(|e| e.to_string())?;
            let mut b = [0u8; 8];
            o.read_exact(&mut b).map_err(|e| e.to_string())?;
            Ok(f64::from_le_bytes(b))
        })();
        match r {
            Ok(d) => d.is_finite().then_some(d),
            Err(_) => {
                if let Some((mut c, _, _)) = self.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                None
            }
        }
    }

    /// Outer error: the helper is broken. Inner: this file failed.
    fn request(&mut self, path: &Path, head: &str) -> Result<Result<RgbaFrame, String>, String> {
        let (_, i, o) = self.child.as_mut().unwrap();
        let p = path.to_string_lossy();
        if p.contains('\n') {
            return Ok(Err("bad path".into()));
        }
        writeln!(i, "{head}\t{p}").map_err(|e| e.to_string())?;
        i.flush().map_err(|e| e.to_string())?;
        let mut h = [0u8; 12];
        o.read_exact(&mut h).map_err(|e| e.to_string())?;
        let w = u32::from_le_bytes(h[0..4].try_into().unwrap());
        let hh = u32::from_le_bytes(h[4..8].try_into().unwrap());
        let n = u32::from_le_bytes(h[8..12].try_into().unwrap()) as usize;
        if n == 0 {
            return Ok(Err("decode failed".into()));
        }
        if n != w as usize * hh as usize * 4 || n > 300 << 20 {
            return Err("bad reply".into());
        }
        let mut pixels = vec![0u8; n];
        o.read_exact(&mut pixels).map_err(|e| e.to_string())?;
        Ok(Ok(RgbaFrame {
            width: w,
            height: hh,
            pixels,
        }))
    }
}

impl Drop for RemoteGrabber {
    fn drop(&mut self) {
        if let Some((mut c, i, _)) = self.child.take() {
            drop(i); // EOF ends the server loop
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

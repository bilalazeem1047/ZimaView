//! The scan helper: the image, face finding and face fingerprint models run
//! in a process of their own, so the app's process never uses the GPU that a
//! switch (G-Helper) kills its users to turn off. The host exe runs
//! [`run_scan_server`] when started with `--scan-server`.
//!
//! Frames on stdin/stdout are `len u32` then `len` bytes, little endian.
//! First the server says hello (`TVSC`, version). Then one reply a request:
//! - request: `op u8` (load or run), model path; for a run also `ndim u8`,
//!   dims (i64), count (u32), f32 data (the model's first input).
//! - reply: `status u8`, `flags u8` (lost GPU, on a GPU), adapter name,
//!   then the outputs (count u32; each name, shape, data) or an error text.
//!
//! Text is `len u32` then UTF-8. Nothing else may write to stdout.

use crate::{adapters, device_lost, Gpu, Runtime};
use ort::session::Session;
use ort::value::TensorRef;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Raised when a frame's layout changes: an app updated under a running
/// process must not be talked to in the old one.
const VERSION: u8 = 1;
/// No frame is longer than this (a batch of 32 images is 25 MB).
const MAX_FRAME: usize = 256 << 20;
const MAX_DIMS: usize = 8;
const MAX_OUTPUTS: usize = 64;
const OP_LOAD: u8 = 0;
const OP_RUN: u8 = 1;
const LOST: u8 = 1;
const ON_GPU: u8 = 2;

/// One output of a model, owned.
#[derive(Debug, PartialEq)]
pub(crate) struct Out {
    pub name: String,
    pub shape: Vec<i64>,
    pub data: Vec<f32>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Request {
    pub model: PathBuf,
    /// Shape and data; None only loads the model.
    pub input: Option<(Vec<usize>, Vec<f32>)>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Reply {
    pub lost: bool,
    pub gpu: bool,
    /// The adapter the model is on (empty when it didn't open).
    pub on: String,
    pub result: Result<Vec<Out>, String>,
}

pub(crate) fn write_frame(w: &mut impl Write, body: &[u8]) -> io::Result<()> {
    if body.len() > MAX_FRAME {
        return Err(bad("frame too long"));
    }
    w.write_all(&(body.len() as u32).to_le_bytes())?;
    w.write_all(body)?;
    w.flush()
}

/// The next frame. Memory grows with what arrives, not with what the header
/// claims.
pub(crate) fn read_frame(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(bad("frame too long"));
    }
    let mut body = Vec::with_capacity(len.min(32 << 20));
    r.take(len as u64).read_to_end(&mut body)?;
    if body.len() != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(body)
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

pub(crate) fn hello() -> [u8; 5] {
    [b'T', b'V', b'S', b'C', VERSION]
}

fn put_u32(b: &mut Vec<u8>, v: usize) {
    b.extend_from_slice(&(v as u32).to_le_bytes());
}

fn put_str(b: &mut Vec<u8>, s: &str) {
    put_u32(b, s.len());
    b.extend_from_slice(s.as_bytes());
}

fn put_floats(b: &mut Vec<u8>, data: &[f32]) {
    put_u32(b, data.len());
    b.reserve(data.len() * 4);
    for v in data {
        b.extend_from_slice(&v.to_le_bytes());
    }
}

/// A request's bytes (`input` None: load only).
pub(crate) fn encode_request(model: &str, input: Option<(&[usize], &[f32])>) -> Vec<u8> {
    let mut b = vec![if input.is_some() { OP_RUN } else { OP_LOAD }];
    put_str(&mut b, model);
    if let Some((shape, data)) = input {
        b.push(shape.len() as u8);
        for &d in shape {
            b.extend_from_slice(&(d as i64).to_le_bytes());
        }
        put_floats(&mut b, data);
    }
    b
}

pub(crate) fn encode_reply(r: &Reply) -> Vec<u8> {
    let flags = if r.lost { LOST } else { 0 } | if r.gpu { ON_GPU } else { 0 };
    let mut b = vec![r.result.is_err() as u8, flags];
    put_str(&mut b, &r.on);
    match &r.result {
        Ok(outs) => {
            put_u32(&mut b, outs.len());
            for o in outs {
                put_str(&mut b, &o.name);
                b.push(o.shape.len() as u8);
                for d in &o.shape {
                    b.extend_from_slice(&d.to_le_bytes());
                }
                put_floats(&mut b, &o.data);
            }
        }
        Err(e) => put_str(&mut b, e),
    }
    b
}

/// Takes a frame apart; every length is checked against what is there.
struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if n > self.0.len() {
            return Err(bad("frame cut short"));
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> io::Result<usize> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(|_| bad("u32"))?) as usize)
    }
    fn str(&mut self) -> io::Result<String> {
        let n = self.u32()?;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| bad("text"))
    }
    fn dims(&mut self) -> io::Result<Vec<i64>> {
        let n = self.u8()? as usize;
        if n > MAX_DIMS {
            return Err(bad("too many dimensions"));
        }
        (0..n).map(|_| Ok(i64::from_le_bytes(self.take(8)?.try_into().map_err(|_| bad("i64"))?))).collect()
    }
    fn floats(&mut self) -> io::Result<Vec<f32>> {
        let n = self.u32()?;
        let bytes = self.take(n.checked_mul(4).ok_or_else(|| bad("too long"))?)?;
        Ok(bytes.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
    }
    fn end(&self) -> io::Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(bad("bytes left over"))
        }
    }
}

pub(crate) fn decode_request(body: &[u8]) -> io::Result<Request> {
    let mut c = Cursor(body);
    let op = c.u8()?;
    let model = PathBuf::from(c.str()?);
    let input = match op {
        OP_LOAD => None,
        OP_RUN => {
            let dims = c.dims()?;
            let data = c.floats()?;
            let shape: Vec<usize> = dims.iter().map(|&d| usize::try_from(d).map_err(|_| bad("negative size"))).collect::<io::Result<_>>()?;
            if shape.iter().try_fold(1usize, |a, &d| a.checked_mul(d)) != Some(data.len()) {
                return Err(bad("data doesn't fill the shape"));
            }
            Some((shape, data))
        }
        _ => return Err(bad("unknown request")),
    };
    c.end()?;
    Ok(Request { model, input })
}

pub(crate) fn decode_reply(body: &[u8]) -> io::Result<Reply> {
    let mut c = Cursor(body);
    let (status, flags) = (c.u8()?, c.u8()?);
    let on = c.str()?;
    let result = match status {
        0 => {
            let n = c.u32()?;
            if n > MAX_OUTPUTS {
                return Err(bad("too many outputs"));
            }
            let mut outs = Vec::with_capacity(n);
            for _ in 0..n {
                outs.push(Out { name: c.str()?, shape: c.dims()?, data: c.floats()? });
            }
            Ok(outs)
        }
        1 => Err(c.str()?),
        _ => return Err(bad("unknown status")),
    };
    c.end()?;
    Ok(Reply { lost: flags & LOST != 0, gpu: flags & ON_GPU != 0, on, result })
}

/// Runs a model on one input (its first), giving every output. Also what the
/// client does when it has to run a model itself.
pub(crate) fn run_model(s: &mut Session, shape: &[usize], data: &[f32]) -> Result<Vec<Out>, String> {
    let input = crate::input_name(s, 0).map_err(|e| e.to_string())?;
    let t = TensorRef::from_array_view((shape.to_vec(), data)).map_err(|e| e.to_string())?;
    let out = s.run(ort::inputs![input.as_str() => t]).map_err(|e| e.to_string())?;
    out.iter()
        .map(|(name, v)| {
            let (shape, data) = v.try_extract_tensor::<f32>().map_err(|e| e.to_string())?;
            Ok(Out { name: name.to_string(), shape: shape.to_vec(), data: data.to_vec() })
        })
        .collect()
}

/// A model held open, and where.
struct Open {
    s: Session,
    on: Option<Gpu>,
    gpu: bool,
}

impl Open {
    fn place(&self) -> String {
        match &self.on {
            Some(a) => a.name.clone(),
            None if self.gpu => "the screen's GPU".into(),
            None => "the CPU".into(),
        }
    }

    /// Whether this error came from the GPU going away.
    fn lost(&self, err: &str) -> bool {
        self.gpu && (device_lost(err) || self.on.as_ref().is_some_and(|on| !adapters().iter().any(|a| a.luid == on.luid)))
    }
}

fn answer(open: &mut HashMap<PathBuf, Open>, q: Request) -> Reply {
    let fail = |e: String| Reply { lost: device_lost(&e), gpu: false, on: String::new(), result: Err(e) };
    if !open.contains_key(&q.model) {
        match load(&q.model) {
            Ok(o) => {
                open.insert(q.model.clone(), o);
            }
            Err(e) => return fail(format!("{e:#}")),
        }
    }
    let Some(o) = open.get_mut(&q.model) else { return fail("no session".into()) };
    let result = match &q.input {
        Some((shape, data)) => run_model(&mut o.s, shape, data),
        None => Ok(Vec::new()),
    };
    let lost = result.as_ref().err().is_some_and(|e| o.lost(e));
    let reply = Reply { lost, gpu: o.gpu, on: o.place(), result };
    if lost {
        // the client starts a new process; don't use this one again
        open.remove(&q.model);
    }
    reply
}

fn load(model: &Path) -> anyhow::Result<Open> {
    let (s, on, gpu) = Runtime::get()?.scan_session(model)?;
    Ok(Open { s, on, gpu })
}

/// Serves scan requests on stdin/stdout until stdin closes.
pub fn run_scan_server() {
    let mut input = io::stdin().lock();
    let mut out = io::stdout().lock();
    if write_frame(&mut out, &hello()).is_err() {
        return;
    }
    let mut open = HashMap::new();
    // a frame that makes no sense ends it too: the client starts afresh
    while let Ok(q) = read_frame(&mut input).and_then(|b| decode_request(&b)) {
        if write_frame(&mut out, &encode_reply(&answer(&mut open, q))).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(body: &[u8]) -> Vec<u8> {
        let mut w = Vec::new();
        write_frame(&mut w, body).unwrap();
        read_frame(&mut w.as_slice()).unwrap()
    }

    #[test]
    fn requests_go_round() {
        let b = encode_request("C:/m/é.onnx", Some((&[1, 2], &[1.5, -2.0])));
        let q = decode_request(&framed(&b)).unwrap();
        assert_eq!(q, Request { model: "C:/m/é.onnx".into(), input: Some((vec![1, 2], vec![1.5, -2.0])) });
        let q = decode_request(&framed(&encode_request("m", None))).unwrap();
        assert_eq!(q, Request { model: "m".into(), input: None });
    }

    #[test]
    fn replies_go_round() {
        let outs = vec![Out { name: "a".into(), shape: vec![1, 2], data: vec![0.25, 4.0] }, Out { name: "empty".into(), shape: vec![0, 4], data: vec![] }];
        for r in [
            Reply { lost: false, gpu: true, on: "AMD".into(), result: Ok(outs) },
            Reply { lost: false, gpu: false, on: "the CPU".into(), result: Ok(vec![]) },
            Reply { lost: true, gpu: true, on: "NV".into(), result: Err("887A0005".into()) },
        ] {
            assert_eq!(decode_reply(&framed(&encode_reply(&r))).unwrap(), r);
        }
    }

    #[test]
    fn rejects_cut_and_absurd_frames() {
        // a header claiming 4 GB, and one claiming more than follows
        assert_eq!(read_frame(&mut [0xff; 8].as_slice()).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(read_frame(&mut [100, 0, 0, 0, 1, 2].as_slice()).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert!(read_frame(&mut [1, 0].as_slice()).is_err());
        let b = encode_request("m", Some((&[2], &[1.0, 2.0])));
        for n in 0..b.len() {
            assert!(decode_request(&b[..n]).is_err(), "{n}");
        }
        // a shape the data doesn't fill, one that overflows, a data count of 4 billion
        assert!(decode_request(&encode_request("m", Some((&[3], &[1.0])))).is_err());
        assert!(decode_request(&encode_request("m", Some((&[usize::MAX / 2, 8], &[])))).is_err());
        let mut huge = encode_request("m", Some((&[1], &[])));
        let n = huge.len();
        huge[n - 4..].fill(0xff);
        assert!(decode_request(&huge).is_err());
        let r = encode_reply(&Reply { lost: false, gpu: false, on: "x".into(), result: Ok(vec![Out { name: "a".into(), shape: vec![1], data: vec![1.0] }]) });
        for n in 0..r.len() {
            assert!(decode_reply(&r[..n]).is_err(), "{n}");
        }
        let mut many = vec![0, 0, 0, 0, 0, 0];
        many.extend([0xff; 4]);
        assert!(decode_reply(&many).is_err());
    }
}

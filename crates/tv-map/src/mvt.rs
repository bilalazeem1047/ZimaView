//! Minimal Mapbox Vector Tile decoder. Keeps only what the renderer needs.

use anyhow::{bail, Result};

#[derive(Clone, Debug)]
pub enum Val {
    Str(String),
    Num(f64),
    Bool(bool),
}

impl Val {
    pub fn as_str(&self) -> Option<&str> {
        if let Val::Str(s) = self { Some(s) } else { None }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Val::Num(n) => Some(*n),
            Val::Str(s) => s.parse().ok(),
            Val::Bool(b) => Some(*b as u8 as f64),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GeomType {
    Unknown,
    Point,
    Line,
    Polygon,
}

#[derive(Debug)]
pub struct Feature {
    pub kind: GeomType,
    /// (key index, value index) pairs into the layer tables
    pub tags: Vec<(u32, u32)>,
    /// Point: one ring per point (len 1). Line: each part. Polygon: each ring (closed implicitly).
    pub parts: Vec<Vec<[f32; 2]>>,
}

#[derive(Debug)]
pub struct Layer {
    pub name: String,
    pub extent: f32,
    pub keys: Vec<String>,
    pub values: Vec<Val>,
    pub features: Vec<Feature>,
}

impl Layer {
    pub fn get<'a>(&'a self, f: &Feature, key: &str) -> Option<&'a Val> {
        for &(k, v) in &f.tags {
            if self.keys.get(k as usize).map(|s| s.as_str()) == Some(key) {
                return self.values.get(v as usize);
            }
        }
        None
    }
    pub fn str<'a>(&'a self, f: &Feature, key: &str) -> Option<&'a str> {
        self.get(f, key).and_then(|v| v.as_str())
    }
    pub fn num(&self, f: &Feature, key: &str) -> Option<f64> {
        self.get(f, key).and_then(|v| v.as_f64())
    }
    /// `kind` in the current Protomaps schema, `pmap:kind` in older builds.
    pub fn kind<'a>(&'a self, f: &Feature) -> &'a str {
        self.str(f, "kind").or_else(|| self.str(f, "pmap:kind")).unwrap_or("")
    }
}

#[derive(Debug, Default)]
pub struct Tile {
    pub layers: Vec<Layer>,
}

impl Tile {
    pub fn layer(&self, name: &str) -> Option<&Layer> {
        self.layers.iter().find(|l| l.name == name)
    }
}

struct Pb<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Pb<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, p: 0 }
    }
    fn done(&self) -> bool {
        self.p >= self.b.len()
    }
    fn varint(&mut self) -> Result<u64> {
        let mut v = 0u64;
        let mut s = 0;
        loop {
            let Some(&byte) = self.b.get(self.p) else { bail!("truncated") };
            self.p += 1;
            v |= ((byte & 0x7f) as u64) << s;
            if byte & 0x80 == 0 {
                return Ok(v);
            }
            s += 7;
            if s > 63 {
                bail!("varint overflow");
            }
        }
    }
    fn key(&mut self) -> Result<(u32, u8)> {
        let k = self.varint()?;
        Ok(((k >> 3) as u32, (k & 7) as u8))
    }
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.varint()? as usize;
        if self.p + n > self.b.len() {
            bail!("truncated bytes");
        }
        let s = &self.b[self.p..self.p + n];
        self.p += n;
        Ok(s)
    }
    fn fixed(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.p + n > self.b.len() {
            bail!("truncated fixed");
        }
        let s = &self.b[self.p..self.p + n];
        self.p += n;
        Ok(s)
    }
    fn skip(&mut self, wt: u8) -> Result<()> {
        match wt {
            0 => {
                self.varint()?;
            }
            1 => {
                self.fixed(8)?;
            }
            2 => {
                self.bytes()?;
            }
            5 => {
                self.fixed(4)?;
            }
            _ => bail!("bad wire type {wt}"),
        }
        Ok(())
    }
    fn packed(&mut self) -> Result<Vec<u32>> {
        let mut sub = Pb::new(self.bytes()?);
        let mut out = Vec::new();
        while !sub.done() {
            out.push(sub.varint()? as u32);
        }
        Ok(out)
    }
}

fn zz(v: u32) -> i32 {
    ((v >> 1) as i32) ^ -((v & 1) as i32)
}

fn decode_value(b: &[u8]) -> Result<Val> {
    let mut pb = Pb::new(b);
    let mut out = Val::Num(0.0);
    while !pb.done() {
        let (f, wt) = pb.key()?;
        out = match (f, wt) {
            (1, 2) => Val::Str(String::from_utf8_lossy(pb.bytes()?).into_owned()),
            (2, 5) => Val::Num(f32::from_le_bytes(pb.fixed(4)?.try_into().unwrap()) as f64),
            (3, 1) => Val::Num(f64::from_le_bytes(pb.fixed(8)?.try_into().unwrap())),
            (4, 0) | (5, 0) => Val::Num(pb.varint()? as i64 as f64),
            (6, 0) => {
                let v = pb.varint()?;
                Val::Num((((v >> 1) as i64) ^ -((v & 1) as i64)) as f64)
            }
            (7, 0) => Val::Bool(pb.varint()? != 0),
            _ => {
                pb.skip(wt)?;
                continue;
            }
        };
    }
    Ok(out)
}

fn decode_geom(cmds: &[u32], kind: GeomType) -> Vec<Vec<[f32; 2]>> {
    let mut parts: Vec<Vec<[f32; 2]>> = Vec::new();
    let (mut x, mut y) = (0i32, 0i32);
    let mut i = 0;
    while i < cmds.len() {
        let c = cmds[i];
        i += 1;
        let id = c & 7;
        let count = (c >> 3) as usize;
        match id {
            1 => {
                for _ in 0..count {
                    if i + 1 >= cmds.len() {
                        return parts;
                    }
                    x += zz(cmds[i]);
                    y += zz(cmds[i + 1]);
                    i += 2;
                    parts.push(vec![[x as f32, y as f32]]);
                }
            }
            2 => {
                for _ in 0..count {
                    if i + 1 >= cmds.len() {
                        return parts;
                    }
                    x += zz(cmds[i]);
                    y += zz(cmds[i + 1]);
                    i += 2;
                    if let Some(p) = parts.last_mut() {
                        p.push([x as f32, y as f32]);
                    }
                }
            }
            7 => {}
            _ => return parts,
        }
    }
    let _ = kind;
    parts
}

fn decode_feature(b: &[u8]) -> Result<Feature> {
    let mut pb = Pb::new(b);
    let mut kind = GeomType::Unknown;
    let mut tags_raw = Vec::new();
    let mut geom = Vec::new();
    while !pb.done() {
        let (f, wt) = pb.key()?;
        match (f, wt) {
            (2, 2) => tags_raw = pb.packed()?,
            (3, 0) => {
                kind = match pb.varint()? {
                    1 => GeomType::Point,
                    2 => GeomType::Line,
                    3 => GeomType::Polygon,
                    _ => GeomType::Unknown,
                }
            }
            (4, 2) => geom = pb.packed()?,
            _ => pb.skip(wt)?,
        }
    }
    let tags = tags_raw.chunks_exact(2).map(|c| (c[0], c[1])).collect();
    Ok(Feature { kind, tags, parts: decode_geom(&geom, kind) })
}

fn decode_layer(b: &[u8]) -> Result<Layer> {
    let mut pb = Pb::new(b);
    let mut l = Layer { name: String::new(), extent: 4096.0, keys: vec![], values: vec![], features: vec![] };
    while !pb.done() {
        let (f, wt) = pb.key()?;
        match (f, wt) {
            (1, 2) => l.name = String::from_utf8_lossy(pb.bytes()?).into_owned(),
            (2, 2) => l.features.push(decode_feature(pb.bytes()?)?),
            (3, 2) => l.keys.push(String::from_utf8_lossy(pb.bytes()?).into_owned()),
            (4, 2) => l.values.push(decode_value(pb.bytes()?)?),
            (5, 0) => l.extent = pb.varint()? as f32,
            _ => pb.skip(wt)?,
        }
    }
    Ok(l)
}

pub fn decode(b: &[u8]) -> Result<Tile> {
    let mut pb = Pb::new(b);
    let mut t = Tile::default();
    while !pb.done() {
        let (f, wt) = pb.key()?;
        if f == 3 && wt == 2 {
            t.layers.push(decode_layer(pb.bytes()?)?);
        } else {
            pb.skip(wt)?;
        }
    }
    Ok(t)
}

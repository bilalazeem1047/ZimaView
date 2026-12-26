//! Minimal local PMTiles v3 reader (read-only, positioned reads, cached directories).

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct Header {
    pub root_off: u64,
    pub root_len: u64,
    pub meta_off: u64,
    pub meta_len: u64,
    pub leaf_off: u64,
    pub data_off: u64,
    pub internal_comp: u8,
    pub tile_comp: u8,
    pub tile_type: u8,
    pub min_zoom: u8,
    pub max_zoom: u8,
    /// lon/lat bounds in degrees: min_lon, min_lat, max_lon, max_lat
    pub bounds: [f64; 4],
}

#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub tile_id: u64,
    pub offset: u64,
    pub length: u32,
    pub run: u32,
}

pub struct Archive {
    pub path: PathBuf,
    pub header: Header,
    file: Mutex<File>,
    root: Vec<Entry>,
    leaves: Mutex<HashMap<u64, Arc<Vec<Entry>>>>,
}

pub(crate) fn rd_u64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
pub(crate) fn rd_i32(b: &[u8], o: usize) -> i32 {
    i32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn read_at(f: &File, off: u64, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < len {
            let n = f.seek_read(&mut buf[done..], off + done as u64)?;
            if n == 0 {
                bail!("short read");
            }
            done += n;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        f.read_exact_at(&mut buf, off)?;
    }
    Ok(buf)
}

pub fn decompress(comp: u8, data: Vec<u8>) -> Result<Vec<u8>> {
    match comp {
        0 | 1 => Ok(data),
        2 => {
            let mut out = Vec::with_capacity(data.len() * 3);
            flate2::read::GzDecoder::new(&data[..]).read_to_end(&mut out)?;
            Ok(out)
        }
        c => bail!("unsupported compression {c}"),
    }
}

fn varint(b: &[u8], p: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let byte = *b.get(*p).context("truncated varint")?;
        *p += 1;
        v |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Ok(v);
        }
        shift += 7;
        if shift > 63 {
            bail!("varint overflow");
        }
    }
}

pub fn parse_dir(b: &[u8]) -> Result<Vec<Entry>> {
    let mut p = 0;
    let n = varint(b, &mut p)? as usize;
    let mut e = vec![Entry { tile_id: 0, offset: 0, length: 0, run: 0 }; n];
    let mut last = 0u64;
    for x in e.iter_mut() {
        last += varint(b, &mut p)?;
        x.tile_id = last;
    }
    for x in e.iter_mut() {
        x.run = varint(b, &mut p)? as u32;
    }
    for x in e.iter_mut() {
        x.length = varint(b, &mut p)? as u32;
    }
    for i in 0..n {
        let v = varint(b, &mut p)?;
        e[i].offset = if v == 0 && i > 0 { e[i - 1].offset + e[i - 1].length as u64 } else { v.saturating_sub(1) };
    }
    Ok(e)
}

pub fn find(entries: &[Entry], id: u64) -> Option<Entry> {
    // last entry with tile_id <= id
    let idx = entries.partition_point(|e| e.tile_id <= id);
    if idx == 0 {
        return None;
    }
    let e = entries[idx - 1];
    if e.run == 0 {
        return Some(e); // leaf pointer
    }
    if id < e.tile_id + e.run as u64 {
        Some(e)
    } else {
        None
    }
}

pub fn zxy_to_id(z: u8, x: u32, y: u32) -> u64 {
    let acc: u64 = ((1u64 << (2 * z as u64)) - 1) / 3;
    let n: u64 = 1 << z;
    let (mut x, mut y) = (x as u64, y as u64);
    let mut d = 0u64;
    let mut s = n / 2;
    while s > 0 {
        let rx = ((x & s) > 0) as u64;
        let ry = ((y & s) > 0) as u64;
        d += s * s * ((3 * rx) ^ ry);
        if ry == 0 {
            if rx == 1 {
                x = s.wrapping_sub(1).wrapping_sub(x) & (s.wrapping_mul(2) - 1);
                y = s.wrapping_sub(1).wrapping_sub(y) & (s.wrapping_mul(2) - 1);
            }
            std::mem::swap(&mut x, &mut y);
        }
        s /= 2;
    }
    acc + d
}

impl Archive {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let h = read_at(&file, 0, 127)?;
        let header = Header::parse(&h).with_context(|| path.display().to_string())?;
        let raw = read_at(&file, header.root_off, header.root_len as usize)?;
        let root = parse_dir(&decompress(header.internal_comp, raw)?)?;
        Ok(Self { path: path.to_owned(), header, file: Mutex::new(file), root, leaves: Mutex::new(HashMap::new()) })
    }
}

impl Header {
    pub fn parse(h: &[u8]) -> Result<Self> {
        if h.len() < 127 || &h[0..7] != b"PMTiles" || h[7] != 3 {
            bail!("not a PMTiles v3 archive");
        }
        Ok(Header {
            root_off: rd_u64(h, 8),
            root_len: rd_u64(h, 16),
            meta_off: rd_u64(h, 24),
            meta_len: rd_u64(h, 32),
            leaf_off: rd_u64(h, 40),
            data_off: rd_u64(h, 56),
            internal_comp: h[97],
            tile_comp: h[98],
            tile_type: h[99],
            min_zoom: h[100],
            max_zoom: h[101],
            bounds: [
                rd_i32(h, 102) as f64 / 1e7,
                rd_i32(h, 106) as f64 / 1e7,
                rd_i32(h, 110) as f64 / 1e7,
                rd_i32(h, 114) as f64 / 1e7,
            ],
        })
    }
}

impl Archive {

    fn leaf(&self, off: u64, len: u32) -> Result<Arc<Vec<Entry>>> {
        if let Some(d) = self.leaves.lock().unwrap().get(&off) {
            return Ok(d.clone());
        }
        let raw = {
            let f = self.file.lock().unwrap();
            read_at(&f, self.header.leaf_off + off, len as usize)?
        };
        let d = Arc::new(parse_dir(&decompress(self.header.internal_comp, raw)?)?);
        let mut l = self.leaves.lock().unwrap();
        if l.len() > 4096 {
            l.clear();
        }
        l.insert(off, d.clone());
        Ok(d)
    }

    /// Raw (still tile-compressed) bytes of a tile, or None if absent.
    pub fn get_raw(&self, z: u8, x: u32, y: u32) -> Result<Option<Vec<u8>>> {
        if z < self.header.min_zoom || z > self.header.max_zoom {
            return Ok(None);
        }
        let id = zxy_to_id(z, x, y);
        let mut dir: Arc<Vec<Entry>> = Arc::new(Vec::new());
        let mut entries: &[Entry] = &self.root;
        for _ in 0..4 {
            let Some(e) = find(entries, id) else { return Ok(None) };
            if e.run > 0 {
                let f = self.file.lock().unwrap();
                return Ok(Some(read_at(&f, self.header.data_off + e.offset, e.length as usize)?));
            }
            dir = self.leaf(e.offset, e.length)?;
            entries = &dir;
        }
        let _ = dir;
        Ok(None)
    }

    /// Decompressed tile bytes (MVT protobuf for vector archives).
    pub fn get(&self, z: u8, x: u32, y: u32) -> Result<Option<Vec<u8>>> {
        match self.get_raw(z, x, y)? {
            Some(raw) => Ok(Some(decompress(self.header.tile_comp, raw)?)),
            None => Ok(None),
        }
    }

    pub fn metadata(&self) -> Result<String> {
        let f = self.file.lock().unwrap();
        let raw = read_at(&f, self.header.meta_off, self.header.meta_len as usize)?;
        drop(f);
        Ok(String::from_utf8_lossy(&decompress(self.header.internal_comp, raw)?).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::zxy_to_id;
    #[test]
    fn ids() {
        assert_eq!(zxy_to_id(0, 0, 0), 0);
        assert_eq!(zxy_to_id(1, 0, 0), 1);
        assert_eq!(zxy_to_id(1, 0, 1), 2);
        assert_eq!(zxy_to_id(1, 1, 1), 3);
        assert_eq!(zxy_to_id(1, 1, 0), 4);
        assert_eq!(zxy_to_id(2, 0, 0), 5);
    }
}

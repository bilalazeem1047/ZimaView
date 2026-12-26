//! What a photo's own EXIF says beyond its orientation and camera: where it
//! was taken (GPS), when, and how (ISO, aperture, shutter, focal length).
//! JPEG and HEIC, reading only the metadata at the head of the file.

use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exif {
    /// (lat, lon, altitude in metres)
    pub gps: Option<(f64, f64, Option<f64>)>,
    /// (the camera's local clock read as UTC, its UTC offset when written)
    pub time: Option<(i64, Option<i32>)>,
    pub iso: Option<u32>,
    pub f_number: Option<f64>,
    /// Shutter time as written (numerator, denominator) seconds.
    pub exposure: Option<(u32, u32)>,
    /// Real focal length, mm.
    pub focal: Option<f64>,
    /// 35 mm equivalent focal length, mm (what phones show).
    pub focal35: Option<u32>,
    pub lens: Option<String>,
    /// EXIF Orientation (5-8 turn the picture a quarter).
    pub orientation: Option<u32>,
}

impl Exif {
    /// "ISO 125  ·  f1.6  ·  1/84s", or what of it is known.
    pub fn exposure_text(&self) -> Option<String> {
        let mut v: Vec<String> = Vec::new();
        if let Some(i) = self.iso {
            v.push(format!("ISO {i}"));
        }
        if let Some(f) = self.f_number {
            v.push(format!("f{}", trim(f, 1)));
        }
        if let Some((n, d)) = self.exposure {
            let t = n as f64 / d as f64;
            v.push(if t >= 1.0 || n == 0 {
                format!("{}s", trim(t, 1))
            } else {
                format!("1/{}s", (1.0 / t).round() as u64)
            });
        }
        (!v.is_empty()).then(|| v.join("  ·  "))
    }

    /// "26mm" (the 35 mm equivalent when written, else the real length).
    pub fn focal_text(&self) -> Option<String> {
        if let Some(f) = self.focal35.filter(|f| *f > 0) {
            return Some(format!("{f}mm"));
        }
        let f = self.focal.filter(|f| *f > 0.0)?;
        Some(format!("{}mm", if f >= 10.0 { trim(f.round(), 0) } else { trim(f, 1) }))
    }
}

/// `v` with at most `dp` decimals, trailing zeros dropped: 1.6, 8, 2.2
fn trim(v: f64, dp: usize) -> String {
    let s = format!("{v:.dp$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

/// Reads a JPEG's or HEIC's EXIF (by its first bytes, not its name).
pub fn read(path: &Path) -> Option<Exif> {
    use std::io::Read;
    let mut head = [0u8; 12];
    let n = std::fs::File::open(path).ok()?.read(&mut head).ok()?;
    if n >= 2 && head[0] == 0xFF && head[1] == 0xD8 {
        let (b, base) = jpeg_tiff(path)?;
        return parse(&b, base);
    }
    if n >= 12 && &head[4..8] == b"ftyp" {
        let (b, base) = crate::heif_orient::exif_tiff(path)?;
        return parse(&b, base);
    }
    None
}

/// What search needs of a photo, from one open and only its headers.
#[derive(Debug, Default)]
pub struct Photo {
    /// Pixels as shown (upright).
    pub size: Option<(u32, u32)>,
    pub device: Option<String>,
    pub exif: Exif,
}

/// JPEG, PNG, GIF, WebP, HEIC / AVIF (by its first bytes, not its name).
pub fn photo(path: &Path) -> Photo {
    let mut out = Photo::default();
    let Ok(mut r) = Head::open(path) else { return out };
    // (what was read before a cut-off end is kept)
    let _ = sniff(&mut r, &mut out);
    // (HEIC's size already has its turn applied, `irot`)
    if out.exif.orientation.is_some_and(|o| (5..=8).contains(&o)) && r.buf.get(4..8) != Some(b"ftyp") {
        out.size = out.size.map(|(w, h)| (h, w));
    }
    out.size = out.size.filter(|(w, h)| *w > 0 && *h > 0);
    out
}

/// A file read through its first 64 KB, fetched in one go: nearly always
/// all that's needed. Anything past them is read from the file.
struct Head {
    f: std::fs::File,
    buf: Vec<u8>,
    pos: u64,
    len: u64,
}

impl Head {
    fn open(path: &Path) -> std::io::Result<Head> {
        use std::io::Read;
        let mut f = std::fs::File::open(path)?;
        let len = f.metadata()?.len();
        let mut buf = vec![0; len.min(64 * 1024) as usize];
        f.read_exact(&mut buf)?;
        Ok(Head { f, buf, pos: 0, len })
    }
}

impl std::io::Read for Head {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        use std::io::Seek;
        let n = if self.pos < self.buf.len() as u64 {
            let have = &self.buf[self.pos as usize..];
            let n = have.len().min(out.len());
            out[..n].copy_from_slice(&have[..n]);
            n
        } else {
            self.f.seek(std::io::SeekFrom::Start(self.pos))?;
            self.f.read(out)?
        };
        self.pos += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for Head {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::SeekFrom;
        let at = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.len.checked_add_signed(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
        };
        self.pos = at.ok_or(std::io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}

fn bytes<const N: usize>(r: &mut Head) -> Option<[u8; N]> {
    use std::io::Read;
    let mut b = [0u8; N];
    r.read_exact(&mut b).ok()?;
    Some(b)
}

/// The camera and exposure in an EXIF block.
fn take_exif(out: &mut Photo, b: &[u8], base: usize) {
    out.device = crate::jpeg_orient::tiff_camera(b, base);
    out.exif = parse(b, base).unwrap_or_default();
}

fn sniff(r: &mut Head, out: &mut Photo) -> Option<()> {
    use std::io::{Read, Seek, SeekFrom};
    let h: [u8; 12] = bytes(r)?;
    let le16 = |a: u8, b: u8| u16::from_le_bytes([a, b]) as u32;
    let le24 = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], 0]);
    if h.starts_with(&[0xFF, 0xD8]) {
        // segment by segment: EXIF, then the frame header with the size
        r.seek(SeekFrom::Start(2)).ok()?;
        loop {
            let [ff, mut marker] = bytes(r)?;
            if ff != 0xFF {
                return None;
            }
            while marker == 0xFF {
                [marker] = bytes(r)?;
            }
            if matches!(marker, 0x01 | 0xD0..=0xD7) {
                continue;
            }
            if matches!(marker, 0xD9 | 0xDA) {
                return Some(());
            }
            let len = (u16::from_be_bytes(bytes(r)?) as usize).checked_sub(2)?;
            if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                let s: [u8; 5] = bytes(r)?;
                out.size = Some((u16::from_be_bytes([s[3], s[4]]) as u32, u16::from_be_bytes([s[1], s[2]]) as u32));
                return Some(());
            }
            if marker == 0xE1 {
                let mut b = vec![0u8; len];
                r.read_exact(&mut b).ok()?;
                if b.starts_with(b"Exif\0\0") {
                    take_exif(out, &b, 6);
                }
            } else {
                r.seek(SeekFrom::Current(len as i64)).ok()?;
            }
        }
    } else if h.starts_with(b"\x89PNG\r\n\x1a\n") {
        r.seek(SeekFrom::Start(16)).ok()?;
        out.size = Some((u32::from_be_bytes(bytes(r)?), u32::from_be_bytes(bytes(r)?)));
    } else if h.starts_with(b"GIF8") {
        out.size = Some((le16(h[6], h[7]), le16(h[8], h[9])));
    } else if h.starts_with(b"RIFF") && &h[8..12] == b"WEBP" {
        let mut exif_flag = false;
        loop {
            let c: [u8; 8] = bytes(r)?;
            let len = u32::from_le_bytes([c[4], c[5], c[6], c[7]]) as usize;
            let mut read = 0;
            match &c[..4] {
                b"VP8X" => {
                    let p: [u8; 10] = bytes(r)?;
                    read = 10;
                    out.size = Some((le24(&p[4..7]) + 1, le24(&p[7..10]) + 1));
                    exif_flag = p[0] & 0x08 != 0;
                }
                b"VP8 " if out.size.is_none() => {
                    let p: [u8; 10] = bytes(r)?;
                    read = 10;
                    out.size = Some((le16(p[6], p[7]) & 0x3fff, le16(p[8], p[9]) & 0x3fff));
                }
                b"VP8L" if out.size.is_none() => {
                    let p: [u8; 5] = bytes(r)?;
                    read = 5;
                    let v = u32::from_le_bytes([p[1], p[2], p[3], p[4]]);
                    out.size = Some(((v & 0x3fff) + 1, ((v >> 14) & 0x3fff) + 1));
                }
                b"EXIF" if len <= 1 << 20 => {
                    let mut b = vec![0u8; len];
                    r.read_exact(&mut b).ok()?;
                    take_exif(out, &b, if b.starts_with(b"Exif\0\0") { 6 } else { 0 });
                    return Some(());
                }
                _ => {}
            }
            // EXIF comes after the picture: only walked to when there is one
            if out.size.is_some() && !exif_flag {
                return Some(());
            }
            r.seek(SeekFrom::Current((len + (len & 1) - read) as i64)).ok()?;
        }
    } else if &h[4..8] == b"ftyp" {
        let (size, exif) = crate::heif_orient::size_and_exif(r)?;
        out.size = size;
        if let Some((b, base)) = exif {
            take_exif(out, &b, base);
        }
    }
    Some(())
}

/// A JPEG's APP1 Exif block and where its TIFF header starts in it.
fn jpeg_tiff(path: &Path) -> Option<(Vec<u8>, usize)> {
    use std::io::Read;
    let mut b = Vec::new();
    std::fs::File::open(path).ok()?.take(256 * 1024).read_to_end(&mut b).ok()?;
    let mut i = 2;
    while i + 4 <= b.len() && b[i] == 0xFF {
        let marker = b[i + 1];
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        if marker == 0xE1 && b.get(i + 4..i + 10) == Some(b"Exif\0\0") {
            return Some((b, i + 10));
        }
        i += 2 + len;
    }
    None
}

struct T<'a> {
    b: &'a [u8],
    base: usize,
    le: bool,
}

impl T<'_> {
    fn u16(&self, off: usize) -> Option<u16> {
        let s = self.b.get(self.base + off..self.base + off + 2)?;
        Some(if self.le { u16::from_le_bytes([s[0], s[1]]) } else { u16::from_be_bytes([s[0], s[1]]) })
    }
    fn u32(&self, off: usize) -> Option<u32> {
        let s = self.b.get(self.base + off..self.base + off + 4)?;
        let a = [s[0], s[1], s[2], s[3]];
        Some(if self.le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) })
    }
    /// (type, count, offset of the value: inline in the entry when it fits)
    fn entry(&self, ifd: usize, tag: u16) -> Option<(u16, u32, usize)> {
        let n = self.u16(ifd)? as usize;
        (0..n.min(512)).find_map(|e| {
            let off = ifd + 2 + e * 12;
            if self.u16(off)? != tag {
                return None;
            }
            let (ty, count) = (self.u16(off + 2)?, self.u32(off + 4)?);
            let size = match ty {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                4 | 9 | 11 => 4,
                5 | 10 | 12 => 8,
                _ => return None,
            } * count as usize;
            let at = if size <= 4 { off + 8 } else { self.u32(off + 8)? as usize };
            Some((ty, count, at))
        })
    }
    fn rational(&self, at: usize, k: usize) -> Option<(u32, u32)> {
        Some((self.u32(at + k * 8)?, self.u32(at + k * 8 + 4)?))
    }
    fn real(&self, ifd: usize, tag: u16) -> Option<f64> {
        let (ty, count, at) = self.entry(ifd, tag)?;
        if !matches!(ty, 5 | 10) || count < 1 {
            return None;
        }
        let (n, d) = self.rational(at, 0)?;
        let (n, d) = if ty == 10 { (n as i32 as f64, d as i32 as f64) } else { (n as f64, d as f64) };
        (d != 0.0).then(|| n / d)
    }
    fn int(&self, ifd: usize, tag: u16) -> Option<u32> {
        let (ty, count, at) = self.entry(ifd, tag)?;
        if count < 1 {
            return None;
        }
        match ty {
            1 | 7 => self.b.get(self.base + at).map(|v| *v as u32),
            3 => self.u16(at).map(u32::from),
            4 => self.u32(at),
            _ => None,
        }
    }
    fn ascii(&self, ifd: usize, tag: u16) -> Option<String> {
        let (ty, count, at) = self.entry(ifd, tag)?;
        if ty != 2 {
            return None;
        }
        let raw = self.b.get(self.base + at..self.base + at + count as usize)?;
        let s = String::from_utf8_lossy(raw).trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string();
        (!s.is_empty()).then_some(s)
    }
}

/// The EXIF in `b` whose TIFF header starts at `base`.
pub fn parse(b: &[u8], base: usize) -> Option<Exif> {
    let le = match b.get(base..base + 2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let t = T { b, base, le };
    let ifd0 = t.u32(4)? as usize;
    let mut out = Exif::default();
    let ptr = |tag: u16| t.int(ifd0, tag).map(|o| o as usize);

    if let Some(g) = ptr(0x8825) {
        let deg = |tag: u16| -> Option<f64> {
            let (ty, count, at) = t.entry(g, tag)?;
            if ty != 5 || count < 3 {
                return None;
            }
            let mut v = 0.0;
            for (k, div) in [1.0, 60.0, 3600.0].into_iter().enumerate() {
                let (n, d) = t.rational(at, k)?;
                if d != 0 {
                    v += n as f64 / d as f64 / div;
                }
            }
            Some(v)
        };
        let lat = deg(2).map(|v| if t.ascii(g, 1).is_some_and(|r| r.starts_with(['S', 's'])) { -v } else { v });
        let lon = deg(4).map(|v| if t.ascii(g, 3).is_some_and(|r| r.starts_with(['W', 'w'])) { -v } else { v });
        if let (Some(la), Some(lo)) = (lat, lon) {
            // (0, 0): a phone that had no fix yet
            if (la != 0.0 || lo != 0.0) && (-90.0..=90.0).contains(&la) && (-180.0..=180.0).contains(&lo) {
                let alt = t.real(g, 6).map(|a| if t.int(g, 5) == Some(1) { -a } else { a });
                out.gps = Some((la, lo, alt));
            }
        }
    }

    let ex = ptr(0x8769);
    let when = |ifd: usize, tag: u16| t.ascii(ifd, tag).and_then(|s| crate::jpeg_orient::parse_exif_time(s.get(..19)?));
    let zone = |ifd: usize, tag: u16| t.ascii(ifd, tag).and_then(|s| crate::jpeg_orient::parse_offset(&s));
    let original = ex.and_then(|e| when(e, 0x9003));
    let off = ex.and_then(|e| if original.is_some() { zone(e, 0x9011) } else { None }).or_else(|| ex.and_then(|e| zone(e, 0x9010)));
    if let Some(local) = original.or_else(|| when(ifd0, 0x0132)) {
        out.time = Some((local, off));
    }
    if let Some(e) = ex {
        out.iso = t.int(e, 0x8827).filter(|v| *v > 0);
        out.f_number = t.real(e, 0x829D).filter(|v| *v > 0.0 && *v < 1000.0);
        out.exposure = t.entry(e, 0x829A).filter(|x| x.0 == 5).and_then(|(_, _, at)| t.rational(at, 0)).filter(|(_, d)| *d != 0);
        out.focal = t.real(e, 0x920A).filter(|v| *v > 0.0 && *v < 10_000.0);
        out.focal35 = t.int(e, 0xA405).filter(|v| *v > 0);
        out.lens = t.ascii(e, 0xA434);
    }
    out.orientation = t.int(ifd0, 0x0112);
    Some(out)
}

/// The device for a file that names none: this PC for what its own camera
/// saved (anything under a "Camera Roll" folder).
pub fn fallback_device(p: &Path) -> Option<String> {
    p.parent()?.components().any(|c| c.as_os_str().eq_ignore_ascii_case("Camera Roll")).then(this_pc)?
}

/// This PC's name, as Settings > System > About shows it.
pub fn this_pc() -> Option<String> {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        #[cfg(windows)]
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetComputerNameExW(kind: i32, buf: *mut u16, size: *mut u32) -> i32;
            }
            let mut buf = [0u16; 256];
            let mut n = buf.len() as u32;
            // ComputerNamePhysicalDnsHostname: the name as typed (not upper-cased)
            if unsafe { GetComputerNameExW(5, buf.as_mut_ptr(), &mut n) } != 0 {
                let s = String::from_utf16_lossy(&buf[..n as usize]);
                if !s.trim().is_empty() {
                    return Some(s.trim().to_string());
                }
            }
        }
        std::env::var("COMPUTERNAME").ok().filter(|s| !s.is_empty())
    })
    .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_roll_is_this_pc() {
        assert_eq!(fallback_device(Path::new(r"C:\Users\a\Pictures\Camera Roll\WIN_1.jpg")), this_pc());
        assert_eq!(fallback_device(Path::new(r"C:\Users\a\Pictures\camera roll\2026\WIN_1.jpg")), this_pc());
        assert_eq!(fallback_device(Path::new(r"C:\Users\a\Pictures\Other\WIN_1.jpg")), None);
    }

    /// A little-endian TIFF block: IFD0 with GPS and Exif pointers.
    fn sample() -> Vec<u8> {
        let mut b = b"II*\0".to_vec();
        b.extend_from_slice(&8u32.to_le_bytes());
        let entry = |b: &mut Vec<u8>, tag: u16, ty: u16, count: u32, val: u32| {
            b.extend_from_slice(&tag.to_le_bytes());
            b.extend_from_slice(&ty.to_le_bytes());
            b.extend_from_slice(&count.to_le_bytes());
            b.extend_from_slice(&val.to_le_bytes());
        };
        // IFD0 at 8: 2 entries, ends at 8 + 2 + 24 + 4 = 38
        let (gps, exif) = (38u32, 38 + 2 + 5 * 12 + 4);
        b.extend_from_slice(&2u16.to_le_bytes());
        entry(&mut b, 0x8825, 4, 1, gps);
        entry(&mut b, 0x8769, 4, 1, exif);
        b.extend_from_slice(&0u32.to_le_bytes());
        // GPS IFD: 5 entries; data after the Exif IFD
        let exif_end = exif + 2 + 5 * 12 + 4;
        let (lat, lon, alt) = (exif_end, exif_end + 24, exif_end + 48);
        b.extend_from_slice(&5u16.to_le_bytes());
        entry(&mut b, 1, 2, 2, u32::from_le_bytes(*b"N\0\0\0"));
        entry(&mut b, 2, 5, 3, lat);
        entry(&mut b, 3, 2, 2, u32::from_le_bytes(*b"W\0\0\0"));
        entry(&mut b, 4, 5, 3, lon);
        entry(&mut b, 6, 5, 1, alt);
        b.extend_from_slice(&0u32.to_le_bytes());
        // Exif IFD: ISO, f-number, shutter, focal, 35 mm focal
        let (fnum, shut, foc) = (alt + 8, alt + 16, alt + 24);
        b.extend_from_slice(&5u16.to_le_bytes());
        entry(&mut b, 0x8827, 3, 1, 125);
        entry(&mut b, 0x829D, 5, 1, fnum);
        entry(&mut b, 0x829A, 5, 1, shut);
        entry(&mut b, 0x920A, 5, 1, foc);
        entry(&mut b, 0xA405, 3, 1, 26);
        b.extend_from_slice(&0u32.to_le_bytes());
        let rat = |b: &mut Vec<u8>, n: u32, d: u32| {
            b.extend_from_slice(&n.to_le_bytes());
            b.extend_from_slice(&d.to_le_bytes());
        };
        // 24° 51' 36", 67° 0' 36", 12 m
        for (n, d) in [(24, 1), (51, 1), (36, 1), (67, 1), (0, 1), (36, 1), (12, 1), (16, 10), (1, 84), (6, 1)] {
            rat(&mut b, n, d);
        }
        b
    }

    #[test]
    fn reads_gps_and_exposure() {
        let e = parse(&sample(), 0).unwrap();
        let (la, lo, alt) = e.gps.unwrap();
        assert!((la - 24.86).abs() < 1e-9 && (lo + 67.01).abs() < 1e-9 && alt == Some(12.0));
        assert_eq!(e.exposure_text().as_deref(), Some("ISO 125  ·  f1.6  ·  1/84s"));
        assert_eq!(e.focal_text().as_deref(), Some("26mm"));
    }

    #[test]
    fn texts() {
        let e = Exif { exposure: Some((2, 1)), f_number: Some(8.0), focal: Some(4.2), ..Default::default() };
        assert_eq!(e.exposure_text().as_deref(), Some("f8  ·  2s"));
        assert_eq!(e.focal_text().as_deref(), Some("4.2mm"));
        assert_eq!(Exif::default().exposure_text(), None);
    }

    #[test]
    fn header_sizes() {
        let dir = std::env::temp_dir().join(format!("tv-photo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let of = |name: &str, b: &[u8]| {
            let p = dir.join(name);
            std::fs::write(&p, b).unwrap();
            photo(&p)
        };
        // SOI, an Exif APP1 turned a quarter, the frame header (40 x 20)
        let mut tiff = b"Exif\0\0II*\0\x08\0\0\0\x01\0".to_vec();
        tiff.extend_from_slice(&[0x12, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0]);
        let sof = [0xFF, 0xC0, 0, 11, 8, 0, 20, 0, 40, 1, 1, 0x11, 0];
        let mut jpg = vec![0xFF, 0xD8];
        jpg.extend_from_slice(&sof);
        assert_eq!(of("a.jpg", &jpg).size, Some((40, 20)));
        let mut turned = vec![0xFF, 0xD8, 0xFF, 0xE1, 0, tiff.len() as u8 + 2];
        turned.extend_from_slice(&tiff);
        turned.extend_from_slice(&sof);
        assert_eq!(of("b.jpg", &turned).size, Some((20, 40)));
        // a JPEG inside, whatever it's called
        assert_eq!(of("b.heic", &turned).size, Some((20, 40)));
        // the frame header past the first 64 KB
        let mut far = vec![0xFF, 0xD8];
        for _ in 0..3 {
            far.extend_from_slice(&[0xFF, 0xE2, 0x9C, 0x42]);
            far.extend_from_slice(&[0; 40_000]);
        }
        far.extend_from_slice(&sof);
        assert_eq!(of("far.jpg", &far).size, Some((40, 20)));
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&[0, 0, 1, 0, 0, 0, 0, 3, 8, 2, 0, 0, 0]);
        assert_eq!(of("c.png", &png).size, Some((256, 3)));
        assert_eq!(of("d.gif", b"GIF89a\x05\0\x07\0\0\0").size, Some((5, 7)));
        let webp = b"RIFF\x16\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0\x27\0\0\x13\0\0";
        assert_eq!(of("e.webp", webp).size, Some((40, 20)));
        assert_eq!(of("f.jpg", b"not a picture at all").size, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Prints what EXIF says for the files listed in $TV_EXIF_FILES (one
    /// path per line). Run with --ignored --nocapture.
    #[test]
    #[ignore]
    fn print_exif_for_files() {
        let Ok(list) = std::env::var("TV_EXIF_FILES") else { return };
        for line in std::fs::read_to_string(list).unwrap().lines() {
            let p = std::path::Path::new(line.trim());
            println!("{:?} {:?}", p.file_name().unwrap(), read(p));
            println!("{:?}", photo(p));
        }
    }
}

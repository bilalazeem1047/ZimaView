//! Synthetic files only, in temp folders.

use super::*;
use std::path::PathBuf;

const OLD_DATE: &str = "2019:03:04 05:06:07";
const OLD_ISO: &str = "2019-03-04T05:06:07";
const OLD_PLACE: &str = "+24.8601+067.0011";
/// The old `mvhd` time: recognisable bytes (year 2019).
const OLD_MOVIE: u32 = 0xD8AB_CDEF;

/// 2021-07-08 09:10:11 at +05:30.
const NEW: When = When { utc: 1_625_715_611, off: 19_800 };
const NEW_DATE: &str = "2021:07:08 09:10:11";
const PLACE: (f64, f64) = (-33.868812, -151.209345);

fn both() -> Change {
    Change { when: Some(NEW), place: Some(PLACE) }
}

fn ok(_: &Path) -> anyhow::Result<()> {
    Ok(())
}

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("tv-meta-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let p = self.0.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn has(b: &[u8], needle: &[u8]) -> bool {
    b.windows(needle.len()).any(|w| w == needle)
}

fn count(b: &[u8], needle: &[u8]) -> usize {
    b.windows(needle.len()).filter(|w| *w == needle).count()
}

/// The old position as EXIF rationals, in both byte orders.
fn old_rationals(le: bool) -> [Vec<u8>; 2] {
    let make = |v: [u32; 6]| v.iter().flat_map(|&n| if le { n.to_le_bytes() } else { n.to_be_bytes() }).collect::<Vec<u8>>();
    [make([24, 1, 51, 1, 361234, 10000]), make([67, 1, 3, 1, 987654, 10000])]
}

#[track_caller]
fn assert_gone(b: &[u8]) {
    for s in [OLD_DATE, OLD_ISO, OLD_PLACE, "2019:03:04", "20190304", "Old Town"] {
        assert!(!has(b, s.as_bytes()), "{s} is still there");
    }
    for le in [true, false] {
        for r in old_rationals(le) {
            assert!(!has(b, &r), "old coordinates are still there");
        }
    }
    assert!(!has(b, &OLD_MOVIE.to_be_bytes()), "old movie time is still there");
}

#[track_caller]
fn assert_read_back(p: &Path) {
    let (time, place) = read_back(p);
    assert_eq!(time, Some((NEW.utc, Some(NEW.off))));
    let g = place.unwrap();
    assert!((g.0 - PLACE.0).abs() < 1e-6 && (g.1 - PLACE.1).abs() < 1e-6, "{g:?}");
}

// ---- TIFF ----

type Tag = (u16, u16, u32, Vec<u8>);

struct Order(bool);

impl Order {
    fn w(&self, v: u16) -> [u8; 2] {
        if self.0 { v.to_le_bytes() } else { v.to_be_bytes() }
    }
    fn d(&self, v: u32) -> [u8; 4] {
        if self.0 { v.to_le_bytes() } else { v.to_be_bytes() }
    }
    fn text(&self, tag: u16, s: &str) -> Tag {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        (tag, 2, v.len() as u32, v)
    }
    fn long(&self, tag: u16, v: u32) -> Tag {
        (tag, 4, 1, self.d(v).to_vec())
    }
    /// An IFD written at `at`, its long values after it.
    fn ifd(&self, at: usize, tags: &[Tag], next: u32) -> Vec<u8> {
        let mut data_at = at + 2 + tags.len() * 12 + 4;
        let mut table = self.w(tags.len() as u16).to_vec();
        let mut data = Vec::new();
        for (tag, ty, n, v) in tags {
            table.extend(self.w(*tag));
            table.extend(self.w(*ty));
            table.extend(self.d(*n));
            if v.len() <= 4 {
                let mut inline = v.clone();
                inline.resize(4, 0);
                table.extend(inline);
            } else {
                table.extend(self.d(data_at as u32));
                data.extend_from_slice(v);
                if v.len() % 2 == 1 {
                    data.push(0);
                }
                data_at += v.len() + v.len() % 2;
            }
        }
        table.extend(self.d(next));
        table.extend(data);
        table
    }
}

const MAKER: &[u8] = b"MAKERNOTE\x01\x02\x03 with offsets of its own";

/// A camera-like block: dates, offsets, a MakerNote, GPS when `gps`, and a
/// thumbnail IFD with a date of its own.
fn tiff_block(le: bool, gps: bool) -> Vec<u8> {
    let o = Order(le);
    let mut b = if le { b"II\x2A\0".to_vec() } else { b"MM\0\x2A".to_vec() };
    b.extend(o.d(8));
    let ifd0 = |exif: u32, g: u32, next: u32| {
        let mut t = vec![o.text(0x010F, "Camera Co"), o.text(0x0132, OLD_DATE), o.long(0x8769, exif)];
        if gps {
            t.push(o.long(0x8825, g));
        }
        o.ifd(8, &t, next)
    };
    let exif_at = 8 + ifd0(0, 0, 0).len();
    let exif = o.ifd(
        exif_at,
        &[
            o.text(0x9003, OLD_DATE),
            o.text(0x9004, OLD_DATE),
            o.text(0x9011, "+03:00"),
            (0x927C, 7, MAKER.len() as u32, MAKER.to_vec()),
            o.text(0x9291, "123"),
        ],
        0,
    );
    let gps_at = exif_at + exif.len();
    let [lat, lon] = old_rationals(le);
    let g = if gps {
        o.ifd(
            gps_at,
            &[(0, 1, 4, vec![2, 3, 0, 0]), o.text(1, "N"), (2, 5, 3, lat), o.text(3, "E"), (4, 5, 3, lon), (6, 5, 1, [o.d(12), o.d(1)].concat()), o.text(0x1D, "2019:03:04")],
            0,
        )
    } else {
        Vec::new()
    };
    let ifd1_at = gps_at + g.len();
    let ifd1 = o.ifd(ifd1_at, &[o.text(0x0132, OLD_DATE)], 0);
    b.extend(ifd0(exif_at as u32, gps_at as u32, ifd1_at as u32));
    b.extend(exif);
    b.extend(g);
    b.extend(ifd1);
    b
}

/// Where the MakerNote's bytes are.
fn maker_at(b: &[u8]) -> usize {
    b.windows(MAKER.len()).position(|w| w == MAKER).unwrap()
}

#[track_caller]
fn assert_new(block: &[u8], date: bool, place: bool) {
    let (time, gps) = tiff::read(block);
    if date {
        assert_eq!(time, Some((NEW.utc + NEW.off as i64, Some(NEW.off))));
        assert_eq!(count(block, NEW_DATE.as_bytes()), 3);
    }
    if place {
        let g = gps.unwrap();
        assert!((g.0 - PLACE.0).abs() < 1e-6 && (g.1 - PLACE.1).abs() < 1e-6, "{g:?}");
    }
    // and the app's own reader agrees
    let e = crate::exif::parse(block, 0).unwrap();
    if date {
        assert_eq!(e.time, Some((NEW.utc + NEW.off as i64, Some(NEW.off))));
    }
    if place {
        assert!(e.gps.is_some());
    }
}

#[test]
fn exif_both_orders_with_and_without_gps() {
    for le in [true, false] {
        for gps in [true, false] {
            let old = tiff_block(le, gps);
            let new = tiff::edit(&old, &both()).unwrap();
            assert_new(&new, true, true);
            assert_gone(&new);
            assert!(!has(&new, b"123\0"), "sub-seconds stay");
            // nothing untouched moves
            assert_eq!(maker_at(&new), maker_at(&old));
            assert!(has(&new, b"Camera Co"));
            // a second edit over the first reuses the room
            let again = Change { when: Some(When { utc: 0, off: -36_000 }), place: Some((0.000001, -0.000002)) };
            let third = tiff::edit(&new, &again).unwrap();
            assert_eq!(third.len(), new.len());
            assert!(!has(&third, NEW_DATE.as_bytes()));
            let (time, g) = tiff::read(&third);
            assert_eq!(time, Some((-36_000, Some(-36_000))));
            let g = g.unwrap();
            assert!((g.0 - 0.000001).abs() < 1e-6 && (g.1 + 0.000002).abs() < 1e-6);
            assert_eq!(maker_at(&third), maker_at(&old));
        }
    }
}

#[test]
fn date_only_keeps_place_and_place_only_keeps_date() {
    for le in [true, false] {
        let old = tiff_block(le, true);
        let [lat, lon] = old_rationals(le);
        let d = tiff::edit(&old, &Change { when: Some(NEW), place: None }).unwrap();
        assert!(has(&d, &lat) && has(&d, &lon));
        assert!(!has(&d, b"2019:03:04"), "GPS date stamp or a copy stays");
        assert_new(&d, true, false);
        let p = tiff::edit(&old, &Change { when: None, place: Some(PLACE) }).unwrap();
        assert!(!has(&p, &lat) && !has(&p, &lon));
        assert!(has(&p, OLD_DATE.as_bytes()));
        assert_eq!(tiff::read(&p).0.unwrap().1, Some(10_800));
        assert_new(&p, false, true);
    }
}

#[test]
fn dates_before_1970_and_bad_values() {
    let w = When { utc: -1_000_000_000, off: 3600 };
    let b = tiff::edit(&tiff::empty(), &Change { when: Some(w), place: None }).unwrap();
    assert_eq!(tiff::read(&b).0, Some((w.utc + 3600, Some(3600))));
    let dir = Dir::new();
    let p = dir.file("a.jpg", &jpeg_file(Some(tiff_block(true, true))));
    let before = std::fs::read(&p).unwrap();
    for bad in [
        Change { when: Some(When { utc: i64::MAX, off: 0 }), place: None },
        Change { when: Some(When { utc: 0, off: 7 }), place: None },
        Change { when: None, place: Some((91.0, 0.0)) },
        Change { when: None, place: Some((f64::NAN, 0.0)) },
    ] {
        assert!(write_file(&p, &bad, &ok).is_err());
    }
    assert_eq!(std::fs::read(&p).unwrap(), before);
    assert_eq!(write_file(&p, &Change { when: Some(w), place: Some((-0.5, 0.25)) }, &ok).unwrap(), Embed::Written);
    assert_eq!(read_back(&p), (Some((w.utc, Some(3600))), Some((-0.5, 0.25))));
}

// ---- JPEG ----

fn seg(m: u8, body: &[u8]) -> Vec<u8> {
    let mut v = vec![0xFF, m];
    v.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
    v.extend_from_slice(body);
    v
}

const SCAN: &[u8] = &[0xFF, 0xDA, 0, 2, 0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56, 0xFF, 0xD9];

fn jpeg_file(tiff: Option<Vec<u8>>) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8];
    v.extend(seg(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0"));
    if let Some(t) = tiff {
        v.extend(seg(0xE1, &[b"Exif\0\0".to_vec(), t].concat()));
    }
    v.extend(seg(0xDB, &[0; 65]));
    v.extend_from_slice(SCAN);
    v
}

fn packet() -> String {
    format!(
        "<?xpacket begin='' id='x'?><x:xmpmeta xmlns:x='adobe:ns:meta/'><rdf:RDF xmlns:rdf='r'>\
<rdf:Description xmlns:exif='http://ns.adobe.com/exif/1.0/' xmlns:ph='http://ns.adobe.com/photoshop/1.0/' \
xmlns:xmp='http://ns.adobe.com/xap/1.0/' xmlns:GCamera='g' GCamera:MotionPhoto='1' xmp:Rating='5' \
exif:DateTimeOriginal='{OLD_ISO}' exif:GPSLatitude='24,51.6N' exif:GPSLongitude=\"67,3.9E\" ph:City='Old Town'>\
<xmp:CreateDate>{OLD_ISO}</xmp:CreateDate><ph:DateCreated><rdf:Seq><rdf:li>{OLD_ISO}</rdf:li></rdf:Seq></ph:DateCreated>\
<Iptc4xmpExt:LocationShown><rdf:Bag><rdf:li>Old Town</rdf:li></rdf:Bag></Iptc4xmpExt:LocationShown>\
<exif:GPSAltitude/><GCamera:MicroVideoOffset>42</GCamera:MicroVideoOffset></rdf:Description></rdf:RDF></x:xmpmeta><?xpacket end='w'?>"
    )
}

#[track_caller]
fn assert_xmp_kept(b: &[u8]) {
    for s in ["GCamera:MotionPhoto='1'", "xmp:Rating='5'", "<GCamera:MicroVideoOffset>42</GCamera:MicroVideoOffset>"] {
        assert!(has(b, s.as_bytes()), "{s} was lost");
    }
    assert!(!has(b, b"24,51.6N") && !has(b, b"67,3.9E") && !has(b, b"LocationShown"));
}

fn irb() -> Vec<u8> {
    let mut iptc = Vec::new();
    for (ds, v) in [(55u8, "20190304"), (60, "050607+0300"), (90, "Old Town"), (101, "Old Town"), (25, "keyword")] {
        iptc.extend([0x1C, 2, ds]);
        iptc.extend((v.len() as u16).to_be_bytes());
        iptc.extend(v.as_bytes());
    }
    let block = |id: u16, data: &[u8]| {
        let mut v = b"8BIM".to_vec();
        v.extend(id.to_be_bytes());
        v.extend([0, 0]);
        v.extend((data.len() as u32).to_be_bytes());
        v.extend(data);
        if data.len() % 2 == 1 {
            v.push(0);
        }
        v
    };
    [block(0x0404, &iptc), block(0x0425, &xmp::md5(&iptc))].concat()
}

#[test]
fn md5_is_md5() {
    let hex = |b: &[u8]| xmp::md5(b).iter().map(|c| format!("{c:02x}")).collect::<String>();
    assert_eq!(hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(hex(b"The quick brown fox jumps over the lazy dog"), "9e107d9d372bb6826bd81d3542a419d6");
}

/// MPF APP2 for a primary of `primary` bytes and a second picture `off`
/// bytes past the MPF header.
fn mpf(primary: u32, second: u32, off: u32) -> Vec<u8> {
    let o = Order(false);
    let mut entries = Vec::new();
    for (size, at) in [(primary, 0), (second, off)] {
        entries.extend(o.d(0));
        entries.extend(o.d(size));
        entries.extend(o.d(at));
        entries.extend([0; 4]);
    }
    let mut t = b"MPF\0MM\0\x2A\0\0\0\x08".to_vec();
    t.extend(o.ifd(8, &[(0xB002, 7, 32, entries)], 0));
    seg(0xE2, &t)
}

/// Where MPF says the two pictures are: (primary size, second's offset in the file).
fn mpf_read(b: &[u8]) -> (u32, usize) {
    let header = b.windows(4).position(|w| w == b"MPF\0").unwrap() + 4;
    let t = &b[header..];
    let at = u32::from_be_bytes(t[18..22].try_into().unwrap()) as usize;
    let word = |i: usize| u32::from_be_bytes(t[at + i..at + i + 4].try_into().unwrap());
    (word(4), header + word(24) as usize)
}

/// A Motion Photo with everything: EXIF, XMP, extended XMP, IPTC, MPF, a
/// second picture with its own EXIF, a video and Samsung's time.
fn motion_photo(exif: bool) -> (Vec<u8>, usize) {
    let second = jpeg_file(Some(tiff_block(false, true)));
    let video = mp4(&Mp4::default());
    let extended = format!("<x:xmpmeta xmlns:x='adobe:ns:meta/'><a xmlns:exif='http://ns.adobe.com/exif/1.0/' exif:DateTimeOriginal='{OLD_ISO}' keep='yes'/></x:xmpmeta>");
    let guid: String = xmp::md5(extended.as_bytes()).iter().map(|c| format!("{c:02X}")).collect();
    let (one, two) = extended.split_at(100);
    let ext = |data: &str, at: usize| {
        let mut v = b"http://ns.adobe.com/xmp/extension/\0".to_vec();
        v.extend(guid.as_bytes());
        v.extend((extended.len() as u32).to_be_bytes());
        v.extend((at as u32).to_be_bytes());
        v.extend(data.as_bytes());
        seg(0xE1, &v)
    };
    let std_xmp = format!("http://ns.adobe.com/xap/1.0/\0{}<h xmpNote:HasExtendedXMP='{guid}'/>", packet());
    let build = |m: Vec<u8>| {
        let mut v = vec![0xFF, 0xD8];
        v.extend(seg(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0"));
        if exif {
            v.extend(seg(0xE1, &[b"Exif\0\0".to_vec(), tiff_block(true, true)].concat()));
        }
        let mpf_at = v.len() + 8;
        v.extend(m);
        v.extend(seg(0xE1, std_xmp.as_bytes()));
        v.extend(ext(one, 0));
        v.extend(ext(two, 100));
        v.extend(seg(0xED, &[b"Photoshop 3.0\0".to_vec(), irb()].concat()));
        v.extend(seg(0xDB, &[0; 65]));
        v.extend_from_slice(SCAN);
        (v, mpf_at)
    };
    let (p, mpf_at) = build(mpf(0, 0, 0));
    let (mut file, _) = build(mpf(p.len() as u32, second.len() as u32, (p.len() - mpf_at) as u32));
    let primary = file.len();
    file.extend(second);
    file.extend(video);
    file.extend(b"Image_UTC_Data1551668767000SEFT");
    (file, primary)
}

#[test]
fn jpeg_everything() {
    for exif in [true, false] {
        let (old, primary) = motion_photo(exif);
        let dir = Dir::new();
        let p = dir.file("a.jpg", &old);
        assert_eq!(write_file(&p, &both(), &ok).unwrap(), Embed::Written);
        let new = std::fs::read(&p).unwrap();
        assert_gone(&new);
        assert_xmp_kept(&new);
        assert!(has(&new, b"keep='yes'") && has(&new, b"keyword") && has(&new, b"20210708") && has(&new, b"091011+0530"));
        assert!(has(&new, b"Image_UTC_Data1625715611000"));
        assert_read_back(&p);
        assert!(has(&new, SCAN));
        // what follows the picture keeps its length
        let (size, second) = mpf_read(&new);
        let grown = size as usize;
        assert_eq!(new.len() - grown, old.len() - primary);
        assert_eq!(second, grown);
        assert_eq!(&new[second..second + 2], &[0xFF, 0xD8]);
        assert_eq!(&new[grown - SCAN.len()..grown], SCAN);
        // the extended XMP is named after its new bytes
        let at = new.windows(35).position(|w| w == b"http://ns.adobe.com/xmp/extension/\0").unwrap();
        let guid = new[at + 35..at + 67].to_vec();
        assert_eq!(count(&new, &guid), 3);
        let mut all = Vec::new();
        for i in 0..new.len() - 75 {
            if new[i..].starts_with(b"http://ns.adobe.com/xmp/extension/\0") {
                let len = u16::from_be_bytes([new[i - 2], new[i - 1]]) as usize - 2;
                all.extend_from_slice(&new[i + 75..i + len]);
            }
        }
        let want: String = xmp::md5(&all).iter().map(|c| format!("{c:02X}")).collect();
        assert_eq!(guid, want.as_bytes());
        // the video inside still reads, with the new time and place
        let v = new.windows(8).position(|w| w == b"\0\0\0\x14ftyp").unwrap();
        let clip = dir.file("v.mp4", &new[v..]);
        let got = read_back(&clip);
        assert_eq!(got.0.map(|t| t.0), Some(NEW.utc));
        assert!((got.1.unwrap().0 - PLACE.0).abs() < 1e-4);
    }
}

#[test]
fn jpeg_without_exif_and_failing_check() {
    let dir = Dir::new();
    let old = jpeg_file(None);
    let p = dir.file("a.jpg", &old);
    assert!(write_file(&p, &both(), &|_| anyhow::bail!("no")).is_err());
    assert_eq!(std::fs::read(&p).unwrap(), old);
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1, "temp file left");
    assert_eq!(write_file(&p, &both(), &ok).unwrap(), Embed::Written);
    assert_read_back(&p);
}

// ---- PNG, WebP ----

fn png_chunk(ty: &[u8; 4], d: &[u8]) -> Vec<u8> {
    let mut v = (d.len() as u32).to_be_bytes().to_vec();
    v.extend_from_slice(ty);
    v.extend_from_slice(d);
    v.extend_from_slice(&crc(&v[4..]).to_be_bytes());
    v
}

/// Bit by bit, to check the table version.
fn crc(b: &[u8]) -> u32 {
    !b.iter().fold(!0u32, |c, &x| (0..8).fold(c ^ x as u32, |c, _| (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg())))
}

fn png_file(exif: bool) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.extend(png_chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]));
    if exif {
        v.extend(png_chunk(b"eXIf", &tiff_block(false, true)));
    }
    v.extend(png_chunk(b"tIME", &[0x07, 0xE3, 3, 4, 2, 6, 7]));
    v.extend(png_chunk(b"tEXt", format!("Creation Time\0{OLD_ISO}").as_bytes()));
    v.extend(png_chunk(b"tEXt", format!("date:create\0{OLD_ISO}+03:00").as_bytes()));
    v.extend(png_chunk(b"tEXt", b"exif:GPSLatitude\x0024/1, 51/1"));
    v.extend(png_chunk(b"tEXt", b"Comment\0keep me"));
    v.extend(png_chunk(b"iTXt", format!("XML:com.adobe.xmp\0\0\0\0\0{}", packet()).as_bytes()));
    let z = miniz_oxide::deflate::compress_to_vec_zlib(packet().as_bytes(), 6);
    v.extend(png_chunk(b"iTXt", &[b"XML:com.adobe.xmp\0\x01\0\0\0".to_vec(), z].concat()));
    v.extend(png_chunk(b"zTXt", &[b"Raw profile type exif\0\0".to_vec(), miniz_oxide::deflate::compress_to_vec_zlib(OLD_DATE.as_bytes(), 6)].concat()));
    v.extend(png_chunk(b"IDAT", b"pixels"));
    v.extend(png_chunk(b"IEND", b""));
    v.extend(b"Image_UTC_Data1551668767000SEFT");
    v
}

#[test]
fn png_chunks_and_crcs() {
    for exif in [true, false] {
        let dir = Dir::new();
        let p = dir.file("a.png", &png_file(exif));
        assert_eq!(write_file(&p, &both(), &ok).unwrap(), Embed::Written);
        let new = std::fs::read(&p).unwrap();
        assert_gone(&new);
        assert_read_back(&p);
        assert!(has(&new, b"keep me") && has(&new, &png_chunk(b"IDAT", b"pixels")));
        assert!(new.ends_with(b"Image_UTC_Data1625715611000SEFT"));
        assert!(!has(&new, b"Raw profile") && !has(&new, b"exif:GPS"));
        assert!(has(&new, b"Creation Time\02021-07-08T09:10:11+05:30"));
        assert!(has(&new, &[0x07, 0xE5, 7, 8, 3, 40, 11])); // tIME, UTC
        let mut i = 8;
        while i < new.len() - 31 {
            let n = u32::from_be_bytes(new[i..i + 4].try_into().unwrap()) as usize;
            assert_eq!(crc(&new[i + 4..i + 8 + n]), u32::from_be_bytes(new[i + 8 + n..i + 12 + n].try_into().unwrap()));
            if new[i + 4..].starts_with(b"iTXtXML:com.adobe.xmp\0\x01") {
                let x = miniz_oxide::inflate::decompress_to_vec_zlib(&new[i + 8 + 22..i + 8 + n]).unwrap();
                assert_gone(&x);
                assert_xmp_kept(&x);
            }
            i += 12 + n;
        }
    }
}

fn webp_file(exif: bool) -> Vec<u8> {
    let mut body = b"WEBP".to_vec();
    let mut chunk = |id: &[u8; 4], d: &[u8]| {
        body.extend_from_slice(id);
        body.extend((d.len() as u32).to_le_bytes());
        body.extend_from_slice(d);
        if d.len() % 2 == 1 {
            body.push(0);
        }
    };
    chunk(b"VP8L", &[0x2F, 1, 0, 0, 0, 9, 9]);
    if exif {
        chunk(b"EXIF", &tiff_block(true, true));
    }
    chunk(b"XMP ", packet().as_bytes());
    [b"RIFF".to_vec(), (body.len() as u32).to_le_bytes().to_vec(), body].concat()
}

#[test]
fn webp_chunks() {
    for exif in [true, false] {
        let dir = Dir::new();
        let p = dir.file("a.webp", &webp_file(exif));
        assert_eq!(write_file(&p, &both(), &ok).unwrap(), Embed::Written);
        let new = std::fs::read(&p).unwrap();
        assert_gone(&new);
        assert_xmp_kept(&new);
        assert_read_back(&p);
        assert_eq!(u32::from_le_bytes(new[4..8].try_into().unwrap()) as usize, new.len() - 8);
        assert!(has(&new, b"VP8X\x0a\0\0\0\x08"));
        assert!(has(&new, &[b'V', b'P', b'8', b'L', 7, 0, 0, 0, 0x2F, 1, 0, 0, 0, 9, 9]));
    }
}

// ---- HEIC ----

fn bx(ty: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(ty);
    v.extend_from_slice(body);
    v
}

fn full(ty: &[u8; 4], v: u8, body: &[u8]) -> Vec<u8> {
    bx(ty, &[&[v, 0, 0, 0], body].concat())
}

/// Primary picture, an Exif item (when `tiff`) and an XMP item; `to_end`
/// leaves the mdat's size 0.
fn heic(tiff: Option<Vec<u8>>, to_end: bool) -> Vec<u8> {
    let exif = tiff.map(|t| [6u32.to_be_bytes().to_vec(), b"Exif\0\0".to_vec(), t].concat());
    let mut items: Vec<(u16, &[u8; 4], Vec<u8>)> = vec![(1, b"hvc1", b"PRIMARY-PIXELS-0123456789".to_vec())];
    if let Some(e) = exif {
        items.push((2, b"Exif", e));
    }
    items.push((3, b"mime", packet().into_bytes()));
    let infe: Vec<u8> = items
        .iter()
        .flat_map(|(id, ty, _)| {
            let kind: &[u8] = if *ty == b"mime" { b"\0application/rdf+xml\0" } else { b"\0" };
            full(b"infe", 2, &[&id.to_be_bytes()[..], &[0, 0], &ty[..], kind].concat())
        })
        .collect();
    let iinf = full(b"iinf", 0, &[&(items.len() as u16).to_be_bytes()[..], &infe].concat());
    let pitm = full(b"pitm", 0, &1u16.to_be_bytes());
    let hdlr = full(b"hdlr", 0, b"\0\0\0\0pict\0\0\0\0\0\0\0\0\0\0\0\0\0");
    let ipco = bx(b"ipco", &bx(b"ispe", &[0, 0, 0, 0, 0, 0, 0, 40, 0, 0, 0, 20]));
    let ipma = full(b"ipma", 0, &[0, 0, 0, 1, 0, 1, 1, 1]);
    let iprp = bx(b"iprp", &[ipco, ipma].concat());
    let iloc = |mut at: u32| {
        let mut v = vec![0x44, 0x00];
        v.extend((items.len() as u16).to_be_bytes());
        for (id, _, d) in &items {
            v.extend(id.to_be_bytes());
            v.extend([0, 0, 0, 1]);
            v.extend(at.to_be_bytes());
            v.extend((d.len() as u32).to_be_bytes());
            at += d.len() as u32;
        }
        full(b"iloc", 0, &v)
    };
    let ftyp = bx(b"ftyp", b"heic\0\0\0\0mif1heic");
    let meta = |at| full(b"meta", 0, &[hdlr.clone(), pitm.clone(), iinf.clone(), iprp.clone(), iloc(at)].concat());
    let start = (ftyp.len() + meta(0).len() + 8) as u32;
    let mut mdat = bx(b"mdat", &items.iter().flat_map(|i| i.2.clone()).collect::<Vec<u8>>());
    if to_end {
        mdat[..4].fill(0);
    }
    [ftyp, meta(start), mdat].concat()
}

#[test]
fn heic_exif_and_xmp() {
    for (le, gps, to_end) in [(true, true, false), (false, false, false), (false, true, true)] {
        let old = heic(Some(tiff_block(le, gps)), to_end);
        let dir = Dir::new();
        let p = dir.file("a.heic", &old);
        assert!(write_file(&p, &both(), &|_| anyhow::bail!("can't decode")).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), old);
        assert_eq!(write_file(&p, &both(), &ok).unwrap(), Embed::Written);
        let new = std::fs::read(&p).unwrap();
        assert_gone(&new);
        assert_xmp_kept(&new);
        assert_read_back(&p);
        assert_eq!(crate::exif::read(&p).unwrap().time, Some((NEW.utc + NEW.off as i64, Some(NEW.off))));
        assert!(has(&new, b"PRIMARY-PIXELS-0123456789"));
        assert_eq!(crate::heif_orient::dims(&p), Some((40, 20)));
        // a second edit fits in place
        let again = Change { when: Some(When { utc: 86_400, off: 0 }), place: Some((0.5, 0.5)) };
        write_file(&p, &again, &ok).unwrap();
        assert_eq!(std::fs::read(&p).unwrap().len(), new.len());
        assert_eq!(read_back(&p), (Some((86_400, Some(0))), Some((0.5, 0.5))));
    }
    let dir = Dir::new();
    let old = heic(None, false);
    let p = dir.file("b.heic", &old);
    assert_eq!(write_file(&p, &both(), &ok).unwrap(), Embed::Unsupported);
    assert_eq!(std::fs::read(&p).unwrap(), old);
}

// ---- MP4 ----

struct Mp4 {
    moov_last: bool,
    v1: bool,
    place: bool,
    /// Apple's metadata keys.
    keys: bool,
    open_mdat: bool,
    fragmented: bool,
}

impl Default for Mp4 {
    fn default() -> Self {
        Mp4 { moov_last: false, v1: false, place: true, keys: true, open_mdat: false, fragmented: false }
    }
}

fn mp4(o: &Mp4) -> Vec<u8> {
    let header = |ty: &[u8; 4]| {
        let t = OLD_MOVIE;
        let mut v = vec![o.v1 as u8, 0, 0, 0];
        for _ in 0..2 {
            if o.v1 {
                v.extend((t as u64).to_be_bytes());
            } else {
                v.extend(t.to_be_bytes());
            }
        }
        // timescale 1000, duration 5000
        v.extend(1000u32.to_be_bytes());
        if o.v1 {
            v.extend(5000u64.to_be_bytes());
        } else {
            v.extend(5000u32.to_be_bytes());
        }
        v.resize(100, 0);
        bx(ty, &v)
    };
    let text = |ty: &[u8; 4], s: &str| bx(ty, &[&(s.len() as u16).to_be_bytes()[..], &[0x15, 0xC7], s.as_bytes()].concat());
    let hdlr = |k: &[u8; 4]| full(b"hdlr", 0, &[&[0, 0, 0, 0][..], k, &[0; 13]].concat());
    let trak = bx(b"trak", &[header(b"tkhd"), bx(b"mdia", &[header(b"mdhd"), hdlr(b"vide"), bx(b"minf", b"")].concat())].concat());
    let mut udta = text(b"\xA9day", &format!("{OLD_ISO}+0300"));
    if o.place {
        udta.extend(text(b"\xA9xyz", &format!("{OLD_PLACE}/")));
        let mut loci = vec![0, 0, 0, 0, 0x15, 0xC7];
        loci.extend(b"Old Town\0\0");
        loci.extend([0, 67, 0, 0, 0, 24, 0, 0, 0, 0, 0, 0]);
        loci.extend(b"earth\0Old Town\0");
        udta.extend(bx(b"loci", &loci));
    }
    udta.extend([0; 4]);
    let mut moov = vec![header(b"mvhd"), trak, bx(b"udta", &udta)];
    if o.keys {
        let mut names = vec!["com.apple.quicktime.creationdate", "com.apple.quicktime.make"];
        let mut values = vec![format!("{OLD_ISO}+0300"), "Apple".to_string()];
        if o.place {
            names.extend(["com.apple.quicktime.location.ISO6709", "com.apple.quicktime.location.name"]);
            values.extend([format!("{OLD_PLACE}+012.000/"), "Old Town".to_string()]);
        }
        let mut keys = (names.len() as u32).to_be_bytes().to_vec();
        for n in &names {
            keys.extend(((n.len() + 8) as u32).to_be_bytes());
            keys.extend(b"mdta");
            keys.extend(n.as_bytes());
        }
        let ilst: Vec<u8> = values.iter().enumerate().flat_map(|(i, v)| bx(&(i as u32 + 1).to_be_bytes(), &bx(b"data", &[&[0, 0, 0, 1, 0, 0, 0, 0][..], v.as_bytes()].concat()))).collect();
        moov.push(bx(b"meta", &[hdlr(b"mdta"), full(b"keys", 0, &keys), bx(b"ilst", &ilst)].concat()));
    }
    if o.fragmented {
        moov.push(bx(b"mvex", b""));
    }
    let moov = bx(b"moov", &moov.concat());
    let uuid = bx(b"uuid", &[&[0xBE, 0x7A, 0xCF, 0xCB, 0x97, 0xA9, 0x42, 0xE8, 0x9C, 0x71, 0x99, 0x94, 0x91, 0xE3, 0xAF, 0xAC][..], packet().as_bytes()].concat());
    let ftyp = bx(b"ftyp", b"qt  \0\0\0\0qt  ");
    let mut mdat = bx(b"mdat", b"FRAMES-AND-SOUND");
    if o.open_mdat {
        mdat[..4].fill(0);
    }
    if o.moov_last {
        [ftyp, uuid, mdat, moov].concat()
    } else {
        [ftyp, uuid, moov, mdat].concat()
    }
}

fn find(b: &[u8], n: &[u8]) -> usize {
    b.windows(n.len()).position(|w| w == n).unwrap()
}

#[test]
fn mp4_layouts() {
    let all = [
        Mp4::default(),
        Mp4 { moov_last: true, ..Default::default() },
        Mp4 { v1: true, keys: false, ..Default::default() },
        Mp4 { place: false, ..Default::default() },
        Mp4 { place: false, keys: false, moov_last: true, ..Default::default() },
        Mp4 { open_mdat: true, place: false, ..Default::default() },
    ];
    for (i, o) in all.iter().enumerate() {
        let old = mp4(o);
        let dir = Dir::new();
        let p = dir.file("a.mov", &old);
        // an error after writing puts every byte back
        assert!(write_file(&p, &both(), &|_| anyhow::bail!("no")).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), old, "{i}");
        assert_eq!(write_file(&p, &both(), &ok).unwrap(), Embed::Written, "{i}");
        let new = std::fs::read(&p).unwrap();
        assert_gone(&new);
        assert_xmp_kept(&new);
        // media data stays where it was
        assert_eq!(find(&new, b"FRAMES-AND-SOUND"), find(&old, b"FRAMES-AND-SOUND"));
        let (time, place) = read_back(&p);
        assert_eq!(time, Some((NEW.utc, o.keys.then_some(NEW.off))), "{i}");
        let g = place.unwrap();
        assert!((g.0 - PLACE.0).abs() < 1e-4 && (g.1 - PLACE.1).abs() < 1e-4);
        let f = crate::mp4::facts(&p).unwrap();
        assert_eq!(f.duration, Some(5.0));
        // a second edit of the same shape is written in place
        let again = Change { when: Some(When { utc: 100, off: 0 }), place: Some((0.000002, -0.000003)) };
        write_file(&p, &again, &ok).unwrap();
        let third = std::fs::read(&p).unwrap();
        assert_eq!(third.len(), new.len(), "{i}");
        assert!(!has(&third, b"2021-07-08") && !has(&third, b"-33.868812"));
        assert_eq!(read_back(&p).0.map(|t| t.0), Some(100));
    }
}

#[test]
fn mp4_one_thing_at_a_time_and_refusals() {
    let dir = Dir::new();
    let p = dir.file("a.mp4", &mp4(&Mp4::default()));
    write_file(&p, &Change { when: Some(NEW), place: None }, &ok).unwrap();
    let b = std::fs::read(&p).unwrap();
    assert!(has(&b, OLD_PLACE.as_bytes()) && has(&b, b"Old Town") && !has(&b, OLD_ISO.as_bytes()));
    let p = dir.file("b.mp4", &mp4(&Mp4::default()));
    write_file(&p, &Change { when: None, place: Some(PLACE) }, &ok).unwrap();
    let b = std::fs::read(&p).unwrap();
    assert!(has(&b, OLD_ISO.as_bytes()) && !has(&b, OLD_PLACE.as_bytes()) && !has(&b, b"Old Town"));
    assert!(has(&b, &OLD_MOVIE.to_be_bytes()));

    let old = mp4(&Mp4 { fragmented: true, ..Default::default() });
    let p = dir.file("c.mp4", &old);
    assert_eq!(write_file(&p, &both(), &ok).unwrap(), Embed::Unsupported);
    assert_eq!(std::fs::read(&p).unwrap(), old);
    // junk at the end: nothing can be appended after it
    let old = [mp4(&Mp4 { place: false, ..Default::default() }), b"junk".to_vec()].concat();
    let p = dir.file("d.mp4", &old);
    assert!(write_file(&p, &both(), &ok).is_err());
    assert_eq!(std::fs::read(&p).unwrap(), old);
    for other in [&b"GIF89a-------"[..], b"BM123456789012", b"II*\0\x08\0\0\0\0\0", b"RIFF\0\0\0\0AVI LIST", b""] {
        let p = dir.file("e.bin", other);
        assert_eq!(write_file(&p, &both(), &ok).unwrap(), Embed::Unsupported);
        assert_eq!(std::fs::read(&p).unwrap(), other);
    }
}

// ---- sidecars ----

#[test]
fn sidecar_round_trip() {
    let dir = Dir::new();
    let json = "{\n  \"title\": \"a.jpg\",\n  \"zeta\": 1,\n  \"photoTakenTime\": {\n    \"timestamp\": \"1551668767\",\n    \"formatted\": \"old\"\n  },\n  \"geoData\": {\n    \"latitude\": 24.8601,\n    \"longitude\": 67.0011\n  },\n  \"people\": [{\"name\": \"Zoë\"}],\n  \"alpha\": true\n}\n";
    let p = dir.file("a.jpg.supplemental-metadata.json", json.as_bytes());
    write_sidecar(&p, &both()).unwrap();
    let out = std::fs::read_to_string(&p).unwrap();
    assert!(!out.contains("1551668767") && !out.contains("24.8601") && !out.contains("67.0011"));
    let order: Vec<usize> = ["title", "zeta", "photoTakenTime", "geoData", "people", "alpha", "geoDataExif"].iter().map(|k| out.find(&format!("\"{k}\"")).unwrap()).collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{out}");
    assert!(out.contains("Jul 8, 2021, 3:40:11 AM UTC") && out.contains("Zoë"));
    let s = crate::sidecar::parse(out.as_bytes()).unwrap();
    assert_eq!((s.taken, s.lat, s.lon, s.alt), (Some(NEW.utc), Some(PLACE.0), Some(PLACE.1), Some(0.0)));
    assert_eq!(s.people, ["Zoë"]);

    // before 1970, and created where there was none
    let old = When { utc: -86_400 * 400, off: 0 };
    let media = dir.0.join("IMG (1).jpg");
    let made = create_sidecar(&media, &Change { when: Some(old), place: Some((-0.000001, 0.000001)) }).unwrap();
    let s = crate::sidecar::parse(&std::fs::read(&made).unwrap()).unwrap();
    assert_eq!((s.title.as_deref(), s.taken, s.lat, s.lon), (Some("IMG (1).jpg"), Some(old.utc), Some(-0.000001), Some(0.000001)));
    let name = made.file_name().unwrap().to_string_lossy().into_owned();
    let long = "a very long file name that Takeout would have cut short somewhere.jpg";
    let m = crate::matcher::match_dir(&["IMG (1).jpg".into()], std::slice::from_ref(&name), &[None]);
    assert_eq!(m[0], (Some(0), crate::matcher::MatchKind::Exact));
    let made = create_sidecar(&dir.0.join(long), &both()).unwrap();
    let m = crate::matcher::match_dir(&[long.into()], &[made.file_name().unwrap().to_string_lossy().into_owned()], &[None]);
    assert_eq!(m[0].1, crate::matcher::MatchKind::Exact);
    let before = std::fs::read(&made).unwrap();
    assert!(create_sidecar(&dir.0.join(long), &Change::default()).is_err(), "written over");
    assert_eq!(std::fs::read(&made).unwrap(), before);

    let bad = dir.file("bad.json", b"{\"title\": ");
    assert!(write_sidecar(&bad, &both()).is_err());
    assert_eq!(std::fs::read(&bad).unwrap(), b"{\"title\": ");
}

// ---- damaged input ----

fn samples() -> Vec<Vec<u8>> {
    vec![
        motion_photo(true).0,
        jpeg_file(None),
        png_file(true),
        webp_file(true),
        heic(Some(tiff_block(true, true)), false),
        mp4(&Mp4::default()),
        mp4(&Mp4 { place: false, keys: false, moov_last: true, v1: true, ..Default::default() }),
    ]
}

/// Truncations and random damage: never a panic (the writers are called
/// without the net `write_file` has), and an error leaves the file alone.
#[test]
fn damaged_input() {
    let dir = Dir::new();
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut random = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let ch = both();
    for (k, good) in samples().into_iter().enumerate() {
        let mut cases: Vec<Vec<u8>> = (0..good.len()).step_by((good.len() / 300).max(1)).map(|n| good[..n].to_vec()).collect();
        for _ in 0..600 {
            let mut b = good.clone();
            for _ in 0..1 + random(6) {
                let at = random(b.len());
                match random(4) {
                    0 => b[at] = random(256) as u8,
                    1 => b[at] ^= 1 << random(8),
                    2 => b[at..(at + 4).min(good.len())].fill(0xFF),
                    _ => b[at..(at + 4).min(good.len())].fill(0),
                }
            }
            cases.push(b);
        }
        for (i, b) in cases.iter().enumerate() {
            let run = std::panic::catch_unwind(|| {
                match k {
                    0 | 1 => drop(jpeg::rewrite(b, &ch)),
                    2 => drop(png::png(b, &ch)),
                    3 => drop(png::webp(b, &ch)),
                    4 => drop(heif::rewrite(b, &ch)),
                    _ => {
                        let p = dir.file("v.mp4", b);
                        let r = video::write(&p, &ch, &ok);
                        if !matches!(r, Ok((Embed::Written, _))) {
                            assert_eq!(&std::fs::read(&p).unwrap(), b, "changed on {:?}", r.map(|r| r.0));
                        }
                    }
                }
                // and through the front door
                if i % 16 == 0 {
                    let p = dir.file("f.bin", b);
                    if !matches!(write_file(&p, &ch, &ok), Ok(Embed::Written)) {
                        assert_eq!(&std::fs::read(&p).unwrap(), b);
                    }
                    read_back(&p);
                }
            });
            assert!(run.is_ok(), "sample {k}, case {i} panicked");
        }
    }
    for junk in [&b"\xFF\xD8\xFF"[..], b"\x89PNG\r\n\x1a\n\xFF\xFF\xFF\xFF", b"RIFF\xFF\xFF\xFF\xFFWEBP", b"\0\0\0\x08ftypheic", b"\0\0\0\x01ftyp\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF"] {
        let p = dir.file("g.bin", junk);
        assert!(write_file(&p, &ch, &ok).is_err(), "{junk:?}");
        assert_eq!(std::fs::read(&p).unwrap(), junk);
    }
}

/// By hand: copies $ZV_META_FILE to temp, edits the copy and prints what it
/// says. Run with --ignored --nocapture.
#[test]
#[ignore]
fn edit_a_copy() {
    let Some(src) = std::env::var_os("ZV_META_FILE").map(PathBuf::from) else { return };
    let dir = Dir::new();
    let p = dir.0.join(src.file_name().unwrap());
    std::fs::copy(&src, &p).unwrap();
    println!("before {:?}", read_back(&p));
    println!("write  {:?}", write_file(&p, &both(), &ok));
    println!("after  {:?}", read_back(&p));
}

#[test]
fn a_brand_listed_second_and_a_panicking_check() {
    let dir = Dir::new();
    let mut b = heic(Some(tiff_block(true, true)), false);
    b[8..12].copy_from_slice(b"MiHE");
    let p = dir.file("a.bin", &b);
    assert_eq!(write_file(&p, &both(), &ok).unwrap(), Embed::Written);
    assert_read_back(&p);

    let old = mp4(&Mp4::default());
    let p = dir.file("a.mp4", &old);
    assert!(write_file(&p, &both(), &|_| panic!("decoder")).is_err());
    assert_eq!(std::fs::read(&p).unwrap(), old);
}

/// A crash after the new `moov` was appended and before the old one was
/// freed leaves two: the next edit works from the first and frees the other.
#[test]
fn mp4_leftover_moov() {
    let dir = Dir::new();
    let mut b = mp4(&Mp4::default());
    let at = find(&b, b"moov") - 4;
    let n = u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as usize;
    let second = b[at..at + n].to_vec();
    b.extend(second);
    let p = dir.file("a.mp4", &b);
    assert_eq!(write_file(&p, &both(), &ok).unwrap(), Embed::Written);
    let new = std::fs::read(&p).unwrap();
    assert_eq!(count(&new, b"moov"), 1);
    assert_gone(&new);
}

/// EXIF after MPF: the second picture moves further from the MPF header as
/// the EXIF grows.
#[test]
fn mpf_offsets_follow_a_later_exif() {
    let second = jpeg_file(Some(tiff_block(true, true)));
    let build = |m: Vec<u8>| {
        let mut v = vec![0xFF, 0xD8];
        let mpf_at = v.len() + 8;
        v.extend(m);
        v.extend(seg(0xE1, &[b"Exif\0\0".to_vec(), tiff_block(false, false)].concat()));
        v.extend_from_slice(SCAN);
        (v, mpf_at)
    };
    let (p, mpf_at) = build(mpf(0, 0, 0));
    let (mut file, _) = build(mpf(p.len() as u32, second.len() as u32, (p.len() - mpf_at) as u32));
    file.extend(&second);
    let dir = Dir::new();
    let path = dir.file("a.jpg", &file);
    assert_eq!(write_file(&path, &both(), &ok).unwrap(), Embed::Written);
    let new = std::fs::read(&path).unwrap();
    let (size, at) = mpf_read(&new);
    assert!(size as usize > p.len(), "the EXIF was meant to grow");
    assert_eq!(at, size as usize);
    assert_eq!(new.len() - at, second.len());
    assert_eq!(&new[at..at + 2], &[0xFF, 0xD8]);
    assert_gone(&new);
}

// ---- taking a write back ----

fn modified_at(p: &Path) -> std::time::SystemTime {
    std::fs::metadata(p).unwrap().modified().unwrap()
}

/// A time nothing in a test run writes on its own.
fn old_time() -> std::time::SystemTime {
    std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_300_000_000)
}

/// Written as the app does it (the modified time set after), then sealed.
fn write_then_seal(p: &Path, ch: &Change) -> Back {
    let (embed, back) = write_file_back(p, ch, &ok).unwrap();
    assert_eq!(embed, Embed::Written);
    let mut back = back.expect("no way back");
    back::set_modified(p, old_time() + std::time::Duration::from_secs(99)).unwrap();
    back.seal(p);
    back
}

/// Edit, take it back: the same bytes and modified time. Returns the way back.
#[track_caller]
fn round(dir: &Dir, name: &str, old: &[u8], ch: &Change) -> Back {
    let p = dir.file(name, old);
    back::set_modified(&p, old_time()).unwrap();
    let back = write_then_seal(&p, ch);
    assert_ne!(std::fs::read(&p).unwrap(), old, "{name}: nothing was written");
    revert(&p, &back).unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), old, "{name}");
    assert_eq!(modified_at(&p), old_time(), "{name}");
    // (the file is no longer as that write left it)
    assert!(revert(&p, &back).is_err(), "{name}");
    assert_eq!(std::fs::read(&p).unwrap(), old, "{name}");
    back
}

#[test]
fn revert_photos() {
    let dir = Dir::new();
    round(&dir, "a.jpg", &jpeg_file(Some(tiff_block(true, true))), &both());
    round(&dir, "b.jpg", &jpeg_file(None), &both());
    round(&dir, "c.jpg", &motion_photo(true).0, &both());
    round(&dir, "d.png", &png_file(true), &both());
    round(&dir, "e.webp", &webp_file(true), &both());
    round(&dir, "f.webp", &webp_file(false), &both());
    round(&dir, "g.heic", &heic(Some(tiff_block(true, true)), false), &both());
    round(&dir, "h.heic", &heic(Some(tiff_block(false, false)), true), &both());

    // a big tail that only moves isn't kept
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let mut big = motion_photo(true).0;
    big.extend((0..300_000).map(|_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as u8
    }));
    let back = round(&dir, "i.jpg", &big, &both());
    assert!(back.size() < 30_000, "{}", back.size());
}

#[test]
fn delta_rebuilds() {
    let old: Vec<u8> = (0..20_000u32).flat_map(|i| i.to_le_bytes()).collect();
    for new in [Vec::new(), vec![0; 5000], old.clone(), [&b"head"[..], &old[..3000], &old[9000..]].concat()] {
        assert_eq!(back::apply(&new, &back::delta(&new, &old)), Some(old.clone()));
        assert_eq!(back::apply(&old, &back::delta(&old, &new)), Some(new));
    }
}

#[test]
fn revert_videos() {
    let dir = Dir::new();
    // the same shape: a date only, written where it was
    let date = Change { when: Some(NEW), place: None };
    let old = mp4(&Mp4::default());
    let p = dir.file("x.mov", &old);
    write_file(&p, &date, &ok).unwrap();
    assert_eq!(std::fs::metadata(&p).unwrap().len(), old.len() as u64);
    round(&dir, "a.mov", &old, &date);
    round(&dir, "b.mov", &old, &both());
    // a moved `moov`
    for (name, o) in [("c.mov", Mp4 { place: false, keys: false, ..Default::default() }), ("d.mov", Mp4 { open_mdat: true, place: false, ..Default::default() })] {
        let old = mp4(&o);
        let p = dir.file("y.mov", &old);
        write_file(&p, &both(), &ok).unwrap();
        assert!(std::fs::metadata(&p).unwrap().len() > old.len() as u64, "{name}: the moov stayed");
        round(&dir, name, &old, &both());
    }
}

#[test]
fn revert_json() {
    let dir = Dir::new();
    let old = b"{\r\n  \"title\": \"a.jpg\",\r\n  \"photoTakenTime\": {\"timestamp\": \"5\"}\r\n}\r\n";
    let p = dir.file("a.jpg.json", old);
    back::set_modified(&p, old_time()).unwrap();
    let mut back = write_sidecar_back(&p, &both()).unwrap();
    back.seal(&p);
    assert_ne!(std::fs::read(&p).unwrap(), old);
    revert(&p, &back).unwrap();
    assert_eq!((std::fs::read(&p).unwrap(), modified_at(&p)), (old.to_vec(), old_time()));

    let (made, mut back) = create_sidecar_back(&dir.0.join("b.jpg"), &both()).unwrap();
    back.seal(&made);
    revert(&made, &back).unwrap();
    assert!(!made.exists());
}

#[test]
fn revert_refuses_a_changed_file() {
    let dir = Dir::new();
    let samples = [("a.jpg", jpeg_file(Some(tiff_block(true, true)))), ("a.mov", mp4(&Mp4::default()))];
    for (name, old) in samples {
        let p = dir.file(name, &old);
        let back = write_then_seal(&p, &both());
        let (new, at) = (std::fs::read(&p).unwrap(), modified_at(&p));
        // another size; another time; the same both, other contents
        let longer = [new.clone(), vec![0]].concat();
        let mut other = new.clone();
        let i = find(&other, if name == "a.mov" { b"mvhd" } else { b"JFIF" });
        other[i + 8] ^= 1;
        for (bytes, when) in [(&longer, at), (&new, old_time()), (&other, at)] {
            std::fs::write(&p, bytes).unwrap();
            back::set_modified(&p, when).unwrap();
            assert!(revert(&p, &back).is_err(), "{name}");
            assert_eq!((&std::fs::read(&p).unwrap(), modified_at(&p)), (bytes, when), "{name}");
        }
        std::fs::write(&p, &new).unwrap();
        back::set_modified(&p, at).unwrap();
        revert(&p, &back).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), old, "{name}");
    }
}

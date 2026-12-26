//! Download the offline basemap into `<map_dir>/map.mbtiles`: the whole world at low zoom plus
//! street detail around photo locations. Reads a remote Protomaps PMTiles build with HTTP range
//! requests (directories first, then coalesced tile ranges), so only the needed bytes move.
//! Re-running adds tiles for new photo locations and skips tiles already stored.
//!
//! tv-map-fetch [--db library.db] [--out map_dir] [--source URL] [--dry-run] [--threads N]

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tv_map::mbtiles::{tms, SCHEMA};
use tv_map::pmtiles::{self, decompress, find, parse_dir, zxy_to_id, Entry, Header};
use tv_map::points;

const WORLD_MAX: u8 = 6;
/// (cover zoom, ring, max zoom): tiles at `cover zoom` holding photos, grown by `ring`,
/// with every descendant down to `max zoom`.
const TIERS: &[(u8, i64, u8)] = &[(7, 1, 10), (10, 1, 13), (13, 1, 15)];
const GAP: u64 = 256 * 1024; // merge ranges closer than this
const MAX_RANGE: u64 = 16 * 1024 * 1024;

type Key = (u8, u32, u32);

struct Remote {
    url: String,
    agent: ureq::Agent,
    header: Header,
    root: Vec<Entry>,
    leaves: Mutex<HashMap<u64, Arc<Vec<Entry>>>>,
    bytes: AtomicU64,
}

impl Remote {
    fn range(agent: &ureq::Agent, url: &str, off: u64, len: u64) -> Result<Vec<u8>> {
        let mut last = None;
        for attempt in 0..4 {
            let r = agent.get(url).header("Range", &format!("bytes={}-{}", off, off + len - 1)).call();
            match r {
                Ok(mut resp) => {
                    if resp.status().as_u16() != 206 {
                        bail!("server ignored range request (status {})", resp.status());
                    }
                    let v = resp.body_mut().with_config().limit(MAX_RANGE * 2).read_to_vec()?;
                    if v.len() as u64 != len {
                        last = Some(anyhow::anyhow!("short body {} of {len}", v.len()));
                    } else {
                        return Ok(v);
                    }
                }
                Err(e) => last = Some(e.into()),
            }
            std::thread::sleep(std::time::Duration::from_millis(500 << attempt));
        }
        Err(last.unwrap())
    }

    fn open(url: &str) -> Result<Self> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(120)))
            .build()
            .into();
        let head = Self::range(&agent, url, 0, 16384)?;
        let header = Header::parse(&head)?;
        if header.tile_type != 1 {
            bail!("source is not a vector tile archive");
        }
        let raw = if header.root_off + header.root_len <= head.len() as u64 {
            head[header.root_off as usize..(header.root_off + header.root_len) as usize].to_vec()
        } else {
            Self::range(&agent, url, header.root_off, header.root_len)?
        };
        let root = parse_dir(&decompress(header.internal_comp, raw)?)?;
        Ok(Self { url: url.to_owned(), agent, header, root, leaves: Mutex::new(HashMap::new()), bytes: AtomicU64::new(16384) })
    }

    fn leaf(&self, off: u64, len: u32) -> Result<Arc<Vec<Entry>>> {
        if let Some(d) = self.leaves.lock().unwrap().get(&off) {
            return Ok(d.clone());
        }
        let raw = Self::range(&self.agent, &self.url, self.header.leaf_off + off, len as u64)?;
        self.bytes.fetch_add(len as u64, Ordering::Relaxed);
        let d = Arc::new(parse_dir(&decompress(self.header.internal_comp, raw)?)?);
        self.leaves.lock().unwrap().insert(off, d.clone());
        Ok(d)
    }

    /// (absolute offset, length) of a tile's bytes, or None if the build has no such tile.
    fn locate(&self, k: Key) -> Result<Option<(u64, u32)>> {
        let id = zxy_to_id(k.0, k.1, k.2);
        let mut cur: Option<Arc<Vec<Entry>>> = None;
        for _ in 0..4 {
            let entries: &[Entry] = match &cur {
                Some(d) => d,
                None => &self.root,
            };
            let Some(e) = find(entries, id) else { return Ok(None) };
            if e.run > 0 {
                return Ok(Some((self.header.data_off + e.offset, e.length)));
            }
            cur = Some(self.leaf(e.offset, e.length)?);
        }
        Ok(None)
    }
}

fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn latest_build() -> Result<String> {
    let today = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64 / 86_400;
    for back in 0..21 {
        let (y, m, d) = civil(today - back);
        let url = format!("https://build.protomaps.com/{y:04}{m:02}{d:02}.pmtiles");
        if let Ok(r) = ureq::head(&url).call() {
            if r.status().is_success() {
                return Ok(url);
            }
        }
    }
    bail!("no Protomaps build found in the last 3 weeks; pass --source")
}

fn wanted(pts: &[points::GeoPoint]) -> BTreeSet<Key> {
    let mut s = BTreeSet::new();
    for z in 0..=WORLD_MAX {
        let n = 1u32 << z;
        for x in 0..n {
            for y in 0..n {
                s.insert((z, x, y));
            }
        }
    }
    for &(cz, ring, maxz) in TIERS {
        let n = 1i64 << cz;
        let mut cover = BTreeSet::new();
        for p in pts {
            let (x, y) = ((p.wx * n as f64) as i64, (p.wy * n as f64) as i64);
            for dy in -ring..=ring {
                for dx in -ring..=ring {
                    let ty = y + dy;
                    if (0..n).contains(&ty) {
                        cover.insert(((x + dx).rem_euclid(n) as u32, ty as u32));
                    }
                }
            }
        }
        for &(x, y) in &cover {
            for z in 0..=maxz {
                if z <= cz {
                    let d = cz - z;
                    s.insert((z, x >> d, y >> d));
                } else {
                    let d = z - cz;
                    let m = 1u32 << d;
                    for cy in 0..m {
                        for cx in 0..m {
                            s.insert((z, (x << d) + cx, (y << d) + cy));
                        }
                    }
                }
            }
        }
    }
    s
}

fn main() -> Result<()> {
    let mut db = points::default_db();
    let mut out = points::default_map_dir();
    let mut source = None;
    let mut dry = false;
    let mut threads = 8usize;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--db" => db = it.next().context("--db")?.into(),
            "--out" => out = it.next().context("--out")?.into(),
            "--source" => source = Some(it.next().context("--source")?),
            "--threads" => threads = it.next().context("--threads")?.parse()?,
            "--dry-run" => dry = true,
            _ => bail!("unknown argument {a}"),
        }
    }
    let t0 = Instant::now();
    let pts = points::load(&db).with_context(|| format!("reading {}", db.display()))?;
    println!("{} geotagged items", pts.len());
    let url = match source {
        Some(s) => s,
        None => latest_build()?,
    };
    println!("source {url}");
    let remote = Arc::new(Remote::open(&url)?);
    println!("source zooms {}-{}", remote.header.min_zoom, remote.header.max_zoom);

    std::fs::create_dir_all(&out)?;
    let path: PathBuf = out.join("map.mbtiles");
    let mut conn = Connection::open(&path)?;
    conn.execute_batch(SCHEMA)?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;

    let mut want: Vec<Key> = wanted(&pts).into_iter().filter(|k| k.0 <= remote.header.max_zoom).collect();
    {
        let mut have = conn.prepare("SELECT 1 FROM tiles WHERE zoom_level=?1 AND tile_column=?2 AND tile_row=?3")?;
        want.retain(|k| !have.exists(params![k.0, k.1, tms(k.0, k.2)]).unwrap_or(false));
    }
    let mut per_zoom = [0usize; 16];
    for k in &want {
        per_zoom[k.0 as usize] += 1;
    }
    println!("tiles to fetch: {} (per zoom {:?})", want.len(), per_zoom);

    // Resolve directories in parallel (leaf fetches dominate here).
    want.sort_by_key(|k| zxy_to_id(k.0, k.1, k.2));
    let chunks: Vec<Vec<Key>> = want.chunks(want.len().div_ceil(threads).max(1)).map(|c| c.to_vec()).collect();
    let mut located: Vec<(Key, u64, u32)> = Vec::with_capacity(want.len());
    std::thread::scope(|s| -> Result<()> {
        let hs: Vec<_> = chunks
            .into_iter()
            .map(|c| {
                let r = remote.clone();
                s.spawn(move || -> Result<Vec<(Key, u64, u32)>> {
                    let mut v = Vec::new();
                    for k in c {
                        if let Some((o, l)) = r.locate(k)? {
                            v.push((k, o, l));
                        }
                    }
                    Ok(v)
                })
            })
            .collect();
        for h in hs {
            located.extend(h.join().unwrap()?);
        }
        Ok(())
    })?;
    let mut uniq: Vec<(u64, u32)> = located.iter().map(|x| (x.1, x.2)).collect();
    uniq.sort_unstable();
    uniq.dedup();
    let total: u64 = uniq.iter().map(|x| x.1 as u64).sum();
    println!(
        "{} tiles present in source, {} unique blobs, {:.1} MB tile data (directories read: {:.1} MB, {:.0}s)",
        located.len(),
        uniq.len(),
        total as f64 / 1e6,
        remote.bytes.load(Ordering::Relaxed) as f64 / 1e6,
        t0.elapsed().as_secs_f64()
    );
    if dry {
        return Ok(());
    }

    // Coalesce into ranges.
    // (start, end, first blob index, end blob index) into `uniq`
    let mut ranges: Vec<(u64, u64, usize, usize)> = Vec::new();
    for (i, &(o, l)) in uniq.iter().enumerate() {
        let end = o + l as u64;
        match ranges.last_mut() {
            Some(r) if o <= r.1 + GAP && end - r.0 <= MAX_RANGE => {
                r.1 = r.1.max(end);
                r.3 = i + 1;
            }
            _ => ranges.push((o, end, i, i + 1)),
        }
    }
    let fetched: u64 = ranges.iter().map(|r| r.1 - r.0).sum();
    ranges.reverse(); // workers pop from the back: fetch in file order
    println!("{} range requests, {:.1} MB to transfer", ranges.len(), fetched as f64 / 1e6);

    let mut by_off: HashMap<u64, Vec<Key>> = HashMap::new();
    for (k, o, _) in &located {
        by_off.entry(*o).or_default().push(*k);
    }
    let by_off = Arc::new(by_off);
    let uniq = Arc::new(uniq);
    let queue = Arc::new(Mutex::new(ranges));
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<(Key, Vec<u8>)>>(threads * 2);
    let done = Arc::new(AtomicU64::new(0));
    let mut hs = Vec::new();
    for _ in 0..threads {
        let (r, q, tx, by_off, uniq, done) = (remote.clone(), queue.clone(), tx.clone(), by_off.clone(), uniq.clone(), done.clone());
        hs.push(std::thread::spawn(move || -> Result<()> {
            loop {
                let Some((a, b, i0, i1)) = q.lock().unwrap().pop() else { return Ok(()) };
                let buf = Remote::range(&r.agent, &r.url, a, b - a)?;
                let mut batch = Vec::new();
                for &(off, l) in &uniq[i0..i1] {
                    let s = &buf[(off - a) as usize..(off - a + l as u64) as usize];
                    for k in &by_off[&off] {
                        batch.push((*k, s.to_vec()));
                    }
                }
                done.fetch_add(b - a, Ordering::Relaxed);
                if tx.send(batch).is_err() {
                    return Ok(());
                }
            }
        }));
    }
    drop(tx);
    let mut stored = 0usize;
    let mut last_print = Instant::now();
    let tile_comp = remote.header.tile_comp;
    for batch in rx {
        let txn = conn.transaction()?;
        {
            let mut ins = txn.prepare_cached("INSERT OR REPLACE INTO tiles VALUES (?1, ?2, ?3, ?4)")?;
            for (k, data) in batch {
                // keep gzip as-is (reader detects it); other codecs are decoded first
                let data = if tile_comp == 2 || tile_comp <= 1 { data } else { pmtiles::decompress(tile_comp, data)? };
                ins.execute(params![k.0, k.1, tms(k.0, k.2), data])?;
                stored += 1;
            }
        }
        txn.commit()?;
        if last_print.elapsed().as_secs() >= 5 {
            last_print = Instant::now();
            println!(
                "  {:.1}/{:.1} MB, {} tiles stored, {:.0}s",
                done.load(Ordering::Relaxed) as f64 / 1e6,
                fetched as f64 / 1e6,
                stored,
                t0.elapsed().as_secs_f64()
            );
        }
    }
    for h in hs {
        h.join().unwrap()?;
    }
    conn.execute("INSERT OR REPLACE INTO metadata VALUES ('name','Takeout Viewer offline map'),('format','pbf'),('attribution','© OpenStreetMap'),('source',?1)", params![url])?;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")?;
    println!(
        "done: {} tiles, {} = {:.1} MB, {:.0}s",
        stored,
        path.display(),
        std::fs::metadata(&path)?.len() as f64 / 1e6,
        t0.elapsed().as_secs_f64()
    );
    Ok(())
}

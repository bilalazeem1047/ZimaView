//! Reads people and their media from library.db (read-only) on a background thread.
//! All lists are loaded in one pass (~20k rows), so opening a person is instant.


use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use tv_core::health::{NO_DATE_SQL, NO_PLACE_SQL};
use tv_thumbs::ThumbKey;

#[derive(Clone, Debug)]
pub struct MediaRef {
    pub id: i64,
    pub path: PathBuf,
    pub is_video: bool,
    /// Unix seconds, UTC.
    pub taken: i64,
    /// Local wall-clock time where it was taken (taken + its UTC offset):
    /// what dates and month headers show.
    pub local: i64,
    pub thumb: ThumbKey,
    /// Stable identity used for cover preferences: "{volume}|{rel_path}".
    pub ident: String,
    /// A Live Photo's motion part (the short video beside the still).
    pub motion: Option<PathBuf>,
    /// File size in bytes, a Live Photo's video included (the Size sort).
    pub size: u64,
    /// It has a location; a real date (tv_core::health's meaning of both).
    pub placed: bool,
    pub dated: bool,
}

#[derive(Clone, Debug)]
pub struct Person {
    pub id: i64,
    pub name: String,
    pub photos: u32,
    pub videos: u32,
    pub first: i64,
    pub last: i64,
    pub cover: Option<MediaRef>,
    /// Newest first, duplicates across Takeout roots removed.
    pub media: Arc<[MediaRef]>,
}

pub struct Library {
    pub people: Vec<Person>,
    /// Distinct photos and videos with at least one person.
    pub total: u32,
    /// People the user hid (Settings lists them to bring back).
    pub hidden: Vec<Person>,
}

/// User choices kept next to the library: `people.json` in the app data folder.
/// Keyed by person name so they survive rescans.
#[derive(Default, Serialize, Deserialize)]
pub struct Prefs {
    #[serde(default)]
    pub covers: HashMap<String, String>,
    /// People hidden from the app (by name); their photos stay.
    #[serde(default)]
    pub hidden: Vec<String>,
}

impl Prefs {
    pub fn load(path: &Path) -> Prefs {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

pub fn load(db: &Path, prefs: &Prefs) -> anyhow::Result<Library> {
    let c = tv_core::db::open_reader(db)?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    let shown = tv_core::db::shown("m");
    let mut st = c.prepare(&format!(
        "SELECT mp.person_id, p.name, m.id, m.dedupe_key, m.is_video, m.taken, pc.c,
                r.volume, r.last_path, m.rel_path, m.size, m.mtime, m.taken + COALESCE(m.tz_offset_s, 0),
                (SELECT v.rel_path FROM media v WHERE v.live_of = m.id LIMIT 1),
                m.size + COALESCE((SELECT SUM(v.size) FROM media v WHERE v.live_of = m.id), 0),
                NOT ({NO_PLACE_SQL}), NOT ({NO_DATE_SQL})
         FROM media_people mp
         JOIN people p ON p.id = mp.person_id
         JOIN media m ON m.id = mp.media_id
         JOIN roots r ON r.id = m.root_id
         JOIN (SELECT media_id, COUNT(*) AS c FROM media_people GROUP BY media_id) pc ON pc.media_id = m.id
         WHERE m.trashed = 0 AND m.live_of IS NULL AND NOT EXISTS (SELECT 1 FROM locked lk WHERE lk.media_key = m.dedupe_key)
           AND {shown}
           AND NOT EXISTS (SELECT 1 FROM binned b WHERE b.root_id = m.root_id AND b.rel_path = m.rel_path)
         ORDER BY mp.person_id, m.taken DESC, m.id"
    ))?;

    struct Acc {
        name: String,
        media: Vec<MediaRef>,
        seen: HashSet<String>,
        /// (people in photo, -taken) of the best automatic cover so far
        best: Option<((i64, i64), usize)>,
    }
    let mut by_person: HashMap<i64, Acc> = HashMap::new();
    let mut distinct: HashSet<String> = HashSet::new();
    let mut order: Vec<i64> = Vec::new();
    let mut rows = st.query([])?;
    while let Some(r) = rows.next()? {
        let pid: i64 = r.get(0)?;
        let acc = by_person.entry(pid).or_insert_with(|| {
            order.push(pid);
            Acc { name: String::new(), media: Vec::new(), seen: HashSet::new(), best: None }
        });
        if acc.name.is_empty() {
            acc.name = r.get(1)?;
        }
        // every file shows, copies included (Settings removes copies)
        let dedupe: String = r.get::<_, i64>(2)?.to_string();
        if !acc.seen.insert(dedupe.clone()) {
            continue;
        }
        distinct.insert(dedupe);
        let (id, is_video, taken, n_people): (i64, bool, i64, i64) = (r.get(2)?, r.get(4)?, r.get(5)?, r.get(6)?);
        let (volume, last_path, rel): (String, String, String) = (r.get(7)?, r.get(8)?, r.get(9)?);
        let (size, mtime, local): (i64, i64, i64) = (r.get(10)?, r.get(11)?, r.get(12)?);
        let path = Path::new(&last_path).join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let ident = format!("{volume}|{rel}");
        let thumb = ThumbKey::new(&ident, path.clone(), size as u64, mtime);
        if !is_video {
            // Fewest people first (more likely a close-up), then newest.
            let score = (n_people, -taken);
            if acc.best.map(|(b, _)| score < b).unwrap_or(true) {
                acc.best = Some((score, acc.media.len()));
            }
        }
        let motion = r.get::<_, Option<String>>(13)?.map(|v| Path::new(&last_path).join(v.replace('/', std::path::MAIN_SEPARATOR_STR)));
        // (a Live Photo's size is the still and its video; its thumbnail is the still's)
        let total: i64 = r.get(14)?;
        let (placed, dated): (bool, bool) = (r.get(15)?, r.get(16)?);
        acc.media.push(MediaRef { id, path, is_video, taken, local, thumb, ident, motion, size: total as u64, placed, dated });
    }

    let mut people: Vec<Person> = order
        .into_iter()
        .filter_map(|pid| {
            let a = by_person.remove(&pid)?;
            let videos = a.media.iter().filter(|m| m.is_video).count() as u32;
            let chosen = prefs.covers.get(&a.name).and_then(|ident| a.media.iter().find(|m| &m.ident == ident));
            let cover = chosen.or_else(|| a.best.map(|(_, i)| &a.media[i])).or(a.media.first()).cloned();
            Some(Person {
                id: pid,
                photos: a.media.len() as u32 - videos,
                videos,
                first: a.media.last().map(|m| m.local).unwrap_or(0),
                last: a.media.first().map(|m| m.local).unwrap_or(0),
                cover,
                name: a.name,
                media: a.media.into(),
            })
        })
        .collect();
    sort_people(&mut people);
    let (hidden, people): (Vec<Person>, Vec<Person>) = people.into_iter().partition(|p| prefs.hidden.contains(&p.name));
    Ok(Library { people, total: distinct.len() as u32, hidden })
}

/// Most photos and videos first, then by name.
pub fn sort_people(people: &mut [Person]) {
    people.sort_by(|a, b| {
        (b.photos + b.videos).cmp(&(a.photos + a.videos)).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

pub fn spawn_load(db: PathBuf, prefs_path: PathBuf, wake: impl Fn() + Send + 'static) -> Receiver<Result<Library, String>> {
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("people-load".into())
        .spawn(move || {
            let prefs = Prefs::load(&prefs_path);
            let _ = tx.send(load(&db, &prefs).map_err(|e| e.to_string()));
            wake();
        })
        .expect("spawn people loader");
    rx
}

/// (year, month 1..=12) of a unix timestamp read as wall-clock time (pass MediaRef::local).
pub fn year_month(ts: i64) -> (i32, u32) {
    // Howard Hinnant's civil_from_days
    let z = ts.div_euclid(86400) + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = (yoe + era * 400 + if m <= 2 { 1 } else { 0 }) as i32;
    (y, m)
}

pub const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

pub fn thousands(n: u32) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// "1 item", "1,234 items".
pub fn items(n: u32) -> String {
    format!("{} {}", thousands(n), if n == 1 { "item" } else { "items" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(year_month(0), (1970, 1));
        assert_eq!(year_month(1_733_340_000), (2024, 12));
        assert_eq!(year_month(951_782_400), (2000, 2)); // 2000-02-29
        assert_eq!(year_month(-1), (1969, 12));
    }

    #[test]
    fn commas() {
        assert_eq!(thousands(20337), "20,337");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_000_000), "1,000,000");
    }

    #[test]
    fn loads_fixture_db() {
        let dir = std::env::temp_dir().join(format!("tvpeople-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("library.db");
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE roots(id INTEGER PRIMARY KEY, volume TEXT, rel TEXT, last_path TEXT);
             CREATE TABLE media(id INTEGER PRIMARY KEY, root_id INT, rel_path TEXT, size INT, mtime INT,
                 is_video INT, taken INT, trashed INT DEFAULT 0, dedupe_key TEXT, tz_offset_s INT, live_of INT, lat REAL, taken_src TEXT DEFAULT 'json');
             CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE media_people(media_id INT, person_id INT);
             CREATE TABLE locked(media_key TEXT PRIMARY KEY);
             CREATE TABLE binned(root_id INT, rel_path TEXT, at INT);
             INSERT INTO roots VALUES (1,'vol','','D:\\Takeout\\Google Photos'), (2,'vol','b','F:\\Other');
             INSERT INTO media(id, root_id, rel_path, size, mtime, is_video, taken, trashed, dedupe_key, tz_offset_s, live_of) VALUES
               (1,1,'Photos from 2020/a.jpg',10,1,0,100,0,'10:100',NULL,NULL),
               (2,1,'Photos from 2021/b.jpg',11,1,0,200,0,'11:200',3600,NULL),
               (3,2,'Photos from 2021/b.jpg',11,1,0,200,0,'11:200',3600,NULL),
               (4,1,'Photos from 2022/c.mp4',12,1,1,300,0,'12:300',0,NULL),
               (5,1,'Photos from 2022/d.jpg',13,1,0,400,1,'13:400',0,NULL);
             INSERT INTO people VALUES (1,'Ann'),(2,'Bob');
             INSERT INTO media_people VALUES (1,1),(2,1),(3,1),(4,1),(5,1),(2,2);",
        )
        .unwrap();
        drop(c);
        let lib = load(&db, &Prefs::default()).unwrap();
        assert_eq!(lib.people.len(), 2);
        assert_eq!(lib.total, 4);
        let ann = &lib.people[0];
        assert_eq!(ann.name, "Ann");
        assert_eq!((ann.photos, ann.videos), (3, 1)); // copies show, trashed doesn't
        assert_eq!(ann.media.iter().map(|m| m.taken).collect::<Vec<_>>(), [300, 200, 200, 100]);
        assert_eq!(ann.media.iter().map(|m| m.local).collect::<Vec<_>>(), [300, 3800, 3800, 100]);
        // Ann alone: id 1, and id 3 (a copy only she is tagged on, newer)
        assert_eq!(ann.cover.as_ref().unwrap().id, 3);
        assert!(ann.media[3].path.ends_with("a.jpg"));
        let mut prefs = Prefs::default();
        prefs.covers.insert("Ann".into(), "vol|Photos from 2021/b.jpg".into());
        let lib = load(&db, &prefs).unwrap();
        assert_eq!(lib.people[0].cover.as_ref().unwrap().id, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_live_photo_counts_its_video() {
        let dir = std::env::temp_dir().join(format!("tvpeople-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("library.db");
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE roots(id INTEGER PRIMARY KEY, volume TEXT, rel TEXT, last_path TEXT);
             CREATE TABLE media(id INTEGER PRIMARY KEY, root_id INT, rel_path TEXT, size INT, mtime INT,
                 is_video INT, taken INT, trashed INT DEFAULT 0, dedupe_key TEXT, tz_offset_s INT, live_of INT, lat REAL, taken_src TEXT DEFAULT 'json');
             CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE media_people(media_id INT, person_id INT);
             CREATE TABLE locked(media_key TEXT PRIMARY KEY);
             CREATE TABLE binned(root_id INT, rel_path TEXT, at INT);
             INSERT INTO roots VALUES (1,'vol','','D:\\Takeout\\Google Photos');
             INSERT INTO media(id, root_id, rel_path, size, mtime, is_video, taken, trashed, dedupe_key, tz_offset_s, live_of) VALUES
               (1,1,'a.heic',100,1,0,100,0,'100:100',NULL,NULL),
               (2,1,'a.mov',900,1,1,100,0,'900:100',NULL,1);
             INSERT INTO people VALUES (1,'Ann');
             INSERT INTO media_people VALUES (1,1);",
        )
        .unwrap();
        drop(c);
        let lib = load(&db, &Prefs::default()).unwrap();
        let m = &lib.people[0].media[0];
        assert_eq!(m.size, 1000);
        assert_eq!(m.thumb.id(), ThumbKey::new("vol|a.heic", m.path.clone(), 100, 1).id());
        assert!(m.motion.as_ref().unwrap().ends_with("a.mov"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

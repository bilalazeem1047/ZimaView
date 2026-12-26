//! Gallery tab: every library item, newest first, in the shared media grid
//! (month sections, sticky headers, pinch columns). Reads library.db only
//! (off the UI thread).

use crate::grid::{Durations, GridEvent, GridOpts, MediaGrid};
use crate::library::Hidden;
use eframe::egui::{self, Align2, Color32, FontId, Rect};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use tv_people::MediaRef;
use tv_thumbs::{ThumbCache, ThumbKey};
use tv_core::health::{NO_DATE_SQL, NO_PLACE_SQL};

/// The people in each library item (gallery id -> person ids), for search.
pub type PeopleOf = HashMap<i64, Vec<i64>>;

/// The phone folder Google Photos uploaded each item from (gallery id ->
/// folder), and every folder with its item count, most items first.
#[derive(Default)]
pub struct Folders {
    pub of: HashMap<i64, Arc<str>>,
    pub names: Vec<(String, u32)>,
    /// Captions typed in Google Photos (lower case, for "quoted" search).
    pub desc: HashMap<i64, String>,
}

type Loaded = Result<(Vec<MediaRef>, PeopleOf, Folders, Hidden), String>;

fn folders(db: &Path) -> Folders {
    let Ok(c) = tv_core::db::open_reader(db) else { return Folders::default() };
    let shown = tv_core::db::shown("media");
    let Ok(mut st) = c.prepare(&format!("SELECT id, src_folder FROM media WHERE trashed = 0 AND live_of IS NULL AND {shown} AND src_folder IS NOT NULL AND src_folder != ''")) else {
        return Folders::default();
    };
    let mut pool: HashMap<String, (Arc<str>, u32)> = HashMap::new();
    let mut of = HashMap::new();
    if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
        for (id, f) in rows.flatten() {
            let e = pool.entry(f.clone()).or_insert_with(|| (Arc::from(f.as_str()), 0));
            e.1 += 1;
            of.insert(id, e.0.clone());
        }
    }
    let mut names: Vec<(String, u32)> = pool.into_iter().map(|(k, v)| (k, v.1)).collect();
    names.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut desc = HashMap::new();
    if let Ok(mut st) = c.prepare(&format!("SELECT id, description FROM media WHERE trashed = 0 AND live_of IS NULL AND {shown} AND description IS NOT NULL AND description != ''")) {
        if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
            for (id, d) in rows.flatten() {
                let d = d.trim();
                // app junk, not a caption
                if d.is_empty() || d.starts_with('{') || d.starts_with("Processed with") {
                    continue;
                }
                desc.insert(id, tv_ai::ocr::fold(d));
            }
        }
    }
    Folders { of, names, desc }
}

pub struct Gallery {
    db: PathBuf,
    pub items: Arc<[MediaRef]>,
    pub people_of: Arc<PeopleOf>,
    pub folders: Arc<Folders>,
    /// What hidden library folders hold (none of it is in `items`).
    pub hidden: Arc<Hidden>,
    loading: bool,
    err: Option<String>,
    rx: Option<Receiver<Loaded>>,
    pub grid: MediaGrid,
    /// Bumped each time a new list arrives (search re-runs on it).
    pub generation: u64,
}

/// Who is in each item of `items`: tags on any copy of the same file count.
fn people_of(db: &Path, items: &[MediaRef]) -> Result<PeopleOf, String> {
    let c = tv_core::db::open_reader(db).map_err(|e| format!("{e:#}"))?;
    let mut st = c
        .prepare(&format!(
            "SELECT m.dedupe_key, mp.person_id FROM media_people mp JOIN media m ON m.id = mp.media_id
             WHERE m.trashed = 0 AND m.live_of IS NULL AND NOT EXISTS (SELECT 1 FROM locked lk WHERE lk.media_key = m.dedupe_key)
               AND {}
               AND NOT EXISTS (SELECT 1 FROM binned b WHERE b.root_id = m.root_id AND b.rel_path = m.rel_path)",
            tv_core::db::shown("m")
        ))
        .map_err(|e| e.to_string())?;
    let mut by_key: HashMap<String, Vec<i64>> = HashMap::new();
    let mut rows = st.query([]).map_err(|e| e.to_string())?;
    while let Some(r) = rows.next().map_err(|e| e.to_string())? {
        let (k, p): (String, i64) = (r.get(0).map_err(|e| e.to_string())?, r.get(1).map_err(|e| e.to_string())?);
        let v = by_key.entry(k).or_default();
        if !v.contains(&p) {
            v.push(p);
        }
    }
    if by_key.is_empty() {
        return Ok(HashMap::new());
    }
    // the gallery's ids by their file's key
    let want: std::collections::HashSet<i64> = items.iter().map(|m| m.id).collect();
    let mut st = c.prepare("SELECT id, dedupe_key FROM media WHERE trashed = 0 AND live_of IS NULL").map_err(|e| e.to_string())?;
    let mut rows = st.query([]).map_err(|e| e.to_string())?;
    let mut out = HashMap::new();
    while let Some(r) = rows.next().map_err(|e| e.to_string())? {
        let id: i64 = r.get(0).map_err(|e| e.to_string())?;
        if !want.contains(&id) {
            continue;
        }
        let k: String = r.get(1).map_err(|e| e.to_string())?;
        if let Some(p) = by_key.get(&k) {
            out.insert(id, p.clone());
        }
    }
    Ok(out)
}

pub(crate) fn load(db: &Path) -> Result<Vec<MediaRef>, String> {
    load_where(db, false)
}

/// The Locked Folder's items (`locked`), or everything else (the Trash's
/// items in neither).
pub(crate) fn load_where(db: &Path, locked: bool) -> Result<Vec<MediaRef>, String> {
    load_sql(db, locked, false, false)
}

/// The Trash's items (not the Locked Folder's).
pub(crate) fn load_binned(db: &Path) -> Result<Vec<MediaRef>, String> {
    load_sql(db, false, true, false)
}

/// As `load_where` / `load_binned`, hidden folders' items too: for what is
/// kept about items (hidden ones are still in the library).
pub(crate) fn load_any(db: &Path, locked: bool, binned: bool) -> Result<Vec<MediaRef>, String> {
    load_sql(db, locked, binned, true)
}

fn load_sql(db: &Path, locked: bool, binned: bool, hidden_too: bool) -> Result<Vec<MediaRef>, String> {
    let c = tv_core::db::open_reader(db).map_err(|e| format!("{e:#}"))?;
    let mut st = c
        .prepare(&format!(
            "SELECT m.id, m.is_video, m.taken, m.dedupe_key, r.volume, r.last_path, m.rel_path, m.size, m.mtime,
                    m.taken + COALESCE(m.tz_offset_s, 0),
                    (SELECT v.rel_path FROM media v WHERE v.live_of = m.id LIMIT 1),
                    m.size + COALESCE((SELECT SUM(v.size) FROM media v WHERE v.live_of = m.id), 0),
                    NOT ({NO_PLACE_SQL}), NOT ({NO_DATE_SQL})
             FROM media m JOIN roots r ON r.id = m.root_id
             WHERE m.trashed = 0 AND m.live_of IS NULL AND (?3 OR {shown}) AND ?1 = EXISTS (SELECT 1 FROM locked lk WHERE lk.media_key = m.dedupe_key)
               AND ?2 = EXISTS (SELECT 1 FROM binned b WHERE b.root_id = m.root_id AND b.rel_path = m.rel_path)
             ORDER BY m.taken DESC, m.root_id, m.id",
            shown = tv_core::db::shown("m")
        ))
        .map_err(|e| e.to_string())?;
    // every file shows, copies included: Settings' Remove duplicates is what removes them
    let mut out = Vec::new();
    let mut rows = st.query([locked, binned, hidden_too]).map_err(|e| e.to_string())?;
    while let Some(r) = rows.next().map_err(|e| e.to_string())? {
        let g = |e: rusqlite::Error| e.to_string();
        let (id, is_video, taken): (i64, bool, i64) = (r.get(0).map_err(g)?, r.get(1).map_err(g)?, r.get(2).map_err(g)?);
        let (volume, last_path, rel): (String, String, String) = (r.get(4).map_err(g)?, r.get(5).map_err(g)?, r.get(6).map_err(g)?);
        let (size, mtime, local): (i64, i64, i64) = (r.get(7).map_err(g)?, r.get(8).map_err(g)?, r.get(9).map_err(g)?);
        let path = Path::new(&last_path).join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let ident = format!("{volume}|{rel}");
        let thumb = ThumbKey::new(&ident, path.clone(), size as u64, mtime);
        let motion = r.get::<_, Option<String>>(10).map_err(g)?.map(|v| Path::new(&last_path).join(v.replace('/', std::path::MAIN_SEPARATOR_STR)));
        // (a Live Photo's size is the still and its video; its thumbnail is the still's)
        let total: i64 = r.get(11).map_err(g)?;
        let (placed, dated): (bool, bool) = (r.get(12).map_err(g)?, r.get(13).map_err(g)?);
        out.push(MediaRef { id, path, is_video, taken, local, thumb, ident, motion, size: total as u64, placed, dated });
    }
    Ok(out)
}

impl Gallery {
    /// Nothing read yet: `reload` starts it (the app does that once the
    /// library is first needed). Shows as loading until then.
    pub fn idle(data_dir: &Path, bg: Color32) -> Self {
        let mut g = Gallery {
            db: data_dir.join("library.db"),
            items: Arc::from(Vec::new()),
            people_of: Arc::new(HashMap::new()),
            folders: Arc::new(Folders::default()),
            hidden: Default::default(),
            generation: 0,
            loading: false,
            err: None,
            rx: None,
            grid: MediaGrid::new("gallery", GridOpts { bg, ..Default::default() }),
        };
        g.grid.sel_more = true;
        g.loading = true;
        g
    }

    /// Still reading the library (or not started yet).
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn reload(&mut self, ctx: &egui::Context) {
        let (tx, rx) = channel();
        let (db, ctx) = (self.db.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = load(&db).map(|v| {
                let p = people_of(&db, &v).unwrap_or_default();
                let f = folders(&db);
                (v, p, f, crate::library::hidden_media(&db))
            });
            let _ = tx.send(r);
            ctx.request_repaint();
        });
        self.rx = Some(rx);
        self.loading = true;
    }

    /// Items whose files were changed, taken in at once (a new date moves them).
    pub fn refresh(&mut self, fresh: &HashMap<i64, MediaRef>) {
        if !self.items.iter().any(|m| fresh.contains_key(&m.id)) {
            return;
        }
        let mut v: Vec<MediaRef> = self.items.iter().map(|m| fresh.get(&m.id).unwrap_or(m).clone()).collect();
        v.sort_by_key(|m| std::cmp::Reverse(m.taken));
        self.items = Arc::from(v);
        self.generation += 1;
        self.grid.morph_next = true;
        self.grid.set_items(self.items.clone());
    }

    pub fn pump(&mut self) {
        if let Some(rx) = &self.rx {
            if let Ok(r) = rx.try_recv() {
                match r {
                    Ok((v, p, f, h)) => {
                        crate::app::frame_note("gallery items arrived");
                        // a folder hidden or shown: its items leave or arrive
                        // with the grid's morph
                        if self.generation > 0 && h.ids != self.hidden.ids {
                            self.grid.morph_next = true;
                        }
                        self.hidden = Arc::new(h);
                        self.items = Arc::from(v);
                        self.people_of = Arc::new(p);
                        self.folders = Arc::new(f);
                        self.generation += 1;
                        crate::snaps::refresh();
                        self.grid.set_items(self.items.clone());
                        self.err = None;
                    }
                    Err(e) => self.err = Some(e),
                }
                self.loading = false;
                self.rx = None;
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, cache: &mut ThumbCache, durations: &mut Durations) -> Option<Picked> {
        self.pump();
        let area = ui.max_rect();
        if self.items.is_empty() {
            let msg = if self.loading {
                "Loading your library\u{2026}".to_string()
            } else if let Some(e) = &self.err {
                format!("No library yet ({e})")
            } else if !self.hidden.ids.is_empty() {
                "Hidden folders hold everything. Show them in Settings \u{203A} Library.".to_string()
            } else {
                "No Takeout media in the library yet.".to_string()
            };
            ui.painter().text(area.center(), Align2::CENTER_CENTER, msg, FontId::proportional(crate::theme::TEXT_LABEL), Color32::from_gray(150));
            return None;
        }
        match self.grid.ui(ui, area, cache, durations).event {
            Some(GridEvent::Open { index, rect }) => Some(Picked { index, rect }),
            _ => None,
        }
    }
}

/// A click on a cell: item index, its screen rect.
pub struct Picked {
    pub index: usize,
    pub rect: Rect,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hidden_folder_is_filtered_out_and_kept() {
        let dir = std::env::temp_dir().join(format!("tvgallery-hidden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("library.db");
        let mut c = tv_core::db::open(&db).unwrap();
        for id in [1i64, 2] {
            c.execute("INSERT INTO roots(id, volume, rel, last_path) VALUES (?1, 'no-such-volume', ?1, 'F:\\none')", [id]).unwrap();
            c.execute(
                "INSERT INTO media(id, root_id, rel_path, size, mtime, is_video, match_kind, taken, taken_src, dedupe_key, seen_gen)
                 VALUES (?1, ?1, ?1, 5, 1, 0, 'none', 1, 'mtime', ?1, 1)",
                [id],
            )
            .unwrap();
        }
        let ids = |v: Vec<MediaRef>| v.iter().map(|m| m.id).collect::<Vec<_>>();
        tv_core::db::set_root_hidden(&c, 2, true).unwrap();
        assert_eq!(ids(load(&db).unwrap()), [1]);
        assert_eq!(ids(load_any(&db, false, false).unwrap()), [1, 2]);
        let h = crate::library::hidden_media(&db);
        assert_eq!(h.ids, [2].into_iter().collect());
        assert_eq!(h.keys.len(), 1);
        tv_core::db::set_root_hidden(&c, 2, false).unwrap();
        assert_eq!(ids(load(&db).unwrap()), [1, 2]);
        // taken out of the library: its id is free for another folder
        tv_core::db::set_root_hidden(&c, 2, true).unwrap();
        tv_core::db::remove_root(&mut c, 2).unwrap();
        assert_eq!(c.query_row("SELECT COUNT(*) FROM hidden_roots", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_live_photo_counts_its_video() {
        let dir = std::env::temp_dir().join(format!("tvgallery-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("library.db");
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE roots(id INTEGER PRIMARY KEY, volume TEXT, rel TEXT, last_path TEXT);
             CREATE TABLE media(id INTEGER PRIMARY KEY, root_id INT, rel_path TEXT, size INT, mtime INT,
                 is_video INT, taken INT, trashed INT DEFAULT 0, dedupe_key TEXT, tz_offset_s INT, live_of INT, lat REAL, taken_src TEXT DEFAULT 'json');
             CREATE TABLE locked(media_key TEXT PRIMARY KEY);
             CREATE TABLE binned(root_id INT, rel_path TEXT, at INT);
             INSERT INTO roots VALUES (1,'vol','','D:\\Takeout\\Google Photos');
             INSERT INTO media(id, root_id, rel_path, size, mtime, is_video, taken, trashed, dedupe_key, tz_offset_s, live_of) VALUES
               (1,1,'a.heic',100,1,0,100,0,'100:100',NULL,NULL),
               (2,1,'a.mov',900,1,1,100,0,'900:100',NULL,1);",
        )
        .unwrap();
        drop(c);
        let v = load(&db).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].size, 1000);
        assert_eq!(v[0].thumb.id(), ThumbKey::new("vol|a.heic", v[0].path.clone(), 100, 1).id());
        assert!(v[0].motion.as_ref().unwrap().ends_with("a.mov"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

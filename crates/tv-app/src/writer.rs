//! Changes the user makes to library.db (people on items, the Locked
//! Folder), written one at a time and in order on one worker thread, so the
//! window never waits for the database (another writer, such as a folder
//! rescan, can hold it for a while). What shows on screen changes at once;
//! what re-reads the library runs after the write is done (`App::pump_writes`).

use eframe::egui;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};

pub type Write = Box<dyn FnOnce(&mut tv_core::db::Connection) -> anyhow::Result<()> + Send>;

pub struct Writer {
    tx: Sender<(u64, Write)>,
    rx: Receiver<(u64, Result<(), String>)>,
    next: u64,
}

impl Writer {
    pub fn new(db: PathBuf, ctx: egui::Context) -> Self {
        let (tx, jobs) = channel::<(u64, Write)>();
        let (done, rx) = channel();
        let _ = std::thread::Builder::new().name("library-writer".into()).spawn(move || {
            // opened (and its schema checked) once, on the first write
            let mut conn: Option<tv_core::db::Connection> = None;
            for (id, w) in jobs {
                if conn.is_none() {
                    conn = tv_core::db::open(&db).ok();
                }
                let r = match conn.as_mut() {
                    Some(c) => w(c).map_err(|e| format!("{e:#}")),
                    None => Err("the library database can't be opened".to_string()),
                };
                if done.send((id, r)).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
        });
        Writer { tx, rx, next: 1 }
    }

    /// Queue a write; its number comes back from `finished` once it's done.
    pub fn send(&mut self, w: Write) -> u64 {
        let id = self.next;
        self.next += 1;
        let _ = self.tx.send((id, w));
        id
    }

    /// Writes done since the last call, in order.
    pub fn finished(&self) -> Vec<(u64, Result<(), String>)> {
        self.rx.try_iter().collect()
    }
}

//! Where a backup reads from. A phone (WPD) or a plain folder.

use std::io::Write;
use std::path::{Path, PathBuf};

/// A file on the phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoneObj {
    /// Stable id of the object on this device; the ledger is keyed on it.
    pub key: String,
    /// Folder on the phone, `/` separated.
    pub folder: String,
    pub name: String,
    pub size: u64,
    /// Unix seconds, if the phone reports a date.
    pub date: Option<i64>,
    /// Handle the source needs to read the file (WPD object id); empty for folders.
    pub id: String,
}

/// What we know about a connected device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Serial, else the PnP id.
    pub key: String,
    pub name: String,
    pub maker: String,
    /// iphone | android | other
    pub kind: String,
    pub usb_vid: Option<u32>,
    pub usb_pid: Option<u32>,
}

/// Read-only access to a phone's files.
pub trait PhoneSource {
    fn info(&self) -> DeviceInfo;
    /// Every file that may be a photo or video.
    fn list(&self) -> anyhow::Result<Vec<PhoneObj>>;
    /// Stream the file's bytes to `out`; returns how many were written.
    fn read(&self, obj: &PhoneObj, out: &mut dyn Write) -> anyhow::Result<u64>;
    /// The files about to be read, in order.
    fn prepare(&self, _objs: &[&PhoneObj]) {}
}

/// A local folder tree standing in for a phone (tests, and importing from a card).
pub struct FolderSource {
    root: PathBuf,
    name: String,
}

impl FolderSource {
    pub fn new(root: &Path, name: &str) -> FolderSource {
        FolderSource { root: root.to_path_buf(), name: name.to_string() }
    }
}

impl PhoneSource for FolderSource {
    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            key: format!("folder:{}", self.root.to_string_lossy().to_lowercase()),
            name: self.name.clone(),
            maker: "Folder".into(),
            kind: "other".into(),
            usb_vid: None,
            usb_pid: None,
        }
    }

    fn list(&self) -> anyhow::Result<Vec<PhoneObj>> {
        let mut out = Vec::new();
        let mut stack = vec![(self.root.clone(), String::new())];
        while let Some((dir, folder)) = stack.pop() {
            for e in std::fs::read_dir(&dir)? {
                let e = e?;
                let name = e.file_name().to_string_lossy().into_owned();
                let md = e.metadata()?;
                if md.is_dir() {
                    let sub = if folder.is_empty() { name } else { format!("{folder}/{name}") };
                    stack.push((e.path(), sub));
                } else if md.is_file() {
                    let rel = if folder.is_empty() { name.clone() } else { format!("{folder}/{name}") };
                    let date = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64);
                    out.push(PhoneObj { key: format!("{rel}|{}", md.len()), folder: folder.clone(), name, size: md.len(), date, id: String::new() });
                }
            }
        }
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    fn read(&self, obj: &PhoneObj, out: &mut dyn Write) -> anyhow::Result<u64> {
        let mut p = self.root.clone();
        for part in obj.folder.split('/').filter(|s| !s.is_empty()) {
            p.push(part);
        }
        p.push(&obj.name);
        let mut f = std::fs::File::open(&p)?;
        Ok(std::io::copy(&mut f, out)?)
    }
}

//! The backup drive: a folder on an external disk, found again by volume id
//! or, failing that, by a marker file on any drive letter.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tv_core::volume::{self, VolumePath};

pub const MARKER_FILE: &str = ".myphotos-backup";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveRef {
    /// Volume GUID path, as in `tv_core::volume`.
    pub volume: String,
    /// Folder on the volume.
    pub rel: String,
    /// Written in `<folder>\.myphotos-backup`; proves it is our folder.
    pub marker: String,
    pub label: String,
}

#[derive(Serialize, Deserialize)]
struct MarkerFile {
    marker: String,
    created: i64,
}

fn read_marker(folder: &Path) -> Option<String> {
    let b = std::fs::read(folder.join(MARKER_FILE)).ok()?;
    serde_json::from_slice::<MarkerFile>(&b).ok().map(|m| m.marker)
}

/// Make `folder` the backup folder: remember its volume and write a marker
/// file in it (an existing marker is kept).
pub fn choose(folder: &Path) -> Result<DriveRef> {
    std::fs::create_dir_all(folder)?;
    let v = volume::resolve(folder)?;
    let marker = match read_marker(folder) {
        Some(m) => m,
        None => {
            let seed = format!("{}|{}|{:?}", folder.display(), std::process::id(), std::time::SystemTime::now());
            let m = crate::hash::sha256_hex(seed.as_bytes())?[..32].to_string();
            let body = serde_json::to_vec(&MarkerFile { marker: m.clone(), created: crate::store::now() })?;
            std::fs::write(folder.join(MARKER_FILE), body)?;
            m
        }
    };
    let label = volume_label(folder)
        .filter(|l| !l.is_empty())
        .or_else(|| folder.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| folder.to_string_lossy().into_owned());
    Ok(DriveRef { volume: v.volume, rel: v.rel, marker, label })
}

/// Where the backup folder is right now, if the drive is plugged in.
pub fn locate(d: &DriveRef) -> Option<PathBuf> {
    let ok = |p: &Path| read_marker(p).is_some_and(|m| m == d.marker);
    if let Some(p) = volume::locate(&VolumePath { volume: d.volume.clone(), rel: d.rel.clone() }) {
        if ok(&p) {
            return Some(p);
        }
    }
    // the volume id changes on reformat or on another PC: look on every letter
    let rel = d.rel.trim_start_matches('\\');
    for letter in logical_drives() {
        let p = PathBuf::from(format!("{letter}:\\")).join(rel);
        if ok(&p) {
            return Some(p);
        }
    }
    None
}

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn logical_drives() -> Vec<char> {
    let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    (0..26u32).filter(|i| mask & (1 << i) != 0).map(|i| (b'A' + i as u8) as char).collect()
}

/// Free bytes on the volume holding `path` (for the user, not quota-free).
pub fn free_bytes(path: &Path) -> Result<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let w = wide(std::path::absolute(path)?.as_os_str());
    let mut avail = 0u64;
    let (mut total, mut free) = (0u64, 0u64);
    if unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
        anyhow::bail!("GetDiskFreeSpaceExW failed for {}", path.display());
    }
    Ok(avail)
}

/// The label of the volume holding `path`, e.g. "Backup".
pub fn volume_label(path: &Path) -> Option<String> {
    use std::path::Component;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    let abs = std::path::absolute(path).ok()?;
    let mut root = PathBuf::new();
    for c in abs.components().take(2) {
        if matches!(c, Component::Prefix(_) | Component::RootDir) {
            root.push(c.as_os_str());
        }
    }
    let w = wide(root.as_os_str());
    let mut buf = vec![0u16; 261];
    let ok = unsafe {
        GetVolumeInformationW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), 0)
    };
    if ok == 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choose_then_locate() {
        let d = std::env::temp_dir().join(format!("tvb-drive-{}", std::process::id())).join("Phone Backup");
        let _ = std::fs::remove_dir_all(&d);
        let r = choose(&d).unwrap();
        assert!(d.join(MARKER_FILE).is_file());
        assert!(!r.marker.is_empty() && !r.label.is_empty());
        let again = choose(&d).unwrap();
        assert_eq!(again.marker, r.marker);
        let found = locate(&r).unwrap();
        assert_eq!(std::fs::canonicalize(found).unwrap(), std::fs::canonicalize(&d).unwrap());

        // wrong volume id: found by the marker on a drive letter
        let stale = DriveRef { volume: "\\\\?\\Volume{00000000-0000-0000-0000-000000000000}\\".into(), ..r.clone() };
        let found = locate(&stale).unwrap();
        assert_eq!(std::fs::canonicalize(found).unwrap(), std::fs::canonicalize(&d).unwrap());

        // a different marker is not ours
        let other = DriveRef { marker: "nope".into(), ..r };
        assert!(locate(&other).is_none());
        assert!(free_bytes(&d).unwrap() > 0);
        let _ = std::fs::remove_dir_all(d.parent().unwrap());
    }
}

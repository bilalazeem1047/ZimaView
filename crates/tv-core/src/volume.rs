//! Identify a root folder by volume id + relative path, so a changed drive
//! letter on the external disk does not orphan the index.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumePath {
    /// `\\?\Volume{GUID}\` on Windows; "" elsewhere.
    pub volume: String,
    /// Path relative to the volume mount point (or absolute when volume is "").
    pub rel: String,
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::{
        GetVolumeNameForVolumeMountPointW, GetVolumePathNameW, GetVolumePathNamesForVolumeNameW,
    };

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }
    fn from_wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        OsString::from_wide(&buf[..end]).to_string_lossy().into_owned()
    }

    pub fn resolve(path: &Path) -> anyhow::Result<VolumePath> {
        let abs = std::path::absolute(path)?;
        let w = wide(abs.as_os_str());
        let mut mount = vec![0u16; 1024];
        if unsafe { GetVolumePathNameW(w.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) } == 0 {
            anyhow::bail!("GetVolumePathNameW failed for {}", abs.display());
        }
        let mount_s = from_wide(&mount);
        let mut guid = vec![0u16; 64];
        let wm = wide(std::ffi::OsStr::new(&mount_s));
        if unsafe { GetVolumeNameForVolumeMountPointW(wm.as_ptr(), guid.as_mut_ptr(), guid.len() as u32) } == 0 {
            // network shares etc: fall back to absolute path
            return Ok(VolumePath { volume: String::new(), rel: abs.to_string_lossy().into_owned() });
        }
        let abs_s = abs.to_string_lossy().into_owned();
        let rel = abs_s
            .get(mount_s.len()..)
            .unwrap_or("")
            .trim_start_matches('\\')
            .to_string();
        Ok(VolumePath { volume: from_wide(&guid), rel })
    }

    pub fn locate(v: &VolumePath) -> Option<PathBuf> {
        if v.volume.is_empty() {
            return Some(PathBuf::from(&v.rel));
        }
        let wv = wide(std::ffi::OsStr::new(&v.volume));
        let mut buf = vec![0u16; 1024];
        let mut len = 0u32;
        if unsafe { GetVolumePathNamesForVolumeNameW(wv.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, &mut len) } == 0 {
            return None;
        }
        let first = from_wide(&buf);
        if first.is_empty() {
            return None;
        }
        Some(PathBuf::from(first).join(&v.rel))
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn resolve(path: &Path) -> anyhow::Result<VolumePath> {
        Ok(VolumePath { volume: String::new(), rel: std::path::absolute(path)?.to_string_lossy().into_owned() })
    }
    pub fn locate(v: &VolumePath) -> Option<PathBuf> {
        Some(PathBuf::from(&v.rel))
    }
}

pub use imp::{locate, resolve};

/// Where a stored root is right now: found by its volume id (the drive
/// letter may have changed since the scan), else its last known path.
/// None when neither exists (drive unplugged).
pub fn current_root(volume: &str, rel: &str, last_path: &str) -> Option<PathBuf> {
    let v = VolumePath { volume: volume.to_string(), rel: rel.to_string() };
    if let Some(p) = locate(&v).filter(|p| p.is_dir()) {
        return Some(p);
    }
    let last = PathBuf::from(last_path);
    last.is_dir().then_some(last)
}

#[cfg(test)]
mod tests {
    #[test]
    fn root_found_by_volume_when_last_path_is_stale() {
        let d = std::env::temp_dir().join(format!("tvvol-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let v = super::resolve(&d).unwrap();
        let got = super::current_root(&v.volume, &v.rel, r"Q:\moved\elsewhere").unwrap();
        assert_eq!(std::fs::canonicalize(got).unwrap(), std::fs::canonicalize(&d).unwrap());
        assert!(super::current_root("", r"Q:\nope", r"Q:\nope").is_none());
        let _ = std::fs::remove_dir_all(&d);
    }
}

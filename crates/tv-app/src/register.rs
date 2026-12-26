//! Per-user registration so Windows lists ZimaView under "Open with"
//! and Settings > Default apps. Windows does not let an app make itself the
//! default; the user confirms once in Settings.

pub const APP_NAME: &str = "ZimaView";
/// Names used before (MyPhotos, then "Zima View" with a space); registration removes their leftovers.
const OLD_APP_NAMES: [&str; 2] = ["MyPhotos", "Zima View"];
const PROGID_IMG: &str = "MyPhotos.Image";
const PROGID_VID: &str = "MyPhotos.Video";
const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "jfif", "png", "gif", "webp", "bmp", "tif", "tiff", "heic", "heif", "avif"];
const VIDEO_EXTS: &[&str] = &["mp4", "mov", "m4v", "3gp", "avi", "mkv", "webm", "mts", "m2ts", "wmv"];

/// File icons in Explorer: a camera for photos, a video camera for videos
/// (Microsoft's Fluent UI System Icons, MIT licence, on a coloured tile).
const PHOTO_ICO: &[u8] = include_bytes!("../assets/photo.ico");
const VIDEO_ICO: &[u8] = include_bytes!("../assets/video.ico");

/// Put the icon files next to the exe (icons\) and return the DefaultIcon
/// value for each kind.
/// An icon file was rewritten (new artwork): Explorer must reload it.
#[cfg(windows)]
static ICONS_CHANGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
fn icon_values(exe: &str) -> (String, String) {
    let dir = std::path::Path::new(exe).parent().map(|d| d.join("icons")).unwrap_or_default();
    let _ = std::fs::create_dir_all(&dir);
    let put = |name: &str, bytes: &[u8]| {
        let p = dir.join(name);
        if std::fs::read(&p).ok().as_deref() != Some(bytes) && std::fs::write(&p, bytes).is_ok() {
            ICONS_CHANGED.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if p.exists() { format!("\"{}\",0", p.display()) } else { format!("\"{exe}\",0") }
    };
    (put("photo.ico", PHOTO_ICO), put("video.ico", VIDEO_ICO))
}

/// Already registered: bring the registration up to date (the app was
/// renamed or moved, new icons). Does nothing if the user never registered.
#[cfg(windows)]
pub fn refresh_icons() {
    if crate::update::scratch().is_some() {
        return;
    }
    use winreg::enums::*;
    use winreg::RegKey;
    let Ok(exe) = std::env::current_exe() else { return };
    let exe = exe.to_string_lossy().into_owned();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(classes) = hkcu.open_subkey_with_flags(r"Software\Classes", KEY_ALL_ACCESS) else { return };
    let Ok(img) = classes.open_subkey(PROGID_IMG) else { return };
    // A registration from before a rename or move points at an exe that is
    // gone: Default apps then lists the old name with "Choose a default" on
    // every type, and "Open with" falls back to Windows' own Applications\<exe>
    // entry, which offers "Just once" but no "Always". Redo it in full.
    let cmd_ok = img.open_subkey(r"shell\open\command").and_then(|k| k.get_value::<String, _>("")).is_ok_and(|c| c == format!("\"{exe}\" \"%1\""));
    let name_ok = hkcu.open_subkey(r"Software\MyPhotos\Capabilities").and_then(|k| k.get_value::<String, _>("ApplicationName")).is_ok_and(|n| n == APP_NAME);
    let listed_ok = hkcu.open_subkey(r"Software\RegisteredApplications").is_ok_and(|k| k.get_value::<String, _>(APP_NAME).is_ok() && OLD_APP_NAMES.iter().all(|o| k.get_value::<String, _>(o).is_err()));
    let exe_name = std::path::Path::new(&exe).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let no_plain = classes.open_subkey(format!(r"Applications\{exe_name}")).is_err();
    if !(cmd_ok && name_ok && listed_ok && no_plain) {
        let _ = register();
        return;
    }
    let (img, vid) = icon_values(&exe);
    let mut changed = false;
    for (progid, want) in [(PROGID_IMG, img), (PROGID_VID, vid)] {
        let Ok((k, _)) = classes.create_subkey(format!(r"{progid}\DefaultIcon")) else { continue };
        if k.get_value::<String, _>("").ok().as_deref() != Some(want.as_str()) {
            changed |= k.set_value("", &want).is_ok();
        }
    }
    if changed || ICONS_CHANGED.load(std::sync::atomic::Ordering::Relaxed) {
        notify();
    }
}

#[cfg(not(windows))]
pub fn refresh_icons() {}

#[cfg(windows)]
pub fn register() -> anyhow::Result<()> {
    if crate::update::scratch().is_some() {
        return Ok(());
    }
    use winreg::enums::*;
    use winreg::RegKey;
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let exe_name = std::path::Path::new(&exe).file_name().unwrap().to_string_lossy().into_owned();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let classes = hkcu.create_subkey(r"Software\Classes")?.0;
    let cmd = format!("\"{exe}\" \"%1\"");

    let (img_icon, vid_icon) = icon_values(&exe);
    for (progid, desc, icon) in [(PROGID_IMG, "Photo", img_icon), (PROGID_VID, "Video", vid_icon)] {
        let (k, _) = classes.create_subkey(progid)?;
        k.set_value("", &format!("{APP_NAME} {desc}"))?;
        k.create_subkey("DefaultIcon")?.0.set_value("", &icon)?;
        k.create_subkey(r"shell\open\command")?.0.set_value("", &cmd)?;
    }
    // No plain "Applications\<exe>" entry: Windows lists it beside
    // the photo / video ones under the same name, and files set to it all
    // get the app's own icon instead of the camera / camcorder.
    let _ = classes.delete_subkey_all(format!(r"Applications\{exe_name}"));
    let _ = classes.delete_subkey_all(r"Applications\MyPhotos.exe");

    let (caps, _) = hkcu.create_subkey(r"Software\MyPhotos\Capabilities")?;
    caps.set_value("ApplicationName", &APP_NAME)?;
    caps.set_value("ApplicationDescription", &"Fast viewer for photos, videos and Google Takeout libraries")?;
    let (assoc, _) = caps.create_subkey("FileAssociations")?;

    let all = IMAGE_EXTS.iter().map(|e| (e, PROGID_IMG)).chain(VIDEO_EXTS.iter().map(|e| (e, PROGID_VID)));
    for (ext, progid) in all {
        let dot = format!(".{ext}");
        assoc.set_value(&dot, &progid)?;
        classes.create_subkey(format!(r"{dot}\OpenWithProgids"))?.0.set_value(progid, &"")?;
    }
    let (reg_apps, _) = hkcu.create_subkey(r"Software\RegisteredApplications")?;
    // an old-name value would list the app twice
    for old in OLD_APP_NAMES {
        let _ = reg_apps.delete_value(old);
    }
    reg_apps.set_value(APP_NAME, &r"Software\MyPhotos\Capabilities")?;
    notify();
    Ok(())
}

/// Does a stored command (`"<exe>" args`) run `exe`?
#[cfg(windows)]
fn runs(command: &str, exe: &str) -> bool {
    let program = match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next(),
        None => command.split(' ').next(),
    };
    program.is_some_and(|p| p.to_lowercase() == exe.to_lowercase())
}

/// Is that command this exe's, and not another copy's?
#[cfg(windows)]
pub(crate) fn runs_this(command: &str) -> bool {
    std::env::current_exe().is_ok_and(|e| runs(command, &e.to_string_lossy()))
}

/// The same for the command stored as the default value of `HKCU\<key>`.
#[cfg(windows)]
pub(crate) fn key_runs_this(key: &str) -> bool {
    use winreg::enums::*;
    use winreg::RegKey;
    RegKey::predef(HKEY_CURRENT_USER).open_subkey(key).and_then(|k| k.get_value::<String, _>("")).is_ok_and(|c| runs_this(&c))
}

/// Remove this copy's file associations; another copy's stay.
#[cfg(windows)]
pub fn unregister() -> anyhow::Result<()> {
    if crate::update::scratch().is_some() {
        return Ok(());
    }
    use winreg::enums::*;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let classes = hkcu.open_subkey_with_flags(r"Software\Classes", KEY_ALL_ACCESS)?;
    if let Some(name) = std::env::current_exe()?.file_name() {
        let plain = format!(r"Applications\{}", name.to_string_lossy());
        if key_runs_this(&format!(r"Software\Classes\{plain}\shell\open\command")) {
            let _ = classes.delete_subkey_all(plain);
        }
    }
    // (asked before they are deleted)
    let ours = [PROGID_IMG, PROGID_VID].iter().any(|p| key_runs_this(&format!(r"Software\Classes\{p}\shell\open\command")));
    if !ours {
        notify();
        return Ok(());
    }
    for p in [PROGID_IMG, PROGID_VID] {
        let _ = classes.delete_subkey_all(p);
    }
    for ext in IMAGE_EXTS.iter().chain(VIDEO_EXTS) {
        if let Ok(k) = classes.open_subkey_with_flags(format!(r".{ext}\OpenWithProgids"), KEY_ALL_ACCESS) {
            let _ = k.delete_value(PROGID_IMG);
            let _ = k.delete_value(PROGID_VID);
        }
    }
    let _ = hkcu.delete_subkey_all(r"Software\MyPhotos\Capabilities");
    if let Ok(k) = hkcu.open_subkey_with_flags(r"Software\RegisteredApplications", KEY_ALL_ACCESS) {
        let _ = k.delete_value(APP_NAME);
        for old in OLD_APP_NAMES {
            let _ = k.delete_value(old);
        }
    }
    notify();
    Ok(())
}

#[cfg(windows)]
fn notify() {
    #[link(name = "shell32")]
    extern "system" {
        fn SHChangeNotify(event: i32, flags: u32, item1: *const core::ffi::c_void, item2: *const core::ffi::c_void);
    }
    const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, 0, std::ptr::null(), std::ptr::null()) };
}

/// Opens Settings on this app's Default apps page.
pub fn open_default_apps_settings() {
    // explorer.exe mangles the query string and opens a folder instead;
    // ShellExecute hands the URI to Settings intact.
    #[cfg(windows)]
    {
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: *mut core::ffi::c_void,
                op: *const u16,
                file: *const u16,
                params: *const u16,
                dir: *const u16,
                show: i32,
            ) -> isize;
        }
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let uri = wide(&format!("ms-settings:defaultapps?registeredAppUser={}", APP_NAME.replace(' ', "%20")));
        let op = wide("open");
        const SW_SHOWNORMAL: i32 = 1;
        unsafe {
            ShellExecuteW(std::ptr::null_mut(), op.as_ptr(), uri.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
        }
    }
}

#[cfg(not(windows))]
pub fn register() -> anyhow::Result<()> {
    anyhow::bail!("file association is Windows-only")
}
#[cfg(not(windows))]
pub fn unregister() -> anyhow::Result<()> {
    anyhow::bail!("file association is Windows-only")
}

/// A shortcut to ZimaView in the Start menu (`desktop` false) or on
/// the desktop; one already there is replaced. Returns where it went.
#[cfg(windows)]
pub fn add_shortcut(desktop: bool) -> anyhow::Result<std::path::PathBuf> {
    use windows::core::{Interface, HSTRING};
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{FOLDERID_Desktop, FOLDERID_Programs, IShellLinkW, SHGetKnownFolderPath, ShellLink, KF_FLAG_DEFAULT};
    let exe = std::env::current_exe()?;
    let dir = exe.parent().ok_or_else(|| anyhow::anyhow!("no app folder"))?.to_path_buf();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let pw = SHGetKnownFolderPath(if desktop { &FOLDERID_Desktop } else { &FOLDERID_Programs }, KF_FLAG_DEFAULT, None)?;
        let folder = std::path::PathBuf::from(pw.to_string()?);
        CoTaskMemFree(Some(pw.0 as *const _));
        // a shortcut under an earlier name would be a second, dead entry
        for old in ["MyPhotos.lnk", "Zima View.lnk"] {
            let _ = std::fs::remove_file(folder.join(old));
        }
        let lnk = folder.join(format!("{APP_NAME}.lnk"));
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe.as_path()))?;
        link.SetWorkingDirectory(&HSTRING::from(dir.as_path()))?;
        link.SetIconLocation(&HSTRING::from(exe.as_path()), 0)?;
        link.SetDescription(&HSTRING::from(APP_NAME))?;
        let file: IPersistFile = link.cast()?;
        file.Save(&HSTRING::from(lnk.as_path()), true)?;
        Ok(lnk)
    }
}

#[cfg(not(windows))]
pub fn add_shortcut(_desktop: bool) -> anyhow::Result<std::path::PathBuf> {
    anyhow::bail!("shortcuts are Windows-only")
}

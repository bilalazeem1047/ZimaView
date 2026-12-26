// Embeds the app icon and version info in ZimaView.exe. Explorer, the taskbar
// and "Open with" show the icon; "Open with" shows FileDescription as the name
// (without it Windows falls back to "ZimaView.exe"). Uses the Windows SDK's
// rc.exe; skipped if it is missing.
use std::path::PathBuf;

fn rc_exe() -> Option<PathBuf> {
    let root = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut vers: Vec<PathBuf> = std::fs::read_dir(&root).ok()?.flatten().map(|e| e.path()).filter(|p| p.join("x64").join("rc.exe").exists()).collect();
    vers.sort();
    vers.pop().map(|p| p.join("x64").join("rc.exe"))
}

fn main() {
    println!("cargo:rerun-if-changed=assets/zimaview.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let Some(rc_exe_path) = rc_exe() else {
        println!("cargo:warning=rc.exe not found; exe will have no icon or version info");
        return;
    };
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let ico = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets").join("zimaview.ico");
    let rcf = out.join("app.rc");
    let ver = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut n: Vec<u16> = ver.split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse().ok()).take(3).collect();
    n.resize(4, 0);
    let num = format!("{},{},{},{}", n[0], n[1], n[2], n[3]);
    let rc = format!(
        r#"1 ICON "{ico}"
1 VERSIONINFO
FILEVERSION {num}
PRODUCTVERSION {num}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "ZimaView"
      VALUE "ProductName", "ZimaView"
      VALUE "InternalName", "ZimaView"
      VALUE "OriginalFilename", "ZimaView.exe"
      VALUE "FileVersion", "{ver}"
      VALUE "ProductVersion", "{ver}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        ico = ico.display().to_string().replace(char::from(92), "/")
    );
    std::fs::write(&rcf, rc).unwrap();
    let res = out.join("app.res");
    let ok = std::process::Command::new(rc_exe_path).arg("/nologo").arg("/fo").arg(&res).arg(&rcf).status().map(|s| s.success()).unwrap_or(false);
    if ok {
        println!("cargo:rustc-link-arg-bins={}", res.display());
    } else {
        println!("cargo:warning=rc.exe failed; exe will have no icon or version info");
    }
}

# ZimaView

A fast Windows photo and video library viewer for Google Photos Takeout exports, local folders and phones over USB.

- Gallery, viewer, map, people (on-device face recognition), search by description (CLIP) and text in photos (OCR), all on device.
- Phone backup over cable (iPhone and Android, no phone app), to an external drive or the laptop until the drive is connected.

## Download

[Download ZimaView-Setup.exe](https://github.com/bilalazeem1047/ZimaView/releases/latest/download/ZimaView-Setup.exe) (Windows, 64-bit). It installs for your user only and needs no administrator rights.

The setup is not signed with a paid certificate, so Windows may warn you the first time:

1. If your browser says the file is not commonly downloaded, choose to keep it.
2. Open the file. If a blue box says "Windows protected your PC", click **More info**.
3. Click **Run anyway**.

## Updates

ZimaView keeps an icon in the tray and starts it when you log in. While it is there, ZimaView looks for a new release about a minute after it starts and then every 6 hours. A new release is downloaded in the background and checked against the author's signature. Then the tray icon gets a dot: click **Update ZimaView** in its menu, or the update goes in at the next start. If you quit it from the tray, updates wait until you open ZimaView again. Settings > General also has a **Check for updates** button.

## What goes over the internet

Your photos, videos and what ZimaView learns about them stay on your computer. It uses the internet only for:

- the update check and update downloads, from GitHub;
- map tiles around your photo locations, from Protomaps (so Protomaps can see which areas are asked for);
- the models for face recognition and search by description, only when you ask for them in Settings (from Hugging Face, GitHub and PyPI).

## Where your data is

In the `data` folder beside `ZimaView.exe`; for an installed copy that is `%LOCALAPPDATA%\Programs\ZimaView\data`. Updating and uninstalling leave it alone.

## Build from source

Rust (stable) on Windows. `.\build.ps1` builds and installs into `app\`; `.\build.ps1 -Test` runs the tests first. Video needs `libmpv-2.dll` (from an mpv build) in `app\`.

If ZimaView is running, the build is staged instead: click Update ZimaView in the tray menu, or it goes in at the next start. `.\build.ps1 -Rollback` puts back the version before the last one, the same way.

## Licence

ZimaView is free software under the [GNU General Public License, version 3](LICENSE). The bundled video player, libmpv from the [mpv](https://mpv.io) project, is GPL too. The setup installs `THIRD-PARTY.txt` with the licences of everything else it includes. Map data is (c) OpenStreetMap contributors.

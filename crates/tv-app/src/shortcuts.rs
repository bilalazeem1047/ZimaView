//! Keyboard shortcuts: the commands that can be rebound, their keys, and
//! whether menus show them (kept in `<data dir>/shortcuts`).
use eframe::egui::{Key, Modifiers};
use std::path::Path;

/// Where a command is live.
pub const GRID: u8 = 1;
pub const PHOTO: u8 = 2;
pub const GIF: u8 = 4;
pub const VIDEO: u8 = 8;
pub const EDIT: u8 = 16;
pub const VIEW: u8 = PHOTO | GIF | VIDEO;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cmd {
    NextTab,
    PrevTab,
    Sidebar,
    Search,
    Fullscreen,
    Undo,
    Redo,
    Delete,
    Lock,
    Rotate,
    ScrollUp,
    ScrollDown,
    SelectAll,
    Next,
    Prev,
    First,
    Last,
    Info,
    InfoUp,
    InfoDown,
    ViewFull,
    Hide,
    Fit,
    Actual,
    Edit,
    RotateBack,
    Flip,
    Overlays,
    Copy,
    Duplicate,
    Play,
    Back10,
    Back5,
    Forward5,
    FrameBack,
    FrameNext,
    VolumeUp,
    VolumeDown,
    Mute,
    Loop,
    Trim,
    TrimStart,
    TrimEnd,
    EditDone,
}

/// A key and the modifiers held with it (ctrl: Cmd on a Mac).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Chord {
    pub key: Key,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

const fn plain(key: Key) -> Chord {
    Chord { key, ctrl: false, alt: false, shift: false }
}
const fn ctrl(key: Key) -> Chord {
    Chord { key, ctrl: true, alt: false, shift: false }
}
const fn alt(key: Key) -> Chord {
    Chord { key, ctrl: false, alt: true, shift: false }
}
const fn shift(key: Key) -> Chord {
    Chord { key, ctrl: false, alt: false, shift: true }
}
const fn ctrl_shift(key: Key) -> Chord {
    Chord { key, ctrl: true, alt: false, shift: true }
}

impl Chord {
    pub fn of(key: Key, mods: Modifiers) -> Chord {
        Chord { key, ctrl: mods.command, alt: mods.alt, shift: mods.shift }
    }

    fn with_mods(&self, name: &str) -> String {
        let mut s = String::new();
        for (on, m) in [(self.ctrl, "Ctrl+"), (self.alt, "Alt+"), (self.shift, "Shift+")] {
            if on {
                s.push_str(m);
            }
        }
        s.push_str(name);
        s
    }

    /// As saved (and read back).
    pub fn text(&self) -> String {
        self.with_mods(self.key.name())
    }

    pub fn parse(s: &str) -> Option<Chord> {
        let mut parts: Vec<&str> = s.trim().split('+').collect();
        let mut c = plain(Key::from_name(parts.pop()?)?);
        for m in parts {
            match m {
                "Ctrl" => c.ctrl = true,
                "Alt" => c.alt = true,
                "Shift" => c.shift = true,
                _ => return None,
            }
        }
        Some(c)
    }

    /// As shown.
    pub fn label(&self) -> String {
        self.with_mods(match self.key {
            Key::Comma => ",",
            Key::Period => ".",
            Key::Slash => "/",
            Key::Semicolon => ";",
            Key::Quote => "'",
            Key::Backtick => "`",
            Key::OpenBracket => "[",
            Key::CloseBracket => "]",
            Key::Backslash => "\\",
            Key::Minus => "-",
            Key::Plus => "+",
            Key::Equals => "=",
            Key::PageUp => "Page Up",
            Key::PageDown => "Page Down",
            Key::ArrowUp => "Up",
            Key::ArrowDown => "Down",
            Key::ArrowLeft => "Left",
            Key::ArrowRight => "Right",
            k => k.name(),
        })
    }
}

/// One command's line in the table.
pub struct Info {
    pub cmd: Cmd,
    pub id: &'static str,
    pub label: &'static str,
    pub group: &'static str,
    pub default: &'static [Chord],
    pub live: u8,
    /// Shift held never counts as the unshifted chord.
    pub strict: bool,
}

const fn row(cmd: Cmd, id: &'static str, label: &'static str, group: &'static str, default: &'static [Chord], live: u8) -> Info {
    Info { cmd, id, label, group, default, live, strict: false }
}
const fn strict(cmd: Cmd, id: &'static str, label: &'static str, group: &'static str, default: &'static [Chord], live: u8) -> Info {
    Info { cmd, id, label, group, default, live, strict: true }
}

/// In `Cmd`'s order.
pub static TABLE: [Info; 44] = [
    strict(Cmd::NextTab, "next_tab", "Next tab", "General", &[ctrl(Key::Tab)], GRID),
    strict(Cmd::PrevTab, "prev_tab", "Previous tab", "General", &[ctrl_shift(Key::Tab)], GRID),
    row(Cmd::Sidebar, "sidebar", "Show or hide the sidebar", "General", &[ctrl(Key::Q)], GRID),
    row(Cmd::Search, "search", "Search", "General", &[ctrl(Key::F)], GRID),
    row(Cmd::Fullscreen, "fullscreen", "Full screen", "General", &[plain(Key::F11), alt(Key::F)], GRID | VIEW),
    row(Cmd::Undo, "undo", "Undo", "General", &[ctrl(Key::Z)], GRID | VIEW | EDIT),
    row(Cmd::Redo, "redo", "Redo", "General", &[ctrl(Key::Y), ctrl_shift(Key::Z)], GRID | VIEW | EDIT),
    row(Cmd::Delete, "delete", "Delete", "General", &[plain(Key::Delete), plain(Key::X)], GRID | VIEW),
    strict(Cmd::Lock, "lock", "Move to Locked Folder", "General", &[ctrl(Key::L)], GRID | VIEW),
    row(Cmd::Rotate, "rotate", "Rotate", "General", &[plain(Key::R)], GRID | VIEW | EDIT),
    row(Cmd::ScrollUp, "scroll_up", "Scroll up", "Grid", &[plain(Key::ArrowUp)], GRID),
    row(Cmd::ScrollDown, "scroll_down", "Scroll down", "Grid", &[plain(Key::ArrowDown)], GRID),
    strict(Cmd::SelectAll, "select_all", "Select all", "Grid", &[ctrl(Key::A)], GRID),
    row(Cmd::Next, "next", "Next", "Viewer", &[plain(Key::ArrowRight), plain(Key::PageDown)], VIEW),
    row(Cmd::Prev, "prev", "Previous", "Viewer", &[plain(Key::ArrowLeft), plain(Key::PageUp), plain(Key::Backspace)], VIEW),
    row(Cmd::First, "first", "First", "Viewer", &[plain(Key::Home)], VIEW),
    row(Cmd::Last, "last", "Last", "Viewer", &[plain(Key::End)], VIEW),
    row(Cmd::Info, "info", "Info", "Viewer", &[plain(Key::I)], VIEW),
    strict(Cmd::InfoUp, "info_up", "Open info", "Viewer", &[plain(Key::ArrowUp)], VIEW),
    strict(Cmd::InfoDown, "info_down", "Close info, zoom or the viewer", "Viewer", &[plain(Key::ArrowDown)], VIEW),
    row(Cmd::ViewFull, "view_full", "Full screen", "Viewer", &[plain(Key::F)], VIEW),
    row(Cmd::Hide, "hide", "Hide the controls", "Viewer", &[plain(Key::B)], VIEW),
    row(Cmd::Fit, "fit", "Fit to window", "Viewer", &[plain(Key::Num0)], VIEW),
    row(Cmd::Actual, "actual", "Actual size", "Viewer", &[plain(Key::Num1)], VIEW),
    row(Cmd::Edit, "edit", "Edit", "Viewer", &[plain(Key::E), plain(Key::C)], VIEW),
    row(Cmd::RotateBack, "rotate_back", "Rotate the other way", "Viewer", &[shift(Key::R)], VIEW | EDIT),
    row(Cmd::Flip, "flip", "Flip horizontally", "Viewer", &[plain(Key::V)], VIEW | EDIT),
    row(Cmd::Overlays, "overlays", "Snap overlay on or off", "Viewer", &[plain(Key::G)], VIEW),
    strict(Cmd::Copy, "copy", "Copy", "Viewer", &[ctrl(Key::C)], VIEW | EDIT),
    strict(Cmd::Duplicate, "duplicate", "Duplicate", "Viewer", &[ctrl(Key::D)], VIEW),
    row(Cmd::Play, "play", "Play or pause", "Video", &[plain(Key::K)], VIDEO),
    row(Cmd::Back10, "back_10", "Back 10 seconds", "Video", &[plain(Key::J)], VIDEO),
    row(Cmd::Back5, "back_5", "Back 5 seconds", "Video", &[shift(Key::ArrowLeft)], VIDEO),
    row(Cmd::Forward5, "forward_5", "Forward 5 seconds", "Video", &[shift(Key::ArrowRight)], VIDEO),
    row(Cmd::FrameBack, "frame_back", "Previous frame", "Video", &[plain(Key::Comma)], VIDEO),
    row(Cmd::FrameNext, "frame_next", "Next frame", "Video", &[plain(Key::Period)], VIDEO),
    row(Cmd::VolumeUp, "volume_up", "Volume up", "Video", &[shift(Key::ArrowUp)], VIDEO),
    row(Cmd::VolumeDown, "volume_down", "Volume down", "Video", &[shift(Key::ArrowDown)], VIDEO),
    row(Cmd::Mute, "mute", "Mute", "Video", &[plain(Key::M)], VIDEO | EDIT),
    row(Cmd::Loop, "loop", "Loop", "Video", &[plain(Key::L)], VIDEO),
    row(Cmd::Trim, "trim", "Trim", "Video", &[plain(Key::T)], GIF | VIDEO),
    row(Cmd::TrimStart, "trim_start", "Trim start here", "Video", &[plain(Key::I)], GIF | VIDEO | EDIT),
    row(Cmd::TrimEnd, "trim_end", "Trim end here", "Video", &[plain(Key::O)], GIF | VIDEO | EDIT),
    row(Cmd::EditDone, "edit_done", "Finish editing", "Editor", &[plain(Key::E)], EDIT),
];

/// The keys as they are now.
#[derive(Clone)]
pub struct Binds {
    /// Per command, in `TABLE`'s order.
    chords: Vec<Vec<Chord>>,
    /// The first chord as menus show it, or empty.
    hints: Vec<String>,
    pub in_menus: bool,
}

impl Binds {
    fn defaults() -> Binds {
        let mut b = Binds { chords: TABLE.iter().map(|i| i.default.to_vec()).collect(), hints: Vec::new(), in_menus: false };
        b.rehint();
        b
    }

    fn rehint(&mut self) {
        self.hints = self.chords.iter().map(|v| v.first().map(|c| c.label().replace("Delete", "Del")).unwrap_or_default()).collect();
    }

    pub fn load(dir: &Path) -> Binds {
        let mut b = Binds::defaults();
        let Ok(s) = std::fs::read_to_string(dir.join("shortcuts")) else { return b };
        for line in s.lines() {
            let Some((id, rest)) = line.split_once('=') else { continue };
            let (id, rest) = (id.trim(), rest.trim());
            if id == "in_menus" {
                b.in_menus = rest == "on";
                continue;
            }
            let Some(i) = TABLE.iter().position(|c| c.id == id) else { continue };
            if rest.is_empty() {
                b.chords[i].clear();
            } else if let Some(v) = rest.split(',').map(Chord::parse).collect::<Option<Vec<_>>>() {
                b.chords[i] = v;
            }
        }
        b.rehint();
        b
    }

    pub fn save(&self, dir: &Path) {
        let mut s = String::new();
        for (info, v) in TABLE.iter().zip(&self.chords) {
            if v.as_slice() != info.default {
                let keys: Vec<String> = v.iter().map(Chord::text).collect();
                s += &format!("{}={}\n", info.id, keys.join(", "));
            }
        }
        if self.in_menus {
            s += "in_menus=on\n";
        }
        let _ = std::fs::write(dir.join("shortcuts"), s);
    }

    pub fn chords(&self, cmd: Cmd) -> &[Chord] {
        &self.chords[cmd as usize]
    }

    pub fn hint(&self, cmd: Cmd) -> &str {
        &self.hints[cmd as usize]
    }

    /// Is this key press `cmd`'s? `here`: where the press landed.
    pub fn hit(&self, cmd: Cmd, key: Key, mods: Modifiers, here: u8) -> bool {
        let mut c = Chord::of(key, mods);
        // (the same key may mean something else elsewhere)
        if TABLE[cmd as usize].live & here == 0 {
            return false;
        }
        let mine = &self.chords[cmd as usize];
        if mine.contains(&c) {
            return true;
        }
        // Shift along for the ride, unless something here wants it
        if !c.shift || TABLE[cmd as usize].strict || TABLE.iter().zip(&self.chords).any(|(i, v)| i.live & here != 0 && v.contains(&c)) {
            return false;
        }
        c.shift = false;
        mine.contains(&c)
    }

    /// Put `chord` in `cmd`'s slot, taking it from whatever else is live in
    /// the same places. Returns the labels of the commands that lost it.
    pub fn set(&mut self, cmd: Cmd, slot: usize, chord: Chord) -> Vec<&'static str> {
        let mut lost = Vec::new();
        let live = TABLE[cmd as usize].live;
        for (info, v) in TABLE.iter().zip(self.chords.iter_mut()) {
            // (Info and Trim start here share I: a photo has no trim)
            let shared = matches!((cmd, info.cmd), (Cmd::Info, Cmd::TrimStart) | (Cmd::TrimStart, Cmd::Info));
            if info.cmd != cmd && info.live & live != 0 && !shared && v.contains(&chord) {
                v.retain(|c| *c != chord);
                lost.push(info.label);
            }
        }
        let v = &mut self.chords[cmd as usize];
        if slot < v.len() {
            v[slot] = chord;
        } else {
            v.push(chord);
        }
        let mut seen = Vec::new();
        v.retain(|c| {
            let new = !seen.contains(c);
            seen.push(*c);
            new
        });
        self.rehint();
        lost
    }

    /// Default keys again (the menu setting stays).
    pub fn reset(&mut self) {
        *self = Binds { in_menus: self.in_menus, ..Binds::defaults() };
    }

    pub fn is_default(&self) -> bool {
        TABLE.iter().zip(&self.chords).all(|(i, v)| v.as_slice() == i.default)
    }
}

/// A key that only modifies others.
pub fn is_modifier(key: Key) -> bool {
    use Key::*;
    matches!(key, ShiftLeft | ShiftRight | ControlLeft | ControlRight | AltLeft | AltRight | SuperLeft | SuperRight | Fn)
}

/// Keys that can't be a shortcut.
pub fn refused(c: Chord) -> bool {
    matches!(c.key, Key::Enter | Key::Space | Key::Copy | Key::Cut | Key::Paste)
        || c.key == Key::Tab && !c.ctrl
        || matches!(c.key, Key::X | Key::V) && c.ctrl
        || is_modifier(c.key)
}

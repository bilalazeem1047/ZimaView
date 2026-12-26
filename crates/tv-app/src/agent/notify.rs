//! Toasts: building the XML (pure, tested) and showing it through WinRT.
//! Buttons are `myphotos-agent:` links, so they work from the Action Center too.

use super::sys::{AUMID, SCHEME};
use anyhow::Result;
use std::collections::HashMap;
use tv_backup::{MoveSummary, RunSummary};
use windows::core::HSTRING;
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{NotificationData, ToastNotification, ToastNotificationManager, ToastNotifier};

const GROUP: &str = "myphotos";
const PROGRESS_TAG: &str = "job";

/// Text safe inside XML elements and attributes.
pub(crate) fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => o.push(c),
        }
    }
    o
}

/// The link a button or the agent's own menu sends.
pub(crate) fn link(cmd: &str) -> String {
    format!("{SCHEME}:{cmd}")
}

/// A toast with up to three lines and link buttons `(label, command)`.
pub(crate) fn toast_xml(title: &str, lines: &[String], buttons: &[(&str, String)]) -> String {
    let mut x = String::from("<toast><visual><binding template=\"ToastGeneric\">");
    x.push_str(&format!("<text>{}</text>", esc(title)));
    for l in lines.iter().take(2) {
        x.push_str(&format!("<text>{}</text>", esc(l)));
    }
    x.push_str("</binding></visual>");
    if !buttons.is_empty() {
        x.push_str("<actions>");
        for (label, cmd) in buttons {
            x.push_str(&format!("<action content=\"{}\" activationType=\"protocol\" arguments=\"{}\"/>", esc(label), esc(&link(cmd))));
        }
        x.push_str("</actions>");
    }
    x.push_str("</toast>");
    x
}

/// The progress toast: every value is bound, so updates change it in place.
/// Without a `<text>`, Windows puts "New notification" on top.
pub(crate) fn progress_xml() -> String {
    bar_xml(&format!("<actions><action content=\"Cancel\" activationType=\"protocol\" arguments=\"{}\"/></actions>", esc(&link("cancel"))))
}

/// A silent toast with a title and a bar, all of it bound.
fn bar_xml(actions: &str) -> String {
    format!(
        "<toast><visual><binding template=\"ToastGeneric\">\
         <text>{{title}}</text>\
         <progress value=\"{{value}}\" valueStringOverride=\"{{valueText}}\" status=\"{{status}}\"/>\
         </binding></visual>{actions}<audio silent=\"true\"/></toast>"
    )
}

/// "1 item", "5 items".
pub(crate) fn items(n: u64) -> String {
    if n == 1 { "1 item".into() } else { format!("{n} items") }
}

/// "340 MB", "1.2 GB".
pub(crate) fn size_text(b: u64) -> String {
    const KB: f64 = 1024.0;
    let f = b as f64;
    if f >= KB * KB * KB {
        format!("{:.1} GB", f / (KB * KB * KB))
    } else if f >= KB * KB {
        format!("{:.0} MB", f / (KB * KB))
    } else {
        format!("{:.0} KB", (f / KB).max(1.0))
    }
}

fn add_failed(title: &mut String, failed: u64) {
    if failed > 0 {
        if !title.is_empty() && !title.ends_with('.') {
            title.push('.');
        }
        title.push_str(&format!(" {failed} couldn't be copied."));
    }
}

/// Title and extra lines for a finished backup. `label` is the drive's name.
pub(crate) fn backup_end(name: &str, label: &str, laptop: bool, s: &RunSummary) -> (String, Vec<String>) {
    let mut title = if s.cancelled {
        format!("Stopped. Copied {}.", items(s.copied))
    } else if s.copied == 0 && s.failed == 0 {
        format!("Nothing new on {name}")
    } else if s.copied == 0 {
        String::new()
    } else if laptop {
        format!("Saved {} on this laptop. They move to {label} when it's plugged in.", items(s.copied))
    } else {
        let n = if s.copied == 1 { "1 new item".to_string() } else { format!("{} new items", s.copied) };
        format!("Backed up {n} to {label}")
    };
    add_failed(&mut title, s.failed);
    let mut title = title.trim().to_string();
    if title.is_empty() {
        title = format!("Nothing copied from {name}");
    }
    let mut lines: Vec<String> = Vec::new();
    if s.no_room > 0 {
        lines.push(format!("{} didn't fit. They stay on the phone.", items(s.no_room)));
    }
    if !s.hints.is_empty() {
        lines.push(s.hints.join(" "));
    }
    (title, lines)
}

/// `line` under the others. A toast keeps two, so the others share one.
pub(crate) fn with_line(mut lines: Vec<String>, line: String) -> Vec<String> {
    if lines.len() > 1 {
        lines = vec![lines.join(" ")];
    }
    lines.push(line);
    lines
}

/// The button that starts the scan of what waits for one.
pub(crate) fn scan_button() -> (&'static str, String) {
    ("Scan for Faces", "scan".into())
}

/// Title, line and buttons once files have landed on the laptop. `moving`: the
/// drive's name when a move follows by itself, and whether after a scan. `scan`: files wait for one.
/// `export`: the device whose files can go to the drive now.
pub(crate) fn imported(name: &str, s: &RunSummary, moving: Option<(&str, bool)>, scan: bool, export: Option<i64>) -> (&'static str, String, Vec<(&'static str, String)>) {
    let mut line = format!("{} from {name}.", items(s.copied));
    if s.failed == 0 && s.no_room == 0 && !s.cancelled {
        line.push_str(" Safe to unplug the phone.");
    } else {
        if s.cancelled {
            line.push_str(" Stopped early.");
        }
        add_failed(&mut line, s.failed);
        if s.no_room > 0 {
            line.push_str(&format!(" {} didn't fit. They stay on the phone.", items(s.no_room)));
        }
    }
    for h in &s.hints {
        line.push(' ');
        line.push_str(h);
    }
    if let Some((label, after_scan)) = moving {
        let when = if after_scan { "after the scan" } else { "now" };
        line.push_str(&format!(" Moving to {label} {when}."));
    }
    let mut buttons = Vec::new();
    if scan {
        buttons.push(scan_button());
    }
    if let Some(id) = export {
        buttons.push(("Export to Drive", format!("move?d={id}")));
    }
    ("Imported to Laptop", line, buttons)
}

/// Title and extra lines for a finished move.
pub(crate) fn move_end(label: &str, s: &MoveSummary) -> (String, Vec<String>) {
    let mut title = if s.cancelled { format!("Stopped. Moved {}.", items(s.moved + s.skipped)) } else { format!("Moved {} to {label}", items(s.moved + s.skipped)) };
    add_failed(&mut title, s.failed);
    let mut lines = Vec::new();
    if s.no_room > 0 {
        lines.push(format!("{} stay on the laptop. The drive is full.", items(s.no_room)));
    }
    (title, lines)
}

/// Shows toasts as the agent. Failures are returned so the caller can log them.
pub(crate) struct Notifier {
    notifier: Option<ToastNotifier>,
    progress: Option<ToastNotification>,
    /// "Checking" toasts that are up, by phone key: the tag and the toast.
    checks: HashMap<String, (String, ToastNotification)>,
    seq: u32,
}

impl Notifier {
    pub(crate) fn new() -> (Notifier, Option<String>) {
        match ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID)) {
            Ok(n) => (Notifier { notifier: Some(n), progress: None, checks: HashMap::new(), seq: 0 }, None),
            Err(e) => (Notifier { notifier: None, progress: None, checks: HashMap::new(), seq: 0 }, Some(format!("toast notifier: {e}"))),
        }
    }

    fn make(xml: &str, tag: &str) -> Result<ToastNotification> {
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(xml))?;
        let t = ToastNotification::CreateToastNotification(&doc)?;
        t.SetTag(&HSTRING::from(tag))?;
        t.SetGroup(&HSTRING::from(GROUP))?;
        Ok(t)
    }

    /// Show (or replace, by tag) a toast.
    pub(crate) fn show(&self, tag: &str, title: &str, lines: &[String], buttons: &[(&str, String)]) -> Result<()> {
        let Some(n) = &self.notifier else { anyhow::bail!("no toast notifier") };
        let t = Self::make(&toast_xml(title, lines, buttons), tag)?;
        n.Show(&t)?;
        Ok(())
    }

    fn data(&mut self, title: &str, status: &str, value: Option<f64>, text: &str) -> Result<NotificationData> {
        let d = NotificationData::new()?;
        let m = d.Values()?;
        m.Insert(&HSTRING::from("title"), &HSTRING::from(title))?;
        m.Insert(&HSTRING::from("status"), &HSTRING::from(status))?;
        m.Insert(&HSTRING::from("value"), &HSTRING::from(value.map_or("indeterminate".to_string(), |v| format!("{:.3}", v.clamp(0.0, 1.0)))))?;
        m.Insert(&HSTRING::from("valueText"), &HSTRING::from(text))?;
        self.seq += 1;
        d.SetSequenceNumber(self.seq)?;
        Ok(d)
    }

    /// Show the progress toast, or update it in place.
    pub(crate) fn progress(&mut self, title: &str, status: &str, value: Option<f64>, text: &str) -> Result<()> {
        let Some(n) = self.notifier.clone() else { anyhow::bail!("no toast notifier") };
        let data = self.data(title, status, value, text)?;
        if self.progress.is_some() {
            n.UpdateWithTagAndGroup(&data, &HSTRING::from(PROGRESS_TAG), &HSTRING::from(GROUP))?;
        } else {
            let t = Self::make(&progress_xml(), PROGRESS_TAG)?;
            t.SetData(&data)?;
            n.Show(&t)?;
            self.progress = Some(t);
        }
        Ok(())
    }

    /// Show a phone's "Checking" toast, its bar moving on its own. Left
    /// alone when already shown, dismissed or not.
    pub(crate) fn check_show(&mut self, key: &str, tag: &str, title: &str) -> Result<()> {
        if self.checks.contains_key(key) {
            return Ok(());
        }
        let Some(n) = self.notifier.clone() else { anyhow::bail!("no toast notifier") };
        let data = self.data(title, "Checking", None, "")?;
        let t = Self::make(&bar_xml(""), tag)?;
        t.SetData(&data)?;
        n.Show(&t)?;
        self.checks.insert(key.to_string(), (tag.to_string(), t));
        Ok(())
    }

    /// Fill its bar. Nothing for a phone without one; a dismissed one stays away.
    pub(crate) fn check_update(&mut self, key: &str, title: &str, value: f64) {
        let Some(tag) = self.checks.get(key).map(|c| c.0.clone()) else { return };
        let Some(n) = self.notifier.clone() else { return };
        if let Ok(data) = self.data(title, "Checking", Some(value), &format!("{:.0}%", value.clamp(0.0, 1.0) * 100.0)) {
            let _ = n.UpdateWithTagAndGroup(&data, &HSTRING::from(tag.as_str()), &HSTRING::from(GROUP));
        }
    }

    /// Another toast with its tag is about to replace it.
    pub(crate) fn check_forget(&mut self, key: &str) {
        self.checks.remove(key);
    }

    /// Take away the "Checking" toasts of the phones `keep` says no to.
    pub(crate) fn check_retain(&mut self, keep: impl Fn(&str) -> bool) {
        let n = &self.notifier;
        self.checks.retain(|key, (_, t)| {
            let keep = keep(key);
            if let (false, Some(n)) = (keep, n) {
                let _ = n.Hide(&*t);
            }
            keep
        });
    }

    /// Take the progress toast away.
    pub(crate) fn end_progress(&mut self) {
        if let (Some(n), Some(t)) = (&self.notifier, self.progress.take()) {
            let _ = n.Hide(&t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_xml() {
        assert_eq!(esc("A&B <x> \"q\" 'a'"), "A&amp;B &lt;x&gt; &quot;q&quot; &apos;a&apos;");
        assert_eq!(esc("a\u{1}b"), "ab");
    }

    #[test]
    fn builds_toast_with_buttons() {
        let x = toast_xml("Back up <Ann's phone>?", &["line & two".into()], &[("Back up", "backup?d=3".into()), ("Not now", "later?d=3".into())]);
        assert!(x.contains("<text>Back up &lt;Ann&apos;s phone&gt;?</text>"));
        assert!(x.contains("<text>line &amp; two</text>"));
        assert!(x.contains("<action content=\"Back up\" activationType=\"protocol\" arguments=\"myphotos-agent:backup?d=3\"/>"));
        assert!(x.starts_with("<toast>") && x.ends_with("</toast>"));
        assert!(!toast_xml("t", &[], &[]).contains("<actions>"));
    }

    #[test]
    fn progress_has_bound_fields() {
        let x = progress_xml();
        for f in ["{value}", "{valueText}", "{status}", "{title}"] {
            assert!(x.contains(f), "{f}");
        }
        assert!(x.contains("<text>{title}</text>"));
        assert!(!x.contains(" title="));
    }

    #[test]
    fn a_third_line_is_never_dropped() {
        let q = "c.".to_string();
        assert_eq!(with_line(Vec::new(), q.clone()), vec![q.clone()]);
        assert_eq!(with_line(vec!["a.".into(), "b.".into()], q.clone()), vec!["a. b.".to_string(), q]);
    }

    #[test]
    fn import_toast() {
        let mut s = RunSummary { copied: 2, ..Default::default() };
        let (title, line, buttons) = imported("Pixel", &s, None, true, Some(4));
        assert_eq!(title, "Imported to Laptop");
        assert_eq!(line, "2 items from Pixel. Safe to unplug the phone.");
        assert_eq!(buttons, vec![("Scan for Faces", "scan".to_string()), ("Export to Drive", "move?d=4".to_string())]);
        let (_, line, buttons) = imported("Pixel", &s, Some(("Backup", false)), false, None);
        assert!(line.ends_with("Safe to unplug the phone. Moving to Backup now."));
        assert!(buttons.is_empty());
        let line = imported("Pixel", &s, Some(("Backup", true)), false, None).1;
        assert!(line.ends_with("Moving to Backup after the scan."));
        s.failed = 1;
        s.no_room = 3;
        s.hints.push("Unlock it.".into());
        let line = imported("Pixel", &s, None, true, None).1;
        assert_eq!(line, "2 items from Pixel. 1 couldn't be copied. 3 items didn't fit. They stay on the phone. Unlock it.");
    }

    #[test]
    fn end_texts() {
        let mut s = RunSummary { copied: 12, ..Default::default() };
        assert_eq!(backup_end("Pixel", "Backup", false, &s).0, "Backed up 12 new items to Backup");
        assert_eq!(backup_end("Pixel", "Backup", true, &s).0, "Saved 12 items on this laptop. They move to Backup when it's plugged in.");
        s.failed = 2;
        assert_eq!(backup_end("Pixel", "Backup", false, &s).0, "Backed up 12 new items to Backup. 2 couldn't be copied.");
        s = RunSummary::default();
        assert_eq!(backup_end("Pixel", "Backup", false, &s).0, "Nothing new on Pixel");
        s.hints.push("Unlock it.".into());
        assert_eq!(backup_end("Pixel", "Backup", false, &s).1, vec!["Unlock it.".to_string()]);
        let m = MoveSummary { moved: 3, failed: 1, ..Default::default() };
        assert_eq!(move_end("Backup", &m).0, "Moved 3 items to Backup. 1 couldn't be copied.");
    }

    #[test]
    fn sizes() {
        assert_eq!(size_text(500), "1 KB");
        assert_eq!(size_text(5 << 20), "5 MB");
        assert_eq!(size_text(3 << 29), "1.5 GB");
        assert_eq!(items(1), "1 item");
    }
}

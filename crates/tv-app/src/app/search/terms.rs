//! Reading the search text one term at a time, and whether an item matches
//! what was read.

use super::*;
use std::collections::HashMap;
use tv_people::MediaRef;

/// A `-` that was split off a word, and the marker of an excluded "quote".
const DASH: &str = "\u{2}";
pub(super) const QUOTED: char = '\u{1}';

#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::app) enum Missing {
    Place,
    Date,
    Faces,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::app) enum Shape {
    Portrait,
    Landscape,
    Square,
    Pano,
}

/// Video short side, or photo megapixels: from..=to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::app) enum Res {
    Video(u32, u32),
    Mp(f32, f32),
}

pub(super) const WEAK: &[&str] = &["portrait", "portraits", "landscape", "landscapes", "vertical", "horizontal", "square", "squares", "night", "nights", "raw", "zoomed", "fall", "spring", "groups", "around"];
const NEGATE: &[&str] = &[DASH, "without", "not", "no", "except", "excluding"];
const JOIN: &[&str] = &["and", "or", "nor", "/"];
const WEEKDAYS: [&str; 7] = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
const SEASONS: [&str; 5] = ["spring", "summer", "autumn", "fall", "winter"];
const RAMADAN: &[&str] = &["ramadan", "ramzan", "ramadhan", "ramazan", "ramadaan", "ramzaan"];
const PEOPLE: &[&str] = &["people", "person", "persons"];
const EXTS: &[(&str, &[&str])] = &[("heic", &["heic", "heif"]), ("jpg", &["jpg", "jpeg"]), ("jpeg", &["jpg", "jpeg"]), ("png", &["png"]), ("webp", &["webp"]), ("mov", &["mov"]), ("mp4", &["mp4"]), ("avi", &["avi"]), ("mkv", &["mkv"]), ("raw", &["cr2", "cr3", "nef", "arw", "dng", "raf", "orf", "rw2"]), ("cr2", &["cr2"]), ("cr3", &["cr3"]), ("nef", &["nef"]), ("arw", &["arw"]), ("dng", &["dng"]), ("raf", &["raf"]), ("orf", &["orf"]), ("rw2", &["rw2"])];
/// Starts of these, at the end of the text, are still being typed.
const NEW_WORDS: &[&str] = &["without", "except", "excluding", "nobody", "missing", "location", "locations", "gps", "date", "dates", "faces", "people", "person", "group", "groups", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday", "weekend", "weekends", "weekdays", "spring", "summer", "autumn", "winter", "portrait", "landscape", "vertical", "horizontal", "square", "panorama", "panoramic", "night", "heic", "heif", "jpeg", "webp", "near", "around", "close", "within", "ramadan", "ramzan", "december", "ultrawide", "ultra", "telephoto", "zoomed", "selfie", "selfies", "iso", "high", "megapixels", "1080p", "720p", "snaps", "snapchats", "memories"];

/// What the terms are read against.
pub(super) struct Reader<'a> {
    pub words: Vec<String>,
    pub names: Vec<(i64, Vec<String>)>,
    pub places: &'a tv_map::places::PlaceIndex,
    pub devices: &'a [String],
    pub folders: &'a [String],
    /// Folded "quoted" text that was excluded (the `QUOTED` words index it).
    pub quoted: Vec<String>,
    pub open_end: bool,
    pub now: chrono::NaiveDateTime,
    /// Weak words and "or" count (not when a description is being read).
    pub weak: bool,
    /// Something in this reading is given back to a description.
    pub gave: bool,
}

/// The words, with "john/jane" and "-john" taken apart.
pub(super) fn split_words(words: Vec<String>, names: &[(i64, Vec<String>)]) -> Vec<String> {
    let person = |w: &str| !w.is_empty() && names.iter().any(|(_, n)| n[0].starts_with(w));
    let mut out = Vec::new();
    for w in words {
        let mut w = w.as_str();
        if let Some(r) = w.strip_prefix('-').filter(|r| r.starts_with(|c: char| c.is_alphabetic() || c == QUOTED)) {
            out.push(DASH.to_string());
            w = r;
        }
        // only where a person follows ("w/" and "1/2" stay)
        while let Some((a, b)) = w.split_once('/') {
            let next = b.split('/').next().unwrap_or("");
            if a.is_empty() || !(person(next) || (b.is_empty() && person(a))) {
                if a.is_empty() && person(next) {
                    out.push("/".into());
                    w = b;
                    continue;
                }
                break;
            }
            out.push(a.to_string());
            out.push("/".into());
            w = b;
        }
        if !w.is_empty() {
            out.push(w.to_string());
        }
    }
    out
}

fn day_secs(d: chrono::NaiveDate) -> i64 {
    d.and_hms_opt(0, 0, 0).map_or(0, |t| t.and_utc().timestamp())
}

/// "25", "25th": a day of the month.
fn day_of(w: &str) -> Option<u32> {
    let n = ["st", "nd", "rd", "th"].iter().find_map(|s| w.strip_suffix(s)).unwrap_or(w);
    n.parse().ok().filter(|d| (1..=31).contains(d) && n.len() <= 2)
}

fn fits(m: u32, d: u32) -> bool {
    d <= [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][m as usize - 1]
}

/// Season `s` (index in `SEASONS`) starting in `y`: wall-clock from..until.
fn season_range(s: usize, y: i32) -> Option<(i64, i64)> {
    let m = [3, 6, 9, 9, 12][s];
    let a = chrono::NaiveDate::from_ymd_opt(y, m, 1)?;
    Some((day_secs(a), day_secs(a.checked_add_months(chrono::Months::new(3))?)))
}

/// Every Ramadan as days since 1970, first..=last: to the day before the
/// days of Eid al-Fitr begin.
pub(super) fn ramadan_days() -> &'static [(i64, i64)] {
    static R: std::sync::OnceLock<Vec<(i64, i64)>> = std::sync::OnceLock::new();
    R.get_or_init(|| (1380..1500).map(|y| (hijri_day(y, 9, 1), hijri_day(y, 10, 1) - 2)).collect())
}

/// "last" (the latest already over) or "this" (on now, else this year's) of `all`.
fn pick(all: &[(i64, i64)], last: bool, now: chrono::NaiveDateTime) -> Vec<(i64, i64)> {
    use chrono::Datelike;
    let today = day_secs(now.date());
    if last {
        return all.iter().filter(|r| r.1 <= today).max_by_key(|r| r.0).copied().into_iter().collect();
    }
    if let Some(r) = all.iter().find(|r| r.0 <= today && today < r.1) {
        return vec![*r];
    }
    let year = now.year();
    all.iter().filter(|r| chrono::DateTime::from_timestamp(r.0, 0).is_some_and(|d| d.year() == year)).copied().collect()
}

fn to_secs(days: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut v: Vec<(i64, i64)> = days.iter().map(|(a, b)| (a * 86_400, (b + 1) * 86_400)).collect();
    v.sort_unstable();
    v
}

/// "4k", "20 mp", "iso over 1600", "selfies"…: words used.
pub(super) fn camera_at(words: &[String], i: usize, q: &mut Query) -> Option<usize> {
    let get = |j: usize| words.get(j).map(String::as_str);
    let w = get(i)?;
    let video = match w {
        "4k" => Some((2000, 2400)),
        "8k" => Some((4000, 4800)),
        "1080p" => Some((1000, 1200)),
        "720p" => Some((680, 760)),
        _ => None,
    };
    if let Some((a, b)) = video {
        q.res.push(Res::Video(a, b));
        return Some(1);
    }
    if let Some((lo, hi, k)) = mp_at(words, i) {
        q.res.push(Res::Mp(lo * 0.96, hi * 1.04));
        return Some(k);
    }
    match w {
        "ultrawide" | "ultra-wide" => q.focal.push((1, 18)),
        "ultra" if get(i + 1) == Some("wide") => {
            q.focal.push((1, 18));
            return Some(2);
        }
        "telephoto" | "tele" | "zoomed" => q.focal.push((47, u32::MAX)),
        "selfie" | "selfies" => q.selfie = true,
        "high" if get(i + 1) == Some("iso") => {
            q.iso = Some((1600, u32::MAX));
            return Some(2);
        }
        "iso" => {
            let less = get(i + 1).is_some_and(|x| LESS.contains(&x));
            let more = get(i + 1).is_some_and(|x| MORE.contains(&x));
            let j = i + 1 + (less || more) as usize;
            let v = get(j)?;
            let n = |s: &str| s.parse::<u32>().ok();
            q.iso = Some(match (n(v), v.split_once('-')) {
                (Some(v), _) if less => (0, v.saturating_sub(1)),
                (Some(v), _) if more => (v.saturating_add(1), u32::MAX),
                (Some(v), _) => (v, v),
                (None, Some((a, b))) => (n(a)?, n(b)?),
                _ => return None,
            });
            return Some(j + 1 - i);
        }
        _ => return None,
    }
    Some(1)
}

/// "20mp", "20 megapixels", "12-48mp": (from, to, words used).
fn mp_at(words: &[String], i: usize) -> Option<(f32, f32, usize)> {
    const UNIT: &[&str] = &["mp", "megapixel", "megapixels"];
    let w = words.get(i)?;
    let (body, used) = match UNIT.iter().rev().find_map(|u| w.strip_suffix(u)) {
        Some(b) => (b, 1),
        None => (w.as_str(), if words.get(i + 1).is_some_and(|x| UNIT.contains(&x.as_str())) { 2 } else { return None }),
    };
    let n = |s: &str| s.parse::<f32>().ok().filter(|n| n.is_finite());
    let (lo, hi) = match body.split_once('-') {
        Some((a, b)) => (n(a)?, n(b)?),
        None => (n(body)?, n(body)?),
    };
    Some((lo, hi, used))
}

/// One term read: where the next one starts, or the rest is half-typed.
pub(super) enum Step {
    Next(usize),
    Stop,
}

impl Reader<'_> {
    fn get(&self, j: usize) -> Option<&str> {
        self.words.get(j).map(String::as_str)
    }

    /// Nothing after `j - 1`, or one last word that starts one of `expected`.
    fn typing(&self, j: usize, expected: &[&str]) -> bool {
        match self.get(j) {
            None => true,
            Some(w) => j + 1 == self.words.len() && self.open_end && expected.iter().any(|e| e.starts_with(w)),
        }
    }

    /// A person's name at `i`: (id, words used).
    fn person(&self, i: usize) -> Option<(i64, usize)> {
        let w = self.get(i)?;
        // their whole name (longest first), else a first name
        let full = self
            .names
            .iter()
            .rev()
            .filter(|(_, n)| n.len() <= self.words.len() - i && self.words[i..i + n.len()] == n[..])
            .max_by_key(|(_, n)| n.len())
            .map(|(id, n)| (*id, n.len()));
        full.or_else(|| self.names.iter().find(|(_, n)| n[0] == w).map(|(id, _)| (*id, 1)))
    }

    /// Read the term at `i` into `q`. `top`: not one being excluded.
    pub(super) fn term(&mut self, i: usize, q: &mut Query, top: bool) -> Step {
        let w = self.words[i].clone();
        let w = w.as_str();
        let len = self.words.len();
        let open_end = self.open_end;
        if let Some(n) = w.strip_prefix(QUOTED).and_then(|n| n.parse::<usize>().ok()) {
            q.phrases.extend(self.quoted.get(n).cloned());
            return Step::Next(i + 1);
        }
        if let Some((id, used)) = self.person(i) {
            // "John or Jane": one slot, either will do
            let mut group = vec![id];
            let mut j = i + used;
            while top && matches!(self.get(j), Some("or" | "/")) {
                let Some((id, used)) = self.person(j + 1) else { break };
                group.push(id);
                j += 1 + used;
            }
            for id in &group {
                if !q.people.contains(id) {
                    q.people.push(*id);
                }
            }
            if !q.any.contains(&group) {
                q.any.push(group);
            }
            return Step::Next(j);
        }
        if half_size(&self.words, i, open_end) {
            return Step::Stop;
        }
        if let Some(k) = range_at(&self.words, i, q) {
            return Step::Next(i + k);
        }
        match phrase_at(&self.words, i, open_end, self.now) {
            Phrase::Full { whens, year, span, used } => {
                q.whens.extend(whens);
                if let Some(y) = year.filter(|y| !q.years.contains(y)) {
                    q.years.push(y);
                }
                q.span = span.or(q.span);
                return Step::Next(i + used);
            }
            // still being typed ("last week of" already reads as last week)
            Phrase::Partial if span_at(&self.words, i).is_none() => return Step::Stop,
            _ => {}
        }
        if let Some((s, k)) = span_at(&self.words, i) {
            q.span = Some(s);
            return Step::Next(i + k);
        }
        if let Some((e, k)) = eid_at(&self.words, i) {
            for x in e {
                if !q.eid.contains(&x) {
                    q.eid.push(x);
                }
            }
            return Step::Next(i + k);
        }
        // a time of day on its own ("at 3pm"): that hour
        if let Some((t, k)) = time_at(&self.words, i) {
            q.tod_after = Some(t);
            q.tod_before = Some((t + 3600) % 86_400);
            return Step::Next(i + k);
        }
        let from = i > 0 && self.words[i - 1] == "from";
        if let Some((ds, k)) = devices_at(&self.words, i, self.devices, from) {
            for d in ds {
                if !q.devices.contains(&d) {
                    q.devices.push(d);
                }
            }
            return Step::Next(i + k);
        }
        if let Some((f, k)) = fps_at(&self.words, i) {
            q.fps_eq.push(f);
            return Step::Next(i + k);
        }
        if LESS.contains(&w) || MORE.contains(&w) {
            let mut j = i + 1;
            if self.get(j) == Some("than") {
                j += 1;
            }
            let less = LESS.contains(&w);
            // "over 2 people"
            if let Some(n) = self.get(j).and_then(count_of) {
                if self.get(j + 1).is_some_and(|x| PEOPLE.contains(&x)) {
                    q.counts.push(if less { (1, n - 1) } else { (n + 1, u32::MAX) });
                    return Step::Next(j + 2);
                }
                if j + 2 == len && self.typing(j + 1, PEOPLE) {
                    return Step::Stop;
                }
            }
            if let Some((lo, hi, k)) = mp_at(&self.words, j) {
                q.res.push(if less { Res::Mp(0.0, lo - 0.001) } else { Res::Mp(hi + 0.001, f32::MAX) });
                return Step::Next(j + k);
            }
            if let Some((f, k)) = fps_at(&self.words, j) {
                if less { q.fps_max = Some(f) } else { q.fps_min = Some(f) }
                return Step::Next(j + k);
            }
            if let Some((b, k)) = size_at(&self.words, j) {
                if less { q.size_max = Some(b) } else { q.size_min = Some(b) }
                return Step::Next(j + k);
            }
            if half_size(&self.words, j, open_end) {
                return Step::Stop;
            }
            if let Some((d, k)) = dur_at(&self.words, j) {
                if less { q.dur_max = Some(d) } else { q.dur_min = Some(d) }
                return Step::Next(j + k);
            }
            // the amount is still being typed
            if j + 1 >= len && open_end || j >= len {
                return Step::Stop;
            }
            q.unknown = true;
            q.hard = true;
            return Step::Next(i + 1);
        }
        if BEFORE.contains(&w) || AFTER.contains(&w) {
            if let Some((t, used)) = time_at(&self.words, i + 1) {
                if BEFORE.contains(&w) {
                    q.tod_before = Some(t);
                } else {
                    q.tod_after = Some(t);
                }
                return Step::Next(i + 1 + used);
            }
            if let Some(((y, m), used)) = date_at(&self.words, i + 1) {
                if BEFORE.contains(&w) {
                    q.before = Some((y, if m == 0 { 1 } else { m }));
                } else {
                    q.after = Some((y, if m == 0 { 12 } else { m }));
                }
                return Step::Next(i + 1 + used);
            }
            // the date is still being typed
            if !(i + 1 == len) {
                q.unknown = true;
                q.hard = true;
            }
        } else if ONLY.contains(&w) {
            q.only = true;
        } else if LIVE.contains(&w) {
            q.live = true;
        } else if GIFS.contains(&w) {
            q.gifs = true;
        } else if VIDEOS.contains(&w) {
            q.videos = true;
        } else if PHOTOS.contains(&w) {
            q.photos = true;
        } else if SKIP.contains(&w) {
        } else if let Some(m) = month_of(w) {
            // "december 25"
            if let Some(d) = self.get(i + 1).and_then(day_of).filter(|d| fits(m, *d)) {
                let unit = self.get(i + 2).is_some_and(|x| UNITS.contains(&x) || PEOPLE.contains(&x) || x == "km" || x == "miles" || month_of(x).is_some());
                if !unit {
                    q.days.push((m, d));
                    return Step::Next(i + 2);
                }
            }
            q.months.push(m);
        } else if let Some(k) = (1..=4usize.min(len - i)).rev().find(|k| self.places.names.contains_key(&self.words[i..i + k].join(" "))) {
            let key = self.words[i..i + k].join(" ");
            if !q.places.contains(&key) {
                q.places.push(key);
            }
            return Step::Next(i + k);
        } else if let Some(y) = year_of(w) {
            // "2023 winter": that winter, not the calendar year
            if !self.get(i + 1).is_some_and(|x| SEASONS.contains(&x) && (self.weak || !WEAK.contains(&x))) {
                q.years.push(y);
            }
        } else if let Some(k) = snaps_at(&self.words, i, q) {
            return Step::Next(i + k);
        } else if let Some((fs, k)) = folders_at(&self.words, i, self.folders, from) {
            for f in fs {
                if !q.folders.contains(&f) {
                    q.folders.push(f);
                }
            }
            return Step::Next(i + k);
        } else if !self.weak && (WEAK.contains(&w) || w == "or") {
            q.unknown = true;
            q.free.push(w.to_string());
        } else if let Some(step) = self.more(i, q, top) {
            return step;
        } else {
            // still being typed: the start of a name or a word
            let last = i + 1 == len && open_end;
            let typing = last
                && (self.names.iter().any(|(_, n)| n.iter().any(|nw| nw.starts_with(w)))
                    || ONLY.iter().chain(VIDEOS).chain(PHOTOS).chain(SKIP).chain(GIFS).chain(BEFORE).chain(AFTER).chain(LIVE).chain(LESS).chain(MORE).chain(UNITS).chain(MORE_WORDS).chain(NEW_WORDS).any(|k| k.starts_with(w))
                    || self.places.names.keys().any(|n| n.split(' ').any(|nw| nw.starts_with(w)))
                    || self.devices.iter().any(|d| words_of(d).iter().any(|dw| dw.starts_with(w)))
                    || self.folders.iter().any(|f| words_of(f).iter().any(|fw| fw.starts_with(w)))
                    || w.starts_with(|c: char| c.is_ascii_digit())
                    // a "-" about to exclude something
                    || w == "-");
            if !typing {
                q.unknown = true;
                q.free.push(if w == DASH { "-".to_string() } else { w.to_string() });
            }
        }
        Step::Next(i + 1)
    }

    /// The kinds of term added after everything above (which all win over
    /// these): None when `i` starts none of them.
    fn more(&mut self, i: usize, q: &mut Query, top: bool) -> Option<Step> {
        use chrono::{Datelike, Duration as D};
        let w = self.words[i].clone();
        let w = w.as_str();
        let len = self.words.len();
        let now = self.now;
        let today = now.date();
        if WEAK.contains(&w) && top {
            self.gave = true;
        }
        if w == "or" || w == "/" {
            self.gave |= w == "or";
            return Some(Step::Next(i + 1));
        }
        if NEGATE.contains(&w) || w == "missing" {
            return self.negate(i, q);
        }
        if w == "nobody" {
            q.missing.push(vec![Missing::Faces]);
            return Some(Step::Next(i + 1));
        }
        if matches!(w, "this" | "last" | "past") {
            let last = w != "this";
            let next = self.get(i + 1)?;
            // "this mon", "last summ"
            const AFTER_THIS: &[&str] = &["day", "date", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday", "weekend", "spring", "summer", "autumn", "fall", "winter", "eid", "ramadan", "ramzan"];
            if i + 2 == len && !AFTER_THIS.contains(&next) && self.typing(i + 1, AFTER_THIS) {
                return Some(Step::Stop);
            }
            if next == "day" || next == "date" {
                if last {
                    return None;
                }
                q.days.push((today.month(), today.day()));
                return Some(Step::Next(i + 2));
            }
            let monday = today - D::days(today.weekday().num_days_from_monday() as i64);
            let day = WEEKDAYS.iter().position(|d| *d == next);
            if day.is_some() || next == "weekend" {
                let (off, n) = day.map_or((5, 2), |d| (d as i64, 1));
                let mut a = monday + D::days(off);
                // the latest one over before today
                if last && a + D::days(n) > today {
                    a -= D::days(7);
                }
                q.whens.push(vec![(day_secs(a), day_secs(a + D::days(n)))]);
                return Some(Step::Next(i + 2));
            }
            if let Some(s) = SEASONS.iter().position(|s| *s == next) {
                let all: Vec<(i64, i64)> = (now.year() - 2..=now.year()).filter_map(|y| season_range(s, y)).collect();
                q.whens.push(pick(&all, last, now).into_iter().take(1).collect());
                return Some(Step::Next(i + 2));
            }
            let (days, used): (Vec<(i64, i64)>, usize) = if RAMADAN.contains(&next) {
                (ramadan_days().to_vec(), 1)
            } else {
                let (fitr, used) = eid_at(&self.words, i + 1)?;
                (fitr.iter().flat_map(|f| eid_days(*f).iter().copied()).collect(), used)
            };
            q.whens.push(pick(&to_secs(&days), last, now));
            return Some(Step::Next(i + 1 + used));
        }
        if w == "on" {
            return None;
        }
        if RAMADAN.contains(&w) {
            q.whens.push(to_secs(ramadan_days()));
            return Some(Step::Next(i + 1));
        }
        // "25 december", "25th of december"
        if let Some(d) = day_of(w) {
            let j = i + 1 + (self.get(i + 1) == Some("of")) as usize;
            if let Some(m) = self.get(j).and_then(month_of).filter(|m| fits(*m, d)) {
                q.days.push((m, d));
                return Some(Step::Next(j + 1));
            }
        }
        // weekdays
        let one = w.strip_suffix('s').unwrap_or(w);
        let mask = WEEKDAYS.iter().position(|d| *d == one).map(|d| 1u8 << d).or(match one {
            "weekend" => Some(0b110_0000),
            "weekday" => Some(0b001_1111),
            _ => None,
        });
        if let Some(m) = mask {
            q.weekdays |= m;
            return Some(Step::Next(i + 1));
        }
        if let Some(s) = SEASONS.iter().position(|s| *s == w) {
            let before = i.checked_sub(1).and_then(|j| year_of(&self.words[j]));
            let after = self.get(i + 1).and_then(year_of);
            let year = before.or(after);
            let years = year.map_or(1899..=2100, |y| y as i32..=y as i32);
            q.seasons.extend(years.filter_map(|y| season_range(s, y)));
            q.seasons.sort_unstable();
            q.seasons.dedup();
            return Some(Step::Next(i + 1 + (before.is_none() && after.is_some()) as usize));
        }
        // shape
        let shape = match w {
            "portrait" | "portraits" | "vertical" => Some(Shape::Portrait),
            "landscape" | "landscapes" | "horizontal" => Some(Shape::Landscape),
            "square" | "squares" => Some(Shape::Square),
            "panorama" | "panoramas" | "pano" | "panos" | "panoramic" => Some(Shape::Pano),
            _ => None,
        };
        if let Some(s) = shape {
            q.shapes.push(s);
            return Some(Step::Next(i + 1));
        }
        if let Some(k) = camera_at(&self.words, i, q) {
            return Some(Step::Next(i + k));
        }
        if (w == "iso" && self.typing(i + 1 + self.get(i + 1).is_some_and(|x| LESS.contains(&x) || MORE.contains(&x)) as usize, &["over", "under"])) || (w == "high" && self.typing(i + 1, &["iso"])) || (w == "ultra" && self.typing(i + 1, &["wide"])) {
            return Some(Step::Stop);
        }
        if w == "night" || w == "nights" {
            q.night = true;
            return Some(Step::Next(i + 1));
        }
        // file type
        if let Some((_, e)) = EXTS.iter().find(|x| x.0 == w || x.0 == one) {
            q.exts.extend(e.iter().copied());
            return Some(Step::Next(i + 1));
        }
        // people counts
        if w == "groups" {
            q.counts.push((3, u32::MAX));
            return Some(Step::Next(i + 1));
        }
        if w == "group" {
            const WHAT: &[&str] = &["photo", "photos", "pic", "pics", "shot", "shots"];
            if self.get(i + 1).is_some_and(|x| WHAT.contains(&x)) {
                q.counts.push((3, u32::MAX));
                return Some(Step::Next(i + 2));
            }
            return (i + 2 >= len && self.typing(i + 1, WHAT)).then_some(Step::Stop);
        }
        if w == "least" && i > 0 && self.words[i - 1] == "at" {
            let Some(n) = self.get(i + 1).and_then(count_of) else { return self.typing(i + 1, &[]).then_some(Step::Stop) };
            if self.get(i + 2).is_some_and(|x| PEOPLE.contains(&x)) {
                q.counts.push((n, u32::MAX));
                return Some(Step::Next(i + 3));
            }
            return self.typing(i + 2, PEOPLE).then_some(Step::Stop);
        }
        let plus = self.get(i + 1) == Some("+");
        let j = i + 1 + plus as usize;
        if self.get(j).is_some_and(|x| PEOPLE.contains(&x)) {
            let range = w.split_once('-').and_then(|(a, b)| Some((count_of(a)?, count_of(b)?)));
            if let Some(r) = count_of(w).map(|n| (n, if plus { u32::MAX } else { n })).or(range) {
                q.counts.push(r);
                return Some(Step::Next(j + 1));
            }
        }
        // "2 peo", "20 m"
        if count_of(w).is_some() && self.get(j).is_some() && (self.typing(j, PEOPLE) || self.typing(j, &["mp", "megapixels"])) {
            return Some(Step::Stop);
        }
        // near a place
        if matches!(w, "near" | "around") || (w == "close" && self.get(i + 1) == Some("to")) {
            return self.near(i + 1 + (w == "close") as usize, 10_000.0, q);
        }
        if w == "within" {
            let next = self.get(i + 1)?;
            let split = next.len() - next.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.').len();
            let (num, mut unit) = next.split_at(split);
            let num: f64 = num.parse().ok()?;
            let mut j = i + 2;
            if unit.is_empty() {
                let Some(u) = self.get(j) else { return Some(Step::Stop) };
                unit = u;
                j += 1;
            }
            const DIST: &[&str] = &["km", "kms", "kilometers", "miles", "mile", "mi"];
            let metres = match unit {
                "km" | "kms" | "kilometers" => 1000.0,
                "mile" | "miles" | "mi" => 1609.344,
                _ => return (j >= len && self.typing(j - 1, DIST)).then_some(Step::Stop),
            };
            return match self.get(j) {
                Some("of") => self.near(j + 1, num * metres, q),
                _ => self.typing(j, &["of"]).then_some(Step::Stop),
            };
        }
        None
    }

    /// The place at `j`, for "near" and "within … of".
    fn near(&self, j: usize, metres: f64, q: &mut Query) -> Option<Step> {
        let len = self.words.len();
        if j >= len {
            return Some(Step::Stop);
        }
        for k in (1..=4usize.min(len - j)).rev() {
            let key = self.words[j..j + k].join(" ");
            if self.places.centres.contains_key(&key) {
                q.near.push((key, metres));
                return Some(Step::Next(j + k));
            }
        }
        let rest = self.words[j..].join(" ");
        (self.open_end && self.places.centres.keys().any(|n| n.starts_with(&rest))).then_some(Step::Stop)
    }

    /// "no location", "without John", "-screenshots".
    fn negate(&mut self, i: usize, q: &mut Query) -> Option<Step> {
        let w = self.words[i].clone();
        let w = w.as_str();
        let len = self.words.len();
        let soft = w == "no" || w == "not";
        if matches!(w, "no" | "without" | "missing") {
            if let Some(mut j) = self.missing_at(i + 1, q, true) {
                while let Some(c @ ("or" | "and" | "nor" | "/")) = self.get(j) {
                    let k = j + 1 + matches!(self.get(j + 1), Some("no" | "without" | "missing")) as usize;
                    let Some(next) = self.missing_at(k, q, c != "or" && c != "/") else { break };
                    j = next;
                }
                return Some(Step::Next(j));
            }
        }
        if w == "missing" {
            return None;
        }
        let mut j = i + 1;
        loop {
            while matches!(self.get(j), Some("the" | "a" | "an")) {
                j += 1;
            }
            if j >= len {
                // "not " alone stays a word, as it was
                return (!soft || j > i + 1).then_some(Step::Next(j));
            }
            let mut sub = Query::default();
            let Step::Next(mut next) = self.term(j, &mut sub, false) else { return Some(Step::Stop) };
            if sub.unknown {
                if j > i + 1 && JOIN.contains(&self.words[j - 1].as_str()) {
                    // "without John or zebra": what follows is read as usual
                    return Some(Step::Next(j));
                }
                if soft {
                    return None;
                }
                // the last word is still being typed: nothing blanks
                if next >= len && self.open_end {
                    return Some(Step::Next(next));
                }
                q.unknown = true;
                q.hard = true;
                return Some(Step::Next(next));
            }
            // "without march 2023" leaves out that month
            if !sub.months.is_empty() || !sub.days.is_empty() {
                if let Some(y) = self.get(next).and_then(year_of) {
                    sub.years.push(y);
                    next += 1;
                }
            }
            if !sub.is_empty() {
                q.not.push(sub);
            }
            j = next;
            let more = self.get(j).is_some_and(|x| JOIN.contains(&x));
            if w == DASH || !more || self.get(j + 1).is_some_and(|x| NEGATE.contains(&x) || x == "missing") {
                return Some(Step::Next(j));
            }
            j += 1;
        }
    }

    /// "location", "date", "faces"… at `j`: added to `q.missing` (a new
    /// requirement, or one more way to meet the last).
    fn missing_at(&self, j: usize, q: &mut Query, new: bool) -> Option<usize> {
        // a person or place of that name is what's meant
        let w = self.get(j)?;
        if self.person(j).is_some() || self.places.names.contains_key(w) {
            return None;
        }
        let m = match w {
            "location" | "locations" | "place" | "gps" => Missing::Place,
            "date" | "dates" => Missing::Date,
            "face" | "faces" | "people" | "person" | "one" => Missing::Faces,
            _ => return None,
        };
        match q.missing.last_mut() {
            Some(g) if !new => g.push(m),
            _ => q.missing.push(vec![m]),
        }
        Some(j + 1)
    }
}

/// Item sets worked out once per search (and per excluded term).
pub(super) struct Sets {
    at: Option<HashSet<i64>>,
    near: Option<HashSet<i64>>,
    pub not: Vec<Sets>,
}

impl Sets {
    pub(super) fn new(q: &Query, places: &tv_map::places::PlaceIndex, points: &[tv_map::points::GeoPoint]) -> Sets {
        Sets {
            at: (!q.places.is_empty()).then(|| q.places.iter().filter_map(|k| places.names.get(k)).flat_map(|(_, ids)| ids.iter().copied()).collect()),
            near: (!q.near.is_empty()).then(|| q.near.iter().flat_map(|(k, m)| places.within(k, *m, points)).collect()),
            not: q.not.iter().map(|n| Sets::new(n, places, points)).collect(),
        }
    }
}

/// What the items are checked against.
pub(super) struct Ctx<'a> {
    pub facts: &'a crate::facts::Facts,
    pub durations: &'a crate::grid::Durations,
    pub people_of: &'a crate::gallery::PeopleOf,
    pub folders: &'a crate::gallery::Folders,
    pub faces: &'a crate::app::ai::FacesOf,
    /// Thumbnail keys the face scan has looked at.
    pub looked: &'a HashSet<i64>,
    pub shapes: &'a HashMap<u64, (u32, u32)>,
}

/// Is `t` in one of the sorted, disjoint ranges?
fn in_ranges(v: &[(i64, i64)], t: i64) -> bool {
    let k = v.partition_point(|r| r.0 <= t);
    k > 0 && t < v[k - 1].1
}

fn shape_is(s: Shape, (w, h): (u32, u32), video: bool) -> bool {
    let (w, h) = (w as f64, h as f64);
    match s {
        Shape::Portrait => h > w * 1.05,
        Shape::Landscape => w > h * 1.05,
        Shape::Square => w <= h * 1.05 && h <= w * 1.05,
        Shape::Pano => !video && w.max(h) >= 2.4 * w.min(h),
    }
}

/// Does `m` match `q` (quoted text and descriptions aside)? `alone`: Only Them.
pub(super) fn hits(q: &Query, sets: &Sets, m: &MediaRef, c: &Ctx, alone: bool) -> bool {
    let kinds = q.photos || q.videos || q.gifs;
    if kinds {
        let gif = crate::grid::is_gif(&m.path);
        if !((q.videos && m.is_video) || (q.photos && !m.is_video && !(q.gifs && gif)) || (q.gifs && gif)) {
            return false;
        }
    }
    if sets.at.as_ref().is_some_and(|a| !a.contains(&m.id)) || sets.near.as_ref().is_some_and(|a| !a.contains(&m.id)) || (q.live && m.motion.is_none()) {
        return false;
    }
    let fact = || c.facts.get(&m.ident);
    if !q.devices.is_empty() && !fact().and_then(|f| f.device.as_deref()).is_some_and(|d| q.devices.iter().any(|x| x == d)) {
        return false;
    }
    if !q.folders.is_empty() && !c.folders.of.get(&m.id).is_some_and(|f| q.folders.iter().any(|x| x.as_str() == &**f)) {
        return false;
    }
    if q.snaps {
        let of = c.folders.of.get(&m.id).is_some_and(|f| matches!(&**f, "Snapchat" | tv_core::snapchat::FOLDER));
        if !of && !m.path.file_name().and_then(|n| n.to_str()).and_then(|n| n.get(..9)).is_some_and(|n| n.eq_ignore_ascii_case("snapchat-")) {
            return false;
        }
    }
    if q.has_video_terms() {
        if !m.is_video {
            return false;
        }
        let f = fact();
        let dur = f.and_then(|f| f.dur).or_else(|| c.durations.known(&m.ident).map(|d| d as f32));
        let fps = f.and_then(|f| f.fps);
        let dur_ok = (q.dur_min.is_none() && q.dur_max.is_none()) || dur.is_some_and(|d| q.dur_min.is_none_or(|v| d > v) && q.dur_max.is_none_or(|v| d < v));
        let fps_ok = (q.fps_eq.is_empty() && q.fps_min.is_none() && q.fps_max.is_none())
            || fps.is_some_and(|r| (q.fps_eq.is_empty() || q.fps_eq.iter().any(|(v, t)| (r - v).abs() <= *t)) && q.fps_min.is_none_or(|(v, t)| r > v + t) && q.fps_max.is_none_or(|(v, t)| r < v - t));
        if !(dur_ok && fps_ok) {
            return false;
        }
    }
    if q.size_min.is_some_and(|v| m.size <= v) || q.size_max.is_some_and(|v| m.size >= v) || q.span.is_some_and(|(a, b)| m.local < a || m.local >= b) {
        return false;
    }
    if !q.whens.iter().all(|v| in_ranges(v, m.local)) || (!q.seasons.is_empty() && !in_ranges(&q.seasons, m.local)) {
        return false;
    }
    let day = m.local.div_euclid(86_400);
    if !q.eid.is_empty() && !q.eid.iter().any(|f| eid_days(*f).iter().any(|(a, b)| day >= *a && day <= *b)) {
        return false;
    }
    // 1970-01-01 was a Thursday; bit 0 is Monday
    if q.weekdays != 0 && q.weekdays & (1 << (day + 3).rem_euclid(7)) == 0 {
        return false;
    }
    if !q.days.is_empty() {
        use chrono::Datelike;
        if !chrono::DateTime::from_timestamp(m.local, 0).is_some_and(|d| q.days.contains(&(d.month(), d.day()))) {
            return false;
        }
    }
    let tod = m.local.rem_euclid(86_400) as u32;
    let tod_ok = match (q.tod_after, q.tod_before) {
        (Some(a), Some(b)) if a > b => tod >= a || tod < b,
        (a, b) => a.is_none_or(|a| tod >= a) && b.is_none_or(|b| tod < b),
    };
    if !tod_ok || (q.night && (5 * 3600..20 * 3600).contains(&tod)) {
        return false;
    }
    let tagged = c.people_of.get(&m.id);
    if !q.people.is_empty() {
        let Some(ps) = tagged else { return false };
        if !q.any.iter().all(|g| g.iter().any(|p| ps.contains(p))) || (alone && !ps.iter().all(|p| q.people.contains(p))) {
            return false;
        }
    }
    if !q.counts.is_empty() || !q.missing.is_empty() {
        let tagged = tagged.map_or(0, |p| p.len());
        let faces = if m.is_video { 0 } else { c.faces.get(&m.ident).map_or(0, |f| f.iter().filter(|f| f.1 >= crate::app::ai::FACE_MIN_H).count()) };
        let n = tagged.max(faces) as u32;
        if !q.counts.iter().all(|(a, b)| n >= (*a).max(1) && n <= *b) {
            return false;
        }
        let none = |x: &Missing| match x {
            Missing::Place => !m.placed,
            Missing::Date => !m.dated,
            Missing::Faces => tagged == 0 && (m.is_video || (faces == 0 && c.looked.contains(&(m.thumb.id() as i64)))),
        };
        if !q.missing.iter().all(|g| g.iter().any(none)) {
            return false;
        }
    }
    if !q.years.is_empty() || !q.months.is_empty() || q.before.is_some() || q.after.is_some() {
        let (y, mo) = crate::grid::year_month(m.local);
        if !((q.years.is_empty() || q.years.contains(&y)) && (q.months.is_empty() || q.months.contains(&mo)) && q.before.is_none_or(|b| (y, mo) < b) && q.after.is_none_or(|a| (y, mo) > a)) {
            return false;
        }
    }
    if !q.exts.is_empty() && !m.path.extension().and_then(|e| e.to_str()).is_some_and(|e| q.exts.iter().any(|x| e.eq_ignore_ascii_case(x))) {
        return false;
    }
    if !q.shapes.is_empty() && !c.shapes.get(&m.thumb.id()).is_some_and(|s| q.shapes.iter().any(|x| shape_is(*x, *s, m.is_video))) {
        return false;
    }
    // the camera's own data
    if !q.res.is_empty() {
        let ok = fact().and_then(|f| f.size).is_some_and(|(w, h)| {
            q.res.iter().any(|r| match *r {
                Res::Video(a, b) => m.is_video && (a..=b).contains(&w.min(h)),
                Res::Mp(a, b) => !m.is_video && (a..=b).contains(&((w as f64 * h as f64 / 1e6) as f32)),
            })
        });
        if !ok {
            return false;
        }
    }
    if !q.focal.is_empty() && !fact().and_then(|f| f.focal35).is_some_and(|v| q.focal.iter().any(|(a, b)| v >= *a && v <= *b)) {
        return false;
    }
    if q.selfie && !fact().is_some_and(|f| f.front) {
        return false;
    }
    if q.iso.is_some_and(|(a, b)| !fact().and_then(|f| f.iso).is_some_and(|v| v >= a && v <= b)) {
        return false;
    }
    true
}

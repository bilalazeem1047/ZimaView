//! The Gallery's search bar: people (suggested as you type, Tab or Enter
//! puts the name in), "videos" / "photos", years, months and date phrases,
//! and "only" (no one else in them). "John, Jane", "John and Jane" and "videos of John"
//! all read the same way: every person named must be in it.

use super::*;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

mod terms;
use terms::{Missing, Res, Shape};

pub(super) const BAR_H: f32 = 58.0;
const I_SEARCH: &str = "\u{E721}";
const I_CLEAR: &str = "\u{E711}";
const SUGGEST_MAX: usize = 6;
const SUGGEST_ROW: f32 = 44.0;
/// Search by description: keep matches within this of the best score,
/// never under the floor, at most this many.
const SEM_BAND: f32 = 0.06;
const SEM_MIN: f32 = 0.18;
const SEM_MAX: usize = 400;

pub(super) struct Search {
    pub text: String,
    /// "Only Them": items with no one but the people named.
    pub only: bool,
    /// The field had the keyboard last frame (app keys stay off).
    pub focused: bool,
    focus_req: bool,
    /// Highlighted suggestion.
    hi: usize,
    /// Esc hid the suggestions (until the text changes).
    dismissed: bool,
    /// What the shown results were made from: (text, only, gallery list, people loaded).
    applied: (String, bool, u64, (usize, usize), (u64, u64)),
    /// The "Only Them" pill growing in, and the suggestions card.
    only_t: Spring,
    sugg_t: Spring,
    /// Last frame's suggestions (drawn while they shrink away).
    sugg: Vec<Sugg>,
    /// People named in the text (the pill shows while there are any).
    has_people: bool,
    /// Place names read off the offline map, for the points they were made from.
    pub places: Arc<tv_map::places::PlaceIndex>,
    places_gen: u64,
    places_rx: Option<std::sync::mpsc::Receiver<tv_map::places::PlaceIndex>>,
    places_n: u64,
    /// 1 while it stays at the top (searching), 0 while it scrolls with the grid.
    pub pin: Spring,
    /// Pinned this frame (the grid's selection buttons are below it, not on it).
    pub pinned_now: bool,
    /// Width and height of every thumbnail, read when a shape is first
    /// asked for; the gallery generation it was read at.
    shapes: Option<Arc<HashMap<u64, (u32, u32)>>>,
    shapes_gen: u64,
    shapes_rx: Option<std::sync::mpsc::Receiver<HashMap<u64, (u32, u32)>>>,
    shapes_n: u64,
}

/// A suggestion under the field.
#[derive(Clone, PartialEq, Debug)]
pub(super) enum Sugg {
    Person(i64),
    /// The place's lower-case key.
    Place(String),
    /// A phone / camera, as the files name it.
    Device(String),
    /// A phone folder Google Photos uploaded from ("Screenshots").
    Folder(String),
}

impl Search {
    pub(super) fn new() -> Self {
        Search {
            text: String::new(),
            only: false,
            focused: false,
            focus_req: false,
            hi: 0,
            dismissed: false,
            applied: (String::new(), false, 0, (0, 0), (0, 0)),
            only_t: Spring::with(0.0, crate::anim::POP, 0.002),
            sugg_t: Spring::with(0.0, crate::anim::QUICK, 0.002),
            sugg: Vec::new(),
            has_people: false,
            places: Arc::new(Default::default()),
            places_gen: 0,
            places_rx: None,
            places_n: 0,
            pin: Spring::with(1.0, crate::anim::STANDARD, 0.002),
            pinned_now: false,
            shapes: None,
            shapes_gen: 0,
            shapes_rx: None,
            shapes_n: 0,
        }
    }

    pub(super) fn focus(&mut self) {
        self.focus_req = true;
        // slide in from wherever it scrolled to
        if self.text.is_empty() && !self.focused {
            self.pin.set(0.0);
        }
    }

    /// Ctrl+F asked for the field and it hasn't got it yet.
    pub(super) fn focus_pending(&self) -> bool {
        self.focus_req
    }
}

/// What a search asks for.
#[derive(Default, Debug, PartialEq)]
pub(super) struct Query {
    pub people: Vec<i64>,
    pub photos: bool,
    pub videos: bool,
    pub gifs: bool,
    pub only: bool,
    /// "before March 2023" / "after 2023": (year, month), the month left out
    /// counts as the whole year.
    pub before: Option<(i64, u32)>,
    pub after: Option<(i64, u32)>,
    pub years: Vec<i64>,
    pub months: Vec<u32>,
    /// Places (lower-case keys): in any of them.
    pub places: Vec<String>,
    /// Live Photos only.
    pub live: bool,
    /// Shot on any of these (names as the files give them).
    pub devices: Vec<String>,
    /// Uploaded from any of these phone folders (names as Takeout gives them).
    pub folders: Vec<String>,
    /// From Snapchat: its export, or saved from it to the phone.
    pub snaps: bool,
    /// Video length bounds, seconds: (over, under).
    pub dur_min: Option<f32>,
    pub dur_max: Option<f32>,
    /// Frame rates: shot at (value, tolerance), above, below.
    pub fps_eq: Vec<(f32, f32)>,
    pub fps_min: Option<(f32, f32)>,
    pub fps_max: Option<(f32, f32)>,
    /// File size bounds, bytes (1000-based, as sizes show): (over, under).
    pub size_min: Option<u64>,
    pub size_max: Option<u64>,
    /// Time of day (seconds after midnight): taken after / before.
    pub tod_after: Option<u32>,
    pub tod_before: Option<u32>,
    /// "this month", "yesterday"…: local time from..until (unix seconds, wall clock).
    pub span: Option<(i64, i64)>,
    /// "first week of March", "last half of 2023": local wall-clock
    /// from..until, in any of them; each list sorted and disjoint.
    pub whens: Vec<Vec<(i64, i64)>>,
    /// Eid days: al-Fitr (true) / al-Adha (false).
    pub eid: Vec<bool>,
    /// A word that means nothing here: no results (unless the search
    /// index can read the leftover words as a description).
    pub unknown: bool,
    /// Something half-understood ("before" + junk): no results, ever.
    pub hard: bool,
    /// The words not understood, in order (a description to look for).
    pub free: Vec<String>,
    /// "Quoted" text: in the file's name, the photo or its caption (lower case).
    pub phrases: Vec<String>,
    /// "without John", "-screenshots": an item matching any of these is out.
    pub not: Vec<Query>,
    /// "no location": every group, by any one of its own.
    pub missing: Vec<Vec<Missing>>,
    /// "25 december": (month, day), any of them.
    pub days: Vec<(u32, u32)>,
    /// How many people: from..=to, all of them.
    pub counts: Vec<(u32, u32)>,
    /// Days of the week, Monday the lowest bit; any of them.
    pub weekdays: u8,
    /// Seasons: sorted local from..until, any of them.
    pub seasons: Vec<(i64, i64)>,
    /// Any of these.
    pub shapes: Vec<Shape>,
    pub res: Vec<Res>,
    /// 35 mm focal lengths: any of these from..=to.
    pub focal: Vec<(u32, u32)>,
    pub selfie: bool,
    pub night: bool,
    pub iso: Option<(u32, u32)>,
    /// File extensions, any of them.
    pub exts: Vec<&'static str>,
    /// Within so many metres of a place: any of these.
    pub near: Vec<(String, f64)>,
    /// "John or Jane": a photo needs one person of each group.
    pub any: Vec<Vec<i64>>,
}

impl Query {
    fn is_empty(&self) -> bool {
        self.people.is_empty() && !self.photos && !self.videos && !self.gifs && self.years.is_empty() && self.months.is_empty() && self.before.is_none() && self.after.is_none() && self.places.is_empty() && !self.unknown && !self.live && self.devices.is_empty() && self.folders.is_empty() && !self.snaps && !self.has_video_terms() && self.size_min.is_none() && self.size_max.is_none() && self.tod_after.is_none() && self.tod_before.is_none() && self.span.is_none() && self.whens.is_empty() && self.eid.is_empty() && self.phrases.is_empty()
            && self.not.is_empty() && self.missing.is_empty() && self.days.is_empty() && self.counts.is_empty() && self.weekdays == 0 && self.seasons.is_empty()
            && self.shapes.is_empty() && self.res.is_empty() && self.focal.is_empty() && !self.selfie && !self.night && self.iso.is_none() && self.exts.is_empty() && self.near.is_empty()
    }
    /// Length or frame rate asked for (only videos have them).
    pub fn has_video_terms(&self) -> bool {
        self.dur_min.is_some() || self.dur_max.is_some() || !self.fps_eq.is_empty() || self.fps_min.is_some() || self.fps_max.is_some()
    }
}

const SKIP: &[&str] = &["and", "of", "with", "&", "+", ",", "in", "from", "the", "a", "an", "all", "show", "me", "together", "both", "everything", "them", "featuring", "ft", "w/", "shot", "at", "taken", "filmed", "recorded", "on", "using", "that", "are", "is", "were", "was", "long", "lasting", "during", "between"];
const LIVE: &[&str] = &["live", "livephoto", "livephotos"];
const LESS: &[&str] = &["under", "below", "less", "shorter", "smaller", "fewer", "lower", "<"];
const MORE: &[&str] = &["over", "above", "more", "longer", "larger", "bigger", "greater", "higher", ">"];
const MORE_WORDS: &[&str] = &["long", "lasting", "between", "to", "this", "last", "past", "month", "year", "week", "today", "yesterday", "eid", "ul", "al", "fitr", "adha", "azha", "bakrid", "bakra"];
const UNITS: &[&str] = &["h", "hr", "hrs", "hour", "hours", "m", "min", "mins", "minute", "minutes", "s", "sec", "secs", "second", "seconds", "fps", "frames", "per", "than", "noon", "midnight", "am", "pm", "kb", "mb", "gb"];

fn unit_secs(u: &str) -> Option<f32> {
    match u {
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(3600.0),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(60.0),
        "s" | "sec" | "secs" | "second" | "seconds" => Some(1.0),
        _ => None,
    }
}

fn size_unit(u: &str) -> Option<f64> {
    match u {
        "kb" => Some(1e3),
        "mb" => Some(1e6),
        "gb" => Some(1e9),
        _ => None,
    }
}

/// "5mb", "1.5gb": bytes.
fn size_word(w: &str) -> Option<f64> {
    let k = w.len().checked_sub(2)?;
    let unit = size_unit(w.get(k..)?)?;
    Some(w.get(..k)?.parse::<f64>().ok().filter(|n| n.is_finite())? * unit)
}

/// A file size, "5mb" or "5 mb": (bytes, words used).
fn size_at(words: &[String], i: usize) -> Option<(u64, usize)> {
    let w = words.get(i)?;
    if let Some(b) = size_word(w) {
        return Some((b as u64, 1));
    }
    let n = w.parse::<f64>().ok().filter(|n| n.is_finite())?;
    Some(((n * size_unit(words.get(i + 1)?)?) as u64, 2))
}

/// A number and the first letter of "kb" / "gb", still being typed, at the
/// end ("5 m" reads as minutes until the "b").
fn half_size(words: &[String], i: usize, open_end: bool) -> bool {
    open_end && words.len() == i + 2 && words[i].starts_with(|c: char| c.is_ascii_digit()) && (words[i + 1] == "k" || words[i + 1] == "g")
}

/// One piece of a length: "1m30s", "1hr30min", "90s", "1:30", or a number
/// and a unit word ("30 seconds"): (seconds, words used).
fn dur_part(words: &[String], j: usize) -> Option<(f32, usize)> {
    let w = words.get(j)?;
    if let Some((m, s)) = w.split_once(':') {
        let (m, s) = (m.parse::<f32>().ok()?, s.parse::<f32>().ok()?);
        return Some((m * 60.0 + s, 1));
    }
    let c: Vec<char> = w.chars().collect();
    let (mut k, mut secs, mut pairs) = (0, 0.0f32, 0);
    while k < c.len() {
        let n0 = k;
        while k < c.len() && (c[k].is_ascii_digit() || c[k] == '.') {
            k += 1;
        }
        let num: f32 = c[n0..k].iter().collect::<String>().parse().ok()?;
        let u0 = k;
        while k < c.len() && c[k].is_alphabetic() {
            k += 1;
        }
        let unit: String = c[u0..k].iter().collect();
        if unit.is_empty() {
            // "30 seconds": the unit is the next word
            if pairs == 0 && k == c.len() {
                return Some((num * unit_secs(words.get(j + 1)?)?, 2));
            }
            return None;
        }
        secs += num * unit_secs(&unit)?;
        pairs += 1;
    }
    (pairs > 0).then_some((secs, 1))
}

/// A whole length: "1 minute and 30 seconds", "1hr 30min": (seconds, words used).
fn dur_at(words: &[String], i: usize) -> Option<(f32, usize)> {
    let (mut total, mut j) = (0.0, i);
    while let Some(w) = words.get(j) {
        if j > i && w == "and" {
            match dur_part(words, j + 1) {
                Some((s, u)) => {
                    total += s;
                    j += 1 + u;
                    continue;
                }
                None => break,
            }
        }
        match dur_part(words, j) {
            Some((s, u)) => {
                total += s;
                j += u;
            }
            None => break,
        }
    }
    (j > i).then_some((total, j - i))
}

/// A frame rate: "24fps", "59.94 fps", "60 frames per second":
/// ((value, how close counts), words used). A whole number takes in the
/// NTSC rates beside it (30 is 29.97 too).
fn fps_at(words: &[String], i: usize) -> Option<((f32, f32), usize)> {
    let w = words.get(i)?;
    let (num, used) = match w.strip_suffix("fps") {
        Some(n) if !n.is_empty() => (n, 1),
        _ => {
            let next = words.get(i + 1)?;
            if next == "fps" {
                (w.as_str(), 2)
            } else if next == "frames" || next == "frame" {
                let extra = if words.get(i + 2).is_some_and(|x| x == "per") && words.get(i + 3).is_some_and(|x| x == "second" || x == "sec" || x == "s") { 2 } else { 0 };
                (w.as_str(), 2 + extra)
            } else {
                return None;
            }
        }
    };
    let v: f32 = num.parse().ok()?;
    let tol = if num.contains('.') { 0.02 } else { 0.6 };
    Some(((v, tol), used))
}

/// A time of day: "12pm", "9 am", "10:30pm", "22:45", "noon", "midnight":
/// (seconds after midnight, words used). A bare number is not one.
fn time_at(words: &[String], i: usize) -> Option<(u32, usize)> {
    let w = words.get(i)?;
    match w.as_str() {
        "noon" | "midday" => return Some((12 * 3600, 1)),
        "midnight" => return Some((0, 1)),
        _ => {}
    }
    let (body, ampm, used) = if let Some(b) = w.strip_suffix("am") {
        (b, Some(false), 1)
    } else if let Some(b) = w.strip_suffix("pm") {
        (b, Some(true), 1)
    } else {
        match words.get(i + 1).map(|s| s.as_str()) {
            Some("am") => (w.as_str(), Some(false), 2),
            Some("pm") => (w.as_str(), Some(true), 2),
            _ => (w.as_str(), None, 1),
        }
    };
    let (h, m) = match body.split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None if ampm.is_some() => (body.parse::<u32>().ok()?, 0),
        None => return None,
    };
    if m > 59 || h > 23 || (ampm.is_some() && !(1..=12).contains(&h)) {
        return None;
    }
    let h = match ampm {
        Some(true) if h < 12 => h + 12,
        Some(false) if h == 12 => 0,
        _ => h,
    };
    Some((h * 3600 + m * 60, used))
}

/// "7-14s", "1-3pm", "20-40fps", "1m-1m30s": a range in one word (see
/// `join_ranges`). Fills in the query; returns the words used.
fn range_at(words: &[String], i: usize, q: &mut Query) -> Option<usize> {
    let w = words.get(i)?;
    let (l, r) = w.split_once('-').filter(|(l, r)| l.starts_with(|c: char| c.is_ascii_digit()) && r.starts_with(|c: char| c.is_ascii_digit()))?;
    let next = words.get(i + 1).cloned();
    // a unit after it ("7-14 seconds", "20-40 fps", "1-3 pm")
    let (r, used) = match next.as_deref() {
        Some(u) if unit_secs(u).is_some() || size_unit(u).is_some() || u == "fps" || u == "am" || u == "pm" => (format!("{r}{u}"), 2),
        _ => (r.to_string(), 1),
    };
    // a file size: a bare left side takes the right's unit
    if let Some(hi) = size_word(&r) {
        let lo = size_word(l).or_else(|| Some(l.parse::<f64>().ok()? * size_unit(r.get(r.len() - 2..)?)?))?;
        // (both ends taken in)
        q.size_min = Some((lo as u64).saturating_sub(1));
        q.size_max = Some(hi as u64 + 1);
        return Some(used);
    }
    // frames per second
    if let Some(hi) = r.strip_suffix("fps") {
        let (lo, hi) = (l.parse::<f32>().ok()?, hi.parse::<f32>().ok()?);
        q.fps_min = Some((lo, -0.6));
        q.fps_max = Some((hi, -0.6));
        return Some(used);
    }
    // a time of day: the left side takes the right's am / pm
    if r.ends_with("am") || r.ends_with("pm") || r.contains(':') {
        let one = |s: &str| time_at(&[s.to_string()], 0).map(|t| t.0);
        let hi = one(&r)?;
        let lo = one(l).or_else(|| {
            let suf = if r.ends_with("am") { "am" } else if r.ends_with("pm") { "pm" } else { "" };
            one(&format!("{l}{suf}"))
        })?;
        q.tod_after = Some(lo);
        q.tod_before = Some(hi);
        return Some(used);
    }
    // a length: a bare left side takes the right's first unit
    let (hi, _) = dur_part(std::slice::from_ref(&r), 0)?;
    let lo = match dur_part(&[l.to_string()], 0) {
        Some((s, _)) => s,
        None => {
            let unit: String = r.chars().skip_while(|c| c.is_ascii_digit() || *c == '.').take_while(|c| c.is_alphabetic()).collect();
            l.parse::<f32>().ok()? * unit_secs(&unit)?
        }
    };
    // (seconds are counted whole: "7-14s" takes 14.4s in)
    q.dur_min = Some(lo - 0.5);
    q.dur_max = Some(hi + 0.5);
    Some(used)
}

/// "7 - 14s", "7 to 14s", "between 7 and 14 seconds" read as "7-14s".
fn join_ranges(words: Vec<String>) -> Vec<String> {
    let digit = |s: &str| s.starts_with(|c: char| c.is_ascii_digit());
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let w = &words[i];
        if w == "between" && words.get(i + 1).is_some_and(|x| digit(x)) && words.get(i + 2).is_some_and(|x| x == "and") && words.get(i + 3).is_some_and(|x| digit(x)) {
            out.push(format!("{}-{}", words[i + 1], words[i + 3]));
            i += 4;
            continue;
        }
        if digit(w) && words.get(i + 1).is_some_and(|x| x == "-" || x == "to") && words.get(i + 2).is_some_and(|x| digit(x)) {
            out.push(format!("{w}-{}", words[i + 2]));
            i += 3;
            continue;
        }
        out.push(w.clone());
        i += 1;
    }
    out
}

/// "this month", "last year", "today", "yesterday", "this week": local
/// wall-clock seconds from..until, and words used.
fn span_at(words: &[String], i: usize) -> Option<((i64, i64), usize)> {
    use chrono::{Datelike, Duration as D, NaiveDate};
    let today = chrono::Local::now().date_naive();
    let secs = |d: NaiveDate| d.and_hms_opt(0, 0, 0).map(|t| t.and_utc().timestamp()).unwrap_or(0);
    let month_start = |y: i32, m: u32| NaiveDate::from_ymd_opt(y, m, 1);
    let next_month = |y: i32, m: u32| if m == 12 { month_start(y + 1, 1) } else { month_start(y, m + 1) };
    let w = words.get(i)?.as_str();
    match w {
        "today" => return Some(((secs(today), secs(today + D::days(1))), 1)),
        "yesterday" => return Some(((secs(today - D::days(1)), secs(today)), 1)),
        _ => {}
    }
    let back = match w {
        "this" => 0,
        "last" | "past" => 1,
        _ => return None,
    };
    let unit = words.get(i + 1)?.as_str();
    let (from, to) = match unit {
        "month" => {
            let (mut y, mut m) = (today.year(), today.month());
            for _ in 0..back {
                if m == 1 {
                    y -= 1;
                    m = 12;
                } else {
                    m -= 1;
                }
            }
            (month_start(y, m)?, next_month(y, m)?)
        }
        "year" => {
            let y = today.year() - back;
            (NaiveDate::from_ymd_opt(y, 1, 1)?, NaiveDate::from_ymd_opt(y + 1, 1, 1)?)
        }
        "week" => {
            let start = today - D::days(today.weekday().num_days_from_monday() as i64) - D::weeks(back as i64);
            (start, start + D::weeks(1))
        }
        _ => return None,
    };
    Some(((secs(from), secs(to)), 2))
}

/// What `phrase_at` found at a word.
#[derive(Debug, PartialEq)]
enum Phrase {
    /// A whole one: ranges to be in (`whens`, `year`) or a `span`, and words used.
    Full { whens: Option<Vec<(i64, i64)>>, year: Option<i64>, span: Option<(i64, i64)>, used: usize },
    /// The text ran out part-way through one.
    Partial,
    No,
}

const NUMBERS: [(&str, u32); 27] = [("one", 1), ("two", 2), ("three", 3), ("four", 4), ("five", 5), ("six", 6), ("seven", 7), ("eight", 8), ("nine", 9), ("ten", 10), ("eleven", 11), ("twelve", 12), ("thirteen", 13), ("fourteen", 14), ("fifteen", 15), ("sixteen", 16), ("seventeen", 17), ("eighteen", 18), ("nineteen", 19), ("twenty", 20), ("thirty", 30), ("forty", 40), ("fifty", 50), ("sixty", 60), ("seventy", 70), ("eighty", 80), ("ninety", 90)];
const AGO_UNITS: &[&str] = &["h", "hr", "hrs", "hour", "hours", "day", "days", "week", "weeks", "month", "months", "year", "years", "yr", "yrs"];

/// A positive count, in digits or words (at most 1000).
fn count_of(w: &str) -> Option<u32> {
    if !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit()) {
        return Some(w.parse::<u32>().unwrap_or(1000).min(1000)).filter(|n| *n > 0);
    }
    NUMBERS.iter().find(|n| n.0 == w).map(|n| n.1)
}

/// The word at `j` isn't one of those expected: still being typed, or not this.
fn miss(words: &[String], j: usize, open_end: bool, expected: &[&str]) -> Phrase {
    match words.get(j) {
        None => Phrase::Partial,
        Some(w) if j + 1 == words.len() && open_end && expected.iter().any(|e| e.starts_with(w.as_str())) => Phrase::Partial,
        _ => Phrase::No,
    }
}

/// The part of a period asked for; the flag: counted from its end.
#[derive(Clone, Copy)]
enum Part {
    Week(bool, u32),
    Half(bool),
    Month(bool, u32),
    Weeks(bool, u32),
    Months(bool, u32),
}

/// `part` of a month (or of a year, `month` None): wall-clock from..until.
fn part_range(year: i32, month: Option<u32>, part: Part) -> Option<(i64, i64)> {
    use chrono::{Duration as D, Months, NaiveDate};
    let a = NaiveDate::from_ymd_opt(year, month.unwrap_or(1), 1)?;
    let b = a.checked_add_months(Months::new(if month.is_some() { 1 } else { 12 }))?;
    let days = |n: u32| D::days(7 * n as i64);
    let nth = |n: u32| a.checked_add_months(Months::new(n));
    let (from, to) = match part {
        Part::Week(false, n) => (a + days(n - 1), a + days(n)),
        Part::Week(true, _) => (b - D::days(7), b),
        Part::Weeks(false, n) => (a, (a + days(n)).min(b)),
        Part::Weeks(true, n) => ((b - days(n)).max(a), b),
        Part::Half(second) => {
            let mid = if month.is_some() { a + D::days(15) } else { nth(6)? };
            if second { (mid, b) } else { (a, mid) }
        }
        _ if month.is_some() => return None,
        Part::Month(false, n) => (nth(n - 1)?, nth(n)?),
        Part::Month(true, _) => (nth(11)?, b),
        Part::Months(false, n) => (a, nth(n.min(12))?),
        Part::Months(true, n) => (nth(12 - n.min(12))?, b),
    };
    let secs = |d: NaiveDate| d.and_hms_opt(0, 0, 0).map(|t| t.and_utc().timestamp());
    Some((secs(from)?, secs(to)?))
}

/// "first week of March", "last half of 2023", "last 2 months of this year".
fn period_at(words: &[String], i: usize, open_end: bool, today: chrono::NaiveDate) -> Result<Phrase, Phrase> {
    use chrono::Datelike;
    let get = |j: usize| words.get(j).map(String::as_str);
    let miss = |j: usize, expected: &[&str]| miss(words, j, open_end, expected);
    let (ord, end) = match get(i) {
        Some("first" | "1st") => (1, false),
        Some("second" | "2nd") => (2, false),
        Some("third" | "3rd") => (3, false),
        Some("fourth" | "4th") => (4, false),
        Some("last") => (4, true),
        _ => return Err(Phrase::No),
    };
    let halves = end || ord <= 2;
    let counts = end || ord == 1;
    let mut j = i + 1;
    let part = match get(j) {
        Some("week") => Part::Week(end, ord),
        Some("month") => Part::Month(end, ord),
        Some("half") if halves => Part::Half(end || ord == 2),
        w => {
            let Some(n) = w.and_then(count_of).filter(|_| counts && !(w.and_then(year_of).is_some() && get(j + 1).is_none())) else {
                let mut expected = vec!["week", "month"];
                if halves {
                    expected.push("half");
                }
                if counts {
                    expected.extend(NUMBERS.iter().map(|n| n.0));
                }
                return Err(miss(j, &expected));
            };
            j += 1;
            match get(j) {
                Some("week" | "weeks") => Part::Weeks(end, n),
                Some("month" | "months") => Part::Months(end, n),
                _ => return Err(miss(j, &["weeks", "months"])),
            }
        }
    };
    j += 1;
    let mut linked = false;
    while let Some(w @ ("of" | "in" | "the")) = get(j) {
        linked |= w != "the";
        j += 1;
    }
    let Some(w) = get(j) else { return Err(Phrase::Partial) };
    // "last week march" stays last week and March
    if end && !linked && !matches!(part, Part::Half(_)) {
        // only the link words themselves may still come
        return Err(miss(j, &["of", "in", "the"]));
    }
    let (mut year, mut month, mut named) = (None, None, None);
    if let Some(m) = month_of(w) {
        month = Some(m);
    } else if let Some(y) = year_of(w) {
        named = Some(y);
        if let Some(m) = get(j + 1).and_then(month_of) {
            month = Some(m);
            j += 1;
        }
    } else {
        let back = match w {
            "this" => Some(0),
            "last" | "past" => Some(1),
            _ => None,
        };
        if back.is_some() {
            j += 1;
        }
        let back = back.unwrap_or(0);
        match get(j) {
            Some("month") => {
                let d = today.checked_sub_months(chrono::Months::new(back)).ok_or(Phrase::No)?;
                (year, month) = (Some(d.year()), Some(d.month()));
            }
            Some("year" | "yr") => year = Some(today.year() - back as i32),
            // a year still being typed
            _ if j + 1 == words.len() && open_end && w.len() < 4 && w.bytes().all(|b| b.is_ascii_digit()) => return Err(Phrase::Partial),
            _ => {
                let months: Vec<String> = crate::grid::MONTHS.iter().map(|m| m.to_lowercase()).collect();
                let mut expected = vec!["of", "in", "the", "this", "last", "past", "month", "year", "yr"];
                expected.extend(months.iter().map(String::as_str));
                return Err(miss(j, &expected));
            }
        }
    }
    if month.is_some() && matches!(part, Part::Month(..) | Part::Months(..)) {
        return Err(Phrase::No);
    }
    let years = year.map_or(1900..=2100, |y| y..=y);
    let whens = years.filter_map(|y| part_range(y, month, part)).collect();
    Ok(Phrase::Full { whens: Some(whens), year: named, span: None, used: j + 1 - i })
}

/// "last 5 days", "past 24h", "last hour": from then until today ends.
fn ago_at(words: &[String], i: usize, open_end: bool, now: chrono::NaiveDateTime) -> Result<Phrase, Phrase> {
    use chrono::{Duration as D, Months};
    let get = |j: usize| words.get(j).map(String::as_str);
    let miss = |j: usize, expected: &[&str]| miss(words, j, open_end, expected);
    if !matches!(get(i), Some("last" | "past")) {
        return Err(Phrase::No);
    }
    let w = get(i + 1).ok_or(Phrase::Partial)?;
    let digits = w.len() - w.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (n, unit, used) = if w == "hour" {
        (1, w, 2)
    } else if year_of(w).is_some() && get(i + 2).is_none() {
        return Err(Phrase::No);
    } else if let Some(n) = count_of(w) {
        match get(i + 2) {
            Some(u) if AGO_UNITS.contains(&u) => (n, u, 3),
            _ => return Err(miss(i + 2, AGO_UNITS)),
        }
    } else if let Some(n) = count_of(&w[..digits]) {
        // glued: "24h"
        let u = &w[digits..];
        if !AGO_UNITS.contains(&u) {
            let typing = i + 2 == words.len() && open_end && AGO_UNITS.iter().any(|x| x.starts_with(u));
            return Err(if typing { Phrase::Partial } else { Phrase::No });
        }
        (n, u, 2)
    } else {
        let mut expected = vec!["hour"];
        expected.extend(NUMBERS.iter().map(|n| n.0));
        return Err(miss(i + 1, &expected));
    };
    let from = match unit.as_bytes()[0] {
        b'h' => D::try_hours(n as i64).and_then(|d| now.checked_sub_signed(d)),
        b'd' => D::try_days(n as i64).and_then(|d| now.checked_sub_signed(d)),
        b'w' => D::try_weeks(n as i64).and_then(|d| now.checked_sub_signed(d)),
        b'm' => now.checked_sub_months(Months::new(n)),
        _ => n.checked_mul(12).and_then(|n| now.checked_sub_months(Months::new(n))),
    };
    let until = now.date().succ_opt().and_then(|d| d.and_hms_opt(0, 0, 0));
    let (Some(from), Some(until)) = (from, until) else { return Err(Phrase::No) };
    Ok(Phrase::Full { whens: None, year: None, span: Some((from.and_utc().timestamp(), until.and_utc().timestamp())), used })
}

/// A date phrase at `words[i..]`, as of `now` (local).
fn phrase_at(words: &[String], i: usize, open_end: bool, now: chrono::NaiveDateTime) -> Phrase {
    let period = match period_at(words, i, open_end, now.date()) {
        Ok(full) => return full,
        Err(e) => e,
    };
    match ago_at(words, i, open_end, now) {
        Ok(full) => full,
        Err(ago) => if period == Phrase::Partial { period } else { ago },
    }
}

/// "eid", "eid ul fitr", "eid-al-adha", "eid ul azha", "bakrid": which Eids
/// (al-Fitr true, al-Adha false), and words used.
fn eid_at(words: &[String], i: usize) -> Option<(Vec<bool>, usize)> {
    let w = words.get(i)?;
    if w == "bakrid" || w == "bakreid" {
        return Some((vec![false], 1));
    }
    if w == "bakra" && words.get(i + 1).is_some_and(|x| x == "eid") {
        return Some((vec![false], 2));
    }
    if !w.starts_with("eid") {
        return None;
    }
    for k in (1..=4.min(words.len() - i)).rev() {
        let j: String = words[i..i + k].concat().replace('-', "");
        let rest = j.strip_prefix("eid")?;
        let rest = rest.strip_prefix("ul").or_else(|| rest.strip_prefix("al")).or_else(|| rest.strip_prefix("el")).unwrap_or(rest);
        match rest {
            "fitr" | "fitar" | "fiter" => return Some((vec![true], k)),
            "adha" | "azha" | "adhaa" | "duha" | "zuha" | "zoha" | "adah" => return Some((vec![false], k)),
            "" if k == 1 => return Some((vec![true, false], 1)),
            _ => {}
        }
    }
    None
}

/// The Eid days as days since 1970 (local dates): the tabular Islamic
/// calendar's day a day early to three days after (sighting differs by
/// country by a day or two; the celebrations last a few days).
pub(super) fn eid_days(fitr: bool) -> &'static [(i64, i64)] {
    use std::sync::OnceLock;
    static F: OnceLock<Vec<(i64, i64)>> = OnceLock::new();
    static A: OnceLock<Vec<(i64, i64)>> = OnceLock::new();
    let make = |fitr: bool| {
        (1380..1500)
            .map(|y: i64| {
                let (m, d) = if fitr { (10, 1) } else { (12, 10) };
                let day = hijri_day(y, m, d);
                (day - 1, day + 3)
            })
            .collect::<Vec<_>>()
    };
    if fitr { F.get_or_init(|| make(true)) } else { A.get_or_init(|| make(false)) }
}

/// A tabular Islamic date as days since 1970.
fn hijri_day(y: i64, m: i64, d: i64) -> i64 {
    // to the Julian day number first
    let jdn = d + ((29.5 * (m - 1) as f64).ceil() as i64) + (y - 1) * 354 + (3 + 11 * y).div_euclid(30) + 1_948_439;
    jdn - 2_440_588
}

/// The devices whose name (or name without its maker) the words at `i` are:
/// all of it, or after "from" the start of it ("from iPhone"): (names, words used).
fn devices_at(words: &[String], i: usize, devices: &[String], from: bool) -> Option<(Vec<String>, usize)> {
    let mut best: Option<(Vec<String>, usize)> = None;
    for d in devices {
        let dw = words_of(d);
        let alias: Vec<String> = if dw.len() > 1 { dw[1..].to_vec() } else { Vec::new() };
        for v in [&dw, &alias] {
            if v.is_empty() {
                continue;
            }
            // whole name, or (after "from") its first words
            let max = v.len().min(words.len() - i);
            for k in (1..=max).rev() {
                if words[i..i + k] != v[..k] || (k < v.len() && !from) {
                    continue;
                }
                match &mut best {
                    Some((names, n)) if *n == k => {
                        if !names.contains(d) {
                            names.push(d.clone());
                        }
                    }
                    Some((_, n)) if *n > k => {}
                    _ => best = Some((vec![d.clone()], k)),
                }
                break;
            }
        }
    }
    best
}
/// The phone folder whose whole name the words at `i` are, or (after "from")
/// the start of it: (names, words used). Checked after every other kind of
/// word, so it never changes what those find.
fn folders_at(words: &[String], i: usize, folders: &[String], from: bool) -> Option<(Vec<String>, usize)> {
    let mut best: Option<(Vec<String>, usize)> = None;
    for f in folders {
        let fw = words_of(f);
        let max = fw.len().min(words.len() - i);
        for k in (1..=max).rev() {
            if words[i..i + k] != fw[..k] || (k < fw.len() && !from) {
                continue;
            }
            match &mut best {
                Some((names, n)) if *n == k => names.push(f.clone()),
                Some((_, n)) if *n > k => {}
                _ => best = Some((vec![f.clone()], k)),
            }
            break;
        }
    }
    best
}

/// "snaps", "snapchat memories": words used.
fn snaps_at(words: &[String], i: usize, q: &mut Query) -> Option<usize> {
    if !matches!(words[i].as_str(), "snap" | "snaps" | "snapchat" | "snapchats") {
        return None;
    }
    if words.get(i + 1).is_some_and(|w| matches!(w.as_str(), "memories" | "memory")) {
        q.folders.push(tv_core::snapchat::FOLDER.into());
        return Some(2);
    }
    q.snaps = true;
    Some(1)
}

const ONLY: &[&str] = &["only", "just", "alone"];
const VIDEOS: &[&str] = &["video", "videos", "vid", "vids", "clip", "clips", "movie", "movies"];
const PHOTOS: &[&str] = &["photo", "photos", "picture", "pictures", "pic", "pics", "image", "images", "pix"];
const GIFS: &[&str] = &["gif", "gifs", "animated", "animation", "animations"];
const BEFORE: &[&str] = &["before", "until", "till", "pre"];
const AFTER: &[&str] = &["after", "since", "post"];

fn year_of(w: &str) -> Option<i64> {
    w.parse::<i64>().ok().filter(|y| (1900..=2100).contains(y) && w.len() == 4)
}

/// A date at `words[i..]`: "march 2023", "2023 march", "2023" or "march"
/// (this year): ((year, month or 0), words used).
fn date_at(words: &[String], i: usize) -> Option<((i64, u32), usize)> {
    let w = words.get(i)?;
    let next = words.get(i + 1);
    if let Some(m) = month_of(w) {
        return Some(match next.and_then(|n| year_of(n)) {
            Some(y) => ((y, m), 2),
            None => ((chrono::Local::now().format("%Y").to_string().parse().unwrap_or(2026), m), 1),
        });
    }
    let y = year_of(w)?;
    Some(match next.and_then(|n| month_of(n)) {
        Some(m) => ((y, m), 2),
        None => ((y, 0), 1),
    })
}

fn words_of(text: &str) -> Vec<String> {
    let mut t = text.to_lowercase();
    for c in [',', '&', '+', ';'] {
        t = t.replace(c, &format!(" {c} "));
    }
    t.split_whitespace()
        .map(|w| {
            let w = w.trim_matches(|c: char| c == '"' || c == '.' || c == '!' || c == '?');
            w.strip_suffix("'s").or_else(|| w.strip_suffix("\u{2019}s")).unwrap_or(w).to_string()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

const QUOTES: [char; 3] = ['"', '\u{201C}', '\u{201D}'];

/// Every quoted phrase is in the file's name or one of `texts` (all folded
/// but the name).
fn quoted_in(path: &std::path::Path, texts: &[Option<&String>], phrases: &[String]) -> bool {
    if phrases.is_empty() {
        return true;
    }
    let name = path.file_name().map(|n| tv_ai::ocr::fold(&n.to_string_lossy())).unwrap_or_default();
    phrases.iter().all(|p| name.contains(p.as_str()) || texts.iter().flatten().any(|t| t.contains(p.as_str())))
}

/// Take the "quoted" parts out: (the rest, the phrases folded). One still
/// open at the end counts as typed so far.
/// One after "-" or "without" is excluded: it leaves a mark in the rest, and
/// is in the third list.
fn split_quotes(text: &str) -> (String, Vec<String>, Vec<String>) {
    let mut rest = String::new();
    let mut phrases = Vec::new();
    let mut not: Vec<String> = Vec::new();
    let mut negated = false;
    let mut cur: Option<String> = None;
    let mark = |p: String, rest: &mut String, not: &mut Vec<String>| {
        let p = tv_ai::ocr::fold(&p);
        if !p.is_empty() {
            rest.push_str(&format!("{}{} ", terms::QUOTED, not.len()));
            not.push(p);
        }
    };
    for c in text.chars() {
        if QUOTES.contains(&c) {
            match cur.take() {
                Some(p) if negated => mark(p, &mut rest, &mut not),
                Some(p) => {
                    phrases.push(p);
                    rest.push(' ');
                }
                None => {
                    let last = rest.split_whitespace().last().unwrap_or("").to_lowercase();
                    negated = (rest.ends_with('-') && last == "-") || ["without", "not", "no", "except", "excluding"].contains(&last.as_str());
                    cur = Some(String::new());
                    if !negated {
                        rest.push(' ');
                    }
                }
            }
        } else if let Some(p) = cur.as_mut() {
            p.push(c);
        } else {
            rest.push(c);
        }
    }
    match cur {
        Some(p) if negated => mark(p, &mut rest, &mut not),
        p => phrases.extend(p),
    }
    let phrases = phrases.iter().map(|p| tv_ai::ocr::fold(p)).filter(|p| !p.is_empty()).collect();
    (rest, phrases, not)
}

fn month_of(w: &str) -> Option<u32> {
    crate::grid::MONTHS.iter().position(|m| {
        let m = m.to_lowercase();
        w == m || (w.len() >= 3 && m.starts_with(w) && w.len() <= m.len())
    })
    .map(|i| i as u32 + 1)
}

/// Read the search text. `people`: (id, name), most media first.
pub(super) fn parse(text: &str, people: &[(i64, String)], places: &tv_map::places::PlaceIndex, devices: &[String], folders: &[String]) -> Query {
    parse_at(text, people, places, devices, folders, chrono::Local::now().naive_local())
}

fn parse_at(text: &str, people: &[(i64, String)], places: &tv_map::places::PlaceIndex, devices: &[String], folders: &[String], now: chrono::NaiveDateTime) -> Query {
    let (rest, phrases, quoted) = split_quotes(text);
    let text = rest.as_str();
    let names: Vec<(i64, Vec<String>)> = people.iter().map(|(id, n)| (*id, words_of(n))).filter(|(_, w)| !w.is_empty()).collect();
    let words = terms::split_words(join_ranges(words_of(text)), &names);
    let open_end = !text.ends_with(|c: char| c.is_whitespace() || c == ',');
    let mut r = terms::Reader { words, names, places, devices, folders, quoted, open_end, now, weak: true, gave: false };
    loop {
        let mut q = Query { phrases: phrases.clone(), ..Default::default() };
        let mut i = 0;
        while i < r.words.len() {
            match r.term(i, &mut q, true) {
                terms::Step::Next(n) => i = n,
                terms::Step::Stop => break,
            }
        }
        // words left over make it a description: "night sky", "cats or dogs"
        if r.weak && r.gave && !q.hard && !q.free.is_empty() {
            r.weak = false;
            continue;
        }
        return q;
    }
}

/// The end of the text being typed as a name: (byte where it starts, people
/// whose name it begins), best first.
pub(super) fn fragment(text: &str, people: &[(i64, String)], places: &tv_map::places::PlaceIndex, devices: &[String], folders: &[String]) -> Option<(usize, Vec<Sugg>)> {
    if text.ends_with(|c: char| c.is_whitespace() || c == ',' || c == '&' || c == '+' || c == '/' || c == '-') {
        return None;
    }
    // inside "quotes" (or just after them): text to find, not names
    if text.ends_with(QUOTES) || text.chars().filter(|c| QUOTES.contains(c)).count() % 2 == 1 {
        return None;
    }
    // word starts in the original text
    let mut starts = Vec::new();
    let mut prev_sep = true;
    for (b, c) in text.char_indices() {
        // a leading "-" excludes: the name starts after it
        let sep = c.is_whitespace() || c == ',' || c == '&' || c == '+' || c == '/' || (c == '-' && prev_sep);
        if !sep && prev_sep {
            starts.push(b);
        }
        prev_sep = sep;
    }
    // the longest tail that a whole name begins with, else the last word
    for &s in &starts {
        let tail = text[s..].to_lowercase();
        let tail = tail.trim();
        let last = s == *starts.last().unwrap();
        let mut hits: Vec<Sugg> = people.iter().filter(|(_, n)| n.to_lowercase().starts_with(tail)).map(|(id, _)| Sugg::Person(*id)).collect();
        if last {
            for (id, n) in people {
                if !hits.contains(&Sugg::Person(*id)) && n.to_lowercase().split_whitespace().any(|w| w.starts_with(tail)) {
                    hits.push(Sugg::Person(*id));
                }
            }
        }
        // places, the ones with the most items first
        let mut pl: Vec<(&String, usize)> = places
            .names
            .iter()
            .filter(|(k, _)| k.starts_with(tail) || (last && k.split(' ').any(|w| w.starts_with(tail))))
            .map(|(k, v)| (k, v.1.len()))
            .collect();
        pl.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        hits.extend(pl.into_iter().take(SUGGEST_MAX).map(|(k, _)| Sugg::Place(k.clone())));
        // devices (most items first, as given): after "from", any of them
        let after_from = text[..s].trim_end().to_lowercase().ends_with("from");
        for d in devices {
            let dl = d.to_lowercase();
            let alias = dl.split_once(' ').map(|a| a.1.to_string()).unwrap_or_default();
            if (tail.len() >= 2 || after_from)
                && (dl.starts_with(tail) || (!alias.is_empty() && alias.starts_with(tail)) || (last && dl.split(' ').any(|w| w.starts_with(tail)))) {
                    hits.push(Sugg::Device(d.clone()));
                }
        }
        // phone folders (most items first): after "from", any of them
        for f in folders {
            let fl = f.to_lowercase();
            if (tail.len() >= 2 || after_from) && (fl.starts_with(tail) || (last && fl.split(' ').any(|w| w.starts_with(tail)))) {
                hits.push(Sugg::Folder(f.clone()));
            }
        }
        if !hits.is_empty() {
            return Some((s, hits));
        }
    }
    None
}

impl App {
    /// Empty the search (all of the Gallery again).
    pub(super) fn clear_search(&mut self) {
        self.search.text.clear();
        self.search.only = false;
        self.search.dismissed = false;
    }

    /// The text a suggestion puts in the field.
    fn sugg_name(&self, s: &Sugg) -> Option<String> {
        match s {
            Sugg::Person(id) => self.people.person(*id).map(|p| p.name.clone()),
            Sugg::Place(k) => self.search.places.names.get(k).map(|v| v.0.clone()),
            Sugg::Device(d) | Sugg::Folder(d) => Some(d.clone()),
        }
    }

    /// (Re)read the place names when the map's points change (off the UI
    /// thread; only once per change).
    fn pump_places(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.search.places_rx {
            if let Ok(idx) = rx.try_recv() {
                self.search.places = Arc::new(idx);
                self.search.places_n += 1;
                self.search.places_rx = None;
            }
        }
        let gen = self.map.points_gen();
        if gen == self.search.places_gen || self.search.places_rx.is_some() || !self.map.has_map_data() {
            return;
        }
        if self.map.points().is_empty() {
            // (every placed item left, a hidden folder's say: no places now)
            self.search.places_gen = gen;
            self.search.places = Default::default();
            self.search.places_n += 1;
            return;
        }
        self.search.places_gen = gen;
        let (tx, rx) = std::sync::mpsc::channel();
        let (src, pts, ctx) = (self.map.sources(), self.map.points().to_vec(), ctx.clone());
        let _ = std::thread::Builder::new().name("place-names".into()).spawn(move || {
            let idx = tv_map::places::build(&src, &pts);
            let _ = tx.send(idx);
            ctx.request_repaint();
        });
        self.search.places_rx = Some(rx);
    }

    /// Every phone / camera in the library, most items first.
    /// Phone folders, most items first.
    pub(super) fn folder_names(&self) -> Vec<String> {
        self.gallery.folders.names.iter().map(|f| f.0.clone()).collect()
    }

    pub(super) fn device_names(&mut self) -> Vec<String> {
        self.facts.set_off(&self.gallery.hidden);
        self.facts.devices().iter().map(|d| d.0.clone()).collect()
    }

    /// Everyone a typed name can mean. Hidden people are last: a name both
    /// have means the one who isn't hidden.
    fn search_people(&self) -> Vec<(i64, String)> {
        self.people.people().iter().chain(self.people.hidden_people()).map(|p| (p.id, p.name.clone())).collect()
    }

    /// Re-run the search when the text, the toggle or the library changed.
    fn apply_search(&mut self, now: f64) {
        if let Some(shapes) = self.search.shapes_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.search.shapes_rx = None;
            self.search.shapes = Some(Arc::new(shapes));
            self.search.shapes_n += 1;
        }
        let people_n = (self.people.people().len(), self.people.hidden_people().len());
        let key = (self.search.text.clone(), self.search.only, self.gallery.generation + self.search.places_n * 1_000_000 + self.facts.gen * 1_000_000_000, people_n, (self.ai.sem_gen, self.search.shapes_n));
        if key == self.search.applied {
            return;
        }
        crate::app::frame_note("search re-run");
        self.search.applied = key;
        let people = self.search_people();
        let devs = self.device_names();
        let fols = self.folder_names();
        let q = parse(&self.search.text, &people, &self.search.places, &devs, &fols);
        self.search.has_people = !q.people.is_empty();
        // words the parser did not know: a description for the search index
        // (when there is one; without it they mean no results, as before)
        let mut sem = None;
        if q.unknown && !q.hard && !q.free.is_empty() {
            self.want_index();
            if self.ai.index_loading() {
                return;
            }
            match self.sem_scores(&q.free.join(" ")) {
                super::ai::Sem::Ready(s) => sem = Some(s),
                super::ai::Sem::Wait => return,
                super::ai::Sem::Off => {}
            }
        }
        // shapes: from the thumbnails' sizes (read again when the library changes)
        let shaped = !q.shapes.is_empty() || q.not.iter().any(|n| !n.shapes.is_empty());
        if shaped && self.search.shapes_rx.is_none() && (self.search.shapes.is_none() || self.search.shapes_gen != self.gallery.generation) {
            self.search.shapes_gen = self.gallery.generation;
            let (tx, rx) = std::sync::mpsc::channel();
            let (data, ctx) = (self.data_dir.clone(), self.ctx.clone());
            let _ = std::thread::Builder::new().name("shapes".into()).spawn(move || {
                let _ = tx.send(tv_thumbs::shapes(&data).unwrap_or_default());
                ctx.request_repaint();
            });
            self.search.shapes_rx = Some(rx);
        }
        if shaped && self.search.shapes.is_none() {
            return;
        }
        let mut ocr = None;
        if !q.phrases.is_empty() || q.not.iter().any(|n| !n.phrases.is_empty()) {
            match self.want_ocr() {
                Some(o) => ocr = Some(o),
                None => return,
            }
        }
        let only = if q.is_empty() {
            None
        } else if q.unknown && sem.is_none() {
            Some(Arc::new(HashSet::new()))
        } else {
            let alone = self.search.only && !q.people.is_empty();
            let fo = self.gallery.folders.clone();
            let sets = terms::Sets::new(&q, &self.search.places, self.map.points());
            let no_shapes = Default::default();
            let ctx = terms::Ctx {
                facts: &self.facts,
                durations: &self.durations,
                people_of: &self.gallery.people_of,
                folders: &fo,
                faces: &self.ai.faces_of,
                looked: &self.ai.looked,
                shapes: self.search.shapes.as_deref().unwrap_or(&no_shapes),
            };
            // quoted text: in the file's name, the photo or its caption
            let written = |m: &tv_people::MediaRef, phrases: &[String]| {
                let read = ocr.as_ref().and_then(|o| o.get(&(m.thumb.id() as i64)));
                quoted_in(&m.path, &[read, fo.desc.get(&m.id)], phrases)
            };
            let ids = self
                .gallery
                .items
                .iter()
                .filter(|m| terms::hits(&q, &sets, m, &ctx, alone))
                .filter(|m| !q.not.iter().zip(&sets.not).any(|(n, s)| terms::hits(n, s, m, &ctx, false) && written(m, &n.phrases)))
                .collect::<Vec<&tv_people::MediaRef>>();
            let mut hits = ids;
            if let Some(s) = &sem {
                // the best matches, near the top score
                let mut sc: Vec<(f32, &tv_people::MediaRef)> = hits.iter().filter_map(|m| s.get(&(m.thumb.id() as i64)).map(|v| (*v, *m))).collect();
                sc.sort_by(|a, b| b.0.total_cmp(&a.0));
                let floor = sc.first().map_or(1.0, |x| (x.0 - SEM_BAND).max(SEM_MIN));
                hits = sc.into_iter().take_while(|x| x.0 >= floor).take(SEM_MAX).map(|x| x.1).collect();
            }
            hits.retain(|m| written(m, &q.phrases));
            let ids: HashSet<i64> = hits.iter().map(|m| m.id).collect();
            Some(Arc::new(ids))
        };
        let mut view = self.gallery.grid.view().clone();
        view.only = only;
        self.gallery.grid.set_view(view, now);
    }

    /// The bar above the Gallery: the field, "Only Them", sort and the
    /// photo / video toggles.
    pub(super) fn search_bar(&mut self, ui: &mut egui::Ui, bar: Rect, live: bool) {
        let now = ui.input(|i| i.time);
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        // names to search need the people list, even if People was never opened
        self.people.poll(&mut self.cache);
        let cy = bar.top() + BAR_H / 2.0;
        // sort / photos / videos at the right end
        let tools_right = Pos2::new(bar.right() - 30.0, cy);
        let sel = self.gallery.grid.selecting;
        // the grid's selection buttons sit where these are (when the bar
        // isn't pinned above the grid): these give way, and the field ends
        // short of them
        let s = if self.search.pinned_now { 0.0 } else { self.gallery.grid.sel_amount() };
        self.gallery.grid.tools(ui, tools_right, 1.0 - s, live && !sel, false);
        let free_right = tools_right.x - 44.0 * 2.0 - 30.0;
        let sel_right = self.gallery.grid.sel_left(ui) - 12.0;
        let right_end = free_right + (sel_right.min(free_right) - free_right) * s;
        let pill = Rect::from_min_max(Pos2::new(bar.left() + 14.0, cy - 19.0), Pos2::new(right_end, cy + 19.0));
        if pill.width() < 80.0 {
            return;
        }
        let p = ui.painter().clone();
        let field_id = egui::Id::unique("gallery-search");
        let focused = ui.memory(|m| m.has_focus(field_id));
        p.rect_filled(pill, 19.0, if focused { crate::theme::RAISED } else { ROW });
        if focused {
            p.rect_stroke(pill, 19.0, Stroke::new(1.0, self.accent.gamma_multiply(0.7)), egui::StrokeKind::Inside);
        }
        p.text(Pos2::new(pill.left() + 18.0, cy), Align2::CENTER_CENTER, I_SEARCH, icon_font(13.0), Color32::from_gray(150));
        if live {
            // a click anywhere on the pill types into it (registered first:
            // the buttons on it win)
            let bg = ui.interact(pill, field_id.with("pill"), Sense::click_and_drag());
            if bg.clicked() {
                self.search.focus_req = true;
            }
        }

        // "Only Them" grows in at the right end while people are named
        self.search.only_t.target = if self.search.has_people { 1.0 } else { 0.0 };
        if self.search.only_t.step(dt) {
            ui.ctx().request_repaint();
        }
        let ot = self.search.only_t.value.max(0.0);
        let only_w = 96.0;
        let mut right = pill.right() - 6.0;
        if ot > 0.002 {
            let r = Rect::from_min_max(Pos2::new(right - only_w * ot.min(1.0), cy - 14.0), Pos2::new(right, cy + 14.0));
            let on = self.search.only;
            let resp = if live && ot > 0.5 { Some(ui.interact(r, field_id.with("only"), Sense::click_and_drag())) } else { None };
            let down = resp.as_ref().is_some_and(|r| r.is_pointer_button_down_on());
            let fill = if on { self.accent.gamma_multiply(if down { 0.7 } else { 0.85 }) } else if down { Color32::from_gray(70) } else { Color32::from_gray(52) };
            p.rect_filled(r, 14.0, fill);
            let fs = (12.5 * ot.clamp(0.0, 1.0)).max(0.5);
            p.with_clip_rect(r).text(r.center(), Align2::CENTER_CENTER, "Only Them", FontId::new(fs, FontFamily::Name("bold".into())), if on { Color32::WHITE } else { Color32::from_gray(215) });
            if resp.is_some_and(|r| r.clicked()) {
                self.search.only = !on;
                if on {
                    // switched off: an "only" in the text goes with it
                    let kept: Vec<&str> = self.search.text.split(' ').filter(|w| !ONLY.contains(&w.to_lowercase().as_str())).collect();
                    self.search.text = kept.join(" ");
                }
            }
            right = r.left() - 4.0;
        }
        // the clear button
        if !self.search.text.is_empty() {
            let r = Rect::from_center_size(Pos2::new(right - 14.0, cy), Vec2::splat(26.0));
            let resp = if live { Some(ui.interact(r, field_id.with("clear"), Sense::click_and_drag())) } else { None };
            if resp.as_ref().is_some_and(|r| r.is_pointer_button_down_on()) {
                p.circle_filled(r.center(), 12.0, Color32::from_white_alpha(24));
            }
            p.text(r.center(), Align2::CENTER_CENTER, I_CLEAR, icon_font(10.0), Color32::from_gray(170));
            if resp.is_some_and(|r| r.clicked()) {
                self.clear_search();
                self.search.focus_req = true;
            }
            right = r.left() - 2.0;
        }

        // suggestions for the name being typed (hidden people aren't offered)
        let people = self.search_people();
        let devs = self.device_names();
        let fols = self.folder_names();
        let frag = if focused && !self.search.dismissed { fragment(&self.search.text, &people[..self.people.people().len()], &self.search.places, &devs, &fols) } else { None };
        let suggestions: Vec<Sugg> = frag
            .as_ref()
            .map(|(s, hits)| {
                // what's already named before it isn't offered again
                let before = parse(&self.search.text[..*s], &people, &self.search.places, &devs, &fols);
                hits.iter()
                    .filter(|h| match h {
                        Sugg::Person(id) => !before.people.contains(id),
                        Sugg::Place(k) => !before.places.contains(k),
                        Sugg::Device(d) => !before.devices.contains(d),
                        Sugg::Folder(f) => !before.folders.contains(f),
                    })
                    .take(SUGGEST_MAX)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if !suggestions.is_empty() {
            self.search.sugg = suggestions.clone();
        }
        self.search.hi = self.search.hi.min(suggestions.len().saturating_sub(1));
        // keys the field would otherwise take
        let mut accept = None;
        // Esc: a search goes (emptied) and the field lets go
        if focused && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            self.clear_search();
            ui.memory_mut(|m| m.surrender_focus(field_id));
        }
        if focused {
            // Tab never leaves the field
            let tab = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Tab));
            if !suggestions.is_empty() {
                let (enter, up, down) = ui.input_mut(|i| {
                    (
                        i.consume_key(egui::Modifiers::NONE, Key::Enter),
                        i.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
                        i.consume_key(egui::Modifiers::NONE, Key::ArrowDown),
                    )
                });
                if up {
                    self.search.hi = self.search.hi.saturating_sub(1);
                }
                if down {
                    self.search.hi = (self.search.hi + 1).min(suggestions.len() - 1);
                }
                if tab || enter {
                    accept = Some(suggestions[self.search.hi].clone());
                }
            }
        }

        // the field itself
        let text_rect = Rect::from_min_max(Pos2::new(pill.left() + 34.0, pill.top()), Pos2::new(right.max(pill.left() + 60.0), pill.bottom()));
        let before = self.search.text.clone();
        // a typed " comes in pairs, the caret between; typed again before
        // its pair's closing " it just steps over it
        if focused {
            let quotes = ui.input_mut(|i| {
                let n = i.events.iter().filter(|e| matches!(e, egui::Event::Text(t) if t == "\"")).count();
                i.events.retain(|e| !matches!(e, egui::Event::Text(t) if t == "\""));
                n
            });
            for _ in 0..quotes {
                let mut st = egui::TextEdit::load_state(ui.ctx(), field_id).unwrap_or_default();
                let n = self.search.text.chars().count();
                let (a, b) = st.cursor.char_range().map_or((n, n), |r| {
                    let (x, y) = (r.primary.index.0.min(n), r.secondary.index.0.min(n));
                    (x.min(y), x.max(y))
                });
                let (text, caret) = quote_typed(&self.search.text, a, b);
                self.search.text = text;
                st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(caret))));
                st.store(ui.ctx(), field_id);
            }
        }
        let edit = egui::TextEdit::singleline(&mut self.search.text)
            .id(field_id)
            .frame(egui::Frame::NONE)
            .hint_text(egui::RichText::new("Search for videos, people, places\u{2026}").color(Color32::from_gray(120)))
            .font(FontId::proportional(crate::theme::TEXT_LABEL))
            .text_color(Color32::from_gray(235))
            .align(egui::Align2::LEFT_CENTER)
            .lock_focus(true)
            .desired_width(text_rect.width());
        let resp = ui.put(text_rect, edit);
        if self.search.focus_req {
            resp.request_focus();
            self.search.focus_req = false;
        }
        if let Some(sg) = accept {
            if let (Some((s, _)), Some(name)) = (frag.as_ref(), self.sugg_name(&sg)) {
                self.search.text.truncate(*s);
                self.search.text.push_str(&name);
                self.search.text.push(' ');
                // the caret to the end
                let n = self.search.text.chars().count();
                if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), field_id) {
                    st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(n))));
                    st.store(ui.ctx(), field_id);
                }
            }
        }
        if self.search.text != before {
            self.search.dismissed = false;
            self.search.hi = 0;
            // "only" typed in turns the pill on
            let people = self.search_people();
            let devs = self.device_names();
            let fols = self.folder_names();
            if parse(&self.search.text, &people, &self.search.places, &devs, &fols).only {
                self.search.only = true;
            }
        }
        self.search.focused = resp.has_focus();
        self.pump_places(ui.ctx());
        self.apply_search(now);

        // the suggestions card, under the field
        self.search.sugg_t.target = if suggestions.is_empty() { 0.0 } else { 1.0 };
        if self.search.sugg_t.step(dt) {
            ui.ctx().request_repaint();
        }
        let t = self.search.sugg_t.value.clamp(0.0, 1.0);
        if t > 0.01 {
            let list = if suggestions.is_empty() { self.search.sugg.clone() } else { suggestions.clone() };
            let w = pill.width().min(420.0);
            let h = list.len() as f32 * SUGGEST_ROW + 12.0;
            let k = 0.92 + 0.08 * t;
            let card = Rect::from_min_size(Pos2::new(pill.left(), pill.bottom() + 6.0), Vec2::new(w * k, h * k));
            p.rect_filled(card.translate(Vec2::new(0.0, 4.0)).expand(2.0), 14.0, Color32::from_black_alpha((80.0 * t) as u8));
            p.rect(card, crate::theme::R_MENU, crate::theme::MENU.gamma_multiply(t), Stroke::new(1.0, Color32::from_white_alpha((18.0 * t) as u8)), egui::StrokeKind::Inside);
            if !suggestions.is_empty() && live {
                ui.interact(card, field_id.with("sugg-card"), Sense::click_and_drag());
            }
            let mut y = card.top() + 6.0 * k;
            for (i, sg) in list.iter().enumerate() {
                let r = Rect::from_min_size(Pos2::new(card.left() + 5.0, y), Vec2::new(card.width() - 10.0, SUGGEST_ROW * k));
                y += SUGGEST_ROW * k;
                let Some(name) = self.sugg_name(sg) else { continue };
                if !suggestions.is_empty() && live {
                    let resp = ui.interact(r, field_id.with(("sugg", i)), Sense::click_and_drag());
                    if resp.hovered() && ui.input(|i| i.pointer.delta() != Vec2::ZERO) {
                        self.search.hi = i;
                    }
                    if resp.clicked() {
                        if let Some((s, _)) = frag.as_ref() {
                            self.search.text.truncate(*s);
                            self.search.text.push_str(&name);
                            self.search.text.push(' ');
                            self.search.focus_req = true;
                            let n = self.search.text.chars().count();
                            if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), field_id) {
                                st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(n))));
                                st.store(ui.ctx(), field_id);
                            }
                        }
                    }
                }
                if i == self.search.hi && !suggestions.is_empty() {
                    p.rect_filled(r, 8.0, Color32::from_white_alpha((22.0 * t) as u8));
                }
                let av = Rect::from_center_size(Pos2::new(r.left() + 22.0, r.center().y), Vec2::splat(30.0 * k));
                let n = match sg {
                    Sugg::Person(id) => {
                        let Some(person) = self.people.person(*id).cloned() else { continue };
                        super::pages::paint_avatar(&p, &mut self.cache, person.cover.as_ref(), &person.name, av, t);
                        person.photos + person.videos
                    }
                    Sugg::Place(key) => {
                        p.circle_filled(av.center(), av.width() / 2.0, ROW.gamma_multiply(t));
                        p.text(av.center(), Align2::CENTER_CENTER, "\u{E707}", icon_font(13.0 * k), Color32::from_gray(200).gamma_multiply(t));
                        self.search.places.names.get(key).map_or(0, |v| v.1.len() as u32)
                    }
                    Sugg::Device(d) => {
                        p.circle_filled(av.center(), av.width() / 2.0, ROW.gamma_multiply(t));
                        p.text(av.center(), Align2::CENTER_CENTER, "\u{E8EA}", icon_font(13.0 * k), Color32::from_gray(200).gamma_multiply(t));
                        self.facts.devices.iter().find(|x| &x.0 == d).map_or(0, |x| x.1)
                    }
                    Sugg::Folder(f) => {
                        p.circle_filled(av.center(), av.width() / 2.0, ROW.gamma_multiply(t));
                        p.text(av.center(), Align2::CENTER_CENTER, "\u{E8B7}", icon_font(13.0 * k), Color32::from_gray(200).gamma_multiply(t));
                        self.gallery.folders.names.iter().find(|x| &x.0 == f).map_or(0, |x| x.1)
                    }
                };
                p.text(Pos2::new(r.left() + 46.0, r.center().y), Align2::LEFT_CENTER, &name, FontId::proportional(14.0 * k), Color32::from_gray(235).gamma_multiply(t));
                p.text(
                    Pos2::new(r.right() - 12.0, r.center().y),
                    Align2::RIGHT_CENTER,
                    tv_people::items(n),
                    FontId::proportional(12.0 * k),
                    Color32::from_gray(130).gamma_multiply(t),
                );
            }
        }
    }
}

/// `text` after typing `"` with the selection `a..b` (characters): a
/// selection is wrapped in quotes; inside a quote, before its closing `"`,
/// the caret steps over it; elsewhere a pair goes in (just one before a
/// word). Returns the text and where the caret goes.
fn quote_typed(text: &str, a: usize, b: usize) -> (String, usize) {
    let chars: Vec<char> = text.chars().collect();
    let (a, b) = (a.min(chars.len()), b.min(chars.len()));
    let at = |k: usize| -> String { chars[..k].iter().collect() };
    let from = |k: usize| -> String { chars[k..].iter().collect() };
    if a != b {
        let mid: String = chars[a..b].iter().collect();
        return (format!("{}\"{mid}\"{}", at(a), from(b)), b + 2);
    }
    let inside = chars[..a].iter().filter(|c| **c == '"').count() % 2 == 1;
    let next = chars.get(a).copied();
    if inside && next == Some('"') {
        return (text.to_string(), a + 1);
    }
    if inside || next.is_some_and(|c| !c.is_whitespace()) {
        return (format!("{}\"{}", at(a), from(a)), a + 1);
    }
    (format!("{}\"\"{}", at(a), from(a)), a + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_pair_up() {
        assert_eq!(quote_typed("", 0, 0), ("\"\"".to_string(), 1));
        assert_eq!(quote_typed("bob ", 4, 4), ("bob \"\"".to_string(), 5));
        // typing the closing one steps over the one put in for it
        assert_eq!(quote_typed("\"new york\"", 9, 9), ("\"new york\"".to_string(), 10));
        // before a word: just the one
        assert_eq!(quote_typed("york", 0, 0), ("\"york".to_string(), 1));
        // inside a quote with no closing one: closes it
        assert_eq!(quote_typed("\"new york", 9, 9), ("\"new york\"".to_string(), 10));
        // a selection is wrapped
        assert_eq!(quote_typed("in new york", 3, 11), ("in \"new york\"".to_string(), 13));
    }

    fn none() -> tv_map::places::PlaceIndex {
        Default::default()
    }

    fn ppl() -> Vec<(i64, String)> {
        vec![(1, "John Smith".into()), (2, "Jane".into()), (3, "John Doe".into())]
    }

    #[test]
    fn reads_people_and_keywords() {
        let p = ppl();
        let q = parse("Videos of John", &p, &none(), &[], &[]);
        assert_eq!(q.people, vec![1]);
        assert!(q.videos && !q.unknown);
        let q = parse("John Doe and Jane", &p, &none(), &[], &[]);
        assert_eq!(q.people, vec![3, 2]);
        let q = parse("john, jane", &p, &none(), &[], &[]);
        assert_eq!(q.people, vec![1, 2]);
        let q = parse("Only John and Jane", &p, &none(), &[], &[]);
        assert!(q.only);
        assert_eq!(q.people, vec![1, 2]);
        let q = parse("Jane's videos 2023 march", &p, &none(), &[], &[]);
        assert_eq!(q.years, vec![2023]);
        assert_eq!(q.months, vec![3]);
        assert!(parse("zebra", &p, &none(), &[], &[]).unknown);
        // still typing a name
        assert!(!parse("Jane, Jo", &p, &none(), &[], &[]).unknown);
    }

    #[test]
    fn reads_lengths_rates_times_devices() {
        let p = ppl();
        let d = vec!["Apple iPhone 12".to_string(), "Apple iPhone 5c".to_string(), "samsung SM-G973F".to_string()];
        let q = parse("videos under 1 minute", &p, &none(), &d, &[]);
        assert_eq!(q.dur_max, Some(60.0));
        assert!(!q.unknown);
        assert_eq!(parse("longer than 1m30s", &p, &none(), &d, &[]).dur_min, Some(90.0));
        assert_eq!(parse("over 1min30s", &p, &none(), &d, &[]).dur_min, Some(90.0));
        assert_eq!(parse("shorter than 1 minute and 30 seconds", &p, &none(), &d, &[]).dur_max, Some(90.0));
        assert_eq!(parse("over 1hr30min", &p, &none(), &d, &[]).dur_min, Some(5400.0));
        assert_eq!(parse("under 30s", &p, &none(), &d, &[]).dur_max, Some(30.0));
        assert_eq!(parse("below 30 seconds", &p, &none(), &d, &[]).dur_max, Some(30.0));
        assert_eq!(parse("taken before 12pm", &p, &none(), &d, &[]).tod_before, Some(12 * 3600));
        assert_eq!(parse("after 22:45", &p, &none(), &d, &[]).tod_after, Some(22 * 3600 + 45 * 60));
        assert_eq!(parse("after 2023", &p, &none(), &d, &[]).after, Some((2023, 12)));
        assert_eq!(parse("videos shot at 24fps", &p, &none(), &d, &[]).fps_eq, vec![(24.0, 0.6)]);
        assert_eq!(parse("59.94 fps", &p, &none(), &d, &[]).fps_eq, vec![(59.94, 0.02)]);
        assert_eq!(parse("below 30fps", &p, &none(), &d, &[]).fps_max, Some((30.0, 0.6)));
        assert!(parse("live photos", &p, &none(), &d, &[]).live);
        assert_eq!(parse("from iPhone 12", &p, &none(), &d, &[]).devices, vec!["Apple iPhone 12".to_string()]);
        assert_eq!(parse("from iphone", &p, &none(), &d, &[]).devices.len(), 2);
        assert_eq!(parse("Jane from samsung sm-g973f", &p, &none(), &d, &[]).devices, vec!["samsung SM-G973F".to_string()]);
        let q = parse("videos of Jane 7-14s long taken 1-3pm shot at 20-40fps this month", &p, &none(), &d, &[]);
        assert!(!q.unknown, "{q:?}");
        assert_eq!((q.dur_min, q.dur_max), (Some(6.5), Some(14.5)));
        assert_eq!((q.tod_after, q.tod_before), (Some(13 * 3600), Some(15 * 3600)));
        assert_eq!((q.fps_min, q.fps_max), (Some((20.0, -0.6)), Some((40.0, -0.6))));
        assert!(q.span.is_some());
        assert_eq!(parse("between 7 and 14 seconds", &p, &none(), &d, &[]).dur_max, Some(14.5));
        assert_eq!(parse("1m - 1m30s", &p, &none(), &d, &[]).dur_max, Some(90.5));
        let q = parse("videos of John Smith Jane on eid ul azha", &p, &none(), &d, &[]);
        assert_eq!(q.eid, vec![false]);
        assert!(!q.unknown);
        assert_eq!(parse("eid-ul-fitr", &p, &none(), &d, &[]).eid, vec![true]);
        assert_eq!(parse("eid", &p, &none(), &d, &[]).eid, vec![true, false]);
        // Eid al-Fitr 2024 was 10 April, al-Adha 16 June
        let day = |y, m, dd| chrono::NaiveDate::from_ymd_opt(y, m, dd).unwrap().and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp() / 86_400;
        assert!(eid_days(true).iter().any(|(a, b)| (*a..=*b).contains(&day(2024, 4, 10))));
        assert!(eid_days(false).iter().any(|(a, b)| (*a..=*b).contains(&day(2024, 6, 16))));
        assert!(eid_days(true).iter().any(|(a, b)| (*a..=*b).contains(&day(2025, 3, 30))));
        assert!(eid_days(false).iter().any(|(a, b)| (*a..=*b).contains(&day(2025, 6, 6))));
        // still typing
        assert!(!parse("videos under 1", &p, &none(), &d, &[]).unknown);
        assert!(!parse("videos lon", &p, &none(), &d, &[]).unknown);
        assert_eq!(fragment("from iph", &p, &none(), &d, &[]).map(|f| f.1.len()), Some(2));
    }

    #[test]
    fn reads_sizes() {
        let read = |s: &str| {
            let q = parse(s, &[], &none(), &[], &[]);
            assert!(!q.unknown, "{s}: {q:?}");
            (q.size_min, q.size_max)
        };
        for s in ["under", "below", "less than", "smaller than"] {
            assert_eq!(read(&format!("{s} 5 MB")), (None, Some(5_000_000)), "{s}");
        }
        for s in ["over", "above", "more than", "larger than", "bigger than"] {
            assert_eq!(read(&format!("{s} 1.5gb")), (Some(1_500_000_000), None), "{s}");
        }
        assert_eq!(read("videos over 200KB"), (Some(200_000), None));
        for s in ["5-10mb", "5 - 10 MB", "between 5 and 10 mb", "5mb to 10mb"] {
            assert_eq!(read(s), (Some(4_999_999), Some(10_000_001)), "{s}");
        }
        // minutes stay minutes
        let q = parse("over 5m", &[], &none(), &[], &[]);
        assert_eq!((q.dur_min, q.size_min), (Some(300.0), None));
        // half-typed: nothing blanks
        for s in ["over", "over 5", "over 5 k", "over 5k", "over 1.5 g", "between 5 and 10 k"] {
            read(s);
        }
    }

    #[test]
    fn quotes_are_text_and_free_words_a_description() {
        let p = ppl();
        let q = parse("John \"Chai Time\" 2023", &p, &none(), &[], &[]);
        assert_eq!(q.phrases, vec!["chai time".to_string()]);
        assert!(!q.unknown && q.people == vec![1] && q.years == vec![2023]);
        assert_eq!(parse("\"kya hal", &p, &none(), &[], &[]).phrases, vec!["kya hal".to_string()]);
        assert_eq!(fragment("\"jo", &p, &none(), &[], &[]), None);
        // the closing one typed in for you reads the same
        assert_eq!(parse("\"kya hal\"", &p, &none(), &[], &[]).phrases, vec!["kya hal".to_string()]);
        assert_eq!(fragment("\"jo\"", &p, &none(), &[], &[]), None);
        assert!(parse("\"\"", &p, &none(), &[], &[]).phrases.is_empty());
        let q = parse("dog beach 2021", &p, &none(), &[], &[]);
        assert!(q.unknown && !q.hard);
        assert_eq!(q.free, vec!["dog".to_string(), "beach".to_string()]);
        assert!(parse("before zebra", &p, &none(), &[], &[]).hard);
    }

    #[test]
    fn reads_snapchat() {
        let fols = ["Snapchat".to_string(), "Snapseed".to_string()];
        let p = |t: &str| parse(t, &ppl(), &none(), &[], &fols);
        for t in ["snap", "snaps", "snapchat", "snapchats", "from snapchat", "snaps 2019", "snapchat m"] {
            let q = p(t);
            assert!(q.snaps && q.folders.is_empty() && !q.unknown, "{t}");
        }
        for t in ["snapchat memories", "snap memories", "snapchat memory"] {
            let q = p(t);
            assert!(!q.snaps && q.folders == ["Snapchat Memories"] && !q.unknown, "{t}");
        }
        assert!(p("-snaps").not[0].snaps && p("without snapchat").not[0].snaps);
        assert_eq!(p("snapseed").folders, ["Snapseed"]);
    }

    #[test]
    fn reads_phone_folders_last() {
        let p = ppl();
        let f = vec!["Screenshots".to_string(), "WhatsApp Images".to_string(), "Camera".to_string()];
        assert_eq!(parse("screenshots 2023", &p, &none(), &[], &f).folders, vec!["Screenshots"]);
        let q = parse("from WhatsApp", &p, &none(), &[], &f);
        assert_eq!(q.folders, vec!["WhatsApp Images"]);
        assert!(!q.unknown);
        // only the start of a name after "from"
        assert!(parse("whatsapp 2023", &p, &none(), &[], &f).unknown);
        // words the search already knew keep their meaning
        assert!(parse("images", &p, &none(), &[], &f).photos);
        assert!(parse("images", &p, &none(), &[], &f).folders.is_empty());
        assert_eq!(parse("John screenshots", &p, &none(), &[], &f).people.len(), 1);
        let (_, hits) = fragment("from wha", &p, &none(), &[], &f).unwrap();
        assert_eq!(hits, vec![Sugg::Folder("WhatsApp Images".into())]);
    }

    #[test]
    fn quotes_find_file_names() {
        let path = std::path::Path::new("D:/2436 trip/IMG_2436.HEIC");
        let (read, note) = ("chai time".to_string(), "at the lake".to_string());
        let hit = |s: &str| quoted_in(path, &[Some(&read), Some(&note)], &split_quotes(s).1);
        assert!(hit("\"IMG_2436\"") && hit("\"img_2436.heic\"") && hit("\"2436"));
        assert!(hit("\"Chai\"") && hit("\"lake\"") && hit("\"IMG_2436\" \"chai\""));
        // the folder isn't the name, and every phrase has to be somewhere
        assert!(!hit("\"trip\"") && !hit("\"IMG_2436\" \"tea\""));
        assert!(quoted_in(path, &[None, None], &split_quotes("\"img_24\"").1));
    }

    #[test]
    fn reads_date_phrases() {
        let day = |y, m, d| chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap();
        let at = |y, m, d| day(y, m, d).and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp();
        let now = day(2026, 12, 26).and_hms_opt(12, 0, 0).unwrap();
        let read = |s: &str| phrase_at(&words_of(s), 0, !s.ends_with(' '), now);
        // the range starting in `y` or later
        let in_year = |s: &str, y: i32| match read(s) {
            Phrase::Full { whens: Some(v), used, .. } => {
                assert_eq!(used, words_of(s).len(), "{s}");
                assert!(v.windows(2).all(|w| w[0].1 <= w[1].0), "{s}");
                *v.iter().find(|r| r.0 >= at(y, 1, 1)).unwrap()
            }
            p => panic!("{s}: {p:?}"),
        };
        let march = |a, b| (at(2023, 3, a), at(2023, 3, b));
        for (s, r) in [
            ("first week of March", march(1, 8)),
            ("1st week march", march(1, 8)),
            ("second week in the march", march(8, 15)),
            ("2nd week of mar", march(8, 15)),
            ("THIRD week of march", march(15, 22)),
            ("3rd week of march", march(15, 22)),
            ("fourth week of march", march(22, 29)),
            ("4th week of march", march(22, 29)),
            ("last week of march", (at(2023, 3, 25), at(2023, 4, 1))),
            ("first 2 weeks of march", march(1, 15)),
            ("last two weeks of march", (at(2023, 3, 18), at(2023, 4, 1))),
            ("first half of the march", march(1, 16)),
            ("last half of march", (at(2023, 3, 16), at(2023, 4, 1))),
            ("first week of 2023 march", march(1, 8)),
        ] {
            assert_eq!(in_year(s, 2023), r, "{s}");
        }
        let months = |a, b| (at(2026, a, 1), at(2026, b, 1));
        let to_end = |m| (at(2026, m, 1), at(2027, 1, 1));
        for (s, r) in [
            ("first half of this year", months(1, 7)),
            ("1st half of yr", months(1, 7)),
            ("second half of the year", to_end(7)),
            ("2nd half year", to_end(7)),
            ("first month of the year", months(1, 2)),
            ("third month of this yr", months(3, 4)),
            ("last month of this year", to_end(12)),
            ("first 3 months of the year", months(1, 4)),
            ("last three months of this year", to_end(10)),
            ("last ninety months in this year", to_end(1)),
            ("first week of this month", (at(2026, 12, 1), at(2026, 12, 8))),
            ("first week of month", (at(2026, 12, 1), at(2026, 12, 8))),
            ("last week of last month", (at(2026, 11, 24), at(2026, 12, 1))),
            ("first half of past year", (at(2025, 1, 1), at(2025, 7, 1))),
        ] {
            assert_eq!(in_year(s, 2025), r, "{s}");
        }
        assert_eq!(in_year("last week of feb", 2023), (at(2023, 2, 22), at(2023, 3, 1)));
        assert_eq!(in_year("last week of february", 2024), (at(2024, 2, 23), at(2024, 3, 1)));
        let ago = |s: &str| match read(s) {
            Phrase::Full { span: Some(r), used, .. } => {
                assert_eq!(used, words_of(s).len(), "{s}");
                assert_eq!(r.1, at(2026, 12, 27), "{s}");
                r.0
            }
            p => panic!("{s}: {p:?}"),
        };
        let noon = at(2026, 12, 26) + 12 * 3600;
        for s in ["last hour", "past hour", "last 1 hr", "last one h"] {
            assert_eq!(ago(s), noon - 3600, "{s}");
        }
        for s in ["last 24 hours", "past 24h", "last 24hrs", "Last 1 day"] {
            assert_eq!(ago(s), noon - 86_400, "{s}");
        }
        assert_eq!(ago("last 7days"), noon - 7 * 86_400);
        assert_eq!(ago("past two weeks"), noon - 14 * 86_400);
        assert_eq!(ago("last 3 months"), at(2026, 9, 26) + 12 * 3600);
        assert_eq!(ago("last twenty yrs"), at(2006, 12, 26) + 12 * 3600);
        assert_eq!(ago("last 2 years"), at(2024, 12, 26) + 12 * 3600);

        let p = ppl();
        let q = |s: &str| parse(s, &p, &none(), &[], &[]);
        for s in ["first", "first w", "first week", "first week of", "first week of ma", "first week of 20", "first half of the", "last 5", "last 5 d", "last tw", "first week of "] {
            assert_eq!(read(s), Phrase::Partial, "{s}");
            assert!(!q(s).unknown && q(s).is_empty(), "{s}");
        }
        for s in ["first birthday", "first week of school", "last supper", "fir", "last day", "first day", "last 5 minutes", "last 5 dogs", "last week march"] {
            assert_eq!(read(s), Phrase::No, "{s}");
        }
        assert_eq!(q("first birthday").free, vec!["first", "birthday"]);
        assert!(q("last supper").unknown);
        for s in ["last month", "this week", "last week", "last year"] {
            assert_eq!(q(s).span, span_at(&words_of(s), 0).map(|x| x.0), "{s}");
            assert!(q(s).whens.is_empty(), "{s}");
        }
        assert_eq!(q("last week of").span, q("last week").span);
        let x = q("last week march");
        assert!(x.span.is_some() && x.months == vec![3] && x.whens.is_empty());
        let x = q("first week of march 2023");
        assert_eq!((x.whens.len(), x.years, x.months), (1, vec![2023], vec![]));
        assert_eq!(q("2023 first week of march").years, vec![2023]);
        let x = q("last half of 2023");
        assert_eq!((x.whens.len(), x.years), (1, vec![2023]));
        let x = q("John first week of march videos");
        assert!(x.people == vec![1] && x.videos && x.whens.len() == 1 && !x.unknown);
    }

    #[test]
    fn reads_the_added_terms() {
        let day = |y, m, d| chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap();
        let at = |y, m, d| day(y, m, d).and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp();
        // a Saturday
        let now = day(2026, 12, 26).and_hms_opt(12, 0, 0).unwrap();
        let p = ppl();
        let mut pl = none();
        pl.names.insert("lahore".into(), ("Lahore".into(), vec![1]));
        pl.centres.insert("lahore".into(), (0.7, 0.4));
        let f = vec!["Screenshots".to_string()];
        let q = |s: &str| parse_at(s, &p, &pl, &[], &f, now);
        let ok = |s: &str| {
            let x = q(s);
            assert!(!x.unknown && !x.is_empty(), "{s}: {x:?}");
            x
        };

        // 1: excluding
        for s in ["-john", "without John Smith", "not john", "no John", "except john", "excluding john"] {
            let x = ok(s);
            assert!(x.people.is_empty() && x.not.len() == 1 && x.not[0].people == vec![1], "{s}: {x:?}");
        }
        assert_eq!(ok("without john and screenshots or videos").not.len(), 3);
        assert_eq!(ok("-john/jane").not.len(), 1);
        assert_eq!(ok("without john, jane").people, vec![2]);
        assert_eq!(ok("-\"chai\"").not[0].phrases, vec!["chai"]);
        assert_eq!(ok("without \"chai").not[0].phrases, vec!["chai"]);
        let x = ok("without march 2023");
        assert_eq!((x.years.len(), &x.not[0].months, &x.not[0].years), (0, &vec![3], &vec![2023]));
        assert!(q("without zebra ").hard && q("-zebra ").hard);
        assert_eq!(q("no parking").free, vec!["no", "parking"]);
        for s in ["jane without zeb", "jane -", "jane without", "jane without ", "jane -jo"] {
            assert!(!q(s).unknown, "{s}: {:?}", q(s));
        }
        // 2: missing
        assert_eq!(ok("no location").missing, vec![vec![Missing::Place]]);
        assert_eq!(ok("without gps or date").missing, vec![vec![Missing::Place, Missing::Date]]);
        assert_eq!(ok("missing place and date").missing.len(), 2);
        for s in ["nobody", "no faces", "no people", "no one"] {
            assert_eq!(ok(s).missing, vec![vec![Missing::Faces]], "{s}");
        }
        // 3: days
        for s in ["on this day", "on this date", "this day", "this date"] {
            assert_eq!(ok(s).days, vec![(12, 26)], "{s}");
        }
        for s in ["25 december", "december 25", "25th of december", "25th december", "dec 25th"] {
            assert_eq!(ok(s).days, vec![(12, 25)], "{s}");
        }
        let x = ok("25 december 2023");
        assert_eq!((x.days, x.years), (vec![(12, 25)], vec![2023]));
        assert!(ok("march 2023").days.is_empty());
        assert_eq!(ok("march 2 people").counts, vec![(2, 2)]);
        // 4: counts
        for (s, c) in [("2 people", (2, 2)), ("two people", (2, 2)), ("1 person", (1, 1)), ("2+ people", (2, u32::MAX)), ("2-4 people", (2, 4)), ("2 to 4 people", (2, 4)), ("over 2 people", (3, u32::MAX)), ("more than 2 people", (3, u32::MAX)), ("under 3 people", (1, 2)), ("fewer than 3 people", (1, 2)), ("at least 3 people", (3, u32::MAX)), ("group photo", (3, u32::MAX)), ("group pics", (3, u32::MAX)), ("group shots", (3, u32::MAX)), ("groups", (3, u32::MAX))] {
            assert_eq!(ok(s).counts, vec![c], "{s}");
        }
        // 5: weekdays and seasons
        assert_eq!(ok("mondays").weekdays, 1);
        assert_eq!(ok("sunday weekend").weekdays, 0b110_0000);
        assert_eq!(ok("weekdays").weekdays, 0b001_1111);
        assert_eq!(ok("last monday").whens, vec![vec![(at(2026, 12, 21), at(2026, 12, 22))]]);
        assert_eq!(ok("this monday").whens, ok("last monday").whens);
        assert_eq!(ok("last saturday").whens, vec![vec![(at(2026, 12, 19), at(2026, 12, 20))]]);
        assert_eq!(ok("last weekend").whens, vec![vec![(at(2026, 12, 19), at(2026, 12, 21))]]);
        assert_eq!(ok("this weekend").whens, vec![vec![(at(2026, 12, 26), at(2026, 12, 28))]]);
        for s in ["winter 2023", "2023 winter"] {
            let x = ok(s);
            assert_eq!((x.seasons, x.years), (vec![(at(2023, 12, 1), at(2024, 3, 1))], vec![]), "{s}");
        }
        assert_eq!(ok("fall 2023").seasons, ok("autumn 2023").seasons);
        assert!(ok("summer").seasons.contains(&(at(2020, 6, 1), at(2020, 9, 1))));
        assert_eq!(ok("last summer").whens, vec![vec![(at(2026, 6, 1), at(2026, 9, 1))]]);
        assert_eq!(ok("this summer").whens, ok("last summer").whens);
        assert_eq!(ok("this winter").whens, vec![vec![(at(2026, 12, 1), at(2027, 3, 1))]]);
        // 6, 7, 8: shape, camera, file type
        for (s, x) in [("portrait", Shape::Portrait), ("vertical", Shape::Portrait), ("landscapes", Shape::Landscape), ("horizontal", Shape::Landscape), ("square", Shape::Square), ("panorama", Shape::Pano), ("panos", Shape::Pano)] {
            assert_eq!(ok(s).shapes, vec![x], "{s}");
        }
        assert!(ok("night").night && ok("at night").night);
        assert_eq!(ok("4k").res, vec![Res::Video(2000, 2400)]);
        assert_eq!(ok("1080p videos").res, vec![Res::Video(1000, 1200)]);
        for (s, mp) in [("20mp", 20.0), ("20 mp", 20.0), ("12-48mp", 12.0), ("12-48mp", 48.0)] {
            assert!(matches!(ok(s).res[..], [Res::Mp(a, b)] if a < mp && mp < b), "{s}");
        }
        assert!(matches!(ok("over 20mp").res[..], [Res::Mp(a, _)] if a > 20.0));
        assert!(matches!(ok("under 5 megapixels").res[..], [Res::Mp(_, b)] if b < 5.0));
        for s in ["ultrawide", "ultra wide", "ultra-wide"] {
            assert_eq!(ok(s).focal, vec![(1, 18)], "{s}");
        }
        for s in ["telephoto", "tele", "zoomed"] {
            assert_eq!(ok(s).focal, vec![(47, u32::MAX)], "{s}");
        }
        assert!(ok("selfie").selfie && ok("selfies").selfie);
        for (s, r) in [("iso 100", (100, 100)), ("iso over 1600", (1601, u32::MAX)), ("iso above 1600", (1601, u32::MAX)), ("iso under 1600", (0, 1599)), ("iso below 1600", (0, 1599)), ("iso 100-400", (100, 400)), ("iso 100 to 400", (100, 400)), ("high iso", (1600, u32::MAX))] {
            assert_eq!(ok(s).iso, Some(r), "{s}");
        }
        assert_eq!(ok("heic").exts, vec!["heic", "heif"]);
        assert_eq!(ok("jpgs").exts, vec!["jpg", "jpeg"]);
        assert_eq!(ok(".png").exts, vec!["png"]);
        assert!(ok("raw").exts.contains(&"dng"));
        // 9: near
        for (s, m) in [("near lahore", 10_000.0), ("around Lahore", 10_000.0), ("close to lahore", 10_000.0), ("within 5km of lahore", 5_000.0), ("within 5 km of lahore", 5_000.0)] {
            assert_eq!(ok(s).near, vec![("lahore".to_string(), m)], "{s}");
        }
        assert_eq!(ok("within 3 miles of lahore").near[0].1.round(), 4828.0);
        // 10: either
        for s in ["John or Jane", "John/Jane", "John / Jane"] {
            let x = ok(s);
            assert_eq!((x.people, x.any), (vec![1, 2], vec![vec![1, 2]]), "{s}");
        }
        assert_eq!(ok("john or jane and john doe").any, vec![vec![1, 2], vec![3]]);
        assert!(ok("videos or gifs").gifs);
        assert_eq!(q("cats or dogs").free, vec!["cats", "or", "dogs"]);
        assert_eq!(fragment("john/ja", &p, &none(), &[], &[]), Some((5, vec![Sugg::Person(2)])));
        assert_eq!(fragment("-ja", &p, &none(), &[], &[]), Some((1, vec![Sugg::Person(2)])));
        assert_eq!(fragment("without ja", &p, &none(), &[], &[]), Some((8, vec![Sugg::Person(2)])));
        // weak words go back to a description
        let x = q("night sky");
        assert!(!x.night && x.free == vec!["night", "sky"]);
        let x = q("landscape painting");
        assert!(x.shapes.is_empty() && x.free == vec!["landscape", "painting"]);
        // 11: Ramadan
        let inside = |s: &str, t: i64| q(s).whens.iter().all(|v| v.iter().any(|r| r.0 <= t && t < r.1));
        for s in ["ramadan", "ramzan", "ramadhan", "ramazan", "ramadaan", "ramzaan"] {
            assert!(inside(s, at(2024, 3, 25)) && inside(s, at(2025, 3, 15)), "{s}");
            assert!(!inside(s, at(2024, 4, 10)) && !inside(s, at(2025, 3, 31)), "{s}");
        }
        assert!(inside("last ramadan", at(2026, 3, 1)) && !inside("last ramadan", at(2025, 3, 15)));
        assert!(inside("this ramadan", at(2026, 3, 1)));
        assert!(inside("last eid", at(2026, 5, 27)) && !inside("last eid", at(2026, 3, 20)));
        assert!(inside("this eid", at(2026, 3, 20)) && inside("this eid", at(2026, 5, 27)));
        assert_eq!(ok("ramadan 2024").years, vec![2024]);
        // "last 2023" isn't a count being typed
        for s in ["last 2023", "last 2023 "] {
            assert_eq!(q(s).years, vec![2023], "{s}");
        }
        // half-typed: nothing blanks
        for s in ["near", "near lah", "within 5", "within 5 km of", "2 peo", "over 2 peo", "group pho", "without jo", "no locat", "ramad", "this mon", "last summ", "heic or", "john or", "john/", "jane panor", "at least 3", "iso", "iso over", "high is", "ultra w", "selfi", "20 m"] {
            assert!(!q(s).unknown, "{s}: {:?}", q(s));
        }
        // as before
        for (s, free) in [("zebra", vec!["zebra"]), ("dog beach 2021", vec!["dog", "beach"]), ("no parking", vec!["no", "parking"]), ("just me", vec![]), ("show me john", vec![])] {
            assert_eq!(q(s).free, free, "{s}");
        }
        let x = q("videos of John and Jane march 2023 from lahore");
        assert_eq!((x.people, x.months, x.years, x.places), (vec![1, 2], vec![3], vec![2023], vec!["lahore".to_string()]));
        assert!(q("only john").only && q("before march 2023").before == Some((2023, 3)));
        assert_eq!(q("under 5 minutes").dur_max, Some(300.0));
        assert_eq!(q("7 - 14s").dur_max, Some(14.5));
        assert_eq!(q("eid").eid, vec![true, false]);
        // names that clash win
        let p2 = vec![(9, "Summer".to_string())];
        let mut pl2 = none();
        pl2.names.insert("night".into(), ("Night".into(), vec![1]));
        let x = parse_at("summer night raw", &p2, &pl2, &[], &["Raw".to_string()], now);
        assert_eq!((x.people, x.places, x.folders), (vec![9], vec!["night".to_string()], vec!["Raw".to_string()]));
        assert!(x.seasons.is_empty() && !x.night && x.exts.is_empty());
    }

    #[test]
    fn finds_the_name_being_typed() {
        let p = ppl();
        assert_eq!(fragment("videos of john s", &p, &none(), &[], &[]), Some((10, vec![Sugg::Person(1)])));
        assert_eq!(fragment("Jane, Do", &p, &none(), &[], &[]), Some((6, vec![Sugg::Person(3)])));
        assert_eq!(fragment("Jane, ", &p, &none(), &[], &[]), None);
        let mut pl = none();
        pl.names.insert("new york".into(), ("New York".into(), vec![7]));
        let q = parse("John in New York", &p, &pl, &[], &[]);
        assert_eq!(q.places, vec!["new york".to_string()]);
        assert_eq!(fragment("Jane, new y", &p, &pl, &[], &[]), Some((6, vec![Sugg::Place("new york".into())])));
    }
}

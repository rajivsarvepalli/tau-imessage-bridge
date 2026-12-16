//! Scheduled outbound turns: the bridge starts a conversation, not just finishes one.
//!
//! "Text me at 7 what the build did" is the request a bridge like this gets most, and it is the one
//! it cannot answer today: every message it sends is a reply to something. A schedule is an entry in
//! `state.json` with a time on it, so it survives a restart, a sleep, and a crash — which is exactly
//! when a reminder matters most.
//!
//! Two kinds, and the difference is who does the thinking:
//!
//! - **text** — send these words at this time. A reminder. No model call, no cost, cannot wander.
//! - **prompt** — at that time, ask the harness this and send what it answers. "What did the build
//!   do overnight?" is only answerable when it is asked, so the question is stored and the answer is
//!   not.

use chrono::{Datelike, Local, NaiveDate, NaiveTime, TimeZone, Timelike};
use regex::Regex;
use serde::{Deserialize, Serialize};

/// How often a schedule repeats. `""` is once.
pub const REPEATS: [&str; 4] = ["", "hourly", "daily", "weekly"];

/// One scheduled send.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    /// Six hex characters, stable once made, so `bridge unschedule a1b2c3` is unambiguous.
    pub id: String,
    pub chat: String,
    pub handle: String,
    /// The contact's display name, for listing. Delivery re-resolves the allowlist from `chat`.
    pub contact: String,
    /// Unix seconds, local wall clock at creation time.
    pub at: f64,
    /// Words to send as they are.
    pub text: String,
    /// Instruction to ask the harness at the time. Empty unless this is an `--ask`.
    pub prompt: String,
    /// One of [`REPEATS`].
    pub repeats: String,
    pub created: f64,
    /// How many times it has fired, so a recurring job that has run 400 times is visible.
    pub fired: u32,
}

impl Entry {
    /// One entry, with the id derived from what it says and when it says it.
    ///
    /// A constructor rather than a struct literal because the two kinds — words, or a question for
    /// the harness — are mutually exclusive, and which field is filled is what decides that.
    pub fn new(
        chat: &str,
        handle: &str,
        contact: &str,
        at: f64,
        words: &str,
        ask: bool,
        repeats: &str,
    ) -> Entry {
        Entry {
            id: entry_id(chat, at, words, repeats, ask),
            chat: chat.to_string(),
            handle: handle.to_string(),
            contact: contact.to_string(),
            at,
            text: if ask {
                String::new()
            } else {
                words.to_string()
            },
            prompt: if ask {
                words.to_string()
            } else {
                String::new()
            },
            repeats: repeats.to_string(),
            created: crate::paths::now(),
            fired: 0,
        }
    }

    /// Whether this one asks the harness, rather than sending fixed words.
    pub fn is_ask(&self) -> bool {
        !self.prompt.trim().is_empty()
    }

    pub fn due(&self, at: f64) -> bool {
        self.at <= at
    }

    /// Move a recurring entry to its next occurrence. Once-only entries have no next.
    pub fn advance(&mut self, now: f64) -> bool {
        let Some(mut next) = next_occurrence(self.at, &self.repeats) else {
            return false;
        };
        // A laptop closed over three mornings fires once when it opens, not three times: skip ahead
        // to the first occurrence that has not happened yet.
        while next <= now {
            match next_occurrence(next, &self.repeats) {
                Some(later) => next = later,
                None => break,
            }
        }
        self.at = next;
        true
    }
}

/// `hourly` → 3 600 seconds, `daily` → 86 400, `weekly` → 604 800.
pub fn repeat_seconds(repeats: &str) -> Option<f64> {
    match repeats {
        "hourly" => Some(3_600.0),
        "daily" => Some(86_400.0),
        "weekly" => Some(7.0 * 86_400.0),
        _ => None,
    }
}

/// When a repeating entry next fires, or `None` if it does not repeat.
pub fn next_occurrence(at: f64, repeats: &str) -> Option<f64> {
    repeat_seconds(repeats).map(|step| at + step)
}

/// Normalise what a person typed for a repeat unit, or explain what is accepted.
pub fn normalize_repeats(text: &str) -> Result<String, String> {
    let folded = text.trim().to_lowercase();
    let folded = folded.trim_end_matches('s');
    let unit = match folded {
        "" | "once" | "never" => "",
        "hour" | "hourly" | "h" => "hourly",
        "day" | "daily" | "d" => "daily",
        "week" | "weekly" | "w" => "weekly",
        other => {
            return Err(format!(
                "--every {other} is not a repeat unit; use hourly, daily or weekly (or leave it \
                 out for once)"
            ));
        }
    };
    Ok(unit.to_string())
}

/// A short id from the thread, the time and the words, so two schedules for the same moment are
/// still different rows and the same schedule typed twice is recognisably the same.
/// The `repeats` and `ask` are part of the identity: "standup at 7" once and "standup at 7 every day"
/// are two different agreements that happen to share a first occurrence, and "standup at 7" *as a
/// question* is a third — one sends words, the other runs a model and sends what it found. Hashing only
/// the words made the second and third look like duplicates of the first and be silently dropped.
pub fn entry_id(chat: &str, at: f64, words: &str, repeats: &str, ask: bool) -> String {
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(chat.as_bytes());
    hasher.update(format!("{:.0}", at).as_bytes());
    hasher.update(words.as_bytes());
    hasher.update(repeats.as_bytes());
    hasher.update(if ask { [1u8] } else { [0u8] });
    hasher
        .finalize()
        .iter()
        .take(3)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// "in 3h12m", "in 45m", "due now", "overdue by 2h". For `bridge schedules` and `status`.
pub fn describe(at: f64, now: f64) -> String {
    let delta = at - now;
    let minutes = (delta.abs() / 60.0).round().max(0.0) as i64;
    let human = |minutes: i64| match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h{m:02}m"),
    };
    if delta.abs() < 5.0 {
        "due now".to_string()
    } else if delta.abs() < 90.0 {
        // Under two minutes is worth saying in seconds: "in 1m" for something 40 seconds away reads
        // as a rounding bug rather than as a rounding.
        format!(
            "{} {}s",
            if delta > 0.0 { "in" } else { "overdue by" },
            delta.abs().round() as i64
        )
    } else if delta > 0.0 {
        format!("in {}", human(minutes))
    } else {
        format!("overdue by {}", human(minutes))
    }
}

/// When a person says it, in the shapes they actually use, resolved against the local clock.
///
/// Deliberately narrow and strict, and it refuses rather than guessing: a reminder that silently
/// becomes the wrong hour is worse than a message saying what is accepted. Tokens are read in any
/// order, so "tomorrow 9am", "9am tomorrow" and "friday 07:30" all mean the obvious thing.
///
/// A clock time with no date rolls to tomorrow if it has already passed today, which is what "at
/// 18:30" means when it is 19:00. A date with no clock time is 09:00, because nobody means midnight.
pub fn parse_when(text: &str, now: f64) -> Result<f64, String> {
    let lowered = text
        .trim()
        .to_lowercase()
        .replace(" at ", " ")
        .replace('@', " ");
    let lowered = lowered.trim();
    let raw = lowered
        .strip_prefix("in ")
        .or_else(|| lowered.strip_prefix('+'))
        .unwrap_or(lowered)
        .trim();
    if raw.is_empty() {
        return Err(USAGE.to_string());
    }
    if raw == "now" {
        return Ok(now + 1.0);
    }
    if let Some(seconds) = relative_seconds(raw) {
        return Ok(now + seconds);
    }

    let today = Local
        .timestamp_opt(now as i64, 0)
        .single()
        .ok_or_else(|| USAGE.to_string())?;
    let mut date = today.date_naive();
    let mut date_given = false;
    let mut time: Option<(u32, u32)> = None;
    let mut leftover: Vec<String> = Vec::new();

    for word in raw.split_whitespace() {
        let word = word.trim_matches(|c: char| ".,!?".contains(c));
        match word {
            // Fill words. "next friday" and "friday" mean the same Friday to everybody who says
            // them, and the roll-forward covers the case where they meant the one after.
            "" | "on" | "at" | "the" | "this" | "next" | "coming" | "of" | "from" | "today" => {}
            "tomorrow" | "tmrw" | "tmr" => {
                date = tomorrow_of(date);
                date_given = true;
            }
            "morning" => set_time(&mut time, 8, 0),
            "noon" | "midday" => set_time(&mut time, 12, 0),
            "afternoon" => set_time(&mut time, 15, 0),
            "evening" => set_time(&mut time, 19, 0),
            "tonight" => {
                set_time(&mut time, 21, 0);
                if today.hour() >= 21 {
                    date = tomorrow_of(date);
                    date_given = true;
                }
            }
            "midnight" => {
                set_time(&mut time, 0, 0);
                date = tomorrow_of(date);
                date_given = true;
            }
            _ => {
                if let Some(day) = weekday_of(word) {
                    date = next_weekday(today.date_naive(), day);
                    date_given = true;
                    continue;
                }
                if let Some(explicit) = parse_date(word) {
                    date = explicit;
                    date_given = true;
                    continue;
                }
                if let Some((hour, minute)) = parse_clock(word) {
                    set_time(&mut time, hour, minute);
                    continue;
                }
                // "7:30" can be split across spaces by a careless typist: "7 30" is not supported,
                // but "7:30 am" is, and the meridiem arrives as its own token here.
                if matches!(word, "am" | "pm") {
                    if let Some((hour, minute)) = time {
                        let bumped = match word {
                            "pm" if (1..=11).contains(&hour) => hour + 12,
                            "am" if hour == 12 => 0,
                            _ => hour,
                        };
                        set_time(&mut time, bumped, minute);
                        continue;
                    }
                }
                leftover.push(word.to_string());
            }
        }
    }

    if !leftover.is_empty() {
        return Err(format!(
            "cannot read {:?} in the time. {USAGE}",
            leftover.join(" ")
        ));
    }
    let (hour, minute) = match time {
        Some(pair) => pair,
        None if date_given => (9, 0),
        None => return Err(format!("no time in {text:?}. {USAGE}")),
    };
    let naive = NaiveDate::from_ymd_opt(date.year(), date.month(), date.day())
        .and_then(|day| NaiveTime::from_hms_opt(hour, minute, 0).map(|clock| day.and_time(clock)))
        .ok_or_else(|| format!("{text:?} is not a real date or time. {USAGE}"))?;
    let mut at = Local
        .from_local_datetime(&naive)
        .earliest()
        .ok_or_else(|| format!("{text:?} does not exist in this timezone (a DST change). {USAGE}"))?
        .timestamp() as f64;
    // A bare clock time that has already gone by today means tomorrow; an explicit date in the past
    // stays past, because "2020-01-01 08:00" firing the instant it is typed is not what anybody means.
    if at <= now {
        if has_explicit_date(raw) {
            // "2020-01-01 08:00" firing the instant it is typed is not what anybody means.
            return Err(format!("{text:?} is in the past. {USAGE}"));
        }
        // A spoken clock time or a relative word that has already gone by means the next one.
        at += 86_400.0;
    }
    Ok(at)
}

fn set_time(slot: &mut Option<(u32, u32)>, hour: u32, minute: u32) {
    // The first clock stated wins, so "tomorrow 9am" is 9 and not the 9 from a stray word.
    if slot.is_none() {
        *slot = Some((hour, minute));
    }
}

fn tomorrow_of(date: NaiveDate) -> NaiveDate {
    date.succ_opt().unwrap_or(date)
}

fn has_explicit_date(text: &str) -> bool {
    parse_date(text).is_some()
        || Regex::new(r"\d{4}-\d{2}-\d{2}")
            .expect("static")
            .is_match(text)
}

/// "mon", "tue", … and the full names, as chrono counts them (Monday = 0).
fn weekday_of(word: &str) -> Option<chrono::Weekday> {
    use chrono::Weekday;
    let folded = word.trim().to_lowercase();
    let names: [(Weekday, [&str; 3]); 7] = [
        (Weekday::Mon, ["mon", "monday", "mons"]),
        (Weekday::Tue, ["tue", "tues", "tuesday"]),
        (Weekday::Wed, ["wed", "weds", "wednesday"]),
        (Weekday::Thu, ["thu", "thur", "thursday"]),
        (Weekday::Fri, ["fri", "friday", "fris"]),
        (Weekday::Sat, ["sat", "saturday", "sats"]),
        (Weekday::Sun, ["sun", "sunday", "suns"]),
    ];
    names
        .iter()
        .find(|(_, forms)| forms.contains(&folded.as_str()))
        .map(|(day, _)| *day)
}

/// The next time `day` comes around, today included (the caller's roll-forward handles a time that
/// has already passed).
fn next_weekday(from: NaiveDate, day: chrono::Weekday) -> NaiveDate {
    let current = from.weekday().num_days_from_monday();
    let wanted = day.num_days_from_monday();
    let ahead = (wanted + 7 - current) % 7;
    from.checked_add_signed(chrono::Duration::days(ahead as i64))
        .unwrap_or(from)
}

const USAGE: &str = "when must be a clock time (18:30, 7pm, \"7:30 am\"), a date (2026-01-04 \
                     07:30), a word (now, morning, noon, evening, tonight, tomorrow, tomorrow 9am) \
                     or a count from now (20m, 3h, 2d, \"in 45 minutes\")";

/// "45m", "2h", "3d", "90s", "45 minutes", "2 hours".
fn relative_seconds(text: &str) -> Option<f64> {
    static RELATIVE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RELATIVE.get_or_init(|| {
        Regex::new(r"^(\d{1,4})\s*(s|sec|secs|second|seconds|m|min|mins|minute|minutes|h|hr|hrs|hour|hours|d|day|days|w|week|weeks)$")
            .expect("static")
    });
    let cap = re.captures(text.trim())?;
    let count: f64 = cap.get(1)?.as_str().parse().ok()?;
    let unit = cap.get(2)?.as_str();
    let seconds = if unit.starts_with('s') {
        1.0
    } else if unit.starts_with('m') {
        60.0
    } else if unit.starts_with('h') {
        3_600.0
    } else if unit.starts_with('w') {
        7.0 * 3_600.0 * 24.0
    } else {
        86_400.0
    };
    Some(count * seconds)
}

/// "18:30", "7", "7pm", "7:30 am", "1830" → (hour, minute).
fn parse_clock(text: &str) -> Option<(u32, u32)> {
    let folded = text.trim().to_lowercase().replace(' ', "");
    let (meridiem, digits) = if let Some(tail) = folded.strip_suffix("pm") {
        ("pm", tail)
    } else if let Some(tail) = folded.strip_suffix("am") {
        ("am", tail)
    } else {
        ("", folded.as_str())
    };
    let (hour, minute) = if let Some((h, m)) = digits.split_once(':') {
        (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?)
    } else if digits.len() == 4 && digits.chars().all(|c| c.is_ascii_digit()) {
        // 1830 means 18:30, never 18:30 minutes past nothing.
        (digits[..2].parse().ok()?, digits[2..].parse().ok()?)
    } else {
        (digits.parse::<u32>().ok()?, 0)
    };
    let hour = match meridiem {
        "am" if hour == 12 => 0,
        "am" => hour,
        "pm" if (1..=12).contains(&hour) => hour + 12,
        "pm" => return None,
        _ if hour > 24 => return None,
        other => {
            let _ = other;
            hour
        }
    };
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

fn parse_date(text: &str) -> Option<NaiveDate> {
    let trimmed = text.trim();
    NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        .ok()
        .or_else(|| NaiveDate::parse_from_str(trimmed, "%Y/%m/%d").ok())
}

/// `NaiveDateTime` in the local zone, as epoch seconds. Used by tests that pin a wall clock.
pub fn local_epoch(naive: chrono::NaiveDateTime) -> Option<f64> {
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|when| when.timestamp() as f64)
}

/// The wall clock a schedule fires at, printed so it can be read at a glance.
pub fn clock(at: f64) -> String {
    Local
        .timestamp_opt(at as i64, 0)
        .single()
        .map(|when| when.format("%a %d %b %H:%M").to_string())
        .unwrap_or_else(|| "?".to_string())
}

/// A time far enough ahead to be worth scheduling: 60 seconds out. Anything sooner is a `send`.
pub const MIN_SECONDS_AHEAD: f64 = 60.0;

//! Scheduled outbound turns: the time parser, the repeat arithmetic, and the queue's own rules.
//!
//! The clock is pinned rather than slept through, so these are assertions about wall-clock
//! arithmetic and not about how fast the machine is.

mod support;

use chrono::{NaiveDate, NaiveTime};
use imessage_bridge::schedule::{self, Entry};

/// Wed 16 Dec 2026, 19:30 local. A Wednesday so "friday" is two days away and easy to check.
fn at(hour: u32, minute: u32) -> f64 {
    let naive = NaiveDate::from_ymd_opt(2026, 12, 16)
        .expect("a date")
        .and_time(NaiveTime::from_hms_opt(hour, minute, 0).expect("a time"));
    schedule::local_epoch(naive).expect("local")
}

fn now() -> f64 {
    at(19, 30)
}

fn parsed(text: &str) -> String {
    let at = schedule::parse_when(text, now()).unwrap_or_else(|exc| panic!("{text:?}: {exc}"));
    schedule::clock(at)
}

#[test]
fn counts_from_now_are_read_in_every_shape_a_person_types() {
    let now = now();
    for (text, seconds) in [
        ("20m", 1_200.0),
        ("+20m", 1_200.0),
        ("in 20 minutes", 1_200.0),
        ("2h", 7_200.0),
        ("in 2 hours", 7_200.0),
        ("3d", 259_200.0),
        ("1w", 604_800.0),
        ("90s", 90.0),
    ] {
        let at = schedule::parse_when(text, now).expect(text);
        assert!(
            (at - (now + seconds)).abs() < 2.0,
            "{text} -> {} seconds out",
            at - now
        );
    }
}

#[test]
fn a_clock_time_that_has_gone_by_today_means_tomorrow() {
    // 19:30 now. "18:30" is tomorrow's, and "21:00" is still tonight's.
    assert_eq!(parsed("18:30"), "Thu 17 Dec 18:30");
    assert_eq!(parsed("21:00"), "Wed 16 Dec 21:00");
    assert_eq!(parsed("7pm"), "Thu 17 Dec 19:00");
    assert_eq!(parsed("7:30 am"), "Thu 17 Dec 07:30");
    assert_eq!(parsed("8am"), "Thu 17 Dec 08:00");
    assert_eq!(parsed("0730"), "Thu 17 Dec 07:30");
    // 19:30 is *this minute*, which is not in the future; the parser keeps it and the CLI warns.
    assert_eq!(parsed("1931"), "Wed 16 Dec 19:31");
}

#[test]
fn the_words_people_use_are_read_as_people_use_them() {
    assert_eq!(parsed("now"), "Wed 16 Dec 19:30");
    assert_eq!(parsed("morning"), "Thu 17 Dec 08:00");
    assert_eq!(parsed("noon"), "Thu 17 Dec 12:00");
    assert_eq!(parsed("evening"), "Thu 17 Dec 19:00");
    assert_eq!(parsed("tonight"), "Wed 16 Dec 21:00");
    assert_eq!(parsed("midnight"), "Thu 17 Dec 00:00");
    assert_eq!(
        parsed("tomorrow"),
        "Thu 17 Dec 09:00",
        "no time means 9, not midnight"
    );
    assert_eq!(parsed("tomorrow 9am"), "Thu 17 Dec 09:00");
    assert_eq!(parsed("at 18:30 tomorrow"), "Thu 17 Dec 18:30");
    assert_eq!(
        parsed("9am tomorrow"),
        "Thu 17 Dec 09:00",
        "token order does not matter"
    );
    assert_eq!(parsed("friday"), "Fri 18 Dec 09:00");
    assert_eq!(parsed("fri 7am"), "Fri 18 Dec 07:00");
    assert_eq!(parsed("next monday 09:00"), "Mon 21 Dec 09:00");
    assert_eq!(parsed("2027-01-04"), "Mon 04 Jan 09:00");
    assert_eq!(parsed("2027-01-04 18:30"), "Mon 04 Jan 18:30");
}

#[test]
fn a_time_that_cannot_be_read_is_refused_with_the_shapes_that_work() {
    for text in [
        "",
        "soon",
        "25:00",
        "7:75",
        "10 past five",
        "yesterday",
        "in",
        "13pm",
    ] {
        let error = schedule::parse_when(text, now()).expect_err(&format!("{text:?} read"));
        assert!(
            error.contains("must be a clock time") || error.contains("cannot read"),
            "{text:?}: {error}"
        );
    }
}

#[test]
fn an_explicit_date_in_the_past_is_an_error_not_an_immediate_send() {
    let error = schedule::parse_when("2020-01-01 08:00", now()).expect_err("in the past");
    assert!(error.contains("in the past"), "{error}");
}

#[test]
fn a_pinned_clock_helper_reads_the_same_wall_clock() {
    // Every test above depends on this being the Wednesday it says it is.
    assert_eq!(schedule::clock(at(7, 5)), "Wed 16 Dec 07:05");
    assert_eq!(schedule::clock(at(19, 30)), "Wed 16 Dec 19:30");
}

#[test]
fn describe_says_how_far_away_in_the_units_a_person_uses() {
    let now = now();
    assert_eq!(schedule::describe(now + 1.0, now), "due now");
    assert_eq!(schedule::describe(now + 40.0, now), "in 40s");
    assert_eq!(schedule::describe(now - 40.0, now), "overdue by 40s");
    assert_eq!(schedule::describe(now + 1_200.0, now), "in 20m");
    assert_eq!(schedule::describe(now + 7_200.0, now), "in 2h");
    assert_eq!(schedule::describe(now + 11_700.0, now), "in 3h15m");
    assert_eq!(schedule::describe(now - 86_400.0, now), "overdue by 24h");
}

#[test]
fn repeat_units_are_forgiving_and_the_rest_are_refused() {
    for (typed, unit) in [
        ("", ""),
        ("daily", "daily"),
        ("days", "daily"),
        ("day", "daily"),
        ("weekly", "weekly"),
        ("hours", "hourly"),
        ("hourly", "hourly"),
    ] {
        assert_eq!(
            schedule::normalize_repeats(typed).expect(typed),
            unit.to_string(),
            "{typed}"
        );
    }
    for bad in ["fortnightly", "moon", "yearly"] {
        let error = schedule::normalize_repeats(bad).expect_err(bad);
        assert!(error.contains("not a repeat unit"), "{bad}: {error}");
    }
    assert_eq!(schedule::repeat_seconds("daily"), Some(86_400.0));
    assert_eq!(schedule::repeat_seconds("weekly"), Some(604_800.0));
    assert_eq!(schedule::repeat_seconds(""), None);
}

fn entry(at: f64, repeats: &str) -> Entry {
    Entry {
        id: "abc123".into(),
        chat: "iMessage;-;+15551234567".into(),
        handle: "+15551234567".into(),
        contact: "Friend".into(),
        at,
        text: "standup".into(),
        repeats: repeats.into(),
        created: at - 600.0,
        ..Default::default()
    }
}

#[test]
fn a_recurring_entry_rearms_and_skips_the_times_it_missed() {
    let now = now();
    // A laptop shut on Monday and opened Thursday fires once, not three times.
    let mut missed = entry(now - 3.0 * 86_400.0, "daily");
    assert!(missed.advance(now), "daily repeats");
    assert!(
        missed.at > now && missed.at - now <= 86_400.0,
        "rearmed to {}",
        schedule::clock(missed.at)
    );

    let mut once = entry(now - 60.0, "");
    assert!(!once.advance(now), "a one-off has no next time");

    let mut hourly = entry(now + 60.0, "hourly");
    assert!(hourly.advance(now));
    assert_eq!(hourly.at, now + 60.0 + 3_600.0);
}

#[test]
fn due_means_the_time_has_arrived() {
    let now = now();
    assert!(entry(now - 0.1, "").due(now));
    assert!(entry(now, "").due(now));
    assert!(!entry(now + 1.0, "").due(now));
}

#[test]
fn ids_are_short_stable_and_distinct() {
    let a = schedule::entry_id("iMessage;-;+1", 1_800_000_000.0, "standup", "", false);
    let same = schedule::entry_id("iMessage;-;+1", 1_800_000_000.0, "standup", "", false);
    let later = schedule::entry_id("iMessage;-;+1", 1_800_000_001.0, "standup", "", false);
    let other = schedule::entry_id("iMessage;-;+1", 1_800_000_000.0, "lunch", "", false);
    assert_eq!(a, same, "the same schedule typed twice is the same id");
    assert_eq!(a.len(), 6, "{a}");
    assert_ne!(a, later);
    assert_ne!(a, other);
}

#[test]
fn a_recurring_reminder_is_not_the_same_id_as_a_one_off() {
    // "standup at 7" once and "standup at 7 every day" share a first occurrence and every other byte.
    // Hashing the repeat in is what stops the second `bridge schedule` call calling the recurring
    // entry a duplicate and quietly dropping the agreement.
    let once = schedule::entry_id("iMessage;-;+1", 1_800_000_000.0, "standup", "", false);
    let daily = schedule::entry_id("iMessage;-;+1", 1_800_000_000.0, "standup", "daily", false);
    let weekly = schedule::entry_id("iMessage;-;+1", 1_800_000_000.0, "standup", "weekly", false);
    let ask = schedule::entry_id("iMessage;-;+1", 1_800_000_000.0, "standup", "", true);
    assert_ne!(
        once, ask,
        "sending words and asking a question are different agreements"
    );
    assert_ne!(once, daily);
    assert_ne!(daily, weekly);
    // And through the constructor, which is what the CLI and the daemon both use.
    let a = imessage_bridge::schedule::Entry::new("c", "+1", "Me", 1.0, "standup", false, "daily");
    let b = imessage_bridge::schedule::Entry::new("c", "+1", "Me", 1.0, "standup", false, "");
    assert_ne!(a.id, b.id, "Entry::new dropped the repeat from the id");
}

#[test]
fn an_ask_is_told_from_a_text_by_which_field_is_filled() {
    let text = entry(now(), "");
    assert!(!text.is_ask());
    let mut ask = entry(now(), "");
    ask.text = String::new();
    ask.prompt = "what did the build do?".into();
    assert!(ask.is_ask());
}

#[test]
fn schedules_survive_a_state_restart_and_an_old_state_file() {
    let dir = support::TempDir::new("schedule-state");
    let path = dir.join("state.json");
    let path = path.to_string_lossy().to_string();
    let mut state = imessage_bridge::state::State::open(&path, false);
    state.data.schedules.push(entry(now(), "daily"));
    state.save().expect("save");

    let reopened = imessage_bridge::state::State::open(&path, false);
    assert_eq!(reopened.data.schedules.len(), 1);
    assert_eq!(reopened.data.schedules[0].repeats, "daily");
    assert_eq!(reopened.data.schedules[0].text, "standup");

    // A state.json written before schedules existed has no such key at all.
    let older = support::TempDir::new("schedule-old");
    let old_path = older.join("state.json");
    std::fs::write(&old_path, r#"{"global_watermark": 42, "threads": {}}"#)
        .expect("write an old state file");
    let loaded = imessage_bridge::state::State::open(&old_path.to_string_lossy(), false);
    assert!(
        loaded.data.schedules.is_empty(),
        "a missing key is an empty queue"
    );
    assert_eq!(loaded.global_watermark(), 42, "and the rest still reads");
    assert!(!loaded.corrupt.contains("schedules"), "{}", loaded.corrupt);
}

#[test]
fn the_local_time_zone_is_what_a_reminder_means() {
    // 07:05 local on a fixed date, whatever zone this machine is in, both ways round.
    let morning = at(7, 5);
    let stamp = schedule::clock(morning);
    assert!(stamp.ends_with("07:05"), "{stamp}");
    assert!(
        (morning - morning.round()).abs() < 1.0,
        "epoch seconds should be whole: {morning}"
    );
}

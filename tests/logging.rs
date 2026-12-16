//! The log's own housekeeping: what gets written, when the file is rolled, and what gets deleted.
//!
//! These run against real files in a temp directory rather than against the global threshold, which
//! is set once by the CLI at startup — a test that changed it would race every other test in the
//! binary and pass locally forever.

mod support;

use chrono::{Duration, Local};
use std::path::Path;
use support::{TempDir, fixture};

use imessage_bridge::logging::{self, Level};

fn write_active(dir: &Path, bytes: usize) {
    std::fs::write(
        dir.join(logging::ACTIVE_LOG),
        "x".repeat(bytes).into_bytes(),
    )
    .expect("write the active log");
}

/// A rolled copy stamped `days_ago` days before now, in the only format `sweep` recognises.
fn rolled(dir: &TempDir, days_ago: f64) -> String {
    let when =
        Local::now() - Duration::try_seconds((days_ago * 86_400.0) as i64).expect("in range");
    let name = format!("bridge-{}.jsonl", when.format("%Y-%m-%dT%H-%M-%S"));
    std::fs::write(dir.join(&name), "one line\n").expect("write a rolled log");
    name
}

// -- the level -------------------------------------------------------------

#[test]
fn the_level_orders_itself_and_an_unknown_one_is_info() {
    assert_eq!(Level::parse("error"), Level::Error);
    assert_eq!(Level::parse("  WARNING "), Level::Warn);
    assert_eq!(Level::parse("debug"), Level::Debug);
    // A typo must not silence the log or stop the daemon; doctor prints the level in force.
    assert_eq!(Level::parse("chatty"), Level::Info);
    assert_eq!(Level::Info.as_str(), "info");
}

#[test]
fn the_threshold_keeps_what_is_at_least_as_serious_as_itself() {
    use Level::{Debug, Error, Info, Warn};
    assert!(logging::emits(Info, Info));
    assert!(logging::emits(Info, Error));
    assert!(logging::emits(Info, Warn));
    assert!(!logging::emits(Info, Debug), "info does not write debug");
    assert!(logging::emits(Debug, Debug));
    assert!(!logging::emits(Error, Warn), "error writes only errors");
}

// -- rolling ---------------------------------------------------------------

#[test]
fn a_log_over_the_cap_is_rolled_aside() {
    let dir = TempDir::new("roll");
    write_active(&dir.path, 4_000);
    let rolled = logging::roll_if_over(&dir.path_str(), 1_000, imessage_bridge::paths::now());
    let name = rolled.expect("the file was over the cap");
    assert!(name.starts_with("bridge-"), "{name}");
    assert!(name.ends_with(".jsonl"), "{name}");
    assert!(dir.join(&name).is_file(), "the copy is not there");
    assert!(
        !dir.join(logging::ACTIVE_LOG).exists(),
        "the active file was left behind, so the next write appended to a rolled copy"
    );
}

#[test]
fn under_the_cap_nothing_moves_and_zero_means_never() {
    let dir = TempDir::new("roll-under");
    write_active(&dir.path, 500);
    assert_eq!(
        logging::roll_if_over(&dir.path_str(), 1_000, imessage_bridge::paths::now()),
        None
    );
    write_active(&dir.path, 9_000_000);
    assert_eq!(
        logging::roll_if_over(&dir.path_str(), 0, 0.0),
        None,
        "0 is off"
    );
    assert!(dir.join(logging::ACTIVE_LOG).is_file());
}

#[test]
fn two_rolls_in_one_second_keep_both() {
    // A crash loop can roll twice in the same second. Overwriting the first copy would throw away
    // exactly the log that explains the crash.
    let dir = TempDir::new("roll-twice");
    let at = imessage_bridge::paths::now();
    write_active(&dir.path, 4_000);
    let first = logging::roll_if_over(&dir.path_str(), 1_000, at).expect("first");
    write_active(&dir.path, 4_000);
    let second = logging::roll_if_over(&dir.path_str(), 1_000, at).expect("second");
    assert_ne!(first, second, "{first} == {second}");
    assert!(dir.join(&first).is_file() && dir.join(&second).is_file());
    assert_eq!(logging::files(&dir.path_str()).len(), 2);
}

#[test]
fn a_missing_directory_is_not_an_error() {
    let dir = TempDir::new("no-logs");
    let missing = dir.join("never-created");
    assert!(logging::files(&missing.to_string_lossy()).is_empty());
    assert_eq!(logging::disk_used(&missing.to_string_lossy()), 0);
    assert_eq!(
        logging::sweep(&missing.to_string_lossy(), 1, 3),
        Vec::<String>::new()
    );
    assert!(!logging::maintain(&missing.to_string_lossy(), 1_000, 1, 3, 0.0).did_something());
}

// -- deleting --------------------------------------------------------------

#[test]
fn old_rolled_logs_go_and_young_ones_stay() {
    let dir = TempDir::new("sweep-age");
    let old = rolled(&dir, 9.0);
    let fresh = rolled(&dir, 0.5);
    write_active(&dir.path, 10);
    let removed = logging::sweep(&dir.path_str(), 7, 99);
    assert_eq!(removed, vec![old.clone()], "{removed:?}");
    assert!(
        !dir.join(&old).exists(),
        "a 9-day-old copy survived a 7-day cap"
    );
    assert!(dir.join(&fresh).is_file(), "yesterday's log was deleted");
    assert!(
        dir.join(logging::ACTIVE_LOG).is_file(),
        "the active log is never deleted by age"
    );
}

#[test]
fn the_file_cap_bites_even_when_nothing_is_old() {
    // The age limit alone is not a bound: a busy week rolls five 2 MB files in one afternoon.
    let dir = TempDir::new("sweep-count");
    let mut names = Vec::new();
    for hours_ago in [0.1, 0.2, 0.3, 0.4, 0.5] {
        names.push(rolled(&dir, hours_ago / 24.0));
    }
    let removed = logging::sweep(&dir.path_str(), 0, 2);
    assert_eq!(removed.len(), 3, "{removed:?}");
    assert_eq!(logging::files(&dir.path_str()).len(), 2);
}

#[test]
fn sweep_only_touches_files_this_module_created() {
    let dir = TempDir::new("sweep-foreign");
    rolled(&dir, 30.0);
    for foreign in ["notes.txt", "bridge-copy.jsonl", "bridge.jsonl.gz"] {
        std::fs::write(dir.join(foreign), "somebody else's file\n").expect("write");
    }
    write_active(&dir.path, 10);
    let removed = logging::sweep(&dir.path_str(), 7, 2);
    assert_eq!(removed.len(), 1, "deleted {removed:?}");
    for foreign in [
        "notes.txt",
        "bridge-copy.jsonl",
        "bridge.jsonl.gz",
        logging::ACTIVE_LOG,
    ] {
        assert!(dir.join(foreign).exists(), "{foreign} was deleted");
    }
}

#[test]
fn maintain_rolls_then_prunes_and_says_so() {
    let dir = TempDir::new("maintain");
    rolled(&dir, 40.0);
    write_active(&dir.path, 5_000);
    let report = logging::maintain(&dir.path_str(), 1_000, 7, 2, imessage_bridge::paths::now());
    assert!(report.rolled.is_some(), "{report:?}");
    assert_eq!(report.deleted.len(), 1, "{report:?}");
    assert!(report.did_something());
    let quiet = logging::maintain(&dir.path_str(), 1_000, 7, 2, imessage_bridge::paths::now());
    assert!(
        !quiet.did_something(),
        "a second pass changed the world again: {quiet:?}"
    );
}

// -- reading back ----------------------------------------------------------

#[test]
fn recent_reaches_back_through_a_roll_and_comes_back_oldest_first() {
    let dir = TempDir::new("recent");
    std::fs::write(dir.join(&rolled(&dir, 0.5)), "old-1\nold-2\nold-3\nold-4\n")
        .expect("write the rolled log");
    std::fs::write(dir.join(logging::ACTIVE_LOG), "new-1\nnew-2\n").expect("write the active log");

    let lines = logging::recent(&dir.path_str(), 5, "");
    assert_eq!(
        lines,
        vec!["old-2", "old-3", "old-4", "new-1", "new-2"],
        "the last five lines, oldest first, across a roll"
    );
    assert_eq!(logging::recent(&dir.path_str(), 2, ""), ["new-1", "new-2"]);
    // A grep that the current file cannot satisfy keeps going backwards.
    assert_eq!(logging::recent(&dir.path_str(), 25, "old-4"), ["old-4"]);
    assert_eq!(
        logging::recent(&dir.path_str(), 25, "nothing-here"),
        Vec::<String>::new()
    );
}

#[test]
fn disk_used_counts_the_log_files() {
    let dir = TempDir::new("used");
    write_active(&dir.path, 700);
    rolled(&dir, 1.0);
    assert!(logging::disk_used(&dir.path_str()) >= 700);
}

// -- where the log lives ---------------------------------------------------

#[test]
fn logs_default_to_scratch_and_state_stays_in_application_support() {
    // The two used to be derived from one another. Moving the logs to a cheaper place without
    // decoupling them would have moved the watermarks too, and a reclaimed watermark means the
    // bridge re-answers last month's messages.
    let dir = TempDir::new("defaults");
    let path = dir.join("config.json");
    std::fs::write(
        &path,
        serde_json::to_string(&serde_json::json!({
            "identifier": "com.example.defaults",
            "chat_database": dir.join("chat.db").to_string_lossy(),
            "contacts": [{"name": "Me", "handles": ["+15550000001"], "tier": "operator"}],
        }))
        .unwrap(),
    )
    .expect("write the config");
    let config = imessage_bridge::Config::load(Some(&path.to_string_lossy())).expect("loads");
    assert!(
        !config.log_dir.contains("Application Support"),
        "logs are still in the permanent place: {}",
        config.log_dir
    );
    assert!(
        config.state_dir.contains("Application Support"),
        "state moved with the logs: {}",
        config.state_dir
    );
}

#[test]
fn the_fixture_config_still_points_both_at_the_temp_directory() {
    let f = fixture(serde_json::json!({}));
    assert!(
        f.config.log_dir.starts_with(&f.dir.path_str()),
        "{}",
        f.config.log_dir
    );
    assert!(
        f.config.state_dir.starts_with(&f.dir.path_str()),
        "{}",
        f.config.state_dir
    );
}

#[test]
fn the_log_caps_have_small_defaults() {
    let dir = TempDir::new("caps");
    let path = dir.join("config.json");
    std::fs::write(
        &path,
        serde_json::to_string(&serde_json::json!({
            "identifier": "com.example.defaults",
            "contacts": [{"name": "Me", "handles": ["+15550000001"], "tier": "operator"}],
        }))
        .unwrap(),
    )
    .expect("write the config");
    let config = imessage_bridge::Config::load(Some(&path.to_string_lossy())).expect("loads");
    assert_eq!(config.log_level, "info");
    assert_eq!(config.log_max_bytes, 2 * 1024 * 1024, "2 MB per file");
    assert_eq!(config.log_keep_days, 7);
    assert_eq!(
        config.log_keep_files, 2,
        "so a couple of megabytes, not gigabytes"
    );
}

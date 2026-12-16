//! CLI smoke tests, run against the real binary. Nothing here sends or receives anything: the
//! config the tests build points the harness, the AppleScript directory and the helper at paths
//! that do not exist, and the child inherits the test guard.

mod support;

use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use support::{FRIEND, FRIEND_CHAT, FakeDatabase, Fixture, TempDir, fixture, fixture_with_db};

struct Output {
    code: i32,
    stdout: String,
    stderr: String,
}

fn bridge(config: &str, args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_bridge"))
        .args(["-c", config])
        .args(args)
        .env("IBRIDGE_TEST_GUARD", "1")
        .env("IBRIDGE_LOG_STDERR", "0")
        .output()
        .expect("the bridge binary was built by the test run");
    Output {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn where_prints_the_paths_a_bug_report_needs() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["where"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    for needle in ["state file:", "chat.db:", "identifier:", "reaction helper:"] {
        assert!(
            out.stdout.contains(needle),
            "{needle} missing from\n{}",
            out.stdout
        );
    }
}

#[test]
fn version_comes_from_the_crate() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["--version"]);
    assert_eq!(out.code, 0);
    assert!(
        out.stdout.contains(imessage_bridge::version()),
        "{}",
        out.stdout
    );
}

#[test]
fn status_is_machine_readable() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["status", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let payload: Value = serde_json::from_str(&out.stdout).expect("status --json is JSON");
    assert_eq!(payload["contacts"][0]["tier"], json!("operator"));
    assert!(payload.get("watermark").is_some());
    assert_eq!(payload["paused"], json!(false));
}

#[test]
fn status_says_what_is_waiting_to_send() {
    let f = fixture(json!({}));
    let mut state = imessage_bridge::state::State::open(
        &Path::new(&f.config.state_dir)
            .join("state.json")
            .to_string_lossy(),
        false,
    );
    state.queue_retry(FRIEND_CHAT, "queued while Messages was closed", "", "");
    state.save().expect("save");
    let out = bridge(&f.path, &["status"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("waiting to send: 1"), "{}", out.stdout);
}

#[test]
fn doctor_reports_and_exits_nonzero_when_something_is_broken() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["doctor"]);
    assert_eq!(
        out.code, 1,
        "a temp config has no chat.db, so this must fail\n{}",
        out.stdout
    );
    assert!(out.stdout.contains("FAIL"), "{}", out.stdout);
    assert!(
        out.stdout.contains("fix:"),
        "a failing check has to name the setting to change:\n{}",
        out.stdout
    );
}

#[test]
fn permissions_lists_the_three() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["doctor", "--permissions"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    for needle in ["Full Disk Access", "Automation", "Accessibility"] {
        assert!(out.stdout.contains(needle), "{needle} missing");
    }
    assert!(
        out.stdout.contains("com.example.bridge-test"),
        "the recipe names the identifier from config, not a hard-coded one"
    );
}

#[test]
fn logs_says_so_when_there_are_none() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["logs"]);
    assert_eq!(out.code, 0);
    assert!(out.stdout.contains("no log yet"), "{}", out.stdout);
}

#[test]
fn pause_and_resume_round_trip() {
    let f = fixture(json!({}));
    let pause_file = Path::new(&f.config.state_dir).join("PAUSE");
    assert_eq!(bridge(&f.path, &["pause"]).code, 0);
    assert!(pause_file.exists(), "pause must write the switch");
    assert!(
        bridge(&f.path, &["status"])
            .stdout
            .contains("paused:       yes")
    );
    assert_eq!(bridge(&f.path, &["resume"]).code, 0);
    assert!(!pause_file.exists(), "resume must remove it");
}

#[test]
fn pausing_one_thread_leaves_the_global_switch_alone() {
    let f = fixture(json!({}));
    let out = bridge(
        &f.path,
        &["pause", "--chat", FRIEND_CHAT, "--seconds", "60"],
    );
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        !Path::new(&f.config.state_dir).join("PAUSE").exists(),
        "one thread's pause must not disarm the daemon"
    );
    let status: Value =
        serde_json::from_str(&bridge(&f.path, &["status", "--json"]).stdout).expect("status json");
    let paused_until = status["threads"][FRIEND_CHAT]["paused_until"].as_f64();
    assert!(
        paused_until.unwrap_or(0.0) > imessage_bridge::paths::now(),
        "{status}"
    );
}

#[test]
fn a_broken_config_exits_two() {
    let dir = TempDir::new("cli-broken");
    let path = dir.join("broken.json");
    std::fs::write(&path, r#"{"contacts": [{"name": "x"}]}"#).expect("write config");
    let out = bridge(&path.to_string_lossy(), &["where"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("config:"), "{}", out.stderr);
}

#[test]
fn an_unreadable_database_exits_four() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["once"]);
    assert_eq!(out.code, 4, "{}", out.stdout);
    assert!(
        out.stderr.contains("no chat.db") || out.stderr.contains("Full Disk Access"),
        "{}",
        out.stderr
    );
}

#[test]
fn replay_rehearses_without_sending() {
    let mut fake = FakeDatabase::new();
    fake.chat("+15551234567", FRIEND_CHAT, "", 1);
    for index in 0..3 {
        fake.inbound(FRIEND_CHAT, "+15551234567", &format!("old {index}"));
    }
    let f = fixture_with_db(json!({}), &fake.path);
    let out = bridge(&f.path, &["dry-run", "--replay", "2", "--no-agent"]);
    assert_eq!(out.code, 0, "{}\n{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("rehearsed"), "{}", out.stdout);
    assert!(
        !out.stdout.contains("old 0"),
        "the replay window starts one row back"
    );
    let log = std::fs::read_to_string(Path::new(&f.config.log_dir).join("bridge.jsonl"))
        .expect("the rehearsal logged what it would have done");
    assert!(
        log.contains("would_send") || log.contains("inbound"),
        "{log}"
    );
}

#[test]
fn send_reports_the_missing_script_rather_than_pretending() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["send", FRIEND_CHAT, "hello"]);
    assert_eq!(out.code, 1);
    assert!(
        out.stdout.contains("missing AppleScript") || out.stdout.contains("failed"),
        "{}",
        out.stdout
    );
}

#[test]
fn react_requires_one_of_the_six() {
    let f = fixture(json!({}));
    let missing = bridge(&f.path, &["react", FRIEND_CHAT]);
    assert_eq!(missing.code, 2, "no tapback named: {}", missing.stderr);
    let bogus = bridge(&f.path, &["react", FRIEND_CHAT, "middlefinger"]);
    assert_eq!(bogus.code, 2, "clap rejects a name that is not a tapback");
}

#[test]
fn probe_queues_a_request_for_the_daemon() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["probe", "--all"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("queued full probe"), "{}", out.stdout);
    let queued = Path::new(&f.config.state_dir).join("PROBE");
    assert!(
        queued.exists(),
        "the request file is how the daemon is told"
    );
    let spec: Value = serde_json::from_str(&std::fs::read_to_string(&queued).unwrap()).unwrap();
    assert_eq!(spec["kind"], json!("full"));
    assert_eq!(
        spec["handle"],
        json!("+15550000001"),
        "an unaddressed probe goes to the operator"
    );
}

#[test]
fn a_probe_without_an_operator_says_so() {
    let f = fixture(json!({"contacts": []}));
    let out = bridge(&f.path, &["probe"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("no operator contact"), "{}", out.stderr);
}

#[test]
fn a_big_rewind_needs_consent() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["rewind", "--rows", "500"]);
    assert_eq!(out.code, 2, "{}", out.stdout);
    assert!(out.stderr.contains("--yes"), "{}", out.stderr);
    assert!(!Path::new(&f.config.state_dir).join("REWIND").exists());
    let out = bridge(&f.path, &["rewind", "--rows", "500", "--yes"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(Path::new(&f.config.state_dir).join("REWIND").exists());
}

#[test]
fn ask_reports_that_the_harness_is_missing() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["ask", "what is the time"]);
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(
        out.stderr.contains("harness exited") || out.stderr.contains("not on PATH"),
        "{}",
        out.stderr
    );
}

#[test]
fn ask_can_show_the_prompt_it_built() {
    let f = fixture(json!({}));
    let out = bridge(
        &f.path,
        &[
            "ask",
            "--show-prompt",
            "--contact",
            "Friend",
            "did the invoice go out?",
        ],
    );
    assert!(
        out.stderr.contains("<inbound from=\"Friend"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("--- reply ---"));
}

#[test]
fn chats_reports_the_database_problem_rather_than_an_empty_table() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["chats"]);
    assert_eq!(out.code, 4, "{}", out.stderr);
}

#[test]
fn identity_names_the_bundle_it_could_not_read() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["identity", "/no/such.app"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("cannot read"), "{}", out.stderr);
}

#[test]
fn grant_refuses_to_ask_from_an_unbundled_shell() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["grant"]);
    // Not bundled, and no app installed at the temp path: it says what to do instead.
    assert!(
        out.stderr.contains("not the bundle") || out.stderr.contains("not installed"),
        "{}",
        out.stderr
    );
}

#[test]
fn grant_can_open_a_named_pane_only() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["grant", "--pane", "accessibility"]);
    // The child runs under the guard, so nothing actually opened; the point is the name is
    // accepted and an unknown one is not.
    assert!(
        out.code == 0 || out.code == 2,
        "code {} stderr {}",
        out.code,
        out.stderr
    );
    let bogus = bridge(&f.path, &["grant", "--pane", "icloud"]);
    assert_eq!(bogus.code, 2, "clap rejects a pane it does not know");
}

#[test]
fn ask_answers_as_the_operator_when_nobody_is_named() {
    // `bridge ask` is the "talk to your own harness" path, so its default identity is you.
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["ask", "--show-prompt", "what is the time"]);
    assert!(out.stderr.contains("<inbound from=\"Me"), "{}", out.stderr);
    assert!(out.stderr.contains("tier: operator"), "{}", out.stderr);
}

// -- workspace ------------------------------------------------------------

#[test]
fn workspace_lists_the_thread_directories_and_their_sizes() {
    let f = fixture(json!({}));
    let dir = f.dir.join("work").join("15551234567");
    std::fs::create_dir_all(&dir).expect("the thread directory");
    std::fs::write(dir.join("report.md"), "x".repeat(1400)).expect("a file in it");

    let out = bridge(&f.path, &["workspace"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("work root:"), "{}", out.stdout);
    assert!(out.stdout.contains("15551234567"), "{}", out.stdout);
    assert!(out.stdout.contains("Friend"), "{}", out.stdout);
    assert!(out.stdout.contains("1.4 KB"), "{}", out.stdout);
    assert!(out.stdout.contains("1 thread(s)"), "{}", out.stdout);

    let out = bridge(&f.path, &["workspace", "--json"]);
    let payload: Value = serde_json::from_str(&out.stdout).expect("workspace --json is JSON");
    assert_eq!(payload["threads"][0]["dir"], json!("15551234567"));
    assert_eq!(payload["threads"][0]["contact"], json!("Friend"));
    assert_eq!(payload["threads"][0]["bytes"], json!(1400));
}

#[test]
fn an_empty_work_root_is_said_not_implied() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["workspace"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stdout.contains("no thread directories yet"),
        "{}",
        out.stdout
    );
}

#[test]
fn pruning_needs_the_days_and_then_a_yes() {
    let f = fixture(json!({}));
    let dir = f.dir.join("work").join("15551234567");
    std::fs::create_dir_all(&dir).expect("the thread directory");
    std::fs::write(dir.join("report.md"), "x").expect("a file in it");

    // Nothing is old, so nothing would go — and the directory must still be there afterwards.
    let out = bridge(&f.path, &["workspace", "--prune", "30"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stdout.contains("nothing idle for more than 30 day"),
        "{}",
        out.stdout
    );
    assert!(dir.is_dir());

    // A negative cutoff is refused rather than read as "delete everything": clap rejects the
    // argument, and the check in the command catches what an embedded caller passes in.
    let out = bridge(&f.path, &["workspace", "--prune", "-2"]);
    assert_ne!(out.code, 0, "{}", out.stdout + &out.stderr);
    assert!(dir.is_dir(), "a rejected prune deleted a workspace");
}

// -- logs -----------------------------------------------------------------

#[test]
fn logs_read_across_a_roll_and_grep_reaches_back() {
    let f = fixture(json!({}));
    let dir = Path::new(&f.config.log_dir);
    std::fs::create_dir_all(dir).expect("the log directory");
    // A rolled copy from this morning, and the active file after it rolled.
    let rolled = dir.join("bridge-2026-01-01T09-00-00.jsonl");
    std::fs::write(
        &rolled,
        "{\"event\":\"old_one\"}\n{\"event\":\"the_answer\"}\n",
    )
    .expect("roll");
    std::fs::write(
        dir.join("bridge.jsonl"),
        "{\"event\":\"new_one\"}\n{\"event\":\"heartbeat\"}\n",
    )
    .expect("active");

    // The last three lines of the whole log, oldest first: two from the active file and one from
    // the rolled copy, and not the line before those.
    let out = bridge(&f.path, &["logs", "-n", "3"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(
        out.stdout.lines().collect::<Vec<_>>(),
        vec![
            "{\"event\":\"the_answer\"}",
            "{\"event\":\"new_one\"}",
            "{\"event\":\"heartbeat\"}"
        ],
        "{}",
        out.stdout
    );
    let out = bridge(&f.path, &["logs", "-n", "4"]);
    assert!(out.stdout.contains("old_one"), "{}", out.stdout);

    // A grep the active file cannot satisfy keeps going backwards.
    let out = bridge(&f.path, &["logs", "-n", "5", "--grep", "the_answer"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("the_answer"), "{}", out.stdout);

    let out = bridge(&f.path, &["logs", "-n", "5", "--grep", "never-happened"]);
    assert!(
        out.stdout.contains("no log lines matching"),
        "{}",
        out.stdout
    );
}

#[test]
fn logs_says_where_the_file_would_be() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["logs"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("no log yet at"), "{}", out.stdout);
    assert!(
        out.stdout.contains("bridge.jsonl"),
        "it should name the file it looked for: {}",
        out.stdout
    );
}

#[test]
fn once_bounds_the_log_even_when_it_cannot_read_the_database() {
    // The command that would tidy the log is the one that bails out when chat.db is missing, so the
    // tidy-up happens before the database is opened at all. A bridge with no Full Disk Access is
    // still writing a log, and usually writing a worried one.
    // The default fixture points chat_database at a file that is never created, which is exactly the
    // condition here: a daemon that cannot open the store.
    let f = fixture(json!({"logging": {"max_mb": 1, "keep_days": 7, "keep_files": 2}}));
    let dir = Path::new(&f.config.log_dir);
    std::fs::create_dir_all(dir).expect("the log directory");
    std::fs::write(dir.join("bridge.jsonl"), "x".repeat(3_000_000)).expect("an over-cap log");
    let stale = dir.join("bridge-2026-01-01T00-00-00.jsonl");
    std::fs::write(&stale, "stale\n").expect("a rolled copy");
    std::fs::write(dir.join("notes.txt"), "not ours\n").expect("somebody else's file");

    // There is no database at that path, so `once` fails; the log is bounded regardless.
    let out = bridge(&f.path, &["once"]);
    assert_ne!(out.code, 0, "no chat.db should be an error: {}", out.stdout);

    let rolled = imessage_bridge::logging::files(&f.config.log_dir);
    assert!(
        !stale.exists(),
        "a rolled copy from before the cap survived: {rolled:?}"
    );
    assert!(
        rolled.len() >= 2,
        "the 3 MB active file was not rolled: {rolled:?}"
    );
    assert!(
        dir.join("notes.txt").exists(),
        "the sweep deleted a file it did not create"
    );
}

#[test]
fn send_needs_a_message_or_a_file_and_says_which() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["send", FRIEND, ""]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("nothing to send"), "{}", out.stderr);
}

#[test]
fn a_missing_attachment_is_named_rather_than_half_sent() {
    let f = fixture(json!({}));
    let out = bridge(
        &f.path,
        &["send", FRIEND, "here", "--file", "/no/such/file.pdf"],
    );
    // The text goes out (the fixture's osascript is missing, so it fails), and the attachment says
    // exactly why it did not.
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("/no/such/file.pdf"), "{}", out.stdout);
    assert!(out.stdout.contains("failed"), "{}", out.stdout);
}

// -- scheduling -----------------------------------------------------------

fn schedules_of(f: &Fixture) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(Path::new(&f.config.state_dir).join("state.json"))
    else {
        return Vec::new();
    };
    serde_json::from_str::<Value>(&text)
        .expect("state is JSON")
        .get("schedules")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

#[test]
fn a_schedule_is_written_to_state_and_says_what_it_will_do() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["schedule", "20m", "standup", "in", "20"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("in 20m"), "{}", out.stdout);
    assert!(
        out.stdout.contains("send to Friend") || out.stdout.contains("send to Me"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("cancel with `bridge unschedule"),
        "{}",
        out.stdout
    );
    let rows = schedules_of(&f);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["text"], json!("standup in 20"));
    assert_eq!(
        rows[0]["prompt"],
        json!(""),
        "a text has no question stored beside it"
    );

    // An ask stores the question, not the words.
    let out = bridge(
        &f.path,
        &[
            "schedule",
            "morning",
            "what broke?",
            "--ask",
            "--contact",
            "Friend",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let rows = schedules_of(&f);
    let asked = rows
        .iter()
        .find(|row| row["prompt"].as_str().is_some_and(|text| !text.is_empty()))
        .expect("the ask is there");
    assert_eq!(asked["prompt"], json!("what broke?"));
    assert_eq!(asked["text"], json!(""));
}

#[test]
fn a_time_that_cannot_be_read_is_refused_with_the_shapes_that_work() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["schedule", "soon", "x"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("must be a clock time"),
        "{}",
        out.stderr
    );
    assert!(schedules_of(&f).is_empty(), "it stored one anyway");
}

#[test]
fn scheduling_to_somebody_off_the_allowlist_is_refused() {
    let f = fixture(json!({}));
    for args in [
        vec!["schedule", "20m", "x", "--contact", "+19999999999"],
        vec!["schedule", "20m", "x", "--chat", "iMessage;-;+19999999999"],
    ] {
        let out = bridge(&f.path, &args);
        assert_eq!(out.code, 2, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("not on the allowlist"),
            "{args:?}: {}",
            out.stderr
        );
    }
    assert!(schedules_of(&f).is_empty());
}

#[test]
fn an_empty_message_and_an_unknown_repeat_are_both_refused() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["schedule", "20m"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("nothing to schedule"), "{}", out.stderr);
    let out = bridge(&f.path, &["schedule", "20m", "x", "--every", "fortnightly"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("not a repeat unit"), "{}", out.stderr);
}

#[test]
fn schedules_lists_and_unschedule_cancels_by_a_prefix() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["schedule", "20m", "standup"]);
    let id = out
        .stdout
        .split_whitespace()
        .next()
        .expect("the id is first")
        .to_string();
    assert_eq!(id.len(), 6, "{id}");

    let out = bridge(&f.path, &["schedules"]);
    assert!(out.stdout.contains("standup"), "{}", out.stdout);
    assert!(out.stdout.contains("1 pending"), "{}", out.stdout);

    let out = bridge(&f.path, &["schedules", "--json"]);
    let payload: Value = serde_json::from_str(&out.stdout).expect("json");
    assert_eq!(payload["schedules"][0]["id"], json!(id));

    // The same thing twice is one schedule, not two.
    let out = bridge(&f.path, &["schedule", "20m", "standup"]);
    assert!(out.stdout.contains("already scheduled"), "{}", out.stdout);
    assert_eq!(schedules_of(&f).len(), 1, "it stored a duplicate anyway");

    // Different words at the same time are different reminders.
    let out = bridge(&f.path, &["schedule", "20m", "call", "the", "dentist"]);
    assert!(!out.stdout.contains("already scheduled"), "{}", out.stdout);
    assert_eq!(schedules_of(&f).len(), 2);
    // A repeat of the same words is not the same agreement as a daily one.
    let out = bridge(&f.path, &["schedule", "20m", "standup", "--every", "daily"]);
    assert!(!out.stdout.contains("already scheduled"), "{}", out.stdout);
    assert_eq!(schedules_of(&f).len(), 3);
    // Nor is asking those words a question the same as sending them.
    let out = bridge(&f.path, &["schedule", "20m", "standup", "--ask"]);
    assert!(!out.stdout.contains("already scheduled"), "{}", out.stdout);
    let rows = schedules_of(&f);
    assert_eq!(rows.len(), 4, "{rows:?}");
    // The state file stores an ask by filling `prompt` and leaving `text` empty; `ask` is only the
    // derived name the CLI prints, so this reads what is actually on disk.
    assert_eq!(
        rows.iter().filter(|row| row["prompt"] != json!("")).count(),
        1,
        "the ask was not stored as an ask: {rows:?}"
    );

    // A full id cancels exactly one.
    let out = bridge(&f.path, &["unschedule", &id]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("cancelled"), "{}", out.stdout);
    assert_eq!(schedules_of(&f).len(), 3);
    // `all` clears the queue, which is what a short prefix must not do by accident.
    let out = bridge(&f.path, &["unschedule", "all"]);
    assert!(out.stdout.contains("cancelled"), "{}", out.stdout);
    assert!(schedules_of(&f).is_empty());

    let out = bridge(&f.path, &["unschedule", "ffff99"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("nothing scheduled with id"),
        "{}",
        out.stdout
    );
}

#[test]
fn status_shows_the_next_thing_it_will_send_on_its_own() {
    let f = fixture(json!({}));
    bridge(&f.path, &["schedule", "2h", "call the dentist"]);
    let out = bridge(&f.path, &["status"]);
    // The status line points at `bridge schedules` rather than duplicating the queue.
    let line = out
        .stdout
        .lines()
        .find(|line| line.starts_with("scheduled:"))
        .unwrap_or_default();
    assert!(line.contains("1 pending"), "{line}");
    assert!(line.contains("Me"), "{line}");
    assert!(line.contains("bridge schedules"), "{line}");

    let out = bridge(&f.path, &["status", "--json"]);
    let payload: Value = serde_json::from_str(&out.stdout).expect("status --json");
    assert_eq!(payload["schedules"][0]["text"], json!("call the dentist"));
    assert_eq!(payload["schedules"][0]["contact"], json!("Me"));
}

#[test]
fn unschedule_all_clears_the_queue() {
    let f = fixture(json!({}));
    bridge(&f.path, &["schedule", "20m", "one"]);
    bridge(&f.path, &["schedule", "40m", "two"]);
    let out = bridge(&f.path, &["unschedule", "all"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("2 of 2 removed"), "{}", out.stdout);
    assert!(schedules_of(&f).is_empty());
}

// -- scheduling into a group -------------------------------------------------

const GROUP_GUID: &str = "iMessage;+;chat9876543210";

#[test]
fn an_allowlisted_group_may_be_reminded() {
    // A group has no tier of its own, so the reminder is authored by the operator and posted in the
    // room. It is allowed only because the room is in `groups`.
    let f = fixture(json!({"groups": [{"name": "Standup", "chat_guids": [GROUP_GUID]}]}));
    let out = bridge(
        &f.path,
        &[
            "schedule", "20m", "standup", "in", "20", "--chat", GROUP_GUID,
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let rows = schedules_of(&f);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["chat"], GROUP_GUID, "{}", rows[0]);
}

#[test]
fn a_group_that_is_not_allowlisted_cannot_be_scheduled_into() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["schedule", "20m", "x", "--chat", GROUP_GUID]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("not on the allowlist"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("bridge chats --groups"),
        "a group guid sends the operator to `groups`, not to `contacts`: {}",
        out.stderr
    );
    assert!(schedules_of(&f).is_empty());
}

// -- approvals --------------------------------------------------------------

/// File a request in state, as a turn would. The fixture knows its own state path, so this does not
/// have to re-read the config.
fn seed_approval(f: &Fixture, id: &str, tools: &[&str]) {
    use imessage_bridge::approval::Approval;
    let mut state = imessage_bridge::state::State::open(&f.config.state_path(false), false);
    let mut row = Approval::new(
        support::FRIEND_CHAT,
        support::FRIEND,
        "Friend",
        "",
        &tools.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
        "run the tests",
        "can you build it?",
        imessage_bridge::paths::now(),
        600.0,
    );
    row.id = id.into();
    state.add_approval(row);
    state.save().expect("save");
}

fn approvals_of(f: &Fixture) -> Vec<Value> {
    let out = bridge(&f.path, &["approvals", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    serde_json::from_str::<Value>(&out.stdout)
        .expect("json")
        .get("approvals")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

#[test]
fn approvals_lists_what_is_waiting() {
    let f = fixture(json!({"approvals": {"enabled": true, "grant": ["bash"]}}));
    seed_approval(&f, "4f2a1b", &["bash"]);
    let out = bridge(&f.path, &["approvals"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("4f2a1b"), "{}", out.stdout);
    assert!(out.stdout.contains("bash"), "{}", out.stdout);
    assert!(out.stdout.contains("Friend"), "{}", out.stdout);
    assert!(out.stdout.contains("bridge approve"), "{}", out.stdout);
    assert_eq!(approvals_of(&f).len(), 1);
}

#[test]
fn approvals_says_when_the_feature_is_off() {
    let f = fixture(json!({}));
    let out = bridge(&f.path, &["approvals"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("approvals are off"), "{}", out.stdout);
}

#[test]
fn approving_from_the_command_line_leaves_the_running_to_the_loop() {
    // The CLI writes the decision and stops. One process starts turns and writes state; two would
    // double-deliver, and a grant run from a shell would skip the rate limits.
    let f = fixture(json!({"approvals": {"enabled": true, "grant": ["bash"]}}));
    seed_approval(&f, "4f2a1b", &["bash"]);
    let out = bridge(&f.path, &["approve", "4f2a1b"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("Approved 4f2a1b"), "{}", out.stdout);
    assert!(out.stdout.contains("next poll"), "{}", out.stdout);
    assert!(approvals_of(&f).is_empty(), "it is no longer open");
    let out = bridge(&f.path, &["approvals", "--all", "--json"]);
    let rows: Vec<Value> = serde_json::from_str::<Value>(&out.stdout).unwrap()["approvals"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(rows[0]["status"], "approved", "{}", rows[0]);
    assert_eq!(rows[0]["by"], "bridge approve", "{}", rows[0]);
}

#[test]
fn a_prefix_works_and_an_ambiguous_one_does_not() {
    let f = fixture(json!({"approvals": {"enabled": true, "grant": ["bash", "edit"]}}));
    seed_approval(&f, "4f2a1b", &["bash"]);
    let out = bridge(&f.path, &["approve", "4f2"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);

    let g = fixture(json!({"approvals": {"enabled": true, "grant": ["bash", "edit"]}}));
    seed_approval(&g, "4f2a1b", &["bash"]);
    seed_approval(&g, "4f9999", &["edit"]);
    let out = bridge(&g.path, &["approve", "4f"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("longer id"), "{}", out.stderr);
    assert_eq!(
        approvals_of(&g).len(),
        2,
        "an ambiguous prefix must not grant either of them"
    );
}

#[test]
fn an_unknown_id_says_so_and_changes_nothing() {
    let f = fixture(json!({"approvals": {"enabled": true, "grant": ["bash"]}}));
    seed_approval(&f, "4f2a1b", &["bash"]);
    let out = bridge(&f.path, &["approve", "deadbe"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("No open request"), "{}", out.stderr);
    assert!(out.stderr.contains("bridge approvals"), "{}", out.stderr);
    assert_eq!(approvals_of(&f).len(), 1);
}

#[test]
fn approving_everything_at_once_is_refused() {
    // `deny all` is a reasonable end to an evening. `approve all` hands tools to threads the operator
    // has not read, which is the opposite of what an approval is for.
    let f = fixture(json!({"approvals": {"enabled": true, "grant": ["bash"]}}));
    seed_approval(&f, "4f2a1b", &["bash"]);
    let out = bridge(&f.path, &["approve", "all"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("not a thing"), "{}", out.stderr);
    assert_eq!(approvals_of(&f).len(), 1, "it stayed open");
}

#[test]
fn denying_all_settles_every_open_request() {
    let f = fixture(json!({"approvals": {"enabled": true, "grant": ["bash", "edit"]}}));
    seed_approval(&f, "4f2a1b", &["bash"]);
    seed_approval(&f, "9c0d11", &["edit"]);
    let out = bridge(&f.path, &["deny", "all"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("Denied 2"), "{}", out.stdout);
    assert!(approvals_of(&f).is_empty());
}

#[test]
fn a_denial_from_the_command_line_is_attributed_to_the_machine() {
    let f = fixture(json!({"approvals": {"enabled": true, "grant": ["bash"]}}));
    seed_approval(&f, "4f2a1b", &["bash"]);
    let out = bridge(&f.path, &["deny", "4f2a1b"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let out = bridge(&f.path, &["approvals", "--all", "--json"]);
    let rows = serde_json::from_str::<Value>(&out.stdout).unwrap()["approvals"]
        .as_array()
        .cloned()
        .unwrap();
    assert_eq!(rows[0]["status"], "denied", "{}", rows[0]);
    assert_eq!(rows[0]["by"], "bridge deny", "{}", rows[0]);
}

#[test]
fn approving_twice_says_it_was_already_answered() {
    let f = fixture(json!({"approvals": {"enabled": true, "grant": ["bash"]}}));
    seed_approval(&f, "4f2a1b", &["bash"]);
    assert_eq!(bridge(&f.path, &["approve", "4f2a1b"]).code, 0);
    let out = bridge(&f.path, &["approve", "4f2a1b"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("No open request"), "{}", out.stderr);
}

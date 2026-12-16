//! Porting notes: this file mirrors the Python suite's `tests/test_config.py`.
mod support;

use imessage_bridge::config::{self, Config, TAPBACKS, handle_key, slugify};
use serde_json::json;
use support::{FRIEND, OPERATOR, fixture, reload_with};

#[test]
fn handles_compare_on_their_last_ten_digits() {
    for raw in [
        "+1 (202) 555-0142",
        "1-202-555-0142",
        "2025550142",
        "0012025550142",
    ] {
        assert_eq!(handle_key(raw).1, "2025550142", "{raw}");
    }
    assert_eq!(handle_key("+1 (202) 555-0142").0, "phone");
}

#[test]
fn email_handles_match_exactly_and_lowercase() {
    let (kind, value) = handle_key("Friend@Example.com");
    assert_eq!(kind, "email");
    assert_eq!(value, "friend@example.com");
}

#[test]
fn a_handle_with_no_digits_is_raw() {
    let (kind, value) = handle_key("  WeChat:foo  ");
    assert_eq!(kind, "raw");
    assert_eq!(value, "wechat:foo");
}

#[test]
fn slugs_are_filesystem_safe() {
    assert_eq!(slugify("+1 (202) 555-0142"), "1-202-555-0142");
    assert_eq!(slugify("   "), "contact");
    assert_eq!(slugify("😂😂"), "contact");
}

#[test]
fn a_contact_matches_any_of_its_handles() {
    let f = fixture(json!({}));
    let contact = f
        .config
        .contact_for("pal@example.com", "")
        .expect("matched by email");
    assert_eq!(contact.name, "Coworker");
    assert_eq!(contact.slug(), "15559998888");
}

#[test]
fn a_disabled_contact_never_matches() {
    let f = fixture(json!({"contacts": [
        {"name": "Quiet", "handles": ["+15550000000"], "tier": "limited", "enabled": false}
    ]}));
    assert!(f.config.contact_for("+15550000000", "").is_none());
}

#[test]
fn an_unknown_tier_is_an_error_not_a_default() {
    let dir = support::TempDir::new("bad-tier");
    let path = dir.join("config.json");
    let mut payload = support::payload(&dir, "/tmp/chat.db");
    payload.insert(
        "contacts".into(),
        json!([{"name": "X", "handles": ["+15551234567"], "tier": "godmode"}]),
    );
    std::fs::write(&path, serde_json::to_string(&json!(payload)).unwrap()).unwrap();
    let error = Config::load(Some(&path.to_string_lossy())).expect_err("godmode is not a tier");
    assert!(error.to_string().contains("godmode"), "{error}");
}

#[test]
fn contact_tools_reach_the_harness_argv() {
    let f = fixture(json!({"contacts": [
        {"name": "Op", "handles": [OPERATOR], "tier": "operator"},
        {"name": "ReadOnly", "handles": ["+15551110000"], "tier": "trusted", "tools": ["read", "search"]}
    ]}));
    let contact = f.config.contact_for("+15551110000", "").expect("listed");
    assert_eq!(
        contact.tools.as_deref(),
        Some(["read".to_string(), "search".to_string()].as_slice())
    );
}

#[test]
fn operator_chat_guids_fall_back_to_the_operators_own_thread() {
    let f = fixture(json!({"contacts": [
        {"name": "Op", "handles": [FRIEND], "tier": "operator"}
    ]}));
    assert_eq!(
        f.config.operator_chat_guids(),
        vec![";-;+15551234567".to_string()]
    );
}

#[test]
fn a_missing_config_says_so_with_the_path() {
    let error = Config::load(Some("/no/such/config.json")).expect_err("missing");
    assert!(error.to_string().contains("no config at"), "{error}");
}

#[test]
fn a_malformed_config_is_reported_not_defaulted() {
    let dir = support::TempDir::new("bad-json");
    let path = dir.join("config.json");
    std::fs::write(&path, "{ not json").unwrap();
    let error = Config::load(Some(&path.to_string_lossy())).expect_err("unparseable");
    assert!(error.to_string().contains("not valid JSON"), "{error}");
}

#[test]
fn silly_numbers_are_rejected_with_the_key_that_is_wrong() {
    let cases = vec![
        (json!({"poll_seconds": 0.05}), "poll_seconds"),
        (json!({"quiet_seconds": -1}), "quiet_seconds"),
        (json!({"start_mode": "yolo"}), "start_mode"),
        (json!({"ack": {"method": "sparkle"}}), "ack.method"),
        (
            json!({"ack": {"method": "tapback", "default_tapback": "rose"}}),
            "rose",
        ),
        (json!({"reply": {"max_chars": 12}}), "max_chars"),
        (
            json!({"reply": {"compress_timeout_seconds": 1.0}}),
            "compress_timeout_seconds",
        ),
        (json!({"agent": {"timeout_seconds": 5}}), "timeout_seconds"),
        (
            json!({"reply": {"typing_interval_seconds": 0.1}}),
            "typing_interval_seconds",
        ),
        (json!({"identifier": "not a label!"}), "identifier"),
    ];
    for (extra, needle) in cases {
        let dir = support::TempDir::new("invalid");
        let path = dir.join("config.json");
        let mut payload = support::payload(&dir, "/tmp/chat.db");
        support::merge(&mut payload, extra);
        std::fs::write(&path, serde_json::to_string(&json!(payload)).unwrap()).unwrap();
        let error = Config::load(Some(&path.to_string_lossy()))
            .err_or_panic(&format!("config should be rejected for {needle}"));
        assert!(
            error.to_string().contains(needle),
            "expected {needle:?} in {error}"
        );
    }
}

#[test]
fn unknown_keys_are_kept_and_ignored() {
    let f = fixture(json!({"experimental": {"time_travel": true}}));
    assert_eq!(
        f.config.raw["experimental"]["time_travel"],
        json!(true),
        "raw keeps what the bridge does not understand"
    );
}

#[test]
fn six_tapbacks_and_no_more() {
    assert_eq!(TAPBACKS.len(), 6);
    assert!(TAPBACKS.contains(&"emphasize"));
}

#[test]
fn reload_picks_up_a_changed_allowlist() {
    let f = fixture(json!({}));
    let reloaded = reload_with(
        &f.path,
        json!({"contacts": [
            {"name": "Only", "handles": ["+15552223333"], "tier": "operator"}
        ]}),
    );
    assert!(reloaded.contact_for(FRIEND, "").is_none());
    assert!(reloaded.contact_for("+15552223333", "").is_some());
}

#[test]
fn relative_paths_resolve_against_the_config_file() {
    // A daemon started by launchd has no useful cwd, so "rules/…" must mean "beside the config".
    let f = fixture(json!({"agent": {"rules_file": "rules/local.md"}}));
    assert!(f.config.rules_file.ends_with("/rules/local.md"));
    assert!(f.config.rules_file.starts_with('/'));
    assert!(f.config.rules_file.starts_with(&f.dir.path_str()));
}

trait OrPanic<T> {
    fn err_or_panic(self, message: &str) -> imessage_bridge::Error;
}

impl<T> OrPanic<T> for Result<T, imessage_bridge::Error> {
    fn err_or_panic(self, message: &str) -> imessage_bridge::Error {
        match self {
            Ok(_) => panic!("{message}: the config loaded when it should not have"),
            Err(exc) => exc,
        }
    }
}

#[test]
fn history_is_counted_in_their_messages_by_default() {
    // Five of theirs, everything the bridge said between, and a ceiling on rows so a thread that is
    // mostly attachments cannot blow the token budget. The ceiling is not the window.
    let f = fixture(json!({}));
    assert_eq!(f.config.history_user_messages, 5);
    assert_eq!(f.config.history_lookback, 40);
}

#[test]
fn history_can_be_widened_or_switched_off() {
    let f = fixture(json!({"history_user_messages": 2, "history_lookback_messages": 12}));
    assert_eq!(f.config.history_user_messages, 2);
    assert_eq!(f.config.history_lookback, 12);
    let off = fixture(json!({"history_user_messages": 0}));
    assert_eq!(
        off.config.history_user_messages, 0,
        "0 means no history at all"
    );
}

#[test]
fn a_negative_history_is_a_config_error() {
    for key in ["history_user_messages", "history_lookback_messages"] {
        let dir = support::TempDir::new("negative-history");
        let path = dir.join("config.json");
        let mut payload = support::payload(&dir, "/tmp/chat.db");
        support::merge(&mut payload, serde_json::json!({ key: -1 }));
        std::fs::write(&path, serde_json::to_string(&payload).unwrap()).unwrap();
        let error = Config::load(Some(&path.to_string_lossy())).expect_err("negative");
        assert!(error.to_string().contains(key), "{key}: {error}");
    }
}

#[test]
fn working_files_default_to_where_the_os_cleans_them() {
    // A thread's working directory holds the harness transcript and whatever the task wrote: reports,
    // downloads, half-built things. Keeping those forever is how a support directory quietly grows to
    // gigabytes, and nothing in the bridge needs them after the turn is answered.
    let dir = support::TempDir::new("default-work");
    let path = dir.join("config.json");
    let mut payload = support::payload(&dir, "/tmp/chat.db");
    payload.remove("agent");
    std::fs::write(&path, serde_json::to_string(&payload).unwrap()).unwrap();
    let config = Config::load(Some(&path.to_string_lossy())).expect("work_root is optional");
    let scratch = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
    assert!(
        config.work_root.starts_with(scratch.trim_end_matches('/')),
        "{} is not under {scratch}",
        config.work_root
    );
    assert!(
        config.work_root.ends_with("iMessageBridge/work"),
        "{}",
        config.work_root
    );
}

#[test]
fn work_root_expands_tmpdir_when_written_by_hand() {
    let f = fixture(json!({"agent": {"work_root": "$TMPDIR/bridge-manual"}}));
    let scratch = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
    assert!(
        f.config
            .work_root
            .starts_with(scratch.trim_end_matches('/')),
        "{}",
        f.config.work_root
    );
    assert!(
        f.config.work_root.ends_with("bridge-manual"),
        "{}",
        f.config.work_root
    );
}

#[test]
fn the_working_files_and_the_log_move_out_and_the_state_stays_behind() {
    // Losing a watermark would re-send an old message, so *state* stays in Application Support
    // forever. Working files and the log do not deserve to be kept anywhere, and both are now
    // bounded as well as scratch. The paths are read from the published example, because the test
    // fixture pins every one of them.
    let published =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.json"))
            .expect("config.example.json");
    let parsed: serde_json::Value = serde_json::from_str(&published).expect("valid json");
    assert_eq!(
        parsed["agent"]["work_root"].as_str(),
        Some("$TMPDIR/iMessageBridge/work"),
        "working files go where the OS reclaims them"
    );
    assert_eq!(
        parsed["logging"]["dir"].as_str(),
        Some("$TMPDIR/iMessageBridge/logs"),
        "a log is a debugging aid, not a record"
    );
    assert!(
        parsed["logging"]["state_dir"]
            .as_str()
            .unwrap_or_default()
            .contains("Application Support"),
        "state must not be reclaimed: a lost watermark re-answers old threads"
    );
    // The database is Apple's, and it is certainly not a scratch file.
    assert!(
        !parsed["chat_database"]
            .as_str()
            .unwrap_or_default()
            .contains("TMPDIR"),
        "the store is not a scratch file"
    );
    // Small caps, so "it writes a log" cannot become "it filled the disk".
    assert_eq!(parsed["logging"]["max_mb"], serde_json::json!(2));
    assert_eq!(parsed["logging"]["keep_days"], serde_json::json!(7));
    assert_eq!(parsed["logging"]["keep_files"], serde_json::json!(2));
}

#[test]
fn a_turn_may_run_without_any_deadline() {
    let f = fixture(json!({"agent": {"timeout_seconds": 0}}));
    assert_eq!(f.config.agent_timeout, 0, "0 means never time out");

    let negative = support::TempDir::new("negative-timeout");
    let path = negative.join("config.json");
    let mut payload = support::payload(&negative, "/tmp/chat.db");
    support::merge(&mut payload, json!({"agent": {"timeout_seconds": -5}}));
    std::fs::write(&path, serde_json::to_string(&payload).unwrap()).unwrap();
    let error = Config::load(Some(&path.to_string_lossy())).expect_err("negative is not 0");
    assert!(
        error
            .to_string()
            .contains("0 (never time out) or at least 15"),
        "{error}"
    );
}

#[test]
fn the_rewrite_pass_is_on_by_default_and_can_be_switched_off() {
    let f = fixture(json!({}));
    assert!(
        f.config.compress_reply,
        "brevity is enforced unless the operator turns it off"
    );
    assert_eq!(f.config.compress_timeout, 20.0);
    assert_eq!(f.config.soft_max_chars, 220, "the target has a number");
    let off = fixture(json!({"reply": {
        "compress": false,
        "compress_timeout_seconds": 45.0
    }}));
    assert!(!off.config.compress_reply);
    assert_eq!(off.config.compress_timeout, 45.0);
}

// -- capability ceilings --------------------------------------------------

#[test]
fn a_limited_contact_gets_a_ceiling_it_never_asked_for() {
    // "limited" has meant "answers and nothing that touches the machine" since the first version.
    // It now says so in the argv, which is the only thing the harness reads.
    let f = fixture(json!({"contacts": [
        {"name": "Lee", "handles": ["+15550000111"], "tier": "limited"}
    ]}));
    let contact = f
        .config
        .contact_for("+15550000111", "")
        .expect("allowlisted");
    assert_eq!(
        f.config.tools_for(contact),
        Some(vec!["read".to_string(), "search".to_string()])
    );
}

#[test]
fn operator_and_trusted_have_no_ceiling_by_default() {
    let f = fixture(json!({}));
    for handle in [OPERATOR, FRIEND] {
        let contact = f.config.contact_for(handle, "").expect("allowlisted");
        assert_eq!(f.config.tools_for(contact), None, "{handle}");
    }
}

#[test]
fn a_contacts_own_tools_beat_the_tier_default() {
    let f = fixture(json!({"contacts": [
        {"name": "Lee", "handles": ["+15550000111"], "tier": "limited", "tools": ["read"]},
        {"name": "Dana", "handles": ["+15550000112"], "tier": "trusted", "tools": ["read", "bash"]}
    ]}));
    let lee = f.config.contact_for("+15550000111", "").expect("lee");
    assert_eq!(f.config.tools_for(lee), Some(vec!["read".to_string()]));
    let dana = f.config.contact_for("+15550000112", "").expect("dana");
    assert_eq!(
        f.config.tools_for(dana),
        Some(vec!["read".to_string(), "bash".to_string()])
    );
}

#[test]
fn a_tier_ceiling_can_be_configured_and_nulled() {
    let f = fixture(json!({
        "agent": {"tier_tools": {"limited": ["read"], "trusted": null, "operator": null}},
        "contacts": [
            {"name": "Lee", "handles": ["+15550000111"], "tier": "limited"},
            {"name": "Dana", "handles": ["+15550000112"], "tier": "trusted"}
        ]
    }));
    let lee = f.config.contact_for("+15550000111", "").expect("lee");
    assert_eq!(f.config.tools_for(lee), Some(vec!["read".to_string()]));
    let dana = f.config.contact_for("+15550000112", "").expect("dana");
    assert_eq!(f.config.tools_for(dana), None, "null means no ceiling");
}

#[test]
fn a_bad_tier_tools_entry_is_a_config_error() {
    for bad in [
        json!({"nope": ["read"]}),
        json!({"limited": []}),
        json!({"limited": "read"}),
        json!({"limited": [1, 2]}),
    ] {
        let f = support::TempDir::new("tier-tools");
        let path = f.join("config.json");
        let mut payload = support::payload(&f, "/tmp/chat.db");
        support::merge(&mut payload, json!({"agent": {"tier_tools": bad}}));
        std::fs::write(&path, serde_json::to_string(&payload).unwrap()).unwrap();
        let error = Config::load(Some(&path.to_string_lossy())).expect_err("must refuse");
        assert!(error.to_string().contains("tier_tools"), "{bad}: {error}");
    }
}

// -- workspaces -----------------------------------------------------------

#[test]
fn two_handles_that_look_alike_get_two_workspaces() {
    // `john.doe@` and `john-doe@` are two people to Messages and one directory name to `slugify`.
    // Left alone they would share a Tau session — one person's questions answered out of the other's
    // conversation, and one person's downloads in the other's workspace.
    let f = fixture(json!({"contacts": [
        {"name": "John Dot", "handles": ["john.doe@example.com"], "tier": "trusted"},
        {"name": "John Dash", "handles": ["john-doe@example.com"], "tier": "trusted"}
    ]}));
    let dot = f
        .config
        .contact_for("john.doe@example.com", "")
        .expect("dot");
    let dash = f
        .config
        .contact_for("john-doe@example.com", "")
        .expect("dash");
    let first = f.config.workspace_key(dot);
    let second = f.config.workspace_key(dash);
    assert_ne!(first, second, "{first} == {second}");
    assert!(first.starts_with("john-doe-example-com-"), "{first}");
    assert!(second.starts_with("john-doe-example-com-"), "{second}");
    // Stable across loads, because the name doubles as the session key.
    assert_eq!(f.config.workspace_key(dot), first);
}

#[test]
fn two_entries_for_the_same_person_are_not_treated_as_a_clash() {
    // Same digits written two ways is one correspondent, and they should get one workspace and one
    // session no matter which row matched.
    let f = fixture(json!({"contacts": [
        {"name": "Ana", "handles": ["+1 (555) 123-4567", "15551234567"], "tier": "trusted"}
    ]}));
    let contact = f.config.contact_for("15551234567", "").expect("ana");
    assert_eq!(f.config.workspace_key(contact), contact.slug());
}

#[test]
fn a_unique_contact_keeps_the_plain_slug() {
    // Renaming a workspace is a lost session, so the hash only appears when there is a clash.
    let f = fixture(json!({}));
    let friend = f.config.contact_for(FRIEND, "").expect("friend");
    assert_eq!(f.config.workspace_key(friend), friend.slug());
    assert_eq!(f.config.workspace_key(friend), "15551234567");
}

#[test]
fn renaming_a_contact_leaves_its_workspace_where_it_was() {
    let f = fixture(json!({"contacts": [
        {"name": "Someone", "handles": ["+15557770000"], "tier": "trusted"}
    ]}));
    let before = {
        let contact = f.config.contact_for("+15557770000", "").expect("listed");
        f.config.workspace_key(contact)
    };
    let renamed = reload_with(
        &f.path,
        json!({"contacts": [
            {"name": "Someone Else", "handles": ["+15557770000"], "tier": "trusted"}
        ]}),
    );
    let contact = renamed
        .contact_for("+15557770000", "")
        .expect("still listed");
    assert_eq!(renamed.workspace_key(contact), before);
}

#[test]
fn the_work_root_must_be_a_directory_of_its_own() {
    for root in ["/", "~"] {
        let f = support::TempDir::new("work-root");
        let path = f.join("config.json");
        let mut payload = support::payload(&f, "/tmp/chat.db");
        support::merge(&mut payload, json!({"agent": {"work_root": root}}));
        std::fs::write(&path, serde_json::to_string(&payload).unwrap()).unwrap();
        let error = Config::load(Some(&path.to_string_lossy())).expect_err("must refuse");
        assert!(error.to_string().contains("work_root"), "{root}: {error}");
    }
}

// -- long-running tasks ---------------------------------------------------

#[test]
fn a_task_reports_in_for_twelve_hours_by_default() {
    let f = fixture(json!({}));
    assert_eq!(f.config.task_update_minutes, 120.0, "every two hours");
    assert_eq!(
        f.config.task_max_updates, 6,
        "…six times, which is twelve hours"
    );
    assert_eq!(
        f.config.task_concurrency, 2,
        "a build does not hold up the operator"
    );
    assert_eq!(f.config.stop_words[0], "stop");
    assert!(f.config.stopped_text.contains("Stopped"));
}

#[test]
fn progress_updates_can_be_widened_or_stopped() {
    let f = fixture(json!({"task": {"update_minutes": 30, "max_updates": 24}}));
    assert_eq!(f.config.task_update_minutes, 30.0);
    assert_eq!(f.config.task_max_updates, 24, "12 hours at half-hourly");
    let off = fixture(json!({"task": {"update_minutes": 0}}));
    assert_eq!(off.config.task_update_minutes, 0.0);
}

#[test]
fn an_update_interval_under_five_minutes_is_refused() {
    // Progress bubbles are not a progress bar. Five minutes is already faster than anybody reads.
    let dir = support::TempDir::new("fast-updates");
    let path = dir.join("config.json");
    let mut payload = support::payload(&dir, "/tmp/chat.db");
    support::merge(&mut payload, json!({"task": {"update_minutes": 2}}));
    std::fs::write(&path, serde_json::to_string(&payload).unwrap()).unwrap();
    let error = Config::load(Some(&path.to_string_lossy())).expect_err("refused");
    assert!(error.to_string().contains("update_minutes"), "{error}");
}

#[test]
fn the_stop_phrase_list_can_be_the_operators_own() {
    let f = fixture(json!({"task": {"stop_words": ["halt"], "stopped_text": "Stopped."}}));
    assert_eq!(f.config.stop_words, vec!["halt".to_string()]);
    assert_eq!(f.config.stopped_text, "Stopped.");
    // An explicit empty list is "no stop words", not "the defaults I forgot to type".
    let none = fixture(json!({"task": {"stop_words": []}}));
    assert!(none.config.stop_words.is_empty(), "stop-by-text disabled");
}

#[test]
fn concurrency_is_between_one_and_four() {
    for (configured, expected) in [
        (json!(0), 1usize),
        (json!(1), 1),
        (json!(3), 3),
        (json!(99), 4),
    ] {
        let f = fixture(json!({"task": {"concurrency": configured}}));
        assert_eq!(f.config.task_concurrency, expected, "{configured}");
    }
}

// -- log caps -------------------------------------------------------------

#[test]
fn the_log_knobs_are_checked_at_load() {
    for (block, needle) in [
        (json!({"level": "chatty"}), "logging.level"),
        (json!({"max_mb": 0.5}), "logging.max_mb"),
        (json!({"keep_days": -2}), "logging.keep_days"),
    ] {
        let dir = support::TempDir::new("log-knobs");
        let path = dir.join("config.json");
        let mut payload = support::payload(&dir, "/tmp/chat.db");
        support::merge(&mut payload, json!({"logging": block}));
        std::fs::write(&path, serde_json::to_string(&payload).unwrap()).unwrap();
        let error = Config::load(Some(&path.to_string_lossy()))
            .err()
            .unwrap_or_else(|| panic!("{block:?} should be refused"));
        assert!(error.to_string().contains(needle), "{block:?}: {error}");
    }
}

#[test]
fn a_level_of_debug_widens_and_zero_switches_rolling_off() {
    let f = fixture(json!({"logging": {"level": "debug", "max_mb": 0, "keep_files": 6}}));
    assert_eq!(f.config.log_level, "debug");
    assert_eq!(f.config.log_max_bytes, 0, "0 means never roll on size");
    assert_eq!(f.config.log_keep_files, 6);
}

// -- sending files back ---------------------------------------------------

#[test]
fn files_may_come_back_with_an_answer_and_two_is_the_cap() {
    let f = fixture(json!({}));
    assert!(
        f.config.outbound_files,
        "on by default: the guard is the workspace rule, not the switch"
    );
    assert_eq!(f.config.max_outbound_files, 2);
    let off = fixture(json!({"media": {"outbound": false}}));
    assert!(!off.config.outbound_files);
    let three = fixture(json!({"media": {"max_per_turn": 3}}));
    assert_eq!(three.config.max_outbound_files, 3);
}

#[test]
fn the_file_cap_is_clamped_to_something_sane() {
    for (configured, expected) in [
        (json!(0), 1usize),
        (json!(1), 1),
        (json!(4), 4),
        (json!(99), 5),
    ] {
        let f = fixture(json!({"media": {"max_per_turn": configured}}));
        assert_eq!(f.config.max_outbound_files, expected, "{configured}");
    }
}

#[test]
fn an_attachment_is_bounded_by_the_same_size_cap_as_an_inbound_one() {
    let f = fixture(json!({"limits": {"max_attachment_mb": 3}}));
    assert_eq!(f.config.max_attachment_bytes, 3 * 1024 * 1024);
}

// -- what a turn's children can run ---------------------------------------

#[test]
fn an_explicit_ibridge_config_beats_the_one_that_was_loaded() {
    let f = fixture(json!({}));
    // Nothing set: children get the file this process actually read, which may be a relative path
    // resolved against a different working directory than the turn's.
    assert_eq!(
        config::child_config_env(&f.config, None),
        Some(("IBRIDGE_CONFIG".to_string(), f.path.clone()))
    );
    assert_eq!(
        config::child_config_env(&f.config, Some("   ".to_string())),
        Some(("IBRIDGE_CONFIG".to_string(), f.path.clone())),
        "an empty value is not a choice"
    );
    // Already set by the launcher or the shell: theirs wins.
    assert_eq!(
        config::child_config_env(&f.config, Some("/elsewhere/config.json".to_string())),
        None
    );
}

// -- approvals --------------------------------------------------------------

#[test]
fn approvals_are_off_unless_the_operator_turns_them_on() {
    let f = fixture(json!({}));
    assert!(
        !f.config.approvals_enabled,
        "a turn must not be able to ask for a wider tool list in a config that never said so"
    );
    assert!(f.config.approval_grant_ceiling.is_empty());
    assert_eq!(f.config.approval_expire_seconds, 1800.0);
    assert_eq!(f.config.approval_max_open, 5);
    assert_eq!(f.config.approval_max_open_per_contact, 2);
}

#[test]
fn the_approvals_block_is_read() {
    let f = fixture(json!({"approvals": {
        "enabled": true,
        "grant": ["bash", "edit"],
        "expire_seconds": 90,
        "max_open": 9,
        "max_per_contact": 4,
        "denied_text": "nope",
        "name_tools_in_refusal": true
    }}));
    assert!(f.config.approvals_enabled);
    assert_eq!(
        f.config.approval_grant_ceiling,
        vec!["bash".to_string(), "edit".to_string()]
    );
    assert_eq!(f.config.approval_expire_seconds, 90.0);
    assert_eq!(f.config.approval_max_open, 9);
    assert_eq!(f.config.approval_max_open_per_contact, 4);
    assert_eq!(f.config.approval_denied_text, "nope");
    assert!(f.config.approval_name_tools_in_refusal);
}

/// An invalid config is loaded through `from_value` directly: the `fixture` helper asserts the config
/// it writes is valid, which is right for every other test and wrong for one about invalidity.
fn approvals_config(
    overrides: serde_json::Value,
) -> Result<imessage_bridge::config::Config, imessage_bridge::Error> {
    let mut raw = json!({
        "identifier": "com.example.bridge-test",
        "chat_database": "/tmp/chat.db",
        "contacts": support::contacts(),
        "approvals": {"enabled": true, "grant": ["bash"]},
    });
    if let (Some(base), Some(extra)) = (raw.as_object_mut(), overrides.as_object()) {
        for (key, value) in extra {
            // One level deep, so `{"approvals": {"grant": []}}` keeps the `enabled` from the base
            // rather than quietly dropping the rest of the block — which would make the test assert
            // about a config nobody would ever write.
            match (base.get_mut(key), value) {
                (Some(serde_json::Value::Object(here)), serde_json::Value::Object(there)) => {
                    for (inner, value) in there {
                        here.insert(inner.clone(), value.clone());
                    }
                }
                _ => {
                    base.insert(key.clone(), value.clone());
                }
            }
        }
    }
    imessage_bridge::config::Config::from_value(
        raw,
        "/tmp/imessage-bridge-approvals.json".to_string(),
    )
}

fn approvals_error(overrides: serde_json::Value) -> String {
    approvals_config(overrides)
        .expect_err("this config is meant to be refused")
        .to_string()
}

#[test]
fn on_without_a_grant_list_is_a_config_error() {
    // The feature does nothing with an empty list, and a bridge that silently does nothing is how
    // somebody ends up waiting for an approval question that was never asked.
    let error = approvals_error(json!({"approvals": {"enabled": true, "grant": []}}));
    assert!(
        error.contains("approvals.grant"),
        "{error} should name the key"
    );
}

#[test]
fn a_grant_entry_has_to_look_like_a_tool_name() {
    for bad in [
        "Bash",
        "run this",
        "/bin/bash",
        "-c",
        "1234",
        "",
        "bash;echo",
    ] {
        let error = approvals_error(json!({"approvals": {"grant": [bad]}}));
        assert!(
            error.contains("approvals.grant"),
            "{error} should name the key for {bad:?}"
        );
    }
    // What a tool is actually called in the harness.
    approvals_ok(json!({"approvals": {"grant": ["bash", "read", "web-fetch", "edit_file"]}}));
}

#[test]
fn approvals_need_somebody_to_ask() {
    let error = approvals_error(json!({"contacts": [], "approvals": {"grant": ["bash"]}}));
    assert!(
        error.contains("operator"),
        "{error} should say what is missing"
    );
}

fn approvals_ok(overrides: serde_json::Value) {
    approvals_config(overrides).expect("this config is meant to load");
}

#[test]
fn the_expiry_window_and_caps_are_clamped_not_trusted() {
    let f = fixture(json!({"approvals": {
        "enabled": true,
        "grant": ["bash"],
        "expire_seconds": 1,
        "max_open": 10_000,
        "max_per_contact": 10_000
    }}));
    assert_eq!(
        f.config.approval_expire_seconds, 60.0,
        "a one-second window is a typo"
    );
    assert_eq!(f.config.approval_max_open, 25);
    assert_eq!(f.config.approval_max_open_per_contact, 10);
}

#[test]
fn the_published_example_ships_approvals_off_and_narrow() {
    // This is the file a fresh clone copies, so it is the shape of the feature most people meet
    // first. Off: an approval path that widens a tool list should not be on until somebody reads
    // about it. Narrow: `grant` names exactly one tool, so copying the example does not hand out a
    // shell to whoever has the phone number.
    let published =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.json"))
            .expect("config.example.json");
    let parsed: serde_json::Value =
        serde_json::from_str(&published).expect("config.example.json is valid json");
    let approvals = &parsed["approvals"];
    assert_eq!(
        approvals["enabled"].as_bool(),
        Some(false),
        "the shipped example must not switch approvals on"
    );
    assert_eq!(approvals["grant"].as_array().map(|v| v.len()), Some(1));
    assert_eq!(approvals["grant"][0], json!("bash"));
    assert_eq!(approvals["expire_seconds"].as_i64(), Some(1800));
    // And the example is the README's: a key renamed in one and not the other is a documentation bug
    // that only shows up when somebody follows the docs and nothing happens.
    let readme =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md")).expect("README");
    for key in [
        "enabled",
        "grant",
        "expire_seconds",
        "max_open",
        "max_per_contact",
    ] {
        assert!(
            approvals.get(key).is_some(),
            "approvals.{key} is in the README table but not the example"
        );
        assert!(readme.contains(key), "README lost the {key} row");
    }
}

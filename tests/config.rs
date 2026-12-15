//! Porting notes: this file mirrors the Python suite's `tests/test_config.py`.
mod support;

use imessage_bridge::config::{Config, TAPBACKS, handle_key, slugify};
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

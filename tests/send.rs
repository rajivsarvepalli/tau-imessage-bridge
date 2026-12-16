//! The outbound layer's failure modes. A stalled permission dialog must not be a crash, and a
//! reply must never half-send.
//!
//! Ported from the Python suite's `tests/test_send.py`.

mod support;

use imessage_bridge::send::{Messenger, explain};
use serde_json::json;
use std::sync::Arc;
use support::{FRIEND_CHAT, Scripted, TempDir, fixture, messenger, messenger_without_helper};

#[test]
fn apple_error_codes_are_translated_to_a_setting_to_click() {
    for (stderr, needle) in [
        ("osascript: error: -1743", "Automation"),
        (
            "execution error: The variable guid is not defined. (-2753)",
            "Automation",
        ),
        ("kAEReceiveErrorHandler (-1712)", "dialog"),
        ("(-25211)", "Accessibility"),
        ("(-1728)", "conversation"),
    ] {
        assert!(
            explain(stderr).contains(needle),
            "{stderr:?} should mention {needle:?}: {}",
            explain(stderr)
        );
    }
}

#[test]
fn unrecognized_output_is_passed_through_trimmed() {
    assert_eq!(explain("  some   odd  failure\n"), "some odd failure");
}

#[test]
fn empty_text_never_reaches_messages() {
    let dir = TempDir::new("send-empty");
    let runner = Scripted::answering("");
    let messenger = messenger(&dir, Arc::clone(&runner));
    for blank in ["   ", "\n\n", ""] {
        let outcome = messenger.send_text(FRIEND_CHAT, blank, "", 60.0);
        assert!(!outcome.ok, "{blank:?} was sent");
        assert_eq!(outcome.detail, "nothing to send");
    }
    assert!(runner.calls().is_empty(), "nothing should have been run");
}

#[test]
fn a_stall_becomes_a_failed_outcome() {
    let dir = TempDir::new("send-stall");
    let runner = Scripted::failing(124, "no answer in 60s");
    let messenger = messenger(&dir, Arc::clone(&runner));
    let outcome = messenger.send_text(FRIEND_CHAT, "hello", "", 60.0);
    assert!(!outcome.ok);
    assert!(outcome.detail.contains("no answer"), "{}", outcome.detail);
}

#[test]
fn a_denied_automation_grant_says_what_to_click() {
    let dir = TempDir::new("send-denied");
    let runner = Scripted::failing(1, "osascript: error: -1743");
    let messenger = messenger(&dir, Arc::clone(&runner));
    let outcome = messenger.send_text(FRIEND_CHAT, "hello", "", 60.0);
    assert!(!outcome.ok);
    assert!(outcome.detail.contains("Automation"), "{}", outcome.detail);
}

#[test]
fn the_message_travels_in_a_file_and_the_file_is_cleaned_up() {
    let dir = TempDir::new("send-file");
    let runner = Scripted::answering("chat:iMessage;-;+15551234567");
    let seen: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let captured = Arc::clone(&seen);
    runner.with_hook(move |argv: &[String]| {
        if let Some(path) = argv.get(3) {
            let body =
                std::fs::read_to_string(path).expect("the body file exists while osascript runs");
            *captured.lock().unwrap() = Some(body);
        }
    });
    let messenger = messenger(&dir, Arc::clone(&runner));
    let outcome = messenger.send_text(
        FRIEND_CHAT,
        "He said \"hi\"\n\nand 👍",
        "+15551234567",
        60.0,
    );
    assert!(outcome.ok, "{}", outcome.detail);
    assert_eq!(
        seen.lock().unwrap().as_deref(),
        Some("He said \"hi\"\n\nand 👍"),
        "quotes, newlines and emoji must survive the round trip through a file"
    );
    let argv = runner.last();
    assert!(argv[1].ends_with("send.applescript"), "{argv:?}");
    assert_eq!(argv[2], FRIEND_CHAT);
    assert_eq!(argv[4], "+15551234567");
    assert_eq!(
        argv[5], "55",
        "the AppleScript gives up five seconds before we do"
    );
    assert!(
        !std::path::Path::new(&argv[3]).exists(),
        "the temp file must not linger with message text in it"
    );
}

#[test]
fn a_missing_script_is_a_plain_failure() {
    let dir = TempDir::new("send-noscript");
    let runner = Scripted::answering("");
    let messenger = Messenger::with_runner(
        dir.join("nowhere").to_string_lossy(),
        dir.join("no-ibreact").to_string_lossy(),
        dir.join("osascript").to_string_lossy(),
        runner,
    );
    let outcome = messenger.send_text("chat", "text", "", 60.0);
    assert!(!outcome.ok);
    assert!(
        outcome.detail.contains("missing AppleScript"),
        "{}",
        outcome.detail
    );
}

#[test]
fn a_thread_messages_does_not_know_is_reported() {
    let dir = TempDir::new("send-unknown-thread");
    let runner = Scripted::failing(1, "(-1728)");
    let messenger = messenger(&dir, Arc::clone(&runner));
    let outcome = messenger.thread_exists("iMessage;-;+15550009999", 20.0);
    assert!(!outcome.ok);
    assert!(
        outcome.detail.contains("conversation"),
        "{}",
        outcome.detail
    );
}

#[test]
fn open_thread_reports_both_steps() {
    let dir = TempDir::new("send-open");
    let runner = Scripted::answering("chat known to Messages");
    let messenger = messenger(&dir, Arc::clone(&runner));
    let outcome = messenger.open_thread(FRIEND_CHAT, "+15551234567", 20.0);
    assert!(outcome.ok, "{}", outcome.detail);
    assert!(
        outcome.detail.contains("chat known to Messages"),
        "{}",
        outcome.detail
    );
    assert!(outcome.detail.contains("imessage://"), "{}", outcome.detail);
    assert_eq!(
        runner.calls().len(),
        2,
        "one AppleEvent, then the URL scheme"
    );
}

// -- reactions ------------------------------------------------------------

#[test]
fn no_helper_means_no_reaction() {
    let dir = TempDir::new("react-nohelper");
    let runner = Scripted::answering("");
    let messenger = messenger_without_helper(&dir, Arc::clone(&runner));
    let outcome = messenger.react(FRIEND_CHAT, "like", "hi", false, "", 25.0);
    assert!(!outcome.ok);
    assert!(
        outcome.detail.contains("build-react.sh"),
        "{}",
        outcome.detail
    );
    assert!(!messenger.probe_reactions(20.0).ok);
    assert!(runner.calls().is_empty(), "the helper was never run");
}

#[test]
fn a_thread_that_cannot_be_opened_is_reported_before_the_helper_runs() {
    let dir = TempDir::new("react-closed");
    let runner = Scripted::failing(1, "(-1743) Automation denied");
    let messenger = messenger(&dir, Arc::clone(&runner));
    let outcome = messenger.react(FRIEND_CHAT, "like", "hi", true, "", 25.0);
    assert!(!outcome.ok);
    assert!(
        outcome.detail.contains("could not open thread"),
        "{}",
        outcome.detail
    );
    let called_helper = runner
        .calls()
        .iter()
        .any(|argv| argv.iter().any(|a| a == "--tapback"));
    assert!(
        !called_helper,
        "the helper must not run against the wrong window"
    );
}

#[test]
fn the_helper_is_named_by_config_not_baked_in() {
    let f = fixture(json!({"helpers": {"reaction_binary": "/tmp/somewhere/ibreact"}}));
    assert!(f.config.reaction_binary.ends_with("/tmp/somewhere/ibreact"));
    // With nothing at that path there is no helper, and the daemon says so instead of guessing.
    let messenger = Messenger::from_config(&f.config);
    assert_eq!(messenger.reaction_helper(), None);
}

#[test]
fn the_outline_goes_to_a_file_and_the_answer_holds_the_path() {
    // A window outline runs to hundreds of lines: state.json gets where it is, not what it says.
    let dir = TempDir::new("dump");
    let runner: Arc<Scripted> = Arc::new(Scripted::default());
    // Answer each pass with its own body, which means the stub writes its own reply.
    let inner = Arc::clone(&runner);
    runner.with_hook(move |argv: &[String]| {
        let body = if argv.last().map(String::as_str) == Some("--tree") {
            "AXGroup TranscriptCollectionView Messages".to_string()
        } else {
            "newest bubble: hi there".to_string()
        };
        *inner.stdout.lock().unwrap() = body;
    });
    let messenger = messenger(&dir, Arc::clone(&runner));
    let outcome = messenger.describe_reactions(&dir.path_str(), "like", None, 25.0, 1200);
    assert!(outcome.ok, "{}", outcome.detail);
    assert!(outcome.detail.contains("ax-dump.txt"), "{}", outcome.detail);
    let calls = runner.calls();
    assert_eq!(
        calls
            .iter()
            .map(|argv| argv.last().cloned().unwrap_or_default())
            .collect::<Vec<_>>(),
        vec!["--tree".to_string(), "like".to_string()],
        "the outline first, then one press and hold"
    );
    let body = std::fs::read_to_string(dir.join("ax-dump.txt")).expect("the dump was written");
    assert!(body.contains("TranscriptCollectionView"), "{body}");
    assert!(body.contains("newest bubble: hi there"), "{body}");
}

#[test]
fn a_helper_that_sees_nothing_fails_rather_than_writing_an_empty_file() {
    // Exit 4 is Messages not running. Leaving a stale ax-dump.txt behind would read as a result.
    let dir = TempDir::new("dump-fail");
    let runner = Scripted::failing(4, "Messages is not running");
    let messenger = messenger(&dir, Arc::clone(&runner));
    let outcome = messenger.describe_reactions(&dir.path_str(), "like", None, 25.0, 1200);
    assert!(!outcome.ok);
    assert!(
        outcome.detail.contains("could not see Messages"),
        "{}",
        outcome.detail
    );
    assert!(
        !dir.join("ax-dump.txt").exists(),
        "no outline, no file to misread"
    );
}

#[test]
fn no_helper_means_no_outline() {
    let dir = TempDir::new("dump-nohelper");
    let runner = Scripted::answering("");
    let messenger = messenger_without_helper(&dir, runner);
    let outcome = messenger.describe_reactions(&dir.path_str(), "like", None, 25.0, 1200);
    assert!(!outcome.ok);
    assert!(
        outcome.detail.contains("build-react.sh"),
        "{}",
        outcome.detail
    );
}

#[test]
fn a_drill_walks_the_named_menu() {
    let dir = TempDir::new("dump-drill");
    let runner = Scripted::answering("Tapback Details > Add Emoji as Tapback");
    let messenger = messenger(&dir, Arc::clone(&runner));
    let menu = vec![
        "Tapback Details".to_string(),
        "Add Emoji as Tapback".to_string(),
    ];
    let outcome = messenger.describe_reactions(&dir.path_str(), "like", Some(&menu), 25.0, 1200);
    assert!(outcome.ok, "{}", outcome.detail);
    let calls = runner.calls();
    assert_eq!(
        calls.len(),
        1,
        "a drill is one pass, not an outline plus a press"
    );
    assert_eq!(calls[0][1], "--drill");
    assert_eq!(calls[0][2], "Tapback Details|Add Emoji as Tapback");
    let body = std::fs::read_to_string(dir.join("ax-dump.txt")).expect("the drill was written");
    assert!(
        body.contains("via Tapback Details > Add Emoji as Tapback"),
        "{body}"
    );
}

#[test]
fn typing_pulses_are_reported_honestly() {
    let dir = TempDir::new("typing");
    let runner = Scripted::answering("composer pulsed once");
    let messenger = messenger(&dir, Arc::clone(&runner));
    let outcome = messenger.typing_hint(3, 8.0);
    assert!(outcome.ok);
    let argv = runner.last();
    assert_eq!(argv[1], "--typing");
    assert_eq!(argv[3], "3");
}

#[test]
fn a_refused_tap_is_not_an_error_worth_retrying() {
    // The helper exits 2 when the composer already holds text: pulsing then would type into the
    // operator's own draft.
    let dir = TempDir::new("typing-refused");
    let runner = Scripted::failing(2, "composer has text, leaving it alone");
    let messenger = messenger(&dir, runner);
    let outcome = messenger.typing_hint(1, 8.0);
    assert!(!outcome.ok);
    assert!(
        outcome.detail.contains("composer has text"),
        "{}",
        outcome.detail
    );
}

#[test]
fn raising_a_thread_needs_a_handle() {
    let dir = TempDir::new("raise");
    let runner = Scripted::answering("");
    let messenger = messenger(&dir, Arc::clone(&runner));
    let outcome = messenger.raise_thread("");
    assert!(!outcome.ok);
    assert_eq!(outcome.detail, "no handle to focus");
    assert!(runner.calls().is_empty());
}

// -- sending a file -------------------------------------------------------

#[test]
fn an_attachment_is_sent_the_way_messages_expects() {
    let dir = TempDir::new("attach");
    let runner = Scripted::answering("chat:iMessage;-;+15551234567");
    let messenger = messenger(&dir, Arc::clone(&runner));
    let outcome = messenger.send_file(
        "iMessage;-;+15551234567",
        "/tmp/work/1555/chart.png",
        "+15551234567",
        120.0,
    );
    assert!(outcome.ok, "{}", outcome.detail);
    assert_eq!(outcome.detail, "chat:iMessage;-;+15551234567");
    let argv = runner.last();
    assert_eq!(argv[0], dir.join("osascript").to_string_lossy());
    assert!(
        argv[1].ends_with("attach.applescript"),
        "a file goes through its own script: {argv:?}"
    );
    assert_eq!(argv[2], "iMessage;-;+15551234567");
    assert_eq!(
        argv[3], "/tmp/work/1555/chart.png",
        "the path is an argument, not a temp file"
    );
    assert_eq!(argv[4], "+15551234567");
}

#[test]
fn an_attachment_failure_is_explained_not_swallowed() {
    let dir = TempDir::new("attach-fail");
    let runner = Scripted::failing(1, "\n-1743\n");
    let messenger = messenger(&dir, Arc::clone(&runner));
    let outcome = messenger.send_file("chat", "/tmp/a.png", "+1", 60.0);
    assert!(!outcome.ok);
    assert!(outcome.detail.contains("Automation"), "{}", outcome.detail);
}

#[test]
fn an_empty_path_is_nothing_to_attach() {
    let dir = TempDir::new("attach-empty");
    let runner = Scripted::answering("x");
    let messenger = messenger(&dir, Arc::clone(&runner));
    let outcome = messenger.send_file("chat", "   ", "+1", 60.0);
    assert!(!outcome.ok);
    assert_eq!(outcome.detail, "nothing to attach");
    assert!(runner.calls().is_empty(), "it ran osascript anyway");
}

#[test]
fn a_missing_attach_script_is_reported() {
    let dir = TempDir::new("attach-noscript");
    let runner = Scripted::answering("x");
    let messenger = imessage_bridge::send::Messenger::with_runner(
        dir.join("no-applescript").to_string_lossy(),
        dir.join("ibreact").to_string_lossy(),
        "/usr/bin/true".to_string(),
        runner,
    );
    let outcome = messenger.send_file("chat", "/tmp/a.png", "+1", 60.0);
    assert!(!outcome.ok);
    assert!(
        outcome.detail.contains("attach.applescript"),
        "{}",
        outcome.detail
    );
}

// -- a group reply never becomes a private message ---------------------------

#[test]
fn a_group_send_has_no_participant_fallback() {
    // `send.applescript` falls back to `send … to participant` when the chat id is unknown. In a
    // group that would deliver the reply as a DM to whoever spoke last, which is neither what was
    // asked nor what anybody in the room expects. Failing the send is the correct outcome.
    let group = "iMessage;+;chat9876543210";
    let private = "iMessage;-;+15551234567";
    let messenger = imessage_bridge::send::Messenger::new("/tmp/scripts", "/usr/bin/osascript");
    let argv = messenger.send_text_argv(
        "send.applescript",
        group,
        "/tmp/body.txt",
        "+15551234567",
        30.0,
    );
    assert_eq!(
        argv[4], "",
        "a group must not fall back to a handle: {argv:?}"
    );
    let argv = messenger.send_text_argv(
        "send.applescript",
        private,
        "/tmp/body.txt",
        "+15551234567",
        30.0,
    );
    assert_eq!(
        argv[4], "+15551234567",
        "a 1:1 keeps the fallback that has always worked"
    );
    let argv = imessage_bridge::send::Messenger::new("/tmp/scripts", "/usr/bin/osascript")
        .send_file_argv(
            "attach.applescript",
            group,
            "/tmp/a.png",
            "+15551234567",
            30.0,
        );
    assert_eq!(
        argv[4], "",
        "an attachment into a group obeys the same rule"
    );
}

#[test]
fn the_fallback_rule_is_one_function_and_reads_the_guid_shape() {
    use imessage_bridge::send::Messenger;
    assert_eq!(Messenger::fallback_handle("iMessage;+;chat1", "+1555"), "");
    assert_eq!(
        Messenger::fallback_handle("SMS;-;+15551234567", "+1555"),
        "+1555"
    );
    assert_eq!(Messenger::fallback_handle("", "+1555"), "+1555");
}

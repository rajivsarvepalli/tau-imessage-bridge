//! `doctor`, the grant helper, and attachment preparation.
//!
//! Ported from the Python suite's `tests/test_doctor.py` and `tests/test_grant.py`, with the
//! media rules that used to be asserted only through the daemon given their own tests.

mod support;

use imessage_bridge::agent::Subprocess;
use imessage_bridge::doctor::{self, Check};
use imessage_bridge::grant;
use imessage_bridge::media;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use support::{
    FakeDatabase, FakeHarness, RecordingDelivery, TempDir, fixture, messenger_without_helper,
};

// -- doctor ---------------------------------------------------------------

#[test]
fn an_unreadable_database_points_at_full_disk_access() {
    let f = fixture(json!({}));
    let check = doctor::check_database(&f.config);
    assert!(!check.ok);
    assert!(
        check.fix.contains("Full Disk Access"),
        "the fix must name the setting: {}",
        check.fix
    );
}

#[test]
fn a_readable_database_reports_counts() {
    let mut fake = FakeDatabase::new();
    fake.chat("+15551234567", "", "", 1);
    fake.inbound("iMessage;-;+15551234567", "+15551234567", "hi");
    let f = fixture_with_db_and(&fake);
    let check = doctor::check_database(&f.config);
    assert!(check.ok, "{}", check.detail);
    assert!(check.detail.contains("1 messages"), "{}", check.detail);
}

fn fixture_with_db_and(fake: &FakeDatabase) -> support::Fixture {
    fixture_with_db(json!({}), &fake.path)
}

use support::fixture_with_db;

#[test]
fn no_contacts_is_a_failure_with_a_fix() {
    let f = fixture(json!({"contacts": []}));
    let check = doctor::check_allowlist(&f.config);
    assert!(!check.ok);
    assert!(check.fix.contains("config.json"), "{}", check.fix);
}

#[test]
fn a_missing_harness_binary_is_reported_not_raised() {
    let f = fixture(json!({"agent": {"binary": "no-such-thing-here"}}));
    let harness = FakeHarness::new("tau 0.5.0");
    let check = doctor::check_binary(&f.config, &harness);
    assert!(!check.ok);
    assert!(
        (check.detail.clone() + &check.fix).contains("PATH"),
        "{} / {}",
        check.detail,
        check.fix
    );
}

#[test]
fn the_work_root_must_be_writable() {
    let f = fixture(json!({"agent": {"work_root": "/dev/null/nope"}}));
    assert!(!doctor::check_work_root(&f.config).ok);
}

#[test]
fn a_missing_rules_file_is_a_failure() {
    let f = fixture(json!({"agent": {"rules_file": "/tmp/not-there-bridge.md"}}));
    assert!(!doctor::check_rules(&f.config).ok);
}

#[test]
fn the_ack_check_is_offline_and_explains_the_pick() {
    let f = fixture(json!({}));
    let check = doctor::check_ack(&f.config);
    assert!(check.ok);
    assert!(check.detail.contains("read as"), "{}", check.detail);
}

#[test]
fn a_missing_reaction_helper_names_the_build_step() {
    let dir = TempDir::new("doctor-helper");
    let messenger = messenger_without_helper(&dir, support::Scripted::answering(""));
    let check = doctor::check_reactions(&messenger);
    assert!(!check.ok);
    assert!(check.fix.contains("build-react.sh"), "{}", check.fix);
}

#[test]
fn the_pause_check_only_warns() {
    let f = fixture(json!({}));
    std::fs::create_dir_all(&f.config.state_dir).expect("state dir");
    imessage_bridge::state::write_pause(
        &Path::new(&f.config.state_dir)
            .join("PAUSE")
            .to_string_lossy(),
        0.0,
    )
    .expect("pause");
    let check = doctor::check_pause(&f.config);
    assert!(check.passed(), "being disarmed is not a broken install");
    assert!(!check.ok);
}

#[test]
fn identity_refuses_a_bundle_that_is_not_there() {
    let f = fixture(json!({}));
    let check = doctor::check_identity(&f.config);
    assert!(!check.ok);
    assert!(check.fix.contains("install.sh"), "{}", check.fix);
}

#[test]
fn bundle_identity_is_stable_for_the_same_bytes_and_moves_for_different_ones() {
    // The whole point: a rebuild changes the code identity, and every TCC grant goes with it.
    let dir = TempDir::new("bundle");
    let app = dir.join("Bridge.app");
    let macos = app.join("Contents/MacOS");
    std::fs::create_dir_all(&macos).expect("bundle layout");
    std::fs::write(app.join("Contents/Info.plist"), b"plist one").expect("plist");
    std::fs::write(macos.join("ibridge"), b"binary one").expect("launcher");
    let first = doctor::bundle_identity(&app.to_string_lossy());
    assert_eq!(first, doctor::bundle_identity(&app.to_string_lossy()));
    std::fs::write(macos.join("ibridge"), b"binary two").expect("rebuild the launcher");
    assert_ne!(first, doctor::bundle_identity(&app.to_string_lossy()));
    assert_eq!(doctor::bundle_identity("/no/such.app"), "");
}

#[test]
fn a_recording_transport_answers_the_probe_checks() {
    // `/bin/echo` stands in for the harness: it exists, so `check_binary` gets as far as running
    // `--version`, which is what this asserts.
    let f = fixture(json!({"agent": {"binary": "/bin/echo"}}));
    let delivery = RecordingDelivery::new();
    let harness = FakeHarness::new("tau 0.5.0");
    let checks = doctor::run(&f.config, &*delivery, &harness, true);
    let names: Vec<&str> = checks.iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains(&"automation"), "{names:?}");
    assert!(names.contains(&"tapbacks"));
    assert!(names.contains(&"chat.db"));
    // The harness check runs `--version` through whatever was handed in.
    let harness_check = checks.iter().find(|c| c.name == "harness").expect("one");
    assert!(harness_check.ok, "{}", harness_check.detail);
}

#[test]
fn a_guarded_environment_says_the_harness_could_not_be_run() {
    // `/bin/echo` stands in for a harness that *is* installed, so the check reaches the point of
    // running it — and `Subprocess`, the real runner, is refused while the guard is up.
    if !imessage_bridge::exec::guarded() {
        eprintln!("skipped: this asserts the guard refusing a real binary; run scripts/test.sh");
        return;
    }
    let f = fixture(json!({"agent": {"binary": "/bin/echo"}}));
    let check = doctor::check_binary(&f.config, &Subprocess);
    assert!(!check.ok);
    assert!(check.detail.contains("test guard"), "{}", check.detail);
}

#[test]
fn render_and_rollup() {
    let checks = vec![
        Check::new("a", true, "fine"),
        Check::new("a", false, "nope").with_fix("do this"),
    ];
    let rendered = doctor::render(&checks);
    assert!(rendered.contains("[ok  ] a"), "{rendered}");
    assert!(rendered.contains("fix: do this"), "{rendered}");
    assert!(!doctor::all_passed(&checks));
}

#[test]
fn a_warn_only_check_does_not_fail_the_rollup_but_still_prints_its_advice() {
    let check = Check::warn("a", false, "meh").with_fix("do the other thing");
    let checks = vec![check.clone()];
    assert!(doctor::all_passed(&checks), "a warning is not a failure");
    let rendered = doctor::render(&checks);
    assert!(rendered.contains("[warn]"), "{rendered}");
    assert!(
        rendered.contains("fix: do the other thing"),
        "advice on a warning was unreachable: {rendered}"
    );
}

#[test]
fn the_permission_recipe_lists_all_three_in_order() {
    let names: Vec<String> = doctor::permission_recipe("com.example.bridge")
        .into_iter()
        .map(|(title, _where, _why)| title)
        .collect();
    assert_eq!(
        names,
        vec![
            "Full Disk Access".to_string(),
            "Automation".to_string(),
            "Accessibility".to_string()
        ]
    );
}

// -- grant ----------------------------------------------------------------

#[test]
fn automation_ok_is_reported_as_a_chat_count() {
    let dir = TempDir::new("grant-automation");
    let runner = support::Scripted::answering("a, b, c\n");
    let messenger = support::messenger(&dir, Arc::clone(&runner));
    let (ok, detail) = grant::ask_automation(&messenger, 60.0);
    assert!(ok, "{detail}");
    assert!(detail.contains("3 chat names"), "{detail}");
}

#[test]
fn a_denied_grant_keeps_the_setting_it_names() {
    let dir = TempDir::new("grant-denied");
    let runner = support::Scripted::failing(1, "Not authorized. (-1743)");
    let messenger = support::messenger(&dir, runner);
    let (ok, detail) = grant::ask_automation(&messenger, 60.0);
    assert!(!ok);
    assert!(detail.contains("Automation"), "{detail}");
}

#[test]
fn accessibility_without_the_helper_names_the_build_step() {
    let dir = TempDir::new("grant-noaccess");
    let messenger = messenger_without_helper(&dir, support::Scripted::answering(""));
    let (ok, detail) = grant::ask_accessibility(&messenger);
    assert!(!ok);
    assert!(detail.contains("build-react.sh"), "{detail}");
}

#[test]
fn full_disk_access_is_checked_and_has_its_own_pane() {
    assert!(grant::panes("read").is_some());
    assert!(grant::panes("read").unwrap().contains("Privacy_AllFiles"));
    let dir = TempDir::new("grant-read");
    let blocked = dir.join("blocked.db");
    std::fs::write(&blocked, b"").expect("write the file");
    let f = fixture_with_db(json!({}), &blocked.to_string_lossy());
    let (ok, detail) = grant::ask_read(&f.config);
    assert!(!ok, "an empty file is not a database");
    assert!(detail.contains("Full Disk Access"), "{detail}");
}

#[test]
fn opening_a_pane_only_understands_known_panes() {
    assert!(grant::panes("icloud").is_none());
    assert!(
        grant::pane_command("nonsense").is_none(),
        "a typo opens nothing"
    );
    let argv = grant::pane_command("automation").expect("a known pane");
    assert!(argv[1].contains("Privacy_AppleEvents"), "{argv:?}");
}

#[test]
fn run_writes_its_answer_where_status_can_find_it() {
    let mut fake = FakeDatabase::new();
    fake.chat("+15551234567", "", "", 1);
    let f = fixture_with_db(json!({}), &fake.path);
    let delivery = RecordingDelivery::new();
    delivery.deny_automation();
    let results = grant::run(&f.config, &*delivery);
    let names: Vec<&str> = results
        .iter()
        .map(|(name, _ok, _detail)| name.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["read", "automation", "accessibility"],
        "{names:?}"
    );
    assert_eq!(
        results.iter().map(|(_n, ok, _d)| *ok).collect::<Vec<_>>(),
        vec![true, false, false]
    );
    let report = std::fs::read_to_string(Path::new(&f.config.log_dir).join("grant.txt"))
        .expect("grant.txt records the attempt");
    assert!(
        report.contains("authorization") || report.contains("readable"),
        "{report}"
    );
    let tail = grant::last_report(&f.config);
    assert!(tail.iter().any(|line| line.contains("NO")), "{tail:?}");
}

// -- media ----------------------------------------------------------------

#[test]
fn a_plain_file_passes_through_unchanged() {
    let dir = TempDir::new("media");
    let path = dir.join("note.txt");
    std::fs::write(&path, b"hello").expect("write");
    let prepared = media::prepare(
        &[path.to_string_lossy().into_owned()],
        &dir.path_str(),
        1024,
    );
    assert_eq!(prepared.len(), 1);
    assert_eq!(prepared[0].0, path.to_string_lossy());
    assert_eq!(prepared[0].1.as_deref(), Some("txt file"));
}

#[test]
fn a_missing_file_is_reported_not_dropped() {
    let dir = TempDir::new("media");
    let prepared = media::prepare(
        &["/no/such/photo.jpg".to_string()],
        &dir.path_str(),
        1024 * 1024,
    );
    assert_eq!(prepared[0].1.as_deref(), Some("missing"));
}

#[test]
fn a_file_over_the_limit_is_listed_but_not_copied() {
    let dir = TempDir::new("media");
    let path = dir.join("big.pdf");
    std::fs::write(&path, vec![0u8; 4096]).expect("write");
    let prepared = media::prepare(
        &[path.to_string_lossy().into_owned()],
        &dir.path_str(),
        1024,
    );
    let note = prepared[0].1.clone().unwrap_or_default();
    assert!(note.contains("too big to open here"), "{note}");
    assert!(note.contains("0.0 MB"), "{note}");
}

#[test]
fn kinds_name_what_the_agent_can_open() {
    assert_eq!(media::kind("/tmp/a.HEIC"), "file");
    assert_eq!(media::kind("/tmp/a.png"), "image");
    assert_eq!(media::kind("/tmp/a.pdf"), "pdf");
    assert_eq!(media::kind("/tmp/a.md"), "textish");
    assert_eq!(media::kind("/tmp/a.m4a"), "audio");
}

#[test]
fn the_convertible_list_is_what_sips_can_read() {
    assert!(media::CONVERTIBLE.contains(&".heic"));
    assert!(media::READABLE.contains(&".pdf"));
}

#[test]
fn doctor_prints_the_log_caps_so_nobody_surprises_themselves() {
    let f = fixture(json!({"logging": {"level": "warn", "max_mb": 1, "keep_days": 3}}));
    let check = doctor::check_logging(&f.config);
    assert!(check.ok, "{}", check.detail);
    assert!(check.detail.contains("level warn"), "{}", check.detail);
    assert!(check.detail.contains("rolls at 1 MB"), "{}", check.detail);
    assert!(check.detail.contains("keeps 3d"), "{}", check.detail);
    assert!(check.detail.contains(&f.config.log_dir), "{}", check.detail);
}

#[test]
fn a_huge_log_directory_is_a_warning_not_a_failure() {
    // The default root is scratch space and the caps are small; a directory in the hundreds of
    // megabytes means somebody pointed logging.dir at something permanent and forgot about it.
    let f = fixture(json!({"logging": {"max_mb": 0, "keep_days": 0}}));
    std::fs::create_dir_all(&f.config.log_dir).expect("the log dir");
    std::fs::write(
        std::path::Path::new(&f.config.log_dir).join(imessage_bridge::logging::ACTIVE_LOG),
        vec![b'x'; 2 * 1024 * 1024],
    )
    .expect("write a big log");
    let check = doctor::check_logging(&f.config);
    assert!(check.ok, "inside the caps is fine: {}", check.detail);
    // Inside the caps is not a warning: this is the default shape, a couple of megabytes in a
    // directory the OS reclaims.
    let inside = imessage_bridge::logging::disk_used(&f.config.log_dir);
    assert!(inside >= 2 * 1024 * 1024, "{inside}");
    assert!(
        check.detail.contains("never rolls on size"),
        "{}",
        check.detail
    );

    let big = fixture(json!({}));
    std::fs::create_dir_all(&big.config.log_dir).expect("dir");
    std::fs::write(
        std::path::Path::new(&big.config.log_dir).join(imessage_bridge::logging::ACTIVE_LOG),
        vec![b'x'; 120 * 1024 * 1024],
    )
    .expect("write a very big log");
    let check = doctor::check_logging(&big.config);
    assert!(
        !check.ok,
        "120 MB is not fine whatever the caps say: {}",
        check.detail
    );
    assert!(
        check.passed(),
        "but it is a warning: a big log breaks nobody's texts"
    );
    // A warning that carries advice has to actually print it.
    let rendered = doctor::render(&[check]);
    assert!(rendered.contains("[warn]"), "{rendered}");
    assert!(rendered.contains("fix:"), "{rendered}");
}

// -- groups -----------------------------------------------------------------

/// `chats()` windows by recency, so a thread the check is meant to find has to have been seen
/// recently. The fake's default stamp is a fixed date in the past.
fn recent() -> support::MessageOptions {
    support::MessageOptions {
        unix_time: imessage_bridge::paths::now(),
        ..Default::default()
    }
}

fn group_config(guid: &str) -> serde_json::Value {
    serde_json::json!({"groups": [{"name": "Standup", "chat_guids": [guid]}]})
}

#[test]
fn no_groups_configured_is_not_a_problem() {
    let f = fixture(json!({}));
    let check = doctor::check_groups(&f.config);
    assert!(check.ok);
    assert!(check.detail.contains("none configured"), "{}", check.detail);
}

#[test]
fn a_group_naming_a_real_thread_checks_out() {
    let mut fake = FakeDatabase::new();
    fake.message(
        "iMessage;+;chat900",
        "+15551234567",
        "standup in 5",
        recent(),
    );
    let f = support::fixture_with_db(group_config("iMessage;+;chat900"), &fake.path);
    let check = doctor::check_groups(&f.config);
    assert!(check.ok, "{}", check.detail);
    assert!(
        check.detail.contains("each matching a thread"),
        "{}",
        check.detail
    );
}

#[test]
fn a_group_naming_no_thread_is_reported_with_the_guid_command() {
    // A pasted-wrong guid otherwise means the bridge is silent in that thread forever, with no error
    // anywhere to explain it.
    let mut fake = FakeDatabase::new();
    fake.message(
        "iMessage;+;chat900",
        "+15551234567",
        "standup in 5",
        recent(),
    );
    let f = support::fixture_with_db(group_config("iMessage;+;chat000"), &fake.path);
    let check = doctor::check_groups(&f.config);
    assert!(!check.ok, "{}", check.detail);
    assert!(check.detail.contains("Standup"), "{}", check.detail);
    assert!(
        check.fix.contains("bridge chats --groups"),
        "the fix must name the command: {}",
        check.fix
    );
}

#[test]
fn an_unreadable_database_does_not_call_every_group_wrong() {
    let f = fixture(group_config("iMessage;+;chat900"));
    let check = doctor::check_groups(&f.config);
    assert!(check.ok, "no store means no opinion: {}", check.detail);
    assert!(check.detail.contains("unchecked"), "{}", check.detail);
}

// -- approvals --------------------------------------------------------------

#[test]
fn approvals_off_says_so_rather_than_looking_broken() {
    let f = fixture(json!({}));
    let check = doctor::check_approvals(&f.config);
    assert!(check.ok);
    assert!(check.detail.contains("off"), "{}", check.detail);
}

#[test]
fn approvals_on_with_nothing_grantable_is_a_failure() {
    // A config that can never grant is worse than one that is off: the operator waits for asks that
    // are refused before anybody sees them. `from_value` refuses to load this, so the check is built
    // from a config emptied in code.
    let mut f = fixture(json!({"approvals": {"enabled": true, "grant": ["bash"]}}));
    f.config.approval_grant_ceiling.clear();
    let check = doctor::check_approvals(&f.config);
    assert!(!check.ok, "{}", check.detail);
    assert!(
        check.fix.contains("approvals.grant"),
        "the fix must name the key: {}",
        check.fix
    );
}

#[test]
fn approvals_on_without_an_operator_is_a_failure() {
    let mut f = fixture(json!({"approvals": {"enabled": true, "grant": ["bash"]}}));
    f.config.contacts.clear();
    let check = doctor::check_approvals(&f.config);
    assert!(!check.ok, "{}", check.detail);
    assert!(check.fix.contains("operator"), "{}", check.fix);
}

#[test]
fn a_working_approvals_setup_reports_what_it_can_grant() {
    let f = fixture(json!({
        "approvals": {"enabled": true, "grant": ["bash", "edit"]},
        "agent": {"tier_tools": {"trusted": ["read", "search"]}}
    }));
    let check = doctor::check_approvals(&f.config);
    assert!(check.ok, "{}", check.detail);
    assert!(check.detail.contains("bash, edit"), "{}", check.detail);
    // The check names where asks go, because "on" is not the question the operator is asking.
    assert!(
        check.detail.contains("Me") && check.detail.contains("asks go to"),
        "{}",
        check.detail
    );
}

#[test]
fn a_contact_that_can_ask_for_nothing_is_pointed_out() {
    // If every tier already holds the grantable tools, the feature is switched on and can never fire.
    // Worth one sentence, because the alternative is an operator wondering why nobody ever asks.
    let f = fixture(json!({
        "approvals": {"enabled": true, "grant": ["read"]},
        "agent": {"tier_tools": {"trusted": ["read", "search"]}}
    }));
    let check = doctor::check_approvals(&f.config);
    assert!(check.ok);
    assert!(
        check.detail.contains("nothing to ask for"),
        "{}",
        check.detail
    );
}

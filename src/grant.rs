//! Ask for the permissions a background job cannot ask for by itself.
//!
//! Automation and Accessibility prompts belong to the process that asks, and a launchd job has no
//! GUI session to put a dialog in — so the request just sits there until it times out, which looks
//! exactly like Messages ignoring you. Run this *as the app*, launched by LaunchServices into the
//! user session, and the dialog appears; either way it writes down what happened, to `grant.txt`.
//!
//! Note `open -n`: while the daemon is running, LaunchServices already considers the bundle up,
//! and a plain `open` activates it and drops the arguments instead of starting this command.

use std::path::Path;

use crate::config::Config;
use crate::db::ChatStore;
use crate::exec;
use crate::send::Delivery;

/// The System Settings panes, by the short name used across the CLI.
pub fn panes(which: &str) -> Option<&'static str> {
    match which {
        "read" => Some("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles"),
        "automation" => {
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_AppleEvents")
        }
        "accessibility" => {
            Some("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        }
        _ => None,
    }
}

/// The first AppleEvent is the one that raises the dialog, so leave room for a human to answer it.
pub const PROMPT_WAIT: f64 = 60.0;

/// Ask Messages for its chat list, which is the AppleEvent that raises the Automation prompt.
///
/// The first AppleEvent is the one that asks, so the default `timeout` leaves room for a human to
/// answer a dialog that a headless job can never show them.
pub fn ask_automation(delivery: &dyn Delivery, timeout: f64) -> (bool, String) {
    delivery.ask_automation(timeout)
}

/// Ask for the Accessibility grant out loud. A transport with no helper says so rather than
/// pretending a dialog appeared.
pub fn ask_accessibility(delivery: &dyn Delivery) -> (bool, String) {
    let outcome = delivery.prompt_accessibility();
    (outcome.ok, outcome.detail)
}

pub fn open_pane(which: &str) {
    let Some(argv) = pane_command(which) else {
        return;
    };
    let _ = exec::run(&argv, 20.0, None);
}

/// The command [`open_pane`] would run, or `None` for a name it does not know. Split out so the
/// "only known panes" rule can be checked without opening anything.
pub fn pane_command(which: &str) -> Option<Vec<String>> {
    Some(vec!["/usr/bin/open".to_string(), panes(which)?.to_string()])
}

/// Full Disk Access, checked here rather than assumed.
///
/// Re-signing the bundle invalidates this grant along with the others, so it has to be part of the
/// same conversation instead of something discovered an hour later.
pub fn ask_read(config: &Config) -> (bool, String) {
    match ChatStore::open(&config.db_path) {
        Ok(store) => {
            let latest = store.latest_rowid();
            drop(store);
            (true, format!("chat.db readable, {latest} messages"))
        }
        Err(exc) => (false, exc.to_string()),
    }
}

/// Ask for every grant, recording each answer. Returns `(name, ok, detail)`.
pub fn run(config: &Config, delivery: &dyn Delivery) -> Vec<(String, bool, String)> {
    let _ = std::fs::create_dir_all(&config.log_dir);
    let report = Path::new(&config.log_dir).join("grant.txt");
    let mut results: Vec<(String, bool, String)> = Vec::new();

    if !delivery.messages_running() {
        let started = delivery.start_messages();
        note(
            &mut results,
            &report,
            "messages",
            started.ok,
            started.detail,
        );
    }
    let (read_ok, read_detail) = ask_read(config);
    note(&mut results, &report, "read", read_ok, read_detail);
    let (automation_ok, automation_detail) = ask_automation(delivery, PROMPT_WAIT);
    note(
        &mut results,
        &report,
        "automation",
        automation_ok,
        automation_detail,
    );
    let (accessibility_ok, accessibility_detail) = ask_accessibility(delivery);
    note(
        &mut results,
        &report,
        "accessibility",
        accessibility_ok,
        accessibility_detail,
    );
    results
}

/// `note` writes the one line that both the operator and `bridge status` read.
fn note(
    results: &mut Vec<(String, bool, String)>,
    report: &Path,
    name: &str,
    ok: bool,
    detail: String,
) {
    results.push((name.to_string(), ok, detail.clone()));
    let line = format!(
        "[{}] {:<14} {:<4} {}",
        chrono::Local::now().format("%H:%M:%S"),
        name,
        if ok { "ok" } else { "NO" },
        detail
    );
    if let Some(parent) = report.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut handle) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(report)
    {
        use std::io::Write;
        let _ = handle.write_all(format!("{line}\n").as_bytes());
    }
    println!("{line}");
}

/// The tail of the last attempt, for `status` to show.
pub fn last_report(config: &Config) -> Vec<String> {
    let report = Path::new(&config.log_dir).join("grant.txt");
    crate::logging::tail(&report.to_string_lossy(), 2)
}

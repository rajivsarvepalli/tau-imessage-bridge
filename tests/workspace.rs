//! The per-thread working directories: sizes, idle ages, and pruning only when told twice.

mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use imessage_bridge::workspace;
use serde_json::json;
use support::{Fixture, fixture};

/// Backdate a file, so "idle for 40 days" is a fixture rather than a sleep.
fn touch(path: &Path, days_ago: f64) {
    let when = SystemTime::now() - Duration::from_secs_f64(days_ago * 86_400.0);
    let handle = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open the file to backdate it");
    handle.set_modified(when).expect("set the file mtime");
}

/// Write a thread directory: `files` files of `size` bytes each, last touched `idle_days` ago.
fn thread(f: &Fixture, name: &str, files: usize, size: usize, idle_days: f64) -> PathBuf {
    let dir = f.dir.join("work").join(name);
    std::fs::create_dir_all(dir.join("sub")).expect("the thread directory");
    for index in 0..files {
        let path = if index == 0 {
            dir.join("report.md")
        } else {
            dir.join(format!("sub/part-{index}.txt"))
        };
        std::fs::write(&path, vec![b'x'; size]).expect("write a file");
        touch(&path, idle_days);
    }
    dir
}

fn work_root(f: &Fixture) -> PathBuf {
    f.dir.join("work")
}

#[test]
fn an_absent_work_root_is_an_empty_list_not_an_error() {
    let f = fixture(json!({}));
    assert!(workspace::entries(&f.config).is_empty());
    assert_eq!(workspace::total_bytes(&f.config), 0);
}

#[test]
fn every_thread_directory_is_listed_with_its_size_and_age() {
    let f = fixture(json!({}));
    thread(&f, "15551234567", 3, 1000, 2.0);
    thread(&f, "lee-example-com", 1, 10, 30.0);
    let rows = workspace::entries(&f.config);
    assert_eq!(rows.len(), 2, "{rows:?}");
    // Longest idle first: the list is read top-down to decide what to delete.
    assert_eq!(rows[0].name, "lee-example-com");
    assert_eq!(rows[0].bytes, 10);
    assert_eq!(rows[1].files, 3);
    assert_eq!(rows[1].bytes, 3000, "the walk counts nested files");
    assert!(
        rows[1].idle_days(imessage_bridge::paths::now()) > 1.5,
        "two days old, not two seconds: {:?}",
        rows[1].idle_seconds
    );
    assert!(rows[0].idle_days(imessage_bridge::paths::now()) > 29.0);
    assert_eq!(workspace::bytes_human(1536), "1.5 KB");
    assert_eq!(rows[1].human_size(), "2.9 KB");
    assert_eq!(workspace::total_bytes(&f.config), 3010);
}

#[test]
fn a_directory_is_matched_to_the_contact_that_owns_it() {
    // Friend's handle is +15551234567, so the directory is its slug and the name resolves back.
    let f = fixture(json!({}));
    thread(&f, "15551234567", 1, 10, 1.0);
    let rows = workspace::entries(&f.config);
    assert_eq!(rows[0].contact, "Friend", "{rows:?}");

    // A directory nobody claims — a contact that has since left the allowlist — is still listed.
    thread(&f, "some-orphan", 1, 10, 1.0);
    let rows = workspace::entries(&f.config);
    let orphan = rows
        .iter()
        .find(|row| row.name == "some-orphan")
        .expect("it");
    assert_eq!(orphan.contact, "", "an unmatched directory says nothing");
}

#[test]
fn prune_reports_before_it_removes_anything() {
    let f = fixture(json!({}));
    let old = thread(&f, "old-thread", 2, 500, 40.0);
    let fresh = thread(&f, "fresh-thread", 2, 500, 1.0);

    let preview = workspace::prune(&f.config, 30.0, true);
    assert_eq!(preview.removed, vec!["old-thread".to_string()]);
    assert_eq!(preview.kept, vec!["fresh-thread".to_string()]);
    assert!(old.is_dir(), "a dry run deletes nothing");

    let applied = workspace::prune(&f.config, 30.0, false);
    assert_eq!(applied.removed, vec!["old-thread".to_string()]);
    assert_eq!(applied.freed, 1000);
    assert!(!old.exists());
    assert!(!work_root(&f).join("old-thread").exists());
    assert!(fresh.is_dir(), "the thread still in use survives");
}

#[test]
fn only_what_is_strictly_older_than_the_cutoff_goes() {
    let f = fixture(json!({}));
    thread(&f, "today", 1, 10, 0.0);
    thread(&f, "two-days", 1, 10, 2.0);
    let report = workspace::prune(&f.config, 1.0, false);
    assert_eq!(report.removed, vec!["two-days".to_string()], "{report:?}");
    assert_eq!(report.kept, vec!["today".to_string()]);
}

#[test]
fn a_thread_directory_with_no_files_in_it_is_kept() {
    // Nothing to date, so nothing to judge. The safe mistake is keeping an empty directory.
    let f = fixture(json!({}));
    std::fs::create_dir_all(f.dir.join("work").join("empty-thread")).expect("the directory");
    let report = workspace::prune(&f.config, 1.0, false);
    assert!(report.removed.is_empty(), "{report:?}");
    assert_eq!(report.kept, vec!["empty-thread".to_string()]);
}

// -- what may be sent back out --------------------------------------------

fn file_in(f: &Fixture, name: &str, bytes: usize) -> std::path::PathBuf {
    let dir = f.dir.join("work").join("15551234567");
    std::fs::create_dir_all(&dir).expect("the thread workspace");
    let path = dir.join(name);
    std::fs::write(&path, vec![b'x'; bytes]).expect("write the file");
    path
}

fn friend(f: &Fixture) -> imessage_bridge::config::Contact {
    f.config
        .contact_for(support::FRIEND, "")
        .expect("Friend is allowlisted")
        .clone()
}

#[test]
fn a_file_in_the_threads_own_workspace_may_be_sent() {
    let f = fixture(json!({}));
    let path = file_in(&f, "chart.png", 900);
    let allowed = workspace::sendable(&f.config, &friend(&f), &path.to_string_lossy())
        .expect("it is inside the workspace");
    assert!(
        allowed.to_string_lossy().ends_with("chart.png"),
        "{allowed:?}"
    );

    // A relative path means "in my working directory", because that is where the model was told it
    // is running.
    let relative = workspace::sendable(&f.config, &friend(&f), "chart.png").expect("relative");
    assert_eq!(relative, allowed);
}

#[test]
fn nothing_outside_the_workspace_leaves_the_machine() {
    let f = fixture(json!({}));
    // The workspace has to exist for the containment rule to be the thing under test.
    file_in(&f, "mine.png", 10);
    let outside = f.dir.join("elsewhere.txt");
    std::fs::write(&outside, "somebody's secrets").expect("write outside the workspace");
    for probe in [
        outside.to_string_lossy().to_string(),
        "/etc/passwd".to_string(),
        format!(
            "{}/.ssh/id_ed25519",
            std::env::var("HOME").unwrap_or_default()
        ),
        f.dir
            .join("work")
            .join("other-contact")
            .join("report.pdf")
            .to_string_lossy()
            .to_string(),
    ] {
        let error = workspace::sendable(&f.config, &friend(&f), &probe)
            .expect_err(&format!("{probe} was allowed out"));
        assert!(
            error.contains("outside") || error.contains("no such file"),
            "{probe}: {error}"
        );
    }
}

#[test]
fn a_symlink_out_of_the_workspace_is_not_a_way_out() {
    let f = fixture(json!({}));
    let secret = f.dir.join("secret.txt");
    std::fs::write(&secret, "id_ed25519").expect("write the target");
    let dir = f.dir.join("work").join("15551234567");
    std::fs::create_dir_all(&dir).expect("the workspace");
    std::os::unix::fs::symlink(&secret, dir.join("chart.png")).expect("symlink into the workspace");
    let error = workspace::sendable(&f.config, &friend(&f), "chart.png")
        .expect_err("a link to the operator's files is not a file to send");
    assert!(error.contains("outside"), "{error}");
}

#[test]
fn a_directory_an_empty_file_and_an_oversized_file_are_all_refused() {
    let f = fixture(json!({"limits": {"max_attachment_mb": 1}}));
    let dir = f.dir.join("work").join("15551234567");
    std::fs::create_dir_all(dir.join("build")).expect("the workspace");
    assert!(
        workspace::sendable(&f.config, &friend(&f), "build")
            .expect_err("a directory is not a file")
            .contains("not a file")
    );
    file_in(&f, "empty.png", 0);
    assert!(
        workspace::sendable(&f.config, &friend(&f), "empty.png")
            .expect_err("an empty file is not an attachment")
            .contains("empty")
    );
    file_in(&f, "big.png", 2 * 1024 * 1024);
    let error = workspace::sendable(&f.config, &friend(&f), "big.png")
        .expect_err("2 MB is over the 1 MB cap in this config");
    assert!(error.contains("over the 1 MB cap"), "{error}");
}

#[test]
fn an_empty_path_and_a_workspace_that_does_not_exist_yet_are_both_said() {
    let f = fixture(json!({}));
    assert_eq!(
        workspace::sendable(&f.config, &friend(&f), "   ").expect_err("no path"),
        "no path"
    );
    let nobody = f
        .config
        .contact_for("+15559998888", "")
        .expect("allowlisted");
    let error = workspace::sendable(&f.config, nobody, "report.pdf")
        .expect_err("that contact has never had a turn");
    assert!(error.contains("no workspace yet"), "{error}");
}

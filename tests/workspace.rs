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

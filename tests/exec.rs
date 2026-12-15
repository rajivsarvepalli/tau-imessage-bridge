//! The process runner itself: bounded waits, real timeouts, and the guard that keeps a test from
//! spending money.
//!
//! This is the one test file that runs real programs, because what it is checking is the code that
//! runs real programs. It goes through `exec::run_unguarded`, which exists for exactly this.

mod support;

use imessage_bridge::exec;

#[test]
fn a_stalled_child_is_killed_and_says_so() {
    let started = imessage_bridge::paths::now();
    let result = exec::run_unguarded(&["/bin/sleep".to_string(), "30".to_string()], 0.3, None)
        .expect("a timeout is a result, not an error");
    let elapsed = imessage_bridge::paths::now() - started;
    assert!(result.timed_out, "the run should report a timeout");
    assert_eq!(result.code, 124);
    assert!(
        result.stderr.contains("permission dialog"),
        "a stall and a dialog look the same, so say both: {}",
        result.stderr
    );
    assert!(
        elapsed < 5.0,
        "gave up after {elapsed:.1}s, not after the child did"
    );
}

#[test]
fn a_child_that_exits_is_waited_for_normally() {
    let result = exec::run_unguarded(&["/bin/echo".to_string(), "hello".to_string()], 10.0, None)
        .expect("echo runs");
    assert!(result.ok());
    assert_eq!(result.stdout.trim(), "hello");
}

#[test]
fn a_failing_child_keeps_its_exit_code() {
    let result =
        exec::run_unguarded(&["/usr/bin/false".to_string()], 10.0, None).expect("false runs");
    assert!(!result.ok());
    assert_eq!(result.code, 1);
}

#[test]
fn both_streams_are_drained_in_full() {
    // 200 KB through a pipe whose buffer is 64 KiB: a naive read-to-end-then-wait deadlocks and the
    // timeout fires on a program that finished instantly.
    let dir = support::TempDir::new("exec-pipe");
    let path = dir.join("big.txt");
    std::fs::write(&path, "x".repeat(200 * 1024)).expect("write the payload");
    let result = exec::run_unguarded(
        &["/bin/cat".to_string(), path.to_string_lossy().into_owned()],
        10.0,
        None,
    )
    .expect("cat runs");
    assert!(result.ok());
    assert_eq!(result.stdout.chars().count(), 200 * 1024);
}

#[test]
fn the_working_directory_is_honoured() {
    let dir = support::TempDir::new("exec-cwd");
    let result = exec::run_unguarded(&["/bin/pwd".to_string()], 10.0, Some(&dir.path_str()))
        .expect("pwd runs");
    // `/var` is a symlink to `/private/var` on macOS, so compare the resolved forms.
    let got = std::fs::canonicalize(result.stdout.trim()).unwrap();
    let want = std::fs::canonicalize(dir.path.join("")).unwrap();
    assert_eq!(got, want);
}

#[test]
fn a_missing_executable_is_reported_by_name() {
    let error = exec::run_unguarded(&["/nonexistent/thing".to_string()], 2.0, None)
        .expect_err("nothing there");
    assert!(error.to_string().contains("/nonexistent/thing"), "{error}");
}

#[test]
fn the_guard_refuses_to_run_anything_when_it_is_set() {
    if !exec::guarded() {
        eprintln!("skipped: run the suite via scripts/test.sh to exercise the guard");
        return;
    }
    let error = exec::run(&["/usr/bin/true".to_string()], 2.0, None).expect_err("the guard blocks");
    assert!(error.to_string().contains("test guard"), "{error}");
}

#[test]
fn an_empty_argv_is_not_a_panic() {
    let error = exec::run_unguarded(&[], 1.0, None).expect_err("nothing to run");
    assert!(!error.to_string().is_empty());
}

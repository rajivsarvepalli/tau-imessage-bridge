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

#[test]
fn no_timeout_waits_for_a_slow_child_instead_of_killing_it() {
    // The point of `timeout_seconds: 0`: the command the timeout test kills at 0.3s is waited
    // out here instead.
    let stalled = exec::run_unguarded(
        &[
            "/bin/sh".to_string(),
            "-c".to_string(),
            "sleep 1.2; echo done".to_string(),
        ],
        0.0,
        None,
    )
    .expect("waiting forever is a result, not an error");
    assert!(!stalled.timed_out, "nothing was killed");
    assert_eq!(stalled.code, 0);
    assert!(stalled.stdout.contains("done"), "{}", stalled.stdout);
}

#[test]
fn no_timeout_still_drains_the_output_of_a_chatty_child() {
    // Both pipes are read on their own threads. If the unbounded wait forgot that, a child printing
    // more than the 64 KiB pipe buffer would deadlock instead of finishing.
    let noisy = exec::run_unguarded(
        &[
            "/bin/sh".to_string(),
            "-c".to_string(),
            "yes abcdefghijklmnop | head -n 8000".to_string(),
        ],
        0.0,
        None,
    )
    .expect("the child finished");
    assert_eq!(noisy.code, 0);
    assert!(
        noisy.stdout.len() > 100_000,
        "all of it came back: {} bytes",
        noisy.stdout.len()
    );
}

#[test]
fn a_negative_timeout_is_the_same_promise_as_zero() {
    let result = exec::run_unguarded(&["/bin/echo".to_string(), "ok".to_string()], -1.0, None)
        .expect("negative is not an error");
    assert_eq!(result.code, 0);
    assert!(!result.timed_out);
}

#[test]
fn a_running_child_can_be_stopped_from_another_thread() {
    // The shape of "text me to call it off": one thread waits on the child, another flips the flag.
    let cancel = exec::Cancel::new();
    let flag = cancel.clone();
    let waiter = std::thread::spawn(move || {
        exec::run_unguarded_cancellable(
            &["/bin/sleep".to_string(), "30".to_string()],
            300.0,
            None,
            &flag,
        )
    });
    std::thread::sleep(std::time::Duration::from_millis(200));
    cancel.cancel();
    let started = imessage_bridge::paths::now();
    let result = waiter
        .join()
        .expect("the waiter")
        .expect("a stop is a result, not an error");
    let elapsed = imessage_bridge::paths::now() - started;
    assert!(result.cancelled, "the run should report being stopped");
    assert!(!result.timed_out, "nothing timed out: {:?}", result);
    assert!(!result.ok(), "a stopped run is not a success");
    assert!(
        elapsed < 3.0,
        "the child was still running {elapsed:.1}s after the stop: {:?}",
        result.stderr
    );
}

#[test]
fn stopping_a_child_takes_everything_it_started() {
    // The child is its own process group, so the kill reaches its children too. A stopped harness
    // that leaves the build it started running is a leak the operator cannot see.
    let dir = support::TempDir::new("cancel-group");
    let marker = dir.join("grandchild-still-alive");
    let script = dir.join("tree.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n( sleep 8; touch {:?} ) &\nsleep 30\n",
            marker.to_string_lossy()
        ),
    )
    .expect("write the script");
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("make it runnable");

    let cancel = exec::Cancel::new();
    let flag = cancel.clone();
    let path = script.to_string_lossy().to_string();
    let waiter = std::thread::spawn(move || {
        exec::run_unguarded_cancellable(&["/bin/sh".to_string(), path], 300.0, None, &flag)
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    cancel.cancel();
    let result = waiter
        .join()
        .expect("the waiter")
        .expect("a stop is a result");
    assert!(result.cancelled, "{result:?}");
    // Long enough for the grandchild to have written its marker had it survived.
    std::thread::sleep(std::time::Duration::from_millis(9_000));
    assert!(
        !marker.exists(),
        "the grandchild outlived the group kill: {:?}",
        marker
    );
}

#[test]
fn an_uncancellable_run_still_reports_its_exit_code() {
    // `run` did not change shape when cancellation was added; assert that on the real thing.
    let cancel = exec::Cancel::new();
    let result =
        exec::run_unguarded_cancellable(&["/usr/bin/true".to_string()], 10.0, None, &cancel)
            .expect("true runs");
    assert!(result.ok(), "{result:?}");
    assert!(!result.cancelled);
}

//! Durable state: watermarks, pauses, budgets, the retry queue, and the single-instance lock.
//!
//! Ported from the Python suite's `tests/test_state.py`.

mod support;

use imessage_bridge::state::{PidLock, State, StateData, pause_active, write_pause};
use support::TempDir;

fn fresh_state(tag: &str) -> (TempDir, String) {
    let dir = TempDir::new(tag);
    let path = dir.join("state.json").to_string_lossy().into_owned();
    (dir, path)
}

#[test]
fn a_new_state_starts_at_zero() {
    let (_dir, path) = fresh_state("state");
    let state = State::open(&path, false);
    assert_eq!(state.watermark("iMessage;-;+15551234567"), 0);
    assert_eq!(state.global_watermark(), 0);
}

#[test]
fn the_seed_flag_survives_a_restart() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.data.seeded = true;
    state.save().expect("save");
    let reloaded = State::open(&path, false);
    assert!(reloaded.data.seeded);
}

#[test]
fn watermarks_survive_a_restart() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.set_watermark("iMessage;-;+15551234567", 44);
    state.set_global_watermark(12);
    state.save().expect("save");
    let reloaded = State::open(&path, false);
    assert_eq!(reloaded.watermark("iMessage;-;+15551234567"), 44);
    assert_eq!(reloaded.global_watermark(), 12);
}

#[test]
fn a_half_written_file_does_not_take_the_daemon_down() {
    // The point of the quarantine: a truncated file must not make the bridge forget its watermark
    // and re-answer yesterday.
    let (dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.set_watermark("chat", 9);
    state.save().expect("save");
    std::fs::write(&path, r#"{"watermarks": {"chat": 1"#).expect("truncate");

    let reloaded = State::open(&path, false);
    assert_eq!(
        reloaded.watermark("chat"),
        0,
        "nothing is trusted from a bad file"
    );
    assert!(
        !reloaded.corrupt.is_empty(),
        "but it is reported: {}",
        reloaded.corrupt
    );
    let quarantined: Vec<_> = std::fs::read_dir(dir.path.join(""))
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
        .collect();
    assert_eq!(
        quarantined.len(),
        1,
        "the unreadable file should be kept for inspection"
    );
}

#[test]
fn saves_are_atomic_enough_to_read_back() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    for index in 0..20 {
        state.set_watermark("chat", index);
        state.save().expect("save");
    }
    let text = std::fs::read_to_string(&path).expect("read back");
    let parsed: StateData = serde_json::from_str(&text).expect("valid json every time");
    assert_eq!(parsed.watermarks["chat"].as_i64(), Some(19));
}

#[test]
fn no_temp_files_are_left_behind() {
    let (dir, path) = fresh_state("state");
    let state = State::open(&path, false);
    state.save().expect("save");
    let leftovers: Vec<_> = std::fs::read_dir(&dir.path)
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp1"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
}

// -- pauses ---------------------------------------------------------------

#[test]
fn a_thread_pause_expires() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.pause("chat", 60.0, "handoff");
    assert!(state.paused_until("chat") > imessage_bridge::paths::now());
    state.resume("chat");
    assert_eq!(state.paused_until("chat"), 0.0);
}

#[test]
fn a_pause_only_ever_extends() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.pause("chat", 300.0, "");
    let first = state.paused_until("chat");
    state.pause("chat", 1.0, "");
    assert_eq!(
        state.paused_until("chat"),
        first,
        "a short pause cannot cut a long one"
    );
}

#[test]
fn a_global_pause_file_expires_itself() {
    let dir = TempDir::new("pause");
    let path = dir.join("PAUSE").to_string_lossy().into_owned();
    write_pause(&path, 60.0).expect("write the pause");
    assert!(pause_active(&path, None));
    assert!(
        !pause_active(&path, Some(imessage_bridge::paths::now() + 120.0)),
        "a pause whose time is up lifts on the next look"
    );
    assert!(
        !std::path::Path::new(&path).exists(),
        "an expired pause removes itself"
    );
}

#[test]
fn an_open_ended_pause_stays() {
    let dir = TempDir::new("pause");
    let path = dir.join("PAUSE").to_string_lossy().into_owned();
    write_pause(&path, 0.0).expect("write the pause");
    assert!(pause_active(
        &path,
        Some(imessage_bridge::paths::now() + 1e6)
    ));
}

#[test]
fn a_missing_pause_file_is_not_paused() {
    let dir = TempDir::new("pause");
    let path = dir.join("PAUSE").to_string_lossy().into_owned();
    assert!(!pause_active(&path, None));
}

// -- knowing what we sent -------------------------------------------------

#[test]
fn our_own_send_is_recognised() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.note_send("chat", "Landed at 9, car at 10:15.");
    assert!(state.is_our_send(
        "chat",
        "Landed at 9, car at 10:15.",
        imessage_bridge::paths::now(),
        150.0
    ));
}

#[test]
fn punctuation_and_case_do_not_hide_a_send() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.note_send("chat", "Sure thing");
    assert!(state.is_our_send("chat", "sure THING!", imessage_bridge::paths::now(), 150.0));
}

#[test]
fn a_different_message_is_not_ours() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.note_send("chat", "one thing");
    assert!(!state.is_our_send(
        "chat",
        "completely different",
        imessage_bridge::paths::now(),
        150.0
    ));
}

#[test]
fn old_sends_stop_counting() {
    // Past the window, an identical text is a person repeating themselves, and answering them is
    // right.
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.note_send("chat", "hello");
    assert!(!state.is_our_send(
        "chat",
        "hello",
        imessage_bridge::paths::now() + 3600.0,
        150.0
    ));
}

#[test]
fn other_threads_do_not_share_credit() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.note_send("chat-a", "on my way");
    assert!(!state.is_our_send("chat-b", "on my way", imessage_bridge::paths::now(), 150.0));
}

#[test]
fn send_history_is_capped() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    for index in 0..500 {
        state.note_send("chat", &format!("message {index}"));
    }
    assert!(
        state.data.sends.len() <= 80,
        "{} entries kept",
        state.data.sends.len()
    );
}

// -- budget and stats -----------------------------------------------------

#[test]
fn the_reply_count_slides() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.record_reply("chat");
    state.record_reply("chat");
    assert_eq!(state.replies_last_hour("chat"), 2);
    state.data.reply_times.insert(
        "chat".into(),
        serde_json::json!([imessage_bridge::paths::now() - 7200.0]),
    );
    assert_eq!(state.replies_last_hour("chat"), 0);
}

#[test]
fn stats_accumulate() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.stat("replies", 1);
    state.stat("replies", 2);
    assert_eq!(state.stats()["replies"], 3);
}

#[test]
fn a_bump_counts_turns_per_thread() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    assert_eq!(state.bump("chat-a", "turns"), 1);
    assert_eq!(state.bump("chat-a", "turns"), 2);
    assert_eq!(state.bump("chat-b", "turns"), 1);
}

// -- the retry queue ------------------------------------------------------

#[test]
fn a_queued_retry_waits_then_comes_due() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.queue_retry("chat", "held reply", "+15551234567", "Messages timed out");
    let at = imessage_bridge::paths::now();
    assert!(
        state.due_retries(at).is_empty(),
        "15 seconds of grace, so a stall does not double-send"
    );
    assert_eq!(state.due_retries(at + 60.0).len(), 1);
    assert_eq!(state.pending_retries(), 1);
}

#[test]
fn a_retry_that_keeps_failing_is_bounded_by_attempts_and_age() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.queue_retry("chat", "held reply", "", "stalled");
    let index = state.due_retries(imessage_bridge::paths::now() + 60.0)[0];
    for _ in 0..40 {
        state.retry_failed(index, "still stalled", 0.0);
    }
    assert!(
        state
            .due_retries(imessage_bridge::paths::now() + 3600.0)
            .is_empty(),
        "40 attempts is the ceiling"
    );
    // The queue still holds it; `flush_retries` drops it and logs why.
    assert_eq!(state.pending_retries(), 1);
    let item = &state.data.retry[0];
    assert!(!State::retry_alive(
        item,
        imessage_bridge::paths::now(),
        40,
        12.0 * 3600.0
    ));
}

#[test]
fn a_retry_older_than_the_window_is_dead_not_pending() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    state.queue_retry("chat", "three days old", "", "stalled");
    state.data.retry[0].since = imessage_bridge::paths::now() - (13.0 * 3600.0);
    assert!(!State::retry_alive(
        &state.data.retry[0],
        imessage_bridge::paths::now(),
        40,
        12.0 * 3600.0
    ));
}

#[test]
fn the_retry_queue_is_capped() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    for index in 0..100 {
        state.queue_retry("chat", &format!("reply {index}"), "", "");
    }
    assert!(
        state.pending_retries() <= 20,
        "{} kept",
        state.pending_retries()
    );
}

// -- notices --------------------------------------------------------------

#[test]
fn the_notice_window_is_per_key() {
    let (_dir, path) = fresh_state("state");
    let mut state = State::open(&path, false);
    assert_eq!(state.last_notice("+15551234567"), 0.0);
    state.mark_notice("+15551234567");
    assert!(state.last_notice("+15551234567") > 0.0);
    assert_eq!(state.last_notice("+15550001111"), 0.0);
}

// -- the pid lock ---------------------------------------------------------

#[test]
fn a_second_instance_refuses() {
    let dir = TempDir::new("lock");
    let path = dir.join("bridge.pid").to_string_lossy().into_owned();
    let lock = PidLock::acquire(&path).expect("the first lock");
    let written = std::fs::read_to_string(&path).expect("read the lock");
    assert_eq!(written.trim(), std::process::id().to_string());
    // Pretend a live process other than this one owns it: a child that is still asleep.
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("5")
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("/bin/sleep");
    std::fs::write(&path, format!("{}\n", child.id())).expect("rewrite the lock");
    let error = match PidLock::acquire(&path) {
        Ok(_) => {
            let _ = child.kill();
            panic!("a live pid in the lock file must stop a second daemon");
        }
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("another bridge is running"),
        "{error}"
    );
    let _ = child.kill();
    let _ = child.wait();
    drop(lock);
}

#[test]
fn releasing_removes_the_lock_file() {
    let dir = TempDir::new("lock");
    let path = dir.join("bridge.pid").to_string_lossy().into_owned();
    let mut lock = PidLock::acquire(&path).expect("acquire");
    lock.release();
    assert!(!std::path::Path::new(&path).exists());
}

#[test]
fn a_stale_lock_from_a_dead_process_is_taken_over() {
    let dir = TempDir::new("lock");
    let path = dir.join("bridge.pid").to_string_lossy().into_owned();
    std::fs::write(&path, format!("{}\n", dead_pid())).expect("write a dead pid");
    let lock = PidLock::acquire(&path).expect("take over the stale lock");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap().trim(),
        std::process::id().to_string()
    );
    drop(lock);
}

#[test]
fn a_corrupt_lock_file_does_not_block_start() {
    let dir = TempDir::new("lock");
    let path = dir.join("bridge.pid").to_string_lossy().into_owned();
    std::fs::write(&path, "not-a-pid").expect("write rubbish");
    let lock = PidLock::acquire(&path).expect("start anyway");
    drop(lock);
}

/// A pid that is certainly gone: a child that ran, printed, and was waited for.
fn dead_pid() -> u32 {
    let mut child = std::process::Command::new("/bin/echo")
        .arg("dead")
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("/bin/echo");
    let pid = child.id();
    let _ = child.wait();
    pid
}

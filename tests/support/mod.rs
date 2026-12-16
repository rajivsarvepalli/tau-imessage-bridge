//! Shared test fixtures: throwaway directories, a `chat.db` with just enough of Apple's schema,
//! and doubles for the two things that would otherwise leave the machine — Messages and the model.
//!
//! Nothing in here shells out. A test that wants to check what *would* be run reads the recorded
//! argv off [`FakeHarness`] or [`RecordingDelivery`]; `scripts/test.sh` also exports
//! `IBRIDGE_TEST_GUARD=1`, which makes [`imessage_bridge::exec`] refuse every spawn.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use imessage_bridge::agent::Harness;
use imessage_bridge::config::Config;
use imessage_bridge::exec::Cancel;
use imessage_bridge::exec::Exec;
use imessage_bridge::send::Outcome;
use imessage_bridge::state::State;
use rusqlite::Connection;
use serde_json::{Map, Value, json};

/// What the recording transport stored about one tapback attempt.
pub type ReactCall = (String, String, String, bool);
/// A hook a scripted runner runs before answering, so a test can look at the child's arguments.
pub type Hook = Box<dyn Fn(&[String]) + Send + Sync>;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A temporary directory that really is removed.
///
/// Dropping it in the fixture's owner is enough here: unlike the Python suite, no test hands the
/// path to anything that outlives the value, so there is no reason to defer cleanup to exit.
pub struct TempDir {
    pub path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        let sequence = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "imessage-bridge-test-{tag}-{}-{}-{sequence}",
            std::process::id(),
            nanos()
        ));
        std::fs::create_dir_all(&path).expect("a temp directory for the test");
        TempDir { path }
    }

    pub fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }

    pub fn path_str(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Nanoseconds since the epoch, for unique temp names.
pub fn nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default()
}

/// The allowlist every test starts from. The numbers are fiction: 555 prefixes are reserved for
/// examples, and nobody reading a test log can text them.
pub fn contacts() -> Value {
    json!([
        {"name": "Me", "handles": ["+15550000001"], "tier": "operator"},
        {"name": "Friend", "handles": ["+15551234567"], "tier": "trusted"},
        {"name": "Coworker", "handles": ["+15559998888", "pal@example.com"], "tier": "trusted"},
    ])
}

pub const FRIEND: &str = "+15551234567";
pub const FRIEND_CHAT: &str = "iMessage;-;+15551234567";
pub const OPERATOR: &str = "+15550000001";
pub const OPERATOR_CHAT: &str = "iMessage;-;+15550000001";
pub const GROUP_CHAT: &str = "iMessage;+;chat4242";
pub const STRANGER: &str = "+15550001111";

/// A config in a temp directory, with the harness, AppleScript and helper all pointed at paths
/// that do not exist. A test that forgets to install a double fails with "not found" instead of
/// reaching Messages.
pub struct Fixture {
    pub dir: TempDir,
    pub config: Config,
    pub path: String,
}

pub fn payload(dir: &TempDir, db_path: &str) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("identifier".into(), json!("com.example.bridge-test"));
    map.insert("chat_database".into(), json!(db_path));
    map.insert("poll_seconds".into(), json!(0.2));
    map.insert("quiet_seconds".into(), json!(0));
    map.insert("start_mode".into(), json!("new_only"));
    map.insert("contacts".into(), contacts());
    map.insert("operator_chat".into(), json!(OPERATOR));
    map.insert("notify_unlisted".into(), json!(true));
    map.insert(
        "ack".into(),
        json!({"enabled": true, "method": "tapback", "default_tapback": "like", "rules": []}),
    );
    map.insert(
        "agent".into(),
        json!({
            // Not "tau": a test that forgets its double must not find the real binary.
            "binary": dir.join("no-such-harness").to_string_lossy(),
            "max_turns": 4,
            "timeout_seconds": 30,
            "work_root": dir.join("work").to_string_lossy(),
            "rules_file": rules_file().to_string_lossy(),
            "without_extensions": [],
        }),
    );
    map.insert(
        "reply".into(),
        json!({"max_chars": 1200, "strip_markdown": true, "no_reply_token": "NO_REPLY", "split_token": ""}),
    );
    map.insert(
        "limits".into(),
        json!({
            "max_replies_per_hour": 5,
            "min_seconds_between_turns": 0,
            "takeover_pause_minutes": 10,
            "unlisted_notice_minutes": 60,
            "max_attachment_mb": 1,
        }),
    );
    map.insert(
        "logging".into(),
        json!({
            "dir": dir.join("logs").to_string_lossy(),
            "state_dir": dir.join("state").to_string_lossy(),
        }),
    );
    map.insert(
        "helpers".into(),
        json!({
            "applescript_dir": dir.join("no-applescript").to_string_lossy(),
            "reaction_binary": dir.join("no-ibreact").to_string_lossy(),
            "osascript": dir.join("no-osascript").to_string_lossy(),
            "app_bundle": dir.join("no-bundle.app").to_string_lossy(),
        }),
    );
    map
}

/// The repo's own rules file, for tests that assert it is passed through verbatim.
pub fn rules_file() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("rules")
        .join("operator.example.md")
}

/// Build a fixture, deep-merging `extra` over the defaults.
pub fn fixture(extra: Value) -> Fixture {
    fixture_with_db(extra, "")
}

/// As [`fixture`], with `chat_database` pointed at a specific file.
pub fn fixture_with_db(extra: Value, db_path: &str) -> Fixture {
    let dir = TempDir::new("config");
    let default_db = dir.join("chat.db");
    let database = if db_path.is_empty() {
        default_db.to_string_lossy().into_owned()
    } else {
        db_path.to_string()
    };
    let mut map = payload(&dir, &database);
    merge(&mut map, extra);
    let path = dir.join("config.json");
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&Value::Object(map)).unwrap(),
    )
    .expect("write the test config");
    let config = Config::load(Some(&path.to_string_lossy())).expect("the test config loads");
    Fixture {
        dir,
        config,
        path: path.to_string_lossy().into_owned(),
    }
}

/// Merge `extra` into `map`, replacing whole sections the way the Python helper did.
pub fn merge(map: &mut Map<String, Value>, extra: Value) {
    let Some(extra) = extra.as_object() else {
        return;
    };
    for (key, value) in extra {
        match (map.get_mut(key), value) {
            (Some(Value::Object(existing)), Value::Object(incoming)) => {
                for (inner_key, inner_value) in incoming {
                    existing.insert(inner_key.clone(), inner_value.clone());
                }
            }
            (_, value) => {
                map.insert(key.clone(), value.clone());
            }
        }
    }
}

pub fn state_path(fixture: &Fixture) -> String {
    Path::new(&fixture.config.state_dir)
        .join("state.json")
        .to_string_lossy()
        .into_owned()
}

pub fn open_state(fixture: &Fixture) -> State {
    State::open(&state_path(fixture), false)
}

/// Reload the same file after mutating it: config is read once at startup, and several tests
/// need to change one section between turns.
pub fn reload_with(path: &str, extra: Value) -> Config {
    let text = std::fs::read_to_string(path).expect("read the config back");
    let mut map: Map<String, Value> = serde_json::from_str(&text).expect("the config is JSON");
    merge(&mut map, extra);
    std::fs::write(
        path,
        serde_json::to_string_pretty(&Value::Object(map)).unwrap(),
    )
    .expect("rewrite the config");
    Config::load(Some(path)).expect("the rewritten config loads")
}

// -- the fake harness ------------------------------------------------------

/// Records every argv and answers with a canned reply. This is the seam the Python suite used
/// `mock.patch.object` for.
#[derive(Clone, Default)]
pub struct FakeHarness {
    pub calls: Arc<Mutex<Vec<Vec<String>>>>,
    pub reply: Arc<Mutex<String>>,
    /// What the one-word picker call answers, which is a different call to the same binary.
    pub picker_reply: Arc<Mutex<String>>,
    /// What the rewrite pass answers. `None` means the double was never asked to cut anything, so a
    /// compress call comes back empty and the bridge must fall back to the long answer.
    pub compress_reply: Arc<Mutex<Option<String>>>,
    /// Panic on the Nth turn call, to prove one bad turn does not kill the loop.
    pub panic_on: Arc<Mutex<Option<usize>>>,
    pub code: Arc<Mutex<i32>>,
    pub stderr: Arc<Mutex<String>>,
    pub timed_out: Arc<Mutex<bool>>,
    /// How long a turn call pretends to work. A test that asserts on something happening *during*
    /// the turn needs the turn to last longer than the instant a canned reply takes to hand back —
    /// otherwise it is a race dressed up as an assertion.
    pub delay_ms: Arc<Mutex<u64>>,
    /// …but only for this many of the turn calls. Turns run in parallel now, so a test that wants
    /// one thread slow and another quick needs the delay to apply to the first call only.
    pub slow_turns: Arc<Mutex<usize>>,

    /// The deadline each call was handed, in seconds. `0` is the promise that a turn may run as long
    /// as it likes, so a test can assert on it instead of trusting the config.
    pub timeouts: Arc<Mutex<Vec<f64>>>,
}

impl FakeHarness {
    /// A harness that answers `reply` to a turn and to the picker.
    ///
    /// One answer for both is what the unit tests want; a daemon test that exercises
    /// `ack.method=model` overrides the picker answer with [`FakeHarness::set_picker_reply`].
    pub fn new(reply: &str) -> FakeHarness {
        FakeHarness {
            reply: Arc::new(Mutex::new(reply.to_string())),
            picker_reply: Arc::new(Mutex::new(reply.to_string())),
            ..Default::default()
        }
    }

    /// Make every turn call take at least `ms`, so a ticker or a timeout has something to run in.
    pub fn set_delay(&self, ms: u64) {
        *self.delay_ms.lock().unwrap() = ms;
    }

    /// Apply the delay to the first `count` turn calls only, leaving later calls quick.
    pub fn slow_first_turns(&self, count: usize) {
        *self.slow_turns.lock().unwrap() = count;
    }

    pub fn failing(code: i32, stderr: &str) -> FakeHarness {
        FakeHarness {
            code: Arc::new(Mutex::new(code)),
            stderr: Arc::new(Mutex::new(stderr.to_string())),
            ..Default::default()
        }
    }

    pub fn timeouts(&self) -> Vec<f64> {
        self.timeouts.lock().unwrap().clone()
    }

    pub fn argvs(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }

    pub fn last_prompt(&self) -> String {
        self.calls
            .lock()
            .unwrap()
            .last()
            .and_then(|argv| argv.last().cloned())
            .unwrap_or_default()
    }

    pub fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    /// The turn calls, with the picker's one-word calls left out: those are a different question
    /// with a different contract.
    pub fn turn_calls(&self) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|argv| !argv.iter().any(|a| a == "--no-session"))
            .cloned()
            .collect()
    }

    pub fn turn_prompts(&self) -> Vec<String> {
        self.turn_calls()
            .iter()
            .map(|argv| argv.last().cloned().unwrap_or_default())
            .collect()
    }

    /// Whether each turn continued the thread's session. The first turn must not: there is nothing
    /// to continue.
    pub fn continued(&self) -> Vec<bool> {
        self.turn_calls()
            .iter()
            .map(|argv| argv.iter().any(|a| a == "-c"))
            .collect()
    }

    pub fn picker_calls(&self) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|argv| argv.iter().any(|a| a == "--no-session"))
            .cloned()
            .collect()
    }

    pub fn set_picker_reply(&self, answer: &str) {
        *self.picker_reply.lock().unwrap() = answer.to_string();
    }

    /// What the rewrite pass should hand back. Unset, a compress call answers nothing, which is how
    /// a test says "the cut failed".
    pub fn set_compress_reply(&self, answer: &str) {
        *self.compress_reply.lock().unwrap() = Some(answer.to_string());
    }

    pub fn panic_on_turn(&self, index: usize) {
        *self.panic_on.lock().unwrap() = Some(index);
    }

    pub fn set_reply(&self, reply: &str) {
        *self.reply.lock().unwrap() = reply.to_string();
    }
}

impl Harness for FakeHarness {
    fn run(
        &self,
        argv: &[String],
        timeout: f64,
        cwd: Option<&str>,
    ) -> Result<Exec, imessage_bridge::Error> {
        // A plain call has nothing to stop it with. The cancellable path is the real one, so that
        // is where the behaviour lives and this is the shorthand.
        self.run_cancellable(argv, timeout, cwd, &Cancel::new())
    }

    fn run_cancellable(
        &self,
        argv: &[String],
        timeout: f64,
        _cwd: Option<&str>,
        cancel: &Cancel,
    ) -> Result<Exec, imessage_bridge::Error> {
        self.timeouts.lock().unwrap().push(timeout);
        let picker = argv.iter().any(|a| a == "--no-session");
        // Counted before recording, so `panic_on_turn(1)` means "the first turn call".
        let turn_number = self.turn_prompts().len() + 1;
        self.calls.lock().unwrap().push(argv.to_vec());
        // The picker is a different call to the same binary: one word, no tools, no session.
        if !picker
            && self
                .panic_on
                .lock()
                .unwrap()
                .filter(|n| *n == turn_number)
                .is_some()
        {
            panic!("boom: the harness double was told to fail this turn");
        }
        // `slow_turns == 0` means every turn call is slow (what the ticker and cancel tests want);
        // a count delays just the first that many, so one thread can be grinding while another is
        // answered quickly.
        let cap = *self.slow_turns.lock().unwrap();
        let this_one_is_slow = cap == 0 || turn_number <= cap;
        let delay = *self.delay_ms.lock().unwrap();
        if !picker && this_one_is_slow && delay > 0 {
            // The delay is interruptible, because the thing under test is what happens when a turn
            // is called off partway through it. Returning early on cancel without this would let
            // every stop-by-text test pass against a double that never stopped.
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(delay);
            while std::time::Instant::now() < deadline {
                if cancel.cancelled() {
                    return Ok(Exec {
                        stdout: String::new(),
                        stderr: "stopped on request".to_string(),
                        code: 143,
                        timed_out: false,
                        cancelled: true,
                    });
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let prompt = argv.last().cloned().unwrap_or_default();
        // Three kinds of sessionless call reach the same binary: the picker, and the rewrite, which
        // is told by the prompt it starts with.
        let compress = prompt.starts_with(imessage_bridge::agent::TIGHTEN_MARKER);
        let stdout = if compress {
            self.compress_reply
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_default()
        } else if picker {
            self.picker_reply.lock().unwrap().clone()
        } else {
            self.reply.lock().unwrap().clone()
        };
        Ok(Exec {
            stdout,
            stderr: self.stderr.lock().unwrap().clone(),
            code: *self.code.lock().unwrap(),
            timed_out: *self.timed_out.lock().unwrap(),
            cancelled: false,
        })
    }
}

/// A harness that really forks, for the one test that has to prove a real child process is killed.
///
/// It goes through `exec::run_unguarded_cancellable`, which is the deliberate way to lift the test
/// guard: `Harness::run` would refuse under the guard and the test would pass against a child that
/// was never started. Nothing else should use this.
#[derive(Clone, Default)]
pub struct RealHarness {
    pub last_argv: Arc<Mutex<Vec<String>>>,
}

impl Harness for RealHarness {
    fn run(
        &self,
        argv: &[String],
        timeout: f64,
        cwd: Option<&str>,
    ) -> Result<Exec, imessage_bridge::Error> {
        self.run_cancellable(argv, timeout, cwd, &imessage_bridge::exec::Cancel::new())
    }

    fn run_cancellable(
        &self,
        argv: &[String],
        timeout: f64,
        cwd: Option<&str>,
        cancel: &imessage_bridge::exec::Cancel,
    ) -> Result<Exec, imessage_bridge::Error> {
        *self.last_argv.lock().unwrap() = argv.to_vec();
        imessage_bridge::exec::run_unguarded_cancellable(argv, timeout, cwd, cancel)
    }
}

/// Every delivery call, recorded instead of run.
#[derive(Clone, Default)]
pub struct RecordingDelivery {
    pub sent: Arc<Mutex<Vec<(String, String)>>>,
    /// Files the bridge asked Messages to attach, as (chat, path).
    pub attached: Arc<Mutex<Vec<(String, String)>>>,
    /// Make every attachment fail, to exercise the failed-send path.
    pub fail_files: Arc<Mutex<bool>>,
    pub reacted: Arc<Mutex<Vec<ReactCall>>>,
    pub opened: Arc<Mutex<Vec<String>>>,
    pub typing_pulses: Arc<Mutex<usize>>,
    /// Fail the next send, to exercise the retry queue.
    pub fail_sends: Arc<Mutex<bool>>,
    pub react_ok: Arc<Mutex<bool>>,
    pub automation_denied: Arc<Mutex<bool>>,
    /// Raising the Accessibility dialog is a thing only a bundled GUI process can do, so the
    /// recording transport says no unless a test asks for a yes.
    pub prompt_ok: Arc<Mutex<bool>>,
    pub messages_up: Arc<Mutex<bool>>,
    pub helper_present: Arc<Mutex<bool>>,
}

impl RecordingDelivery {
    pub fn new() -> Arc<RecordingDelivery> {
        let delivery = RecordingDelivery::default();
        *delivery.react_ok.lock().unwrap() = true;
        *delivery.messages_up.lock().unwrap() = true;
        *delivery.helper_present.lock().unwrap() = true;
        Arc::new(delivery)
    }

    pub fn fail_sends(&self) {
        *self.fail_sends.lock().unwrap() = true;
    }

    pub fn fail_files(&self) {
        *self.fail_files.lock().unwrap() = true;
    }

    pub fn attached(&self) -> Vec<(String, String)> {
        self.attached.lock().unwrap().clone()
    }

    pub fn fail_reactions(&self) {
        *self.react_ok.lock().unwrap() = false;
    }

    pub fn deny_automation(&self) {
        *self.automation_denied.lock().unwrap() = true;
    }

    pub fn allow_prompt(&self) {
        *self.prompt_ok.lock().unwrap() = true;
    }

    pub fn sent(&self) -> Vec<(String, String)> {
        self.sent.lock().unwrap().clone()
    }

    pub fn reacted(&self) -> Vec<ReactCall> {
        self.reacted.lock().unwrap().clone()
    }
}

impl imessage_bridge::send::Delivery for RecordingDelivery {
    fn send_text(&self, chat_guid: &str, text: &str, _handle: &str, _timeout: f64) -> Outcome {
        if *self.fail_sends.lock().unwrap() {
            return Outcome::new(false, "-1712 AppleEvent timed out");
        }
        self.sent
            .lock()
            .unwrap()
            .push((chat_guid.to_string(), text.to_string()));
        Outcome::new(true, format!("chat:{chat_guid}"))
    }

    fn thread_exists(&self, chat_id: &str, _timeout: f64) -> Outcome {
        Outcome::new(true, format!("{chat_id} name=Friend"))
    }

    fn raise_thread(&self, handle: &str) -> Outcome {
        Outcome::new(true, format!("imessage://{handle}"))
    }

    fn open_thread(&self, chat_id: &str, _handle: &str, _timeout: f64) -> Outcome {
        self.opened.lock().unwrap().push(chat_id.to_string());
        Outcome::new(true, format!("focused {chat_id}"))
    }

    fn send_file(&self, chat_guid: &str, path: &str, _handle: &str, _timeout: f64) -> Outcome {
        if *self.fail_files.lock().unwrap() {
            return Outcome::new(false, "-1712 AppleEvent timed out");
        }
        self.attached
            .lock()
            .unwrap()
            .push((chat_guid.to_string(), path.to_string()));
        Outcome::new(true, format!("chat:{chat_guid}"))
    }

    fn react(
        &self,
        chat_guid: &str,
        tapback: &str,
        needle: &str,
        open_first: bool,
        _handle: &str,
        _timeout: f64,
    ) -> Outcome {
        self.reacted.lock().unwrap().push((
            chat_guid.to_string(),
            tapback.to_string(),
            needle.to_string(),
            open_first,
        ));
        if *self.react_ok.lock().unwrap() {
            Outcome::new(true, "reacted")
        } else {
            Outcome::new(false, "Accessibility permission denied (-25211)")
        }
    }

    fn typing_hint(&self, _pulses: i64, _timeout: f64) -> Outcome {
        *self.typing_pulses.lock().unwrap() += 1;
        Outcome::new(true, "pulsed")
    }

    fn probe_reactions(&self, _timeout: f64) -> Outcome {
        Outcome::new(true, "helper can see Messages")
    }

    fn helper_built(&self) -> bool {
        *self.helper_present.lock().unwrap()
    }

    fn prompt_accessibility(&self) -> Outcome {
        Outcome::new(*self.prompt_ok.lock().unwrap(), "prompt shown")
    }

    fn describe_reactions(
        &self,
        log_dir: &str,
        _tapback: &str,
        _menu: Option<&[String]>,
        _timeout: f64,
        _max_lines: usize,
    ) -> Outcome {
        Outcome::new(true, format!("12 line(s) -> {log_dir}/ax-dump.txt"))
    }

    fn messages_running(&self) -> bool {
        *self.messages_up.lock().unwrap()
    }

    fn start_messages(&self) -> Outcome {
        Outcome::new(true, "started")
    }

    /// The canned answer is a grant that worked, because a test that wants the failure says so.
    fn ask_automation(&self, _timeout: f64) -> (bool, String) {
        if *self.automation_denied.lock().unwrap() {
            return (false, "-1743 Automation denied".to_string());
        }
        (
            true,
            "Messages answered with 40 chat names in 0.2s".to_string(),
        )
    }
}

// -- the fake chat.db ------------------------------------------------------

/// Enough of Apple's schema for the queries in `db.rs`, and no more.
pub const SCHEMA: &str = "
CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT, service TEXT, country TEXT);
CREATE TABLE chat (ROWID INTEGER PRIMARY KEY, guid TEXT, style INTEGER, chat_identifier TEXT,
                   display_name TEXT, service_name TEXT);
CREATE TABLE message (
  ROWID INTEGER PRIMARY KEY, guid TEXT, text TEXT, attributedBody BLOB, service TEXT,
  handle_id INTEGER, date INTEGER, date_read INTEGER DEFAULT 0, is_from_me INTEGER DEFAULT 0,
  is_system_message INTEGER DEFAULT 0,
  associated_message_type INTEGER DEFAULT 0, associated_message_emoji TEXT, item_type INTEGER DEFAULT 0,
  error INTEGER DEFAULT 0, is_spam INTEGER DEFAULT 0, cache_has_attachments INTEGER DEFAULT 0,
  subject TEXT, other_handle INTEGER DEFAULT 0, thread_id INTEGER DEFAULT 0
);
CREATE TABLE message_infos (message_id INTEGER PRIMARY KEY, data BLOB);
CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
CREATE TABLE attachment (ROWID INTEGER PRIMARY KEY, filename TEXT, transfer_name TEXT,
                         total_bytes INTEGER, hide_attachment INTEGER DEFAULT 0, mime_type TEXT, uti TEXT);
CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
";

pub const APPLE_NANOS: i64 = 978_307_200 * 1_000_000_000;

/// What Messages writes for rich text: an NSKeyedArchiver plist holding the string.
pub fn attributed(text: &str) -> Vec<u8> {
    let mut class_ref = plist::Dictionary::new();
    class_ref.insert("$class".into(), plist::Value::Integer(1i64.into()));
    let mut top = plist::Dictionary::new();
    top.insert("root".into(), plist::Value::Dictionary(class_ref));
    let objects = vec![
        plist::Value::String("$null".to_string()),
        plist::Value::String(text.to_string()),
    ];
    let mut plist = plist::Dictionary::new();
    plist.insert(
        "$archiver".into(),
        plist::Value::String("NSKeyedArchiver".to_string()),
    );
    plist.insert("$version".into(), plist::Value::Integer(100000i64.into()));
    plist.insert("$top".into(), plist::Value::Dictionary(top));
    plist.insert("$objects".into(), plist::Value::Array(objects));
    let mut buffer = Vec::new();
    plist::Value::Dictionary(plist)
        .to_writer_binary(&mut buffer)
        .expect("a binary plist writes");
    buffer
}

pub fn apple_time(unix_seconds: f64) -> i64 {
    ((unix_seconds - 978_307_200.0) * 1e9) as i64
}

#[derive(Debug, Clone)]
pub struct MessageOptions {
    pub unix_time: f64,
    pub from_me: bool,
    pub tapback: i64,
    pub emoji: Option<String>,
    pub rich: bool,
    pub system: bool,
    pub error: i64,
    pub item_type: i64,
    pub spam: bool,
    pub attachments: Vec<String>,
    pub guid: Option<String>,
    pub read: bool,
    pub date_read_offset: f64,
    /// Handles @-mentioned in this message, written the way Apple's `message_infos` JSON holds them.
    pub mentions: Vec<String>,
    /// The guid of the message this replies to, which Messages stores as `thread_id`.
    pub reply_to: Option<String>,
}

impl Default for MessageOptions {
    fn default() -> Self {
        MessageOptions {
            unix_time: 1_700_000_000.0,
            from_me: false,
            tapback: 0,
            emoji: None,
            rich: false,
            system: false,
            error: 0,
            item_type: 0,
            spam: false,
            attachments: Vec::new(),
            guid: None,
            read: false,
            mentions: Vec::new(),
            reply_to: None,
            date_read_offset: 5.0,
        }
    }
}

pub struct FakeDatabase {
    pub dir: TempDir,
    pub path: String,
    conn: Connection,
    next_message: i64,
    pub chats: Vec<(String, i64)>,
    /// Write `message_infos.data` as TEXT rather than BLOB. Apple has used both, and the reader has
    /// to take either.
    pub mentions_as_text: bool,
}

impl FakeDatabase {
    pub fn new() -> FakeDatabase {
        Self::named("fake-chat-db")
    }

    pub fn named(tag: &str) -> FakeDatabase {
        let dir = TempDir::new(tag);
        let path = dir.join("chat.db");
        let conn = Connection::open(&path).expect("open the fake db");
        conn.execute_batch(SCHEMA).expect("create the fake schema");
        FakeDatabase {
            path: path.to_string_lossy().into_owned(),
            dir,
            conn,
            next_message: 1,
            chats: Vec::new(),
            mentions_as_text: false,
        }
    }

    pub fn join(&self, relative: &str) -> PathBuf {
        self.dir.join(relative)
    }

    pub fn handle(&mut self, identifier: &str) -> i64 {
        if let Ok(rowid) =
            self.conn
                .query_row("SELECT ROWID FROM handle WHERE id=?", [identifier], |row| {
                    row.get(0)
                })
        {
            return rowid;
        }
        self.conn
            .execute(
                "INSERT INTO handle (id, service, country) VALUES (?,'iMessage','US')",
                [identifier],
            )
            .expect("insert handle");
        self.conn.last_insert_rowid()
    }

    pub fn chat(&mut self, identifier: &str, guid: &str, display_name: &str, style: i64) -> i64 {
        let guid = if guid.is_empty() {
            format!("iMessage;-;{identifier}")
        } else {
            guid.to_string()
        };
        let service = guid.split(';').next().unwrap_or("iMessage").to_string();
        self.conn
            .execute(
                "INSERT INTO chat (guid, style, chat_identifier, display_name, service_name) VALUES (?,?,?,?,?)",
                rusqlite::params![guid, style, identifier, display_name, service],
            )
            .expect("insert chat");
        let rowid = self.conn.last_insert_rowid();
        self.chats.push((guid, rowid));
        rowid
    }

    /// Tests invent threads as they go; style 45 and `;+;` read as a group, as they do in Apple's
    /// data.
    pub fn chat_for(&mut self, guid: &str) -> i64 {
        if let Some((_, rowid)) = self.chats.iter().find(|(existing, _)| existing == guid) {
            return *rowid;
        }
        let identifier = guid.rsplit(';').next().unwrap_or(guid).to_string();
        let group = guid.contains(";+;");
        let style = if group { 45 } else { 1 };
        let display_name = if group {
            identifier.clone()
        } else {
            String::new()
        };
        self.chat(&identifier, guid, &display_name, style)
    }

    /// A committed row. A read-only connection cannot see uncommitted writes, which is the whole
    /// reason this fixture commits after every insert.
    pub fn message(
        &mut self,
        chat_guid: &str,
        handle: &str,
        text: &str,
        options: MessageOptions,
    ) -> i64 {
        let handle_id = self.handle(handle);
        let guid = options
            .guid
            .clone()
            .unwrap_or_else(|| format!("p:0:{:08X}", self.next_message));
        let rowid = self.next_message;
        self.next_message += 1;
        let date_read = if options.read {
            apple_time(options.unix_time + options.date_read_offset)
        } else {
            0
        };
        self.conn
            .execute(
                "INSERT INTO message (ROWID, guid, text, attributedBody, handle_id, date, date_read,
                   is_from_me, is_system_message, associated_message_type, associated_message_emoji,
                   item_type, error, is_spam, cache_has_attachments, service)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,'iMessage')",
                rusqlite::params![
                    rowid,
                    guid,
                    if options.rich { None } else { Some(text) },
                    if options.rich { Some(attributed(text)) } else { None::<Vec<u8>> },
                    handle_id,
                    apple_time(options.unix_time),
                    date_read,
                    options.from_me as i64,
                    options.system as i64,
                    options.tapback,
                    options.emoji,
                    options.item_type,
                    options.error,
                    options.spam as i64,
                    !options.attachments.is_empty() as i64,
                ],
            )
            .expect("insert message");
        if !options.mentions.is_empty() {
            // Apple's shape: {"mentions":[{"range":{…},"id":";+1555…"}, …]}. The range is what this
            // bridge ignores; the id is what it compares.
            let mentions: Vec<serde_json::Value> = options
                .mentions
                .iter()
                .map(|id| serde_json::json!({"range": {"location": 0, "length": 5}, "id": id}))
                .collect();
            let data = serde_json::json!({"mentions": mentions}).to_string();
            // Apple has kept this column as both BLOB and TEXT depending on the store. Only the Rust
            // type differs here, so a test can pick one and prove the reader takes either.
            if self.mentions_as_text {
                self.conn
                    .execute(
                        "INSERT INTO message_infos (message_id, data) VALUES (?,?)",
                        rusqlite::params![rowid, data],
                    )
                    .expect("insert mentions as text");
            } else {
                self.conn
                    .execute(
                        "INSERT INTO message_infos (message_id, data) VALUES (?,?)",
                        rusqlite::params![rowid, data.into_bytes()],
                    )
                    .expect("insert mentions as blob");
            }
        }
        if let Some(parent) = &options.reply_to {
            // `thread_id` is the parent's ROWID, not its guid, so a reply has to look it up like the
            // real store does.
            let parent_rowid: Option<i64> = self
                .conn
                .query_row(
                    "SELECT ROWID FROM message WHERE guid = ?1",
                    rusqlite::params![parent],
                    |row| row.get(0),
                )
                .ok();
            if let Some(parent_rowid) = parent_rowid {
                self.conn
                    .execute(
                        "UPDATE message SET thread_id = ?1 WHERE ROWID = ?2",
                        rusqlite::params![parent_rowid, rowid],
                    )
                    .expect("thread the reply");
            }
        }
        let chat_id = self.chat_for(chat_guid);
        self.conn
            .execute(
                "INSERT INTO chat_message_join (chat_id, message_id) VALUES (?,?)",
                rusqlite::params![chat_id, rowid],
            )
            .expect("join the message to its chat");
        for name in &options.attachments {
            let path = self.dir.path.join("attach").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).expect("the attachments directory");
            std::fs::write(&path, [0u8, 1].repeat(32)).expect("write the attachment bytes");
            self.conn
                .execute(
                    "INSERT INTO attachment (filename, transfer_name, total_bytes, mime_type, uti)
                     VALUES (?,?,?,?,?)",
                    rusqlite::params![
                        format!("file://{}", path.display()),
                        name,
                        64,
                        "image/jpeg",
                        "public.jpeg"
                    ],
                )
                .expect("insert attachment");
            let attachment_id = self.conn.last_insert_rowid();
            self.conn
                .execute(
                    "INSERT INTO message_attachment_join (message_id, attachment_id) VALUES (?,?)",
                    rusqlite::params![rowid, attachment_id],
                )
                .expect("join the attachment");
        }
        rowid
    }

    pub fn inbound(&mut self, chat_guid: &str, handle: &str, text: &str) -> i64 {
        self.message(chat_guid, handle, text, MessageOptions::default())
    }

    /// Put a handle in a thread, which is how a group's audience is known.
    pub fn participant(&mut self, chat_guid: &str, handle: &str) {
        let chat_id = self.chat_for(chat_guid);
        let handle_id = self.handle(handle);
        self.conn
            .execute(
                "INSERT INTO chat_handle_join (chat_id, handle_id) VALUES (?,?)",
                rusqlite::params![chat_id, handle_id],
            )
            .expect("join the participant");
    }

    pub fn bump_rowid(&mut self, value: i64) {
        self.next_message = value + 1;
    }

    /// Rows the bridge is not supposed to see, for tests that prove a query filters them out.
    pub fn raw_execute(&mut self, sql: &str) {
        self.conn.execute_batch(sql).expect("raw statement");
    }
}

// -- a scripted process runner --------------------------------------------

use imessage_bridge::exec::Runner;

/// Answers a fixed `Exec` and records every argv, so the outbound layer's failure modes can be
/// exercised without Messages, the helper, or the test guard being lifted.
#[derive(Default)]
pub struct Scripted {
    pub calls: Arc<Mutex<Vec<Vec<String>>>>,
    pub stdout: Arc<Mutex<String>>,
    pub stderr: Arc<Mutex<String>>,
    pub code: Arc<Mutex<i32>>,
    /// Called with the argv before the canned answer is returned. Lets a test read a temporary
    /// file while the "child" still has it open.
    pub hook: Arc<Mutex<Option<Hook>>>,
}

impl std::fmt::Debug for Scripted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scripted")
            .field("calls", &self.calls.lock().map(|c| c.len()).unwrap_or(0))
            .finish()
    }
}

impl Scripted {
    pub fn answering(stdout: &str) -> Arc<Scripted> {
        let runner = Scripted::default();
        *runner.stdout.lock().unwrap() = stdout.to_string();
        Arc::new(runner)
    }

    pub fn failing(code: i32, stderr: &str) -> Arc<Scripted> {
        let runner = Scripted::default();
        *runner.code.lock().unwrap() = code;
        *runner.stderr.lock().unwrap() = stderr.to_string();
        Arc::new(runner)
    }

    pub fn with_hook(self: &Arc<Scripted>, hook: impl Fn(&[String]) + Send + Sync + 'static) {
        *self.hook.lock().unwrap() = Some(Box::new(hook));
    }

    pub fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }

    pub fn last(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default()
    }
}

impl Runner for Scripted {
    fn run(
        &self,
        argv: &[String],
        _timeout: f64,
        _cwd: Option<&str>,
    ) -> Result<Exec, imessage_bridge::Error> {
        self.calls.lock().unwrap().push(argv.to_vec());
        if let Some(hook) = self.hook.lock().unwrap().as_ref() {
            hook(argv);
        }
        Ok(Exec {
            stdout: self.stdout.lock().unwrap().clone(),
            stderr: self.stderr.lock().unwrap().clone(),
            code: *self.code.lock().unwrap(),
            timed_out: false,
            cancelled: false,
        })
    }
}

/// A `Messenger` wired to a scripted runner, with a helper binary that exists (so
/// `reaction_helper()` finds it) and an AppleScript directory containing both scripts.
pub fn messenger(dir: &TempDir, runner: Arc<Scripted>) -> imessage_bridge::send::Messenger {
    let scripts = dir.join("applescript");
    std::fs::create_dir_all(&scripts).expect("applescript dir");
    std::fs::write(scripts.join("send.applescript"), "-- stub").expect("stub script");
    std::fs::write(scripts.join("open.applescript"), "-- stub").expect("stub script");
    std::fs::write(scripts.join("attach.applescript"), "-- stub").expect("stub script");
    let helper = dir.join("ibreact");
    std::fs::write(&helper, "#!/bin/sh\nexit 0\n").expect("stub helper");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    imessage_bridge::send::Messenger::with_runner(
        scripts.to_string_lossy(),
        helper.to_string_lossy(),
        dir.join("osascript").to_string_lossy(),
        runner,
    )
}

/// A `Messenger` whose helper was never built, for the "run scripts/build-react.sh" paths.
pub fn messenger_without_helper(
    dir: &TempDir,
    runner: Arc<Scripted>,
) -> imessage_bridge::send::Messenger {
    let scripts = dir.join("applescript");
    std::fs::create_dir_all(&scripts).expect("applescript dir");
    std::fs::write(scripts.join("send.applescript"), "-- stub").expect("stub script");
    std::fs::write(scripts.join("open.applescript"), "-- stub").expect("stub script");
    imessage_bridge::send::Messenger::with_runner(
        scripts.to_string_lossy(),
        dir.join("no-ibreact").to_string_lossy(),
        dir.join("osascript").to_string_lossy(),
        runner,
    )
}

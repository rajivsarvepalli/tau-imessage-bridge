//! The loop: watch for incoming texts, acknowledge, ask the harness, answer.
//!
//! Reading, acknowledging and delivering happen on this thread; the harness call happens on one of
//! its own. A turn that takes two hours used to hold the whole bridge for two hours — no polling,
//! no tapback on anything anybody else sent, no way to be told to stop. Now the loop keeps turning
//! beside it: up to `task.concurrency` turns at a time, one per thread, oldest thread first, and
//! every finished answer delivered here in arrival order.
//!
//! Two things are injected rather than called directly — [`crate::send::Delivery`] for anything
//! that leaves the Mac, [`crate::agent::Harness`] for the model call — so the whole loop can be
//! driven in a test without Messages, without a model, and without a permission grant.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

use crate::agent::{self, AgentResult, Harness, Turn};
use crate::approval::{self, Ask};
use crate::config::{Config, Contact, Group};
use crate::db::{self, ChatStore, Msg};
use crate::exec::Cancel;
use crate::logging::{self, clip, log};
use crate::media;
use crate::paths::now;
use crate::probe::{self, ProbeSpec};
use crate::react;
use crate::send::Delivery;
use crate::state::{State, pause_active};

/// How long an incomplete batch may sit before it is answered anyway. Somebody typing a novel
/// should not hold the reply hostage past half a minute.
const BATCH_DEADLINE_SECONDS: f64 = 30.0;

#[derive(Debug, Clone)]
pub struct Options {
    /// Log and decide, but send nothing.
    pub dry_run: bool,
    /// Ask the harness. Off only for `--no-agent`, where the acknowledgement is the whole point.
    pub use_agent: bool,
    /// Answer with this text instead of asking the harness. For plumbing tests.
    pub fake_reply: String,
}

impl Default for Options {
    /// The way the daemon runs: not a rehearsal, and the harness does the thinking.
    fn default() -> Options {
        Options {
            dry_run: false,
            use_agent: true,
            fake_reply: String::new(),
        }
    }
}

/// The typing indicator for the length of a turn.
///
/// One pulse lasts about a second and a turn lasts minutes, so the effect has to be repeated from
/// a second thread until the harness comes back. It gives up after two refusals rather than
/// fighting: a refusal usually means the composer already holds text, which means somebody is
/// typing there, and stealing their keystrokes to fake a bubble is worse than showing nothing.
///
/// The daemon's own loop is blocked in the harness call for the duration, so nothing else is
/// competing for the Accessibility API while this runs.
pub struct Ticker {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<TickerReport>>,
    interval: f64,
}

#[derive(Debug, Clone, Default)]
pub struct TickerReport {
    pub pulses: usize,
    pub reason: String,
}

impl Ticker {
    /// No floor on `interval`: Config rejects `typing_interval_seconds` below 0.5, and clamping
    /// again here would quietly ignore whatever the operator configured.
    pub fn start(
        delivery: Arc<dyn Delivery + Send + Sync>,
        interval: f64,
        give_up_after: usize,
    ) -> Ticker {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let give_up_after = give_up_after.max(1);
        let thread = std::thread::Builder::new()
            .name("typing-ticker".into())
            .spawn(move || {
                let mut report = TickerReport::default();
                let mut refused = 0usize;
                // Pulse first, then wait: they should see the bubble start when the work starts,
                // not two and a half seconds after it did.
                loop {
                    if flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let outcome = delivery.typing_hint(1, 8.0);
                    if outcome.ok {
                        report.pulses += 1;
                        refused = 0;
                    } else {
                        refused += 1;
                        report.reason = clip(&outcome.detail, 200);
                        if refused >= give_up_after {
                            break;
                        }
                    }
                    if sleep_until(&flag, interval) {
                        break;
                    }
                }
                report
            });
        Ticker {
            stop,
            thread: thread.ok(),
            interval,
        }
    }

    /// Stop the thread and hand back what it did. One pulse can take a second, so the join is
    /// bounded: a hung helper must not hang the loop that is trying to report on it.
    pub fn stop(mut self) -> TickerReport {
        self.stop.store(true, Ordering::Relaxed);
        let Some(handle) = self.thread.take() else {
            return TickerReport::default();
        };
        // Bounded join: `join` has no timeout, so poll the thread's own completion instead.
        let deadline = now() + self.interval + 6.0;
        while !handle.is_finished() && now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        handle.join().unwrap_or_default()
    }
}

/// What the loop made of an operator's message in their own thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalAnswer {
    /// It answered a request; the message is the bridge's business and never reaches a model.
    Handled,
    /// It was not an answer to a request. Carry on as though nothing happened.
    NotADecision,
}

/// Why a message in a group should get a reply, or `None` when it should not.
///
/// Three ways in, all of them "somebody spoke to it": the message opens with one of the group's
/// address words, it @-mentions the identity the bridge sends as, or it replies to a message the
/// bridge itself sent. Everything else in a group is other people talking, and staying out of that is
/// the whole reason groups are allowlisted per thread: a bridge that volunteers observations in a room
/// of four people is not a bridge, it is a participant, and nobody consented to that.
///
/// `own_handles` are the handles the bridge speaks as — the operator's, since it sends *as* them — and
/// `our_guids` the guids of messages it has already sent in that thread.
pub fn group_trigger(
    msg: &Msg,
    group: &Group,
    own_handles: &[String],
    our_guids: &[String],
) -> Option<String> {
    let text = msg.text.trim();
    if text.is_empty() {
        return None;
    }
    // "bridge, what time is it?" / "@bridge hi" / "Bridge: status". The first word only: a message that
    // merely contains the word later is somebody using it in a sentence.
    let first = text
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_start_matches('@')
        .trim_end_matches([':', ',', '.', '!', '?', ';'])
        .to_lowercase();
    if group.address_words().contains(&first) {
        return Some(format!("named:{first}"));
    }
    // A real @-mention. Apple stores the mentioned id in several shapes across versions —
    // "+15551234567", ";+15551234567", "person:…:+1555…", an email, or a chat-internal row id that
    // matches no handle at all — so this compares the digits (or whole email) at the end of each, which
    // is what survives all of those.
    if !own_handles.is_empty() && !msg.mentions.is_empty() {
        let ours: Vec<(String, String)> = own_handles
            .iter()
            .map(|handle| crate::config::handle_key(handle))
            .collect();
        let hit = msg.mentions.iter().any(|mention| {
            let (kind, value) = crate::config::handle_key(mention);
            // A chat-internal row id reduces to a couple of digits; requiring a real length stops
            // "12" from matching the tail of somebody's number.
            value.len() >= 6
                && ours.iter().any(|(our_kind, our_value)| {
                    our_kind == &kind
                        && (our_value == &value
                            || our_value.ends_with(value.as_str())
                            || value.ends_with(our_value.as_str()))
                })
        });
        if hit {
            return Some("mention".to_string());
        }
    }
    if !msg.reply_to.is_empty() && our_guids.contains(&msg.reply_to) {
        return Some("reply".to_string());
    }
    // Stores older than macOS 12 keep mentions inside the attributed body only, where they surface in
    // `text` as "@Name". Match the address words there as a last resort.
    let lower = text.to_lowercase();
    if group
        .address_words()
        .iter()
        .any(|word| lower.contains(&format!("@{word}")))
    {
        return Some("mention_in_text".to_string());
    }
    None
}

/// The turn's own thread: ask the harness, and only the harness.
///
/// Nothing in here touches state, chat.db, or the send queue — the loop does all of that when this
/// comes back, so there is one writer to `state.json` and one order to the retry queue whatever the
/// turns finish in. A panic in the harness call is caught and reported as a failed turn rather than
/// taking the thread (and the reply with it) down.
fn run_turn(
    config: Config,
    harness: Arc<dyn Harness + Send + Sync>,
    delivery: Arc<dyn Delivery + Send + Sync>,
    typing_claim: Arc<AtomicBool>,
    cancel: Cancel,
    prepared: PreparedTurn,
) -> WorkerOutcome {
    let began = now();
    // The three-dot bubble is one composer, so only the turn that claimed it may pulse it. A second
    // turn running alongside simply goes without the indicator rather than fighting for the keyboard.
    let claimed = prepared.typing_indicator
        && typing_claim
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok();
    let ticker = claimed.then(|| Ticker::start(delivery, prepared.typing_interval, 2));
    let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !prepared.fake_reply.is_empty() {
            AgentResult::new(prepared.fake_reply.clone(), 0)
        } else {
            agent::run_agent_cancelled(
                &config,
                &prepared.contact,
                &prepared.prompt,
                prepared.continue_session,
                None,
                &cancel,
                &*harness,
            )
        }
    }));
    let panicked = attempt.is_err();
    let result = attempt.unwrap_or_else(|_| AgentResult {
        text: String::new(),
        returncode: 125,
        stderr: "the turn panicked while asking the harness".to_string(),
        timed_out: false,
        cancelled: false,
        session_dir: String::new(),
    });
    let report = ticker.map(|ticker| ticker.stop());
    if claimed {
        typing_claim.store(false, Ordering::Relaxed);
    }
    WorkerOutcome {
        result,
        seconds: now() - began,
        pulses: report.as_ref().map(|r| r.pulses).unwrap_or(0),
        typing_reason: report.map(|r| r.reason).unwrap_or_default(),
        claimed,
        panicked,
    }
}

fn sleep_until(flag: &AtomicBool, seconds: f64) -> bool {
    let deadline = now() + seconds;
    while now() < deadline {
        if flag.load(Ordering::Relaxed) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    flag.load(Ordering::Relaxed)
}

/// A burst of messages in one thread, waiting for the thread to go quiet.
#[derive(Debug, Clone)]
pub struct Pending {
    pub chat_guid: String,
    pub contact: Contact,
    pub handle: String,
    pub messages: Vec<Msg>,
    pub first_seen: f64,
    pub last_seen: f64,
    pub reaction: String,
    pub reaction_reason: String,
    /// The "doing this now" line already delivered for this burst, if the first response gave one.
    pub plan: String,
    pub read_marked: bool,
    pub thread_opened: bool,
    /// Non-zero while a pause holds this burst: the messages are kept, not dropped, and are
    /// answered the moment the pause lifts.
    pub held_until: f64,
    /// The group's display name, empty in a 1:1 thread.
    pub group: String,
    /// Why this burst was worth replying to, for a group: what [`group_trigger`] returned. Kept in
    /// the state file so a restarted bridge can still say why it is about to speak in a room.
    pub addressed: String,
}

impl Pending {
    pub fn new(chat_guid: &str, contact: Contact, handle: &str, at: f64) -> Pending {
        Pending {
            chat_guid: chat_guid.to_string(),
            contact,
            handle: handle.to_string(),
            messages: Vec::new(),
            first_seen: at,
            last_seen: at,
            reaction: String::new(),
            reaction_reason: String::new(),
            plan: String::new(),
            read_marked: false,
            thread_opened: false,
            group: String::new(),
            addressed: String::new(),
            held_until: 0.0,
        }
    }

    /// The batch is finished with when it is big enough, when the thread has gone quiet, or when
    /// it has been waiting too long — whichever comes first.
    pub fn ready(&self, config: &Config, at: f64) -> bool {
        if self.messages.len() >= config.max_messages_per_turn as usize {
            return true;
        }
        if at - self.first_seen > BATCH_DEADLINE_SECONDS {
            return true;
        }
        at - self.last_seen >= config.quiet_seconds
    }
}

/// What the loop reads out of chat.db before it asks anything: history, attachments, the
/// acknowledgement, the prompt. Built on the loop's own thread, then moved to the worker with the
/// turn, because chat.db is not something two threads should be holding.
#[derive(Debug, Clone)]
pub struct PreparedTurn {
    pub chat_guid: String,
    pub contact: Contact,
    pub prompt: String,
    pub turn_number: i64,
    /// The second and later turns of a thread continue its session; the first one starts it.
    pub continue_session: bool,
    /// The "doing this now" line already sent, if any. It is what the progress update refers to.
    pub plan: String,
    /// `--reply`: answer with this instead of asking the harness.
    pub fake_reply: String,
    /// Pulse the composer for the length of this turn. Decided on the loop's thread, because it
    /// depends on whether this is a rehearsal.
    pub typing_indicator: bool,
    pub typing_interval: f64,
}

/// What a worker came back with.
#[derive(Debug, Clone)]
pub struct WorkerOutcome {
    pub result: AgentResult,
    pub seconds: f64,
    /// What the typing ticker managed to do, for the log line. `claimed` says this turn owned the
    /// composer, which is what makes "no pulses" a warning rather than nothing to report.
    pub pulses: usize,
    pub typing_reason: String,
    pub claimed: bool,
    /// The harness call panicked. Caught on the worker so the loop survives, but the thread that
    /// was supposed to answer has an answer of "that turned over", not a text.
    pub panicked: bool,
}

/// A turn that is running beside the loop rather than inside it.
pub struct InFlight {
    /// Kept because delivering the answer needs the thread, the handle and the contact's tier.
    pub entry: Pending,
    pub began: f64,
    pub turn_number: i64,
    /// Handed to the worker; flipped by the loop when the operator texts to stop.
    pub cancel: Cancel,
    pub joiner: Option<std::thread::JoinHandle<WorkerOutcome>>,
    /// How many "still working" bubbles this turn has sent.
    pub updates: usize,
}

impl InFlight {
    pub fn seconds_in(&self, at: f64) -> f64 {
        (at - self.began).max(0.0)
    }
}

/// "45m", "2h", "2h10m" — however a person would say it in a text.
pub fn elapsed(seconds: f64) -> String {
    let minutes = (seconds / 60.0).floor().max(0.0) as i64;
    let hours = minutes / 60;
    let minutes = minutes % 60;
    match (hours, minutes) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h{m}m"),
    }
}

/// The "still working" bubble. It says what is running, how long it has been running, and how to
/// stop it — in that order, because the third is the one they need if the first two are bad news.
///
/// With `stop_word` empty the last clause is dropped rather than left dangling: a bridge configured
/// with `task.stop_words: []` must not offer an instruction it will ignore.
pub fn progress_line(plan: &str, seconds: f64, stop_word: &str) -> String {
    let what = if plan.trim().is_empty() {
        "Still on it".to_string()
    } else {
        format!("Still on it: {}", clip(plan.trim(), 60))
    };
    let stop = stop_word.trim();
    if stop.is_empty() {
        return format!("{what} — {} in.", elapsed(seconds));
    }
    format!(
        "{what} — {} in. Text {} to call it off.",
        elapsed(seconds),
        stop.to_uppercase()
    )
}

/// Is this text a call to stop the running task?
///
/// The whole message has to be one of the phrases, matched case- and punctuation-insensitively. A
/// narrow match is the point: "stop by 5" and "what time does the train stop" are questions, and a
/// bridge that kills its own work on either has a worse bug than the one it is fixing.
pub fn is_stop_phrase(text: &str, words: &[String]) -> bool {
    let folded = text
        .trim()
        .to_lowercase()
        .trim_end_matches(['.', '!', '?', ' '])
        .trim()
        .to_string();
    !folded.is_empty()
        && words
            .iter()
            .any(|word| word.trim().to_lowercase() == folded)
}

pub struct Bridge {
    pub config: Config,
    pub state: State,
    pub options: Options,
    pub store: Option<ChatStore>,
    pub delivery: Arc<dyn Delivery + Send + Sync>,
    pub harness: Arc<dyn Harness + Send + Sync>,
    pub started: f64,
    pub pause_file: String,
    reopen_allowed_at: f64,
    paused_logged: bool,
    last_turn: HashMap<String, f64>,
    last_heartbeat: f64,
    last_db_error: f64,
    /// Turns running on their own threads, keyed by chat. One per thread at a time.
    in_flight: HashMap<String, InFlight>,
    /// Only one turn may pulse the composer at a time: two tickers typing into the same window is a
    /// flicker, and neither thread is the one Messages is showing.
    typing_claim: Arc<AtomicBool>,
}

impl Bridge {
    /// Wire a bridge to Messages and the configured harness.
    pub fn new(config: Config, state: State, options: Options) -> Bridge {
        let delivery = Arc::new(crate::send::Messenger::from_config(&config));
        Bridge::with_wiring(
            config,
            state,
            options,
            delivery,
            Arc::new(agent::Subprocess),
        )
    }

    /// Wire a bridge to anything that can deliver and anything that can answer. This is the
    /// embedding and testing seam.
    pub fn with_wiring(
        config: Config,
        state: State,
        options: Options,
        delivery: Arc<dyn Delivery + Send + Sync>,
        harness: Arc<dyn Harness + Send + Sync>,
    ) -> Bridge {
        let pause_file = Path::new(&state.path)
            .parent()
            .map(|p| p.join("PAUSE"))
            .unwrap_or_else(|| Path::new("PAUSE").to_path_buf())
            .to_string_lossy()
            .into_owned();
        Bridge {
            config,
            state,
            options,
            store: None,
            delivery,
            harness,
            started: now(),
            pause_file,
            reopen_allowed_at: 0.0,
            paused_logged: false,
            last_turn: HashMap::new(),
            last_heartbeat: 0.0,
            last_db_error: 0.0,
            in_flight: HashMap::new(),
            typing_claim: Arc::new(AtomicBool::new(false)),
        }
    }

    // -- setup -------------------------------------------------------------

    pub fn open(&mut self) -> Result<(), db::DatabaseUnavailable> {
        let store = match ChatStore::open(&self.config.db_path) {
            Ok(store) => store,
            Err(exc) => {
                // No Full Disk Access, or Messages is mid-rotation.
                self.record_db_access(false, &exc.to_string());
                return Err(exc);
            }
        };
        self.store = Some(store);
        self.record_db_access(true, "readable");
        let seeded = self.state.data.seeded;
        if self.config.start_mode == "new_only" && !seeded {
            let latest = self.latest_rowid();
            self.state.data.seeded = true;
            self.state.set_global_watermark(latest);
            let _ = self.state.save();
            log(
                &self.config.log_dir,
                "info",
                "seeded",
                vec![("watermark", json!(latest))],
            );
        }
        self.state.data.started_at = Some(self.started);
        let _ = self.state.save();
        Ok(())
    }

    pub fn latest_rowid(&self) -> i64 {
        self.store
            .as_ref()
            .map(ChatStore::latest_rowid)
            .unwrap_or(0)
    }

    /// Drop the open handle. Messages rotates chat.db, and a held handle keeps reading a file that
    /// is no longer there, so a permission test needs it gone.
    pub fn close_store(&mut self) {
        if let Some(store) = self.store.take() {
            store.close();
        }
    }

    /// Run a check queued by `bridge probe`, in this process, with these permissions.
    pub fn maybe_probe(&mut self) {
        let Some(spec) = probe::take(&self.config.state_dir) else {
            return;
        };
        let mut spec = spec;
        if spec.chat.is_empty() {
            if let Some((guid, handle)) = self.operator_targets().first().cloned() {
                spec.chat = guid;
                spec.handle = handle;
            }
        }
        let chat_guid = spec.chat.clone();
        // The closure needs the state to itself while the probe runs, so the probe's own
        // arguments are borrowed field-by-field rather than through `self`.
        let steps = {
            let delivery: &(dyn Delivery + Send + Sync) = &*self.delivery;
            let harness: &(dyn Harness + Send + Sync) = &*self.harness;
            let config = &self.config;
            let state = &mut self.state;
            let mut on_send = |text: &str| {
                state.note_send(&chat_guid, text);
                state.record_reply(&chat_guid);
            };
            probe::run(config, &spec, delivery, harness, &mut on_send)
        };
        self.state.data.last_probe = Some(json!({
            "at": now(),
            "kind": spec.kind,
            "chat": spec.chat,
            "steps": steps.iter().map(|step| json!({
                "step": step.step, "ok": step.ok, "detail": step.detail,
            })).collect::<Vec<_>>(),
        }));
        let _ = self.state.save();
        log(
            &self.config.log_dir,
            "info",
            "probe_done",
            vec![
                ("kind", json!(spec.kind)),
                ("summary", json!(probe::summarize(&steps))),
            ],
        );
    }

    /// What the daemon itself can read, recorded for `status`.
    ///
    /// Worth recording rather than inferring: the same check run from a terminal inherits that
    /// terminal's Full Disk Access and happily reports "readable" while the LaunchAgent is denied.
    pub fn record_db_access(&mut self, ok: bool, detail: &str) {
        let before = self
            .state
            .data
            .db_access
            .as_ref()
            .and_then(|value| value.get("ok"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.state.data.db_access = Some(json!({
            "ok": ok,
            "at": now(),
            "detail": clip(detail, 300),
        }));
        let _ = self.state.save();
        if ok && !before {
            log(
                &self.config.log_dir,
                "info",
                "db_available",
                vec![("detail", json!(detail))],
            );
        }
    }

    /// Beat on the next `tick`, whatever the interval says. Used by tests and by a daemon that has
    /// just been restarted and wants to prove it is alive immediately.
    pub fn force_heartbeat(&mut self) {
        self.last_heartbeat = 0.0;
    }

    pub fn watermark(&self) -> i64 {
        self.state.global_watermark()
    }

    pub fn set_watermark(&mut self, value: i64) {
        self.state.set_global_watermark(value);
    }

    // -- the loop ----------------------------------------------------------

    pub fn run_forever(&mut self) {
        log(
            &self.config.log_dir,
            "info",
            "start",
            vec![
                ("dry_run", json!(self.options.dry_run)),
                ("config", json!(self.config.path)),
            ],
        );
        let mut pending: HashMap<String, Pending> = HashMap::new();
        loop {
            match self.tick(&mut pending, false) {
                Ok(_) => {}
                Err(exc) => {
                    if now() - self.last_db_error > 60.0 {
                        self.last_db_error = now();
                        log(
                            &self.config.log_dir,
                            "error",
                            "db_unavailable",
                            vec![("detail", json!(exc.to_string()))],
                        );
                    }
                    self.store = None;
                    std::thread::sleep(std::time::Duration::from_secs_f64(
                        self.config.poll_seconds.max(5.0),
                    ));
                }
            }
            std::thread::sleep(std::time::Duration::from_secs_f64(self.config.poll_seconds));
        }
    }

    /// Prove the loop is alive. Without this, a quiet log and a stuck daemon look the same.
    ///
    /// The log keeps itself up on the same beat — see `maintain_logs`, called at the top of every
    /// tick. A daemon that runs for a year has to tidy its own handwriting, because nothing else
    /// will and nobody runs a cleanup command for a background job.
    pub fn heartbeat(&mut self, at: f64) {
        let interval = self.config.heartbeat_minutes * 60.0;
        if at - self.last_heartbeat < interval {
            return;
        }
        let latest = self.latest_rowid();
        self.last_heartbeat = at;
        let stats = self.state.stats();
        self.state.data.heartbeat = Some(json!({
            "at": at,
            "watermark": self.watermark(),
            "latest_rowid": latest,
            "behind": (latest - self.watermark()).max(0),
            "stats": stats,
            "pid": std::process::id(),
        }));
        let _ = self.state.save();
        log(
            &self.config.log_dir,
            "info",
            "heartbeat",
            match self.state.data.heartbeat.clone() {
                Some(Value::Object(map)) => map
                    .into_iter()
                    .map(|(key, value)| (Box::leak(key.into_boxed_str()) as &str, value))
                    .collect(),
                _ => Vec::new(),
            },
        );
    }

    /// Try again what could not be delivered earlier. Bounded by attempts and by age.
    pub fn flush_retries(&mut self, at: f64) -> usize {
        let mut sent = 0;
        for index in 0..self.state.data.retry.len() {
            let item = &self.state.data.retry[index];
            if State::retry_alive(item, at, 40, 12.0 * 3600.0) {
                continue;
            }
            // Past the window, this is not a delayed reply but a reply nobody is waiting for any
            // more. Sending a three-day-old "Still here —" would be worse than silence.
            log(
                &self.config.log_dir,
                "info",
                "retry_dropped",
                vec![
                    ("chat", json!(item.chat)),
                    ("attempts", json!(item.attempts)),
                    (
                        "age_hours",
                        json!(((at - item.since) / 3600.0 * 10.0).round() / 10.0),
                    ),
                    ("text", json!(clip(&item.text, 120))),
                ],
            );
            self.state.data.retry[index].delivered = true;
        }
        self.state.compact_retries();

        let due = self.state.due_retries(at);
        for index in due {
            let Some(item) = self.state.data.retry.get(index) else {
                continue;
            };
            let (chat, text, handle) = (item.chat.clone(), item.text.clone(), item.handle.clone());
            let outcome = self.delivery.send_text(&chat, &text, &handle, 25.0);
            if !outcome.ok {
                let attempts = self.state.data.retry[index].attempts.max(1);
                self.state.retry_failed(
                    index,
                    &outcome.detail,
                    (900.0f64).min(30.0 * attempts as f64),
                );
                log(
                    &self.config.log_dir,
                    "warn",
                    "retry_failed",
                    vec![
                        ("chat", json!(chat)),
                        ("attempts", json!(self.state.data.retry[index].attempts)),
                        ("detail", json!(clip(&outcome.detail, 160))),
                    ],
                );
                continue;
            }
            self.state.data.retry[index].delivered = true;
            self.state.note_send(&chat, &text);
            self.state.record_reply(&chat);
            self.state.stat("replies", 1);
            sent += 1;
            log(
                &self.config.log_dir,
                "info",
                "sent_after_retry",
                vec![
                    ("chat", json!(chat)),
                    ("via", json!(outcome.detail)),
                    ("text", json!(clip(&text, 120))),
                ],
            );
        }
        self.state.compact_retries();
        sent
    }

    /// Fire the scheduled sends that are due, oldest first.
    ///
    /// Three things decide whether one fires: the thread is still allowlisted (a reminder for
    /// somebody the operator has since removed must not text a stranger), the thread is not paused,
    /// and — for a scheduled *ask* — there is a free turn slot, because a 9am job should wait a tick
    /// rather than run alongside three others. Held entries stay in the queue and fire on a later
    /// tick; nothing is consumed by an attempt that did not happen.
    fn fire_schedules(&mut self, at: f64) -> usize {
        let mut due: Vec<(f64, String)> = self
            .state
            .data
            .schedules
            .iter()
            .filter(|entry| entry.due(at))
            .map(|entry| (entry.at, entry.id.clone()))
            .collect();
        due.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let any_due = !due.is_empty();
        let mut sent = 0;
        for (_, id) in due {
            let Some(index) = self
                .state
                .data
                .schedules
                .iter()
                .position(|entry| entry.id == id)
            else {
                continue;
            };
            let entry = self.state.data.schedules[index].clone();
            let Some(contact) = self.config.contact_for(&entry.handle, &entry.chat).cloned() else {
                self.state.data.schedules.remove(index);
                self.state.stat("schedules_dropped", 1);
                log(
                    &self.config.log_dir,
                    "warn",
                    "schedule_dropped",
                    vec![
                        ("id", json!(entry.id)),
                        ("chat", json!(entry.chat)),
                        ("reason", json!("not on the allowlist any more")),
                    ],
                );
                continue;
            };
            let chat = if entry.chat.is_empty() {
                match contact.chat_guids.first() {
                    Some(guid) => guid.clone(),
                    None => format!(
                        ";-;{}",
                        contact.handles.first().cloned().unwrap_or_default()
                    ),
                }
            } else {
                entry.chat.clone()
            };
            // A group guid is `service;+;chat…` and a 1:1 is `service;-;handle`, so the shape says
            // which kind of thread this is without opening the store — which is not open yet at this
            // point in the tick. Scheduling into a group obeys the same allowlist as speaking in one:
            // without this, `--chat` would be a way to talk in a room the operator refused.
            if chat.contains(";+;") && self.config.group_for(&chat).is_none() {
                self.state.data.schedules.remove(index);
                self.state.stat("schedules_dropped", 1);
                log(
                    &self.config.log_dir,
                    "warn",
                    "schedule_dropped",
                    vec![
                        ("id", json!(entry.id)),
                        ("chat", json!(chat)),
                        ("reason", json!("that group is not in `groups`")),
                    ],
                );
                continue;
            }
            if self.paused(&chat, at) {
                log(
                    &self.config.log_dir,
                    "info",
                    "schedule_held",
                    vec![("id", json!(entry.id)), ("chat", json!(chat))],
                );
                continue;
            }
            let mut pending = Pending::new(&chat, contact.clone(), &entry.handle, at);
            pending.messages.push(Msg {
                chat_guid: chat.clone(),
                handle: entry.handle.clone(),
                text: entry.text.clone(),
                ..Default::default()
            });

            // The hourly budget applies to a scheduled send exactly as it does to a reply — and it
            // is checked *here*, before the entry is consumed. `send_entry` would silently drop it
            // and the reminder would be gone with only a log line to show it was ever meant to
            // happen. Held instead, so it goes out when the hour has room.
            if self.state.replies_last_hour(&chat) >= self.config.max_replies_per_hour as usize {
                log(
                    &self.config.log_dir,
                    "info",
                    "schedule_held",
                    vec![
                        ("id", json!(entry.id)),
                        ("chat", json!(chat)),
                        ("reason", json!("the hourly reply budget is spent")),
                    ],
                );
                continue;
            }
            let kind;
            if entry.is_ask() {
                if self.in_flight.len() >= self.config.task_concurrency {
                    log(
                        &self.config.log_dir,
                        "info",
                        "schedule_held",
                        vec![
                            ("id", json!(entry.id)),
                            ("chat", json!(chat)),
                            ("reason", json!("every turn slot is busy")),
                        ],
                    );
                    continue;
                }
                kind = "ask";
                let prompt =
                    agent::build_scheduled_prompt(&self.config, &contact, &entry.prompt, entry.at);
                let turn_number = self.state.bump(&chat, "turns");
                let prepared = PreparedTurn {
                    chat_guid: chat.clone(),
                    contact: contact.clone(),
                    prompt,
                    turn_number,
                    continue_session: turn_number > 1,
                    plan: String::new(),
                    fake_reply: self.options.fake_reply.clone(),
                    typing_indicator: false,
                    typing_interval: self.config.typing_interval,
                };
                self.last_turn.insert(chat.clone(), at);
                self.spawn(pending, prepared);
            } else {
                kind = "text";
                let text = entry.text.clone();
                self.send_entry(&pending, &text);
                sent += 1;
            }
            self.state.stat("schedules", 1);
            log(
                &self.config.log_dir,
                "info",
                "schedule_fired",
                vec![
                    ("id", json!(entry.id)),
                    ("chat", json!(chat)),
                    ("kind", json!(kind)),
                    ("late_seconds", json!((at - entry.at).round())),
                    ("fired_before", json!(entry.fired)),
                ],
            );

            let mut entry = entry;
            entry.fired += 1;
            let repeats = entry.advance(at);
            let position = self
                .state
                .data
                .schedules
                .iter()
                .position(|item| item.id == entry.id);
            match (repeats, position) {
                (true, Some(index)) => {
                    log(
                        &self.config.log_dir,
                        "info",
                        "schedule_rescheduled",
                        vec![
                            ("id", json!(entry.id)),
                            ("next", json!(crate::schedule::clock(entry.at))),
                        ],
                    );
                    self.state.data.schedules[index] = entry;
                }
                (false, Some(index)) => {
                    self.state.data.schedules.remove(index);
                }
                _ => {}
            }
        }
        if any_due {
            let _ = self.state.save();
        }
        sent
    }

    /// Is this the operator's own thread — the one approvals are delivered to, and the only one a
    /// decision is accepted from?
    ///
    /// Deciding where the request came from would be the convenience version: the operator replies to
    /// the notification, so the reply lands in their thread. Accepting `ok 4f2a` from any thread is
    /// how a forwarded screenshot becomes permission.
    fn is_operator_chat(&self, chat_guid: &str) -> bool {
        if chat_guid.is_empty() {
            return false;
        }
        self.config
            .operator_chat_guids()
            .iter()
            .any(|guid| !guid.is_empty() && crate::config::same_chat_guid(guid, chat_guid))
    }

    /// Handle `ok <id>` / `no <id>` / `approvals` from the operator's thread.
    ///
    /// `NotADecision` means the text was not an answer to a request and the message goes on to be a
    /// normal turn. That is what keeps "ok that's fine, but also…" ordinary conversation rather than a
    /// half-parsed command, and it is why a bare `ok` with nothing waiting is not an error.
    fn answer_approval(&mut self, text: &str, at: f64) -> ApprovalAnswer {
        use approval::{Decision, DenyWhich, NoMatch, Status};
        let decision = approval::parse_decision(text);
        if decision == Decision::NotADecision {
            return ApprovalAnswer::NotADecision;
        }
        let open = self.state.open_approvals();
        let reply: Option<String>;
        match decision {
            Decision::List => {
                self.state.stat("ask_listed", 1);
                reply = Some(if open.is_empty() {
                    "Nothing is waiting for approval.".to_string()
                } else {
                    let lines: Vec<String> = open
                        .iter()
                        .map(|row| {
                            format!(
                                "{} — {} wants {} ({})",
                                row.id,
                                row.contact,
                                row.tools.join(","),
                                row.time_left()
                            )
                        })
                        .collect();
                    format!("{} waiting:\n{}", lines.len(), lines.join("\n"))
                });
            }
            Decision::Approve(want) => {
                let row = match approval::resolve(&want, &open) {
                    Ok(row) => row,
                    Err(NoMatch::NoneOpen) if want.is_none() => {
                        // "ok" is a word. With nothing waiting it is conversation.
                        return ApprovalAnswer::NotADecision;
                    }
                    Err(err) => {
                        self.state.stat("ask_unmatched", 1);
                        return self.approval_reply(&err.reply());
                    }
                };
                let id = row.id.clone();
                let asked_for = row.tools.join(", ");
                let requester = row.contact.clone();
                match self
                    .state
                    .decide_approval(&id, Status::Approved, "operator", at)
                {
                    Some(row) => {
                        self.state.stat("asks_approved", 1);
                        log(
                            &self.config.log_dir,
                            "info",
                            "ask_approved",
                            vec![
                                ("id", json!(id)),
                                ("chat", json!(row.chat)),
                                ("tools", json!(asked_for.clone())),
                                ("waited", json!((at - row.asked).round() as i64)),
                            ],
                        );
                        reply = Some(format!(
                            "Approved {id}: {asked_for} for {requester}. Running it now."
                        ));
                    }
                    None => reply = Some(format!("{id} was already answered or has lapsed.")),
                }
            }
            Decision::Deny(which) => {
                let ids: Vec<String> = match which {
                    DenyWhich::All => open.iter().map(|row| row.id.clone()).collect(),
                    DenyWhich::One(want) => match approval::resolve(&want, &open) {
                        Ok(row) => vec![row.id],
                        Err(NoMatch::NoneOpen) if want.is_none() => {
                            return ApprovalAnswer::NotADecision;
                        }
                        Err(err) => return self.approval_reply(&err.reply()),
                    },
                };
                if ids.is_empty() {
                    return self.approval_reply("Nothing is waiting for approval.");
                }
                let mut settled: Vec<approval::Approval> = Vec::new();
                for id in &ids {
                    if let Some(row) =
                        self.state
                            .decide_approval(id, Status::Denied, "operator", at)
                    {
                        settled.push(row);
                    }
                }
                self.state.stat("asks_denied", settled.len() as i64);
                for row in &settled {
                    log(
                        &self.config.log_dir,
                        "info",
                        "ask_denied",
                        vec![("id", json!(row.id)), ("chat", json!(row.chat))],
                    );
                    let body = approval::refused_text(&self.config, row);
                    self.tell_requester(row, &body, at);
                    // `tell_requester` records the notice, so `notify_settled_approvals` will not
                    // send it a second time on the next tick.
                }
                reply = Some(format!("Denied {}.", ids.join(", ")));
            }
            Decision::NotADecision => return ApprovalAnswer::NotADecision,
        }
        match reply {
            Some(body) => self.approval_reply(&body),
            None => ApprovalAnswer::NotADecision,
        }
    }

    /// Answer the operator in their own thread.
    fn approval_reply(&mut self, body: &str) -> ApprovalAnswer {
        let Some(target) = self.operator_target() else {
            return ApprovalAnswer::Handled;
        };
        self.send_entry(&target, body);
        ApprovalAnswer::Handled
    }

    /// Tell the thread that asked what became of it: the operator said no, or never answered.
    ///
    /// This is a fixed sentence from the config rather than a model call. "The operator said no" is
    /// the whole truth, it costs nothing, and a model asked to explain a refusal will pad it out,
    /// apologise, or — worse — suggest a way round it.
    fn tell_requester(&mut self, row: &approval::Approval, body: &str, at: f64) -> bool {
        let body = body.to_string();
        if body.is_empty() {
            return false;
        }
        let Some(mut contact) = self.config.contact_for(&row.handle, &row.chat).cloned() else {
            return false;
        };
        if !row.group.is_empty() {
            contact.group_chat = row.chat.clone();
        }
        let mut entry = Pending::new(&row.chat, contact, &row.handle, at);
        entry.group = row.group.clone();
        entry.messages.push(Msg {
            chat_guid: row.chat.clone(),
            handle: row.handle.clone(),
            text: body.clone(),
            ..Default::default()
        });
        if let Some(existing) = self
            .state
            .data
            .approvals
            .iter_mut()
            .find(|item| item.id == row.id)
        {
            existing.told_at = at;
        }
        self.send_entry(&entry, &body)
    }

    /// A turn's answer asked for a capability its tier did not give it. File it, or say why not.
    ///
    /// Four things stop a request being filed, and each gets its own log line because they need
    /// different fixes: the feature is off, the tool asked for is outside `approvals.grant`, the
    /// ask names nothing the tier does not already have, or the queue is full. Nothing here ever
    /// *runs* anything — filing a request is the only effect an `ASK` line can have, and the
    /// operator is the only one who can move it from there.
    fn file_approval_ask(&mut self, entry: &Pending, ask: &Ask, request: &str, at: f64) {
        let config = &self.config;
        if !config.approvals_enabled {
            self.state.stat("ask_ignored", 1);
            log(
                &config.log_dir,
                "info",
                "ask_ignored",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("tools", json!(ask.tools.join(","))),
                    ("reason", json!("approvals.enabled is false")),
                ],
            );
            return;
        }
        let granted = match approval::widen(
            &config.tools_for(&entry.contact),
            &ask.tools,
            &config.approval_grant_ceiling,
        ) {
            Some(tools) => tools,
            None => {
                // Either the tool is not something an approval may ever add, or the tier already has
                // it and the ask was pointless. Both are a config/harness mismatch, not an attack.
                self.state.stat("ask_refused", 1);
                log(
                    &config.log_dir,
                    "warn",
                    "ask_refused",
                    vec![
                        ("chat", json!(entry.chat_guid)),
                        ("tools", json!(ask.tools.join(","))),
                        (
                            "granted_ceiling",
                            json!(config.approval_grant_ceiling.join(",")),
                        ),
                        (
                            "reason",
                            json!(if config.approval_grant_ceiling.is_empty() {
                                "approvals.grant names nothing, so nothing may be granted"
                            } else {
                                "outside approvals.grant, or already allowed by the tier"
                            }),
                        ),
                    ],
                );
                return;
            }
        };
        let open = self.state.open_approvals();
        if let Some(existing) = open
            .iter()
            .find(|row| row.same_ask(&entry.chat_guid, &ask.tools))
        {
            // Same thread, same capability, still waiting: one notification is enough, and the
            // operator answering it will cover both messages.
            log(
                &config.log_dir,
                "info",
                "ask_merged",
                vec![
                    ("id", json!(existing.id)),
                    ("chat", json!(entry.chat_guid)),
                    ("tools", json!(ask.tools.join(","))),
                ],
            );
            return;
        }
        if open.len() >= config.approval_max_open {
            self.state.stat("ask_full", 1);
            log(
                &config.log_dir,
                "warn",
                "ask_full",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("open", json!(open.len())),
                    ("cap", json!(config.approval_max_open)),
                ],
            );
            return;
        }
        if !entry.handle.is_empty()
            && self.state.open_from_handle(&entry.handle) >= config.approval_max_open_per_contact
        {
            self.state.stat("ask_full", 1);
            log(
                &config.log_dir,
                "warn",
                "ask_full",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("handle", json!(entry.handle)),
                    ("cap", json!(config.approval_max_open_per_contact)),
                ],
            );
            return;
        }
        let mut row = approval::Approval::new(
            &entry.chat_guid,
            &entry.handle,
            &entry.contact.name,
            &entry.group,
            &ask.tools,
            &ask.why,
            request,
            at,
            config.approval_expire_seconds,
        );
        row.granted = granted;
        if !self.state.add_approval(row.clone()) {
            log(
                &config.log_dir,
                "info",
                "ask_merged",
                vec![("id", json!(row.id)), ("chat", json!(row.chat))],
            );
            return;
        }
        self.state.stat("asks", 1);
        log(
            &config.log_dir,
            "info",
            "ask_filed",
            vec![
                ("id", json!(row.id)),
                ("chat", json!(row.chat)),
                ("handle", json!(row.handle)),
                ("tools", json!(row.tools.join(","))),
                ("why", json!(clip(&row.why, 120))),
                ("expires", json!(crate::schedule::clock(row.expires))),
            ],
        );
        self.notify_operator(row, at);
        let _ = self.state.save();
    }

    /// Put the request in front of the operator, in their own thread.
    ///
    /// The hourly budget holds a notification rather than dropping it: an approval nobody was told
    /// about is indistinguishable from one that was never asked. `notified_at` stays 0 until the send
    /// actually goes, so the next tick tries again.
    fn notify_operator(&mut self, row: approval::Approval, at: f64) {
        let Some(target) = self.operator_target() else {
            self.state.stat("ask_undeliverable", 1);
            log(
                &self.config.log_dir,
                "warn",
                "ask_undeliverable",
                vec![
                    ("id", json!(row.id)),
                    (
                        "reason",
                        json!("no operator thread on the allowlist to ask in"),
                    ),
                ],
            );
            return;
        };
        if self.paused(&target.chat_guid, at) {
            log(
                &self.config.log_dir,
                "info",
                "ask_held",
                vec![("id", json!(row.id)), ("chat", json!(target.chat_guid))],
            );
            return;
        }
        if self.state.replies_last_hour(&target.chat_guid)
            >= self.config.max_replies_per_hour as usize
        {
            log(
                &self.config.log_dir,
                "info",
                "ask_held",
                vec![
                    ("id", json!(row.id)),
                    ("chat", json!(target.chat_guid)),
                    (
                        "reason",
                        json!("the operator thread's hourly budget is spent"),
                    ),
                ],
            );
            return;
        }
        let text = row.notification(&self.config);
        // An attempt is being made, so note the time: the retry pass uses this to keep a bridge whose
        // delivery is broken from queueing a fresh copy every couple of seconds. A request merely
        // *held* (paused thread, spent budget) returns before here and stays eligible immediately.
        let key = format!("approval:{}", row.id);
        self.state.mark_notice(&key);
        // Only mark it notified if the message actually went. `send_entry` says so, and the difference
        // matters: a request flagged as notified will never be retried, so the operator would never be
        // told and the ask would lapse as though it had been answered.
        if self.send_entry(&target, &text) {
            if let Some(existing) = self
                .state
                .data
                .approvals
                .iter_mut()
                .find(|item| item.id == row.id)
            {
                existing.notified_at = crate::paths::now();
            }
        }
    }

    /// The operator's own thread as a send target.
    ///
    /// The guid comes from the store when it can (`find_direct_chat`), because that is the only
    /// address `chat id …` accepts; the handle is what `send.applescript` falls back to. Both are
    /// already assembled for the unlisted-sender notice, so approvals ask the same place that
    /// already works rather than inventing a second idea of where the operator lives.
    fn operator_target(&self) -> Option<Pending> {
        let contact = self.config.operator_contact()?.clone();
        let (chat_guid, handle) = self
            .operator_targets()
            .into_iter()
            .find(|(guid, _)| !guid.is_empty())
            .or_else(|| self.operator_targets().into_iter().next())
            .filter(|(_, handle)| !handle.is_empty())?;
        // No thread in the store yet: addressing by handle sends it as a new message.
        let guid = if chat_guid.is_empty() {
            format!(";-;{handle}")
        } else {
            chat_guid
        };
        let mut entry = Pending::new(&guid, contact, &handle, crate::paths::now());
        entry.messages.push(Msg {
            handle: handle.clone(),
            text: "approval request".into(),
            ..Default::default()
        });
        Some(entry)
    }

    /// Anything the operator has been told about that never got an answer?
    ///
    /// A request settled while the bridge was not looking — denied from a terminal, or refused by a
    /// config change — still owes the person who asked an answer.
    ///
    /// The text path tells them inline; this catches everything else, so `bridge deny 4f2a1b` at a
    /// keyboard and `no 4f2a1b` by phone reach the same sentence in the requesting thread. Without it,
    /// the CLI would be the way to refuse somebody *silently* — the one outcome this feature is built
    /// to make impossible.
    fn notify_settled_approvals(&mut self, at: f64) {
        // Two steps, because `paused` needs `&self` while the approvals list is borrowed: collect the
        // candidates first, then drop the ones the thread does not want disturbed.
        let candidates: Vec<approval::Approval> = self
            .state
            .data
            .approvals
            .iter()
            .filter(|row| row.status == approval::Status::Denied && row.told_at == 0.0)
            .cloned()
            .collect();
        let owed: Vec<approval::Approval> = candidates
            .into_iter()
            .filter(|row| !self.paused(&row.chat, at))
            .collect();
        for row in owed {
            let body = approval::refused_text(&self.config, &row);
            if self.tell_requester(&row, &body, at) {
                log(
                    &self.config.log_dir,
                    "info",
                    "ask_outcome_sent",
                    vec![
                        ("id", json!(row.id)),
                        ("chat", json!(row.chat)),
                        ("by", json!(row.by)),
                    ],
                );
            }
        }
    }

    /// Anything the operator has been told about that never got an answer?
    ///
    /// Lapsing quietly is the failure this avoids: the correspondent is still waiting for the build,
    /// and nobody told them the ask died. One line from the config, no model call.
    fn expire_approvals(&mut self, at: f64) {
        let lapsed = self.state.expire_approvals(at);
        for row in lapsed {
            self.state.stat("asks_expired", 1);
            let body = self.config.approval_expired_text.clone();
            if !body.is_empty() && !self.paused(&row.chat, at) {
                self.tell_requester(&row, &body, at);
            }
            if !body.is_empty() && self.paused(&row.chat, at) {
                log(
                    &self.config.log_dir,
                    "info",
                    "ask_expired_held",
                    vec![("id", json!(row.id)), ("chat", json!(row.chat))],
                );
            }
            log(
                &self.config.log_dir,
                "info",
                "ask_expired",
                vec![
                    ("id", json!(row.id)),
                    ("chat", json!(row.chat)),
                    ("tools", json!(row.tools.join(","))),
                    ("asked_ago", json!((at - row.asked).round() as i64)),
                ],
            );
        }
    }

    /// Retry the notifications that could not go when the ask happened.
    fn retry_approval_notices(&mut self, at: f64) {
        let waiting: Vec<approval::Approval> = self
            .state
            .data
            .approvals
            .iter()
            .filter(|row| row.status == approval::Status::Open && row.notified_at == 0.0)
            .cloned()
            .collect();
        // At most one attempt per request every two minutes. Only un-notified rows are picked up, so
        // this cannot double-send once a notification lands — but when delivery is failing outright
        // (no AppleScript, Messages not running) it would otherwise queue a fresh retry item on every
        // two-second tick, and the retry queue is capped: the notification would push out the real
        // replies that are waiting in it.
        for row in waiting {
            let key = format!("approval:{}", row.id);
            if at - self.state.last_notice(&key) < 120.0 {
                continue; // an attempt already went out very recently; do not stampede the queue
            }
            self.notify_operator(row, at);
        }
    }

    /// Run the turns the operator has approved, one per approval.
    ///
    /// Approval is not execution: the widened turn goes through the same thread machinery as any
    /// other, so it is bounded by the concurrency slots, the hourly budget, the pause, and the
    /// stop-word like everything else. What differs is one field — the tools this turn's argv gets.
    fn deliver_approvals(&mut self, at: f64) -> usize {
        let approved = self.state.approved_approvals();
        let mut started = 0usize;
        for row in approved {
            if self.in_flight.contains_key(&row.chat) {
                log(
                    &self.config.log_dir,
                    "info",
                    "approved_held",
                    vec![
                        ("id", json!(row.id)),
                        ("reason", json!("a turn is already running there")),
                    ],
                );
                continue;
            }
            if self.in_flight.len() >= self.config.task_concurrency {
                log(
                    &self.config.log_dir,
                    "info",
                    "approved_held",
                    vec![
                        ("id", json!(row.id)),
                        ("reason", json!("every turn slot is busy")),
                    ],
                );
                continue;
            }
            if self.paused(&row.chat, at) {
                log(
                    &self.config.log_dir,
                    "info",
                    "approved_held",
                    vec![
                        ("id", json!(row.id)),
                        ("reason", json!("the thread is paused")),
                    ],
                );
                continue;
            }
            // An approval is a turn, not a bypass: it waits behind whatever else this thread is
            // doing, on the same spacing rule every other turn obeys.
            let gap = at - self.last_turn.get(&row.chat).copied().unwrap_or(0.0);
            if gap < self.config.min_seconds_between_turns {
                log(
                    &self.config.log_dir,
                    "info",
                    "approved_held",
                    vec![
                        ("id", json!(row.id)),
                        ("reason", json!("the thread is inside its minimum turn gap")),
                        (
                            "seconds_left",
                            json!((self.config.min_seconds_between_turns - gap).round() as i64),
                        ),
                    ],
                );
                continue;
            }
            let Some(mut contact) = self.config.contact_for(&row.handle, &row.chat).cloned() else {
                // Off the allowlist since the ask. A grant is not a way to stay in a conversation
                // somebody has left. `settle`, not `decide_approval`: this row is already approved,
                // and an unsettled one would be re-examined on every tick.
                self.state
                    .settle(&row.id, approval::Status::Denied, "contact removed", at);
                self.state.stat("ask_dropped_contact", 1);
                log(
                    &self.config.log_dir,
                    "warn",
                    "ask_dropped",
                    vec![
                        ("id", json!(row.id)),
                        ("reason", json!("the asker is no longer on the allowlist")),
                    ],
                );
                continue;
            };
            // Recomputed from the config that exists *now*, not the `granted` stored at ask time: if
            // the operator tightened a tier or the grant list between the ask and the yes, the yes
            // covers less than it appeared to, and the safe reading is to refuse rather than run the
            // wider of the two.
            let granted = match approval::widen(
                &self.config.tools_for(&contact),
                &row.tools,
                &self.config.approval_grant_ceiling,
            ) {
                Some(tools) => tools,
                None => {
                    // The config moved under the approval between the ask and the answer. Refusing to
                    // widen is the only safe reading of that: the operator approved a set of names,
                    // and this turn cannot run a superset of what they read.
                    //
                    // Closed directly rather than through `decide_approval`, which only settles *open*
                    // rows: this one is approved, and leaving it approved would retry it on every tick
                    // and fill the log with the same refusal forever.
                    self.state
                        .settle(&row.id, approval::Status::Denied, "config changed", at);
                    log(
                        &self.config.log_dir,
                        "warn",
                        "ask_stale",
                        vec![
                            ("id", json!(row.id)),
                            ("tools", json!(row.tools.join(","))),
                            (
                                "reason",
                                json!("no longer grantable under the current config"),
                            ),
                        ],
                    );
                    continue;
                }
            };
            if contact.in_group() || !row.group.is_empty() {
                contact.group_chat = row.chat.clone();
            }
            contact.tools = Some(granted.clone());
            let prompt = agent::build_approval_prompt(&self.config, &contact, &row, &granted);
            let turn_number = self.state.bump(&row.chat, "turns");
            let mut pending = Pending::new(&row.chat, contact.clone(), &row.handle, at);
            pending.group = row.group.clone();
            pending.addressed = format!("approved:{}", row.id);
            pending.messages.push(Msg {
                chat_guid: row.chat.clone(),
                handle: row.handle.clone(),
                text: row.request.clone(),
                ..Default::default()
            });
            let prepared = PreparedTurn {
                chat_guid: row.chat.clone(),
                contact,
                prompt,
                turn_number,
                // The session is the point of an approval: the earlier turn did the thinking, and the
                // widened one continues it rather than starting over.
                continue_session: turn_number > 1,
                plan: String::new(),
                fake_reply: self.options.fake_reply.clone(),
                typing_indicator: false,
                typing_interval: self.config.typing_interval,
            };
            self.state.mark_approval_run(&row.id, at);
            self.state.stat("asks_granted", 1);
            self.last_turn.insert(row.chat.clone(), at);
            self.spawn(pending, prepared);
            started += 1;
            log(
                &self.config.log_dir,
                "info",
                "ask_granted",
                vec![
                    ("id", json!(row.id)),
                    ("chat", json!(row.chat)),
                    ("tools", json!(row.tools.join(","))),
                    ("turn", json!(turn_number)),
                    ("waited", json!((at - row.asked).round() as i64)),
                ],
            );
        }
        if started > 0 {
            let _ = self.state.save();
        }
        started
    }

    /// One pass of the loop. Public because `bridge once` and any embedder call it directly.
    pub fn tick(
        &mut self,
        pending: &mut HashMap<String, Pending>,
        once: bool,
    ) -> Result<usize, db::DatabaseUnavailable> {
        let at = now();
        // Housekeeping first, before anything that could bail out: a bridge with no Full Disk
        // Access still writes a log, and tidying it is the one thing that must not depend on the
        // database it cannot read.
        logging::tidy(&self.config);
        // Diagnostics run even while disarmed: that is the state you install into.
        self.maybe_probe();
        self.maybe_rewind();
        if !self.options.dry_run && pause_active(&self.pause_file, Some(at)) {
            // A rehearsal sends nothing, so the arm/disarm switch does not apply to it.
            if !self.paused_logged {
                log(
                    &self.config.log_dir,
                    "info",
                    "paused",
                    vec![("file", json!(self.pause_file))],
                );
                self.paused_logged = true;
            }
            self.heartbeat(at);
            return Ok(0);
        }
        self.paused_logged = false;
        // Everything that needs only Messages happens before opening chat.db: an answer that came
        // back on a worker, a reminder that is due, and a reply that has been waiting to be
        // delivered. A bridge that has lost Full Disk Access can still deliver the three of them,
        // and "no messages can arrive" is exactly when a scheduled send matters most.
        let mut sent = self.reap_in_flight(at);
        sent += self.fire_schedules(at);
        self.expire_approvals(at);
        self.notify_settled_approvals(at);
        self.retry_approval_notices(at);
        sent += self.flush_retries(at);
        if self.store.is_none() {
            self.open()?;
        }
        self.collect(pending, at);
        if once {
            // A single poll has no "wait and see if more arrives"; answer what landed.
            for entry in pending.values_mut() {
                entry.first_seen = 0.0;
                entry.last_seen = 0.0;
            }
        }
        // What `due_turns` started is not what this tick finished: a turn delivered on a later poll
        // is counted there, so a caller summing ticks counts each answer once.
        let _started = self.due_turns(pending, at);
        // After `collect`, not before: the operator's `ok 4f2a1b` arrives *in* this tick's inbound
        // pass, and an approval that waits for the next poll to be noticed is a turn that visibly
        // stalls. It still only runs where the thread has room — the concurrency slots, the pause and
        // the hourly budget are all checked here as they are for any other turn.
        sent += self.deliver_approvals(at);
        if once {
            // `bridge once` has nowhere to come back to, so it waits for the turns it started.
            sent += self.drain_in_flight();
        }
        self.publish_running(at);
        let _ = self.state.save();
        self.heartbeat(at);
        Ok(sent)
    }

    /// Read new rows, sort them into per-thread pending, and handle the ones we will not answer.
    pub fn collect(&mut self, pending: &mut HashMap<String, Pending>, at: f64) -> usize {
        let limit = 400;
        let watermark = self.watermark();
        let mut rows = match self.store.as_mut() {
            Some(store) => store.rows_after(watermark, limit),
            None => return 0,
        };
        if rows.is_empty() {
            self.maybe_reopen();
            return 0;
        }
        // Attachments resolve from chat.db too, and doing it here keeps the per-message loop below
        // from re-opening the store while holding a borrow of it.
        let mut resolved: HashMap<i64, Vec<String>> = HashMap::new();
        if let Some(store) = self.store.as_mut() {
            for msg in rows.iter_mut().filter(|m| m.has_attachments) {
                resolved.insert(msg.rowid, store.attachment_paths(msg.rowid));
            }
        }
        for mut msg in rows {
            self.set_watermark(self.watermark().max(msg.rowid));
            if msg.is_reaction || msg.system || msg.spam || msg.error != 0 {
                continue;
            }
            if !(msg.item_type == 0 || msg.item_type == 1) {
                continue;
            }
            // Resolved before the outbound branch, not after it: `note_outbound` has to be able to
            // see that a text-less row carries an image, or a photo the operator sent by hand from
            // their phone looks like an empty row and never counts as a handoff.
            if let Some(paths) = resolved.get(&msg.rowid) {
                msg.attachments = paths.clone();
            }
            if msg.from_me {
                self.note_outbound(&msg);
                continue;
            }
            if msg.text.is_empty() && !msg.has_attachments {
                continue;
            }
            // A group is three decisions, in this order: is the thread allowlisted, is the sender,
            // and did anybody actually speak to the bridge. Anything that fails one of them is
            // context — still in the history the next addressed turn reads, never a reply of its own.
            let group = if msg.is_group {
                match self.config.group_for(&msg.chat_guid) {
                    Some(group) => Some(group.clone()),
                    None => {
                        self.note_unlisted_group(&msg, at);
                        continue;
                    }
                }
            } else {
                None
            };
            // Look a group sender up by handle only. A Contact's `chat_guids` name 1:1 threads, and a
            // group's guid must never be what qualifies somebody for a turn.
            let lookup_chat = if group.is_some() {
                ""
            } else {
                msg.chat_guid.as_str()
            };
            let contact = match self.config.contact_for(&msg.handle, lookup_chat) {
                Some(contact) => {
                    let mut contact = contact.clone();
                    if group.is_some() {
                        // Tier and limits stay the speaker's; the workspace and the Tau session become
                        // the group's, so a group never continues somebody's private conversation.
                        contact.group_chat = msg.chat_guid.clone();
                    }
                    contact
                }
                None => {
                    if let Some(group) = &group {
                        log(
                            &self.config.log_dir,
                            "debug",
                            "group_context",
                            vec![
                                ("chat", json!(msg.chat_guid)),
                                ("group", json!(group.name)),
                                ("handle", json!(msg.handle)),
                                ("why", json!("sender_not_allowlisted")),
                            ],
                        );
                        continue;
                    }
                    self.note_unlisted(&msg);
                    continue;
                }
            };
            let mut addressed = String::new();
            if let Some(group) = &group {
                let ours = self.operator_handles();
                let guids = self.state.bridge_guids(&msg.chat_guid);
                match group_trigger(&msg, group, &ours, &guids) {
                    Some(reason) => addressed = reason,
                    None => {
                        log(
                            &self.config.log_dir,
                            "debug",
                            "group_context",
                            vec![
                                ("chat", json!(msg.chat_guid)),
                                ("group", json!(group.name)),
                                ("handle", json!(msg.handle)),
                                ("why", json!("not_addressed")),
                            ],
                        );
                        continue;
                    }
                }
            }
            let until = if self.paused(&msg.chat_guid, at) {
                self.state.paused_until(&msg.chat_guid)
            } else {
                0.0
            };
            log(
                &self.config.log_dir,
                "info",
                "inbound",
                vec![
                    ("chat", json!(msg.chat_guid)),
                    ("rowid", json!(msg.rowid)),
                    ("handle", json!(msg.handle)),
                    ("chars", json!(msg.text.chars().count())),
                    ("already_read", json!(msg.read())),
                    ("attachments", json!(msg.attachments.len())),
                ],
            );
            // An answer to an approval is the bridge's own bookkeeping, not a message for the next
            // turn: `ok 4f2a1b` answered by a model is a paragraph about what it would do with bash.
            // Narrow match, operator tier, operator's own thread only.
            if self.config.approvals_enabled
                && contact.tier == "operator"
                && self.is_operator_chat(&msg.chat_guid)
                && self.answer_approval(&msg.text, at) == ApprovalAnswer::Handled
            {
                continue;
            }
            // "stop" in a thread whose task is still running is an instruction to the bridge, not a
            // question for the next turn. Only the operator can call a task off, and only with the
            // whole message: "stop by 5" stays a question about a time.
            if contact.tier == "operator"
                && is_stop_phrase(&msg.text, &self.config.stop_words)
                && self.in_flight.contains_key(&msg.chat_guid)
            {
                if let Some(flight) = self.in_flight.get_mut(&msg.chat_guid) {
                    flight.cancel.cancel();
                    log(
                        &self.config.log_dir,
                        "info",
                        "turn_stop_requested",
                        vec![
                            ("chat", json!(msg.chat_guid)),
                            ("turn", json!(flight.turn_number)),
                            ("minutes_in", json!((flight.seconds_in(at) / 60.0).round())),
                            ("text", json!(clip(&msg.text, 80))),
                        ],
                    );
                }
                continue;
            }
            let fresh = !pending.contains_key(&msg.chat_guid);
            let chat_guid = msg.chat_guid.clone();
            let text = msg.text.clone();
            let handle = msg.handle.clone();
            let entry = pending
                .entry(chat_guid.clone())
                .or_insert_with(|| Pending::new(&chat_guid, contact.clone(), &handle, at));
            entry.messages.push(msg);
            entry.last_seen = at;
            entry.contact = contact.clone();
            entry.group = group.map(|group| group.name).unwrap_or_default();
            if !addressed.is_empty() {
                entry.addressed = addressed.clone();
            }
            if until > at {
                // Held, not dropped. A pause means "stay quiet for a bit", not "lose what arrives
                // during it": these become the next turn the moment it lifts.
                if entry.held_until == 0.0 {
                    self.state.stat("held", 1);
                    log(
                        &self.config.log_dir,
                        "info",
                        "held",
                        vec![
                            ("chat", json!(chat_guid)),
                            ("until", json!(until)),
                            ("text", json!(clip(&text, 80))),
                        ],
                    );
                }
                entry.held_until = entry.held_until.max(until);
                continue;
            }
            if fresh && self.config.ack_immediate {
                // Acknowledge on the first sight of the thread, not after the batch settles: they
                // should see the reaction while they are still looking at the thread.
                self.mark_read(entry);
                self.react_to(entry, &text);
            }
        }
        let _ = self.state.save();
        pending.len()
    }

    pub fn due_turns(&mut self, pending: &mut HashMap<String, Pending>, at: f64) -> usize {
        // A held thread's messages stay queued and are answered the moment the pause lifts, rather
        // than being skipped and lost — the hold tracks the live pause, not a deadline.
        // A thread with a turn still running gets its new messages queued for the next turn. Two
        // turns in one thread at once would be two model calls continuing the same session.
        let running: Vec<String> = self.in_flight.keys().cloned().collect();
        let mut due: Vec<String> = pending
            .iter()
            .filter(|(guid, entry)| entry.ready(&self.config, at) && !self.paused(guid, at))
            .filter(|(guid, _)| !running.contains(guid))
            .map(|(guid, _)| guid.clone())
            .collect();
        due.sort();
        let mut started = 0;
        for guid in due {
            // One turn per thread at a time, however many threads are being answered at once.
            let gap = at - self.last_turn.get(&guid).copied().unwrap_or(0.0);
            if gap < self.config.min_seconds_between_turns {
                continue;
            }
            if self.in_flight.len() >= self.config.task_concurrency {
                // Someone else's build is still running. Their reply is not more urgent than this
                // one; whoever has waited longest goes first, and the rest are picked up on a tick
                // after that, while the long turn keeps running.
                break;
            }
            let Some(mut entry) = pending.remove(&guid) else {
                continue;
            };
            self.last_turn.insert(guid.clone(), at);
            // A bug in one turn must not take the loop down: the next text would go unanswered,
            // silently, and the operator would only find out from the person who did not get a
            // reply. A panic is caught, logged, and counted.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.prepare_turn(&mut entry)
                    .map(|prepared| (entry, prepared))
            }));
            match outcome {
                Ok(Ok((entry, Some(prepared)))) => {
                    self.spawn(entry, prepared);
                    started += 1;
                }
                // The turn was skipped without asking the harness (`--no-agent`), so there is
                // nothing to deliver and nothing running.
                Ok(Ok((_, None))) => {}
                Ok(Err(exc)) => {
                    self.state.stat("errors", 1);
                    log(
                        &self.config.log_dir,
                        "error",
                        "turn_failed",
                        vec![("chat", json!(guid)), ("detail", json!(exc.to_string()))],
                    );
                }
                Err(_) => {
                    self.state.stat("errors", 1);
                    log(
                        &self.config.log_dir,
                        "error",
                        "turn_failed",
                        vec![
                            ("chat", json!(guid)),
                            (
                                "detail",
                                json!("the turn panicked; the loop is still running"),
                            ),
                        ],
                    );
                }
            }
        }
        started
    }

    /// Everything a turn needs that must happen on the loop's own thread: read the history and the
    /// attachments out of chat.db, acknowledge, work out the prompt.
    ///
    /// `None` means there is nothing to ask — `--no-agent`, or a turn the options say to skip.
    fn prepare_turn(&mut self, entry: &mut Pending) -> crate::error::Result<Option<PreparedTurn>> {
        let config = self.config.clone();
        let cap = config.max_messages_per_turn as usize;
        let dropped = entry.messages.len().saturating_sub(cap);
        let messages: Vec<Msg> = entry.messages.iter().take(cap).cloned().collect();
        if dropped > 0 {
            log(
                &config.log_dir,
                "warn",
                "batch_truncated",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("answered", json!(messages.len())),
                    ("dropped", json!(dropped)),
                ],
            );
        }
        let history = self.history_for(entry);
        let mut turn = Turn {
            contact: entry.contact.clone(),
            chat_guid: entry.chat_guid.clone(),
            handle: entry.handle.clone(),
            messages,
            attachments: Vec::new(),
            history,
            reaction: entry.reaction.clone(),
            reaction_reason: entry.reaction_reason.clone(),
            plan: entry.plan.clone(),
            group: entry.group.clone(),
            addressed: entry.addressed.clone(),
            participants: self.participants_for(&entry.chat_guid, entry.contact.in_group()),
        };
        let turn_number = self.state.bump(&entry.chat_guid, "turns");
        turn.attachments = self.attachments_for(&turn, &entry.contact);
        if entry.reaction.is_empty() {
            // Either immediate acknowledgement is off, or the reaction landed before attachments
            // were resolved and the text alone was ambiguous.
            self.mark_read(entry);
            self.react_to(entry, &turn.body());
            turn.reaction = entry.reaction.clone();
            turn.reaction_reason = entry.reaction_reason.clone();
        }

        if !self.options.use_agent {
            log(
                &config.log_dir,
                "info",
                "agent_skipped",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("text", json!(clip(&turn.body(), 120))),
                ],
            );
            return Ok(None);
        }
        let prompt = agent::build_prompt(&config, &turn);
        Ok(Some(PreparedTurn {
            chat_guid: entry.chat_guid.clone(),
            contact: entry.contact.clone(),
            prompt,
            turn_number,
            continue_session: turn_number > 1,
            plan: entry.plan.clone(),
            fake_reply: self.options.fake_reply.clone(),
            // The typing pulse types into the focused composer, which in a group belongs to whoever's
            // window is up. Never pulse for a group turn.
            typing_indicator: !self.options.dry_run
                && config.typing_indicator
                && !entry.contact.in_group(),
            typing_interval: config.typing_interval,
        }))
    }

    /// Hand a prepared turn to its own thread and carry on polling.
    fn spawn(&mut self, entry: Pending, prepared: PreparedTurn) {
        let config = self.config.clone();
        // A placeholder is a real message, and it goes before the answer — which, with the turn
        // running beside the loop now, means before the turn starts rather than after it.
        if !self.options.dry_run
            && !prepared.typing_indicator
            && !config.typing_placeholder.is_empty()
        {
            log(
                &config.log_dir,
                "info",
                "typing_placeholder",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("text", json!(config.typing_placeholder.clone())),
                ],
            );
            let placeholder = config.typing_placeholder.clone();
            self.send_entry(&entry, &placeholder);
        }
        let cancel = Cancel::new();
        let harness = Arc::clone(&self.harness);
        let delivery = Arc::clone(&self.delivery);
        let typing_claim = Arc::clone(&self.typing_claim);
        let flag = cancel.clone();
        let chat_guid = entry.chat_guid.clone();
        let turn_number = prepared.turn_number;
        let worker_config = config.clone();
        let joiner = std::thread::Builder::new()
            .name(format!("turn:{}", clip(&chat_guid, 40)))
            .spawn(move || {
                run_turn(
                    worker_config,
                    harness,
                    delivery,
                    typing_claim,
                    flag,
                    prepared,
                )
            });
        match joiner {
            Ok(joiner) => {
                self.in_flight.insert(
                    chat_guid,
                    InFlight {
                        entry,
                        began: now(),
                        turn_number,
                        cancel,
                        joiner: Some(joiner),
                        updates: 0,
                    },
                );
            }
            // No thread could be started — the process is out of them. Say so rather than let the
            // messages vanish with the queue they were taken out of.
            Err(exc) => {
                self.state.stat("errors", 1);
                log(
                    &config.log_dir,
                    "error",
                    "turn_failed",
                    vec![
                        ("chat", json!(entry.chat_guid)),
                        ("detail", json!(format!("could not start the turn: {exc}"))),
                    ],
                );
            }
        }
    }

    /// Pick up the turns that have finished, and tell the waiting threads their task is alive.
    ///
    /// Delivery happens here, on the loop's thread, and nowhere else: one writer to `state.json`,
    /// one order to the retry queue, and one place the rate limits are counted.
    fn reap_in_flight(&mut self, at: f64) -> usize {
        let mut delivered = 0;
        let updates: Vec<String> = self
            .in_flight
            .iter()
            .filter(|(_, flight)| self.update_due(flight, at))
            .map(|(guid, _)| guid.clone())
            .collect();
        for guid in updates {
            self.send_update(&guid, at);
        }
        let finished: Vec<String> = self
            .in_flight
            .iter()
            .filter(|(_, flight)| {
                flight
                    .joiner
                    .as_ref()
                    .map(|joiner| joiner.is_finished())
                    .unwrap_or(true)
            })
            .map(|(guid, _)| guid.clone())
            .collect();
        for guid in finished {
            if let Some(flight) = self.in_flight.remove(&guid) {
                self.finish_turn(flight, at);
                delivered += 1;
            }
        }
        delivered
    }

    /// Wait for every running turn and deliver it. This is what `bridge once` does: the command has
    /// nowhere to come back to, so it stays for the answer however long the work takes.
    fn drain_in_flight(&mut self) -> usize {
        let mut delivered = 0;
        while !self.in_flight.is_empty() {
            let at = now();
            let finished: Vec<String> = self
                .in_flight
                .iter()
                .filter(|(_, flight)| {
                    flight
                        .joiner
                        .as_ref()
                        .map(|joiner| joiner.is_finished())
                        .unwrap_or(true)
                })
                .map(|(guid, _)| guid.clone())
                .collect();
            for guid in finished {
                if let Some(flight) = self.in_flight.remove(&guid) {
                    self.finish_turn(flight, at);
                    delivered += 1;
                }
            }
            if self.in_flight.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        delivered
    }

    /// Is this turn owed a "still working" bubble?
    fn update_due(&self, flight: &InFlight, at: f64) -> bool {
        let minutes = self.config.task_update_minutes;
        if minutes <= 0.0 || flight.updates >= self.config.task_max_updates {
            return false;
        }
        // The first is due one interval in, the second two intervals in, and so on — so the updates
        // are spaced by the interval rather than all landing the moment the cap is reached.
        flight.seconds_in(at) >= (flight.updates as f64 + 1.0) * minutes * 60.0
    }

    fn send_update(&mut self, guid: &str, at: f64) {
        let Some(flight) = self.in_flight.get_mut(guid) else {
            return;
        };
        flight.updates += 1;
        let entry = flight.entry.clone();
        let seconds = flight.seconds_in(at);
        // Empty when stop-by-text is switched off, which `progress_line` reads as "do not offer the
        // instruction".
        let stop_word = self.config.stop_words.first().cloned().unwrap_or_default();
        let line = progress_line(&flight.entry.plan, seconds, &stop_word);
        log(
            &self.config.log_dir,
            "info",
            "progress_update",
            vec![
                ("chat", json!(guid)),
                ("turn", json!(flight.turn_number)),
                ("update", json!(flight.updates)),
                ("minutes_in", json!((seconds / 60.0).round())),
                ("text", json!(clip(&line, 120))),
            ],
        );
        self.send_entry(&entry, &line);
    }

    /// Deliver the answer a worker came back with. Whether or not a text went out, the turn is
    /// done: a `NO_REPLY` and a failure line are both answers as far as the loop is concerned.
    fn finish_turn(&mut self, flight: InFlight, at: f64) {
        let config = self.config.clone();
        let guid = flight.entry.chat_guid.clone();
        let seconds = flight.seconds_in(at);
        let outcome = flight.joiner.and_then(|joiner| joiner.join().ok());
        let (result, worked, pulses, typing_reason, typed, panicked) = match outcome {
            Some(work) => (
                work.result,
                work.seconds,
                work.pulses,
                work.typing_reason,
                work.claimed,
                work.panicked,
            ),
            // The worker panicked, or was never started. Either way the thread is gone and this
            // thread still owes somebody an answer.
            None => (
                AgentResult {
                    text: String::new(),
                    returncode: 125,
                    stderr: "the turn's worker thread died".to_string(),
                    timed_out: false,
                    cancelled: false,
                    session_dir: String::new(),
                },
                seconds,
                0,
                String::new(),
                false,
                true,
            ),
        };
        if panicked {
            // The same event the serial loop logged when a turn blew up, so "the loop is still
            // alive but that one died" is still one grep away.
            self.state.stat("errors", 1);
            log(
                &config.log_dir,
                "error",
                "turn_failed",
                vec![
                    ("chat", json!(&guid)),
                    ("turn", json!(flight.turn_number)),
                    ("detail", json!(clip(&result.stderr, 200))),
                ],
            );
        }
        if typed {
            // The indicator is reported whether or not it worked: zero pulses means Accessibility is
            // not letting this process type, which is the thing the operator needs to know.
            log(
                &config.log_dir,
                if pulses > 0 { "info" } else { "warn" },
                "typing_indicator",
                vec![
                    ("chat", json!(&guid)),
                    ("pulses", json!(pulses)),
                    ("detail", json!(clip(&typing_reason, 200))),
                ],
            );
        }
        // Attachment requests come out of the answer before it is cleaned or rewritten: both of
        // those truncate, and a path cut at a sentence boundary is a file that does not exist.
        let (body, wanted, dropped_files) =
            agent::split_attachments(&result.text, config.max_outbound_files);
        // An `ASK tools | why` line is a request to the operator, not part of the answer, so it comes
        // out here too — before cleaning, which truncates, and half a tool list is worth nothing.
        let (body, ask, dropped_asks) = approval::split_asks(&body);
        let reply = agent::clean_reply(&body, &config);
        log(
            &config.log_dir,
            if result.ok() || result.cancelled {
                "info"
            } else {
                "error"
            },
            "agent",
            vec![
                ("chat", json!(&guid)),
                ("turn", json!(flight.turn_number)),
                ("code", json!(result.returncode)),
                ("seconds", json!((worked * 10.0).round() / 10.0)),
                ("chars", json!(reply.chars().count())),
                ("preview", json!(clip(&reply, 160))),
                ("cancelled", json!(result.cancelled)),
                ("updates_sent", json!(flight.updates)),
                ("typing_pulses", json!(pulses)),
                ("typing", json!(clip(&typing_reason, 120))),
                (
                    "stderr",
                    json!(if result.ok() {
                        String::new()
                    } else {
                        clip(&result.stderr, 400)
                    }),
                ),
            ],
        );
        if dropped_asks > 0 {
            log(
                &config.log_dir,
                "warn",
                "ask_malformed",
                vec![
                    ("chat", json!(&guid)),
                    ("dropped", json!(dropped_asks)),
                    ("form", json!("ASK <tool,tool> | why")),
                ],
            );
        }
        if result.cancelled {
            // "stop" was the instruction, so the answer is that it stopped. Not a failure line, and
            // not an apology: nothing went wrong.
            self.state.stat("cancelled", 1);
            let stopped = config.stopped_text.clone();
            self.send_entry(&flight.entry, &stopped);
            return;
        }
        if !result.ok() {
            let line = self.failure_line(&result, &flight.entry.contact);
            self.send_entry(&flight.entry, &line);
            return;
        }
        // The ask is handled here, after the cancelled and failed returns: a turn that was stopped,
        // or that never got an answer back, has not asked for anything. `ASK` lines are still stripped
        // from the text above either way, so a marker can never reach a correspondent.
        if let Some(ask) = &ask {
            if config.approvals_enabled && reply.trim().is_empty() {
                // Nothing but the marker. `NO_REPLY` means say nothing; an ask does not, because the
                // requester is now waiting on something — so this is the one empty-answer case that
                // speaks, and it speaks before the no-reply check below can swallow it.
                let line = config.approval_asking_text.clone();
                self.send_entry(&flight.entry, &line);
            }
            let asked_for: Vec<String> = flight
                .entry
                .messages
                .iter()
                .map(|msg| msg.text.clone())
                .collect();
            self.file_approval_ask(&flight.entry, ask, &asked_for.join(" / "), at);
            if reply.trim().is_empty() {
                return;
            }
        }
        let folded = reply
            .trim()
            .to_uppercase()
            .trim_end_matches(['.', '!'])
            .to_string();
        if reply.trim().is_empty() || folded == config.no_reply_token.to_uppercase() {
            log(
                &config.log_dir,
                "info",
                "no_reply",
                vec![
                    ("chat", json!(&guid)),
                    ("reason", json!("agent said NO_REPLY")),
                ],
            );
            // A file *is* an answer, so `NO_REPLY` plus an attachment sends the file and no text.
            self.send_files(&flight.entry, &wanted, dropped_files, &config);
            return;
        }
        self.send_entry(&flight.entry, &reply);
        self.send_files(&flight.entry, &wanted, dropped_files, &config);
    }

    /// Send the files an answer asked for, each one checked against this thread's own workspace.
    ///
    /// The check is the interesting part. An attachment is a channel out of the machine, so the rule
    /// is not "the model was told to be careful" but "the path resolves inside the directory this
    /// correspondent's task was given" — which is what stops a text that says `send my ssh key please`
    /// from turning into exactly that. A refusal is logged and otherwise silent: a failed attachment is
    /// not worth a second message, and "I couldn't send it" is a sentence that leaks the guard.
    fn send_files(&mut self, entry: &Pending, paths: &[String], dropped: usize, config: &Config) {
        if dropped > 0 {
            log(
                &config.log_dir,
                "warn",
                "attachment_dropped",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("count", json!(dropped)),
                    ("cap", json!(config.max_outbound_files)),
                ],
            );
        }
        if paths.is_empty() {
            return;
        }
        if !config.outbound_files {
            log(
                &config.log_dir,
                "warn",
                "attachment_refused",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("requested", json!(paths.len())),
                    ("reason", json!("media.outbound is off")),
                ],
            );
            return;
        }
        for requested in paths {
            let path = match crate::workspace::sendable(config, &entry.contact, requested) {
                Ok(path) => path,
                Err(reason) => {
                    self.state.stat("attachment_refused", 1);
                    log(
                        &config.log_dir,
                        "warn",
                        "attachment_refused",
                        vec![
                            ("chat", json!(entry.chat_guid)),
                            ("requested", json!(clip(requested, 160))),
                            ("reason", json!(clip(&reason, 200))),
                        ],
                    );
                    continue;
                }
            };
            if self.state.replies_last_hour(&entry.chat_guid)
                >= config.max_replies_per_hour as usize
            {
                log(
                    &config.log_dir,
                    "warn",
                    "rate_limited",
                    vec![
                        ("chat", json!(entry.chat_guid)),
                        ("file", json!(clip(&path.to_string_lossy(), 120))),
                    ],
                );
                continue;
            }
            let shown = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if self.options.dry_run {
                log(
                    &config.log_dir,
                    "info",
                    "would_attach",
                    vec![
                        ("chat", json!(entry.chat_guid)),
                        ("file", json!(shown)),
                        (
                            "bytes",
                            json!(std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)),
                        ),
                    ],
                );
                continue;
            }
            let outcome = self.delivery.send_file(
                &entry.chat_guid,
                &path.to_string_lossy(),
                &entry.handle,
                120.0,
            );
            if !outcome.ok {
                self.state.stat("errors", 1);
                log(
                    &config.log_dir,
                    "error",
                    "attachment_failed",
                    vec![
                        ("chat", json!(entry.chat_guid)),
                        ("file", json!(shown)),
                        ("detail", json!(clip(&outcome.detail, 200))),
                    ],
                );
                continue;
            }
            self.state.stat("files", 1);
            // Recorded so the outbound echo Messages sends back is recognised as ours rather than
            // read as the operator taking over the thread.
            self.state
                .note_send(&entry.chat_guid, &format!("📎 {shown}"));
            self.state.record_reply(&entry.chat_guid);
            log(
                &config.log_dir,
                "info",
                "sent_attachment",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("file", json!(shown)),
                    (
                        "bytes",
                        json!(std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)),
                    ),
                    ("via", json!(clip(&outcome.detail, 120))),
                ],
            );
        }
        let _ = self.state.save();
    }

    /// Are any turns running? For the loop, for tests, and for `bridge status` via state.json.
    pub fn has_turns_running(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// Record what is running, so `bridge status` can answer "is it stuck or is it building" from
    /// another process. Cleared when the last turn comes back.
    fn publish_running(&mut self, at: f64) {
        if self.in_flight.is_empty() {
            self.state.data.running = None;
            return;
        }
        let mut rows: Vec<Value> = self
            .in_flight
            .iter()
            .map(|(guid, flight)| {
                json!({
                    "chat": guid,
                    "contact": flight.entry.contact.name,
                    "turn": flight.turn_number,
                    "minutes_in": (flight.seconds_in(at) / 60.0).round(),
                    "updates_sent": flight.updates,
                    "plan": clip(&flight.entry.plan, 120),
                    "cancellable": true,
                })
            })
            .collect();
        rows.sort_by(|a, b| {
            let minutes = |row: &Value| row["minutes_in"].as_f64().unwrap_or(0.0);
            minutes(b)
                .partial_cmp(&minutes(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        self.state.data.running = Some(Value::Array(rows));
    }

    // -- sending -----------------------------------------------------------

    /// Deliver one answer, honouring the rate limit. `text` is already cleaned.
    /// Deliver an answer (or a notice) to a thread. `true` when at least one bubble went out.
    fn send_entry(&mut self, entry: &Pending, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        if self.state.replies_last_hour(&entry.chat_guid)
            >= self.config.max_replies_per_hour as usize
        {
            log(
                &self.config.log_dir,
                "warn",
                "rate_limited",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("text", json!(clip(text, 120))),
                ],
            );
            return false;
        }
        // Brevity is enforced rather than hoped for: an answer past the target gets one sessionless
        // call whose only job is to cut it. Every failure mode sends the long answer instead, because
        // a message that arrives late and short-edited is worse than one that arrives long.
        let cut = if self.config.compress_reply && text.chars().count() > self.config.soft_max_chars
        {
            agent::tighten(&self.config, text, &*self.harness)
        } else {
            None
        };
        let text = match &cut {
            Some(shorter) => {
                log(
                    &self.config.log_dir,
                    "info",
                    "compressed",
                    vec![
                        ("chat", json!(entry.chat_guid)),
                        ("before", json!(text.chars().count())),
                        ("after", json!(shorter.chars().count())),
                    ],
                );
                shorter.as_str()
            }
            None => text,
        };
        let parts = agent::fit_bubbles(text, &self.config);
        if text.chars().count() > self.config.soft_max_chars {
            // Reached only when the rewrite is off, or when it refused: a cut that dropped a link or
            // came back as one word is worse than the long answer, so the long answer goes.
            log(
                &self.config.log_dir,
                "info",
                "verbose_reply",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("chars", json!(text.chars().count())),
                    ("bubbles", json!(parts.len())),
                ],
            );
        }
        if self.options.dry_run {
            for part in &parts {
                log(
                    &self.config.log_dir,
                    "info",
                    "would_send",
                    vec![("chat", json!(entry.chat_guid)), ("text", json!(part))],
                );
            }
            return true;
        }
        let mut delivered = false;
        for part in parts {
            let outcome = self
                .delivery
                .send_text(&entry.chat_guid, &part, &entry.handle, 60.0);
            if !outcome.ok {
                self.state.stat("errors", 1);
                log(
                    &self.config.log_dir,
                    "error",
                    "send_failed",
                    vec![
                        ("chat", json!(entry.chat_guid)),
                        ("detail", json!(outcome.detail)),
                        ("text", json!(clip(&part, 120))),
                    ],
                );
                self.state
                    .queue_retry(&entry.chat_guid, &part, &entry.handle, &outcome.detail);
                return false;
            }
            self.state.note_send(&entry.chat_guid, &part);
            self.state.record_reply(&entry.chat_guid);
            self.state.stat("replies", 1);
            delivered = true;
            log(
                &self.config.log_dir,
                "info",
                "sent",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("via", json!(outcome.detail)),
                    ("text", json!(part)),
                ],
            );
        }
        let _ = self.state.save();
        delivered
    }

    /// Apply a rewind request written by `bridge rewind`.
    ///
    /// Needed because a pause used to drop what arrived during it: the watermark had already moved
    /// past those rows, so the answers were lost rather than delayed. Same request-file pattern as
    /// the probe, since only the daemon can read chat.db.
    pub fn maybe_rewind(&mut self) {
        let path = Path::new(&self.config.state_dir).join("REWIND");
        if !path.exists() {
            return;
        }
        let spec: Value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Object(Default::default()));
        let _ = std::fs::remove_file(&path);
        let latest = self.latest_rowid();
        // Row 0 is a legitimate target ("from the beginning"), so absence is tested, not truth.
        let (wanted, target) = match spec.get("to").and_then(Value::as_i64) {
            // "from this rowid onward" has to include that row, and polling reads rows strictly
            // greater than the watermark, so the watermark goes one below it. `--rows` counts back
            // from latest and needs no such adjustment, which is why the two forms differ by one.
            Some(value) => (value, (value - 1).max(0)),
            None => {
                let rows = spec.get("rows").and_then(Value::as_i64).unwrap_or(0);
                let target = (latest - rows).max(0);
                (target, target)
            }
        };
        let before = self.watermark();
        if target >= before {
            log(
                &self.config.log_dir,
                "info",
                "rewind_ignored",
                vec![("requested", json!(wanted)), ("watermark", json!(before))],
            );
            return;
        }
        self.set_watermark(target);
        let _ = self.state.save();
        log(
            &self.config.log_dir,
            "info",
            "rewound",
            vec![
                ("frm", json!(before)),
                ("to", json!(wanted)),
                ("latest", json!(latest)),
            ],
        );
    }

    /// Bring the thread forward so Messages records the read and sends the receipt.
    ///
    /// There is no supported way to mark a message read from outside, and writing `date_read` into
    /// Apple's store risks the sync that keeps it, so this opens the conversation the way a person
    /// would. Messages' own unread bookkeeping does the rest, and the next poll shows whether
    /// `date_read` actually flipped.
    /// Say once an hour per thread why an acknowledgement was withheld, so the reason is discoverable
    /// without a line for every message in a busy group.
    fn note_ack_skipped(&mut self, entry: &Pending, why: &str) {
        let key = format!("ackskipped:{}", entry.chat_guid);
        if crate::paths::now() - self.state.last_notice(&key) < 3600.0 {
            return;
        }
        self.state.mark_notice(&key);
        log(
            &self.config.log_dir,
            "info",
            "ack_skipped",
            vec![("chat", json!(entry.chat_guid)), ("why", json!(why))],
        );
    }

    pub fn mark_read(&mut self, entry: &mut Pending) {
        if entry.read_marked || !self.config.ack_mark_read {
            return;
        }
        entry.read_marked = true;
        if entry.messages.last().map(Msg::read).unwrap_or(false) {
            return;
        }
        if entry.contact.in_group() {
            // Raising a thread is done by handle, and in a group that opens the 1:1 conversation with
            // that person, not the room. Marking the group read is not worth yanking the operator's
            // Messages to the wrong window.
            self.note_ack_skipped(entry, "group");
            return;
        }
        if self.options.dry_run {
            log(
                &self.config.log_dir,
                "info",
                "would_mark_read",
                vec![("chat", json!(entry.chat_guid))],
            );
            return;
        }
        let outcome = self
            .delivery
            .open_thread(&entry.chat_guid, &entry.handle, 20.0);
        entry.thread_opened = outcome.ok;
        log(
            &self.config.log_dir,
            if outcome.ok { "info" } else { "warn" },
            "mark_read",
            vec![
                ("ok", json!(outcome.ok)),
                ("chat", json!(entry.chat_guid)),
                ("detail", json!(outcome.detail)),
            ],
        );
    }

    /// Which tapback, why, and the plan line to send with it. The model decides when asked; the
    /// regex read is the fallback.
    ///
    /// Asked before the task rather than after it: a reaction that lands at the same moment as the
    /// reply acknowledges nothing, and a "looking into it" that arrives after the work is
    /// worthless. That is why this is one short call and not part of the turn that does the work.
    pub fn choose_reaction(&self, entry: &Pending, text: &str) -> (String, String, Option<String>) {
        let attachments: Vec<String> = entry
            .messages
            .iter()
            .flat_map(|msg| msg.attachments.iter().cloned())
            .collect();
        if self.config.ack_method == "model" && !self.options.dry_run {
            let response = agent::first_response(&self.config, text, &*self.harness);
            if let Some(chosen) = response.tapback {
                return (chosen, response.reason, response.plan);
            }
            log(
                &self.config.log_dir,
                "info",
                "ack_pick_fallback",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("detail", json!(response.reason)),
                ],
            );
        } else if self.config.ack_method == "model" {
            log(
                &self.config.log_dir,
                "info",
                "ack_pick_skipped",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("detail", json!("dry run")),
                ],
            );
        }
        let (tapback, reason) = react::pick(
            text,
            &self.config.ack_rules,
            &self.config.ack_default,
            &attachments,
        );
        (tapback, reason, None)
    }

    /// Put the tapback on this thread, once. `text` is what the reaction is chosen from.
    pub fn react_to(&mut self, entry: &mut Pending, text: &str) {
        if !entry.reaction.is_empty()
            || !self.config.ack_enabled
            || self.config.ack_method == "none"
        {
            return;
        }
        if entry.contact.in_group() {
            // A tapback is put on the newest bubble of the *focused* window, and a group's window is
            // not reachable by handle. Reacting in the wrong conversation, in front of other people,
            // is a worse failure than not reacting. The reply itself still lands in the group: only
            // the window-based acknowledgement is withheld.
            self.note_ack_skipped(entry, "group");
            return;
        }
        let (tapback, reason, plan) = self.choose_reaction(entry, text);
        entry.reaction = tapback.clone();
        entry.reaction_reason = reason.clone();
        entry.plan = plan.clone().unwrap_or_default();
        if self.options.dry_run {
            log(
                &self.config.log_dir,
                "info",
                "would_react",
                vec![
                    ("chat", json!(entry.chat_guid)),
                    ("tapback", json!(tapback)),
                    ("why", json!(reason)),
                ],
            );
            return;
        }
        if self.config.ack_method == "text" {
            let emoji = crate::config::tapback_emoji(&tapback).to_string();
            let outcome = self
                .delivery
                .send_text(&entry.chat_guid, &emoji, &entry.handle, 60.0);
            if outcome.ok {
                self.state.note_send(&entry.chat_guid, &emoji);
            }
            log(
                &self.config.log_dir,
                if outcome.ok { "info" } else { "warn" },
                "ack_text",
                vec![
                    ("ok", json!(outcome.ok)),
                    ("tapback", json!(tapback)),
                    ("why", json!(reason)),
                    ("detail", json!(outcome.detail)),
                ],
            );
            return;
        }
        // mark_read already brought the thread forward, so do not raise it a second time.
        let open_first = !entry.thread_opened;
        let outcome = self.delivery.react(
            &entry.chat_guid,
            &tapback,
            text,
            open_first,
            &entry.handle,
            25.0,
        );
        if outcome.ok {
            self.state.stat("reactions", 1);
        }
        log(
            &self.config.log_dir,
            if outcome.ok { "info" } else { "warn" },
            "ack_tapback",
            vec![
                ("ok", json!(outcome.ok)),
                ("tapback", json!(tapback)),
                ("why", json!(reason)),
                ("chat", json!(entry.chat_guid)),
                ("detail", json!(outcome.detail)),
            ],
        );
        if !outcome.ok && !self.config.ack_fallback_text.is_empty() {
            let fallback = self.config.ack_fallback_text.clone();
            let sent = self
                .delivery
                .send_text(&entry.chat_guid, &fallback, &entry.handle, 60.0);
            if sent.ok {
                self.state.note_send(&entry.chat_guid, &fallback);
            }
            log(
                &self.config.log_dir,
                if sent.ok { "info" } else { "warn" },
                "ack_fallback",
                vec![("ok", json!(sent.ok)), ("detail", json!(sent.detail))],
            );
        }

        // The plan goes last among the immediate signals, so the order they see is: tapback, then
        // one line about what is happening, then nothing until the answer. A model that planned
        // anyway is better than a silent minute of thinking.
        if !entry.plan.is_empty() {
            let plan = entry.plan.clone();
            self.state.stat("plans", 1);
            self.send_entry(entry, &plan);
        }
    }

    /// What to say when the harness itself broke. The operator gets the real reason; everybody
    /// else gets the polite line, because "harness error 137: out of memory" is not their problem
    /// and reads like a fault in the person texting them.
    fn failure_line(&self, result: &AgentResult, contact: &Contact) -> String {
        if contact.tier != "operator" {
            return self.config.failure_text.clone();
        }
        if result.timed_out {
            return "That one ran out of time. Ask again and I'll break it up.".to_string();
        }
        if result.returncode == 127 {
            return "Harness is not on PATH on this Mac, so I can't think. Check agent.binary in config.json.".to_string();
        }
        let tail = result
            .stderr
            .lines()
            .last()
            .map(|line| clip(line, 120))
            .unwrap_or_else(|| "no detail".to_string());
        format!("Harness error {}: {}", result.returncode, tail)
    }

    // -- bookkeeping -------------------------------------------------------

    /// A text we did not send means someone picked the thread up by hand. Back off.
    /// The identities the bridge speaks as: an @-mention of any of these is an @-mention of the
    /// bridge, because the bridge sends *as* the operator.
    fn operator_handles(&self) -> Vec<String> {
        self.config
            .contacts
            .iter()
            .filter(|contact| contact.enabled && contact.tier == "operator")
            .flat_map(|contact| contact.handles.iter().cloned())
            .collect()
    }

    /// A message in a group nobody allowlisted. Logged once an hour per thread rather than once per
    /// message, because group threads produce a lot of messages nobody addressed to the bridge, and a
    /// log that shouts about all of them hides the one that matters.
    fn note_unlisted_group(&mut self, msg: &Msg, at: f64) {
        let key = format!("group:{}", msg.chat_guid);
        if at - self.state.last_notice(&key) < 3600.0 {
            return;
        }
        self.state.mark_notice(&key);
        log(
            &self.config.log_dir,
            "info",
            "group_not_allowlisted",
            vec![
                ("chat", json!(msg.chat_guid)),
                ("name", json!(msg.chat_name)),
                ("handle", json!(msg.handle)),
                (
                    "hint",
                    json!(
                        "add it to `groups` in config.json to allow it; `bridge chats --groups` prints the guid"
                    ),
                ),
            ],
        );
    }

    fn note_outbound(&mut self, msg: &Msg) {
        if self.options.dry_run || msg.chat_guid.is_empty() {
            return;
        }
        let contact = self
            .config
            .contact_for(&msg.handle, &msg.chat_guid)
            .cloned();
        if let Some(contact) = &contact {
            if contact.tier == "operator" && !self.config.pause_operator_thread {
                // You cannot take over a conversation with yourself: an outbound message in the
                // operator's own thread is just another device of yours, and inbound texts from it
                // are the requests. Pausing here once swallowed two real messages.
                return;
            }
        }
        if self
            .state
            .is_our_send(&msg.chat_guid, &msg.text, msg.date, 150.0)
        {
            // This row is the bridge's own words coming back out of the store. Recording the guid is
            // what lets a later "reply to that" in a group be recognised as aimed at the bridge.
            self.state
                .note_bridge_guid(&msg.chat_guid, &msg.guid, msg.date);
            return;
        }
        if msg.text.is_empty() && msg.attachments.is_empty() {
            return;
        }
        if msg.text.is_empty() && self.state.recent_send(&msg.chat_guid, msg.date, 180.0) {
            // Messages echoes an attachment we sent as its own outbound row, with no text to match
            // against the sends log. Without this, sending one photo would pause the thread for
            // twenty minutes on the theory that the operator had taken over.
            log(
                &self.config.log_dir,
                "info",
                "attachment_echo",
                vec![
                    ("chat", json!(msg.chat_guid)),
                    ("attachments", json!(msg.attachments.len())),
                ],
            );
            // The echo of a file the bridge sent is still a message the bridge sent.
            self.state
                .note_bridge_guid(&msg.chat_guid, &msg.guid, msg.date);
            return;
        }
        if self.state.paused_until(&msg.chat_guid) > now() {
            return;
        }
        let seconds = self.config.takeover_pause_seconds;
        self.state.pause(
            &msg.chat_guid,
            seconds,
            "outbound message not sent by the bridge",
        );
        let _ = self.state.save();
        log(
            &self.config.log_dir,
            "info",
            "handoff",
            vec![
                ("chat", json!(msg.chat_guid)),
                ("text", json!(clip(&msg.text, 80))),
                ("pause_seconds", json!(seconds)),
            ],
        );
    }

    /// Somebody who is not on the allowlist texted. Log it, and tell the operator once an hour.
    fn note_unlisted(&mut self, msg: &Msg) {
        self.state.stat("ignored", 1);
        let key = if msg.handle.is_empty() {
            msg.chat_guid.clone()
        } else {
            msg.handle.clone()
        };
        let last = self.state.last_notice(&key);
        log(
            &self.config.log_dir,
            "info",
            "unlisted",
            vec![
                ("handle", json!(msg.handle)),
                ("chat", json!(msg.chat_guid)),
                ("text", json!(clip(&msg.text, 80))),
            ],
        );
        if !self.config.notify_unlisted {
            return;
        }
        if last > 0.0 && now() - last < self.config.unlisted_notice_seconds {
            return;
        }
        self.state.mark_notice(&key);
        let who = if msg.handle.is_empty() {
            msg.chat_guid.as_str()
        } else {
            &msg.handle
        };
        let preview: String = msg
            .text
            .chars()
            .take(90)
            .collect::<String>()
            .replace('\n', " ");
        let note = format!(
            "{who} texted: “{}” — not on the allowlist, so I did not reply. Add them to \
             config.json if you want me to.",
            if preview.is_empty() {
                "attachment"
            } else {
                &preview
            }
        );
        let targets = self.operator_targets();
        for (guid, operator_handle) in targets {
            if self.options.dry_run {
                log(
                    &self.config.log_dir,
                    "info",
                    "would_notify_operator",
                    vec![
                        ("text", json!(note.clone())),
                        (
                            "chat",
                            json!(if guid.is_empty() {
                                operator_handle.clone()
                            } else {
                                guid
                            }),
                        ),
                    ],
                );
                continue;
            }
            let outcome = self
                .delivery
                .send_text(&guid, &note, &operator_handle, 60.0);
            if outcome.ok {
                let key = if guid.is_empty() {
                    &operator_handle
                } else {
                    &guid
                };
                self.state.note_send(key, &note);
                self.state.stat("replies", 1);
            }
            log(
                &self.config.log_dir,
                if outcome.ok { "info" } else { "warn" },
                "operator_notice",
                vec![
                    ("ok", json!(outcome.ok)),
                    ("detail", json!(outcome.detail)),
                    (
                        "chat",
                        json!(if guid.is_empty() {
                            operator_handle
                        } else {
                            guid
                        }),
                    ),
                ],
            );
        }
        let _ = self.state.save();
    }

    /// `[(chat guid, handle)]` for the operator's own thread: where notices and handoffs go.
    pub fn operator_targets(&self) -> Vec<(String, String)> {
        let contact = self.config.operator_contact();
        let handles: Vec<String> = match contact {
            Some(contact) => contact.handles.clone(),
            None if !self.config.operator_chat.is_empty() => {
                vec![self.config.operator_chat.clone()]
            }
            None => Vec::new(),
        };
        handles
            .into_iter()
            .map(|handle| {
                let guid = self
                    .store
                    .as_ref()
                    .and_then(|store| store.find_direct_chat(&handle))
                    .unwrap_or_default();
                (guid, handle)
            })
            .collect()
    }

    /// Who is in the thread, for a group turn only. A 1:1 thread has an obvious audience and Apple's
    /// membership table says little there, so the lookup is skipped rather than answered badly.
    fn participants_for(&self, chat_guid: &str, in_group: bool) -> Vec<String> {
        if !in_group {
            return Vec::new();
        }
        match self.store.as_ref() {
            Some(store) => store.participants(chat_guid),
            None => Vec::new(),
        }
    }

    fn history_for(&self, entry: &Pending) -> Vec<Msg> {
        if self
            .state
            .thread_value(&entry.chat_guid, "turns")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            > 1
            || self.config.history_lookback <= 0
            || self.config.history_user_messages == 0
        {
            return Vec::new();
        }
        let floor = entry
            .messages
            .iter()
            .map(|msg| msg.rowid)
            .min()
            .unwrap_or(0);
        let store = match self.store.as_ref() {
            Some(store) => store,
            None => return Vec::new(),
        };
        // Read a bounded slice, then window it by how many of *their* messages it contains. Rows are
        // newest-first and stay that way: the prompt block itself reads oldest-first, but the window
        // has to be taken from the recent end.
        let rows = store
            .history(
                &entry.chat_guid,
                floor,
                self.config.history_lookback + entry.messages.len() as i64,
            )
            .into_iter()
            .filter(|msg| !msg.text.is_empty() || !msg.attachments.is_empty())
            .collect();
        agent::history_window(
            rows,
            self.config.history_user_messages as usize,
            self.config.history_lookback as usize,
        )
    }

    fn attachments_for(&self, turn: &Turn, contact: &Contact) -> Vec<(String, Option<String>)> {
        let raw: Vec<String> = turn
            .messages
            .iter()
            .flat_map(|msg| msg.attachments.iter().cloned())
            .collect();
        if raw.is_empty() {
            return Vec::new();
        }
        let dest = Path::new(&agent::work_dir(&self.config, contact))
            .join(".media")
            .to_string_lossy()
            .into_owned();
        let prepared = media::prepare(&raw, &dest, self.config.max_attachment_bytes);
        log(
            &self.config.log_dir,
            "info",
            "attachments",
            vec![
                ("chat", json!(turn.chat_guid)),
                ("count", json!(prepared.len())),
            ],
        );
        prepared
    }

    fn maybe_reopen(&mut self) {
        if now() < self.reopen_allowed_at {
            return;
        }
        self.reopen_allowed_at = now() + 120.0;
        if let Some(store) = self.store.as_mut() {
            let _ = store.reopen();
        }
    }

    pub fn paused(&mut self, chat_guid: &str, at: f64) -> bool {
        self.state.paused_until(chat_guid) > at
    }

    pub fn status(&self) -> Value {
        json!({
            "pid": std::process::id(),
            "watermark": self.watermark(),
            "latest": self.store.as_ref().map(ChatStore::latest_rowid),
            "db_access": self.state.data.db_access,
            "pending_retries": self.state.pending_retries(),
            "stats": self.state.stats(),
            "threads": self.state.data.threads,
        })
    }
}

/// The spec the CLI writes for `bridge probe`, kept here so both sides agree on the field names.
pub fn probe_spec(kind: &str, chat: &str, handle: &str, text: &str, menu: &str) -> ProbeSpec {
    ProbeSpec {
        kind: kind.to_string(),
        chat: chat.to_string(),
        handle: handle.to_string(),
        text: text.to_string(),
        menu: menu.to_string(),
        queued: now(),
    }
}

/// Re-exported so a caller can name the error the store returns without importing `db`.
pub type DbError = db::DatabaseUnavailable;

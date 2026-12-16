//! Durable state: per-thread watermarks, pauses, a reply budget, and an outbound retry queue.
//!
//! One JSON file, written atomically. The bridge is the only writer, and it holds a pid file so
//! two daemons cannot race the same thread.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::paths::now;

/// Another daemon holds the pid file.
#[derive(Debug, Clone)]
pub struct AlreadyRunning(pub String);

impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AlreadyRunning {}

/// Single-instance guard. Stale locks (dead pid) are taken over, because a crash under launchd
/// leaves the file behind and a daemon that refuses to start for that reason helps nobody.
pub struct PidLock {
    path: String,
    handle: Option<fs::File>,
}

impl PidLock {
    pub fn acquire(path: &str) -> std::result::Result<PidLock, AlreadyRunning> {
        if let Some(parent) = Path::new(path).parent() {
            let _ = fs::create_dir_all(parent);
        }
        let pid = std::process::id() as i64;
        if Path::new(path).exists() {
            let existing = read_pid(path);
            if let Some(existing) = existing.filter(|p| *p != pid) {
                if process_alive(existing) {
                    return Err(AlreadyRunning(format!(
                        "another bridge is running (pid {existing}, lock {path})"
                    )));
                }
            }
        }
        let mut handle = match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
        {
            Ok(handle) => handle,
            Err(exc) => return Err(AlreadyRunning(format!("cannot write {path}: {exc}"))),
        };
        let _ = handle.write_all(format!("{pid}\n").as_bytes());
        let _ = handle.flush();
        Ok(PidLock {
            path: path.to_string(),
            handle: Some(handle),
        })
    }

    pub fn release(&mut self) {
        if let Some(handle) = self.handle.take() {
            drop(handle);
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Drop for PidLock {
    fn drop(&mut self) {
        self.release();
    }
}

fn read_pid(path: &str) -> Option<i64> {
    fs::read_to_string(path).ok()?.trim().parse::<i64>().ok()
}

pub fn process_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // Signal 0 says nothing to the process and everything about whether it exists. EPERM
        // means it exists and belongs to somebody else, which still counts as running.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// A reply that could not be delivered, and when to try again.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryItem {
    #[serde(default)]
    pub chat: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub handle: String,
    #[serde(default)]
    pub attempts: i64,
    #[serde(default)]
    pub next_at: f64,
    #[serde(default)]
    pub since: f64,
    #[serde(default)]
    pub reason: String,
    /// Set while a send succeeds; the queue is compacted afterwards. Not persisted — it is a
    /// fact about this pass, not about the retry.
    #[serde(skip, default)]
    pub delivered: bool,
}

impl Default for RetryItem {
    fn default() -> Self {
        RetryItem {
            chat: String::new(),
            text: String::new(),
            handle: String::new(),
            attempts: 0,
            next_at: 0.0,
            since: 0.0,
            reason: String::new(),
            delivered: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SendNote {
    #[serde(default)]
    pub chat: String,
    #[serde(default)]
    pub at: f64,
    #[serde(default)]
    pub text: String,
}

/// A message the *bridge* sent, remembered by guid.
///
/// In a group, "reply to the bridge" is the third way to address it, and the only way to know a reply
/// is aimed at the bridge rather than at another person is to recognise the guid of the message being
/// replied to. Text matching cannot do this job: the operator's own messages carry the same sender
/// identity as the bridge's, so the guid is the whole difference between "replying to you" and
/// "replying to your human".
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OutboundGuid {
    pub chat: String,
    pub guid: String,
    pub at: f64,
}

/// What goes in state.json. Anything the bridge does not know about is kept in `extra` and
/// written back unchanged, so a newer daemon's fields survive a run by an older binary.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StateData {
    pub watermarks: Map<String, Value>,
    pub threads: Map<String, Value>,
    pub notices: Map<String, Value>,
    pub sends: Vec<SendNote>,
    pub outbound_guids: Vec<OutboundGuid>,
    pub reply_times: Map<String, Value>,
    pub retry: Vec<RetryItem>,
    pub stats: Map<String, Value>,
    pub started_at: Option<f64>,
    pub seeded: bool,
    pub global_watermark: i64,
    pub db_access: Option<Value>,
    pub heartbeat: Option<Value>,
    /// The turns running right now: who, how long, how many updates sent. Written every tick and
    /// cleared when the last one comes back, so `bridge status` can tell "building" from "stuck"
    /// from another process.
    pub running: Option<Value>,
    /// Scheduled outbound turns, in the order they were created. In state.json rather than in
    /// memory because a reminder that dies with a restart is not a reminder.
    #[serde(default)]
    pub schedules: Vec<crate::schedule::Entry>,
    /// Capability requests waiting on, or settled by, the operator.
    pub approvals: Vec<crate::approval::Approval>,
    pub last_probe: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl StateData {
    fn thread_entry(&mut self, chat_guid: &str) -> Map<String, Value> {
        self.threads
            .get(chat_guid)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    }
}

/// Watermarks and per-thread bookkeeping, persisted as JSON.
pub struct State {
    pub path: String,
    pub rehearsal: bool,
    pub corrupt: String,
    pub data: StateData,
}

const CAP_OUTBOUND: usize = 400;
const CAP_SENDS: usize = 80;
const CAP_REPLY_TIMES: usize = 64;
const CAP_RETRY: usize = 20;
const CAP_APPROVALS: usize = 50;

impl State {
    pub fn open(path: &str, rehearsal: bool) -> State {
        let mut state = State {
            path: path.to_string(),
            rehearsal,
            corrupt: String::new(),
            data: StateData::default(),
        };
        state.load();
        state.ensure_counters();
        state
    }

    /// The standard counters exist at zero, so `status` and the heartbeat show what is not
    /// happening as well as what is. A counter anybody added stays untouched.
    fn ensure_counters(&mut self) {
        for key in [
            "turns",
            "replies",
            "reactions",
            "ignored",
            "errors",
            "retries",
        ] {
            self.data
                .stats
                .entry(key.to_string())
                .or_insert_with(|| Value::from(0));
        }
    }

    /// A state file that cannot be read is moved aside rather than trusted. Half a file with no
    /// watermark in it would make the bridge re-answer yesterday's messages.
    pub fn load(&mut self) {
        let Ok(text) = fs::read_to_string(&self.path) else {
            return;
        };
        match serde_json::from_str::<StateData>(&text) {
            Ok(data) => self.data = data,
            Err(exc) => {
                self.corrupt = format!("{exc}");
                self.quarantine();
            }
        }
    }

    fn quarantine(&mut self) {
        let target = format!("{}.corrupt-{}", self.path, now() as i64);
        if fs::rename(&self.path, &target).is_ok() {
            self.data = StateData::default();
        }
    }

    /// Write atomically: a reader must never see a half-written file.
    pub fn save(&self) -> Result<()> {
        if let Some(parent) = Path::new(&self.path).parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = format!("{}.tmp{}", self.path, std::process::id());
        let body = serde_json::to_string_pretty(&sorted(&self.data))? + "\n";
        fs::write(&tmp, body)?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    // -- watermarks --------------------------------------------------------

    pub fn watermark(&self, chat_guid: &str) -> i64 {
        self.data
            .watermarks
            .get(chat_guid)
            .and_then(Value::as_i64)
            .unwrap_or(0)
    }

    pub fn set_watermark(&mut self, chat_guid: &str, rowid: i64) {
        self.data
            .watermarks
            .insert(chat_guid.to_string(), Value::from(rowid));
    }

    pub fn global_watermark(&self) -> i64 {
        self.data.global_watermark
    }

    pub fn set_global_watermark(&mut self, value: i64) {
        self.data.global_watermark = value;
    }

    // -- threads -----------------------------------------------------------

    pub fn thread_value(&self, chat_guid: &str, key: &str) -> Option<Value> {
        self.data
            .threads
            .get(chat_guid)
            .and_then(Value::as_object)
            .and_then(|entry| entry.get(key))
            .cloned()
    }

    pub fn paused_until(&mut self, chat_guid: &str) -> f64 {
        let entry = self.data.thread_entry(chat_guid);
        let until = entry
            .get("paused_until")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        self.data
            .threads
            .insert(chat_guid.to_string(), Value::Object(entry));
        until
    }

    pub fn pause(&mut self, chat_guid: &str, seconds: f64, reason: &str) {
        let until = now() + seconds;
        let mut entry = self.data.thread_entry(chat_guid);
        let current = entry
            .get("paused_until")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        entry.insert("paused_until".into(), Value::from(current.max(until)));
        if !reason.is_empty() {
            entry.insert("pause_reason".into(), Value::String(reason.to_string()));
        }
        self.data
            .threads
            .insert(chat_guid.to_string(), Value::Object(entry));
    }

    pub fn resume(&mut self, chat_guid: &str) {
        let mut entry = self.data.thread_entry(chat_guid);
        entry.insert("paused_until".into(), Value::from(0));
        entry.remove("pause_reason");
        self.data
            .threads
            .insert(chat_guid.to_string(), Value::Object(entry));
    }

    pub fn thread_guids(&self) -> Vec<String> {
        self.data.threads.keys().cloned().collect()
    }

    pub fn bump(&mut self, chat_guid: &str, key: &str) -> i64 {
        let mut entry = self.data.thread_entry(chat_guid);
        let next = entry.get(key).and_then(Value::as_i64).unwrap_or(0) + 1;
        entry.insert(key.to_string(), Value::from(next));
        self.data
            .threads
            .insert(chat_guid.to_string(), Value::Object(entry));
        next
    }

    // -- reply budget ------------------------------------------------------

    pub fn record_reply(&mut self, chat_guid: &str) {
        let mut times: Vec<f64> = self
            .data
            .reply_times
            .get(chat_guid)
            .and_then(Value::as_array)
            .map(|rows| rows.iter().filter_map(Value::as_f64).collect())
            .unwrap_or_default();
        times.push(now());
        let excess = times.len().saturating_sub(CAP_REPLY_TIMES);
        times.drain(0..excess);
        self.data.reply_times.insert(
            chat_guid.to_string(),
            Value::Array(times.iter().map(|t| Value::from(*t)).collect()),
        );
    }

    pub fn replies_last_hour(&self, chat_guid: &str) -> usize {
        let cutoff = now() - 3600.0;
        self.data
            .reply_times
            .get(chat_guid)
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(Value::as_f64)
                    .filter(|t| *t >= cutoff)
                    .count()
            })
            .unwrap_or(0)
    }

    // -- outbound retry queue ----------------------------------------------

    /// Hold a reply that could not be delivered.
    ///
    /// A stall in Messages, a sleep/wake hiccup, or a permission grant that has not landed yet
    /// should delay an answer, not discard it. Kept for 12 hours and 40 attempts: a reply that
    /// waits on you to notice a dialog overnight is still wanted in the morning.
    pub fn queue_retry(&mut self, chat_guid: &str, text: &str, handle: &str, reason: &str) {
        self.data.retry.push(RetryItem {
            chat: chat_guid.to_string(),
            text: crate::logging::clip(text, 4000),
            handle: handle.to_string(),
            attempts: 0,
            next_at: now() + 15.0,
            since: now(),
            reason: crate::logging::clip(reason, 200),
            delivered: false,
        });
        let excess = self.data.retry.len().saturating_sub(CAP_RETRY);
        self.data.retry.drain(0..excess);
    }

    /// Is this queued reply still worth holding? Past the window it is a stale text, not a
    /// pending one, and leaving it in the list makes `status` promise a send that never comes.
    pub fn retry_alive(item: &RetryItem, at: f64, max_attempts: i64, window: f64) -> bool {
        item.attempts < max_attempts && at - item.since < window
    }

    pub fn due_retries(&self, at: f64) -> Vec<usize> {
        self.data
            .retry
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                item.next_at <= at && State::retry_alive(item, at, 40, 12.0 * 3600.0)
            })
            .map(|(index, _)| index)
            .collect()
    }

    pub fn retry_failed(&mut self, index: usize, reason: &str, delay: f64) {
        if let Some(item) = self.data.retry.get_mut(index) {
            item.attempts += 1;
            item.next_at = now() + delay;
            item.reason = crate::logging::clip(reason, 200);
        }
        self.stat("retries", 1);
    }

    pub fn drop_retry(&mut self, index: usize) {
        if index < self.data.retry.len() {
            self.data.retry.remove(index);
        }
    }

    /// Remove everything marked delivered, keeping the rest in order.
    pub fn compact_retries(&mut self) {
        self.data.retry.retain(|item| !item.delivered);
    }

    pub fn pending_retries(&self) -> usize {
        self.data.retry.len()
    }

    // -- what we sent ------------------------------------------------------

    /// Remember what we sent, so the echo of it is not mistaken for the human replying.
    pub fn note_send(&mut self, chat_guid: &str, text: &str) {
        self.data.sends.push(SendNote {
            chat: chat_guid.to_string(),
            at: now(),
            text: crate::logging::clip(text, 400),
        });
        let excess = self.data.sends.len().saturating_sub(CAP_SENDS);
        self.data.sends.drain(0..excess);
    }

    /// Did the bridge send *anything* to this thread in the last `window` seconds?
    ///
    /// An outbound row with no text but an attachment is how Messages echoes a file the bridge just
    /// sent, and it matches nothing in `sends` by text — so without this the echo of a photo reads as
    /// the operator taking over the conversation and silences the thread for twenty minutes.
    pub fn recent_send(&self, chat_guid: &str, at: f64, window: f64) -> bool {
        self.data
            .sends
            .iter()
            .any(|note| note.chat == chat_guid && at - note.at <= window && note.at <= at + window)
    }

    /// Remember that the bridge itself sent this message, for reply-detection in groups.
    pub fn note_bridge_guid(&mut self, chat_guid: &str, guid: &str, at: f64) {
        if guid.is_empty() {
            return;
        }
        if self
            .data
            .outbound_guids
            .iter()
            .any(|known| known.guid == guid && known.chat == chat_guid)
        {
            return;
        }
        self.data.outbound_guids.push(OutboundGuid {
            chat: chat_guid.to_string(),
            guid: guid.to_string(),
            at,
        });
        let excess = self.data.outbound_guids.len().saturating_sub(CAP_OUTBOUND);
        self.data.outbound_guids.drain(0..excess);
    }

    /// The guids the bridge sent in this thread, newest last.
    pub fn bridge_guids(&self, chat_guid: &str) -> Vec<String> {
        self.data
            .outbound_guids
            .iter()
            .filter(|known| known.chat == chat_guid)
            .map(|known| known.guid.clone())
            .collect()
    }

    pub fn is_our_send(&self, chat_guid: &str, text: &str, at: f64, window: f64) -> bool {
        for entry in self.data.sends.iter().rev() {
            if entry.chat != chat_guid {
                continue;
            }
            if at - entry.at > window {
                return false;
            }
            if same_text(&entry.text, text) {
                return true;
            }
        }
        false
    }

    // -- approvals ---------------------------------------------------------

    /// File a request. `false` when the same ask is already open, which is what keeps two messages
    /// asking for the same thing from producing two notifications.
    pub fn add_approval(&mut self, approval: crate::approval::Approval) -> bool {
        let dupe =
            self.data.approvals.iter().any(|known| {
                known.status == crate::approval::Status::Open && known.id == approval.id
            });
        if dupe {
            return false;
        }
        self.data.approvals.push(approval);
        self.prune_approvals();
        true
    }

    /// Requests waiting on the operator, oldest first: the one they have been waiting longest for is
    /// the one they should see when they text `approvals`.
    pub fn open_approvals(&self) -> Vec<crate::approval::Approval> {
        let mut rows: Vec<crate::approval::Approval> = self
            .data
            .approvals
            .iter()
            .filter(|row| row.status == crate::approval::Status::Open)
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            a.asked
                .partial_cmp(&b.asked)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.cmp(&b.id))
        });
        rows
    }

    /// Approved and not yet run, oldest first.
    pub fn approved_approvals(&self) -> Vec<crate::approval::Approval> {
        let mut rows: Vec<crate::approval::Approval> = self
            .data
            .approvals
            .iter()
            .filter(|row| row.status == crate::approval::Status::Approved)
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            a.decided
                .partial_cmp(&b.decided)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.cmp(&b.id))
        });
        rows
    }

    /// How many open requests this thread already has.
    pub fn open_for(&self, chat_guid: &str) -> usize {
        self.data
            .approvals
            .iter()
            .filter(|row| row.status == crate::approval::Status::Open && row.chat == chat_guid)
            .count()
    }

    pub fn open_from_handle(&self, handle: &str) -> usize {
        self.data
            .approvals
            .iter()
            .filter(|row| {
                row.status == crate::approval::Status::Open
                    && !handle.is_empty()
                    && row.handle == handle
            })
            .count()
    }

    /// Settle one by id (exact, or an unambiguous prefix). `None` when nothing open matches.
    pub fn decide_approval(
        &mut self,
        id: &str,
        status: crate::approval::Status,
        by: &str,
        at: f64,
    ) -> Option<crate::approval::Approval> {
        let want = id.trim_start_matches('#').to_lowercase();
        let hits: Vec<usize> = self
            .data
            .approvals
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                row.status == crate::approval::Status::Open && row.id.starts_with(want.as_str())
            })
            .map(|(index, _)| index)
            .collect();
        match hits.as_slice() {
            [index] => {
                let row = &mut self.data.approvals[*index];
                row.status = status;
                row.decided = at;
                row.by = by.to_string();
                Some(row.clone())
            }
            _ => None,
        }
    }

    /// Move a request to a final state whatever it was in. `decide_approval` answers the operator;
    /// this closes a row the loop has finished with, including an approved one that turned out not to
    /// be grantable.
    pub fn settle(
        &mut self,
        id: &str,
        status: crate::approval::Status,
        by: &str,
        at: f64,
    ) -> Option<crate::approval::Approval> {
        let row = self.data.approvals.iter_mut().find(|row| row.id == id)?;
        row.status = status;
        row.decided = at;
        row.by = by.to_string();
        Some(row.clone())
    }

    /// Expire every open request past its deadline, returning them so the caller can say so.
    pub fn expire_approvals(&mut self, at: f64) -> Vec<crate::approval::Approval> {
        let mut lapsed: Vec<crate::approval::Approval> = Vec::new();
        for row in &mut self.data.approvals {
            if row.status == crate::approval::Status::Open && at >= row.expires {
                row.status = crate::approval::Status::Expired;
                row.decided = at;
                row.by = "deadline".into();
                lapsed.push(row.clone());
            }
        }
        lapsed
    }

    pub fn mark_approval_run(&mut self, id: &str, at: f64) {
        if let Some(row) = self
            .data
            .approvals
            .iter_mut()
            .find(|row| row.id == id && row.status == crate::approval::Status::Approved)
        {
            row.status = crate::approval::Status::Ran;
            row.decided = at;
        }
    }

    /// Settled requests are history: keep the recent ones so `bridge approvals --all` can answer
    /// "did you ever approve that?", drop the rest.
    fn prune_approvals(&mut self) {
        let cap: usize = CAP_APPROVALS;
        if self.data.approvals.len() <= cap {
            return;
        }
        self.data.approvals.sort_by(|a, b| {
            let key = |row: &crate::approval::Approval| {
                if row.status == crate::approval::Status::Open {
                    row.asked + 1e12
                } else {
                    row.decided
                }
            };
            key(b)
                .partial_cmp(&key(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let excess = self.data.approvals.len() - cap;
        self.data
            .approvals
            .truncate(self.data.approvals.len() - excess);
    }

    // -- notices -----------------------------------------------------------

    pub fn last_notice(&self, key: &str) -> f64 {
        self.data
            .notices
            .get(key)
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
    }

    pub fn mark_notice(&mut self, key: &str) {
        self.data
            .notices
            .insert(key.to_string(), Value::from(now()));
    }

    // -- stats -------------------------------------------------------------

    pub fn stat(&mut self, key: &str, amount: i64) -> i64 {
        let next = self
            .data
            .stats
            .get(key)
            .and_then(Value::as_i64)
            .unwrap_or(0)
            + amount;
        self.data.stats.insert(key.to_string(), Value::from(next));
        next
    }

    pub fn stats(&self) -> BTreeMap<String, i64> {
        self.data
            .stats
            .iter()
            .map(|(key, value)| (key.clone(), value.as_i64().unwrap_or(0)))
            .collect()
    }

    pub fn as_json(&self) -> Value {
        serde_json::to_value(&self.data).unwrap_or(Value::Null)
    }
}

/// Sort the top-level keys so a diff of state.json between two runs shows what changed.
fn sorted(data: &StateData) -> Value {
    let mut value = serde_json::to_value(data).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        let entries: Vec<(String, Value)> =
            object.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        object.clear();
        for (key, value) in entries.into_iter().collect::<BTreeMap<_, _>>() {
            object.insert(key, value);
        }
    }
    value
}

fn same_text(left: &str, right: &str) -> bool {
    let fold = |text: &str| -> String {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let (left, right) = (fold(left), fold(right));
    if left.is_empty() || right.is_empty() {
        return false;
    }
    left == right || left.contains(&right) || right.contains(&left)
}

// -- the PAUSE file --------------------------------------------------------

/// Pause everything. A positive `seconds` resumes itself; otherwise the file is deleted by hand.
pub fn write_pause(path: &str, seconds: f64) -> Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(parent)?;
    }
    let resume_at = if seconds > 0.0 { now() + seconds } else { 0.0 };
    let who = std::env::var("USER").unwrap_or_else(|_| "?".into());
    let when = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut handle = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    writeln!(handle, "paused by {who} at {when}")?;
    writeln!(handle, "resume_at={resume_at:.3}")?;
    Ok(())
}

/// Is the pause file in force? One whose `resume_at` has passed removes itself.
pub fn pause_active(path: &str, at: Option<f64>) -> bool {
    if !Path::new(path).exists() {
        return false;
    }
    let at = at.unwrap_or_else(now);
    let Ok(text) = fs::read_to_string(path) else {
        // Unreadable but present: assume paused. A bridge that guessed "not paused" here would
        // answer messages while the operator believed it was silent.
        return true;
    };
    let mut resume_at = 0.0;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("resume_at=") {
            resume_at = value.trim().parse().unwrap_or(0.0);
        }
    }
    if resume_at > 0.0 && at >= resume_at {
        let _ = fs::remove_file(path);
        return false;
    }
    true
}

/// Map a config-level failure onto the shared error type without every caller naming it.
impl From<AlreadyRunning> for Error {
    fn from(exc: AlreadyRunning) -> Self {
        Error::Exec(exc.0)
    }
}

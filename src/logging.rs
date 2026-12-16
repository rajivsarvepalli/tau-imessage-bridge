//! The log: one JSON object per line, plus the same line on stderr while a human is watching.
//!
//! JSONL rather than prose because `bridge logs --grep` and any later `jq` pass both want to
//! filter on fields, and because the daemon runs under launchd where nobody reads stdout.
//!
//! A log is a debugging aid, not a record: the watermarks that decide what counts as new live in
//! `state.json`, and nothing answers a text from the log. So the default root is scratch space the
//! OS reclaims, the active file is rolled at a couple of megabytes, and old files are deleted. The
//! three knobs that said this — `logging.level`, `logging.keep_days`, and a size cap — are now
//! actually consulted; before this they were parsed and ignored, and `bridge.jsonl` grew without
//! bound next to a `launchd.err` that was a byte-for-byte copy of it.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};

use chrono::{Local, TimeZone as _};
use regex::Regex;

/// Clip to `limit` characters *including* the ellipsis, on a character boundary.
///
/// Log lines and previews are bounded so one 100 KB message body cannot fill the log, and the
/// ellipsis says the value is a fragment rather than the whole thing. A panic raised while
/// formatting a log line would be a poor way to find out a text had an odd character in it.
pub fn clip(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit || limit == 0 {
        return if limit == 0 {
            String::new()
        } else {
            text.to_string()
        };
    }
    let mut cut: String = text.chars().take(limit - 1).collect();
    cut.push('…');
    cut
}

/// Milliseconds since the epoch, rounded the way the Python bridge rounded it, so log lines from
/// either implementation sort and diff identically.
pub fn stamp() -> f64 {
    (crate::paths::now() * 1000.0).round() / 1000.0
}

/// How loud the log is. `Debug` exists for a session of "why did it do that", not as a default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
}

pub const LEVELS: [&str; 4] = ["error", "warn", "info", "debug"];

impl Level {
    /// Anything unrecognised is `info`. A typo in a log level must not stop the daemon answering a
    /// text, and `bridge doctor` prints the level in force, so a wrong one is visible.
    pub fn parse(text: &str) -> Level {
        match text.trim().to_lowercase().as_str() {
            "error" => Level::Error,
            "warn" | "warning" => Level::Warn,
            "debug" | "trace" | "verbose" => Level::Debug,
            _ => Level::Info,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warn => "warn",
            Level::Info => "info",
            Level::Debug => "debug",
        }
    }
}

static THRESHOLD: AtomicU8 = AtomicU8::new(Level::Info as u8);

/// Set the process-wide threshold from `logging.level`. The CLI calls it once at startup; a library
/// caller that never calls it gets `info`, which is what every version of this bridge wrote.
pub fn set_level(level: Level) {
    THRESHOLD.store(level as u8, Ordering::Relaxed);
}

pub fn threshold() -> Level {
    match THRESHOLD.load(Ordering::Relaxed) {
        0 => Level::Error,
        1 => Level::Warn,
        3 => Level::Debug,
        _ => Level::Info,
    }
}

/// Does an event at `event` survive the threshold `limit`?
///
/// Pure, because the ordering is the part worth testing and reading the global here would make every
/// test of it race against every other test in the parallel binary.
pub fn emits(limit: Level, event: Level) -> bool {
    event <= limit
}

/// The active log file. Rolled copies sit beside it as `bridge-<stamp>.jsonl`.
pub const ACTIVE_LOG: &str = "bridge.jsonl";

/// What changed when the daemon did its log housekeeping, for one log line about it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Housekeeping {
    pub rolled: Option<String>,
    pub deleted: Vec<String>,
}

impl Housekeeping {
    pub fn did_something(&self) -> bool {
        self.rolled.is_some() || !self.deleted.is_empty()
    }
}

/// Roll, prune, and log what was done. Called on every tick by the daemon and once at the start of
/// each CLI command, because a bridge that cannot read chat.db is still writing a log, and the
/// command that would have tidied it is the one that bails out early.
pub fn tidy(config: &crate::config::Config) -> Housekeeping {
    let report = maintain(
        &config.log_dir,
        config.log_max_bytes,
        config.log_keep_days,
        config.log_keep_files,
        crate::paths::now(),
    );
    if report.did_something() {
        log(
            &config.log_dir,
            "info",
            "log_maintained",
            vec![
                (
                    "rolled",
                    serde_json::json!(report.rolled.clone().unwrap_or_default()),
                ),
                ("deleted", serde_json::json!(report.deleted)),
                ("bytes", serde_json::json!(disk_used(&config.log_dir))),
            ],
        );
    }
    report
}

pub fn maintain(
    directory: &str,
    max_bytes: u64,
    keep_days: i64,
    keep_files: usize,
    at: f64,
) -> Housekeeping {
    // Roll first: the file that just became a rolled copy is then judged for deletion with the rest
    // of them, so a directory far over its caps is brought back inside them in one pass.
    Housekeeping {
        rolled: roll_if_over(directory, max_bytes, at),
        deleted: sweep(directory, keep_days, keep_files),
    }
}

/// Rename `bridge.jsonl` aside when it has grown past `max_bytes`; `0` turns size rolling off.
///
/// The daemon opens the file per line rather than holding it open, so a rename between two writes is
/// safe — the next write simply creates the new active file.
pub fn roll_if_over(directory: &str, max_bytes: u64, at: f64) -> Option<String> {
    if max_bytes == 0 {
        return None;
    }
    let active = Path::new(directory).join(ACTIVE_LOG);
    let size = fs::metadata(&active).map(|meta| meta.len()).unwrap_or(0);
    if size <= max_bytes {
        return None;
    }
    let stamp = format_stamp(at);
    let mut target = format!("bridge-{stamp}.jsonl");
    // Two rolls in the same second happens after a crash loop. A suffix beats overwriting the
    // first copy, which would throw away exactly the log you would want.
    let mut n = 1;
    while Path::new(directory).join(&target).exists() {
        target = format!("bridge-{stamp}-{n}.jsonl");
        n += 1;
    }
    match fs::rename(&active, Path::new(directory).join(&target)) {
        Ok(_) => Some(target),
        Err(_) => None,
    }
}

fn rolled_stamp(path: &Path) -> Option<f64> {
    let name = path.file_name()?.to_string_lossy().to_string();
    let captured = rolled_name().captures(&name)?.get(1)?.as_str().to_string();
    chrono::NaiveDateTime::parse_from_str(&captured, "%Y-%m-%dT%H-%M-%S")
        .ok()
        .and_then(|naive| Local.from_local_datetime(&naive).single())
        .map(|when| when.timestamp() as f64)
}

fn rolled_name() -> &'static Regex {
    static R: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^bridge-(\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2})(-\d+)?\.jsonl$").expect("static")
    })
}

/// Delete rolled logs older than `keep_days`, and any beyond the newest `keep_files`. `keep_days`
/// of 0 means the age test does not apply. Returns what went.
///
/// Only files this module created are touched, and age comes from the name rather than the mtime: an
/// mtime sweep would happily delete a log the operator copied in for a bug report, or one they have
/// had open in an editor for a week.
pub fn sweep(directory: &str, keep_days: i64, keep_files: usize) -> Vec<String> {
    let at = crate::paths::now();
    let cutoff = if keep_days > 0 {
        at - keep_days as f64 * 86_400.0
    } else {
        f64::MIN
    };
    let Ok(read) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut rolled: Vec<(f64, PathBuf)> = read
        .flatten()
        .map(|row| row.path())
        .filter(|path| path.is_file() && path.file_name().map(|n| n != ACTIVE_LOG).unwrap_or(false))
        .filter_map(|path| rolled_stamp(&path).map(|stamp| (stamp, path)))
        .collect();
    // Newest first, so "beyond the newest keep_files" is a slice.
    rolled.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut removed = Vec::new();
    for (index, (stamp, path)) in rolled.into_iter().enumerate() {
        if stamp >= cutoff && index < keep_files {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed.push(
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
        }
    }
    removed.sort();
    removed
}

/// Every log file, newest first: the active one, then the rolled ones.
pub fn files(directory: &str) -> Vec<PathBuf> {
    let mut list = Vec::new();
    let active = Path::new(directory).join(ACTIVE_LOG);
    if active.is_file() {
        list.push(active);
    }
    let Ok(read) = fs::read_dir(directory) else {
        return list;
    };
    let mut rolled: Vec<(f64, PathBuf)> = read
        .flatten()
        .map(|row| row.path())
        .filter(|path| path.is_file())
        .filter_map(|path| rolled_stamp(&path).map(|stamp| (stamp, path)))
        .collect();
    rolled.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    list.extend(rolled.into_iter().map(|(_, path)| path));
    list
}

/// The last `count` lines, oldest first, reaching back into rolled files when the active one does
/// not have `count` (or `count` that match `grep`). Files are read newest-first and stop as soon as
/// there are enough, so printing 25 lines never reads a month of history.
pub fn recent(directory: &str, count: usize, grep: &str) -> Vec<String> {
    let mut newest_first: Vec<String> = Vec::new();
    for path in files(directory) {
        // Within a file the newest lines are at the end, and across files the newest file comes
        // first: walking both backwards is what makes the result "the last N lines" rather than
        // "some N lines from the newest file, then some from the older one".
        for line in tail(&path.to_string_lossy(), (count * 8).max(200))
            .into_iter()
            .rev()
        {
            if !grep.is_empty() && !line.contains(grep) {
                continue;
            }
            newest_first.push(line);
        }
        if newest_first.len() >= count {
            break;
        }
    }
    newest_first.truncate(count);
    newest_first.reverse();
    newest_first
}

/// Bytes in the log directory, for `doctor` and `bridge where`.
pub fn disk_used(directory: &str) -> u64 {
    fs::read_dir(directory)
        .map(|read| {
            read.flatten()
                .filter_map(|row| row.metadata().ok())
                .filter(|meta| meta.is_file())
                .map(|meta| meta.len())
                .sum()
        })
        .unwrap_or(0)
}

fn format_stamp(at: f64) -> String {
    Local
        .timestamp_opt(at as i64, 0)
        .single()
        .map(|when| when.format("%Y-%m-%dT%H-%M-%S").to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Append one event, unless `logging.level` says this one is not worth keeping. Also printed to
/// stderr unless `IBRIDGE_LOG_STDERR=0`, which is how the LaunchAgent keeps its own log readable.
pub fn log(directory: &str, level: &str, event: &str, fields: Vec<(&str, serde_json::Value)>) {
    let severity = Level::parse(level);
    if !emits(threshold(), severity) {
        return;
    }
    let mut record = serde_json::Map::new();
    record.insert("at".into(), serde_json::json!(stamp()));
    record.insert("level".into(), serde_json::json!(severity.as_str()));
    record.insert("event".into(), serde_json::json!(event));
    for (key, value) in fields {
        record.insert(key.to_string(), value);
    }
    let line = serde_json::Value::Object(record).to_string();
    // Best-effort: a full disk or a missing directory must not stop a reply going out.
    let _ = write_line(directory, &line);
    if std::env::var("IBRIDGE_LOG_STDERR")
        .map(|value| value != "0")
        .unwrap_or(true)
    {
        eprintln!("{line}");
    }
}

fn write_line(directory: &str, line: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(directory)?;
    let mut handle = OpenOptions::new()
        .create(true)
        .append(true)
        .open(Path::new(directory).join(ACTIVE_LOG))?;
    handle.write_all(line.as_bytes())?;
    handle.write_all(b"\n")
}

/// The last `count` lines of a file, oldest first. Used by `bridge logs` and `bridge status`.
pub fn tail(path: &str, count: usize) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    if lines.len() <= count {
        return lines;
    }
    lines[lines.len() - count..].to_vec()
}

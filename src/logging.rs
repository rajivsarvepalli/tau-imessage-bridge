//! The log: one JSON object per line, plus the same line on stderr while a human is watching.
//!
//! JSONL rather than prose because `bridge logs --grep` and any later `jq` pass both want to
//! filter on fields, and because the daemon runs under launchd where nobody reads stdout.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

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

/// Append one event to `<directory>/bridge.jsonl`. Also printed to stderr unless
/// `IBRIDGE_LOG_STDERR=0`, which is how the LaunchAgent keeps its own log readable.
pub fn log(directory: &str, level: &str, event: &str, fields: Vec<(&str, serde_json::Value)>) {
    let mut record = serde_json::Map::new();
    record.insert("at".into(), serde_json::json!(stamp()));
    record.insert("level".into(), serde_json::json!(level));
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
        .open(Path::new(directory).join("bridge.jsonl"))?;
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

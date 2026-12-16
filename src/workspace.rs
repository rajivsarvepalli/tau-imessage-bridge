//! The per-thread working directories: what is in them, how big, and how to clear the old ones.
//!
//! Every thread gets a directory under `agent.work_root`, because that is what makes one thread one
//! Tau session and one correspondent's files somebody else's. Nothing reclaims the ones nobody has
//! texted into for a year except an operator looking at a list, which is what this module produces.
//!
//! Deletion is never the default. `prune` reports what it would remove unless told, twice: once by
//! `--prune N` and once by `--yes`. These are directories a model wrote into on somebody's behalf,
//! and `work_root` may well point at a place the operator chose to *keep*.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::config::{Config, Contact};
use crate::paths;

/// One thread's directory under the work root.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// The directory name, which is also the workspace key (`dana-1f8e2c3a`).
    pub name: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub files: usize,
    /// Seconds since anything inside it was last written. `None` when the clock could not say.
    pub idle_seconds: Option<f64>,
    /// The allowlisted contact this directory belongs to, when one still does. A name here is
    /// config order, not a claim: a directory whose contact was deleted stays on disk.
    pub contact: String,
}

impl Entry {
    /// Days since anything in it was written. A directory holding no files at all has no age to
    /// speak of and reads as brand new, because the only safe mistake when listing what to delete
    /// is keeping something that did not need keeping.
    pub fn idle_days(&self, _at: f64) -> f64 {
        self.idle_seconds.unwrap_or(0.0) / 86_400.0
    }

    /// `3.4 MB`, for a column that people read once.
    pub fn human_size(&self) -> String {
        bytes_human(self.bytes)
    }
}

/// Bytes in the units a person reads off a terminal.
pub fn bytes_human(bytes: u64) -> String {
    let value = bytes as f64;
    for (threshold, unit) in [
        (1024.0 * 1024.0 * 1024.0, "GB"),
        (1024.0 * 1024.0, "MB"),
        (1024.0, "KB"),
    ] {
        if value >= threshold {
            return format!("{:.1} {unit}", value / threshold);
        }
    }
    format!("{bytes} B")
}

/// Every directory under the work root, oldest-activity first. A missing root is an empty list —
/// nothing has been answered yet, which is not an error.
pub fn entries(config: &Config) -> Vec<Entry> {
    let root = Path::new(&config.work_root);
    let Ok(read) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let at = paths::now();
    let mut list: Vec<Entry> = read
        .filter_map(|row| row.ok())
        .filter_map(|row| {
            let path = row.path();
            if !path.is_dir() {
                return None;
            }
            let name = row.file_name().to_string_lossy().into_owned();
            let (bytes, files, newest) = tree_size(&path);
            let idle_seconds = newest.map(|newest| (at - newest).max(0.0));
            let contact = config
                .contact_for_workspace(&name)
                .map(|contact| contact.name.clone())
                .unwrap_or_default();
            Some(Entry {
                name,
                path,
                bytes,
                files,
                idle_seconds,
                contact,
            })
        })
        .collect();
    // Longest idle first: the list is read top-down to decide what to delete.
    list.sort_by(|a, b| {
        b.idle_seconds
            .partial_cmp(&a.idle_seconds)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    list
}

/// `(bytes, files, newest mtime)` of a directory tree, without following symlinks.
///
/// Depth is bounded rather than clever: these directories are written by an agent doing a task, and
/// a link loop — or a `node_modules` ten thousand deep — must not hang the command that is supposed
/// to be reporting on it.
pub fn tree_size(path: &Path) -> (u64, usize, Option<f64>) {
    tree_size_from(path, 0)
}

const MAX_DEPTH: usize = 12;

fn tree_size_from(path: &Path, depth: usize) -> (u64, usize, Option<f64>) {
    let mut bytes = 0u64;
    let mut files = 0usize;
    // Only files carry an age: a directory's own mtime moves when an entry is added or removed,
    // not when its contents were last written, and it is the contents that are worth keeping.
    let mut newest: Option<f64> = None;
    if depth >= MAX_DEPTH {
        return (0, 0, newest);
    }
    let Ok(read) = std::fs::read_dir(path) else {
        return (bytes, files, newest);
    };
    for row in read.flatten() {
        let child = row.path();
        let Ok(meta) = std::fs::symlink_metadata(&child) else {
            continue;
        };
        if meta.is_dir() {
            let (inner_bytes, inner_files, inner_newest) = tree_size_from(&child, depth + 1);
            bytes += inner_bytes;
            files += inner_files;
            newest = max_time(newest, inner_newest);
        } else if meta.is_file() {
            bytes += meta.len();
            files += 1;
            newest = max_time(newest, mtime(&child));
        }
    }
    (bytes, files, newest)
}

/// The later of two mtimes, and `None` only when neither side knew.
fn max_time(left: Option<f64>, right: Option<f64>) -> Option<f64> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn mtime(path: &Path) -> Option<f64> {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|when| when.duration_since(UNIX_EPOCH).ok())
        .map(|since| since.as_secs_f64())
}

/// What `prune` did: what went, what stayed, and what refused to go.
#[derive(Debug, Default, Clone)]
pub struct Pruned {
    pub removed: Vec<String>,
    pub kept: Vec<String>,
    pub failed: Vec<(String, String)>,
    pub freed: u64,
}

/// Remove the thread directories idle for more than `days`. With `dry_run` nothing is touched, which
/// is how the command says "this is what you are about to lose" before it is lost.
pub fn prune(config: &Config, days: f64, dry_run: bool) -> Pruned {
    let at = paths::now();
    let mut report = Pruned::default();
    for entry in entries(config) {
        if entry.idle_days(at) <= days {
            report.kept.push(entry.name);
            continue;
        }
        if dry_run {
            report.removed.push(entry.name);
            report.freed += entry.bytes;
            continue;
        }
        match std::fs::remove_dir_all(&entry.path) {
            Ok(_) => {
                report.removed.push(entry.name);
                report.freed += entry.bytes;
            }
            Err(exc) => report.failed.push((entry.name, exc.to_string())),
        }
    }
    report
}

/// A file the bridge may hand to Messages, or why not.
///
/// The boundary is the thread's own workspace. An attachment is a channel *out* of the machine, so
/// the only files that may go down it are ones the bridge or its task put there: `/etc/passwd`,
/// `~/.ssh/id_ed25519` and another correspondent's report are refused by one rule, and that rule is
/// a path check rather than a sentence in a prompt. Symlinks are resolved before the comparison, so
/// a link planted inside the workspace that points at the home directory does not smuggle anything.
pub fn sendable(config: &Config, contact: &Contact, path: &str) -> Result<PathBuf, String> {
    let raw = path.trim();
    if raw.is_empty() {
        return Err("no path".to_string());
    }
    let root = Path::new(&config.work_root).join(config.workspace_key(contact));
    if !root.is_dir() {
        return Err(format!(
            "this thread has no workspace yet at {}",
            root.display()
        ));
    }
    // A relative path is relative to the workspace, which is where the model was told it is.
    let candidate = if raw.starts_with('/') {
        std::path::PathBuf::from(raw)
    } else {
        root.join(raw)
    };
    let real = candidate
        .canonicalize()
        .map_err(|_| format!("no such file: {raw}"))?;
    let root_real = root.canonicalize().map_err(|exc| exc.to_string())?;
    if !real.starts_with(&root_real) {
        return Err(format!(
            "{} is outside this thread's workspace ({})",
            real.display(),
            root_real.display()
        ));
    }
    let meta = std::fs::metadata(&real).map_err(|exc| exc.to_string())?;
    if !meta.is_file() {
        return Err(format!("{} is not a file", real.display()));
    }
    if meta.len() == 0 {
        return Err(format!("{} is empty", real.display()));
    }
    if meta.len() > config.max_attachment_bytes.max(0) as u64 {
        return Err(format!(
            "{} is {} MB, over the {} MB cap",
            real.display(),
            (meta.len() as f64 / 1024.0 / 1024.0 * 10.0).round() / 10.0,
            (config.max_attachment_bytes / (1024 * 1024)).max(0),
        ));
    }
    Ok(real)
}

/// Total bytes under the work root, for `bridge where` and the space line in `doctor`.
pub fn total_bytes(config: &Config) -> u64 {
    tree_size(Path::new(&config.work_root)).0
}

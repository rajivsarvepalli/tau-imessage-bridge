//! Where things live: `~`, `$VAR`, the install root, and finding a binary on `PATH`.

use std::path::{Path, PathBuf};

/// The operator's home directory. `HOME` is authoritative under launchd, where the parent
/// process is not a login shell.
pub fn home() -> PathBuf {
    match std::env::var("HOME") {
        Ok(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from("/"),
    }
}

/// The scratch root the OS reclaims: `$TMPDIR`, falling back to `/tmp`.
///
/// On macOS `$TMPDIR` is per-user (`/var/folders/…/T/`), which is what `darwin` cleans on a reboot
/// and after a few weeks of disuse, and it is not world-writable the way `/tmp` is — the working
/// directory holds transcripts of somebody's messages and the files a task wrote about them.
pub fn scratch_root() -> PathBuf {
    match std::env::var("TMPDIR") {
        Ok(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from("/tmp"),
    }
}

/// Where the logs live by default: under the same scratch root as the thread directories.
///
/// A log is a debugging aid, not a record — the watermarks that decide what counts as new are in
/// `state.json`, and nothing answers a text from the log. Scratch space is where things that are not
/// worth keeping belong, and the OS reclaims it if the bridge's own retention does not.
pub fn default_log_root(name: &str) -> PathBuf {
    scratch_root().join(name).join("logs")
}

/// Where a thread's working directory lives by default: under the scratch root, so the harness's
/// sessions, downloads and half-finished reports disappear the way the OS already cleans temporary
/// files, instead of accumulating in Application Support forever.
pub fn default_work_root() -> PathBuf {
    scratch_root().join("iMessageBridge").join("work")
}

/// Create `path` if needed and leave it readable only by this user.
///
/// The default scratch root is per-user, but when `TMPDIR` is unset the fallback is `/tmp`, and a
/// thread's working directory holds a transcript of somebody's messages plus whatever the task
/// downloaded about them. 0700 costs nothing and does not depend on who else can see the parent.
pub fn ensure_private(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// The mode of a directory as three octal digits, for `doctor` and `bridge workspace`.
#[cfg(unix)]
pub fn mode(path: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => format!("{:03o}", meta.permissions().mode() & 0o777),
        Err(_) => "????".to_string(),
    }
}

#[cfg(not(unix))]
pub fn mode(_path: &Path) -> String {
    "n/a".to_string()
}

/// Whether a path is readable only by its owner. On the paths that are not (a work root created by
/// hand, or by an older version) `doctor` says so rather than leaving a stranger's texts in a
/// directory every account on the Mac can list.
pub fn is_private(path: &Path) -> bool {
    mode(path)
        .parse::<u32>()
        .map(|bits| bits & 0o077 == 0)
        .unwrap_or(true)
}

#[cfg(not(unix))]
pub fn mode(_path: &Path) -> String {
    "n/a".to_string()
}

/// Substitute `$VAR` and `${VAR}`, then a leading `~`.
fn expand_vars(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '$' {
            out.push(ch);
            continue;
        }
        let braced = chars.peek() == Some(&'{');
        if braced {
            chars.next();
        }
        let mut name = String::new();
        while let Some(&next) = chars.peek() {
            let stop = if braced {
                next == '}'
            } else {
                !(next.is_alphanumeric() || next == '_')
            };
            if stop {
                break;
            }
            name.push(next);
            chars.next();
        }
        if braced {
            chars.next();
        }
        match std::env::var(&name) {
            Ok(value) => out.push_str(&value),
            Err(_) => {
                // Unset means "leave it alone", so a literal `$HOME` in a config path stays
                // visible in an error instead of silently becoming an empty segment.
                out.push('$');
                if braced {
                    out.push('{');
                }
                out.push_str(&name);
                if braced {
                    out.push('}');
                }
            }
        }
    }
    out
}

/// `~/x` and `$HOME/x` become absolute paths. Relative paths are taken against `base`.
pub fn expand_in(text: &str, base: &Path) -> String {
    let substituted = expand_vars(text.trim());
    let user_wide = match substituted.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if substituted == "~" => home(),
        _ => PathBuf::from(&substituted),
    };
    let absolute = if user_wide.is_absolute() {
        user_wide
    } else {
        base.join(user_wide)
    };
    absolutize(&absolute)
}

/// `expand_in` against the current directory.
pub fn expand(text: &str) -> String {
    let current = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    expand_in(text, &current)
}

/// Lexical normalisation: `a/./b` and `a/x/../b` collapse. No syscalls, so it works on paths
/// that do not exist yet (which is most of the ones config points at on a fresh install).
fn absolutize(path: &Path) -> String {
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for chunk in path.components() {
        use std::path::Component::*;
        match chunk {
            CurDir => {}
            ParentDir => {
                if parts.len() > 1 && parts.last().map(|p| p != "/").unwrap_or(true) {
                    parts.pop();
                }
            }
            other => parts.push(other.as_os_str().to_os_string()),
        }
    }
    let joined = PathBuf::from_iter(parts);
    joined.to_string_lossy().into_owned()
}

/// The directory the bridge's own resources (`applescript/`, `bin/ibreact`, `rules/`) live in.
///
/// A cargo build runs from `target/debug`, a release install runs from `~/Applications/…`, and
/// `IBRIDGE_HOME` is how the LaunchAgent pins it. First one that has an `applescript` directory
/// wins, so a stray relative path cannot quietly make sends fail.
pub fn install_root() -> PathBuf {
    if let Ok(value) = std::env::var("IBRIDGE_HOME") {
        if !value.trim().is_empty() {
            return PathBuf::from(expand(&value));
        }
    }
    let start = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    let mut candidate = start.parent().map(|p| p.to_path_buf());
    let mut hops = 0;
    while let Some(dir) = candidate {
        if dir.join("applescript").is_dir() {
            return dir;
        }
        if dir == Path::new("/") || hops > 6 {
            break;
        }
        hops += 1;
        candidate = dir.parent().map(|p| p.to_path_buf());
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Find `binary` on `PATH`, the way `shutil.which` does. An absolute or relative path with a
/// slash in it is checked directly — config is allowed to name `/opt/homebrew/bin/tau`.
pub fn which(binary: &str) -> Option<PathBuf> {
    let path = PathBuf::from(binary);
    if binary.contains('/') {
        return is_executable(&path).then_some(path);
    }
    let search = std::env::var("PATH").unwrap_or_default();
    for entry in search.split(':') {
        if entry.is_empty() {
            continue;
        }
        let candidate = Path::new(entry).join(binary);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Seconds since the Unix epoch, as a float. chat.db, state.json and the pause files all speak
/// in these, so one clock keeps them comparable.
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default()
}

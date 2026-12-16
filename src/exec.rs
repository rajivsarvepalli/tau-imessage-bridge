//! Running other programs: the only way the bridge talks to Tau, Messages, or its helpers.
//!
//! Every call is bounded. A permission dialog nobody has answered makes `osascript` hang
//! indefinitely and a slow local model makes a harness run hang, and in both cases the daemon
//! has to survive it: one stuck call must not take the poll loop down, and must not stall the
//! acknowledgement of a real message either.

use std::io::Read;

#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use wait_timeout::ChildExt;

use crate::error::{Error, Result};
use crate::logging::clip;

#[derive(Debug, Clone, Default)]
pub struct Exec {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
    pub timed_out: bool,
    /// Stopped on purpose, by an operator who changed their mind. Different from `timed_out`:
    /// nothing went wrong, and an apology is the wrong answer to "stop".
    pub cancelled: bool,
}

impl Exec {
    pub fn ok(&self) -> bool {
        self.code == 0 && !self.timed_out && !self.cancelled
    }

    /// Everything the child said, folded onto one line and capped. This is what lands in the log
    /// and in the "why did that fail" line the operator reads.
    pub fn detail(&self) -> String {
        let joined = format!("{} {}", self.stdout, self.stderr);
        let folded = joined.split_whitespace().collect::<Vec<_>>().join(" ");
        clip(&folded, 400)
    }
}

/// `IBRIDGE_TEST_GUARD` is set by the test suite. It exists because the bridge's "agent" is a
/// real, paid model runner: a test that forgets to install a double would otherwise spend money
/// and text somebody. Refusing here covers every caller at once.
pub fn guarded() -> bool {
    std::env::var("IBRIDGE_TEST_GUARD").is_ok_and(|value| !value.is_empty() && value != "0")
}

fn join(argv: &[String]) -> String {
    argv.to_vec().join(" ")
}

/// A request to stop a child that is already running.
///
/// Cloning gives another handle to the same flag, so the loop can hold one end — and act on a
/// "stop" text from the operator — while the thread that spawned the child watches the other.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn new() -> Cancel {
        Cancel::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Run `argv` to completion or to `timeout`, capturing both streams.
///
/// The timeout kills the child rather than abandoning it: a harness run left running after the
/// bridge gave up on it would keep spending tokens and would still hold the thread's session.
///
/// Refuses to run anything while `IBRIDGE_TEST_GUARD` is set; see [`guarded`].
pub fn run(argv: &[String], timeout: f64, cwd: Option<&str>) -> Result<Exec> {
    run_with_env(argv, timeout, cwd, &[])
}

/// As [`run`], with extra environment variables layered on top of the inherited ones.
pub fn run_with_env(
    argv: &[String],
    timeout: f64,
    cwd: Option<&str>,
    extra_env: &[(String, String)],
) -> Result<Exec> {
    if guarded() {
        return Err(Error::Exec(format!(
            "test guard: refusing to run [{}]. Point the caller at a stub binary, or call \
             run_unguarded deliberately if proving the runner itself is the point.",
            join(argv)
        )));
    }
    run_unguarded_with_env(argv, timeout, cwd, extra_env)
}

/// The runner without the test-guard check.
///
/// Only for proving this module's own behaviour — a timeout really kills the child — and for the
/// read-only OS queries in [`probe`]. Nothing in the bridge should call it: every path that can
/// text somebody or bill a model goes through [`run`].
pub fn run_unguarded(argv: &[String], timeout: f64, cwd: Option<&str>) -> Result<Exec> {
    run_unguarded_with_env(argv, timeout, cwd, &[])
}

/// As [`run_unguarded`], with extra environment variables layered on top.
pub fn run_unguarded_with_env(
    argv: &[String],
    timeout: f64,
    cwd: Option<&str>,
    extra_env: &[(String, String)],
) -> Result<Exec> {
    run_inner(argv, timeout, cwd, extra_env, None)
}

/// As [`run`], and stoppable while it runs.
///
/// This is what makes "text me when it is done, and I can call it off" true: the child is in its own
/// process group, so killing it takes the harness *and* whatever it had started — the build, the
/// test run — rather than leaving an orphan holding the repository.
pub fn run_cancellable(
    argv: &[String],
    timeout: f64,
    cwd: Option<&str>,
    cancel: &Cancel,
) -> Result<Exec> {
    if guarded() {
        return Err(Error::Exec(format!(
            "test guard: refusing to run [{}]. Point the caller at a stub binary.",
            join(argv)
        )));
    }
    run_unguarded_cancellable(argv, timeout, cwd, cancel)
}

/// The cancellable runner without the test-guard check, for proving this module's own behaviour.
pub fn run_unguarded_cancellable(
    argv: &[String],
    timeout: f64,
    cwd: Option<&str>,
    cancel: &Cancel,
) -> Result<Exec> {
    run_inner(argv, timeout, cwd, &[], Some(cancel))
}

fn run_inner(
    argv: &[String],
    timeout: f64,
    cwd: Option<&str>,
    extra_env: &[(String, String)],
    cancel: Option<&Cancel>,
) -> Result<Exec> {
    let Some((first, rest)) = argv.split_first() else {
        return Err(Error::Exec("nothing to run".into()));
    };
    let mut command = Command::new(first);
    command
        .args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    for (key, value) in extra_env {
        command.env(key, value);
    }
    // Its own process group, so a kill reaches the whole tree rather than just the direct child.
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|exc| {
        if exc.kind() == std::io::ErrorKind::NotFound {
            Error::Exec(format!("executable not found: {first}"))
        } else {
            Error::Exec(format!("could not run {first}: {exc}"))
        }
    })?;

    // Both pipes are drained on their own threads before waiting, or a chatty child fills the
    // 64 KiB pipe buffer and blocks, and the timeout fires on a program that was only stuck on I/O.
    let out_reader = child.stdout.take().map(spawn_drain);
    let err_reader = child.stderr.take().map(spawn_drain);

    let mut timed_out = false;
    let mut cancelled = false;
    // `timeout <= 0` means "wait as long as it takes", which is what a five-hour build needs. The
    // pipes are already draining on their own threads, so the only thing that can hold here is the
    // child itself working, and a kill-on-timer would be the bug rather than the safety net.
    let status = if timeout <= 0.0 && cancel.is_none() {
        match child.wait() {
            Ok(status) => Some(status),
            Err(exc) => return Err(Error::Exec(format!("waiting on {first}: {exc}"))),
        }
    } else if cancel.is_none() {
        match child.try_wait() {
            Ok(Some(status)) => Some(status),
            Ok(None) => match child.wait_timeout(Duration::from_secs_f64(timeout.max(0.1))) {
                Ok(Some(status)) => Some(status),
                Ok(None) => {
                    timed_out = true;
                    let _ = kill_group(&mut child);
                    let _ = child.wait();
                    None
                }
                Err(exc) => return Err(Error::Exec(format!("waiting on {first}: {exc}"))),
            },
            Err(exc) => return Err(Error::Exec(format!("waiting on {first}: {exc}"))),
        }
    } else {
        // A turn that can be stopped is polled, not slept through: 100 ms is nothing next to a task
        // measured in minutes, and it is what makes "STOP" land while the harness is mid-build.
        let deadline = if timeout > 0.0 {
            crate::paths::now() + timeout
        } else {
            f64::INFINITY
        };
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {}
                Err(exc) => return Err(Error::Exec(format!("waiting on {first}: {exc}"))),
            }
            if cancel.map(|c| c.cancelled()).unwrap_or(false) {
                cancelled = true;
                let _ = kill_group(&mut child);
                let _ = child.wait();
                break None;
            }
            if crate::paths::now() >= deadline {
                timed_out = true;
                let _ = kill_group(&mut child);
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let stdout = out_reader.map(join_reader).unwrap_or_default();
    let stderr = err_reader.map(join_reader).unwrap_or_default();
    if cancelled {
        return Ok(Exec {
            stdout,
            stderr: if stderr.trim().is_empty() {
                "stopped on request".to_string()
            } else {
                stderr
            },
            // 143 is what a process killed by SIGTERM reports. It is a convention, not a claim about
            // the signal the child saw, and callers only ever compare it against 0.
            code: 143,
            timed_out: false,
            cancelled: true,
        });
    }
    if timed_out {
        // The stall *is* the diagnosis: a blocked permission dialog looks exactly like this, and
        // a caller that only saw "code 124" would send the operator looking in the wrong place.
        let note = format!(
            "no answer in {timeout:.0}s. A permission dialog waiting on screen looks exactly \
             like this."
        );
        return Ok(Exec {
            stdout,
            stderr: if stderr.trim().is_empty() {
                note
            } else {
                stderr
            },
            code: 124,
            timed_out: true,
            cancelled: false,
        });
    }
    // A child killed by a signal has no exit code. Reporting 1 keeps "did it work" a single
    // `code == 0` test at every call site, which is what the callers actually ask.
    let code = status.and_then(|s| s.code()).unwrap_or(1);
    Ok(Exec {
        stdout,
        stderr,
        code,
        timed_out: false,
        cancelled: false,
    })
}

/// Kill the child and everything it started. The child is its own process group leader (see
/// `run_inner`), so the negative pid is the whole tree.
fn kill_group(child: &mut std::process::Child) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        // SAFETY: `killpg` on a pid this process spawned. Killing the group is the point.
        let rc = unsafe { libc::killpg(pid, libc::SIGKILL) };
        if rc == 0 {
            return Ok(());
        }
    }
    let _ = child.kill();
    Ok(())
}

fn spawn_drain<R: Read + Send + 'static>(reader: R) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut reader = reader;
        let mut buffer = Vec::new();
        // Lossy rather than an error: AppleScript emits odd bytes when a chat name holds a smart quote.
        let _ = reader.read_to_end(&mut buffer);
        String::from_utf8_lossy(&buffer).into_owned()
    })
}

fn join_reader(handle: std::thread::JoinHandle<String>) -> String {
    handle.join().unwrap_or_default()
}

/// A yes/no question asked of the operating system — "is Messages running?" — where the answer is
/// the exit status and nothing can be changed by running it. These are the only calls allowed to
/// skip the test guard.
pub fn probe(argv: &[String]) -> bool {
    let Some((first, rest)) = argv.split_first() else {
        return false;
    };
    match Command::new(first)
        .args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) => status.code() == Some(0),
        Err(_) => false,
    }
}

/// Run a child whose output goes to the terminal instead of being captured. `bridge react --list`
/// hands the screen over to the helper deliberately, so the outline is not swallowed into a string.
pub fn inherit(argv: &[String]) -> Result<i32> {
    let Some((first, rest)) = argv.split_first() else {
        return Err(Error::Exec("nothing to run".into()));
    };
    if guarded() {
        return Err(Error::Exec(format!(
            "test guard: refusing to run {first} (see the note in exec.rs)"
        )));
    }
    match Command::new(first).args(rest).status() {
        Ok(status) => Ok(status.code().unwrap_or(1)),
        Err(exc) => Err(Error::Exec(format!("could not run {first}: {exc}"))),
    }
}

/// The seam the outbound layer runs through.
///
/// [`Process`] is the real one. A test installs a recorder instead, which is how the failure modes
/// of `send` are checked without a Messages.app in reach and without lifting the test guard for the
/// whole suite.
pub trait Runner: std::fmt::Debug {
    fn run(&self, argv: &[String], timeout: f64, cwd: Option<&str>) -> Result<Exec>;
}

/// The real process runner.
#[derive(Debug, Clone, Copy)]
pub struct Process;

impl Runner for Process {
    fn run(&self, argv: &[String], timeout: f64, cwd: Option<&str>) -> Result<Exec> {
        run(argv, timeout, cwd)
    }
}

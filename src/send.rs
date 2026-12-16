//! Talking back: sending text through Messages, and putting a tapback on a message.
//!
//! Nothing here writes to `chat.db`. Text goes out with AppleScript (`send … to chat`), which is
//! the supported path. A tapback is not scriptable, so it is done the only other way that works:
//! open the thread, then drive Messages' own context menu over the Accessibility API with the
//! `ibreact` helper. Both are best-effort and report why they failed.
//!
//! The paths to those two things come from [`crate::config::Config`], not from module constants,
//! so an embedded caller (or a test) decides which `osascript` and which helper are used.

use std::fs;
use std::path::Path;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::exec::{self, Process, Runner};
use crate::logging::clip;
use crate::paths;
use std::sync::Arc;

/// What a send or a reaction did. `detail` is always worth logging: it is the difference between
/// "failed" and "failed because Accessibility was denied".
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub ok: bool,
    pub detail: String,
}

impl Outcome {
    pub fn new(ok: bool, detail: impl Into<String>) -> Outcome {
        Outcome {
            ok,
            detail: detail.into(),
        }
    }
}

impl From<bool> for Outcome {
    fn from(ok: bool) -> Outcome {
        Outcome::new(ok, "")
    }
}

/// Apple's AppleEvent error codes, translated into the setting to change. Every one of these is a
/// permission that fails silently unless somebody spells it out.
pub fn explain(stderr: &str) -> String {
    let hints: [(&str, &str); 5] = [
        (
            "-1743",
            "Automation permission denied. Allow the bridge to control Messages in System \
                   Settings > Privacy & Security > Automation.",
        ),
        (
            "-2753",
            "AppleScript could not load Messages' vocabulary, which is what a missing \
                   Automation grant looks like from here. Allow the bridge to control Messages in \
                   System Settings > Privacy & Security > Automation. If it is already allowed, \
                   quit and reopen Messages.",
        ),
        (
            "-1712",
            "Messages did not answer the AppleEvent in time. It is usually waiting on a \
                   permission dialog on screen, or not running.",
        ),
        ("-1728", "Messages could not find that conversation."),
        (
            "-25211",
            "Accessibility permission denied. Allow the bridge in System Settings > \
                    Privacy & Security > Accessibility.",
        ),
    ];
    for (code, hint) in hints {
        if stderr.contains(code) {
            return hint.to_string();
        }
    }
    clip(
        &stderr.split_whitespace().collect::<Vec<_>>().join(" "),
        400,
    )
}

/// Everything that needs a path to Messages' scripting bridge and to the tapback helper.
#[derive(Debug, Clone)]
pub struct Messenger {
    pub applescript_dir: String,
    pub helper: String,
    pub osascript: String,
    /// What actually runs the children. [`Process`] in production; a recorder in a test.
    pub runner: Arc<dyn Runner + Send + Sync>,
}

impl Messenger {
    /// Point the bridge at a specific AppleScript directory and tapback helper, with the system
    /// `osascript`. Config builds [`Messenger::from_config`]; an embedded caller can build this
    /// around a helper and interpreter living anywhere.
    pub fn new(applescript_dir: impl Into<String>, helper: impl Into<String>) -> Messenger {
        Messenger::with_osascript(applescript_dir, helper, "/usr/bin/osascript")
    }

    /// As [`Messenger::new`], with the AppleScript interpreter named explicitly.
    pub fn with_osascript(
        applescript_dir: impl Into<String>,
        helper: impl Into<String>,
        osascript: impl Into<String>,
    ) -> Messenger {
        Messenger::with_runner(applescript_dir, helper, osascript, Arc::new(Process))
    }

    /// As [`Messenger::new`], with the process runner supplied. This is the testing and embedding
    /// seam: nothing below this point touches the machine.
    pub fn with_runner(
        applescript_dir: impl Into<String>,
        helper: impl Into<String>,
        osascript: impl Into<String>,
        runner: Arc<dyn Runner + Send + Sync>,
    ) -> Messenger {
        Messenger {
            applescript_dir: applescript_dir.into(),
            helper: helper.into(),
            osascript: osascript.into(),
            runner,
        }
    }

    /// Everything the outbound layer needs, taken from config: where the AppleScript lives, which
    /// helper puts tapbacks, which interpreter to use, and the system process runner.
    pub fn from_config(config: &Config) -> Messenger {
        Messenger::with_runner(
            config.applescript_dir.clone(),
            config.reaction_binary.clone(),
            config.osascript.clone(),
            std::sync::Arc::new(crate::exec::Process),
        )
    }

    fn script(&self, name: &str) -> Result<String> {
        let path = Path::new(&self.applescript_dir).join(name);
        if !path.is_file() {
            return Err(Error::Send(format!(
                "missing AppleScript: {}",
                path.display()
            )));
        }
        Ok(path.to_string_lossy().into_owned())
    }

    pub fn reaction_helper(&self) -> Option<String> {
        paths::which(&self.helper).map(|p| p.to_string_lossy().into_owned())
    }

    // -- text --------------------------------------------------------------

    /// The exact argument vector [`Self::send_text`] will run, factored out so the plumbing is testable
    /// without a Messages.app in reach.
    pub fn send_text_argv(
        &self,
        script: &str,
        chat_guid: &str,
        body_file: &str,
        handle: &str,
        timeout: f64,
    ) -> Vec<String> {
        vec![
            self.osascript.clone(),
            script.to_string(),
            chat_guid.to_string(),
            body_file.to_string(),
            Self::fallback_handle(chat_guid, handle).to_string(),
            ((timeout - 5.0).max(10.0) as i64).to_string(),
        ]
    }

    /// The handle `send.applescript` may address if the chat id is unknown — empty for a group.
    ///
    /// A group guid is `service;+;chat…` and a 1:1 is `service;-;handle`. The script's fallback sends
    /// to a *participant*, which in a group means the reply arrives as a private message to whoever
    /// spoke, in a conversation nobody asked for. Silence is the right failure there: the send is
    /// reported as failed and the thread keeps its peace.
    pub fn fallback_handle<'a>(chat_guid: &str, handle: &'a str) -> &'a str {
        if chat_guid.contains(";+;") {
            ""
        } else {
            handle
        }
    }

    /// Send one message to a thread by its id, falling back to addressing the participant.
    pub fn send_text(&self, chat_guid: &str, text: &str, handle: &str, timeout: f64) -> Outcome {
        let body = text.trim();
        if body.is_empty() {
            return Outcome::new(false, "nothing to send");
        }
        let script = match self.script("send.applescript") {
            Ok(script) => script,
            Err(exc) => return Outcome::new(false, exc.to_string()),
        };
        let body_file = match write_temp(body) {
            Ok(path) => path,
            Err(exc) => return Outcome::new(false, exc.to_string()),
        };
        let argv = self.send_text_argv(&script, chat_guid, &body_file, handle, timeout);
        let result = self.runner.run(&argv, timeout, None);
        let _ = fs::remove_file(&body_file);
        match result {
            Ok(exec) if exec.ok() => Outcome::new(
                true,
                if exec.stdout.trim().is_empty() {
                    "sent".to_string()
                } else {
                    exec.stdout.trim().to_string()
                },
            ),
            Ok(exec) => Outcome::new(false, explain(&exec.stderr)),
            Err(exc) => Outcome::new(false, exc.to_string()),
        }
    }

    /// The exact argv [`Self::send_file`] will run, factored out so the attachment path is testable
    /// without Messages.
    pub fn send_file_argv(
        &self,
        script: &str,
        chat_guid: &str,
        path: &str,
        handle: &str,
        timeout: f64,
    ) -> Vec<String> {
        vec![
            self.osascript.clone(),
            script.to_string(),
            chat_guid.to_string(),
            path.to_string(),
            Self::fallback_handle(chat_guid, handle).to_string(),
            ((timeout - 5.0).max(10.0) as i64).to_string(),
        ]
    }

    /// Send one file as an attachment. The path is expected to have been checked already — see
    /// [`crate::workspace::sendable`] — because the interesting failure of an attachment is not
    /// "Messages refused" but "the bridge offered somebody's ssh key".
    pub fn send_file(&self, chat_guid: &str, path: &str, handle: &str, timeout: f64) -> Outcome {
        if path.trim().is_empty() {
            return Outcome::new(false, "nothing to attach");
        }
        let script = match self.script("attach.applescript") {
            Ok(script) => script,
            Err(exc) => return Outcome::new(false, exc.to_string()),
        };
        let argv = self.send_file_argv(&script, chat_guid, path, handle, timeout);
        match self.runner.run(&argv, timeout, None) {
            Ok(exec) if exec.ok() => {
                let stdout = exec.stdout.trim();
                Outcome::new(
                    true,
                    if stdout.is_empty() {
                        format!("attached {path}")
                    } else {
                        stdout.to_string()
                    },
                )
            }
            Ok(exec) => Outcome::new(false, explain(&exec.stderr)),
            Err(exc) => Outcome::new(false, exc.to_string()),
        }
    }

    /// Ask Messages whether it has this conversation. `-1728` means it does not.
    pub fn thread_exists(&self, chat_id: &str, timeout: f64) -> Outcome {
        let script = match self.script("open.applescript") {
            Ok(script) => script,
            Err(exc) => return Outcome::new(false, exc.to_string()),
        };
        let argv = vec![self.osascript.clone(), script, chat_id.to_string()];
        match self.runner.run(&argv, timeout, None) {
            Ok(exec) if exec.ok() => Outcome::new(true, exec.stdout.trim().to_string()),
            Ok(exec) => Outcome::new(false, explain(&exec.stderr)),
            Err(exc) => Outcome::new(false, exc.to_string()),
        }
    }

    /// Bring the thread forward through the `imessage:` URL scheme.
    ///
    /// Messages' dictionary has no way to focus a chat — a chat has only id, name and account — so
    /// this is the only supported route to the window whose bubbles a tapback has to be put on.
    pub fn raise_thread(&self, handle: &str) -> Outcome {
        if handle.is_empty() {
            return Outcome::new(false, "no handle to focus");
        }
        let target = format!("imessage://{handle}");
        let argv = vec!["/usr/bin/open".to_string(), target.clone()];
        match self.runner.run(&argv, 20.0, None) {
            Ok(exec) if exec.ok() => Outcome::new(true, target),
            Ok(exec) => {
                let detail = explain(&exec.stderr);
                Outcome::new(
                    false,
                    if detail.is_empty() {
                        format!("open {target} failed")
                    } else {
                        detail
                    },
                )
            }
            Err(exc) => Outcome::new(false, exc.to_string()),
        }
    }

    /// Confirm the conversation exists, then make it the front window.
    pub fn open_thread(&self, chat_id: &str, handle: &str, timeout: f64) -> Outcome {
        let exists = self.thread_exists(chat_id, timeout);
        if !exists.ok {
            return exists;
        }
        let focused = self.raise_thread(handle);
        let second = if focused.ok {
            focused.detail.clone()
        } else {
            format!("could not raise: {}", focused.detail)
        };
        Outcome::new(true, format!("{}; {second}", exists.detail))
    }

    // -- tapbacks ----------------------------------------------------------

    /// Put a tapback on the newest bubble matching `needle` in `chat_guid`.
    #[allow(clippy::too_many_arguments)]
    pub fn react(
        &self,
        chat_guid: &str,
        tapback: &str,
        needle: &str,
        open_first: bool,
        handle: &str,
        timeout: f64,
    ) -> Outcome {
        let Some(helper) = self.reaction_helper() else {
            return Outcome::new(
                false,
                "reaction helper not built (run scripts/build-react.sh)",
            );
        };
        if open_first {
            let focused = self.open_thread(chat_guid, handle, 20.0);
            if !focused.ok {
                return Outcome::new(false, format!("could not open thread: {}", focused.detail));
            }
            std::thread::sleep(std::time::Duration::from_millis(350));
        }
        let mut argv = vec![helper, "--tapback".to_string(), tapback.to_string()];
        if !needle.is_empty() {
            argv.push("--match".to_string());
            argv.push(clip(needle, 120));
        }
        match self.runner.run(&argv, timeout, None) {
            Ok(exec) if exec.ok() => {
                let detail = format!("{} {}", exec.stdout, exec.stderr)
                    .trim()
                    .to_string();
                Outcome::new(
                    true,
                    if detail.is_empty() {
                        "reacted".into()
                    } else {
                        detail
                    },
                )
            }
            Ok(exec) => {
                let detail = format!("{} {}", exec.stdout, exec.stderr)
                    .trim()
                    .to_string();
                Outcome::new(
                    false,
                    if detail.is_empty() {
                        format!("helper exit {}", exec.code)
                    } else {
                        detail
                    },
                )
            }
            Err(exc) => Outcome::new(false, exc.to_string()),
        }
    }

    /// Does the helper exist, and can it see Messages through Accessibility?
    pub fn probe_reactions(&self, timeout: f64) -> Outcome {
        let Some(helper) = self.reaction_helper() else {
            return Outcome::new(false, "helper not built (run scripts/build-react.sh)");
        };
        match self
            .runner
            .run(&[helper, "--probe".to_string()], timeout, None)
        {
            Ok(exec) => Outcome::new(
                exec.ok(),
                format!("{} {}", exec.stdout, exec.stderr)
                    .trim()
                    .to_string(),
            ),
            Err(exc) => Outcome::new(false, exc.to_string()),
        }
    }

    /// Write what Accessibility can see to a file, and say where it went.
    ///
    /// Two passes: the bare window outline, then the same window with the newest bubble pressed
    /// and held — the reaction picker only exists while that press is up, and it is a popover of
    /// buttons rather than a menu, so nothing short of pressing shows it. With `menu`, the second
    /// pass walks into the menu instead — `["Tapback Details", "Add Emoji as Tapback"]` — which is
    /// how a route nobody has mapped yet gets mapped.
    ///
    /// It has to be the daemon that looks: the grant belongs to that process, never to a terminal,
    /// and an ssh session has no GUI identity to grant anything to. Hence a file rather than a
    /// return value — a window outline is hundreds of lines and does not belong in state.json.
    ///
    /// Moving the pointer and right-clicking is a focus steal, so this runs only when asked for.
    pub fn describe_reactions(
        &self,
        log_dir: &str,
        tapback: &str,
        menu: Option<&[String]>,
        timeout: f64,
        max_lines: usize,
    ) -> Outcome {
        let Some(helper) = self.reaction_helper() else {
            return Outcome::new(false, "helper not built (run scripts/build-react.sh)");
        };
        let (passes, budget): (Vec<Vec<String>>, f64) = match menu {
            // The outline is a 4,000-element walk and would spend the whole timeout before the
            // menu was even opened; a drill already prints what is on screen at each step.
            Some(path) if !path.is_empty() => (
                vec![vec![helper.clone(), "--drill".to_string(), path.join("|")]],
                timeout.max(45.0),
            ),
            _ => (
                vec![
                    vec![helper.clone(), "--tree".to_string()],
                    vec![helper, "--reveal".to_string(), tapback.to_string()],
                ],
                timeout,
            ),
        };
        let mut sections: Vec<String> = Vec::new();
        let mut codes: Vec<i32> = Vec::new();
        for argv in passes {
            let Some(flag) = argv.get(1) else { continue };
            let result = match self.runner.run(&argv, budget, None) {
                Ok(result) => result,
                Err(exc) => return Outcome::new(false, exc.to_string()),
            };
            codes.push(result.code);
            let body = result.stdout.trim().to_string();
            let body = if body.is_empty() {
                result.stderr.trim().to_string()
            } else {
                body
            };
            let label = Path::new(flag)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let mut note = if result.ok() {
                String::new()
            } else {
                format!(" (exit {})", result.code)
            };
            if flag == "--drill" {
                let walked = menu.unwrap_or(&[]).join(" > ");
                note = format!(" via {walked}{note}");
            }
            sections.push(format!(
                "== {label}{note} ==\n{}",
                if body.is_empty() {
                    "(no output)".to_string()
                } else {
                    body
                }
            ));
        }
        if !codes.contains(&0) {
            // Nothing was seen, so there is no outline worth reading and no file worth leaving behind.
            let exits = codes
                .iter()
                .map(|code| code.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            return Outcome::new(
                false,
                format!("the helper could not see Messages (exits {exits})"),
            );
        }
        let text = sections.join("\n\n");
        let lines: Vec<&str> = text.lines().collect();
        let target = Path::new(log_dir).join("ax-dump.txt");
        if let Err(exc) = write_dump(log_dir, &target, &lines, max_lines) {
            return Outcome::new(false, exc.to_string());
        }
        let kept = if lines.len() <= max_lines {
            String::new()
        } else {
            format!(" (first {max_lines} written)")
        };
        Outcome::new(
            true,
            format!("{} line(s) -> {}{kept}", lines.len(), target.display()),
        )
    }

    /// Pulse the composer so Messages shows its own typing indicator.
    ///
    /// There is no API for the three-dot bubble. It is a side effect of keystrokes arriving in the
    /// message field, so this causes the effect rather than requesting it — a space typed and
    /// deleted, leaving the composer exactly as it was found.
    ///
    /// One pulse by default, because the usual caller is a thread that will keep pulsing. A
    /// refusal is normal: it means the composer already has text, and typing into someone's draft
    /// to show a fake "typing" would be worse than showing nothing.
    pub fn typing_hint(&self, pulses: i64, timeout: f64) -> Outcome {
        let Some(helper) = self.reaction_helper() else {
            return Outcome::new(false, "helper not built (run scripts/build-react.sh)");
        };
        let argv = vec![
            helper,
            "--typing".to_string(),
            "--pulses".to_string(),
            pulses.to_string(),
        ];
        let budget = timeout.max(1.0 + 1.5 * pulses as f64);
        match self.runner.run(&argv, budget, None) {
            Ok(exec) => {
                let detail = exec.detail();
                Outcome::new(
                    exec.ok(),
                    if detail.is_empty() {
                        "the helper said nothing".to_string()
                    } else {
                        detail
                    },
                )
            }
            Err(exc) => Outcome::new(false, exc.to_string()),
        }
    }

    /// Ask macOS, out loud, for the Accessibility grant. Only a check should call this.
    pub fn prompt_accessibility(&self) -> Outcome {
        let Some(helper) = self.reaction_helper() else {
            return Outcome::new(false, "helper not built (run scripts/build-react.sh)");
        };
        match self
            .runner
            .run(&[helper, "--prompt".to_string()], 20.0, None)
        {
            Ok(exec) => {
                let detail = format!("{} {}", exec.stdout, exec.stderr)
                    .trim()
                    .to_string();
                Outcome::new(
                    exec.ok(),
                    if detail.is_empty() {
                        "no answer".to_string()
                    } else {
                        detail
                    },
                )
            }
            Err(exc) => Outcome::new(false, exc.to_string()),
        }
    }

    /// Start Messages if it is not already up. Tapbacks need a window, and a machine that woke
    /// from sleep has no reason to have one.
    pub fn start_messages(&self) -> Outcome {
        if messages_running() {
            return Outcome::new(true, "already running");
        }
        let argv = vec![
            "/usr/bin/open".to_string(),
            "-a".to_string(),
            "Messages".to_string(),
        ];
        match self.runner.run(&argv, 30.0, None) {
            Ok(exec) if !exec.ok() => Outcome::new(false, explain(&exec.stderr)),
            Ok(_) => {
                for _ in 0..20 {
                    if messages_running() {
                        return Outcome::new(true, "started");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(500));
                }
                Outcome::new(false, "Messages did not start")
            }
            Err(exc) => Outcome::new(false, exc.to_string()),
        }
    }
}

fn write_dump(log_dir: &str, target: &Path, lines: &[&str], max_lines: usize) -> Result<()> {
    fs::create_dir_all(log_dir)?;
    let body = lines
        .iter()
        .take(max_lines)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(target, format!("{body}\n"))?;
    Ok(())
}

/// Is Messages up? A read-only `pgrep`, so unlike everything else in this module it is allowed to
/// run under the test guard: it cannot send, react, or spend anything.
pub fn messages_running() -> bool {
    exec::probe(&[
        "pgrep".to_string(),
        "-x".to_string(),
        "Messages".to_string(),
    ])
}

fn write_temp(body: &str) -> Result<String> {
    let path = paths::home().join(format!(
        ".imessage-bridge-body-{}-{}.txt",
        std::process::id(),
        crate::paths::now()
    ));
    let path = if path.parent().map(|p| p.is_dir()).unwrap_or(false) {
        path
    } else {
        std::env::temp_dir().join(format!(
            "imessage-bridge-body-{}-{}.txt",
            std::process::id(),
            crate::paths::now()
        ))
    };
    fs::write(&path, body)?;
    Ok(path.to_string_lossy().into_owned())
}

impl From<Outcome> for bool {
    fn from(outcome: Outcome) -> bool {
        outcome.ok
    }
}

/// Everything the daemon and the probe need from a transport, as a trait.
///
/// `Messenger` is the Messages.app implementation; a test records instead of sending, and an
/// embedded caller could drive a different transport without touching the loop.
pub trait Delivery {
    fn send_text(&self, chat_guid: &str, text: &str, handle: &str, timeout: f64) -> Outcome;
    /// Send a file into the thread. Anything that cannot — no transport, no permission — is an
    /// `Outcome` with a reason, never an error the loop has to guess at.
    fn send_file(&self, chat_guid: &str, path: &str, handle: &str, timeout: f64) -> Outcome {
        let _ = (chat_guid, path, handle, timeout);
        Outcome::new(false, "this transport cannot send files")
    }
    fn thread_exists(&self, chat_id: &str, timeout: f64) -> Outcome;
    fn raise_thread(&self, handle: &str) -> Outcome;
    fn open_thread(&self, chat_id: &str, handle: &str, timeout: f64) -> Outcome;
    fn react(
        &self,
        chat_guid: &str,
        tapback: &str,
        needle: &str,
        open_first: bool,
        handle: &str,
        timeout: f64,
    ) -> Outcome;
    fn typing_hint(&self, pulses: i64, timeout: f64) -> Outcome;
    fn probe_reactions(&self, timeout: f64) -> Outcome;
    /// Is the tapback helper there at all? Distinct from "it could not see Messages", because the
    /// fix is different: build it, versus grant it.
    fn helper_built(&self) -> bool;
    fn prompt_accessibility(&self) -> Outcome;
    fn describe_reactions(
        &self,
        log_dir: &str,
        tapback: &str,
        menu: Option<&[String]>,
        timeout: f64,
        max_lines: usize,
    ) -> Outcome;
    /// The Automation grant, asked of the transport rather than of `osascript` directly, so a
    /// probe can be answered by something other than Messages.
    fn ask_automation(&self, timeout: f64) -> (bool, String);
    /// Is the app up? Tapbacks need a window, and a machine that woke from sleep has no reason to
    /// have one.
    fn messages_running(&self) -> bool {
        messages_running()
    }
    fn start_messages(&self) -> Outcome;
}

impl Delivery for Messenger {
    fn send_text(&self, chat_guid: &str, text: &str, handle: &str, timeout: f64) -> Outcome {
        Messenger::send_text(self, chat_guid, text, handle, timeout)
    }

    fn send_file(&self, chat_guid: &str, path: &str, handle: &str, timeout: f64) -> Outcome {
        Messenger::send_file(self, chat_guid, path, handle, timeout)
    }
    fn thread_exists(&self, chat_id: &str, timeout: f64) -> Outcome {
        Messenger::thread_exists(self, chat_id, timeout)
    }
    fn raise_thread(&self, handle: &str) -> Outcome {
        Messenger::raise_thread(self, handle)
    }
    fn open_thread(&self, chat_id: &str, handle: &str, timeout: f64) -> Outcome {
        Messenger::open_thread(self, chat_id, handle, timeout)
    }
    fn react(
        &self,
        chat_guid: &str,
        tapback: &str,
        needle: &str,
        open_first: bool,
        handle: &str,
        timeout: f64,
    ) -> Outcome {
        Messenger::react(
            self, chat_guid, tapback, needle, open_first, handle, timeout,
        )
    }
    fn typing_hint(&self, pulses: i64, timeout: f64) -> Outcome {
        Messenger::typing_hint(self, pulses, timeout)
    }
    fn probe_reactions(&self, timeout: f64) -> Outcome {
        Messenger::probe_reactions(self, timeout)
    }
    fn helper_built(&self) -> bool {
        self.reaction_helper().is_some()
    }
    fn prompt_accessibility(&self) -> Outcome {
        Messenger::prompt_accessibility(self)
    }
    fn describe_reactions(
        &self,
        log_dir: &str,
        tapback: &str,
        menu: Option<&[String]>,
        timeout: f64,
        max_lines: usize,
    ) -> Outcome {
        Messenger::describe_reactions(self, log_dir, tapback, menu, timeout, max_lines)
    }
    fn messages_running(&self) -> bool {
        messages_running()
    }

    fn start_messages(&self) -> Outcome {
        Messenger::start_messages(self)
    }

    fn ask_automation(&self, timeout: f64) -> (bool, String) {
        let argv = vec![
            self.osascript.clone(),
            "-e".to_string(),
            "tell application \"Messages\" to get the name of every chat".to_string(),
        ];
        match self.runner.run(&argv, timeout, None) {
            Ok(exec) if exec.timed_out => (
                false,
                format!(
                    "no answer in {timeout:.0}s: the dialog was shown and not answered, or \
                     Messages is stuck"
                ),
            ),
            Ok(exec) if exec.ok() => {
                let detail = format!("{} {}", exec.stdout, exec.stderr)
                    .trim()
                    .to_string();
                let chats = detail
                    .split(',')
                    .filter(|part| !part.trim().is_empty())
                    .count();
                (true, format!("Messages answered with {chats} chat names"))
            }
            Ok(exec) => (false, explain(&exec.stderr)),
            Err(exc) => (false, exc.to_string()),
        }
    }
}

//! Self-tests that run inside the daemon's process.
//!
//! macOS grants permissions to whoever asks, and the launchd job is a different requester from a
//! terminal: a terminal already has its own grants, so `doctor` run by hand can say "automation
//! ok" while the daemon cannot send a thing. `bridge probe` queues a check for the daemon to
//! perform on its next poll and record, which is the only answer worth trusting.
//!
//! Nothing here sends a message unless the probe was asked for with text, so probing cannot
//! surprise anybody's inbox.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::Harness;
use crate::config::Config;
use crate::logging::log;
use crate::paths::now;
use crate::send::Delivery;

/// Seconds. A probe must never delay a real reply by more than a few of these.
pub const OPEN_TIMEOUT: f64 = 8.0;
pub const REACT_TIMEOUT: f64 = 12.0;
pub const SEND_TIMEOUT: f64 = 20.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeSpec {
    /// `read`, `send`, `react`, `tree`, `typing`, `full`.
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub chat: String,
    #[serde(default)]
    pub handle: String,
    #[serde(default)]
    pub text: String,
    /// Menu route to walk, `|`-separated, for `kind=tree`.
    #[serde(default)]
    pub menu: String,
    #[serde(default)]
    pub queued: f64,
}

fn default_kind() -> String {
    "read".to_string()
}

impl ProbeSpec {
    pub fn new(kind: &str) -> ProbeSpec {
        ProbeSpec {
            kind: kind.to_string(),
            chat: String::new(),
            handle: String::new(),
            text: String::new(),
            menu: String::new(),
            queued: now(),
        }
    }
}

/// One step's verdict, as it is recorded in state.json and printed by `status`.
#[derive(Debug, Clone, Serialize)]
pub struct Step {
    pub step: String,
    pub ok: bool,
    pub detail: String,
}

pub fn path(state_dir: &str) -> String {
    Path::new(state_dir)
        .join("PROBE")
        .to_string_lossy()
        .into_owned()
}

/// Write the request. The daemon picks it up on its next poll.
pub fn queue(state_dir: &str, spec: &ProbeSpec) -> crate::error::Result<String> {
    fs::create_dir_all(state_dir)?;
    let target = path(state_dir);
    fs::write(&target, serde_json::to_string(spec)?)?;
    Ok(target)
}

/// Read and clear a queued probe. `None` when nothing is waiting.
pub fn take(state_dir: &str) -> Option<ProbeSpec> {
    let target = path(state_dir);
    if !Path::new(&target).exists() {
        return None;
    }
    let text = match fs::read_to_string(&target) {
        Ok(text) => text,
        Err(_) => {
            let _ = fs::remove_file(&target);
            return None;
        }
    };
    let parsed: Result<ProbeSpec, Value> =
        serde_json::from_str(&text).map_err(|e| Value::String(e.to_string()));
    let _ = fs::remove_file(&target);
    parsed.ok()
}

/// Perform the probe. Every step is logged as it happens, so an interrupted run still explains
/// itself in the log.
pub fn run(
    config: &Config,
    spec: &ProbeSpec,
    delivery: &dyn Delivery,
    harness: &dyn Harness,
    on_send: &mut dyn FnMut(&str),
) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    let chat = spec.chat.clone();
    let handle = spec.handle.clone();
    let text = spec.text.clone();
    let kind = if spec.kind.is_empty() {
        "read"
    } else {
        spec.kind.as_str()
    };

    macro_rules! record {
        ($name:expr, $ok:expr, $detail:expr) => {{
            let step = Step {
                step: $name.to_string(),
                ok: $ok,
                detail: $detail,
            };
            log(
                &config.log_dir,
                if step.ok { "info" } else { "warn" },
                "probe",
                vec![
                    ("step", serde_json::json!(step.step)),
                    ("ok", serde_json::json!(step.ok)),
                    (
                        "detail",
                        serde_json::json!(crate::logging::clip(&step.detail, 200)),
                    ),
                ],
            );
            steps.push(step);
        }};
    }

    record!(
        "read",
        true,
        "the daemon is polling, so chat.db answered".to_string()
    );

    if kind == "tree" {
        // Nothing can be learned from an outline of the wrong window, so focus first.
        if !chat.is_empty() {
            delivery.open_thread(&chat, &handle, OPEN_TIMEOUT);
        }
        let menu: Vec<String> = spec
            .menu
            .split('|')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect();
        let dumped = delivery.describe_reactions(
            &config.log_dir,
            "like",
            if menu.is_empty() { None } else { Some(&menu) },
            25.0,
            1200,
        );
        let detail = if dumped.detail.is_empty() {
            "no outline".to_string()
        } else {
            dumped.detail
        };
        record!("accessibility", dumped.ok, detail);
        return steps;
    }

    if kind == "typing" {
        // The indicator belongs to whichever thread is frontmost, so raise it first.
        if !chat.is_empty() {
            let focused = delivery.open_thread(&chat, &handle, OPEN_TIMEOUT);
            if !focused.ok {
                record!(
                    "typing",
                    false,
                    format!("could not raise the thread: {}", focused.detail)
                );
                return steps;
            }
        }
        let hinted = delivery.typing_hint(5, 20.0);
        let detail = if hinted.detail.is_empty() {
            "pulsed the composer".to_string()
        } else {
            hinted.detail
        };
        record!("typing", hinted.ok, detail);
        return steps;
    }

    if kind == "read" {
        return steps;
    }

    if chat.is_empty() {
        // chat.db is unreadable, so there is no guid to work from. The other two grants are still
        // answerable without one: an AppleEvent needs no thread, and a send can address the
        // participant by handle. Without this the probe goes silent exactly when you most need to
        // know which of the three grants is missing.
        let (ok, detail) = delivery.ask_automation(15.0);
        record!("automation", ok, detail);
        let helper = delivery.probe_reactions(20.0);
        record!(
            "accessibility",
            helper.ok,
            if helper.detail.is_empty() {
                "helper cannot see Messages".to_string()
            } else {
                helper.detail
            }
        );
        if matches!(kind, "send" | "full") && !text.is_empty() {
            let sent = delivery.send_text("", &text, &handle, SEND_TIMEOUT);
            record!(
                "send",
                sent.ok,
                if sent.detail.is_empty() {
                    "sent by handle".to_string()
                } else {
                    sent.detail
                }
            );
            if sent.ok && !handle.is_empty() {
                on_send(&text);
            }
        } else if matches!(kind, "send" | "full") {
            record!(
                "send",
                false,
                "skipped: probe only sends with --text".to_string()
            );
        }
        return steps;
    }

    // Short timeouts on purpose: this runs inside the poll loop, and a stalled AppleEvent (a
    // permission dialog nobody has answered) would otherwise hold up real messages for a minute.
    let focused = delivery.thread_exists(&chat, OPEN_TIMEOUT);
    if !focused.ok {
        record!(
            "open thread",
            false,
            if focused.detail.is_empty() {
                "Messages did not confirm the thread".to_string()
            } else {
                focused.detail
            }
        );
        record!(
            "tapback",
            false,
            "skipped: Messages is not answering AppleEvents".to_string()
        );
        record!(
            "send",
            false,
            "skipped: Messages is not answering AppleEvents".to_string()
        );
        return steps;
    }
    let raised = if handle.is_empty() {
        crate::send::Outcome::new(false, "no handle")
    } else {
        delivery.raise_thread(&handle)
    };
    let second = if raised.ok {
        raised.detail.clone()
    } else {
        "could not raise".to_string()
    };
    record!("open thread", true, format!("{}; {second}", focused.detail));

    if matches!(kind, "react" | "full") {
        let picked = delivery.react(&chat, "like", "", false, &handle, REACT_TIMEOUT);
        if !picked.ok && picked.detail.contains("Accessibility") {
            // A launchd job cannot ask for this grant by itself, so ask now that we know it is
            // the thing missing. The dialog names the app; the toggle is one click.
            let prompted = delivery.prompt_accessibility();
            record!(
                "tapback",
                prompted.ok,
                format!("{} | {}", picked.detail, prompted.detail)
            );
        } else {
            record!(
                "tapback",
                picked.ok,
                if picked.detail.is_empty() {
                    "reacted with like".to_string()
                } else {
                    picked.detail
                }
            );
        }
    }

    if matches!(kind, "send" | "full") {
        if text.is_empty() {
            record!(
                "send",
                false,
                "skipped: probe only sends with --text, so it cannot surprise anyone".to_string()
            );
        } else {
            let sent = delivery.send_text(&chat, &text, &handle, SEND_TIMEOUT);
            record!(
                "send",
                sent.ok,
                if sent.detail.is_empty() {
                    "sent".to_string()
                } else {
                    sent.detail
                }
            );
            if sent.ok {
                // The daemon must recognise this as its own, or it reads the echo as you taking
                // over the thread and pauses it.
                on_send(&text);
            }
        }
    }
    let _ = harness; // `full` probes the harness separately, through `bridge ask`.
    steps
}

pub fn summarize(steps: &[Step]) -> String {
    steps
        .iter()
        .map(|step| format!("{}={}", step.step, if step.ok { "ok" } else { "no" }))
        .collect::<Vec<_>>()
        .join(", ")
}

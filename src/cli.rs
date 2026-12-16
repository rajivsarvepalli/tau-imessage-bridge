//! Command line for the iMessage bridge.
//!
//! ```text
//! bridge run              watch and answer (what the LaunchAgent runs)
//! bridge once             one poll, then exit
//! bridge dry-run          everything except sending, on whatever is unread
//! bridge doctor [-x]      permissions and config; -x also probes Messages
//! bridge chats            recent 1:1 threads, to fill in the allowlist
//! bridge status | logs    what it has been doing
//! bridge ask "<text>"     run one turn through the harness without iMessage
//! bridge send / react     manual outbound, for testing the plumbing
//! bridge pause | resume   stop or allow answering, without stopping the daemon
//! bridge probe            queue a permission check for the daemon to run
//! bridge rewind           make the daemon re-read what it passed by
//! bridge grant            raise the dialogs a background job cannot show
//! bridge where            paths this install uses, for scripts and bug reports
//! bridge workspace        per-thread working directories: sizes, and clearing out old ones
//! ```

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{Local, TimeZone};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};

use crate::agent::{self, Harness, Subprocess, Turn};
use crate::config::{self, Config, TAPBACKS};
use crate::daemon::{Bridge, Options};
use crate::db::{self, ChatStore, Msg};
use crate::logging::clip;
use crate::{doctor, grant, logging, probe, schedule, send, state, workspace};

/// Process exit codes. Each one is a different thing to fix, which is why they are not all 1.
pub const EXIT_CONFIG: i32 = 2;
pub const EXIT_ALREADY_RUNNING: i32 = 3;
pub const EXIT_DATABASE: i32 = 4;

#[derive(Parser, Debug)]
#[command(
    name = "bridge",
    about = "Answer iMessage texts with a local agent CLI (Tau by default).",
    version = crate::version()
)]
pub struct Cli {
    /// Path to config.json. Also $IBRIDGE_CONFIG.
    #[arg(short = 'c', long = "config", global = true)]
    pub config: Option<String>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Args, Default, Clone)]
pub struct TurnFlags {
    /// Acknowledge and log, but do not call the harness.
    #[arg(long = "no-agent")]
    pub no_agent: bool,
    /// Send this text instead of asking the harness.
    #[arg(long = "reply", default_value = "")]
    pub reply: String,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Poll for messages and answer them.
    Run(TurnFlags),
    /// Poll once, then exit.
    Once(TurnFlags),
    /// Like `once`, but nothing leaves this Mac.
    DryRun {
        #[command(flatten)]
        flags: TurnFlags,
        /// Rehearse the last N messages instead of what is unread.
        #[arg(long = "replay", default_value_t = 0)]
        replay: i64,
    },
    /// Check config and permissions.
    Doctor {
        /// Also probe Messages with an AppleEvent.
        #[arg(short = 'x', long = "deep")]
        deep: bool,
        /// Print what to click in System Settings.
        #[arg(long = "permissions")]
        permissions: bool,
    },
    /// Recent one-to-one threads.
    Chats {
        #[arg(short = 'n', long = "limit", default_value_t = 15)]
        limit: usize,
        #[arg(long = "days", default_value_t = 30)]
        days: i64,
        /// List group threads instead of 1:1 ones, with the guid to put in `groups[].chat_guids`.
        #[arg(long = "groups")]
        groups: bool,
    },
    /// Watermark, stats and thread state.
    Status {
        #[arg(long = "json")]
        json: bool,
    },
    /// Last lines of the bridge log.
    Logs {
        #[arg(short = 'n', long = "lines", default_value_t = 25)]
        lines: usize,
        /// Only lines containing this.
        #[arg(long = "grep", default_value = "")]
        grep: String,
    },
    /// One turn through the harness, no iMessage involved.
    Ask {
        text: String,
        /// Handle or name of the contact to answer as.
        #[arg(long = "contact", default_value = "")]
        contact: String,
        /// Start a new session instead of continuing.
        #[arg(long = "fresh")]
        fresh: bool,
        /// Print the prompt that was built.
        #[arg(long = "show-prompt")]
        show_prompt: bool,
    },
    /// Send a text (plumbing test).
    Send {
        /// Chat guid, or a handle.
        target: String,
        /// The message.
        text: Vec<String>,
        /// Chat guid to use when target is a handle.
        #[arg(long = "chat", default_value = "")]
        chat: String,
        /// Attach a file, repeatable. Sent after the text.
        #[arg(long = "file")]
        file: Vec<String>,
    },
    /// Put a tapback on a message.
    React {
        /// Chat guid.
        target: String,
        #[arg(value_parser = clap::builder::PossibleValuesParser::new(TAPBACKS))]
        tapback: Option<String>,
        /// React to the newest bubble containing this.
        #[arg(long = "match", default_value = "")]
        match_text: String,
        /// Show the helper's view of the open thread.
        #[arg(long = "list")]
        list: bool,
    },
    /// Stop answering, keep the daemon up.
    Pause(ThreadFlags2),
    /// Allow answering again.
    Resume(ThreadFlags2),
    /// Queue a permission check for the daemon to run.
    /// Queue a permission check for the daemon to run.
    Probe(ProbeOptions),
    /// Make the daemon re-read what it passed by.
    Rewind {
        /// Re-read the last N rows of chat.db.
        #[arg(long = "rows")]
        rows: Option<i64>,
        /// Re-read from this message rowid onward.
        #[arg(long = "to")]
        to: Option<i64>,
        /// Required when rewinding more than 20 rows.
        #[arg(long = "yes")]
        yes: bool,
    },
    /// Raise the permission dialogs this job cannot show on its own.
    Grant {
        /// Just open that Settings pane.
        #[arg(long = "pane", value_parser = ["", "read", "automation", "accessibility"], default_value = "")]
        pane: String,
    },
    /// Send a text at a time, or ask the harness then. Needs a thread on the allowlist.
    Schedule(ScheduleOptions),
    /// What is scheduled, soonest first.
    Schedules {
        #[arg(long = "json")]
        json: bool,
    },
    /// Cancel a scheduled send by its id, or all of them.
    Unschedule {
        /// The id from `bridge schedules`, or `all`.
        id: String,
    },
    /// Capability requests a turn has raised, waiting on the operator or settled.
    Approvals {
        /// Include the ones already answered, denied or lapsed.
        #[arg(long = "all")]
        all: bool,
        #[arg(long = "json")]
        json: bool,
    },
    /// Grant a capability request: the thread gets one turn with the tools it asked for.
    Approve {
        /// The id from `bridge approvals`, or an unambiguous prefix.
        id: String,
    },
    /// Refuse a capability request, or every open one with `all`.
    Deny {
        /// The id from `bridge approvals`, or `all`.
        id: String,
    },
    /// Paths the bridge uses, for scripts and bug reports.
    Where,
    /// The per-thread working directories: what is in them and how big they are.
    Workspace {
        /// Report (and with --yes, delete) threads idle for more than this many days.
        #[arg(long = "prune")]
        prune: Option<f64>,
        /// Actually remove them. Without this, --prune only lists what would go.
        #[arg(long = "yes")]
        yes: bool,
        #[arg(long = "json")]
        json: bool,
    },
    /// Print the app bundle's code identity, the way install.sh wants it.
    Identity {
        /// Path to the .app. Defaults to the one in config.json.
        app: Option<String>,
    },
}

/// Everything `bridge schedule` is given: a time, words, and who they are for.
#[derive(Debug, Args, Default, Clone)]
pub struct ScheduleOptions {
    /// When: "7am", "20m", "tomorrow 9", "18:30", "friday", "2027-01-04 07:30".
    pub when: String,
    /// The message, or the question to ask when --ask is set.
    pub text: Vec<String>,
    /// Handle or name of the contact to send to. Defaults to the operator's own thread.
    #[arg(long = "contact", default_value = "")]
    pub contact: String,
    /// Chat guid, when the handle is not enough.
    #[arg(long = "chat", default_value = "")]
    pub chat: String,
    /// Ask the harness this at the time and send what it answers, instead of sending these words.
    #[arg(long = "ask")]
    pub ask: bool,
    /// Repeat: hourly, daily or weekly.
    #[arg(long = "every", default_value = "")]
    pub every: String,
    #[arg(long = "json")]
    pub json: bool,
}

/// Everything `bridge probe` can be asked to exercise.
#[derive(Debug, Args, Default, Clone)]
pub struct ProbeOptions {
    /// Thread to exercise (default: the operator's).
    #[arg(long = "chat", default_value = "")]
    pub chat: String,
    /// Also try a tapback.
    #[arg(long = "react")]
    pub react: bool,
    /// Press the newest bubble and dump what Accessibility sees to logs/ax-dump.txt.
    #[arg(long = "tree")]
    pub tree: bool,
    /// With the dump: open these menu items in order, printing each step.
    #[arg(long = "drill", default_value = "")]
    pub drill: String,
    /// Pulse the composer, which is how Messages' typing indicator gets raised.
    #[arg(long = "typing")]
    pub typing: bool,
    /// Also send this text to that thread.
    #[arg(long = "send", default_value = "")]
    pub send_text: String,
    /// Read, open, react and send a test text.
    #[arg(long = "all")]
    pub all: bool,
}

#[derive(Debug, Args, Default, Clone)]
pub struct ThreadFlags2 {
    /// Resume automatically after this many seconds.
    #[arg(long = "seconds", default_value_t = 0.0)]
    seconds: f64,
    /// Just this thread.
    #[arg(long = "chat", default_value = "")]
    chat: String,
}

/// Run the CLI. Returns the process exit code.
pub fn run(cli: Cli) -> i32 {
    let config = match Config::load(cli.config.as_deref()) {
        Ok(config) => config,
        Err(exc) => {
            eprintln!("config: {exc}");
            return EXIT_CONFIG;
        }
    };
    crate::config::apply_env_file(&config.env_file());
    // Set before anything logs, so `logging.level` is honoured by the command that reads the log
    // too — otherwise `bridge logs` at level=error would still print what it wrote yesterday.
    logging::set_level(logging::Level::parse(&config.log_level));
    // Point `IBRIDGE_CONFIG` at the file that was actually loaded, unless the environment already
    // says so. The bridge's own CLI is what a turn uses to schedule something, and a `bridge
    // schedule` run from inside a thread's working directory would otherwise look for config.json
    // next to the transcript and find nothing.
    if let Some((key, value)) =
        config::child_config_env(&config, std::env::var("IBRIDGE_CONFIG").ok())
    {
        // SAFETY: this runs once, in the CLI entry point, before the daemon spawns any thread and
        // while nothing else is reading the environment.
        unsafe { std::env::set_var(key, value) };
    }
    // The bundle's launcher passes no subcommand at all, and what it wants is the daemon.
    let command = cli.command.unwrap_or(Command::Run(TurnFlags::default()));
    let harness: Box<dyn Harness> = Box::new(Subprocess);

    match dispatch(config, command, &*harness) {
        Ok(code) => code,
        Err(Error::AlreadyRunning(text)) => {
            eprintln!("{text}");
            EXIT_ALREADY_RUNNING
        }
        Err(Error::Database(text)) => {
            eprintln!("{text}");
            EXIT_DATABASE
        }
        Err(Error::Other(text)) => {
            eprintln!("{text}");
            1
        }
    }
}

/// The three failures worth distinguishing from "the command said no".
pub enum Error {
    AlreadyRunning(String),
    Database(String),
    Other(String),
}

impl From<crate::error::Error> for Error {
    fn from(exc: crate::error::Error) -> Error {
        match exc {
            crate::error::Error::Database(text) => Error::Database(text),
            other => Error::Other(other.to_string()),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(exc: std::io::Error) -> Error {
        Error::Other(exc.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(exc: serde_json::Error) -> Error {
        Error::Other(exc.to_string())
    }
}

impl From<db::DatabaseUnavailable> for Error {
    fn from(exc: db::DatabaseUnavailable) -> Error {
        Error::Database(exc.to_string())
    }
}

impl From<state::AlreadyRunning> for Error {
    fn from(exc: state::AlreadyRunning) -> Error {
        Error::AlreadyRunning(exc.to_string())
    }
}

fn dispatch(config: Config, command: Command, harness: &dyn Harness) -> Result<i32, Error> {
    match command {
        Command::Run(flags) => cmd_run(config, flags),
        Command::Once(flags) => cmd_once(config, flags),
        Command::DryRun { flags, replay } => cmd_dry_run(config, flags, replay),
        Command::Doctor { deep, permissions } => cmd_doctor(config, deep, permissions),
        Command::Chats {
            limit,
            days,
            groups,
        } => cmd_chats(config, limit, days, groups),
        Command::Status { json } => cmd_status(config, json),
        Command::Logs { lines, grep } => cmd_logs(config, lines, grep),
        Command::Ask {
            text,
            contact,
            fresh,
            show_prompt,
        } => cmd_ask(config, text, contact, fresh, show_prompt, harness),
        Command::Send {
            target,
            text,
            chat,
            file,
        } => cmd_send(config, target, text, chat, file),
        Command::React {
            target,
            tapback,
            match_text,
            list,
        } => cmd_react(config, target, tapback, match_text, list),
        Command::Pause(flags) => cmd_pause(config, flags, false),
        Command::Resume(flags) => cmd_pause(config, flags, true),
        Command::Probe(options) => cmd_probe(config, options),
        Command::Rewind { rows, to, yes } => cmd_rewind(config, rows, to, yes),
        Command::Grant { pane } => cmd_grant(config, pane),
        Command::Schedule(options) => cmd_schedule(config, options),
        Command::Schedules { json } => cmd_schedules(config, json),
        Command::Unschedule { id } => cmd_unschedule(config, id),
        Command::Approvals { all, json } => cmd_approvals(config, all, json),
        Command::Approve { id } => cmd_decide(config, &id, true),
        Command::Deny { id } => cmd_decide(config, &id, false),
        Command::Where => cmd_where(config),
        Command::Workspace { prune, yes, json } => cmd_workspace(config, prune, yes, json),
        Command::Identity { app } => cmd_identity(config, app),
    }
}

// -- polling --------------------------------------------------------------

fn cmd_run(config: Config, flags: TurnFlags) -> Result<i32, Error> {
    logging::tidy(&config);
    let _lock = lock(&config, false)?;
    let mut bridge = bridge(&config, &flags, false);
    if let Err(exc) = bridge.open() {
        // No Full Disk Access yet, or Messages is rotating the file. The loop retries and logs,
        // so stay alive: a crash loop under launchd tells you nothing.
        logging::log(
            &config.log_dir,
            "error",
            "db_unavailable",
            vec![("detail", json!(exc.to_string()))],
        );
    }
    bridge.run_forever();
    Ok(0)
}

fn cmd_once(config: Config, flags: TurnFlags) -> Result<i32, Error> {
    logging::tidy(&config);
    let _lock = lock(&config, false)?;
    let mut bridge = bridge(&config, &flags, false);
    let open_error = bridge.open().err().map(|exc| exc.to_string());
    // The poll needs chat.db; delivering does not. Run the tick even when the store could not be
    // opened, so a queued reply, a due reminder and an answer that came back on a worker still go
    // out — and report the database afterwards rather than instead.
    let sent = bridge
        .tick(&mut Default::default(), true)
        .unwrap_or_else(|exc| {
            if open_error.is_none() {
                eprintln!("poll failed: {exc}");
            }
            0
        });
    logging::log(
        &config.log_dir,
        "info",
        "once",
        vec![
            ("turns", json!(sent)),
            ("watermark", json!(bridge.watermark())),
        ],
    );
    println!("{} turn(s) handled, watermark {}", sent, bridge.watermark());
    match open_error {
        Some(exc) => {
            eprintln!("{exc}");
            Ok(EXIT_DATABASE)
        }
        None => Ok(0),
    }
}

fn cmd_dry_run(config: Config, flags: TurnFlags, replay: i64) -> Result<i32, Error> {
    logging::tidy(&config);
    let mut rehearsal_state = state::State::open(&state_path(&config, true), true);
    if replay > 0 {
        let store = ChatStore::open(&config.db_path)?;
        let start = (store.latest_rowid() - replay).max(0);
        drop(store);
        rehearsal_state.set_global_watermark(start);
        rehearsal_state.save()?;
    } else {
        rehearsal_state.data.seeded = false;
        rehearsal_state.set_global_watermark(0);
        rehearsal_state.save()?;
    }
    let _lock = lock(&config, true)?;
    let mut bridge = bridge(&config, &flags, true);
    bridge.open()?;
    if replay > 0 {
        let latest = bridge.latest_rowid();
        bridge.set_watermark((latest - replay).max(0));
    }
    let sent = bridge.tick(&mut Default::default(), true)?;
    println!("\n{sent} turn(s) rehearsed; nothing left this Mac.");
    println!(
        "log: {}",
        Path::new(&config.log_dir).join("bridge.jsonl").display()
    );
    Ok(0)
}

// -- inspection -----------------------------------------------------------

fn cmd_doctor(config: Config, deep: bool, permissions: bool) -> Result<i32, Error> {
    if permissions {
        for (title, where_, why) in doctor::permission_recipe(&config.identifier) {
            println!("{title}\n  System Settings > {where_}\n  {why}\n");
        }
        return Ok(0);
    }
    let messenger = send::Messenger::from_config(&config);
    let checks = doctor::run(&config, &messenger, &Subprocess, deep);
    println!("{}", doctor::render(&checks));
    Ok(if doctor::all_passed(&checks) { 0 } else { 1 })
}

fn cmd_chats(config: Config, limit: usize, days: i64, groups_only: bool) -> Result<i32, Error> {
    let store = ChatStore::open(&config.db_path)?;
    let rows = store.chats(limit, days, groups_only);
    drop(store);
    if rows.is_empty() {
        println!(
            "(no recent {} threads)",
            if groups_only { "group" } else { "1:1" }
        );
        return Ok(0);
    }
    println!(
        "{:<22} {:<18} {:<17} chat guid",
        "identifier", "name", "last"
    );
    let known = config.group_chats();
    for row in rows {
        let marked = if groups_only {
            // Mark the threads the config already allows, so `bridge chats --groups` doubles as the
            // "did I add the right guid" check.
            let allowed = known
                .iter()
                .any(|guid| crate::config::same_chat_guid(guid, &row.guid));
            if allowed {
                " ✔".to_string()
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        println!(
            "{:<22} {:<18} {:<17} {}{}",
            clip(&row.identifier, 22),
            clip(
                &if row.name.is_empty() {
                    "-".to_string()
                } else {
                    row.name.clone()
                },
                18
            ),
            row.last,
            row.guid,
            marked
        );
    }
    if groups_only {
        println!(
            "\nAdd a guid to config.json `groups[].chat_guids` (with a `name`) to let the bridge speak \
             in that thread. It answers only when addressed there, by name, @-mention or reply."
        );
    } else {
        println!("\nPut an identifier in config.json contacts[].handles to allowlist that thread.");
    }
    Ok(0)
}

fn cmd_status(config: Config, as_json: bool) -> Result<i32, Error> {
    let state = state::State::open(&state_path(&config, false), false);
    let pid = running(&config);
    let paused = state::pause_active(
        &Path::new(&config.state_dir).join("PAUSE").to_string_lossy(),
        None,
    );
    let contacts: Vec<Value> = config
        .contacts
        .iter()
        .map(|contact| {
            json!({
                "name": contact.name,
                "handles": contact.handles,
                "tier": contact.tier,
                "enabled": contact.enabled,
            })
        })
        .collect();
    let replies_last_hour: serde_json::Map<String, Value> = state
        .data
        .reply_times
        .keys()
        .map(|guid| (guid.clone(), json!(state.replies_last_hour(guid))))
        .collect();
    let payload = json!({
        "config": config.path,
        "daemon_pid": pid,
        "paused": paused,
        "db_access": state.data.db_access,
        "watermark": state.global_watermark(),
        "contacts": contacts,
        "stats": state.stats(),
        "pending_retries": state.pending_retries(),
        "threads": state.data.threads,
        "replies_last_hour": replies_last_hour,
        "running": state.data.running,
        "schedules": state
            .data
            .schedules
            .iter()
            .map(|row| {
                json!({
                    "id": row.id, "at": row.at, "when": schedule::clock(row.at),
                    "contact": row.contact, "ask": row.is_ask(), "repeats": row.repeats,
                    "fired": row.fired,
                    // A short preview, because `status --json` is what a check-the-bridge-before-bed
                    // script reads, and "what did I ask it to send" is the question.
                    "text": clip(if row.is_ask() { &row.prompt } else { &row.text }, 60),
                })
            })
            .collect::<Vec<_>>(),
        "approvals_enabled": config.approvals_enabled,
        "approvals": state
            .data
            .approvals
            .iter()
            .filter(|row| {
                row.status == crate::approval::Status::Open
                    || row.status == crate::approval::Status::Approved
            })
            .map(|row| {
                json!({
                    "id": row.id, "contact": row.contact, "chat": row.chat,
                    "group": row.group, "tools": row.tools, "why": row.why,
                    "status": row.status.label(), "asked": row.asked,
                    "expires": row.expires,
                })
            })
            .collect::<Vec<_>>(),
    });
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&sort_value(&payload)).unwrap_or_default()
        );
        return Ok(0);
    }
    println!(
        "daemon:       {}",
        match pid {
            Some(pid) => format!("pid {pid}"),
            None => "not running".to_string(),
        }
    );
    match &state.data.db_access {
        Some(access) => {
            let when = format_time(access.get("at").and_then(Value::as_f64).unwrap_or(0.0));
            let ok = access.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let verdict = if ok {
                "chat.db readable"
            } else {
                "chat.db BLOCKED"
            };
            let extra = if ok {
                String::new()
            } else {
                format!(
                    " — {}",
                    clip(
                        access
                            .get("detail")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                        80
                    )
                )
            };
            println!("daemon sees:    {verdict} ({when}){extra}");
        }
        None => println!("daemon sees:    unknown, it has not polled yet"),
    }
    if let Some(steps) = state
        .data
        .last_probe
        .as_ref()
        .and_then(|probe| probe.get("steps"))
        .and_then(Value::as_array)
    {
        if !steps.is_empty() {
            let at = state
                .data
                .last_probe
                .as_ref()
                .and_then(|p| p.get("at"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let kind = state
                .data
                .last_probe
                .as_ref()
                .and_then(|p| p.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            let passed = steps
                .iter()
                .filter(|s| s.get("ok").and_then(Value::as_bool).unwrap_or(false))
                .count();
            println!(
                "last probe:     {kind} at {}, {}/{} passed",
                format_time(at),
                passed,
                steps.len()
            );
            for step in steps
                .iter()
                .filter(|s| !s.get("ok").and_then(Value::as_bool).unwrap_or(false))
            {
                println!(
                    "                {:<14} {}",
                    format!(
                        "{}:",
                        step.get("step").and_then(Value::as_str).unwrap_or("?")
                    ),
                    step.get("detail").and_then(Value::as_str).unwrap_or("")
                );
            }
        }
    }
    println!("paused:       {}", if paused { "yes" } else { "no" });
    if !state.data.schedules.is_empty() {
        let mut soonest = state.data.schedules.clone();
        soonest.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
        let first = &soonest[0];
        println!(
            "scheduled:    {} pending, next {} to {} (`bridge schedules`)",
            soonest.len(),
            schedule::clock(first.at),
            clip(&first.contact, 24)
        );
    }
    // Turns run beside the loop, so "is it working or is it stuck" is a question the daemon can now
    // answer from another process. Each row says how far in it is and how to call it off.
    let running: Vec<&Value> = state
        .data
        .running
        .as_ref()
        .and_then(Value::as_array)
        .map(|rows| rows.iter().collect())
        .unwrap_or_default();
    if running.is_empty() {
        println!("turns:        none running");
    } else {
        println!("turns:        {} running", running.len());
        for row in &running {
            let minutes = row["minutes_in"].as_f64().unwrap_or(0.0);
            let updates = row["updates_sent"].as_i64().unwrap_or(0);
            println!(
                "                {:<16} {:.0}m in, {} progress update(s) — text {} in that thread to stop it",
                clip(
                    row["contact"]
                        .as_str()
                        .unwrap_or_else(|| row["chat"].as_str().unwrap_or("?")),
                    16
                ),
                minutes,
                updates,
                config
                    .stop_words
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "stop".to_string())
                    .to_uppercase(),
            );
        }
    }
    // What the bridge is waiting on, in the place somebody looks when it seems to have stalled: an
    // unanswered approval is the one reason a thread can go quiet with nothing running.
    let waiting: Vec<crate::approval::Approval> = state.open_approvals();
    let approved = state.approved_approvals();
    if !waiting.is_empty() || !approved.is_empty() {
        println!(
            "approvals:    {} waiting, {} approved{}",
            waiting.len(),
            approved.len(),
            if config.approvals_enabled {
                String::new()
            } else {
                " (approvals are off)".to_string()
            }
        );
        for row in waiting.iter().take(5) {
            println!(
                "                {:<8} {:<14} {} — {}",
                row.id,
                clip(&row.tools.join(","), 14),
                clip(&row.contact, 18),
                clip(&row.why, 60)
            );
        }
        println!(
            "                `bridge approvals` lists them; `bridge approve <id>` grants one turn."
        );
    }
    println!("watermark:    {}", state.global_watermark());
    println!(
        "stats:        {}",
        serde_json::to_string(&state.stats()).unwrap_or_default()
    );
    let pending = state.pending_retries();
    if pending > 0 {
        println!(
            "waiting to send: {} reply/ies (delivery failed; retried automatically for 12h, up to 40 attempts)",
            pending
        );
    }
    for contact in &config.contacts {
        let flag = if contact.enabled { "" } else { "  (disabled)" };
        println!(
            "contact:      {:<20} {:<16} {}{}",
            clip(&contact.name, 20),
            clip(&contact.handles.join(","), 16),
            contact.tier,
            flag
        );
    }
    let threads: BTreeMap<String, Value> = state
        .data
        .threads
        .iter()
        .map(|(guid, entry)| (guid.clone(), entry.clone()))
        .collect();
    for (guid, entry) in threads {
        let pause = entry
            .get("paused_until")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let note = if pause > crate::paths::now() {
            format!("paused {:.0}m left", (pause - crate::paths::now()) / 60.0)
        } else {
            String::new()
        };
        println!(
            "thread:       {:<38} turns={:<3} {}",
            clip(&guid, 38),
            entry.get("turns").and_then(Value::as_i64).unwrap_or(0),
            note
        );
    }
    Ok(0)
}

fn cmd_logs(config: Config, lines: usize, grep: String) -> Result<i32, Error> {
    // Rolled copies are read too, newest first and only as far back as `--lines` needs: asking for
    // 25 lines must not read a week of history, and asking for 25 that match a grep must not stop at
    // the current file when the answer was logged an hour before a roll.
    let rows = logging::recent(&config.log_dir, lines, &grep);
    if rows.is_empty() {
        let active = Path::new(&config.log_dir).join(logging::ACTIVE_LOG);
        if !active.exists() {
            println!("(no log yet at {})", active.display());
        } else if grep.is_empty() {
            println!("(no log lines in {})", config.log_dir);
        } else {
            println!(
                "(no log lines matching {:?} in {} or its rolled copies)",
                grep, config.log_dir
            );
        }
        return Ok(0);
    }
    for line in rows {
        println!("{line}");
    }
    Ok(0)
}

fn cmd_probe(config: Config, options: ProbeOptions) -> Result<i32, Error> {
    let ProbeOptions {
        chat,
        react: react_flag,
        tree,
        drill,
        typing,
        send_text,
        all,
    } = options;
    // The daemon resolves the thread itself; this command must not need chat.db, because the
    // terminal running it has different permissions from the job being tested.
    let mut handle = String::new();
    let chat_guid = chat.clone();
    if !chat_guid.is_empty() {
        if let Some(contact) = config.contact_for("", &chat_guid) {
            handle = contact.handles.first().cloned().unwrap_or_default();
        }
    } else if let Some(contact) = config.operator_contact() {
        handle = contact.handles.first().cloned().unwrap_or_default();
    }
    if chat_guid.is_empty() && handle.is_empty() {
        eprintln!("no operator contact in config.json and no --chat; nothing to probe");
        return Ok(2);
    }
    let mut kind = "read";
    if tree || !drill.is_empty() {
        kind = "tree";
    }
    if react_flag || !send_text.is_empty() {
        kind = if send_text.is_empty() {
            "react"
        } else {
            "send"
        };
    }
    let mut text = send_text.clone();
    if all {
        kind = "full";
        if text.is_empty() {
            text = "iMessage bridge probe: this was a permission test.".to_string();
        }
    }
    if typing {
        kind = "typing";
    }
    let spec = probe::ProbeSpec {
        kind: kind.to_string(),
        chat: chat_guid.clone(),
        handle: handle.clone(),
        text,
        menu: drill.clone(),
        queued: crate::paths::now(),
    };
    let written = probe::queue(&config.state_dir, &spec)?;
    println!(
        "queued {kind} probe for {} ({})",
        if chat_guid.is_empty() {
            if handle.is_empty() {
                "the operator thread".to_string()
            } else {
                handle.clone()
            }
        } else {
            chat_guid.clone()
        },
        written
    );
    if !drill.is_empty() {
        println!(
            "walking: {}",
            drill
                .split('|')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" > ")
        );
    }
    println!(
        "the daemon runs it on its next poll (~{:.0}s), with its own permissions. Then:",
        config.poll_seconds
    );
    println!("  bin/bridge status        # or: bin/bridge logs --grep probe");
    if kind == "tree" {
        println!(
            "  less '{}'   # the outline itself, written by the daemon",
            Path::new(&config.log_dir).join("ax-dump.txt").display()
        );
    }
    Ok(0)
}

fn cmd_grant(config: Config, pane: String) -> Result<i32, Error> {
    let messenger = send::Messenger::from_config(&config);
    if !pane.is_empty() {
        grant::open_pane(&pane);
        println!("opened System Settings for {pane}");
        return Ok(0);
    }
    if std::env::var("IBRIDGE_BUNDLED").is_err() {
        eprintln!(
            "this shell is not the bundle, so a dialog raised here would be attributed to your \
             terminal instead. Launching the app itself to ask:"
        );
        if !Path::new(&config.app_bundle).is_dir() {
            eprintln!("not installed: run scripts/install.sh first");
            return Ok(2);
        }
        // -n because the running daemon already counts as this bundle; without it, `open` just
        // activates the daemon and drops these arguments.
        let _ = crate::exec::run(
            &[
                "/usr/bin/open".to_string(),
                "-n".to_string(),
                "-a".to_string(),
                config.app_bundle.clone(),
                "--args".to_string(),
                "grant".to_string(),
            ],
            30.0,
            None,
        );
        println!("launched as the app. Answer the dialogs, then: bin/bridge probe --all");
        return Ok(0);
    }
    println!(
        "asking macOS for the grants, from this process. Click Allow on anything that appears."
    );
    let results = grant::run(&config, &messenger);
    let failed: Vec<String> = results
        .iter()
        .filter(|(_name, ok, _detail)| !*ok)
        .map(|(name, _ok, _detail)| name.clone())
        .collect();
    if !failed.is_empty() {
        println!("\nstill missing: {}", failed.join(", "));
        println!("opening the panes so you can switch them on by hand:");
        for name in &failed {
            grant::open_pane(name);
        }
        println!(
            "\nOrder that works: Full Disk Access, then Automation, then Accessibility. Then \
             bin/bridge probe --all; the queued reply goes out on its own."
        );
        return Ok(1);
    }
    println!("\nboth answered. Verify with: bin/bridge probe --all");
    Ok(0)
}

fn cmd_rewind(config: Config, rows: Option<i64>, to: Option<i64>, yes: bool) -> Result<i32, Error> {
    let state = state::State::open(&state_path(&config, false), false);
    let watermark = state.global_watermark();
    let count = rows.unwrap_or_else(|| (watermark - to.unwrap_or(watermark)).max(0));
    if count > 20 && !yes {
        eprintln!(
            "that rewinds {count} rows and would re-answer every inbound one of them. Re-run with --yes."
        );
        return Ok(2);
    }
    std::fs::create_dir_all(&config.state_dir)?;
    let path = Path::new(&config.state_dir).join("REWIND");
    let mut request = serde_json::Map::new();
    request.insert("asked".into(), json!(crate::paths::now()));
    match to {
        Some(value) => request.insert("to".into(), json!(value)),
        None => request.insert("rows".into(), json!(count)),
    };
    std::fs::write(&path, serde_json::to_string(&Value::Object(request))?)?;
    println!(
        "queued rewind for the daemon ({})",
        match to {
            Some(value) => format!("to row {value}"),
            None => format!("last {count} rows"),
        }
    );
    println!(
        "it applies on the next poll, about {:.0}s; threads paused right now hold the answers until they lift.",
        config.poll_seconds
    );
    Ok(0)
}

fn cmd_where(config: Config) -> Result<i32, Error> {
    let helper = send::Messenger::from_config(&config)
        .reaction_helper()
        .unwrap_or_else(|| "(not built)".to_string());
    for (key, value) in [
        ("config", config.path.clone()),
        ("chat.db", config.db_path.clone()),
        ("identifier", config.identifier.clone()),
        ("rules", config.rules_file.clone()),
        ("work root", config.work_root.clone()),
        ("logs", config.log_dir.clone()),
        ("state", config.state_dir.clone()),
        ("state file", state_path(&config, false)),
        ("pid file", pid_path(&config, false)),
        ("reaction helper", helper),
        ("appleScript dir", config.applescript_dir.clone()),
    ] {
        // `scripts/install.sh` parses these lines, so the label column stays fixed-width and
        // every value is one path on the rest of the line.
        let label = format!("{key}:");
        println!("{label:<19} {value}");
    }
    Ok(0)
}

/// Put a send on the calendar.
///
/// The state file is written directly rather than through a request file like `PROBE`: a schedule is
/// data, not an action the daemon's own permissions are needed for, and the loop re-reads
/// `state.json` on every tick.
fn cmd_schedule(config: Config, options: ScheduleOptions) -> Result<i32, Error> {
    let ScheduleOptions {
        when,
        text,
        contact,
        chat,
        ask,
        every,
        json,
    } = options;
    let words = text.join(" ").trim().to_string();
    if words.is_empty() {
        eprintln!("nothing to schedule: give the words to send, or the question to ask with --ask");
        return Ok(EXIT_CONFIG);
    }
    if !config.state_dir_is_writable() {
        eprintln!(
            "state is not writable at {}; the daemon cannot fire what it cannot read back",
            config.state_dir
        );
        return Ok(EXIT_CONFIG);
    }
    let at = match schedule::parse_when(&when, crate::paths::now()) {
        Ok(at) => at,
        Err(exc) => {
            eprintln!("{exc}");
            return Ok(EXIT_CONFIG);
        }
    };
    let repeats = match schedule::normalize_repeats(&every) {
        Ok(unit) => unit,
        Err(exc) => {
            eprintln!("{exc}");
            return Ok(EXIT_CONFIG);
        }
    };
    // The allowlist is checked at creation *and* at delivery: a schedule must never be able to text
    // somebody who was not on it, even if the row is deleted before the time comes. And a name that
    // does not match is an error, never a silent fallback to the operator — a typo in --contact that
    // sends your reminder to the wrong person is worse than a command that refuses.
    let named = !contact.trim().is_empty() || !chat.trim().is_empty();
    let chosen = if !contact.trim().is_empty() {
        let lowered = contact.trim().to_lowercase();
        config.contact_by_handle(&contact).cloned().or_else(|| {
            config
                .contacts
                .iter()
                .find(|entry| !entry.name.is_empty() && entry.name.to_lowercase() == lowered)
                .cloned()
        })
    } else if !chat.trim().is_empty() {
        // A group has no tier and no correspondent of its own: a reminder set into one is the
        // operator's reminder, posted in a room. The thread still has to be in `groups`, which is
        // checked again when it fires.
        if config.group_for(chat.trim()).is_some() {
            config.operator_contact().cloned()
        } else {
            config
                .contacts
                .iter()
                .find(|entry| entry.matches_chat(chat.trim()))
                .cloned()
        }
    } else {
        // Nothing named: the operator's own thread, which is what "remind me" means.
        config.operator_contact().cloned()
    };
    let Some(contact) = chosen else {
        if named {
            let hint = if chat.contains(";+;") {
                // A group guid that is not in `groups`: the ordinary "not on the allowlist" text
                // would send somebody looking at `contacts` for a thread that lives in `groups`.
                "`bridge chats --groups` lists them, and `groups` in config.json allows one"
                    .to_string()
            } else {
                "`bridge chats` lists the threads Messages knows, and `bridge contacts` shows the \
                 allowlist"
                    .to_string()
            };
            eprintln!(
                "{} is not on the allowlist, so nothing will be sent to it. {hint}.",
                if contact.trim().is_empty() {
                    format!("chat {chat:?}")
                } else {
                    format!("{contact:?}")
                }
            );
        } else {
            eprintln!(
                "no operator contact in the allowlist to remind: pass --contact NAME or --chat GUID."
            );
        }
        return Ok(EXIT_CONFIG);
    };
    if !contact.enabled {
        eprintln!("{} is disabled in the allowlist", contact.name);
        return Ok(EXIT_CONFIG);
    }
    let guid = if chat.is_empty() {
        contact.chat_guids.first().cloned().unwrap_or_else(|| {
            format!(
                ";-;{}",
                contact.handles.first().cloned().unwrap_or_default()
            )
        })
    } else {
        chat.clone()
    };
    let handle = contact.handles.first().cloned().unwrap_or_default();
    // Name the room in the listing. A reminder set into a group is authored by the operator, so
    // `contact` alone would say "Me" for something everybody in Standup is about to read.
    let label = match config.group_for(&guid) {
        Some(group) => format!("{} (group)", group.name),
        None => contact.name.clone(),
    };
    let entry = schedule::Entry {
        id: schedule::entry_id(&guid, at, &words, &repeats, ask),
        chat: guid.clone(),
        handle: handle.clone(),
        contact: label,
        at,
        text: if ask { String::new() } else { words.clone() },
        prompt: if ask { words.clone() } else { String::new() },
        repeats: repeats.clone(),
        created: crate::paths::now(),
        fired: 0,
    };
    let mut state = state::State::open(&state_path(&config, false), false);
    if state.data.schedules.len() >= config.schedule_max_active {
        eprintln!(
            "{} scheduled sends are already pending (the cap is task.max_scheduled = {}). Cancel one \
             with `bridge unschedule <id>`.",
            state.data.schedules.len(),
            config.schedule_max_active
        );
        return Ok(EXIT_CONFIG);
    }
    // The same reminder twice is one reminder. Matching on the id alone would only catch two calls in
    // the same second — the id hashes the time to the second — so the same words said again a moment
    // later stored a second send for the same minute, and the operator got the text twice.
    if let Some(existing) = state.data.schedules.iter().find(|item| {
        // `what_it_sends` rather than comparing both fields: a text row and an ask row both have an
        // empty one, so `item.prompt == entry.prompt` is true for any two texts and "call the
        // dentist" would be swallowed as a duplicate of "standup".
        let same_words = item.is_ask() == entry.is_ask()
            && (if item.is_ask() {
                item.prompt == entry.prompt
            } else {
                item.text == entry.text
            });
        item.id == entry.id
            || (item.chat == entry.chat
                && same_words
                && item.repeats == entry.repeats
                && (item.at - entry.at).abs() < 60.0)
    }) {
        println!(
            "already scheduled: {} {} to {} (id {})",
            schedule::clock(existing.at),
            existing.contact,
            if existing.is_ask() {
                "an ask"
            } else {
                "a text"
            },
            existing.id
        );
        return Ok(0);
    }
    state.data.schedules.push(entry.clone());
    state.save()?;
    let now = crate::paths::now();
    if json {
        println!(
            "{}",
            json!({
                "id": entry.id, "at": entry.at, "when": schedule::clock(at),
                "contact": entry.contact, "chat": guid, "handle": handle,
                "ask": ask, "repeats": repeats, "text": if ask { entry.prompt } else { entry.text },
            })
        );
    } else {
        println!(
            "{} — {} {} to {} ({})",
            entry.id,
            schedule::clock(at),
            if ask {
                "ask and send the answer"
            } else {
                "send"
            },
            entry.contact,
            schedule::describe(at, now),
        );
        println!("{}", if ask { words } else { words.clone() });
        if !repeats.is_empty() {
            println!(
                "repeats {repeats}; cancel with `bridge unschedule {}`",
                entry.id
            );
        } else {
            println!("cancel with `bridge unschedule {}`", entry.id);
        }
    }
    Ok(0)
}

/// What is pending, soonest first.
fn cmd_schedules(config: Config, json: bool) -> Result<i32, Error> {
    let state = state::State::open(&state_path(&config, false), false);
    let now = crate::paths::now();
    let mut rows = state.data.schedules.clone();
    rows.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
    if json {
        let list: Vec<Value> = rows
            .iter()
            .map(|row| {
                json!({
                    "id": row.id, "at": row.at, "when": schedule::clock(row.at),
                    "in": schedule::describe(row.at, now), "contact": row.contact,
                    "chat": row.chat, "ask": row.is_ask(), "repeats": row.repeats,
                    "fired": row.fired, "text": if row.is_ask() { &row.prompt } else { &row.text },
                })
            })
            .collect();
        println!(
            "{}",
            json!({ "schedules": list, "cap": config.schedule_max_active })
        );
        return Ok(0);
    }
    if rows.is_empty() {
        println!("nothing scheduled. `bridge schedule \"20m\" \"standup\"` to add one.");
        return Ok(0);
    }
    println!(
        "{:<8} {:<18} {:>10} {:<16} what",
        "id", "when", "in", "contact"
    );
    for row in &rows {
        println!(
            "{:<8} {:<18} {:>10} {:<16} {}",
            row.id,
            schedule::clock(row.at),
            schedule::describe(row.at, now),
            clip(&row.contact, 16),
            clip(
                &if row.is_ask() {
                    format!("ask: {}", row.prompt)
                } else {
                    row.text.clone()
                },
                60
            ),
        );
        if !row.repeats.is_empty() {
            println!(
                "{:<8} repeats {}, fired {} time(s)",
                "", row.repeats, row.fired
            );
        }
    }
    println!(
        "\n{} pending (cap {}); the daemon fires them on its next poll after the time.",
        rows.len(),
        config.schedule_max_active
    );
    Ok(0)
}

/// Cancel one scheduled send, or every one.
/// What is waiting for a yes, and what was recently answered.
fn cmd_approvals(config: Config, all: bool, json: bool) -> Result<i32, Error> {
    let state = state::State::open(&state_path(&config, false), false);
    let mut rows: Vec<crate::approval::Approval> = state
        .data
        .approvals
        .iter()
        .filter(|row| all || row.status == crate::approval::Status::Open)
        .cloned()
        .collect();
    rows.sort_by(|a, b| {
        b.asked
            .partial_cmp(&a.asked)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if json {
        let rows: Vec<Value> = rows
            .iter()
            .map(|row| {
                json!({
                    "id": row.id, "chat": row.chat, "handle": row.handle,
                    "contact": row.contact, "group": row.group,
                    "tools": row.tools, "why": row.why, "request": row.request,
                    "asked": row.asked, "expires": row.expires,
                    "status": row.status.label(), "decided": row.decided, "by": row.by,
                })
            })
            .collect();
        println!(
            "{}",
            json!({"approvals": rows, "enabled": config.approvals_enabled})
        );
        return Ok(0);
    }
    if !config.approvals_enabled {
        println!(
            "approvals are off (approvals.enabled is false), so nothing can be asked or granted."
        );
        println!(
            "Set approvals.enabled and name approvals.grant in {}",
            config.path
        );
    }
    if rows.is_empty() {
        println!(
            "{}",
            if all {
                "No approvals on record."
            } else {
                "Nothing is waiting for approval."
            }
        );
        return Ok(0);
    }
    println!(
        "{:<8} {:<10} {:<14} {:<22} why",
        "id", "state", "tools", "who"
    );
    for row in &rows {
        let who = if row.group.is_empty() {
            row.contact.clone()
        } else {
            format!("{} in {}", row.contact, row.group)
        };
        println!(
            "{:<8} {:<10} {:<14} {:<22} {}",
            row.id,
            row.status.label(),
            clip(&row.tools.join(","), 14),
            clip(&who, 22),
            clip(&row.why, 60)
        );
    }
    let open = rows
        .iter()
        .filter(|row| row.status == crate::approval::Status::Open)
        .count();
    if open > 0 {
        println!(
            "\n{} waiting. `bridge approve <id>` grants one turn; `bridge deny <id>` refuses.",
            open
        );
    }
    Ok(0)
}

/// Say yes or no from the machine. The loop delivers the widened turn on its next poll — a grant is
/// written to state, never run here, so there is one writer of the retry queue and one order to it.
fn cmd_decide(config: Config, id: &str, approve: bool) -> Result<i32, Error> {
    let mut state = state::State::open(&state_path(&config, false), false);
    let wanted = id.trim().to_lowercase();
    if wanted == "all" && !approve {
        let open = state.open_approvals();
        if open.is_empty() {
            println!("Nothing is waiting for approval.");
            return Ok(0);
        }
        for row in &open {
            state.decide_approval(
                &row.id,
                crate::approval::Status::Denied,
                "bridge deny all",
                crate::paths::now(),
            );
        }
        println!("Denied {} open request(s).", open.len());
        state.save()?;
        return Ok(0);
    }
    if wanted == "all" {
        eprintln!(
            "approving everything at once is not a thing: a yes here grants tools to a specific \
             thread for one turn. `bridge approvals` lists them."
        );
        return Ok(EXIT_CONFIG);
    }
    let mut hits: Vec<crate::approval::Approval> = state
        .open_approvals()
        .into_iter()
        .filter(|row| row.id.starts_with(wanted.as_str()))
        .collect();
    match hits.len() {
        0 => {
            eprintln!(
                "No open request {:?}. `bridge approvals` lists what is waiting; `bridge approvals \
                 --all` includes the ones already answered.",
                id
            );
            Ok(EXIT_CONFIG)
        }
        1 => {
            let row = hits.remove(0);
            let status = if approve {
                crate::approval::Status::Approved
            } else {
                crate::approval::Status::Denied
            };
            let by = format!("bridge {}", if approve { "approve" } else { "deny" });
            let Some(row) = state.decide_approval(&row.id, status, &by, crate::paths::now()) else {
                eprintln!(
                    "{} was answered in the last moment and is not open.",
                    row.id
                );
                return Ok(EXIT_CONFIG);
            };
            state.save()?;
            if approve {
                println!(
                    "Approved {}: {} may use {} for one turn in {}.",
                    row.id,
                    row.contact,
                    row.tools.join(", "),
                    if row.group.is_empty() {
                        row.chat.clone()
                    } else {
                        row.group.clone()
                    }
                );
                println!("The loop runs it on its next poll.");
            } else {
                println!("Denied {}: {} will be told.", row.id, row.contact);
            }
            Ok(0)
        }
        many => {
            eprintln!(
                "{:?} matches {} open requests — use a longer id:\n{}",
                id,
                many,
                hits.iter()
                    .map(|row| format!("  {} {} [{}]", row.id, row.tools.join(","), row.contact))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            Ok(EXIT_CONFIG)
        }
    }
}

fn cmd_unschedule(config: Config, id: String) -> Result<i32, Error> {
    let mut state = state::State::open(&state_path(&config, false), false);
    let wanted = id.trim().to_lowercase();
    let before = state.data.schedules.len();
    let removed: Vec<schedule::Entry> = if wanted == "all" {
        let all = state.data.schedules.clone();
        state.data.schedules.clear();
        all
    } else {
        let hits: Vec<schedule::Entry> = state
            .data
            .schedules
            .iter()
            .filter(|row| row.id.starts_with(wanted.as_str()))
            .cloned()
            .collect();
        if hits.len() > 1 {
            eprintln!(
                "{:?} matches {} schedules — use a longer id:\n{}",
                id,
                hits.len(),
                hits.iter()
                    .map(|row| format!("  {} {}", row.id, schedule::clock(row.at)))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            return Ok(EXIT_CONFIG);
        }
        state
            .data
            .schedules
            .retain(|row| !row.id.starts_with(wanted.as_str()));
        hits
    };
    if removed.is_empty() {
        println!("nothing scheduled with id {id:?}. `bridge schedules` lists what is pending.");
        return Ok(1);
    }
    state.save()?;
    for row in &removed {
        println!(
            "cancelled {} — {} to {}",
            row.id,
            schedule::clock(row.at),
            row.contact
        );
    }
    println!("{} of {} removed", removed.len(), before);
    Ok(0)
}

/// List the per-thread working directories, and optionally clear out the old ones.
///
/// Every thread the bridge has ever answered owns a directory: the Tau session, the files the task
/// wrote, the downloads. `$TMPDIR` reclaims them eventually and a hand-aimed `agent.work_root`
/// never does, so this is the one place that says how many there are and how big they got.
fn cmd_workspace(config: Config, prune: Option<f64>, yes: bool, json: bool) -> Result<i32, Error> {
    let prune = match prune {
        None => None,
        Some(days) if days < 0.0 => {
            eprintln!("--prune takes a number of days, e.g. --prune 14");
            return Ok(EXIT_CONFIG);
        }
        Some(days) => Some(days),
    };
    let rows = workspace::entries(&config);
    let at = crate::paths::now();

    if let Some(days) = prune {
        // Two switches, because these are files a model wrote on somebody's behalf: `--prune 14`
        // says what would go, `--prune 14 --yes` goes and does it.
        let report = workspace::prune(&config, days, !yes);
        if json {
            println!(
                "{}",
                json!({
                    "days": days,
                    "applied": yes,
                    "removed": report.removed,
                    "kept": report.kept,
                    "freed_bytes": report.freed,
                    "failed": report.failed.iter().map(|(name, reason)| json!({"dir": name, "reason": reason})).collect::<Vec<_>>(),
                })
            );
            return Ok(0);
        }
        let verb = if yes { "removed" } else { "would remove" };
        if report.removed.is_empty() {
            println!("nothing idle for more than {days:.0} day(s)");
        } else {
            for name in &report.removed {
                println!("{verb}: {name}");
            }
            println!(
                "\n{} director{} {}, {} freed",
                report.removed.len(),
                if report.removed.len() == 1 {
                    "y"
                } else {
                    "ies"
                },
                if yes { "removed" } else { "listed" },
                workspace::bytes_human(report.freed),
            );
            if !yes {
                println!("re-run with --yes to delete them");
            }
        }
        for (name, reason) in &report.failed {
            println!("could not remove {name}: {reason}");
        }
        return Ok(0);
    }

    if json {
        let list: Vec<Value> = rows
            .iter()
            .map(|row| {
                json!({
                    "dir": row.name,
                    "path": row.path.to_string_lossy(),
                    "contact": row.contact,
                    "bytes": row.bytes,
                    "files": row.files,
                    "idle_days": row.idle_days(at),
                })
            })
            .collect();
        println!(
            "{}",
            json!({"root": config.work_root, "total_bytes": workspace::total_bytes(&config), "threads": list})
        );
        return Ok(0);
    }

    println!("work root: {}", config.work_root);
    if rows.is_empty() {
        println!("(no thread directories yet — nothing has been answered in this work root)");
        return Ok(0);
    }
    println!(
        "{:<28} {:<16} {:>9} {:>6}  idle",
        "thread dir", "contact", "size", "files"
    );
    for row in &rows {
        println!(
            "{:<28} {:<16} {:>9} {:>6}  {:.1}d",
            clip(&row.name, 28),
            clip(
                if row.contact.is_empty() {
                    "-"
                } else {
                    &row.contact
                },
                16
            ),
            row.human_size(),
            row.files,
            row.idle_days(at),
        );
    }
    println!(
        "\n{} thread(s), {} on disk. Clear out the stale ones with `bridge workspace --prune 14`.",
        rows.len(),
        workspace::bytes_human(workspace::total_bytes(&config)),
    );
    Ok(0)
}

fn cmd_identity(config: Config, app: Option<String>) -> Result<i32, Error> {
    let target = app.unwrap_or(config.app_bundle.clone());
    let hash = doctor::bundle_identity(&target);
    if hash.is_empty() {
        eprintln!("cannot read the launcher or Info.plist inside {target}");
        return Ok(1);
    }
    println!("{hash}");
    Ok(0)
}

// -- one-off actions ------------------------------------------------------

fn cmd_ask(
    config: Config,
    text: String,
    contact: String,
    fresh: bool,
    show_prompt: bool,
    harness: &dyn Harness,
) -> Result<i32, Error> {
    let chosen = config
        .contact_by_handle(&contact)
        .or_else(|| {
            let lowered = contact.to_lowercase();
            config
                .contacts
                .iter()
                .find(|c| c.name.to_lowercase() == lowered)
        })
        .or_else(|| config.operator_contact())
        .or_else(|| config.contacts.first())
        .cloned();
    let Some(contact) = chosen else {
        eprintln!("no contacts in config.json to answer as");
        return Ok(2);
    };
    let msg = Msg {
        rowid: 0,
        guid: "manual".to_string(),
        text,
        date: crate::paths::now(),
        handle: contact.handles.first().cloned().unwrap_or_default(),
        chat_guid: "manual".to_string(),
        ..Default::default()
    };
    let turn = Turn {
        contact: contact.clone(),
        chat_guid: "manual".to_string(),
        messages: vec![msg],
        ..Default::default()
    };
    let prompt = agent::build_prompt(&config, &turn);
    if show_prompt || std::env::var("IBRIDGE_SHOW_PROMPT").is_ok() {
        eprintln!("--- prompt ---\n{prompt}\n--- reply ---");
    }
    let result = agent::run_agent(&config, &contact, &prompt, !fresh, None, harness);
    let reply = agent::clean_reply(&result.text, &config);
    let ok = result.ok();
    if !ok {
        eprintln!(
            "harness exited {}: {}",
            result.returncode,
            clip(&result.stderr, 400)
        );
    }
    let shown = if !reply.is_empty() {
        reply
    } else if !result.stderr.is_empty() {
        result.stderr.clone()
    } else {
        "(empty answer)".to_string()
    };
    println!("{shown}");
    Ok(if ok { 0 } else { 1 })
}

fn cmd_send(
    config: Config,
    target: String,
    text: Vec<String>,
    chat: String,
    file: Vec<String>,
) -> Result<i32, Error> {
    let body = text.join(" ");
    if body.trim().is_empty() && file.is_empty() {
        eprintln!("nothing to send: give a message, or --file something to attach");
        return Ok(EXIT_CONFIG);
    }
    let (guid, handle) = split_target(&config, &target, &chat)?;
    let messenger = send::Messenger::from_config(&config);
    // A file with no text is a legitimate send — "here, the photo" — and attempting to send an empty
    // message first would report a failure nobody asked about.
    let mut code = 0;
    if !body.trim().is_empty() {
        let outcome = messenger.send_text(&guid, &body, &handle, 60.0);
        println!(
            "{}",
            if outcome.ok {
                format!("sent via {}", outcome.detail)
            } else {
                format!("failed: {}", outcome.detail)
            }
        );
        if outcome.ok && !(guid.is_empty() && handle.is_empty()) {
            let mut state = state::State::open(&state_path(&config, false), false);
            state.note_send(if guid.is_empty() { &handle } else { &guid }, &body);
            state.save()?;
        }
        code = if outcome.ok { 0 } else { 1 };
    }
    // Manual attachments skip the workspace check on purpose: the operator typed the path, and the
    // guard exists to stop a *model* choosing one. Existence and "is a file" are still checked, so a
    // typo says so here instead of turning into an AppleScript error three layers down.
    for path in file.iter().filter(|path| !path.trim().is_empty()) {
        let messenger = send::Messenger::from_config(&config);
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_file() => {
                let outcome = messenger.send_file(&guid, path, &handle, 120.0);
                println!(
                    "{} {path}",
                    if outcome.ok {
                        format!("attached via {}", outcome.detail)
                    } else {
                        code = 1;
                        format!("failed to attach: {}", outcome.detail)
                    }
                );
            }
            Ok(_) => {
                code = 1;
                println!("{path} is not a file, skipping");
            }
            Err(exc) => {
                code = 1;
                println!("{path}: {exc}");
            }
        }
    }
    Ok(code)
}

fn cmd_react(
    config: Config,
    target: String,
    tapback: Option<String>,
    match_text: String,
    list: bool,
) -> Result<i32, Error> {
    let messenger = send::Messenger::from_config(&config);
    if list {
        let Some(helper) = messenger.reaction_helper() else {
            eprintln!("helper missing: run scripts/build-react.sh");
            return Ok(1);
        };
        return crate::exec::inherit(&[helper, "--list".to_string()])
            .map_err(|exc| Error::Other(exc.to_string()));
    }
    let Some(tapback) = tapback else {
        eprintln!("pick a tapback: {}", TAPBACKS.join(", "));
        return Ok(2);
    };
    let needle = if !match_text.is_empty() {
        match_text
    } else {
        last_inbound_text(&config, &target)
    };
    messenger.open_thread(&target, "", 20.0);
    std::thread::sleep(std::time::Duration::from_millis(400));
    let outcome = messenger.react(&target, &tapback, &needle, false, "", 25.0);
    println!(
        "{}",
        if outcome.ok {
            if outcome.detail.is_empty() {
                "reacted".to_string()
            } else {
                outcome.detail
            }
        } else {
            format!("failed: {}", outcome.detail)
        }
    );
    Ok(if outcome.ok { 0 } else { 1 })
}

fn last_inbound_text(config: &Config, chat_guid: &str) -> String {
    let Ok(mut store) = ChatStore::open(&config.db_path) else {
        return String::new();
    };
    let latest = store.latest_rowid();
    let inbound: Vec<Msg> = store
        .rows_after((latest - 40).max(0), 400)
        .into_iter()
        .filter(|msg| !msg.from_me && msg.chat_guid == chat_guid && !msg.text.is_empty())
        .collect();
    inbound
        .last()
        .map(|msg| msg.text.clone())
        .unwrap_or_default()
}

fn cmd_pause(config: Config, flags: ThreadFlags2, resume: bool) -> Result<i32, Error> {
    let mut state = state::State::open(&state_path(&config, false), false);
    let path = Path::new(&config.state_dir).join("PAUSE");
    std::fs::create_dir_all(&config.state_dir)?;
    if resume {
        if !flags.chat.is_empty() {
            state.resume(&flags.chat);
            println!("thread {} resumed", flags.chat);
        } else {
            if path.exists() {
                let _ = std::fs::remove_file(&path);
            }
            for guid in state.thread_guids() {
                state.resume(&guid);
            }
            println!("resumed: removed {}", path.display());
        }
    } else if !flags.chat.is_empty() {
        let seconds = if flags.seconds > 0.0 {
            flags.seconds
        } else {
            3600.0 * 24.0 * 365.0
        };
        state.pause(&flags.chat, seconds, "paused by hand");
        println!(
            "thread {} paused{}",
            flags.chat,
            if flags.seconds > 0.0 {
                format!(" for {:.0}m", flags.seconds / 60.0)
            } else {
                " until resumed".to_string()
            }
        );
    } else {
        state::write_pause(&path.to_string_lossy(), flags.seconds)?;
        println!(
            "paused everything{}",
            if flags.seconds > 0.0 {
                format!(", auto-resume in {:.0}m", flags.seconds / 60.0)
            } else {
                String::new()
            }
        );
    }
    state.save()?;
    Ok(0)
}

// -- helpers --------------------------------------------------------------

/// A target is either a chat guid (it contains `;`) or a handle to look up.
fn split_target(config: &Config, target: &str, chat: &str) -> Result<(String, String), Error> {
    if target.contains(';') {
        return Ok((target.to_string(), String::new()));
    }
    if !chat.is_empty() {
        return Ok((chat.to_string(), target.to_string()));
    }
    let mut guid = String::new();
    let digits = last_digits(target, 10);
    if let Ok(store) = ChatStore::open(&config.db_path) {
        for row in store.chats(300, 365 * 20, false) {
            if !digits.is_empty() && last_digits(&row.guid, 10) == digits {
                guid = row.guid;
                break;
            }
        }
    }
    Ok((guid, target.to_string()))
}

fn last_digits(text: &str, count: usize) -> String {
    let digits: String = text.chars().filter(|c| c.is_ascii_digit()).collect();
    let chars: Vec<char> = digits.chars().collect();
    if chars.len() <= count {
        digits
    } else {
        chars[chars.len() - count..].iter().collect()
    }
}

fn state_path(config: &Config, rehearsal: bool) -> String {
    config.state_path(rehearsal)
}

fn pid_path(config: &Config, rehearsal: bool) -> String {
    Path::new(&config.state_dir)
        .join(if rehearsal {
            "dry-run.pid"
        } else {
            "bridge.pid"
        })
        .to_string_lossy()
        .into_owned()
}

fn running(config: &Config) -> Option<u32> {
    let path = pid_path(config, false);
    let text = std::fs::read_to_string(path).ok()?;
    let pid = text.trim().parse::<u32>().ok()?;
    state::process_alive(pid as i64).then_some(pid)
}

fn lock(config: &Config, rehearsal: bool) -> Result<state::PidLock, Error> {
    std::fs::create_dir_all(&config.state_dir)?;
    state::PidLock::acquire(&pid_path(config, rehearsal)).map_err(Into::into)
}

fn bridge(config: &Config, flags: &TurnFlags, rehearsal: bool) -> Bridge {
    Bridge::new(
        config.clone(),
        state::State::open(&state_path(config, rehearsal), rehearsal),
        Options {
            dry_run: rehearsal,
            use_agent: !flags.no_agent,
            fake_reply: flags.reply.clone(),
        },
    )
}

fn format_time(seconds: f64) -> String {
    Local
        .timestamp_opt(seconds.floor() as i64, 0)
        .single()
        .map(|moment| moment.format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "?".to_string())
}

/// `status --json` is diffed by humans, so key order should not move between runs.
fn sort_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                out.insert(key.clone(), sort_value(&map[key]));
            }
            Value::Object(out)
        }
        Value::Array(rows) => Value::Array(rows.iter().map(sort_value).collect()),
        other => other.clone(),
    }
}

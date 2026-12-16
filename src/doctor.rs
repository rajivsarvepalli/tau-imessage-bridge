//! What the bridge says about itself: permission checks and one-off probes.
//!
//! `doctor` is the thing to run after install. Every check names the setting to change when it
//! fails, because the three macOS permissions involved — Full Disk Access, Automation,
//! Accessibility — each break a different part and all three fail quietly.

use std::path::Path;

use sha2::{Digest, Sha256};

use crate::agent::Harness;
use crate::config::{Config, TAPBACKS, same_chat_guid};
use crate::db::ChatStore;
use crate::exec;
use crate::react;
use crate::send::Delivery;

#[derive(Debug, Clone)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    pub fix: String,
    pub warn_only: bool,
}

impl Check {
    pub fn new(name: &str, ok: bool, detail: impl Into<String>) -> Check {
        Check {
            name: name.to_string(),
            ok,
            detail: detail.into(),
            fix: String::new(),
            warn_only: false,
        }
    }

    pub fn warn(name: &str, ok: bool, detail: impl Into<String>) -> Check {
        let mut check = Check::new(name, ok, detail);
        check.warn_only = true;
        check
    }

    pub fn with_fix(mut self, fix: &str) -> Check {
        self.fix = fix.to_string();
        self
    }

    pub fn passed(&self) -> bool {
        self.ok || self.warn_only
    }

    pub fn render(&self) -> String {
        let mark = if self.ok {
            "ok  "
        } else if self.warn_only {
            "warn"
        } else {
            "FAIL"
        };
        let mut line = format!("[{mark}] {:<22} {}", self.name, self.detail);
        // The fix is printed for any check that is not simply fine, including a warning: advice
        // attached to a warn-only check used to be unreachable, because `passed()` is true for
        // every warning by design and the fix was gated on `!passed()`.
        if !self.ok && !self.fix.is_empty() {
            line.push_str("\n        fix: ");
            line.push_str(&self.fix);
        }
        line
    }
}

pub fn check_config(config: &Config) -> Check {
    let mut tiers: Vec<&str> = config.contacts.iter().map(|c| c.tier.as_str()).collect();
    tiers.sort_unstable();
    tiers.dedup();
    Check::new(
        "config",
        true,
        format!(
            "{}: {} contact(s), tier(s) {}",
            config.path,
            config.contacts.len(),
            if tiers.is_empty() {
                "none".to_string()
            } else {
                tiers.join(", ")
            }
        ),
    )
}

pub fn check_allowlist(config: &Config) -> Check {
    let enabled: Vec<&_> = config.contacts.iter().filter(|c| c.enabled).collect();
    if enabled.is_empty() {
        return Check::new(
            "allowlist",
            false,
            "no enabled contacts, so nothing will ever be answered",
        )
        .with_fix("add a contact with a handle to config.json");
    }
    let listed = enabled
        .iter()
        .map(|c| format!("{}[{}]", c.name, c.tier))
        .collect::<Vec<_>>()
        .join(", ");
    if config.operator_chat_guids().is_empty() {
        return Check::warn("allowlist", true, listed);
    }
    Check::new("allowlist", true, listed)
}

pub fn check_database(config: &Config) -> Check {
    let store = match ChatStore::open(&config.db_path) {
        Ok(store) => store,
        Err(exc) => {
            return Check::new("chat.db", false, exc.to_string())
                .with_fix("grant Full Disk Access to the process running the bridge");
        }
    };
    let latest = store.latest_rowid();
    let chats = store.chats(5, 30, false);
    drop(store);
    Check::new(
        "chat.db",
        true,
        format!(
            "readable, {latest} messages, {} recent 1:1 thread(s)",
            chats.len()
        ),
    )
}

/// Does every configured group actually name a thread in the store?
///
/// A mistyped guid is otherwise invisible: the group never matches, nothing is ever answered there,
/// and no log line says why. This is the check that turns "the bridge is ignoring standup" into one
/// sentence naming the guid.
pub fn check_groups(config: &Config) -> Check {
    if config.groups.is_empty() {
        return Check::new("groups", true, "none configured".to_string());
    }
    let threads: Vec<String> = match ChatStore::open(&config.db_path) {
        Ok(store) => store
            .chats(400, 365 * 3, true)
            .into_iter()
            .map(|chat| chat.guid)
            .collect(),
        Err(_) => {
            // No store means no way to check; the chat.db line already says what to fix.
            return Check::new(
                "groups",
                true,
                format!(
                    "{} configured, thread names unchecked (chat.db unreadable)",
                    config.groups.len()
                ),
            );
        }
    };
    let mut missing: Vec<String> = Vec::new();
    for group in &config.groups {
        let found = group
            .chat_guids
            .iter()
            .any(|want| threads.iter().any(|guid| same_chat_guid(want, guid)));
        if !found {
            missing.push(format!("{} ({})", group.name, group.chat_guids.join(", ")));
        }
    }
    if missing.is_empty() {
        Check::new(
            "groups",
            true,
            format!(
                "{} allowlisted, each matching a thread",
                config.groups.len()
            ),
        )
    } else {
        Check::new(
            "groups",
            false,
            format!(
                "{} configured but no such thread in chat.db: {}",
                missing.len(),
                missing.join("; ")
            ),
        )
        .with_fix("find the guid with `bridge chats --groups`; the bridge answers no thread it cannot match")
    }
}

/// Are approvals switched on, and would they actually work?
///
/// Three ways this feature ends up silently inert, all of them a config mistake rather than a bug:
/// on with nothing grantable, on with nobody to ask, or a tier ceiling that already includes every
/// grantable name so no ask is ever worth filing.
pub fn check_approvals(config: &Config) -> Check {
    if !config.approvals_enabled {
        return Check::new(
            "approvals",
            true,
            "off (a turn cannot ask for a wider tool list)".to_string(),
        );
    }
    if config.approval_grant_ceiling.is_empty() {
        return Check::new(
            "approvals",
            false,
            "on, but approvals.grant names no tool, so every ask is refused".to_string(),
        )
        .with_fix("approvals.grant: [\"bash\"] names what an operator may approve");
    }
    let Some(operator) = config.operator_contact() else {
        return Check::new(
            "approvals",
            false,
            "on, but no operator contact to ask".to_string(),
        )
        .with_fix("add a contact with \"tier\": \"operator\"");
    };
    // A ceiling that already allows everything grantable means the feature is configured on and can
    // never be used — worth saying, because the operator will otherwise wait for asks that never come.
    let useless: Vec<String> = config
        .contacts
        .iter()
        .filter(|contact| contact.enabled && contact.tier != "operator")
        .filter(|contact| match config.tools_for(contact) {
            // No ceiling at all: the harness already has everything.
            None => true,
            Some(have) => config
                .approval_grant_ceiling
                .iter()
                .all(|tool| have.contains(tool)),
        })
        .map(|contact| contact.name.clone())
        .collect();
    let state = crate::state::State::open(&config.state_path(false), false);
    let open = state.open_approvals();
    let mut detail = format!(
        "on, may grant {}; {} open request(s); asks go to {}",
        config.approval_grant_ceiling.join(", "),
        open.len(),
        operator.name
    );
    if !useless.is_empty() {
        detail.push_str(&format!(
            "; {} already allowlisted every grantable tool, so a turn there has nothing to ask for",
            useless.join(", ")
        ));
    }
    Check::new("approvals", true, detail)
}

pub fn check_rules(config: &Config) -> Check {
    match std::fs::read_to_string(&config.rules_file) {
        Ok(body) => Check::new(
            "rules file",
            true,
            format!("{}: {} chars", config.rules_file, body.chars().count()),
        ),
        Err(_) => Check::new(
            "rules file",
            false,
            format!("{} is missing", config.rules_file),
        )
        .with_fix("restore the rules file named in agent.rules_file"),
    }
}

pub fn check_binary(config: &Config, harness: &dyn Harness) -> Check {
    let found = match crate::paths::which(&config.agent_binary) {
        Some(path) => path.to_string_lossy().into_owned(),
        None => {
            return Check::new(
                "harness",
                false,
                format!("'{}' not on PATH", config.agent_binary),
            )
            .with_fix(
                "set agent.binary to the full path of tau, and make the LaunchAgent PATH \
                     include it",
            );
        }
    };
    let argv = vec![found.clone(), "--version".to_string()];
    match harness.run(&argv, 30.0, None) {
        Ok(result) => Check::new(
            "harness",
            result.ok(),
            format!(
                "{found} ({})",
                crate::logging::clip(format!("{}{}", result.stdout, result.stderr).trim(), 40)
            ),
        ),
        Err(exc) => Check::new("harness", false, exc.to_string()),
    }
}

pub fn check_work_root(config: &Config) -> Check {
    let probe = Path::new(&config.work_root).join(".write");
    match std::fs::create_dir_all(&config.work_root)
        .and_then(|_| std::fs::write(&probe, "x"))
        .and_then(|_| std::fs::remove_file(&probe))
    {
        Ok(_) => {
            // The root itself is made private here, not just reported: it is a directory the bridge
            // created, and every thread's transcript of somebody's messages lands under it. The
            // default lives under $TMPDIR, but $TMPDIR can be unset and then the fallback is /tmp.
            let _ = crate::paths::ensure_private(Path::new(&config.work_root));
            let mode = crate::paths::mode(Path::new(&config.work_root));
            if crate::paths::is_private(Path::new(&config.work_root)) {
                Check::new(
                    "work root",
                    true,
                    format!("{} (mode {mode})", config.work_root),
                )
            } else {
                Check::warn(
                    "work root",
                    false,
                    format!(
                        "{} is mode {mode}, so other accounts on this Mac can list it",
                        config.work_root
                    ),
                )
                .with_fix("chmod 700 the work root; new thread directories are created 0700")
            }
        }
        Err(exc) => Check::new("work root", false, format!("{}: {exc}", config.work_root))
            .with_fix("pick a writable agent.work_root"),
    }
}

/// The log's own health: where it lives, how big it is, and the caps that keep it that way.
pub fn check_logging(config: &Config) -> Check {
    let used = crate::logging::disk_used(&config.log_dir);
    let copies = crate::logging::files(&config.log_dir).len();
    let rolls = if config.log_max_bytes == 0 {
        "never rolls on size".to_string()
    } else {
        format!(
            "rolls at {:.0} MB",
            config.log_max_bytes as f64 / (1024.0 * 1024.0)
        )
    };
    let kept = if config.log_keep_days > 0 {
        format!("keeps {}d", config.log_keep_days)
    } else {
        "no age limit".to_string()
    };
    let detail = format!(
        "{} — {} file(s), {:.1} MB, level {}; {rolls}, {kept}, at most {} rolled",
        config.log_dir,
        copies,
        used as f64 / (1024.0 * 1024.0),
        config.log_level,
        config.log_keep_files,
    );
    // The default root is scratch space and the caps are small, so a log directory in the hundreds
    // of megabytes means somebody pointed `logging.dir` at something permanent and forgot.
    if used > 100 * 1024 * 1024 {
        Check::warn("logs", false, detail).with_fix(
            "logging.max_mb and logging.keep_days bound this; lower them or move logging.dir back              to the scratch default",
        )
    } else {
        Check::new("logs", true, detail)
    }
}

pub fn check_messages() -> Check {
    if crate::send::messages_running() {
        Check::new("Messages.app", true, "running")
    } else {
        Check::new("Messages.app", false, "not running")
            .with_fix("open Messages and sign in; tapbacks need the window")
    }
}

/// Can we ask Messages to send? Only the grant is tested, not a real delivery.
pub fn check_send(delivery: &dyn Delivery) -> Check {
    let (ok, detail) = delivery.ask_automation(30.0);
    if ok {
        Check::new("automation", true, "Messages answered an AppleEvent")
    } else {
        Check::new("automation", false, detail)
            .with_fix("allow the bridge to control Messages (Privacy & Security > Automation)")
    }
}

pub fn check_reactions(delivery: &dyn Delivery) -> Check {
    if !delivery.helper_built() {
        return Check::new("tapbacks", false, "helper missing")
            .with_fix("run scripts/build-react.sh");
    }
    let probe = delivery.probe_reactions(20.0);
    if !probe.ok {
        return Check::new("tapbacks", false, probe.detail)
            .with_fix("allow the bridge under Privacy & Security > Accessibility, then re-run");
    }
    Check::new("tapbacks", true, probe.detail)
}

pub fn check_ack(config: &Config) -> Check {
    if !config.ack_enabled || config.ack_method == "none" {
        return Check::new("acknowledgement", true, "off");
    }
    let sample = "can you check whether the 4pm moved?";
    let (tapback, why) = react::pick(sample, &config.ack_rules, &config.ack_default, &[]);
    Check::new(
        "acknowledgement",
        true,
        format!(
            "{} → {} {} for {why:?}",
            config.ack_method,
            crate::config::tapback_emoji(&tapback),
            tapback
        ),
    )
}

/// A hash of the bytes that decide an ad-hoc signature's code identity.
///
/// An ad-hoc signature carries no designated requirement beyond those bytes, so a rebuild or a
/// re-sign changes the identity and every TCC grant goes with it. `codesign` prints no CDHash for
/// this kind of signature, so the hash is computed from the launcher and Info.plist.
pub fn bundle_identity(app: &str) -> String {
    let mut digest = Sha256::new();
    for part in ["Contents/MacOS/ibridge", "Contents/Info.plist"] {
        let path = Path::new(app).join(part);
        let Ok(bytes) = std::fs::read(path) else {
            return String::new();
        };
        digest.update(bytes);
    }
    let hex: String = digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    hex[..32.min(hex.len())].to_string()
}

/// Whether the bundle still has the code identity the grants were given to.
pub fn check_identity(config: &Config) -> Check {
    let marker = Path::new(&config.state_dir).join("identity.txt");
    if !Path::new(&config.app_bundle).is_dir() {
        return Check::new(
            "bundle identity",
            false,
            "not installed; permissions will be attributed to whatever ran the bridge",
        )
        .with_fix("run scripts/install.sh");
    }
    let verify = exec::run(
        &[
            "codesign".to_string(),
            "--verify".to_string(),
            config.app_bundle.clone(),
        ],
        30.0,
        None,
    );
    let cdhash = bundle_identity(&config.app_bundle);
    let verified = matches!(&verify, Ok(result) if result.ok());
    if !verified || cdhash.is_empty() {
        return Check::new(
            "bundle identity",
            false,
            "unsigned or unverifiable, so grants will not stick",
        )
        .with_fix("re-run scripts/install.sh");
    }
    let recorded = std::fs::read_to_string(&marker)
        .unwrap_or_default()
        .trim()
        .to_string();
    if !recorded.is_empty() && recorded != cdhash {
        return Check::new(
            "bundle identity",
            false,
            format!(
                "cdhash moved ({}... -> {}...): every grant is stale",
                &recorded[..12.min(recorded.len())],
                &cdhash[..12.min(cdhash.len())]
            ),
        )
        .with_fix("re-approve Full Disk Access, Automation and Accessibility, then re-run doctor");
    }
    Check::new(
        "bundle identity",
        true,
        format!("signed, cdhash {}...", &cdhash[..12.min(cdhash.len())]),
    )
}

pub fn check_pause(config: &Config) -> Check {
    let path = Path::new(&config.state_dir).join("PAUSE");
    if path.exists() {
        Check::warn(
            "pause file",
            false,
            format!("{} exists, so nothing will be answered", path.display()),
        )
        .with_fix("bin/bridge resume")
    } else {
        Check::new("pause file", true, "not paused")
    }
}

pub fn run(
    config: &Config,
    delivery: &dyn Delivery,
    harness: &dyn Harness,
    deep: bool,
) -> Vec<Check> {
    let mut checks = vec![
        check_config(config),
        check_allowlist(config),
        check_database(config),
        check_groups(config),
        check_approvals(config),
        check_rules(config),
        check_binary(config, harness),
        check_work_root(config),
        check_logging(config),
        check_ack(config),
        check_messages(),
        check_reactions(delivery),
        check_identity(config),
        check_pause(config),
    ];
    if deep {
        checks.push(check_send(delivery));
    }
    checks
}

pub fn render(checks: &[Check]) -> String {
    checks
        .iter()
        .map(Check::render)
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn all_passed(checks: &[Check]) -> bool {
    checks.iter().all(Check::passed)
}

/// What to click, in the order that avoids restarting twice.
pub fn permission_recipe(identifier: &str) -> Vec<(String, String, String)> {
    vec![
        (
            "Full Disk Access".to_string(),
            "Privacy & Security > Full Disk Access".to_string(),
            format!(
                "Turn on the bridge's entry ({identifier}), or add it with + and Cmd+Shift+G. \
                 Without it chat.db cannot be read, so nothing arrives."
            ),
        ),
        (
            "Automation".to_string(),
            "Privacy & Security > Automation".to_string(),
            format!("Allow {identifier} to control 'Messages'. Needed to send replies."),
        ),
        (
            "Accessibility".to_string(),
            "Privacy & Security > Accessibility".to_string(),
            format!("Allow {identifier}. Needed for tapback reactions only."),
        ),
    ]
}

/// So a caller that only has the six names can still validate what it was handed.
pub fn known_tapback(name: &str) -> bool {
    TAPBACKS.contains(&name)
}

//! Configuration: loading, validation, and the allowlist.
//!
//! One JSON file holds everything operator-specific — which threads may be answered, which
//! harness to call, where state lives, how to acknowledge. Nothing personal is compiled in, so
//! the same binary works for any Mac and any set of correspondents.

use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::Value;

use crate::error::{Error, Result};
use crate::paths;

pub const TIERS: [&str; 3] = ["operator", "trusted", "limited"];

/// What calls a running task off, matched against the whole message. Deliberately blunt: "stop" is
/// unambiguous in a thread where the bridge just said it was working on something, and anything more
/// subtle ("actually never mind about that report") is a conversation, not a kill signal.
pub const DEFAULT_STOP_WORDS: [&str; 6] = [
    "stop",
    "cancel",
    "stop that",
    "stop it",
    "kill it",
    "cancel that",
];
pub const ACK_METHODS: [&str; 4] = ["tapback", "text", "model", "none"];
pub const START_MODES: [&str; 2] = ["new_only", "catch_up"];

/// What to do with a markdown link. `url_only` is the default because a bare URL is what iMessage
/// turns into a rich preview, and because it keeps the sentence short: the link is the label.
pub const LINK_POLICIES: [&str; 4] = ["url_only", "text_and_url", "text_only", "keep"];

/// The six tapbacks Messages offers. The row menu's Tapback submenu holds Heart, Thumbs up,
/// Thumbs down, Ha ha!, Exclamation mark and Question mark. An arbitrary emoji needs "Add Emoji
/// as Tapback", which opens a character panel that stops Messages answering Accessibility at
/// all, so these six are the whole reachable set for an unattended reaction.
pub const TAPBACKS: [&str; 6] = ["love", "like", "dislike", "laugh", "emphasize", "question"];

pub fn tapback_emoji(tapback: &str) -> &'static str {
    match tapback {
        "love" => "❤️",
        "like" => "👍",
        "dislike" => "👎",
        "laugh" => "😂",
        "emphasize" => "‼️",
        "question" => "❓",
        _ => "?",
    }
}

pub type ConfigError = Error;

/// Where `bridge` looks for config.json when nothing says otherwise: `$IBRIDGE_CONFIG`, then
/// `./config.json`, then `~/.config/imessage-bridge/config.json`. The last one is what makes the
/// crate usable as a library from a directory that is not a checkout.
pub fn default_path() -> String {
    if let Ok(value) = std::env::var("IBRIDGE_CONFIG") {
        if !value.trim().is_empty() {
            return paths::expand(&value);
        }
    }
    let local = Path::new("config.json");
    if local.is_file() {
        return paths::expand(&local.to_string_lossy());
    }
    let xdg = std::env::var("XDG_CONFIG_HOME")
        .unwrap_or_else(|_| paths::home().join(".config").to_string_lossy().into_owned());
    PathBuf::from(xdg)
        .join("imessage-bridge")
        .join("config.json")
        .to_string_lossy()
        .into_owned()
}

/// One allowlisted correspondent.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
pub struct Contact {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub handles: Vec<String>,
    #[serde(default = "default_tier")]
    pub tier: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub max_turns: Option<i64>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub chat_guids: Vec<String>,
    /// Set when this entry is being used for a turn *in a group*: the tier, tools and limits are the
    /// speaker's, but the workspace and the session belong to the group. Without the split, a group
    /// turn would continue one person's private conversation and write its files in their directory.
    /// Not a config key — it is stamped by the loop when a group message becomes a turn.
    #[serde(skip)]
    pub group_chat: String,
}

/// What each tier may do when the contact itself names no tool list.
///
/// `None` means "no ceiling": the harness runs with whatever tools it has. The entry that matters
/// is `limited` — the README has always said a limited contact "gets answers and nothing that
/// touches the machine", and until this existed that was a sentence rather than something the argv
/// said. It is a ceiling and not a jail: it removes capabilities from the harness process, so a
/// prompt-injected text cannot use a tool the tier never had.
#[derive(Debug, Clone, PartialEq)]
pub struct TierTools {
    pub operator: Option<Vec<String>>,
    pub trusted: Option<Vec<String>>,
    pub limited: Option<Vec<String>>,
}

/// The tool names a `limited` contact gets by default: able to look, not to run or write.
pub const LIMITED_DEFAULT_TOOLS: [&str; 2] = ["read", "search"];

impl Default for TierTools {
    fn default() -> TierTools {
        TierTools {
            operator: None,
            trusted: None,
            limited: Some(
                LIMITED_DEFAULT_TOOLS
                    .iter()
                    .map(|name| name.to_string())
                    .collect(),
            ),
        }
    }
}

impl TierTools {
    /// The ceiling for one tier. An unknown tier is treated as `limited`, which is the wrong way
    /// round to fail — the tier name is validated at load, so this can only be reached by a
    /// hand-built [`Contact`].
    pub fn for_tier(&self, tier: &str) -> Option<&[String]> {
        match tier {
            "operator" => self.operator.as_deref(),
            "trusted" => self.trusted.as_deref(),
            _ => self.limited.as_deref(),
        }
    }
}

/// The `groups` block. Each entry has to name at least one chat guid: a group that matches no thread
/// is a row that silently does nothing, which is worse than a config error at load.
fn parse_groups(raw: &Value) -> Result<Vec<Group>> {
    let mut groups: Vec<Group> = Vec::new();
    for (index, entry) in raw.list("groups").into_iter().enumerate() {
        let mut group: Group = serde_json::from_value(entry.clone()).map_err(|exc| {
            Error::Config(format!("groups[{index}] is not a valid group entry: {exc}"))
        })?;
        if group.chat_guids.iter().all(|guid| guid.trim().is_empty()) {
            return Err(Error::Config(format!(
                "groups[{index}] names no chat_guids, so it could never match a thread. List the \
                 guid from `bridge chats --groups`."
            )));
        }
        group.chat_guids.retain(|guid| !guid.trim().is_empty());
        if group.name.trim().is_empty() {
            group.name = group
                .chat_guids
                .first()
                .map(|guid| guid.rsplit(';').next().unwrap_or("group").to_string())
                .unwrap_or_else(|| "group".to_string());
        }
        groups.push(group);
    }
    Ok(groups)
}

/// `agent.tier_tools`, or the defaults. A typo in a tier name is an error rather than a silent
/// "no ceiling for that one", because the failure it prevents is the loud kind.
fn parse_tier_tools(agent: &Value) -> Result<TierTools> {
    let mut tools = TierTools::default();
    let Some(object) = agent.get("tier_tools").and_then(Value::as_object) else {
        return Ok(tools);
    };
    for (tier, value) in object {
        if !TIERS.contains(&tier.as_str()) {
            return Err(Error::Config(format!(
                "agent.tier_tools has no tier '{tier}'; the tiers are {}",
                TIERS.join(", ")
            )));
        }
        let ceiling = match value {
            Value::Null => None,
            Value::Array(rows) => {
                let names: Vec<String> = rows
                    .iter()
                    .filter_map(|row| row.as_str().map(str::to_string))
                    .collect();
                if names.is_empty() || names.len() != rows.len() {
                    return Err(Error::Config(format!(
                        "agent.tier_tools.{tier} must be null (no ceiling) or a non-empty list \
                         of tool names"
                    )));
                }
                Some(names)
            }
            _ => {
                return Err(Error::Config(format!(
                    "agent.tier_tools.{tier} must be null (no ceiling) or a list of tool names"
                )));
            }
        };
        match tier.as_str() {
            "operator" => tools.operator = ceiling,
            "trusted" => tools.trusted = ceiling,
            _ => tools.limited = ceiling,
        }
    }
    Ok(tools)
}

/// One allowlisted group thread.
///
/// A group is *not* a correspondent: it has no tier and no tools of its own. The person who
/// addressed the bridge supplies the tier and the capability ceiling, and the group supplies only
/// where the words land and what counts as being spoken to. That separation is the whole design: in
/// a room with other people, the bridge speaks as the operator and at the operator's request, and a
/// stranger in the group cannot ask it for anything.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
pub struct Group {
    #[serde(default)]
    pub name: String,
    /// The chat guid(s) of the thread, as `bridge chats --groups` prints them.
    #[serde(default)]
    pub chat_guids: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Words that count as addressing it, matched as the first word of a message (and as `@word`).
    /// Defaults to [`DEFAULT_ADDRESS`].
    #[serde(default)]
    pub address: Vec<String>,
    #[serde(default)]
    pub note: String,
}

/// What a group member has to say, as the first word, to get a reply. Deliberately small: the bridge
/// answers when it is spoken to, not when the conversation mentions something it could comment on.
pub const DEFAULT_ADDRESS: [&str; 1] = ["bridge"];

impl Group {
    pub fn matches_chat(&self, chat_guid: &str) -> bool {
        self.enabled
            && self
                .chat_guids
                .iter()
                .any(|guid| same_chat_guid(guid, chat_guid))
    }

    /// The words this group answers to, or the defaults when the entry names none.
    pub fn address_words(&self) -> Vec<String> {
        let words: Vec<String> = self
            .address
            .iter()
            .map(|word| word.trim().to_lowercase())
            .filter(|word| !word.is_empty())
            .collect();
        if words.is_empty() {
            DEFAULT_ADDRESS
                .iter()
                .map(|word| word.to_string())
                .collect()
        } else {
            words
        }
    }
}

fn default_tier() -> String {
    "trusted".to_string()
}

fn default_true() -> bool {
    true
}

impl Contact {
    /// Whether this contact stands for a group turn rather than a 1:1 thread.
    pub fn in_group(&self) -> bool {
        !self.group_chat.is_empty()
    }

    pub fn keys(&self) -> Vec<(String, String)> {
        self.handles.iter().map(|h| handle_key(h)).collect()
    }

    pub fn matches(&self, handle: &str) -> bool {
        if !self.enabled {
            return false;
        }
        let probe = handle_key(handle);
        self.keys().contains(&probe)
    }

    pub fn matches_chat(&self, chat_guid: &str) -> bool {
        self.chat_guids
            .iter()
            .any(|guid| chat_guid == guid || chat_guid.ends_with(guid.as_str()))
    }

    /// The directory name and session key for this contact: stable, filesystem-safe, derived
    /// from the first handle so renaming them does not fork the conversation.
    pub fn slug(&self) -> String {
        let seed = self
            .handles
            .first()
            .cloned()
            .unwrap_or_else(|| self.name.clone());
        slugify(&seed)
    }

    /// Whether two allowlist entries describe the same correspondent.
    ///
    /// Handles are compared in canonical form and in any order, and the display name is ignored —
    /// the operator renames people, and renaming one must not fork their workspace or their
    /// session. Two entries with no handles at all are the same person by name, which is the
    /// friendliest reading of a duplicated row.
    pub fn same_identity(&self, other: &Contact) -> bool {
        if self.handles.is_empty() || other.handles.is_empty() {
            return self.name.trim().eq_ignore_ascii_case(other.name.trim());
        }
        let mut mine: Vec<(String, String)> = self.keys();
        let mut theirs: Vec<(String, String)> = other.keys();
        mine.sort();
        theirs.sort();
        mine == theirs
    }
}

/// Eight hex characters standing for a chat guid, so a group's directory cannot collide with a
/// contact's that happens to slugify the same way.
fn guid_hash(guid: &str) -> String {
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(guid.trim().to_lowercase().as_bytes());
    hasher
        .finalize()
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Do these name the same thread? Apple writes group guids with and without the service prefix
/// depending on which table asked, so either may be a suffix of the other. The length floor is what
/// stops somebody typing `"chat"` and allowlisting every group on the machine.
pub fn same_chat_guid(configured: &str, chat_guid: &str) -> bool {
    let configured = configured.trim();
    let chat_guid = chat_guid.trim();
    if configured.is_empty() || chat_guid.is_empty() {
        return false;
    }
    if configured == chat_guid {
        return true;
    }
    let (short, long) = if configured.len() <= chat_guid.len() {
        (configured, chat_guid)
    } else {
        (chat_guid, configured)
    };
    short.len() >= 8 && long.ends_with(short)
}

/// Eight hex characters standing for one contact's identity: every handle they have, plus their
/// name. Short on purpose — it exists to break a tie in a directory name, not to hide anything.
fn identity_hash(contact: &Contact) -> String {
    use sha1::{Digest, Sha1};
    let mut keys: Vec<String> = contact
        .handles
        .iter()
        .map(|handle| {
            let (kind, value) = handle_key(handle);
            format!("{kind}:{value}")
        })
        .collect();
    keys.sort();
    keys.push(format!("name:{}", contact.name.to_lowercase()));
    let mut hasher = Sha1::new();
    hasher.update(keys.join(",").as_bytes());
    hasher
        .finalize()
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Canonical form of a handle, so `+1 (202) 555-0142` matches `+12025550142`.
///
/// Phone numbers compare on the last ten digits because Messages writes some rows with a country
/// code and some without, depending on how the thread started.
pub fn handle_key(raw: &str) -> (String, String) {
    let text = raw.trim().to_lowercase();
    if text.contains('@') {
        return ("email".into(), text);
    }
    let digits: String = text.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return ("raw".into(), text);
    }
    let tail = if digits.chars().count() > 10 {
        let all: Vec<char> = digits.chars().collect();
        all[all.len() - 10..].iter().collect()
    } else {
        digits.clone()
    };
    ("phone".into(), tail)
}

pub fn slugify(text: &str) -> String {
    let trimmed = if text.trim().is_empty() {
        "contact"
    } else {
        text.trim()
    };
    let cleaned = Regex::new(r"[^a-zA-Z0-9]+")
        .expect("static pattern")
        .replace_all(trimmed, "-")
        .to_lowercase();
    let cut = cleaned.trim_matches('-').to_string();
    if cut.is_empty() {
        "contact".to_string()
    } else {
        cut
    }
}

/// The environment entry a child process needs to find the config the daemon is using, or `None`
/// when the operator set `IBRIDGE_CONFIG` themselves (theirs wins, and the daemon already loaded it
/// to get here).
///
/// A function rather than a side effect in the loader, so the precedence is testable without mutating
/// the environment of a test binary that is running other tests in parallel.
pub fn child_config_env(config: &Config, current: Option<String>) -> Option<(String, String)> {
    if current.is_some_and(|value| !value.trim().is_empty()) {
        return None;
    }
    Some(("IBRIDGE_CONFIG".to_string(), config.path.clone()))
}

/// Read `KEY=VALUE` lines into the environment, without overriding what is already set.
///
/// launchd hands a job a bare environment, so provider keys exported from a shell rc never
/// arrive. A `.env` next to config.json does, and it stays out of git.
pub fn apply_env_file(path: &str) -> Vec<String> {
    let mut loaded = Vec::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return loaded;
    };
    for line in text.lines() {
        let text = line.trim();
        if text.is_empty() || text.starts_with('#') || !text.contains('=') {
            continue;
        }
        let (key, value) = text.split_once('=').unwrap_or_default();
        let key = key.replace("export", "").trim().to_string();
        let value = value
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        if !key.is_empty() && std::env::var(&key).is_err() {
            // Safety: called from main() before any thread exists, which is the only place
            // env mutation is sound.
            unsafe { std::env::set_var(&key, &value) };
            loaded.push(key);
        }
    }
    loaded
}

/// A `{ "tapback": "love", "when": "warm" }` or `{ "tapback": "laugh", "pattern": "^lmao" }` entry.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
pub struct AckRule {
    #[serde(default)]
    pub tapback: String,
    #[serde(default)]
    pub pattern: Option<String>,
    #[serde(default)]
    pub when: Option<String>,
}

/// Typed view over config.json. Unknown keys are kept in [`Config::raw`] and ignored, so an
/// older binary runs a newer file rather than refusing to start.
#[derive(Debug, Clone)]
pub struct Config {
    pub raw: Value,
    pub path: String,

    pub identifier: String,
    pub db_path: String,
    pub poll_seconds: f64,
    pub heartbeat_minutes: f64,
    pub quiet_seconds: f64,
    pub max_messages_per_turn: i64,
    pub start_mode: String,
    /// Hard ceiling on rows read out of `chat.db` for one turn. It is a ceiling, not the window:
    /// [`Self::history_user_messages`] decides what actually reaches the model.
    pub history_lookback: i64,
    /// How many of *their* messages the model sees, most recent first, along with everything the
    /// bridge said in between. `0` turns the history block off.
    ///
    /// The old behaviour — the last eight rows, whatever they were — meant a thread that is mostly
    /// the bridge talking could reach five or six of its own past answers and none of the context
    /// that prompted them. Counting the other side instead bounds the token cost by conversation,
    /// not by row, and keeps the exchange intact.
    pub history_user_messages: i64,
    pub operator_chat: String,
    pub notify_unlisted: bool,

    pub ack_enabled: bool,
    pub ack_method: String,
    pub ack_default: String,
    pub ack_fallback_text: String,
    pub ack_mark_read: bool,
    pub ack_immediate: bool,
    pub ack_rules: Vec<AckRule>,
    pub ack_pick_model: Option<String>,
    pub ack_pick_timeout: f64,
    pub ack_pick_thinking: String,
    /// Tell them what you are about to do, before doing it. Only the model call can answer this
    /// early, so a plan needs `ack.method = "model"`.
    pub plan_enabled: bool,
    pub plan_max_chars: usize,

    pub agent_binary: String,
    pub agent_model: Option<String>,
    pub agent_thinking: Option<String>,
    pub agent_max_turns: i64,
    pub agent_timeout: i64,
    pub work_root: String,
    /// Per-tier ceiling on harness tools, used for any contact that names none of its own.
    pub tier_tools: TierTools,
    pub without_extensions: Vec<String>,
    pub extra_args: Vec<String>,
    pub rules_file: String,

    pub reply_max_chars: usize,
    pub strip_markdown: bool,
    pub no_reply_token: String,
    /// One of [`LINK_POLICIES`].
    pub links: String,
    pub split_token: String,
    /// How many bubbles one answer may become. Anything past the last one is joined into it rather
    /// than dropped: fewer texts, no lost information.
    pub max_bubbles: usize,
    /// Above this many characters the reply is logged as `verbose_reply`, and — unless
    /// [`Config::compress_reply`] is on — it is one cheap call away from being cut.
    pub soft_max_chars: usize,
    /// An answer past `soft_max_chars` gets one more harness call whose only job is to shorten it.
    /// The rewrite is dropped, and the long answer sent, if it is not shorter, is over budget, or
    /// loses a link that was in the original.
    pub compress_reply: bool,
    /// Wall-clock budget for that rewrite. A slow pass costs the thread its rhythm, so the long
    /// answer goes out rather than waiting on a shorter one.
    pub compress_timeout: f64,
    pub failure_text: String,
    pub typing_placeholder: String,
    pub typing_indicator: bool,
    pub typing_interval: f64,

    /// How many turns may run at once. 1 is the old serial loop: one long build holds everybody's
    /// reply hostage until it finishes. 2 means the operator can ask something while a task grinds
    /// and get an answer.
    pub task_concurrency: usize,
    /// Send "still working on it" this often, in minutes. 0 switches the updates off.
    pub task_update_minutes: f64,
    /// …and stop after this many, so a task that never comes back cannot text forever.
    pub task_max_updates: usize,
    /// How many scheduled sends may be pending at once. A reminder is cheap; two hundred is a
    /// different kind of bridge, and usually a bug in whatever is writing them.
    pub schedule_max_active: usize,
    /// What the operator texts to call a task off, whole message, tier=operator only.
    pub stop_words: Vec<String>,
    /// What the requester is told while the operator decides, for the case where the answer was
    /// nothing but the ask marker. Without it the correspondent sees a read receipt and silence.
    pub approval_asking_text: String,
    /// What goes back when a task is called off. Said out loud because silence after "stop" reads
    /// as the bridge ignoring the instruction.
    pub stopped_text: String,

    // -- approvals: a turn asking the operator to widen its tools, once ------
    /// Off by default. Switching it on means a text from somebody on the allowlist can end up with a
    /// wider tool list than their tier gives them — with the operator's explicit yes each time, but
    /// still: a capability that was never configured did not exist before.
    pub approvals_enabled: bool,
    /// The only tool names an approval may ever add. Empty with `enabled` is a config error: an
    /// operator who turns this on without naming what may be granted has not agreed to anything.
    pub approval_grant_ceiling: Vec<String>,
    /// How long the operator has to answer. Long enough to be asked at dinner, short enough that a
    /// request is not still live next week.
    pub approval_expire_seconds: f64,
    /// How many requests may be open at once, across everybody. A chatty harness should fill a log,
    /// not the operator's phone.
    pub approval_max_open: usize,
    /// …and per person. One thread asking for five different things is one thread asking twice.
    pub approval_max_open_per_contact: usize,
    /// Ceiling on the notification's length, in characters, because it is a text message.
    pub approval_notify_max_chars: usize,
    /// What the correspondent is told when the operator says no.
    pub approval_denied_text: String,
    /// …and when nobody answered.
    pub approval_expired_text: String,
    /// Name the refused tools in that message. Useful for the requester ("so I could have had
    /// `read`?"), and it tells a stranger which ceilings exist.
    pub approval_name_tools_in_refusal: bool,

    pub max_replies_per_hour: i64,
    pub min_seconds_between_turns: f64,
    pub takeover_pause_seconds: f64,
    pub pause_operator_thread: bool,
    pub unlisted_notice_seconds: f64,
    pub max_attachment_bytes: i64,
    /// Let an answer bring a file with it. The path has to be inside the thread's own workspace, so
    /// switching this off is about not wanting files to leave the machine at all.
    pub outbound_files: bool,
    /// How many files one answer may attach. Two is a chart and its CSV; twenty is somebody's home
    /// directory arriving in a group thread.
    pub max_outbound_files: usize,

    pub log_dir: String,
    pub state_dir: String,
    /// Events below this are not written at all.
    pub log_level: String,
    /// Roll `bridge.jsonl` once it passes this many bytes. 0 never rolls.
    pub log_max_bytes: u64,
    /// Delete rolled logs older than this. 0 keeps them until `log_keep_files` says otherwise.
    pub log_keep_days: i64,
    /// Hard ceiling on rolled copies kept, whatever their age, so the cap is a number and not a
    /// guess about how fast the bridge writes.
    pub log_keep_files: usize,

    pub applescript_dir: String,
    pub reaction_binary: String,
    /// The AppleScript interpreter. A test points this at something that does not exist rather
    /// than depending on a global "do not shell out" flag.
    pub osascript: String,
    /// The .app bundle the LaunchAgent runs, i.e. the thing macOS grants permissions to.
    pub app_bundle: String,

    pub contacts: Vec<Contact>,
    /// Group threads the bridge may speak in, and what counts as addressing it there.
    pub groups: Vec<Group>,
}

/// Lenient lookups over a JSON object. A wrong type reads as "absent" and takes the default,
/// which is what the Python `raw.get(key, default)` did; nonsense that matters is caught in
/// [`Config::validate`] rather than silently becoming a default.
trait Lookup {
    fn obj(&self, key: &str) -> Value;
    fn str_or(&self, key: &str, default: &str) -> String;
    fn opt_str(&self, key: &str) -> Option<String>;
    fn f64_or(&self, key: &str, default: f64) -> f64;
    fn i64_or(&self, key: &str, default: i64) -> i64;
    fn bool_or(&self, key: &str, default: bool) -> bool;
    fn list(&self, key: &str) -> Vec<Value>;
}

impl Lookup for Value {
    fn obj(&self, key: &str) -> Value {
        self.get(key)
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()))
    }

    fn str_or(&self, key: &str, default: &str) -> String {
        match self.get(key) {
            Some(Value::String(text)) if !text.is_empty() => text.clone(),
            Some(Value::String(_)) => default.to_string(),
            Some(Value::Null) | None => default.to_string(),
            Some(other) => other.to_string(),
        }
    }

    fn opt_str(&self, key: &str) -> Option<String> {
        match self.get(key) {
            Some(Value::String(text)) if !text.trim().is_empty() => Some(text.trim().to_string()),
            Some(Value::Null) | None => None,
            Some(other) if other.is_number() => Some(other.to_string()),
            _ => None,
        }
    }

    fn f64_or(&self, key: &str, default: f64) -> f64 {
        match self.get(key) {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
            Some(Value::String(text)) => text.trim().parse().unwrap_or(default),
            _ => default,
        }
    }

    fn i64_or(&self, key: &str, default: i64) -> i64 {
        match self.get(key) {
            Some(Value::Number(n)) => n.as_i64().unwrap_or(default),
            Some(Value::String(text)) => text.trim().parse().unwrap_or(default),
            _ => default,
        }
    }

    fn bool_or(&self, key: &str, default: bool) -> bool {
        match self.get(key) {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => {
                matches!(text.trim().to_lowercase().as_str(), "1" | "true" | "yes")
            }
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
            _ => default,
        }
    }

    fn list(&self, key: &str) -> Vec<Value> {
        self.get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }
}

impl Config {
    /// Load and validate. `path` of `None` uses [`default_path`].
    pub fn load(path: Option<&str>) -> Result<Config> {
        let chosen = paths::expand(&path.map(str::to_string).unwrap_or_else(default_path));
        if !Path::new(&chosen).is_file() {
            return Err(Error::Config(format!("no config at {chosen}")));
        }
        let text = std::fs::read_to_string(&chosen)?;
        let raw: Value = serde_json::from_str(&text)
            .map_err(|exc| Error::Config(format!("{chosen} is not valid JSON: {exc}")))?;
        if !raw.is_object() {
            return Err(Error::Config(format!(
                "{chosen} must contain a JSON object"
            )));
        }
        Config::from_value(raw, chosen)
    }

    pub fn from_value(raw: Value, path: String) -> Result<Config> {
        let base = Path::new(&path)
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let expand = |value: &str| paths::expand_in(value, &base);

        // Support files default to the per-user location launchd can reach, not to the current
        // directory: a daemon started from `/` would otherwise scatter logs beside itself.
        let support = paths::expand(&format!(
            "~/Library/Application Support/{}",
            app_support_name(&raw)
        ));
        let logs = raw.obj("logging");
        // Logs default to scratch space and are rolled and deleted; see `logging.rs`. State is the
        // opposite — losing the watermarks re-sends old answers — so it keeps its own home under
        // Application Support and is deliberately *not* derived from the log directory. Deriving it
        // meant that moving the logs to a cheaper place would have moved the watermarks there too.
        let default_log_dir = paths::default_log_root(&app_support_name(&raw))
            .to_string_lossy()
            .to_string();
        let log_dir = expand(&logs.str_or("dir", &default_log_dir));
        let default_state_dir = format!("{support}/state");
        let state_dir = expand(&logs.str_or("state_dir", &default_state_dir));

        let agent = raw.obj("agent");
        let task = raw.obj("task");
        let approvals = raw.obj("approvals");
        let media = raw.obj("media");
        let helpers = raw.obj("helpers");
        let root = paths::install_root();
        let rules_value = agent.str_or("rules_file", "rules/operator.example.md");
        let rules_file = if Path::new(&rules_value).is_absolute() {
            rules_value.clone()
        } else {
            expand(&rules_value)
        };
        let reaction_binary = std::env::var("IBRIDGE_REACT_BIN").unwrap_or_else(|_| {
            helpers.str_or(
                "reaction_binary",
                &root.join("bin").join("ibreact").to_string_lossy(),
            )
        });

        let ack = raw.obj("ack");
        let reply = raw.obj("reply");
        let limits = raw.obj("limits");

        let mut contacts: Vec<Contact> = Vec::new();
        for (index, entry) in raw.list("contacts").into_iter().enumerate() {
            let Some(object) = entry.as_object() else {
                return Err(Error::Config(format!(
                    "contacts[{index}] must be an object"
                )));
            };
            let handles: Vec<String> = object
                .get("handles")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .map(|v| v.to_string().trim_matches('"').to_string())
                        .collect()
                })
                .unwrap_or_default();
            if handles.is_empty() {
                return Err(Error::Config(format!(
                    "contacts[{index}] needs a non-empty handles list"
                )));
            }
            let tier = object
                .get("tier")
                .and_then(Value::as_str)
                .unwrap_or("trusted")
                .to_string();
            if !TIERS.contains(&tier.as_str()) {
                return Err(Error::Config(format!(
                    "contacts[{index}] tier '{tier}' must be one of {}",
                    TIERS.join(", ")
                )));
            }
            let tools = match object.get("tools") {
                None | Some(Value::Null) => None,
                Some(Value::Array(rows)) if !rows.is_empty() => Some(
                    rows.iter()
                        .map(|v| v.to_string().trim_matches('"').to_string())
                        .collect(),
                ),
                Some(Value::Array(_)) => {
                    return Err(Error::Config(format!(
                        "contacts[{index}] tools must be null or a non-empty list"
                    )));
                }
                Some(_) => {
                    return Err(Error::Config(format!(
                        "contacts[{index}] tools must be null or a list"
                    )));
                }
            };
            let max_turns = match object.get("max_turns") {
                Some(Value::Number(n)) => n.as_i64().filter(|v| *v != 0),
                _ => None,
            };
            contacts.push(Contact {
                name: object
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| handles[0].clone()),
                handles,
                tier,
                enabled: object
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                tools,
                max_turns,
                note: object
                    .get("note")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                chat_guids: object
                    .get("chat_guids")
                    .and_then(Value::as_array)
                    .map(|rows| {
                        rows.iter()
                            .map(|v| v.to_string().trim_matches('"').to_string())
                            .collect()
                    })
                    .unwrap_or_default(),
                // Stamped per turn by the loop, never read from config.
                group_chat: String::new(),
            });
        }

        let config = Config {
            raw: raw.clone(),
            path: path.clone(),
            identifier: raw.str_or("identifier", "local.imessage-bridge"),
            db_path: expand(&raw.str_or("chat_database", "~/Library/Messages/chat.db")),
            poll_seconds: raw.f64_or("poll_seconds", 2.0),
            heartbeat_minutes: raw.f64_or("heartbeat_minutes", 15.0),
            quiet_seconds: raw.f64_or("quiet_seconds", 4.0),
            max_messages_per_turn: raw.i64_or("max_messages_per_turn", 10),
            start_mode: raw.str_or("start_mode", "new_only"),
            history_lookback: raw.i64_or("history_lookback_messages", 40),
            history_user_messages: raw.i64_or("history_user_messages", 5),
            operator_chat: raw.str_or("operator_chat", ""),
            notify_unlisted: raw.bool_or("notify_unlisted", true),

            ack_enabled: ack.bool_or("enabled", true),
            ack_method: ack.str_or("method", "tapback"),
            ack_default: ack.str_or("default_tapback", "like"),
            ack_fallback_text: ack.str_or("fallback_text", ""),
            ack_mark_read: ack.bool_or("mark_read", true),
            ack_immediate: ack.bool_or("immediate", true),
            ack_rules: ack
                .list("rules")
                .into_iter()
                .filter_map(|entry| serde_json::from_value::<AckRule>(entry).ok())
                .collect(),
            // With method=model the reaction is a decision rather than a regex read: one no-tools
            // harness call that costs a few seconds and nothing else. These bound that call so a
            // slow local model cannot hold the poll loop hostage before a reply is even started.
            ack_pick_model: ack.opt_str("pick_model"),
            ack_pick_timeout: ack.f64_or("pick_timeout_seconds", 30.0),
            ack_pick_thinking: ack.str_or("pick_thinking", "off"),
            plan_enabled: ack.bool_or("plan", true),
            plan_max_chars: ack.i64_or("plan_max_chars", 120).max(0) as usize,

            agent_binary: agent.str_or("binary", "tau"),
            agent_model: agent.opt_str("model"),
            agent_thinking: agent.opt_str("thinking"),
            agent_max_turns: agent.i64_or("max_turns", 24),
            agent_timeout: agent.i64_or("timeout_seconds", 86_400),
            work_root: expand(
                &agent.str_or("work_root", &paths::default_work_root().to_string_lossy()),
            ),
            tier_tools: parse_tier_tools(&agent)?,
            without_extensions: agent
                .list("without_extensions")
                .into_iter()
                .map(|v| v.to_string().trim_matches('"').to_string())
                .collect(),
            extra_args: agent
                .list("extra_args")
                .into_iter()
                .map(|v| v.to_string().trim_matches('"').to_string())
                .collect(),
            rules_file,

            reply_max_chars: reply.i64_or("max_chars", 1200).max(0) as usize,
            strip_markdown: reply.bool_or("strip_markdown", true),
            no_reply_token: reply.str_or("no_reply_token", "NO_REPLY"),
            links: reply.str_or("links", "url_only"),
            split_token: reply.str_or("split_token", ""),
            max_bubbles: reply.i64_or("max_bubbles", 2).clamp(1, 10) as usize,
            soft_max_chars: reply.i64_or("soft_max_chars", 220).max(0) as usize,
            compress_reply: reply.bool_or("compress", true),
            compress_timeout: reply.f64_or("compress_timeout_seconds", 20.0),
            failure_text: reply.str_or(
                "failure_text",
                "Something broke on my end. Try again in a minute.",
            ),
            typing_placeholder: reply.str_or("typing_placeholder", ""),
            // The real three-dot bubble. It has no API: it is a side effect of keystrokes landing
            // in the composer, so holding it up for a long turn means pulsing them while the
            // harness works. Off by default — each pulse takes the keyboard focus for a moment.
            typing_indicator: reply.bool_or("typing_indicator", false),
            typing_interval: reply.f64_or("typing_interval_seconds", 2.5),

            approvals_enabled: approvals.bool_or("enabled", false),
            approval_grant_ceiling: approvals
                .list("grant")
                .into_iter()
                .filter_map(|entry| entry.as_str().map(str::to_string))
                .collect(),
            approval_expire_seconds: approvals
                .f64_or("expire_seconds", 1800.0)
                .clamp(60.0, 86_400.0),
            approval_max_open: approvals.i64_or("max_open", 5).clamp(1, 25) as usize,
            approval_max_open_per_contact: approvals.i64_or("max_per_contact", 2).clamp(1, 10)
                as usize,
            approval_notify_max_chars: approvals.i64_or("notify_max_chars", 480).clamp(120, 3000)
                as usize,
            approval_denied_text: approvals.str_or(
                "denied_text",
                "The operator said no to that, so I did not do it.",
            ),
            approval_expired_text: approvals.str_or(
                "expired_text",
                "That needed an OK from the operator and nobody answered in time.",
            ),
            approval_name_tools_in_refusal: approvals.bool_or("name_tools_in_refusal", false),
            approval_asking_text: approvals.str_or(
                "asking_text",
                "I have to ask the operator before I can do that. I will pick it up if they say yes.",
            ),

            task_concurrency: task.i64_or("concurrency", 2).clamp(1, 4) as usize,
            schedule_max_active: task.i64_or("max_scheduled", 25).clamp(1, 200) as usize,
            task_update_minutes: task.f64_or("update_minutes", 120.0),
            task_max_updates: task.i64_or("max_updates", 6).max(0) as usize,
            stopped_text: task.str_or(
                "stopped_text",
                "Stopped. Nothing else is coming on that one.",
            ),
            // An absent key means the defaults; an explicit `[]` means the operator does not want a
            // task to be callable-off by text. Reading those two as the same thing would ignore
            // whichever one they meant.
            stop_words: match task.get("stop_words").and_then(Value::as_array) {
                Some(rows) => rows
                    .iter()
                    .filter_map(|row| row.as_str().map(str::to_string))
                    .collect(),
                None => DEFAULT_STOP_WORDS
                    .iter()
                    .map(|word| word.to_string())
                    .collect(),
            },

            max_replies_per_hour: limits.i64_or("max_replies_per_hour", 40),
            min_seconds_between_turns: limits.f64_or("min_seconds_between_turns", 3.0),
            takeover_pause_seconds: limits.f64_or("takeover_pause_minutes", 20.0) * 60.0,
            pause_operator_thread: limits.bool_or("pause_operator_thread", false),
            unlisted_notice_seconds: limits.f64_or("unlisted_notice_minutes", 60.0) * 60.0,
            max_attachment_bytes: limits.i64_or("max_attachment_mb", 12) * 1024 * 1024,
            outbound_files: media.bool_or("outbound", true),
            max_outbound_files: media.i64_or("max_per_turn", 2).clamp(1, 5) as usize,

            log_dir,
            state_dir,
            log_level: logs.str_or("level", "info"),
            // Read strictly, because `i64_or` would turn 0.5 into 0 and 0 means "never roll" — a
            // config that says half a megabyte silently disabling the cap is the kind of surprise
            // this whole module exists to avoid.
            log_max_bytes: match logs.get("max_mb") {
                None | Some(Value::Null) => 2 * 1024 * 1024,
                Some(value) => {
                    let mb = value.as_i64().filter(|n| *n == 0 || *n >= 1).ok_or_else(|| {
                        Error::Config(
                            "logging.max_mb must be 0 (never roll on size) or a whole number of                              megabytes of 1 or more"
                            .to_string(),
                        )
                    })?;
                    mb as u64 * 1024 * 1024
                }
            },
            log_keep_days: logs.i64_or("keep_days", 7),
            log_keep_files: logs.i64_or("keep_files", 2).clamp(0, 24) as usize,

            applescript_dir: expand(&helpers.str_or(
                "applescript_dir",
                &root.join("applescript").to_string_lossy(),
            )),
            reaction_binary,
            app_bundle: expand(&helpers.str_or("app_bundle", "~/Applications/iMessage Bridge.app")),
            osascript: helpers.str_or("osascript", "/usr/bin/osascript"),

            contacts,
            groups: parse_groups(&raw)?,
        };
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        require(
            self.poll_seconds >= 0.2,
            "poll_seconds must be at least 0.2",
        )?;
        require(
            self.quiet_seconds >= 0.0,
            "quiet_seconds cannot be negative",
        )?;
        require(
            self.history_user_messages >= 0,
            "history_user_messages cannot be negative",
        )?;
        require(
            self.history_lookback >= 0,
            "history_lookback_messages cannot be negative",
        )?;
        require(
            self.max_messages_per_turn >= 1,
            "max_messages_per_turn must be at least 1",
        )?;
        require(
            START_MODES.contains(&self.start_mode.as_str()),
            "start_mode must be new_only or catch_up",
        )?;
        require(
            ACK_METHODS.contains(&self.ack_method.as_str()),
            &format!("ack.method must be one of {}", ACK_METHODS.join(", ")),
        )?;
        require(
            self.reply_max_chars >= 40,
            "reply.max_chars must be at least 40",
        )?;
        require(
            LINK_POLICIES.contains(&self.links.as_str()),
            &format!("reply.links must be one of {}", LINK_POLICIES.join(", ")),
        )?;
        // Approvals widen a tool list by text message, so the config has to be unambiguous about what
        // it may widen to. Turning the feature on with nothing grantable would mean every ask is
        // refused forever, which looks from the outside like a bridge that ignores requests.
        if self.approvals_enabled {
            require(
                !self.approval_grant_ceiling.is_empty(),
                "approvals.enabled is true but approvals.grant is empty, so no request could ever be \
                 granted. Name the tool an operator may approve (`[\"bash\"]`), or set \
                 approvals.enabled to false.",
            )?;
            // One definition of "tool-shaped name", shared with the parser that reads an ask line:
            // the config must not accept a name the ask grammar would reject, or a grantable tool
            // could be listed that no turn can ever ask for.
            for name in &self.approval_grant_ceiling {
                require(
                    crate::approval::is_tool_name(name),
                    &format!(
                        "approvals.grant entry {name:?} is not a tool name (lowercase letters, \
                         digits, `-` or `_`)"
                    ),
                )?;
            }
            require(
                self.operator_contact().is_some(),
                "approvals.enabled needs an operator contact to ask. Add one with \"tier\": \
                 \"operator\".",
            )?;
        }

        require(
            self.agent_timeout == 0 || self.agent_timeout >= 15,
            "agent.timeout_seconds must be 0 (never time out) or at least 15",
        )?;
        if matches!(self.ack_method.as_str(), "tapback" | "model") {
            require(
                TAPBACKS.contains(&self.ack_default.as_str()),
                &format!(
                    "ack.default_tapback '{}' is not a tapback",
                    self.ack_default
                ),
            )?;
        }
        require(
            self.compress_timeout >= 2.0,
            "reply.compress_timeout_seconds must be at least 2 seconds",
        )?;
        require(
            self.ack_pick_timeout >= 2.0,
            "ack.pick_timeout_seconds must be at least 2",
        )?;
        require(
            self.plan_max_chars >= 20,
            "ack.plan_max_chars must be at least 20 characters",
        )?;
        require(
            crate::logging::LEVELS.contains(&self.log_level.as_str()),
            &format!(
                "logging.level must be one of {}",
                crate::logging::LEVELS.join(", ")
            ),
        )?;
        require(
            self.log_keep_days >= 0,
            "logging.keep_days cannot be negative; 0 keeps rolled logs until the file cap",
        )?;
        require(
            self.task_update_minutes == 0.0 || self.task_update_minutes >= 5.0,
            "task.update_minutes must be 0 (no updates) or at least 5 minutes; more often than \
             that is not a progress update, it is spam",
        )?;
        require(
            self.typing_interval >= 0.5,
            "reply.typing_interval_seconds must be at least 0.5",
        )?;
        require(
            self.identifier.contains('.')
                && !self
                    .identifier
                    .chars()
                    .any(|c| c.is_whitespace() || c == '/'),
            "identifier must look like a reverse-DNS id, e.g. com.example.imessage-bridge",
        )?;
        // Every file the harness writes is meant to land under one root, one directory deep per
        // contact. Pointing that root at `/` or at the home directory would put a stranger's
        // "please tidy my downloads folder" in the middle of everything, and the per-thread
        // isolation is worth nothing if the threads share a parent with the rest of the machine.
        let root = Path::new(&self.work_root);
        require(
            root.is_absolute() && root.parent().is_some(),
            "agent.work_root must be an absolute directory",
        )?;
        require(
            root != Path::new("/") && root != paths::home().as_path(),
            "agent.work_root must be a directory of the bridge's own, not / or your home \
             directory; e.g. $TMPDIR/iMessageBridge/work",
        )?;
        Ok(())
    }

    // -- allowlist ---------------------------------------------------------

    /// The tool list to hand the harness for one contact: what the contact names, or the ceiling
    /// configured for their tier. `None` means no `--tools` flag is passed and the harness decides.
    pub fn tools_for(&self, contact: &Contact) -> Option<Vec<String>> {
        match &contact.tools {
            Some(tools) => Some(tools.clone()),
            None => self
                .tier_tools
                .for_tier(&contact.tier)
                .map(|names| names.to_vec()),
        }
    }

    /// The directory name a contact's work lives in, and therefore which Tau session it is.
    ///
    /// Normally [`Contact::slug`]. Two handles that slugify alike — `+15551234567` and
    /// `15551234567`, or `pal@example.com` and `pal.example.com` — would land two correspondents in
    /// one directory, which because Tau keys a session to its directory means two people talking
    /// into one conversation and one person's downloaded files sitting in the other's workspace.
    /// When that happens both get a short hash of their own identity appended; when the slug is
    /// unique nothing is renamed, so adding a contact cannot reshuffle the threads that already
    /// have history on disk.
    pub fn workspace_key(&self, contact: &Contact) -> String {
        if contact.in_group() {
            // One directory per group thread, whatever the turn's tier or which member spoke. People in
            // a group are talking to one assistant with one memory, not to a separate clone per
            // speaker; hashing the *thread* rather than the contact is what makes that true.
            let slug = slugify(&contact.group_chat);
            return format!("group-{slug}-{}", guid_hash(&contact.group_chat));
        }
        let slug = contact.slug();
        let clashes = self
            .contacts
            .iter()
            .any(|other| other.slug() == slug && !other.same_identity(contact));
        if clashes {
            format!("{slug}-{}", identity_hash(contact))
        } else {
            slug
        }
    }

    /// The allowlisted group this chat belongs to, if any. Disabled groups are not returned, and
    /// such a thread is then treated exactly like an unknown one: logged, never answered.
    pub fn group_for(&self, chat_guid: &str) -> Option<&Group> {
        self.groups
            .iter()
            .find(|group| group.matches_chat(chat_guid))
    }

    /// Every group chat guid this config knows about, for `bridge chats` to mark the ones already
    /// allowlisted.
    pub fn group_chats(&self) -> Vec<String> {
        self.groups
            .iter()
            .flat_map(|group| group.chat_guids.iter().cloned())
            .collect()
    }

    /// The contacts whose work lives in `dir`, for `bridge workspace`.
    pub fn contact_for_workspace(&self, dir: &str) -> Option<&Contact> {
        self.contacts
            .iter()
            .find(|contact| self.workspace_key(contact) == dir)
    }

    pub fn contact_for(&self, handle: &str, chat_guid: &str) -> Option<&Contact> {
        self.contacts.iter().find(|contact| {
            contact.matches(handle) || (!chat_guid.is_empty() && contact.matches_chat(chat_guid))
        })
    }

    /// Same match with the chat left out, for CLI arguments that are only ever a handle.
    pub fn contact_by_handle(&self, handle: &str) -> Option<&Contact> {
        self.contact_for(handle, "")
    }

    pub fn operator_contact(&self) -> Option<&Contact> {
        self.contacts
            .iter()
            .find(|contact| contact.enabled && contact.tier == "operator")
    }

    /// Can the state directory be created and written? A schedule that only this process can see is
    /// worse than an error now: the daemon reads `state.json` on its next poll, and if it cannot get
    /// to the same file, the reminder will simply never arrive.
    /// Where this config's `state.json` lives — the file the daemon and every `bridge` subcommand
    /// share. Rehearsals get their own so a dry run can never move a live watermark.
    pub fn state_path(&self, rehearsal: bool) -> String {
        Path::new(&self.state_dir)
            .join(if rehearsal {
                "dry-run.json"
            } else {
                "state.json"
            })
            .to_string_lossy()
            .into_owned()
    }

    pub fn state_dir_is_writable(&self) -> bool {
        if std::fs::create_dir_all(&self.state_dir).is_err() {
            return false;
        }
        let probe = Path::new(&self.state_dir).join(".write");
        std::fs::write(&probe, "x")
            .and_then(|_| std::fs::remove_file(&probe))
            .is_ok()
    }

    /// Where to send notices. Falls back to the operator's own 1:1 chat guid.
    pub fn operator_chat_guids(&self) -> Vec<String> {
        if let Some(contact) = self.operator_contact() {
            if !contact.chat_guids.is_empty() {
                return contact.chat_guids.clone();
            }
            if let Some(handle) = contact.handles.first() {
                return vec![format!(";-;{handle}")];
            }
            return Vec::new();
        }
        if !self.operator_chat.is_empty() {
            return vec![self.operator_chat.clone()];
        }
        Vec::new()
    }

    /// The `.env` beside config.json, if any.
    pub fn env_file(&self) -> String {
        Path::new(&self.path)
            .parent()
            .map(|p| p.join(".env"))
            .unwrap_or_else(|| PathBuf::from(".env"))
            .to_string_lossy()
            .into_owned()
    }
}

fn require(condition: bool, message: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(Error::Config(message.to_string()))
    }
}

/// The Application Support folder this install keeps its state in. Derived from the identifier
/// rather than hard-coded, so two bridges on one Mac do not share a state file.
fn app_support_name(raw: &Value) -> String {
    let identifier = raw.str_or("identifier", "local.imessage-bridge");
    let last = identifier.rsplit('.').next().unwrap_or("imessageBridge");
    let cleaned: String = last
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let mut chars = cleaned.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => "iMessageBridge".to_string(),
    }
}

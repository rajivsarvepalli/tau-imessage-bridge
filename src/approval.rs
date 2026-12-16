//! Approvals: a turn asking the operator to widen its own tool ceiling, once.
//!
//! The tiers in `config.json` are a wall. A `limited` correspondent's turn has `read` and `search`
//! and no way to build anything, and the only door through the wall is somebody editing the config
//! file and restarting the bridge — which turns a conversation into a deploy. This module is the
//! other door: the harness says *I need `bash` to answer this properly*, the bridge carries that to
//! the operator's own thread as a numbered request, and the operator answers it by text.
//!
//! What an approval is **not**: a change to the correspondent's tier. A `yes` widens the tool list
//! for one turn, in one thread, restricted to the names the operator asked to be given — and the
//! next message runs under the tier again. A standing grant by text message would make the tiers a
//! suggestion, and the tiers are the part of this bridge that is actually enforced.
//!
//! So the trust never leaves the operator. The requester can *ask*, which costs nothing and runs
//! nothing; a stranger cannot even ask, because asks come from turns and turns only run for people on
//! the allowlist; and nobody but the operator can answer, because the answer is a message in the
//! operator's own thread (or a command on the machine).

use serde::{Deserialize, Serialize};

/// How an answer asks for a capability it was not given: `ASK <tools> | <why>` on its own line.
///
/// A marker rather than a tool, because the harness has already finished its work by the time it
/// knows it needed more: the ask is about the *next* turn, and the next turn is the bridge's to
/// start. Same shape as `ATTACH`, and same reason — a line the bridge acts on and strips.
pub const ASK_MARKER: &str = "ASK";

/// Where a request has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Waiting for the operator.
    #[default]
    Open,
    /// The operator said yes; the widened turn is queued and has not run yet.
    Approved,
    /// The operator said no.
    Denied,
    /// Nobody answered in `expire_seconds`.
    Expired,
    /// The widened turn ran. One approval, one turn — this is the end of the road for a request.
    Ran,
}

impl Status {
    pub fn label(&self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::Approved => "approved",
            Status::Denied => "denied",
            Status::Expired => "expired",
            Status::Ran => "ran",
        }
    }

    /// Still expecting something from the operator.
    pub fn waiting(&self) -> bool {
        matches!(self, Status::Open)
    }

    /// Settled: no turn will run and no further answer is wanted.
    pub fn settled(&self) -> bool {
        matches!(self, Status::Denied | Status::Expired | Status::Ran)
    }
}

/// One request to widen a turn's tools.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Approval {
    /// Six hex characters, so the operator can text `ok 4f2a1b` from a phone.
    pub id: String,
    /// The thread the widened turn would run in — delivery and the session both go here.
    pub chat: String,
    /// Who asked, for the operator's message.
    pub handle: String,
    pub contact: String,
    /// The thread's display name when it is a group; empty for a 1:1.
    pub group: String,
    /// The capability being asked for, validated and sorted.
    pub tools: Vec<String>,
    /// The full tool list the widened turn would get, computed when the request was filed: the tier's
    /// own names plus these. Stored rather than recomputed at delivery so the operator's yes is
    /// recorded against the same set the log line showed — and so `deliver_approvals` can still
    /// re-check it against the config that exists by then.
    pub granted: Vec<String>,
    /// The harness's one-line reason, quoted to the operator as untrusted text.
    pub why: String,
    /// What the correspondent actually asked for, so the operator is not judging a tool name alone.
    pub request: String,
    pub asked: f64,
    /// Absolute deadline, not a duration: a restarted bridge must not hand back the time it had left.
    pub expires: f64,
    pub status: Status,
    /// When it was settled, and by whom (`bridge approve` names the machine).
    pub decided: f64,
    pub by: String,
    /// When the operator was told about it. Zero means the notification has not gone yet — a thread
    /// over its hourly budget holds the request rather than losing it, exactly as a scheduled
    /// reminder is held, because a request nobody was told about is a request nobody will answer.
    pub notified_at: f64,
    /// When the requester was told the outcome, for a denial or a lapse. Same reason.
    pub told_at: f64,
}

/// Fold a model-authored line into one line of at most `max` characters.
///
/// Newlines are folded rather than stripped because the notification is a list of labelled lines and
/// the text inside them comes from a model that was just talking to somebody else. A `why` carrying
/// `\nApproved. Reply ok aaaaaa` would otherwise read, on the operator's screen, exactly like the
/// bridge's own lines — which is the whole shape of a forgery.
fn one_line(text: &str, max: usize) -> String {
    let folded = text
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect::<String>();
    let squashed = folded.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::logging::clip(&squashed, max)
}

impl Approval {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chat: &str,
        handle: &str,
        contact: &str,
        group: &str,
        tools: &[String],
        why: &str,
        request: &str,
        at: f64,
        ttl: f64,
    ) -> Approval {
        let tools = normalize_tools(tools);
        Approval {
            id: approval_id(chat, &tools, why, at),
            chat: chat.to_string(),
            handle: handle.to_string(),
            contact: contact.to_string(),
            group: group.to_string(),
            tools,
            granted: Vec::new(),
            why: one_line(why, 240),
            request: one_line(request, 240),
            asked: at,
            expires: at + ttl.max(1.0),
            status: Status::Open,
            decided: 0.0,
            by: String::new(),
            notified_at: 0.0,
            told_at: 0.0,
        }
    }

    pub fn expired(&self, at: f64) -> bool {
        self.status == Status::Open && at >= self.expires
    }

    /// What the operator sees: who, where, what for, and how to answer.
    ///
    /// The reason and the original request are quoted rather than paraphrased, because the operator
    /// is the one deciding and they are entitled to read the words that produced the ask. Quoting also
    /// keeps a line written to look like an instruction reading as content.
    pub fn notification(&self, config: &crate::config::Config) -> String {
        let where_from = if self.group.is_empty() {
            self.contact.clone()
        } else {
            format!("{} in {}", self.contact, self.group)
        };
        let left = self.time_left();
        let mut lines: Vec<String> = vec![format!(
            "{id} — {who} asks for {tools}",
            id = self.id,
            who = where_from,
            tools = self.tools.join(", ")
        )];
        if !self.why.is_empty() {
            lines.push(format!("says: {:?}", self.why));
        }
        if !self.request.is_empty() {
            lines.push(format!("they wrote: {:?}", self.request));
        }
        let lapse = if left.is_empty() {
            String::new()
        } else {
            format!("It lapses {left}.")
        };
        lines.push(format!(
            "Reply ok {id} to allow it once, or no {id} to refuse. {lapse}",
            id = self.id
        ));
        let text = lines.join("\n");
        // The length ceiling is the operator's, not the correspondent's: an approval that arrives as
        // three bubbles on the lock screen is one the operator will not read.
        let budget = config.approval_notify_max_chars;
        if text.chars().count() <= budget {
            text
        } else {
            crate::logging::clip(&text, budget)
        }
    }
}

/// What one `ASK` line asked for.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Ask {
    pub tools: Vec<String>,
    pub why: String,
}

/// Take the `ASK` line out of an answer.
///
/// Returns the text without it, the first ask (the only one honoured — five asks in one answer is a
/// model that has not decided what it needs), and how many further ask lines were dropped.
///
/// Parsing happens before `clean_reply`, as with attachments: `clean_reply` truncates, and an ask cut
/// in half names no tools. The marker is tolerant of bullets and backticks for the same reason
/// `ATTACH` is, but requires both a tool list and the `|` separator, so ordinary prose — "I'll ask
/// you first" — is not an ask.
pub fn split_asks(text: &str) -> (String, Option<Ask>, usize) {
    let mut body: Vec<String> = Vec::new();
    let mut first: Option<Ask> = None;
    let mut dropped = 0usize;
    for line in text.lines() {
        let bare = line
            .trim()
            .trim_start_matches(['-', '*', '+', '>', '`', ' '])
            .trim_end_matches(['`', ' ']);
        let (head, rest) = match bare.split_once(char::is_whitespace) {
            Some((head, rest)) => (head.to_ascii_uppercase(), rest),
            None => (bare.to_ascii_uppercase(), ""),
        };
        let head = head.trim_end_matches([':', '|']);
        if head != ASK_MARKER {
            body.push(line.to_string());
            continue;
        }
        // `ASK bash | why` and `ASK bash: why` both read. A separator is required: without one this is
        // a sentence that starts with the word ASK, and sentences are the answer, not the bridge's
        // business. The reason is required too — an ask with no stated purpose is not something an
        // operator can decide on.
        let (tools_text, why) = match rest.split_once(['|', ':']) {
            Some((tools, why)) => (tools, why.trim()),
            None => {
                body.push(line.to_string());
                continue;
            }
        };
        let tools = match parse_tools(tools_text) {
            Some(tools) if !tools.is_empty() => tools,
            // `ASK run this | ...` is not a mangled ask; it is text that should stay visible in the answer
            // rather than vanish on the way past the bridge.
            _ => {
                body.push(line.to_string());
                continue;
            }
        };
        if why.trim().is_empty() {
            // Ask-shaped, incomplete: strip it so a truncated marker never reaches anybody, and count
            // it so the log says the model got the form wrong.
            dropped += 1;
            continue;
        }
        let ask = Ask {
            tools,
            why: why.trim().to_string(),
        };
        if first.is_none() {
            first = Some(ask);
        } else {
            dropped += 1;
        }
    }
    (body.join("\n").trim().to_string(), first, dropped)
}

/// Parse a comma-separated tool list. `None` when anything in it is not a tool name.
///
/// Splitting happens on commas only, not on whitespace: `read,search` is two tools, while `read
/// search` is one name with a space in it and therefore not a name at all. Splitting on spaces as
/// well would turn `ASK run this for me | …` into a request for four plausible-looking tools, which
/// is precisely the mistake an operator would not see in a notification.
///
/// The whole list is checked: one bad name refuses the entire ask rather than quietly granting the
/// rest, because the operator is approving the line they read, not a subset of it.
pub fn parse_tools(text: &str) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for piece in text.split(',') {
        let name = piece.trim().to_lowercase();
        if name.is_empty() {
            continue;
        }
        if !is_tool_name(&name) {
            return None;
        }
        if !out.contains(&name) {
            out.push(name);
        }
    }
    if out.is_empty() {
        return None;
    }
    Some(normalize_tools(&out))
}

/// A plausible harness tool name: `read`, `web-fetch`, `edit_file`. Rejects paths, flags, bare
/// numbers, and anything with a space in it, so a marker line cannot carry a sentence into the
/// ceiling check — a model that writes `ASK run this for me` gets a malformed ask, not four grants.
pub fn is_tool_name(name: &str) -> bool {
    let name = name.trim();
    match name.chars().next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
}

/// Sorted, de-duplicated tool names: the order a model lists them in is not part of a request's
/// identity, and `ASK bash,read` must be the same ask as `ASK read,bash`.
pub fn normalize_tools(tools: &[String]) -> Vec<String> {
    let mut out: Vec<String> = tools
        .iter()
        .map(|tool| tool.trim().to_lowercase())
        .filter(|tool| !tool.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Six hex characters from the thread, the tools and the reason.
///
/// Derived rather than random so the same ask filed twice is recognisably the same row — which is
/// what makes a merge possible instead of a second notification — and different asks in the same
/// thread still get different ids.
pub fn approval_id(chat: &str, tools: &[String], why: &str, at: f64) -> String {
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(chat.as_bytes());
    hasher.update(tools.join(",").as_bytes());
    hasher.update(why.trim().to_lowercase().as_bytes());
    hasher.update(format!("{:.0}", at).as_bytes());
    hasher
        .finalize()
        .iter()
        .take(3)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The tools an approved turn gets: what the tier already had, plus what was asked for. `None` means
/// there is nothing to grant, and therefore nothing to ask the operator about.
///
/// `ceiling` is `approvals.grant` — the names an approval may ever *add*. It is a list rather than an
/// option so the empty case means what it says: no names configured, nothing may be added, and no
/// caller can read an absent ceiling as "no limit". The names the tier already has are not re-checked
/// against it — the operator put those there, and an approval that quietly *removed* one because the
/// grant list is shorter would be a worse surprise than one that keeps it.
///
/// A tier with no ceiling at all (`current: None`) can never be widened: the harness already decides
/// what it has, so an approval would look like it changed something and change nothing.
pub fn widen(
    current: &Option<Vec<String>>,
    asked: &[String],
    ceiling: &[String],
) -> Option<Vec<String>> {
    let asked = normalize_tools(asked);
    let ceiling = normalize_tools(ceiling);
    if asked.is_empty() || ceiling.is_empty() {
        return None;
    }
    let have = normalize_tools(current.as_ref()?);
    let missing: Vec<String> = asked
        .iter()
        .filter(|tool| !have.contains(tool))
        .cloned()
        .collect();
    if missing.is_empty() {
        return None;
    }
    if missing.iter().any(|tool| !ceiling.contains(tool)) {
        // Refused rather than trimmed: an operator who allowed `read,search` should not find a widened
        // turn holding a tool name they never read.
        return None;
    }
    let mut granted = have;
    granted.extend(missing);
    Some(normalize_tools(&granted))
}

/// What the operator typed, once it has been recognised as an answer to a request.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// `ok 4f2a1b`. `None` is a bare `ok`, which means "the only one open".
    Approve(Option<String>),
    /// `no 4f2a1b`, or `deny all`.
    Deny(DenyWhich),
    /// `approvals` — what is waiting.
    List,
    /// Not an answer to a request. An ordinary message, or an answer to one that has gone.
    NotADecision,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DenyWhich {
    One(Option<String>),
    All,
}

const YES_WORDS: [&str; 4] = ["ok", "yes", "approve", "allow"];
const NO_WORDS: [&str; 4] = ["no", "deny", "reject", "refuse"];

/// Is this whole message an answer to an approval?
///
/// Deliberately narrow, in the same way `is_stop_phrase` is: the message must be *nothing but* the
/// word and an id. An operator who writes "ok 4f2a1b, and also tell Dana the site is down" is writing
/// a message, and swallowing the second half of it would be the bug. Bare `ok` and `no` are
/// recognised because the notification is the last thing the bridge sent and one request is open; the
/// caller decides what "bare" means when that is not true.
pub fn parse_decision(text: &str) -> Decision {
    let folded = text
        .trim()
        .trim_matches(['`', '*', '"', '\'', '“', '”'])
        .trim()
        .to_lowercase()
        .trim_end_matches(['.', '!', '?', ' ', ','])
        .trim()
        .to_string();
    if folded.is_empty() {
        return Decision::NotADecision;
    }
    let mut words = folded.split_whitespace();
    let verb = words.next().unwrap_or_default();
    let rest: Vec<&str> = words.collect();
    if matches!(verb, "approvals" | "approvals?" | "asks" | "pending") && rest.is_empty() {
        return Decision::List;
    }
    let approve = YES_WORDS.contains(&verb);
    let deny = NO_WORDS.contains(&verb);
    if !approve && !deny {
        return Decision::NotADecision;
    }
    // The id, if any: six hex, or a shorter prefix of one. Anything else — a word, a path, a number
    // of letters that is not hex — means this is not an answer to a request.
    let target = match rest.as_slice() {
        [] => None,
        [one] if *one == "all" && deny => return Decision::Deny(DenyWhich::All),
        [one] if is_id(one) => Some(one.trim_start_matches('#').to_string()),
        _ => return Decision::NotADecision,
    };
    if approve {
        Decision::Approve(target)
    } else {
        Decision::Deny(DenyWhich::One(target))
    }
}

/// Six hex characters, or a prefix long enough not to be an ordinary word.
fn is_id(text: &str) -> bool {
    let body = text.trim_start_matches('#');
    body.len() >= 3 && body.len() <= 6 && body.chars().all(|c| c.is_ascii_hexdigit())
}

/// Match what the operator named against the open requests.
///
/// A prefix is accepted — typing six hex characters on a phone is a nuisance — but only an
/// unambiguous one, because guessing which `4f…` the operator meant is how the wrong turn gets a
/// wider tool list.
pub fn resolve(id: &Option<String>, open: &[Approval]) -> Result<Approval, NoMatch> {
    let Some(want) = id else {
        return match open {
            [] => Err(NoMatch::NoneOpen),
            [only] => Ok(only.clone()),
            many => Err(NoMatch::Ambiguous(many.len())),
        };
    };
    let want = want.trim_start_matches('#').to_lowercase();
    let hits: Vec<&Approval> = open
        .iter()
        .filter(|approval| approval.id.starts_with(want.as_str()))
        .collect();
    match hits.as_slice() {
        [] => Err(NoMatch::NotFound),
        [one] => Ok((*one).clone()),
        many => Err(NoMatch::Ambiguous(many.len())),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum NoMatch {
    /// `ok` with nothing waiting.
    NoneOpen,
    /// `ok` (or a short prefix) with more than one waiting.
    Ambiguous(usize),
    /// The id names nothing open. It may have been answered or lapsed already.
    NotFound,
}

impl NoMatch {
    /// What to say back. Every branch answers the question the operator actually asked, because the
    /// alternative — silence after `ok 4f2a1b` — reads as a bridge that has stopped working.
    pub fn reply(&self) -> String {
        match self {
            NoMatch::NoneOpen => "Nothing is waiting for approval.".to_string(),
            NoMatch::Ambiguous(count) => format!(
                "{count} are waiting. Say which: text `approvals` for the list, then `ok <id>`."
            ),
            NoMatch::NotFound => {
                "No request with that id is open — it may already be answered, or \
                                  it lapsed. Text `approvals` for what is waiting."
                    .to_string()
            }
        }
    }
}

/// The line sent to the correspondent when the operator refuses.
pub fn refused_text(config: &crate::config::Config, approval: &Approval) -> String {
    let base = config.approval_denied_text.trim();
    if base.is_empty() {
        return String::new();
    }
    if !config.approval_name_tools_in_refusal {
        return base.to_string();
    }
    format!("{} (not {})", base, approval.tools.join(", "))
}

impl Approval {
    /// Same ask, already waiting: same thread, same tool names. Two messages asking for the same
    /// thing must not produce two notifications.
    pub fn same_ask(&self, chat: &str, tools: &[String]) -> bool {
        self.chat == chat && normalize_tools(tools) == self.tools
    }

    /// The countdown as the operator sees it. The clock is capped at the deadline so a request that
    /// lapsed while the bridge was stopped prints nothing odd rather than "overdue by 3h".
    pub fn time_left(&self) -> String {
        let now = crate::paths::now();
        let clock = if now > self.expires {
            self.expires
        } else {
            now
        };
        crate::schedule::describe(self.expires, clock)
    }
}

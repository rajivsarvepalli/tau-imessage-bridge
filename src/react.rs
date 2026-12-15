//! Choosing which tapback to put on an inbound text.
//!
//! Two ways to choose, deliberately kept apart:
//!
//! - [`pick`] reads the text with regexes. Instant, free, and the fallback when the model is not asked.
//! - [`parse`] interprets a model's answer. The model decides the reaction with `ack.method=model`;
//!   this only turns what it said into one of the six, and returns `None` for anything off-list so
//!   the caller can fall back rather than send a nonsense reaction.
//!
//! Six tapbacks exist in Messages, so every choice maps to one of them. Config can remap a
//! category or add a regex rule.

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;

use crate::config::{AckRule, TAPBACKS};

/// Checked in this order; first match wins. Each category reads as "what kind of text was this".
pub const CATEGORIES: [(&str, &str); 7] = [
    (
        "hostile",
        r"\b(wtf|wth|fuck(ed|ing)?|shit|shut up|stfu|piss(ed|ing)? off|are you kidding|seriously\??$|stop texting)\b",
    ),
    (
        "hardnews",
        r"\b(sad|awful|terrible|horrible|died|death|funeral|sick|hospital|anxious|depress|pessimi|stressed|burn(ed)? ?out|exhausted|tough week|bad news|laid off|fired|broke up|diagnosed|missed (the|my)|failed|flunked)\b",
    ),
    (
        "warm",
        r"\b(thanks|thank you|thx|ty|appreciate|grateful|love you|luv ya|miss you|congrats|congratulations|well done|good morning|good night|sweet of you|you.re the best)\b|[❤️🙏🥰😘]",
    ),
    (
        "funny",
        r"\b(lol|lmao|rofl|lolz|haha+|hehe+|hilarious|joking|jk|😂|🤣|😹)\b|[😂🤣]",
    ),
    (
        "urgent",
        r"\b(asap|urgent|emergency|right now|immediately|deadline|tonight|critical|blocker|blocked|please|can you|could you|will you|want you to|need (you to|me to|it by)|did you|have you)\b|\bby (today|eod|tonight|\d{1,2}(:\d{2})?\s*(am|pm)?)\b|\brn\b",
    ),
    (
        "asks",
        r"(\?\s*$|(?i)^\s*(who|what|when|where|why|how|is|are|do|does|did|can|could|should|would|will|want|any)\b)",
    ),
    (
        "hype",
        r"\b(fire|insane|crazy|wild|wow|whoa|sick|goat|huge|unbelievable|lets go|let'?s go|big bro|goated)\b|[🔥💯🚀]",
    ),
];

/// Which category maps to which tapback, when no config rule overrides it.
pub fn default_category_tapback(category: &str) -> &'static str {
    match category {
        "hostile" => "dislike",
        "hardnews" => "love",
        "warm" => "love",
        "funny" => "laugh",
        "urgent" => "emphasize",
        "asks" => "question",
        "hype" => "emphasize",
        _ => "like",
    }
}

/// The order the categories are tried in. "first match wins" makes this part of the contract:
/// "can you please not" is urgent and hostile, and the operator decides which one reads better.
const ORDER: [&str; 7] = [
    "hostile", "hardnews", "warm", "funny", "urgent", "asks", "hype",
];

fn patterns() -> &'static HashMap<&'static str, Regex> {
    static PATTERNS: OnceLock<HashMap<&'static str, Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let mut map = HashMap::new();
        for (name, body) in CATEGORIES {
            let regex =
                Regex::new(&format!("(?i){body}")).expect("a category pattern must compile");
            map.insert(name, regex);
        }
        map
    })
}

/// Which kind of text this is. `"default"` when nothing specific fits.
pub fn classify(text: &str) -> &'static str {
    let body = text.trim();
    if body.is_empty() {
        return "default";
    }
    for name in ORDER {
        if patterns()[name].is_match(body) {
            return name;
        }
    }
    "default"
}

/// Return `(tapback, why)`. `rules` come from config and may name a category or a regex.
pub fn pick(
    text: &str,
    rules: &[AckRule],
    default: &str,
    attachments: &[String],
) -> (String, String) {
    let body = text.trim().to_string();
    for rule in rules {
        if !TAPBACKS.contains(&rule.tapback.as_str()) {
            continue;
        }
        if let Some(pattern) = rule.pattern.as_ref().filter(|p| !p.trim().is_empty()) {
            // A rule with a bad regex is a config typo; skipping it keeps a working reaction
            // working rather than turning a mistyped pattern into no acknowledgement at all.
            if let Ok(regex) = Regex::new(&format!("(?i){pattern}")) {
                if regex.is_match(&body) {
                    return (rule.tapback.clone(), format!("config rule /{pattern}/"));
                }
            }
        }
        if let Some(when) = rule.when.as_ref().filter(|w| !w.trim().is_empty()) {
            if classify(&body) == when {
                return (rule.tapback.clone(), format!("read as {when}"));
            }
        }
    }

    let category = classify(&body);
    if category == "default" {
        if !attachments.is_empty() && body.is_empty() {
            return ("like".to_string(), "attachment only".to_string());
        }
        let fallback = if TAPBACKS.contains(&default) {
            default.to_string()
        } else {
            "like".to_string()
        };
        return (fallback, "default".to_string());
    }
    (
        default_category_tapback(category).to_string(),
        format!("read as {category}"),
    )
}

/// `❤️ (love)` — how a reaction is named in a log line or a status table.
pub fn describe(tapback: &str) -> String {
    format!("{} ({})", crate::config::tapback_emoji(tapback), tapback)
}

/// What the model might answer with, collapsed onto the six. `❤️` and `heart` both mean love;
/// Messages names the items after the symbols, so the helper's own vocabulary shows up here too.
const MODEL_ALIASES: [(&str, &str); 27] = [
    ("love", "love"),
    ("heart", "love"),
    ("❤️", "love"),
    ("♥️", "love"),
    ("❤", "love"),
    ("like", "like"),
    ("thumbs up", "like"),
    ("thumb up", "like"),
    ("👍", "like"),
    ("dislike", "dislike"),
    ("thumbs down", "dislike"),
    ("thumb down", "dislike"),
    ("👎", "dislike"),
    ("laugh", "laugh"),
    ("haha", "laugh"),
    ("ha ha", "laugh"),
    ("😂", "laugh"),
    ("🤣", "laugh"),
    ("emphasize", "emphasize"),
    ("exclamation", "emphasize"),
    ("exclamation mark", "emphasize"),
    ("‼️", "emphasize"),
    ("❗", "emphasize"),
    ("❗️", "emphasize"),
    ("question", "question"),
    ("question mark", "question"),
    ("❓", "question"),
];

/// One of the six tapbacks from a model's reply, or `None` if it did not clearly name one.
///
/// Deliberately strict: "probably a like, maybe love?" is not an answer, and guessing from it
/// would put a reaction on someone's message that nobody chose. A hedged call is worse than
/// falling back to the regex read, which at least reports why it picked what it picked.
pub fn parse(answer: &str) -> Option<&'static str> {
    let body = answer
        .trim()
        .to_lowercase()
        .trim_matches(|c| "\"'.:; ".contains(c))
        .to_string();
    if body.is_empty() || body.chars().count() > 60 {
        return None;
    }
    if let Some((_, tapback)) = MODEL_ALIASES
        .iter()
        .find(|(word, _)| *word == body.as_str())
    {
        return Some(tapback);
    }
    // A short sentence naming exactly one of them ("go with the heart one") still counts.
    let mut hits: Vec<&'static str> = Vec::new();
    for (word, tapback) in MODEL_ALIASES {
        if body.contains(word) && !hits.contains(&tapback) {
            hits.push(tapback);
        }
    }
    if hits.contains(&"dislike") {
        // "dislike" contains "like", and a hit on both is one answer, not two.
        hits.retain(|hit| *hit != "like");
    }
    if hits.len() == 1 { Some(hits[0]) } else { None }
}

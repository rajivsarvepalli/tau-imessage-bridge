//! Reading a message: which category it is, which tapback that maps to, and what counts as a
//! model naming one.
//!
//! Ported from the Python suite's `tests/test_react.py`.

mod support;

use imessage_bridge::config::AckRule;
use imessage_bridge::react::{classify, describe, parse, pick};
use serde_json::json;
use support::fixture;

fn rules(spec: serde_json::Value) -> Vec<AckRule> {
    let f = fixture(json!({"ack": {"rules": spec}}));
    f.config.ack_rules.clone()
}

fn no_attachments() -> Vec<String> {
    Vec::new()
}

#[test]
fn questions_read_as_questions() {
    for text in [
        "are we still on for 6?",
        "what time works",
        "how did the call go",
        "who is driving",
    ] {
        assert_eq!(classify(text), "asks", "{text:?}");
    }
}

#[test]
fn requests_read_as_urgent_ahead_of_their_question_mark() {
    for text in [
        "can you send that over?",
        "asap please",
        "need the file by 5",
        "did you file it?",
    ] {
        assert_eq!(classify(text), "urgent", "{text:?}");
    }
}

#[test]
fn humour_and_hype() {
    assert_eq!(classify("that is hilarious 😂"), "funny");
    assert_eq!(classify("haha no way"), "funny");
    assert_eq!(classify("yooo this fire big bro 🔥"), "hype");
}

#[test]
fn warm_and_hard_news_both_get_love() {
    assert_eq!(classify("thanks a lot, appreciate it"), "warm");
    assert_eq!(classify("my dad died last night"), "hardnews");
    assert_eq!(classify("still stuck at the hospital"), "hardnews");
}

#[test]
fn hostile() {
    assert_eq!(classify("wtf is this"), "hostile");
    assert_eq!(classify("stop texting me"), "hostile");
}

#[test]
fn plain_statements_default() {
    assert_eq!(classify("I am landing at 9"), "default");
    assert_eq!(classify(""), "default");
}

#[test]
fn the_default_mapping() {
    assert_eq!(pick("thanks!", &[], "like", &no_attachments()).0, "love");
    assert_eq!(
        pick("what's the wifi password", &[], "like", &no_attachments()).0,
        "question"
    );
    assert_eq!(pick("lmao", &[], "like", &no_attachments()).0, "laugh");
    assert_eq!(
        pick("see you tomorrow", &[], "like", &no_attachments()).0,
        "like"
    );
}

#[test]
fn an_attachment_with_no_text_still_gets_acknowledged() {
    let attachments = vec!["/tmp/x.jpg".to_string()];
    let (tapback, why) = pick("", &[], "like", &attachments);
    assert_eq!(tapback, "like");
    assert!(why.contains("attachment"), "{why}");
}

#[test]
fn config_can_remap_a_category() {
    let (tapback, why) = pick(
        "this is fire 🔥",
        &rules(json!([{"tapback": "laugh", "when": "hype"}])),
        "like",
        &no_attachments(),
    );
    assert_eq!(tapback, "laugh");
    assert_eq!(why, "read as hype");
}

#[test]
fn a_config_regex_wins() {
    let (tapback, why) = pick(
        "ship it",
        &rules(json!([{"tapback": "emphasize", "pattern": "^ship"}])),
        "like",
        &no_attachments(),
    );
    assert_eq!(tapback, "emphasize");
    assert!(why.contains("^ship"), "{why}");
}

#[test]
fn unknown_or_illegal_targets_are_ignored() {
    let rules = rules(json!([
        {"tapback": "middlefinger", "pattern": "."},
        {"tapback": "question", "pattern": "fire"},
    ]));
    assert_eq!(
        pick("fire at will", &rules, "like", &no_attachments()).0,
        "question",
        "a rule naming a tapback that does not exist is not applied"
    );
}

#[test]
fn a_bad_default_falls_back_to_like() {
    assert_eq!(
        pick("ok", &[], "shrug", &no_attachments()).0,
        "like",
        "ack.default_tapback is validated, but a runtime default that is not one of the six still \
         has to land somewhere"
    );
}

#[test]
fn the_reason_is_explained() {
    let why = pick("are you coming?", &[], "like", &no_attachments()).1;
    assert!(why.contains("read as"), "{why}");
}

#[test]
fn describe_shows_the_emoji() {
    assert_eq!(describe("love"), "❤️ (love)");
}

#[test]
fn each_of_the_six_by_name() {
    for word in ["love", "like", "dislike", "laugh", "emphasize", "question"] {
        assert_eq!(parse(word), Some(word));
        assert_eq!(parse(&word.to_uppercase()), Some(word));
        let mut chars: Vec<char> = word.chars().collect();
        chars[0] = chars[0].to_ascii_uppercase();
        let capitalised: String = chars.into_iter().collect();
        assert_eq!(parse(&format!("{capitalised}.\n")), Some(word));
    }
}

#[test]
fn the_emoji_and_the_menu_names_count() {
    // Messages names the items after the symbols, so a model may answer either way.
    for (answer, want) in [
        ("❤️", "love"),
        ("👍", "like"),
        ("heart", "love"),
        ("Thumbs up", "like"),
        ("Ha ha!", "laugh"),
        ("Exclamation mark", "emphasize"),
        ("Question mark", "question"),
    ] {
        assert_eq!(parse(answer), Some(want), "{answer:?}");
    }
}

#[test]
fn a_short_sentence_naming_one_is_enough() {
    assert_eq!(parse("go with the heart one"), Some("love"));
}

#[test]
fn a_hedged_answer_is_no_answer() {
    // Two candidates, or a shrug, is not a choice: the regex read gets it instead.
    for answer in [
        "",
        "   ",
        "like or love?",
        "💾",
        "either love or laugh works",
        "no reaction needed here",
        &"a".repeat(200),
    ] {
        assert_eq!(parse(answer), None, "{answer:?} should not be a choice");
    }
}

#[test]
fn dislike_is_not_mistaken_for_like() {
    assert_eq!(parse("dislike"), Some("dislike"));
    assert_eq!(parse("that deserves a dislike"), Some("dislike"));
}

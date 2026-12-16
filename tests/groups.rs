//! Groups: what counts as being spoken to, and what a group turn is allowed to touch.
//!
//! The trigger rules are the safety property of this feature. Everything else — history, prompt,
//! workspace — follows from a message having been addressed.

mod support;

use imessage_bridge::config::{Contact, DEFAULT_ADDRESS, Group};
use imessage_bridge::daemon::group_trigger;
use imessage_bridge::db::{Msg, mention_ids};
use serde_json::json;
use support::{Fixture, fixture};

const OPERATOR: &str = "+15550000001";
const GROUP: &str = "iMessage;+;chat4242";

fn group() -> Group {
    Group {
        name: "Standup".into(),
        chat_guids: vec![GROUP.into()],
        enabled: true,
        address: vec![],
        note: String::new(),
    }
}

fn said(text: &str) -> Msg {
    Msg {
        text: text.into(),
        chat_guid: GROUP.into(),
        is_group: true,
        ..Default::default()
    }
}

fn ours() -> Vec<String> {
    vec![OPERATOR.into()]
}

// -- being addressed --------------------------------------------------------

#[test]
fn opening_with_its_name_addresses_it() {
    for text in [
        "bridge, what time is the call?",
        "Bridge: status?",
        "@bridge are you there",
        "bridge\nany news",
        "  BRIDGE help",
    ] {
        assert_eq!(
            group_trigger(&said(text), &group(), &ours(), &[]).as_deref(),
            Some("named:bridge"),
            "{text:?} should reach it"
        );
    }
}

#[test]
fn using_the_word_in_a_sentence_does_not() {
    for text in [
        "the bridge is down again",
        "I crossed the bridge this morning",
        "did bridge say anything?",
    ] {
        assert_eq!(
            group_trigger(&said(text), &group(), &ours(), &[]),
            None,
            "{text:?} is somebody talking about bridges, not to one"
        );
    }
}

#[test]
fn an_at_mention_of_the_identity_it_sends_as_addresses_it() {
    // The bridge sends as the operator, so an @-mention of the operator's number is an @-mention of
    // the bridge. Apple has stored that id in all of these shapes.
    for shape in [
        OPERATOR,
        &format!(";{OPERATOR}"),
        &format!("person:p-100:{OPERATOR}"),
        "+1 (555) 000-0001",
    ] {
        let mut msg = said("can you check the build?");
        msg.mentions = vec![shape.into()];
        assert_eq!(
            group_trigger(&msg, &group(), &ours(), &[]).as_deref(),
            Some("mention"),
            "{shape:?} should count"
        );
    }
}

#[test]
fn a_mention_of_somebody_else_does_not_address_it() {
    let mut msg = said("where were you yesterday?");
    msg.mentions = vec!["+15559998888".into()];
    assert_eq!(group_trigger(&msg, &group(), &ours(), &[]), None);
}

#[test]
fn a_chat_internal_mention_id_is_not_a_phone_number() {
    // Some stores put a bare row id in `mentions[].id`. Compared as digits it could match the tail of
    // a real number, so mentions shorter than a plausible subscriber are ignored.
    let mut msg = said("lunch?");
    msg.mentions = vec!["12".into(), "7".into()];
    assert_eq!(group_trigger(&msg, &group(), &ours(), &[]), None);
}

#[test]
fn an_email_identity_matches_an_email_mention() {
    let mut msg = said("review this?");
    msg.mentions = vec!["Rajiv@Example.com".into()];
    assert_eq!(
        group_trigger(&msg, &group(), &["rajiv@example.com".into()], &[]).as_deref(),
        Some("mention")
    );
}

#[test]
fn replying_to_a_message_the_bridge_sent_addresses_it() {
    let mut msg = said("and what did it say?");
    msg.reply_to = "p:0:ABCDEF01".into();
    assert_eq!(
        group_trigger(&msg, &group(), &ours(), &["p:0:ABCDEF01".into()]).as_deref(),
        Some("reply")
    );
}

#[test]
fn replying_to_another_person_does_not() {
    // This is the distinction the guid exists for. In a group every message has the same *sender*
    // column as far as the bridge is concerned when the operator's own phone is the identity, so
    // "reply to you" and "reply to your human" are only separable by guid.
    let mut msg = said("what did he mean by that?");
    msg.reply_to = "p:0:99999999".into();
    assert_eq!(
        group_trigger(&msg, &group(), &ours(), &["p:0:ABCDEF01".into()]),
        None
    );
}

#[test]
fn an_at_name_anywhere_catches_old_stores() {
    // Pre-Monterey has no message_infos, so a mention arrives only as "@bridge" inside the text.
    assert_eq!(
        group_trigger(&said("hey @bridge — the deploy?"), &group(), &ours(), &[]).as_deref(),
        Some("mention_in_text")
    );
}

#[test]
fn an_empty_message_addresses_nobody() {
    assert_eq!(group_trigger(&said("   "), &group(), &ours(), &[]), None);
}

#[test]
fn a_group_can_answer_to_its_own_name() {
    let mut group = group();
    group.address = vec!["tau".into(), "助手".into()];
    assert_eq!(
        group_trigger(&said("tau, status"), &group, &ours(), &[]).as_deref(),
        Some("named:tau")
    );
    assert_eq!(
        group_trigger(&said("助手 你好"), &group, &ours(), &[]).as_deref(),
        Some("named:助手")
    );
    // The default word no longer works once the group names its own.
    assert_eq!(
        group_trigger(&said("bridge, hi"), &group, &ours(), &[]),
        None
    );
}

#[test]
fn address_words_default_to_one_word() {
    assert_eq!(group().address_words(), vec!["bridge".to_string()]);
    let mut blank = group();
    blank.address = vec!["  ".into()];
    assert_eq!(
        blank.address_words(),
        DEFAULT_ADDRESS
            .iter()
            .map(|w| w.to_string())
            .collect::<Vec<_>>()
    );
}

// -- the store's own shapes -------------------------------------------------

#[test]
fn mention_ids_reads_apples_json() {
    let json = r#"{"attachment_ids":{},"mentions":[{"range":{"location":0,"length":7},"id":";+15550000001"},{"range":{"location":9,"length":4},"id":"person:x"}]}"#;
    assert_eq!(
        mention_ids(json),
        vec![";+15550000001".to_string(), "person:x".to_string()]
    );
}

#[test]
fn unreadable_mention_json_reads_as_no_mention() {
    // Guessing here would speak in front of people who never addressed the bridge.
    assert!(mention_ids("not json at all").is_empty());
    assert!(mention_ids(r#"{"mentions":"who knows"}"#).is_empty());
    assert!(mention_ids(r#"{"attachment_ids":{}}"#).is_empty());
}

// -- configuration ----------------------------------------------------------

#[test]
fn a_group_needs_a_chat_guid_to_be_useful() {
    let error = imessage_bridge::config::Config::from_value(
        json!({"groups": [{"name": "Standup"}]}),
        "/tmp/imessage-bridge-groups.json".to_string(),
    )
    .expect_err("a group matching no thread is a config mistake");
    assert!(
        error.to_string().contains("chat_guids"),
        "{error} should say what is missing"
    );
}

#[test]
fn a_group_matches_its_thread_and_not_another() {
    let f = fixture(json!({"groups": [{"name": "Standup", "chat_guids": [GROUP]}]}));
    assert!(f.config.group_for(GROUP).is_some());
    // Apple sometimes prefixes the guid with the service and sometimes does not, depending on which
    // table asked.
    assert!(f.config.group_for("chat4242").is_some());
    assert!(f.config.group_for("iMessage;+;chat9999").is_none());
    assert!(
        f.config.group_for("").is_none(),
        "an empty guid matches nothing"
    );
    assert_eq!(f.config.group_chats(), vec![GROUP.to_string()]);
}

#[test]
fn a_disabled_group_is_invisible_to_the_loop() {
    let f =
        fixture(json!({"groups": [{"name": "Standup", "chat_guids": [GROUP], "enabled": false}]}));
    assert!(f.config.group_for(GROUP).is_none());
}

#[test]
fn a_group_without_a_name_is_called_after_its_thread() {
    let f = fixture(json!({"groups": [{"chat_guids": ["iMessage;+;chat55"]}]}));
    assert_eq!(
        f.config.group_for("iMessage;+;chat55").unwrap().name,
        "chat55"
    );
}

// -- where a group turn lives ----------------------------------------------

fn friend(f: &Fixture) -> Contact {
    f.config
        .contact_for(support::FRIEND, "")
        .expect("Friend is allowlisted")
        .clone()
}

#[test]
fn a_group_turn_works_in_the_groups_directory_not_the_speakers() {
    let f = fixture(json!({}));
    let private = friend(&f);
    let mut in_group = friend(&f);
    in_group.group_chat = GROUP.into();

    assert_ne!(
        f.config.workspace_key(&private),
        f.config.workspace_key(&in_group),
        "a group turn must not continue somebody's private session in their own directory"
    );
    assert!(
        f.config.workspace_key(&in_group).starts_with("group-"),
        "{:?}",
        f.config.workspace_key(&in_group)
    );
    assert!(in_group.in_group() && !private.in_group());
}

#[test]
fn two_groups_have_two_workspaces_and_one_group_has_one_whatever_says_hello() {
    let f = fixture(json!({}));
    let mut one = friend(&f);
    one.group_chat = "iMessage;+;chat1".into();
    let mut two = friend(&f);
    two.group_chat = "iMessage;+;chat2".into();
    let mut stranger = f
        .config
        .contact_for(support::STRANGER, "")
        .cloned()
        .unwrap_or_else(|| {
            let mut contact = friend(&f);
            contact.handles = vec![support::STRANGER.into()];
            contact.name = "Stranger".into();
            contact
        });
    stranger.group_chat = "iMessage;+;chat1".into();

    assert_ne!(f.config.workspace_key(&one), f.config.workspace_key(&two));
    assert_eq!(
        f.config.workspace_key(&one),
        f.config.workspace_key(&stranger),
        "a group is one conversation with one memory, whoever is speaking"
    );
}

#[test]
fn the_group_key_survives_the_sender_losing_their_name() {
    // The directory is named after the thread, so the same group keeps the same session even if the
    // person who happened to speak first changes.
    let f = fixture(json!({}));
    let mut a = friend(&f);
    a.group_chat = GROUP.into();
    let mut b = a.clone();
    b.name = "Someone else".into();
    b.handles = vec!["+15550009999".into()];
    assert_eq!(
        f.config.workspace_key(&a).split('-').next().unwrap(),
        f.config.workspace_key(&b).split('-').next().unwrap()
    );
    assert!(f.config.workspace_key(&a).starts_with("group-"));
}

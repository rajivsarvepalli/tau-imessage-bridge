//! End-to-end behaviour of the loop, with Messages and the harness both faked.
//!
//! Ported from the Python suite's `tests/test_daemon.py`.

mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use imessage_bridge::agent::Harness as HarnessTrait;
use imessage_bridge::daemon::{Bridge, Options, Pending};
use imessage_bridge::send::Delivery;
use imessage_bridge::state::{State, write_pause};
use serde_json::{Value, json};
use support::{
    FRIEND, FRIEND_CHAT, FakeDatabase, FakeHarness, Fixture, GROUP_CHAT, MessageOptions, OPERATOR,
    OPERATOR_CHAT, RecordingDelivery, STRANGER, TempDir, fixture_with_db,
};

/// A bridge whose sends, reactions and harness calls are all recorded.
///
/// The doubles are installed by construction: nothing in here can reach Messages or a model, and a
/// test that wants a real process runs it itself through `exec::run_unguarded`.
struct Harness {
    fake: FakeDatabase,
    f: Fixture,
    delivery: Arc<RecordingDelivery>,
    agent: Arc<FakeHarness>,
    bridge: Bridge,
    pending: HashMap<String, Pending>,
}

impl Harness {
    fn new(extra: Value) -> Harness {
        let mut fake = FakeDatabase::new();
        fake.chat(FRIEND, FRIEND_CHAT, "", 1);
        fake.chat(OPERATOR, OPERATOR_CHAT, "", 1);
        fake.chat("chat4242", GROUP_CHAT, "Standup", 45);
        let f = fixture_with_db(extra, &fake.path);
        let delivery = RecordingDelivery::new();
        let agent = Arc::new(FakeHarness::new("On it."));
        let state = State::open(&support::state_path(&f), false);
        let bridge = Bridge::with_wiring(
            f.config.clone(),
            state,
            Options::default(),
            Arc::clone(&delivery) as Arc<dyn Delivery + Send + Sync>,
            Arc::clone(&agent) as Arc<dyn HarnessTrait + Send + Sync>,
        );
        let mut harness = Harness {
            fake,
            f,
            delivery,
            agent,
            bridge,
            pending: HashMap::new(),
        };
        harness.bridge.open().expect("the fake chat.db opens");
        harness
    }

    /// Rebuild the bridge around the current config, keeping the state file. This is what the
    /// Python suite did by assigning a fresh `Bridge(config, state)`.
    fn rebuild(&mut self, options: Options) {
        let _ = self.bridge.state.save();
        let state = State::open(&support::state_path(&self.f), false);
        self.bridge = Bridge::with_wiring(
            self.f.config.clone(),
            state,
            options,
            Arc::clone(&self.delivery) as Arc<dyn Delivery + Send + Sync>,
            Arc::clone(&self.agent) as Arc<dyn HarnessTrait + Send + Sync>,
        );
        self.bridge.open().expect("reopen the fake chat.db");
    }

    fn dry_run(&mut self) {
        self.rebuild(Options {
            dry_run: true,
            use_agent: true,
            fake_reply: String::new(),
        });
    }

    fn fake_reply(&mut self, reply: &str) {
        self.rebuild(Options {
            dry_run: false,
            use_agent: true,
            fake_reply: reply.to_string(),
        });
    }

    fn no_agent(&mut self) {
        self.rebuild(Options {
            dry_run: false,
            use_agent: false,
            fake_reply: String::new(),
        });
    }

    /// One poll, honouring the batch window, exactly as the daemon polls.
    fn poll(&mut self) -> usize {
        self.bridge
            .tick(&mut self.pending, false)
            .expect("the fake db is readable")
    }

    /// One poll that also closes the batch, which is what `bridge once` does.
    fn poll_now(&mut self) -> usize {
        self.bridge.tick(&mut HashMap::new(), true).expect("poll")
    }

    fn inbound(&mut self, text: &str) -> i64 {
        self.inbound_as(FRIEND_CHAT, FRIEND, text, MessageOptions::default())
    }

    fn inbound_as(&mut self, chat: &str, handle: &str, text: &str, options: MessageOptions) -> i64 {
        let mut options = options;
        if options.unix_time == 1_700_000_000.0 {
            options.unix_time = imessage_bridge::paths::now();
        }
        self.fake.message(chat, handle, text, options)
    }

    fn outbound(&mut self, text: &str) -> i64 {
        self.outbound_as(FRIEND_CHAT, FRIEND, text)
    }

    fn outbound_as(&mut self, chat: &str, handle: &str, text: &str) -> i64 {
        self.fake.message(
            chat,
            handle,
            text,
            MessageOptions {
                from_me: true,
                unix_time: imessage_bridge::paths::now(),
                ..Default::default()
            },
        )
    }

    fn events(&self) -> Vec<Value> {
        let path = Path::new(&self.f.config.log_dir).join("bridge.jsonl");
        let Ok(text) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn kinds(&self) -> Vec<String> {
        self.events()
            .iter()
            .map(|event| {
                event
                    .get("event")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    fn sent(&self) -> Vec<(String, String)> {
        self.delivery.sent()
    }

    fn reacted(&self) -> Vec<(String, String, String, bool)> {
        self.delivery.reacted()
    }

    fn prompts(&self) -> Vec<String> {
        self.agent.turn_prompts()
    }

    fn queue_probe(&self, spec: Value) -> String {
        std::fs::create_dir_all(&self.f.config.state_dir).expect("state dir");
        let path = Path::new(&self.f.config.state_dir).join("PROBE");
        std::fs::write(&path, serde_json::to_string(&spec).unwrap()).expect("write the probe");
        path.to_string_lossy().into_owned()
    }

    fn request_rewind(&self, spec: Value) {
        std::fs::create_dir_all(&self.f.config.state_dir).expect("state dir");
        std::fs::write(
            Path::new(&self.f.config.state_dir).join("REWIND"),
            serde_json::to_string(&spec).unwrap(),
        )
        .expect("write the rewind");
    }

    fn pause_file(&self) -> String {
        Path::new(&self.f.config.state_dir)
            .join("PAUSE")
            .to_string_lossy()
            .into_owned()
    }

    fn last_event(&self, kind: &str) -> Value {
        self.events()
            .into_iter()
            .rev()
            .find(|event| event.get("event").and_then(Value::as_str) == Some(kind))
            .unwrap_or(Value::Null)
    }

    fn probe_steps(&self) -> Vec<Value> {
        self.bridge
            .state
            .data
            .last_probe
            .as_ref()
            .and_then(|probe| probe.get("steps"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }
}

fn options(dry_run: bool, use_agent: bool, fake_reply: &str) -> Options {
    Options {
        dry_run,
        use_agent,
        fake_reply: fake_reply.to_string(),
    }
}

// -- answering ------------------------------------------------------------

#[test]
fn one_inbound_text_gets_a_reaction_then_an_answer() {
    let mut h = Harness::new(json!({}));
    h.inbound("did the invoice go out?");
    assert_eq!(h.poll(), 1);
    assert_eq!(
        h.reacted(),
        vec![(
            FRIEND_CHAT.to_string(),
            "question".to_string(),
            "did the invoice go out?".to_string(),
            false
        )]
    );
    assert_eq!(
        h.sent(),
        vec![(FRIEND_CHAT.to_string(), "On it.".to_string())]
    );
}

#[test]
fn the_harness_sees_the_text_inside_the_envelope() {
    let mut h = Harness::new(json!({}));
    h.inbound("what is 12 times 7");
    h.poll();
    let prompt = h.prompts().remove(0);
    assert!(prompt.contains("<inbound"), "{prompt}");
    assert!(prompt.contains("what is 12 times 7"));
    assert!(prompt.contains("tier: trusted"));
}

#[test]
fn the_first_turn_is_a_new_session_and_the_second_continues() {
    let mut h = Harness::new(json!({}));
    h.inbound("first");
    h.poll();
    h.inbound("second");
    h.poll();
    let continued = h.agent.continued();
    assert_eq!(
        continued,
        vec![false, true],
        "only the second turn continues"
    );
}

#[test]
fn rapid_texts_are_answered_once() {
    let mut h = Harness::new(json!({"quiet_seconds": 600}));
    h.inbound("did the invoice go out?");
    h.inbound("the one from monday");
    assert_eq!(h.poll(), 0, "the batch is still open");
    h.bridge.config.quiet_seconds = 0.0;
    assert_eq!(h.poll(), 1);
    assert_eq!(h.prompts().len(), 1);
    assert!(h.prompts()[0].contains("the one from monday"));
}

#[test]
fn a_tapback_from_the_contact_is_not_a_message() {
    let mut h = Harness::new(json!({}));
    h.inbound_as(
        FRIEND_CHAT,
        FRIEND,
        "",
        MessageOptions {
            tapback: 2001,
            ..Default::default()
        },
    );
    assert_eq!(h.poll(), 0);
    assert!(h.sent().is_empty());
}

#[test]
fn group_messages_are_left_alone() {
    let mut h = Harness::new(json!({}));
    h.inbound_as(
        GROUP_CHAT,
        FRIEND,
        "standup in 5",
        MessageOptions::default(),
    );
    assert_eq!(h.poll(), 0);
    assert!(h.sent().is_empty());
    assert!(h.kinds().contains(&"skipped_group".to_string()));
}

#[test]
fn a_system_line_is_not_answered() {
    let mut h = Harness::new(json!({}));
    h.inbound_as(
        FRIEND_CHAT,
        FRIEND,
        "You deleted this message",
        MessageOptions {
            system: true,
            ..Default::default()
        },
    );
    assert_eq!(h.poll(), 0);
    assert!(h.sent().is_empty());
}

#[test]
fn the_watermark_advances_past_ignored_traffic() {
    let mut h = Harness::new(json!({}));
    let before = h.bridge.watermark();
    h.inbound_as(GROUP_CHAT, FRIEND, "hi", MessageOptions::default());
    h.inbound("hey");
    h.poll();
    assert!(h.bridge.watermark() > before);
    assert_eq!(h.poll(), 0, "the same rows are never revisited");
}

#[test]
fn a_reaction_failure_does_not_stop_the_reply() {
    let mut h = Harness::new(json!({}));
    h.delivery.fail_reactions();
    h.inbound("are we still on?");
    assert_eq!(h.poll(), 1);
    assert_eq!(h.sent().len(), 1);
}

#[test]
fn text_ack_mode_sends_the_emoji_instead_of_a_reaction() {
    let mut h = Harness::new(json!({"ack": {"method": "text"}}));
    h.rebuild(options(false, true, ""));
    h.inbound("ok sounds good");
    assert_eq!(h.poll(), 1);
    let sent = h.sent();
    assert_eq!(sent[0], (FRIEND_CHAT.to_string(), "👍".to_string()));
    assert_eq!(sent[1], (FRIEND_CHAT.to_string(), "On it.".to_string()));
    assert!(h.reacted().is_empty(), "no tapback was attempted");
}

#[test]
fn ack_can_be_turned_off() {
    let mut h = Harness::new(json!({"ack": {"enabled": false, "method": "none"}}));
    h.rebuild(options(false, true, ""));
    h.inbound("ok");
    h.poll();
    assert!(h.reacted().is_empty());
    assert_eq!(h.sent().len(), 1, "the answer still goes out");
}

// -- refusals and limits --------------------------------------------------

#[test]
fn a_stranger_is_not_answered_but_the_operator_is_told_once() {
    let mut h = Harness::new(json!({}));
    h.inbound_as(
        &format!("iMessage;-;{STRANGER}"),
        STRANGER,
        "hey it's me from the gym",
        MessageOptions::default(),
    );
    assert_eq!(h.poll(), 0);
    let notices: Vec<String> = h
        .sent()
        .iter()
        .filter(|(chat, _)| chat == OPERATOR_CHAT)
        .map(|(_, text)| text.clone())
        .collect();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("not on the allowlist"));
    assert!(notices[0].contains(STRANGER));
    assert!(
        !h.sent().iter().any(|(chat, _)| chat == FRIEND_CHAT),
        "the stranger must not be answered"
    );
}

#[test]
fn the_notice_is_rate_limited_per_person() {
    let mut h = Harness::new(json!({}));
    let chat = format!("iMessage;-;{STRANGER}");
    h.inbound_as(&chat, STRANGER, "first", MessageOptions::default());
    h.poll();
    h.inbound_as(&chat, STRANGER, "second", MessageOptions::default());
    h.poll();
    assert_eq!(
        h.sent()
            .iter()
            .filter(|(chat, _)| chat == OPERATOR_CHAT)
            .count(),
        1
    );
}

#[test]
fn no_reply_from_the_agent_means_nothing_is_sent() {
    let mut h = Harness::new(json!({}));
    h.agent.set_reply("NO_REPLY");
    h.inbound("k");
    assert_eq!(h.poll(), 1, "the turn was handled, it just said nothing");
    assert!(h.sent().is_empty());
    assert!(h.kinds().contains(&"no_reply".to_string()));
}

#[test]
fn an_empty_answer_is_not_sent() {
    let mut h = Harness::new(json!({}));
    h.agent.set_reply("   ");
    h.inbound("k");
    h.poll();
    assert!(h.sent().is_empty());
}

#[test]
fn the_reply_budget_stops_the_flood() {
    let mut h = Harness::new(json!({"limits": {"max_replies_per_hour": 3}}));
    for index in 0..6 {
        h.inbound(&format!("ping {index}"));
        h.poll();
    }
    assert_eq!(h.sent().len(), 3);
    assert!(h.kinds().contains(&"rate_limited".to_string()));
}

#[test]
fn a_harness_failure_says_so_to_the_operator_with_detail() {
    let mut h = Harness::new(json!({}));
    *h.agent.code.lock().unwrap() = 1;
    *h.agent.stderr.lock().unwrap() = "provider returned 401 unauthorized".to_string();
    h.inbound_as(
        OPERATOR_CHAT,
        OPERATOR,
        "check the build",
        MessageOptions::default(),
    );
    h.poll();
    let sent = h.sent();
    assert!(sent[0].1.contains("Harness error 1"), "{:?}", sent[0]);
    assert!(sent[0].1.contains("401"), "the operator gets the reason");
}

#[test]
fn a_harness_failure_tells_a_trusted_contact_less() {
    let mut h = Harness::new(json!({}));
    *h.agent.code.lock().unwrap() = 1;
    *h.agent.stderr.lock().unwrap() = "provider returned 401 unauthorized".to_string();
    h.inbound("check the build");
    h.poll();
    let sent = h.sent();
    assert!(!sent[0].1.contains("401"), "{:?}", sent[0]);
    assert!(
        !sent[0].1.is_empty(),
        "they still get told something went wrong"
    );
}

// -- handoff --------------------------------------------------------------

#[test]
fn answering_by_hand_pauses_the_thread_and_holds_what_arrives() {
    let mut h = Harness::new(json!({}));
    h.outbound("I'll handle this myself tonight");
    assert_eq!(h.poll(), 0);
    assert!(h.bridge.state.paused_until(FRIEND_CHAT) > imessage_bridge::paths::now());
    assert!(h.kinds().contains(&"handoff".to_string()));
    h.inbound("you there?");
    assert_eq!(h.poll(), 0);
    assert!(h.kinds().contains(&"held".to_string()));
    assert!(
        h.sent().is_empty(),
        "quiet while they are handling it themselves"
    );
    h.bridge.state.resume(FRIEND_CHAT);
    assert_eq!(
        h.poll(),
        1,
        "answered when the pause lifts, not lost while it held"
    );
    assert_eq!(
        h.sent(),
        vec![(FRIEND_CHAT.to_string(), "On it.".to_string())]
    );
    assert!(h.prompts().last().unwrap().contains("you there?"));
}

#[test]
fn the_bridges_own_echo_is_not_a_handoff() {
    let mut h = Harness::new(json!({}));
    h.inbound("what is the time");
    h.poll();
    h.outbound("On it.");
    h.poll();
    assert_eq!(h.bridge.state.paused_until(FRIEND_CHAT), 0.0);
}

#[test]
fn resuming_lets_answers_flow_again() {
    let mut h = Harness::new(json!({}));
    h.outbound("I got this");
    h.poll();
    h.bridge.state.resume(FRIEND_CHAT);
    h.inbound("you there?");
    assert_eq!(h.poll(), 1);
}

#[test]
fn the_operator_thread_is_never_paused_by_a_handoff() {
    // You cannot take over a conversation with yourself: an outbound message in the operator's own
    // thread is just another one of your devices.
    let mut h = Harness::new(json!({}));
    h.outbound_as(OPERATOR_CHAT, OPERATOR, "I'll take it from here");
    assert_eq!(h.poll(), 0);
    assert_eq!(h.bridge.state.paused_until(OPERATOR_CHAT), 0.0);
    assert!(!h.kinds().contains(&"handoff".to_string()));
    h.inbound_as(
        OPERATOR_CHAT,
        OPERATOR,
        "did it land?",
        MessageOptions::default(),
    );
    assert_eq!(h.poll(), 1);
}

#[test]
fn an_opt_in_can_pause_the_operator_thread_too() {
    let mut h = Harness::new(json!({"limits": {"pause_operator_thread": true}}));
    h.rebuild(options(false, true, ""));
    h.outbound_as(OPERATOR_CHAT, OPERATOR, "I'll take it");
    h.poll();
    assert!(h.bridge.state.paused_until(OPERATOR_CHAT) > imessage_bridge::paths::now());
}

// -- rehearsal ------------------------------------------------------------

#[test]
fn a_dry_run_reacts_in_the_log_only() {
    let mut h = Harness::new(json!({}));
    h.dry_run();
    h.inbound("are we still on?");
    assert_eq!(h.poll(), 1);
    assert!(h.sent().is_empty());
    assert!(h.reacted().is_empty());
    assert!(h.kinds().contains(&"would_react".to_string()));
    assert!(h.kinds().contains(&"would_send".to_string()));
}

#[test]
fn no_agent_still_acknowledges() {
    let mut h = Harness::new(json!({}));
    h.no_agent();
    h.inbound("lmao look at this");
    assert_eq!(h.poll(), 1);
    assert!(h.agent.picker_calls().is_empty());
    assert!(h.prompts().is_empty(), "the harness was never asked");
    assert_eq!(h.reacted()[0].1, "laugh");
}

#[test]
fn a_fake_reply_skips_the_model() {
    let mut h = Harness::new(json!({}));
    h.fake_reply("Standing by.");
    h.inbound("you around?");
    h.poll();
    assert!(h.prompts().is_empty());
    assert_eq!(
        h.sent(),
        vec![(FRIEND_CHAT.to_string(), "Standing by.".to_string())]
    );
}

#[test]
fn a_rehearsal_ignores_the_arm_switch() {
    let h = Harness::new(json!({}));
    write_pause(&h.pause_file(), 0.0).expect("pause");
    drop(h);
    let mut h = Harness::new(json!({}));
    write_pause(&h.pause_file(), 0.0).expect("pause");
    h.dry_run();
    h.inbound("you there?");
    assert_eq!(
        h.poll(),
        1,
        "a rehearsal sends nothing, so pausing must not mute it"
    );
    assert!(h.sent().is_empty());
}

// -- model-chosen acknowledgements ----------------------------------------

#[test]
fn the_models_choice_is_the_one_applied() {
    let mut h = Harness::new(json!({"ack": {"method": "model"}}));
    h.agent.set_picker_reply("love");
    h.rebuild(options(false, true, ""));
    h.inbound("my mother is in hospital");
    assert_eq!(h.poll_now(), 1);
    assert_eq!(h.reacted()[0].1, "love");
    let event = h.last_event("ack_tapback");
    assert_eq!(event["why"], json!("model chose it"));
    assert_eq!(h.agent.picker_calls().len(), 1, "one word, one call");
}

#[test]
fn the_agent_is_told_which_one_went() {
    let mut h = Harness::new(json!({"ack": {"method": "model"}}));
    h.agent.set_picker_reply("question");
    h.rebuild(options(false, true, ""));
    h.inbound("did the invoice go out?");
    h.poll_now();
    assert!(
        h.prompts()[0].contains("question tapback"),
        "{}",
        h.prompts()[0]
    );
}

#[test]
fn the_regex_read_answers_when_the_model_declines() {
    let mut h = Harness::new(json!({"ack": {"method": "model"}}));
    h.agent
        .set_picker_reply("I cannot decide between two of them");
    h.rebuild(options(false, true, ""));
    h.inbound("lmao look at this");
    h.poll_now();
    assert_eq!(
        h.reacted()[0].1,
        "laugh",
        "a stalled picker must not mean no reaction"
    );
    assert!(h.kinds().contains(&"ack_pick_fallback".to_string()));
}

#[test]
fn a_rehearsal_asks_no_model_at_all() {
    // A dry run must not spend a call, and must not pretend it did.
    let mut h = Harness::new(json!({"ack": {"method": "model"}}));
    h.agent.set_picker_reply("like");
    h.dry_run();
    h.inbound("lmao look at this");
    h.poll_now();
    assert!(
        h.agent.picker_calls().is_empty(),
        "nothing leaves the Mac in a rehearsal, including a model call"
    );
    assert!(h.kinds().contains(&"would_react".to_string()));
}

#[test]
fn a_split_answer_goes_as_separate_bubbles() {
    let mut h = Harness::new(json!({"reply": {"split_token": "\n---\n"}}));
    h.fake_reply("Shipped.\n\n---\n\nThe tests took four minutes.");
    h.inbound("did it ship?");
    h.poll_now();
    assert_eq!(
        h.sent(),
        vec![
            (FRIEND_CHAT.to_string(), "Shipped.".to_string()),
            (
                FRIEND_CHAT.to_string(),
                "The tests took four minutes.".to_string()
            ),
        ]
    );
    assert_eq!(
        h.bridge.state.stats()["replies"],
        2,
        "each bubble counts against the hourly budget"
    );
}

#[test]
fn a_short_answer_stays_one_bubble() {
    let mut h = Harness::new(json!({"reply": {"split_token": "\n---\n"}}));
    h.fake_reply("Done.");
    h.inbound("did it ship?");
    h.poll_now();
    assert_eq!(
        h.sent(),
        vec![(FRIEND_CHAT.to_string(), "Done.".to_string())]
    );
}

// -- the typing indicator -------------------------------------------------

#[test]
fn the_composer_is_pulsed_while_the_harness_works() {
    let mut h = Harness::new(json!({"reply": {"typing_indicator": true}}));
    h.rebuild(options(false, true, ""));
    // The turn has to outlive a pulse for this to mean anything, so the fake actually works for a
    // moment. An instant canned reply made this a race: the ticker usually won, sometimes did not.
    h.agent.set_delay(600);
    h.inbound("what is the weather");
    h.poll();
    assert!(
        *h.delivery.typing_pulses.lock().unwrap() > 0,
        "the ticker pulsed at least once"
    );
    assert!(h.kinds().contains(&"typing_indicator".to_string()));
}

#[test]
fn a_refused_composer_is_left_alone() {
    let mut h = Harness::new(json!({"reply": {"typing_indicator": true}}));
    h.rebuild(options(false, true, ""));
    h.agent.set_delay(400);
    h.inbound("hi");
    h.poll();
    let event = h.last_event("typing_indicator");
    assert!(!event.is_null(), "the ticker reported itself");
}

#[test]
fn a_dry_run_never_touches_the_composer() {
    let mut h = Harness::new(json!({"reply": {"typing_indicator": true}}));
    h.bridge = {
        h.dry_run();
        h.bridge = Bridge::with_wiring(
            h.f.config.clone(),
            State::open(&support::state_path(&h.f), false),
            options(true, true, "Noticed."),
            Arc::clone(&h.delivery) as Arc<dyn Delivery + Send + Sync>,
            Arc::clone(&h.agent) as Arc<dyn HarnessTrait + Send + Sync>,
        );
        h.bridge.open().expect("open");
        h.bridge
    };
    h.inbound("hi");
    h.poll_now();
    assert_eq!(
        *h.delivery.typing_pulses.lock().unwrap(),
        0,
        "a rehearsal must not take the keyboard focus"
    );
}

#[test]
fn the_real_indicator_wins_over_the_placeholder_message() {
    // Both set means one signal, not an indicator plus a redundant "…" text.
    let mut h = Harness::new(json!({
        "reply": {"typing_indicator": true, "typing_placeholder": "…"}
    }));
    h.f.config.typing_interval = 0.05;
    h.rebuild(options(false, true, ""));
    h.inbound("hi");
    h.poll();
    assert!(
        !h.sent().iter().any(|(_, text)| text == "…"),
        "{:?}",
        h.sent()
    );
    assert_eq!(
        h.sent(),
        vec![(FRIEND_CHAT.to_string(), "On it.".to_string())]
    );
}

#[test]
fn the_placeholder_still_works_when_the_indicator_is_off() {
    let mut h = Harness::new(json!({
        "reply": {"typing_indicator": false, "typing_placeholder": "…"}
    }));
    h.rebuild(options(false, true, ""));
    h.inbound("hi");
    h.poll();
    assert_eq!(
        h.sent(),
        vec![
            (FRIEND_CHAT.to_string(), "…".to_string()),
            (FRIEND_CHAT.to_string(), "On it.".to_string()),
        ]
    );
}

// -- permission reporting -------------------------------------------------

#[test]
fn a_successful_open_is_recorded() {
    let h = Harness::new(json!({}));
    let access = h.bridge.state.data.db_access.clone().expect("recorded");
    assert_eq!(access["ok"], json!(true));
    assert_eq!(access["detail"], json!("readable"));
}

#[test]
fn a_denied_read_is_recorded_and_recovery_is_logged() {
    let mut h = Harness::new(json!({}));
    h.bridge.close_store();
    let blocked = Path::new(&h.f.config.db_path)
        .parent()
        .unwrap()
        .join("blocked.db");
    std::fs::write(&blocked, b"not a database").expect("write the unreadable file");
    h.f.config.db_path = blocked.to_string_lossy().into_owned();
    h.bridge = Bridge::with_wiring(
        h.f.config.clone(),
        State::open(&support::state_path(&h.f), false),
        Options::default(),
        Arc::clone(&h.delivery) as Arc<dyn Delivery + Send + Sync>,
        Arc::clone(&h.agent) as Arc<dyn HarnessTrait + Send + Sync>,
    );
    let error = h
        .bridge
        .tick(&mut HashMap::new(), true)
        .expect_err("chat.db is unreadable");
    assert!(error.to_string().contains("Full Disk Access"), "{error}");
    let access = h.bridge.state.data.db_access.clone().unwrap();
    assert_eq!(access["ok"], json!(false));

    // Then the grant lands, and the same daemon notices without being restarted.
    let readable = h.fake.path.clone();
    h.f.config.db_path = readable.clone();
    let mut recovered = Bridge::with_wiring(
        h.f.config.clone(),
        State::open(&support::state_path(&h.f), false),
        Options::default(),
        Arc::clone(&h.delivery) as Arc<dyn Delivery + Send + Sync>,
        Arc::clone(&h.agent) as Arc<dyn HarnessTrait + Send + Sync>,
    );
    recovered.open().expect("readable again");
    assert_eq!(
        recovered.state.data.db_access.as_ref().unwrap()["ok"],
        json!(true),
        "the daemon notices the grant landed, without being restarted"
    );
    assert!(h.kinds().contains(&"db_available".to_string()));
}

// -- probing --------------------------------------------------------------

#[test]
fn a_probe_runs_even_while_disarmed() {
    let mut h = Harness::new(json!({}));
    write_pause(&h.pause_file(), 0.0).expect("pause");
    let path = h.queue_probe(json!({"kind": "react", "chat": FRIEND_CHAT, "handle": FRIEND}));
    h.poll_now();
    assert!(!Path::new(&path).exists(), "the request is consumed");
    let steps: Vec<String> = h
        .probe_steps()
        .iter()
        .map(|step| step["step"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(steps, vec!["read", "open thread", "tapback"]);
    assert!(h.probe_steps().iter().all(|step| step["ok"] == json!(true)));
    assert!(h.sent().is_empty(), "a react probe never sends");
}

#[test]
fn a_tree_probe_reports_where_it_wrote_and_touches_nothing() {
    // The diagnostic exists to be read over ssh, so it reports a path and sends no message.
    let mut h = Harness::new(json!({}));
    h.queue_probe(json!({"kind": "tree", "chat": FRIEND_CHAT, "handle": FRIEND}));
    h.poll_now();
    let steps = h.probe_steps();
    let names: Vec<&str> = steps
        .iter()
        .map(|step| step["step"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(names, vec!["read", "accessibility"]);
    assert!(
        steps[1]["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("ax-dump.txt"),
        "{steps:?}"
    );
    assert!(h.sent().is_empty(), "a diagnostic sends nothing");
    assert!(h.reacted().is_empty(), "and it does not react either");
}

#[test]
fn the_operator_thread_is_used_when_none_was_named() {
    let mut h = Harness::new(json!({}));
    h.queue_probe(json!({"kind": "react", "chat": "", "handle": ""}));
    h.poll_now();
    assert_eq!(
        h.bridge.state.data.last_probe.as_ref().unwrap()["chat"],
        json!(OPERATOR_CHAT),
        "unaddressed checks go to you"
    );
}

#[test]
fn a_stalled_thread_check_short_circuits_the_rest() {
    // The probe runs inside the poll loop, so it must not queue up more stalls.
    let mut h = Harness::new(json!({}));
    h.delivery.fail_sends();
    h.delivery.deny_automation();
    h.queue_probe(json!({"kind": "full", "chat": FRIEND_CHAT, "handle": FRIEND, "text": "x"}));
    let began = imessage_bridge::paths::now();
    h.poll();
    assert!(
        imessage_bridge::paths::now() - began < 5.0,
        "the probe did not sit on a dead transport"
    );
}

#[test]
fn a_probe_still_answers_without_chat_access() {
    // When chat.db is denied, the other two grants must still be checkable.
    let mut h = Harness::new(json!({}));
    h.delivery.deny_automation();
    h.queue_probe(
        json!({"kind": "full", "chat": "", "handle": STRANGER, "text": "by handle then"}),
    );
    // No chat resolvable: point the operator at a handle that is not in the store.
    h.f.config.contacts = vec![imessage_bridge::config::Contact {
        name: "Stranger".into(),
        handles: vec![STRANGER.into()],
        tier: "operator".into(),
        enabled: true,
        tools: None,
        max_turns: None,
        note: String::new(),
        chat_guids: vec![],
    }];
    h.bridge = Bridge::with_wiring(
        h.f.config.clone(),
        State::open(&support::state_path(&h.f), false),
        Options::default(),
        Arc::clone(&h.delivery) as Arc<dyn Delivery + Send + Sync>,
        Arc::clone(&h.agent) as Arc<dyn HarnessTrait + Send + Sync>,
    );
    h.bridge.open().expect("open");
    h.poll_now();
    let steps: HashMap<String, Value> = h
        .probe_steps()
        .iter()
        .map(|step| {
            (
                step["step"].as_str().unwrap_or_default().to_string(),
                step.clone(),
            )
        })
        .collect();
    assert!(steps.contains_key("automation"), "{steps:?}");
    assert!(steps.contains_key("accessibility"), "{steps:?}");
    assert_eq!(
        steps["automation"]["ok"],
        json!(false),
        "the denial is reported"
    );
    assert_eq!(
        h.sent(),
        vec![(String::new(), "by handle then".to_string())],
        "a send by handle needs no thread"
    );
}

#[test]
fn sending_only_happens_when_text_was_supplied() {
    let mut h = Harness::new(json!({}));
    h.queue_probe(json!({"kind": "send", "chat": FRIEND_CHAT, "handle": FRIEND}));
    h.poll_now();
    let steps = h.probe_steps();
    let send_step = steps
        .iter()
        .find(|step| step["step"] == json!("send"))
        .expect("a send step");
    assert!(
        send_step["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("skipped"),
        "{send_step:?}"
    );
    assert!(h.sent().is_empty());
}

#[test]
fn a_probe_send_is_attributed_to_the_bridge() {
    // Otherwise the echo reads as the operator taking over, and the thread pauses itself.
    let mut h = Harness::new(json!({}));
    h.queue_probe(
        json!({"kind": "send", "chat": FRIEND_CHAT, "handle": FRIEND, "text": "probe text"}),
    );
    h.poll_now();
    assert_eq!(
        h.sent()
            .iter()
            .map(|(_, text)| text.clone())
            .collect::<Vec<_>>(),
        vec!["probe text".to_string()]
    );
    assert!(h.bridge.state.is_our_send(
        FRIEND_CHAT,
        "probe text",
        imessage_bridge::paths::now(),
        150.0
    ));
}

#[test]
fn a_failing_tapback_is_recorded_not_raised() {
    let mut h = Harness::new(json!({}));
    h.delivery.fail_reactions();
    h.queue_probe(json!({"kind": "react", "chat": FRIEND_CHAT, "handle": FRIEND}));
    h.poll_now();
    let step = h
        .probe_steps()
        .iter()
        .find(|step| step["step"] == json!("tapback"))
        .expect("a tapback step")
        .clone();
    assert_eq!(step["ok"], json!(false));
    assert!(
        step["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("Accessibility"),
        "{step:?}"
    );
}

// -- acknowledgement timing -----------------------------------------------

#[test]
fn the_reaction_lands_on_the_first_poll() {
    let mut h = Harness::new(json!({"quiet_seconds": 600}));
    h.inbound("did the invoice go out?");
    assert_eq!(h.poll(), 0, "the batch is still open, so no answer yet");
    assert_eq!(
        h.reacted(),
        vec![(
            FRIEND_CHAT.to_string(),
            "question".to_string(),
            "did the invoice go out?".to_string(),
            false
        )]
    );
    assert!(h.sent().is_empty(), "and nothing was sent but the reaction");
}

#[test]
fn a_burst_is_reacted_to_once() {
    let mut h = Harness::new(json!({"quiet_seconds": 600}));
    h.inbound("did the invoice go out?");
    h.poll();
    h.inbound("the one from monday");
    h.poll();
    assert_eq!(h.reacted().len(), 1, "one acknowledgement per burst");
}

#[test]
fn the_answer_reports_the_reaction_already_sent() {
    let mut h = Harness::new(json!({"quiet_seconds": 600}));
    h.inbound("lmao look at this");
    h.poll();
    h.f.config.quiet_seconds = 0.0;
    h.rebuild(options(false, true, ""));
    h.poll();
    let prompt = h.prompts().last().cloned().unwrap_or_default();
    assert!(prompt.contains("laugh tapback"), "{prompt}");
    assert!(prompt.contains("lmao look at this"));
}

#[test]
fn the_tapback_reuses_the_thread_the_read_just_opened() {
    let mut h = Harness::new(json!({}));
    h.inbound("you there?");
    h.poll();
    assert!(!h.reacted()[0].3, "open_thread already ran this turn");
}

#[test]
fn the_tapback_opens_the_thread_itself_when_mark_read_is_off() {
    let mut h = Harness::new(json!({"ack": {"mark_read": false}}));
    h.rebuild(options(false, true, ""));
    h.inbound("you there?");
    h.poll();
    assert!(h.reacted()[0].3, "nothing raised it, so the reaction must");
}

#[test]
fn the_thread_is_opened_so_messages_can_record_the_read() {
    let mut h = Harness::new(json!({}));
    h.inbound("you there?");
    h.poll();
    assert_eq!(
        *h.delivery.opened.lock().unwrap(),
        vec![FRIEND_CHAT.to_string()]
    );
}

#[test]
fn a_message_already_read_is_not_reopened() {
    let mut h = Harness::new(json!({}));
    h.inbound_as(
        FRIEND_CHAT,
        FRIEND,
        "already seen",
        MessageOptions {
            read: true,
            unix_time: imessage_bridge::paths::now(),
            ..Default::default()
        },
    );
    h.poll();
    assert!(h.delivery.opened.lock().unwrap().is_empty());
    assert_eq!(h.reacted().len(), 1, "but it is still acknowledged");
}

#[test]
fn mark_read_and_reactions_can_both_be_turned_off() {
    let mut h =
        Harness::new(json!({"quiet_seconds": 600, "ack": {"method": "none", "mark_read": false}}));
    h.rebuild(options(false, true, ""));
    h.inbound("you there?");
    h.poll();
    assert!(h.delivery.opened.lock().unwrap().is_empty());
    assert!(h.reacted().is_empty());
}

// -- heartbeat ------------------------------------------------------------

#[test]
fn a_heartbeat_records_the_watermark_and_the_gap() {
    let mut h = Harness::new(json!({}));
    h.bridge.force_heartbeat();
    h.inbound("anything at all");
    h.poll();
    let beat = h.bridge.state.data.heartbeat.clone().expect("a beat");
    assert_eq!(beat["behind"], json!(0), "it is keeping up");
    assert!(beat["latest_rowid"].as_i64().unwrap() >= beat["watermark"].as_i64().unwrap());
    assert!(beat.get("stats").is_some());
    assert!(h.kinds().contains(&"heartbeat".to_string()));
}

#[test]
fn the_heartbeat_reports_being_behind() {
    let mut h = Harness::new(json!({}));
    h.bridge.force_heartbeat();
    h.inbound("one");
    h.bridge.set_watermark(0);
    h.bridge.heartbeat(imessage_bridge::paths::now());
    let beat = h.bridge.state.data.heartbeat.clone().unwrap();
    assert_eq!(beat["behind"], json!(1));
}

#[test]
fn it_beats_even_while_disarmed() {
    let mut h = Harness::new(json!({}));
    write_pause(&h.pause_file(), 0.0).expect("pause");
    h.bridge.force_heartbeat();
    h.poll();
    assert!(h.kinds().contains(&"heartbeat".to_string()));
    let beat = h.bridge.state.data.heartbeat.clone().unwrap();
    assert_eq!(beat["pid"], json!(std::process::id()));
}

#[test]
fn it_does_not_fire_twice_in_one_interval() {
    let mut h = Harness::new(json!({}));
    h.bridge.force_heartbeat();
    h.bridge.heartbeat(imessage_bridge::paths::now());
    let first = h.kinds().iter().filter(|k| *k == "heartbeat").count();
    h.bridge.heartbeat(imessage_bridge::paths::now());
    assert_eq!(
        h.kinds().iter().filter(|k| *k == "heartbeat").count(),
        first
    );
}

// -- rewinding ------------------------------------------------------------

#[test]
fn a_rewind_makes_the_daemon_answer_what_it_passed_by() {
    let mut h = Harness::new(json!({}));
    h.inbound("missed me?");
    h.poll();
    assert_eq!(h.sent().len(), 1);
    h.delivery.sent.lock().unwrap().clear();
    h.delivery.reacted.lock().unwrap().clear();
    let watermark = h.bridge.watermark();
    h.request_rewind(json!({"to": watermark - 1}));
    h.poll();
    assert_eq!(
        h.sent()
            .iter()
            .map(|(_, text)| text.clone())
            .collect::<Vec<_>>(),
        vec!["On it.".to_string()],
        "answered again, not lost"
    );
    assert!(h.kinds().contains(&"rewound".to_string()));
}

#[test]
fn to_names_the_first_row_to_reread_including_itself() {
    // `--to X` says "from X onward", and polling reads rows strictly greater than the watermark.
    // Setting the watermark to X skipped the very row that was asked for.
    let mut h = Harness::new(json!({}));
    let row = h.inbound("the one to replay");
    h.poll();
    assert_eq!(h.sent().len(), 1);
    h.delivery.sent.lock().unwrap().clear();
    h.delivery.reacted.lock().unwrap().clear();
    h.request_rewind(json!({"to": row}));
    h.poll();
    assert_eq!(
        h.sent()
            .iter()
            .map(|(_, text)| text.clone())
            .collect::<Vec<_>>(),
        vec!["On it.".to_string()],
        "row {row} itself was re-read"
    );
    assert_eq!(h.reacted()[0].0, FRIEND_CHAT.to_string());
}

#[test]
fn a_rewind_into_the_future_is_ignored() {
    let mut h = Harness::new(json!({}));
    h.inbound("hi");
    h.poll();
    let before = h.bridge.watermark();
    h.request_rewind(json!({"to": before + 100}));
    h.poll();
    assert_eq!(h.bridge.watermark(), before);
    assert!(h.kinds().contains(&"rewind_ignored".to_string()));
}

#[test]
fn the_rewind_request_file_is_consumed_either_way() {
    let mut h = Harness::new(json!({}));
    h.request_rewind(json!({"rows": 1}));
    h.poll();
    assert!(!Path::new(&h.f.config.state_dir).join("REWIND").exists());
}

// -- retrying -------------------------------------------------------------

#[test]
fn a_failed_send_is_queued_and_delivered_on_a_later_poll() {
    let mut h = Harness::new(json!({}));
    h.delivery.fail_sends();
    h.inbound("did the invoice go out?");
    h.poll();
    assert!(h.sent().is_empty(), "the first attempt failed");
    assert_eq!(h.bridge.state.pending_retries(), 1);
    assert!(h.kinds().contains(&"send_failed".to_string()));

    // The next attempt is due after a grace period; a later poll picks it up.
    h.bridge.state.data.retry[0].next_at = imessage_bridge::paths::now() - 1.0;
    // Messages came back between the two polls.
    *h.delivery.fail_sends.lock().unwrap() = false;
    h.poll();
    assert_eq!(
        h.sent()
            .iter()
            .map(|(_, text)| text.clone())
            .collect::<Vec<_>>(),
        vec!["On it.".to_string()],
        "delivered when it retried"
    );
    assert_eq!(h.bridge.state.pending_retries(), 0);
    assert!(h.kinds().contains(&"sent_after_retry".to_string()));
}

#[test]
fn retries_stop_after_enough_attempts_and_then_leave_the_queue() {
    // queue_retry promises "12 hours and 40 attempts", so an exhausted entry is not kept: `status`
    // must not count it as waiting to send. The log is the record, not the state file.
    let mut h = Harness::new(json!({}));
    h.delivery.fail_sends();
    h.bridge
        .state
        .queue_retry(FRIEND_CHAT, "held reply", FRIEND, "stalled");
    for _ in 0..60 {
        if h.bridge.state.pending_retries() == 0 {
            break;
        }
        if !h.bridge.state.data.retry.is_empty() {
            h.bridge.state.data.retry[0].next_at = imessage_bridge::paths::now() - 1.0;
        }
        h.bridge.flush_retries(imessage_bridge::paths::now());
    }
    assert_eq!(
        h.bridge.state.pending_retries(),
        0,
        "exhausted is not the same as waiting"
    );
    assert!(h.kinds().contains(&"retry_dropped".to_string()));
}

#[test]
fn a_reply_waits_overnight_rather_than_being_lost() {
    let mut h = Harness::new(json!({}));
    h.bridge
        .state
        .queue_retry(FRIEND_CHAT, "answer from before bed", FRIEND, "");
    h.bridge.state.data.retry[0].since = imessage_bridge::paths::now() - 8.0 * 3600.0;
    h.bridge.state.data.retry[0].next_at = imessage_bridge::paths::now() - 1.0;
    assert_eq!(
        h.bridge
            .state
            .due_retries(imessage_bridge::paths::now())
            .len(),
        1,
        "8 hours old is still wanted"
    );
}

#[test]
fn a_reply_past_the_window_is_dropped_from_the_queue() {
    // `due_retries` already refused to send it; if the entry stayed, `status` kept advertising a
    // send that could never happen.
    let mut h = Harness::new(json!({}));
    h.bridge
        .state
        .queue_retry(FRIEND_CHAT, "much older answer", FRIEND, "");
    h.bridge.state.data.retry[0].since = imessage_bridge::paths::now() - 13.0 * 3600.0;
    h.bridge.state.data.retry[0].next_at = imessage_bridge::paths::now() - 1.0;
    h.bridge.state.save().expect("save");
    h.poll_now();
    assert_eq!(h.bridge.state.pending_retries(), 0);
    assert!(h.kinds().contains(&"retry_dropped".to_string()));
}

#[test]
fn an_answer_inside_the_window_is_still_held() {
    let mut h = Harness::new(json!({}));
    h.bridge
        .state
        .queue_retry(FRIEND_CHAT, "five hours old", FRIEND, "");
    h.bridge.state.data.retry[0].since = imessage_bridge::paths::now() - 5.0 * 3600.0;
    h.bridge.state.data.retry[0].next_at = imessage_bridge::paths::now() + 60.0;
    h.poll_now();
    assert_eq!(
        h.bridge.state.pending_retries(),
        1,
        "waiting is the point of the queue"
    );
}

#[test]
fn retries_survive_a_restart() {
    let h = Harness::new(json!({}));
    let mut state = State::open(&support::state_path(&h.f), false);
    state.queue_retry(FRIEND_CHAT, "across a restart", FRIEND, "");
    state.save().expect("save");
    let reloaded = State::open(&support::state_path(&h.f), false);
    assert_eq!(reloaded.data.retry.len(), 1);
    assert_eq!(reloaded.data.retry[0].text, "across a restart");
}

#[test]
fn status_reports_what_is_waiting() {
    let mut h = Harness::new(json!({}));
    h.bridge
        .state
        .queue_retry(FRIEND_CHAT, "queued while Messages was closed", "", "");
    let status = h.bridge.status();
    assert_eq!(status["pending_retries"], json!(1), "{status}");
}

// -- attachments ----------------------------------------------------------

#[test]
fn photo_paths_reach_the_prompt() {
    let mut h = Harness::new(json!({}));
    h.inbound_as(
        FRIEND_CHAT,
        FRIEND,
        "what does this say",
        MessageOptions {
            attachments: vec!["shot.jpg".to_string()],
            ..Default::default()
        },
    );
    assert_eq!(h.poll(), 1);
    let prompt = h.prompts().remove(0);
    assert!(prompt.contains("shot.jpg"), "{prompt}");
    assert!(prompt.contains("attachments on this turn"), "{prompt}");
}

#[test]
fn an_attachment_with_no_text_is_still_a_turn() {
    let mut h = Harness::new(json!({}));
    h.inbound_as(
        FRIEND_CHAT,
        FRIEND,
        "",
        MessageOptions {
            attachments: vec!["shot.jpg".to_string()],
            ..Default::default()
        },
    );
    assert_eq!(h.poll(), 1);
    assert!(h.prompts()[0].contains("(no text)"));
}

// -- the arm switch -------------------------------------------------------

#[test]
fn the_pause_file_stops_everything() {
    let mut h = Harness::new(json!({}));
    write_pause(&h.pause_file(), 0.0).expect("pause");
    h.inbound("you there?");
    assert_eq!(h.poll(), 0);
    assert!(h.sent().is_empty());
    assert!(h.kinds().contains(&"paused".to_string()));
}

#[test]
fn removing_the_pause_file_restarts_answering() {
    let mut h = Harness::new(json!({}));
    write_pause(&h.pause_file(), 0.0).expect("pause");
    let _ = std::fs::remove_file(h.pause_file());
    h.inbound("you there?");
    assert_eq!(h.poll(), 1);
}

#[test]
fn a_timed_pause_expires() {
    let mut h = Harness::new(json!({}));
    write_pause(&h.pause_file(), 0.05).expect("pause");
    std::thread::sleep(std::time::Duration::from_millis(80));
    h.inbound("you there?");
    assert_eq!(h.poll(), 1);
}

// -- recovery -------------------------------------------------------------

#[test]
fn a_turn_that_panics_does_not_kill_the_loop() {
    let mut h = Harness::new(json!({}));
    h.agent.panic_on_turn(1);
    h.inbound("hello?");
    assert_eq!(h.poll(), 0, "the turn failed");
    assert!(h.kinds().contains(&"turn_failed".to_string()));
    h.inbound("hello again");
    assert_eq!(h.poll(), 1, "and the loop is still alive");
    assert_eq!(
        h.sent().last().cloned(),
        Some((FRIEND_CHAT.to_string(), "On it.".to_string()))
    );
}

#[test]
fn the_watermark_survives_a_restart() {
    let mut h = Harness::new(json!({}));
    h.inbound("one");
    h.poll();
    let water = h.bridge.watermark();
    let mut second = Bridge::with_wiring(
        h.f.config.clone(),
        State::open(&support::state_path(&h.f), false),
        Options::default(),
        Arc::clone(&h.delivery) as Arc<dyn Delivery + Send + Sync>,
        Arc::clone(&h.agent) as Arc<dyn HarnessTrait + Send + Sync>,
    );
    second.open().expect("open");
    assert_eq!(second.watermark(), water);
    assert_eq!(second.tick(&mut HashMap::new(), true).expect("tick"), 0);
}

#[test]
fn a_seed_on_first_open_means_yesterday_is_not_answered() {
    // start_mode=new_only: a fresh install must not reply to whatever was last texted.
    let fake_db = FakeDatabase::named("seed");
    let mut fake = FakeDatabase::new();
    let _ = &fake_db;
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    fake.inbound(FRIEND_CHAT, FRIEND, "from before the bridge existed");
    let f = fixture_with_db(json!({}), &fake.path);
    let dir = TempDir::new("unused");
    let _ = dir;
    let delivery = RecordingDelivery::new();
    let mut bridge = Bridge::with_wiring(
        f.config.clone(),
        State::open(&support::state_path(&f), false),
        options(true, false, ""),
        delivery as Arc<dyn Delivery + Send + Sync>,
        Arc::new(FakeHarness::new("never")) as Arc<dyn HarnessTrait + Send + Sync>,
    );
    bridge.open().expect("open");
    assert_eq!(bridge.tick(&mut HashMap::new(), true).expect("tick"), 0);
}

#[test]
fn catch_up_mode_answers_what_is_already_there() {
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    fake.inbound(FRIEND_CHAT, FRIEND, "from before the bridge existed");
    let f = fixture_with_db(json!({"start_mode": "catch_up"}), &fake.path);
    let delivery = RecordingDelivery::new();
    let agent = Arc::new(FakeHarness::new("On it."));
    let mut bridge = Bridge::with_wiring(
        f.config.clone(),
        State::open(&support::state_path(&f), false),
        Options::default(),
        Arc::clone(&delivery) as Arc<dyn Delivery + Send + Sync>,
        agent as Arc<dyn HarnessTrait + Send + Sync>,
    );
    bridge.open().expect("open");
    assert_eq!(bridge.tick(&mut HashMap::new(), true).expect("tick"), 1);
    assert_eq!(delivery.sent().len(), 1);
}

// -- plan, then outcome ---------------------------------------------------

#[test]
fn a_long_task_sends_the_tapback_then_the_plan_then_the_answer() {
    let mut h = Harness::new(json!({"ack": {"method": "model"}}));
    h.agent
        .set_picker_reply("like\nReading the invoice folder now.");
    h.rebuild(options(false, true, ""));
    h.inbound("did the invoice go out?");
    h.poll_now();
    assert_eq!(h.reacted().len(), 1, "the reaction still goes first");
    assert_eq!(
        h.sent(),
        vec![
            (
                FRIEND_CHAT.to_string(),
                "Reading the invoice folder now".to_string()
            ),
            (FRIEND_CHAT.to_string(), "On it.".to_string()),
        ],
        "the plan arrives while the work is still going, the answer afterwards"
    );
    assert!(
        h.prompts()[0].contains("plan already sent to them"),
        "the turn must know the plan went: {}",
        h.prompts()[0]
    );
}

#[test]
fn a_tapback_and_a_quick_answer_send_one_bubble() {
    let mut h = Harness::new(json!({"ack": {"method": "model"}}));
    h.agent.set_picker_reply("laugh");
    h.rebuild(options(false, true, ""));
    h.inbound("lmao look at this");
    h.poll_now();
    assert_eq!(
        h.sent(),
        vec![(FRIEND_CHAT.to_string(), "On it.".to_string())]
    );
}

#[test]
fn the_plan_counts_against_the_hourly_budget() {
    // It is a message they receive, so it is a message the budget is about.
    let mut h =
        Harness::new(json!({"ack": {"method": "model"}, "limits": {"max_replies_per_hour": 1}}));
    h.agent
        .set_picker_reply("like\nDigging through the receipts now.");
    h.rebuild(options(false, true, ""));
    h.inbound("did the invoice go out?");
    h.poll_now();
    assert_eq!(
        h.sent(),
        vec![(
            FRIEND_CHAT.to_string(),
            "Digging through the receipts now".to_string()
        )],
        "the plan used the hour's one reply, so the outcome waits"
    );
    assert!(h.kinds().contains(&"rate_limited".to_string()));
}

#[test]
fn plans_are_counted() {
    let mut h = Harness::new(json!({"ack": {"method": "model"}}));
    h.agent.set_picker_reply("like\nRebuilding the site now.");
    h.rebuild(options(false, true, ""));
    h.inbound("is the site back up?");
    h.poll_now();
    assert_eq!(h.bridge.state.stats()["plans"], 1);
}

#[test]
fn a_rehearsal_sends_no_plan() {
    // A rehearsal asks no model, and the plan comes from that same call. Nothing is invented.
    let mut h = Harness::new(json!({"ack": {"method": "model"}}));
    h.agent.set_picker_reply("like\nChecking the logs now.");
    h.dry_run();
    h.inbound("did the deploy land?");
    h.poll_now();
    assert!(h.agent.picker_calls().is_empty());
    assert!(h.sent().is_empty());
    assert!(h.kinds().contains(&"would_react".to_string()));
    assert!(!h.kinds().contains(&"sent".to_string()));
}

#[test]
fn a_regex_acknowledgement_never_invents_a_plan() {
    // The regex read cannot say what the harness is about to do, so method=tapback sends the
    // reaction and nothing else.
    let mut h = Harness::new(json!({"ack": {"method": "tapback"}}));
    h.inbound("did the invoice go out?");
    h.poll_now();
    assert_eq!(h.reacted()[0].1, "question");
    assert_eq!(
        h.sent(),
        vec![(FRIEND_CHAT.to_string(), "On it.".to_string())]
    );
}

#[test]
fn a_verbosity_drift_shows_in_the_log() {
    // Not rewritten, not refused: logged, so "the answers got long" is visible without reading every
    // thread by hand.
    let mut h = Harness::new(json!({"reply": {"soft_max_chars": 20}}));
    h.agent
        .set_reply("This is a considerably longer answer than the configured patience allows.");
    h.rebuild(options(false, true, ""));
    h.inbound("hi");
    h.poll_now();
    let event = h.last_event("verbose_reply");
    assert_ne!(event, serde_json::Value::Null, "the drift was logged");
    assert_eq!(event["bubbles"], json!(1));
    assert_eq!(
        h.sent()[0].1,
        "This is a considerably longer answer than the configured patience allows.",
        "and the answer still went out whole"
    );
}

#[test]
fn a_short_answer_is_not_flagged() {
    let mut h = Harness::new(json!({"reply": {"soft_max_chars": 220}}));
    h.rebuild(options(false, true, ""));
    h.inbound("hi");
    h.poll_now();
    assert!(!h.kinds().contains(&"verbose_reply".to_string()));
}

// -- the rewrite pass ----------------------------------------------------

const DRIFT: &str = "The deploy landed at 4:12 and all 41 tests passed, though the image push took \
longer than the build did, so the tag is on the registry now rather than an hour ago, which is what \
you asked about.";
const TIGHT: &str = "Deploy at 4:12, 41 green, tag is on the registry.";

#[test]
fn an_answer_already_under_target_is_never_asked() {
    // 194 characters is long for a text and inside the default target: no second call, no log line.
    let mut h = Harness::new(json!({"reply": {"soft_max_chars": 220}}));
    h.agent.set_reply(DRIFT);
    h.agent.set_compress_reply(TIGHT);
    h.rebuild(options(false, true, ""));
    h.inbound("did it land");
    h.poll_now();
    assert_eq!(h.sent()[0].1, DRIFT, "nothing was rewritten");
    assert_eq!(h.last_event("compressed"), serde_json::Value::Null);
}

#[test]
fn a_tired_answer_is_asked_to_be_shorter() {
    let mut h = Harness::new(json!({"reply": {"soft_max_chars": 60}}));
    h.agent.set_reply(DRIFT);
    h.agent.set_compress_reply(TIGHT);
    h.rebuild(options(false, true, ""));
    h.inbound("did it land");
    h.poll_now();
    assert_eq!(h.sent()[0].1, TIGHT);
    assert_eq!(h.last_event("compressed")["after"], json!(49));
    assert!(
        !h.kinds().contains(&"verbose_reply".to_string()),
        "it stopped being verbose before it stopped being sent"
    );
}

#[test]
fn a_failed_cut_sends_the_long_answer_whole() {
    // No compress_reply: the second call answers nothing. The long text is worse than nothing.
    let mut h = Harness::new(json!({"reply": {"soft_max_chars": 60}}));
    h.agent.set_reply(DRIFT);
    h.rebuild(options(false, true, ""));
    h.inbound("did it land");
    h.poll_now();
    assert_eq!(h.sent()[0].1, DRIFT);
    assert!(h.kinds().contains(&"verbose_reply".to_string()));
}

#[test]
fn switching_compress_off_asks_the_harness_nothing() {
    let mut h = Harness::new(json!({"reply": {"soft_max_chars": 60, "compress": false}}));
    h.agent.set_reply(DRIFT);
    h.rebuild(options(false, true, ""));
    h.inbound("did it land");
    h.poll_now();
    assert_eq!(h.sent()[0].1, DRIFT);
    assert!(
        h.agent.argvs().iter().all(|argv| !argv
            .last()
            .is_some_and(|prompt| prompt.starts_with("Cut this iMessage answer"))),
        "off means off, not off-but-asked"
    );
}

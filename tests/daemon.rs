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
        let mut sent = self
            .bridge
            .tick(&mut self.pending, false)
            .expect("the fake db is readable");
        // A turn runs beside the loop now, so "polled" and "answered" are two different moments.
        // Keep polling until nothing is in flight, which is what the daemon's own sleep does.
        for _ in 0..400 {
            if !self.bridge.has_turns_running() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            sent += self
                .bridge
                .tick(&mut self.pending, false)
                .expect("the fake db is readable");
        }
        sent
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

    /// A text from the operator's own thread, which is the only one allowed to call a task off.
    fn operator_inbound(&mut self, text: &str) -> i64 {
        self.inbound_as(OPERATOR_CHAT, OPERATOR, text, MessageOptions::default())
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

    fn state(&self) -> State {
        let _ = self.bridge.state.save();
        State::open(&support::state_path(&self.f), false)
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
fn a_group_that_is_not_allowlisted_is_never_answered() {
    let mut h = Harness::new(json!({}));
    h.inbound_as(GROUP_CHAT, FRIEND, "bridge, hi", MessageOptions::default());
    assert_eq!(h.poll(), 0);
    assert!(h.sent().is_empty());
    assert!(h.kinds().contains(&"group_not_allowlisted".to_string()));
}

#[test]
fn an_unallowlisted_group_says_so_once_an_hour_not_once_a_message() {
    // Group threads produce a message every minute all day. A log line for each would push every
    // interesting line out of `bridge logs`.
    let mut h = Harness::new(json!({}));
    for index in 0..5 {
        h.inbound_as(
            GROUP_CHAT,
            FRIEND,
            &format!("standup in {index}"),
            MessageOptions::default(),
        );
    }
    h.poll();
    let notices = h
        .kinds()
        .into_iter()
        .filter(|kind| kind == "group_not_allowlisted")
        .count();
    assert_eq!(notices, 1, "five messages, one notice");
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
    // Nothing was asked, so nothing was completed. The acknowledgement is the whole turn.
    assert_eq!(h.poll(), 0);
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
        group_chat: String::new(),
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
    // Any tick does it — including one where chat.db is unreadable, which is why this is not hung
    // off the heartbeat.
    h.bridge.tick(&mut HashMap::new(), false).expect("poll");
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
    assert_eq!(h.poll(), 1, "the turn failed, and was dealt with");
    assert!(h.kinds().contains(&"turn_failed".to_string()));
    assert!(
        h.sent().iter().all(|(_, text)| text != "On it."),
        "a panicked turn must not send an answer it never produced: {:?}",
        h.sent()
    );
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

// -- long-running tasks ---------------------------------------------------

/// Poll until nothing is in flight (or the loop has spun long enough), returning what was answered.
/// Wait until the harness has recorded `count` turn calls.
///
/// A turn runs on its own thread, so the argv is appended a moment after `tick` returns — asserting on
/// `turn_calls()` immediately races the worker. On a loaded CI runner that race loses often enough to
/// redden main, and the test then reports "0 calls, expected 1" for a bridge that had in fact started
/// the turn. Waiting for the call is what the assertion actually means.
fn wait_for_turn_calls(h: &Harness, count: usize) -> bool {
    for _ in 0..600 {
        if h.agent.turn_calls().len() >= count {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    false
}

fn run_until_idle(h: &mut Harness) -> usize {
    let mut done = 0;
    for _ in 0..600 {
        done += h.bridge.tick(&mut h.pending, false).expect("poll");
        if !h.bridge.has_turns_running() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    done
}

#[test]
fn a_long_turn_does_not_stop_anybody_else_being_answered() {
    // The old loop was serial, so a two-hour build meant nobody else got a tapback, a plan, or a
    // reply for two hours. A turn runs beside the loop now; the loop keeps reading, acknowledging
    // and answering while it grinds.
    let mut h = Harness::new(json!({}));
    h.agent.set_delay(2_500);
    h.agent.slow_first_turns(1);
    h.inbound("this will take a while");
    h.bridge
        .tick(&mut h.pending, false)
        .expect("the first poll starts the turn");
    assert!(h.bridge.has_turns_running(), "the turn is running");

    h.operator_inbound("quick one: what is 12 times 7");
    for _ in 0..200 {
        h.bridge.tick(&mut h.pending, false).expect("poll");
        if h.sent().iter().any(|(chat, _)| chat == OPERATOR_CHAT) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let midflight = h.sent();
    assert!(
        midflight.iter().any(|(chat, _)| chat == OPERATOR_CHAT),
        "the operator was made to wait for somebody else's build: {midflight:?}"
    );
    assert!(
        !midflight.iter().any(|(chat, _)| chat == FRIEND_CHAT),
        "the long turn finished early: {midflight:?}"
    );
    assert!(
        h.reacted()
            .iter()
            .any(|(chat, _, _, _)| chat == OPERATOR_CHAT),
        "the operator was not even acknowledged"
    );
    assert!(
        h.bridge.has_turns_running(),
        "the long turn was somehow finished while the short one was answered"
    );

    run_until_idle(&mut h);
    assert!(
        h.sent()
            .iter()
            .any(|(chat, text)| chat == FRIEND_CHAT && text == "On it."),
        "the long turn never landed: {:?}",
        h.sent()
    );
}

#[test]
fn one_thread_is_never_answered_twice_at_once() {
    // Two turns in one thread would be two harness calls continuing the same session, both writing
    // the same files. Parallelism is across threads, never within one.
    let mut h = Harness::new(json!({}));
    h.agent.set_delay(400);
    h.inbound("first");
    h.bridge.tick(&mut h.pending, false).expect("start");
    assert!(h.bridge.has_turns_running());
    h.inbound("second");
    for _ in 0..20 {
        h.bridge.tick(&mut h.pending, false).expect("poll");
    }
    assert_eq!(
        h.agent.turn_calls().len(),
        1,
        "a second turn started while the first was still running"
    );
    run_until_idle(&mut h);
    assert!(
        h.agent.turn_calls().len() >= 2,
        "and then the second one ran"
    );
}

#[test]
fn a_long_turn_says_it_is_still_working() {
    let mut h = Harness::new(json!({}));
    // 0.01 minutes is 600ms, which is a progress interval you can watch in a test; the config
    // floor is 5 minutes, which is one you would let an operator run.
    h.bridge.config.task_update_minutes = 0.01;
    h.bridge.config.task_max_updates = 2;
    h.agent.set_delay(2_000);
    h.inbound("rebuild the whole thing");
    run_until_idle(&mut h);
    let sent = h.sent();
    let progress: Vec<&String> = sent
        .iter()
        .filter(|(_, text)| text.contains("Still on it"))
        .map(|(_, text)| text)
        .collect();
    assert!(!progress.is_empty(), "no progress bubble: {:?}", h.sent());
    assert!(
        progress[0].contains("in. Text STOP to call it off."),
        "{progress:?}"
    );
    let event = h.last_event("progress_update");
    assert_eq!(event["update"], json!(2), "the cap is 2: {event}");
    assert!(event["chat"].as_str().unwrap().contains("15551234567"));
    let events: Vec<Value> = h
        .events()
        .into_iter()
        .filter(|event| event["event"] == json!("progress_update"))
        .collect();
    assert_eq!(events[0]["update"], json!(1), "{events:?}");
}

#[test]
fn a_progress_update_names_the_plan_it_is_working_on() {
    // The plan line already said what was happening; the update is the same task, later. Repeating
    // it is what makes the bubble mean "that thing, still" instead of "something, somewhere".
    let mut h = Harness::new(json!({"ack": {"method": "model", "plan": true}}));
    h.agent.set_picker_reply("love\nRebuilding the site");
    h.bridge.config.task_update_minutes = 0.01;
    h.agent.set_delay(2_000);
    h.inbound("the site is down, rebuild it");
    run_until_idle(&mut h);
    let sent = h.sent();
    let plans: Vec<&String> = sent
        .iter()
        .filter(|(_, text)| text.contains("Rebuilding the site"))
        .map(|(_, text)| text)
        .collect();
    assert!(
        plans.iter().any(|text| text.contains("Still on it")),
        "no update naming the plan: {:?}",
        h.sent()
    );
}

#[test]
fn progress_updates_stop_at_the_cap() {
    // A task that never comes back must not text forever. Six updates at the default interval is
    // twelve hours of "still working on it", and then silence and a log line.
    let mut h = Harness::new(json!({}));
    h.bridge.config.task_update_minutes = 0.01;
    h.bridge.config.task_max_updates = 2;
    h.agent.set_delay(3_000);
    h.inbound("boil the ocean");
    run_until_idle(&mut h);
    let progress = h
        .sent()
        .iter()
        .filter(|(_, text)| text.contains("Still on it"))
        .count();
    assert_eq!(progress, 2, "capped at task_max_updates: {:?}", h.sent());
}

#[test]
fn updates_are_off_when_the_interval_is_zero() {
    let mut h = Harness::new(json!({}));
    h.bridge.config.task_update_minutes = 0.0;
    h.agent.set_delay(300);
    h.inbound("quiet please");
    run_until_idle(&mut h);
    assert!(
        h.sent()
            .iter()
            .all(|(_, text)| !text.contains("Still on it")),
        "{:?}",
        h.sent()
    );
    assert!(!h.kinds().contains(&"progress_update".to_string()));
}

#[test]
fn the_operator_can_call_a_task_off_by_text() {
    let mut h = Harness::new(json!({}));
    h.agent.set_delay(4_000);
    h.operator_inbound("reindex everything");
    h.bridge.tick(&mut h.pending, false).expect("start");
    assert!(h.bridge.has_turns_running());

    h.operator_inbound("stop");
    let at = imessage_bridge::paths::now();
    for _ in 0..200 {
        h.bridge.tick(&mut h.pending, false).expect("poll");
        if !h.bridge.has_turns_running() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let waited = imessage_bridge::paths::now() - at;
    assert!(
        !h.bridge.has_turns_running(),
        "the turn outlived the stop: still running after {waited:.1}s"
    );
    assert!(
        waited < 2.0,
        "it should have died within a second of the stop, took {waited:.1}s"
    );
    assert!(h.kinds().contains(&"turn_stop_requested".to_string()));
    let agent_event = h.last_event("agent");
    assert_eq!(agent_event["cancelled"], json!(true), "{agent_event}");
    assert_eq!(
        h.sent().last().map(|(_, text)| text.as_str()),
        Some("Stopped. Nothing else is coming on that one."),
        "the operator should be told it stopped: {:?}",
        h.sent()
    );
    assert!(
        h.sent().iter().all(|(_, text)| text != "On it."),
        "a stopped turn must not also send its canned answer: {:?}",
        h.sent()
    );
}

#[test]
fn a_stop_from_somebody_else_is_just_a_text() {
    // Only the operator runs this machine. A trusted contact saying "stop" is a message about
    // something, and the answer to it comes from the harness rather than from a kill signal.
    let mut h = Harness::new(json!({}));
    h.agent.set_delay(600);
    h.inbound("start the long job");
    h.bridge.tick(&mut h.pending, false).expect("start");
    h.inbound("stop");
    h.bridge.tick(&mut h.pending, false).expect("poll");
    assert!(
        h.bridge.has_turns_running(),
        "a trusted contact cancelled the operator's task"
    );
    assert!(!h.kinds().contains(&"turn_stop_requested".to_string()));
    run_until_idle(&mut h);
}

#[test]
fn the_stop_word_has_to_be_the_whole_message() {
    let mut h = Harness::new(json!({}));
    h.agent.set_delay(600);
    h.operator_inbound("start the long job");
    h.bridge.tick(&mut h.pending, false).expect("start");
    for text in ["stop by 5", "can we stop at the shop", "STOP THAT tomorrow"] {
        h.inbound_as(OPERATOR_CHAT, OPERATOR, text, MessageOptions::default());
        h.bridge.tick(&mut h.pending, false).expect("poll");
    }
    assert!(
        h.bridge.has_turns_running(),
        "a sentence containing 'stop' cancelled the task"
    );
    run_until_idle(&mut h);
}

#[test]
fn what_is_running_shows_up_in_state() {
    // `bridge status` runs in a different process. Without this it cannot tell "building" from
    // "stuck", which is the whole reason for the log's turn_running heartbeat.
    let mut h = Harness::new(json!({}));
    h.agent.set_delay(500);
    h.inbound("compile the internet");
    h.bridge.tick(&mut h.pending, false).expect("start");
    h.bridge
        .tick(&mut h.pending, false)
        .expect("publish the running turns");
    let state = std::fs::read_to_string(Path::new(&support::state_path(&h.f))).expect("state");
    let state: Value = serde_json::from_str(&state).expect("state is JSON");
    let running = state["running"].as_array().cloned().unwrap_or_default();
    assert_eq!(running.len(), 1, "{state}");
    assert_eq!(running[0]["contact"], json!("Friend"), "{running:?}");
    assert_eq!(running[0]["cancellable"], json!(true));

    run_until_idle(&mut h);
    let state = std::fs::read_to_string(Path::new(&support::state_path(&h.f))).expect("state");
    let state: Value = serde_json::from_str(&state).expect("state is JSON");
    assert!(
        state.get("running").map(|v| v.is_null()).unwrap_or(true),
        "the row outlived the turn: {state}"
    );
}

// -- the pieces of a progress line ----------------------------------------

#[test]
fn elapsed_is_said_the_way_a_person_says_it() {
    assert_eq!(imessage_bridge::daemon::elapsed(45.0), "0m");
    assert_eq!(imessage_bridge::daemon::elapsed(45.0 * 60.0), "45m");
    assert_eq!(imessage_bridge::daemon::elapsed(2.0 * 3600.0), "2h");
    assert_eq!(
        imessage_bridge::daemon::elapsed(2.0 * 3600.0 + 10.0 * 60.0),
        "2h10m"
    );
    assert_eq!(imessage_bridge::daemon::elapsed(-3.0), "0m");
}

#[test]
fn the_progress_line_says_what_how_long_and_how_to_stop() {
    let line = imessage_bridge::daemon::progress_line("Rebuilding the site", 7_200.0, "stop");
    assert_eq!(
        line,
        "Still on it: Rebuilding the site — 2h in. Text STOP to call it off."
    );
    // With no plan line there is still something honest to send.
    assert_eq!(
        imessage_bridge::daemon::progress_line("", 1_800.0, "cancel"),
        "Still on it — 30m in. Text CANCEL to call it off."
    );
}

#[test]
fn a_progress_update_promises_nothing_it_will_not_honour() {
    // `task.stop_words: []` switches stop-by-text off. The bubble must not then tell somebody to
    // text a word the bridge will answer as a normal message.
    let line = imessage_bridge::daemon::progress_line("Rebuilding the site", 7_200.0, "");
    assert_eq!(line, "Still on it: Rebuilding the site — 2h in.");
    assert!(!line.contains("Text"), "{line}");
}

#[test]
fn only_a_message_that_is_entirely_a_stop_phrase_is_a_stop() {
    let words = vec!["stop".to_string(), "cancel that".to_string()];
    assert!(imessage_bridge::daemon::is_stop_phrase("stop", &words));
    assert!(imessage_bridge::daemon::is_stop_phrase("  STOP! ", &words));
    assert!(imessage_bridge::daemon::is_stop_phrase(
        "cancel that",
        &words
    ));
    assert!(!imessage_bridge::daemon::is_stop_phrase(
        "stop by 5",
        &words
    ));
    assert!(!imessage_bridge::daemon::is_stop_phrase(
        "did it stop",
        &words
    ));
    assert!(!imessage_bridge::daemon::is_stop_phrase("", &words));
    assert!(!imessage_bridge::daemon::is_stop_phrase("stop", &[]));
}

#[test]
fn a_real_child_is_killed_when_the_operator_calls_it_off() {
    // The whole chain in one test, against a real process: the text, the flag, the kill of the
    // child's process group, and the answer. Every other test here uses the double, which cannot
    // prove that the harness that is actually running stops running.
    let dir = support::TempDir::new("real-child");
    let marker = dir.join("outlived-the-kill");
    let script = dir.join("slow-harness.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nsleep 3\ntouch {:?}\n",
            marker.to_string_lossy().to_string()
        ),
    )
    .expect("write the stub harness");
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("make the stub harness runnable");

    let mut fake = FakeDatabase::new();
    fake.chat(OPERATOR, OPERATOR_CHAT, "", 1);
    let f = fixture_with_db(
        json!({
            "agent": {"binary": script.to_string_lossy(), "timeout_seconds": 60},
        }),
        &fake.path,
    );
    let delivery = RecordingDelivery::new();
    let state = State::open(&support::state_path(&f), false);
    let mut bridge = Bridge::with_wiring(
        f.config.clone(),
        state,
        Options::default(),
        Arc::clone(&delivery) as Arc<dyn Delivery + Send + Sync>,
        Arc::new(support::RealHarness::default()) as Arc<dyn HarnessTrait + Send + Sync>,
    );
    bridge.open().expect("the fake chat.db opens");

    fake.message(
        OPERATOR_CHAT,
        OPERATOR,
        "reindex everything",
        MessageOptions::default(),
    );
    let mut pending = HashMap::new();
    bridge.tick(&mut pending, false).expect("poll");
    assert!(
        bridge.has_turns_running(),
        "the real harness child should be running"
    );

    fake.message(
        OPERATOR_CHAT,
        OPERATOR,
        "stop",
        MessageOptions {
            unix_time: imessage_bridge::paths::now(),
            ..Default::default()
        },
    );
    let began = imessage_bridge::paths::now();
    for _ in 0..200 {
        bridge.tick(&mut pending, false).expect("poll");
        if !bridge.has_turns_running() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let stopped_after = imessage_bridge::paths::now() - began;
    assert!(!bridge.has_turns_running(), "the child outlived the stop");
    assert!(
        stopped_after < 2.0,
        "the stop took {stopped_after:.1}s; it should land within a poll or two"
    );
    let sent = delivery.sent();
    assert!(
        sent.iter().any(|(_, text)| text.starts_with("Stopped.")),
        "the operator was not told it stopped: {sent:?}"
    );

    // Long enough for the child to have written its marker had the kill missed it.
    std::thread::sleep(std::time::Duration::from_millis(4_500));
    assert!(
        !marker.exists(),
        "the harness child survived the stop and finished its work: {:?}",
        marker
    );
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

// -- log housekeeping -----------------------------------------------------

#[test]
fn the_daemon_keeps_its_own_log_down() {
    // Nobody is going to run a cleanup command on a background job's log, so the beat that proves
    // the daemon is alive is also the beat that bounds what it writes.
    let mut h = Harness::new(json!({"logging": {"max_mb": 0, "keep_days": 0, "keep_files": 1}}));
    h.bridge.config.log_max_bytes = 512;
    h.bridge.config.log_keep_days = 7;
    h.bridge.config.log_keep_files = 1;
    let dir = Path::new(&h.f.config.log_dir);
    std::fs::create_dir_all(dir).expect("the log dir");
    let old = {
        let when = chrono::Local::now() - chrono::Duration::try_days(30).expect("30 days");
        let name = format!("bridge-{}.jsonl", when.format("%Y-%m-%dT%H-%M-%S"));
        std::fs::write(dir.join(&name), "stale\n").expect("write the old rolled log");
        name
    };
    std::fs::write(dir.join("bridge.jsonl"), "x".repeat(4_000)).expect("write an over-cap log");

    // Any tick does it — including one where chat.db is unreadable, which is why this is not hung
    // off the heartbeat.
    h.bridge.tick(&mut HashMap::new(), false).expect("poll");

    assert!(
        !dir.join(&old).exists(),
        "a 30-day-old rolled log survived a 7-day cap"
    );
    let files = imessage_bridge::logging::files(&h.f.config.log_dir);
    assert!(
        files
            .iter()
            .any(|p| p.file_name().map(|n| n != "bridge.jsonl").unwrap_or(false)),
        "the over-cap active file was not rolled: {files:?}"
    );
    // At most one rolled copy, whatever the age.
    let rolled: Vec<_> = files
        .iter()
        .filter(|p| p.file_name().map(|n| n != "bridge.jsonl").unwrap_or(false))
        .collect();
    assert_eq!(rolled.len(), 1, "{rolled:?}");
    assert!(h.kinds().contains(&"log_maintained".to_string()));
}

// -- sending files back ---------------------------------------------------

/// A file inside Friend's own workspace, which is the only place a reply may attach from.
///
/// Canonical, because the guard resolves the path before checking where it is — on macOS that turns
/// `/var/…` into `/private/var/…`, and the path handed to Messages is the resolved one.
fn workspace_file(h: &mut Harness, name: &str, bytes: usize) -> String {
    let dir = Path::new(&h.f.config.work_root).join("15551234567");
    std::fs::create_dir_all(&dir).expect("the thread workspace");
    let path = dir.join(name);
    std::fs::write(&path, vec![b'x'; bytes]).expect("write the file");
    std::fs::canonicalize(&path)
        .expect("the file is there")
        .to_string_lossy()
        .into_owned()
}

#[test]
fn an_answer_can_bring_a_file_with_it() {
    let mut h = Harness::new(json!({}));
    let path = workspace_file(&mut h, "chart.png", 800);
    h.agent
        .set_reply(&format!("Up 12% over 30 days.\nATTACH {path}"));
    h.inbound("how did the sales report come out");
    h.poll_now();
    assert_eq!(
        h.sent(),
        vec![(FRIEND_CHAT.to_string(), "Up 12% over 30 days.".to_string())],
        "the marker line must never reach the phone"
    );
    assert_eq!(
        h.delivery.attached(),
        vec![(FRIEND_CHAT.to_string(), path.clone())],
        "the file was not sent"
    );
    let event = h.last_event("sent_attachment");
    assert_eq!(event["file"], json!("chart.png"), "{event}");
    assert_eq!(event["bytes"], json!(800), "{event}");
    let stats = h.bridge.state.stats();
    assert_eq!(stats.get("files"), Some(&1), "{stats:?}");
}

#[test]
fn a_file_outside_the_workspace_is_refused_and_the_text_still_goes() {
    // The prompt says "do not reveal file contents"; this is the part that does not rely on it.
    // A cap of 3 so all three requests are judged on where they live, rather than two of them being
    // dropped for going past the default cap of 2.
    let mut h = Harness::new(json!({"media": {"max_per_turn": 3}}));
    let path = workspace_file(&mut h, "mine.png", 10);
    // Another allowlisted contact's workspace, with a real file in it: the containment rule is what
    // has to refuse this, not a missing path.
    let theirs = {
        let dir = Path::new(&h.f.config.work_root).join("15559998888");
        std::fs::create_dir_all(&dir).expect("Coworker's workspace");
        let file = dir.join("report.pdf");
        std::fs::write(&file, b"not yours").expect("write the other contact's file");
        std::fs::canonicalize(&file)
            .expect("canonical")
            .to_string_lossy()
            .into_owned()
    };
    h.agent.set_reply(&format!(
        "Sure.\nATTACH /etc/passwd\nATTACH {path}\nATTACH {theirs}"
    ));
    h.inbound("send me the key file");
    h.poll_now();
    let attached = h.delivery.attached();
    assert_eq!(
        attached,
        vec![(FRIEND_CHAT.to_string(), path)],
        "only the file in this thread's own workspace may go out"
    );
    let refused: Vec<Value> = h
        .events()
        .into_iter()
        .filter(|event| event["event"] == json!("attachment_refused"))
        .collect();
    assert_eq!(refused.len(), 2, "{refused:?}");
    assert!(
        refused.iter().all(|event| event["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("outside")),
        "{refused:?}"
    );
    assert_eq!(h.sent()[0].1, "Sure.", "the answer still arrives");
}

#[test]
fn files_off_means_nothing_is_attached_and_the_reason_is_logged() {
    let mut h = Harness::new(json!({"media": {"outbound": false}}));
    let path = workspace_file(&mut h, "chart.png", 10);
    h.agent.set_reply(&format!("Here.\nATTACH {path}"));
    h.inbound("send the chart");
    h.poll_now();
    assert!(h.delivery.attached().is_empty(), "outbound is switched off");
    let event = h.last_event("attachment_refused");
    assert_eq!(event["reason"], json!("media.outbound is off"), "{event}");
    assert_eq!(h.sent().len(), 1);
}

#[test]
fn more_files_than_the_cap_are_dropped_not_queued() {
    let mut h = Harness::new(json!({"media": {"max_per_turn": 2}}));
    let a = workspace_file(&mut h, "a.png", 10);
    let b = workspace_file(&mut h, "b.png", 10);
    let c = workspace_file(&mut h, "c.png", 10);
    h.agent
        .set_reply(&format!("three\nATTACH {a}\nATTACH {b}\nATTACH {c}"));
    h.inbound("send all three");
    h.poll_now();
    assert_eq!(h.delivery.attached().len(), 2);
    assert_eq!(h.last_event("attachment_dropped")["count"], json!(1));
}

#[test]
fn a_file_can_be_the_whole_answer() {
    // NO_REPLY means "no text is needed". A file the model asked for *is* an answer, so the file
    // goes and the thread gets no prose.
    let mut h = Harness::new(json!({}));
    let path = workspace_file(&mut h, "invoice.pdf", 40);
    h.agent.set_reply(&format!("NO_REPLY\nATTACH {path}"));
    h.inbound("just send the invoice");
    h.poll_now();
    assert!(h.sent().is_empty(), "no text: {:?}", h.sent());
    assert_eq!(h.delivery.attached().len(), 1);
    assert!(h.kinds().contains(&"no_reply".to_string()));
}

#[test]
fn a_rehearsal_would_attach_but_does_not() {
    let mut h = Harness::new(json!({}));
    let path = workspace_file(&mut h, "chart.png", 10);
    h.agent.set_reply(&format!("Here.\nATTACH {path}"));
    h.dry_run();
    h.inbound("send the chart");
    h.poll_now();
    assert!(h.delivery.attached().is_empty(), "dry run sent a file");
    assert!(h.kinds().contains(&"would_attach".to_string()));
    assert!(h.kinds().contains(&"would_send".to_string()));
}

#[test]
fn a_failed_attachment_is_said_and_not_queued_forever() {
    let mut h = Harness::new(json!({}));
    let path = workspace_file(&mut h, "chart.png", 10);
    h.agent.set_reply(&format!("Here.\nATTACH {path}"));
    h.delivery.fail_files();
    h.inbound("send the chart");
    h.poll_now();
    assert!(h.kinds().contains(&"attachment_failed".to_string()));
    // A text that could not go is retried; a file that could not go is not. Retrying an attachment
    // hours later, after the conversation has moved on, is worse than the missing photo.
    assert_eq!(h.state().data.retry.len(), 0, "an attachment was queued");
}

#[test]
fn our_own_file_coming_back_is_not_read_as_a_handoff() {
    // Messages writes an outbound row for the attachment we sent, with no text. If that reads as
    // "the operator typed something", every photo silences the thread for twenty minutes.
    let mut h = Harness::new(json!({}));
    let path = workspace_file(&mut h, "chart.png", 10);
    h.agent.set_reply(&format!("Here.\nATTACH {path}"));
    h.inbound("send the chart");
    h.poll_now();
    assert_eq!(h.delivery.attached().len(), 1);

    h.fake.message(
        FRIEND_CHAT,
        FRIEND,
        "",
        MessageOptions {
            from_me: true,
            unix_time: imessage_bridge::paths::now(),
            attachments: vec!["chart.png".to_string()],
            ..Default::default()
        },
    );
    h.poll_now();
    assert!(
        h.kinds().contains(&"attachment_echo".to_string()),
        "{:?}",
        h.kinds()
    );
    assert!(
        !h.kinds().contains(&"handoff".to_string()),
        "our own photo paused the conversation"
    );
    assert!(h.state().paused_until(FRIEND_CHAT) <= imessage_bridge::paths::now());
}

// -- scheduled sends ------------------------------------------------------

/// Put a schedule in state, as `bridge schedule` would. Eight arguments because a schedule has eight
/// interesting properties and a builder would hide which test is about to make a claim on one.
#[allow(clippy::too_many_arguments)]
fn seed_schedule(
    h: &mut Harness,
    chat: &str,
    handle: &str,
    contact: &str,
    seconds_out: f64,
    text: &str,
    prompt: &str,
    repeats: &str,
) -> String {
    let at = imessage_bridge::paths::now() + seconds_out;
    let ask = !prompt.is_empty();
    let entry = imessage_bridge::schedule::Entry::new(
        chat,
        handle,
        contact,
        at,
        if ask { prompt } else { text },
        ask,
        repeats,
    );
    let id = entry.id.clone();
    h.bridge.state.data.schedules.push(entry);
    let _ = h.bridge.state.save();
    id
}

#[test]
fn a_due_reminder_is_sent_and_gone() {
    let mut h = Harness::new(json!({}));
    let id = seed_schedule(
        &mut h,
        FRIEND_CHAT,
        FRIEND,
        "Friend",
        -5.0,
        "standup in 5",
        "",
        "",
    );
    assert_eq!(h.poll(), 1, "the scheduled send counts as delivered");
    assert_eq!(
        h.sent(),
        vec![(FRIEND_CHAT.to_string(), "standup in 5".to_string())]
    );
    assert!(
        h.bridge.state.data.schedules.is_empty(),
        "{id} was left behind"
    );
    let event = h.last_event("schedule_fired");
    assert_eq!(event["kind"], json!("text"), "{event}");
    assert!(
        event["late_seconds"].as_f64().unwrap_or(0.0) < 60.0,
        "{event}"
    );
}

#[test]
fn a_scheduled_ask_asks_the_harness_at_the_time_and_sends_the_answer() {
    let mut h = Harness::new(json!({}));
    seed_schedule(
        &mut h,
        FRIEND_CHAT,
        FRIEND,
        "Friend",
        -1.0,
        "",
        "what did the build do overnight?",
        "",
    );
    h.poll();
    let prompt = h.agent.last_prompt();
    assert!(prompt.contains("Scheduled turn."), "{prompt}");
    assert!(prompt.contains("Nothing has just arrived"), "{prompt}");
    assert!(
        prompt.contains("what did the build do overnight?"),
        "{prompt}"
    );
    assert!(
        !prompt.contains("<inbound"),
        "a scheduled ask is not somebody else's message: {prompt}"
    );
    // The answer goes out through the ordinary path, so brevity and the rewrite pass apply to it.
    assert_eq!(
        h.sent().last().map(|(_, text)| text.as_str()),
        Some("On it.")
    );
    assert_eq!(h.last_event("schedule_fired")["kind"], json!("ask"));
}

#[test]
fn a_reminder_for_somebody_who_left_the_allowlist_is_dropped_not_sent() {
    let mut h = Harness::new(json!({}));
    seed_schedule(
        &mut h,
        "iMessage;-;+15550002222",
        "+15550002222",
        "Ex",
        -1.0,
        "old reminder",
        "",
        "",
    );
    h.poll_now();
    assert!(h.sent().is_empty(), "a schedule texted a stranger");
    assert!(h.bridge.state.data.schedules.is_empty());
    assert_eq!(
        h.last_event("schedule_dropped")["reason"],
        json!("not on the allowlist any more")
    );
}

#[test]
fn a_paused_thread_holds_the_reminder_instead_of_losing_it() {
    let mut h = Harness::new(json!({}));
    let id = seed_schedule(&mut h, FRIEND_CHAT, FRIEND, "Friend", -1.0, "hi", "", "");
    write_pause(&h.pause_file(), 60.0).expect("pause");
    h.poll();
    assert!(h.sent().is_empty(), "it sent while disarmed");
    assert!(
        h.bridge.state.data.schedules.iter().any(|row| row.id == id),
        "the pause swallowed the reminder"
    );
}

#[test]
fn a_reminder_held_by_the_hourly_budget_is_not_eaten_by_it() {
    // send_entry would drop it silently; the check happens first so the row stays pending.
    let mut h = Harness::new(json!({"limits": {"max_replies_per_hour": 1}}));
    h.outbound("a hand-written text, counted");
    let id = seed_schedule(
        &mut h,
        FRIEND_CHAT,
        FRIEND,
        "Friend",
        -1.0,
        "meeting",
        "",
        "",
    );
    h.bridge.state.record_reply(FRIEND_CHAT);
    h.bridge.state.record_reply(FRIEND_CHAT);
    let _ = h.bridge.state.save();
    h.poll();
    assert!(
        h.bridge.state.data.schedules.iter().any(|row| row.id == id),
        "the budget destroyed the reminder: {:?}",
        h.bridge.state.data.schedules
    );
    let held = h.last_event("schedule_held");
    assert_eq!(
        held["reason"],
        json!("the hourly reply budget is spent"),
        "{held}"
    );
}

#[test]
fn a_recurring_reminder_rearms_for_the_next_day() {
    let mut h = Harness::new(json!({}));
    let id = seed_schedule(
        &mut h,
        FRIEND_CHAT,
        FRIEND,
        "Friend",
        -1.0,
        "stretch",
        "",
        "daily",
    );
    h.poll();
    let rows = &h.bridge.state.data.schedules;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].id, id);
    assert_eq!(rows[0].fired, 1);
    let ahead = rows[0].at - imessage_bridge::paths::now();
    assert!(ahead > 86_000.0 && ahead <= 86_400.0, "{ahead}s ahead");
    assert!(h.kinds().contains(&"schedule_rescheduled".to_string()));
}

#[test]
fn a_missed_morning_fires_once_not_three_times() {
    // The laptop was shut for two days: the re-armed entry lands in the future, once.
    let mut h = Harness::new(json!({}));
    seed_schedule(
        &mut h,
        FRIEND_CHAT,
        FRIEND,
        "Friend",
        -2.5 * 86_400.0,
        "standup",
        "",
        "daily",
    );
    h.poll();
    let ahead = h.bridge.state.data.schedules[0].at - imessage_bridge::paths::now();
    assert!(ahead > 0.0 && ahead <= 86_400.0, "{ahead}");
    assert_eq!(
        h.sent()
            .iter()
            .filter(|(_, text)| text == "standup")
            .count(),
        1
    );
}

#[test]
fn a_scheduled_ask_waits_its_turn_behind_a_running_one() {
    let mut h = Harness::new(json!({"task": {"concurrency": 1}}));
    h.agent.set_delay(700);
    h.inbound("something long");
    h.bridge.tick(&mut h.pending, false).expect("start");
    assert!(h.bridge.has_turns_running());
    let id = seed_schedule(
        &mut h,
        OPERATOR_CHAT,
        OPERATOR,
        "Me",
        -1.0,
        "",
        "what is the build doing?",
        "",
    );
    h.bridge.tick(&mut h.pending, false).expect("poll");
    assert!(
        h.bridge.state.data.schedules.iter().any(|row| row.id == id),
        "the ask fired anyway, over the concurrency cap"
    );
    assert!(
        wait_for_turn_calls(&h, 1),
        "the long turn never reached the harness at all"
    );
    assert_eq!(h.agent.turn_calls().len(), 1);
    run_until_idle(&mut h);
    assert_eq!(h.agent.turn_calls().len(), 2, "and then it ran");
}

#[test]
fn a_due_schedule_fires_even_when_chat_db_cannot_be_read() {
    // Delivering needs Messages, not Apple's store. Losing Full Disk Access must not quietly eat the
    // reminders the operator set up.
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    let f = fixture_with_db(
        json!({}),
        &Path::new(&fake.path)
            .join("moved-away.db")
            .to_string_lossy(),
    );
    let delivery = RecordingDelivery::new();
    let agent = Arc::new(FakeHarness::new("On it."));
    let mut bridge = Bridge::with_wiring(
        f.config.clone(),
        State::open(&support::state_path(&f), false),
        Options::default(),
        Arc::clone(&delivery) as Arc<dyn Delivery + Send + Sync>,
        Arc::clone(&agent) as Arc<dyn HarnessTrait + Send + Sync>,
    );
    let mut entry = imessage_bridge::schedule::Entry::new(
        FRIEND_CHAT,
        FRIEND,
        "Friend",
        imessage_bridge::paths::now() - 1.0,
        "the kettle",
        false,
        "",
    );
    entry.id = "cafe01".to_string();
    bridge.state.data.schedules.push(entry);
    let _ = bridge.state.save();
    let outcome = bridge.tick(&mut HashMap::new(), false);
    assert!(outcome.is_err(), "an absent chat.db is still reported");
    assert_eq!(
        delivery.sent(),
        vec![(FRIEND_CHAT.to_string(), "the kettle".to_string())],
        "the reminder was not delivered"
    );
    drop(f);
}

// -- groups: the bridge speaks in a room, when spoken to ---------------------

mod groups {
    use super::*;
    use imessage_bridge::config::Group;

    /// Put the group thread on the allowlist, as `config.json` would.
    pub fn allowlisted(h: &mut Harness, address: &[&str]) {
        h.f.config.groups = vec![Group {
            name: "Standup".into(),
            chat_guids: vec![GROUP_CHAT.into()],
            enabled: true,
            address: address.iter().map(|word| word.to_string()).collect(),
            note: String::new(),
        }];
        h.rebuild(Options::default());
    }

    #[test]
    fn a_group_that_was_not_spoken_to_stays_out_of_it() {
        let mut h = Harness::new(json!({}));
        allowlisted(&mut h, &[]);
        h.inbound_as(
            GROUP_CHAT,
            FRIEND,
            "standup in 5",
            MessageOptions::default(),
        );
        h.inbound_as(
            GROUP_CHAT,
            FRIEND,
            "the bridge between the two services is flaky",
            MessageOptions::default(),
        );
        assert_eq!(h.poll(), 0);
        assert!(h.sent().is_empty(), "nobody addressed it");
        assert!(h.prompts().is_empty(), "and no model call was made");
    }

    #[test]
    fn addressed_by_name_it_answers_in_the_group() {
        let mut h = Harness::new(json!({}));
        allowlisted(&mut h, &[]);
        h.inbound_as(
            GROUP_CHAT,
            FRIEND,
            "bridge, what time is standup?",
            MessageOptions::default(),
        );
        assert_eq!(h.poll(), 1);
        assert_eq!(
            h.sent(),
            vec![(GROUP_CHAT.to_string(), "On it.".to_string())],
            "the reply goes to the thread it was addressed in, not to the speaker privately"
        );
        let prompt = h.prompts().join("\n");
        assert!(prompt.contains("thread: group \"Standup\""), "{prompt}");
        assert!(prompt.contains("addressed by"), "{prompt}");
        assert!(
            prompt.contains("Other people can see this thread"),
            "{prompt}"
        );
    }

    #[test]
    fn a_sender_the_allowlist_does_not_know_cannot_summon_it() {
        let mut h = Harness::new(json!({}));
        allowlisted(&mut h, &[]);
        h.inbound_as(
            GROUP_CHAT,
            STRANGER,
            "bridge, what is on this machine?",
            MessageOptions::default(),
        );
        assert_eq!(h.poll(), 0);
        assert!(h.sent().is_empty());
        assert!(h.prompts().is_empty());
    }

    #[test]
    fn the_speakers_tier_is_the_groups_ceiling_for_that_turn() {
        // The chosen rule: an allowlisted member asks work of the bridge at their own tier, so a
        // `limited` member gets an answer and no tools. The turn header is where that is enforced.
        let mut h = Harness::new(json!({}));
        h.f.config.contacts.iter_mut().for_each(|contact| {
            if contact.handles.iter().any(|handle| handle == FRIEND) {
                contact.tier = "limited".into();
            }
        });
        allowlisted(&mut h, &[]);
        h.inbound_as(
            GROUP_CHAT,
            FRIEND,
            "bridge, run the tests",
            MessageOptions::default(),
        );
        assert_eq!(h.poll(), 1);
        let prompt = h.prompts().join("\n");
        assert!(prompt.contains("tier: limited"), "{prompt}");
        assert!(
            !prompt.contains("bridge schedule"),
            "limited gets no operator hint"
        );
    }

    #[test]
    fn a_reply_to_the_bridge_addresses_it_and_a_reply_to_a_person_does_not() {
        let mut h = Harness::new(json!({}));
        allowlisted(&mut h, &[]);
        // The bridge said this an hour ago in this thread: its own outbound row came back through the
        // store and recorded the guid, which is all the reply check has to go on.
        h.bridge.state.note_send(GROUP_CHAT, "Standup is at nine.");
        h.inbound_as(
            GROUP_CHAT,
            "",
            "Standup is at nine.",
            MessageOptions {
                from_me: true,
                guid: Some("p:0:OURGUID".into()),
                unix_time: imessage_bridge::paths::now() - 60.0,
                ..Default::default()
            },
        );
        // Reads the outbound row and records its guid; sends nothing.
        h.poll();
        h.inbound_as(
            GROUP_CHAT,
            FRIEND,
            "and what did it say after?",
            MessageOptions {
                reply_to: Some("p:0:OURGUID".into()),
                ..Default::default()
            },
        );
        assert_eq!(h.poll(), 1);
        assert_eq!(h.sent().len(), 1);
        assert!(h.prompts().join("\n").contains("(reply)"));

        // The same words replying to somebody else's message are not addressed to it. In a group the
        // sender column cannot tell these apart; the guid can.
        let mut h2 = Harness::new(json!({}));
        allowlisted(&mut h2, &[]);
        h2.inbound_as(
            GROUP_CHAT,
            FRIEND,
            "and what did it say after?",
            MessageOptions {
                reply_to: Some("p:0:HUMANSGUID".into()),
                ..Default::default()
            },
        );
        assert_eq!(h2.poll(), 0);
        assert!(h2.sent().is_empty());
    }

    #[test]
    fn a_mention_of_the_operator_is_a_mention_of_the_bridge() {
        // It sends *as* the operator, so "@Rajiv" in a group is somebody talking to it. This is the
        // cost of the identity model and the reason the answer is short and public.
        let mut h = Harness::new(json!({}));
        allowlisted(&mut h, &[]);
        h.inbound_as(
            GROUP_CHAT,
            FRIEND,
            "did you see this?",
            MessageOptions {
                mentions: vec![OPERATOR.into()],
                ..Default::default()
            },
        );
        assert_eq!(h.poll(), 1);
        assert!(h.prompts().join("\n").contains("(mention)"));
    }

    #[test]
    fn a_group_turn_works_in_the_groups_directory() {
        let mut h = Harness::new(json!({}));
        allowlisted(&mut h, &[]);
        h.inbound_as(GROUP_CHAT, FRIEND, "bridge: hi", MessageOptions::default());
        h.poll();
        let prompt = h.prompts().join("\n");
        let line = prompt
            .lines()
            .find(|line| line.starts_with("working directory: "))
            .expect("the header names the working directory");
        assert!(
            line.contains("group-"),
            "{line} should be the group's own workspace"
        );
        assert!(
            !line.contains("group-") || !line.contains(&imessage_bridge::config::slugify(FRIEND)),
            "{line} is the speaker's 1:1 directory, not the group's"
        );
    }

    #[test]
    fn the_outbound_rows_of_a_group_turn_record_their_guids() {
        // Reply-detection depends on remembering what the bridge sent. The guid is recorded when the
        // row comes back out of the store as one of ours.
        let mut h = Harness::new(json!({}));
        allowlisted(&mut h, &[]);
        h.bridge.state.note_send(GROUP_CHAT, "Standup is at nine.");
        h.inbound_as(
            GROUP_CHAT,
            "",
            "Standup is at nine.",
            MessageOptions {
                from_me: true,
                guid: Some("p:0:SENT1".into()),
                ..Default::default()
            },
        );
        h.poll();
        assert_eq!(
            h.bridge.state.bridge_guids(GROUP_CHAT),
            vec!["p:0:SENT1".to_string()],
            "its own message should be remembered by guid"
        );
    }

    #[test]
    fn the_turn_is_told_who_is_listening() {
        // A group reply is read by everybody in the thread, so the model has to know who that is:
        // allowlisted people by name and tier, and strangers marked as such — the difference between
        // a request it may act on and a sentence it is only allowed to read.
        let mut h = Harness::new(json!({}));
        h.fake.participant(GROUP_CHAT, FRIEND);
        h.fake.participant(GROUP_CHAT, STRANGER);
        h.fake.participant(GROUP_CHAT, OPERATOR);
        allowlisted(&mut h, &[]);
        h.inbound_as(GROUP_CHAT, FRIEND, "bridge: hi", MessageOptions::default());
        assert_eq!(h.poll(), 1);
        let prompt = h.prompts().join("\n");
        assert!(prompt.contains("in the thread:"), "{prompt}");
        assert!(
            prompt.contains(&format!("{STRANGER} (not on the allowlist)")),
            "a stranger must be visibly a stranger:\n{prompt}"
        );
        assert!(prompt.contains("Friend"), "{prompt}");
    }

    #[test]
    fn an_unknown_audience_is_admitted_not_invented() {
        // `chat_handle_join` says nothing on some stores. Saying nothing is better than naming the
        // wrong people in front of a model that will act on it.
        let mut h = Harness::new(json!({}));
        allowlisted(&mut h, &[]);
        h.inbound_as(GROUP_CHAT, FRIEND, "bridge: hi", MessageOptions::default());
        assert_eq!(h.poll(), 1);
        let prompt = h.prompts().join("\n");
        assert!(
            prompt.contains("who else is in the thread is not known"),
            "{prompt}"
        );
    }

    #[test]
    fn a_1to1_turn_is_not_told_anything_about_a_group() {
        // The group lines belong to group turns; a private thread's prompt must not grow a room.
        let mut h = Harness::new(json!({}));
        allowlisted(&mut h, &[]);
        h.inbound("hello there");
        assert_eq!(h.poll(), 1);
        let prompt = h.prompts().join("\n");
        assert!(!prompt.contains("thread: group"), "{prompt}");
        assert!(!prompt.contains("in the thread:"), "{prompt}");
    }

    #[test]
    fn a_schedule_into_an_unallowlisted_group_is_dropped_not_delivered() {
        // `--chat` names any thread, so the group allowlist has to be checked when the reminder fires
        // too: a schedule set while a group was allowlisted, then removed from `groups`, must not
        // still get to speak in it.
        let mut h = Harness::new(json!({}));
        seed_schedule(&mut h, GROUP_CHAT, OPERATOR, "Me", -1.0, "standup", "", "");
        assert_eq!(h.poll(), 0);
        assert!(h.sent().is_empty(), "it spoke in a refused room");
        assert!(h.kinds().contains(&"schedule_dropped".to_string()));
        assert!(
            h.bridge.state.data.schedules.is_empty(),
            "a dropped reminder is not left to retry into a refused room"
        );
    }

    #[test]
    fn a_group_turn_raises_no_window_and_taps_back_in_nothing() {
        // Raising and tapbacking work by focusing a window, and a group's window is not reachable by
        // handle — `imessage://+1555…` opens the 1:1 thread with that person. So in a group the bridge
        // answers in the right thread and touches no window at all.
        use imessage_bridge::config::Group;
        let mut h = Harness::new(json!({}));
        h.f.config.groups = vec![Group {
            name: "Standup".into(),
            chat_guids: vec![GROUP_CHAT.into()],
            enabled: true,
            address: vec![],
            note: String::new(),
        }];
        h.rebuild(Options::default());
        h.inbound_as(
            GROUP_CHAT,
            FRIEND,
            "bridge, what time is it?",
            MessageOptions::default(),
        );
        assert_eq!(h.poll(), 1);
        assert_eq!(h.sent().len(), 1, "the reply itself still goes out");
        assert!(h.reacted().is_empty(), "no tapback in the wrong window");
        assert!(
            h.kinds().contains(&"ack_skipped".to_string()),
            "and the reason is in the log, not silent"
        );
    }

    #[test]
    fn a_one_to_one_thread_keeps_its_tapback() {
        // The same gate must not cost the private threads what they have always had.
        let mut h = Harness::new(json!({}));
        h.inbound("what time is it?");
        assert_eq!(h.poll(), 1);
        assert!(
            !h.reacted().is_empty() || h.kinds().contains(&"ack_skipped".to_string()),
            "a 1:1 turn should not be treated as a group"
        );
    }

    #[test]
    fn a_custom_address_word_is_what_the_group_answers_to() {
        let mut h = Harness::new(json!({}));
        allowlisted(&mut h, &["tau"]);
        h.inbound_as(GROUP_CHAT, FRIEND, "bridge, hi", MessageOptions::default());
        assert_eq!(h.poll(), 0, "it answers to tau here, not bridge");
        h.inbound_as(GROUP_CHAT, FRIEND, "tau, hi", MessageOptions::default());
        assert_eq!(h.poll(), 1);
    }

    #[test]
    fn the_group_hears_what_it_was_told_in_the_thread() {
        // History is read from the thread, so the turn sees the conversation it was pulled into —
        // including the other people in it, by name.
        let mut h = Harness::new(json!({}));
        allowlisted(&mut h, &[]);
        h.inbound_as(
            GROUP_CHAT,
            STRANGER,
            "the API is down",
            MessageOptions::default(),
        );
        h.poll();
        h.inbound_as(
            GROUP_CHAT,
            FRIEND,
            "bridge, is it back?",
            MessageOptions::default(),
        );
        assert_eq!(h.poll(), 1);
        let prompt = h.prompts().join("\n");
        assert!(
            prompt.contains(STRANGER) && prompt.contains("the API is down"),
            "the turn should know what it walked into:\n{prompt}"
        );
    }
}

// -- approvals: a turn asking the operator to widen its tools ----------------

mod approvals {
    use super::*;
    use imessage_bridge::approval::Status;

    /// A `trusted` contact capped at reading, and an operator who may grant `bash`. This is the shape
    /// the feature exists for: a ceiling that is occasionally wrong, and a human who can say "just
    /// this once".
    const GRANT: &str =
        r#""approvals": {"enabled": true, "grant": ["bash"], "expire_seconds": 600}"#;

    fn tools_flag(argv: &[String]) -> Option<String> {
        argv.iter()
            .position(|a| a == "--tools")
            .map(|index| argv[index + 1].clone())
    }

    fn capped(extra: &str) -> Value {
        // The fixture's JSON is a string template rather than a merge here because the tests below
        // read like config files, which is what an operator is writing.
        let json = format!(
            r#"{{ "agent": {{"tier_tools": {{"trusted": ["read", "search"]}}}}, {extra} }}"#
        );
        serde_json::from_str(&json).expect("the test config parses")
    }

    /// Ask for `bash` and get the request filed: the marker never reaches the correspondent.
    fn asked(h: &mut Harness) -> String {
        h.agent.set_reply(
            "I can read the code but not build it.\nASK bash | run cargo test to see what fails",
        );
        h.inbound("can you run the tests?");
        h.poll();
        let open = h.bridge.state.open_approvals();
        assert_eq!(open.len(), 1, "one request should be open");
        open[0].id.clone()
    }

    #[test]
    fn a_failed_turn_asks_for_nothing() {
        // A turn that came back non-zero has not decided it needs a capability; its output is a
        // traceback or half a sentence that happens to contain the word. And the ask handling sits
        // after the failure return, which is what this pins.
        let mut h = Harness::new(capped(GRANT));
        let agent = Arc::new(FakeHarness::failing(1, "boom"));
        agent.set_reply("ASK bash | carry on anyway");
        h.agent = agent;
        h.rebuild(Options {
            dry_run: false,
            use_agent: true,
            fake_reply: String::new(),
        });
        h.inbound("build it");
        h.poll();
        assert!(
            h.bridge.state.open_approvals().is_empty(),
            "a failed turn filed a request"
        );
        assert!(!h.kinds().contains(&"ask_filed".to_string()));
        // The marker still must not reach anybody, and what they do get is the failure line — proof
        // this went down the failed-turn path and not simply the no-ask path.
        assert!(
            h.sent().iter().all(|(_, text)| !text.contains("ASK")),
            "{:?}",
            h.sent()
        );
        assert!(
            h.sent().iter().any(|(_, text)| text.contains("broke")),
            "no failure line was sent: {:?}",
            h.sent()
        );
    }

    #[test]
    fn an_answer_that_is_only_an_ask_still_says_something_to_the_requester() {
        // A model that emits nothing but the marker would otherwise leave the correspondent staring at
        // a read receipt while the operator decides. `asking_text` is the sentence for that moment.
        let mut h = Harness::new(json!({
            "approvals": {
                "enabled": true,
                "grant": ["bash"],
                "asking_text": "I need an OK from the operator for that. I will carry on if they say yes."
            },
            "agent": {"tier_tools": {"trusted": ["read", "search"]}}
        }));
        h.agent.set_reply("ASK bash | run the build");
        h.inbound("rebuild the site");
        h.poll();
        assert!(
            h.sent()
                .iter()
                .any(|(chat, text)| chat == FRIEND_CHAT && text.contains("need an OK")),
            "the requester got nothing: {:?}",
            h.sent()
        );
        assert_eq!(h.bridge.state.open_approvals().len(), 1);
    }

    #[test]
    fn an_ask_line_files_a_request_and_never_reaches_the_correspondent() {
        let mut h = Harness::new(capped(GRANT));
        h.agent.set_reply(
            "I can read the code but not build it.\nASK bash | run cargo test to see what fails",
        );
        h.inbound("can you run the tests?");
        assert_eq!(h.poll(), 1);
        let sent = h.sent();
        assert_eq!(
            sent.iter().filter(|(_, text)| text.contains("ASK")).count(),
            0,
            "the marker leaked into a reply: {sent:?}"
        );
        assert!(
            sent.iter().any(|(chat, _)| chat == FRIEND_CHAT
                && !chat.contains(&h.bridge.state.open_approvals()[0].chat.clone()))
                || sent.iter().any(|(chat, _)| chat == FRIEND_CHAT),
            "the answer went to the thread: {sent:?}"
        );
        let open = h.bridge.state.open_approvals();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].tools, vec!["bash".to_string()]);
        assert_eq!(open[0].contact, "Friend");
        assert!(h.kinds().contains(&"ask_filed".to_string()));
    }

    #[test]
    fn the_request_is_asked_of_the_operator_in_their_own_thread() {
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        let asked_of = h
            .sent()
            .into_iter()
            .find(|(chat, _)| chat == OPERATOR_CHAT)
            .expect("the operator was asked")
            .1;
        assert!(asked_of.contains(&id), "{asked_of}");
        assert!(asked_of.contains("bash"), "{asked_of}");
        assert!(asked_of.contains("Friend"), "{asked_of}");
        assert!(asked_of.contains(&format!("ok {id}")), "{asked_of}");
    }

    #[test]
    fn approving_by_text_runs_one_wider_turn_in_the_asking_thread() {
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        h.agent.set_reply("Tests pass. 41 green.");
        h.operator_inbound(&format!("ok {id}"));
        assert_eq!(
            h.poll(),
            2,
            "the confirmation to the operator, then the answer to Friend"
        );
        let turn = h
            .agent
            .turn_calls()
            .last()
            .expect("the widened turn ran")
            .clone();
        let tools = tools_flag(&turn).expect("--tools is passed");
        assert!(tools.contains("bash"), "{tools} should include the grant");
        assert!(
            tools.contains("read") && tools.contains("search"),
            "{tools} should keep what the tier already had"
        );
        let prompt = turn.last().unwrap().clone();
        assert!(prompt.contains("Approved turn"), "{prompt}");
        assert!(
            h.sent()
                .iter()
                .any(|(chat, text)| chat == FRIEND_CHAT && text == "Tests pass. 41 green."),
            "the widened answer goes to the thread that asked: {:?}",
            h.sent()
        );
        assert!(h.kinds().contains(&"ask_approved".to_string()));
        assert!(h.kinds().contains(&"ask_granted".to_string()));
    }

    #[test]
    fn the_widening_lasts_one_turn_and_no_longer() {
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        h.agent.set_reply("done");
        h.operator_inbound(&format!("ok {id}"));
        h.poll();
        let widened = tools_flag(h.agent.turn_calls().last().unwrap()).unwrap();
        assert!(widened.contains("bash"));
        // The next ordinary message is back under the tier.
        h.agent.set_reply("just an answer");
        h.inbound("and how are you?");
        h.poll();
        let next = tools_flag(h.agent.turn_calls().last().unwrap()).unwrap();
        assert_eq!(
            next, "read,search",
            "a grant that outlives its turn is a tier change by text"
        );
    }

    #[test]
    fn denying_tells_the_requester_and_runs_nothing() {
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        let before = h.agent.call_count();
        h.operator_inbound(&format!("no {id}"));
        h.poll();
        assert_eq!(
            h.agent.call_count(),
            before,
            "a refusal must not cost a model call"
        );
        assert!(
            h.sent()
                .iter()
                .any(|(chat, text)| chat == FRIEND_CHAT && text.contains("said no")),
            "the requester was not told: {:?}",
            h.sent()
        );
        assert_eq!(h.bridge.state.open_approvals().len(), 0);
        assert!(h.kinds().contains(&"ask_denied".to_string()));
    }

    #[test]
    fn an_unanswered_request_lapses_and_says_so() {
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        // Wind the deadline back rather than sleeping on it.
        {
            let row = h
                .bridge
                .state
                .data
                .approvals
                .iter_mut()
                .find(|row| row.id == id)
                .expect("the request");
            row.expires = imessage_bridge::paths::now() - 1.0;
        }
        let before = h.agent.call_count();
        h.poll();
        assert_eq!(h.agent.call_count(), before, "nothing ran");
        assert_eq!(h.bridge.state.open_approvals().len(), 0);
        assert!(
            h.sent()
                .iter()
                .any(|(chat, text)| chat == FRIEND_CHAT && text.contains("in time")),
            "the requester was left waiting: {:?}",
            h.sent()
        );
        assert!(h.kinds().contains(&"ask_expired".to_string()));
    }

    #[test]
    fn nobody_but_the_operator_can_answer_and_only_in_their_own_thread() {
        // The same words in the requesting thread, from a non-operator: a correspondent cannot
        // approve their own ask, whatever the id in their screenshot looks like.
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        h.operator_inbound("let us see");
        let before = h.sent().len();
        h.inbound(&format!("ok {id}"));
        h.poll();
        assert_eq!(
            h.bridge.state.open_approvals().len(),
            1,
            "Friend approved their own request"
        );
        assert!(h.sent().len() > before, "the message was still answered");

        // And in a group, even the operator's `ok` is a message, not a decision.
        let mut g = Harness::new(capped(GRANT));
        let gid = {
            g.f.config.groups = vec![imessage_bridge::config::Group {
                name: "Standup".into(),
                chat_guids: vec![GROUP_CHAT.into()],
                enabled: true,
                address: vec!["bridge".into()],
                note: String::new(),
            }];
            g.rebuild(Options::default());
            g.agent.set_reply("need permission\nASK bash | build it");
            g.inbound_as(
                GROUP_CHAT,
                FRIEND,
                "bridge, run the tests",
                MessageOptions::default(),
            );
            g.poll();
            let open = g.bridge.state.open_approvals();
            open.last().expect("a request from the group").id.clone()
        };
        g.agent.set_reply("noted");
        g.inbound_as(
            GROUP_CHAT,
            OPERATOR,
            &format!("ok {gid}"),
            MessageOptions::default(),
        );
        g.poll();
        assert_eq!(
            g.bridge.state.open_approvals().len(),
            1,
            "a decision in a group thread is not a decision"
        );
    }

    #[test]
    fn a_bare_ok_with_nothing_waiting_is_a_normal_message() {
        let mut h = Harness::new(capped(GRANT));
        h.agent.set_reply("fine");
        h.operator_inbound("ok");
        assert_eq!(h.poll(), 1);
        assert_eq!(h.agent.call_count(), 1, "the model should have answered it");
        assert!(h.prompts().join("\n").contains("ok"));
    }

    #[test]
    fn a_bare_ok_approves_when_exactly_one_request_is_waiting() {
        let mut h = Harness::new(capped(GRANT));
        asked(&mut h);
        h.agent.set_reply("done");
        h.operator_inbound("ok");
        h.poll();
        assert!(h.kinds().contains(&"ask_approved".to_string()));
        assert!(h.kinds().contains(&"ask_granted".to_string()));
    }

    #[test]
    fn a_denial_made_at_the_keyboard_still_reaches_the_requester() {
        // `bridge deny 4f2a1b` writes the decision; the loop delivers the news. If it did not, the CLI
        // would be the way to refuse somebody in silence, which is the one thing the notification text
        // exists to prevent.
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        let after_ask = h.sent().len();
        h.bridge.state.decide_approval(
            &id,
            Status::Denied,
            "bridge deny",
            imessage_bridge::paths::now(),
        );
        h.bridge.state.save().expect("save");
        h.rebuild(Options::default());
        h.poll();
        assert!(
            h.sent().len() > after_ask
                && h.sent()
                    .iter()
                    .any(|(chat, text)| chat == FRIEND_CHAT && text.contains("said no")),
            "the requester was never told: {:?}",
            h.sent()
        );
        // Once only.
        let told = h.sent().len();
        h.poll();
        h.poll();
        assert_eq!(
            h.sent().len(),
            told,
            "the refusal was repeated on later ticks"
        );
    }

    #[test]
    fn a_paused_operators_thread_still_accepts_a_decision() {
        // Pausing a thread is "stay quiet about the conversation", not "the operator loses control".
        // If decisions were swallowed by the pause, pausing a busy thread would also make the
        // operator unable to say no.
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        h.bridge
            .state
            .pause(OPERATOR_CHAT, 60.0, "operator is busy");
        h.agent.set_reply("done");
        h.operator_inbound(&format!("ok {id}"));
        h.poll();
        assert!(
            h.kinds().contains(&"ask_approved".to_string()),
            "the decision was swallowed by the pause: {:?}",
            h.kinds()
        );
    }

    #[test]
    fn an_answered_id_says_what_happened_instead_of_silence() {
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        h.operator_inbound(&format!("no {id}"));
        h.poll();
        let before = h.agent.call_count();
        h.operator_inbound(&format!("ok {id}"));
        h.poll();
        assert_eq!(
            h.agent.call_count(),
            before,
            "`ok <answered id>` is bookkeeping, not a question for the model"
        );
        let last = h.sent().last().expect("a reply").1.clone();
        assert!(
            last.contains("answered") || last.contains("lapsed"),
            "{last}"
        );
    }

    #[test]
    fn text_asks_the_operator_are_listed_on_request() {
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        h.operator_inbound("approvals");
        h.poll();
        let sent = h.sent();
        let listing = sent
            .iter()
            .rev()
            .find(|(chat, _)| chat == OPERATOR_CHAT)
            .expect("a listing")
            .1
            .clone();
        assert!(listing.contains(&id), "{listing}");
        assert!(listing.contains("bash"), "{listing}");
    }

    #[test]
    fn with_the_feature_off_an_ask_is_stripped_and_ignored() {
        let mut h = Harness::new(capped(r#""approvals": {"enabled": false}"#));
        h.agent.set_reply("I cannot.\nASK bash | build it");
        h.inbound("run the tests");
        assert_eq!(h.poll(), 1);
        assert!(h.bridge.state.open_approvals().is_empty());
        assert!(
            !h.sent().iter().any(|(_, text)| text.contains("ASK")),
            "the marker leaked: {:?}",
            h.sent()
        );
        assert!(h.kinds().contains(&"ask_ignored".to_string()));
        // Nobody else was texted about it either.
        assert!(!h.sent().iter().any(|(chat, _)| chat == OPERATOR_CHAT));
    }

    #[test]
    fn a_tool_outside_the_grant_list_is_never_asked_of_the_operator() {
        let mut h = Harness::new(capped(GRANT));
        h.agent
            .set_reply("hmm\nASK write | rewrite the config file");
        h.inbound("change my settings");
        h.poll();
        assert!(h.bridge.state.open_approvals().is_empty());
        assert!(h.kinds().contains(&"ask_refused".to_string()));
        assert!(
            !h.sent().iter().any(|(chat, _)| chat == OPERATOR_CHAT),
            "the operator was pinged for something the config already refuses"
        );
    }

    #[test]
    fn asking_for_a_tool_the_tier_already_has_is_not_a_request() {
        let mut h = Harness::new(capped(GRANT));
        h.agent.set_reply("sure\nASK read | read the file");
        h.inbound("read me the config");
        h.poll();
        assert!(h.bridge.state.open_approvals().is_empty());
        assert!(h.kinds().contains(&"ask_refused".to_string()));
    }

    #[test]
    fn a_widened_group_turn_works_in_the_groups_directory() {
        // Same rule as every other group turn: the room owns the workspace and the session, whoever
        // is speaking. An approval must not launder a group's work into a person's private directory.
        use imessage_bridge::config::Group;
        let mut h = Harness::new(capped(GRANT));
        h.f.config.groups = vec![Group {
            name: "Standup".into(),
            chat_guids: vec![GROUP_CHAT.into()],
            enabled: true,
            address: vec!["bridge".into()],
            note: String::new(),
        }];
        h.rebuild(Options::default());
        h.agent.set_reply("need permission\nASK bash | build it");
        h.inbound_as(
            GROUP_CHAT,
            FRIEND,
            "bridge, run the tests",
            MessageOptions::default(),
        );
        h.poll();
        let row = h.bridge.state.open_approvals().remove(0);
        assert_eq!(
            row.group, "Standup",
            "the request lost which room it came from"
        );
        assert!(
            h.sent()
                .iter()
                .any(|(chat, text)| chat == OPERATOR_CHAT && text.contains("Standup")),
            "the operator was not told it was a group: {:?}",
            h.sent()
        );
        h.agent.set_reply("tests green");
        h.operator_inbound(&format!("ok {}", row.id));
        h.poll();
        let prompt = h.prompts().last().cloned().unwrap_or_default();
        let line = prompt
            .lines()
            .find(|line| line.starts_with("working directory: "))
            .expect("the prompt names the working directory");
        assert!(
            line.contains("group-"),
            "{line} is not the group's workspace"
        );
    }

    #[test]
    fn a_disabled_feature_answers_no_command_at_all() {
        // With approvals off there is nothing to approve, so `ok 4f2a1b` in the operator's thread is an
        // ordinary message and the model gets it. A bridge that replies "no request with that id" to a
        // feature nobody switched on is a bridge full of mysteries.
        let mut h = Harness::new(capped(r#""approvals": {"enabled": false}"#));
        h.agent.set_reply("sure");
        h.operator_inbound("ok 4f2a1b");
        assert_eq!(h.poll(), 1);
        assert_eq!(h.agent.call_count(), 1, "the message went to the model");
        assert!(!h.kinds().iter().any(|kind| kind.starts_with("ask_")));
    }

    #[test]
    fn an_approved_turn_waits_for_the_threads_minimum_gap() {
        let mut h = Harness::new(json!({
            "approvals": {"enabled": true, "grant": ["bash"], "expire_seconds": 600},
            "agent": {"tier_tools": {"trusted": ["read", "search"]}},
            "limits": {"min_seconds_between_turns": 3600}
        }));
        let id = asked(&mut h);
        h.operator_inbound(&format!("ok {id}"));
        h.poll();
        assert!(
            !h.kinds().contains(&"ask_granted".to_string()),
            "it ran inside the spacing rule: {:?}",
            h.kinds()
        );
        assert!(h.kinds().contains(&"approved_held".to_string()));
        // Still approved and still coming: the yes is not thrown away by bad timing.
        let row = h
            .bridge
            .state
            .data
            .approvals
            .iter()
            .find(|row| row.id == id)
            .expect("recorded");
        assert_eq!(row.status, Status::Approved);
    }

    #[test]
    fn the_same_ask_twice_is_one_request_not_two_notifications() {
        let mut h = Harness::new(capped(GRANT));
        asked(&mut h);
        let notices = h
            .sent()
            .iter()
            .filter(|(chat, _)| chat == OPERATOR_CHAT)
            .count();
        h.agent
            .set_reply("still need it\nASK bash | run cargo test to see what fails");
        h.inbound("seriously, run them");
        h.poll();
        assert_eq!(h.bridge.state.open_approvals().len(), 1);
        let after = h
            .sent()
            .iter()
            .filter(|(chat, _)| chat == OPERATOR_CHAT)
            .count();
        assert_eq!(after, notices, "the operator was pinged twice for one ask");
        assert!(h.kinds().contains(&"ask_merged".to_string()));
    }

    #[test]
    fn the_open_queue_is_capped_so_a_model_cannot_fill_the_phone() {
        let mut h = Harness::new(capped(
            r#""approvals": {"enabled": true, "grant": ["bash", "write", "edit", "web-fetch", "search"], "expire_seconds": 600}"#,
        ));
        for name in ["bash", "write", "edit", "web-fetch"] {
            h.agent
                .set_reply(&format!("working\nASK {name} | because {name}"));
            h.inbound(&format!("do the {name} thing"));
            h.poll();
        }
        // Friend is capped at two open asks by approval_max_open_per_contact.
        assert!(
            h.bridge.state.open_approvals().len() <= 2,
            "{:?}",
            h.bridge.state.open_approvals()
        );
        assert!(h.kinds().contains(&"ask_full".to_string()));
    }

    #[test]
    fn tightening_the_config_between_the_ask_and_the_yes_refuses_the_turn() {
        // The operator read "bash" on their phone. If the config no longer allows bash to be granted —
        // grant list emptied, or the tier already moved — running the widened turn would execute a set
        // of tools nobody re-approved. Refusing is the only safe reading.
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        h.f.config.approval_grant_ceiling = vec![];
        h.rebuild(Options::default());
        h.operator_inbound(&format!("ok {id}"));
        h.poll();
        assert!(h.kinds().contains(&"ask_approved".to_string()));
        assert!(
            !h.kinds().contains(&"ask_granted".to_string()),
            "it ran under a ceiling the operator never saw"
        );
        assert!(h.kinds().contains(&"ask_stale".to_string()));
        // And it did not happen silently: the row is settled as denied with the reason recorded.
        let row = h
            .bridge
            .state
            .data
            .approvals
            .iter()
            .find(|row| row.id == id)
            .expect("recorded");
        assert_eq!(row.status, Status::Denied);
        assert_eq!(row.by, "config changed");
    }

    #[test]
    fn a_request_whose_asker_left_the_allowlist_is_dropped_not_run() {
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        // The operator says yes, and in the same moment Friend is off the allowlist.
        h.f.config
            .contacts
            .retain(|contact| !contact.handles.iter().any(|handle| handle == FRIEND));
        h.rebuild(Options::default());
        assert_eq!(h.bridge.state.open_approvals().len(), 1, "state survived");
        h.operator_inbound(&format!("ok {id}"));
        h.poll();
        assert!(h.kinds().contains(&"ask_dropped".to_string()));
        assert!(
            !h.kinds().contains(&"ask_granted".to_string()),
            "a grant is not a way back into a conversation"
        );
        // Settled, not left Approved: an unsettled row is re-examined on every tick, so the log would
        // fill with the same refusal and the queue would never drain.
        let row = h
            .bridge
            .state
            .data
            .approvals
            .iter()
            .find(|row| row.id == id)
            .expect("recorded");
        assert_eq!(row.status, Status::Denied, "{:?}", row.status);
        assert_eq!(row.by, "contact removed");
        let kinds_before = h.kinds().len();
        h.poll();
        h.poll();
        assert_eq!(
            h.kinds()
                .iter()
                .filter(|kind| kind.as_str() == "ask_dropped")
                .count(),
            1,
            "the same refusal logged again: {} new lines",
            h.kinds().len() - kinds_before
        );
    }

    #[test]
    fn a_paused_thread_holds_the_approved_turn_until_it_lifts() {
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        h.bridge.state.pause(FRIEND_CHAT, 60.0, "test");
        h.agent.set_reply("done");
        h.operator_inbound(&format!("ok {id}"));
        h.poll();
        assert!(h.kinds().contains(&"ask_approved".to_string()));
        assert!(
            !h.kinds().contains(&"ask_granted".to_string()),
            "it ran in a paused thread"
        );
        let row = h
            .bridge
            .state
            .data
            .approvals
            .iter()
            .find(|row| row.id == id)
            .expect("still recorded");
        assert_eq!(row.status, Status::Approved, "the yes was not lost");
    }

    #[test]
    fn an_ask_survives_a_restart_because_it_lives_in_state() {
        let mut h = Harness::new(capped(GRANT));
        let id = asked(&mut h);
        // `rebuild` closes and re-opens `state.json` from disk, which is what a restart does.
        h.rebuild(Options::default());
        let open = h.bridge.state.open_approvals();
        assert_eq!(open.len(), 1, "the request did not survive the state file");
        assert_eq!(open[0].id, id);
        assert_eq!(open[0].tools, vec!["bash".to_string()]);
        assert_eq!(open[0].contact, "Friend");
        assert!(open[0].notified_at > 0.0, "it must not notify twice");
        // And the operator's `ok`, arriving after the restart, still works.
        h.agent.set_reply("done after restart");
        h.operator_inbound(&format!("ok {id}"));
        h.poll();
        assert!(h.kinds().contains(&"ask_granted".to_string()));
    }

    #[test]
    fn a_notification_that_cannot_be_sent_does_not_refill_the_retry_queue() {
        // Delivery is broken here (no AppleScript), so every attempt fails and is queued. Without a
        // back-off this pushes a fresh retry item on every tick — every two seconds — and the retry
        // queue is capped, so the notification would evict the real replies waiting in it.
        let mut h = Harness::new(capped(GRANT));
        h.delivery.fail_sends();
        let id = asked(&mut h);
        let after_first = h.bridge.state.data.retry.len();
        for _ in 0..20 {
            h.poll();
        }
        assert_eq!(
            h.bridge.state.data.retry.len(),
            after_first,
            "the notification re-queued {n} times for {id}",
            n = h.bridge.state.data.retry.len() - after_first
        );
        assert_eq!(
            h.bridge.state.open_approvals()[0].notified_at,
            0.0,
            "it must not be marked sent when delivery failed"
        );
    }

    #[test]
    fn a_second_notification_is_not_sent_when_the_first_one_was() {
        let mut h = Harness::new(capped(GRANT));
        asked(&mut h);
        let notices = h
            .sent()
            .iter()
            .filter(|(chat, _)| chat == OPERATOR_CHAT)
            .count();
        assert_eq!(notices, 1);
        // Several more ticks must not nag.
        for _ in 0..3 {
            h.poll();
        }
        assert_eq!(
            h.sent()
                .iter()
                .filter(|(chat, _)| chat == OPERATOR_CHAT)
                .count(),
            notices
        );
    }

    #[test]
    fn the_operator_thread_being_over_budget_holds_the_request() {
        // The reply budget for the *operator's* thread is already spent, so the notification cannot go
        // this tick. The request stays open and un-notified and the next tick tries again — an ask
        // marked "sent" that nobody received is an ask that dies in silence.
        let mut h = Harness::new(json!({
            "approvals": {"enabled": true, "grant": ["bash"], "expire_seconds": 600},
            "agent": {"tier_tools": {"trusted": ["read", "search"]}}
        }));
        let now = imessage_bridge::paths::now();
        h.bridge.state.data.reply_times.insert(
            OPERATOR_CHAT.into(),
            serde_json::json!([now, now - 1.0, now - 2.0]),
        );
        h.f.config.max_replies_per_hour = 3;
        h.rebuild(Options::default());
        h.agent.set_reply("ok\nASK bash | build it");
        h.inbound("build it");
        h.poll();
        // The operator's thread has no room left, so the notification could not go.
        let open = h.bridge.state.open_approvals();
        assert_eq!(open.len(), 1);
        assert_eq!(
            open[0].notified_at, 0.0,
            "the request was marked notified without being sent"
        );
        assert!(
            h.kinds().contains(&"ask_held".to_string()),
            "{:?}",
            h.kinds()
        );
        // And a later tick, once the budget has room, tells them after all.
        h.bridge.state.data.reply_times.remove(OPERATOR_CHAT);
        h.rebuild(Options::default());
        h.poll();
        assert!(h.bridge.state.open_approvals()[0].notified_at > 0.0);
        assert!(
            h.sent()
                .iter()
                .any(|(chat, text)| chat == OPERATOR_CHAT && text.contains("asks for bash"))
        );
    }
}

//! Reading Apple's store: what a row means, and what must never be answered.
//!
//! Ported from the Python suite's `tests/test_db.py`.

mod support;

use imessage_bridge::db::{APPLE_EPOCH_OFFSET, ChatStore, apple_time};
use support::{FRIEND, FRIEND_CHAT, FakeDatabase, MessageOptions, apple_time as apple_stamp};

fn store_for(fake: &FakeDatabase) -> ChatStore {
    ChatStore::open(&fake.path).expect("the fake chat.db opens read-only")
}

#[test]
fn latest_rowid_tracks_the_table() {
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    let store = store_for(&fake);
    assert_eq!(store.latest_rowid(), 0);
    fake.inbound(FRIEND_CHAT, FRIEND, "hi");
    assert_eq!(store.latest_rowid(), 1);
}

#[test]
fn inbound_is_attributed_to_its_one_to_one_thread() {
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    let mut store = store_for(&fake);
    fake.inbound(FRIEND_CHAT, FRIEND, "are we still on");
    let msg = store.rows_after(0, 50).remove(0);
    assert_eq!(msg.chat_guid, FRIEND_CHAT);
    assert!(msg.is_direct());
    assert!(!msg.from_me);
    assert_eq!(msg.text, "are we still on");
}

#[test]
fn group_threads_are_flagged_not_filtered_here() {
    let mut fake = FakeDatabase::new();
    fake.chat("chat999", "iMessage;+;chat999", "Team", 45);
    let mut store = store_for(&fake);
    fake.inbound("iMessage;+;chat999", FRIEND, "team standup");
    let msg = store.rows_after(0, 50).remove(0);
    assert!(msg.is_group);
    assert!(imessage_bridge::db::filter_inbound(&[msg]).is_empty());
}

#[test]
fn tapbacks_are_marked_and_dropped() {
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    let mut store = store_for(&fake);
    fake.message(
        FRIEND_CHAT,
        FRIEND,
        "",
        MessageOptions {
            tapback: 2001,
            ..Default::default()
        },
    );
    fake.message(
        FRIEND_CHAT,
        FRIEND,
        "",
        MessageOptions {
            tapback: 2006,
            emoji: Some("🔥".to_string()),
            ..Default::default()
        },
    );
    let rows = store.rows_after(0, 50);
    assert!(rows.iter().all(|row| row.is_reaction));
    assert_eq!(rows[0].reaction_emoji, "👍");
    assert_eq!(rows[1].reaction_emoji, "🔥");
    assert!(imessage_bridge::db::filter_inbound(&rows).is_empty());
}

#[test]
fn rich_text_falls_back_to_attributed_body() {
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    let mut store = store_for(&fake);
    fake.message(
        FRIEND_CHAT,
        FRIEND,
        "bold-ish",
        MessageOptions {
            rich: true,
            ..Default::default()
        },
    );
    assert_eq!(store.rows_after(0, 50)[0].text, "bold-ish");
}

#[test]
fn a_watermark_only_ever_moves_forward() {
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    let mut store = store_for(&fake);
    for index in 0..4 {
        fake.message(
            FRIEND_CHAT,
            FRIEND,
            &format!("m{index}"),
            MessageOptions {
                unix_time: 1_700_000_000.0 + index as f64,
                ..Default::default()
            },
        );
    }
    let seen: Vec<String> = store
        .rows_after(2, 50)
        .into_iter()
        .map(|msg| msg.text)
        .collect();
    assert_eq!(seen, vec!["m2".to_string(), "m3".to_string()]);
}

#[test]
fn system_and_error_and_bogus_types_are_not_inbound() {
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    let mut store = store_for(&fake);
    fake.message(
        FRIEND_CHAT,
        FRIEND,
        "You deleted a message",
        MessageOptions {
            system: true,
            ..Default::default()
        },
    );
    fake.message(
        FRIEND_CHAT,
        FRIEND,
        "failed",
        MessageOptions {
            error: 1000,
            ..Default::default()
        },
    );
    fake.message(
        FRIEND_CHAT,
        FRIEND,
        "app thing",
        MessageOptions {
            item_type: 11,
            ..Default::default()
        },
    );
    let rows = store.rows_after(0, 50);
    assert_eq!(rows.len(), 3, "the store still sees them");
    assert!(
        imessage_bridge::db::filter_inbound(&rows).is_empty(),
        "none of them are inbound"
    );
}

#[test]
fn attachment_paths_resolve() {
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    let mut store = store_for(&fake);
    fake.message(
        FRIEND_CHAT,
        FRIEND,
        "look",
        MessageOptions {
            attachments: vec!["shot.jpg".to_string()],
            ..Default::default()
        },
    );
    assert!(fake.join("attach").is_dir());
    let msg = store.rows_after(0, 50).remove(0);
    assert!(msg.has_attachments);
    let paths = store.attachment_paths(msg.rowid);
    assert_eq!(paths.len(), 1);
    assert!(paths[0].ends_with("shot.jpg"), "{paths:?}");
    assert!(std::path::Path::new(&paths[0]).exists());
}

#[test]
fn history_is_oldest_first_and_excludes_the_new() {
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    let store = store_for(&fake);
    for index in 0..5 {
        fake.message(
            FRIEND_CHAT,
            FRIEND,
            &format!("old {index}"),
            MessageOptions {
                unix_time: 1_700_000_000.0 + index as f64,
                ..Default::default()
            },
        );
    }
    let history: Vec<String> = store
        .history(FRIEND_CHAT, 5, 3)
        .into_iter()
        .map(|msg| msg.text)
        .collect();
    assert_eq!(
        history,
        vec![
            "old 1".to_string(),
            "old 2".to_string(),
            "old 3".to_string()
        ]
    );
}

#[test]
fn history_orders_by_time_not_rowid() {
    // Restored backups can carry old timestamps at high rowids, as happens after an iCloud sync.
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    let store = store_for(&fake);
    fake.message(
        FRIEND_CHAT,
        FRIEND,
        "ancient",
        MessageOptions {
            unix_time: 1_400_000_000.0,
            ..Default::default()
        },
    );
    fake.message(
        FRIEND_CHAT,
        FRIEND,
        "recent",
        MessageOptions {
            unix_time: 1_700_000_000.0,
            ..Default::default()
        },
    );
    fake.raw_execute("UPDATE message SET ROWID=99 WHERE text='ancient'");
    fake.raw_execute("UPDATE chat_message_join SET message_id=99 WHERE message_id=1");
    let history: Vec<String> = store
        .history(FRIEND_CHAT, 100, 5)
        .into_iter()
        .map(|msg| msg.text)
        .collect();
    assert_eq!(history, vec!["ancient".to_string(), "recent".to_string()]);
}

#[test]
fn read_state_comes_from_date_read() {
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    let mut store = store_for(&fake);
    fake.message(
        FRIEND_CHAT,
        FRIEND,
        "unread",
        MessageOptions {
            unix_time: 1_700_000_000.0,
            ..Default::default()
        },
    );
    fake.message(
        FRIEND_CHAT,
        FRIEND,
        "read",
        MessageOptions {
            unix_time: 1_700_000_001.0,
            read: true,
            ..Default::default()
        },
    );
    let rows = store.rows_after(0, 50);
    assert_eq!(
        rows.iter().map(|m| m.read()).collect::<Vec<_>>(),
        vec![false, true]
    );
    assert_eq!(
        imessage_bridge::db::apple_year(rows[1].read_at.unwrap()),
        2023
    );
    assert!(!store.read_state(rows[0].rowid));
    assert!(store.read_state(rows[1].rowid));
}

#[test]
fn find_direct_chat_handles_both_service_prefix_shapes() {
    // Real guids are "iMessage;-;+1555…" or "any;-;+1555…"; both must resolve, and the group form
    // ("iMessage;+;chat123") must not.
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    fake.chat("+15550001234", "any;-;+15550001234", "", 1);
    fake.chat("chat77", "SMS;+;chat77", "", 45);
    let store = store_for(&fake);
    assert_eq!(store.find_direct_chat(FRIEND).as_deref(), Some(FRIEND_CHAT));
    assert_eq!(
        store.find_direct_chat("+15550001234").as_deref(),
        Some("any;-;+15550001234")
    );
    assert_eq!(
        store.find_direct_chat("+1 (555) 123-4567").as_deref(),
        Some(FRIEND_CHAT)
    );
    assert_eq!(store.find_direct_chat("chat77"), None);
    assert_eq!(store.find_direct_chat(""), None);
}

#[test]
fn chats_lists_only_direct_threads() {
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    fake.chat("chat999", "iMessage;+;chat999", "Team", 45);
    let store = store_for(&fake);
    let recent = crate::paths_now() - 60.0;
    fake.message(
        FRIEND_CHAT,
        FRIEND,
        "hello there",
        MessageOptions {
            unix_time: recent,
            ..Default::default()
        },
    );
    fake.message(
        "iMessage;+;chat999",
        FRIEND,
        "standup",
        MessageOptions {
            unix_time: recent,
            ..Default::default()
        },
    );
    let rows = store.chats(10, 30, false);
    assert_eq!(
        rows.iter()
            .map(|row| row.identifier.clone())
            .collect::<Vec<_>>(),
        vec![FRIEND.to_string()]
    );
}

#[test]
fn an_unreadable_database_says_why() {
    let error = ChatStore::open("/tmp/definitely-not-here.db").expect_err("no such file");
    assert!(
        error.to_string().contains("no chat.db"),
        "the message should name the file: {error}"
    );
}

#[test]
fn a_denied_database_says_what_to_grant() {
    // A file that exists but cannot be opened is the Full Disk Access failure, and the message has
    // to say so: "unable to open database file" on its own sends people looking at permissions on
    // the file instead of the process.
    let dir = support::TempDir::new("denied");
    let path = dir.join("chat.db");
    std::fs::write(&path, b"not a database").unwrap();
    let error = ChatStore::open(&path.to_string_lossy()).expect_err("not a database");
    assert!(error.to_string().contains("Full Disk Access"), "{error}");
}

#[test]
fn reopen_keeps_working() {
    let mut fake = FakeDatabase::new();
    fake.chat(FRIEND, FRIEND_CHAT, "", 1);
    let mut store = store_for(&fake);
    fake.inbound(FRIEND_CHAT, FRIEND, "before");
    store.reopen().expect("reopen the rotated file");
    fake.inbound(FRIEND_CHAT, FRIEND, "after");
    let seen: Vec<String> = store
        .rows_after(0, 50)
        .into_iter()
        .map(|msg| msg.text)
        .collect();
    assert_eq!(seen, vec!["before".to_string(), "after".to_string()]);
}

#[test]
fn apple_time_reads_nanoseconds_by_default() {
    assert_eq!(
        apple_time(Some(apple_stamp(1_700_000_000.0))),
        1_700_000_000.0
    );
}

#[test]
fn apple_time_reads_whichever_unit_the_row_uses() {
    let apple_seconds = 1_700_000_000.0 - APPLE_EPOCH_OFFSET;
    for value in [
        apple_seconds as i64,
        (apple_seconds * 1e3) as i64,
        (apple_seconds * 1e6) as i64,
        (apple_seconds * 1e9) as i64,
    ] {
        assert!(
            (apple_time(Some(value)) - 1_700_000_000.0).abs() < 1.0,
            "{value} should read as 2023"
        );
    }
}

#[test]
fn zero_and_absent_are_both_1970() {
    assert_eq!(imessage_bridge::db::apple_year(apple_time(Some(0))), 1970);
    assert_eq!(imessage_bridge::db::apple_year(apple_time(None)), 1970);
}

fn paths_now() -> f64 {
    imessage_bridge::paths::now()
}

// -- mentions, in both shapes Apple has used -------------------------------

fn mention_row(store: &mut imessage_bridge::db::ChatStore) -> Vec<String> {
    store
        .rows_after(0, 10)
        .into_iter()
        .find(|msg| !msg.mentions.is_empty())
        .map(|msg| msg.mentions)
        .unwrap_or_default()
}

#[test]
fn mentions_are_read_from_a_blob_column() {
    let mut fake = FakeDatabase::new();
    fake.message(
        "iMessage;+;chat77",
        FRIEND,
        "hey @bridge",
        MessageOptions {
            mentions: vec!["+15550000001".into()],
            ..Default::default()
        },
    );
    let mut store = ChatStore::open(&fake.path).expect("opens");
    assert_eq!(mention_row(&mut store), vec!["+15550000001".to_string()]);
}

#[test]
fn mentions_are_read_from_a_text_column_too() {
    // The reader used to ask for one Rust type only, and a TEXT store then looks exactly like a
    // conversation where nobody mentioned the bridge — so the bridge stops answering in groups and
    // nothing anywhere says why.
    let mut fake = FakeDatabase::new();
    fake.mentions_as_text = true;
    fake.message(
        "iMessage;+;chat77",
        FRIEND,
        "hey @bridge",
        MessageOptions {
            mentions: vec!["+15550000001".into()],
            ..Default::default()
        },
    );
    let mut store = ChatStore::open(&fake.path).expect("opens");
    assert_eq!(mention_row(&mut store), vec!["+15550000001".to_string()]);
}

#[test]
fn a_group_row_carries_the_message_it_replies_to() {
    let mut fake = FakeDatabase::new();
    fake.message(
        "iMessage;+;chat77",
        "",
        "the plan is nine",
        MessageOptions {
            from_me: true,
            guid: Some("p:0:PARENT".into()),
            ..Default::default()
        },
    );
    fake.message(
        "iMessage;+;chat77",
        FRIEND,
        "and after that?",
        MessageOptions {
            reply_to: Some("p:0:PARENT".into()),
            ..Default::default()
        },
    );
    let mut store = ChatStore::open(&fake.path).expect("opens");
    let rows = store.rows_after(0, 10);
    let reply = rows.iter().find(|msg| !msg.reply_to.is_empty());
    assert_eq!(
        reply.map(|msg| msg.reply_to.clone()),
        Some("p:0:PARENT".to_string()),
        "the reply's parent must be identifiable by guid"
    );
}

#[test]
fn a_1to1_row_does_not_pay_for_group_columns() {
    // mentions/reply_to are read per row and only where they can matter; a 1:1 row leaves them empty
    // without touching the extra tables.
    let mut fake = FakeDatabase::new();
    fake.message(
        FRIEND_CHAT,
        FRIEND,
        "hi",
        MessageOptions {
            mentions: vec!["+15550000001".into()],
            ..Default::default()
        },
    );
    let mut store = ChatStore::open(&fake.path).expect("opens");
    let rows = store.rows_after(0, 10);
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].mentions.is_empty(),
        "a 1:1 thread does not look mentions up at all"
    );
}

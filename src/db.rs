//! Read-only access to Messages' `chat.db`.
//!
//! Every query here is a read. The bridge never writes to Apple's database; outbound messages
//! and reactions go through Messages itself (see [`crate::send`]), because a row inserted into
//! `chat.db` does not reliably reach the other side and can corrupt the store's own sync.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags, Row};
use serde::Serialize;

use crate::error::Error;

/// Seconds between 1970-01-01 and 2001-01-01, which is where Messages starts counting.
pub const APPLE_EPOCH_OFFSET: f64 = 978_307_200.0;

const SELECT_AFTER: &str = "
SELECT m.ROWID AS rowid, m.guid AS guid, m.text AS text, m.attributedBody AS attributed,
       m.date AS date, m.date_read AS date_read, m.is_from_me AS from_me,
       m.associated_message_type AS assoc, m.is_system_message AS system, m.error AS error,
       m.item_type AS item_type, m.is_spam AS spam, m.cache_has_attachments AS has_attach,
       m.subject AS subject, h.id AS handle, h.service AS service
FROM message m LEFT JOIN handle h ON h.ROWID = m.handle_id
WHERE m.ROWID > ? ORDER BY m.ROWID ASC LIMIT ?";

/// The parent of a threaded reply. `thread_id` is the ROWID of the message being replied to; an
/// ordinary message has 0 or NULL, which yields no row.
const SELECT_REPLY_TO: &str = "
SELECT p.guid FROM message m JOIN message p ON p.ROWID = m.thread_id
WHERE m.ROWID = ?";

/// Apple stores mentions per message as JSON in `message_infos` (macOS 12 and later). Older stores
/// keep them only inside the attributed body, which is why every caller of this tolerates the table
/// being absent.
const SELECT_MENTIONS: &str = "SELECT data FROM message_infos WHERE message_id = ?";

const SELECT_CHAT_OF_MESSAGE: &str = "
SELECT c.guid AS guid, c.style AS style, c.chat_identifier AS identifier, c.display_name AS name
FROM chat c JOIN chat_message_join cm ON cm.chat_id = c.ROWID
WHERE cm.message_id = ?";

/// chat.db is missing or unreadable — almost always: no Full Disk Access.
#[derive(Debug, Clone)]
pub struct DatabaseUnavailable(pub String);

impl std::fmt::Display for DatabaseUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DatabaseUnavailable {}

/// One row of `message`, in the shape the rest of the bridge wants.
#[derive(Debug, Clone, Serialize, Default)]
pub struct Msg {
    pub rowid: i64,
    pub guid: String,
    pub text: String,
    /// Unix seconds. Apple stores nanoseconds since 2001; see [`apple_time`].
    pub date: f64,
    pub handle: String,
    pub chat_guid: String,
    pub chat_name: String,
    pub service: String,
    pub from_me: bool,
    pub has_attachments: bool,
    pub attachments: Vec<String>,
    pub subject: String,
    pub is_reaction: bool,
    pub reaction_emoji: String,
    pub is_group: bool,
    pub system: bool,
    pub error: i64,
    pub item_type: i64,
    pub spam: bool,
    /// `None` when the schema has no `date_read` column at all (pre-Yosemite stores).
    pub read_at: Option<f64>,
    /// The guid of the message this one replies to, when the store records a threaded reply.
    ///
    /// It is how "reply to the bridge" is recognised in a group: the bridge's own outbound rows are
    /// recorded with their guids, and a reply's `thread_id` points at one of them.
    pub reply_to: String,
    /// Ids mentioned in this message, as Apple stores them — a handle like `+1555…`, a chat id, or a
    /// person guid. Empty when the store has no `message_infos` table.
    pub mentions: Vec<String>,
}

/// `{"mentions":[{"range":{…},"id":";+15551234567"}, …]}`.
pub fn mention_ids(json_text: &str) -> Vec<String> {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(json_text) else {
        return Vec::new();
    };
    parsed
        .get("mentions")
        .and_then(|mentions| mentions.as_array())
        .map(|mentions| {
            mentions
                .iter()
                .filter_map(|mention| {
                    mention
                        .get("id")
                        .and_then(|id| id.as_str())
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

impl Msg {
    /// Messages records a read as nanoseconds since 2001; zero and NULL both mean unread.
    pub fn read(&self) -> bool {
        self.read_at.map(apple_year).unwrap_or(1970) > 2001
    }

    pub fn is_direct(&self) -> bool {
        !self.is_group
    }

    /// `14:02:11 "Friend" 'are we still on'` — one line for a log or a status table.
    pub fn display(&self) -> String {
        let who = if !self.chat_name.is_empty() {
            self.chat_name.clone()
        } else if !self.handle.is_empty() {
            self.handle.clone()
        } else {
            "unknown".into()
        };
        let preview: String = self.text.chars().take(60).collect();
        format!("{} {who} {preview:?}", local_stamp_at(self.date))
    }

    pub fn local_stamp(&self) -> String {
        local_stamp_at(self.date)
    }

    /// A message worth answering: from a person, in a 1:1 thread, with something in it.
    pub fn is_inbound(&self) -> bool {
        !(self.from_me || self.is_reaction || self.is_group || self.system || self.spam)
            && self.error == 0
            && (self.item_type == 0 || self.item_type == 1)
            && !(self.text.is_empty() && self.attachments.is_empty())
    }
}

fn local_stamp_at(unix: f64) -> String {
    match utc_of(unix) {
        Some(moment) => moment
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M %Z")
            .to_string(),
        None => "unknown time".to_string(),
    }
}

fn utc_of(unix: f64) -> Option<DateTime<Utc>> {
    Utc.timestamp_opt(unix.floor() as i64, ((unix - unix.floor()) * 1e9) as u32)
        .single()
}

/// chat.db stores nanoseconds since 2001-01-01; older rows use coarser units.
///
/// Magnitudes now, in each unit: seconds ~8e8, milliseconds ~8e11, microseconds ~8e14,
/// nanoseconds ~8e17 — so the size of the number says which one it is.
pub fn apple_time(value: Option<i64>) -> f64 {
    let Some(number) = value else { return 0.0 };
    let number = number as f64;
    let seconds = if number > 1e16 {
        number / 1e9
    } else if number > 1e13 {
        number / 1e6
    } else if number > 1e10 {
        number / 1e3
    } else {
        number
    };
    if number == 0.0 {
        return 0.0;
    }
    seconds + APPLE_EPOCH_OFFSET
}

/// Which calendar year an Apple timestamp falls in, for the "is this a real read receipt" tests.
pub fn apple_year(unix: f64) -> i32 {
    utc_of(unix).map(|moment| moment.year()).unwrap_or(1970)
}

use chrono::Datelike;

/// Best-effort plain text out of the `attributedBody` NSKeyedArchiver plist.
///
/// Newer Messages leaves `text` empty and stores the string in a keyed archive, so without this
/// the bridge would see a long message as an empty one — and an empty message is not answered.
pub fn attributed_text(blob: &[u8]) -> String {
    if blob.is_empty() {
        return String::new();
    }
    let Ok(value) = plist::Value::from_reader(std::io::Cursor::new(blob)) else {
        return String::new();
    };
    let Some(objects) = value
        .as_dictionary()
        .and_then(|root| root.get("$objects"))
        .and_then(plist::Value::as_array)
    else {
        return String::new();
    };
    const SKIP: [&str; 5] = [
        "NSString",
        "NSColor",
        "NSFont",
        "__NSAttributeDictionary",
        "NSKeyedArchiveRootObjectKey",
    ];
    let mut best = String::new();
    for entry in objects {
        let Some(text) = entry.as_string() else {
            continue;
        };
        if text.trim().is_empty() || SKIP.contains(&text) {
            continue;
        }
        if text.chars().count() > best.chars().count() {
            best = text.to_string();
        }
    }
    best
}

pub fn is_reaction(associated_message_type: i64) -> bool {
    associated_message_type >= 2000
}

/// 2000 love, 2001 like, 2002 dislike, 2003 laugh, 2004 emphasize, 2005 question.
/// 2006+ is a custom emoji, and the emoji itself is in `associated_message_emoji`.
pub fn reaction_emoji(associated_message_type: i64) -> &'static str {
    match associated_message_type {
        2000 => "❤️",
        2001 => "👍",
        2002 => "👎",
        2003 => "😂",
        2004 => "‼️",
        2005 => "❓",
        _ => "",
    }
}

/// A recent 1:1 thread, for filling in the allowlist.
#[derive(Debug, Clone, Serialize)]
pub struct ChatSummary {
    pub guid: String,
    /// style 45/40 (group iMessage / MMS) rather than 1 (1:1).
    pub is_group: bool,
    pub identifier: String,
    pub name: String,
    pub service: String,
    pub last: String,
    pub messages: i64,
}

#[derive(Debug)]
pub struct ChatStore {
    pub path: String,
    conn: Connection,
    pub attach_root: String,
    columns: HashSet<String>,
    attachment_cache: HashMap<i64, Vec<String>>,
}

impl ChatStore {
    /// Open `chat.db` read-only. Fails loudly if macOS is refusing the read.
    pub fn open(path: &str) -> std::result::Result<ChatStore, DatabaseUnavailable> {
        if !Path::new(path).exists() {
            return Err(DatabaseUnavailable(format!("no chat.db at {path}")));
        }
        let attach_root = Path::new(path)
            .parent()
            .map(|p| p.join("Attachments"))
            .unwrap_or_else(|| PathBuf::from(path))
            .to_string_lossy()
            .into_owned();
        let conn = Connection::open_with_flags(
            format!("file:{path}?mode=ro"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|exc| {
            DatabaseUnavailable(format!(
                "cannot read {path} ({exc}). If it says unable to open database file, the \
                 process running the bridge needs Full Disk Access."
            ))
        })?;
        // Proving the read works is the point: an open that succeeds against a file the sandbox
        // will not let us query looks identical until the first poll.
        if conn
            .query_row("SELECT COUNT(*) FROM message", [], |_row| Ok(()))
            .is_err()
        {
            return Err(DatabaseUnavailable(format!(
                "cannot query {path}. If it says unable to open database file, the process \
                 running the bridge needs Full Disk Access."
            )));
        }
        let columns = table_columns(&conn);
        Ok(ChatStore {
            path: path.to_string(),
            conn,
            attach_root,
            columns,
            attachment_cache: HashMap::new(),
        })
    }

    pub fn close(self) {
        drop(self.conn);
    }

    /// chat.db is replaced periodically by Messages; a stale handle stops seeing rows.
    pub fn reopen(&mut self) -> std::result::Result<(), DatabaseUnavailable> {
        let fresh = ChatStore::open(&self.path)?;
        self.conn = fresh.conn;
        self.columns = fresh.columns;
        self.attachment_cache.clear();
        Ok(())
    }

    pub fn has_column(&self, name: &str) -> bool {
        self.columns.contains(name)
    }

    pub fn latest_rowid(&self) -> i64 {
        self.conn
            .query_row("SELECT IFNULL(MAX(ROWID), 0) FROM message", [], |row| {
                row.get(0)
            })
            .unwrap_or(0)
    }

    // -- reading -----------------------------------------------------------

    pub fn rows_after(&mut self, after_rowid: i64, limit: i64) -> Vec<Msg> {
        let sql = if self.has_column("associated_message_emoji") {
            SELECT_AFTER.replace(
                "m.associated_message_type AS assoc,",
                "m.associated_message_type AS assoc, m.associated_message_emoji AS emoji,",
            )
        } else {
            SELECT_AFTER.to_string()
        };
        self.query_msgs(&sql, after_rowid, limit)
    }

    fn query_msgs(&mut self, sql: &str, after_rowid: i64, limit: i64) -> Vec<Msg> {
        let mut rows: Vec<Msg> = Vec::new();
        if let Ok(statement) = self.conn.prepare(sql) {
            let mut statement = statement;
            if let Ok(iter) = statement.query_map(rusqlite::params![after_rowid, limit], |row| {
                Self::row_to_msg(row)
            }) {
                for row in iter.flatten() {
                    rows.push(row);
                }
            }
        }
        for msg in &mut rows {
            let (guid, name, is_group) = self.chat_of(msg.rowid);
            msg.chat_guid = guid;
            msg.chat_name = name;
            msg.is_group = is_group;
            // Only group rows need the extra two reads: nobody is @-mentioned in a 1:1 thread, and a
            // reply in a 1:1 thread is the conversation itself.
            if is_group {
                msg.reply_to = self.reply_to(msg.rowid);
                msg.mentions = self.mentions(msg.rowid);
            }
        }
        rows
    }

    fn row_to_msg(row: &Row) -> rusqlite::Result<Msg> {
        let text = text_of(row, "text");
        let attributed = row.get::<_, Option<Vec<u8>>>("attributed").ok().flatten();
        let text = if text.is_empty() {
            attributed
                .map(|blob| attributed_text(&blob))
                .unwrap_or_default()
        } else {
            text
        };
        let assoc = row
            .get::<_, Option<i64>>("assoc")
            .ok()
            .flatten()
            .unwrap_or(0);
        let emoji = row
            .get::<_, Option<String>>("emoji")
            .ok()
            .flatten()
            .unwrap_or_default()
            .trim()
            .to_string();
        let date_read = row
            .get::<_, Option<i64>>("date_read")
            .ok()
            .flatten()
            .map(|value| apple_time(Some(value)));
        Ok(Msg {
            rowid: row.get("rowid").unwrap_or(0),
            guid: row
                .get::<_, Option<String>>("guid")
                .ok()
                .flatten()
                .unwrap_or_default(),
            text,
            date: apple_time(row.get::<_, Option<i64>>("date").ok().flatten()),
            handle: row
                .get::<_, Option<String>>("handle")
                .ok()
                .flatten()
                .unwrap_or_default()
                .trim()
                .to_string(),
            service: row
                .get::<_, Option<String>>("service")
                .ok()
                .flatten()
                .unwrap_or_default()
                .trim()
                .to_string(),
            from_me: row
                .get::<_, Option<i64>>("from_me")
                .ok()
                .flatten()
                .unwrap_or(0)
                != 0,
            has_attachments: row
                .get::<_, Option<i64>>("has_attach")
                .ok()
                .flatten()
                .unwrap_or(0)
                != 0,
            subject: row
                .get::<_, Option<String>>("subject")
                .ok()
                .flatten()
                .unwrap_or_default()
                .trim()
                .to_string(),
            is_reaction: is_reaction(assoc),
            reaction_emoji: if emoji.is_empty() {
                reaction_emoji(assoc).to_string()
            } else {
                emoji
            },
            system: row
                .get::<_, Option<i64>>("system")
                .ok()
                .flatten()
                .unwrap_or(0)
                != 0,
            error: row
                .get::<_, Option<i64>>("error")
                .ok()
                .flatten()
                .unwrap_or(0),
            item_type: row
                .get::<_, Option<i64>>("item_type")
                .ok()
                .flatten()
                .unwrap_or(0),
            spam: row
                .get::<_, Option<i64>>("spam")
                .ok()
                .flatten()
                .unwrap_or(0)
                != 0,
            read_at: date_read,
            ..Default::default()
        })
    }

    /// `';-;'` marks a 1:1 thread, `';+;'` a group. Prefer the 1:1 thread a message appears in,
    /// because a message can be joined to both and the group one has the wrong window on screen.
    /// The parent message's guid, or empty. A store with no `thread_id` column simply fails to
    /// prepare, which is the same answer as "this was not a reply".
    fn reply_to(&self, rowid: i64) -> String {
        self.conn
            .prepare(SELECT_REPLY_TO)
            .ok()
            .and_then(|mut statement| {
                statement
                    .query_row([rowid], |row| row.get::<_, Option<String>>(0))
                    .ok()
                    .flatten()
            })
            .unwrap_or_default()
    }

    /// The ids mentioned in a message, read out of Apple's JSON. Anything the store says in a shape
    /// this does not recognise yields nothing rather than a wrong answer: a bridge that thought it
    /// was addressed would speak in front of people unprompted.
    fn mentions(&self, rowid: i64) -> Vec<String> {
        // No `message_infos` table (pre-Monterey) means prepare fails, which reads as "nobody was
        // mentioned" — the safe direction for a bridge that would otherwise speak unprompted.
        // Some stores keep `data` as BLOB and some as TEXT, and rusqlite will not read one as the
        // other, so the closure accepts either. Reading only one would turn mentions silently off on
        // the machines that stored it the other way — indistinguishable from "nobody was mentioned".
        let raw: Option<Vec<u8>> =
            self.conn
                .prepare(SELECT_MENTIONS)
                .ok()
                .and_then(|mut statement| {
                    statement
                        .query_row([rowid], |row| {
                            let blob = row.get::<_, Option<Vec<u8>>>(0).ok().flatten();
                            Ok(blob.or_else(|| {
                                row.get::<_, Option<String>>(0)
                                    .ok()
                                    .flatten()
                                    .map(String::into_bytes)
                            }))
                        })
                        .ok()
                        .flatten()
                });
        let Some(raw) = raw else {
            return Vec::new();
        };
        let Ok(text) = std::str::from_utf8(&raw) else {
            return Vec::new();
        };
        mention_ids(text)
    }

    fn chat_of(&self, rowid: i64) -> (String, String, bool) {
        let mut found: Vec<(String, String)> = Vec::new();
        if let Ok(mut statement) = self.conn.prepare(SELECT_CHAT_OF_MESSAGE) {
            if let Ok(iter) = statement.query_map([rowid], |row| {
                Ok((
                    row.get::<_, Option<String>>("guid")
                        .ok()
                        .flatten()
                        .unwrap_or_default(),
                    row.get::<_, Option<String>>("name")
                        .ok()
                        .flatten()
                        .unwrap_or_default(),
                ))
            }) {
                for row in iter.flatten() {
                    found.push(row);
                }
            }
        }
        let direct: Vec<(String, String)> = found
            .iter()
            .filter(|(guid, _)| guid.contains(";-;"))
            .cloned()
            .collect();
        let chosen = if !direct.is_empty() {
            direct[0].clone()
        } else if !found.is_empty() {
            found[0].clone()
        } else {
            return (String::new(), String::new(), true);
        };
        (chosen.0, chosen.1.trim().to_string(), direct.is_empty())
    }

    /// The last few messages in a thread, oldest first, used to seed a cold session.
    ///
    /// A first turn in a thread Tau has never seen arrives with no context at all; three lines of
    /// history turns "yes" into an answer instead of a question.
    pub fn history(&self, chat_guid: &str, before_rowid: i64, limit: i64) -> Vec<Msg> {
        let sql = "
SELECT m.ROWID AS rowid, m.guid AS guid, m.text AS text, m.attributedBody AS attributed,
       m.date AS date, m.is_from_me AS from_me, m.associated_message_type AS assoc,
       m.is_system_message AS system, m.error AS error, m.item_type AS item_type,
       m.is_spam AS spam, m.cache_has_attachments AS has_attach, m.subject AS subject,
       h.id AS handle, h.service AS service
FROM message m
JOIN handle h ON h.ROWID = m.handle_id
JOIN chat_message_join cm ON cm.message_id = m.ROWID
JOIN chat c ON c.ROWID = cm.chat_id
WHERE c.guid = ? AND m.ROWID < ? AND m.is_system_message = 0 AND m.associated_message_type = 0
ORDER BY IFNULL(m.date, 0) DESC, m.ROWID DESC LIMIT ?";
        let mut rows: Vec<Msg> = Vec::new();
        if let Ok(mut statement) = self.conn.prepare(sql) {
            if let Ok(iter) = statement.query_map(
                rusqlite::params![chat_guid, before_rowid, limit.max(1)],
                Self::row_to_msg,
            ) {
                for row in iter.flatten() {
                    rows.push(row);
                }
            }
        }
        rows.reverse();
        rows.into_iter()
            .map(|mut msg| {
                msg.is_group = false;
                msg.chat_guid = chat_guid.to_string();
                msg
            })
            .collect()
    }

    /// Whether Messages has recorded this message as read, straight from the row.
    pub fn read_state(&self, rowid: i64) -> bool {
        self.conn
            .query_row(
                "SELECT date_read FROM message WHERE ROWID = ?",
                [rowid],
                |row| row.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten()
            .map(|value| apple_year(apple_time(Some(value))))
            .unwrap_or(1970)
            >= 2015
    }

    /// The 1:1 thread for a handle, or `None`. Matching ignores formatting differences, because
    /// Messages stores some threads with a country code and some without.
    pub fn find_direct_chat(&self, identifier: &str) -> Option<String> {
        if identifier.is_empty() {
            return None;
        }
        if let Ok(guid) = self.conn.query_row(
            "SELECT guid FROM chat WHERE chat_identifier = ? AND guid LIKE '%;-;%' ORDER BY ROWID LIMIT 1",
            [identifier],
            |row| row.get::<_, String>(0),
        ) {
            return Some(guid);
        }
        let digits = last_digits(identifier, 10);
        if digits.is_empty() {
            return None;
        }
        let mut statement = self
            .conn
            .prepare("SELECT guid FROM chat WHERE guid LIKE '%;-;%'")
            .ok()?;
        let iter = statement
            .query_map([], |row| row.get::<_, String>(0))
            .ok()?;
        iter.flatten().find(|guid| last_digits(guid, 10) == digits)
    }

    /// Recent 1:1 threads, for filling in the allowlist.
    /// Recent threads, 1:1 or group depending on `groups_only`.
    pub fn chats(&self, limit: usize, since_days: i64, groups_only: bool) -> Vec<ChatSummary> {
        let floor = now() - (since_days as f64) * 86_400.0;
        let mut statement = match self.conn.prepare(
            "SELECT c.ROWID AS id, c.guid AS guid, c.chat_identifier AS identifier,
                    c.display_name AS name, c.service_name AS service, c.style AS style,
                    MAX(m.date) AS last_date, COUNT(m.ROWID) AS n
             FROM chat c LEFT JOIN chat_message_join cm ON cm.chat_id = c.ROWID
             LEFT JOIN message m ON m.ROWID = cm.message_id
             GROUP BY c.ROWID ORDER BY last_date DESC LIMIT ?",
        ) {
            Ok(statement) => statement,
            Err(_) => return Vec::new(),
        };
        let iter = match statement.query_map([limit as i64 * 4], |row| {
            Ok((
                row.get::<_, Option<String>>("guid")
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                row.get::<_, Option<String>>("identifier")
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                row.get::<_, Option<String>>("name")
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                row.get::<_, Option<String>>("service")
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                row.get::<_, Option<i64>>("style")
                    .ok()
                    .flatten()
                    .unwrap_or(1),
                row.get::<_, Option<i64>>("last_date").ok().flatten(),
                row.get::<_, Option<i64>>("n").ok().flatten().unwrap_or(0),
            ))
        }) {
            Ok(iter) => iter,
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
        for row in iter.flatten() {
            let (guid, identifier, name, service, style, last_date, count) = row;
            // Messages uses `;+;` in a group chat guid and `;-;` in a 1:1 one; `style` says the same
            // thing and is what Apple's own tooling reads, so both are checked rather than trusting
            // the separator alone.
            let is_group = style >= 40 || guid.contains(";+;chat");
            if is_group != groups_only {
                continue;
            }
            let stamp = match last_date {
                Some(value) => apple_time(Some(value)),
                None => continue,
            };
            if stamp < floor {
                continue;
            }
            out.push(ChatSummary {
                is_group,
                last: utc_of(stamp)
                    .map(|moment| {
                        moment
                            .with_timezone(&Local)
                            .format("%Y-%m-%d %H:%M")
                            .to_string()
                    })
                    .unwrap_or_default(),
                guid,
                identifier,
                name,
                service,
                messages: count,
            });
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    /// Who is in a thread, as handles. Apple keeps membership in `chat_handle_join`; a store without
    /// it — or a thread where it says nothing useful — returns nothing, and the prompt then says the
    /// audience is unknown rather than guessing at who is listening.
    pub fn participants(&self, chat_guid: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let Ok(mut statement) = self.conn.prepare(
            "SELECT h.id AS id FROM handle h
             JOIN chat_handle_join ch ON ch.handle_id = h.ROWID
             JOIN chat c ON c.ROWID = ch.chat_id
             WHERE c.guid = ?",
        ) else {
            return out;
        };
        if let Ok(iter) = statement.query_map([chat_guid], |row| {
            Ok(row
                .get::<_, Option<String>>("id")
                .ok()
                .flatten()
                .unwrap_or_default())
        }) {
            for handle in iter.flatten() {
                if !handle.is_empty() && !out.contains(&handle) {
                    out.push(handle);
                }
            }
        }
        out.sort();
        out
    }

    /// The files Messages downloaded for a message, resolved against the Attachments directory.
    pub fn attachment_paths(&mut self, rowid: i64) -> Vec<String> {
        if let Some(found) = self.attachment_cache.get(&rowid) {
            return found.clone();
        }
        let mut found = Vec::new();
        let mut rows: Vec<(Option<String>, Option<String>, i64)> = Vec::new();
        if let Ok(mut statement) = self.conn.prepare(
            "SELECT a.filename AS filename, a.transfer_name AS name, a.hide_attachment AS hide
             FROM attachment a JOIN message_attachment_join j ON j.attachment_id = a.ROWID
             WHERE j.message_id = ?",
        ) {
            if let Ok(iter) = statement.query_map([rowid], |row| {
                Ok((
                    row.get::<_, Option<String>>("filename").ok().flatten(),
                    row.get::<_, Option<String>>("name").ok().flatten(),
                    row.get::<_, Option<i64>>("hide")
                        .ok()
                        .flatten()
                        .unwrap_or(0),
                ))
            }) {
                for row in iter.flatten() {
                    rows.push(row);
                }
            }
        }
        for (filename, transfer_name, hide) in rows {
            if hide != 0 {
                continue;
            }
            if let Some(path) =
                self.resolve_attachment(filename.as_deref(), transfer_name.as_deref())
            {
                found.push(path);
            }
        }
        self.attachment_cache.insert(rowid, found.clone());
        found
    }

    fn resolve_attachment(
        &self,
        filename: Option<&str>,
        transfer_name: Option<&str>,
    ) -> Option<String> {
        for candidate in filename_candidates(filename.unwrap_or_default()) {
            if !candidate.is_empty() && Path::new(&candidate).exists() {
                return Some(candidate);
            }
        }
        // Older stores keep only the display name; the file is three levels down in Attachments.
        let name = transfer_name.filter(|n| !n.is_empty())?;
        let root = Path::new(&self.attach_root);
        if !root.is_dir() {
            return None;
        }
        for first in std::fs::read_dir(root).ok()?.flatten() {
            let second = std::fs::read_dir(first.path()).ok()?;
            for entry in second.flatten() {
                let third = std::fs::read_dir(entry.path()).ok()?;
                for leaf in third.flatten() {
                    let path = leaf.path();
                    if path.file_name().and_then(|n| n.to_str()) == Some(name) {
                        return Some(path.to_string_lossy().into_owned());
                    }
                }
            }
        }
        None
    }
}

fn text_of(row: &Row, column: &str) -> String {
    row.get::<_, Option<String>>(column)
        .ok()
        .flatten()
        .map(|t| t.trim().to_string())
        .unwrap_or_default()
}

fn table_columns(conn: &Connection) -> HashSet<String> {
    let mut names = HashSet::new();
    if let Ok(mut statement) = conn.prepare("PRAGMA table_info(message)") {
        if let Ok(iter) = statement.query_map([], |row| row.get::<_, String>(1)) {
            for name in iter.flatten() {
                names.insert(name);
            }
        }
    }
    names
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

fn now() -> f64 {
    crate::paths::now()
}

/// `file:///…`, absolute paths, and store-relative paths are all seen in the wild.
fn filename_candidates(filename: &str) -> Vec<String> {
    let text = filename.trim();
    if text.is_empty() {
        return Vec::new();
    }
    if let Some(rest) = text.strip_prefix("file://") {
        return vec![percent_decode(rest)];
    }
    if text.starts_with('/') {
        return vec![text.to_string()];
    }
    vec![
        paths::home()
            .join("Library/Messages")
            .join(text)
            .to_string_lossy()
            .into_owned(),
        text.to_string(),
    ]
}

/// A local `file://` URL is percent-encoded; `%20` in a photo name is common enough to matter.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &text[index + 1..index + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Real incoming texts from a person: no reactions, no system lines, no self-echoes.
pub fn filter_inbound(msgs: &[Msg]) -> Vec<Msg> {
    msgs.iter()
        .filter(|msg| msg.is_inbound())
        .cloned()
        .collect()
}

/// The one error type the store hands back to callers that use `Result`.
impl From<DatabaseUnavailable> for Error {
    fn from(exc: DatabaseUnavailable) -> Self {
        Error::Database(exc.0)
    }
}

use crate::paths;

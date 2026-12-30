//! Reads Signal's own database (`signal.db`), encrypted with SQLCipher, from a private copy.
//!
//! It gives the records `signal_export` gives for the same messages: a person is their ACI
//! (else phone number), a message is its author plus the time it was first sent, and a group
//! keeps the ID its messages were first sent under. Which rows count as messages follows
//! Signal's own backup, `MessageTableArchiveExtensions.kt` and `MessageTypes.java` in 8.38.5.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};

use crate::Stats;
use crate::record::Message;
use crate::signal_export::{LONG_TEXT, place_mentions};
use crate::state::State;

/// Where Signal keeps it, and the files in there that change with every message.
pub const DIR: &str = "data/data/org.thoughtcrime.securesms/databases";
pub const FILES: [&str; 2] = ["signal.db", "signal.db-wal"];

/// Signal's `SqlCipherDatabaseHook`: defaults before the key, the format after it.
const PRAGMAS: &str = "
    PRAGMA cipher_default_kdf_iter = 1;
    PRAGMA cipher_default_page_size = 4096;
    PRAGMA key = '{key}';
    PRAGMA cipher_compatibility = 3;
    PRAGMA kdf_iter = '1';
    PRAGMA cipher_page_size = 4096;";

/// Messages with all their revisions, for those that arrived since ?1. Leaves out stories,
/// replies to them, and messages scheduled for later, whose time and timer are only set when
/// they are sent. An edit's own time can be before the original's.
const MESSAGES: &str = "
    WITH arrived(id) AS (
        SELECT DISTINCT coalesce(original_message_id, _id) FROM message
        WHERE date_received >= ?1 AND story_type = 0 AND parent_story_id = 0
              AND scheduled_date = -1)
    SELECT m._id, a.id AS first, m.thread_id, m.from_recipient_id, m.date_sent, m.type, m.body,
           m.expires_in != 0 OR m.expire_started != 0 AS timed, m.view_once != 0 AS view_once,
           coalesce(m.deleted_by, 0) != 0 AS deleted,
           coalesce(m.quote_author, 0) AS quote_author,
           CASE WHEN m.quote_missing = 0 THEN coalesce(m.quote_id, 0) ELSE 0 END AS quote_id,
           m.link_previews,
           coalesce(m.shared_contacts, '') != ''
               OR EXISTS (SELECT 1 FROM poll WHERE message_id = m._id) AS other
    FROM arrived a JOIN message m ON m._id = a.id OR m.original_message_id = a.id
    ORDER BY first, m._id";

/// Sent and received messages. The other base types are calls and notices, and 27 is a draft.
fn is_message(kind: i64) -> bool {
    const NOTICE: i64 = 0xF_0000_0000 // badges, payments, polls ended, pins, blocks
        | 0x3E00_0000 // not decrypted
        | 0x40_0000 // session ended
        | 0x7_0000 // group or timer changed
        | 0xFF00; // key exchange
    matches!(kind & 0x1F, 20..=26 | 28) && kind & NOTICE == 0
}

/// Opens a private copy of the database. The key is the hex Signal passes as the passphrase.
fn open(copy: &Path, key_hex: &str) -> Result<Connection, String> {
    if key_hex.is_empty() || !key_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("database key is not hex".into());
    }
    let db = crate::open_copy(copy).map_err(|e| e.to_string())?;
    let check = db
        .execute_batch(&PRAGMAS.replace("{key}", key_hex))
        .and_then(|()| db.query_row("PRAGMA quick_check(message)", [], |r| r.get::<_, String>(0)))
        .map_err(|e| e.to_string())?;
    if check == "ok" {
        Ok(db)
    } else {
        Err("the copy is damaged".into())
    }
}

struct Person {
    id: String,
    name: String,
    /// Signal's group ID and the title.
    group: Option<(String, String)>,
}

/// The first of Signal's names for a contact that is set.
fn name(r: &Row, fields: &[&str]) -> rusqlite::Result<String> {
    for field in fields {
        let part = |s: &str| r.get::<_, Option<String>>(format!("{field}{s}").as_str());
        let parts = match *field {
            "username" | "e164" => vec![part("")?],
            _ => vec![part("_given_name")?, part("_family_name")?],
        };
        let parts: Vec<_> = parts
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect();
        if !parts.is_empty() {
            return Ok(parts.join(" "));
        }
    }
    Ok(String::new())
}

fn people(db: &Connection, owner: i64) -> rusqlite::Result<HashMap<i64, Person>> {
    let mut q = db.prepare(
        "SELECT r.*, g.title FROM recipient r LEFT JOIN groups g ON g.recipient_id = r._id",
    )?;
    let rows = q.query_map([], |r| {
        let rid: i64 = r.get("_id")?;
        let text = |c: &str| r.get(c).map(Option::<String>::unwrap_or_default);
        let (aci, e164, pni) = (text("aci")?, text("e164")?, text("pni")?);
        let id = if rid == owner {
            "self".into()
        } else if !aci.is_empty() {
            aci.to_lowercase()
        } else if !e164.is_empty() {
            format!("+{}", e164.trim_start_matches('+'))
        } else if !pni.is_empty() {
            let pni = pni.to_lowercase();
            format!("pni:{}", pni.trim_start_matches("pni:"))
        } else {
            String::new()
        };
        let names: &[&str] = if rid == owner {
            &["profile"]
        } else {
            &["nickname", "system", "profile", "username", "e164"]
        };
        let group = match r.get::<_, i64>("type")? {
            3 => Some((text("group_id")?, text("title")?)),
            _ => None,
        };
        Ok((
            rid,
            Person {
                id,
                name: name(r, names)?,
                group,
            },
        ))
    })?;
    rows.collect()
}

/// The account's own recipient: whoever sent the newest outgoing or got the newest incoming
/// message. After a change of number, older messages can name another one.
fn owner(db: &Connection) -> rusqlite::Result<Option<i64>> {
    db.query_row(
        "SELECT r._id FROM message m JOIN recipient r ON r.type = 0 AND r._id =
             CASE WHEN m.type & 31 = 20 THEN m.to_recipient_id ELSE m.from_recipient_id END
         WHERE m.type & 31 BETWEEN 20 AND 26 ORDER BY m._id DESC LIMIT 1",
        [],
        |r| r.get(0),
    )
    .optional()
}

/// Who wrote a message: their ID and name. Old outgoing group messages can name the group.
fn author(people: &HashMap<i64, Person>, owner: i64, rid: i64) -> (String, String) {
    let person = |rid| people.get(&rid);
    match person(rid) {
        Some(p) if p.group.is_some() => {
            let name = person(owner).map(|p| p.name.clone()).unwrap_or_default();
            ("self".into(), name)
        }
        Some(p) if !p.id.is_empty() => (p.id.clone(), p.name.clone()),
        _ => (format!("recipient:{rid}"), String::new()),
    }
}

/// One revision of a message.
struct Revision {
    id: i64,
    first: i64,
    thread: i64,
    from: i64,
    sent: i64,
    kind: i64,
    body: String,
    timed: bool,
    view_once: bool,
    deleted: bool,
    quote: Option<(i64, i64)>,
    previews: Option<String>,
    other: bool,
}

#[derive(Default)]
pub struct Found {
    pub messages: Vec<Message>,
    pub stats: Stats,
    /// Chat and message IDs of disappearing and view-once messages.
    pub withheld: Vec<(String, String)>,
    /// What to remember, by name.
    pub marks: Vec<(String, String)>,
    /// Long texts that the database cuts, by key, with a hash of what it has of them.
    pub cut: Vec<(String, String)>,
}

/// Reads the messages that arrived since `since_ms`, with `keep` also disappearing ones.
pub fn read(
    copy: &Path,
    key_hex: &str,
    st: &State,
    account: &str,
    since_ms: i64,
    now_ms: i64,
    keep: bool,
) -> Result<Found, String> {
    let e = |e: rusqlite::Error| e.to_string();
    let db = open(copy, key_hex)?;
    let mut found = Found::default();
    let Some(owner) = owner(&db).map_err(e)? else {
        return Ok(found); // a new account
    };
    let people = people(&db, owner).map_err(e)?;
    let mut q = db.prepare(MESSAGES).map_err(e)?;
    let revisions: Vec<Revision> = q
        .query_map([since_ms], |r| {
            let quoted = (r.get("quote_author")?, r.get("quote_id")?);
            Ok(Revision {
                id: r.get("_id")?,
                first: r.get("first")?,
                thread: r.get("thread_id")?,
                from: r.get("from_recipient_id")?,
                sent: r.get("date_sent")?,
                kind: r.get("type")?,
                body: r.get::<_, Option<String>>("body")?.unwrap_or_default(),
                timed: r.get("timed")?,
                view_once: r.get("view_once")?,
                deleted: r.get("deleted")?,
                quote: Some(quoted).filter(|(_, sent)| *sent > 0),
                previews: r.get("link_previews")?,
                other: r.get("other")?,
            })
        })
        .and_then(Iterator::collect)
        .map_err(e)?;

    let mut chats: HashMap<i64, Option<(String, String)>> = HashMap::new();
    for message in revisions.chunk_by(|a, b| a.first == b.first) {
        let (first, last) = (&message[0], &message[message.len() - 1]);
        if !message.iter().all(|r| is_message(r.kind)) {
            found.stats.add("skipped notices", 1);
            continue;
        }
        let known = match chats.entry(first.thread) {
            Entry::Occupied(chat) => chat.into_mut(),
            Entry::Vacant(new) => {
                let marks = &mut found.marks;
                new.insert(chat(&db, st, &people, owner, first.thread, marks)?)
            }
        };
        let Some((chat_id, chat_name)) = known else {
            found.stats.add("skipped in unknown chats", 1);
            continue;
        };
        let (author_id, author_name) = author(&people, owner, first.from);
        let mut sent = first.sent;
        if last.deleted {
            // Signal keeps only the last revision then, and forgets which message it was of.
            sent = st
                .signal_first_sent(chat_id, &author_id, sent)
                .map_err(e)?
                .unwrap_or(sent);
        }
        let mid = format!("{author_id}:{sent}");
        let timed = message.iter().any(|r| r.timed);
        if message.iter().any(|r| r.view_once) || (timed && !keep) {
            let edits = message[1..]
                .iter()
                .map(|r| format!("{author_id}:{}", r.sent));
            let ids = std::iter::once(mid).chain(edits);
            found.withheld.extend(ids.map(|id| (chat_id.clone(), id)));
            found.stats.add("skipped disappearing or view-once", 1);
            continue;
        }
        let base = |version: i64, event: &str| {
            let (chat, mid) = (chat_id.clone(), mid.clone());
            let mut m = Message::new("signal", chat, mid, sent, version, "app-db");
            m.event = event.into();
            m.chat_name = chat_name.clone();
            m.author_id = author_id.clone();
            m.author_name = author_name.clone();
            m.account = account.into();
            m
        };
        if last.deleted {
            let deletion = st.deletion(base(now_ms, "delete")).map_err(e)?;
            found.messages.extend(deletion);
            continue;
        }
        let before = found.messages.len();
        for (i, r) in message.iter().enumerate() {
            let mut m = base(r.sent, if i > 0 { "edit" } else { "message" });
            m.text = mentions(&db, r, &people).map_err(e)?;
            m.reactions = reactions(&db, r.id).map_err(e)?;
            attach(&db, r, &mut m).map_err(e)?;
            if let Some((by, at)) = r.quote {
                m.reply_to = format!("{}:{at}", author(&people, owner, by).0);
            }
            let long = m.extra.contains_key(LONG_TEXT);
            if r.other || (m.text.is_empty() && m.attachments.is_empty() && !long) {
                // Contacts and polls. Never only the earlier text of such a message.
                found.messages.truncate(before);
                found.stats.add("skipped without text or files", 1);
                break;
            }
            // An export has no message with a timer, so this is all there will be of it.
            if long && !timed {
                let (key, hash) = (m.key(), m.sent_hash());
                if st.signal_cut(&key).map_err(e)?.as_ref() == Some(&hash) {
                    continue;
                }
                // Only an export has the rest, so never replace what one gave.
                let known = st.signal_known(&key).map_err(e)?;
                found.cut.push((key, hash));
                if known {
                    continue;
                }
            }
            found.messages.push(m);
        }
    }
    found.stats.set("messages", found.messages.len() as i64);
    Ok(found)
}

/// The ID and name of a thread's chat, or None for one that is not a chat with someone.
fn chat(
    db: &Connection,
    st: &State,
    people: &HashMap<i64, Person>,
    owner: i64,
    thread: i64,
    marks: &mut Vec<(String, String)>,
) -> Result<Option<(String, String)>, String> {
    let e = |e: rusqlite::Error| e.to_string();
    let rid: Option<i64> = db
        .query_row(
            "SELECT recipient_id FROM thread WHERE _id = ?",
            [thread],
            |r| r.get(0),
        )
        .optional()
        .map_err(e)?;
    let Some((rid, person)) = rid.and_then(|rid| Some((rid, people.get(&rid)?))) else {
        return Ok(None);
    };
    if rid == owner {
        return Ok(Some(("self".into(), "Note to Self".into())));
    }
    let Some((group, title)) = &person.group else {
        // Signal's own announcements come from someone without an ID.
        let known = !person.id.is_empty();
        return Ok(known.then(|| (person.id.clone(), person.name.clone())));
    };
    let mark = format!("signal-group:{group}");
    if let Some(id) = st.mark(&mark).map_err(e)? {
        return Ok(Some((id, title.clone())));
    }
    // An export names a group after its messages. Keep that name for good. The same author and
    // time in two chats identifies neither of them.
    let mut q = db
        .prepare(
            "SELECT from_recipient_id, date_sent FROM message m WHERE thread_id = ?
             AND NOT EXISTS (SELECT 1 FROM message o WHERE o.date_sent = m.date_sent
                 AND o.from_recipient_id = m.from_recipient_id AND o.thread_id != m.thread_id)",
        )
        .map_err(e)?;
    let sent: Vec<String> = q
        .query_map([thread], |r| {
            let from = author(people, owner, r.get(0)?).0;
            Ok(format!("{from}:{}", r.get::<_, i64>(1)?))
        })
        .and_then(Iterator::collect)
        .map_err(e)?;
    let id = match st.group_of(&sent).map_err(e)? {
        Some(id) => id,
        None => format!("group:{}", &crate::sha256(group)[..16]),
    };
    marks.push((mark, id.clone()));
    Ok(Some((id, title.clone())))
}

fn mentions(
    db: &Connection,
    r: &Revision,
    people: &HashMap<i64, Person>,
) -> rusqlite::Result<String> {
    let mut q = db.prepare_cached(
        "SELECT range_start, range_length, recipient_id FROM mention WHERE message_id = ?",
    )?;
    let found = q
        .query_map([r.id], |m| {
            let name = people.get(&m.get(2)?).map(|p| p.name.clone());
            Ok((m.get(0)?, m.get(1)?, name.unwrap_or_default()))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(place_mentions(&r.body, found))
}

/// Counts for each emoji, in a fixed order so that the same reactions make the same record.
fn reactions(db: &Connection, id: i64) -> rusqlite::Result<Vec<Value>> {
    db.prepare_cached(
        "SELECT emoji, count(*) FROM reaction WHERE message_id = ? GROUP BY emoji
         ORDER BY min(author_id)",
    )?
    .query_map([id], |r| {
        Ok(json!({"emoji": r.get::<_, String>(0)?, "count": r.get::<_, i64>(1)?}))
    })?
    .collect()
}

/// What was attached, without the files. The table also holds the pictures of quotes and link
/// previews, which are not the message's own, and the rest of a long text.
fn attach(db: &Connection, r: &Revision, m: &mut Message) -> rusqlite::Result<()> {
    let previews: Vec<Value> = r
        .previews
        .as_deref()
        .and_then(|p| serde_json::from_str(p).ok())
        .unwrap_or_default();
    let mut q = db.prepare_cached(
        "SELECT _id, content_type, file_name, data_size, sticker_pack_id IS NOT NULL, sticker_emoji
         FROM attachment WHERE message_id = ? AND quote = 0 ORDER BY _id",
    )?;
    let mut rows = q.query(params![r.id])?;
    while let Some(a) = rows.next()? {
        let id: i64 = a.get(0)?;
        let kind: Option<String> = a.get(1)?;
        if a.get(4)? {
            m.text = a.get::<_, Option<String>>(5)?.unwrap_or_default();
            m.attachments = vec![json!({"type": "sticker"})];
        } else if kind.as_deref() == Some("text/x-signal-plain") {
            m.extra.insert(LONG_TEXT.into(), json!("true"));
        } else if !previews.iter().any(|p| p["attachmentId"]["rowId"] == id) {
            let (name, size) = (a.get::<_, Option<String>>(2)?, a.get::<_, Option<i64>>(3)?);
            m.attachments
                .push(json!({"type": kind, "name": name, "size": size}));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    pub(crate) const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    /// Received, sent, and a chat's notice of a changed profile.
    const IN: i64 = 0xA0_0014;
    const OUT: i64 = 0xA0_0017;
    const NOTICE: i64 = 7;

    /// The columns of Signal 8.38.5 that `read` uses, with its defaults. The owner is 1, Alice
    /// 2, Bob 3, a group 4 and Signal's announcements 5. Their threads are 2, 3, 4 and 5.
    pub(crate) fn database(path: &Path, rows: &str) {
        let db = Connection::open(path).unwrap();
        db.execute_batch(&PRAGMAS.replace("{key}", KEY)).unwrap();
        db.execute_batch(
            "CREATE TABLE recipient (_id INTEGER PRIMARY KEY, type INTEGER DEFAULT 0, e164 TEXT,
                 aci TEXT, pni TEXT, username TEXT, group_id TEXT,
                 nickname_given_name TEXT, nickname_family_name TEXT,
                 system_given_name TEXT, system_family_name TEXT,
                 profile_given_name TEXT, profile_family_name TEXT);
             CREATE TABLE groups (_id INTEGER PRIMARY KEY, recipient_id INTEGER, title TEXT);
             CREATE TABLE thread (_id INTEGER PRIMARY KEY, recipient_id INTEGER);
             CREATE TABLE message (_id INTEGER PRIMARY KEY, thread_id INTEGER,
                 from_recipient_id INTEGER, to_recipient_id INTEGER DEFAULT 1, type INTEGER,
                 date_sent INTEGER, date_received INTEGER DEFAULT 9000, body TEXT,
                 expires_in INTEGER DEFAULT 0, expire_started INTEGER DEFAULT 0,
                 view_once INTEGER DEFAULT 0, story_type INTEGER DEFAULT 0,
                 parent_story_id INTEGER DEFAULT 0, scheduled_date INTEGER DEFAULT -1,
                 original_message_id INTEGER, deleted_by INTEGER,
                 quote_id INTEGER, quote_author INTEGER, quote_missing INTEGER DEFAULT 0,
                 link_previews TEXT, shared_contacts TEXT);
             CREATE TABLE poll (_id INTEGER PRIMARY KEY, message_id INTEGER);
             CREATE TABLE mention (_id INTEGER PRIMARY KEY, message_id INTEGER,
                 recipient_id INTEGER, range_start INTEGER, range_length INTEGER);
             CREATE TABLE reaction (_id INTEGER PRIMARY KEY, message_id INTEGER,
                 author_id INTEGER, emoji TEXT);
             CREATE TABLE attachment (_id INTEGER PRIMARY KEY, message_id INTEGER,
                 content_type TEXT, file_name TEXT, data_size INTEGER, quote INTEGER DEFAULT 0,
                 sticker_pack_id TEXT, sticker_emoji TEXT);
             INSERT INTO recipient (_id, type, e164, aci, pni, group_id, nickname_given_name,
                 profile_given_name, profile_family_name) VALUES
                 (1, 0, '+15550000', 'owner', NULL, NULL, 'Me', 'Olive', 'Owner'),
                 (2, 0, '+15551111', 'alice', NULL, NULL, NULL, 'Alice', 'Smith'),
                 (3, 0, NULL, NULL, 'PNI:B0B', NULL, 'Bob', 'Robert', NULL),
                 (4, 3, NULL, NULL, NULL, '__signal_group__v2__!team', NULL, NULL, NULL),
                 (5, 0, NULL, NULL, NULL, NULL, NULL, 'Signal', NULL);
             INSERT INTO groups VALUES (1, 4, 'Team');
             INSERT INTO thread VALUES (2, 2), (3, 3), (4, 4), (5, 5);",
        )
        .unwrap();
        db.execute_batch(rows).unwrap();
    }

    struct Signal {
        dir: PathBuf,
        st: State,
    }
    impl Signal {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("signal-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let st = State::open(&dir.join("state.db")).unwrap();
            Signal { dir, st }
        }
        fn read(&self, rows: &str) -> Found {
            self.read_with(rows, false)
        }
        fn read_with(&self, rows: &str, keep: bool) -> Found {
            let path = self.dir.join("signal.db");
            let _ = std::fs::remove_file(&path);
            database(&path, rows);
            read(&path, KEY, &self.st, "me", 5000, 10_000, keep).unwrap()
        }
    }
    impl Drop for Signal {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Rows of (id, thread, from, type, sent, body).
    fn messages(rows: &[(i64, i64, i64, i64, i64, &str)]) -> String {
        rows.iter()
            .map(|(id, thread, from, kind, sent, body)| {
                format!(
                    "INSERT INTO message (_id, thread_id, from_recipient_id, type, date_sent, body)
                     VALUES ({id}, {thread}, {from}, {kind}, {sent}, '{body}');"
                )
            })
            .collect()
    }
    fn texts(found: &Found) -> Vec<&str> {
        found.messages.iter().map(|m| m.text.as_str()).collect()
    }

    #[test]
    fn a_message_names_its_chat_author_and_what_it_answers() {
        let rows = messages(&[
            (1, 2, 1, OUT, 6000, "hello"),
            (2, 2, 2, IN, 7000, "hi"),
            (3, 3, 3, IN, 7100, "from a number I do not know"),
            (4, 4, 2, IN, 7200, "to everyone"),
            (5, 4, 4, OUT, 7300, "old group message of mine"),
        ]) + "UPDATE message SET quote_id = 6000, quote_author = 1 WHERE _id = 2;
              UPDATE message SET quote_id = 6000, quote_author = 1, quote_missing = 1 WHERE _id = 3;";
        let signal = Signal::new("names");
        let found = signal.read(&rows);
        let of = |i: usize| -> BTreeMap<String, String> {
            found.messages[i].attributes().into_iter().collect()
        };
        assert_eq!(
            Value::from_iter(of(1)),
            json!({"chat.id": "alice", "chat.name": "Alice Smith", "message.id": "alice:7000",
                "message.reply_to": "self:6000", "author.id": "alice", "author.name": "Alice Smith",
                "message.version": "7000", "capture.source": "app-db"})
        );
        assert_eq!(of(0)["author.name"], "Olive Owner");
        assert_eq!(
            (of(2)["chat.id"].as_str(), of(2)["author.name"].as_str()),
            ("pni:b0b", "Bob")
        );
        assert!(!of(2).contains_key("message.reply_to"));
        assert_eq!(
            (of(3)["chat.name"].as_str(), of(3)["author.id"].as_str()),
            ("Team", "alice")
        );
        assert_eq!(
            (&of(4)["chat.id"], of(4)["author.id"].as_str()),
            (&of(3)["chat.id"], "self")
        );
    }

    #[test]
    fn only_messages_count_as_messages() {
        let rows = messages(&[
            (1, 2, 1, OUT, 6000, "kept"),
            (2, 2, 2, NOTICE, 6100, "profile"),
            (3, 4, 2, IN | 0x9_0000, 6200, "group update"),
            (4, 2, 2, IN | 0x200, 6300, "key change"),
            (5, 2, 1, OUT | 0xD_0000_0000, 6400, "pinned"),
            (6, 2, 1, OUT, 6500, "scheduled"),
            (7, 2, 2, IN, 6600, "story"),
            (8, 2, 2, IN, 6700, "answer to a story"),
            (9, 2, 2, IN, 6800, "poll"),
            (10, 2, 2, IN, 6900, "contact"),
            (11, 2, 2, IN, 7000, ""),
            (12, 5, 5, IN, 7100, "announcement"),
            (13, 2, 2, IN, 7200, "arrived before"),
            (14, 2, 2, IN, 7300, "private answer to a story"),
        ]) + "UPDATE message SET scheduled_date = 99999 WHERE _id = 6;
              UPDATE message SET story_type = 1 WHERE _id = 7;
              UPDATE message SET parent_story_id = 7 WHERE _id = 8;
              UPDATE message SET parent_story_id = -7 WHERE _id = 14;
              INSERT INTO poll VALUES (1, 9);
              UPDATE message SET shared_contacts = '[]' WHERE _id = 10;
              UPDATE message SET date_received = 4999 WHERE _id = 13;";
        assert_eq!(texts(&Signal::new("kinds").read(&rows)), ["kept"]);
    }

    #[test]
    fn revisions_belong_to_one_message() {
        let rows = messages(&[
            (1, 2, 2, IN, 6000, "first"),
            (2, 2, 2, IN, 7000, "second"),
            (3, 2, 2, IN, 8000, "third"),
        ]) + "UPDATE message SET original_message_id = 1 WHERE _id > 1;
              UPDATE message SET date_received = 1 WHERE _id < 3;";
        let signal = Signal::new("revisions");
        let found = signal.read(&rows);
        let seen: Vec<_> = found
            .messages
            .iter()
            .map(|m| {
                (
                    m.message_id.as_str(),
                    m.sent_ms,
                    m.version,
                    m.event.as_str(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("alice:6000", 6000, 6000, "message"),
                ("alice:6000", 6000, 7000, "edit"),
                ("alice:6000", 6000, 8000, "edit")
            ]
        );

        // Deleting it leaves one row, which has the last revision's time and no link.
        signal.st.mark_sent(&found.messages).unwrap();
        let deleted = messages(&[(3, 2, 2, IN, 8000, "")])
            + "UPDATE message SET deleted_by = 2, body = NULL;";
        let found = signal.read(&deleted);
        let m = &found.messages[0];
        assert_eq!(
            (m.message_id.as_str(), m.event.as_str()),
            ("alice:6000", "delete")
        );
        assert!(m.version > 8000);
        signal.st.mark_sent(&found.messages).unwrap();
        assert!(signal.read(&deleted).messages.is_empty());
    }

    #[test]
    fn a_deletion_is_newer_than_a_message_from_the_future() {
        let signal = Signal::new("future");
        let rows = messages(&[(1, 2, 2, IN, 90_000, "hi")]);
        signal.st.mark_sent(&signal.read(&rows).messages).unwrap();
        let found = signal.read(&(rows + "UPDATE message SET deleted_by = 2;"));
        assert_eq!(found.messages[0].event, "delete");
        assert_eq!(found.messages[0].version, 90_001);
    }

    #[test]
    fn an_edit_from_a_slow_clock_stays_the_edit() {
        let rows = messages(&[(1, 2, 2, IN, 6000, "old"), (2, 2, 2, IN, 5000, "new")])
            + "UPDATE message SET original_message_id = 1 WHERE _id = 2;";
        let found = Signal::new("slow-clock").read(&rows);
        assert_eq!(texts(&found), ["old", "new"]);
        assert!(found.messages.iter().all(|m| m.message_id == "alice:6000"));
        assert_eq!(found.messages[1].event, "edit");
    }

    #[test]
    fn one_restricted_revision_withholds_the_message() {
        for restriction in ["expires_in", "expire_started", "view_once"] {
            let rows = messages(&[
                (1, 2, 2, IN, 6000, "secret"),
                (2, 2, 2, IN, 7000, "secret too"),
                (3, 2, 2, IN, 7500, "open"),
            ]) + "UPDATE message SET original_message_id = 1 WHERE _id = 2;"
                + &format!("UPDATE message SET {restriction} = 1 WHERE _id = 1;");
            let found = Signal::new(restriction).read(&rows);
            assert_eq!(texts(&found), ["open"]);
            // Under each time, as an export can leave out the one with the timer.
            let ids = ["alice:6000", "alice:7000"].map(|id| ("alice".into(), id.into()));
            assert_eq!(found.withheld, ids);
        }
    }

    #[test]
    fn disappearing_messages_are_kept_on_request_but_never_view_once() {
        let rows = messages(&[
            (1, 2, 2, IN, 6000, "gone in a week"),
            (2, 2, 2, IN, 7000, "edited"),
            (3, 2, 2, IN, 7500, "a photo"),
            (4, 2, 2, IN, 7600, "a long one"),
        ]) + "UPDATE message SET original_message_id = 1 WHERE _id = 2;
              UPDATE message SET expires_in = 604800000, expire_started = 6500;
              UPDATE message SET view_once = 1 WHERE _id = 3;
              INSERT INTO attachment (message_id, content_type) VALUES (4, 'text/x-signal-plain');";
        let signal = Signal::new("keep");
        let found = signal.read_with(&rows, true);
        assert_eq!(texts(&found), ["gone in a week", "edited", "a long one"]);
        assert_eq!(found.withheld, [("alice".into(), "alice:7500".into())]);
        assert!(found.cut.is_empty(), "no export would have the rest");
    }

    #[test]
    fn text_and_files_are_the_messages_own() {
        let rows = messages(&[
            (1, 2, 2, IN, 6000, "\u{1F600} \u{FFFC} and \u{FFFC}"),
            (2, 2, 2, IN, 6100, "look"),
            (3, 2, 2, IN, 6200, ""),
            (4, 2, 2, IN, 6300, "the start of a long te"),
        ]) + r#"INSERT INTO mention VALUES (1, 1, 1, 3, 1), (2, 1, 3, 9, 1);
              UPDATE message SET link_previews = '[{"attachmentId": {"rowId": 12}}]' WHERE _id = 2;
              INSERT INTO attachment (_id, message_id, content_type, file_name, data_size, quote)
                  VALUES (10, 2, 'image/png', 'a.png', 5, 0), (11, 2, 'image/png', 'quoted', 5, 1),
                         (12, 2, 'image/png', 'preview', 5, 0),
                         (14, 4, 'text/x-signal-plain', NULL, 9000, 0);
              INSERT INTO attachment (_id, message_id, content_type, sticker_pack_id, sticker_emoji)
                  VALUES (13, 3, 'image/webp', 'pack', 'wave');"#;
        let signal = Signal::new("files");
        let found = signal.read(&rows);
        assert_eq!(
            texts(&found),
            [
                "\u{1F600} @Olive Owner and @Bob",
                "look",
                "wave",
                "the start of a long te"
            ]
        );
        assert_eq!(
            found.messages[1].attachments,
            [json!({"type": "image/png", "name": "a.png", "size": 5})]
        );
        assert_eq!(found.messages[2].attachments, [json!({"type": "sticker"})]);

        // Only an export has the whole text. This must not replace it.
        let long = &found.messages[3];
        assert!(long.attachments.is_empty() && long.extra[LONG_TEXT] == "true");
        let note = |found: &Found| {
            let tx = signal.st.signal_transaction().unwrap();
            signal.st.note_cut(&tx, &found.cut, 10).unwrap();
            tx.commit().unwrap();
            found.cut.len()
        };
        assert_eq!(note(&found), 1);
        signal.st.mark_sent(std::slice::from_ref(long)).unwrap();
        let again = signal.read(&rows);
        assert!(again.messages.len() == 3 && again.cut.is_empty());

        // A reaction to it is only in the next export.
        let rows = rows + "INSERT INTO reaction (message_id, author_id, emoji) VALUES (4, 1, 'a');";
        let liked = signal.read(&rows);
        assert_eq!((liked.messages.len(), note(&liked)), (3, 1));
        assert!(signal.read(&rows).cut.is_empty());
    }

    #[test]
    fn an_export_adds_only_what_the_database_could_not_give() {
        let signal = Signal::new("both");
        let message = |sent: i64, text: &str| {
            let id = format!("alice:{sent}");
            let mut m = Message::new("signal", "alice".into(), id, sent, sent, "export");
            m.text = text.into();
            m
        };
        let mut again_cut = message(6200, "the start");
        again_cut.extra.insert(LONG_TEXT.into(), json!("true"));
        let known = [
            message(6000, "a"),
            message(6100, "the start"),
            message(6200, "whole"),
        ];
        signal.st.mark_sent(&known).unwrap();
        let tx = signal.st.signal_transaction().unwrap();
        let cut = [(known[1].key(), "hash".into())];
        signal.st.note_cut(&tx, &cut, 1).unwrap();
        tx.commit().unwrap();
        let export = || {
            let (old, new) = (message(4000, "old"), message(6300, "missed"));
            let known = [message(6000, "a, told differently"), message(6100, "whole")];
            [vec![old, new, again_cut.clone()], known.to_vec()].concat()
        };
        let kept = |since| -> Vec<String> {
            let kept = signal.st.missing_from(export(), since).unwrap();
            kept.into_iter().map(|m| m.text).collect()
        };
        assert_eq!(kept(Some(5000)), ["missed", "whole"]);
        assert_eq!(
            kept(None),
            ["old", "missed", "a, told differently", "whole"]
        );
    }

    #[test]
    fn a_long_text_without_a_start_still_asks_for_an_export() {
        let rows = messages(&[(1, 2, 2, IN, 6000, "")])
            + "INSERT INTO attachment (message_id, content_type) VALUES (1, 'text/x-signal-plain');";
        let found = Signal::new("long").read(&rows);
        assert_eq!((found.messages.len(), found.cut.len()), (1, 1));
    }

    #[test]
    fn reactions_are_counted_in_a_fixed_order() {
        let react = |order: [i64; 4]| {
            let all = [(1, "a"), (2, "b"), (3, "a"), (4, "c")];
            let rows = order.map(|i| {
                let (by, emoji) = all[i as usize];
                format!("INSERT INTO reaction (message_id, author_id, emoji) VALUES (1, {by}, '{emoji}');")
            });
            let rows = messages(&[(1, 2, 2, IN, 6000, "hi")]) + &rows.concat();
            Signal::new("reactions").read(&rows).messages[0]
                .reactions
                .clone()
        };
        let expected = [("a", 2), ("b", 1), ("c", 1)].map(|(e, n)| json!({"emoji": e, "count": n}));
        assert_eq!(react([0, 1, 2, 3]), expected);
        assert_eq!(react([3, 2, 1, 0]), expected);
    }

    #[test]
    fn a_group_keeps_the_id_it_was_first_sent_under() {
        let first = messages(&[(1, 4, 2, IN, 6000, "one")]);
        let signal = Signal::new("group");
        let exported = ("group:from-an-export", "alice:6000");
        let sent = Message::new(
            "signal",
            exported.0.into(),
            exported.1.into(),
            1,
            1,
            "export",
        );
        signal.st.mark_sent(&[sent]).unwrap();
        let found = signal.read(&first);
        assert_eq!(found.messages[0].chat_id, exported.0);
        for (name, value) in &found.marks {
            signal.st.set_mark(name, value).unwrap();
        }
        // The chat was cleared since, and no message in it is known.
        let later = signal.read(&messages(&[(9, 4, 2, IN, 8000, "two")]));
        assert_eq!(later.messages[0].chat_id, exported.0);
        assert!(later.marks.is_empty());

        // Someone can send the same message to two groups at once.
        let shared = messages(&[(1, 4, 2, IN, 6000, "x"), (2, 6, 2, IN, 6000, "x")])
            + "INSERT INTO recipient (_id, type, group_id) VALUES (6, 3, 'other');
               INSERT INTO groups VALUES (2, 6, 'Other');
               INSERT INTO thread VALUES (6, 6);";
        let both = signal.read(&shared);
        assert_eq!(both.messages[0].chat_id, exported.0);
        assert_ne!(both.messages[1].chat_id, exported.0);

        // Nothing known: any first message gives the same ID.
        let new = |sent| {
            let found = Signal::new("new-group").read(&messages(&[(1, 4, 2, IN, sent, "x")]));
            found.messages[0].chat_id.clone()
        };
        assert!(new(6000).starts_with("group:") && new(6000) == new(7000));
    }

    #[test]
    fn a_wrong_key_is_an_error() {
        let signal = Signal::new("key");
        let path = signal.dir.join("signal.db");
        database(&path, "");
        let read =
            |key: &str| read(&path, key, &signal.st, "", 0, 1, false).map(|f| f.messages.len());
        assert_eq!(read(KEY), Ok(0));
        assert!(read(&KEY.replace('0', "1")).is_err());
        assert!(read("';").is_err_and(|e| e == "database key is not hex"));
    }
}

//! Reads Telegram messages from a copy of Telegram for Android's cache4.db.
//!
//! Tables and columns follow MessagesStorage.java: messages_v2 and messages_topics hold one
//! TL-serialized Message per row in `data`; users, chats and enc_chats hold the names.
//! Chat IDs use Telethon's marked form (users positive, basic groups -id, channels and
//! supergroups -100<id>) so rows match a Telethon backfill of the same chats. Secret chats,
//! which exist only on devices, get `secret:<encrypted chat id>`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use crate::Stats;
use crate::json::{as_int, get, text, truthy};
use crate::memory::Digest;
use crate::record::Message;
use crate::tl::{Schema, decode};

const ENCRYPTED_BIT: i64 = 0x4000000000000000;
const CHANNEL_BASE: i64 = 1_000_000_000_000;
/// The timer of media that can be seen once.
const VIEW_ONCE: i64 = i32::MAX as i64;

pub fn marked(peer: &Value) -> String {
    let Some(p) = peer.as_object() else {
        return String::new();
    };
    if p.is_empty() {
        return String::new();
    }
    if let Some(v) = p.get("user_id") {
        return text(v);
    }
    if let Some(v) = p.get("chat_id") {
        return as_int(v).map(|n| (-n).to_string()).unwrap_or_default();
    }
    if let Some(v) = p.get("channel_id") {
        return as_int(v)
            .map(|n| (-(CHANNEL_BASE + n)).to_string())
            .unwrap_or_default();
    }
    String::new()
}

fn name(user: Option<&Map<String, Value>>) -> String {
    let Some(u) = user else { return String::new() };
    [u.get("first_name"), u.get("last_name")]
        .into_iter()
        .flatten()
        .filter(|v| truthy(v))
        .map(text)
        .collect::<Vec<_>>()
        .join(" ")
}

fn attachments(media: &Value) -> Vec<Value> {
    let kind_name = get(media, "_");
    if !truthy(media) || kind_name.is_null() || kind_name == "messageMediaEmpty" {
        return vec![];
    }
    let n = text(kind_name);
    let kind = n.strip_prefix("messageMedia").unwrap_or(&n).to_lowercase();
    let kind = if kind.is_empty() {
        "media".to_string()
    } else {
        kind
    };
    let doc = get(media, "document");
    if truthy(doc) && get(doc, "_").as_str().unwrap_or("").starts_with("document") {
        let t = if truthy(get(media, "voice")) {
            "voice"
        } else if truthy(get(media, "video")) {
            "video"
        } else {
            "document"
        };
        let mut a = Map::new();
        a.insert("type".into(), json!(t));
        a.insert("mime".into(), get(doc, "mime_type").clone());
        a.insert("size".into(), get(doc, "size").clone());
        if let Some(attrs) = get(doc, "attributes").as_array() {
            for attr in attrs {
                if truthy(attr) && truthy(get(attr, "file_name")) {
                    a.insert("name".into(), get(attr, "file_name").clone());
                }
            }
        }
        return vec![Value::Object(a)];
    }
    if kind == "webpage" {
        return vec![json!({"type": "webpage", "url": get(get(media, "webpage"), "url")})];
    }
    vec![json!({"type": kind})]
}

fn reactions(r: &Value) -> Vec<Value> {
    let mut out = vec![];
    if let Some(results) = get(r, "results").as_array() {
        for x in results {
            let react = get(x, "reaction");
            let emoji = if truthy(get(react, "emoticon")) {
                get(react, "emoticon").clone()
            } else if let Some(d) = react.get("document_id") {
                Value::String(text(d))
            } else {
                get(react, "_").clone()
            };
            out.push(json!({"emoji": emoji, "count": get(x, "count")}));
        }
    }
    out
}

/// Chat metadata can be absent before the first visit. Use the same evidence in
/// the planner and reader and never turn an unknown or conflicting peer into a group.
#[derive(Clone, Copy, Default)]
pub(crate) struct Peer {
    group: bool,
    channel: bool,
}
impl Peer {
    fn observe(&mut self, channel: bool) {
        self.channel |= channel;
        self.group |= !channel;
    }
    fn message(&mut self, uid: i64, peer: &Value) {
        if let Some(id) = peer.get("channel_id").or_else(|| peer.get("chat_id")) {
            if as_int(id) != uid.checked_neg() {
                self.group = true;
                self.channel = true;
            } else {
                self.observe(peer.get("channel_id").is_some());
            }
        }
    }
    pub(crate) fn channel(self) -> Option<bool> {
        (self.channel != self.group).then_some(self.channel)
    }
}

pub(crate) fn peers(db: &Connection, schema: &Schema) -> rusqlite::Result<HashMap<i64, Peer>> {
    let mut out = HashMap::<i64, Peer>::new();
    if db.table_exists(None, "chats")? {
        let mut q = db.prepare("SELECT uid,data FROM chats WHERE uid>0")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let (obj, _) = decode(schema, &r.get::<_, Option<Vec<u8>>>(1)?.unwrap_or_default());
            if let Some(kind) = obj.get("_").and_then(Value::as_str)
                && (kind.starts_with("channel") || kind.starts_with("chat"))
            {
                out.entry(-id)
                    .or_default()
                    .observe(kind.starts_with("channel"));
            }
        }
    }
    for table in ["messages_v2", "messages_topics"] {
        if !db.table_exists(None, table)? {
            continue;
        }
        let has = |col: &str| {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?) WHERE name=?)",
                [table, col],
                |r| r.get::<_, bool>(0),
            )
        };
        if has("is_channel")? {
            let mut q = db.prepare(&format!(
                "SELECT DISTINCT uid,is_channel FROM {table} WHERE uid<0 AND is_channel IS NOT NULL"
            ))?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let uid: i64 = r.get(0)?;
                let id: i64 = r.get(1)?;
                if id == 0 || Some(id) == uid.checked_neg() {
                    out.entry(uid).or_default().observe(id != 0);
                }
            }
        }
        if has("data")? {
            let mut q = db.prepare(&format!(
                "SELECT uid,data FROM {table} WHERE rowid IN (SELECT max(rowid) FROM {table} WHERE uid<0 AND data IS NOT NULL GROUP BY uid)"
            ))?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let uid: i64 = r.get(0)?;
                let (msg, _) = decode(schema, &r.get::<_, Vec<u8>>(1)?);
                if let Some(peer) = msg.get("peer_id") {
                    out.entry(uid).or_default().message(uid, peer);
                }
            }
        }
    }
    Ok(out)
}

struct Row {
    uid: i64,
    mid: i64,
    data: Vec<u8>,
    ttl: i64,
    topic: rusqlite::Result<Option<i64>>,
    digest: u64,
}

/// Changes with any name a message is filed under.
fn names_digest(
    self_id: &str,
    users: &HashMap<i64, Map<String, Value>>,
    chats: &HashMap<i64, Map<String, Value>>,
    secret: &HashMap<i64, Option<i64>>,
    topics: &HashMap<(i64, i64), String>,
    peers: &HashMap<i64, Peer>,
) -> u64 {
    let users: BTreeMap<_, _> = users.iter().map(|(id, u)| (id, name(Some(u)))).collect();
    let chats: BTreeMap<_, _> = chats.iter().map(|(id, c)| (id, c.get("title"))).collect();
    let secret: BTreeMap<_, _> = secret.iter().collect();
    let topics: BTreeMap<_, _> = topics.iter().collect();
    let peers: BTreeMap<_, _> = peers.iter().map(|(id, p)| (id, p.channel())).collect();
    let mut digest = Digest::new();
    let all = format!("{self_id}{users:?}{chats:?}{secret:?}{topics:?}{peers:?}");
    digest.add(rusqlite::types::ValueRef::Text(all.as_bytes()));
    digest.finish()
}

struct Cached {
    uid: i64,
    mid: i64,
    topic: Option<i64>,
    invalid_topic: bool,
    msg: Value,
    err: Option<String>,
    expiring: bool,
    uncertain: bool,
    peer: Peer,
}
impl Cached {
    fn version(&self) -> (i64, bool) {
        (
            as_int(get(&self.msg, "edit_date")).unwrap_or_default(),
            self.err.is_none(),
        )
    }

    fn merge(&mut self, mut other: Self) {
        // Expiry is a property of the message, even if the other copy lost it.
        self.expiring |= other.expiring;
        self.uncertain |= other.uncertain;
        self.topic = self.topic.or(other.topic);
        self.invalid_topic |= other.invalid_topic;
        self.peer.channel |= other.peer.channel;
        self.peer.group |= other.peer.group;
        if other.version() > self.version() {
            std::mem::swap(&mut self.msg, &mut other.msg);
            self.err = other.err;
        }
    }
}

/// Returns (messages, own user id, stats).
pub fn read(
    db_path: &Path,
    schema: &Schema,
    keep_self_destructing: bool,
) -> Result<(Vec<Message>, String, Stats), String> {
    let mut messages = Vec::new();
    let (own, stats) = scan(db_path, schema, keep_self_destructing, |m| {
        messages.push(m);
        Ok(())
    })?;
    Ok((messages, own, stats))
}

/// Stream through the snapshot. Historical backfills can leave many pages
/// in the cache, so the collector stages them in bounded batches.
pub fn scan(
    db_path: &Path,
    schema: &Schema,
    keep_self_destructing: bool,
    mut accept: impl FnMut(Message) -> Result<(), String>,
) -> Result<(String, Stats), String> {
    scan_tracking(
        db_path,
        schema,
        keep_self_destructing,
        &mut Known::default(),
        None,
        &mut accept,
        |_, _, _| {},
        |_, _, _| Ok(()),
    )
}

/// Messages whose outcome stays the same until their rows, or the names around them, change.
#[derive(Default)]
pub(crate) struct Known {
    names: u64,
    messages: HashSet<u64>,
}

/// Skips `known` messages except `head`, and replaces them with the ones seen now.
#[allow(clippy::too_many_arguments)]
pub(crate) fn scan_tracking(
    db_path: &Path,
    schema: &Schema,
    keep_self_destructing: bool,
    known: &mut Known,
    head: Option<(i64, i64)>,
    mut accept: impl FnMut(Message) -> Result<(), String>,
    mut settled: impl FnMut(i64, i64, &str),
    mut restrict: impl FnMut(&str, i64, bool) -> Result<(), String>,
) -> Result<(String, Stats), String> {
    let mut stats = Stats::new();
    let db = crate::open_copy(db_path).map_err(|e| e.to_string())?;
    let q = |e: rusqlite::Error| e.to_string();
    let check: String = db
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(q)?;
    if check != "ok" {
        return Err("cache4.db copy is inconsistent; the next pull should fix it".into());
    }
    let tables: HashSet<String> = db
        .prepare("SELECT name FROM sqlite_master WHERE type='table'")
        .and_then(|mut s| s.query_map([], |r| r.get(0))?.collect())
        .map_err(q)?;

    let blob_rows = |sql: &str| -> Result<Vec<(i64, Vec<u8>)>, String> {
        let mut s = db.prepare(sql).map_err(q)?;
        let rows = s
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<Vec<u8>>>(1)?.unwrap_or_default(),
                ))
            })
            .map_err(q)?;
        rows.collect::<Result<_, _>>().map_err(q)
    };

    let mut users: HashMap<i64, Map<String, Value>> = HashMap::new();
    let mut self_id = String::new();
    for (uid, data) in blob_rows("SELECT uid, data FROM users")? {
        let (u, _) = decode(schema, &data);
        if u.get("self").is_some_and(truthy) {
            self_id = uid.to_string();
        }
        users.insert(uid, u);
    }
    let mut chats: HashMap<i64, Map<String, Value>> = HashMap::new();
    if tables.contains("chats") {
        for (uid, data) in blob_rows("SELECT uid, data FROM chats")? {
            chats.insert(uid, decode(schema, &data).0);
        }
    }
    let mut enc_users: HashMap<i64, Option<i64>> = HashMap::new();
    if tables.contains("enc_chats") {
        let mut s = db.prepare("SELECT uid, user FROM enc_chats").map_err(q)?;
        let rows = s
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
            })
            .map_err(q)?;
        for r in rows {
            let (k, v) = r.map_err(q)?;
            enc_users.insert(k, v);
        }
    }
    let mut topics: HashMap<(i64, i64), String> = HashMap::new();
    if tables.contains("topics") {
        let mut s = db
            .prepare("SELECT did, topic_id, data FROM topics")
            .map_err(q)?;
        let rows = s
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<Vec<u8>>>(2)?.unwrap_or_default(),
                ))
            })
            .map_err(q)?;
        for r in rows {
            let (did, tid, data) = r.map_err(q)?;
            topics.insert(
                (did, tid),
                text(decode(schema, &data).0.get("title").unwrap_or(&Value::Null)),
            );
        }
    }

    let mut sql = String::from("SELECT mid, uid, data, ttl, NULL FROM messages_v2");
    if tables.contains("messages_topics") {
        sql.push_str(" UNION ALL SELECT mid, uid, data, ttl, topic_id FROM messages_topics");
    }
    // Index order keeps duplicates together without retaining historical bodies.
    sql.push_str(" ORDER BY mid, uid");
    let peers = peers(&db, schema).map_err(q)?;
    let mut stmt = db.prepare(&sql).map_err(q)?;
    let mut rows = stmt
        .query_map([], |r| {
            let mut digest = Digest::new();
            for i in 0..5 {
                digest.add(r.get_ref(i)?);
            }
            Ok(Row {
                mid: r.get(0)?,
                uid: r.get(1)?,
                data: r.get::<_, Option<Vec<u8>>>(2)?.unwrap_or_default(),
                ttl: r.get::<_, Option<i64>>(3)?.unwrap_or_default(),
                // Keep positive expiry evidence even when optional topic
                // metadata prevents staging the message itself.
                topic: r.get(4),
                digest: digest.finish(),
            })
        })
        .map_err(q)?
        .peekable();
    let cached = |row: Row| {
        let (msg, err) = decode(schema, &row.data);
        let msg = Value::Object(msg);
        let mut peer = peers.get(&row.uid).copied().unwrap_or_default();
        if row.uid < 0 {
            peer.message(row.uid, get(&msg, "peer_id"));
        }
        let expiring = row.ttl != 0
            || truthy(get(&msg, "ttl"))
            || truthy(get(&msg, "ttl_period"))
            || truthy(get(get(&msg, "media"), "ttl_seconds"));
        Cached {
            uid: row.uid,
            mid: row.mid,
            invalid_topic: row.topic.is_err(),
            topic: row.topic.unwrap_or_default().filter(|t| *t > 0),
            uncertain: err.is_some(),
            msg,
            err,
            expiring,
            peer,
        }
    };

    let user_name = |uid: i64| name(users.get(&uid));
    let title = |c: Option<&Map<String, Value>>| {
        c.and_then(|c| c.get("title")).map(text).unwrap_or_default()
    };
    // (chat.id, chat.name, is secret) for a dialog id.
    let chat_ref = |uid: i64, is_channel: bool| -> (String, String, bool) {
        if uid >= 0 && uid & ENCRYPTED_BIT != 0 {
            let enc = uid & 0xFFFFFFFF;
            let user = enc_users.get(&enc).copied().flatten();
            return (
                format!("secret:{enc}"),
                user.map(user_name).unwrap_or_default(),
                true,
            );
        }
        if uid > 0 {
            return (uid.to_string(), user_name(uid), false);
        }
        let c = chats.get(&-uid);
        if is_channel {
            return ((uid - CHANNEL_BASE).to_string(), title(c), false);
        }
        (uid.to_string(), title(c), false)
    };
    let author = |peer_id: &str| -> String {
        let Ok(n) = peer_id.parse::<i64>() else {
            return String::new();
        };
        if n > 0 {
            return user_name(n);
        }
        let cid = if n < -CHANNEL_BASE {
            -n - CHANNEL_BASE
        } else {
            -n
        };
        title(chats.get(&cid))
    };

    let names = names_digest(&self_id, &users, &chats, &enc_users, &topics, &peers);
    let before = match std::mem::take(known) {
        k if k.names == names => k.messages,
        _ => HashSet::new(),
    };
    known.names = names;
    while let Some(row) = rows.next() {
        let row = row.map_err(q)?;
        let mut digest = row.digest;
        let mut copies = Vec::new();
        while matches!(rows.peek(),Some(Ok(n)) if (n.uid,n.mid)==(row.uid,row.mid)) {
            if let Some(other) = rows.next() {
                let other = other.map_err(q)?;
                digest = digest.rotate_left(1) ^ other.digest;
                copies.push(other);
            }
        }
        if before.contains(&digest) && head != Some((row.uid, row.mid)) {
            known.messages.insert(digest);
            stats.add("unchanged", 1);
            continue;
        }
        let mut row = cached(row);
        for other in copies {
            row.merge(cached(other));
        }
        let Cached {
            uid,
            mid,
            msg: msgv,
            err,
            topic: topic_col,
            invalid_topic,
            expiring,
            uncertain,
            peer,
        } = row;
        if uid < 0 && (uid <= -CHANNEL_BASE || peer.channel().is_none()) {
            // A later cache copy can lose the group/channel discriminator.
            // Neither possible identity may release a previously queued copy.
            if uid > -CHANNEL_BASE && (expiring || uncertain) {
                restrict(&uid.to_string(), mid, expiring)?;
                restrict(&(uid - CHANNEL_BASE).to_string(), mid, expiring)?;
            }
            if invalid_topic {
                return Err("invalid Telegram topic id".into());
            }
            stats.add("unresolved peers", 1);
            continue;
        }
        let (chat_id, chat_name, secret) = chat_ref(uid, peer.channel() == Some(true));
        let mut settled = |uid, mid, chat: &str| {
            settled(uid, mid, chat);
            // Evidence of a timer, or a part that could not be read, is looked at every time.
            if !expiring && !uncertain {
                known.messages.insert(digest);
            }
        };
        // Earlier versions may already be waiting for delivery. Tell the
        // outbox even when this copy is too incomplete to emit a Message.
        if expiring || uncertain {
            restrict(&chat_id, mid, expiring)?;
        }
        if invalid_topic {
            return Err("invalid Telegram topic id".into());
        }
        let kind = get(&msgv, "_").as_str().unwrap_or("").to_string();
        if let Some(e) = &err {
            let head = e.split(" at ").next().unwrap_or("");
            stats.add(&format!("partly decoded ({head})"), 1);
        }
        if kind == "messageService" || kind == "messageEmpty" {
            settled(uid, mid, &chat_id);
            stats.add(&format!("skipped {kind}"), 1);
            continue;
        }
        if msgv.get("message").is_none() || msgv.get("date").is_none() {
            stats.add("undecodable rows", 1);
            continue;
        }
        if mid < 0 && !secret {
            stats.add("skipped unsent", 1);
            continue;
        }
        let media = get(&msgv, "media");
        if as_int(get(media, "ttl_seconds")) == Some(VIEW_ONCE) {
            settled(uid, mid, &chat_id);
            stats.add("skipped view-once", 1);
            continue;
        }
        if !keep_self_destructing {
            if expiring {
                settled(uid, mid, &chat_id);
                stats.add("skipped self-destructing", 1);
                continue;
            }
            // Unknown constructors can hide media.ttl_seconds or a later ttl_period.
            if uncertain {
                stats.add("expiry unknown, retry after decode", 1);
                continue;
            }
        }

        let out_flag = truthy(get(&msgv, "out"));
        let from_id = if secret && !out_flag {
            // message_secret keeps only the low 32 bits of the sender; enc_chats has the full id.
            match enc_users
                .get(&(uid & 0xFFFFFFFF))
                .copied()
                .flatten()
                .filter(|v| *v != 0)
            {
                Some(u) => u.to_string(),
                None => {
                    let f = get(&msgv, "from_user_id");
                    if truthy(f) { text(f) } else { String::new() }
                }
            }
        } else if out_flag {
            self_id.clone()
        } else {
            let m = marked(get(&msgv, "from_id"));
            if !m.is_empty() {
                m
            } else if uid > 0 {
                uid.to_string()
            } else {
                chat_id.clone()
            }
        };

        let reply = get(&msgv, "reply_to");
        // General has no topic in ordinary messages. Keep that key stable on eviction.
        let mut topic = topic_col;
        let mut reply_to = get(reply, "reply_to_msg_id").clone();
        if truthy(get(reply, "forum_topic")) {
            if !topic.is_some_and(|t| t != 0) {
                let top = get(reply, "reply_to_top_id");
                topic = as_int(if truthy(top) {
                    top
                } else {
                    get(reply, "reply_to_msg_id")
                });
            }
            if !truthy(get(reply, "reply_to_top_id")) {
                reply_to = Value::Null; // replying to the topic itself, not to a message
            }
        }
        let date_ms = as_int(get(&msgv, "date")).unwrap_or(0) * 1000;
        let edit_ms = as_int(get(&msgv, "edit_date")).unwrap_or(0) * 1000;
        let mut extra = Map::new();
        if secret {
            extra.insert("telegram.secret_chat".into(), json!("true"));
            let r = get(&msgv, "reply_to_random_id");
            if truthy(r) {
                extra.insert("telegram.reply_to_random_id".into(), json!(text(r)));
            }
        }
        let f = get(&msgv, "fwd_from");
        if truthy(f) {
            extra.insert(
                "message.forwarded_from".into(),
                json!({"from_id": marked(get(f, "from_id")), "from_name": get(f, "from_name"), "date": get(f, "date")}),
            );
        }
        let g = get(&msgv, "grouped_id");
        if truthy(g) {
            extra.insert("telegram.grouped_id".into(), json!(text(g)));
        }
        let pa = get(&msgv, "post_author");
        if truthy(pa) {
            extra.insert("telegram.post_author".into(), pa.clone());
        }
        if let Some(e) = &err {
            extra.insert("telegram.decode_error".into(), json!(e));
        }
        let topic = topic.filter(|t| *t > 1);
        let mut m = Message::new(
            "telegram",
            chat_id,
            mid.to_string(),
            date_ms,
            if edit_ms != 0 { edit_ms } else { date_ms },
            "app-db",
        );
        m.expiring = expiring || uncertain;
        m.chat_name = chat_name;
        m.channel_id = topic.map(|t| t.to_string()).unwrap_or_default();
        m.channel_name = topic
            .and_then(|t| topics.get(&(uid, t)).cloned())
            .unwrap_or_default();
        m.event = if edit_ms != 0 { "edit" } else { "message" }.into();
        m.text = text(get(&msgv, "message"));
        // Long formatted posts carry their text in page blocks instead.
        let mut rich = String::new();
        plain_text(get(&msgv, "rich_message"), &mut rich);
        if !rich.trim().is_empty() {
            if !m.text.is_empty() {
                m.text.push('\n');
            }
            m.text.push_str(rich.trim());
        }
        m.author_name = author(&from_id);
        m.author_id = from_id;
        m.reply_to = if truthy(&reply_to) {
            text(&reply_to)
        } else {
            String::new()
        };
        m.attachments = attachments(media);
        m.reactions = reactions(get(&msgv, "reactions"));
        m.extra = extra;
        m.account = self_id.clone();
        let id = m.chat_id.clone();
        accept(m)?;
        settled(uid, mid, &id);
        stats.add("messages", 1);
    }
    Ok((self_id, stats))
}

/// The readable text of page blocks: a line per block, list item or cell.
fn plain_text(v: &Value, out: &mut String) {
    match v {
        Value::Array(items) => items.iter().for_each(|v| plain_text(v, out)),
        Value::Object(o) => {
            let kind = o.get("_").and_then(Value::as_str).unwrap_or("");
            for (name, field) in [
                ("textPlain", "text"),
                ("textCustomEmoji", "alt"),
                ("textMath", "source"),
                ("pageBlockMath", "source"),
            ] {
                if kind == name {
                    out.push_str(o.get(field).and_then(Value::as_str).unwrap_or(""));
                }
            }
            o.values().for_each(|v| plain_text(v, out));
            if kind.starts_with("page") && !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
        }
        _ => {}
    }
}

//! Builds a directory laid out like the phone's root, with realistic app data.
//!
//! Telegram: cache4.db with the exact CREATE TABLE statements of Telegram for Android
//! (MessagesStorage.java, DB version 186), rows serialized the way TLRPC.java writes them,
//! left in WAL mode with an unflushed -wal file like a running app leaves it.
//! Discord: an OkHttp disk cache (journal, <key>.0 metadata, gzip <key>.1 bodies).
//! Signal: a signal-export-* folder in shared storage, frames in libsignal's protobuf JSON.
#![allow(dead_code)]

use std::fs;
use std::io::Write;
use std::path::Path;

use android_collector::tl::Schema;
use android_collector::tl::write::{Writer, string as tl_string};
use base64::Engine;
use rusqlite::Connection;
use serde_json::{Value, json};

pub const TG: &str = "data/data/org.telegram.messenger/files";
pub const DISCORD: &str = "data/data/com.discord/cache/http-cache";
pub const SIGNAL: &str = "data/media/0/Download/signal-export-2026-12-12-10-00-00";

pub const SELF: i64 = 5012345678;
pub const ALICE: i64 = 6123456789;
pub const BOB: i64 = 410000111;
pub const SUPERGROUP: i64 = 1987654321;
pub const BASIC: i64 = 4012345;
pub const FORUM: i64 = 2100000001;
pub const ENC: i64 = 123456789;
pub const ENC_DIALOG: i64 = 0x4000000000000000 | ENC;
pub const T0: i64 = 1765500000; // 2025-12-12

const TG_TABLES: &[&str] = &[
    "CREATE TABLE messages_v2(mid INTEGER, uid INTEGER, read_state INTEGER, send_state INTEGER, date INTEGER, data BLOB, out INTEGER, ttl INTEGER, media INTEGER, replydata BLOB, imp INTEGER, mention INTEGER, forwards INTEGER, replies_data BLOB, thread_reply_id INTEGER, is_channel INTEGER, reply_to_message_id INTEGER, custom_params BLOB, group_id INTEGER, reply_to_story_id INTEGER, PRIMARY KEY(mid, uid))",
    "CREATE TABLE dialogs(did INTEGER PRIMARY KEY, date INTEGER, unread_count INTEGER, last_mid INTEGER, inbox_max INTEGER, outbox_max INTEGER, last_mid_i INTEGER, unread_count_i INTEGER, pts INTEGER, date_i INTEGER, pinned INTEGER, flags INTEGER, folder_id INTEGER, data BLOB, unread_reactions INTEGER, last_mid_group INTEGER, ttl_period INTEGER, unread_poll_votes INTEGER)",
    "CREATE TABLE users(uid INTEGER PRIMARY KEY, name TEXT, status INTEGER, data BLOB)",
    "CREATE TABLE chats(uid INTEGER PRIMARY KEY, name TEXT, data BLOB)",
    "CREATE TABLE enc_chats(uid INTEGER PRIMARY KEY, user INTEGER, name TEXT, data BLOB, g BLOB, authkey BLOB, ttl INTEGER, layer INTEGER, seq_in INTEGER, seq_out INTEGER, use_count INTEGER, exchange_id INTEGER, key_date INTEGER, fprint INTEGER, fauthkey BLOB, khash BLOB, in_seq_no INTEGER, admin_id INTEGER, mtproto_seq INTEGER)",
    "CREATE TABLE messages_topics(mid INTEGER, uid INTEGER, topic_id INTEGER, read_state INTEGER, send_state INTEGER, date INTEGER, data BLOB, out INTEGER, ttl INTEGER, media INTEGER, replydata BLOB, imp INTEGER, mention INTEGER, forwards INTEGER, replies_data BLOB, thread_reply_id INTEGER, is_channel INTEGER, reply_to_message_id INTEGER, custom_params BLOB, reply_to_story_id INTEGER, PRIMARY KEY(mid, topic_id, uid))",
    "CREATE TABLE topics(did INTEGER, topic_id INTEGER, data BLOB, top_message INTEGER, topic_message BLOB, unread_count INTEGER, max_read_id INTEGER, unread_mentions INTEGER, unread_reactions INTEGER, read_outbox INTEGER, pinned INTEGER, total_messages_count INTEGER, hidden INTEGER, edit_date INTEGER, nopaid_messages_exception INTEGER, unread_poll_votes INTEGER, PRIMARY KEY(did, topic_id));",
];

pub fn writer() -> Writer<'static> {
    Writer {
        s: Schema::default_schema(),
    }
}

pub fn peer_user(i: i64) -> Value {
    json!({"_": "peerUser", "user_id": i})
}

fn le32(x: u32) -> [u8; 4] {
    x.to_le_bytes()
}

/// Incoming private message serialized byte by byte as TL_message.serializeToStream does.
pub fn hand_written_pm() -> Vec<u8> {
    let mut b = Vec::new();
    b.extend(le32(0x7600B9D3)); // constructor
    b.extend(le32(0)); // flags
    b.extend(le32(0)); // flags2
    b.extend(1001i32.to_le_bytes()); // id
    b.extend(le32(0x59511722)); // peer_id: peerUser
    b.extend(ALICE.to_le_bytes());
    b.extend((T0 as i32).to_le_bytes()); // date
    b.extend(tl_string("hey, are you around?"));
    b.extend(tl_string(" ")); // writeAttachPath
    b
}

/// A message row: (mid, uid, data, out, ttl, send_state).
pub type Row = (i64, i64, Vec<u8>, i64, i64, i64);

pub fn telegram(root: &Path, extra_rows: Vec<Row>) {
    let w = writer();
    let dir = root.join(TG);
    fs::create_dir_all(&dir).unwrap();
    let work = root.join("tg-work");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).unwrap();
    let db = Connection::open(work.join("cache4.db")).unwrap();
    db.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
        .unwrap();
    db.execute_batch("PRAGMA wal_autocheckpoint=0").unwrap();
    for sql in TG_TABLES {
        db.execute_batch(sql).unwrap();
    }
    db.execute_batch("PRAGMA user_version=186").unwrap();

    let user = |i: i64, first: &str, last: Value, username: Value, me: bool| {
        w.obj(&json!({"_": "user", "id": i, "access_hash": 1, "first_name": first, "last_name": last, "username": username, "self": me}))
    };
    for (uid, data) in [
        (SELF, user(SELF, "Example", Value::Null, Value::Null, true)),
        (
            ALICE,
            user(ALICE, "Alice", json!("Ng"), json!("alice_ng"), false),
        ),
        (BOB, user(BOB, "Bob", Value::Null, Value::Null, false)),
    ] {
        db.execute(
            "INSERT INTO users VALUES(?,?,?,?)",
            rusqlite::params![uid, "", 0, data],
        )
        .unwrap();
    }
    let empty_photo = json!({"_": "chatPhotoEmpty"});
    let chat = |uid: i64, name: &str, o: Value| {
        db.execute(
            "INSERT INTO chats VALUES(?,?,?)",
            rusqlite::params![uid, name, w.obj(&o)],
        )
        .unwrap();
    };
    chat(
        SUPERGROUP,
        "project team",
        json!({"_": "channel", "megagroup": true, "id": SUPERGROUP, "access_hash": 2, "title": "Project team", "photo": empty_photo, "date": T0 - 1_000_000}),
    );
    chat(
        BASIC,
        "family",
        json!({"_": "chat", "id": BASIC, "title": "Family", "photo": empty_photo, "participants_count": 4, "date": T0 - 1_000_000, "version": 3}),
    );
    chat(
        FORUM,
        "builders",
        json!({"_": "channel", "megagroup": true, "forum": true, "id": FORUM, "access_hash": 3, "title": "Builders", "photo": empty_photo, "date": T0 - 1_000_000}),
    );
    db.execute(
        "INSERT INTO enc_chats(uid, user, name) VALUES(?,?,?)",
        rusqlite::params![ENC, ALICE, "alice ng"],
    )
    .unwrap();
    let topic = json!({
        "_": "forumTopic", "id": 5, "date": T0 - 5000, "peer": {"_": "peerChannel", "channel_id": FORUM}, "title": "Releases",
        "icon_color": 0x6FB9F0, "top_message": 7001, "read_inbox_max_id": 7001, "read_outbox_max_id": 0, "unread_count": 0,
        "unread_mentions_count": 0, "unread_reactions_count": 0, "unread_poll_votes_count": 0, "from_id": peer_user(BOB),
        "notify_settings": {"_": "peerNotifySettings"},
    });
    db.execute(
        "INSERT INTO topics(did, topic_id, data) VALUES(?,?,?)",
        rusqlite::params![-FORUM, 5, w.obj(&topic)],
    )
    .unwrap();

    let attach = tl_string(" ");
    let photo = json!({
        "_": "messageMediaPhoto",
        "photo": {"_": "photo", "id": 99, "access_hash": 5, "file_reference": "0102", "date": T0 + 50,
                  "sizes": [{"_": "photoSize", "type": "y", "w": 1280, "h": 960, "size": 182311}], "dc_id": 4},
    });
    let msg = |kw: Value| {
        let mut base = json!({"_": "message", "flags2": 0});
        for (k, v) in kw.as_object().unwrap() {
            base[k] = v.clone();
        }
        let mut b = w.obj(&base);
        b.extend(&attach);
        b
    };
    let with = |mut b: Vec<u8>, tail: &[u8]| {
        b.extend_from_slice(tail);
        b
    };
    let channel = |id: i64| json!({"_": "peerChannel", "channel_id": id});
    let secret = |o: Value| with(w.obj(&o), &tl_string(""));
    // Media from a layer newer than the schema: the text before it still decodes.
    let newer = {
        let full = msg(
            json!({"id": 1003, "peer_id": peer_user(ALICE), "date": T0 + 900, "message": "look at this", "media": {"_": "messageMediaEmpty"}}),
        );
        let mut b = full[..full.len() - attach.len()].to_vec();
        let from = 0x3DED6320u32.to_le_bytes();
        let pos = b.windows(4).position(|x| x == from).unwrap();
        b[pos..pos + 4].copy_from_slice(&0xDEADBEEFu32.to_le_bytes());
        b
    };
    let mut rows: Vec<Row> = vec![
        (1001, ALICE, hand_written_pm(), 0, 0, 0),
        (1002, ALICE, msg(json!({"out": true, "id": 1002, "peer_id": peer_user(ALICE), "date": T0 + 60, "message": "yep, what's up"})), 1, 0, 0),
        (50001, -SUPERGROUP, msg(json!({
            "id": 50001, "from_id": peer_user(BOB), "peer_id": channel(SUPERGROUP), "date": T0 + 100,
            "message": "new spec draft attached", "media": photo, "edit_date": T0 + 400,
            "reply_to": {"_": "messageReplyHeader", "reply_to_msg_id": 50000},
            "reactions": {"_": "messageReactions", "results": [{"_": "reactionCount", "reaction": {"_": "reactionEmoji", "emoticon": "👍"}, "count": 3}]},
        })), 0, 0, 0),
        // Written by an older app version with the 2023 message layout.
        (49990, -SUPERGROUP, with(w.obj(&json!({"_": "message", "_id": 0x38116EE0u32, "id": 49990, "from_id": peer_user(ALICE),
            "peer_id": channel(SUPERGROUP), "date": T0 - 86400 * 400, "message": "row from an older app version"})), &attach), 0, 0, 0),
        (300, -BASIC, msg(json!({"id": 300, "from_id": peer_user(ALICE), "peer_id": {"_": "peerChat", "chat_id": BASIC}, "date": T0 + 200, "message": "dinner sunday?"})), 0, 0, 0),
        (7002, -FORUM, msg(json!({"id": 7002, "from_id": peer_user(BOB), "peer_id": channel(FORUM), "date": T0 + 300,
            "message": "v1.4.0 is out", "reply_to": {"_": "messageReplyHeader", "forum_topic": true, "reply_to_msg_id": 5}})), 0, 0, 0),
        (-210001, ENC_DIALOG, secret(json!({"_": "message_secret", "id": -210001, "ttl": 0, "from_user_id": ALICE & 0x7FFFFFFF, "peer_id": peer_user(SELF),
            "date": T0 + 500, "message": "secret hello", "media": {"_": "messageMediaEmpty"}, "entities": []})), 0, 0, 0),
        (-210002, ENC_DIALOG, secret(json!({"_": "message_secret", "out": true, "id": -210002, "ttl": 0, "from_user_id": SELF & 0x7FFFFFFF, "peer_id": peer_user(ALICE),
            "date": T0 + 560, "message": "secret reply", "media": {"_": "messageMediaEmpty"}, "entities": []})), 1, 0, 0),
        (-210003, ENC_DIALOG, secret(json!({"_": "message_secret", "id": -210003, "ttl": 30, "from_user_id": ALICE & 0x7FFFFFFF, "peer_id": peer_user(SELF),
            "date": T0 + 600, "message": "burn after reading", "media": {"_": "messageMediaEmpty"}, "entities": []})), 0, 30, 0),
        (50002, -SUPERGROUP, w.obj(&json!({"_": "messageService", "id": 50002, "from_id": peer_user(BOB), "peer_id": channel(SUPERGROUP),
            "date": T0 + 700, "action": {"_": "messageActionChatAddUser", "users": [ALICE]}})), 0, 0, 0),
        (-5, ALICE, msg(json!({"out": true, "id": -5, "peer_id": peer_user(ALICE), "date": T0 + 800, "message": "still sending"})), 1, 0, 1),
        (1003, ALICE, newer, 0, 0, 0),
    ];
    rows.extend(extra_rows);
    for (mid, uid, data, out, ttl, send_state) in rows {
        db.execute(
            "INSERT OR REPLACE INTO messages_v2(mid, uid, read_state, send_state, date, data, out, ttl) VALUES(?,?,?,?,?,?,?,?)",
            rusqlite::params![mid, uid, 1, send_state, T0, data, out, ttl],
        )
        .unwrap();
    }
    db.execute_batch(
        "INSERT INTO messages_topics(mid, uid, topic_id, date, data, out, ttl) SELECT mid, uid, 5, date, data, out, ttl FROM messages_v2 WHERE mid=7002",
    )
    .unwrap();
    // Copy while the connection is open, so the newest rows are only in the -wal file.
    fs::copy(work.join("cache4.db"), dir.join("cache4.db")).unwrap();
    fs::copy(work.join("cache4.db-wal"), dir.join("cache4.db-wal")).unwrap();
    drop(db);
    fs::remove_dir_all(&work).unwrap();
}

pub fn gzip(b: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(b).unwrap();
    e.finish().unwrap()
}

/// The cache file name for a URL (OkHttp uses md5; any stable hash will do here).
pub fn cache_key(url: &str) -> String {
    format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(url))[..32].to_string()
}

pub fn okhttp_entry(
    cache: &Path,
    url: &str,
    body: &Value,
    status: u16,
    sent_ms: i64,
) -> (String, usize) {
    let key = cache_key(url);
    let raw = gzip(serde_json::to_string(body).unwrap().as_bytes());
    let headers = [
        ("date", "Fri, 12 Dec 2025 00:40:00 GMT"),
        ("content-type", "application/json"),
        ("content-encoding", "gzip"),
        ("x-ratelimit-bucket", "00000000000000000000000000000000"),
        ("cache-control", "private, max-age=0"),
    ];
    let mut meta: Vec<String> = vec![
        url.into(),
        "GET".into(),
        "1".into(),
        "Accept-Encoding: gzip".into(),
        format!(
            "HTTP/1.1 {status} {}",
            if status == 200 { "OK" } else { "Not Found" }
        ),
        (headers.len() + 2).to_string(),
    ];
    meta.extend(headers.iter().map(|(k, v)| format!("{k}: {v}")));
    meta.extend([
        format!("OkHttp-Sent-Millis: {sent_ms}"),
        format!("OkHttp-Received-Millis: {}", sent_ms + 180),
        String::new(),
        "TLS_AES_128_GCM_SHA256".into(),
        "1".into(),
        "MIIBszCCAVmgAwIBAgIQ".into(),
        "0".into(),
        "TLSv1.3".into(),
    ]);
    fs::write(cache.join(format!("{key}.0")), meta.join("\n") + "\n").unwrap();
    fs::write(cache.join(format!("{key}.1")), &raw).unwrap();
    (key, raw.len())
}

pub const GUILD: &str = "1100000000000000002";
pub const CHANNEL: &str = "1200000000000000001";
pub const THREAD: &str = "1200000000000000777";
pub const DM: &str = "1100000000000000001";
pub const ORPHAN: &str = "1300000000000000009";
pub const API: &str = "https://discord.com/api/v9";

pub fn dmsg(mid: &str, channel: &str, author: &Value, ts: &str, content: &str, kw: Value) -> Value {
    let mut m = json!({
        "type": 0, "content": content, "mentions": [], "mention_roles": [], "attachments": [], "embeds": [],
        "timestamp": ts, "edited_timestamp": null, "flags": 0, "components": [], "id": mid, "channel_id": channel,
        "author": author, "pinned": false, "mention_everyone": false, "tts": false,
    });
    if let Some(o) = kw.as_object() {
        for (k, v) in o {
            m[k] = v.clone();
        }
    }
    m
}

pub fn alice_d() -> Value {
    json!({"id": "180000000000000001", "username": "alice_ng", "avatar": null, "discriminator": "0", "public_flags": 0, "flags": 0, "global_name": "Alice"})
}

pub fn bob_d() -> Value {
    json!({"id": "180000000000000002", "username": "bobthebuilder", "avatar": null, "discriminator": "0", "public_flags": 0, "flags": 0, "global_name": null})
}

pub fn discord(root: &Path, edited_text: &str) {
    let cache = root.join(DISCORD);
    fs::create_dir_all(&cache).unwrap();
    let (a, b) = (alice_d(), bob_d());
    let none = Value::Null;
    let mut keys = vec![];
    let mut entry =
        |url: String, body: Value| keys.push(okhttp_entry(&cache, &url, &body, 200, 1765500000000));
    entry(
        format!("{API}/users/@me/guilds"),
        json!([{"id": GUILD, "name": "Project team", "icon": null, "owner": false, "permissions": "2248473465835073", "features": []}]),
    );
    entry(
        format!("{API}/users/@me/channels"),
        json!([{"id": DM, "type": 1, "last_message_id": "1310000000000000102", "flags": 0, "recipients": [a]}]),
    );
    let first = dmsg(
        "1310000000000000001",
        CHANNEL,
        &a,
        "2025-12-12T08:00:00.123000+00:00",
        "hi",
        none.clone(),
    );
    let reply = dmsg(
        "1310000000000000002",
        CHANNEL,
        &b,
        "2025-12-12T08:01:30.500000+00:00",
        "hi! did the build finish?",
        json!({
            "type": 19,
            "message_reference": {"type": 0, "channel_id": CHANNEL, "message_id": first["id"], "guild_id": GUILD},
            "referenced_message": first, "reactions": [{"emoji": {"id": null, "name": "🔥"}, "count": 2, "me": false}],
            "attachments": [{"id": "1310000000000000900", "filename": "build.png", "size": 48211, "url": "https://cdn.discordapp.com/attachments/x/build.png?ex=1", "content_type": "image/png"}],
        }),
    );
    let edited = dmsg(
        "1310000000000000003",
        CHANNEL,
        &a,
        "2025-12-12T08:02:00.000000+00:00",
        edited_text,
        json!({"edited_timestamp": "2025-12-12T08:03:10.250000+00:00"}),
    );
    let forward = dmsg(
        "1310000000000000004",
        CHANNEL,
        &b,
        "2025-12-12T08:05:00.000000+00:00",
        "",
        json!({
            "message_reference": {"type": 1, "channel_id": "999", "message_id": "998", "guild_id": "997"},
            "message_snapshots": [{"message": {"content": "forwarded: release notes", "timestamp": "2025-12-11T00:00:00+00:00", "type": 0}}],
        }),
    );
    let thread_start = dmsg(
        "1310000000000000005",
        CHANNEL,
        &b,
        "2025-12-12T08:06:00.000000+00:00",
        "thread for the build issue",
        json!({
            "thread": {"id": THREAD, "type": 11, "guild_id": GUILD, "parent_id": CHANNEL, "name": "Release planning", "owner_id": b["id"]},
        }),
    );
    entry(
        format!("{API}/channels/{CHANNEL}/messages?limit=25"),
        json!([thread_start, forward, edited, reply]),
    );
    // An older page, cached before the edit: the same message without edited_timestamp.
    keys.push(okhttp_entry(
        &cache,
        &format!("{API}/channels/{CHANNEL}/messages?before=1310000000000000004&limit=25"),
        &json!([
            dmsg(
                "1310000000000000003",
                CHANNEL,
                &a,
                "2025-12-12T08:02:00.000000+00:00",
                "hi, fixed tpyo",
                none.clone()
            ),
            reply,
            first
        ]),
        200,
        1765499000000,
    ));
    let mut entry =
        |url: String, body: Value| keys.push(okhttp_entry(&cache, &url, &body, 200, 1765500000000));
    entry(
        format!("{API}/channels/{THREAD}/messages?limit=25"),
        json!([dmsg(
            "1310000000000000801",
            THREAD,
            &a,
            "2025-12-12T08:07:00.000000+00:00",
            "looking into it",
            none.clone()
        )]),
    );
    let mut me = a.clone();
    me["id"] = json!("180000000000000009");
    me["username"] = json!("example");
    me["global_name"] = json!("example");
    entry(
        format!("{API}/channels/{DM}/messages?limit=25"),
        json!([
            dmsg(
                "1310000000000000102",
                DM,
                &a,
                "2025-12-12T09:00:00.000000+00:00",
                "call later?",
                none.clone()
            ),
            dmsg(
                "1310000000000000101",
                DM,
                &me,
                "2025-12-12T08:59:00.000000+00:00",
                "back at my desk",
                none.clone()
            ),
        ]),
    );
    // A channel no cached response ties to a server.
    entry(
        format!("{API}/channels/{ORPHAN}/messages?limit=25"),
        json!([dmsg(
            "1310000000000000201",
            ORPHAN,
            &b,
            "2025-12-12T10:00:00.000000+00:00",
            "anyone around in here?",
            none.clone()
        )]),
    );
    keys.push(okhttp_entry(
        &cache,
        &format!("{API}/channels/{CHANNEL}/messages/1"),
        &json!({"message": "Unknown Message", "code": 10008}),
        404,
        1765500000000,
    ));
    let mut journal: Vec<String> = ["libcore.io.DiskLruCache", "1", "201105", "2", ""]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for (k, n) in &keys {
        let size = fs::metadata(cache.join(format!("{k}.0"))).unwrap().len();
        journal.push(format!("CLEAN {k} {size} {n}"));
    }
    fs::write(cache.join("journal"), journal.join("\n") + "\n").unwrap();
}

pub fn b64(u: &str) -> String {
    let hex: String = u.chars().filter(|c| *c != '-').collect();
    let raw: Vec<u8> = (0..16)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    base64::engine::general_purpose::STANDARD.encode(raw)
}

pub const ALICE_ACI: &str = "11111111-1111-4111-8111-111111111111";
pub const BOB_ACI: &str = "22222222-2222-4222-8222-222222222222";

pub fn signal(root: &Path, folder: &str, extra_items: Vec<Value>, backup_ms: i64) {
    let d = root.join(folder);
    fs::create_dir_all(&d).unwrap();
    let mut frames = vec![
        json!({"version": "1", "backupTimeMs": backup_ms.to_string()}),
        json!({"account": {"givenName": "Example", "familyName": "", "username": "example.01", "accountSettings": {"readReceipts": true}}}),
        json!({"recipient": {"id": "1", "self": {}}}),
        json!({"recipient": {"id": "2", "releaseNotes": {}}}),
        json!({"recipient": {"id": "3", "contact": {"aci": b64(ALICE_ACI), "e164": "15551230001", "profileSharing": true, "profileGivenName": "Alice", "profileFamilyName": "Ng", "registered": {}, "hideStory": false}}}),
        json!({"recipient": {"id": "4", "contact": {"aci": b64(BOB_ACI), "profileGivenName": "Bob", "systemGivenName": "Bobby", "systemFamilyName": "Builder", "registered": {}}}}),
        json!({"recipient": {"id": "5", "group": {"masterKey": "", "whitelisted": true, "snapshot": {"title": {"title": "Climbing crew"}, "version": 7,
            "members": [{"userId": b64(ALICE_ACI), "role": "ADMINISTRATOR"}, {"userId": b64(BOB_ACI), "role": "DEFAULT"}]}}}}),
        json!({"chat": {"id": "1", "recipientId": "3"}}),
        json!({"chat": {"id": "2", "recipientId": "5"}}),
        json!({"chat": {"id": "3", "recipientId": "2"}}),
        json!({"chatItem": {"chatId": "1", "authorId": "3", "dateSent": "1765520000000", "incoming": {"dateReceived": "1765520000800", "dateServerSent": "1765520000500", "read": true, "sealedSender": true},
            "standardMessage": {"text": {"body": "are we still on for tomorrow?"}}}}),
        json!({"chatItem": {"chatId": "1", "authorId": "1", "dateSent": "1765520060000", "outgoing": {"sendStatus": [{"recipientId": "3", "timestamp": "1765520061000", "read": {"sealedSender": true}}]},
            "standardMessage": {"text": {"body": "yes, 9am at the gym"}, "quote": {"targetSentTimestamp": "1765520000000", "authorId": "3", "text": {"body": "are we still on for tomorrow?"}, "type": "NORMAL"},
                "reactions": [{"emoji": "👍", "authorId": "3", "sentTimestamp": "1765520070000", "sortOrder": "1"}]}}}),
        // Edited twice: revisions hold the older versions, oldest first.
        json!({"chatItem": {"chatId": "1", "authorId": "3", "dateSent": "1765520300000", "incoming": {"dateReceived": "1765520300500", "read": true},
        "standardMessage": {"text": {"body": "bring the 60m rope"}},
        "revisions": [
            {"chatId": "1", "authorId": "3", "dateSent": "1765520100000", "incoming": {"dateReceived": "1765520100500", "read": true}, "standardMessage": {"text": {"body": "bring the rope"}}},
            {"chatId": "1", "authorId": "3", "dateSent": "1765520200000", "incoming": {"dateReceived": "1765520200500", "read": true}, "standardMessage": {"text": {"body": "bring the 70m rope"}}},
        ]}}),
        json!({"chatItem": {"chatId": "1", "authorId": "3", "dateSent": "1765520400000", "incoming": {"dateReceived": "1765520400500", "read": true}, "remoteDeletedMessage": {}}}),
        json!({"chatItem": {"chatId": "2", "authorId": "4", "dateSent": "1765521000000", "incoming": {"dateReceived": "1765521000400", "read": true},
            "standardMessage": {"text": {"body": "\u{fffc} you coming saturday?", "bodyRanges": [{"start": 0, "length": 1, "mentionAci": b64(ALICE_ACI)}]},
                "attachments": [{"pointer": {"contentType": "image/jpeg", "fileName": "crag.jpg", "locatorInfo": {"size": 2048311}}, "wasDownloaded": true}]}}}),
        json!({"chatItem": {"chatId": "2", "authorId": "3", "dateSent": "1765521100000", "incoming": {"dateReceived": "1765521100400", "read": true},
            "stickerMessage": {"sticker": {"packId": "AAAA", "packKey": "BBBB", "stickerId": 3, "emoji": "🧗"}}}}),
        json!({"chatItem": {"chatId": "2", "authorId": "1", "dateSent": "1765521200000", "directionless": {},
            "updateMessage": {"groupChange": {"updates": [{"groupNameUpdate": {"newGroupName": "Climbing crew"}}]}}}}),
        json!({"chatItem": {"chatId": "3", "authorId": "2", "dateSent": "1765500000000", "directionless": {}, "standardMessage": {"text": {"body": "Signal release notes"}}}}),
    ];
    frames.extend(extra_items.into_iter().map(|i| json!({"chatItem": i})));
    let text: Vec<String> = frames
        .iter()
        .map(|f| serde_json::to_string(f).unwrap())
        .collect();
    fs::write(d.join("main.jsonl"), text.join("\n") + "\n").unwrap();
    fs::write(d.join("metadata.json"), r#"{"version": 1}"#).unwrap();
}

pub fn build(root: &Path) {
    let _ = fs::remove_dir_all(root);
    fs::create_dir_all(root).unwrap();
    telegram(root, vec![]);
    discord(root, "hi, fixed typo");
    signal(root, SIGNAL, vec![], 1765534000000);
}

/// A fresh scratch directory, gone at the end of the test even if it fails.
pub struct TmpDir(std::path::PathBuf);
impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl std::ops::Deref for TmpDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}
impl AsRef<std::ffi::OsStr> for TmpDir {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_ref()
    }
}

pub fn tmpdir() -> TmpDir {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let d = std::env::temp_dir().join(format!(
        "android-collector-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    TmpDir(d)
}

/// For anything another process or thread does. Generous, because it only
/// takes this long when the test fails.
pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !done() {
        assert!(start.elapsed().as_secs() < 20, "timed out: {what}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

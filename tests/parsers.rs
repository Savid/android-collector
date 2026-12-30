//! Parser checks where a plausible wrong implementation would still produce output.

mod common;

use std::fs;

use android_collector::state::State;
use android_collector::tl::{Schema, decode};
use android_collector::{discord, signal_export};
use common::*;
use rusqlite::Connection;
use serde_json::{Value, json};

#[test]
fn telegram_reads_message_written_byte_by_byte_like_tlrpc() {
    // Built from TLRPC.java's field order, not with the test serializer.
    let (msg, err) = decode(Schema::default_schema(), &hand_written_pm());
    assert_eq!(err, None);
    assert_eq!(msg["_"], "message");
    assert_eq!(msg["id"], 1001);
    assert_eq!(msg["peer_id"], json!({"_": "peerUser", "user_id": ALICE}));
    assert_eq!(msg["date"], T0);
    assert_eq!(msg["message"], "hey, are you around?");
    assert!(!msg.contains_key("from_id"));
}

#[test]
fn telegram_keeps_text_when_later_field_is_unknown() {
    let pm = hand_written_pm();
    let mut blob = pm[..pm.len() - 4].to_vec(); // drop attachPath
    blob[4..8].copy_from_slice(&(1u32 << 9).to_le_bytes()); // flags: has media
    blob.extend(0xCAFEBABEu32.to_le_bytes());
    let (msg, err) = decode(Schema::default_schema(), &blob);
    assert!(err.unwrap().contains("0xcafebabe"));
    assert_eq!(msg["message"], "hey, are you around?");
}

#[test]
fn signal_mention_offsets_count_utf16_units() {
    let d = tmpdir();
    let aci = "1b4e28ba-2fa1-11d2-883f-0016d3cca427";
    let frames = [
        json!({"version": "1", "backupTimeMs": "1"}),
        json!({"account": {"givenName": "Me"}}),
        json!({"recipient": {"id": "1", "self": {}}}),
        json!({"recipient": {"id": "2", "contact": {"aci": b64(aci), "profileGivenName": "Zoë"}}}),
        json!({"chat": {"id": "1", "recipientId": "2"}}),
        // 😀 is two UTF-16 units, so the placeholder starts at unit 3, not code point 2.
        json!({"chatItem": {"chatId": "1", "authorId": "2", "dateSent": "10", "incoming": {},
               "standardMessage": {"text": {"body": "😀 \u{fffc} hi", "bodyRanges": [{"start": 3, "length": 1, "mentionAci": b64(aci)}]}}}}),
        // An export has no ACI for the account itself.
        json!({"chatItem": {"chatId": "1", "authorId": "2", "dateSent": "11", "incoming": {},
               "standardMessage": {"text": {"body": "\u{fffc}?", "bodyRanges": [{"start": 0, "length": 1, "mentionAci": b64("2b4e28ba-2fa1-11d2-883f-0016d3cca427")}]}}}}),
        // The sender chose these.
        json!({"chatItem": {"chatId": "1", "authorId": "2", "dateSent": "12", "incoming": {},
               "standardMessage": {"text": {"body": "abcdefgh", "bodyRanges": [{"start": 0, "length": 5, "mentionAci": b64(aci)}, {"start": 2, "length": 1, "mentionAci": b64(aci)}, {"start": 99, "length": -5, "mentionAci": b64(aci)}]}}}}),
    ];
    let p = d.join("main.jsonl");
    fs::write(
        &p,
        frames
            .iter()
            .map(|f| f.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let st = State::open(&d.join("s.db")).unwrap();
    let (msgs, _) = signal_export::read(&p, &st, "").unwrap();
    assert_eq!(msgs[0].text, "😀 @Zoë hi");
    assert_eq!(msgs[1].text, "@Me?");
    assert_eq!(msgs[2].text, "@Zoë@Zoëdefgh@Zoë");
    assert_eq!(msgs[0].message_id, format!("{aci}:10"));
}

#[test]
fn a_cache_entry_without_vary_headers_is_read_and_an_unknown_encoding_counted() {
    let d = tmpdir();
    let cache = d.join("cache");
    fs::create_dir_all(&cache).unwrap();
    let msg = dmsg(
        "5",
        "6",
        &alice_d(),
        "2025-01-01T00:00:00.000000+00:00",
        "hi",
        Value::Null,
    );
    fs::write(cache.join("a.0"), "https://discord.com/api/v10/channels/6/messages?limit=50\nGET\n0\nHTTP/1.1 200 OK\n2\ncontent-type: application/json\nOkHttp-Received-Millis: 42\n").unwrap();
    fs::write(cache.join("a.1"), json!([msg]).to_string()).unwrap();
    fs::write(cache.join("b.0"), "https://discord.com/api/v10/channels/6/messages?before=5\nGET\n0\nHTTP/1.1 200 OK\n1\ncontent-encoding: snappy\n").unwrap();
    fs::write(cache.join("b.1"), &gzip(b"[]")[2..]).unwrap();
    let st = State::open(&d.join("s.db")).unwrap();
    let (msgs, stats, pages) = discord::scan_cache_pages(&cache, &st).unwrap();
    let got: Vec<_> = msgs
        .values()
        .map(|m| (m.message_id.as_str(), m.text.as_str(), m.sent_ms))
        .collect();
    assert_eq!(got, vec![("5", "hi", 1735689600000)]);
    assert_eq!(stats.get("non-JSON bodies"), 1);
    assert_eq!(
        pages,
        [discord::Page {
            channel_id: "6".into(),
            query: "limit=50".into(),
            ids: vec![5],
            bodies: vec!["hi".into()],
            received_ms: 42
        }]
    );
}

#[test]
fn telegram_expiry_is_conservative_and_survives_policy_changes() {
    let root = tmpdir();
    let pm = hand_written_pm();
    let mut partial = pm[..pm.len() - 4].to_vec();
    partial[4..8].copy_from_slice(&((1u32 << 9) | (1 << 25)).to_le_bytes());
    partial.extend(0xdeadbeefu32.to_le_bytes());
    partial.extend(900i32.to_le_bytes());
    let once = writer().obj(
        &json!({"_":"message","flags2":0,"id":1005,"date":T0,"message":"once",
        "peer_id":{"_":"peerUser","user_id":ALICE},
        "media":{"_":"messageMediaPhoto","ttl_seconds":i32::MAX}}),
    );
    telegram(
        &root,
        vec![
            (1001, ALICE, partial, 0, 0, 0),
            (1005, ALICE, once, 0, 0, 0),
        ],
    );
    let path = root.join(TG).join("cache4.db");
    let read = |keep| {
        android_collector::telegram::read(&path, Schema::default_schema(), keep)
            .unwrap()
            .0
    };
    assert!(
        read(false)
            .iter()
            .all(|m| !matches!(m.message_id.as_str(), "1001" | "1003"))
    );
    let st = State::open(std::path::Path::new(":memory:")).unwrap();
    st.stage_telegram(&read(true)).unwrap();
    assert!(read(true).iter().all(|m| m.message_id != "1005"));
    let queued = |keep| {
        st.telegram_queued(0, 100, keep, false)
            .unwrap()
            .into_iter()
            .map(|(_, m)| m.message_id)
            .collect::<Vec<_>>()
    };
    for id in ["1001", "1003", "-210003"] {
        assert!(queued(true).contains(&id.to_owned()));
        assert!(!queued(false).contains(&id.to_owned()));
    }
    assert!(queued(false).contains(&"1002".to_owned()));
}

#[test]
fn telegram_topics_merge_edits_and_peer_evidence_before_capture() {
    let root = tmpdir();
    telegram(&root, vec![]);
    let path = root.join(TG).join("cache4.db");
    let db = Connection::open(&path).unwrap();
    db.execute("DELETE FROM chats WHERE uid=?", [FORUM])
        .unwrap();
    db.execute(
        "UPDATE messages_v2 SET is_channel=? WHERE uid=?",
        [FORUM, -FORUM],
    )
    .unwrap();
    let edit = writer().obj(
        &json!({"_":"message","flags2":0,"id":7002,"peer_id":{"_":"peerChannel","channel_id":FORUM},
        "date":T0+300,"edit_date":T0+999,"message":"corrected"}),
    );
    db.execute("UPDATE messages_topics SET data=?", [edit])
        .unwrap();
    let read = || {
        android_collector::telegram::read(&path, Schema::default_schema(), false)
            .unwrap()
            .0
            .into_iter()
            .filter(|m| m.message_id == "7002")
            .collect::<Vec<_>>()
    };
    let v = read();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].chat_id, format!("-{}", 1_000_000_000_000 + FORUM));
    assert_eq!(v[0].channel_id, "5");
    assert_eq!(v[0].text, "corrected");
    db.execute_batch("UPDATE messages_v2 SET ttl=30 WHERE mid=7002")
        .unwrap();
    assert!(read().is_empty());
    db.execute_batch("UPDATE messages_v2 SET ttl=0,is_channel=0 WHERE mid=7002")
        .unwrap();
    assert!(read().is_empty());
    db.execute_batch("DELETE FROM messages_v2 WHERE mid=7002")
        .unwrap();
    assert_eq!(read()[0].key(), v[0].key());
    db.execute_batch("UPDATE messages_topics SET topic_id=1")
        .unwrap();
    let general = read()[0].key();
    assert!(read()[0].channel_id.is_empty());
    for reply in [
        json!({"_":"messageReplyHeader","forum_topic":true,"reply_to_msg_id":1}),
        json!({"_":"messageReplyHeader","forum_topic":true,"reply_to_msg_id":55,"reply_to_top_id":1}),
    ] {
        let edited=writer().obj(&json!({"_":"message","flags2":0,"id":7002,"peer_id":{"_":"peerChannel","channel_id":FORUM},"date":T0+300,"edit_date":T0+999,"message":"corrected","reply_to":reply}));
        db.execute("UPDATE messages_topics SET data=?", [edited])
            .unwrap();
        assert_eq!(read()[0].key(), general);
    }
}

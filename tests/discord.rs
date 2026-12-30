//! Discord: times, reactions, deletes, threads and read states.

mod common;

use std::collections::HashSet;
use std::fs;

use android_collector::discord::{self, Merged, Page};
use android_collector::record::Message;
use android_collector::state::State;
use android_collector::{config::Config, visit};
use common::*;
use rusqlite::Connection;
use serde_json::{Value, json};

/// A synthetic message id and the time it says (2026-12-01T12:00:00.345Z).
const MID: &str = "1577293186471034881";
const MID_MS: i64 = 1796126400345;

fn key(s: &str) -> Vec<u8> {
    if s.is_empty() {
        vec![0]
    } else {
        [&[7u8][..], s.as_bytes()].concat()
    }
}

/// The app's store with the given (table, a, b, c, d, data) rows.
fn store(path: &std::path::Path, rows: &[(&str, &str, &str, &str, &str, Value)]) {
    let con = Connection::open(path).unwrap();
    for t in ["kv0", "kv_cache0", "messages0"] {
        con.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {t} (a, b, c, d, e, f, data, generation)"
        ))
        .unwrap();
    }
    for (t, a, b, c, d, data) in rows {
        con.execute(
            &format!("INSERT INTO {t} VALUES (?,?,?,?,?,?,?,?)"),
            rusqlite::params![
                key(a),
                key(b),
                key(c),
                key(d),
                key(""),
                key(""),
                [&[8u8][..], data.to_string().as_bytes()].concat(),
                key("1")
            ],
        )
        .unwrap();
    }
}

fn stored(m: &Value) -> Value {
    json!({"id": m["id"], "channelId": m["channel_id"], "message": m, "users": [], "members": []})
}

fn sent(st: &State, guild: &str, channel: &str, mid: &str) -> Message {
    let mut m = Message::new("discord", guild.into(), mid.into(), 0, 0, "app-db");
    m.channel_id = channel.into();
    st.mark_sent(std::slice::from_ref(&m)).unwrap();
    m
}

#[test]
fn a_time_without_offset_is_read_from_the_id() {
    for (time, want) in [
        ("2026-12-01T14:00:00.345000", MID_MS),
        ("2026-12-01T11:59:54.441000+00:00", 1796126394441),
    ] {
        let m = dmsg(MID, "6", &alice_d(), time, "hi", Value::Null);
        assert_eq!(discord::to_message(&m).unwrap().sent_ms, want);
    }
}

#[test]
fn a_store_copy_keeps_the_reactions_of_the_cached_copy() {
    let mut a = discord::to_message(&dmsg(
        MID,
        "6",
        &alice_d(),
        "2026-12-01T11:59:54+00:00",
        "hi",
        json!({"reactions": [{"emoji": {"id": null, "name": "🔥"}, "count": 2}]}),
    ))
    .unwrap();
    let mut b = a.clone();
    b.reactions.clear();
    b.reactions_known = false;
    b.source = "app-db".into();
    a.source = "http-cache".into();
    let mut merged = Merged::new();
    discord::put(&mut merged, a);
    discord::put(&mut merged, b);
    let m = merged.values().next().unwrap();
    assert_eq!((m.source.as_str(), m.reactions.len()), ("app-db", 1));
}

#[test]
fn a_forward_carries_the_files_of_the_message_in_it() {
    let link = "https://cdn.discordapp.com/attachments/5/1/a.png?ex=6763a1b0";
    let m = discord::to_message(&dmsg(
        MID,
        "6",
        &alice_d(),
        "2026-12-01T11:59:54+00:00",
        "",
        json!({
            "message_reference": {"type": 1, "channel_id": "5", "message_id": "4"},
            "message_snapshots": [{"message": {
                "content": "look",
                "attachments": [{"id": "1", "filename": "a.png", "url": link}],
                "sticker_items": [{"id": "2", "name": "wave", "format_type": 1}],
            }}],
            "reactions": [{"emoji": {"id": "77", "name": "pepe"}, "count": 1}],
        }),
    ))
    .unwrap();
    assert_eq!((m.text.as_str(), m.attachments.len()), ("look", 1));
    assert_eq!(
        m.reactions,
        [json!({"emoji": "pepe", "count": 1, "id": "77"})]
    );
    assert_eq!(m.extra["message.stickers"], json!(["wave"]));
    let files: Vec<_> = m.files.iter().map(|f| f.kind.as_str()).collect();
    assert_eq!(files, ["attachment", "sticker", "emoji"]);
}

#[test]
fn reactions_keep_changing_after_a_clock_that_ran_ahead() {
    let d = tmpdir();
    let st = State::open(&d.join("s.db")).unwrap();
    let day = 86_400_000;
    let capture = |count: i64, now_ms: i64| {
        let reactions =
            json!({"reactions": [{"emoji": {"id": null, "name": "🔥"}, "count": count}]});
        let at = "2026-12-01T11:59:54+00:00";
        let mut m = discord::to_message(&dmsg(MID, "6", &alice_d(), at, "hi", reactions)).unwrap();
        m.reactions_ms = now_ms;
        let mut ready = vec![m];
        let baseline = discord::reaction_rows(&mut ready, &st, now_ms).unwrap();
        let new = st.unsent(&ready).unwrap();
        st.stage_discord(&new, &[], &baseline).unwrap();
        st.mark_sent(&new).unwrap();
        let reaction = new.into_iter().find(|m| m.event == "reaction");
        reaction.map(|m| m.version)
    };
    capture(1, MID_MS + 5);
    assert_eq!(capture(2, MID_MS + 9 * day), Some(MID_MS + 9 * day));
    // The clock is right again. The new count has to replace the one from the future.
    assert_eq!(capture(3, MID_MS + day), Some(MID_MS + 9 * day + 1));
    assert_eq!(capture(3, MID_MS + day), None);
}

#[test]
fn staging_waits_for_another_writer() {
    let d = tmpdir();
    let st = State::open(&d.join("s.db")).unwrap();
    let raw = dmsg(
        MID,
        "6",
        &alice_d(),
        "2026-12-01T11:59:54+00:00",
        "hi",
        json!({}),
    );
    let waiting = vec![discord::to_message(&raw).unwrap()];
    let other = rusqlite::Connection::open(d.join("s.db")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        other.execute_batch("COMMIT").unwrap();
    });
    st.stage_discord(&[], &waiting, &[]).unwrap();
    release.join().unwrap();
    assert_eq!(st.pending().unwrap().len(), 1);
}

#[test]
fn a_sent_message_missing_inside_a_page_is_deleted_unless_seen_elsewhere() {
    let d = tmpdir();
    let st = State::open(&d.join("s.db")).unwrap();
    st.learn_channel("6", "900", "general", "guild").unwrap();
    for id in ["100", "150", "200", "300"] {
        sent(&st, "900", "6", id);
    }
    let page = Page {
        channel_id: "6".into(),
        query: "limit=30&around=150".into(),
        ids: vec![100, 200],
        bodies: vec![],
        received_ms: 1,
    };
    let dels = discord::deletes(std::slice::from_ref(&page), &HashSet::new(), &st, MID_MS).unwrap();
    let got: Vec<_> = dels
        .iter()
        .map(|m| (m.message_id.as_str(), m.event.as_str(), m.version))
        .collect();
    assert_eq!(got, vec![("150", "delete", MID_MS)]); // 300 is past the page's newest
    // It was edited by a clock that ran ahead. The delete still has to come last.
    let mut edit = dels[0].clone();
    (edit.event, edit.version) = ("edit".into(), MID_MS + 5);
    st.mark_sent(&[edit]).unwrap();
    let late = discord::deletes(std::slice::from_ref(&page), &HashSet::new(), &st, MID_MS).unwrap();
    assert_eq!(late[0].version, MID_MS + 6);
    let elsewhere = HashSet::from(["150".to_string()]);
    let dels = discord::deletes(&[page], &elsewhere, &st, MID_MS).unwrap();
    assert!(dels.is_empty());
}

#[test]
fn a_thread_message_names_its_parent() {
    let d = tmpdir();
    let st = State::open(&d.join("s.db")).unwrap();
    st.learn_channel(CHANNEL, GUILD, "general", "guild")
        .unwrap();
    let starter = dmsg(
        "1310000000000000900",
        THREAD,
        &alice_d(),
        "2025-12-12T08:06:00+00:00",
        "",
        json!({"type": 21, "message_reference": {"channel_id": CHANNEL, "message_id": "1310000000000000005", "guild_id": GUILD}}),
    );
    let cache = d.join("cache");
    fs::create_dir_all(&cache).unwrap();
    fs::write(
        cache.join("a.0"),
        format!("{API}/channels/{THREAD}/messages?limit=25\nGET\n0\nHTTP/1.1 200 OK\n0\n"),
    )
    .unwrap();
    fs::write(cache.join("a.1"), json!([starter]).to_string()).unwrap();
    let (msgs, _, _) = discord::scan_cache_pages(&cache, &st).unwrap();
    let (ready, _) = discord::resolve(msgs.into_values().collect(), &st).unwrap();
    assert_eq!(ready[0].extra.get("thread.parent"), Some(&json!(CHANNEL)));
}

#[test]
fn a_started_a_thread_message_names_the_thread_and_its_parent() {
    let d = tmpdir();
    let db = d.join("a");
    let message = |id: &str, channel: &str, text: &str, extra| {
        stored(&dmsg(
            id,
            channel,
            &alice_d(),
            "2026-12-29T06:48:14+00:00",
            text,
            extra,
        ))
    };
    let started = json!({"type": 18, "message_reference": {"channel_id": THREAD, "guild_id": GUILD}, "guild_id": GUILD});
    let inside = message(MID, THREAD, "hi", json!({"guild_id": GUILD}));
    let started = message(THREAD, CHANNEL, "plans", started);
    store(
        &db,
        &[
            ("messages0", "messages", GUILD, THREAD, MID, inside),
            ("messages0", "messages", GUILD, CHANNEL, THREAD, started),
        ],
    );
    let st = State::open(&d.join("s.db")).unwrap();
    let scan = || {
        let (msgs, _) = discord::scan_kv(&db, &st).unwrap();
        let (ready, _) = discord::resolve(msgs.into_values().collect(), &st).unwrap();
        ready.into_iter().find(|m| m.message_id == MID).unwrap()
    };
    let m = scan();
    assert_eq!(m.extra.get("thread.parent"), Some(&json!(CHANNEL)));
    assert_eq!(m.channel_name, "plans");
    st.learn_channel(THREAD, "", "renamed", "guild").unwrap();
    assert_eq!(scan().channel_name, "renamed");
}

#[test]
fn a_thread_parent_is_found_from_the_message_it_started_from() {
    let d = tmpdir();
    let st = State::open(&d.join("s.db")).unwrap();
    sent(&st, GUILD, CHANNEL, THREAD); // the starter message has the thread's id
    st.learn_thread(THREAD, "").unwrap();
    assert_eq!(st.thread_parent(THREAD).unwrap(), Some(CHANNEL.to_string()));
}

#[test]
fn read_states_give_last_ack_and_thread() {
    let d = tmpdir();
    let db = d.join("a");
    store(
        &db,
        &[(
            "kv_cache0",
            "read_states",
            "0-1200000000000000004",
            "",
            "",
            json!({"channelId": "1200000000000000004", "type": 0, "_guildId": "1100000000000000003", "_lastMessageId": "30", "_ackMessageId": "20", "_mentionCount": 1, "_isThread": true, "_isActiveThread": true}),
        )],
    );
    let (states, _) = discord::read_store(&db).unwrap();
    let s = &states[0];
    assert_eq!(
        (s.last, s.ack, s.thread, s.guild_id.as_str()),
        (30, 20, true, "1100000000000000003")
    );
}

#[test]
fn a_read_state_tells_a_thread_its_server() {
    let d = tmpdir();
    let db = d.join("a");
    let m = dmsg(
        MID,
        THREAD,
        &alice_d(),
        "2026-12-01T11:59:54+00:00",
        "in a thread",
        Value::Null,
    );
    store(
        &db,
        &[
            (
                "kv_cache0",
                "read_states",
                &format!("0-{THREAD}"),
                "",
                "",
                json!({"channelId": THREAD, "_guildId": GUILD, "_lastMessageId": MID, "_ackMessageId": MID, "_isThread": true}),
            ),
            ("messages0", "messages", "", THREAD, MID, stored(&m)),
        ],
    );
    let st = State::open(&d.join("s.db")).unwrap();
    let (msgs, _) = discord::scan_kv(&db, &st).unwrap();
    let (ready, _) = discord::resolve(msgs.into_values().collect(), &st).unwrap();
    assert_eq!(ready[0].chat_id, GUILD);
}

#[test]
fn a_new_signature_is_a_better_link_and_not_a_changed_message() {
    let copy = |expires: &str| {
        let url = format!("https://cdn.discordapp.com/attachments/900/5/a.png?ex={expires}&hm=x");
        let extra = json!({"attachments": [{"id": "5", "filename": "a.png", "size": 3, "content_type": "image/png", "url": url}]});
        discord::to_message(&dmsg(
            "10",
            "900",
            &alice_d(),
            "2026-12-12T12:12:12Z",
            "",
            extra,
        ))
        .unwrap()
    };
    for order in [["1", "ffffffff"], ["ffffffff", "1"]] {
        let mut merged = discord::Merged::new();
        for expires in order {
            discord::put(&mut merged, copy(expires));
        }
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].files.len(), 1);
        assert_eq!(merged[0].files[0].expires(), Some(0xffffffff));
        assert_eq!(merged[0].content_hash(), copy("1").content_hash());
    }
}

#[test]
fn a_thread_parent_in_the_app_store_is_enough_for_capture() {
    let d = tmpdir();
    let db = d.join("guild.db");
    let st = State::open(&d.join("s.db")).unwrap();
    let msg = dmsg(
        "123",
        "70",
        &alice_d(),
        "2026-12-12T12:12:12Z",
        "body",
        json!({"guild_id":"900"}),
    );
    store(
        &db,
        &[
            (
                "kv_cache0",
                "guild_channels",
                "900",
                "7",
                "",
                json!({"id":"7","guild_id":"900","type":0}),
            ),
            (
                "kv_cache0",
                "guild_channels",
                "900",
                "70",
                "",
                json!({"id":"70","guild_id":"900","type":11,"parent_id":"7","lastMessageId":"123"}),
            ),
            (
                "kv_cache0",
                "read_states",
                "",
                "",
                "",
                json!({"channelId":"70","_guildId":"900","_lastMessageId":"123","_ackMessageId":"123","_isThread":true,"_isActiveThread":true}),
            ),
            ("messages0", "", "900", "70", "", json!({"message":msg})),
        ],
    );
    let (messages, _) = discord::scan_kv(&db, &st).unwrap();
    let (states, channels) = discord::read_store(&db).unwrap();
    let v = Config::parse(
        "collector='unused'\n[discord.visit]
days_back = 36500
[[discord.visit.capture]]\nserver='900'\nchannels=['7']",
    )
    .unwrap()
    .visit()
    .unwrap();
    let (mut ready, _) = discord::resolve(messages.into_values().collect(), &st).unwrap();
    assert_eq!(ready.len(), 1);
    visit::captured(&st, &v, &mut ready).unwrap();
    let parents = Default::default();
    let planned = visit::plan(
        &v,
        &states,
        &channels,
        &parents,
        &Default::default(),
        visit::Pass {
            sweep: true,
            stale: false,
        },
        &Default::default(),
    );

    assert_eq!((ready.len(), planned.len()), (1, 1));
}
#[test]
fn evicting_a_newer_page_does_not_reverse_reactions() {
    let d = tmpdir();
    let st = State::open(&d.join("s.db")).unwrap();
    let msg = |n| {
        dmsg(
            "133",
            "7",
            &alice_d(),
            "2026-12-12T12:12:12Z",
            "body",
            json!({"guild_id":"900","reactions":[{"count":n,"emoji":{"name":"abc"}}]}),
        )
    };
    okhttp_entry(
        &d,
        &format!("{API}/channels/7/messages?around=133"),
        &json!([msg(1)]),
        200,
        1797100000000,
    );
    let (fresh, _) = okhttp_entry(
        &d,
        &format!("{API}/channels/7/messages?limit=25"),
        &json!([msg(7)]),
        200,
        1797200000000,
    );
    let scan = |when| {
        let (m, _, _) = discord::scan_cache_pages(&d, &st).unwrap();
        let (mut ready, _) = discord::resolve(m.into_values().collect(), &st).unwrap();
        let reactions = discord::reaction_rows(&mut ready, &st, when).unwrap();
        st.stage_discord(&ready, &[], &reactions).unwrap();
        st.mark_sent(&ready).unwrap();
        ready
    };
    let first = scan(1797300000000);
    assert_eq!(first[0].reactions[0]["count"], 7);
    std::fs::remove_file(d.join(format!("{fresh}.0"))).unwrap();
    std::fs::remove_file(d.join(format!("{fresh}.1"))).unwrap();
    let second = scan(1797400000000);

    assert_eq!(second.len(), 1);
    assert_eq!(second[0].reactions[0]["count"], 7);
}
#[test]
fn channel_ids_from_the_app_store_are_only_digits() {
    // They reach a root shell. The app's store is not trusted with that.
    let d = tmpdir();
    let row = |id: &str| {
        let data = json!({"id": id, "guild_id": "900", "type": 0});
        ("kv_cache0", "guild_channels", "900", "7", "", data)
    };
    store(&d.join("a"), &[row("7"), row("71;id"), row("$(id)")]);
    let (_, channels) = discord::read_store(&d.join("a")).unwrap();
    let ids: Vec<_> = channels.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["7"]);
}

#[test]
fn multiple_account_stores_refuse_navigation() {
    use android_collector::visit::App;
    let d = tmpdir();
    let cfg = Config::parse(&format!(
        "collector='unused'\nroot='{}'\n[[discord.visit.capture]]\nserver='900'",
        d.display()
    ))
    .unwrap();
    for account in [1, 2] {
        let dir = d.join(format!(
            "data/data/com.discord/files/kv-storage/@account.{account}"
        ));
        fs::create_dir_all(&dir).unwrap();
        store(&dir.join("a"), &[]);
    }
    let st = State::open(&d.join("state.db")).unwrap();
    let mut app = visit::Files { cfg: &cfg, st };
    assert!(app.store().unwrap_err().contains("multiple Discord"));
}

#[test]
fn overlap_proofs_do_not_persist_visible_message_text() {
    let page = Page {
        channel_id: "6".into(),
        query: "limit=25".into(),
        ids: vec![10],
        bodies: vec!["placeholder".into()],
        received_ms: 1,
    };
    let saved = serde_json::to_string(&page).unwrap();
    assert!(!saved.contains("placeholder"));
}

#[test]
fn store_uses_the_envelope_and_channel_instead_of_the_sort_key() {
    let d = tmpdir();
    let st = State::open(&d.join("state.db")).unwrap();
    let db = d.join("kv");
    let row = |id| {
        dmsg(
            id,
            "6",
            &alice_d(),
            "2026-12-17T01:28:38Z",
            "body",
            json!({}),
        )
    };
    store(
        &db,
        &[
            (
                "messages0",
                "messages",
                "900",
                "6",
                "12",
                json!({"channelId":6,"id":"11","message":row("11")}),
            ),
            (
                "messages0",
                "messages",
                "900",
                "6",
                "13",
                json!({"channelId":"6","id":"13","message":row("14")}),
            ),
            (
                "messages0",
                "messages",
                "900",
                "7",
                "15",
                stored(&row("15")),
            ),
        ],
    );
    let (m, stats) = discord::scan_kv(&db, &st).unwrap();
    assert_eq!(m.len(), 1);
    assert_eq!(m.values().next().unwrap().message_id, "11");
    assert_eq!(stats.get("malformed messages"), 2);
}

#[test]
fn the_app_store_alone_resolves_dms_and_servers() {
    let a = alice_d();
    let dm = dmsg(
        "10",
        "700",
        &a,
        "2025-01-01T00:00:00.000000+00:00",
        "dm text",
        Value::Null,
    );
    let srv = dmsg(
        "11",
        "901",
        &a,
        "2025-01-01T00:01:00.000000+00:00",
        "server text",
        json!({"guild_id": "900"}),
    );
    // A DM channel the app never named: stored with no server, so it is still a DM.
    let unnamed = dmsg(
        "12",
        "702",
        &a,
        "2025-01-01T00:02:00.000000+00:00",
        "other dm",
        Value::Null,
    );
    let d = tmpdir();
    let db = d.join("a");
    let message = |guild, m: &Value| {
        let text = |k: &str| m[k].as_str().unwrap().to_string();
        (guild, text("channel_id"), text("id"), stored(m))
    };
    let messages = [
        message("", &dm),
        message("900", &srv),
        message("", &unnamed),
    ];
    let mut rows = vec![
        (
            "kv_cache0",
            "guilds",
            "900",
            "",
            "",
            json!({"id": "900", "name": "Example Club"}),
        ),
        (
            "kv_cache0",
            "guild_channels",
            "900",
            "901",
            "",
            json!({"id": "901", "type": 0, "name": "general", "guild_id": "900"}),
        ),
        (
            "kv_cache0",
            "guild_channels",
            "",
            "700",
            "",
            json!({"id": "700", "type": 1, "name": "", "rawRecipients": [{"id": "1", "username": "alice", "globalName": "Alice"}]}),
        ),
    ];
    for (guild, channel, id, data) in &messages {
        rows.push(("messages0", "messages", guild, channel, id, data.clone()));
    }
    store(&db, &rows);
    let st = State::open(&d.join("s.db")).unwrap();
    let (msgs, stats) = discord::scan_kv(&db, &st).unwrap();
    let (ready, unresolved) = discord::resolve(msgs.into_values().collect(), &st).unwrap();
    let mut got: Vec<_> = ready
        .iter()
        .map(|m| {
            (
                m.message_id.clone(),
                m.chat_id.clone(),
                m.chat_name.clone(),
                m.channel_name.clone(),
                m.source.clone(),
            )
        })
        .collect();
    got.sort();
    let s = |x: &str| x.to_string();
    assert_eq!(
        got,
        vec![
            (s("10"), s("700"), s("Alice"), s("Alice"), s("app-db")),
            (
                s("11"),
                s("900"),
                s("Example Club"),
                s("general"),
                s("app-db")
            ),
            (s("12"), s("702"), s(""), s(""), s("app-db")),
        ]
    );
    assert!(unresolved.is_empty());
    assert_eq!(stats.get("messages"), 3);
}

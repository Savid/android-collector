//! End to end: a fake phone root -> collect -> an in-process OTLP/HTTP receiver. The tests keep
//! the last record of each message version, as an archive's latest view would.

mod common;

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use android_collector::collect;
use android_collector::config::Config;
use android_collector::record::Message;
use android_collector::state::State;
use android_collector::tl::write::Writer;
use android_collector::visit::{App, Files};
use common::*;
use serde_json::{Value, json};

/// One received log record, flattened.
#[derive(Clone, Debug)]
struct Row {
    platform: String,
    account: String,
    time_ms: i64,
    event: String,
    text: String,
    attrs: BTreeMap<String, String>,
}

impl Row {
    fn a(&self, k: &str) -> &str {
        self.attrs.get(k).map(String::as_str).unwrap_or("")
    }
    fn key(&self) -> (String, String, String, String, String) {
        (
            self.platform.clone(),
            self.a("chat.id").into(),
            self.a("channel.id").into(),
            self.a("message.id").into(),
            self.a("message.version").into(),
        )
    }
}

struct Receiver {
    url: String,
    rows: Arc<Mutex<Vec<Row>>>,
    down: Arc<AtomicBool>,
}

fn flatten(body: &Value) -> Vec<Row> {
    let mut out = vec![];
    for rl in body["resourceLogs"].as_array().unwrap() {
        let res: BTreeMap<String, String> = rl["resource"]["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|kv| {
                (
                    kv["key"].as_str().unwrap().to_string(),
                    kv["value"]["stringValue"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        for sl in rl["scopeLogs"].as_array().unwrap() {
            assert_eq!(
                sl["scope"],
                json!({"name": "android-collector", "version": env!("CARGO_PKG_VERSION")})
            );
            for r in sl["logRecords"].as_array().unwrap() {
                out.push(Row {
                    platform: res["service.name"].clone(),
                    account: res.get("chat.account").cloned().unwrap_or_default(),
                    time_ms: r["timeUnixNano"].as_str().unwrap().parse::<i64>().unwrap()
                        / 1_000_000,
                    event: r["eventName"]
                        .as_str()
                        .unwrap()
                        .strip_prefix("chat.")
                        .unwrap()
                        .to_string(),
                    text: r["body"]["stringValue"].as_str().unwrap().to_string(),
                    attrs: r["attributes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|kv| {
                            (
                                kv["key"].as_str().unwrap().to_string(),
                                kv["value"]["stringValue"].as_str().unwrap().to_string(),
                            )
                        })
                        .collect(),
                });
            }
        }
    }
    out
}

/// How a receiver misbehaves.
#[derive(Default)]
struct Quirks {
    /// Answers 413 to a longer body, after reading it.
    limit: Option<usize>,
    /// Answers 413 from the headers alone.
    early: Option<usize>,
    fail_after_first: bool,
    /// Claims this many rejected records in its first answer.
    partial: usize,
    /// Answers a body with this text with this instead.
    refuses: Option<(&'static str, &'static str)>,
}

/// Quotes what it refuses, which must not reach the log.
const BAD_REQUEST: &str = "HTTP/1.1 400 Bad Request\r\nContent-Length: 13\r\n\r\nbad: \"poison\"";
const FAILURE: &str = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n";
/// Takes the other records of the request.
const PARTIAL: &str =
    "HTTP/1.1 200 OK\r\nContent-Length: 43\r\n\r\n{\"partialSuccess\":{\"rejectedLogRecords\":1}}";

fn receiver() -> Receiver {
    receiver_with(Quirks::default())
}

fn limited(limit: usize) -> Receiver {
    receiver_with(Quirks {
        limit: Some(limit),
        ..Default::default()
    })
}

fn receiver_with(mut quirks: Quirks) -> Receiver {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/logs", l.local_addr().unwrap());
    let rows = Arc::new(Mutex::new(vec![]));
    let down = Arc::new(AtomicBool::new(false));
    let (r, dn) = (rows.clone(), down.clone());
    std::thread::spawn(move || {
        'requests: for s in l.incoming() {
            let mut s = s.unwrap();
            let mut buf = vec![];
            let mut chunk = [0u8; 65536];
            let body = loop {
                let n = s.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    if quirks.early.is_some_and(|max| len > max) {
                        s.write_all(b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\n\r\n")
                            .unwrap();
                        continue 'requests;
                    }
                    if buf.len() >= end + 4 + len {
                        break buf[end + 4..end + 4 + len].to_vec();
                    }
                }
                if n == 0 {
                    break vec![];
                }
            };
            if let Some((text, answer)) = quirks.refuses
                && String::from_utf8_lossy(&body).contains(text)
            {
                let _ = s.write_all(answer.as_bytes());
                continue;
            }
            if quirks.limit.is_some_and(|max| body.len() > max) {
                let _ = s.write_all(b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\n\r\n");
                continue;
            }
            if dn.load(Ordering::SeqCst) {
                let _ = s.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\ndown",
                );
                continue;
            }
            let v: Value = serde_json::from_slice(&body).unwrap();
            if quirks.partial != 0 {
                let body =
                    json!({"partialSuccess":{"rejectedLogRecords":quirks.partial.to_string()}})
                        .to_string();
                quirks.partial = 0;
                write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                continue;
            }
            r.lock().unwrap().extend(flatten(&v));
            if quirks.fail_after_first {
                dn.store(true, Ordering::SeqCst);
                quirks.fail_after_first = false;
            }
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
            );
        }
    });
    Receiver { url, rows, down }
}

fn config(url: &str, tmp: &Path, root: &Path, channels: &str) -> Config {
    Config::parse(&format!(
        r#"
collector = "{url}"
state_dir = "{}/state"
root = "{}"
device = "phone"

[telegram]
enabled = true
[discord]
account = "example"
[discord.channels]
{channels}

[signal]
account = "example"
"#,
        tmp.display(),
        root.display()
    ))
    .unwrap()
}

fn collect(cfg: &Config, only: &[&str]) -> (bool, String) {
    let mut out = String::new();
    let only: HashSet<String> = only.iter().map(|s| s.to_string()).collect();
    let ok = collect::run(cfg, &only, false, &mut |s: &str| {
        out.push_str(s);
        out.push('\n');
    })
    .unwrap();
    (ok, out)
}

impl Receiver {
    /// How many records about messages came in.
    fn received(&self, platform: &str) -> usize {
        let rows = self.rows.lock().unwrap();
        let messages = rows.iter().filter(|r| r.event != "health");
        messages.filter(|r| r.platform == platform).count()
    }
}

/// The real program, stopped at the end of the test.
struct Program(std::process::Child);
impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn program(url: &str, state: &Path, root: &Path, sources: &str) -> std::process::Command {
    let path = state.join("collector.toml");
    let text = format!(
        "collector='{url}'\nroot='{}'\nstate_dir='{}/state'\n{sources}\n",
        root.display(),
        state.display()
    );
    std::fs::write(&path, text).unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_android-collector"));
    command.arg("-c").arg(path);
    command
}

fn watch(mut program: std::process::Command) -> Program {
    let program = program.arg("watch").stdout(std::process::Stdio::null());
    Program(program.spawn().unwrap())
}

/// What a dry run would send for Signal.
fn preview_signal(root: &Path) -> Vec<Row> {
    let out = program("unused", root, root, "[signal]\naccount='example'")
        .args(["collect", "--dry-run", "--only", "signal"])
        .output()
        .unwrap();
    assert!(out.status.success());
    flatten(&serde_json::from_slice(&out.stdout).unwrap())
}

/// The process that owns a visit's screen session, with `script` as its harness.
fn visit_guard(
    dir: &Path,
    script: &str,
    stdin: impl Into<std::process::Stdio>,
) -> (Program, UnixStream) {
    use std::os::{fd::OwnedFd, unix::fs::PermissionsExt};
    let harness = dir.join("helper");
    std::fs::write(&harness, script).unwrap();
    std::fs::set_permissions(&harness, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (local, remote) = UnixStream::pair().unwrap();
    let guard = std::process::Command::new(env!("CARGO_BIN_EXE_android-collector"))
        .arg("__visit_guard")
        .arg(harness)
        .arg(dir)
        .arg("{}")
        .stdin(stdin)
        .stdout(OwnedFd::from(remote))
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    (Program(guard), local)
}

/// Rows after merging: the last received per key.
fn merged(rows: &[Row]) -> BTreeMap<(String, String, String, String, String), Row> {
    rows.iter().map(|r| (r.key(), r.clone())).collect()
}

fn counts(rows: &[Row]) -> BTreeMap<String, usize> {
    let mut c = BTreeMap::new();
    for r in merged(rows).values() {
        *c.entry(format!("{}/{}", r.platform, r.a("capture.source")))
            .or_default() += 1;
    }
    c
}

fn one(rows: &[Row], pred: impl Fn(&Row) -> bool) -> Vec<Row> {
    merged(rows).into_values().filter(|r| pred(r)).collect()
}

/// The newest version of a message, as an archive shows it.
fn latest(rows: &[Row], platform: &str, mid: &str) -> Row {
    let mut v = one(rows, |r| r.platform == platform && r.a("message.id") == mid);
    // Content follows message edits. Reaction snapshots have their own clock.
    v.retain(|r| r.event != "reaction");
    v.sort_by_key(|r| r.a("message.version").parse::<i64>().unwrap());
    v.pop().unwrap()
}

#[test]
fn pipeline() {
    let tmp = tmpdir();
    let root = tmp.join("phone");
    build(&root);
    let rx = receiver();
    let rows = || rx.rows.lock().unwrap().clone();

    // 1. First run sends everything except the Discord channel with no known server.
    let cfg = config(&rx.url, &tmp, &root, "");
    let (ok, out) = collect(&cfg, &[]);
    assert!(ok, "{out}");
    let first: BTreeMap<String, usize> = [
        ("discord/http-cache", 9),
        ("signal/export", 8),
        ("telegram/app-db", 8),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    assert_eq!(counts(&rows()), first);
    assert!(out.contains("1 waiting for a server ID"), "{out}");

    // Spot-check the mapping where a plausible bug would show.
    let r = &one(&rows(), |r| {
        r.platform == "telegram" && r.a("message.id") == "50001"
    })[0];
    assert_eq!(
        (
            r.a("chat.id"),
            r.a("chat.name"),
            r.a("channel.id"),
            r.a("author.id"),
            r.a("message.reply_to"),
            r.a("message.version"),
            r.event.as_str()
        ),
        (
            "-1001987654321",
            "Project team",
            "",
            "410000111",
            "50000",
            "1765500400000",
            "edit"
        )
    );
    assert_eq!(
        (
            r.a("message.reactions"),
            r.a("message.attachments"),
            r.account.as_str()
        ),
        (
            r#"[{"count":3,"emoji":"👍"}]"#,
            r#"[{"type":"photo"}]"#,
            "5012345678"
        )
    );
    let r = &one(&rows(), |r| r.a("message.id") == "7002")[0];
    assert_eq!(
        (
            r.a("chat.id"),
            r.a("channel.id"),
            r.a("channel.name"),
            r.a("author.id"),
            r.text.as_str()
        ),
        (
            "-1002100000001",
            "5",
            "Releases",
            "410000111",
            "v1.4.0 is out"
        )
    );
    let r = &one(&rows(), |r| r.a("message.id") == "-210001")[0];
    assert_eq!(
        (
            r.a("chat.id"),
            r.a("chat.name"),
            r.a("author.name"),
            r.text.as_str()
        ),
        ("secret:123456789", "Alice Ng", "Alice Ng", "secret hello")
    );
    let r = &one(&rows(), |r| r.a("message.id") == "1310000000000000801")[0];
    assert_eq!(
        (
            r.time_ms,
            r.a("chat.id"),
            r.a("channel.id"),
            r.a("channel.name")
        ),
        (1765526820000, GUILD, THREAD, "Release planning")
    );
    let r = latest(&rows(), "discord", "1310000000000000003");
    assert_eq!(
        (r.text.as_str(), r.event.as_str()),
        ("hi, fixed typo", "edit")
    );
    let r = latest(&rows(), "signal", &format!("{ALICE_ACI}:1765520100000"));
    assert_eq!(
        (r.text.as_str(), r.event.as_str()),
        ("bring the 60m rope", "edit")
    );
    let r = latest(&rows(), "signal", &format!("{ALICE_ACI}:1765520400000"));
    assert_eq!(r.event, "delete");

    // 2. Running again with nothing new sends nothing.
    let before = rows().len();
    let (ok, out) = collect(&cfg, &[]);
    assert!(ok, "{out}");
    assert_eq!(rows().len(), before);
    assert!(
        out.lines()
            .filter(|l| l.contains("new or changed records sent"))
            .all(|l| l.contains("; 0 of 0 new")),
        "{out}"
    );

    // 3. New data on the phone: a Discord edit, a Telegram message, a newer Signal export
    //    with all old history plus one message, and the orphan channel mapped by hand.
    discord(&root, "hi, fixed typo again");
    edit_discord_again(&root.join(DISCORD));
    let w = Writer {
        s: android_collector::tl::Schema::default_schema(),
    };
    let new_tg = w.obj(&json!({"_": "message", "flags2": 0, "id": 1004, "peer_id": peer_user(ALICE), "date": T0 + 1000, "message": "new since last pull"}));
    telegram(&root, vec![(1004, ALICE, new_tg.clone(), 0, 0, 0)]);
    signal(
        &root,
        &SIGNAL.replace("2026-12-12-10", "2026-12-13-10"),
        vec![
            json!({"chatId": "1", "authorId": "3", "dateSent": "1765600000000", "incoming": {"dateReceived": "1765600000500", "read": true}, "standardMessage": {"text": {"body": "new in the second export"}}}),
        ],
        1765620000000,
    );
    let cfg = config(&rx.url, &tmp, &root, &format!("\"{ORPHAN}\" = \"{GUILD}\""));
    let (ok, out) = collect(&cfg, &[]);
    assert!(ok, "{out}");
    let mut after = first.clone();
    *after.get_mut("discord/http-cache").unwrap() += 2; // the orphan message and the second edit
    *after.get_mut("telegram/app-db").unwrap() += 1;
    *after.get_mut("signal/export").unwrap() += 1;
    assert_eq!(counts(&rows()), after);
    assert_eq!(
        latest(&rows(), "discord", "1310000000000000003").text,
        "hi, fixed typo again"
    );
    let r = &one(&rows(), |r| r.a("message.id") == "1310000000000000201")[0];
    assert_eq!((r.a("chat.id"), r.a("chat.name")), (GUILD, "Project team"));

    // 4. Losing the local state re-sends everything, with the same uids.
    let uids = || -> HashSet<String> {
        let rows = rows();
        rows.iter().map(|r| r.a("log.record.uid").into()).collect()
    };
    let (before, sent) = (uids(), rows().len());
    assert_eq!(before.len(), sent);
    std::fs::remove_dir_all(tmp.join("state")).unwrap();
    let (ok, out) = collect(&cfg, &[]);
    assert!(ok, "{out}");
    assert!(rows().len() > sent);
    assert_eq!(uids().difference(&before).count(), 0);
    assert_eq!(counts(&rows()), after);

    // 5. Collector down: the run fails, and the next run sends what was missed.
    rx.down.store(true, Ordering::SeqCst);
    let m1005 = w.obj(&json!({"_": "message", "flags2": 0, "id": 1005, "peer_id": peer_user(ALICE), "date": T0 + 1100, "message": "sent while collector was down"}));
    telegram(
        &root,
        vec![
            (1005, ALICE, m1005, 0, 0, 0),
            (1004, ALICE, new_tg, 0, 0, 0),
        ],
    );
    let (ok, out) = collect(&cfg, &["telegram"]);
    assert!(!ok);
    assert!(out.contains("will be retried next run"), "{out}");
    rx.down.store(false, Ordering::SeqCst);
    let (ok, out) = collect(&cfg, &["telegram"]);
    assert!(ok, "{out}");
    assert!(out.contains("1 of 1 new or changed records sent"), "{out}");
    assert_eq!(one(&rows(), |r| r.a("message.id") == "1005").len(), 1);
}

/// Rewrite the newest page so message 3 carries a later edited_timestamp.
fn edit_discord_again(cache: &Path) {
    let key = cache_key(&format!("{API}/channels/{CHANNEL}/messages?limit=25"));
    let raw = std::fs::read(cache.join(format!("{key}.1"))).unwrap();
    let mut body = vec![];
    flate2::read::GzDecoder::new(&raw[..])
        .read_to_end(&mut body)
        .unwrap();
    let mut page: Value = serde_json::from_slice(&body).unwrap();
    for m in page.as_array_mut().unwrap() {
        if m["id"] == "1310000000000000003" {
            m["edited_timestamp"] = json!("2025-12-12T09:30:00.000000+00:00");
        }
    }
    std::fs::write(
        cache.join(format!("{key}.1")),
        gzip(page.to_string().as_bytes()),
    )
    .unwrap();
}

#[test]
fn mapping_an_unknown_channel_sends_its_pending_rows() {
    let tmp = tmpdir();
    let root = tmp.join("phone");
    build(&root);
    let rx = receiver();
    let cfg = config(&rx.url, &tmp, &root, "");
    assert!(collect(&cfg, &["discord"]).0);
    let page = cache_key(&format!("{API}/channels/{ORPHAN}/messages?limit=25"));
    for part in ["0", "1"] {
        std::fs::remove_file(root.join(DISCORD).join(format!("{page}.{part}"))).unwrap();
    }
    let cfg = config(&rx.url, &tmp, &root, &format!("\"{ORPHAN}\" = \"{GUILD}\""));
    assert!(collect(&cfg, &["discord"]).0);
    assert_eq!(rx.rows.lock().unwrap().len(), 10);
    let pending = android_collector::state::State::open(&tmp.join("state/state.db"))
        .unwrap()
        .pending()
        .unwrap()
        .len();
    assert_eq!(pending, 0);
}

#[test]
fn discord_outbox_rechecks_scope_and_drains_multiple_batches() {
    let tmp = tmpdir();
    let root = tmp.join("phone");
    let rx = receiver();
    let mut cfg = config(&rx.url, &tmp, &root, "");
    let records: Vec<_> = (0..=collect::BATCH)
        .map(|i| android_collector::record::Message {
            platform: "discord".into(),
            chat_id: GUILD.into(),
            channel_id: CHANNEL.into(),
            message_id: i.to_string(),
            event: "message".into(),
            ..Default::default()
        })
        .collect();
    let st = android_collector::state::State::open(&tmp.join("state/state.db")).unwrap();
    st.stage_discord(&records, &[], &[]).unwrap();
    cfg.discord = Config::parse("collector='unused'\n[[discord.visit.capture]]\nserver='999'")
        .unwrap()
        .discord;
    assert!(collect(&cfg, &["discord"]).0);
    assert!(rx.rows.lock().unwrap().is_empty());
    assert_eq!(st.queued_count().unwrap(), records.len());
    cfg.discord.remove("visit");
    assert!(collect(&cfg, &["discord"]).0);
    assert_eq!(st.queued_count().unwrap(), 0);
    // No source and no work left to retry.
    assert!(!collect(&cfg, &["discord"]).0);
    assert_eq!(rx.rows.lock().unwrap().len(), records.len());
}
fn cache(root: &Path, ids: &[&str], pins: bool) {
    let dest = root.join(DISCORD);
    std::fs::create_dir_all(&dest).unwrap();
    let records = ids
        .iter()
        .map(|m| {
            dmsg(
                m,
                "6",
                &alice_d(),
                "2026-01-01T00:00:00+00:00",
                "content",
                json!({"pinned":pins}),
            )
        })
        .collect::<Vec<_>>();
    okhttp_entry(
        &dest,
        &format!("{API}/channels/6/messages?limit=25"),
        &json!(records),
        200,
        1765500000000,
    );
}

#[test]
fn delete_during_outage_survives_cache_eviction() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "\"6\" = \"900\"");
    cache(&d, &["100", "150", "200"], false);
    rx.down.store(true, Ordering::SeqCst);
    assert!(!collect(&cfg, &["discord"]).0);
    cache(&d, &["100", "200"], false);
    rx.down.store(false, Ordering::SeqCst);
    assert!(collect(&cfg, &["discord"]).0);
    std::fs::remove_dir_all(d.join(DISCORD)).unwrap();
    assert!(!collect(&cfg, &["discord"]).0);
    let events: Vec<_> = rx
        .rows
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.a("message.id") == "150")
        .map(|r| r.event.clone())
        .collect();
    assert_eq!(events, vec!["message", "delete"]);
}

#[test]
fn reverted_pin_replaces_pending_update() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "\"6\" = \"900\"");
    cache(&d, &["100"], false);
    assert!(collect(&cfg, &["discord"]).0);
    rx.down.store(true, Ordering::SeqCst);
    cache(&d, &["100"], true);
    assert!(!collect(&cfg, &["discord"]).0);
    rx.down.store(false, Ordering::SeqCst);
    cache(&d, &["100"], false);
    assert!(collect(&cfg, &["discord"]).0);
    let events: Vec<_> = rx
        .rows
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.a("message.id") == "100")
        .map(|r| r.a("message.pinned").to_string())
        .collect();
    assert_eq!(events.last().unwrap(), "");
}
#[test]
fn delayed_edit_supersedes_text_on_reaction_snapshot() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "\"6\" = \"900\"");
    let dest = d.join(DISCORD);
    std::fs::create_dir_all(&dest).unwrap();
    let step = |txt: &str, kw: Value| {
        let records = vec![dmsg(
            "100",
            "6",
            &alice_d(),
            "2026-01-01T00:00:00+00:00",
            txt,
            kw,
        )];
        okhttp_entry(
            &dest,
            &format!("{API}/channels/6/messages?limit=25"),
            &json!(records),
            200,
            1765500000000,
        );
        assert!(collect(&cfg, &["discord"]).0);
    };
    step("old", json!({}));
    step(
        "old",
        json!({"reactions":[{"emoji":{"name":"yes"},"count":1}]}),
    );
    step(
        "corrected",
        json!({"edited_timestamp":"2026-02-01T00:00:00+00:00","reactions":[{"emoji":{"name":"yes"},"count":3}]}),
    );
    assert!(collect(&cfg, &["discord"]).0);
    let rows = rx.rows.lock().unwrap();
    let reactions: Vec<_> = rows.iter().filter(|r| r.event == "reaction").collect();
    assert_eq!(reactions.len(), 2);
    assert!(reactions[1].a("message.version") > reactions[0].a("message.version"));
    assert_eq!(
        reactions[1].a("message.reactions"),
        r#"[{"count":3,"emoji":"yes"}]"#
    );
    assert_eq!(latest(&rows, "discord", "100").text, "corrected");
}

#[test]
fn thread_deletion_matches_captured_parent() {
    let d = tmpdir();
    let rx = receiver();
    let mut cfg = config(&rx.url, &d, &d, "\"6\" = \"900\"");
    cfg.discord.insert(
        "visit".into(),
        Config::parse(
            "collector='unused'\n[[discord.visit.capture]]\nserver='900'\nchannels=['5']",
        )
        .unwrap()
        .discord
        .remove("visit")
        .unwrap(),
    );
    let st = State::open(&d.join("state/state.db")).unwrap();
    st.learn_thread("6", "5").unwrap();
    st.commit().unwrap();
    cache(&d, &["100", "150", "200"], false);
    assert!(collect(&cfg, &["discord"]).0);
    cache(&d, &["100", "200"], false);
    assert!(collect(&cfg, &["discord"]).0);
    let events: Vec<_> = rx
        .rows
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.a("message.id") == "150")
        .map(|r| r.event.clone())
        .collect();
    assert_eq!(events, vec!["message", "delete"]);
}

#[test]
fn watcher_retries_queued_messages_without_source_folders() {
    let d = tmpdir();
    let rx = receiver();
    let st = State::open(&d.join("state/state.db")).unwrap();
    let mut m = Message::new(
        "discord",
        "1".into(),
        "123".into(),
        1000,
        1000,
        "http-cache",
    );
    m.channel_id = "30".into();
    st.stage_discord(&[m], &[], &[]).unwrap();
    let _worker = watch(program(&rx.url, &d, &d, "[discord]\nenabled=true"));
    wait_until("queued message sent", || rx.received("discord") == 1);
}

#[test]
fn a_single_oversized_record_cannot_block_neighbors() {
    let d = tmpdir();
    let rx = limited(10_000);
    let cfg = config(&rx.url, &d, &d, "");
    let st = State::open(&d.join("state/state.db")).unwrap();
    let mut rows: Vec<_> = (1..=3)
        .map(|i| {
            let mut m = Message::new("discord", "900".into(), i.to_string(), 100, 100, "app-db");
            m.channel_id = "6".into();
            m
        })
        .collect();
    rows[1].text = "x".repeat(20_000);
    st.stage_discord(&rows, &[], &[]).unwrap();
    assert!(!collect(&cfg, &["discord"]).0);
    assert_eq!(rx.rows.lock().unwrap().len(), 2);
    assert_eq!(st.queued_count().unwrap(), 1);
    assert!(st.deferred().unwrap().contains(&rows[1].key()));
    rows[1].text = "corrected".into();
    st.stage_discord(&rows[1..2], &[], &[]).unwrap();
    assert!(st.deferred().unwrap().is_empty());
    assert!(collect(&cfg, &["discord"]).0);
    assert_eq!(rx.rows.lock().unwrap().len(), 3);
    assert_eq!(st.queued_count().unwrap(), 0);
}

#[test]
fn guild_with_matching_id_is_not_a_dm_even_on_retry() {
    let d = tmpdir();
    let rx = receiver();
    let mut cfg = config(&rx.url, &d, &d, "");
    cfg.discord = Config::parse(
        "collector='unused'\n[discord]\ndms=true\n[[discord.visit.capture]]\nserver='999'",
    )
    .unwrap()
    .discord;
    let st = State::open(&d.join("state/state.db")).unwrap();
    st.learn_channel("6", "6", "", "guild").unwrap();
    st.learn_channel("7", "", "", "dm").unwrap();
    let msg = |c: &str| Message {
        platform: "discord".into(),
        chat_id: c.into(),
        channel_id: c.into(),
        message_id: c.into(),
        event: "message".into(),
        ..Default::default()
    };
    st.stage_discord(&[msg("6"), msg("7"), msg("8")], &[], &[])
        .unwrap();
    cache(&d, &["10"], false);
    assert!(collect(&cfg, &["discord"]).0);
    let rows = rx.rows.lock().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].a("channel.id"), "7");
    assert_eq!(st.queued_count().unwrap(), 2);
    assert!(st.high("6").unwrap().is_none());
}

#[test]
fn failed_snapshot_cannot_prove_a_deletion_or_complete_a_run() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "\"6\"=\"900\"");
    cache(&d, &["7", "8", "9"], false);
    assert!(collect(&cfg, &["discord"]).0);
    let st = State::open(&d.join("state/state.db")).unwrap();
    st.set_mark("last-run:discord", "123").unwrap();
    let db = d.join("data/data/com.discord/files/kv-storage/@account.1/a");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    cache(&d, &["7", "9", "10"], false);
    for data in [&b"corrupt snapshot"[..], &b""[..]] {
        std::fs::write(&db, data).unwrap();
        assert!(!collect(&cfg, &["discord"]).0);
        assert_eq!(st.high("6").unwrap(), Some(9));
        assert_eq!(st.mark("last-run:discord").unwrap().as_deref(), Some("123"));
        assert!(!rx.rows.lock().unwrap().iter().any(|r| r.event == "delete"));
    }
}

#[test]
fn early_413_does_not_strand_following_records() {
    let d = tmpdir();
    let rx = receiver_with(Quirks {
        early: Some(200_000),
        ..Default::default()
    });
    let cfg = config(&rx.url, &d, &d, "");
    let st = State::open(&d.join("state/state.db")).unwrap();
    let rows: Vec<_> = (0..90)
        .map(|i| Message {
            platform: "discord".into(),
            chat_id: "900".into(),
            channel_id: "6".into(),
            message_id: i.to_string(),
            event: "message".into(),
            text: "a".repeat(if i == 45 { 4 * 1024 * 1024 } else { 8192 }),
            ..Default::default()
        })
        .collect();
    st.stage_discord(&rows, &[], &[]).unwrap();
    let (ok, log) = collect(&cfg, &["discord"]);
    assert!(!ok);
    assert_eq!(rx.rows.lock().unwrap().len(), 89, "{log}");
    assert!(st.deferred().unwrap().contains(&rows[45].key()));
    assert_eq!(st.queued_count().unwrap(), 1);
}

#[test]
fn telegram_outage_eviction_and_scope_on_retry() {
    let d = tmpdir();
    let root = d.join("phone");
    telegram(&root, vec![]);
    let rx = receiver();
    let mut cfg = config(&rx.url, &d, &root, "");
    let scope = |chats: &str| {
        Config::parse(&format!("collector='unused'\n[telegram.visit]\n{chats}"))
            .unwrap()
            .telegram
    };
    cfg.telegram = scope("");
    rx.down.store(true, Ordering::SeqCst);
    assert!(!collect(&cfg, &["telegram"]).0);
    let st = State::open(&d.join("state/state.db")).unwrap();
    let pending = st.telegram_count().unwrap();
    assert!(pending > 1);
    assert_eq!(st.queued_count().unwrap(), 0);
    assert!(
        st.telegram_queued(0, 100, false, false)
            .unwrap()
            .iter()
            .all(|(_, m)| !m.chat_id.starts_with("secret:"))
    );
    std::fs::remove_dir_all(&root).unwrap();
    cfg.telegram = scope(&format!("chats=['{ALICE}']"));
    rx.down.store(false, Ordering::SeqCst);
    assert!(collect(&cfg, &["telegram"]).0);
    assert!(st.telegram_count().unwrap() > 0 && st.telegram_count().unwrap() < pending);
    assert!(
        rx.rows
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.a("chat.id") == ALICE.to_string())
    );
    cfg.telegram = scope("");
    assert!(collect(&cfg, &["telegram"]).0);
    assert_eq!(st.telegram_count().unwrap(), 0);
    assert_eq!(rx.rows.lock().unwrap().len(), pending);
}

#[test]
fn manual_light_overrides_the_usb_timeout_preference() {
    use android_collector::visit::{Device, Phone, Visitor};
    let d = tmpdir();
    let mut cfg = config("unused", &d, &d, "");
    std::fs::create_dir_all(&cfg.state_dir).unwrap();
    for (settings, dark, allowed) in [
        ("", true, false),
        ("use_timeout_on_usb=true", false, false),
        ("use_timeout_on_usb=true", true, true),
    ] {
        cfg.screen = Config::parse(&format!(
            "collector='x'\n[screen]\nlock_file='/screen.lock'\nharness='/ui'\n{settings}\n[screen.policy]\ndark={dark}\nlight='/light'"
        )).unwrap().screen;
        let phone = Device::from_config(&cfg, Visitor::Discord).unwrap();
        assert_eq!(phone.use_timeout_on_usb(), allowed);
        std::fs::write(d.join("light"), "").unwrap();
        assert!(!phone.use_timeout_on_usb());
        std::fs::remove_file(d.join("light")).unwrap();
    }
}

#[test]
fn visitors_share_one_screen_lock() {
    let d = tmpdir();
    let mut cfg = config("unused", &d, &d, "");
    cfg.screen = Config::parse(
        "collector='x'\n[screen]\nlock_file='/screen.lock'\nharness='/ui'\npolicy={}",
    )
    .unwrap()
    .screen;
    let intent = std::fs::File::create(d.join("screen.lock.intent")).unwrap();
    intent.try_lock_shared().unwrap();
    assert!(android_collector::visit::screen_lock(&cfg).is_err());
    // A parallel test can fork with a copy of this descriptor before exec.
    intent.unlock().unwrap();
    drop(intent);
    std::fs::create_dir_all(&cfg.state_dir).unwrap();
    let lock = android_collector::visit::Device::from_config(
        &cfg,
        android_collector::visit::Visitor::Signal,
    )
    .unwrap();
    let owner = || std::fs::read_to_string(cfg.state_dir.join("screen-owner")).unwrap();
    assert_eq!(owner(), format!("{} Signal\n", std::process::id()));
    assert!(
        android_collector::visit::Device::from_config(
            &cfg,
            android_collector::visit::Visitor::Discord
        )
        .is_err()
    );
    assert_eq!(owner(), format!("{} Signal\n", std::process::id()));
    assert!(android_collector::visit::screen_lock(&cfg).is_err());
    drop(lock);
    assert!(android_collector::visit::screen_lock(&cfg).is_ok());
}

fn private_signal(url: &str, root: &Path, d: &Path) -> Config {
    Config::parse(&format!("collector='{url}'\nroot='{}'\nstate_dir='{}/state'\n[screen]\nlock_file='/s'\nharness='/ui'\npolicy={{}}\n[signal]\nenabled=true\n[signal.visit]\nevery_minutes=15",root.display(),d.display())).unwrap()
}

#[test]
fn private_signal_exports_require_success_and_survive_offline_cleanup() {
    let d = tmpdir();
    let root = d.join("phone");
    let rx = receiver();
    let path = "data/data/dev.savid.signalinbox/no_backup/signal-export-2026-12-18-12-00-03";
    let dir = root.join(path);
    let cfg = private_signal(&rx.url, &root, &d);
    let items = || {
        vec![
            json!({"chatId":"1","authorId":"3","dateSent":"1765529900000","expiresInMs":"30000","standardMessage":{"text":{"body":"ephemeral"}}}),
            json!({"chatId":"1","authorId":"3","dateSent":"1765529900001","viewOnceMessage":{},"standardMessage":{"text":{"body":"once"}}}),
            json!({"chatId":"1","authorId":"3","dateSent":"1765529900002","standardMessage":{"text":{"body":"edited"}},"revisions":[{"dateSent":"1765529800001","expireStartDate":"10","standardMessage":{"text":{"body":"expires"}}}]}),
        ]
    };
    signal(&root, path, items(), 1765530000000);
    let manual = "data/media/0/Download/signal-export-unchanged";
    signal(&root, manual, vec![], 1765530000000);
    let st = State::open(&cfg.state_dir.join("state.db")).unwrap();
    assert!(collect(&cfg, &["signal"]).0);
    assert!(dir.exists());
    assert_eq!(st.signal_count().unwrap(), 0);
    assert!(rx.rows.lock().unwrap().is_empty());
    std::fs::write(dir.join(".complete"), "").unwrap();
    rx.down.store(true, Ordering::SeqCst);
    assert!(!collect(&cfg, &["signal"]).0);
    assert!(!dir.exists());
    assert!(root.join(manual).join("main.jsonl").is_file());
    assert_eq!(st.signal_count().unwrap(), 8);
    // A second native export while the receiver is down keeps the original deletion identity.
    signal(&root, path, items(), 1765530050000);
    std::fs::write(dir.join(".complete"), "").unwrap();
    assert!(!collect(&cfg, &["signal"]).0);
    assert_eq!(st.signal_count().unwrap(), 8);
    rx.down.store(false, Ordering::SeqCst);
    assert!(collect(&cfg, &["signal"]).0);
    assert_eq!(st.signal_count().unwrap(), 0);
    assert_eq!(rx.rows.lock().unwrap().len(), 8);
    signal(&root, path, items(), 1765530100000);
    std::fs::write(dir.join(".complete"), "").unwrap();
    assert!(collect(&cfg, &["signal"]).0);
    assert_eq!(rx.rows.lock().unwrap().len(), 8);
    assert!(!dir.exists());
}

#[test]
fn an_export_gives_disappearing_messages_only_on_request() {
    for keep in [false, true] {
        let d = tmpdir();
        let rx = receiver();
        let mut cfg = config(&rx.url, &d, &d, "");
        cfg.signal
            .insert("keep_self_destructing".into(), keep.into());
        let items = vec![
            json!({"chatId":"1","authorId":"3","dateSent":"1765529900000","expiresInMs":"30000","standardMessage":{"text":{"body":"timed"}}}),
            json!({"chatId":"1","authorId":"3","dateSent":"1765529900001","expiresInMs":"30000","viewOnceMessage":{}}),
        ];
        signal(
            &d,
            "data/media/0/Download/signal-export-timed",
            items,
            1765530000000,
        );
        assert!(collect(&cfg, &["signal"]).0);
        let timed = |r: &Row| r.a("message.id").contains(":17655299");
        let rows = rx.rows.lock().unwrap();
        let texts: Vec<_> = rows
            .iter()
            .filter(|r| timed(r))
            .map(|r| r.text.as_str())
            .collect();
        assert_eq!(texts, if keep { vec!["timed"] } else { vec![] });
    }
}

#[test]
fn a_signal_restriction_cancels_all_queued_versions_and_survives_restart() {
    for private_first in [false, true] {
        let d = tmpdir();
        let rx = receiver();
        let cfg = config(&rx.url, &d, &d, "");
        let dir = "data/media/0/Download/signal-export-privacy";
        let original = json!({"chatId":"1","authorId":"3","dateSent":"1765529800001",
            "standardMessage":{"text":{"body":"protected-original"}}});
        let edited = json!({"chatId":"1","authorId":"3","dateSent":"1765529900002",
            "standardMessage":{"text":{"body":"protected-edit"}},"revisions":[original]});
        let mut restricted = edited.clone();
        restricted["revisions"][0]["expiresInMs"] = json!("60000");
        rx.down.store(true, Ordering::SeqCst);
        for private in [private_first, !private_first] {
            let item = if private { &restricted } else { &edited };
            signal(
                &d,
                dir,
                vec![item.clone()],
                1765530000000 + i64::from(private),
            );
            collect(&cfg, &["signal"]);
        }
        std::fs::remove_file(d.join(dir).join("main.jsonl")).unwrap();
        rx.down.store(false, Ordering::SeqCst);
        collect(&cfg, &["signal"]);
        let rows = rx.rows.lock().unwrap();
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|r| !r.text.starts_with("protected-")));
        assert_eq!(
            State::open(&cfg.state_dir.join("state.db"))
                .unwrap()
                .signal_count()
                .unwrap(),
            0
        );
    }
}

#[test]
fn a_deleted_edit_in_an_export_names_the_first_message() {
    for by in ["remoteDeletedMessage", "adminDeletedMessage"] {
        let d = tmpdir();
        let rx = receiver();
        let cfg = config(&rx.url, &d, &d, "");
        let dir = "data/media/0/Download/signal-export-deleted";
        let text = |sent: &str| {
            json!({"chatId":"1","authorId":"3","dateSent":sent,
            "standardMessage":{"text":{"body":"soon gone"}}})
        };
        let mut edited = text("1765529900002");
        edited["revisions"] = json!([text("1765529800001")]);
        signal(&d, dir, vec![edited], 1765530000000);
        assert!(collect(&cfg, &["signal"]).0);
        // Signal then has only the last revision's time.
        let gone = json!({"chatId":"1","authorId":"3","dateSent":"1765529900002",
        by:{}});
        signal(&d, dir, vec![gone], 1765530100000);
        assert!(collect(&cfg, &["signal"]).0);
        let rows = rx.rows.lock().unwrap();
        let ids = |event: &str| -> Vec<_> {
            let of = |r: &&Row| r.event == event && r.a("message.id").contains(":17655298");
            rows.iter().filter(of).map(|r| r.a("message.id")).collect()
        };
        let (edits, deletes) = (ids("edit"), ids("delete"));
        assert!(
            !deletes.is_empty() && edits == deletes,
            "{edits:?} {deletes:?}"
        );
    }
}

#[test]
fn signal_rejects_ambiguous_expiry_and_incomplete_revision_chains() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "");
    let item = |i| {
        json!({"chatId":"1","authorId":"3","dateSent":1765529800000_i64+i,
        "standardMessage":{"text":{"body":"protected"}}})
    };
    let mut fractional = item(1_i64);
    fractional["expiresInMs"] = json!(0.5);
    let mut boolean = item(2);
    boolean["expireStartDate"] = json!(false);
    let unsupported = json!({"chatId":"1","authorId":"3","dateSent":"1765529900002",
        "updateMessage":{},"revisions":[item(3)]});
    signal(
        &d,
        "data/media/0/Download/signal-export-ambiguous",
        vec![fractional, boolean, unsupported],
        1765530000000,
    );
    assert!(collect(&cfg, &["signal"]).0);
    let rows = rx.rows.lock().unwrap();
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| r.text != "protected"));
}

#[test]
fn a_malformed_private_signal_export_is_kept_and_blocks_new_ones() {
    let d = tmpdir();
    let root = d.join("phone");
    let path = "data/data/dev.savid.signalinbox/no_backup/signal-export-2026-12-18-12-00-03";
    let dir = root.join(path);
    let cfg = private_signal("unused", &root, &d);
    let st = State::open(&cfg.state_dir.join("state.db")).unwrap();
    signal(&root, path, vec![], 1765530200000);
    std::fs::write(dir.join(".complete"), "").unwrap();
    let previous = st.mark("signal-exported").unwrap();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("main.jsonl"))
        .unwrap();
    use std::io::Write as _;
    writeln!(
        file,
        "\n{}",
        json!({"chatItem":{"chatId":"999999","authorId":"3","dateSent":"123","standardMessage":{}}})
    )
    .unwrap();
    assert!(!collect(&cfg, &["signal"]).0);
    assert!(dir.exists());
    assert_eq!(previous, st.mark("signal-exported").unwrap());
    assert!(
        android_collector::signal_visit::run(
            &cfg,
            false,
            &android_collector::signal_visit::Auth::Nobody
        )
        .is_err()
    );
    assert!(!d.join("s").exists());
    signal(
        &root,
        path,
        vec![json!({"chatId":"1","authorId":"999","dateSent":"123","standardMessage":{}})],
        1765530200000,
    );
    assert!(!collect(&cfg, &["signal"]).0);
    assert!(dir.join(".complete").is_file());
    assert_eq!(st.signal_count().unwrap(), 0);
    std::fs::write(dir.join("main.jsonl"), b"{bad").unwrap();
    assert!(!collect(&cfg, &["signal"]).0);
    assert!(dir.exists());
}

#[test]
fn visit_guard_retains_lease_until_private_session_stops_on_disconnect() {
    let dir = tmpdir();
    let lease = std::fs::File::create(dir.join("lock")).unwrap();
    lease.try_lock().unwrap();
    let contender = std::fs::File::open(dir.join("lock")).unwrap();
    let script = r#"#!/bin/sh
if [ "$4" = stop ]; then
  touch "$2/stopping"
  i=0
  while [ ! -f "$2/proceed" ] && [ $i -lt 2000 ]; do sleep .01; i=$((i+1)); done
  touch "$2/stopped"
else
  echo '{"code":0}'
fi
"#;
    let (mut guard, mut channel) = visit_guard(&dir, script, lease);
    channel.write_all(b"{\"cmd\":\"look\"}\n").unwrap();
    drop(channel);
    wait_until("stop request", || dir.join("stopping").exists());
    assert!(contender.try_lock().is_err());
    std::fs::write(dir.join("proceed"), "").unwrap();
    assert!(guard.0.wait().unwrap().success());
    assert!(dir.join("stopped").exists());
    contender.try_lock().unwrap();
}

#[test]
fn missing_sources_do_not_advance_freshness() {
    let d = tmpdir();
    let cfg = config("http://127.0.0.1:1", &d, &d, "");
    let st = State::open(&d.join("state/state.db")).unwrap();
    collect(&cfg, &["signal"]);
    assert!(st.mark("last-run:signal").unwrap().is_none());
    st.set_mark("last-run:discord", "123").unwrap();
    let (ok, log) = collect(&cfg, &["discord"]);
    assert!(!ok && log.contains("no readable source"));
    // Server names alone are no messages.
    std::fs::create_dir_all(d.join(DISCORD)).unwrap();
    let guilds = format!("{API}/users/@me/guilds");
    okhttp_entry(&d.join(DISCORD), &guilds, &json!([]), 200, 1765500000222);
    assert!(!collect(&cfg, &["discord"]).0);
    assert_eq!(st.mark("last-run:discord").unwrap().as_deref(), Some("123"));
}
#[test]
fn an_export_stands_in_for_a_database_that_cannot_be_read() {
    let d = tmpdir();
    let rx = receiver();
    let mut cfg = config(&rx.url, &d, &d, "");
    cfg.signal.insert("db".into(), true.into());
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as i64;
    let recent = json!({"chatId":"1","authorId":"3","dateSent":(now - 1000).to_string(),
        "standardMessage":{"text":{"body":"recent"}}});
    let dir = "data/media/0/Download/signal-export-fallback";
    signal(&d, dir, vec![recent], now);
    let (ok, log) = collect(&cfg, &["signal"]);
    assert!(!ok && log.contains("signal: database: not found"), "{log}");
    // Nothing from before `days_back`, which is the rest of it.
    let texts: Vec<_> = rx
        .rows
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.text.clone())
        .collect();
    assert_eq!(texts, ["recent"]);
    let st = State::open(&d.join("state/state.db")).unwrap();
    assert!(st.mark("last-run:signal").unwrap().is_none());
    assert!(st.mark("signal-read").unwrap().is_none());
}

#[test]
fn cache_eviction_during_an_outage_loses_neither_rows_nor_page_evidence() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "\"6\"=\"900\"");
    let st = State::open(&d.join("state/state.db")).unwrap();
    st.set_high("6", 7).unwrap();
    cache(&d, &["7", "8", "9"], false);
    rx.down.store(true, Ordering::SeqCst);
    assert!(!collect(&cfg, &["discord"]).0);
    assert_eq!(st.high("6").unwrap(), Some(7));
    std::fs::remove_dir_all(d.join(DISCORD)).unwrap();
    rx.down.store(false, Ordering::SeqCst);
    assert!(collect(&cfg, &["discord"]).0);
    assert_eq!(st.high("6").unwrap(), Some(9));
    assert_eq!(rx.rows.lock().unwrap().len(), 3);
}

fn db_with_msg(d: &Path, msg: Value) {
    let data = json!({"id":"8","channelId":"6","message":msg}).to_string();
    db_with(d, [&[8u8][..], data.as_bytes()].concat());
}

fn db_with(d: &Path, bytes: Vec<u8>) {
    let db = d.join("data/data/com.discord/files/kv-storage/@account.1/a");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute_batch("CREATE TABLE messages0(b,c,d,data)")
        .unwrap();
    conn.execute("INSERT INTO messages0 VALUES ('900','6','8',?)", [bytes])
        .unwrap();
}

fn channel_message(i: &str, extra: Value) -> Value {
    dmsg(i, "6", &alice_d(), "2026-01-01T00:00:00Z", "content", extra)
}

#[test]
fn a_damaged_store_row_cannot_publish_a_message_or_prove_a_delete() {
    for damaged in [
        [
            &[8u8][..],
            json!({"id":"8","channelId":"6","message":channel_message("8", json!({"id":null}))})
                .to_string()
                .as_bytes(),
        ]
        .concat(),
        vec![8, 1],
    ] {
        let d = tmpdir();
        let rx = receiver();
        let cfg = config(&rx.url, &d, &d, "\"6\"=\"900\"");
        cache(&d, &["7", "8", "9"], false);
        assert!(collect(&cfg, &["discord"]).0);
        db_with(&d, damaged);
        cache(&d, &["7", "9"], false);
        collect(&cfg, &["discord"]);
        let rows = rx.rows.lock().unwrap();
        assert_eq!(rows.len(), 3);
        assert!(!rows.iter().any(|r| r.event == "delete"));
    }
}

#[test]
fn a_deferred_first_message_sets_the_anchor_after_eviction() {
    let d = tmpdir();
    let rx = limited(5000);
    let cfg = config(&rx.url, &d, &d, "\"6\"=\"900\"");
    let st = State::open(&d.join("state/state.db")).unwrap();
    cache(&d, &["100", "101"], false);
    okhttp_entry(
        &d.join(DISCORD),
        &format!("{API}/channels/6/messages?around=8"),
        &json!([channel_message("8", json!({"content":"y".repeat(12000)}))]),
        200,
        1765500000222,
    );
    assert!(!collect(&cfg, &["discord"]).0);
    std::fs::remove_dir_all(d.join(DISCORD)).unwrap();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "\"6\"=\"900\"");
    let db = rusqlite::Connection::open(d.join("state/state.db")).unwrap();
    db.execute("UPDATE discord_oversize SET retry_at=0", [])
        .unwrap();
    assert!(collect(&cfg, &["discord"]).0);
    assert_eq!(st.high("6").unwrap(), Some(8));
}

#[test]
fn later_edit_keeps_known_reactions_after_rescan() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "\"6\"=\"900\"");
    std::fs::create_dir_all(d.join(DISCORD)).unwrap();
    db_with_msg(
        &d,
        channel_message("8", json!({"edited_timestamp":"2026-01-02T00:00:00Z"})),
    );
    okhttp_entry(
        &d.join(DISCORD),
        &format!("{API}/channels/6/messages?around=8"),
        &json!([channel_message(
            "8",
            json!({"reactions":[{"count":7,"emoji":{"name":"x"}}]})
        )]),
        200,
        1767322000222,
    );
    assert!(collect(&cfg, &["discord"]).0);
    assert!(collect(&cfg, &["discord"]).0);
    let rows = rx.rows.lock().unwrap();

    assert_eq!(rows.len(), 2);
    let latest = rows
        .iter()
        .max_by_key(|r| r.a("message.version").parse::<u64>().unwrap())
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(latest.a("message.reactions")).unwrap_or_default(),
        json!([{"count":7,"emoji":"x"}])
    );
}

#[test]
fn a_deferred_middle_message_preserves_the_later_overlap() {
    let d = tmpdir();
    let rx = limited(5000);
    let cfg = config(&rx.url, &d, &d, "\"6\"=\"900\"");
    let st = State::open(&d.join("state/state.db")).unwrap();
    st.set_high("6", 7).unwrap();
    cache(&d, &["9", "10"], false);
    okhttp_entry(
        &d.join(DISCORD),
        &format!("{API}/channels/6/messages?around=8"),
        &json!([
            channel_message("7", json!({})),
            channel_message("8", json!({"content":"y".repeat(12000)})),
            channel_message("9", json!({}))
        ]),
        200,
        1765500000222,
    );
    assert!(!collect(&cfg, &["discord"]).0);
    std::fs::remove_dir_all(d.join(DISCORD)).unwrap();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "\"6\"=\"900\"");
    let db = rusqlite::Connection::open(d.join("state/state.db")).unwrap();
    db.execute("UPDATE discord_oversize SET retry_at=0", [])
        .unwrap();
    assert!(collect(&cfg, &["discord"]).0);
    assert_eq!(st.high("6").unwrap(), Some(10));
}

#[test]
fn a_deferred_tail_preserves_an_already_delivered_bridge() {
    let d = tmpdir();
    let rx = limited(5000);
    let cfg = config(&rx.url, &d, &d, "\"6\"=\"900\"");
    let st = State::open(&d.join("state/state.db")).unwrap();
    cache(&d, &["7", "8", "9"], false);
    assert!(collect(&cfg, &["discord"]).0);
    // Simulate a prior passive delivery without a verified overlap.
    let db = rusqlite::Connection::open(d.join("state/state.db")).unwrap();
    db.execute("UPDATE discord_visit SET high='7' WHERE channel_id='6'", [])
        .unwrap();
    okhttp_entry(
        &d.join(DISCORD),
        &format!("{API}/channels/6/messages?around=10"),
        &json!([
            channel_message("9", json!({})),
            channel_message("10", json!({"content":"y".repeat(12000)}))
        ]),
        200,
        1765500000223,
    );
    assert!(!collect(&cfg, &["discord"]).0);
    assert_eq!(st.high("6").unwrap(), Some(7));
    assert_eq!(st.queued_count().unwrap(), 1);
    std::fs::remove_dir_all(d.join(DISCORD)).unwrap();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "\"6\"=\"900\"");
    db.execute("UPDATE discord_oversize SET retry_at=0", [])
        .unwrap();
    assert!(collect(&cfg, &["discord"]).0);
    assert_eq!(st.high("6").unwrap(), Some(10));
}

#[test]
fn a_second_batch_failure_does_not_skip_the_oldest_page() {
    let d = tmpdir();
    let rx = receiver_with(Quirks {
        fail_after_first: true,
        ..Default::default()
    });
    let cfg = config(&rx.url, &d, &d, "\"6\"=\"900\"");
    let st = State::open(&d.join("state/state.db")).unwrap();
    std::fs::create_dir_all(d.join(DISCORD)).unwrap();
    for start in (100..600).step_by(50) {
        let messages = (start..(start + 50))
            .rev()
            .map(|i| channel_message(&format!("{i}"), json!({})))
            .collect::<Vec<_>>();
        okhttp_entry(
            &d.join(DISCORD),
            &format!("{API}/channels/6/messages?before={}", start + 50),
            &json!(messages),
            200,
            1765500000000 + start,
        );
    }
    okhttp_entry(
        &d.join(DISCORD),
        &format!("{API}/channels/6/messages?before=9"),
        &json!([channel_message("8", json!({}))]),
        200,
        1765500000900,
    );
    assert!(!collect(&cfg, &["discord"]).0);
    rx.down.store(false, Ordering::SeqCst);
    assert!(collect(&cfg, &["discord"]).0);
    assert_eq!(st.high("6").unwrap(), Some(8));
}

#[test]
fn a_telegram_scan_in_progress_defers_a_visit() {
    let dir = tmpdir();
    let cfg = Config::parse(&format!(
        "collector='unused'\nroot='{}'\nstate_dir='{}/state'\n[telegram.visit]\n",
        dir.display(),
        dir.display()
    ))
    .unwrap();
    std::fs::create_dir_all(&cfg.state_dir).unwrap();
    let guard = std::fs::File::create(cfg.state_dir.join("telegram-scan.lock")).unwrap();
    guard.lock().unwrap();
    let error = android_collector::telegram_visit::run(&cfg, false).unwrap_err();
    assert!(error.contains("collection in progress"), "{error}");
}

#[test]
fn watcher_replays_deferred_telegram_without_blocking_other_sources() {
    let dir = tmpdir();
    let root = dir.join("phone");
    build(&root);
    let rx = receiver();
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let visit = std::fs::File::create(dir.join("state/telegram-scan.lock")).unwrap();
    visit.lock().unwrap();
    let _worker = watch(program(&rx.url, &dir, &root, "[telegram]\n[discord]"));
    wait_until("unrelated source", || rx.received("discord") > 0);
    assert_eq!(rx.received("telegram"), 0, "scan raced the visit");
    visit.unlock().unwrap();
    // No second inotify event. A deferred scan still has to run.
    wait_until("deferred Telegram scan", || rx.received("telegram") > 0);
}

#[test]
fn a_signal_item_without_a_usable_time_does_not_hold_back_the_others() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "");
    let item = |sent: &str| json!({"chatId":"1","authorId":"3","dateSent":sent,"standardMessage":{"text":{"body":"bad"}}});
    let mut edited = item("5");
    edited["revisions"] = json!([item("0")]);
    let bad = vec![item("0"), item("99999999999999999999"), edited];
    signal(&d, SIGNAL, bad.clone(), 1765530000000);
    let (ok, log) = collect(&cfg, &["signal"]);
    assert!(ok && log.contains("3 items without a usable time"), "{log}");
    let rows = rx.rows.lock().unwrap();
    assert!(rows.len() == 8 && rows.iter().all(|r| r.text != "bad"));

    // If that is all there is, the format changed. Do not call the export done.
    let path = d.join(SIGNAL).join("main.jsonl");
    let frames = std::fs::read_to_string(&path).unwrap();
    let mut frames: Vec<_> = frames.lines().filter(|l| !l.contains("chatItem")).collect();
    let bad = json!({"chatItem": bad[0]}).to_string();
    frames.push(&bad);
    std::fs::write(&path, frames.join("\n")).unwrap();
    assert!(!collect(&cfg, &["signal"]).0);
}

#[test]
fn the_watcher_says_how_each_source_is_doing() {
    let d = tmpdir();
    let rx = receiver();
    telegram(&d, vec![]);
    cache(&d, &["7"], false);
    let _worker = watch(program(
        &rx.url,
        &d,
        &d,
        "[telegram]\nenabled=true\n[discord.channels]\n'6'='900'",
    ));
    let health = || -> Vec<Row> {
        let rows = rx.rows.lock().unwrap();
        let all = rows.iter().filter(|r| r.event == "health");
        all.cloned().collect()
    };
    wait_until("health records", || !health().is_empty());
    let rows = health();
    assert_eq!(rows.len(), 2);
    for (platform, unread) in [("discord", "0"), ("telegram", "1")] {
        let row = rows.iter().find(|r| r.platform == platform).unwrap();
        assert_eq!(row.a("health.unread"), unread);
        assert_eq!(row.a("health.queued"), "0");
        assert!(!row.a("health.last_new").is_empty() && !row.a("health.last_run").is_empty());
    }
}

#[test]
fn signal_manual_export_can_grow_after_a_valid_frame() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "");
    signal(&d, SIGNAL, vec![], 1765530000000);
    let path = d.join(SIGNAL).join("main.jsonl");
    let full = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, full.lines().next().unwrap()).unwrap();
    assert!(collect(&cfg, &["signal"]).0);
    assert!(rx.rows.lock().unwrap().is_empty());
    std::fs::write(&path, &full).unwrap();
    assert!(collect(&cfg, &["signal"]).0);
    assert_eq!(rx.rows.lock().unwrap().len(), 8);
    assert!(collect(&cfg, &["signal"]).1.contains("read 0 paths"));
    assert_eq!(rx.rows.lock().unwrap().len(), 8);
}

#[test]
fn invalid_filters_cannot_expand_collection() {
    let d = tmpdir();
    discord(&d, "hi");
    let path = d.join("collector.toml");
    let base = format!(
        "collector='unused'\nroot='{}'\nstate_dir='{}/state'\n",
        d.display(),
        d.display()
    );
    assert!(Config::parse(&format!("{base}[signal]\nenable=false")).is_err());
    std::fs::write(&path, format!("{base}[discord]\nenabled=true")).unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_android-collector"))
            .arg("-c")
            .arg(&path)
            .args(args)
            .output()
            .unwrap()
    };
    for flags in [
        &["collect", "--only"][..],
        &["collect", "--only", ""],
        &["collect", "--only="],
        &["collect", "--only", "discord,typo"],
        &["collect", "--only", "discord,"],
        &["collect", "--only", "discord", "--only=telegram"],
        &["collect", "--dryrun"],
        &["visit", "--plna"],
        &["signal-visit", "--pin"],
        &["watch", "--revision"],
    ] {
        let out = run(flags);
        assert_eq!(out.status.code(), Some(2), "{flags:?}");
        assert!(out.stdout.is_empty());
    }
    assert!(!d.join("state").exists());
    let out = run(&["collect", "--dry-run", "--only=telegram"]);
    assert!(out.status.success() && out.stdout.is_empty());
    let out = run(&["collect", "--only", "discord", "--dry-run"]);
    assert!(out.status.success() && !out.stdout.is_empty());
}

#[test]
fn expiry_still_restricts_queued_telegram_when_peer_identity_disappears() {
    let d = tmpdir();
    let root = d.join("phone");
    telegram(&root, vec![]);
    let rx = receiver();
    let cfg = config(&rx.url, &d, &root, "");
    rx.down.store(true, Ordering::SeqCst);
    assert!(!collect(&cfg, &["telegram"]).0);
    let st = State::open(&cfg.state_dir.join("state.db")).unwrap();
    let queued = |keep| {
        st.telegram_queued(0, 100, keep, false)
            .unwrap()
            .into_iter()
            .filter(|(_, m)| matches!(m.message_id.as_str(), "300" | "7002"))
            .count()
    };
    assert_eq!(queued(false), 2);
    let db = rusqlite::Connection::open(root.join(TG).join("cache4.db")).unwrap();
    db.execute_batch(
        "DELETE FROM chats; DELETE FROM messages_topics;
        UPDATE messages_v2 SET data=NULL, is_channel=NULL, ttl=30 WHERE mid IN (300,7002);",
    )
    .unwrap();
    drop(db);
    rx.down.store(false, Ordering::SeqCst);
    assert!(collect(&cfg, &["telegram"]).0);
    assert_eq!(queued(false), 0);
    assert_eq!(queued(true), 2);
    assert!(
        !rx.rows
            .lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r.a("message.id"), "300" | "7002"))
    );
}

#[test]
fn watcher_collects_what_discord_writes_to_its_cache() {
    let d = tmpdir();
    let rx = receiver();
    cache(&d, &["7"], false);
    let _worker = watch(program(&rx.url, &d, &d, "[discord.channels]\n'6'='900'"));
    wait_until("startup scan", || rx.received("discord") == 1);
    // From here on only a file event can start a scan.
    cache(&d, &["7", "8"], false);
    wait_until("changed cache", || rx.received("discord") == 2);
}

#[test]
fn expiry_survives_eviction_of_only_the_topic_copy() {
    let d = tmpdir();
    let root = d.join("phone");
    telegram(&root, vec![]);
    let rx = receiver();
    let cfg = config(&rx.url, &d, &root, "");
    rx.down.store(true, Ordering::SeqCst);
    assert!(!collect(&cfg, &["telegram"]).0);
    let st = State::open(&cfg.state_dir.join("state.db")).unwrap();
    let update = |sql: &str| {
        let db = rusqlite::Connection::open(root.join(TG).join("cache4.db")).unwrap();
        assert_eq!(db.execute(sql, []).unwrap(), 1);
    };
    update("UPDATE messages_topics SET ttl=30 WHERE mid=7002");
    rx.down.store(false, Ordering::SeqCst);
    assert!(collect(&cfg, &["telegram"]).0);
    assert_eq!(st.telegram_count().unwrap(), 1);
    // A row withheld for good must not look like stalled delivery.
    assert!(st.mark("last-run:telegram").unwrap().is_some());
    let before = rx.received("telegram");
    update("DELETE FROM messages_topics WHERE mid=7002");
    assert!(collect(&cfg, &["telegram"]).0);
    assert!(
        !rx.rows
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.a("message.id") == "7002")
    );
    assert!(st.telegram_queued(0, 100, false, false).unwrap().is_empty());
    // Nor may a retry without the app's files let it out.
    std::fs::remove_dir_all(&root).unwrap();
    assert!(collect(&cfg, &["telegram"]).0);
    assert_eq!(st.telegram_count().unwrap(), 1);
    assert_eq!(rx.received("telegram"), before);
}

#[test]
fn failed_stop_retains_the_screen_while_the_private_daemon_is_live() {
    let d = tmpdir();
    let lease = std::fs::File::create(d.join("screen")).unwrap();
    lease.lock().unwrap();
    let contender = std::fs::File::open(d.join("screen")).unwrap();
    let daemon = std::fs::File::create(d.join("sock.lock")).unwrap();
    daemon.lock().unwrap();
    let script = "#!/bin/sh\ntouch \"$2/stopping\"\nexit 1\n";
    let (mut guard, channel) = visit_guard(&d, script, lease);
    drop(channel);
    wait_until("stop request", || d.join("stopping").exists());
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(contender.try_lock().is_err());
    daemon.unlock().unwrap();
    assert!(!guard.0.wait().unwrap().success());
    contender.try_lock().unwrap();
}

#[test]
fn older_signal_export_filling_in_late_cannot_override_a_newer_snapshot() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "");
    let early = "data/media/0/Download/signal-export-early";
    let late = "data/media/0/Download/signal-export-late";
    let item = |body: &str, stamp: &str| json!({"chatId":"1","authorId":"3","dateSent":stamp,"standardMessage":{"text":{"body":body}}});
    signal(&d, early, vec![], 1765530000000);
    let path = d.join(early).join("main.jsonl");
    std::fs::write(&path, r#"{"backupTimeMs":"1765530000000"}"#).unwrap();
    signal(&d, late, vec![item("new", "1765529000000")], 1765530001000);
    rx.down.store(true, Ordering::SeqCst);
    assert!(!collect(&cfg, &["signal"]).0);
    signal(
        &d,
        early,
        vec![
            item("old", "1765529000000"),
            item("additional", "1765528900000"),
        ],
        1765530000000,
    );
    let rows = preview_signal(&d);
    assert!(rows.iter().any(|r| r.text == "additional"));
    assert!(!rows.iter().any(|r| r.text == "old"));
    rx.down.store(false, Ordering::SeqCst);
    assert!(collect(&cfg, &["signal"]).0);
    signal(
        &d,
        early,
        vec![item("old again", "1765529000000")],
        1765530000000,
    );
    assert!(collect(&cfg, &["signal"]).0);
    let rows = rx.rows.lock().unwrap();
    assert!(rows.iter().any(|r| r.text == "additional"));
    assert!(rows.iter().any(|r| r.text == "new"));
    assert!(!rows.iter().any(|r| r.text.starts_with("old")));
}

#[test]
fn a_row_seen_with_a_timer_stays_withheld_after_the_timer_row_is_gone() {
    let d = tmpdir();
    telegram(&d, vec![]);
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "");
    let db = rusqlite::Connection::open(d.join(TG).join("cache4.db")).unwrap();
    db.execute("UPDATE messages_topics SET ttl=30 WHERE mid=7002", [])
        .unwrap();
    assert!(collect(&cfg, &["telegram"]).0);
    db.execute("DELETE FROM messages_topics WHERE mid=7002", [])
        .unwrap();
    assert!(collect(&cfg, &["telegram"]).0);
    assert!(
        !rx.rows
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.a("message.id") == "7002")
    );
}

/// The number before `what` in the line a source logs.
fn logged(out: &str, source: &str, what: &str) -> usize {
    let line = out
        .lines()
        .find(|l| l.starts_with(source) && l.contains("records sent"))
        .unwrap();
    let mut words: Vec<&str> = line.split([' ', ':', ',', ';']).collect();
    words.retain(|w| !w.is_empty());
    let what: Vec<&str> = what.split(' ').collect();
    let at = words.windows(what.len()).position(|w| w == what);
    at.map_or(0, |i| words[i - 1].parse().unwrap())
}

#[test]
fn only_changed_telegram_messages_are_read_again() {
    let d = tmpdir();
    telegram(&d, vec![]);
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "");
    let db = rusqlite::Connection::open(d.join(TG).join("cache4.db")).unwrap();
    let run = || {
        let (ok, out) = collect(&cfg, &["telegram"]);
        assert!(ok, "{out}");
        logged(&out, "telegram", "messages")
    };
    let sql = |s: &str| assert!(db.execute(s, []).unwrap() > 0, "{s}");
    let all = run();
    let again = run(); // those with a timer or something unreadable
    assert!(again < all / 2, "{again} of {all}");
    sql("UPDATE messages_v2 SET data=(SELECT data FROM messages_v2 WHERE mid=1002) WHERE mid=1001");
    assert_eq!(run(), again + 1);
    assert_eq!(run(), again);
    // A name is part of every message.
    sql("UPDATE users SET data=(SELECT data FROM users WHERE name='' LIMIT 1 OFFSET 1)");
    assert_eq!(run(), all);
    assert_eq!(run(), again);
    // A failed scan may have missed anything.
    sql("UPDATE messages_topics SET topic_id='bad' WHERE mid=7002");
    assert!(!collect(&cfg, &["telegram"]).0);
    sql("UPDATE messages_topics SET topic_id=7001 WHERE mid=7002");
    assert_eq!(run(), all);
    // A new state has seen nothing.
    std::fs::remove_dir_all(d.join("state")).unwrap();
    assert_eq!(run(), all);
}

#[test]
fn only_changed_discord_channels_are_read_again() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "");
    let message = |id: &str, channel: &str, text: &str| {
        let m = dmsg(
            id,
            channel,
            &alice_d(),
            "2026-01-01T00:00:00Z",
            text,
            json!({}),
        );
        let data = json!({"id": id, "channelId": channel, "message": m}).to_string();
        [&[8u8][..], data.as_bytes()].concat()
    };
    // The page of channel 6 lacks message 2, which only the store has.
    cache(&d, &["1", "3"], false);
    db_with(&d, message("2", "6", "two"));
    let db = d.join("data/data/com.discord/files/kv-storage/@account.1/a");
    let db = rusqlite::Connection::open(db).unwrap();
    db.execute(
        "INSERT INTO messages0 VALUES('900','7','9',?)",
        [message("9", "7", "nine")],
    )
    .unwrap();
    db.execute_batch("CREATE TABLE kv_cache0(a,b,c,data)")
        .unwrap();
    // Channels read, or None for all, and messages read from the store.
    let run = || {
        let (ok, out) = collect(&cfg, &["discord"]);
        assert!(ok, "{out}");
        let partial = out.contains("partial scan");
        let channels = partial.then(|| logged(&out, "discord", "changed channels"));
        (channels, logged(&out, "discord", "app-db messages"))
    };
    assert_eq!(run(), (None, 2));
    assert_eq!(rx.received("discord"), 4);
    assert_eq!(run(), (Some(0), 0));

    db.execute(
        "UPDATE messages0 SET data=? WHERE c='7'",
        [message("9", "7", "nine again")],
    )
    .unwrap();
    assert_eq!(run(), (Some(1), 1));
    assert_eq!(rx.received("discord"), 5);
    // Without its row, the page says that message 2 is gone.
    db.execute("DELETE FROM messages0 WHERE c='6'", []).unwrap();
    assert_eq!(run(), (Some(1), 0));
    assert_eq!(
        latest(&rx.rows.lock().unwrap(), "discord", "2").event,
        "delete"
    );

    // A name can matter to every channel.
    let name = [&[8u8][..], br#"{"id":"7","type":0,"name":"new"}"#].concat();
    let kind = &b"\x07guild_channels"[..];
    db.execute(
        "INSERT INTO kv_cache0 VALUES(?,'900','7',?)",
        rusqlite::params![kind, name],
    )
    .unwrap();
    assert_eq!(run(), (None, 1));
    assert_eq!(run(), (Some(0), 0));
    let named = latest(&rx.rows.lock().unwrap(), "discord", "9");
    assert_eq!(named.a("channel.name"), "new");

    // An outage costs no full scans, but one follows it.
    rx.down.store(true, Ordering::SeqCst);
    db.execute(
        "UPDATE messages0 SET data=? WHERE c='7'",
        [message("9", "7", "during the outage")],
    )
    .unwrap();
    for changed in [1, 0] {
        let (ok, out) = collect(&cfg, &["discord"]);
        assert!(!ok);
        assert_eq!(logged(&out, "discord", "changed channels"), changed);
    }
    rx.down.store(false, Ordering::SeqCst);
    assert_eq!(run(), (Some(0), 0));
    assert_eq!(run(), (None, 1));
    assert_eq!(
        latest(&rx.rows.lock().unwrap(), "discord", "9").text,
        "during the outage"
    );
}

#[test]
fn a_changed_page_is_read_again_and_no_other() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "");
    db_with_msg(&d, channel_message("8", json!({"content": "eight"})));
    let page = |channel: &str, ids: &[&str], text: &str| {
        let m = |id: &&str| {
            let text = format!("{text} {id}");
            dmsg(
                id,
                channel,
                &alice_d(),
                "2026-01-01T00:00:00Z",
                &text,
                json!({"guild_id": "900"}),
            )
        };
        let url = format!("{API}/channels/{channel}/messages?limit=25");
        let body = json!(ids.iter().map(m).collect::<Vec<_>>());
        okhttp_entry(&d.join(DISCORD), &url, &body, 200, 1765500000000);
        d.join(DISCORD).join(cache_key(&url))
    };
    let run = || {
        let (ok, out) = collect(&cfg, &["discord"]);
        assert!(ok, "{out}");
        let partial = out.contains("partial scan");
        let channels = partial.then(|| logged(&out, "discord", "changed channels"));
        (channels, logged(&out, "discord", "http-cache messages"))
    };
    std::fs::create_dir_all(d.join(DISCORD)).unwrap();
    page("5", &["1", "2", "3"], "a");
    let other = page("7", &["4", "5"], "Q");
    assert_eq!(run(), (None, 5));
    assert_eq!(run(), (Some(0), 0));
    // A visit gets the pages of its channel, changed or not.
    let st = State::open(&d.join("state/state.db")).unwrap();
    let pages = Files { cfg: &cfg, st }.collect("5").unwrap();
    assert_eq!(pages.len(), 1);
    // The page fetched again lacks a message.
    page("5", &["1", "3"], "a");
    assert_eq!(run(), (Some(1), 2));
    assert_eq!(
        latest(&rx.rows.lock().unwrap(), "discord", "2").event,
        "delete"
    );
    // New files with the times and lengths of the old ones, as OkHttp replaces them.
    let parts = ["0", "1"].map(|p| other.with_extension(p));
    let looks = |p: &PathBuf| {
        let m = std::fs::metadata(p).unwrap();
        (m.len(), m.modified().unwrap())
    };
    let before = parts.each_ref().map(looks);
    for (i, p) in parts.iter().enumerate() {
        std::fs::rename(p, d.join(format!("old{i}"))).unwrap();
    }
    let text = ["X", "K", "W", "J", "Y", "V", "B"]
        .into_iter()
        .find(|text| {
            page("7", &["4", "5"], text);
            parts
                .iter()
                .zip(&before)
                .all(|(p, (len, _))| looks(p).0 == *len)
        });
    for (p, (_, time)) in parts.iter().zip(&before) {
        let file = std::fs::File::options().write(true).open(p).unwrap();
        file.set_modified(*time).unwrap();
    }
    assert_eq!(parts.each_ref().map(looks), before);
    assert_eq!(run(), (Some(1), 2));
    assert_eq!(
        latest(&rx.rows.lock().unwrap(), "discord", "4").text,
        format!("{} 4", text.unwrap())
    );
    // An evicted page proves nothing, and neither does a cleared cache.
    let sent = rx.received("discord");
    parts.iter().for_each(|p| std::fs::remove_file(p).unwrap());
    assert_eq!(run(), (Some(1), 0));
    std::fs::remove_dir_all(d.join(DISCORD)).unwrap();
    assert_eq!(run(), (Some(1), 0));
    assert_eq!(run(), (Some(0), 0));
    assert_eq!(rx.received("discord"), sent);
}

#[test]
fn a_discord_message_replaced_between_scans_is_still_collected() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "");
    let text = |id: &str| channel_message(id, json!({"content": format!("number {id}")}));
    let row = |id: &str| {
        let data = json!({"id": id, "channelId": "6", "message": text(id)}).to_string();
        [&[8u8][..], data.as_bytes()].concat()
    };
    db_with(&d, row("1"));
    let db = d.join("data/data/com.discord/files/kv-storage/@account.1/a");
    let db = rusqlite::Connection::open(db).unwrap();
    db.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
        .unwrap();
    // The app keeps only the newest message of a channel that nobody opens.
    let arrive = |ids: &[&str]| {
        for id in ids {
            db.execute("UPDATE messages0 SET data=?", [row(id)])
                .unwrap();
        }
    };
    // Also what came while the collector was not running.
    arrive(&["2", "3"]);
    assert!(collect(&cfg, &["discord"]).0);
    assert_eq!(rx.received("discord"), 3);
    arrive(&["4", "5", "6"]);
    let (ok, out) = collect(&cfg, &["discord"]);
    assert!(ok && out.contains("2 replaced messages"), "{out}");
    assert_eq!(rx.received("discord"), 6);
    assert!(collect(&cfg, &["discord"]).0);
    assert_eq!(rx.received("discord"), 6);
}

#[test]
fn a_failed_scan_blocks_even_a_later_queue_only_retry() {
    let d = tmpdir();
    let root = d.join("phone");
    telegram(&root, vec![]);
    let rx = receiver();
    let cfg = config(&rx.url, &d, &root, "");
    rx.down.store(true, Ordering::SeqCst);
    assert!(!collect(&cfg, &["telegram"]).0);
    let db = rusqlite::Connection::open(root.join(TG).join("cache4.db")).unwrap();
    db.execute(
        "UPDATE messages_topics SET topic_id='bad',ttl=30 WHERE mid=7002",
        [],
    )
    .unwrap();
    rx.down.store(false, Ordering::SeqCst);
    assert!(!collect(&cfg, &["telegram"]).0);
    assert!(rx.rows.lock().unwrap().is_empty());
    let hidden = d.join("hidden");
    std::fs::rename(&root, &hidden).unwrap();
    assert!(!collect(&cfg, &["telegram"]).0);
    assert!(rx.rows.lock().unwrap().is_empty());
    std::fs::rename(&hidden, &root).unwrap();
    db.execute("DELETE FROM messages_topics WHERE mid=7002", [])
        .unwrap();
    assert!(collect(&cfg, &["telegram"]).0);
    let rows = rx.rows.lock().unwrap();
    assert!(!rows.is_empty() && !rows.iter().any(|r| r.a("message.id") == "7002"));
}

#[test]
fn an_impossible_ack_count_stops_delivery_without_deferral() {
    let d = tmpdir();
    let rx = receiver_with(Quirks {
        partial: collect::BATCH + 1,
        ..Default::default()
    });
    let cfg = config(&rx.url, &d, &d, "");
    let st = State::open(&cfg.state_dir.join("state.db")).unwrap();
    let rows: Vec<_> = (0..=collect::BATCH)
        .map(|i| Message::new("discord", "900".into(), i.to_string(), 100, 100, "app-db"))
        .collect();
    st.stage_discord(&rows, &[], &[]).unwrap();
    let (ok, log) = collect(&cfg, &["discord"]);
    assert!(!ok && log.contains("invalid OTLP acknowledgement"), "{log}");
    assert!(rx.rows.lock().unwrap().is_empty());
    collect(&cfg, &["discord"]);
    assert_eq!(rx.rows.lock().unwrap().len(), rows.len());
}

#[test]
fn a_dead_guard_cannot_leave_a_delayed_request() {
    let dir = tmpdir();
    let script = r#"#!/bin/sh
[ "$6" = request ] || exit 0
echo $$ >"$2/pid.new"
mv "$2/pid.new" "$2/pid"
exec sleep 60
"#;
    let (mut guard, mut channel) = visit_guard(&dir, script, std::process::Stdio::null());
    channel.write_all(b"{}\n").unwrap();
    wait_until("request started", || dir.join("pid").exists());
    guard.0.kill().unwrap();
    let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
    // Reaped by whoever adopted it, so a zombie counts as gone.
    wait_until("request ended", || {
        std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
            .map_or(true, |stat| stat.contains(") Z "))
    });
}

#[test]
fn a_signal_preview_resolves_overlapping_groups_without_changing_state() {
    let d = tmpdir();
    let item = |n: i64| json!({"chatId":"2","authorId":"3","dateSent":(1765519000000i64+n).to_string(),"standardMessage":{"text":{"body":format!("group-row-{n}")}}});
    for i in 1..=2 {
        let folder = format!("data/media/0/Download/signal-export-{i}");
        signal(&d, &folder, vec![item(i), item(i + 1)], 1765530000000 + i);
        let path = d.join(folder).join("main.jsonl");
        let data = std::fs::read_to_string(&path).unwrap();
        let kept = data
            .lines()
            .filter(|l| !l.contains("chatItem") || l.contains("group-row-"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(path, kept + "\n").unwrap();
    }
    let rows = preview_signal(&d);
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r.a("chat.id") == rows[0].a("chat.id")));
    let st = State::open(&d.join("state/state.db")).unwrap();
    assert_eq!(st.signal_count().unwrap(), 0);
    let rx = receiver();
    assert!(collect(&config(&rx.url, &d, &d, ""), &["signal"]).0);
    assert_eq!(rx.rows.lock().unwrap().len(), 3);
}

#[test]
fn a_formatted_telegram_post_arrives_as_text() {
    let d = tmpdir();
    let plain = |t: &str| json!({"_": "textPlain", "text": t});
    let post = Writer {
        s: android_collector::tl::Schema::default_schema(),
    }
    .obj(&json!({"_": "message", "flags2": 0, "id": 1004, "peer_id": peer_user(ALICE), "date": T0, "message": "",
        "rich_message": {"_": "richMessage", "photos": [], "documents": [], "blocks": [
            {"_": "pageBlockTitle", "text": plain("Title")},
            {"_": "pageBlockParagraph", "text": {"_": "textConcat", "texts": [
                plain("a "),
                {"_": "textBold", "text": plain("bold")},
                {"_": "textUrl", "text": plain(" link"), "url": "https://example.org", "webpage_id": 0}]}},
            {"_": "pageBlockList", "items": [
                {"_": "pageListItemText", "text": plain("one")},
                {"_": "pageListItemText", "text": plain("two")}]}]}}));
    telegram(&d, vec![(1004, ALICE, post, 0, 0, 0)]);
    let rx = receiver();
    assert!(collect(&config(&rx.url, &d, &d, ""), &["telegram"]).0);
    let rows = rx.rows.lock().unwrap();
    let row = rows.iter().find(|r| r.a("message.id") == "1004").unwrap();
    assert_eq!(row.text, "Title\na bold link\none\ntwo");
}

#[test]
fn a_group_is_never_filed_under_a_chat_sharing_a_message_id() {
    let d = tmpdir();
    let st = State::open(&d.join("state.db")).unwrap();
    let row = |chat: &str, id: &str| Message::new("signal", chat.into(), id.into(), 1, 1, "export");
    st.mark_sent(&[
        row("alice", "alice:1"),
        row("group:a", "alice:1"),
        row("group:b", "alice:1"),
        row("group:b", "bob:2"),
    ])
    .unwrap();
    let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let best = st.group_of(&ids(&["alice:1", "bob:2"])).unwrap();
    assert_eq!(best.as_deref(), Some("group:b"));
    st.mark_sent(&[row("carol", "carol:3")]).unwrap();
    assert_eq!(st.group_of(&ids(&["carol:3"])).unwrap(), None);
}

#[test]
fn a_staging_failure_cannot_erase_an_observed_timer() {
    let d = tmpdir();
    telegram(&d, vec![]);
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "");
    rx.down.store(true, Ordering::SeqCst);
    assert!(!collect(&cfg, &["telegram"]).0);
    let db = rusqlite::Connection::open(d.join(TG).join("cache4.db")).unwrap();
    db.execute("UPDATE messages_topics SET ttl=30 WHERE mid=7002", [])
        .unwrap();
    // Something to stage next to it.
    db.execute(
        "UPDATE messages_v2 SET data=(SELECT data FROM messages_v2 WHERE mid=1002) WHERE mid=1001",
        [],
    )
    .unwrap();
    let ledger = rusqlite::Connection::open(cfg.state_dir.join("state.db")).unwrap();
    ledger.execute_batch("CREATE TRIGGER fail_stage BEFORE INSERT ON telegram_outbox BEGIN SELECT RAISE(ABORT,'interrupted stage'); END;").unwrap();
    let err = collect::run(
        &cfg,
        &HashSet::from(["telegram".into()]),
        false,
        &mut |_| {},
    )
    .unwrap_err();
    assert!(err.contains("interrupted stage"));
    ledger.execute_batch("DROP TRIGGER fail_stage;").unwrap();
    db.execute("DELETE FROM messages_topics WHERE mid=7002", [])
        .unwrap();
    rx.down.store(false, Ordering::SeqCst);
    assert!(collect(&cfg, &["telegram"]).0);
    let rows = rx.rows.lock().unwrap();
    assert!(!rows.is_empty() && !rows.iter().any(|r| r.a("message.id") == "7002"));
}

#[test]
fn refused_records_do_not_hold_back_the_others() {
    let answers = [BAD_REQUEST, FAILURE, PARTIAL];
    for (n, answer) in answers
        .map(|a| (1, a))
        .into_iter()
        .chain([(40, BAD_REQUEST)])
    {
        let d = tmpdir();
        let rx = receiver_with(Quirks {
            refuses: Some(("poison", answer)),
            ..Default::default()
        });
        let cfg = config(&rx.url, &d, &d, "");
        let path = d.join("state/state.db");
        let rows: Vec<_> = (0..n + 11)
            .map(|i| {
                let id = i.to_string();
                let mut m = Message::new("discord", "900".into(), id, 100, 100, "app-db");
                if i < n {
                    m.text = "poison".into();
                }
                m
            })
            .collect();
        let st = State::open(&path).unwrap();
        st.stage_discord(&rows, &[], &[]).unwrap();
        // Many of them take several runs, each with a new process.
        // By the next one, those refused are due again and the receiver was left alone enough.
        let db = rusqlite::Connection::open(&path).unwrap();
        for _ in 0..=n / 16 {
            db.execute("UPDATE discord_oversize SET retry_at=1", [])
                .unwrap();
            st.set_mark("receiver", "0 0").unwrap();
            let (ok, log) = collect(&cfg, &["discord"]);
            assert!(!ok && !log.contains("poison"), "{log}");
        }
        assert_eq!(rx.received("discord"), 11, "{answer}");
        assert_eq!(st.queued_count().unwrap(), n);

        // They are tried again after half an hour.
        let wait = "SELECT max(retry_at)-unixepoch() FROM discord_oversize";
        let wait: i64 = db.query_row(wait, [], |r| r.get(0)).unwrap();
        assert!((1..=1800).contains(&wait));
    }
}

#[test]
fn a_receiver_that_stays_down_is_left_alone_for_a_while() {
    let d = tmpdir();
    let rx = receiver();
    let cfg = config(&rx.url, &d, &d, "");
    let st = State::open(&d.join("state/state.db")).unwrap();
    let stage = |id: &str| {
        let mut row = Message::new("discord", "900".into(), id.into(), 100, 100, "app-db");
        // Two are too large for one request, which says nothing about the receiver.
        row.text = "x".repeat(600 << 10);
        st.stage_discord(&[row], &[], &[]).unwrap();
    };
    stage("1");
    stage("2");
    rx.down.store(true, Ordering::SeqCst);
    for _ in 0..3 {
        assert!(!collect(&cfg, &["discord"]).0);
    }
    rx.down.store(false, Ordering::SeqCst);
    stage("3");
    assert!(!collect(&cfg, &["discord"]).0);
    assert_eq!((rx.received("discord"), st.queued_count().unwrap()), (0, 3));

    let mark = st.mark("receiver").unwrap().unwrap();
    let (failures, until) = mark.split_once(' ').unwrap();
    let rest = until.parse::<i64>().unwrap() - android_collector::state::now();
    assert!(failures == "3" && (1..=30).contains(&rest), "{mark}");
    st.set_mark("receiver", "3 1").unwrap();
    assert!(collect(&cfg, &["discord"]).0);
    assert_eq!((rx.received("discord"), st.queued_count().unwrap()), (3, 0));
    assert_eq!(st.mark("receiver").unwrap().as_deref(), Some("0 0"));
}

#[test]
fn a_receiver_that_refuses_everything_is_left_alone_too() {
    let d = tmpdir();
    let rx = receiver_with(Quirks {
        refuses: Some(("resourceLogs", FAILURE)),
        ..Default::default()
    });
    let cfg = config(&rx.url, &d, &d, "");
    let st = State::open(&d.join("state/state.db")).unwrap();
    let rows: Vec<_> = (0..60)
        .map(|id| Message::new("discord", "900".into(), id.to_string(), 100, 100, "app-db"))
        .collect();
    st.stage_discord(&rows, &[], &[]).unwrap();
    for failures in 1..=3 {
        assert!(!collect(&cfg, &["discord"]).0);
        let mark = st.mark("receiver").unwrap().unwrap();
        assert!(mark.starts_with(&format!("{failures} ")), "{mark}");
    }
    // Now it rests, so another run asks nothing of it.
    let resting = st.mark("receiver").unwrap();
    assert!(!collect(&cfg, &["discord"]).0);
    assert_eq!(st.mark("receiver").unwrap(), resting);
}

#[test]
fn records_queued_for_a_channel_skipped_since_are_dropped() {
    let d = tmpdir();
    let rx = receiver();
    let mut cfg = config(&rx.url, &d, &d, "");
    cfg.discord = Config::parse("collector='unused'\n[discord.visit]\nskip=['7']")
        .unwrap()
        .discord;
    let st = State::open(&d.join("state/state.db")).unwrap();
    let rows = ["7", "8"].map(|channel| {
        let mut m = Message::new("discord", "900".into(), channel.into(), 100, 100, "app-db");
        m.channel_id = channel.into();
        m
    });
    st.stage_discord(&rows, &[], &[]).unwrap();
    assert!(collect(&cfg, &["discord"]).0);
    assert_eq!(st.queued_count().unwrap(), 0);
    let sent = rx.rows.lock().unwrap();
    assert_eq!((sent.len(), sent[0].a("channel.id")), (1, "8"));
}

#[test]
fn a_receiver_that_refuses_everything_is_not_asked_about_each_record() {
    let d = tmpdir();
    let rx = receiver_with(Quirks {
        refuses: Some(("resourceLogs", BAD_REQUEST)),
        ..Default::default()
    });
    let cfg = config(&rx.url, &d, &d, "");
    let st = State::open(&d.join("state/state.db")).unwrap();
    let rows: Vec<_> = (0..100)
        .map(|i| Message::new("discord", "900".into(), i.to_string(), 100, 100, "app-db"))
        .collect();
    st.stage_discord(&rows, &[], &[]).unwrap();
    assert!(!collect(&cfg, &["discord"]).0);
    assert_eq!(st.queued_count().unwrap(), 100);
    assert_eq!(st.deferred().unwrap().len(), 16);
}

#[test]
fn the_apps_test_record_is_like_a_real_one() {
    let (tmp, server) = (tmpdir(), receiver());
    let mut command = program(&server.url, &tmp, &tmp, "");
    let text = std::fs::read(tmp.join("collector.toml")).unwrap();
    let form = json!({"revision": android_collector::sha256(text), "collector": server.url,
        "device": "phone", "enabled": [false, false, false]});
    let mut child = command
        .args(["settings", "test"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(form.to_string().as_bytes()).unwrap();
    drop(input);
    assert!(child.wait().unwrap().success());
    let rows = server.rows.lock().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].event.as_str(), rows[0].platform.as_str()),
        ("test", "collector")
    );
    let uid = rows[0].a("log.record.uid");
    assert!(
        uid.len() == 64 && uid.bytes().all(|b| b.is_ascii_hexdigit()),
        "{uid}"
    );
}

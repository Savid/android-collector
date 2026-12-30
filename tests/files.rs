//! Files from messages, against one in-process server that plays the link's host, the file
//! store and the log receiver.

mod common;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

use android_collector::config::Config;
use android_collector::files::{self, File};
use android_collector::record::Message;
use android_collector::state::State;
use common::tmpdir;
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Default)]
struct Seen {
    objects: BTreeMap<String, Vec<u8>>,
    /// (event name, attributes) of each accepted record.
    records: Vec<(String, BTreeMap<String, String>)>,
    requests: Vec<String>,
    /// What the store answers instead of storing.
    refusal: Option<u16>,
    /// The log receiver refuses a batch that contains this.
    refused_record: Option<&'static str>,
}

fn serve() -> (String, Arc<Mutex<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Seen::default()));
    let shared = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            let mut lines = vec![];
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                lines.push(line.trim().to_owned());
            }
            let header = |name: &str| {
                let start = format!("{name}: ");
                let all = lines.iter().find_map(|l| l.strip_prefix(start.as_str()));
                all.unwrap_or("").to_owned()
            };
            let mut body = vec![0; header("Content-Length").parse().unwrap_or(0)];
            stream.read_exact(&mut body).unwrap();
            let mut target = lines[0].split(' ');
            let (method, path) = (target.next().unwrap(), target.next().unwrap());
            let mut seen = shared.lock().unwrap();
            seen.requests.push(format!("{method} {path}"));
            let (status, answer) = match (method, path.split('?').next().unwrap()) {
                ("GET", "/photo") => (200, vec![b'x'; 200_000]),
                ("GET", "/big") => (200, vec![b'x'; 1_000_001]),
                ("GET", _) => (404, vec![]),
                ("PUT", _) if seen.refusal.is_some() => (seen.refusal.unwrap(), vec![]),
                ("PUT", path) => {
                    let hash = format!("{:x}", Sha256::digest(&body));
                    assert_eq!(path, format!("/chat/files/{hash}"));
                    assert_eq!(header("x-amz-content-sha256"), hash);
                    assert_eq!(header("if-none-match"), "*");
                    assert_eq!(header("content-type"), "image/png");
                    let signed = "SignedHeaders=content-type;host;if-none-match;x-amz-content-sha256;x-amz-date,";
                    assert!(header("authorization").contains(signed));
                    if seen.objects.insert(path.to_owned(), body).is_some() {
                        (412, vec![])
                    } else {
                        (200, vec![])
                    }
                }
                _ => {
                    let logs: Value = serde_json::from_slice(&body).unwrap();
                    let refused = seen
                        .refused_record
                        .is_some_and(|name| String::from_utf8_lossy(&body).contains(name));
                    if refused {
                        drop(seen);
                        let answer = b"HTTP/1.1 400 -\r\nContent-Length: 0\r\n\r\n";
                        stream.get_mut().write_all(answer).unwrap();
                        continue;
                    }
                    let records = logs["resourceLogs"][0]["scopeLogs"][0]["logRecords"].clone();
                    for r in records.as_array().unwrap() {
                        let attributes = r["attributes"].as_array().unwrap().iter();
                        let text = |v: &Value| v.as_str().unwrap().to_owned();
                        seen.records.push((
                            text(&r["eventName"]),
                            attributes
                                .map(|a| (text(&a["key"]), text(&a["value"]["stringValue"])))
                                .collect(),
                        ));
                    }
                    (200, vec![])
                }
            };
            let head = format!(
                "HTTP/1.1 {status} -\r\nContent-Type: image/png\r\nContent-Length: {}\r\n\r\n",
                answer.len()
            );
            let stream = stream.get_mut();
            // The client hangs up on a file that is too large.
            let _ = stream
                .write_all(head.as_bytes())
                .and_then(|()| stream.write_all(&answer));
        }
    });
    (url, seen)
}

fn config(dir: &Path, url: &str, more: &str) -> Config {
    let mut cfg = Config::parse(&format!(
        "collector='{url}/v1/logs'\n[files]\nendpoint='{url}'\nbucket='chat'\nprefix='files/'\naccess_key_id='id'\nsecret_access_key='secret'\nmax_mb=1\nmetered=true\n[discord]\n{more}"
    ))
    .unwrap();
    cfg.state_dir = dir.into();
    cfg
}

fn message(id: &str, url: String) -> Message {
    let mut m = Message::new("discord", "900".into(), id.into(), 1000, 1000, "app-db");
    m.channel_id = "6".into();
    m.files = vec![File {
        kind: "attachment".into(),
        id: format!("{id}0"),
        name: format!("{id}.png"),
        url,
    }];
    m
}

fn state(cfg: &Config) -> State {
    State::open(&cfg.state_dir.join("state.db")).unwrap()
}

#[test]
fn each_file_is_stored_and_reported_once_or_reported_missing() {
    let (url, seen) = serve();
    let dir = tmpdir();
    let cfg = config(&dir, &url, "");
    let st = state(&cfg);
    let messages = [
        message("1", format!("{url}/photo?ex=ffffffff")),
        message("2", format!("{url}/photo?ex=fffffffe")), // the same bytes
        message("3", format!("{url}/gone?ex=ffffffff")),
        message("4", format!("{url}/big?ex=ffffffff")),
        message("5", format!("{url}/photo?ex=1")), // only the server can tell
    ];
    for expected in [5, 0] {
        st.want_files(&messages).unwrap();
        assert_eq!(files::run(&cfg, &mut |_| {}).unwrap(), expected);
    }
    assert_eq!(st.file_counts().unwrap(), (0, 3, 2));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.objects.len(), 1);
    let hash = format!("{:x}", Sha256::digest(vec![b'x'; 200_000]));
    let mut found: Vec<_> = seen.records.iter().collect();
    found.sort_by_key(|(_, a)| &a["message.id"]);
    let found: Vec<_> = found
        .into_iter()
        .map(|(event, a)| {
            assert_eq!(event, "chat.file");
            assert_eq!(a["file.id"], format!("{}0", a["message.id"]));
            let known = |k: &str| a.get(k).map_or("", String::as_str);
            (
                known("file.sha256"),
                known("file.size"),
                known("content.type"),
                known("file.missing"),
            )
        })
        .collect();
    let stored = (hash.as_str(), "200000", "image/png", "");
    assert_eq!(
        found,
        [
            stored,
            stored,
            ("", "", "", "not found"),
            ("", "", "", "too large"),
            stored
        ]
    );
}

/// Makes files that failed due again, as an hour does.
fn an_hour_later(cfg: &Config) {
    let db = rusqlite::Connection::open(cfg.state_dir.join("state.db")).unwrap();
    db.execute("UPDATE files SET retry_at=0", []).unwrap();
}

#[test]
fn a_clock_that_ran_ahead_postpones_nothing_for_long() {
    let (url, seen) = serve();
    let dir = tmpdir();
    let cfg = config(&dir, &url, "");
    let st = state(&cfg);
    st.want_files(&[message("1", format!("{url}/photo"))])
        .unwrap();
    let db = rusqlite::Connection::open(dir.join("state.db")).unwrap();
    db.execute("UPDATE files SET retry_at=9999999999", [])
        .unwrap();
    assert_eq!(files::run(&cfg, &mut |_| {}).unwrap(), 1);
    assert_eq!(seen.lock().unwrap().records.len(), 1);
}

#[test]
fn a_download_outlives_its_link_until_the_store_takes_it() {
    let (url, seen) = serve();
    let dir = tmpdir();
    let cfg = config(&dir, &url, "");
    let st = state(&cfg);
    let copies = || std::fs::read_dir(dir.join("files")).unwrap().count();
    st.want_files(&[message("1", format!("{url}/photo?ex=ffffffff"))])
        .unwrap();
    for status in [403, 413, 429, 503] {
        seen.lock().unwrap().refusal = Some(status);
        an_hour_later(&cfg);
        let why = files::run(&cfg, &mut |_| {}).unwrap_err();
        assert!(why.contains(&status.to_string()), "{why}");
        assert_eq!(st.file_counts().unwrap(), (1, 0, 0));
        assert_eq!(copies(), 1);
    }
    assert!(seen.lock().unwrap().records.is_empty());

    seen.lock().unwrap().refusal = None;
    an_hour_later(&cfg);
    assert_eq!(files::run(&cfg, &mut |_| {}).unwrap(), 1);
    assert_eq!(st.file_counts().unwrap(), (0, 1, 0));
    assert_eq!(copies(), 0);
    let seen = seen.lock().unwrap();
    let downloads = seen.requests.iter().filter(|r| r.starts_with("GET"));
    assert_eq!(downloads.count(), 1);
    assert!(seen.records[0].1.contains_key("file.sha256"));
}

#[test]
fn a_new_link_gives_a_missing_file_another_chance() {
    let (url, seen) = serve();
    let dir = tmpdir();
    let cfg = config(&dir, &url, "");
    let st = state(&cfg);
    for (path, counts) in [
        ("gone?ex=fffffff0", (0, 0, 1)),
        ("photo?ex=fffffff1", (0, 1, 0)),
    ] {
        st.want_files(&[message("1", format!("{url}/{path}"))])
            .unwrap();
        assert_eq!(files::run(&cfg, &mut |_| {}).unwrap(), 1);
        assert_eq!(st.file_counts().unwrap(), counts);
    }
    let seen = seen.lock().unwrap();
    let last = &seen.records.last().unwrap().1;
    assert!(last.contains_key("file.sha256") && !last.contains_key("file.missing"));
}

#[test]
fn a_refused_record_does_not_hold_back_the_others() {
    let (url, seen) = serve();
    let dir = tmpdir();
    let cfg = config(&dir, &url, "");
    let st = state(&cfg);
    let messages: Vec<_> = (1..6)
        .map(|n| message(&n.to_string(), format!("{url}/gone")))
        .collect();
    st.want_files(&messages).unwrap();
    seen.lock().unwrap().refused_record = Some("3.png");
    assert_eq!(files::run(&cfg, &mut |_| {}).unwrap(), 5);
    assert_eq!(seen.lock().unwrap().records.len(), 4);
    assert_eq!(st.file_counts().unwrap().0, 1);

    seen.lock().unwrap().refused_record = None;
    files::run(&cfg, &mut |_| {}).unwrap();
    assert_eq!(seen.lock().unwrap().records.len(), 4); // not before its hour is over
    an_hour_later(&cfg);
    files::run(&cfg, &mut |_| {}).unwrap();
    assert_eq!(seen.lock().unwrap().records.len(), 5);
}

#[test]
fn a_copy_that_is_gone_is_fetched_again() {
    let (url, seen) = serve();
    let dir = tmpdir();
    let cfg = config(&dir, &url, "");
    let st = state(&cfg);
    st.want_files(&[message("1", format!("{url}/photo?ex=ffffffff"))])
        .unwrap();
    seen.lock().unwrap().refusal = Some(503);
    files::run(&cfg, &mut |_| {}).unwrap_err();
    std::fs::remove_dir_all(dir.join("files")).unwrap();
    seen.lock().unwrap().refusal = None;
    an_hour_later(&cfg);
    assert_eq!(files::run(&cfg, &mut |_| {}).unwrap(), 1);
    assert_eq!(st.file_counts().unwrap(), (0, 1, 0));
}

#[test]
fn files_outside_the_current_scope_are_left_alone() {
    let (url, seen) = serve();
    let dir = tmpdir();
    let cfg = config(
        &dir,
        &url,
        "[discord.visit]\nevery_minutes=10\ncapture=[{server='1'}]",
    );
    let st = state(&cfg);
    st.want_files(&[message("1", format!("{url}/photo?ex=ffffffff"))])
        .unwrap();
    assert_eq!(files::run(&cfg, &mut |_| {}).unwrap(), 0);
    assert_eq!(st.file_counts().unwrap(), (1, 0, 0));
    assert_eq!(seen.lock().unwrap().requests, [""; 0]);
}

#[test]
fn settings_never_repeat_the_secret() {
    let bad = "collector='x'\n[files]\nsecret_access_key='hunter2'\nbucket=5";
    assert!(!Config::parse(bad).unwrap_err().contains("hunter2"));
    let cfg = config(Path::new(""), "http://localhost:1", "");
    assert!(!format!("{cfg:?}").contains("secret"));
}

//! Copies the files in Discord messages to the file store, and reports each as a log record.
//!
//! Collecting a message queues its files. Links to attachments expire about a day after the
//! app fetched them, so a separate thread downloads each file soon after. The copy stays on
//! the phone until the store has it, under its SHA-256. Only then a `chat.file` record says
//! which message it belongs to and where it is. One is also sent for a file that is gone.

use ring::digest;
use serde_json::Value;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::json::{get, text};
use crate::record::Message;
use crate::s3::Store;
use crate::state::State;
use crate::{collect::Log, http, otlp, otlp::PostError};

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct File {
    /// attachment, sticker or emoji.
    pub kind: String,
    pub id: String,
    pub name: String,
    pub url: String,
}

/// A queued file. `record` becomes its log record.
pub struct Queued {
    pub id: String,
    pub url: String,
    pub expires: Option<i64>,
    pub record: Message,
}

impl File {
    /// When a signed link stops working, in unix seconds.
    pub fn expires(&self) -> Option<i64> {
        let (_, query) = self.url.split_once('?')?;
        let hex = query.split('&').find_map(|p| p.strip_prefix("ex="))?;
        i64::from_str_radix(hex, 16).ok()
    }

    /// Names the message it is in, or for an emoji or sticker the first one seen with it.
    pub(crate) fn record(&self, m: &Message) -> Message {
        let mut r = Message::new(
            &m.platform,
            m.chat_id.clone(),
            m.message_id.clone(),
            m.sent_ms,
            m.version,
            &m.source,
        );
        r.event = "file".into();
        r.channel_id.clone_from(&m.channel_id);
        r.account.clone_from(&m.account);
        if let Some(parent) = m.extra.get("thread.parent") {
            r.extra.insert("thread.parent".into(), parent.clone());
        }
        for (k, v) in [
            ("file.kind", &self.kind),
            ("file.id", &self.id),
            ("file.name", &self.name),
        ] {
            r.extra.insert(k.into(), Value::from(v.as_str()));
        }
        r
    }
}

/// The attachments, stickers and custom emoji of a message from Discord's API.
pub fn discord(message: &Value, body: &str) -> Vec<File> {
    let mut files = Vec::new();
    let mut add = |kind: &str, id: String, name: String, url: String| {
        let number = id.bytes().all(|b| b.is_ascii_digit()) && id.parse::<u64>().is_ok();
        // The link comes with the message. It must not lead into this network.
        let hosts = [
            "https://cdn.discordapp.com/",
            "https://media.discordapp.net/",
        ];
        if number && hosts.iter().any(|host| url.starts_with(host)) {
            merge(
                &mut files,
                &[File {
                    kind: kind.into(),
                    id,
                    name,
                    url,
                }],
            );
        }
    };
    let list = |k| get(message, k).as_array().into_iter().flatten();
    for a in list("attachments") {
        let field = |k| text(get(a, k));
        add("attachment", field("id"), field("filename"), field("url"));
    }
    for s in list("sticker_items") {
        let id = text(get(s, "id"));
        let url = match get(s, "format_type").as_i64() {
            Some(3) => format!("https://cdn.discordapp.com/stickers/{id}.json"), // Lottie
            Some(4) => format!("https://media.discordapp.net/stickers/{id}.gif"),
            _ => format!("https://media.discordapp.net/stickers/{id}.png"),
        };
        add("sticker", id, text(get(s, "name")), url);
    }
    let mut emoji = |id: String, name: String, animated: bool| {
        let kind = if animated { "gif" } else { "png" };
        let url = format!("https://cdn.discordapp.com/emojis/{id}.{kind}");
        add("emoji", id, name, url);
    };
    for r in list("reactions") {
        let e = get(r, "emoji");
        let animated = get(e, "animated").as_bool() == Some(true);
        emoji(text(get(e, "id")), text(get(e, "name")), animated);
    }
    // <:name:123> and <a:name:123>
    for tag in body.split('<').skip(1).filter_map(|t| t.split('>').next()) {
        if let [animated @ ("" | "a"), name, id] = tag.split(':').collect::<Vec<_>>()[..] {
            emoji(id.into(), name.into(), animated == "a");
        }
    }
    files
}

/// Adds other copies of a message's files, keeping the link that lasts longest.
pub(crate) fn merge(files: &mut Vec<File>, others: &[File]) {
    for other in others {
        match files
            .iter_mut()
            .find(|f| (&f.kind, &f.id) == (&other.kind, &other.id))
        {
            Some(f) if f.expires() < other.expires() => f.url.clone_from(&other.url),
            Some(_) => {}
            None => files.push(other.clone()),
        }
    }
}

/// Downloads one file and completes its record, or says why there is nothing to download.
fn fetch(file: &mut Queued, to: &Path, max: u64) -> Result<Option<&'static str>, String> {
    let mut reply = http::request("GET", &file.url, &[], &mut io::empty(), 0)
        .map_err(|e| format!("download failed: {e}"))?;
    match reply.status {
        200 => {}
        400 | 403 | 404 | 410 => return Ok(Some("not found")),
        status => return Err(format!("download answered {status}")),
    }
    let announced = reply.header("content-length").parse::<u64>();
    if announced.is_ok_and(|size| size > max) {
        return Ok(Some("too large"));
    }
    let mut out = std::fs::File::create(to).map_err(|e| e.to_string())?;
    let mut hash = digest::Context::new(&digest::SHA256);
    let mut size = 0;
    let mut buffer = [0; 1 << 16];
    loop {
        let n = reply
            .read(&mut buffer)
            .map_err(|e| format!("download failed: {e}"))?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > max {
            return Ok(Some("too large"));
        }
        hash.update(&buffer[..n]);
        out.write_all(&buffer[..n]).map_err(|e| e.to_string())?;
    }
    out.sync_all().map_err(|e| e.to_string())?;
    let values = [
        crate::hex(hash.finish()),
        size.to_string(),
        reply.header("content-type").to_owned(),
    ];
    for (k, v) in STORED.into_iter().zip(values) {
        file.record.extra.insert(k.into(), v.into());
    }
    Ok(None)
}

/// What a record says about a stored file.
const STORED: [&str; 3] = ["file.sha256", "file.size", "content.type"];

/// Space that downloads leave free on the phone while the store is away.
const SPARE: u64 = 2_000_000_000;

pub(crate) fn free(dir: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let dir = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    // SAFETY: statvfs reads a terminated path and fills in the plain struct it is given.
    unsafe {
        let mut fs = std::mem::zeroed::<libc::statvfs>();
        if libc::statvfs(dir.as_ptr(), &mut fs) != 0 {
            return Err(io::Error::last_os_error());
        }
        #[allow(clippy::unnecessary_cast)] // narrower on some targets
        Ok(fs.f_bavail as u64 * fs.f_frsize as u64)
    }
}

/// Handles every file that is due and sends the outcomes; how many were settled.
fn work(cfg: &Config, store: &Store, st: &State, log: Log) -> Result<usize, String> {
    let e = |e: rusqlite::Error| e.to_string();
    let dir = cfg.state_dir.join("files");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut settled = 0;
    let mut failed = None;
    // After three failures in a row it is the store or the network, not these files. While
    // the store is away, downloads go on, because links expire.
    let (mut uploads, mut downloads) = (0, 0);
    let mut checked: Option<Instant> = None;
    loop {
        let mut next = None;
        if uploads < 3 {
            next = st.next_file("fetched").map_err(e)?;
        }
        let fetched = next.is_some();
        if !fetched && downloads < 3 {
            next = st.next_file("wanted").map_err(e)?;
        }
        let Some(mut file) = next else { break };
        // The scope can have narrowed since. Keep the file in case it widens again.
        if let Some(v) = cfg.discord_scope() {
            let mut kept = vec![file.record.clone()];
            crate::visit::captured(st, &v, &mut kept).map_err(e)?;
            if kept.is_empty() {
                st.defer_file(&file.id).map_err(e)?;
                continue;
            }
        }
        // The phone can leave the Wi-Fi halfway through the queue.
        if checked.is_none_or(|at| at.elapsed() >= PAUSE) {
            if !allowed(store) {
                failed = Some("waiting for a network that is not metered".into());
                break;
            }
            checked = Some(Instant::now());
        }
        let copy = dir.join(&file.id);
        let result = if fetched {
            if !copy.exists() {
                // The state came from a backup.
                for k in STORED {
                    file.record.extra.shift_remove(k);
                }
                st.file_fetched(&file, false).map_err(e)?;
                continue;
            }
            let known = |k| file.record.extra.get(k).map(text).unwrap_or_default();
            store.put(&copy, &known(STORED[0]), &known(STORED[2]))
        } else if free(&dir).map_err(|e| e.to_string())? < SPARE + store.max_mb * 1_000_000 {
            failed = Some("not enough free space on the phone to download files".into());
            downloads = 3;
            continue;
        } else {
            match fetch(&mut file, &copy, store.max_mb * 1_000_000) {
                Ok(None) => {
                    st.file_fetched(&file, true).map_err(e)?;
                    downloads = 0;
                    continue;
                }
                Ok(Some(why)) => {
                    file.record.extra.insert("file.missing".into(), why.into());
                    Ok(())
                }
                Err(why) => {
                    let _ = std::fs::remove_file(&copy);
                    Err(why)
                }
            }
        };
        let failures = if fetched {
            &mut uploads
        } else {
            &mut downloads
        };
        match result {
            Ok(()) => {
                *failures = 0;
                st.finish_file(&file, fetched).map_err(e)?;
                let _ = std::fs::remove_file(&copy);
                settled += 1;
                if settled % REPORT == 0 {
                    let _ = report(cfg, st, log); // tried again at the end
                }
            }
            Err(why) => {
                *failures += 1;
                // Not the link, it is a credential.
                log(&format!("files: {}: {why}", file.id));
                st.defer_file(&file.id).map_err(e)?;
                failed = Some(why);
            }
        }
    }
    report(cfg, st, log)?;
    if settled > 0 {
        log(&format!("files: {settled} settled"));
    }
    failed.map_or(Ok(settled), Err)
}

/// Records sent at once.
const REPORT: usize = 100;

fn report(cfg: &Config, st: &State, log: Log) -> Result<(), String> {
    let e = |e: rusqlite::Error| e.to_string();
    loop {
        let reports = st.file_reports(REPORT).map_err(e)?;
        if reports.is_empty() {
            return Ok(());
        }
        // One record that the receiver does not take must not hold back the others.
        let mut parts = vec![&reports[..]];
        while let Some(part) = parts.pop() {
            let records: Vec<_> = part.iter().map(|(_, m)| m.clone()).collect();
            match otlp::post_batch(&cfg.collector, &records, &cfg.device, &cfg.headers) {
                Ok(()) => st.files_reported(part).map_err(e)?,
                Err(PostError::Other(why)) => return Err(why),
                Err(_) if part.len() > 1 => {
                    let (left, right) = part.split_at(part.len() / 2);
                    parts.extend([right, left]);
                }
                Err(why) => {
                    log(&format!("files: {}: {why}; kept for later", part[0].0));
                    st.defer_file(&part[0].0).map_err(e)?;
                }
            }
        }
    }
}

/// Whether the network in use costs nothing by the byte, from `dumpsys connectivity`.
fn unmetered(dump: &str) -> bool {
    let default = dump
        .lines()
        .find_map(|l| l.trim().strip_prefix("Active default network: "));
    let Some(id) = default.and_then(|n| n.trim().parse::<u32>().ok()) else {
        return false;
    };
    let start = format!("NetworkAgentInfo{{network{{{id}}}");
    dump.lines()
        .find(|l| l.trim().starts_with(&start))
        .and_then(|l| l.split_once(" Capabilities: "))
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_some_and(|all| all.split('&').any(|c| c == "NOT_METERED"))
}

fn allowed(store: &Store) -> bool {
    store.metered
        || std::process::Command::new("dumpsys")
            .args(["-t", "10", "connectivity"])
            .output()
            .is_ok_and(|out| unmetered(&String::from_utf8_lossy(&out.stdout)))
}

/// Works through the queue once.
pub fn run(cfg: &Config, log: Log) -> Result<usize, String> {
    settle(cfg, &open(cfg)?, log)
}

fn open(cfg: &Config) -> Result<State, String> {
    State::open(&cfg.state_dir.join("state.db")).map_err(|e| e.to_string())
}

fn settle(cfg: &Config, st: &State, log: Log) -> Result<usize, String> {
    let store = cfg.files.as_ref().ok_or("no [files] in the config")?;
    let idle = || -> crate::state::Result<bool> {
        Ok(st.next_file("fetched")?.is_none()
            && st.next_file("wanted")?.is_none()
            && st.file_reports(1)?.is_empty())
    };
    if idle().map_err(|e| e.to_string())? {
        return Ok(0);
    }
    // One process at a time, as both would write the same copies.
    let lock =
        std::fs::File::create(cfg.state_dir.join("files.lock")).map_err(|e| e.to_string())?;
    if lock.try_lock().is_err() {
        return Err("another process is storing files".into());
    }
    work(cfg, store, st, log)
}

const PAUSE: Duration = Duration::from_secs(30);

pub(crate) fn run_loop(cfg: &Config) {
    let mut pause = PAUSE;
    let mut last = String::new();
    let mut state = None;
    loop {
        let result = match state.take().map_or_else(|| open(cfg), Ok) {
            Ok(st) => settle(cfg, state.insert(st), &mut |line| crate::say(line)),
            Err(e) => Err(e),
        };
        match result {
            Ok(_) => {
                pause = PAUSE;
                last.clear();
            }
            Err(why) => {
                pause = (pause * 2).min(Duration::from_secs(900));
                if why != last {
                    crate::say(&format!("files: {why}"));
                    last = why;
                }
            }
        }
        std::thread::sleep(pause);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_message_names_its_files_once_and_only_on_discords_hosts() {
        let attachment = |id: &str, url: &str| json!({"id": id, "filename": "a.png", "url": url});
        let message = json!({
            "attachments": [
                attachment("1", "https://cdn.discordapp.com/attachments/5/1/a.png?ex=6763a1b0&is=1"),
                attachment("2", "http://cdn.discordapp.com/a"),
                attachment("3", "https://cdn.discordapp.com.example.org/a"),
                attachment("4", "https://cdn.discordapp.com@example.org/a"),
                attachment("5", "https://127.0.0.1/a"),
                attachment("../6", "https://media.discordapp.net/a"),
            ],
            "sticker_items": [{"id": "7", "name": "wave", "format_type": 1}, {"id": "70", "name": "jump", "format_type": 3}],
            "reactions": [{"emoji": {"id": "8", "name": "party", "animated": true}}, {"emoji": {"id": null, "name": "👍"}}],
        });
        let fake = format!("<:x:{}>", "9".repeat(1200)); // the CDN answers 400
        let body = format!("<:ok:9> <a:party:8> a < b > c <@1> <:ok:9> {fake}");
        let files = discord(&message, &body);
        let found: Vec<_> = files.iter().map(|f| (&*f.kind, &*f.id, &*f.url)).collect();
        assert_eq!(
            found,
            [
                (
                    "attachment",
                    "1",
                    "https://cdn.discordapp.com/attachments/5/1/a.png?ex=6763a1b0&is=1"
                ),
                (
                    "sticker",
                    "7",
                    "https://media.discordapp.net/stickers/7.png"
                ),
                (
                    "sticker",
                    "70",
                    "https://cdn.discordapp.com/stickers/70.json"
                ),
                ("emoji", "8", "https://cdn.discordapp.com/emojis/8.gif"),
                ("emoji", "9", "https://cdn.discordapp.com/emojis/9.png"),
            ]
        );
        assert_eq!(files[0].expires(), Some(0x6763a1b0));
    }

    #[test]
    fn only_the_network_in_use_decides_whether_transfers_are_free() {
        let dump = |default: &str, capabilities: &str| {
            format!(
                "Active default network: {default}\n\nCurrent network agents:\n  NetworkAgentInfo{{network{{1010}}  nc{{[ Transports: WIFI Capabilities: NOT_METERED&INTERNET ]}}\n  NetworkAgentInfo{{network{{101}}  Score(Policies : IS_UNMETERED)  nc{{[ Transports: CELLULAR Capabilities: {capabilities} LinkUpBandwidth>=1Kbps]}}\n"
            )
        };
        assert!(unmetered(&dump("101", "NOT_METERED&INTERNET")));
        assert!(!unmetered(&dump("101", "INTERNET&TEMPORARILY_NOT_METERED")));
        assert!(!unmetered(&dump("none", "NOT_METERED&INTERNET")));
        assert!(!unmetered(""));
    }
}

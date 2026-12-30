//! Reads Discord messages from the Android app, from two places:
//!
//! - The OkHttp HTTP cache (cache/http-cache). Each cached response is two files named after
//!   md5(url): `<key>.0` holds the URL, request method, status line and response headers
//!   (OkHttp's Cache.Entry format), and `<key>.1` holds the response body exactly as the server
//!   sent it, so it may still be gzip or brotli.
//! - The app's own message store (files/kv-storage/@account.<id>/a), a SQLite database with
//!   three tables of the same shape, (a, b, c, d, e, f, data, generation). Key columns are
//!   strings prefixed with the byte 0x07 (an empty key is a single 0x00 byte) and `data` is the
//!   byte 0x08 followed by JSON:
//!   - messages0: a="messages", b=server ID ("" for DMs), c=channel ID, d=local key;
//!     data = {"id", "channelId", "message": <API message object>, "users", "members"}
//!   - kv_cache0: a="guilds", b=server ID; data = guild with "name"
//!     a="guild_channels", b=server ID ("" for DMs), c=channel ID;
//!     data = channel with "type", "name", "rawRecipients"
//!
//!   Unlike the HTTP cache, messages0 fills from the gateway as messages arrive, for DMs and
//!   server channels alike, without the channel being opened and without a notification.

use std::collections::hash_map;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use indexmap::IndexMap;
use rusqlite::Connection;
use rusqlite::types::{Value as Sql, ValueRef};
use serde_json::{Map, Value, json};

use crate::Stats;
use crate::json::{get, or, text, truthy};
use crate::memory::Digest;
use crate::record::Message;
use crate::state::{self, State};
use crate::wal::{Log, Place};

/// Messages keyed by (message id, version); a later copy replaces an earlier one in place.
pub type Merged = IndexMap<(String, i64), Message>;

/// Copy text in source priority order, but keep the freshest reaction evidence.
/// An unresolved message may outlive the page that supplied those counts.
pub fn put(merged: &mut Merged, mut m: Message) {
    let key = (m.message_id.clone(), m.version);
    if let Some(old) = merged.get(&key) {
        if old.reactions_known && (!m.reactions_known || m.reactions_ms < old.reactions_ms) {
            m.reactions = old.reactions.clone();
            m.reactions_known = true;
            m.reactions_ms = old.reactions_ms;
        }
        crate::files::merge(&mut m.files, &old.files);
    }
    merged.insert(key, m);
}

/// When Discord made an id (a snowflake), in ms since the epoch.
pub fn snowflake_ms(id: &str) -> Option<i64> {
    let n: u64 = id.parse().ok()?;
    i64::try_from(n >> 22).ok().map(|t| t + 1_420_070_400_000)
}

/// The lowest ID a message sent at this time can have.
pub fn first_id(ms: i64) -> u64 {
    ((ms - 1_420_070_400_000).max(0) as u64) << 22
}

pub fn snowflake(id: &str) -> Option<u64> {
    id.parse().ok()
}

/// Whether an ISO 8601 time says its offset from UTC.
fn has_offset(ts: &str) -> bool {
    ts.get(10..).is_some_and(|t| t.contains(['Z', '+', '-']))
}

/// One cached page of a channel's messages: what the server held between its oldest
/// and newest message when the app fetched it.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Page {
    pub channel_id: String,
    /// The URL's query, such as `limit=30&around=123`.
    pub query: String,
    pub ids: Vec<u64>,
    /// Aligned with ids, only for checking the visible rows during repair.
    /// Persisted overlap evidence must contain no message text.
    #[serde(skip)]
    pub bodies: Vec<String>,
    pub received_ms: i64,
}

fn is_thread_type(v: &Value) -> bool {
    matches!(v.as_i64(), Some(10..=12))
}

fn thread_parent(d: &Value) -> String {
    text(or(get(d, "parent_id"), get(d, "parentId")))
}

/// DM and group DM channel types.
fn is_dm_type(v: &Value) -> bool {
    matches!(v.as_i64(), Some(1 | 3))
}

// --- HTTP cache

/// (url, method, status, headers) of a cached response.
pub type Entry = (String, String, i64, Vec<(String, String)>);

/// The entry an OkHttp cache metadata file describes.
pub fn read_entry(meta: &[u8]) -> Option<Entry> {
    let mut lines = std::str::from_utf8(meta).ok()?.lines();
    let url = lines.next()?;
    let method = lines.next()?;
    if !url.starts_with("https://") && !url.starts_with("http://") || method.is_empty() {
        return None;
    }
    let vary = lines.next()?.trim().parse::<usize>().ok()?;
    let status = lines.nth(vary)?.strip_prefix("HTTP/")?;
    let status = status.split(' ').nth(1)?.parse::<i64>().ok()?;
    let n = lines.next()?.trim().parse::<usize>().ok()?;
    let mut headers: Vec<(String, String)> = Vec::new();
    for _ in 0..n {
        let (k, v) = lines.next()?.split_once(':')?;
        let v = v.trim_start();
        let k = k.to_lowercase();
        match headers.iter_mut().find(|(hk, _)| *hk == k) {
            Some(slot) => slot.1 = v.to_string(),
            None => headers.push((k, v.to_string())),
        }
    }
    Some((url.to_owned(), method.to_owned(), status, headers))
}

/// The body as sent, decompressed; Err for an encoding this build leaves undecoded (zstd)
/// or a body that fails to decompress.
#[allow(clippy::result_unit_err)]
pub fn decode_body(raw: Vec<u8>, encoding: &str) -> Result<Vec<u8>, ()> {
    let enc = encoding.trim().to_lowercase();
    let mut out = Vec::new();
    if raw.starts_with(b"\x1f\x8b") || enc == "gzip" {
        flate2::read::MultiGzDecoder::new(&raw[..])
            .read_to_end(&mut out)
            .map_err(|_| ())?;
        return Ok(out);
    }
    if enc == "deflate" {
        flate2::read::ZlibDecoder::new(&raw[..])
            .read_to_end(&mut out)
            .map_err(|_| ())?;
        return Ok(out);
    }
    if enc == "br" {
        brotli_decompressor::Decompressor::new(&raw[..], 4096)
            .read_to_end(&mut out)
            .map_err(|_| ())?;
        return Ok(out);
    }
    if enc == "zstd" || raw.starts_with(b"\x28\xb5\x2f\xfd") {
        return Err(());
    }
    Ok(raw)
}

/// Milliseconds since the epoch of an ISO 8601 time. Without an offset it is taken as UTC.
pub fn iso_ms(ts: &str) -> Option<i64> {
    let s = ts.replace('Z', "+00:00");
    let b = s.as_bytes();
    let num = |a: usize, n: usize| -> Option<i64> {
        let part = s.get(a..a + n)?;
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (y, mo, d) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    if !(1..=12).contains(&mo) || d < 1 || d > days_in_month(y, mo) {
        return None;
    }
    let (mut h, mut mi, mut sec, mut us, mut off) = (0, 0, 0, 0i64, 0i64);
    if b.len() > 10 {
        // Any single character separates date and time.
        let rest = s.get(10..)?;
        let mut ch = rest.chars();
        ch.next()?;
        let t = ch.as_str();
        let tz_at = t.find(['+', '-']).unwrap_or(t.len());
        let (clock, tz) = t.split_at(tz_at);
        let (hms, frac) = clock
            .split_once('.')
            .map(|(a, f)| (a, Some(f)))
            .unwrap_or((clock, None));
        let parts: Vec<&str> = hms.split(':').collect();
        let two = |p: &str| -> Option<i64> {
            (p.len() == 2 && p.bytes().all(|c| c.is_ascii_digit())).then(|| p.parse().ok())?
        };
        h = two(parts.first()?)?;
        if parts.len() > 1 {
            mi = two(parts[1])?;
        }
        if parts.len() > 2 {
            sec = two(parts[2])?;
        }
        if parts.len() > 3 || h > 23 || mi > 59 || sec > 59 {
            return None;
        }
        if let Some(f) = frac {
            if f.is_empty() || !f.bytes().all(|c| c.is_ascii_digit()) || parts.len() < 3 {
                return None;
            }
            let six: String = f.chars().chain(std::iter::repeat('0')).take(6).collect();
            us = six.parse().ok()?;
        }
        if !tz.is_empty() {
            let sign = if tz.starts_with('-') { -1 } else { 1 };
            let z: Vec<&str> = tz[1..].split(':').collect();
            let oh = two(z.first()?)?;
            let om = if z.len() > 1 { two(z[1])? } else { 0 };
            off = sign * (oh * 3600 + om * 60);
        }
    }
    let days = days_from_civil(y, mo, d);
    let secs = days * 86400 + h * 3600 + mi * 60 + sec - off;
    Some(secs * 1000 + us / 1000)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn is_message(d: &Map<String, Value>) -> bool {
    ["id", "channel_id", "author", "timestamp", "content"]
        .iter()
        .all(|k| d.contains_key(*k))
}

fn is_channel(d: &Map<String, Value>) -> bool {
    d.get("type").is_some_and(Value::is_i64)
        && d.contains_key("id")
        && (d.contains_key("guild_id") || d.contains_key("recipients"))
}

/// A message from the API's JSON. Err for a malformed one.
#[allow(clippy::result_unit_err)]
pub fn to_message(d: &Value) -> Result<Message, ()> {
    let obj = d.as_object().ok_or(())?;
    let ts = obj.get("timestamp").ok_or(())?.as_str().ok_or(())?;
    let id = text(obj.get("id").ok_or(())?);
    let channel_id = text(obj.get("channel_id").ok_or(())?);
    for value in [&id, &channel_id] {
        if !value.bytes().all(|b| b.is_ascii_digit()) || snowflake(value).is_none_or(|n| n == 0) {
            return Err(());
        }
    }
    // The app stores some times in local time without an offset; the id says when.
    let sent = if has_offset(ts) {
        iso_ms(ts)
    } else {
        snowflake_ms(&id).or_else(|| iso_ms(ts))
    }
    .ok_or(())?;
    let edited_v = get(d, "edited_timestamp");
    let edited = if truthy(edited_v) {
        Some(iso_ms(edited_v.as_str().ok_or(())?).ok_or(())?)
    } else {
        None
    };
    let author = get(d, "author");
    let refv = get(d, "message_reference");
    let mut txt = text(or(get(d, "content"), &Value::Null));
    let mut shown = d; // what holds the content
    let mut extra = Map::new();
    extra.insert(
        "discord.type".into(),
        json!(text(obj.get("type").unwrap_or(&json!(0)))),
    );
    if get(refv, "type").as_i64() == Some(1) {
        // A forward: the text and the files live in the snapshot.
        extra.insert(
            "message.forwarded_from".into(),
            json!({"channel_id": get(refv, "channel_id"), "message_id": get(refv, "message_id")}),
        );
        if let Some(snaps) = get(d, "message_snapshots").as_array()
            && txt.is_empty()
            && let Some(first) = snaps.first()
        {
            shown = get(first, "message");
            txt = text(or(get(shown, "content"), &Value::Null));
        }
    }
    if truthy(get(d, "pinned")) {
        extra.insert("message.pinned".into(), json!("true"));
    }
    if truthy(get(author, "bot")) {
        extra.insert("author.bot".into(), json!("true"));
    }
    if truthy(get(author, "global_name")) {
        extra.insert(
            "author.display_name".into(),
            get(author, "global_name").clone(),
        );
    }
    if truthy(get(shown, "embeds")) {
        extra.insert("message.embeds".into(), get(shown, "embeds").clone());
    }
    if let Some(st) = get(shown, "sticker_items")
        .as_array()
        .filter(|a| !a.is_empty())
    {
        extra.insert(
            "message.stickers".into(),
            Value::Array(st.iter().map(|s| get(s, "name").clone()).collect()),
        );
        extra.insert(
            "message.sticker_ids".into(),
            Value::Array(st.iter().map(|s| get(s, "id").clone()).collect()),
        );
    }
    let message_id = id;
    let mut m = Message::new(
        "discord",
        String::new(),
        message_id,
        sent,
        edited.filter(|e| *e != 0).unwrap_or(sent),
        "http-cache",
    );
    m.channel_id = channel_id;
    m.event = if edited.is_some_and(|e| e != 0) {
        "edit"
    } else {
        "message"
    }
    .into();
    m.text = txt;
    m.author_id = author.get("id").map(text).unwrap_or_default();
    m.author_name = author.get("username").map(text).unwrap_or_default();
    let ref_type = refv.get("type").unwrap_or(&json!(0)).clone();
    m.reply_to = if truthy(refv) && ref_type.as_i64() == Some(0) {
        refv.get("message_id").map(text).unwrap_or_default()
    } else {
        String::new()
    };
    if let Some(a) = get(shown, "attachments").as_array() {
        m.attachments = a
            .iter()
            .map(|a| {
                // The signature of a link changes while the file stays the same.
                let url = text(get(a, "url"));
                let url = url.split('?').next();
                json!({"id": get(a, "id"), "name": get(a, "filename"), "size": get(a, "size"), "type": get(a, "content_type"), "url": url})
            })
            .collect();
    }
    if let Some(r) = get(d, "reactions").as_array() {
        m.reactions = r
            .iter()
            .map(|r| {
                let e = get(r, "emoji");
                let mut x =
                    json!({"emoji": or(get(e, "name"), get(e, "id")), "count": get(r, "count")});
                if truthy(get(e, "id")) {
                    x["id"] = get(e, "id").clone(); // a custom emoji
                }
                x
            })
            .collect();
    }
    m.reactions_known = true;
    m.extra = extra;
    m.files = crate::files::discord(shown, &m.text);
    crate::files::merge(&mut m.files, &crate::files::discord(d, "")); // its reactions
    Ok(m)
}

/// Visits every object in the document depth first, parents before children.
fn walk<'a>(node: &'a Value, f: &mut dyn FnMut(&'a Value, &'a Map<String, Value>)) {
    match node {
        Value::Object(m) => {
            f(node, m);
            for v in m.values() {
                walk(v, f);
            }
        }
        Value::Array(a) => {
            for v in a {
                walk(v, f);
            }
        }
        _ => {}
    }
}

fn user_name(u: &Value, keys: &[&str]) -> String {
    keys.iter()
        .map(|k| get(u, k))
        .find(|v| truthy(v))
        .map(text)
        .unwrap_or_default()
}

fn api_path(url: &str) -> Option<&str> {
    // ^https://[a-z.]*discord(?:app)?\.com/api(?:/v\d+)?(/[^?]*)
    let rest = url.strip_prefix("https://")?;
    let slash = rest.find('/')?;
    let (host, rest) = rest.split_at(slash);
    if !host.chars().all(|c| c.is_ascii_lowercase() || c == '.')
        || !(host.ends_with("discord.com") || host.ends_with("discordapp.com"))
    {
        return None;
    }
    let mut t = rest.strip_prefix("/api")?;
    if let Some(v) = t.strip_prefix("/v") {
        let digits = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
        if digits > 0 && v[digits..].starts_with('/') {
            t = &v[digits..];
        }
    }
    if !t.starts_with('/') {
        return None;
    }
    Some(&t[..t.find('?').unwrap_or(t.len())])
}

/// What was found in one cached response, and the files it came from.
struct Response {
    files: Files,
    received_ms: i64,
    messages: Vec<Message>,
    page: Option<Page>,
    stats: Stats,
}

/// (inode, length, modified in ns) of a response's two files. OkHttp replaces a file rather
/// than writing into it.
type Files = [Option<(u64, u64, i128)>; 2];

impl Response {
    fn channels(&self) -> impl Iterator<Item = String> {
        let page = self.page.iter().map(|p| p.channel_id.clone());
        page.chain(self.messages.iter().map(|m| m.channel_id.clone()))
    }
}

/// Discord's HTTP cache as last read.
#[derive(Default)]
pub(crate) struct Cache(HashMap<String, Response>);

impl Cache {
    /// Oldest response first, so a later copy of a message is the fresher one.
    fn responses(&self) -> Vec<&Response> {
        let mut all: Vec<_> = self.0.values().collect();
        all.sort_by_key(|r| r.received_ms);
        all
    }

    /// What is left, and which channels are affected, when the cache itself is gone.
    pub fn gone(self) -> (Cache, HashSet<String>) {
        let channels = self.0.values().flat_map(Response::channels).collect();
        (Cache::default(), channels)
    }

    pub fn is_empty(&self) -> bool {
        self.0
            .values()
            .all(|r| r.messages.is_empty() && r.page.is_none())
    }

    pub fn stats(&self) -> Stats {
        let mut stats = Stats::new();
        self.0.values().for_each(|r| stats.merge(&r.stats, ""));
        stats
    }

    /// The messages and pages of the channels that are `wanted`.
    pub fn select(&self, wanted: impl Fn(&str) -> bool) -> (Merged, Vec<Page>) {
        let (mut messages, mut pages) = (Merged::new(), Vec::new());
        for r in self.responses() {
            for m in r.messages.iter().filter(|m| wanted(&m.channel_id)) {
                put(&mut messages, m.clone());
            }
            pages.extend(r.page.iter().filter(|p| wanted(&p.channel_id)).cloned());
        }
        (messages, pages)
    }
}

/// The names of the responses in the cache, and the files of each. None if that is unclear.
fn cached_files(dir: &Path) -> Option<HashMap<String, Files>> {
    use std::os::unix::fs::MetadataExt;
    let mut out = HashMap::<String, Files>::new();
    for entry in std::fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name().into_string().ok()?;
        // Include orphan bodies in case the metadata disappeared during this scan.
        let (key, part) = match name.rsplit_once('.') {
            Some((key, "0")) => (key, 0),
            Some((key, "1")) => (key, 1),
            _ => continue,
        };
        let file = entry.metadata().ok().map(|m| {
            let modified = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
            (m.ino(), m.len(), modified)
        });
        out.entry(key.to_owned()).or_default()[part] = file;
    }
    Some(out)
}

/// Reads the responses that are new or changed since `last`, and learns names from them.
/// Returns the channels in those, and in the ones that are gone.
pub(crate) fn read_cache(
    dir: &Path,
    st: &State,
    last: Cache,
) -> state::Result<(Cache, HashSet<String>)> {
    let mut last = last.0;
    let mut out = HashMap::new();
    let mut changed = HashSet::new();
    let mut new = Vec::new();
    // The cache walker can discover messages in any API response. If we cannot
    // identify or decode an entry, the current scan cannot prove absence.
    let incomplete = |stats: &mut Stats, reason: &str| {
        stats.add(reason, 1);
        stats.add("malformed messages", 1);
    };
    let Some(files) = cached_files(dir) else {
        let mut none = Response::empty([None; 2]);
        incomplete(&mut none.stats, "unreadable entries");
        return Ok((Cache(HashMap::from([(String::new(), none)])), changed));
    };
    for (key, files) in files {
        match last.remove(&key) {
            Some(r)
                if r.files == files
                    && files.iter().all(Option::is_some)
                    && r.stats.get("malformed messages") == 0 =>
            {
                out.insert(key, r);
            }
            old => {
                changed.extend(old.iter().flat_map(Response::channels));
                let entry = std::fs::read(dir.join(format!("{key}.0"))).ok();
                let entry = entry.and_then(|b| read_entry(&b));
                let received = entry.as_ref().and_then(|(_, _, _, headers)| {
                    let (_, v) = headers
                        .iter()
                        .find(|(h, _)| h == "okhttp-received-millis")?;
                    v.trim().parse().ok()
                });
                new.push((received.unwrap_or(0), key, files, entry));
            }
        }
    }
    changed.extend(last.values().flat_map(Response::channels));
    // Oldest first, so that the newest name of a channel stays.
    new.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    for (received_ms, key, files, entry) in new {
        let mut r = Response::empty(files);
        r.received_ms = received_ms;
        match entry {
            None => incomplete(&mut r.stats, "unreadable entries"),
            Some((url, method, status, headers)) => {
                if let Some(path) = api_path(&url)
                    && method == "GET"
                    && status == 200
                {
                    match cached_body(&dir.join(format!("{key}.1")), &headers) {
                        Ok(doc) => {
                            r.stats.add("API responses", 1);
                            let query = url.split_once('?').map_or("", |(_, q)| q);
                            r.read(path, query, &doc, st)?;
                        }
                        Err(reason) => incomplete(&mut r.stats, &reason),
                    }
                }
            }
        }
        changed.extend(r.channels());
        out.insert(key, r);
    }
    st.commit()?;
    Ok((Cache(out), changed))
}

fn cached_body(path: &Path, headers: &[(String, String)]) -> Result<Value, String> {
    let raw = std::fs::read(path).map_err(|_| "unreadable entries")?;
    let encoding = headers.iter().find(|(h, _)| h == "content-encoding");
    let encoding = encoding.map(|(_, v)| v.as_str());
    let body = decode_body(raw, encoding.unwrap_or(""))
        .map_err(|_| format!("undecodable {} bodies", encoding.unwrap_or("unencoded")))?;
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&body);
    serde_json::from_slice(body).map_err(|_| "non-JSON bodies".into())
}

/// The page a response is, if it is a list of one channel's messages.
fn page(path: &str, query: &str, received: i64, doc: &Value) -> Option<Page> {
    let cid = path.strip_prefix("/channels/")?.strip_suffix("/messages")?;
    if cid.is_empty() || !cid.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let ids = doc
        .as_array()?
        .iter()
        .map(|m| {
            // A partial page cannot prove coverage or a deletion.
            if !m.as_object().is_some_and(is_message) || text(get(m, "channel_id")) != cid {
                return None;
            }
            snowflake(&text(get(m, "id")))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Page {
        channel_id: cid.to_string(),
        query: query.to_string(),
        ids,
        bodies: doc
            .as_array()?
            .iter()
            .map(|m| text(get(m, "content")))
            .collect(),
        received_ms: received,
    })
}

/// Every message in the cache, and the cached pages of channel messages.
pub fn scan_cache_pages(dir: &Path, st: &State) -> state::Result<(Merged, Stats, Vec<Page>)> {
    let (cache, _) = read_cache(dir, st, Cache::default())?;
    let (messages, pages) = cache.select(|_| true);
    let mut stats = cache.stats();
    stats.set("messages", messages.len() as i64);
    Ok((messages, stats, pages))
}

impl Response {
    fn empty(files: Files) -> Self {
        Response {
            files,
            received_ms: 0,
            messages: Vec::new(),
            page: None,
            stats: Stats::new(),
        }
    }

    /// Finds the messages in a body, and learns the names in it.
    fn read(&mut self, path: &str, query: &str, doc: &Value, st: &State) -> state::Result<()> {
        self.page = page(path, query, self.received_ms, doc);
        if self.page.is_none() && path.starts_with("/channels/") && path.ends_with("/messages") {
            // The general object walker skips non-messages. A broken member
            // of a messages endpoint must still inhibit deletion inference.
            self.stats.add("malformed messages", 1);
        }
        if path == "/users/@me/guilds"
            && let Some(gs) = doc.as_array()
        {
            for g in gs {
                st.learn_guild(&text(get(g, "id")), &text(get(g, "name")))?;
            }
        }
        let guild_path = path.strip_prefix("/guilds/").and_then(|r| {
            let digits = r.find(|c: char| !c.is_ascii_digit()).unwrap_or(r.len());
            (digits > 0 && (r.len() == digits || r[digits..].starts_with('/')))
                .then(|| (&r[..digits], r.len() > digits))
        });
        if let Some((gid, false)) = guild_path
            && doc.is_object()
        {
            st.learn_guild(gid, &text(get(doc, "name")))?;
        }
        let url_guild = guild_path.map(|(g, _)| g.to_string());

        let mut found = Vec::new();
        walk(doc, &mut |v, d| found.push((v, d)));
        for (dv, d) in found {
            if !(is_channel(d) || is_message(d)) {
                continue;
            }
            if is_channel(d) && !is_message(d) {
                let cid = text(&d["id"]);
                if is_dm_type(&d["type"]) {
                    let names = get(dv, "recipients")
                        .as_array()
                        .map(|r| {
                            r.iter()
                                .map(|u| user_name(u, &["global_name", "username"]))
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default();
                    let name = if truthy(get(dv, "name")) {
                        text(get(dv, "name"))
                    } else {
                        names
                    };
                    st.learn_channel(&cid, "", &name, "dm")?;
                } else {
                    let g = get(dv, "guild_id");
                    st.learn_channel(
                        &cid,
                        &if truthy(g) { text(g) } else { String::new() },
                        &text(get(dv, "name")),
                        "guild",
                    )?;
                    if is_thread_type(&d["type"]) {
                        let p = get(dv, "parent_id");
                        st.learn_thread(&cid, &if truthy(p) { text(p) } else { String::new() })?;
                    }
                }
            } else if is_message(d) {
                let cid = text(&d["channel_id"]);
                let refv = get(dv, "message_reference");
                let mut guild: Option<String> = if truthy(get(dv, "guild_id")) {
                    Some(text(get(dv, "guild_id")))
                } else {
                    url_guild.clone()
                };
                if guild.as_deref().is_none_or(str::is_empty)
                    && text(get(refv, "channel_id")) == cid
                {
                    let g = get(refv, "guild_id");
                    guild = truthy(g).then(|| text(g));
                }
                if let Some(g) = guild.filter(|g| !g.is_empty()) {
                    st.learn_channel(&cid, &g, "", "guild")?;
                }
                learn_starter(dv, &cid, st)?;
                let Ok(mut msg) = to_message(dv) else {
                    self.stats.add("malformed messages", 1);
                    continue;
                };
                msg.reactions_ms = self.received_ms;
                self.messages.push(msg);
            }
        }
        Ok(())
    }
}

/// Learns a thread's parent from the two messages that name both: the thread's first message
/// (type 21) points at the message it started from, in the parent. The parent's "started a
/// thread" message (type 18) points at the thread, and is its name.
fn learn_starter(m: &Value, channel_id: &str, st: &State) -> state::Result<()> {
    let other = get(get(m, "message_reference"), "channel_id");
    let id = text(other);
    if !truthy(other) || id == channel_id {
        return Ok(());
    }
    if get(m, "type").as_i64() == Some(21) {
        st.learn_thread(channel_id, &id)?;
    } else if get(m, "type").as_i64() == Some(18) {
        st.learn_thread(&id, channel_id)?;
        // The thread may have been renamed since.
        if st.channel(&id)?.1.is_empty() {
            st.learn_channel(&id, "", &text(get(m, "content")), "guild")?;
        }
    }
    Ok(())
}

/// Delete records for sent messages that a cached page should hold but does not: a page
/// lists every message between its oldest and newest. `present` are the message ids seen
/// anywhere in this run, which are never taken for deleted.
pub fn deletes(
    pages: &[Page],
    present: &HashSet<String>,
    st: &State,
    now_ms: i64,
) -> state::Result<Vec<Message>> {
    let mut out: Vec<Message> = Vec::new();
    let mut done: HashSet<String> = HashSet::new();
    // Many pages show the same channel, and its history only grows. Read it once, by age.
    let mut known: HashMap<&str, Vec<(u64, String)>> = HashMap::new();
    for p in pages {
        let (Some(lo), Some(hi)) = (p.ids.iter().min(), p.ids.iter().max()) else {
            continue;
        };
        let (guild, cname, kind) = st.channel(&p.channel_id)?;
        let parent = st.thread_parent(&p.channel_id)?.filter(|v| !v.is_empty());
        let guild = match &parent {
            Some(parent) if guild.is_empty() && kind != "dm" => st.channel(parent)?.0,
            _ => guild,
        };
        let chat = if kind == "dm" {
            p.channel_id.clone()
        } else {
            guild.clone()
        };
        if chat.is_empty() {
            continue;
        }
        let ids: HashSet<u64> = p.ids.iter().copied().collect();
        let history = match known.entry(&p.channel_id) {
            hash_map::Entry::Occupied(e) => e.into_mut(),
            hash_map::Entry::Vacant(e) => {
                let mut rows: Vec<_> = st
                    .known_discord(&chat, &p.channel_id)?
                    .into_iter()
                    .filter(|(_, event)| event != "delete")
                    .filter_map(|(mid, _)| Some((snowflake(&mid)?, mid)))
                    .collect();
                rows.sort_unstable();
                e.insert(rows)
            }
        };
        let from = history.partition_point(|(n, _)| n <= lo);
        let to = history.partition_point(|(n, _)| n < hi);
        for (n, mid) in history.get(from..to).unwrap_or_default() {
            if ids.contains(n)
                || present.contains(mid)
                || !done.insert(mid.clone())
                || st.delete_sent("discord", &chat, mid)?
            {
                continue;
            }
            let sent = snowflake_ms(mid).unwrap_or(now_ms);
            let newest = st.newest_version("discord", &chat, &p.channel_id, mid)?;
            let mut m = Message::new(
                "discord",
                chat.clone(),
                mid.clone(),
                sent,
                now_ms.max(newest.max(sent).saturating_add(1)), // the clock can be wrong
                "http-cache",
            );
            m.event = "delete".into();
            m.channel_id = p.channel_id.clone();
            if let Some(parent) = &parent {
                m.extra.insert("thread.parent".into(), json!(parent));
            }
            m.channel_name = cname.clone();
            m.chat_name = if kind == "dm" {
                cname.clone()
            } else {
                st.guild_name(&guild)?
            };
            out.push(m);
        }
    }
    Ok(out)
}

/// Fills chat.id (the server, or the DM channel) from what state knows.
///
/// Returns (ready, unresolved). Unresolved messages wait in state until their channel's
/// server is known, because chat.id is part of the row key and a guess would duplicate rows.
pub fn resolve(messages: Vec<Message>, st: &State) -> state::Result<(Vec<Message>, Vec<Message>)> {
    let (mut ready, mut unresolved) = (vec![], vec![]);
    for mut m in messages {
        let (mut guild, cname, kind) = st.channel(&m.channel_id)?;
        let parent = st.thread_parent(&m.channel_id)?.unwrap_or_default();
        if !parent.is_empty() {
            if guild.is_empty() {
                guild = st.channel(&parent)?.0;
            }
            m.extra.insert("thread.parent".into(), json!(parent));
        }
        if kind == "dm" {
            m.chat_id = m.channel_id.clone();
            m.chat_name = cname.clone();
        } else if !guild.is_empty() {
            m.chat_name = st.guild_name(&guild)?;
            m.chat_id = guild;
        } else {
            unresolved.push(m);
            continue;
        }
        m.channel_name = cname;
        ready.push(m);
    }
    Ok((ready, unresolved))
}

// --- the app's message store

fn key(v: &Sql) -> String {
    match v {
        Sql::Blob(b) if b.first() == Some(&0x07) => String::from_utf8_lossy(&b[1..]).into_owned(),
        Sql::Blob(_) | Sql::Null => String::new(),
        Sql::Text(s) => s.clone(),
        Sql::Integer(0) => String::new(),
        Sql::Integer(i) => i.to_string(),
        Sql::Real(f) if *f == 0.0 => String::new(),
        Sql::Real(f) => f.to_string(),
    }
}

fn kv_json(v: &Sql) -> Option<Value> {
    match v {
        Sql::Blob(b) if b.first() == Some(&0x08) => serde_json::from_slice(&b[1..]).ok(),
        _ => None,
    }
}

/// `str(a or b)` where b is already a string.
fn str_or(a: &Value, b: String) -> String {
    if truthy(a) { text(a) } else { b }
}

/// Every message in a copy of the store; learns server and channel names into state.
pub fn scan_kv(db_path: &Path, st: &State) -> Result<(Merged, Stats), String> {
    scan_store(db_path, st, None).map(|s| (s.messages, s.stats))
}

/// What a scan of the store saw.
#[derive(Default)]
pub(crate) struct Store {
    /// Servers, channels and read positions.
    names: HashSet<u64>,
    /// The messages of each channel.
    channels: HashMap<String, u64>,
    messages: HashSet<u64>,
    log: Place,
}

pub(crate) struct StoreScan {
    pub messages: Merged,
    pub stats: Stats,
    pub store: Store,
    pub log: Log,
    /// The channels `messages` covers. None: all of them.
    pub changed: Option<HashSet<String>>,
}

/// Reads the store, or given what the `last` scan saw, only the channels that changed since
/// and those asked for with it.
pub(crate) fn scan_store(
    db_path: &Path,
    st: &State,
    last: Option<(&Store, HashSet<String>)>,
) -> Result<StoreScan, String> {
    let e = |e: rusqlite::Error| e.to_string();
    let log = Log::read(db_path);
    let con = crate::open_copy(db_path).map_err(e)?;
    let ok = con
        .query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))
        .map(|s| s == "ok")
        .unwrap_or(false);
    if !ok {
        // Copied mid-write; the next run gets a clean copy.
        return Err("failed integrity check, retry next run".into());
    }
    if !con.table_exists(None, "messages0").map_err(e)? {
        return Err("no messages0 table".into());
    }
    let mut store = Store {
        log: log.place(),
        ..Store::default()
    };
    let learned = st.changes();
    if con.table_exists(None, "kv_cache0").map_err(e)? {
        let known = last.as_ref().map(|(s, _)| &s.names);
        let mut q = con
            .prepare("SELECT b, c, data FROM kv_cache0 WHERE a = ?")
            .map_err(e)?;
        for kind in ["guilds", "guild_channels", "read_states"] {
            let mut rows = q.query([[b"\x07", kind.as_bytes()].concat()]).map_err(e)?;
            while let Some(r) = rows.next().map_err(e)? {
                let mut digest = Digest::new();
                digest.add(ValueRef::Text(kind.as_bytes()));
                for i in 0..3 {
                    digest.add(r.get_ref(i).map_err(e)?);
                }
                let digest = digest.finish();
                store.names.insert(digest);
                if known.is_some_and(|k| k.contains(&digest)) {
                    continue;
                }
                let (b, c) = (r.get(0).map_err(e)?, r.get(1).map_err(e)?);
                if let Some(v) = kv_json(&r.get(2).map_err(e)?) {
                    learn_name(kind, &b, &c, &v, st).map_err(e)?;
                }
            }
        }
    }
    let mut q = con.prepare("SELECT b, c, data FROM messages0").map_err(e)?;
    let mut rows = q.query([]).map_err(e)?;
    while let Some(r) = rows.next().map_err(e)? {
        let digest = row_digest(r).map_err(e)?;
        store.messages.insert(digest);
        let channel = key(&r.get(1).map_err(e)?);
        let all = store.channels.entry(channel).or_default();
        *all = all.wrapping_add(digest);
    }
    drop(rows);

    // A new name or parent can matter to any channel, and a row without its channel can
    // belong to any.
    let mut changed = last
        .filter(|_| st.changes() == learned && !store.channels.contains_key(""))
        .map(|(last, mut changed)| {
            let differs = |a: &HashMap<String, u64>, b: &HashMap<String, u64>| {
                let new = a.iter().filter(|(c, d)| b.get(*c) != Some(d));
                new.map(|(c, _)| c.clone()).collect::<Vec<_>>()
            };
            changed.extend(differs(&store.channels, &last.channels));
            changed.extend(differs(&last.channels, &store.channels));
            changed
        });
    loop {
        let learned = st.changes();
        let mut stats = Stats::new();
        let mut messages = Merged::new();
        let mut rows = q.query([]).map_err(e)?;
        while let Some(r) = rows.next().map_err(e)? {
            let channel = key(&r.get(1).map_err(e)?);
            if changed.as_ref().is_some_and(|c| !c.contains(&channel)) {
                continue;
            }
            match store_message(r, st).map_err(e)? {
                Some(msg) => put(&mut messages, msg),
                None => stats.add("malformed messages", 1),
            }
        }
        if changed.is_some() && st.changes() != learned {
            changed = None;
            continue;
        }
        st.commit().map_err(e)?;
        stats.set("messages", messages.len() as i64);
        return Ok(StoreScan {
            messages,
            stats,
            store,
            log,
            changed,
        });
    }
}

/// The messages the app has replaced since the `last` scan, or in all of its log. For a channel
/// nobody opens, it keeps only the newest one. Call this after [`scan_store`], as it changes
/// the copy.
pub(crate) fn overwritten(
    log: &Log,
    st: &State,
    now: &Store,
    last: Option<&Store>,
) -> Result<Vec<Message>, String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    log.replay(last.map(|l| l.log).unwrap_or_default(), |db| {
        let mut q = db.prepare("SELECT b, c, data FROM messages0")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let digest = row_digest(r)?;
            let known = now.messages.contains(&digest)
                || last.is_some_and(|l| l.messages.contains(&digest));
            if !known && seen.insert(digest) {
                out.extend(store_message(r, st)?);
            }
        }
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    st.commit().map_err(|e| e.to_string())?;
    Ok(out)
}

fn row_digest(r: &rusqlite::Row) -> rusqlite::Result<u64> {
    let mut digest = Digest::new();
    for i in 0..3 {
        digest.add(r.get_ref(i)?);
    }
    Ok(digest.finish())
}

/// Records what a row of `kv_cache0` says about a server or channel.
fn learn_name(kind: &str, b: &Sql, c: &Sql, v: &Value, st: &State) -> state::Result<()> {
    match kind {
        "guilds" => st.learn_guild(&str_or(get(v, "id"), key(b)), &text(get(v, "name"))),
        "guild_channels" => {
            let cid = str_or(get(v, "id"), key(c));
            if is_dm_type(get(v, "type")) {
                let names = get(v, "rawRecipients")
                    .as_array()
                    .map(|r| {
                        r.iter()
                            .map(|u| user_name(u, &["globalName", "global_name", "username"]))
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                return st.learn_channel(&cid, "", &str_or(get(v, "name"), names), "dm");
            }
            let guild = str_or(get(v, "guild_id"), key(b));
            st.learn_channel(&cid, &guild, &text(get(v, "name")), "guild")?;
            if is_thread_type(get(v, "type")) {
                st.learn_thread(&cid, &thread_parent(v))?;
            }
            Ok(())
        }
        _ => {
            let Some(rs) = read_state(v) else {
                return Ok(());
            };
            if !rs.guild_id.is_empty() {
                st.learn_channel(&rs.channel_id, &rs.guild_id, "", "guild")?;
            }
            if rs.thread {
                st.learn_thread(&rs.channel_id, "")?;
            }
            Ok(())
        }
    }
}

/// The message in a row (b, c, data) of `messages0`; learns its channel's server. None if it
/// is malformed.
fn store_message(r: &rusqlite::Row, st: &State) -> state::Result<Option<Message>> {
    let Some((d, m)) = parse_stored(&key(&r.get(1)?), &r.get(2)?) else {
        return Ok(None);
    };
    learn_starter(&d, &m.channel_id, st)?;
    let guild = str_or(get(&d, "guild_id"), key(&r.get(0)?));
    if !guild.is_empty() {
        st.learn_channel(&m.channel_id, &guild, "", "guild")?;
    } else if st.channel(&m.channel_id)?.2 != "guild" {
        // Stored with no server: a DM or group DM, even if guild_channels has not named it.
        st.learn_channel(&m.channel_id, "", "", "dm")?;
    }
    Ok(Some(m))
}

/// The API's message object and the message.
fn parse_stored(channel: &str, data: &Sql) -> Option<(Value, Message)> {
    let mut v = kv_json(data)?;
    let d = v.as_object_mut()?.get_mut("message")?.take();
    let mut m = to_message(&d).ok()?;
    // Column d can be a local sort key. Check the envelope and channel
    // partition instead. The envelope can use an integer for channelId.
    let same = |field: &str, id: &str| v.get(field).is_none_or(|x| text(x) == id);
    if (!channel.is_empty() && channel != m.channel_id)
        || !same("id", &m.message_id)
        || !same("channelId", &m.channel_id)
    {
        return None;
    }
    m.source = "app-db".into();
    m.reactions_known = false;
    Some((d, m))
}

/// Adds an `event=reaction` copy of each message whose reactions differ from the ones last
/// sent, with the capture time as its version, and gives copies from the app's store the
/// reactions last queued. Returns the baseline to save atomically with the outbox.
pub fn reaction_rows(
    ready: &mut Vec<Message>,
    st: &State,
    now_ms: i64,
) -> state::Result<Vec<(String, String, i64)>> {
    // A time ahead of now came from a wrong clock and says nothing about what is newer.
    let seen = |ms: i64| if ms > now_ms + 60_000 { 0 } else { ms };
    let mut versions: IndexMap<String, Vec<usize>> = IndexMap::new();
    for (i, m) in ready.iter().enumerate() {
        if m.event != "delete" {
            versions.entry(m.message_id.clone()).or_default().push(i);
        }
    }
    let mut record = Vec::new();
    for (id, rows) in versions {
        let (prev, received) = st.reaction_baseline(&id)?;
        let received = seen(received);
        let prev: Option<Vec<Value>> = prev.and_then(|r| serde_json::from_str(&r).ok());
        let freshest = rows
            .iter()
            .copied()
            .filter(|&i| ready[i].reactions_known && seen(ready[i].reactions_ms) >= received)
            .max_by_key(|&i| (seen(ready[i].reactions_ms), ready[i].version));
        let reactions = match freshest {
            Some(i) => ready[i].reactions.clone(),
            None => match prev.as_ref() {
                Some(r) => r.clone(),
                None => continue,
            },
        };
        // The highest version stands for the message, and it can be an edit from
        // the app's store. Give every version the same freshest observed count.
        for &i in &rows {
            ready[i].reactions.clone_from(&reactions);
        }
        let Some(i) = freshest else { continue };
        let observed = seen(ready[i].reactions_ms);
        let changed = prev.as_ref() != Some(&reactions);
        if !changed && received == observed {
            continue;
        }
        let latest = rows
            .into_iter()
            .max_by_key(|&j| ready[j].version)
            .unwrap_or(i);
        let m = &ready[latest];
        if changed && (prev.is_some() || (!m.reactions.is_empty() && st.was_sent(&m.key())?)) {
            let mut r = m.clone();
            r.event = "reaction".into();
            // A changed count can arrive with a delayed edit, and the clock can be wrong.
            let newest = st.newest_version("discord", &m.chat_id, &m.channel_id, &id)?;
            r.version = now_ms.max(newest.max(m.version).saturating_add(1));
            ready.push(r);
        }
        record.push((id, Value::Array(reactions).to_string(), observed));
    }
    // Keep receipt metadata in pending records until resolution. Once the baseline
    // is staged alongside the outbox, a receipt time alone must not change the
    // queued payload and reset its HTTP 413 retry delay.
    for m in ready {
        m.reactions_known = false;
        m.reactions_ms = 0;
    }
    Ok(record)
}

/// What the app knows of how far a channel is read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReadState {
    pub channel_id: String,
    pub guild_id: String,
    /// The channel's newest message, kept current in the background.
    pub last: u64,
    /// The newest message the user has read, on any device as of the app's last start.
    pub ack: u64,
    pub thread: bool,
    pub active_thread: bool,
}

fn read_state(d: &Value) -> Option<ReadState> {
    let id = |v: &Value| snowflake(&text(v)).unwrap_or(0);
    let channel_id = text(get(d, "channelId"));
    snowflake(&channel_id)?;
    Some(ReadState {
        channel_id,
        guild_id: str_or(get(d, "_guildId"), String::new()),
        last: id(get(d, "_lastMessageId")),
        ack: id(get(d, "_ackMessageId")),
        thread: truthy(get(d, "_isThread")),
        active_thread: truthy(get(d, "_isActiveThread")),
    })
}

fn read_states_in(con: &Connection) -> rusqlite::Result<Vec<ReadState>> {
    let mut q = con.prepare("SELECT data FROM kv_cache0 WHERE a = ?")?;
    let rows = q.query_map([&b"\x07read_states"[..]], |r| r.get::<_, Sql>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.extend(kv_json(&r?).as_ref().and_then(read_state));
    }
    Ok(out)
}

/// A channel as the app keeps it: a server's, or a DM or group DM (no server, type 1 or 3).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GuildChannel {
    pub id: String,
    pub guild_id: String,
    pub kind: i64,
    pub parent_id: String,
    pub last: u64,
    /// A message request or spam DM.
    pub request: bool,
}

/// Read states and channels, DMs included, from a copy of the app's store.
pub fn read_store(db_path: &Path) -> Result<(Vec<ReadState>, Vec<GuildChannel>), String> {
    let e = |e: rusqlite::Error| e.to_string();
    let con = crate::open_copy(db_path).map_err(e)?;
    let states = read_states_in(&con).map_err(e)?;
    let mut q = con
        .prepare("SELECT b, data FROM kv_cache0 WHERE a = ?")
        .map_err(e)?;
    let rows = q
        .query_map([&b"\x07guild_channels"[..]], |r| {
            Ok((r.get::<_, Sql>(0)?, r.get::<_, Sql>(1)?))
        })
        .map_err(e)?;
    let mut channels = Vec::new();
    for r in rows {
        let (b, data) = r.map_err(e)?;
        let Some(d) = kv_json(&data) else { continue };
        let s = |k: &str| {
            if truthy(get(&d, k)) {
                text(get(&d, k))
            } else {
                String::new()
            }
        };
        // These become part of a shell command run as root. Accept nothing
        // from the app's own database but the IDs Discord assigns.
        let (id, guild_id) = (s("id"), str_or(get(&d, "guild_id"), key(&b)));
        let numeric = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
        if !numeric(&id) || !(guild_id.is_empty() || guild_id == "@me" || numeric(&guild_id)) {
            continue;
        }
        channels.push(GuildChannel {
            id,
            guild_id,
            kind: crate::json::as_int(get(&d, "type")).unwrap_or(-1),
            parent_id: thread_parent(&d),
            last: snowflake(&s("lastMessageId")).unwrap_or(0),
            request: truthy(get(&d, "isMessageRequest")) || truthy(get(&d, "isSpam")),
        });
    }
    Ok((states, channels))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_with_and_without_offsets_are_parsed() {
        assert_eq!(
            iso_ms("2025-01-01T00:00:00.000000+00:00"),
            Some(1735689600000)
        );
        assert_eq!(
            iso_ms("2025-12-12T08:00:00.123000+00:00"),
            Some(1765526400123)
        );
        assert_eq!(iso_ms("2025-01-01T00:00:00.1234567Z"), Some(1735689600123));
        assert_eq!(iso_ms("2025-01-01T05:30:00+05:30"), Some(1735689600000));
        assert_eq!(iso_ms("2025-01-01"), Some(1735689600000));
        assert_eq!(iso_ms("nope"), None);
    }

    #[test]
    fn only_discords_own_api_is_recognised() {
        assert_eq!(
            api_path("https://discord.com/api/v9/channels/1/messages?limit=25"),
            Some("/channels/1/messages")
        );
        assert_eq!(
            api_path("https://canary.discordapp.com/api/users/@me/guilds"),
            Some("/users/@me/guilds")
        );
        assert_eq!(api_path("https://cdn.discordapp.net/x"), None);
        assert_eq!(api_path("https://evil.com/discord.com/api/x"), None);
    }
}

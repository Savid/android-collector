//! Reads Signal's "Export chat history" output (signal-export-*/main.jsonl).
//!
//! Each line is one frame of Signal's backup format (libsignal backup.proto) in protobuf JSON:
//! first BackupInfo, then account, recipient and chat frames, then chatItem frames. Recipient
//! and chat IDs are numbered per export, and the exporter clears group master keys, so this
//! derives stable IDs: a person is their ACI (else phone number), a message is its author plus
//! the time it was first sent (Signal's own message identity), and a group is the chat its
//! messages were first sent under, else a hash of its oldest message.

use std::collections::HashMap;
use std::path::Path;

use base64::Engine;
use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use crate::Stats;
use crate::json::{get, or, text, truthy};
use crate::record::Message;
use crate::state::State;

fn uuid(b64: &Value) -> String {
    if !truthy(b64) {
        return String::new();
    }
    let clean: String = text(b64)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/'))
        .collect();
    let raw = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(clean.as_bytes())
        .unwrap_or_default();
    let h: String = crate::hex(&raw);
    if raw.len() == 16 {
        format!(
            "{}-{}-{}-{}-{}",
            &h[0..8],
            &h[8..12],
            &h[12..16],
            &h[16..20],
            &h[20..32]
        )
    } else {
        h
    }
}

fn full(given: &Value, family: &Value) -> String {
    [given, family]
        .into_iter()
        .filter(|v| truthy(v))
        .map(text)
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) const NO_TIME: &str = "items without a usable time";

/// A protobuf-JSON number, often a string.
fn int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(*b as i64),
        _ => None,
    }
}

/// Marks a message whose text goes on in a file of its own.
pub(crate) const LONG_TEXT: &str = "signal.long_text_truncated";

/// `me` is the name of the account, the only one whose ACI an export leaves out.
fn with_mentions(t: &Value, names_by_aci: &HashMap<String, String>, me: &str) -> String {
    let number = |r: &Value, k: &str| r.get(k).and_then(int).unwrap_or(0);
    let mentions = get(t, "bodyRanges")
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| truthy(get(r, "mentionAci")))
        .map(|r| {
            let name = names_by_aci.get(&uuid(get(r, "mentionAci")));
            let name = name.map_or(me, String::as_str).to_string();
            (number(r, "start"), number(r, "length"), name)
        })
        .collect();
    place_mentions(&text(or(get(t, "body"), &Value::Null)), mentions)
}

/// Puts `@name` where Signal keeps a placeholder: (start, length, name), in UTF-16 units.
/// The sender picks the places, so they can be outside the text or overlap.
pub(crate) fn place_mentions(body: &str, mut mentions: Vec<(i64, i64, String)>) -> String {
    let mut units: Vec<u16> = body.encode_utf16().collect();
    mentions.sort_by_key(|(start, ..)| std::cmp::Reverse(*start));
    let mut free = units.len() as i64;
    for (start, length, name) in mentions {
        let name = if name.is_empty() { "unknown" } else { &name };
        let a = start.clamp(0, free);
        let b = start.saturating_add(length).clamp(a, free);
        units.splice(a as usize..b as usize, format!("@{name}").encode_utf16());
        free = a;
    }
    String::from_utf16_lossy(&units)
}

/// Lines ending in \n, \r\n or \r.
fn lines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\n' || b[i] == b'\r' {
            out.push(&s[start..i]);
            if b[i] == b'\r' && i + 1 < b.len() && b[i + 1] == b'\n' {
                i += 1;
            }
            start = i + 1;
        }
        i += 1;
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

pub fn read(path: &Path, st: &State, account: &str) -> Result<(Vec<Message>, Stats), String> {
    let content = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    parse(&content, st, account, false).map(|export| (export.messages, export.stats))
}

pub(crate) struct Export {
    pub messages: Vec<Message>,
    pub stats: Stats,
    pub backup_ms: i64,
    pub withheld: Vec<(String, String)>,
}

/// Whether a message is not to be stored: view-once, or without `keep` disappearing.
fn restricted(item: &Value, keep: bool) -> bool {
    let revisions = get(item, "revisions").as_array().into_iter().flatten();
    revisions.chain([item]).any(|v| {
        v.get("viewOnceMessage").is_some()
            || !keep
                && [
                    "expiresInMs",
                    "expireStartDate",
                    "expiresIn",
                    "expireStartedAt",
                ]
                .iter()
                .any(|k| {
                    v.get(k)
                        .is_some_and(|n| n.as_u64() != Some(0) && n.as_str() != Some("0"))
                })
    })
}

pub(crate) fn parse(
    content: &str,
    st: &State,
    account: &str,
    keep: bool,
) -> Result<Export, String> {
    let mut stats = Stats::new();
    let mut backup_time: i64 = 0;
    let mut self_name = String::new();
    let mut people: IndexMap<String, (String, String)> = IndexMap::new(); // recipient id -> (stable id, name)
    let mut groups: HashMap<String, String> = HashMap::new(); // recipient id -> title
    let mut kinds: IndexMap<String, String> = IndexMap::new(); // recipient id -> contact | group | self | ...
    let mut chats: HashMap<String, String> = HashMap::new(); // chat id -> recipient id
    let mut items: IndexMap<String, Vec<Value>> = IndexMap::new(); // chat id -> chatItems

    for (n, line) in lines(content).into_iter().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(frame) = serde_json::from_str::<Value>(line) else {
            return Err(format!("invalid Signal export frame on line {}", n + 1));
        };
        let f = frame
            .as_object()
            .ok_or_else(|| format!("invalid Signal frame on line {}", n + 1))?;
        if n == 0 && f.contains_key("backupTimeMs") {
            backup_time = int(&f["backupTimeMs"]).unwrap_or(0);
        } else if let Some(a) = f.get("account") {
            self_name = full(get(a, "givenName"), get(a, "familyName"));
        } else if let Some(r) = f.get("recipient") {
            let rid = text(get(r, "id"));
            if let Some(c) = r.get("contact") {
                let nick = get(c, "nickname");
                let e164 = get(c, "e164");
                let plus = if truthy(e164) {
                    format!("+{}", text(e164))
                } else {
                    String::new()
                };
                let name = [
                    full(get(nick, "given"), get(nick, "family")),
                    full(get(c, "systemGivenName"), get(c, "systemFamilyName")),
                    full(get(c, "profileGivenName"), get(c, "profileFamilyName")),
                    text(get(c, "username")),
                    plus.clone(),
                ]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or_default();
                let aci = uuid(get(c, "aci"));
                let sid = if !aci.is_empty() {
                    aci
                } else if !plus.is_empty() {
                    plus
                } else {
                    format!("pni:{}", uuid(get(c, "pni")))
                };
                people.insert(rid.clone(), (sid, name));
                kinds.insert(rid, "contact".into());
            } else if let Some(g) = r.get("group") {
                groups.insert(
                    rid.clone(),
                    text(get(get(get(g, "snapshot"), "title"), "title")),
                );
                kinds.insert(rid, "group".into());
            } else {
                let k = r
                    .as_object()
                    .and_then(|o| o.keys().find(|k| *k != "id").cloned())
                    .unwrap_or("unknown".into());
                kinds.insert(rid, k);
            }
        } else if let Some(c) = f.get("chat") {
            chats.insert(text(get(c, "id")), text(get(c, "recipientId")));
        } else if let Some(ci) = f.get("chatItem") {
            if !ci.is_object()
                || ci.get("chatId").is_none()
                || ci.get("authorId").is_none()
                || ci.get("revisions").is_some_and(|rs| !rs.is_array())
            {
                return Err(format!("invalid Signal chat item on line {}", n + 1));
            }
            // The sender picks the time. One bad item must not hold back all of Signal.
            let mut dated = get(ci, "revisions")
                .as_array()
                .into_iter()
                .flatten()
                .chain([ci]);
            if dated.any(|v| v.get("dateSent").and_then(int).is_none_or(|t| t <= 0)) {
                stats.add(NO_TIME, 1);
                continue;
            }
            items
                .entry(text(get(ci, "chatId")))
                .or_default()
                .push(ci.clone());
        }
    }

    if backup_time <= 0 || (!items.is_empty() && chats.is_empty()) {
        return Err("missing Signal export header or chat map".into());
    }
    if items.is_empty() && stats.get(NO_TIME) > 0 {
        return Err("no Signal item has a usable time, the format may have changed".into());
    }
    // A syntactically valid partial backup must not be acknowledged or deleted.
    for (chat, rows) in &items {
        let rid = chats
            .get(chat)
            .ok_or("Signal item references a missing chat")?;
        if !kinds.contains_key(rid) {
            return Err("Signal chat references a missing recipient".into());
        }
        for item in rows {
            if !kinds.contains_key(&text(get(item, "authorId"))) {
                return Err("Signal item references a missing author".into());
            }
        }
    }
    for (rid, k) in &kinds {
        if k == "self" {
            people.insert(rid.clone(), ("self".into(), self_name.clone()));
        }
    }
    let names_by_aci: HashMap<String, String> = people.values().cloned().collect();

    let who = |rid: &Value| -> (String, String) {
        let r = text(rid);
        people
            .get(&r)
            .cloned()
            .unwrap_or((format!("recipient:{r}"), String::new()))
    };
    let first_rev = |ci: &Value| -> Value {
        get(ci, "revisions")
            .as_array()
            .filter(|a| !a.is_empty())
            .map(|a| a[0].clone())
            .unwrap_or_else(|| ci.clone())
    };
    let msg_id = |ci: &Value| -> String {
        format!(
            "{}:{}",
            who(get(ci, "authorId")).0,
            text(get(&first_rev(ci), "dateSent"))
        )
    };

    // The same author and time in two chats identifies neither of them.
    let mut owners = HashMap::<String, Option<&String>>::new();
    for (chat, cis) in &items {
        for ci in cis {
            owners
                .entry(msg_id(ci))
                .and_modify(|c| *c = c.filter(|c| *c == chat))
                .or_insert(Some(chat));
        }
    }

    let mut out = Vec::new();
    let mut withheld = Vec::new();
    for (chat, cis) in &items {
        let rid = chats.get(chat).cloned().unwrap_or_default();
        let kind = kinds.get(&rid).cloned();
        let (chat_id, chat_name) = match kind.as_deref() {
            Some("contact") => who(&Value::String(rid.clone())),
            Some("self") => ("self".into(), "Note to Self".into()),
            Some("group") => {
                let unique = |ci: &&Value| owners[&msg_id(ci)].is_some();
                let ids: Vec<String> = cis.iter().filter(unique).map(msg_id).collect();
                let sent = |ci: &&Value| int(get(&first_rev(ci), "dateSent")).unwrap_or(0);
                let oldest = cis
                    .iter()
                    .filter(unique)
                    .filter(|ci| !restricted(ci, keep))
                    .min_by_key(sent)
                    .or_else(|| {
                        cis.iter()
                            .filter(|ci| !restricted(ci, keep))
                            .min_by_key(sent)
                    })
                    .or_else(|| cis.iter().min_by_key(sent))
                    .unwrap();
                let id = match st.group_of(&ids).map_err(|e| e.to_string())? {
                    Some(c) => c,
                    None => format!("group:{}", &crate::sha256(msg_id(oldest))[..16]),
                };
                (id, groups.get(&rid).cloned().unwrap_or_default())
            }
            other => {
                stats.add(
                    &format!(
                        "skipped {} chats",
                        other.filter(|k| !k.is_empty()).unwrap_or("unknown")
                    ),
                    1,
                );
                continue;
            }
        };

        for ci in cis {
            let mut mid = msg_id(ci);
            let (author_id, author_name) = who(get(ci, "authorId"));
            let mut revisions: Vec<Value> =
                get(ci, "revisions").as_array().cloned().unwrap_or_default();
            revisions.push(ci.clone());
            let mut sent = int(get(&revisions[0], "dateSent")).unwrap_or(0);
            let deleted = ["remoteDeletedMessage", "adminDeletedMessage"]
                .iter()
                .any(|by| ci.get(by).is_some());
            // Signal keeps only the last revision then, and forgets which message it was of.
            if deleted
                && let Some(first) = st
                    .signal_first_sent(&chat_id, &author_id, sent)
                    .map_err(|e| e.to_string())?
            {
                sent = first;
                mid = format!("{author_id}:{sent}");
            }
            if restricted(ci, keep) {
                withheld.push((chat_id.clone(), mid));
                stats.add("skipped disappearing or view-once", 1);
                continue;
            }
            let base = |version: i64, event: &str| {
                let mut m = Message::new(
                    "signal",
                    chat_id.clone(),
                    mid.clone(),
                    sent,
                    version,
                    "export",
                );
                m.event = event.into();
                m.chat_name = chat_name.clone();
                m.author_id = author_id.clone();
                m.author_name = author_name.clone();
                m.account = account.into();
                m
            };
            if deleted {
                let deletion = st.deletion(base(backup_time, "delete"));
                out.extend(deletion.map_err(|e| e.to_string())?);
                continue;
            }
            let before = out.len();
            for (i, rev) in revisions.iter().enumerate() {
                let mut m = base(
                    int(get(rev, "dateSent")).unwrap_or(0),
                    if i > 0 { "edit" } else { "message" },
                );
                if let Some(sm) = rev.get("standardMessage") {
                    m.text = with_mentions(get(sm, "text"), &names_by_aci, &self_name);
                    if let Some(atts) = get(sm, "attachments").as_array() {
                        m.attachments = atts
                            .iter()
                            .map(|a| {
                                let p = get(a, "pointer");
                                json!({"type": get(p, "contentType"), "name": get(p, "fileName"), "size": get(get(p, "locatorInfo"), "size")})
                            })
                            .collect();
                    }
                    let q = get(sm, "quote");
                    if truthy(get(q, "targetSentTimestamp")) {
                        m.reply_to = format!(
                            "{}:{}",
                            who(get(q, "authorId")).0,
                            text(get(q, "targetSentTimestamp"))
                        );
                    }
                    let mut counts: IndexMap<String, (Value, i64)> = IndexMap::new();
                    if let Some(rs) = get(sm, "reactions").as_array() {
                        for r in rs {
                            let e = get(r, "emoji").clone();
                            counts
                                .entry(serde_json::to_string(&e).unwrap_or_default())
                                .or_insert((e, 0))
                                .1 += 1;
                        }
                    }
                    m.reactions = counts
                        .into_values()
                        .map(|(e, c)| json!({"emoji": e, "count": c}))
                        .collect();
                    if truthy(get(sm, "longText")) {
                        m.extra.insert(LONG_TEXT.into(), json!("true"));
                    }
                } else if let Some(sk) = rev.get("stickerMessage") {
                    m.text = text(get(get(sk, "sticker"), "emoji"));
                    m.attachments = vec![json!({"type": "sticker"})];
                } else {
                    let keys: Vec<&String> = rev
                        .as_object()
                        .map(Map::keys)
                        .map(Iterator::collect)
                        .unwrap_or_default();
                    let what = keys
                        .into_iter()
                        .find(|k| {
                            k.ends_with("Message")
                                || k.ends_with("Notification")
                                || k.ends_with("Badge")
                                || *k == "poll"
                        })
                        .map(String::as_str)
                        .unwrap_or("other");
                    // Never emit only the earlier text of an unsupported edit chain.
                    out.truncate(before);
                    stats.add(&format!("skipped {what}"), 1);
                    break;
                }
                out.push(m);
            }
        }
    }
    stats.set("messages", out.len() as i64);
    Ok(Export {
        messages: out,
        stats,
        backup_ms: backup_time,
        withheld,
    })
}

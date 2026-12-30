//! One version of a chat message, or a file of one, as it goes into a log record.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

use crate::{files::File, json::canonical};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Message {
    /// Resource service.name: discord, telegram, signal.
    pub platform: String,
    /// Server, group or DM; see the README for each platform.
    pub chat_id: String,
    pub message_id: String,
    /// Becomes timeUnixNano.
    pub sent_ms: i64,
    /// Edit time in ms, else sent time; for a delete, when it was first seen.
    pub version: i64,
    /// capture.source: http-cache, app-db, export.
    pub source: String,
    /// message | edit | delete | reaction | file. The log record's event name is chat.<this>.
    pub event: String,
    pub text: String,
    pub chat_name: String,
    pub channel_id: String,
    pub channel_name: String,
    pub author_id: String,
    pub author_name: String,
    pub reply_to: String,
    pub attachments: Vec<Value>,
    pub reactions: Vec<Value>,
    /// Whether `reactions` was read from the source; Discord's app store never has them.
    #[serde(skip_serializing_if = "is_default")]
    pub reactions_known: bool,
    /// OkHttp receipt time, independent of the message's edit timestamp.
    #[serde(skip_serializing_if = "is_default")]
    pub reactions_ms: i64,
    /// Queue eligibility only. Includes Telegram rows with unverified expiry.
    #[serde(skip)]
    pub expiring: bool,
    /// More attributes, platform-specific.
    pub extra: Map<String, Value>,
    /// Resource chat.account: whose account this copy came from.
    pub account: String,
    /// Files to store. Their links expire, so they are not part of the record.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<File>,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    value == &T::default()
}

impl Message {
    pub fn new(
        platform: &str,
        chat_id: String,
        message_id: String,
        sent_ms: i64,
        version: i64,
        source: &str,
    ) -> Self {
        Message {
            platform: platform.into(),
            chat_id,
            message_id,
            sent_ms,
            version,
            source: source.into(),
            event: "message".into(),
            ..Default::default()
        }
    }

    /// Identifies this version of the message, whatever its content.
    pub fn key(&self) -> String {
        [
            self.platform.as_str(),
            &self.chat_id,
            &self.channel_id,
            &self.message_id,
            &self.version.to_string(),
            &self.event,
        ]
        .join("\x1f")
    }

    /// The log record's attributes, in a fixed order; empty strings are left out.
    pub fn attributes(&self) -> Vec<(String, String)> {
        let mut a: Vec<(String, String)> = [
            ("chat.id", &self.chat_id),
            ("chat.name", &self.chat_name),
            ("channel.id", &self.channel_id),
            ("channel.name", &self.channel_name),
            ("message.id", &self.message_id),
            ("message.reply_to", &self.reply_to),
            ("author.id", &self.author_id),
            ("author.name", &self.author_name),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
        a.push(("message.version".into(), self.version.to_string()));
        a.push(("capture.source".into(), self.source.clone()));
        if !self.attachments.is_empty() {
            a.push((
                "message.attachments".into(),
                canonical(Value::Array(self.attachments.clone())),
            ));
        }
        if !self.reactions.is_empty() {
            a.push((
                "message.reactions".into(),
                canonical(Value::Array(self.reactions.clone())),
            ));
        }
        for (k, v) in &self.extra {
            let empty = match v {
                Value::Null => true,
                Value::String(s) => s.is_empty(),
                Value::Array(x) => x.is_empty(),
                Value::Object(x) => x.is_empty(),
                _ => false,
            };
            if empty {
                continue;
            }
            let s = match v {
                Value::String(s) => s.clone(),
                other => canonical(other.clone()),
            };
            set(&mut a, k, s);
        }
        a.retain(|(_, v)| !v.is_empty());
        a
    }

    /// What `sent` stores for this key. A Discord row is not sent again when only its
    /// reactions change: that is a new `reaction` row instead.
    pub fn sent_hash(&self) -> String {
        if self.platform == "signal" {
            // Its database and its exports hold the same messages. One is enough.
            let mut m = self.clone();
            m.source = "export".into();
            return m.content_hash();
        }
        if self.platform == "discord" && !self.reactions.is_empty() {
            let mut m = self.clone();
            m.reactions.clear();
            return m.content_hash();
        }
        self.content_hash()
    }

    /// The record's `log.record.uid`. A repeated delivery has the same one, and any change
    /// in what is sent gives another.
    pub fn content_hash(&self) -> String {
        let attributes: BTreeMap<_, _> = self.attributes().into_iter().collect();
        let content = serde_json::json!([
            self.platform,
            self.account,
            self.event,
            self.sent_ms,
            self.text,
            attributes
        ]);
        crate::sha256(content.to_string())
    }
}

/// Sets a key in an ordered list of pairs.
fn set(a: &mut Vec<(String, String)>, k: &str, v: String) {
    match a.iter_mut().find(|(key, _)| key == k) {
        Some(slot) => slot.1 = v,
        None => a.push((k.to_string(), v)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn uid_follows_the_content_and_nothing_else() {
        let mut m = Message::new("discord", "9".into(), "7".into(), 1000, 1000, "app-db");
        m.extra
            .insert("message.embeds".into(), json!([{"a": 1, "b": 2}]));
        let uid = m.content_hash();
        let same = |change: fn(&mut Message)| {
            let mut m = m.clone();
            change(&mut m);
            m.content_hash() == uid
        };
        assert!(same(|m| {
            m.extra
                .insert("message.embeds".into(), json!([{"b": 2, "a": 1}]));
        }));
        assert!(same(|m| m.files = vec![File::default()]));
        assert!(!same(|m| m.text = "new".into()));
        assert!(!same(|m| m.event = "delete".into()));
        assert!(!same(|m| m.account = "other".into()));
        assert!(!same(|m| m.reactions = vec![json!({"emoji": "👍"})]));
    }

    #[test]
    fn a_signal_message_is_sent_once_from_either_source() {
        let from = |source| Message::new("signal", "1".into(), "2".into(), 3, 3, source);
        assert_eq!(from("app-db").sent_hash(), from("export").sent_hash());
    }
}

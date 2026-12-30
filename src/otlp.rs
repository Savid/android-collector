//! Sends messages to the collector as OTLP/HTTP JSON logs (POST /v1/logs).

use std::time::{SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::record::Message;

/// The instrumentation scope for records from this worker.
pub const SCOPE_NAME: &str = env!("CARGO_PKG_NAME");
pub const SCOPE_VERSION: &str = env!("CARGO_PKG_VERSION");

fn kv(attrs: &[(String, String)]) -> Value {
    Value::Array(
        attrs
            .iter()
            .map(|(k, v)| json!({"key": k, "value": {"stringValue": v}}))
            .collect(),
    )
}

pub fn payload(messages: &[Message], device: &str) -> Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .to_string();
    let mut by_resource: IndexMap<(&str, &str), Vec<&Message>> = IndexMap::new();
    for m in messages {
        by_resource
            .entry((m.platform.as_str(), m.account.as_str()))
            .or_default()
            .push(m);
    }
    let mut resource_logs = Vec::new();
    for ((platform, account), msgs) in by_resource {
        let resource: Vec<(String, String)> = [
            ("service.name", platform),
            ("chat.account", account),
            ("capture.device", device),
        ]
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let records: Vec<Value> = msgs
            .iter()
            .map(|m| {
                let mut attributes = m.attributes();
                attributes.push(("log.record.uid".into(), m.content_hash()));
                json!({
                    "timeUnixNano": nanos(m.sent_ms),
                    "observedTimeUnixNano": now,
                    "eventName": format!("chat.{}", m.event),
                    "body": {"stringValue": m.text},
                    "attributes": kv(&attributes),
                })
            })
            .collect();
        resource_logs.push(json!({
            "resource": {"attributes": kv(&resource)},
            "scopeLogs": [{"scope": {"name": SCOPE_NAME, "version": SCOPE_VERSION}, "logRecords": records}],
        }));
    }
    json!({"resourceLogs": resource_logs})
}

/// A sender picks the time of a Signal message. One that does not fit would
/// make the receiver refuse the batch, and every later one with it. The
/// message ID and version still carry the original.
fn nanos(ms: i64) -> String {
    (ms.clamp(0, i64::MAX / 1_000_000) * 1_000_000).to_string()
}

#[derive(Debug)]
pub enum PostError {
    TooLarge,
    /// The receiver is up and does not accept what is in this request.
    Refused(String),
    Partial(u64),
    Other(String),
}
impl std::fmt::Display for PostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => f.write_str("collector answered 413"),
            Self::Partial(n) => write!(f, "collector rejected {n} records"),
            Self::Refused(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}
impl From<String> for PostError {
    fn from(msg: String) -> Self {
        Self::Other(msg)
    }
}

/// POSTs one batch; Err unless the receiver accepted every record. Bounds the request
/// before starting a write. A single large record still goes to the receiver, which
/// decides whether it can accept it.
pub fn post_batch(
    endpoint: &str,
    batch: &[Message],
    device: &str,
    headers: &[(String, String)],
) -> Result<(), PostError> {
    let data = serde_json::to_vec(&payload(batch, device)).map_err(|e| e.to_string())?;
    if batch.len() > 1 && data.len() > 1024 * 1024 {
        return Err(PostError::TooLarge);
    }
    match send(endpoint, &data, headers) {
        Err(PostError::Partial(n)) if n > batch.len() as u64 => {
            Err("invalid OTLP acknowledgement: more rejections than records"
                .to_string()
                .into())
        }
        result => result,
    }
}

fn send(endpoint: &str, data: &[u8], headers: &[(String, String)]) -> Result<(), PostError> {
    let mut h = vec![("Content-Type".to_string(), "application/json".to_string())];
    h.extend(headers.iter().cloned());
    let resp =
        crate::http::post(endpoint, &h, data).map_err(|e| format!("collector unreachable: {e}"))?;
    if resp.status == 413 {
        return Err(PostError::TooLarge);
    }
    if !(200..300).contains(&resp.status) {
        // Its answer may quote the messages, which must not reach the log.
        let why = format!("collector answered {}", resp.status);
        return Err(match resp.status {
            // OTLP does not have these retried: they are about the records.
            400 | 422 | 500 => PostError::Refused(why),
            _ => why.into(),
        });
    }
    acknowledgement(&resp.body)
}

// Require a JSON object at both levels. Untagged struct variants also reject
// positional arrays and duplicate fields, which a generic JSON value can hide.
#[derive(serde::Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Ack {
    Full {},
    Partial {
        #[serde(rename = "partialSuccess")]
        result: PartialSuccess,
    },
}

#[derive(serde::Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum PartialSuccess {
    Logs {
        #[serde(rename = "rejectedLogRecords", default = "zero")]
        rejected: Value,
        #[serde(rename = "errorMessage", default)]
        _message: String,
    },
}

fn zero() -> Value {
    Value::from(0)
}

fn acknowledgement(body: &[u8]) -> Result<(), PostError> {
    if body.is_empty() {
        return Ok(());
    }
    let ack: Ack =
        serde_json::from_slice(body).map_err(|e| format!("invalid OTLP acknowledgement: {e}"))?;
    let Ack::Partial {
        result: PartialSuccess::Logs { rejected, .. },
    } = ack
    else {
        return Ok(());
    };
    let rejected = match rejected {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
    .ok_or_else(|| "invalid OTLP acknowledgement: invalid rejectedLogRecords".to_string())?;
    if rejected != 0 {
        return Err(PostError::Partial(rejected));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::acknowledgement;

    #[test]
    fn accepts_empty_success_and_warnings_without_rejections() {
        for body in [
            "",
            "{}",
            r#"{"partialSuccess":{}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":0}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":"0","errorMessage":"warning"}}"#,
            r#"{"partialSuccess":{"errorMessage":"warning"}}"#,
        ] {
            assert!(acknowledgement(body.as_bytes()).is_ok(), "{body}");
        }
    }

    #[test]
    fn rejects_ambiguous_acknowledgements_and_nonzero_counts() {
        for body in [
            "{",
            "null",
            "[]",
            "true",
            r#"{"error":"receiver failed"}"#,
            r#"{"partialSuccess":null}"#,
            r#"{"partialSuccess":[]}"#,
            r#"{"partialSuccess":{"errorMessage":42}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":1,"rejectedLogRecords":0}}"#,
            r#"{"partialSuccess":{"rejectedLogRecords":1},"partialSuccess":{}}"#,
        ] {
            assert!(acknowledgement(body.as_bytes()).is_err(), "{body}");
        }
        for count in [
            "1",
            r#""1""#,
            "1.0",
            "-1",
            "null",
            "true",
            "[]",
            r#""bad""#,
            "18446744073709551616",
        ] {
            let body = format!(r#"{{"partialSuccess":{{"rejectedLogRecords":{count}}}}}"#);
            assert!(acknowledgement(body.as_bytes()).is_err(), "{body}");
        }
    }
}

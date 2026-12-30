//! android-collector: archives Telegram, Discord and Signal messages from a rooted Android phone
//! as OpenTelemetry logs (OTLP/HTTP JSON), and the files in them to an S3-compatible store. It
//! runs on the phone as root and reads the apps' files in place, never writing to them.

pub mod collect;
pub mod config;
pub mod discord;
pub mod files;
pub mod http;
pub mod json;
mod memory;
pub mod otlp;
pub mod record;
pub mod s3;
pub mod signal_db;
pub mod signal_export;
mod signal_key;
pub mod signal_visit;
pub mod state;
pub mod telegram;
pub mod telegram_visit;
pub mod tl;
pub mod visit;
pub mod visit_guard;
mod wal;
pub mod watch;

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

/// Counts of what a reader found or skipped.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stats(pub BTreeMap<String, i64>);

impl Stats {
    pub fn new() -> Stats {
        Stats::default()
    }

    pub fn add(&mut self, k: &str, n: i64) {
        *self.0.entry(k.to_string()).or_default() += n;
    }

    pub fn set(&mut self, k: &str, n: i64) {
        self.0.insert(k.to_string(), n);
    }

    pub fn get(&self, k: &str) -> i64 {
        self.0.get(k).copied().unwrap_or(0)
    }

    pub fn merge(&mut self, other: &Stats, prefix: &str) {
        for (k, v) in &other.0 {
            self.add(&format!("{prefix}{k}"), *v);
        }
    }

    /// "3 messages, 1 skipped unsent", or "" when nothing was counted.
    pub fn summary(&self) -> String {
        self.0
            .iter()
            .filter(|(_, v)| **v != 0)
            .map(|(k, v)| format!("{v} {k}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The SHA-256 of `data` in hex. ring uses the CPU's own instructions for it on ARM too.
pub fn sha256(data: impl AsRef<[u8]>) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, data.as_ref()))
}

pub(crate) fn hex(bytes: impl AsRef<[u8]>) -> String {
    use std::fmt::Write;
    let bytes = bytes.as_ref();
    let mut out = String::with_capacity(2 * bytes.len());
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Opens a private copy of an app's database. Writable, because SQLite needs that to read the
/// copied -wal file. Closing it would merge that file into the copy and force both to flash,
/// just before they are deleted.
pub(crate) fn open_copy(path: &std::path::Path) -> rusqlite::Result<rusqlite::Connection> {
    use rusqlite::{Connection, OpenFlags, config::DbConfig};
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    Ok(db)
}

/// A log line from any thread. println! would end the worker, and with it every
/// source, when the disk holding the log is full.
pub(crate) fn say(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stdout(), "{} {line}", stamp());
}

/// UTC time as 2026-12-14T21:40:05Z.
pub fn stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

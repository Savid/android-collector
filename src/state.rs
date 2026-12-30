//! Local state: what was sent, what Discord channels belong to, and how far files were read.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::record::Message;

/// How long a record the receiver did not accept lets the others go first.
const RETRY_SECONDS: i64 = 30 * 60;
/// The longest rest from a receiver that cannot be reached. Every sweep tries it once.
const RECEIVER_REST: i64 = 600;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sent(k TEXT PRIMARY KEY, h TEXT, platform TEXT, chat_id TEXT, message_id TEXT, event TEXT, at INTEGER);
CREATE INDEX IF NOT EXISTS sent_msg ON sent(platform, message_id);
CREATE TABLE IF NOT EXISTS pending(k TEXT PRIMARY KEY, channel_id TEXT, record TEXT, at INTEGER);
CREATE TABLE IF NOT EXISTS discord_channels(channel_id TEXT PRIMARY KEY, guild_id TEXT, name TEXT, kind TEXT);
CREATE TABLE IF NOT EXISTS discord_guilds(guild_id TEXT PRIMARY KEY, name TEXT);
CREATE TABLE IF NOT EXISTS marks(name TEXT PRIMARY KEY, value TEXT);
CREATE TABLE IF NOT EXISTS discord_threads(thread_id TEXT PRIMARY KEY, parent_id TEXT);
CREATE TABLE IF NOT EXISTS discord_reactions(message_id TEXT PRIMARY KEY, reactions TEXT);
CREATE TABLE IF NOT EXISTS signal_outbox(k TEXT PRIMARY KEY,record TEXT NOT NULL,chat_id TEXT NOT NULL,message_id TEXT NOT NULL,event TEXT NOT NULL,retry_at INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS signal_snapshots(k TEXT PRIMARY KEY, backup_ms INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS signal_cut(k TEXT PRIMARY KEY, hash TEXT NOT NULL, since_ms INTEGER) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS signal_pending_msg ON signal_outbox(message_id);
CREATE TABLE IF NOT EXISTS signal_withheld(chat TEXT, mid TEXT, PRIMARY KEY(chat,mid)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS signal_withheld_mid ON signal_withheld(mid);
CREATE TABLE IF NOT EXISTS telegram_timers(chat TEXT, mid TEXT, PRIMARY KEY(chat,mid)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS telegram_outbox(k TEXT PRIMARY KEY, record TEXT NOT NULL, retry_at INTEGER NOT NULL DEFAULT 0, expiring INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS discord_outbox(k TEXT PRIMARY KEY, record TEXT NOT NULL, deleted_id TEXT);
CREATE TABLE IF NOT EXISTS discord_oversize(k TEXT PRIMARY KEY, retry_at INTEGER NOT NULL);
CREATE TRIGGER IF NOT EXISTS discord_ack AFTER DELETE ON discord_outbox
BEGIN DELETE FROM discord_oversize WHERE k=OLD.k; END;
CREATE TRIGGER IF NOT EXISTS discord_resize AFTER UPDATE OF record ON discord_outbox
BEGIN DELETE FROM discord_oversize WHERE k=OLD.k; END;
CREATE UNIQUE INDEX IF NOT EXISTS discord_outbox_delete ON discord_outbox(deleted_id) WHERE deleted_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS discord_pages(chat TEXT, page TEXT, PRIMARY KEY(chat,page));
CREATE TABLE IF NOT EXISTS discord_visit(channel_id TEXT PRIMARY KEY, high TEXT);
CREATE TABLE IF NOT EXISTS files(id TEXT PRIMARY KEY, url TEXT NOT NULL, expires INTEGER, record TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'wanted', stored INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS files_by_state ON files(state, expires);
";

pub struct State {
    db: Connection,
}

pub type Result<T> = std::result::Result<T, rusqlite::Error>;

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn decode(record: String) -> Result<Message> {
    serde_json::from_str(&record).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn encode_page(p: &crate::discord::Page) -> Result<String> {
    serde_json::to_string(p).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

impl State {
    pub fn open(path: &Path) -> Result<State> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(60))?; // a visit and a run may overlap
        db.set_prepared_statement_cache_capacity(64);
        db.execute_batch(SCHEMA)?;
        Ok(State { db })
    }

    /// One row, from a statement that is prepared once. Scans ask the same thousands of times.
    fn row<T>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        read: impl FnOnce(&rusqlite::Row<'_>) -> Result<T>,
    ) -> Result<T> {
        self.db.prepare_cached(sql)?.query_row(params, read)
    }

    /// Counts every row this connection has written.
    pub(crate) fn changes(&self) -> u64 {
        self.db.total_changes()
    }

    pub fn begin(&self) -> Result<()> {
        if self.db.is_autocommit() {
            self.db.execute_batch("BEGIN")?;
        }
        Ok(())
    }

    pub fn commit(&self) -> Result<()> {
        if !self.db.is_autocommit() {
            self.db.execute_batch("COMMIT")?;
        }
        Ok(())
    }

    // --- sent messages

    /// The messages not sent yet, or sent with different content; the first of each key.
    pub fn unsent(&self, messages: &[Message]) -> Result<Vec<Message>> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut q = self.db.prepare_cached("SELECT h FROM sent WHERE k=?1 AND NOT EXISTS (SELECT 1 FROM discord_outbox WHERE k=?1) AND NOT EXISTS (SELECT 1 FROM telegram_outbox WHERE k=?1) AND NOT EXISTS (SELECT 1 FROM signal_outbox WHERE k=?1)")?;
        for m in messages {
            let k = m.key();
            if !seen.insert(k.clone()) {
                continue;
            }
            let h: Option<Option<String>> = q.query_row([&k], |r| r.get(0)).optional()?;
            if h.flatten().as_deref() != Some(m.sent_hash().as_str()) {
                out.push(m.clone());
            }
        }
        Ok(out)
    }

    /// Waits for its turn now. SQLite fails at once if a transaction that began by reading
    /// has to wait for another writer later.
    fn write(&self) -> Result<Transaction<'_>> {
        Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)
    }

    pub fn mark_sent(&self, messages: &[Message]) -> Result<()> {
        let at = now();
        self.commit()?;
        let tx = self.write()?;
        {
            let mut q = tx.prepare_cached("INSERT OR REPLACE INTO sent VALUES(?,?,?,?,?,?,?)")?;
            let mut ack = tx.prepare_cached("DELETE FROM discord_outbox WHERE k=?")?;
            let mut signal_ack = tx.prepare_cached("DELETE FROM signal_outbox WHERE k=?")?;
            let mut tg_ack = tx.prepare_cached("DELETE FROM telegram_outbox WHERE k=?")?;
            for m in messages {
                q.execute(params![
                    m.key(),
                    m.sent_hash(),
                    m.platform,
                    m.chat_id,
                    m.message_id,
                    m.event,
                    at
                ])?;
                if m.platform == "discord" {
                    ack.execute([m.key()])?;
                } else if m.platform == "telegram" {
                    tg_ack.execute([m.key()])?;
                } else if m.platform == "signal" {
                    signal_ack.execute([m.key()])?;
                }
            }
        }
        tx.commit()
    }

    /// The Signal group most of these messages were filed under before. An ID
    /// is an author and a time, so a direct message can share one. Never take
    /// a group's identity from such a chat.
    pub fn group_of(&self, message_ids: &[String]) -> Result<Option<String>> {
        let mut found = std::collections::BTreeMap::<String, i64>::new();
        for chunk in message_ids.chunks(500) {
            let marks = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT chat_id,count(DISTINCT message_id) FROM (
                 SELECT chat_id,message_id FROM sent WHERE platform='signal' AND message_id IN ({marks})
                 UNION ALL SELECT chat_id,message_id FROM signal_outbox WHERE message_id IN ({marks})
                 UNION ALL SELECT chat,mid FROM signal_withheld WHERE mid IN ({marks}))
                 WHERE chat_id GLOB 'group:*' GROUP BY chat_id"
            );
            let mut q = self.db.prepare(&sql)?;
            let mut rows = q.query(rusqlite::params_from_iter(chunk))?;
            while let Some(row) = rows.next()? {
                *found.entry(row.get(0)?).or_default() += row.get::<_, i64>(1)?;
            }
        }
        Ok(found.into_iter().max_by_key(|(_, n)| *n).map(|(id, _)| id))
    }

    pub fn delete_sent(&self, platform: &str, chat_id: &str, message_id: &str) -> Result<bool> {
        Ok(self.row(
                "SELECT 1 FROM sent WHERE platform=? AND chat_id=? AND message_id=? AND event='delete'
                 UNION ALL SELECT 1 FROM signal_outbox WHERE ?1='signal' AND chat_id=?2 AND message_id=?3 AND event='delete'
                 UNION ALL SELECT 1 FROM discord_outbox WHERE ?1='discord' AND deleted_id=?3 LIMIT 1",
                [platform, chat_id, message_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// A deletion, with a version above all others of the message. None if it is known.
    pub(crate) fn deletion(&self, mut m: Message) -> Result<Option<Message>> {
        if self.delete_sent(&m.platform, &m.chat_id, &m.message_id)? {
            return Ok(None);
        }
        let newest = self.newest_version(&m.platform, &m.chat_id, "", &m.message_id)?;
        m.version = m.version.max(newest.max(m.sent_ms).saturating_add(1));
        Ok(Some(m))
    }

    pub fn was_sent(&self, key: &str) -> Result<bool> {
        Ok(self
            .row("SELECT 1 FROM sent WHERE k=?", [key], |_| Ok(()))
            .optional()?
            .is_some())
    }

    /// (message id, event) of every record sent for one Discord channel.
    pub fn archived(&self, chat_id: &str, channel_id: &str) -> Result<Vec<(String, String)>> {
        let lo = format!("discord\x1f{chat_id}\x1f{channel_id}\x1f");
        let hi = format!("discord\x1f{chat_id}\x1f{channel_id}\x20");
        let mut q = self
            .db
            .prepare_cached("SELECT DISTINCT message_id, event FROM sent WHERE k >= ? AND k < ?")?;
        let rows = q.query_map([lo, hi], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /// The highest version of a message seen so far. A delete must exceed it to count.
    pub fn newest_version(
        &self,
        platform: &str,
        chat: &str,
        channel: &str,
        id: &str,
    ) -> Result<i64> {
        let lo = format!("{platform}\x1f{chat}\x1f{channel}\x1f{id}\x1f");
        let hi = format!("{platform}\x1f{chat}\x1f{channel}\x1f{id}\x20");
        let mut q = self.db.prepare_cached(
            "SELECT k FROM sent WHERE k>=?1 AND k<?2
             UNION ALL SELECT k FROM discord_outbox WHERE k>=?1 AND k<?2
             UNION ALL SELECT k FROM signal_outbox WHERE k>=?1 AND k<?2",
        )?;
        let mut rows = q.query([lo, hi])?;
        let mut newest = 0;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let version = key.split('\x1f').nth(4).and_then(|v| v.parse().ok());
            newest = newest.max(version.unwrap_or(0));
        }
        Ok(newest)
    }

    /// A single snapshot avoids a hole if the watcher commits between the two reads.
    pub fn known_discord(&self, chat: &str, channel: &str) -> Result<Vec<(String, String)>> {
        let lo = format!("discord\x1f{chat}\x1f{channel}\x1f");
        let hi = format!("discord\x1f{chat}\x1f{channel}\x20");
        let mut q = self.db.prepare_cached(
            "SELECT DISTINCT message_id,event,NULL FROM sent WHERE k>=?1 AND k<?2
            UNION ALL SELECT NULL,NULL,record FROM discord_outbox WHERE k>=?1 AND k<?2",
        )?;
        q.query_map([lo, hi], |r| {
            if let Some(row) = r.get::<_, Option<String>>(2)? {
                let m = decode(row)?;
                Ok((m.message_id, m.event))
            } else {
                Ok((r.get(0)?, r.get(1)?))
            }
        })?
        .collect()
    }

    /// A partial batch can contain the oldest anchor or bridge two delivered ranges.
    pub(crate) fn history_pending(&self, chat: &str, channel: &str) -> Result<bool> {
        self.db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM discord_outbox WHERE k>=?1 AND k<?2
             AND (k GLOB '*message' OR k GLOB '*edit'))",
            )?
            .query_row(
                params![
                    format!("discord\x1f{chat}\x1f{channel}\x1f"),
                    format!("discord\x1f{chat}\x1f{channel}\x20")
                ],
                |row| row.get(0),
            )
    }

    /// Keep page evidence with the outbox until the receiver accepts the IDs.
    /// Repeated fetches of the same range do not accumulate timestamps.
    pub(crate) fn pending_pages(&self) -> Result<Vec<(String, crate::discord::Page)>> {
        let mut q = self.db.prepare("SELECT chat,page FROM discord_pages")?;
        q.query_map([], |r| {
            let p: String = r.get(1)?;
            let page = serde_json::from_str(&p).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            Ok((r.get(0)?, page))
        })?
        .collect()
    }

    pub(crate) fn forget_pages(&self, chat: &str, pages: &[&crate::discord::Page]) -> Result<()> {
        let tx = self.write()?;
        for p in pages {
            tx.execute(
                "DELETE FROM discord_pages WHERE chat=? AND page=?",
                params![chat, encode_page(p)?],
            )?;
        }
        tx.commit()
    }

    pub fn sent_count(&self) -> Result<Vec<(String, i64)>> {
        let mut q = self
            .db
            .prepare("SELECT platform, count(*) FROM sent GROUP BY platform ORDER BY platform")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /// When the receiver last accepted something new from a source, in unix seconds.
    pub(crate) fn last_sent(&self, platform: &str) -> Result<Option<i64>> {
        self.row(
            "SELECT max(at) FROM sent WHERE platform=?",
            [platform],
            |r| r.get(0),
        )
    }

    // --- messages waiting for a Discord channel's server

    /// Replace the unresolved set and durably enqueue its resolved records in one
    /// transaction. A resolved key includes chat_id, unlike the original pending key.
    /// Reaction baselines move with the queue so retries don't mint fresh versions.
    pub fn stage_discord(
        &self,
        new: &[Message],
        unresolved: &[Message],
        reactions: &[(String, String, i64)],
    ) -> Result<()> {
        self.stage_discord_pages(new, unresolved, reactions, &[], &[])
    }

    pub(crate) fn stage_discord_pages(
        &self,
        new: &[Message],
        unresolved: &[Message],
        reactions: &[(String, String, i64)],
        ready: &[Message],
        pages: &[crate::discord::Page],
    ) -> Result<()> {
        self.commit()?;
        let tx = self.write()?;
        let encode = |m: &Message| {
            serde_json::to_string(m)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
        };
        {
            // Usually nothing changed. Then do not write to flash.
            let waiting = unresolved.iter().map(encode).collect::<Result<Vec<_>>>()?;
            let before: Vec<String> = tx
                .prepare_cached("SELECT record FROM pending ORDER BY rowid")?
                .query_map([], |r| r.get(0))?
                .collect::<Result<_>>()?;
            if waiting != before {
                tx.execute("DELETE FROM pending", [])?;
                let mut pending = tx.prepare_cached("INSERT INTO pending VALUES(?,?,?,?)")?;
                let at = now();
                for (m, record) in unresolved.iter().zip(&waiting) {
                    pending.execute(params![m.key(), m.channel_id, record, at])?;
                }
            }
            let mut put = tx.prepare_cached(
                "INSERT INTO discord_outbox(k,record,deleted_id) VALUES(?,?,?)
                 ON CONFLICT(k) DO UPDATE SET record=excluded.record WHERE record!=excluded.record",
            )?;
            for m in new {
                let deleted = (m.event == "delete").then_some(&m.message_id);
                put.execute(params![m.key(), encode(m)?, deleted])?;
            }
            // An entirely acknowledged page can bridge the high-water mark
            // to a second page that is still waiting for delivery.
            let channels: std::collections::HashMap<_, _> = ready
                .iter()
                .filter(|m| matches!(m.event.as_str(), "message" | "edit"))
                .map(|m| (m.channel_id.as_str(), &m.chat_id))
                .collect();
            let mut remember =
                tx.prepare_cached("INSERT OR IGNORE INTO discord_pages VALUES(?,?)")?;
            for p in pages {
                if let Some(chat) = channels.get(p.channel_id.as_str())
                    && self.history_pending(chat, &p.channel_id)?
                {
                    let mut proof = p.clone();
                    proof.received_ms = 0;
                    remember.execute(params![chat, encode_page(&proof)?])?;
                }
            }
            let mut baseline =
                tx.prepare_cached("INSERT OR REPLACE INTO discord_reactions VALUES(?,?)")?;
            let mut seen =
                tx.prepare_cached("INSERT OR REPLACE INTO marks VALUES('reaction-ms:'||?,?)")?;
            for (id, r, ms) in reactions {
                baseline.execute(params![id, r])?;
                if *ms > 0 {
                    seen.execute(params![id, ms])?;
                }
            }
        }
        tx.commit()
    }

    // --- files: wanted, then fetched, then an outcome to report, then done

    /// Queues the files of these messages. A better link replaces an older one, and gives a
    /// file that could not be stored another chance.
    pub fn want_files(&self, messages: &[Message]) -> Result<()> {
        self.commit()?;
        let tx = self.write()?;
        {
            let mut put = tx.prepare_cached(
                "INSERT INTO files(id,url,expires,record) VALUES(?,?,?,?)
                 ON CONFLICT(id) DO UPDATE SET url=excluded.url,expires=excluded.expires,
                    record=excluded.record,state='wanted',retry_at=0
                 WHERE NOT stored AND state!='fetched' AND excluded.expires>expires",
            )?;
            for m in messages {
                for f in &m.files {
                    let record = serde_json::to_string(&f.record(m))
                        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
                    let id = format!("{}:{}:{}", m.platform, f.kind, f.id);
                    put.execute(params![id, f.url, f.expires(), record])?;
                }
            }
        }
        tx.commit()
    }

    /// The next file that is `wanted` or `fetched`: whatever expires first.
    pub fn next_file(&self, state: &str) -> Result<Option<crate::files::Queued>> {
        self.db
            .prepare_cached(
                "SELECT id,url,expires,record FROM files WHERE state=? AND retry_at-? NOT BETWEEN 1 AND 3600
                 ORDER BY expires IS NULL,expires LIMIT 1",
            )?
            .query_row(params![state, now()], |r| {
                Ok(crate::files::Queued {
                    id: r.get(0)?,
                    url: r.get(1)?,
                    expires: r.get(2)?,
                    record: decode(r.get(3)?)?,
                })
            })
            .optional()
    }

    pub fn defer_file(&self, id: &str) -> Result<()> {
        self.db.execute(
            "UPDATE files SET retry_at=? WHERE id=?",
            params![now() + 3600, id],
        )?;
        Ok(())
    }

    /// The file is on the phone, or has to be fetched again.
    pub fn file_fetched(&self, file: &crate::files::Queued, fetched: bool) -> Result<()> {
        let record = serde_json::to_string(&file.record)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        let state = if fetched { "fetched" } else { "wanted" };
        self.db.execute(
            "UPDATE files SET state=?,record=?,retry_at=0 WHERE id=?",
            params![state, record, file.id],
        )?;
        Ok(())
    }

    /// Saves the outcome for one file. If it is a failure and a better link arrived in
    /// the meantime, the file stays wanted.
    pub fn finish_file(&self, file: &crate::files::Queued, stored: bool) -> Result<()> {
        let record = serde_json::to_string(&file.record)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        self.db.execute(
            "UPDATE files SET state='report',stored=?1,record=?2 WHERE id=?3 AND (?1 OR url=?4)",
            params![stored, record, file.id, file.url],
        )?;
        Ok(())
    }

    /// Outcomes the receiver has not accepted yet.
    pub fn file_reports(&self, limit: usize) -> Result<Vec<(String, Message)>> {
        let mut q = self.db.prepare_cached(
            "SELECT id,record FROM files WHERE state='report' AND retry_at-? NOT BETWEEN 1 AND 3600 LIMIT ?",
        )?;
        q.query_map(params![now(), limit], |r| {
            Ok((r.get(0)?, decode(r.get(1)?)?))
        })?
        .collect()
    }

    pub fn files_reported(&self, reports: &[(String, Message)]) -> Result<()> {
        self.commit()?;
        let tx = self.write()?;
        for (id, _) in reports {
            tx.execute(
                "UPDATE files SET state='done' WHERE id=? AND state='report'",
                [id],
            )?;
        }
        tx.commit()
    }

    /// Files waiting (to be stored, or for their record to be accepted), stored, unavailable.
    pub fn file_counts(&self) -> Result<(i64, i64, i64)> {
        self.row(
            "SELECT count(*) FILTER (WHERE state!='done'),count(*) FILTER (WHERE stored),
                count(*) FILTER (WHERE state IN ('report','done') AND NOT stored) FROM files",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    }

    pub(crate) fn signal_transaction(&self) -> Result<rusqlite::Transaction<'_>> {
        self.commit()?;
        self.write()
    }

    /// A privacy marker applies to all versions, even across out-of-order exports.
    pub(crate) fn withhold_signal(
        &self,
        tx: &Transaction<'_>,
        ids: &[(String, String)],
    ) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut remember =
            tx.prepare_cached("INSERT OR IGNORE INTO signal_withheld VALUES(?,?)")?;
        let mut forget =
            tx.prepare_cached("DELETE FROM signal_outbox WHERE chat_id=? AND message_id=?")?;
        for (chat, mid) in ids {
            remember.execute(params![chat, mid])?;
            forget.execute(params![chat, mid])?;
        }
        Ok(())
    }

    /// Whether this version of a Signal message was sent or waits to be.
    pub(crate) fn signal_known(&self, key: &str) -> Result<bool> {
        Ok(self
            .row(
                "SELECT 1 FROM sent WHERE k=?1 UNION ALL SELECT 1 FROM signal_outbox WHERE k=?1",
                [key],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// The hash of what the database had of a long text that it cuts.
    pub(crate) fn signal_cut(&self, key: &str) -> Result<Option<String>> {
        self.row("SELECT hash FROM signal_cut WHERE k=?", [key], |r| r.get(0))
            .optional()
    }

    /// Remembers long texts that the database cut, and asks for an export of the rest.
    pub(crate) fn note_cut(
        &self,
        tx: &Transaction<'_>,
        cut: &[(String, String)],
        now_ms: i64,
    ) -> Result<()> {
        for (key, hash) in cut {
            tx.prepare_cached("INSERT OR REPLACE INTO signal_cut VALUES(?,?,?)")?
                .execute(params![key, hash, now_ms])?;
        }
        Ok(())
    }

    /// Whether an export is needed for the rest of a long text.
    pub(crate) fn signal_cut_waits(&self) -> Result<bool> {
        self.db
            .prepare_cached("SELECT 1 FROM signal_cut WHERE since_ms IS NOT NULL")?
            .exists([])
    }

    /// Notes an export made at `backup_ms`, which has what was cut before.
    pub(crate) fn signal_exported(&self, tx: &Transaction<'_>, backup_ms: i64) -> Result<()> {
        tx.execute(
            "UPDATE signal_cut SET since_ms=NULL WHERE since_ms<=?",
            [backup_ms],
        )?;
        self.mark_within(tx, "signal-exported", &(backup_ms / 1000).to_string())
    }

    /// What to take from an export. One that could not open a long text does not replace it.
    /// Beside the database, an export only adds the messages since `since_ms` that are still
    /// missing, and the texts the database cuts.
    pub(crate) fn missing_from(
        &self,
        messages: Vec<Message>,
        since_ms: Option<i64>,
    ) -> Result<Vec<Message>> {
        let mut kept = Vec::new();
        for m in messages {
            let key = m.key();
            let take = if !self.signal_known(&key)? {
                since_ms.is_none_or(|since| m.sent_ms >= since)
            } else if m.extra.contains_key(crate::signal_export::LONG_TEXT) {
                false
            } else {
                since_ms.is_none() || self.signal_cut(&key)?.is_some()
            };
            if take {
                kept.push(m);
            }
        }
        Ok(kept)
    }

    /// When the message was first sent whose edit was sent at `edited`.
    pub(crate) fn signal_first_sent(
        &self,
        chat_id: &str,
        author: &str,
        edited: i64,
    ) -> Result<Option<i64>> {
        let author = format!("signal\x1f{chat_id}\x1f\x1f{author}");
        let id: Option<String> = self
            .db
            .prepare_cached(
                "SELECT message_id FROM (
                     SELECT k, message_id FROM sent WHERE k>?1||':' AND k<?1||';'
                     UNION ALL SELECT k, message_id FROM signal_outbox
                         WHERE k>?1||':' AND k<?1||';')
                 WHERE k LIKE '%'||char(31)||?2||char(31)||'edit' LIMIT 1",
            )?
            .query_row(params![author, edited], |r| r.get(0))
            .optional()?;
        Ok(id.and_then(|id| id.rsplit_once(':')?.1.parse().ok()))
    }

    pub(crate) fn stage_signal(
        &self,
        tx: &rusqlite::Transaction<'_>,
        messages: &[Message],
        backup_ms: i64,
    ) -> Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        // An older file may finish writing after a newer export was staged.
        // Track each key, including unchanged rows, so it can still backfill
        // missing messages without reverting a newer version of that key.
        let mut observe = tx.prepare_cached(
            "INSERT INTO signal_snapshots VALUES(?,?)
                ON CONFLICT(k) DO UPDATE SET backup_ms=excluded.backup_ms
                WHERE backup_ms<excluded.backup_ms",
        )?;
        for m in messages {
            observe.execute(params![m.key(), backup_ms])?;
        }
        let mut put=tx.prepare_cached("INSERT INTO signal_outbox(k,record,chat_id,message_id,event)
             SELECT ?1,?2,?3,?4,?5 FROM signal_snapshots WHERE k=?1 AND backup_ms=?6
             AND NOT EXISTS (SELECT 1 FROM signal_withheld WHERE chat=?3 AND mid=?4)
             ON CONFLICT(k) DO UPDATE SET record=excluded.record,retry_at=0 WHERE record!=excluded.record")?;
        for m in self.unsent(messages)? {
            let row = serde_json::to_string(&m)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            put.execute(params![
                m.key(),
                row,
                m.chat_id,
                m.message_id,
                m.event,
                backup_ms
            ])?;
        }
        Ok(())
    }

    pub fn signal_count(&self) -> Result<usize> {
        self.row("SELECT count(*) FROM signal_outbox", [], |r| r.get(0))
    }

    /// `again` selects what was refused before and is due, else what was not.
    pub fn signal_queued(
        &self,
        after: i64,
        limit: usize,
        again: bool,
    ) -> Result<Vec<(i64, Message)>> {
        let mut q=self.db.prepare_cached("SELECT rowid,record FROM signal_outbox WHERE rowid>? AND (retry_at!=0)=? AND retry_at-? NOT BETWEEN 1 AND ? ORDER BY rowid LIMIT ?")?;
        q.query_map(params![after, again, now(), RETRY_SECONDS, limit], |r| {
            Ok((r.get(0)?, decode(r.get(1)?)?))
        })?
        .collect()
    }

    /// A later cache scan may contain only a TTL-free copy in a different
    /// topic. Preserve restrictions by message identity while any version waits.
    pub(crate) fn restricted_telegram(
        &self,
    ) -> Result<std::collections::HashSet<(String, String)>> {
        self.db.prepare_cached("SELECT json_extract(record,'$.chat_id'),json_extract(record,'$.message_id') FROM telegram_outbox WHERE expiring!=0")?
            .query_map([], |row| Ok((row.get(0)?,row.get(1)?)))?.collect()
    }

    // Remember positive evidence even when the timer was observed before
    // anything was queued. An incomplete decode alone is not a known timer.
    pub(crate) fn apply_timers(&self, messages: &mut Vec<Message>, keep: bool) -> Result<()> {
        let mut timed = self
            .db
            .prepare_cached("SELECT 1 FROM telegram_timers WHERE chat=? AND mid=?")?;
        for m in messages.iter_mut() {
            m.expiring |= timed.exists([&m.chat_id, &m.message_id])?;
        }
        if !keep {
            messages.retain(|m| !m.expiring);
        }
        Ok(())
    }

    pub fn stage_telegram(&self, new: &[Message]) -> Result<()> {
        if new.is_empty() {
            return Ok(());
        }
        self.commit()?;
        let tx = self.write()?;
        {
            let mut put=tx.prepare_cached("INSERT INTO telegram_outbox(k,record,expiring) VALUES(?,?,?)
            ON CONFLICT(k) DO UPDATE SET record=excluded.record,expiring=max(expiring,excluded.expiring),retry_at=0
            WHERE record!=excluded.record OR expiring<excluded.expiring")?;
            for m in new {
                let row = serde_json::to_string(m)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
                put.execute(params![m.key(), row, m.expiring])?;
            }
        }
        tx.commit()
    }

    // A timer may disappear from the app before an interrupted scan can
    // restart. Commit this identity before accepting another message batch.
    pub(crate) fn remember_timer(&self, chat: &str, mid: &str) -> Result<()> {
        self.db
            .prepare_cached("INSERT OR IGNORE INTO telegram_timers VALUES(?,?)")?
            .execute([chat, mid])?;
        Ok(())
    }

    /// Apply new expiry evidence to every queued version, regardless of
    /// topic or edit time. Persist it even if the app later evicts the row.
    pub(crate) fn restrict_telegram(
        &self,
        restricted: &std::collections::HashSet<(String, String)>,
        finished: &[String],
    ) -> Result<()> {
        self.commit()?;
        let tx = self.write()?;
        {
            let mut query=tx.prepare("SELECT rowid,json_extract(record,'$.chat_id'),json_extract(record,'$.message_id') FROM telegram_outbox WHERE expiring=0")?;
            let mut timed =
                tx.prepare_cached("SELECT 1 FROM telegram_timers WHERE chat=? AND mid=?")?;
            let mut rows = query.query([])?;
            let mut blocked = Vec::new();
            while let Some(row) = rows.next()? {
                let id: (String, String) = (row.get(1)?, row.get(2)?);
                if restricted.contains(&id) || timed.exists([&id.0, &id.1])? {
                    blocked.push(row.get::<_, i64>(0)?);
                }
            }
            let mut set = tx.prepare("UPDATE telegram_outbox SET expiring=1 WHERE rowid=?")?;
            for rowid in blocked {
                set.execute([rowid])?;
            }
            for name in finished {
                tx.execute("DELETE FROM marks WHERE name=?", [name])?;
            }
        }
        tx.commit()
    }

    pub(crate) fn telegram_incomplete(&self) -> Result<bool> {
        self.db
            .prepare_cached("SELECT 1 FROM marks WHERE name GLOB 'tg-scanning:*'")?
            .exists([])
    }

    pub fn telegram_count(&self) -> Result<usize> {
        self.row("SELECT count(*) FROM telegram_outbox", [], |r| r.get(0))
    }

    /// Chats with rows that current settings allow to be sent. Withheld rows
    /// may stay forever and say nothing about delivery.
    pub(crate) fn telegram_waiting(&self, keep_expiring: bool) -> Result<Vec<String>> {
        self.db
            .prepare_cached("SELECT DISTINCT json_extract(record,'$.chat_id') FROM telegram_outbox WHERE expiring=0 OR ?")?
            .query_map([keep_expiring], |r| r.get(0))?
            .collect()
    }

    pub fn telegram_queued(
        &self,
        after: i64,
        limit: usize,
        keep_expiring: bool,
        again: bool,
    ) -> Result<Vec<(i64, Message)>> {
        let mut q = self.db.prepare_cached("SELECT rowid,record FROM telegram_outbox WHERE rowid>? AND (retry_at!=0)=? AND retry_at-? NOT BETWEEN 1 AND ? AND (expiring=0 OR ?) ORDER BY rowid LIMIT ?")?;
        q.query_map(
            params![after, again, now(), RETRY_SECONDS, keep_expiring, limit],
            |r| Ok((r.get(0)?, decode(r.get(1)?)?)),
        )?
        .collect()
    }

    pub fn pending(&self) -> Result<Vec<Message>> {
        let mut q = self.db.prepare("SELECT record FROM pending")?;
        q.query_map([], |row| decode(row.get(0)?))?.collect()
    }

    /// Preserve the whole ambiguous batch until retry. OTLP reports the
    /// rejection count but never identifies which keys it accepted.
    pub(crate) fn defer_rejected(&self, batch: &[Message]) -> Result<()> {
        self.commit()?;
        let tx = self.write()?;
        let retry = now() + RETRY_SECONDS;
        for m in batch {
            self.defer_key(&m.key(), retry)?;
        }
        tx.commit()
    }

    // One due further off than that was set by a clock that ran ahead, so the queries
    // treat it as due.
    fn defer_key(&self, key: &str, retry: i64) -> Result<()> {
        if key.starts_with("signal\x1f") {
            self.db.execute(
                "UPDATE signal_outbox SET retry_at=? WHERE k=?",
                params![retry, key],
            )?;
            return Ok(());
        }
        if key.starts_with("telegram\x1f") {
            self.db.execute(
                "UPDATE telegram_outbox SET retry_at=? WHERE k=?",
                params![retry, key],
            )?;
            return Ok(());
        }
        self.db.execute(
            "INSERT OR REPLACE INTO discord_oversize VALUES(?,?)",
            params![key, retry],
        )?;
        Ok(())
    }

    pub fn deferred(&self) -> Result<std::collections::HashSet<String>> {
        self.db
            .prepare_cached("SELECT k FROM discord_oversize WHERE retry_at-? BETWEEN 1 AND ?")?
            .query_map([now(), RETRY_SECONDS], |r| r.get(0))?
            .collect()
    }

    pub fn queued_count(&self) -> Result<usize> {
        self.row("SELECT count(*) FROM discord_outbox", [], |r| r.get(0))
    }

    /// Drops records from the Discord outbox unsent.
    pub(crate) fn forget_queued<'a>(&self, rows: impl Iterator<Item = &'a Message>) -> Result<()> {
        let tx = self.write()?;
        for m in rows {
            tx.prepare_cached("DELETE FROM discord_outbox WHERE k=?")?
                .execute([m.key()])?;
        }
        tx.commit()
    }

    /// Stream by rowid so an extended outage doesn't require loading the entire backlog.
    pub fn discord_queued(
        &self,
        after: i64,
        limit: usize,
        again: bool,
    ) -> Result<Vec<(i64, Message)>> {
        let mut q = self.db.prepare_cached(
            "SELECT q.rowid,q.record FROM discord_outbox q LEFT JOIN discord_oversize o ON o.k=q.k
             WHERE q.rowid>? AND CASE WHEN ? THEN o.retry_at-? NOT BETWEEN 1 AND ? ELSE o.k IS NULL END
             ORDER BY q.rowid LIMIT ?",
        )?;
        q.query_map(params![after, again, now(), RETRY_SECONDS, limit], |r| {
            Ok((r.get(0)?, decode(r.get(1)?)?))
        })?
        .collect()
    }

    /// Each channel with messages waiting for its server, and how many.
    pub fn pending_by_channel(&self) -> Result<Vec<(String, i64)>> {
        self.db
            .prepare("SELECT channel_id,count(*) FROM pending GROUP BY channel_id ORDER BY 2 DESC")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    // --- Discord channel and server names

    /// Records what is known about a channel; empty values keep what was known before.
    pub fn learn_channel(
        &self,
        channel_id: &str,
        guild_id: &str,
        name: &str,
        kind: &str,
    ) -> Result<()> {
        let old = self.channel(channel_id)?;
        let pick = |new: &str, old: &str| if new.is_empty() { old } else { new }.to_string();
        let new = (
            pick(guild_id, &old.0),
            pick(name, &old.1),
            pick(kind, &old.2),
        );
        // Every scan sees every channel again.
        if new == old && old != Default::default() {
            return Ok(());
        }
        self.begin()?;
        self.db.execute(
            "INSERT OR REPLACE INTO discord_channels VALUES(?,?,?,?)",
            params![channel_id, new.0, new.1, new.2],
        )?;
        Ok(())
    }

    pub fn learn_guild(&self, guild_id: &str, name: &str) -> Result<()> {
        if !name.is_empty() && self.guild_name(guild_id)? != name {
            self.begin()?;
            self.db.execute(
                "INSERT OR REPLACE INTO discord_guilds VALUES(?,?)",
                params![guild_id, name],
            )?;
        }
        Ok(())
    }

    /// (guild id, name, kind) of a channel, empty where unknown.
    pub fn channel(&self, channel_id: &str) -> Result<(String, String, String)> {
        let row = self
            .row(
                "SELECT guild_id, name, kind FROM discord_channels WHERE channel_id=?",
                [channel_id],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    ))
                },
            )
            .optional()?;
        Ok(row.unwrap_or_default())
    }

    /// A composer without a unique name cannot identify a deep-link destination.
    pub fn unique_composer(&self, id: &str) -> Result<Option<String>> {
        let (_, name, kind) = self.channel(id)?;
        if name.is_empty() || !matches!(kind.as_str(), "dm" | "guild") {
            return Ok(None);
        }
        let other:bool=self.row("SELECT EXISTS(SELECT 1 FROM discord_channels WHERE name=? AND kind=? AND channel_id<>?)",params![name,kind,id],|r|r.get(0))?;
        let prefix = if kind == "dm" { "@" } else { "#" };
        Ok((!other).then(|| format!("Message {prefix}{name}")))
    }

    pub fn guild_name(&self, guild_id: &str) -> Result<String> {
        Ok(self
            .row(
                "SELECT name FROM discord_guilds WHERE guild_id=?",
                [guild_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .unwrap_or_default())
    }

    /// Records a thread; an empty parent keeps the one known before.
    pub fn learn_thread(&self, thread_id: &str, parent_id: &str) -> Result<()> {
        let old = self.thread_parent(thread_id)?;
        if old.is_some_and(|old| parent_id.is_empty() || old == parent_id) {
            return Ok(());
        }
        self.begin()?;
        self.db.execute(
            "INSERT OR REPLACE INTO discord_threads VALUES(?,?)",
            params![thread_id, parent_id],
        )?;
        Ok(())
    }

    /// None for a channel not known to be a thread; Some("") for a thread whose parent
    /// is not known. The message a thread started from has the thread's id, so a sent
    /// copy of it names the parent.
    pub fn thread_parent(&self, thread_id: &str) -> Result<Option<String>> {
        let known: Option<String> = self
            .row(
                "SELECT parent_id FROM discord_threads WHERE thread_id=?",
                [thread_id],
                |r| r.get::<_, Option<String>>(0).map(Option::unwrap_or_default),
            )
            .optional()?;
        match known {
            Some(p) if p.is_empty() => {
                let k: Option<String> = self
                    .row(
                        "SELECT k FROM sent WHERE platform='discord' AND message_id=? LIMIT 1",
                        [thread_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                Ok(Some(
                    k.and_then(|k| k.split('\x1f').nth(2).map(str::to_string))
                        .filter(|c| c != thread_id)
                        .unwrap_or_default(),
                ))
            }
            other => Ok(other),
        }
    }

    /// The reactions last queued or sent for a Discord message, as sorted JSON.
    pub fn reactions(&self, message_id: &str) -> Result<Option<String>> {
        self.row(
            "SELECT reactions FROM discord_reactions WHERE message_id=?",
            [message_id],
            |r| r.get(0),
        )
        .optional()
    }

    pub fn reaction_baseline(&self, id: &str) -> Result<(Option<String>, i64)> {
        let ms = self
            .mark(&format!("reaction-ms:{id}"))?
            .and_then(|s| s.parse().ok())
            .unwrap_or_default();
        Ok((self.reactions(id)?, ms))
    }

    /// The newest message of a channel up to which every message has been sent, as far
    /// as visits know.
    pub fn high(&self, channel_id: &str) -> Result<Option<u64>> {
        Ok(self
            .row(
                "SELECT high FROM discord_visit WHERE channel_id=?",
                [channel_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|h| h.parse().ok()))
    }

    pub fn set_high(&self, channel_id: &str, high: u64) -> Result<()> {
        self.begin()?;
        self.db.execute(
            "INSERT INTO discord_visit(channel_id,high) VALUES(?,?)
             ON CONFLICT(channel_id) DO UPDATE SET high=excluded.high
             WHERE (length(excluded.high),excluded.high) > (length(high),high)",
            params![channel_id, high.to_string()],
        )?;
        self.commit()
    }

    // --- progress markers

    pub fn mark(&self, name: &str) -> Result<Option<String>> {
        Ok(self
            .row("SELECT value FROM marks WHERE name=?", [name], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()?
            .flatten())
    }

    /// A mark that holds a time.
    pub fn time(&self, name: &str) -> Result<Option<i64>> {
        Ok(self.mark(name)?.and_then(|t| t.parse().ok()))
    }

    /// Notes a complete run.
    pub fn ran(&self, platform: &str) -> Result<()> {
        self.note_time(&format!("last-run:{platform}"))
    }

    /// Sets a mark to the time. To five minutes is enough, and spares the flash.
    pub(crate) fn note_time(&self, name: &str) -> Result<()> {
        let last = self.time(name)?;
        if last.is_some_and(|t| (0..300).contains(&(now() - t))) {
            return Ok(());
        }
        self.set_mark(name, &now().to_string())
    }

    /// Failures to reach the receiver in a row, and until when to leave it alone.
    fn receiver(&self) -> Result<(u32, i64)> {
        let mark = self.mark("receiver")?.unwrap_or_default();
        let (failures, until) = mark.split_once(' ').unwrap_or_default();
        Ok((
            failures.parse().unwrap_or_default(),
            until.parse().unwrap_or_default(),
        ))
    }

    pub(crate) fn receiver_rests(&self) -> Result<bool> {
        Ok((1..=RECEIVER_REST).contains(&(self.receiver()?.1 - now())))
    }

    /// Notes whether the receiver answered. From the third failure in a row it is left alone
    /// for longer each time, as every attempt uploads a whole batch.
    pub(crate) fn receiver_answered(&self, answered: bool) -> Result<()> {
        let (failures, _) = self.receiver()?;
        if answered {
            return if failures == 0 {
                Ok(())
            } else {
                self.set_mark("receiver", "0 0")
            };
        }
        let rest = match failures {
            0 | 1 => 0,
            n => (30 << (n - 2).min(5)).min(RECEIVER_REST),
        };
        let mark = format!("{} {}", failures.saturating_add(1), now() + rest);
        self.set_mark("receiver", &mark)
    }

    pub fn set_mark(&self, name: &str, value: &str) -> Result<()> {
        self.begin()?;
        self.mark_within(&self.db, name, value)?;
        self.commit()
    }

    /// Sets a mark as part of a transaction.
    pub(crate) fn mark_within(&self, tx: &Connection, name: &str, value: &str) -> Result<()> {
        tx.execute(
            "INSERT OR REPLACE INTO marks VALUES(?,?)",
            params![name, value],
        )?;
        Ok(())
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let _ = self.commit();
    }
}

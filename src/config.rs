//! The settings in `collector.toml`. The README lists them all, and `deploy/collector.toml` is
//! a complete example.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use toml::{Table, Value};

pub const PLATFORMS: [&str; 3] = ["telegram", "discord", "signal"];

const SETTINGS: [&str; 10] = [
    "collector",
    "state_dir",
    "device",
    "root",
    "headers",
    "telegram",
    "discord",
    "signal",
    "screen",
    "files",
];

#[derive(Clone, Debug)]
pub struct Config {
    pub collector: String,
    pub state_dir: PathBuf,
    pub root: PathBuf,
    pub device: String,
    pub headers: Vec<(String, String)>,
    pub telegram: Table,
    pub discord: Table,
    pub signal: Table,
    pub signal_visit: Option<SignalVisit>,
    pub screen: Option<Screen>,
    /// Where files in messages are stored. None: only their names and links are recorded.
    pub files: Option<crate::s3::Store>,
}

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Screen {
    pub lock_file: PathBuf,
    pub harness: PathBuf,
    #[serde(default)]
    pub use_timeout_on_usb: bool,
    pub policy: serde_json::Value,
}

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalVisit {
    pub every_minutes: u64,
    pub quiet_hours: Option<String>,
    /// Shell command that answers Signal's prompt for the phone's PIN.
    pub confirm: Option<String>,
}

/// Servers, and channels of them (none: all).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scope {
    pub server: String,
    pub channels: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Visit {
    pub every_minutes: f64,
    /// Visits load nothing older than this.
    pub days_back: i64,
    /// Minutes after local midnight: [from, to).
    pub quiet_hours: Option<(u32, u32)>,
    pub capture: Vec<Scope>,
    /// Channels left out of the capture list, with their threads.
    pub skip: Vec<String>,
    pub keep_unread: Vec<Scope>,
    /// The channel Discord is restarted into and a round ends on; by default a captured
    /// channel that is not kept unread.
    pub home: Option<String>,
    /// Restart Discord before a round, so read states made on other devices are known.
    pub restart: bool,
    /// Also catch up DMs and group DMs (`[discord] dms = true`), always kept unread.
    pub dms: bool,
}

/// How far back to fetch what was missed, for instance while the phone was off.
fn days_back(source: &Table) -> Result<i64, String> {
    match source.get("days_back") {
        None => Ok(7),
        Some(v) => v
            .as_integer()
            .filter(|d| (1..=36500).contains(d))
            .ok_or_else(|| "days_back must be 1..=36500".into()),
    }
}

/// "01:00-07:00" -> (60, 420).
pub fn quiet_hours(s: &str) -> Option<(u32, u32)> {
    let m = |t: &str| -> Option<u32> {
        let (h, mi) = t.trim().split_once(':')?;
        let (h, mi): (u32, u32) = (h.parse().ok()?, mi.parse().ok()?);
        (h < 24 && mi < 60).then_some(h * 60 + mi)
    };
    let (a, b) = s.split_once('-')?;
    Some((m(a)?, m(b)?))
}

fn as_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

// An absent restriction is permissive. Never treat a malformed one as absent.
fn validate_discord(raw: &Table) -> Result<(), String> {
    let Some(d) = raw.get("discord") else {
        return Ok(());
    };
    let d = d.as_table().ok_or("discord must be a table")?;
    if d.get("channels").is_some_and(|c| !c.is_table()) {
        return Err("discord.channels must be a table".into());
    }
    for key in d.keys() {
        if !matches!(
            key.as_str(),
            "enabled" | "account" | "channels" | "visit" | "dms"
        ) {
            return Err(format!("unknown discord setting: {key}"));
        }
    }
    for key in ["enabled", "dms"] {
        if d.get(key).is_some_and(|v| !v.is_bool()) {
            return Err(format!("discord.{key} must be a boolean"));
        }
    }
    let Some(v) = d.get("visit") else {
        return Ok(());
    };
    let t = v.as_table().ok_or("discord.visit must be a table")?;
    for key in t.keys() {
        if !matches!(
            key.as_str(),
            "enabled"
                | "capture"
                | "keep_unread"
                | "skip"
                | "every_minutes"
                | "days_back"
                | "quiet_hours"
                | "home"
                | "restart"
        ) {
            return Err(format!("unknown discord.visit setting: {key}"));
        }
    }
    for key in ["enabled", "restart"] {
        if t.get(key).is_some_and(|v| !v.is_bool()) {
            return Err(format!("discord.visit.{key} must be a boolean"));
        }
    }
    if let Some(v) = t.get("every_minutes") {
        let n = v
            .as_float()
            .or_else(|| v.as_integer().map(|i| i as f64))
            .unwrap_or(0.);
        if !n.is_finite() || n <= 0. || std::time::Duration::try_from_secs_f64(n * 78.).is_err() {
            return Err("invalid discord.visit.every_minutes".into());
        }
    }
    days_back(t).map_err(|e| format!("discord.visit.{e}"))?;
    if t.get("quiet_hours")
        .is_some_and(|v| v.as_str().and_then(quiet_hours).is_none())
    {
        return Err("invalid discord.visit.quiet_hours".into());
    }
    // Scope membership uses exact string equality against decimal IDs from Discord.
    let valid_id = |v: &Value| {
        let raw = as_str(v);
        raw.parse::<u64>()
            .is_ok_and(|id| id > 0 && raw == id.to_string())
    };
    let valid_ids = |v: &Value| {
        v.as_array()
            .is_some_and(|ids| !ids.is_empty() && ids.iter().all(valid_id))
    };
    if t.get("skip").is_some_and(|v| !valid_ids(v)) {
        return Err("discord.visit.skip must be a nonempty array of channel IDs".into());
    }
    if let (Some(home), Some(skip)) = (t.get("home"), t.get("skip").and_then(Value::as_array))
        && skip.iter().any(|id| as_str(id) == as_str(home))
    {
        return Err("discord.visit.home cannot be a skipped channel".into());
    }
    for key in ["capture", "keep_unread"] {
        let Some(scopes) = t.get(key) else { continue };
        let Some(scopes) = scopes.as_array().filter(|a| !a.is_empty()) else {
            return Err(format!("use [[discord.visit.{key}]] with a server ID"));
        };
        for scope in scopes {
            let scope = scope
                .as_table()
                .ok_or_else(|| format!("invalid discord.visit.{key} entry"))?;
            if scope
                .keys()
                .any(|k| !matches!(k.as_str(), "server" | "channels"))
                || !scope.get("server").is_some_and(valid_id)
                || scope.get("channels").is_some_and(|v| !valid_ids(v))
            {
                return Err(format!(
                    "invalid discord.visit.{key}: supply server and optionally a nonempty channels array of IDs"
                ));
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct TelegramVisit {
    pub minutes: u64,
    pub days_back: i64,
    pub quiet: Option<(u32, u32)>,
    pub chats: Vec<String>,
    pub limit: usize,
    pub scrolls: usize,
}

impl TelegramVisit {
    pub fn includes(&self, id: &str) -> bool {
        !id.starts_with("secret:") && (self.chats.is_empty() || self.chats.iter().any(|c| c == id))
    }
    fn parse(t: &Table) -> Result<Option<Self>, String> {
        for key in t.keys() {
            if !matches!(
                key.as_str(),
                "enabled" | "package" | "account" | "keep_self_destructing" | "visit"
            ) {
                return Err(format!("unknown telegram setting {key}"));
            }
        }
        for k in ["enabled", "keep_self_destructing"] {
            if t.get(k).is_some_and(|v| !v.is_bool()) {
                return Err(format!("telegram.{k} must be boolean"));
            }
        }
        let Some(raw) = t.get("visit") else {
            return Ok(None);
        };
        let v = raw.as_table().ok_or("expected [telegram.visit]")?;
        if t.get("package")
            .is_some_and(|p| p.as_str() != Some("org.telegram.messenger"))
        {
            return Err("visits require the standard Telegram app".into());
        }
        for key in v.keys() {
            if !matches!(
                key.as_str(),
                "every_minutes" | "days_back" | "quiet_hours" | "chats" | "limit" | "scrolls"
            ) {
                return Err(format!("unknown telegram.visit setting {key}"));
            }
        }
        let number = |key: &str, default: i64, max: i64| -> Result<i64, String> {
            match v.get(key) {
                None => Ok(default),
                Some(n) => n
                    .as_integer()
                    .filter(|x| (1..=max).contains(x))
                    .ok_or_else(|| format!("telegram.visit.{key} must be 1..={max}")),
            }
        };
        let mut chats = Vec::new();
        if let Some(ids) = v.get("chats") {
            for id in ids
                .as_array()
                .filter(|a| !a.is_empty())
                .ok_or("telegram.visit.chats must be a nonempty array")?
            {
                let id = as_str(id)
                    .parse::<i64>()
                    .ok()
                    .filter(|n| *n != 0 && n.unsigned_abs() < (1 << 52))
                    .ok_or("invalid Telegram chat ID")?;
                chats.push(id.to_string());
            }
        }
        Ok(Some(Self {
            minutes: number("every_minutes", 12, 1440)? as u64,
            days_back: days_back(v).map_err(|e| format!("telegram.visit.{e}"))?,
            quiet: v
                .get("quiet_hours")
                .map(|q| {
                    q.as_str()
                        .and_then(quiet_hours)
                        .ok_or("invalid Telegram quiet hours")
                })
                .transpose()?,
            chats,
            limit: number("limit", 4, 20)? as usize,
            scrolls: number("scrolls", 4, 20)? as usize,
        }))
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Config::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        // Without the line it quotes, which may hold a secret.
        let raw: Table = text.parse().map_err(|e: toml::de::Error| {
            let line = e
                .span()
                .map_or(0, |at| text[..at.start].matches('\n').count() + 1);
            format!("line {line}: {}", e.message())
        })?;
        if let Some(key) = raw.keys().find(|k| !SETTINGS.contains(&k.as_str())) {
            return Err(format!("unknown setting: {key}"));
        }
        if raw.get("headers").is_some_and(|h| !h.is_table()) {
            return Err("headers must be a table".into());
        }
        validate_discord(&raw)?;
        if let Some(t) = raw.get("telegram") {
            TelegramVisit::parse(t.as_table().ok_or("telegram must be a table")?)?;
        }
        let s = |k: &str, d: &str| raw.get(k).map(as_str).unwrap_or_else(|| d.to_string());
        let table = |k: &str| {
            raw.get(k)
                .and_then(Value::as_table)
                .cloned()
                .unwrap_or_default()
        };
        let screen: Option<Screen> = raw
            .get("screen")
            .cloned()
            .map(Value::try_into)
            .transpose()
            .map_err(|e| format!("invalid [screen]: {e}"))?;
        if let Some(s) = &screen
            && (!s.lock_file.is_absolute()
                || !s.harness.is_absolute()
                || !s.policy.is_object()
                || s.policy.get("screen_lock").is_some()
                || s.policy.get("screen_idle_ms").is_some())
        {
            return Err("screen requires absolute lock_file and harness paths and a policy without nested locking".into());
        }
        let files: Option<crate::s3::Store> = raw
            .get("files")
            .cloned()
            .map(Value::try_into)
            .transpose()
            // The parser's message can quote the line, which may hold the secret.
            .map_err(
                |_| "invalid [files], supply endpoint, bucket, access_key_id and secret_access_key",
            )?;
        if let Some(store) = &files {
            store.validate()?;
        }
        let source = |name: &str| -> Result<Table, String> {
            let Some(value) = raw.get(name) else {
                return Ok(Table::from_iter([(
                    "enabled".into(),
                    Value::Boolean(false),
                )]));
            };
            let options = value
                .as_table()
                .ok_or_else(|| format!("{name} must be a table"))?;
            if options.get("enabled").is_some_and(|v| !v.is_bool()) {
                return Err(format!("{name}.enabled must be a boolean"));
            }
            Ok(options.clone())
        };
        let signal = source("signal")?;
        if signal.keys().any(|k| {
            !matches!(
                k.as_str(),
                "enabled"
                    | "account"
                    | "visit"
                    | "export_dir"
                    | "db"
                    | "days_back"
                    | "keep_self_destructing"
            )
        }) {
            return Err("unknown option in [signal]".into());
        }
        for k in ["db", "keep_self_destructing"] {
            if signal.get(k).is_some_and(|v| !v.is_bool()) {
                return Err(format!("signal.{k} must be true or false"));
            }
        }
        days_back(&signal)?;
        let signal_visit: Option<SignalVisit> = signal
            .get("visit")
            .cloned()
            .map(Value::try_into)
            .transpose()
            .map_err(
                |_| "invalid [signal.visit], supply every_minutes and optionally quiet_hours and confirm",
            )?;
        if let Some(v) = &signal_visit {
            if !matches!(signal.get("enabled"), Some(Value::Boolean(true))) || screen.is_none() {
                return Err("Signal visits require signal.enabled=true and [screen]".into());
            }
            if !(1..=1440).contains(&v.every_minutes)
                || v.quiet_hours
                    .as_deref()
                    .is_some_and(|s| quiet_hours(s).is_none())
            {
                return Err("invalid Signal interval or quiet hours".into());
            }
        }
        Ok(Config {
            signal_visit,
            screen,
            files,
            collector: raw
                .get("collector")
                .map(as_str)
                .ok_or("collector is required")?,
            state_dir: PathBuf::from(s("state_dir", "state")),
            root: PathBuf::from(s("root", "/")),
            device: s("device", "phone"),
            headers: table("headers")
                .iter()
                .map(|(k, v)| (k.clone(), as_str(v)))
                .collect(),
            telegram: source("telegram")?,
            discord: source("discord")?,
            signal,
        })
    }

    pub fn platform(&self, p: &str) -> &Table {
        match p {
            "telegram" => &self.telegram,
            "discord" => &self.discord,
            _ => &self.signal,
        }
    }

    pub fn enabled(&self, p: &str) -> bool {
        self.platform(p)
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }

    pub fn accounts(&self) -> HashMap<String, String> {
        ["telegram", "discord", "signal"]
            .iter()
            .map(|p| {
                (
                    p.to_string(),
                    self.platform(p)
                        .get("account")
                        .map(as_str)
                        .unwrap_or_default(),
                )
            })
            .collect()
    }

    pub fn telegram_visit(&self) -> Option<TelegramVisit> {
        if !self.enabled("telegram") {
            return None;
        }
        TelegramVisit::parse(&self.telegram).expect("validated configuration")
    }

    pub fn telegram_package(&self) -> String {
        self.telegram
            .get("package")
            .map(as_str)
            .unwrap_or_else(|| "org.telegram.messenger".into())
    }

    /// Whether to store messages with a timer, of Telegram or Signal.
    pub fn keep_self_destructing(&self, source: &Table) -> bool {
        source
            .get("keep_self_destructing")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn signal_export_dir(&self) -> String {
        self.signal
            .get("export_dir")
            .map(as_str)
            .unwrap_or_else(|| "Download".into())
            .trim_matches('/')
            .to_string()
    }

    /// Read Signal's own database. Exports then only stand in for it.
    pub fn signal_db(&self) -> bool {
        self.signal
            .get("db")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// How many days before the last read of Signal's database the next one starts.
    pub fn signal_days_back(&self) -> i64 {
        days_back(&self.signal).expect("checked when parsed")
    }

    /// With a capture list, also collect every DM and group DM.
    pub fn discord_dms(&self) -> bool {
        self.discord
            .get("dms")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// Channel id -> server id, or "dm".
    pub fn discord_channels(&self) -> Vec<(String, String)> {
        self.discord
            .get("channels")
            .and_then(Value::as_table)
            .map(|t| t.iter().map(|(k, v)| (k.clone(), as_str(v))).collect())
            .unwrap_or_default()
    }

    /// `[discord.visit]`, when there is one.
    pub fn visit(&self) -> Option<Visit> {
        let visit = self.discord.get("visit")?.as_table()?;
        if visit.get("enabled").and_then(Value::as_bool) == Some(false) {
            return None;
        }
        self.discord_scope()
    }

    /// Passive reads and queued uploads must respect filters even without screen visits.
    pub fn discord_scope(&self) -> Option<Visit> {
        if !self.enabled("discord") {
            return None;
        }
        let t = self.discord.get("visit")?.as_table()?;
        let ids = |t: &Table, k: &str| -> Vec<String> {
            t.get(k)
                .and_then(Value::as_array)
                .map(|c| c.iter().map(as_str).collect())
                .unwrap_or_default()
        };
        let scopes = |k: &str| -> Vec<Scope> {
            t.get(k)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_table)
                        .map(|s| Scope {
                            server: s.get("server").map(as_str).unwrap_or_default(),
                            channels: ids(s, "channels"),
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        Some(Visit {
            every_minutes: t
                .get("every_minutes")
                .and_then(|v| v.as_float().or(v.as_integer().map(|i| i as f64)))
                .unwrap_or(10.0),
            days_back: days_back(t).ok()?,
            quiet_hours: t.get("quiet_hours").and_then(|v| quiet_hours(&as_str(v))),
            capture: scopes("capture"),
            skip: ids(t, "skip"),
            keep_unread: scopes("keep_unread"),
            home: t.get("home").map(as_str),
            restart: t.get("restart").and_then(Value::as_bool).unwrap_or(true),
            dms: self.discord_dms(),
        })
    }

    /// A path on the phone, under `root`.
    pub fn phone_path(&self, rel: &str) -> PathBuf {
        self.root.join(rel.trim_start_matches('/'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_syntax_error_does_not_quote_the_line() {
        let text = "collector = 'https://x.invalid'\n[headers]\nauthorization = 'Bearer hunter2";
        let error = Config::parse(text).unwrap_err();
        assert!(
            error.starts_with("line 3: ") && !error.contains("hunter2"),
            "{error}"
        );
    }

    #[test]
    fn malformed_settings_are_rejected_at_load() {
        for bad in [
            "[[Discord.visit.capture]]\nserver='1'",
            "[[visit.capture]]\nserver='1'",
            "[discord.visit.capture]",
            "[discord.visit.keep_unread]",
            "[[discord.visit.captures]]",
            "[[discord.visit.capture]]\nserver='1'\nchannels='2'",
            "[[discord.visit.keep_unread]]\nserver='1'\nchannels=[]",
            "[[discord.visit.capture]]\nserver='1'\nchannel=['2']",
            "[[discord.visit.keep_unread]]\nserver='900'\nchannels=['07']",
            "[[discord.visit.keep_unread]]\nserver='+900'",
            "[[discord.visit.capture]]\nserver='0900'",
            "[[discord.visit.capture]]\nchannels=['2']",
            "[discord.visit]\nskip='2'",
            "[discord.visit]\nskip=[]",
            "[discord.visit]\nhome='2'\nskip=['2']",
            "[File]\nbucket='x'",
            "[discord.visit]\nskip=['07']",
            "[discord.visit]\nevery_minutes=nan",
            "[screen]\nharness='/bin/ui'\nlock_file='relative'\npolicy={}",
            "[screen]\nharness='/bin/ui'\nlock_file='/lock'\npolicy={screen_lock='/lock'}",
        ] {
            assert!(
                Config::parse(&format!("collector='unused'\n{bad}")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn omitted_sources_stay_off() {
        let on = |text: &str| {
            let cfg = Config::parse(&format!("collector='x'\n{text}")).unwrap();
            PLATFORMS.map(|p| cfg.enabled(p))
        };
        assert_eq!(on(""), [false; 3]);
        let some = on("[discord]\ndms=true\n[signal]\nenabled=false");
        assert_eq!(some, [false, true, false]);
    }
}

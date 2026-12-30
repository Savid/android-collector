//! One collection run: read what the apps stored, convert it, send what is new.
//!
//! App files are only ever read. SQLite databases (Telegram's cache4.db, Discord's message
//! store) are copied with their -wal file into a private directory first and opened there,
//! so the apps' own files are never opened by SQLite, locked or checkpointed.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::config::{Config, PLATFORMS};
use crate::discord::{self, Merged};
use crate::memory::Memory;
use crate::record::Message;
use crate::state::{State, now};
use crate::tl::Schema;
use crate::{Stats, otlp, signal_db, signal_export, signal_key, telegram};

pub const BATCH: usize = 500;

/// Entries of `dir` whose names start with `prefix` and end with `suffix`, sorted.
pub fn glob(dir: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| {
                    let n = e.file_name();
                    let n = n.to_string_lossy();
                    n.len() >= prefix.len() + suffix.len()
                        && n.starts_with(prefix)
                        && n.ends_with(suffix)
                        && !n.starts_with('.')
                })
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Do not silently pick the first account or ignore an unreadable store.
pub(crate) fn discord_stores(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut stores = Vec::new();
    if dir.try_exists()? {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(b"@account.")
                && entry.path().join("a").try_exists()?
            {
                stores.push(entry.path());
            }
        }
    }
    stores.sort();
    Ok(stores)
}

/// A file's size and time of change.
type Fingerprint = Option<(u64, std::time::SystemTime)>;

fn fingerprint(p: &Path) -> Fingerprint {
    fs::metadata(p)
        .ok()
        .map(|m| (m.len(), m.modified().unwrap_or(std::time::UNIX_EPOCH)))
}

/// A private copy of an app's database, removed when dropped.
pub(crate) struct Copy {
    dir: PathBuf,
    pub path: PathBuf,
}
impl Drop for Copy {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

const COPY: &str = "android-collector-";
/// Free storage below which nothing is sent.
const LEAST_SPACE: u64 = 16 << 20;
/// A larger database is copied to flash rather than taking this much memory.
const IN_MEMORY: u64 = 200 << 20;

/// Folders in memory, where a copy costs no flash. Android has only /dev.
fn memory() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    ["/dev/shm", "/dev"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| {
            let Ok(name) = std::ffi::CString::new(p.as_os_str().as_bytes()) else {
                return false;
            };
            // SAFETY: statfs is plain data, and the call fills it in before it is read.
            let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
            unsafe {
                libc::statfs(name.as_ptr(), &mut fs) == 0
                    && fs.f_type as i64 == libc::TMPFS_MAGIC
                    && libc::access(name.as_ptr(), libc::W_OK) == 0
            }
        })
}

/// Copies a SQLite database and its -wal file, retrying while the app is writing to them.
pub(crate) fn copy_db(cfg: &Config, src: &Path) -> std::io::Result<Copy> {
    use std::os::unix::fs::DirBuilderExt;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let wal_src = PathBuf::from(format!("{}-wal", src.display()));
    let size = |p| fs::metadata(p).map_or(0, |m| m.len());
    let base = memory()
        .filter(|_| size(src) + size(&wal_src) <= IN_MEMORY)
        .unwrap_or_else(|| cfg.state_dir.clone());
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = base.join(format!("{COPY}{}-{n}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let copy = Copy {
        path: dir.join("db"),
        dir,
    };
    let wal = copy.dir.join("db-wal");
    for attempt in 0..5 {
        let _ = fs::remove_file(&wal);
        let before = (fingerprint(src), fingerprint(&wal_src));
        fs::copy(src, &copy.path)?;
        match fs::copy(&wal_src, &wal) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        if (fingerprint(src), fingerprint(&wal_src)) == before {
            return Ok(copy);
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(200 * (attempt + 1)));
        }
    }
    Err(std::io::Error::other(
        "database changed during every copy attempt",
    ))
}

/// Removes copies whose process was stopped before it could.
pub(crate) fn remove_abandoned_copies(cfg: &Config) {
    for base in memory().into_iter().chain([cfg.state_dir.clone()]) {
        for entry in fs::read_dir(base).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let pid = name
                .to_str()
                .and_then(|n| n.strip_prefix(COPY)?.split_once('-')?.0.parse::<u32>().ok());
            if pid.is_some_and(|pid| !Path::new(&format!("/proc/{pid}")).exists()) {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
}

static TELEGRAM: Memory<HashMap<PathBuf, telegram::Known>> = Memory::new("memory:telegram");
static DISCORD: Memory<DiscordSeen> = Memory::new("memory:discord");
static SIGNAL: Memory<[Fingerprint; 2]> = Memory::new("memory:signal");

struct DiscordSeen {
    cache: discord::Cache,
    stores: HashMap<PathBuf, discord::Store>,
    /// Something was still waiting for the receiver.
    waiting: bool,
    /// Every channel needs a look next time.
    recheck: bool,
}

pub type Log<'a> = &'a mut dyn FnMut(&str);

fn locked_state(cfg: &Config, visiting: bool) -> Result<(File, State), String> {
    fs::create_dir_all(&cfg.state_dir).map_err(|e| format!("{}: {e}", cfg.state_dir.display()))?;
    let lock = File::create(cfg.state_dir.join("lock")).map_err(|e| e.to_string())?;
    if visiting {
        // A visit often triggers inotify itself. Allow a short overlap with
        // that scan, but never wait through a backlog of network attempts.
        let deadline = std::time::Instant::now() + Duration::from_millis(1500);
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err("collection in progress, deferring visit".into());
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e.to_string()),
            }
        }
    } else {
        lock.lock().map_err(|e| e.to_string())?;
    }
    let st = State::open(&cfg.state_dir.join("state.db")).map_err(|e| e.to_string())?;
    Ok((lock, st))
}

/// Watch mode can still deliver previously staged records without an app database.
pub(crate) fn retry_queue(cfg: &Config, log: Log) -> Result<(), String> {
    if cfg.state_dir.join("state.db").is_file() {
        let (_lock, st) = locked_state(cfg, false)?;
        for platform in ["discord", "telegram", "signal"] {
            if !cfg.enabled(platform) {
                continue;
            }
            let n = queue_count(platform, &st).map_err(|e| e.to_string())?;
            // A crash can leave the last batch acknowledged but pages unconfirmed.
            if n > 0 {
                flush_queue(platform, cfg, &st, &Stats::new(), log)?;
            } else if platform == "discord" {
                crate::visit::confirm_pages(&st).map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

/// Returns Ok(true) when the current collection and eligible uploads succeeded.
pub fn run(cfg: &Config, only: &HashSet<String>, dry_run: bool, log: Log) -> Result<bool, String> {
    run_inner(cfg, only, dry_run, log, None, None)
}

/// Active visits only stage durable rows. Never wait on uploads while owning the UI.
pub(crate) fn stage_telegram(
    cfg: &Config,
    head: Option<(i64, i64)>,
    log: Log,
) -> Result<bool, String> {
    run_inner(
        cfg,
        &["telegram".to_string()].into(),
        false,
        log,
        head,
        Some(&mut Visiting::default()),
    )
}
/// Returns the complete pages of at least the visited `channel`.
pub(crate) fn stage_discord(
    cfg: &Config,
    channel: &str,
    log: Log,
) -> Result<Vec<discord::Page>, String> {
    let mut visit = Visiting {
        channel,
        pages: Vec::new(),
    };
    let only = ["discord".to_string()].into();
    if !run_inner(cfg, &only, false, log, None, Some(&mut visit))? {
        return Err("collection failed during visit".into());
    }
    Ok(visit.pages)
}

/// What a scan during a visit is asked for, and returns.
#[derive(Default)]
struct Visiting<'a> {
    channel: &'a str,
    pages: Vec<discord::Page>,
}

/// One run over the apps' data.
struct Run<'a> {
    cfg: &'a Config,
    st: &'a State,
    only: &'a HashSet<String>,
    dry_run: bool,
    /// A visit only stages what it finds. The watcher sends it.
    visiting: bool,
    accounts: HashMap<String, String>,
    files_read: usize,
    /// What a dry run found.
    found: Vec<(&'static str, Vec<Message>, Stats)>,
}

fn run_inner(
    cfg: &Config,
    only: &HashSet<String>,
    dry_run: bool,
    log: Log,
    head: Option<(i64, i64)>,
    visit: Option<&mut Visiting>,
) -> Result<bool, String> {
    let e = |e: rusqlite::Error| e.to_string();
    let (_lock, st) = locked_state(cfg, visit.is_some())?;
    let mut run = Run {
        cfg,
        st: &st,
        only,
        dry_run,
        visiting: visit.is_some(),
        accounts: cfg.accounts(),
        files_read: 0,
        found: Vec::new(),
    };
    let wanted = |p: &str| cfg.enabled(p) && (only.is_empty() || only.contains(p));
    let mut ok = true;
    if wanted("telegram") {
        ok &= read_telegram(&mut run, head, log)?;
    }
    if wanted("discord") {
        ok &= read_discord(&mut run, visit, log)?;
    }
    if wanted("signal") {
        ok &= read_signal(&mut run, log)?;
    }
    log(&format!("read {} paths on the phone", run.files_read));

    for (platform, msgs, stats) in &run.found {
        let new = st.unsent(msgs).map_err(e)?;
        for batch in new.chunks(BATCH) {
            println!("{}", otlp::payload(batch, &cfg.device));
        }
        log(&format!(
            "{platform}: {}; {} new or changed records printed",
            stats.summary(),
            new.len()
        ));
    }
    st.commit().map_err(e)?;
    Ok(ok)
}

fn read_telegram(run: &mut Run, head: Option<(i64, i64)>, log: Log) -> Result<bool, String> {
    let Run {
        cfg,
        st,
        dry_run,
        visiting,
        ..
    } = *run;
    let e = |e: rusqlite::Error| e.to_string();
    let mut ok = true;
    let files = cfg.phone_path(&format!("data/data/{}/files", cfg.telegram_package()));
    let mut dbs: Vec<PathBuf> = vec![files.join("cache4.db")];
    dbs.extend(
        glob(&files, "account", "")
            .into_iter()
            .map(|d| d.join("cache4.db")),
    );
    let mut dbs: Vec<PathBuf> = dbs.into_iter().filter(|p| p.is_file()).collect();
    dbs.sort();
    let tg_visit = cfg.telegram_visit();
    let mut complete = !dbs.is_empty();
    let mut verified = None;
    let mut restricted = st.restricted_telegram().map_err(e)?;
    let mut finished = Vec::new();
    let last = if dry_run {
        None
    } else {
        TELEGRAM.take(cfg, st).map_err(e)?
    };
    let (mut known, full) = last.unwrap_or_else(|| (HashMap::new(), Instant::now()));
    let (mut msgs, mut st_tg) = (Vec::new(), Stats::new());
    let stage = |batch: &mut Vec<Message>,
                 unfinished: &dyn Fn() -> Result<(), String>|
     -> Result<(), String> {
        let mut new = st.unsent(batch).map_err(e)?;
        if !new.is_empty() {
            unfinished()?;
        }
        st.apply_timers(&mut new, cfg.keep_self_destructing(&cfg.telegram))
            .map_err(e)?;
        st.stage_telegram(&new).map_err(e)?;
        batch.clear();
        Ok(())
    };
    let mut excluded = 0;
    for db in &dbs {
        run.files_read += 1;
        // Staging commits in batches. A crash or a failed database read must
        // not release those batches before all expiry checks have committed.
        let marker = format!(
            "tg-scanning:{}",
            db.strip_prefix(&files).unwrap_or(db).display()
        );
        // Not before it is needed: most scans find nothing, and this is a write to flash.
        let marked = Cell::new(false);
        let unfinished = || -> Result<(), String> {
            if !dry_run && !marked.replace(true) {
                st.set_mark(&marker, "1").map_err(e)?;
            }
            Ok(())
        };
        let mut seen = known.remove(db).unwrap_or_default();
        let scan = copy_db(cfg, db)
            .map_err(|e| e.to_string())
            .and_then(|copy| {
                if st.telegram_count().map_err(e)? > 0 {
                    unfinished()?;
                }
                telegram::scan_tracking(
                    &copy.path,
                    Schema::default_schema(),
                    cfg.keep_self_destructing(&cfg.telegram),
                    &mut seen,
                    head.filter(|_| db == &files.join("cache4.db")),
                    |mut m| {
                        if tg_visit.as_ref().is_some_and(|v| !v.includes(&m.chat_id)) {
                            excluded += 1;
                            return Ok(());
                        }
                        if let Some(a) = run.accounts.get("telegram").filter(|a| !a.is_empty()) {
                            m.account.clone_from(a);
                        }
                        msgs.push(m);
                        if !dry_run && msgs.len() >= BATCH {
                            stage(&mut msgs, &unfinished)?;
                        }
                        Ok(())
                    },
                    |uid, mid, id| {
                        if head == Some((uid, mid))
                            && db == &files.join("cache4.db")
                            && tg_visit.as_ref().is_some_and(|v| v.includes(id))
                        {
                            verified = Some((uid, mid));
                        }
                    },
                    |chat, mid, timed| {
                        let id = (chat.to_owned(), mid.to_string());
                        if timed && !dry_run {
                            st.remember_timer(&id.0, &id.1).map_err(e)?;
                        }
                        restricted.insert(id);
                        Ok(())
                    },
                )
                .inspect_err(|_| {
                    let _ = unfinished();
                })
            });
        match scan {
            Ok((_, s)) => {
                finished.push(marker.clone());
                st_tg.merge(&s, "");
                known.insert(db.clone(), seen);
            }
            Err(err) => {
                log(&format!("telegram: {}: {err}", db.display()));
                complete = false;
                st_tg.add(UNREADABLE, 1);
            }
        }
        if !dry_run {
            stage(&mut msgs, &unfinished)?;
        }
    }
    st_tg.set("outside capture", excluded);
    if dry_run {
        if !cfg.keep_self_destructing(&cfg.telegram) {
            st.apply_timers(&mut msgs, false).map_err(e)?;
            msgs.retain(|m| !restricted.contains(&(m.chat_id.clone(), m.message_id.clone())));
        }
        run.found.push(("telegram", msgs, st_tg));
    } else {
        note_unread(st, "telegram", &st_tg).map_err(e)?;
        st.restrict_telegram(&restricted, &finished).map_err(e)?;
        if complete {
            TELEGRAM.keep(cfg, st, known, full).map_err(e)?;
        }
        // Only this snapshot can prove the head was staged, already sent, or
        // intentionally excluded. A row's mere presence cannot prove that.
        if complete && let Some((uid, mid)) = verified {
            st.set_mark(&format!("tg-last:{uid}"), &mid.to_string())
                .map_err(e)?;
        }
        let delivered = !visiting
            && (complete || dbs.is_empty())
            && flush_queue("telegram", cfg, st, &st_tg, log)?;
        let scope = cfg.telegram_visit();
        let waiting = st
            .telegram_waiting(cfg.keep_self_destructing(&cfg.telegram))
            .map_err(e)?
            .iter()
            .any(|chat| scope.as_ref().is_none_or(|v| v.includes(chat)));
        if complete && delivered && !waiting {
            st.ran("telegram").map_err(e)?;
        }
        ok = (visiting || delivered) && (complete || dbs.is_empty());
    }
    Ok(ok)
}

fn read_discord(run: &mut Run, visit: Option<&mut Visiting>, log: Log) -> Result<bool, String> {
    let Run {
        cfg,
        st,
        dry_run,
        visiting,
        ..
    } = *run;
    let e = |e: rusqlite::Error| e.to_string();
    let mut discord_ok = true;
    let last = if dry_run {
        None
    } else {
        DISCORD.take(cfg, st).map_err(e)?
    };
    let learned = st.changes();
    for (cid, target) in cfg.discord_channels() {
        if target == "dm" {
            st.learn_channel(&cid, "", "", "dm").map_err(e)?;
        } else {
            st.learn_channel(&cid, &target, "", "guild").map_err(e)?;
        }
    }
    let cache = cfg.phone_path("data/data/com.discord/cache/http-cache");
    let mut s = Stats::new();
    let (last_cache, last_stores, was_waiting, last_full) = match last {
        Some((l, full)) => (l.cache, l.stores, l.waiting, (!l.recheck).then_some(full)),
        None => (discord::Cache::default(), HashMap::new(), false, None),
    };
    if cache.try_exists().unwrap_or(true)
        && let Err(err) = fs::read_dir(&cache)
    {
        discord_ok = false;
        log(&format!("discord: cannot read cache: {err}"));
    } else if cache.is_dir() {
        run.files_read += 1;
    } else {
        s.add("http-cache no http-cache found", 1);
    }
    let (cached, mut asked) = if cache.is_dir() {
        discord::read_cache(&cache, st, last_cache).map_err(e)?
    } else {
        last_cache.gone()
    };
    s.merge(&cached.stats(), "http-cache ");
    let mut source = !cached.is_empty();
    let kv_root = cfg.phone_path("data/data/com.discord/files/kv-storage");
    let dirs = discord_stores(&kv_root).unwrap_or_else(|err| {
        discord_ok = false;
        log(&format!("discord: cannot enumerate stores: {err}"));
        Vec::new()
    });
    let pending = st.pending().map_err(e)?;
    asked.extend(pending.iter().map(|m| m.channel_id.clone()));
    // A visit looks at all pages of its channel.
    asked.extend(visit.iter().map(|v| v.channel.to_owned()));
    // With one store and no new names, only channels that changed need a look.
    let partial = last_full.filter(|_| discord_ok && dirs.len() == 1 && st.changes() == learned);
    let mut changed = None;
    let mut stores = HashMap::new();
    let mut scans = Vec::new();
    for dir in dirs {
        let db = dir.join("a");
        run.files_read += 1;
        let last = last_stores.get(&dir);
        let asked = partial.and(last).map(|l| (l, asked.clone()));
        let scan = copy_db(cfg, &db)
            .map_err(|e| e.to_string())
            .and_then(|copy| {
                let scan = discord::scan_store(&copy.path, st, asked)?;
                let learned = st.changes();
                let replaced = discord::overwritten(&scan.log, st, &scan.store, last)?;
                Ok((scan, replaced, st.changes() != learned))
            });
        match scan {
            Ok((scan, replaced, learned)) => {
                source = true;
                s.merge(&scan.stats, "app-db ");
                s.add("replaced messages", replaced.len() as i64);
                changed = scan.changed;
                scans.push(replaced);
                scans.push(scan.messages.into_values().collect());
                // A name from an earlier state can matter to any channel.
                if !learned {
                    stores.insert(dir, scan.store);
                }
            }
            Err(err) => {
                discord_ok = false;
                log(&format!("discord: {}: {err}", db.display()));
                s.add("app-db unreadable database copies, retry next run", 1);
            }
        }
    }
    let full = match (&changed, partial) {
        (Some(changed), Some(full)) => {
            s.set("changed channels", changed.len() as i64);
            s.set("partial scan", 1);
            full
        }
        _ => Instant::now(),
    };
    let wanted = |channel: &str| changed.as_ref().is_none_or(|c| c.contains(channel));
    let (from_cache, mut pages) = cached.select(wanted);
    s.set("http-cache messages", from_cache.len() as i64);
    // Later sources win for the same message version: held-back records, then the HTTP
    // cache, then the app's own store, so a message seen in both is always sent the same way.
    let mut merged = Merged::new();
    for m in pending
        .into_iter()
        .chain(from_cache.into_values())
        .chain(scans.into_iter().flatten())
    {
        discord::put(&mut merged, m);
    }
    let present: HashSet<String> = merged.values().map(|m| m.message_id.clone()).collect();
    let (mut ready, unresolved) =
        discord::resolve(merged.into_values().collect(), st).map_err(e)?;

    s.set("waiting for a server ID", unresolved.len() as i64);
    let now_ms = crate::visit::now_ms();
    // A failed snapshot is not evidence that a message has disappeared.
    if !source {
        log("discord: no readable source, leaving freshness unchanged");
        // A queue-only retry can still succeed after the source is gone.
        if run.only.contains("discord") && (visiting || st.queued_count().map_err(e)? == 0) {
            discord_ok = false;
        }
    }
    let deleted = if discord_ok
        && s.get("app-db malformed messages") == 0
        && s.get("http-cache malformed messages") == 0
    {
        discord::deletes(&pages, &present, st, now_ms).map_err(e)?
    } else {
        Vec::new()
    };
    s.set("deletes seen", deleted.len() as i64);
    ready.extend(deleted);
    if let Some(v) = cfg.discord_scope() {
        let before = ready.len();
        crate::visit::captured(st, &v, &mut ready).map_err(e)?;
        s.set("outside capture", (before - ready.len()) as i64);
    }
    let reactions_to_record = discord::reaction_rows(&mut ready, st, now_ms).map_err(e)?;
    let account = run.accounts.get("discord").cloned().unwrap_or_default();
    for m in &mut ready {
        m.account = account.clone();
    }
    if dry_run {
        run.found.push(("discord", ready, s));
    } else {
        note_unread(st, "discord", &s).map_err(e)?;
        // First, so that a crash in between cannot lose a link.
        if cfg.files.is_some() {
            st.want_files(&ready).map_err(e)?;
        }
        for m in &mut ready {
            m.files.clear();
        }
        let new = st.unsent(&ready).map_err(e)?;
        // Only complete, in-scope pages in this very snapshot can drive navigation.
        let ids: HashSet<_> = ready
            .iter()
            .filter(|m| matches!(m.event.as_str(), "message" | "edit"))
            .filter_map(|m| Some((m.channel_id.as_str(), discord::snowflake(&m.message_id)?)))
            .collect();
        pages.retain(|p| {
            discord_ok
                && !p.ids.is_empty()
                && p.ids
                    .iter()
                    .all(|id| ids.contains(&(p.channel_id.as_str(), *id)))
        });
        st.stage_discord_pages(&new, &unresolved, &reactions_to_record, &ready, &pages)
            .map_err(e)?;
        // Only acknowledged pages can advance a verified Discord checkpoint.
        let delivered = if visiting {
            new.is_empty() && st.queued_count().map_err(e)? == 0
        } else {
            flush_queue("discord", cfg, st, &s, log)?
        };
        // checkpoint checks pending history separately for each channel.
        if discord_ok {
            let deferred = st.deferred().map_err(e)?;
            if !deferred.is_empty() {
                ready.retain(|m| !deferred.contains(&m.key()));
            }
            crate::visit::checkpoint(st, &ready, &pages).map_err(e)?;
            let waiting = !delivered || !deferred.is_empty();
            if !waiting && source {
                st.ran("discord").map_err(e)?;
            }
            // Anything damaged is read again.
            let damaged =
                s.get("http-cache malformed messages") + s.get("app-db malformed messages");
            if damaged == 0 {
                let seen = DiscordSeen {
                    cache: cached,
                    stores,
                    waiting,
                    // What was delivered just now can move any channel's checkpoint.
                    recheck: was_waiting && !waiting,
                };
                DISCORD.keep(cfg, st, seen, full).map_err(e)?;
            }
        }
        if let Some(v) = visit {
            v.pages = pages;
        }
        discord_ok &= visiting || delivered;
    }
    Ok(discord_ok)
}

fn read_signal(run: &mut Run, log: Log) -> Result<bool, String> {
    let Run {
        cfg, st, dry_run, ..
    } = *run;
    let e = |e: rusqlite::Error| e.to_string();
    let private = cfg.signal_visit.is_some();
    let db = cfg.signal_db();
    let keep = cfg.keep_self_destructing(&cfg.signal);
    let account = run.accounts.get("signal").map(String::as_str).unwrap_or("");
    let base = if private {
        cfg.phone_path(crate::signal_visit::INBOX)
    } else {
        cfg.phone_path(&format!("data/media/0/{}", cfg.signal_export_dir()))
    };
    let mut s = Stats::new();
    // Later exports resolve group identities and deletes using rows staged
    // by earlier ones. A dry run needs the same view, rolled back at the end.
    let preview = dry_run
        .then(|| st.signal_transaction())
        .transpose()
        .map_err(e)?;
    let mut complete = true;
    let mut has_export = false;
    let mut parsed = false;
    for export in glob(&base, "signal-export-", "") {
        let path = export.join("main.jsonl");
        let name = export.file_name().unwrap_or_default().to_string_lossy();
        let mark = format!(
            "signal-export:data/media/0/{}/{name}/main.jsonl",
            cfg.signal_export_dir()
        );
        if private {
            if !crate::signal_visit::confirmed(&export) {
                continue;
            }
            if !crate::signal_visit::ready(&export) {
                complete = false;
                log("signal: confirmed export missing data, retaining for inspection");
                continue;
            }
        } else if !path.is_file() {
            continue;
        }
        has_export = true;
        // A manual export may end at a valid frame boundary while Signal
        // is still writing it. Mark exactly the bytes we parse and stage.
        let content = fs::read_to_string(&path);
        let digest = match &content {
            Ok(data) if !private => {
                let hash = crate::sha256(data);
                if st.mark(&mark).map_err(e)?.as_ref() == Some(&hash) {
                    continue;
                }
                Some(hash)
            }
            _ => None,
        };
        run.files_read += 1;
        parsed = true;
        match content
            .map_err(|err| err.to_string())
            .and_then(|data| signal_export::parse(&data, st, account, keep))
        {
            Ok(exported) => {
                s.merge(&exported.stats, "");
                let since = match db {
                    true => Some(signal_since(cfg, st, crate::visit::now_ms())?.0),
                    false => None,
                };
                let messages = st.missing_from(exported.messages, since).map_err(e)?;
                let stage = |tx: &rusqlite::Transaction<'_>| {
                    st.withhold_signal(tx, &exported.withheld)?;
                    st.stage_signal(tx, &messages, exported.backup_ms)
                };
                if let Some(tx) = &preview {
                    stage(tx).map_err(e)?;
                    continue;
                }
                let tx = st.signal_transaction().map_err(e)?;
                stage(&tx).map_err(e)?;
                tx.commit().map_err(e)?;
                if private {
                    // Only exports in the private provider with confirmed UI success.
                    crate::signal_visit::discard(&export)
                        .map_err(|e| format!("Signal inbox cleanup: {e}"))?;
                    let tx = st.signal_transaction().map_err(e)?;
                    st.signal_exported(&tx, exported.backup_ms).map_err(e)?;
                    tx.commit().map_err(e)?;
                } else if let Some(hash) = digest {
                    st.set_mark(&mark, &hash).map_err(e)?;
                }
            }
            Err(err) => {
                complete = false;
                log(&format!("signal: {name}: {err}"));
                s.add("unreadable exports", 1);
            }
        }
    }
    if db {
        parsed = true;
        run.files_read += 1;
        let key = signal_key::recover_key;
        match read_signal_db(cfg, st, key, preview.as_ref(), account, &mut s) {
            Ok(()) if dry_run => {}
            Ok(()) => st.note_time("signal-read").map_err(e)?,
            Err(err) => {
                complete = false;
                log(&format!("signal: database: {err}"));
                s.add(UNREADABLE, 1);
            }
        }
    }
    if let Some(tx) = preview {
        let count = st.signal_count().map_err(e)?;
        let mut rows = st.signal_queued(0, count, false).map_err(e)?;
        rows.extend(st.signal_queued(0, count, true).map_err(e)?);
        tx.rollback().map_err(e)?;
        run.found
            .push(("signal", rows.into_iter().map(|(_, m)| m).collect(), s));
    } else {
        if parsed {
            note_unread(st, "signal", &s).map_err(e)?;
        }
        let delivered = flush_queue("signal", cfg, st, &s, log)?;
        if complete && delivered && st.signal_count().map_err(e)? == 0 {
            // An empty inbox sweep is not evidence that a fresh export succeeded.
            let read = if db {
                st.mark("signal-read").map_err(e)?
            } else if private {
                st.mark("signal-exported").map_err(e)?
            } else {
                has_export.then(|| now().to_string())
            };
            if read.is_some() && read != st.mark("last-run:signal").map_err(e)? {
                st.set_mark("last-run:signal", &read.unwrap_or_default())
                    .map_err(e)?;
            }
        }
        complete &= delivered;
    }
    Ok(complete)
}

const UNREADABLE: &str = "unreadable database copies, retry next run";

/// Where to start reading Signal, in ms, and the time of the first read. It is `days_back`
/// before the last read, so that it also finds what changed while the phone was off. A wrong
/// clock never makes it go back further than the first read did.
fn signal_since(cfg: &Config, st: &State, now_ms: i64) -> Result<(i64, i64), String> {
    let time = |name| st.time(name).map_err(|e| e.to_string());
    let last = time("signal-read")?.map(|t| t * 1000);
    let first = time("signal-start")?.or(last).unwrap_or(now_ms);
    let from = last.map_or(now_ms, |t| t.min(now_ms)).max(first);
    Ok((from - cfg.signal_days_back() * 86_400_000, first))
}

/// Stages what is new in Signal's own database.
fn read_signal_db(
    cfg: &Config,
    st: &State,
    key: impl Fn() -> Result<String, String>,
    preview: Option<&rusqlite::Transaction>,
    account: &str,
    stats: &mut Stats,
) -> Result<(), String> {
    let e = |e: rusqlite::Error| e.to_string();
    let dir = cfg.phone_path(signal_db::DIR);
    let files = signal_db::FILES.map(|f| fingerprint(&dir.join(f)));
    if files[0].is_none() {
        return Err("not found, or the phone was not unlocked yet".into());
    }
    let last = match preview {
        Some(_) => None,
        None => SIGNAL.take(cfg, st).map_err(e)?,
    };
    if last.is_none_or(|(seen, _)| seen != files) {
        let now_ms = crate::visit::now_ms();
        let (since, first) = signal_since(cfg, st, now_ms)?;
        let keep = cfg.keep_self_destructing(&cfg.signal);
        let key = key()?;
        let copy = copy_db(cfg, &dir.join(signal_db::FILES[0])).map_err(|e| e.to_string())?;
        let found = signal_db::read(&copy.path, &key, st, account, since, now_ms, keep)?;
        stats.merge(&found.stats, "");
        let stage = |tx: &rusqlite::Transaction| {
            if st.mark("signal-start")?.is_none() {
                st.mark_within(tx, "signal-start", &first.to_string())?;
            }
            for (name, value) in &found.marks {
                st.mark_within(tx, name, value)?;
            }
            st.note_cut(tx, &found.cut, now_ms)?;
            st.withhold_signal(tx, &found.withheld)?;
            st.stage_signal(tx, &st.unsent(&found.messages)?, now_ms)
        };
        if let Some(tx) = preview {
            return stage(tx).map_err(e);
        }
        let tx = st.signal_transaction().map_err(e)?;
        stage(&tx).map_err(e)?;
        tx.commit().map_err(e)?;
    }
    // Every read is a full one.
    SIGNAL.keep(cfg, st, files, Instant::now()).map_err(e)
}

/// What the latest scan saw but could not read: an app may have changed its format.
fn note_unread(st: &State, platform: &str, stats: &Stats) -> rusqlite::Result<()> {
    let n: i64 = [
        "undecodable rows",
        "expiry unknown, retry after decode",
        UNREADABLE,
        "http-cache malformed messages",
        "app-db malformed messages",
        "app-db unreadable database copies, retry next run",
        signal_export::NO_TIME,
        "unreadable exports",
    ]
    .iter()
    .map(|k| stats.get(k))
    .sum();
    let (name, n) = (format!("unread:{platform}"), n.to_string());
    if st.mark(&name)?.as_ref() != Some(&n) {
        st.set_mark(&name, &n)?;
    }
    Ok(())
}

/// Tells the receiver once an hour how each source is doing. It can raise an alarm when
/// these records stop, or when what they say looks wrong.
pub(crate) fn report_health(cfg: &Config) -> Result<(), String> {
    let e = |e: rusqlite::Error| e.to_string();
    let st = State::open(&cfg.state_dir.join("state.db")).map_err(e)?;
    let last = st.time("health").map_err(e)?;
    if last.is_some_and(|t| (0..3600).contains(&(now() - t))) {
        return Ok(());
    }
    let accounts = cfg.accounts();
    let mut records = Vec::new();
    for platform in PLATFORMS.into_iter().filter(|p| cfg.enabled(p)) {
        let at = now() * 1000;
        let mut m = Message::new(platform, String::new(), String::new(), at, at, "");
        m.event = "health".into();
        m.account = accounts.get(platform).cloned().unwrap_or_default();
        let mark = |name: &str| st.mark(&format!("{name}:{platform}")).map_err(e);
        let app = platform[..1].to_uppercase() + &platform[1..];
        for (k, v) in [
            ("health.last_run", mark("last-run")?),
            (
                "health.last_new",
                st.last_sent(platform).map_err(e)?.map(|t| t.to_string()),
            ),
            (
                "health.queued",
                Some(queue_count(platform, &st).map_err(e)?.to_string()),
            ),
            ("health.unread", mark("unread")?),
            (
                "health.visit",
                fs::read_to_string(cfg.state_dir.join(format!("visit-{app}"))).ok(),
            ),
        ] {
            if let Some(v) = v {
                m.extra.insert(k.into(), v.trim().into());
            }
        }
        if platform == "discord" && cfg.files.is_some() {
            let (waiting, ..) = st.file_counts().map_err(e)?;
            m.extra
                .insert("health.files".into(), waiting.to_string().into());
        }
        records.push(m);
    }
    otlp::post_batch(&cfg.collector, &records, &cfg.device, &cfg.headers)
        .map_err(|e| e.to_string())?;
    st.set_mark("health", &now().to_string()).map_err(e)
}

fn queue_count(platform: &str, st: &State) -> rusqlite::Result<usize> {
    match platform {
        "signal" => st.signal_count(),
        "telegram" => st.telegram_count(),
        _ => st.queued_count(),
    }
}

/// Recheck the active scope before retrying records from a previous configuration.
/// Leave excluded records queued until that scope is enabled again.
fn flush_queue(
    platform: &str,
    cfg: &Config,
    st: &State,
    stats: &Stats,
    log: Log,
) -> Result<bool, String> {
    let tg = platform == "telegram";
    if tg && st.telegram_incomplete().map_err(|e| e.to_string())? {
        log("telegram: waiting for a complete database scan before retrying delivery");
        return Ok(false);
    }
    if st.receiver_rests().map_err(|e| e.to_string())? {
        log(&format!(
            "{platform}: {}; the receiver does not answer, trying it again later",
            stats.summary()
        ));
        return Ok(false);
    }
    // What is sent could not be noted, and would be sent again on every run.
    if crate::files::free(&cfg.state_dir).is_ok_and(|n| n < LEAST_SPACE) {
        log(&format!("{platform}: storage is full, not sending"));
        return Ok(false);
    }
    let scope = cfg.telegram_visit();
    let signal = platform == "signal";
    let total = queue_count(platform, st).map_err(|e| e.to_string())?;
    let visit = cfg.discord_scope();
    let mut sent = 0;
    let mut excluded = 0;
    let mut delayed = 0;
    let mut ok = true;
    // What was refused before goes last, or enough of it would hold back the rest for good.
    'queue: for again in [false, true] {
        let mut cursor = 0;
        loop {
            let rows = if signal {
                st.signal_queued(cursor, BATCH, again)
            } else if tg {
                let keep = cfg.keep_self_destructing(&cfg.telegram);
                st.telegram_queued(cursor, BATCH, keep, again)
            } else {
                st.discord_queued(cursor, BATCH, again)
            }
            .map_err(|e| e.to_string())?;
            let Some((last, _)) = rows.last() else {
                break;
            };
            cursor = *last;
            let mut batch: Vec<_> = rows.into_iter().map(|(_, m)| m).collect();
            let before = batch.len();
            if tg {
                if let Some(v) = &scope {
                    batch.retain(|m| v.includes(&m.chat_id));
                }
            } else if !signal && let Some(v) = &visit {
                st.forget_queued(batch.iter().filter(|m| crate::visit::is_skipped(v, m)))
                    .map_err(|e| e.to_string())?;
                crate::visit::captured(st, v, &mut batch).map_err(|e| e.to_string())?;
            }
            excluded += before - batch.len();
            if batch.is_empty() {
                continue;
            }
            let before = delayed;
            if !send_batch(cfg, st, &batch, &mut sent, &mut delayed, log)? {
                ok = false;
                break 'queue;
            }
            ok &= delayed == before;
        }
    }
    if platform == "discord" {
        crate::visit::confirm_pages(st).map_err(|e| e.to_string())?;
    }
    if delayed > 0 {
        log(&format!(
            "{platform}: {delayed} unconfirmed records queued for a later retry"
        ));
    }
    if excluded > 0 {
        log(&format!(
            "{platform}: {excluded} queued records outside current capture scope"
        ));
    }
    log(&format!(
        "{platform}: {}; {sent} of {total} new or changed records sent",
        stats.summary()
    ));
    Ok(ok)
}

/// Acknowledge accepted parts in order, even if a later part fails.
fn send_batch(
    cfg: &Config,
    st: &State,
    batch: &[Message],
    sent: &mut usize,
    delayed: &mut usize,
    log: Log,
) -> Result<bool, String> {
    /// Attempts in one run while the receiver accepts nothing at all.
    const PROBES: usize = 16;
    let mut stack = vec![batch];
    let mut refused = 0;
    let before = *sent;
    while let Some(part) = stack.pop() {
        let result = otlp::post_batch(&cfg.collector, part, &cfg.device, &cfg.headers);
        let answered = |yes| st.receiver_answered(yes).map_err(|e| e.to_string());
        match result {
            Ok(()) => {
                answered(true)?;
                st.mark_sent(part).map_err(|e| e.to_string())?;
                *sent += part.len();
            }
            Err(
                reason @ (otlp::PostError::TooLarge
                | otlp::PostError::Refused(_)
                | otlp::PostError::Partial(_)),
            ) => {
                if part.len() > 1 {
                    let (left, right) = part.split_at(part.len() / 2);
                    stack.push(right);
                    stack.push(left);
                    continue;
                }
                // One bad record must not hold back the rest. The next run starts after it.
                log(&format!(
                    "{}: {reason}; one record kept for later",
                    part[0].platform
                ));
                st.defer_rejected(part).map_err(|e| e.to_string())?;
                *delayed += 1;
                refused += 1;
                if refused == PROBES && *sent == before {
                    answered(false)?;
                    return Ok(false);
                }
            }
            Err(err) => {
                answered(false)?;
                log(&format!(
                    "{}: {err}; remaining records will be retried next run",
                    part[0].platform
                ));
                return Ok(false);
            }
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_copy_is_private_and_leaves_nothing_behind() {
        use std::os::unix::fs::PermissionsExt;
        let mut cfg = Config::parse("collector='unused'").unwrap();
        cfg.state_dir = std::env::temp_dir().join(format!("copies-{}", std::process::id()));
        fs::create_dir_all(&cfg.state_dir).unwrap();
        let db = cfg.state_dir.join("app");
        fs::write(&db, "main").unwrap();
        fs::write(cfg.state_dir.join("app-wal"), "wal").unwrap();
        let copy = copy_db(&cfg, &db).unwrap();
        let dir = copy.path.parent().unwrap().to_owned();
        assert_eq!(fs::read(&copy.path).unwrap(), b"main");
        assert_eq!(fs::read(dir.join("db-wal")).unwrap(), b"wal");
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let left = cfg.state_dir.join(format!("{COPY}4294967295-0"));
        let other = cfg.state_dir.join(format!("{COPY}backup"));
        fs::create_dir(&left).unwrap();
        fs::create_dir(&other).unwrap();
        remove_abandoned_copies(&cfg);
        assert!(dir.exists() && other.exists() && !left.exists());
        drop(copy);
        assert!(!dir.exists());
        fs::remove_dir_all(cfg.state_dir).unwrap();
    }

    #[test]
    fn empty_outbox_still_confirms_a_page_after_restart() {
        let mut cfg =
            Config::parse("collector='http://localhost:1'\n[discord]\nenabled=true").unwrap();
        cfg.state_dir = std::env::temp_dir().join(format!("confirmed-{}", std::process::id()));
        let db = cfg.state_dir.join("state.db");
        let st = State::open(&db).unwrap();
        let rows = [7, 8].map(|id| {
            let mut m = Message::new("discord", "900".into(), id.to_string(), 0, 0, "test");
            m.channel_id = "6".into();
            m
        });
        let page = discord::Page {
            channel_id: "6".into(),
            query: "limit=25".into(),
            ids: vec![7, 8],
            bodies: vec![],
            received_ms: 0,
        };
        st.set_high("6", 7).unwrap();
        st.stage_discord_pages(&rows, &[], &[], &rows, &[page])
            .unwrap();
        st.mark_sent(&rows).unwrap();
        assert_eq!(st.queued_count().unwrap(), 0);
        assert_eq!(st.pending_pages().unwrap().len(), 1);
        drop(st);
        retry_queue(&cfg, &mut |_| {}).unwrap();
        let reopened = State::open(&db).unwrap();
        assert_eq!(reopened.high("6").unwrap(), Some(8));
        assert!(reopened.pending_pages().unwrap().is_empty());
        drop(reopened);
        fs::remove_dir_all(cfg.state_dir).unwrap();
    }

    #[test]
    fn signals_database_is_read_when_it_changed() {
        use crate::signal_db::tests::{KEY, database};
        let mut cfg = Config::parse("collector='unused'\n[signal]\ndb=true").unwrap();
        cfg.state_dir = std::env::temp_dir().join(format!("signal-read-{}", std::process::id()));
        cfg.root = cfg.state_dir.join("phone");
        let dir = cfg.phone_path(signal_db::DIR);
        fs::create_dir_all(&dir).unwrap();
        let st = State::open(&cfg.state_dir.join("state.db")).unwrap();
        let day = 86_400_000;
        let now = crate::visit::now_ms();
        let write = |rows: &[(i64, &str, i64)]| {
            let path = dir.join("signal.db");
            let _ = fs::remove_file(&path);
            let rows: String = rows
                .iter()
                .map(|(at, body, timer)| {
                    format!(
                        "INSERT INTO message (thread_id, from_recipient_id, type, date_sent,
                             date_received, body, expires_in)
                         VALUES (2, 2, 20, {at}, {at}, '{body}', {timer});"
                    )
                })
                .collect();
            database(&path, &rows);
        };
        let keys = Cell::new(0);
        let read = || {
            let key = || {
                keys.set(keys.get() + 1);
                Ok(KEY.to_string())
            };
            read_signal_db(&cfg, &st, key, None, "", &mut Stats::new())
        };
        let queued = || -> Vec<String> {
            let rows = st.signal_queued(0, 100, false).unwrap();
            rows.into_iter().map(|(_, m)| m.text).collect()
        };

        // Missing is not the same as nothing new.
        assert!(read().is_err() && read().is_err());

        // A first read goes back a week.
        let (old, new) = (now - 8 * day, now - 6 * day);
        write(&[(old, "old", 0), (new, "new", 0)]);
        read().unwrap();
        read().unwrap();
        assert_eq!((queued(), keys.get()), (vec!["new".to_string()], 1));

        // An export made before this read does not undo what it saw.
        write(&[(old, "old", 0), (new, "changed", 0)]);
        read().unwrap();
        let mut stale = st.signal_queued(0, 1, false).unwrap()[0].1.clone();
        stale.text = "new".into();
        let tx = st.signal_transaction().unwrap();
        st.stage_signal(&tx, &[stale], now - 1).unwrap();
        tx.commit().unwrap();
        assert_eq!(queued(), ["changed"]);

        // Off since yesterday, and what changed can be a week older.
        let last = (now - day - day / 2) / 1000;
        st.set_mark("signal-start", &(last * 1000).to_string())
            .unwrap();
        st.set_mark("signal-read", &last.to_string()).unwrap();
        write(&[(old, "old", 0), (new, "changed", 60)]);
        read().unwrap();
        assert_eq!(queued(), ["old"], "a timer takes back what still waits");

        // A failure is not remembered as read.
        write(&[(old, "old", 0), (now, "newest", 0)]);
        let failed = read_signal_db(
            &cfg,
            &st,
            || Err("locked".into()),
            None,
            "",
            &mut Stats::new(),
        );
        assert_eq!(failed, Err("locked".to_string()));
        read().unwrap();
        assert_eq!(queued(), ["old", "newest"]);

        // Messages with a timer only count when asked for.
        write(&[(now - 1, "timed", 60)]);
        read().unwrap();
        assert_eq!(queued(), ["old", "newest"]);
        let mut keep =
            Config::parse("collector='unused'\n[signal]\ndb=true\nkeep_self_destructing=true")
                .unwrap();
        (keep.state_dir, keep.root) = (cfg.state_dir.clone(), cfg.root.clone());
        write(&[(now - 2, "timed", 60)]);
        let key = || Ok(KEY.to_string());
        read_signal_db(&keep, &st, key, None, "", &mut Stats::new()).unwrap();
        assert_eq!(queued(), ["old", "newest", "timed"]);

        // Nor is a file that went away.
        fs::remove_file(dir.join("signal.db")).unwrap();
        assert!(read().is_err() && read().is_err());
        fs::remove_dir_all(&cfg.state_dir).unwrap();
    }

    #[test]
    fn a_wrong_clock_does_not_fetch_the_history() {
        let mut cfg = Config::parse("collector='unused'\n[signal]\ndb=true").unwrap();
        cfg.state_dir = std::env::temp_dir().join(format!("signal-since-{}", std::process::id()));
        let st = State::open(&cfg.state_dir.join("state.db")).unwrap();
        let day = 86_400_000;
        let days = |now: i64| (signal_since(&cfg, &st, now * day).unwrap().0) / day;
        let read = |at: i64| {
            let at = (at * day / 1000).to_string();
            st.set_mark("signal-read", &at).unwrap();
        };
        assert_eq!(days(100), 93);
        st.set_mark("signal-start", &(100 * day).to_string())
            .unwrap();
        read(120);
        assert_eq!((days(121), days(150)), (113, 113));
        assert_eq!(days(1), 93, "the clock was reset");
        read(1);
        assert_eq!(days(121), 93, "and read then");
        read(500);
        assert_eq!(days(121), 114, "it ran ahead");
        fs::remove_dir_all(&cfg.state_dir).unwrap();
    }
}

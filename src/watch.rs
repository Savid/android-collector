//! Ships new messages seconds after they arrive.
//!
//! Watches, with inotify, the folders where each app writes: Discord's message store, and
//! Telegram's and Signal's databases. When one of the files that matters changes, it waits
//! for the writes to settle and runs a collection for that app alone.
//! It also collects everything once at start, to catch up, and every `SWEEP` seconds as a
//! safety net, so a missed event loses nothing.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask, Watches};

use crate::collect;
use crate::config::{Config, PLATFORMS};

/// Seconds without a new event before collecting.
pub const QUIET: f64 = 0.5;
/// Collect anyway once a burst has lasted this long.
pub const MAX_WAIT: f64 = 2.0;
pub const SWEEP: f64 = 600.0;

/// Least time between two runs for one app. Discord soon replaces what it has written.
pub fn min_gap(platform: &str) -> f64 {
    if platform == "discord" { 1.0 } else { 5.0 }
}

/// Seconds to rest after a run that took `took`. A large archive or a receiver that does not
/// answer makes runs long, and must not keep the phone busy.
pub fn rest(platform: &str, took: f64) -> f64 {
    (took * 20.0).clamp(min_gap(platform), 60.0)
}

/// Folder -> (platform, file names that matter; trailing '-' marks a prefix and leading '.' a suffix).
pub type Targets = HashMap<PathBuf, (&'static str, Vec<&'static str>)>;

pub fn targets(cfg: &Config) -> Targets {
    let mut t = Targets::new();
    if cfg.enabled("discord") {
        let mut has_store = false;
        for d in collect::glob(
            &cfg.phone_path("data/data/com.discord/files/kv-storage"),
            "@account.",
            "",
        ) {
            if d.is_dir() {
                has_store |= d.join("a").is_file();
                t.insert(d, ("discord", vec!["a", "a-wal"]));
            }
        }
        // Some Discord installs expose only OkHttp. With no targets, watch
        // would retry the outbox without ever scanning the existing cache.
        let cache = cfg.phone_path("data/data/com.discord/cache/http-cache");
        if !has_store && cache.is_dir() {
            t.insert(cache, ("discord", vec![".0", ".1"]));
        }
    }
    if cfg.enabled("telegram") {
        let d = cfg.phone_path(&format!("data/data/{}/files", cfg.telegram_package()));
        for dir in collect::glob(&d, "account", "").into_iter().chain([d]) {
            if dir.is_dir() {
                t.insert(dir, ("telegram", vec!["cache4.db", "cache4.db-wal"]));
            }
        }
    }
    let signal = cfg.phone_path(crate::signal_db::DIR);
    if cfg.enabled("signal") && cfg.signal_db() && signal.is_dir() {
        t.insert(signal, ("signal", crate::signal_db::FILES.to_vec()));
    }
    t
}

/// The platform a change to `name` in `dir` is about, or None.
pub fn classify(dir: &std::path::Path, name: &str, t: &Targets) -> Option<&'static str> {
    let (platform, names) = t.get(dir)?;
    names
        .iter()
        .any(|n| {
            name == *n
                || (n.ends_with('-') && name.starts_with(n))
                || (n.starts_with('.') && name.ends_with(n))
        })
        .then_some(*platform)
}

/// Platforms to collect now. dirty: platform -> (first event, latest event) since its last run,
/// in seconds on one clock; ready_at: platform -> when it has rested from its last run.
pub fn due(
    dirty: &HashMap<&'static str, (f64, f64)>,
    ready_at: &HashMap<&'static str, f64>,
    now: f64,
) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = dirty
        .iter()
        .filter(|(p, (first, latest))| {
            let settled = now - latest >= QUIET || now - first >= MAX_WAIT;
            settled && ready_at.get(*p).is_none_or(|at| now >= *at)
        })
        .map(|(p, _)| *p)
        .collect();
    out.sort();
    out
}

enum Event {
    Change(WatchDescriptor, OsString),
    Overflow,
}

fn add_watches(
    w: &mut Watches,
    t: &Targets,
    wds: &mut HashMap<WatchDescriptor, PathBuf>,
    log: &mut dyn FnMut(&str),
) {
    for dir in t.keys() {
        match w.add(
            dir,
            WatchMask::MODIFY | WatchMask::CREATE | WatchMask::CLOSE_WRITE | WatchMask::MOVED_TO,
        ) {
            Ok(wd) => {
                wds.insert(wd, dir.clone());
            }
            Err(e) => log(&format!("watch {}: {e}", dir.display())),
        }
    }
}

fn health(cfg: &Config, log: &mut dyn FnMut(&str)) {
    if let Err(e) = collect::report_health(cfg) {
        log(&format!("health record not sent: {e}"));
    }
}

fn collect_now(cfg: &Config, only: &[&str], log: &mut dyn FnMut(&str)) {
    let only: HashSet<String> = only.iter().map(|s| s.to_string()).collect();
    if let Err(e) = collect::run(cfg, &only, false, log) {
        log(&format!("collect failed: {e}"));
        if let Err(err) = collect::retry_queue(cfg, log) {
            log(&format!("outbox retry failed: {err}"));
        }
    }
}

// An active visit triggers its own inotify events. Keep one delayed scan
// even if the visit aborts or no further writes arrive. Never wait on the
// visitor here: the same watcher also services other sources.
fn scan(
    cfg: &Config,
    only: &[&'static str],
    dirty: &mut HashMap<&'static str, (f64, f64)>,
    now: f64,
    log: &mut dyn FnMut(&str),
) {
    let wanted = if only.is_empty() {
        &PLATFORMS[..]
    } else {
        only
    };
    if !cfg.enabled("telegram") || !wanted.contains(&"telegram") {
        return collect_now(cfg, only, log);
    }
    match crate::telegram_visit::try_scan(cfg) {
        Ok(Some(_guard)) => return collect_now(cfg, only, log),
        Ok(None) => {}
        Err(e) => log(&format!("Telegram scan deferred: {e}")),
    }
    dirty.insert("telegram", (now, now));
    let others: Vec<_> = wanted
        .iter()
        .copied()
        .filter(|&p| p != "telegram" && cfg.enabled(p))
        .collect();
    // An empty filter means all sources.
    if !others.is_empty() {
        collect_now(cfg, &others, log);
    }
}

const LOG_LIMIT: u64 = 1 << 20;

/// A supervisor can only rotate between runs, and this one can last months.
/// Appending writers continue at the new end after truncation.
fn rotate(out: &std::fs::File, path: &std::path::Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let meta = out.metadata()?;
    // SAFETY: F_GETFL only reads the flags of an open descriptor.
    let flags = unsafe { libc::fcntl(out.as_raw_fd(), libc::F_GETFL) };
    if path.file_name().is_none_or(|name| name != "collector.log")
        || !meta.is_file()
        || meta.len() <= LOG_LIMIT
        || flags < 0
        || flags & libc::O_APPEND == 0
    {
        return Ok(());
    }
    let mut old = path.as_os_str().to_owned();
    old.push(".1");
    std::fs::copy(path, old)?;
    out.set_len(0)
}

fn rotate_stdout() {
    use std::os::fd::AsFd;
    if let Ok(path) = std::fs::read_link("/proc/self/fd/1")
        && let Ok(fd) = std::io::stdout().as_fd().try_clone_to_owned()
    {
        let _ = rotate(&fd.into(), &path);
    }
}

pub fn watch(cfg: &Config, log: &mut dyn FnMut(&str)) -> Result<(), String> {
    collect::remove_abandoned_copies(cfg);
    if cfg.signal_visit.is_some() {
        let cfg = cfg.clone();
        std::thread::spawn(move || crate::signal_visit::run_loop(&cfg));
        log("scheduling Signal history exports");
    }
    if cfg.telegram_visit().is_some() {
        let cfg = cfg.clone();
        std::thread::spawn(move || crate::telegram_visit::run_loop(&cfg));
        log("visiting Telegram chats on the screen");
    }
    if cfg.visit().is_some() {
        let cfg = cfg.clone();
        std::thread::spawn(move || crate::visit::run_loop(&cfg));
        log("visiting Discord channels on the screen");
    }
    if cfg.files.is_some() {
        let cfg = cfg.clone();
        std::thread::spawn(move || crate::files::run_loop(&cfg));
        log("storing files from messages");
    }
    let mut signal_sweep = None;
    loop {
        rotate_stdout();
        let mut t = targets(cfg);
        if t.is_empty() {
            // Signal exports have no inotify target of their own. A Signal-only
            // installation still needs its initial sweep and periodic scans.
            if cfg.enabled("signal")
                && signal_sweep.is_none_or(|last: Instant| last.elapsed().as_secs_f64() >= SWEEP)
            {
                collect_now(cfg, &["signal"], log);
                signal_sweep = Some(Instant::now());
            }
            // A removed account or a locked phone must not strand the durable queue.
            log("no app folders found, retrying in 30s");
            if let Err(err) = collect::retry_queue(cfg, log) {
                log(&format!("outbox retry failed: {err}"));
            }
            health(cfg, log);
            std::thread::sleep(Duration::from_secs(30));
            continue;
        }
        let inotify = Inotify::init().map_err(|e| format!("inotify: {e}"))?;
        let mut w = inotify.watches();
        let mut wds: HashMap<WatchDescriptor, PathBuf> = HashMap::new();
        add_watches(&mut w, &t, &mut wds, log);
        // Keep file bursts bounded while a slow receiver blocks delivery.
        // The kernel reports overflow so we can rescan every watched source.
        const EVENTS: usize = 256;
        let (tx, rx) = mpsc::sync_channel::<Event>(EVENTS);
        std::thread::spawn(move || {
            let mut inotify = inotify;
            let mut buf = [0u8; 16384];
            loop {
                let Ok(events) = inotify.read_events_blocking(&mut buf) else {
                    return;
                };
                for ev in events {
                    let msg = if ev.mask.contains(EventMask::Q_OVERFLOW) {
                        Event::Overflow
                    } else if let Some(name) = ev.name {
                        Event::Change(ev.wd.clone(), name.to_os_string())
                    } else {
                        continue;
                    };
                    if tx.send(msg).is_err() {
                        return;
                    }
                }
            }
        });

        let start = Instant::now();
        let secs = |i: Instant| i.duration_since(start).as_secs_f64();
        let mut dirty = HashMap::new();
        scan(cfg, &[], &mut dirty, 0., log); // catch up on changes while not watching
        health(cfg, log);
        let mut platforms: Vec<&str> = t
            .values()
            .map(|(p, _)| *p)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        platforms.sort();
        log(&format!(
            "watching {} in {} folders",
            platforms.join(", "),
            t.len()
        ));

        let mut ready_at: HashMap<&'static str, f64> = HashMap::new();
        let mut last_sweep = secs(Instant::now());
        loop {
            let now = secs(Instant::now());
            let mut timeout = SWEEP - (now - last_sweep);
            for (&p, &(first, latest)) in &dirty {
                let settled = (latest + QUIET).min(first + MAX_WAIT);
                let earliest = ready_at.get(p).map_or(settled, |at| settled.max(*at));
                timeout = timeout.min(earliest - now);
            }
            let mut events = Vec::new();
            match rx.recv_timeout(Duration::from_secs_f64(timeout.max(0.05))) {
                Ok(ev) => {
                    events.push(ev);
                    events.extend(rx.try_iter().take(EVENTS));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            for ev in events {
                let now = secs(Instant::now());
                let hit: Vec<&'static str> = match ev {
                    Event::Overflow => t.values().map(|(p, _)| *p).collect(),
                    Event::Change(wd, name) => wds
                        .get(&wd)
                        .and_then(|dir| classify(dir, &name.to_string_lossy(), &t))
                        .into_iter()
                        .collect(),
                };
                for p in hit {
                    let first = dirty.get(p).map(|d| d.0).unwrap_or(now);
                    dirty.insert(p, (first, now));
                }
            }
            let now = secs(Instant::now());
            let ready = due(&dirty, &ready_at, now);
            if !ready.is_empty() {
                for p in &ready {
                    dirty.remove(p);
                }
                scan(cfg, &ready, &mut dirty, now, log);
                let done = secs(Instant::now());
                for p in ready {
                    ready_at.insert(p, done + rest(p, done - now));
                }
            }
            if now - last_sweep >= SWEEP {
                rotate_stdout();
                // New accounts or recreated folders get watched from here on.
                t = targets(cfg);
                add_watches(&mut w, &t, &mut wds, log);
                scan(cfg, &[], &mut dirty, now, log);
                health(cfg, log);
                last_sweep = secs(Instant::now());
            }
        }
        log("watch stream ended; restarting in 5s");
        std::thread::sleep(Duration::from_secs(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_telegram_event_during_a_visit_does_not_run_an_unfiltered_scan() {
        let mut cfg = Config::parse("collector='unused'\n[telegram]\n[discord]").unwrap();
        cfg.state_dir = std::env::temp_dir().join(format!("collector-scan-{}", std::process::id()));
        let mut dirty = HashMap::new();
        let visit = crate::telegram_visit::try_scan(&cfg).unwrap().unwrap();
        scan(&cfg, &["telegram"], &mut dirty, 10., &mut |_| {
            panic!("unexpected scan")
        });
        assert_eq!(dirty.get("telegram"), Some(&(10., 10.)));
        visit.unlock().unwrap();

        // The watcher must hold the reservation through the scan, even before
        // any UI visit has been scheduled.
        cfg.root = cfg.state_dir.clone();
        let mut ran = false;
        scan(&cfg, &["telegram"], &mut dirty, 30., &mut |_| {
            ran = true;
            assert!(crate::telegram_visit::try_scan(&cfg).unwrap().is_none());
        });
        assert!(ran);
        assert!(crate::telegram_visit::try_scan(&cfg).unwrap().is_some());
        std::fs::remove_dir_all(cfg.state_dir).unwrap();
    }

    #[test]
    fn a_long_log_moves_aside_while_its_writer_continues() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("watch-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("collector.log");
        let mut out = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        out.write_all(b"short\n").unwrap();
        rotate(&out, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"short\n");
        out.write_all(&vec![b'x'; LOG_LIMIT as usize]).unwrap();
        let other = dir.join("shared.log");
        std::fs::hard_link(&path, &other).unwrap();
        rotate(&out, &other).unwrap();
        assert!(out.metadata().unwrap().len() > LOG_LIMIT);
        rotate(&out, &path).unwrap();
        out.write_all(b"after\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"after\n");
        let old = std::fs::metadata(dir.join("collector.log.1")).unwrap();
        assert_eq!(old.len(), LOG_LIMIT + 6);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_files_that_hold_messages_start_a_scan() {
        let sources = "collector='unused'\n[telegram]\n[discord]\n[signal]\ndb=true";
        let mut cfg = Config::parse(sources).unwrap();
        cfg.root = std::env::temp_dir().join(format!("watch-accounts-{}", std::process::id()));
        let account = cfg
            .root
            .join("data/data/org.telegram.messenger/files/account1");
        let cache = cfg.root.join("data/data/com.discord/cache/http-cache");
        std::fs::create_dir_all(&account).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        let stale = cfg
            .root
            .join("data/data/com.discord/files/kv-storage/@account.old");
        std::fs::create_dir_all(&stale).unwrap();
        let signal = cfg.phone_path(crate::signal_db::DIR);
        std::fs::create_dir_all(&signal).unwrap();
        let t = targets(&cfg);
        assert_eq!(classify(&signal, "signal.db-wal", &t), Some("signal"));
        assert_eq!(classify(&signal, "signal-logs.db-wal", &t), None);
        // Telegram rewrites its statistics constantly.
        assert_eq!(classify(&account, "stats2.dat", &t), None);
        assert_eq!(classify(&stale, "a-shm", &t), None);
        assert_eq!(classify(&cfg.root, "a", &t), None);
        assert_eq!(classify(&stale, "a", &t), Some("discord"));
        assert_eq!(classify(&account, "cache4.db-wal", &t), Some("telegram"));
        assert_eq!(classify(&cache, "key.1", &t), Some("discord"));
        assert_eq!(classify(&cache, "key.1.tmp", &t), None);
        std::fs::remove_dir_all(cfg.root).unwrap();
    }

    #[test]
    fn waits_for_quiet_then_respects_the_gap() {
        let (q, gap) = (QUIET, min_gap("telegram"));
        let d = |p: &'static str, a: f64, b: f64| HashMap::from([(p, (a, b))]);
        let none = HashMap::new();
        assert!(due(&d("discord", 100.0, 100.0), &none, 100.0 + q / 2.0).is_empty()); // still writing
        assert_eq!(
            due(&d("discord", 100.0, 100.0), &none, 100.0 + q),
            vec!["discord"]
        );
        // A burst that never goes quiet is collected after MAX_WAIT anyway.
        assert_eq!(
            due(
                &d("discord", 100.0, 100.0 + MAX_WAIT),
                &none,
                100.0 + MAX_WAIT
            ),
            vec!["discord"]
        );
        // Telegram ran recently: settled, but held until it has rested.
        let ran = HashMap::from([("telegram", 199.0 + gap)]);
        assert!(due(&d("telegram", 200.0, 200.0), &ran, 200.0 + q).is_empty());
        assert_eq!(
            due(&d("telegram", 200.0, 200.0), &ran, 199.0 + gap),
            vec!["telegram"]
        );
    }
}

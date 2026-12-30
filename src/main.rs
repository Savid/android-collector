//! Sends new Telegram, Discord and Signal messages from a rooted phone to an OTLP receiver.

mod settings;

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use android_collector::config::{Config, PLATFORMS};
use android_collector::signal_visit::Auth;
use android_collector::state::State;
use android_collector::{collect, files, visit, watch};

const USAGE: &str = "usage: android-collector [-c collector.toml] <command>

  collect [--only telegram,discord,signal] [--dry-run]
                 read the apps' data, convert it, send new messages to the collector
                 (--dry-run prints the OTLP batches to stdout instead of sending them)
  watch          collect each app seconds after its files change (runs until stopped)
  status         what was sent, when, and which Discord channels still need a server ID
  signal-visit [--plan] one Signal history export or a private inbox preview.
                 The configured confirm command, or else someone within 3 minutes,
                 answers Signal's prompt on the phone
  telegram-visit [--plan] one Telegram round or a counts-only preview
  visit [--sweep] [--plan] one Discord visit round, or preview counts with --plan
  files          copy waiting files from messages to the store in [files] now
";

// The empty set selects every enabled source. Only omitting --only may produce it.
fn collect_options(args: &[&str]) -> Option<(HashSet<String>, bool)> {
    let mut only = HashSet::new();
    let mut dry_run = false;
    let mut args = args.iter().copied();
    while let Some(arg) = args.next() {
        if arg == "--dry-run" {
            dry_run = true;
            continue;
        }
        if !only.is_empty() {
            return None;
        }
        let names = if arg == "--only" {
            args.next()?
        } else {
            arg.strip_prefix("--only=")?
        };
        for name in names.split(',') {
            if !PLATFORMS.contains(&name) {
                return None;
            }
            only.insert(name.to_owned());
        }
    }
    Some((only, dry_run))
}

/// Success, or 1 for work that has to be tried again.
fn complete(done: bool) -> ExitCode {
    ExitCode::from(u8::from(!done))
}

fn usage() -> ExitCode {
    eprint!("{USAGE}");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    // Everything written holds private messages.
    unsafe { libc::umask(0o077) };
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut config = PathBuf::from("collector.toml");
    if let Some(i) = args.iter().position(|a| a == "-c" || a == "--config") {
        if i + 1 >= args.len() {
            return usage();
        }
        config = PathBuf::from(args.remove(i + 1));
        args.remove(i);
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if args.iter().any(|a| matches!(*a, "-V" | "--version")) {
        println!("android-collector {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let load = || Config::load(&config).map_err(|e| format!("config: {e}"));
    let result = match args[..] {
        ["__visit_guard", harness, session, policy] => {
            android_collector::visit_guard::serve(harness.as_ref(), session.as_ref(), policy)
                .map(|()| ExitCode::SUCCESS)
                .map_err(|e| format!("visit guard: {e}"))
        }
        ["settings"] => show_settings(&config, "show"),
        ["settings", action] => show_settings(&config, action),
        ["watch"] => load().and_then(|cfg| run_watch(&cfg)),
        ["watch", "--revision", revision] => settings::checked_config(&config, revision)
            .map_err(|e| format!("config: {e}"))
            .and_then(|cfg| run_watch(&cfg)),
        ["collect", ref options @ ..] => match collect_options(options) {
            Some((only, dry_run)) => load().and_then(|cfg| run_collect(&cfg, &only, dry_run)),
            None => return usage(),
        },
        ["files"] => load().and_then(|cfg| {
            let settled = files::run(&cfg, &mut |s| println!("{s}"))?;
            println!("files: {settled} settled");
            Ok(ExitCode::SUCCESS)
        }),
        ["status"] => load().and_then(|cfg| status(&cfg)),
        [name @ ("telegram-visit" | "signal-visit"), ref options @ ..]
            if matches!(options, [] | ["--plan"]) =>
        {
            load().and_then(|cfg| visit_app(&cfg, name == "signal-visit", !options.is_empty()))
        }
        ["visit", ref options @ ..]
            if options.iter().all(|o| matches!(*o, "--plan" | "--sweep")) =>
        {
            let (plan, sweep) = (options.contains(&"--plan"), options.contains(&"--sweep"));
            load().and_then(|cfg| visit_discord(&cfg, plan, sweep))
        }
        _ => return usage(),
    };
    result.unwrap_or_else(|e| {
        eprintln!("{e}");
        ExitCode::FAILURE
    })
}

fn open_state(cfg: &Config) -> Result<State, String> {
    State::open(&cfg.state_dir.join("state.db")).map_err(|e| format!("state: {e}"))
}

fn show_settings(config: &Path, action: &str) -> Result<ExitCode, String> {
    println!("{}", settings::run(config, action)?);
    Ok(ExitCode::SUCCESS)
}

fn run_watch(cfg: &Config) -> Result<ExitCode, String> {
    watch::watch(cfg, &mut |s| {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{} {s}", android_collector::stamp());
        let _ = out.flush();
    })?;
    Ok(ExitCode::SUCCESS)
}

fn run_collect(cfg: &Config, only: &HashSet<String>, dry_run: bool) -> Result<ExitCode, String> {
    let mut log = |s: &str| {
        if dry_run {
            eprintln!("{s}");
        } else {
            println!("{s}");
        }
    };
    collect::run(cfg, only, dry_run, &mut log).map(complete)
}

fn status(cfg: &Config) -> Result<ExitCode, String> {
    let e = |e: rusqlite::Error| e.to_string();
    let st = open_state(cfg)?;
    for p in PLATFORMS {
        match st.time(&format!("last-run:{p}")).map_err(e)? {
            Some(t) => println!("{p:14} last complete run {t} (unix seconds)"),
            None => println!("{p:14} last complete run never"),
        }
    }
    for (p, n) in st.sent_count().map_err(e)? {
        println!("{p:14} {n} records sent");
    }
    for (p, n) in [
        ("signal", st.signal_count()),
        ("telegram", st.telegram_count()),
        ("discord", st.queued_count()),
    ] {
        println!("{p:14} {} records queued for delivery", n.map_err(e)?);
    }
    let refused = st.deferred().map_err(e)?.len();
    if refused > 0 {
        println!("discord        {refused} unconfirmed records waiting for retry");
    }
    if cfg.files.is_some() {
        let (waiting, stored, missing) = st.file_counts().map_err(e)?;
        println!("files          {waiting} waiting, {stored} stored, {missing} unavailable");
    }
    let waiting = st.pending_by_channel().map_err(e)?;
    if !waiting.is_empty() {
        println!("\nDiscord channels waiting for a server ID (add them under [discord.channels]):");
        for (cid, n) in waiting {
            println!("  \"{cid}\" = \"\"   # {n} messages");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn visit_app(cfg: &Config, signal: bool, preview: bool) -> Result<ExitCode, String> {
    let (name, result) = if signal {
        let confirm = cfg.signal_visit.as_ref().and_then(|v| v.confirm.clone());
        let auth = confirm.map_or(Auth::Person, Auth::Command);
        let result = android_collector::signal_visit::run(cfg, preview, &auth);
        ("signal visit", result)
    } else {
        let result = android_collector::telegram_visit::run(cfg, preview);
        ("telegram visit", result)
    };
    println!("{name}: {}", result.map_err(|e| format!("{name}: {e}"))?);
    Ok(ExitCode::SUCCESS)
}

fn visit_discord(cfg: &Config, plan: bool, sweep: bool) -> Result<ExitCode, String> {
    let v = cfg
        .visit()
        .ok_or("visit: no [discord.visit] in the config")?;
    let st = open_state(cfg)?;
    let mut log = |s: &str| println!("{} visit: {s}", android_collector::stamp());
    let mut files = visit::Files { cfg, st };
    if plan {
        log(&visit::preview(&v, &mut files, sweep)?);
        return Ok(ExitCode::SUCCESS);
    }
    let mut device = visit::Device::from_config(cfg, visit::Visitor::Discord)?;
    let mut rng = visit::Rng::new();
    let mut report = visit::round(&v, &mut device, &mut files, &mut rng, sweep, &mut log);
    device.finish_discord(&files, &mut report)?;
    log(&report.summary());
    Ok(complete(!report.incomplete()))
}

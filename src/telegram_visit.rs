//! Telegram Android keeps the boundaries of missing history in messages_holes.
//! Reopen the newer edge, then use a downward swipe if the client reused a page.
//! Only the target dialog's persisted data can demonstrate progress.
use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::json;

use crate::{
    collect,
    config::{Config, TelegramVisit},
    state::{State, now},
    visit::{self, Phone},
};

#[derive(Clone, Debug, PartialEq)]
struct Gap {
    start: i64,
    end: i64,
    nearby: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
struct Dialog {
    did: i64,
    date: i64,
    last: i64,
    unread: bool,
    has_latest: bool,
    count: i64,
    gaps: Vec<Gap>,
    alternate: Option<i64>,
    // The newer edge of the selected hole, independent of the link we try.
    edge: Option<i64>,
    internal: bool,
    channel: bool,
}

impl Dialog {
    fn chat_id(&self) -> String {
        (if self.channel {
            self.did - 1_000_000_000_000
        } else {
            self.did
        })
        .to_string()
    }
    fn stalls(&self, st: &State) -> Result<HashMap<i64, u32>, String> {
        let saved = st
            .mark(&format!("tg-gaps:{}", self.did))
            .map_err(|e| e.to_string())?;
        Ok(saved
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default())
    }

    fn choose(&mut self, st: &State) -> Result<(), String> {
        if self.gaps.is_empty() {
            return Ok(());
        }
        let stalls = self.stalls(st)?;
        // Prefer the newest among equally tried gaps. Alternate the exact edge
        // and a nearby cached message when an edge is deleted or inaccessible.
        if let Some(g) = self
            .gaps
            .iter()
            .min_by_key(|g| (stalls.get(&g.end).copied().unwrap_or(0), Reverse(g.end)))
        {
            self.edge = Some(g.end);
            self.internal = g.start > 1;
            self.alternate = if stalls.get(&g.end).is_some_and(|n| n % 2 == 1) {
                g.nearby.or((g.start > 1).then_some(g.start))
            } else {
                None
            };
        }
        Ok(())
    }

    fn record_gap(&self, st: &State, next: &Self) -> Result<(), String> {
        let Some(edge) = self.edge.filter(|_| self.has_latest) else {
            return Ok(());
        };
        let mut stalls = self.stalls(st)?;
        stalls.retain(|end, _| next.gaps.iter().any(|g| g.end == *end));
        if self.progressed(next) {
            stalls.remove(&edge);
        } else {
            let count = stalls.entry(edge).or_default();
            *count = count.saturating_add(1);
        }
        st.set_mark(&format!("tg-gaps:{}", self.did), &json!(stalls).to_string())
            .map_err(|e| e.to_string())
    }

    /// Fruitless visits in a row, unless a message has arrived since.
    fn idle(&self, st: &State) -> Result<u32, String> {
        let saved = st
            .mark(&format!("tg-idle:{}", self.did))
            .map_err(|e| e.to_string())?;
        let saved = saved.and_then(|s| serde_json::from_str::<(u32, i64)>(&s).ok());
        Ok(saved.map_or(0, |(n, last)| if last == self.last { n } else { 0 }))
    }

    fn record_visit(&self, st: &State, progress: bool) -> Result<(), String> {
        let n = if progress { 0 } else { self.idle(st)? + 1 };
        st.set_mark(
            &format!("tg-idle:{}", self.did),
            &json!([n, self.last]).to_string(),
        )
        .map_err(|e| e.to_string())
    }

    fn command(&self) -> String {
        let key = if self.did > 0 { "user_id" } else { "chat_id" };
        let id = self.did.unsigned_abs();
        let mid = if self.has_latest {
            self.alternate.or(self.edge).unwrap_or(self.last)
        } else {
            self.last
        };
        format!(
            "am start -W -a android.intent.action.VIEW -d 'tg://openmessage?{key}={id}&message_id={mid}' org.telegram.messenger"
        )
    }
    fn progressed(&self, next: &Self) -> bool {
        self.did == next.did
            && (next.count > self.count
                || self.edge.is_some_and(|edge| {
                    if self.gaps.is_empty() {
                        return next.edge.is_none_or(|n| n < edge);
                    }
                    let before = self.gaps.iter().find(|g| g.end == edge);
                    next.gaps
                        .iter()
                        .find(|g| g.end == edge)
                        .is_none_or(|g| before.is_some_and(|b| g.start > b.start))
                }))
    }
}

fn dialogs(path: &Path, v: &TelegramVisit) -> Result<Vec<Dialog>, String> {
    let err = |e: rusqlite::Error| e.to_string();
    let db = crate::open_copy(path).map_err(err)?;
    let integrity: String = db
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(err)?;
    if integrity != "ok" {
        return Err("inconsistent Telegram snapshot".into());
    }
    // Exclude encrypted and folder pseudo-dialogs. A (1,1) sentinel denotes
    // the start of history. Gaps in ordinary message IDs alone prove nothing.
    let peers = crate::telegram::peers(&db, crate::tl::Schema::default_schema()).map_err(err)?;
    let mut q = db
        .prepare(
            "SELECT d.did,d.date,d.last_mid,coalesce(d.unread_count,0)>0,
        (SELECT count(*) FROM messages_v2 m WHERE m.uid=d.did AND m.mid>0),
        EXISTS (SELECT 1 FROM messages_v2 m WHERE m.uid=d.did AND m.mid=d.last_mid)
        FROM dialogs d WHERE d.did BETWEEN -999999999999 AND 999999999999 AND d.did!=0
        AND d.last_mid>0 AND coalesce(d.ttl_period,0)=0",
        )
        .map_err(err)?;
    let mut holes = db
        .prepare(
            "SELECT start,end,
        (SELECT min(m.mid) FROM messages_v2 m WHERE m.uid=h.uid AND m.mid>h.end),
        (SELECT m.date FROM messages_v2 m WHERE m.uid=h.uid AND m.mid>h.end ORDER BY m.mid)
        FROM messages_holes h WHERE uid=? AND end>1 AND end>start ORDER BY end DESC",
        )
        .map_err(err)?;
    let oldest = now() - v.days_back * 86400;
    let mut rows = q.query([]).map_err(err)?;
    let mut out = Vec::new();
    while let Some(r) = rows.next().map_err(err)? {
        let did: i64 = r.get(0).map_err(err)?;
        let channel = if did < 0 {
            let Some(channel) = peers.get(&did).and_then(|p| p.channel()) else {
                continue;
            };
            channel
        } else {
            false
        };
        let mut d = Dialog {
            did,
            channel,
            date: r.get(1).map_err(err)?,
            last: r.get(2).map_err(err)?,
            unread: r.get(3).map_err(err)?,
            count: r.get(4).map_err(err)?,
            has_latest: r.get(5).map_err(err)?,
            gaps: vec![],
            alternate: None,
            edge: None,
            internal: false,
        };
        if !v.includes(&d.chat_id()) || d.date < oldest {
            continue;
        }
        let mut found = holes.query([did]).map_err(err)?;
        while let Some(r) = found.next().map_err(err)? {
            // All of a hole is older than the message after it.
            let before: Option<i64> = r.get(3).map_err(err)?;
            if before.unwrap_or(d.date) < oldest {
                break;
            }
            d.gaps.push(Gap {
                start: r.get(0).map_err(err)?,
                end: r.get(1).map_err(err)?,
                nearby: r.get(2).map_err(err)?,
            });
        }
        d.edge = d.gaps.first().map(|g| g.end);
        d.internal = d.gaps.first().is_some_and(|g| g.start > 1);
        out.push(d);
    }
    Ok(out)
}

fn snapshot(cfg: &Config, v: &TelegramVisit) -> Result<Vec<Dialog>, String> {
    let files = cfg.phone_path("data/data/org.telegram.messenger/files");
    let copy = collect::copy_db(cfg, &files.join("cache4.db")).map_err(|e| e.to_string())?;
    dialogs(&copy.path, v)
}

/// Seconds until a chat is visited again after `idle` visits that found nothing. History
/// Telegram did not load is rarely there an hour later. A missing new message often is.
fn rest(idle: u32, has_latest: bool) -> i64 {
    let first = if has_latest { 6 * 3600 } else { 1800 };
    (first << (idle - 1).min(9)).min(7 * 86400)
}

fn plan(st: &State, dialogs: Vec<Dialog>, limit: usize) -> Result<Vec<Dialog>, String> {
    let mut pending = Vec::new();
    for mut d in dialogs {
        d.choose(st)?;
        let mark = |key: &str| {
            st.mark(&format!("tg-{key}:{}", d.did))
                .map(|s| s.and_then(|x| x.parse::<i64>().ok()).unwrap_or_default())
                .map_err(|e| e.to_string())
        };
        let attempted = mark("attempt")?;
        let recent = !d.has_latest || (d.last > mark("last")? && (d.unread || attempted > 0));
        if d.edge.is_none() && !recent {
            continue;
        }
        let idle = d.idle(st)?;
        if idle > 0 && (0..rest(idle, d.has_latest)).contains(&(now() - attempted)) {
            continue;
        }
        pending.push((attempted, recent || d.internal, d));
    }
    // Reserve at least half the slots for rotation, including stalled dialogs.
    pending.sort_by_key(|(t, _, d)| (*t, Reverse(d.date)));
    let mut selected = Vec::new();
    for _ in 0..limit / 2 {
        if let Some(i) = pending.iter().position(|(_, urgent, _)| *urgent) {
            selected.push(pending.remove(i).2);
        }
    }
    selected.extend(
        pending
            .into_iter()
            .take(limit - selected.len())
            .map(|x| x.2),
    );
    Ok(selected)
}

fn sync(cfg: &Config, head: Option<(i64, i64)>) -> Result<(), String> {
    let ok = collect::stage_telegram(cfg, head, &mut |s| {
        if !s.starts_with("read ") {
            say(s);
        }
    })?;
    if !ok {
        return Err("Telegram collection incomplete, leaving the visit due".into());
    }
    Ok(())
}

const LOST: &str = "another app or dialog is in front, leaving the screen alone";

fn look(phone: &mut dyn Phone, launcher: Option<&str>) -> Result<String, String> {
    let view = visit::view_of(&phone.ui(json!({"cmd":"look"})).map_err(|_| LOST)?);
    let fg = visit::foreground(&view);
    if matches!(
        fg,
        "org.telegram.messenger/org.telegram.ui.LaunchActivity"
            | "org.telegram.messenger/.LaunchActivity"
    ) || launcher
        .is_some_and(|l| !l.is_empty() && fg.split_once('/').is_some_and(|(p, _)| p == l))
    {
        Ok(view)
    } else {
        Err(LOST.into())
    }
}

fn scroll(phone: &mut dyn Phone, view: &str) -> Result<(), String> {
    let size = view
        .lines()
        .next()
        .and_then(|l| l.split_once(", screen "))
        .and_then(|(_, s)| s.split_once('x'))
        .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
        .filter(|(w, h)| *w > 0 && *h > *w && *h <= 20000)
        .ok_or("unknown portrait screen size")?;
    let (w, h) = size;
    phone.ui(json!({"cmd":"swipe","from_x":w/2,"from_y":h/4,"to_x":w/2,"to_y":h*3/4,"ms":390}))?;
    Ok(())
}

#[derive(Default)]
struct Report {
    opened: usize,
    loaded: i64,
    progress: usize,
    stalled: usize,
}

fn visit_one(
    phone: &mut dyn Phone,
    mut d: Dialog,
    steps: usize,
    report: &mut Report,
    mut refresh: impl FnMut(&Dialog, bool) -> Result<Dialog, String>,
) -> Result<(), String> {
    let mut swipe = false;
    let mut advanced = false;
    for step in 0..steps {
        if swipe {
            let view = look(phone, None)?;
            scroll(phone, &view)?;
        } else {
            if step > 0 {
                look(phone, None)?;
            }
            let out = phone.sh(&d.command())?;
            if !out.lines().any(|l| l.trim() == "Status: ok") {
                return Err("Telegram link failed".into());
            }
        }
        phone.pause(if swipe { 2.5 } else { 4.0 })?;
        look(phone, None)?;
        let next = refresh(&d, swipe)?;
        if next.did != d.did {
            return Err("target dialog changed".into());
        }
        if step == 0 {
            report.opened += 1;
        }
        let moved = d.progressed(&next);
        report.loaded += (next.count - d.count).max(0);
        advanced |= moved;
        if next.edge.is_none() || (!moved && swipe) {
            break;
        }
        swipe = !moved;
        d = next;
    }
    if advanced {
        report.progress += 1;
    } else {
        report.stalled += 1;
    }
    Ok(())
}

fn execute(
    cfg: &Config,
    v: &TelegramVisit,
    st: &State,
    plans: Vec<Dialog>,
    phone: &mut dyn Phone,
) -> Result<String, String> {
    if let Some(why) = phone.busy() {
        return Ok(format!("skipped: {why}"));
    }
    let package = crate::visit::launcher(|cmd| phone.sh(cmd))?;
    let mut report = Report::default();
    let mut started = false;
    let mut woke_home = false;
    let result: Result<String, String> = (|| {
        // Opening one chat can refresh timers or peer identities in the
        // others. Reuse the latest snapshot instead of the original plan.
        // Waking the device or starting the harness can itself refresh the app.
        let first = look(phone, Some(&package))?;
        woke_home = visit::foreground(&first)
            .split_once('/')
            .is_some_and(|(p, _)| p == package);
        let mut eligible = snapshot(cfg, v)?;
        for planned in plans {
            let Some(mut d) = eligible
                .iter()
                .find(|d| d.did == planned.did && d.channel == planned.channel)
                .cloned()
            else {
                continue;
            };
            d.choose(st)?;
            if let Some(why) = phone.busy() {
                return Err(why);
            }
            if visit::in_quiet(
                visit::local_minute(phone).ok_or("phone clock unavailable")?,
                v.quiet,
            ) {
                break;
            }
            let did = d.did;
            st.set_mark(&format!("tg-attempt:{did}"), &now().to_string())
                .map_err(|e| e.to_string())?;
            look(phone, (report.opened == 0).then_some(package.as_str()))?;
            started = true;
            let before_visit = (d.clone(), report.progress);
            visit_one(phone, d, v.scrolls, &mut report, |before, swiped| {
                // Verify only the head we actually attempted. The sync may
                // take seconds and change which dialogs are still eligible.
                sync(cfg, Some((did, before.last)))?;
                eligible = snapshot(cfg, v)?;
                let mut next = eligible
                    .iter()
                    .find(|x| x.did == did && x.channel == before.channel)
                    .cloned()
                    .ok_or("target dialog unavailable")?;
                next.choose(st)?;
                // Account once per attempted link. A fallback swipe uses the same gap.
                if before.progressed(&next) || !swiped {
                    before.record_gap(st, &next)?;
                }
                Ok(next)
            })?;
            let (d, progress) = before_visit;
            d.record_visit(st, report.progress > progress)?;
        }
        Ok(format!(
            "{} chats attempted, {} net additional cached rows, {} with cache progress, {} unchanged",
            report.opened, report.loaded, report.progress, report.stalled
        ))
    })();
    // Never press Home or Sleep in another application, including on abort.
    let lost = result.as_ref().is_err_and(|e| e == LOST);
    let cleanup = if started && !lost {
        return_home(phone, &package)
    } else if woke_home && !lost {
        finish_at_home(phone, &package)
    } else {
        Ok(())
    };
    let stopped = phone.done(result.is_ok() && cleanup.is_ok());
    let summary = result?;
    cleanup?;
    stopped?;
    Ok(summary)
}

fn return_home(phone: &mut dyn Phone, launcher: &str) -> Result<(), String> {
    look(phone, None)?;
    phone.ui(json!({"cmd":"key","key":"home","no_look":true}))?;
    phone.pause(1.)?;
    finish_at_home(phone, launcher)
}

fn finish_at_home(phone: &mut dyn Phone, launcher: &str) -> Result<(), String> {
    let view = visit::view_of(&phone.ui(json!({"cmd":"look"}))?);
    if !visit::foreground(&view)
        .split_once('/')
        .is_some_and(|(p, _)| p == launcher)
    {
        return Err("Telegram cleanup could not verify Home".into());
    }
    phone.finish_screen()
}

/// A visit scans Telegram repeatedly as it scrolls. Reserve that source across
/// the whole round, including the final delivery after releasing the screen.
/// The ordinary state lock still protects each individual snapshot and commit.
pub(crate) fn try_scan(cfg: &Config) -> Result<Option<std::fs::File>, String> {
    std::fs::create_dir_all(&cfg.state_dir).map_err(|e| e.to_string())?;
    let file = std::fs::File::create(cfg.state_dir.join("telegram-scan.lock"))
        .map_err(|e| e.to_string())?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.to_string()),
    }
}

pub fn run(cfg: &Config, preview: bool) -> Result<String, String> {
    let v = cfg.telegram_visit().ok_or("Telegram visits are disabled")?;
    let _scan = if preview {
        None
    } else {
        Some(try_scan(cfg)?.ok_or("Telegram collection in progress, deferring visit")?)
    };
    let st = State::open(&cfg.state_dir.join("state.db")).map_err(|e| e.to_string())?;
    // First, as a look at the chats copies the whole database.
    let phone = if preview {
        None
    } else {
        let mut phone = visit::Device::from_config(cfg, visit::Visitor::Telegram)?;
        if visit::in_quiet(
            visit::local_minute(&mut phone).ok_or("phone clock unavailable")?,
            v.quiet,
        ) {
            phone.note("quiet");
            return Ok("skipped: quiet hours".into());
        }
        Some(phone)
    };
    let failed = |_: &String| {
        if let Some(phone) = &phone {
            phone.note("failed");
        }
    };
    let all = snapshot(cfg, &v).inspect_err(failed)?;
    let count = all.len();
    let gaps = all.iter().filter(|d| d.edge.is_some()).count();
    let plans = plan(&st, all, v.limit).inspect_err(failed)?;
    let mut phone = match phone {
        Some(phone) if !plans.is_empty() => phone,
        phone => {
            if let Some(phone) = phone {
                phone.note("idle");
            }
            return Ok(format!(
                "{count} eligible chats, {gaps} with history gaps, {} selected",
                plans.len()
            ));
        }
    };
    sync(cfg, None).inspect_err(|_| phone.note("failed"))?;
    let result = execute(cfg, &v, &st, plans, &mut phone);
    let result = if phone.blocked() {
        Err("another app is in front, return to Home".to_owned())
    } else {
        result
    };
    drop(phone);
    visit::deliver(cfg, "telegram")?;
    result
}

fn say(s: &str) {
    crate::say(&format!("telegram visit: {s}"));
}

pub fn run_loop(cfg: &Config) {
    let Some(v) = cfg.telegram_visit() else {
        return;
    };
    let mut delay = 45;
    loop {
        std::thread::sleep(Duration::from_secs(delay));
        let start = std::time::Instant::now();
        delay = v.minutes * 60;
        match run(cfg, false) {
            Ok(s) => say(&s),
            Err(e) => {
                if e.contains("screen is busy")
                    || e.contains("return to Home")
                    || e.contains("collection in progress")
                {
                    delay = 60;
                }
                say(&format!("stopped: {e}"));
            }
        }
        delay = delay.saturating_sub(start.elapsed().as_secs()).max(30);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use serde_json::Value;
    fn config(extra: &str) -> Config {
        Config::parse(&format!("collector='unused'\n[telegram.visit]\n{extra}")).unwrap()
    }
    fn dialog(did: i64) -> Dialog {
        Dialog {
            did,
            date: 1,
            last: 400,
            unread: false,
            has_latest: true,
            count: 5,
            gaps: vec![],
            alternate: None,
            edge: Some(395),
            internal: false,
            channel: did < 0,
        }
    }
    #[test]
    fn invalid_or_disabled_scope_does_not_widen_capture() {
        for bad in [
            "chats=[]",
            "chats='1'",
            "chats=[0]",
            "chat=['1']",
            "limit=-1",
            "quiet_hours='invalid'",
            "scrolls=0",
        ] {
            assert!(Config::parse(&format!("collector='x'\n[telegram.visit]\n{bad}")).is_err());
        }
        assert!(
            Config::parse("collector='x'\n[telegram]\nenabled=false\n[telegram.visit]")
                .unwrap()
                .telegram_visit()
                .is_none()
        );
        let v = config("").telegram_visit().unwrap();
        assert!(!v.includes("secret:1"));
        assert!(v.includes("-1004000000000"));
    }

    #[test]
    fn hole_edges_and_marked_ids_come_from_the_copy() {
        let dir = std::env::temp_dir().join(format!("tg-dialog-test-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let p = dir.join("a");
        let db = Connection::open(&p).unwrap();
        db.execute_batch("CREATE TABLE dialogs(did,date,last_mid,unread_count,ttl_period);
        CREATE TABLE messages_v2(uid,mid,is_channel,date);
        CREATE TABLE messages_holes(uid,start,end);
        INSERT INTO dialogs VALUES (-4000000000,10,140,1,0),(123,1,30,0,0),(25,1,20,0,10),(4611686018427387910,1,1,0,0);
        INSERT INTO messages_v2 VALUES(-4000000000,140,4000000000,10),(123,30,0,1);
        INSERT INTO messages_holes VALUES(-4000000000,0,10),(-4000000000,20,95),(123,1,1);").unwrap();
        drop(db);
        let rows = dialogs(&p, &config("days_back=36500").telegram_visit().unwrap()).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|d| d.did == 123 && d.edge.is_none()));
        let v = config("days_back=36500\nchats=['-1004000000000']")
            .telegram_visit()
            .unwrap();
        let rows = dialogs(&p, &v).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].edge, Some(95));
        assert!(rows[0].internal);
        assert!(
            rows[0]
                .command()
                .contains("chat_id=4000000000&message_id=95")
        );
        let st = State::open(Path::new(":memory:")).unwrap();
        for (edge, link) in [(95, 95), (10, 10), (95, 140), (10, 140)] {
            let d = plan(&st, rows.clone(), 1).unwrap().remove(0);
            assert_eq!(d.edge, Some(edge));
            assert!(d.command().contains(&format!("message_id={link}'")));
            d.record_gap(&st, &d).unwrap();
        }
        let mut next = rows[0].clone();
        next.count += 1;
        rows[0].record_gap(&st, &next).unwrap();
        assert_eq!(plan(&st, rows, 1).unwrap()[0].alternate, None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_recent_gaps_are_filled() {
        let dir = std::env::temp_dir().join(format!("tg-recent-test-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let p = dir.join("a");
        let db = Connection::open(&p).unwrap();
        let day = |ago: i64| now() - ago * 86400;
        db.execute_batch(&format!(
            "CREATE TABLE dialogs(did,date,last_mid,unread_count,ttl_period);
            CREATE TABLE messages_v2(uid,mid,is_channel,date);
            CREATE TABLE messages_holes(uid,start,end);
            INSERT INTO dialogs VALUES(1,{},90,0,0),(2,{},90,0,0);
            INSERT INTO messages_v2 VALUES(1,20,0,{}),(1,50,0,{}),(1,90,0,{});
            INSERT INTO messages_holes VALUES(1,1,10),(1,30,45),(1,60,80),(2,30,80);",
            day(0),
            day(9),
            day(9),
            day(3),
            day(0)
        ))
        .unwrap();
        drop(db);
        let ends = |extra: &str| {
            let v = config(extra).telegram_visit().unwrap();
            let gaps = dialogs(&p, &v).unwrap().into_iter();
            gaps.map(|d| (d.did, d.gaps.iter().map(|g| g.end).collect::<Vec<_>>()))
                .collect::<Vec<_>>()
        };
        assert_eq!(ends(""), [(1, vec![80, 45])]);
        assert_eq!(ends("days_back=2"), [(1, vec![80])]);
        assert_eq!(ends("days_back=30"), [(1, vec![80, 45, 10]), (2, vec![80])]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn head_requires_a_staged_or_intentionally_skipped_row() {
        let dir = std::env::temp_dir().join(format!("tg-head-test-{}", std::process::id()));
        let files = dir.join("data/data/org.telegram.messenger/files");
        std::fs::create_dir_all(&files).unwrap();
        let mut cfg = config("");
        cfg.state_dir = dir.join("state");
        cfg.root = dir.clone();
        let db = Connection::open(files.join("cache4.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE users(uid,data);
            CREATE TABLE messages_v2(uid,mid,ttl,data);
            INSERT INTO messages_v2 VALUES (123,140,0,X'DEADBEEF');",
        )
        .unwrap();
        drop(db);
        sync(&cfg, Some((123, 140))).unwrap();
        let st = State::open(&cfg.state_dir.join("state.db")).unwrap();
        assert_eq!(st.mark("tg-last:123").unwrap(), None);
        let mut d = dialog(123);
        d.edge = None;
        d.unread = true;
        d.last = 140;
        assert_eq!(plan(&st, vec![d.clone()], 1).unwrap().len(), 1);
        let db = Connection::open(files.join("cache4.db")).unwrap();
        let msg=crate::tl::write::Writer{s:crate::tl::Schema::default_schema()}.obj(&json!({
            "_":"message","flags2":0,"id":140,"date":123,"message":"sample","peer_id":{"_":"peerUser","user_id":123}}));
        db.execute("UPDATE messages_v2 SET data=?,ttl=10", [msg])
            .unwrap();
        drop(db);
        sync(&cfg, Some((123, 140))).unwrap();
        assert_eq!(st.mark("tg-last:123").unwrap().as_deref(), Some("140"));
        assert!(plan(&st, vec![d], 1).unwrap().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rotate_stalled_chats_and_prioritize_gaps() {
        let st = State::open(Path::new(":memory:")).unwrap();
        st.set_mark("tg-attempt:3", "500").unwrap();
        let mut ds: Vec<_> = (1..=5).map(dialog).collect();
        ds[3].internal = true;
        ds[4].edge = None;
        let planned = plan(&st, ds, 2).unwrap();
        assert_eq!(planned.iter().map(|d| d.did).collect::<Vec<_>>(), [4, 1]);
    }

    #[test]
    fn a_chat_with_nothing_to_find_is_visited_less_and_less() {
        let st = State::open(Path::new(":memory:")).unwrap();
        let mut d = dialog(1);
        let due = |d: &Dialog, ago: i64| {
            st.set_mark("tg-attempt:1", &(now() - ago).to_string())
                .unwrap();
            !plan(&st, vec![d.clone()], 1).unwrap().is_empty()
        };
        assert!(due(&d, 0));
        d.record_visit(&st, false).unwrap();
        assert!(!due(&d, 21500) && due(&d, 21700));
        d.record_visit(&st, false).unwrap();
        assert!(!due(&d, 21700) && due(&d, 43300));
        for _ in 0..40 {
            d.record_visit(&st, false).unwrap();
        }
        assert!(!due(&d, 6 * 86400) && due(&d, 8 * 86400));
        d.last += 1; // a new message
        assert!(due(&d, 0));
        d.has_latest = false; // and it did not load
        d.record_visit(&st, false).unwrap();
        assert!(!due(&d, 1700) && due(&d, 1900));
        d.has_latest = true;
        d.last -= 1;
        d.record_visit(&st, true).unwrap();
        assert!(due(&d, 0));
    }

    #[derive(Default)]
    struct Fake {
        cmds: Vec<String>,
        swipes: usize,
        takeover: bool,
        at_home: bool,
        change_on_look: Option<Connection>,
    }
    impl Phone for Fake {
        fn sh(&mut self, cmd: &str) -> Result<String, String> {
            if cmd.contains("resolve-activity") {
                return Ok("launcher/.Home".into());
            }
            self.cmds.push(cmd.into());
            Ok("Status: ok".into())
        }
        fn ui(&mut self, r: Value) -> Result<Value, String> {
            match r["cmd"].as_str() {
                Some("look") => {
                    if let Some(db) = self.change_on_look.take() {
                        db.execute("UPDATE dialogs SET ttl_period=30", []).unwrap();
                    }
                }
                Some("key") if r["key"] == "home" => self.cmds.push("home".into()),
                Some("swipe") => {
                    assert!(r["to_y"].as_i64() > r["from_y"].as_i64());
                    self.swipes += 1;
                }
                _ => panic!("unexpected UI action"),
            }
            let app = if self.takeover {
                "other/.Activity"
            } else if self.at_home {
                "launcher/.Home"
            } else {
                "org.telegram.messenger/org.telegram.ui.LaunchActivity"
            };
            Ok(json!({"view":format!("{app}, screen 743x1568")}))
        }
        fn pause(&mut self, _: f64) -> Result<(), String> {
            Ok(())
        }
        fn busy(&mut self) -> Option<String> {
            (self.at_home && self.change_on_look.is_none()).then(|| "screen requested".into())
        }
        fn done(&mut self, _: bool) -> Result<(), String> {
            Ok(())
        }
    }
    #[test]
    fn a_timer_added_after_planning_cancels_the_link() {
        let dir = std::env::temp_dir().join(format!("tg-late-timer-{}", std::process::id()));
        let files = dir.join("data/data/org.telegram.messenger/files");
        std::fs::create_dir_all(&files).unwrap();
        let mut cfg = config("days_back=36500");
        cfg.root = dir.clone();
        cfg.state_dir = dir.join("state");
        let v = cfg.telegram_visit().unwrap();
        let st = State::open(Path::new(":memory:")).unwrap();
        let db = Connection::open(files.join("cache4.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE dialogs(did,date,last_mid,unread_count,ttl_period);
        CREATE TABLE messages_v2(uid,mid,is_channel,date);
        CREATE TABLE messages_holes(uid,start,end);
        INSERT INTO dialogs VALUES(123,1,30,1,0);",
        )
        .unwrap();
        let plans = plan(&st, snapshot(&cfg, &v).unwrap(), 1).unwrap();
        assert_eq!(plans.len(), 1);
        let mut phone = Fake {
            change_on_look: Some(db),
            at_home: true,
            ..Default::default()
        };
        execute(&cfg, &v, &st, plans, &mut phone).unwrap();
        assert!(phone.change_on_look.is_none());
        assert_eq!(phone.cmds, ["input keyevent KEYCODE_SLEEP"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_home_stops_without_sleeping() {
        let mut phone = Fake::default();
        assert!(return_home(&mut phone, "launcher").is_err());
        assert_eq!(phone.cmds, ["home"]);
    }

    #[test]
    fn reopen_new_edge_scroll_on_stall_stop_on_completion() {
        let mut phone = Fake::default();
        let mut report = Report::default();
        let mut pages = [Some(340), Some(340), None].into_iter();
        visit_one(&mut phone, dialog(123), 5, &mut report, |_, _| {
            Ok(Dialog {
                edge: pages.next().unwrap(),
                ..dialog(123)
            })
        })
        .unwrap();
        assert_eq!((phone.cmds.len(), phone.swipes, report.progress), (2, 1, 1));
        assert!(phone.cmds[1].contains("user_id=123&message_id=340"));
    }
    #[test]
    fn no_progress_is_bounded_and_takeover_stops_actions() {
        let mut phone = Fake::default();
        let mut report = Report::default();
        visit_one(&mut phone, dialog(-7), 10, &mut report, |_, _| {
            Ok(dialog(-7))
        })
        .unwrap();
        assert_eq!((phone.cmds.len(), phone.swipes, report.stalled), (1, 1, 1));
        phone.takeover = true;
        assert!(
            visit_one(&mut phone, dialog(3), 10, &mut report, |_, _| panic!(
                "must not collect"
            ))
            .is_err()
        );
        assert_eq!(phone.swipes, 1);
    }
}

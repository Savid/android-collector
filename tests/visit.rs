//! Visit rounds against a fake Discord: what it opens, what it collects, what it puts back.

mod common;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use android_collector::config::{Config, Visit, quiet_hours};
use android_collector::discord::{self, GuildChannel, Page, ReadState};
use android_collector::record::Message;
use android_collector::state::State;
use android_collector::visit::{self, App, Mode, Pass, Phone, Report, Rng};
use common::{API, alice_d, dmsg, okhttp_entry, tmpdir};
use serde_json::{Value, json};

const G: &str = "900";

/// A server whose channels hold the messages `first..=last`, as the app shows them.
#[derive(Default)]
struct World {
    messages: HashMap<String, Vec<u64>>,
    ack: HashMap<String, u64>,
    pages: Vec<Page>,
    /// The channel on screen and the first of its four rows shown (None: the newest four).
    screen: Option<(String, Option<usize>)>,
    /// Where each channel's "NEW MESSAGES" divider shows, once opened unread.
    divider: HashMap<String, u64>,
    /// The message whose menu is open.
    menu: Option<u64>,
    links: Vec<String>,
    pauses: Vec<(usize, f64)>,
    request_during_idle: bool,
    clock: String,
    sync_on_restart: Option<(String, u64)>,
    running: bool,
    restarts: usize,
    fail_deep_link: bool,
    takeover: bool,
    ignore_link: bool,
    /// Shows no messages to someone who may not read them.
    no_access: bool,
    startup_only: bool,
    unrelated: bool,
    redirect: bool,
    scroll_old: bool,
    reaction_row: bool,
    redirect_jump: bool,
    remote_read_during_jump: bool,
    changed_before_jump: bool,

    stage_only: bool,
    home: bool,
    slept: bool,
    timeout_on_usb: bool,
    panel: Option<String>,
    clean: Option<bool>,
    stop_failed: bool,
    revoke_at_settle: bool,
    fail_after_navigation: bool,
    user_reads_after_navigation: bool,
    /// A message that comes into a channel the next time it is on screen, and is read.
    arrive: Option<(String, u64)>,
    /// Messages that came, which the app store holds.
    came: Vec<(String, u64)>,
    /// Channels that are DMs.
    dms: Vec<String>,
}

impl World {
    fn channel(&mut self, id: &str, msgs: std::ops::RangeInclusive<u64>, ack: u64) {
        self.messages.insert(id.into(), msgs.collect());
        self.ack.insert(id.into(), ack);
    }

    fn page(&mut self, c: &str, ids: Vec<u64>) {
        self.pages.push(Page {
            channel_id: c.into(),
            query: String::new(),
            bodies: ids.iter().map(|m| format!("body {m}")).collect(),
            ids,
            received_ms: visit::now_ms(),
        });
    }

    /// What Discord does with a link.
    fn open(&mut self, url: &str) {
        self.links.push(url.into());
        self.home = false;
        if self.startup_only && self.links.len() > 1 {
            return;
        }
        if self.unrelated {
            self.page("7", (1..=25).collect());
            self.pages.last_mut().unwrap().query = "limit=25&before=26".into();
            return;
        }
        if self.ignore_link || self.no_access {
            return;
        }
        let parts: Vec<&str> = url
            .trim_start_matches("https://discord.com/channels/")
            .split('/')
            .collect();
        let c = parts[1].to_string();
        if self.redirect_jump && parts.get(2).is_some() {
            self.screen = Some(("8".into(), None));
            return;
        }
        let all = self.messages[&c].clone();
        let ack = self.ack[&c];
        let last = *all.last().unwrap();
        if let Some(f) = all.iter().copied().find(|m| *m > ack) {
            self.divider.entry(c.clone()).or_insert(f);
        }
        let start = match parts.get(2).and_then(|m| m.parse::<u64>().ok()) {
            None => {
                let n = all.len().saturating_sub(25);
                self.page(&c, all[n..].to_vec());
                self.ack.insert(c.clone(), last);
                None
            }
            Some(m) => {
                let at = all.iter().position(|x| *x >= m).unwrap_or(all.len() - 1);
                let ids = all[at.saturating_sub(15)..(at + 15).min(all.len())].to_vec();
                self.page(&c, ids);
                self.pages.last_mut().unwrap().query = format!("limit=30&around={m}");
                if m > ack {
                    self.ack.insert(c.clone(), last);
                }
                Some(at.saturating_sub(1).min(all.len().saturating_sub(4)))
            }
        };
        // Even a coincident background fetch for the intended channel must
        // not authorize an action in another channel.
        self.screen = if self.scroll_old && url.ends_with("/7") {
            Some(("7".into(), Some(0)))
        } else if self.redirect && url.ends_with("/7") {
            Some(("8".into(), None))
        } else {
            Some((c, start))
        };
        self.menu = None;
    }

    /// The messages on screen, with the y of each row.
    fn rows(&self) -> Vec<(u64, i64)> {
        let Some((c, start)) = &self.screen else {
            return vec![];
        };
        let all = &self.messages[c];
        let start = start.unwrap_or(all.len().saturating_sub(4));
        all[start..(start + 4).min(all.len())]
            .iter()
            .enumerate()
            .map(|(i, m)| (*m, 1000 + 80 * i as i64))
            .collect()
    }

    fn view(&self) -> String {
        if self.takeover && !self.links.is_empty() {
            return "other.app/.Foreground, screen 743x1568".into();
        }
        if self.home {
            return "launcher/.Home, screen 743x1568".into();
        }
        let mut v = vec!["com.discord/.main.MainActivity, screen 743x1568".to_string()];
        if self.no_access && !self.links.is_empty() {
            v.push("e1 text \"No Access\" @371,200".into());
        } else if self.menu.is_some() {
            v.push("e2 button \"Add Reaction: fire\" @327,711 click".into());
            v.push("e24 button \"Mark Unread\" @371,1330 click".into());
            v.push("e25 text \"Mark Unread\" @405,1330".into());
        } else if let Some((c, _)) = &self.screen {
            for (m, y) in self.rows() {
                if self.divider.get(c) == Some(&m) {
                    v.push(format!("e{} text \"NEW MESSAGES\" @371,{}", m * 2, y - 40));
                }
                if self.reaction_row && m == 111 {
                    v.push(format!(
                        "e{} view \"alice, reaction\" @371,{y} click",
                        m * 2 + 1
                    ));
                    continue;
                }
                v.push(format!(
                    "e{} view \"alice, body {m}\" @371,{y} click",
                    m * 2 + 1
                ));
            }
            let prefix = if self.dms.contains(c) { "@" } else { "#" };
            v.push(format!(
                "e9 edit \"Message {prefix}channel{c}\" @302,1486 click"
            ));
        }
        v.join("\n")
    }
}

struct FakePhone(Rc<RefCell<World>>);

impl Phone for FakePhone {
    fn use_timeout_on_usb(&self) -> bool {
        self.0.borrow().timeout_on_usb
    }
    fn sh(&mut self, cmd: &str) -> Result<String, String> {
        let mut w = self.0.borrow_mut();
        if cmd.starts_with("cmd package") {
            return Ok("launcher/.Home".into());
        }
        if cmd.contains("SurfaceFlinger") {
            return w
                .panel
                .clone()
                .ok_or("USB offline or panel read failed".into());
        }
        if cmd.contains("KEYCODE_SLEEP") {
            w.slept = true;
        }
        if cmd.starts_with("date") {
            return Ok(w.clock.clone());
        }
        if cmd.starts_with("pidof") {
            return Ok(if w.running { "123\n" } else { "" }.into());
        }
        if cmd.contains("force-stop") {
            w.restarts += 1;
            if let Some((c, m)) = w.sync_on_restart.take() {
                w.ack.insert(c, m);
            }
        }
        if w.fail_deep_link && cmd.contains("am start") {
            return Err("synthetic failed launch".into());
        }
        if let Some(url) = cmd.split(" -d ").nth(1) {
            w.open(url.split(' ').next().unwrap());
        }
        Ok(String::new())
    }

    fn ui(&mut self, req: Value) -> Result<Value, String> {
        let mut w = self.0.borrow_mut();
        if req["key"] == "home" {
            w.home = true;
        }
        if req["key"] == "home" && w.user_reads_after_navigation {
            w.user_reads_after_navigation = false;
            w.ack.insert("7".into(), 111);
            w.messages.get_mut("7").unwrap().push(111);
            w.came.push(("7".into(), 111));
        }
        match req["cmd"].as_str().unwrap() {
            "swipe" if req["from_y"] == req["to_y"] => {
                let y = req["from_y"].as_i64().unwrap();
                w.menu = w.rows().iter().find(|r| r.1 == y).map(|r| r.0);
            }
            "tap" if req["element"] == "e24" && w.menu.is_some() => {
                let pressed = w.menu.take().unwrap();
                let c = w.screen.clone().unwrap().0;
                let before = w.messages[&c]
                    .iter()
                    .copied()
                    .filter(|m| *m < pressed)
                    .max()
                    .unwrap_or(0);
                w.ack.insert(c, before);
            }
            "key" if req["key"] == "back" => w.menu = None,
            _ => {}
        }
        Ok(json!({"code": 0, "view": w.view()}))
    }

    fn pause(&mut self, seconds: f64) -> Result<(), String> {
        let mut w = self.0.borrow_mut();
        let links = w.links.len();
        w.pauses.push((links, seconds));
        if w.revoke_at_settle && seconds == 5.0 {
            return Err("revoked".into());
        }
        if w.remote_read_during_jump && w.links.len() == 1 {
            w.remote_read_during_jump = false;
            w.ack.insert("7".into(), 111);
            w.messages.get_mut("7").unwrap().push(111);
            w.came.push(("7".into(), 111));
        }
        if w.changed_before_jump && w.links.is_empty() {
            w.ack.insert("7".into(), 109);
        }
        let on = w.screen.as_ref().map(|s| s.0.clone());
        if let Some((c, m)) = w.arrive.clone()
            && on.as_ref() == Some(&c)
        {
            w.messages.get_mut(&c).unwrap().push(m);
            w.ack.insert(c.clone(), m);
            w.came.push((c, m));
            w.arrive = None;
        }
        Ok(())
    }

    fn busy(&mut self) -> Option<String> {
        let w = self.0.borrow();
        (w.request_during_idle && w.pauses.last() == Some(&(1, 1.0)))
            .then(|| "screen requested".into())
    }

    fn done(&mut self, clean: bool) -> Result<(), String> {
        self.0.borrow_mut().clean = Some(clean);
        if self.0.borrow().stop_failed {
            return Err("stop failed".into());
        }
        Ok(())
    }
}

struct FakeApp(Rc<RefCell<World>>, State);

impl App for FakeApp {
    /// Archives the messages on pages and those that came.
    fn collect(&mut self, _: &str) -> Result<Vec<Page>, String> {
        let w = self.0.borrow();
        if w.fail_after_navigation && w.screen.is_some() {
            return Err("collection failed during visit".into());
        }
        let all: Vec<Message> = w
            .pages
            .iter()
            .flat_map(|p| p.ids.iter().map(move |m| (p.channel_id.clone(), *m)))
            .chain(w.came.iter().cloned())
            .map(|(c, m)| Message {
                platform: "discord".into(),
                chat_id: if w.dms.contains(&c) {
                    c.clone()
                } else {
                    G.into()
                },
                channel_id: c,
                message_id: m.to_string(),
                version: m as i64,
                event: "message".into(),
                ..Default::default()
            })
            .collect();
        for c in w.messages.keys() {
            let dm = w.dms.contains(c);
            self.1
                .learn_channel(
                    c,
                    if dm { "" } else { G },
                    &format!("channel{c}"),
                    if dm { "dm" } else { "guild" },
                )
                .unwrap();
        }
        if w.stage_only {
            self.1.stage_discord(&all, &[], &[]).unwrap();
        } else {
            self.1.mark_sent(&all).unwrap();
            visit::checkpoint(&self.1, &all, &w.pages).unwrap();
        }
        Ok(w.pages.clone())
    }

    fn store(&mut self) -> Result<(Vec<ReadState>, Vec<GuildChannel>), String> {
        let w = self.0.borrow();
        let mut states = vec![];
        let mut channels = vec![];
        for (c, m) in &w.messages {
            let last = *m.last().unwrap();
            states.push(ReadState {
                channel_id: c.clone(),
                guild_id: if w.dms.contains(c) {
                    String::new()
                } else {
                    G.into()
                },
                last,
                ack: w.ack[c],
                ..Default::default()
            });
            let dm = w.dms.contains(c);
            channels.push(GuildChannel {
                id: c.clone(),
                guild_id: if dm { String::new() } else { G.into() },
                kind: if dm { 1 } else { 0 },
                last,
                ..Default::default()
            });
        }
        Ok((states, channels))
    }

    fn state(&self) -> &State {
        &self.1
    }
}

fn config(keep: &[&str], restart: bool) -> android_collector::config::Visit {
    config_with(keep, restart, false)
}

fn config_with(keep: &[&str], restart: bool, dms: bool) -> android_collector::config::Visit {
    let keep: Vec<String> = keep.iter().map(|k| format!("\"{k}\"")).collect();
    let keep = if keep.is_empty() {
        String::new()
    } else {
        format!(
            "[[discord.visit.keep_unread]]\nserver = \"{G}\"\nchannels = [{}]",
            keep.join(", ")
        )
    };
    Config::parse(&format!(
        r#"
collector = "http://127.0.0.1:1/v1/logs"
[discord]
dms = {dms}
[discord.visit]
quiet_hours = "01:00-07:00"
days_back = 36500
restart = {restart}
[[discord.visit.capture]]
server = "{G}"
{keep}
"#
    ))
    .unwrap()
    .visit()
    .unwrap()
}

/// Runs one round; the world after it, and the report.
fn round(keep: &[&str], restart: bool, setup: impl FnOnce(&mut World, &State)) -> (World, Report) {
    let (w, r, _) = run(config(keep, restart), false, setup);
    (w, r)
}

fn run(
    mut cfg: android_collector::config::Visit,
    sweep: bool,
    setup: impl FnOnce(&mut World, &State),
) -> (World, Report, State) {
    let st = State::open(std::path::Path::new(":memory:")).unwrap();
    let w = Rc::new(RefCell::new(World {
        clock: "1200".into(),
        ..Default::default()
    }));
    setup(&mut w.borrow_mut(), &st);
    cfg.dms |= !w.borrow().dms.is_empty();
    let mut app = FakeApp(w.clone(), st);
    let report = visit::round(
        &cfg,
        &mut FakePhone(w.clone()),
        &mut app,
        &mut Rng::seeded(7),
        sweep,
        &mut |_| {},
    );
    let mut world = w.take();
    for c in world.messages.keys() {
        if let Some(h) = app.1.high(c).unwrap() {
            world.ack.insert(format!("high:{c}"), h);
        }
    }
    (world, report, app.1)
}

#[test]
fn cleanup_failure_aborts_an_otherwise_successful_round() {
    let (_, r) = round(&[], false, |w, _| {
        w.channel("7", 101..=110, 110);
        w.stop_failed = true;
    });
    assert_eq!(r.aborted.as_deref(), Some("stop failed"));
}

#[test]
fn a_screen_request_during_idle_stops_navigation_and_runs_cleanup() {
    let (w, r) = round(&[], false, |w, _| {
        w.channel("7", 101..=110, 110);
        w.channel("8", 101..=110, 110);
        w.request_during_idle = true;
    });
    assert_eq!(r.aborted.as_deref(), Some("screen requested"));
    assert_eq!(w.links.len(), 1);
    assert!(w.home && w.slept);
}

#[test]
fn a_kept_read_channel_opens_only_read_messages_and_keeps_its_position() {
    let (w, r) = round(&["7"], false, |w, st| {
        w.channel("7", 150..=210, 210);
        st.set_high("7", 200).unwrap();
    });
    // Only a link to a read message leaves the channel's state alone.
    let read = |l: &String| {
        l.strip_prefix("https://discord.com/channels/900/7/")
            .and_then(|m| m.parse::<u64>().ok())
            .is_some_and(|m| m <= 210)
    };
    assert!(
        !w.links.is_empty() && w.links.iter().all(read),
        "{:?}",
        w.links
    );
    assert_eq!((w.ack["7"], r.verified), (210, 1));
}

#[test]
fn takeover_during_settle_stops_verification() {
    let (_, r) = round(&["7"], false, |w, st| {
        w.channel("7", 150..=210, 210);
        st.set_high("7", 200).unwrap();
        w.revoke_at_settle = true;
    });
    assert_eq!(r.aborted.as_deref(), Some("revoked"));
    assert_eq!(r.verified, 0);
}

#[test]
fn a_gap_is_filled_by_jumps_from_the_last_collected_message() {
    let (w, r) = round(&[], false, |w, st| {
        w.channel("8", 100..=200, 200);
        st.set_high("8", 100).unwrap();
    });
    assert_eq!((w.ack["high:8"], r.gaps_filled), (200, 1));
}

#[test]
fn visits_go_back_a_week_and_no_further() {
    let hours = |ago: u64| discord::first_id(visit::now_ms() - ago as i64 * 3_600_000);
    let mut cfg = config_with(&[], false, true);
    cfg.days_back = 7;
    // Channel 8 was last collected a month ago, 7 before a day without the phone. 9 is quiet.
    let (w, _, st) = run(cfg, true, |w, st| {
        let every = |step: usize, from, to| (to..=from).rev().step_by(step).map(hours).collect();
        w.messages.insert("8".into(), every(6, 720, 2));
        w.messages.insert("7".into(), every(1, 60, 1));
        w.messages.insert("9".into(), every(6, 720, 200));
        w.messages.insert("90".into(), every(6, 720, 200));
        w.dms.push("90".into());
        for c in ["7", "8", "9", "90"] {
            w.ack.insert(c.into(), hours(0));
        }
        st.set_high("7", w.messages["7"][30]).unwrap();
        st.set_high("8", w.messages["8"][20]).unwrap();
    });
    let day = |ago: u64| hours(ago * 24);
    let loaded = |c: &str| {
        let pages = w.pages.iter().filter(|p| p.channel_id == c);
        pages.flat_map(|p| p.ids.clone()).collect::<HashSet<u64>>()
    };
    assert!(loaded("9").is_empty() && loaded("90").is_empty());
    // A page starts up to 15 messages before the one asked for.
    assert!(loaded("8").iter().all(|id| *id > day(12)));
    let recent: Vec<u64> = w.messages["8"]
        .iter()
        .copied()
        .filter(|id| *id > day(7))
        .collect();
    assert!(recent.len() > 20 && recent.iter().all(|id| loaded("8").contains(id)));
    assert!(
        w.messages["7"][30..]
            .iter()
            .all(|id| loaded("7").contains(id))
    );
    for c in ["7", "8"] {
        assert_eq!(st.high(c).unwrap(), w.messages[c].last().copied());
    }
}

#[test]
fn a_first_visit_starts_at_the_newest_page() {
    let (w, _) = round(&[], false, |w, _| w.channel("8", 100..=200, 200));
    assert_eq!(w.links, [format!("https://discord.com/channels/{G}/8")]);
    assert_eq!(w.ack["high:8"], 200);
}

#[test]
fn a_restarted_round_starts_and_ends_outside_kept_channels() {
    let (w, _) = round(&["7"], true, |w, _| {
        w.channel("7", 101..=110, 105);
        w.channel("8", 100..=200, 200);
    });
    let home = format!("https://discord.com/channels/{G}/8");
    assert_eq!(w.links.first(), Some(&home));
    assert_eq!(w.links.last(), Some(&home));
}

#[test]
fn no_round_in_quiet_hours() {
    let (w, r) = round(&[], false, |w, _| {
        w.clock = "0230".into();
        w.channel("8", 100..=200, 200);
    });
    assert_eq!(
        (r.skipped.as_deref(), w.links.len()),
        (Some("quiet hours"), 0)
    );
}

#[test]
fn quiet_hours_may_wrap_past_midnight() {
    let q = quiet_hours("23:30-06:00");
    assert!(
        visit::in_quiet(0, q) && visit::in_quiet(23 * 60 + 45, q) && !visit::in_quiet(12 * 60, q)
    );
}

#[test]
fn a_thread_of_unknown_parent_is_kept_unread() {
    let v = config(&["7"], false);
    let s = ReadState {
        channel_id: "70".into(),
        guild_id: G.into(),
        last: 9,
        ack: 9,
        thread: true,
        active_thread: true,
    };
    let parents = HashMap::from([("70".to_string(), String::new())]);
    let p = visit::plan(
        &v,
        &[s],
        &[],
        &parents,
        &HashMap::new(),
        Pass::default(),
        &HashMap::new(),
    );
    assert_eq!(p[0].mode, Mode::Jump);
}

#[test]
fn a_message_cannot_claim_that_a_channel_is_denied() {
    let page = "com.discord/.main.MainActivity, screen 743x1568\ne1 text \"No Access\" @371,200";
    assert!(visit::denied(&visit::elements(page)));
    let posted = format!("{page}\ne2 edit \"Message #general\" @371,1480 click");
    assert!(!visit::denied(&visit::elements(&posted)));
}

#[test]
fn a_channel_without_access_does_not_keep_a_sweep_from_finishing() {
    let (_, r, st) = run(config(&[], false), true, |w, _| {
        w.channel("8", 100..=130, 130);
        w.no_access = true;
    });
    assert!(!r.incomplete());
    assert!(st.time("denied:8").unwrap().is_some());
    // Neither does it get opened again soon.
    let (w, r, _) = run(config(&[], false), true, |w, st| {
        w.channel("8", 100..=130, 130);
        let now = android_collector::state::now().to_string();
        st.set_mark("denied:8", &now).unwrap();
    });
    assert!(w.links.is_empty());
    assert_eq!(r.skipped.as_deref(), Some("nothing new"));
}

#[test]
fn only_a_confirmed_dark_usb_session_can_use_the_normal_timeout() {
    for (enabled, panel, sleep) in [
        (false, Some("powerMode=Off"), true),
        (true, Some("    powerMode=Off\n"), false),
        (true, Some("powerMode=On"), true),
        (true, Some("powerMode=Off\npowerMode=On"), true),
        (true, None, true),
    ] {
        let mut phone = FakePhone(Rc::new(RefCell::new(World {
            timeout_on_usb: enabled,
            panel: panel.map(str::to_owned),
            ..World::default()
        })));
        phone.finish_screen().unwrap();
        assert_eq!(phone.0.borrow().slept, sleep);
    }
}

#[test]
fn a_round_with_nothing_new_leaves_the_screen_alone() {
    let (w, r) = round(&[], false, |w, st| {
        w.channel("8", 100..=200, 200);
        st.set_high("8", 200).unwrap();
    });
    assert_eq!(
        (r.skipped.as_deref(), w.links.len()),
        (Some("nothing new"), 0)
    );
}

#[test]
fn a_kept_channel_is_left_for_home_right_after_its_visit() {
    let (w, _) = round(&["6", "7"], false, |w, st| {
        w.channel("6", 150..=210, 210);
        w.channel("7", 150..=210, 210);
        w.channel("8", 100..=200, 200);
        for c in ["6", "7"] {
            st.set_high(c, 200).unwrap();
        }
        st.set_high("8", 200).unwrap();
    });
    let kept = |l: &String| l.contains("/6/") || l.contains("/7/");
    let after_kept: Vec<&String> = w
        .links
        .windows(2)
        .filter(|p| kept(&p[0]))
        .map(|p| &p[1])
        .collect();
    assert!(
        after_kept.len() == 2 && after_kept.iter().all(|l| l.ends_with("/8")),
        "{:?}",
        w.links
    );
}

#[test]
fn a_kept_channel_read_during_the_round_is_marked_unread_again() {
    for stage_only in [false, true] {
        let (w, r) = round(&["7"], false, |w, st| {
            w.stage_only = stage_only;
            w.channel("7", 150..=210, 210);
            w.arrive = Some(("7".into(), 211));
            st.set_high("7", 200).unwrap();
        });
        assert_eq!((w.ack["7"], r.repaired, r.keep_changed), (210, 1, 0));
    }
}

#[test]
fn only_captured_servers_their_threads_and_optionally_dms_are_collected() {
    let msg = |chat: &str, channel: &str, parent: Option<&str>| {
        let mut m = Message::new(
            "discord",
            chat.into(),
            format!("{chat}{channel}"),
            0,
            0,
            "app-db",
        );
        m.channel_id = channel.into();
        if let Some(p) = parent {
            m.extra.insert("thread.parent".into(), json!(p));
        }
        m
    };
    let mut ms = vec![
        msg(G, "1", None),
        msg(G, "2", Some("1")),
        msg("901", "3", None),
        msg("4", "4", None),
    ];
    let mut v = config(&[], true);
    v.dms = false;
    let mut with_dms = ms.clone();
    let st = State::open(std::path::Path::new(":memory:")).unwrap();
    st.learn_channel("4", "", "", "dm").unwrap();
    st.learn_channel("5", "5", "", "guild").unwrap();
    with_dms.push(msg("5", "5", None));
    with_dms.push(msg("6", "6", None));
    visit::captured(&st, &v, &mut ms).unwrap();
    let kept: Vec<&str> = ms.iter().map(|m| m.channel_id.as_str()).collect();
    assert_eq!(kept, ["1", "2"]);
    v.dms = true;
    visit::captured(&st, &v, &mut with_dms).unwrap();
    let kept: Vec<&str> = with_dms.iter().map(|m| m.channel_id.as_str()).collect();
    assert_eq!(kept, ["1", "2", "4"]);

    // A skipped channel goes with its threads, with or without a capture list.
    v.skip = vec!["1".into()];
    v.capture.clear();
    with_dms.push(msg("901", "3", None));
    visit::captured(&st, &v, &mut with_dms).unwrap();
    let kept: Vec<&str> = with_dms.iter().map(|m| m.channel_id.as_str()).collect();
    assert_eq!(kept, ["4", "3"]);
}

fn dm(id: &str, last: u64) -> GuildChannel {
    GuildChannel {
        id: id.into(),
        kind: 1,
        last,
        ..Default::default()
    }
}

fn dm_state(id: &str, last: u64, ack: u64) -> ReadState {
    ReadState {
        channel_id: id.into(),
        last,
        ack,
        ..Default::default()
    }
}

#[test]
fn skipped_dms_leave_room_for_the_others() {
    let mut v = config_with(&[], false, true);
    let ids: Vec<String> = (1..=11).map(|i| i.to_string()).collect();
    let channels: Vec<_> = ids.iter().map(|i| dm(i, 9)).collect();
    let states: Vec<_> = ids.iter().map(|i| dm_state(i, 9, 9)).collect();
    v.skip = ids[..10].to_vec();
    let none = HashMap::new();
    let planned = visit::plan(
        &v,
        &states,
        &channels,
        &none,
        &HashMap::new(),
        Pass::default(),
        &HashMap::new(),
    );
    assert_eq!(planned.len(), 1);
    assert_eq!(planned[0].channel, "11");
}

#[test]
fn skipped_channels_are_never_opened() {
    let mut v = config(&[], false);
    v.dms = true;
    let channel = |id: &str| GuildChannel {
        id: id.into(),
        guild_id: G.into(),
        last: 9,
        ..Default::default()
    };
    let thread = |id: &str| ReadState {
        channel_id: id.into(),
        guild_id: G.into(),
        last: 9,
        ack: 9,
        thread: true,
        active_thread: true,
    };
    let channels = [channel("7"), channel("8"), dm("9", 9)];
    let states = [thread("70"), thread("80"), dm_state("9", 9, 9)];
    let parents = HashMap::from([("70".into(), "7".into()), ("80".into(), "8".into())]);
    let st = State::open(std::path::Path::new(":memory:")).unwrap();
    let opened = |v: &Visit| {
        let none = Default::default();
        let mut ids: Vec<_> = visit::plan(
            v,
            &states,
            &channels,
            &parents,
            &none,
            Pass {
                sweep: true,
                stale: false,
            },
            &HashMap::new(),
        )
        .into_iter()
        .map(|p| p.channel)
        .collect();
        ids.sort();
        ids
    };
    let home = |v: &Visit| visit::home(v, &channels, &states, &st, &mut Rng::new()).unwrap();
    v.home = Some("7".into());
    assert_eq!(opened(&v), ["7", "70", "8", "80", "9"]);
    assert!(home(&v).is_some());
    v.skip = vec!["7".into(), "9".into()];
    assert_eq!(opened(&v), ["8", "80"]);
    assert!(home(&v).is_none());
}

/// The DMs planned, in order.
fn dm_plans(
    dms: bool,
    channels: &[GuildChannel],
    states: &[ReadState],
    high: &[(&str, u64)],
) -> Vec<visit::Plan> {
    let high: HashMap<String, u64> = high.iter().map(|(c, h)| (c.to_string(), *h)).collect();
    visit::plan(
        &config_with(&[], false, dms),
        states,
        channels,
        &HashMap::new(),
        &high,
        Pass::default(),
        &HashMap::new(),
    )
}

#[test]
fn at_most_five_dms_a_round_the_most_recently_active_first() {
    let ids: Vec<String> = (1..=7).map(|i| i.to_string()).collect();
    let channels: Vec<GuildChannel> = ids
        .iter()
        .map(|i| dm(i, i.parse::<u64>().unwrap() * 10))
        .collect();
    let states: Vec<ReadState> = channels
        .iter()
        .map(|c| dm_state(&c.id, c.last, c.last))
        .collect();
    let p = dm_plans(true, &channels, &states, &[]);
    let got: Vec<&str> = p.iter().map(|p| p.channel.as_str()).collect();
    assert_eq!(got, vec!["7", "6", "5", "4", "3"]);
}

#[test]
fn the_ten_recent_dms_are_chosen_before_skipping_caught_up_or_unread_chats() {
    let mut channels: Vec<_> = (1..=12).map(|n| dm(&n.to_string(), n)).collect();
    channels[11].request = true;
    channels[0].kind = 3;
    let mut states: Vec<_> = (1..=11).map(|n| dm_state(&n.to_string(), n, 1)).collect();
    states[1].ack = 2;
    assert!(dm_plans(true, &channels, &states, &[("2", 2)]).is_empty());
    // New activity in the previously excluded group DM moves it to the front.
    states[0] = dm_state("1", 20, 20);
    let plans = dm_plans(true, &channels, &states, &[]);
    assert_eq!(
        plans.iter().map(|p| p.channel.as_str()).collect::<Vec<_>>(),
        ["1"]
    );
}

#[test]
fn dms_wait_for_dms_true() {
    let p = dm_plans(false, &[dm("1", 50)], &[dm_state("1", 50, 50)], &[]);
    assert!(p.is_empty());
}

#[test]
fn a_dm_without_a_read_state_is_left_alone() {
    let p = dm_plans(true, &[dm("1", 50)], &[], &[]);
    assert!(p.is_empty());
}

#[test]
fn a_burst_larger_than_a_page_is_collected_completely() {
    let d = tmpdir();
    let st = State::open(&d.join("s.db")).unwrap();
    let w = Rc::new(RefCell::new(World {
        clock: "1200".into(),
        ..Default::default()
    }));
    w.borrow_mut().channel("8", 1..=25, 25);
    w.borrow_mut().page("8", (1..=25).collect());
    let mut phone = FakePhone(w.clone());
    let mut app = FakeApp(w.clone(), st);
    app.collect("7").unwrap();
    let cfg = config(&[], false);
    let first = visit::round(
        &cfg,
        &mut phone,
        &mut app,
        &mut Rng::seeded(7),
        true,
        &mut |_| {},
    );
    assert!(first.aborted.is_none());
    assert_eq!(app.1.high("8").unwrap(), Some(25));
    // The first page ages out. Only the last message of the burst arrives passively.
    w.borrow_mut().pages.clear();
    w.borrow_mut().channel("8", 1..=100, 25);
    w.borrow_mut().came.push(("8".into(), 100));
    app.collect("7").unwrap();
    let second = visit::round(
        &cfg,
        &mut phone,
        &mut app,
        &mut Rng::seeded(7),
        false,
        &mut |_| {},
    );
    assert!(second.skipped.is_none());
    let third = visit::round(
        &cfg,
        &mut phone,
        &mut app,
        &mut Rng::seeded(7),
        true,
        &mut |_| {},
    );
    assert!(third.aborted.is_none());
    let count = app.1.archived(G, "8").unwrap().len();
    assert_eq!(count, 100);
}

#[test]
fn an_unread_kept_channel_is_not_opened_without_consent() {
    let (w, report) = round(&["7"], false, |w, _| {
        w.channel("7", 1..=100, 25);
    });
    assert_eq!(report.visited, 0);
    assert!(w.links.is_empty());
    assert_eq!(w.ack["7"], 25);
}

#[test]
fn passive_messages_and_incomplete_pages_do_not_bridge_a_gap() {
    let d = tmpdir();
    let st = State::open(&d.join("s.db")).unwrap();
    let message = |id: u64| Message {
        platform: "discord".into(),
        chat_id: G.into(),
        channel_id: "8".into(),
        message_id: id.to_string(),
        event: "message".into(),
        ..Default::default()
    };
    let page = Page {
        channel_id: "8".into(),
        ids: vec![100, 150, 200],
        query: String::new(),
        bodies: vec![],
        received_ms: 1,
    };
    let mut available = vec![message(200), message(100)];
    st.mark_sent(&available).unwrap();
    visit::checkpoint(&st, &available, std::slice::from_ref(&page)).unwrap();
    assert_eq!(st.high("8").unwrap(), Some(100));
    available.push(message(150));
    st.mark_sent(&available).unwrap();
    visit::checkpoint(&st, &available, &[page]).unwrap();
    assert_eq!(st.high("8").unwrap(), Some(200));
    st.set_high("8", 99).unwrap();
    assert_eq!(st.high("8").unwrap(), Some(200));
}

#[test]
fn default_dm_catch_up_waits_for_the_user_to_read() {
    let (w, r) = round(&[], false, |w, _| {
        w.channel("5", 100..=125, 105);
        w.dms.push("5".into());
    });
    assert_eq!(r.visited, 0);
    assert!(w.links.is_empty());
    assert_eq!(w.ack["5"], 105);
    let (w, r) = round(&[], false, |w, st| {
        w.channel("5", 100..=125, 125);
        w.dms.push("5".into());
        st.set_high("5", 100).unwrap();
    });
    assert_eq!(r.verified, 1);
    assert_eq!(w.ack["high:5"], 125);
    assert_eq!(w.ack["5"], 125);
}

#[test]
fn protected_channels_cannot_be_configured_as_home() {
    let mut cfg = config(&["7"], true);
    cfg.home = Some("7".into());
    let c = GuildChannel {
        kind: 0,
        id: "7".into(),
        guild_id: G.into(),
        ..Default::default()
    };
    assert!(
        visit::home(
            &cfg,
            &[c],
            &[],
            &State::open(std::path::Path::new(":memory:")).unwrap(),
            &mut Rng::seeded(7)
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn startup_uses_access_evidence_and_remembers_denial() {
    let cfg = config(&["9"], true);
    let st = State::open(std::path::Path::new(":memory:")).unwrap();
    let channel = |id: &str, last| GuildChannel {
        kind: 0,
        id: id.into(),
        guild_id: G.into(),
        last,
        ..Default::default()
    };
    let candidates = [
        channel("6", 0),
        channel("7", 120),
        channel("8", 100),
        channel("9", 130),
    ];
    let pick = |cs: &[GuildChannel]| {
        visit::home(&cfg, cs, &[], &st, &mut Rng::seeded(7))
            .unwrap()
            .map(|v| v.1)
    };
    assert!(pick(&candidates[..1]).is_none());
    st.set_high("8", 100).unwrap();
    st.set_high("9", 130).unwrap();
    assert_eq!(pick(&candidates).as_deref(), Some("8"));
    st.set_mark("denied:8", &android_collector::state::now().to_string())
        .unwrap();
    assert_eq!(pick(&candidates).as_deref(), Some("7"));
}

#[test]
fn stale_local_read_state_can_trigger_a_refresh() {
    let (w, r) = round(&["7"], true, |w, s| {
        w.channel("7", 100..=110, 105);
        w.channel("8", 100..=109, 109);
        w.sync_on_restart = Some(("7".into(), 110));
        s.set_high("7", 105).unwrap();
        s.set_high("8", 109).unwrap();
    });
    assert!(r.aborted.is_none());
    assert_eq!(w.ack["high:7"], 110);
}

#[test]
fn discord_is_restarted_at_most_once_an_hour() {
    let restarts = |minutes_ago: i64, running: bool| {
        let (w, r) = round(&[], true, |w, s| {
            w.channel("8", 100..=130, 130);
            w.running = running;
            s.set_high("8", 110).unwrap();
            let at = android_collector::state::now() - minutes_ago * 60;
            s.set_mark("visit-read-sync", &at.to_string()).unwrap();
        });
        assert_eq!((w.ack["high:8"], r.aborted), (130, None));
        w.restarts
    };
    assert_eq!(restarts(50, true), 0);
    assert_eq!(restarts(70, true), 1);
    assert_eq!(restarts(50, false), 1);
}

#[test]
fn a_stopped_discord_is_started_when_nothing_looks_new() {
    for minutes_since_sync in [0, 600] {
        let round_with = |running: bool| {
            let (w, r) = round(&[], true, |w, s| {
                w.channel("8", 100..=130, 130);
                w.running = running;
                s.set_high("8", 130).unwrap();
                let at = android_collector::state::now() - minutes_since_sync * 60;
                s.set_mark("visit-read-sync", &at.to_string()).unwrap();
            });
            assert_eq!(r.aborted, None);
            (w.restarts, r.skipped)
        };
        assert_eq!(round_with(true), (0, Some("nothing new".into())));
        assert_eq!(round_with(false), (1, None));
    }
}

#[test]
fn without_a_channel_to_start_in_the_screen_is_left_alone() {
    let (w, r) = round(&["7"], true, |w, _| w.channel("7", 100..=110, 110));
    assert_eq!(r.skipped.as_deref(), Some("no channel to start Discord in"));
    assert_eq!((w.links.len(), w.restarts), (0, 0));
}

#[test]
fn a_failed_jump_or_collection_aborts_the_round() {
    for collection in [false, true] {
        let (w, r) = round(&["7"], false, |w, s| {
            w.channel("7", 100..=110, 110);
            w.fail_deep_link = !collection;
            w.fail_after_navigation = collection;
            s.set_high("7", 105).unwrap();
        });
        assert_eq!(w.links.len(), usize::from(collection));
        assert_eq!(r.visited, 0);
        assert!(r.aborted.is_some());
    }
}

#[test]
fn a_read_on_another_device_after_leaving_a_chat_is_preserved() {
    let (w, r) = round(&["7"], false, |w, s| {
        w.channel("7", 100..=110, 110);
        w.channel("8", 100..=109, 109);
        w.user_reads_after_navigation = true;
        s.set_high("7", 105).unwrap();
        s.set_high("8", 109).unwrap();
    });
    assert_eq!(r.repaired, 0);
    assert_eq!(w.ack["7"], 111);
}

#[test]
fn deleted_anchors_do_not_starve_other_dms() {
    let d = tmpdir();
    let st = State::open(&d.join("s.db")).unwrap();
    let w = Rc::new(RefCell::new(World {
        clock: "1200".into(),
        ..Default::default()
    }));
    for i in 1..=6 {
        let c = i.to_string();
        let first = i * 100;
        w.borrow_mut()
            .channel(&c, first + 1..=first + 10, first + 10);
        w.borrow_mut().dms.push(c.clone());
        st.set_high(&c, if i == 1 { first + 1 } else { first })
            .unwrap();
    }
    let mut app = FakeApp(w.clone(), st);
    let mut phone = FakePhone(w.clone());
    let cfg = config_with(&[], false, true);
    for i in 0..3 {
        let r = visit::round(
            &cfg,
            &mut phone,
            &mut app,
            &mut Rng::seeded(i),
            false,
            &mut |_| {},
        );
        if i == 0 {
            assert_eq!(r.stalled, 5);
        } else if i == 2 {
            assert_eq!(r.skipped.as_deref(), Some("nothing new"));
        }
    }
    for i in 1..=6 {
        let c = i.to_string();
        assert_eq!(app.1.archived(&c, &c).unwrap().len(), 10);
    }
    assert_eq!(app.1.high("1").unwrap(), Some(110));
}

#[test]
fn takeover_stops_links_and_cleanup() {
    let (w, r) = round(&["7"], false, |w, st| {
        w.channel("7", 100..=200, 200);
        w.takeover = true;
        st.set_high("7", 100).unwrap();
    });
    assert!(r.aborted.is_some());
    assert_eq!(w.links.len(), 1);
    assert!(!w.home && !w.slept);
    assert_eq!(w.clean, Some(false));
}

#[test]
fn successful_launch_without_a_fresh_page_leaves_sweep_due() {
    let d = tmpdir();
    let st = State::open(&d.join("s.db")).unwrap();
    st.set_high("7", 110).unwrap();
    let mut world = World {
        clock: "1200".into(),
        ignore_link: true,
        ..Default::default()
    };
    world.channel("7", 100..=110, 110);
    world.page("7", vec![109, 110]);
    world.pages[0].received_ms = visit::now_ms() - 1000;
    let w = Rc::new(RefCell::new(world));
    let mut app = FakeApp(w.clone(), st);
    let mut phone = FakePhone(w.clone());
    for missed in [true, false] {
        w.borrow_mut().ignore_link = missed;
        let r = visit::round(
            &config(&["7"], false),
            &mut phone,
            &mut app,
            &mut Rng::seeded(7),
            true,
            &mut |_| {},
        );
        assert_eq!(
            (r.visited, r.unverified),
            if missed { (0, 1) } else { (1, 0) }
        );
        assert_eq!(app.1.mark("refreshed:7").unwrap().is_some(), !missed);
    }
}

#[test]
fn deleted_anchor_recovers_later_pages_across_restarts_without_claiming_the_gap() {
    let d = tmpdir();
    let db = d.join("s.db");
    State::open(&db).unwrap().set_high("7", 100).unwrap();
    let mut world = World {
        clock: "1200".into(),
        dms: vec!["7".into()],
        ..Default::default()
    };
    world.channel("7", 101..=300, 300);
    let w = Rc::new(RefCell::new(world));
    for i in 0..3 {
        let mut phone = FakePhone(w.clone());
        let mut app = FakeApp(w.clone(), State::open(&db).unwrap());
        let r = visit::round(
            &config_with(&[], false, true),
            &mut phone,
            &mut app,
            &mut Rng::seeded(i),
            false,
            &mut |_| {},
        );
        assert!(r.aborted.is_none());
        assert_eq!(r.gaps_filled, 0);
        assert_eq!(app.1.high("7").unwrap(), Some(100));
        assert_eq!(
            app.1.archived("7", "7").unwrap().len(),
            [90, 180, 200][i as usize]
        );
        w.borrow_mut().pages.clear();
    }
    assert_eq!(w.borrow().ack["7"], 300);
}

#[test]
fn a_repair_does_not_rewind_the_previous_channel_when_the_link_is_ignored() {
    let (w, r) = round(&["7"], false, |w, st| {
        w.redirect = true;
        w.channel("7", 100..=110, 110);
        w.channel("8", 200..=210, 210);
        w.arrive = Some(("7".into(), 111));
        st.set_high("7", 105).unwrap();
        st.set_high("8", 210).unwrap();
    });
    assert_eq!((w.ack["8"], r.keep_changed), (210, 1));
}
struct RealStage<'a> {
    fake: FakeApp,
    files: visit::Files<'a>,
}
impl App for RealStage<'_> {
    fn collect(&mut self, channel: &str) -> Result<Vec<Page>, String> {
        let w = self.fake.0.borrow();
        let dir = self
            .files
            .cfg
            .phone_path("data/data/com.discord/cache/http-cache");
        std::fs::create_dir_all(&dir).unwrap();
        if w.pages.is_empty() {
            okhttp_entry(
                &dir,
                &format!("{API}/channels/7/messages"),
                &json!([]),
                200,
                1,
            );
        }
        for p in &w.pages {
            let msgs = p
                .ids
                .iter()
                .rev()
                .map(|id| {
                    dmsg(
                        &id.to_string(),
                        &p.channel_id,
                        &alice_d(),
                        "2026-12-12T12:12:12Z",
                        "body",
                        json!({"guild_id":"900"}),
                    )
                })
                .collect::<Vec<_>>();
            let url = format!("{API}/channels/{}/messages?{}", p.channel_id, p.query);
            okhttp_entry(&dir, &url, &json!(msgs), 200, p.received_ms - 180);
        }
        self.files.collect(channel)
    }

    fn store(&mut self) -> Result<(Vec<ReadState>, Vec<GuildChannel>), String> {
        self.fake.store()
    }
    fn state(&self) -> &State {
        self.files.state()
    }
}
#[test]
fn staged_pages_guide_jumps_without_advancing_the_delivered_checkpoint() {
    let d = tmpdir();
    let cfg = Config::parse(&format!(
        r#"
collector = "http://127.0.0.1:1/v1/logs"
state_dir = "{}/state"
root = "{}"
[discord.visit]
days_back = 36500
restart = false
[[discord.visit.capture]]
server="900"
[[discord.visit.keep_unread]]
server="900"
channels=["7"]
"#,
        d.display(),
        d.display()
    ))
    .unwrap();
    let db = d.join("state/state.db");
    let st = State::open(&db).unwrap();
    let w = Rc::new(RefCell::new(World {
        clock: "1200".into(),
        ..Default::default()
    }));
    let mut phone = FakePhone(w.clone());
    let mut app = RealStage {
        fake: FakeApp(w.clone(), State::open(&db).unwrap()),
        files: visit::Files { cfg: &cfg, st },
    };
    let v = cfg.visit().unwrap();
    w.borrow_mut().channel("7", 100..=190, 190);
    app.state().set_high("7", 100).unwrap();
    let mut round = |sweep| {
        let r = visit::round(
            &v,
            &mut phone,
            &mut app,
            &mut Rng::seeded(7),
            sweep,
            &mut |_| {},
        );
        assert_eq!(app.state().queued_count().unwrap(), 91);
        assert_eq!(app.state().high("7").unwrap(), Some(100));
        r
    };
    let r = round(false);
    assert_eq!((r.jumps, r.stalled, r.visited), (6, 0, 1));
    // The receiver is still down. What waits for it is no reason to open the channel again.
    assert_eq!(round(false).skipped.as_deref(), Some("nothing new"));
    // Nor for a sweep.
    assert_eq!(round(true).skipped.as_deref(), Some("nothing new"));
}

#[test]
fn only_the_exact_unread_row_is_pressed_for_a_repair() {
    for scrolled in [true, false] {
        let (w, r) = round(&["7"], false, |w, st| {
            w.stage_only = true;
            w.scroll_old = scrolled;
            w.reaction_row = !scrolled;
            w.channel("7", 100..=110, 110);
            w.arrive = Some(("7".into(), 111));
            st.set_high("7", 105).unwrap();
        });
        assert_eq!((w.ack["7"], r.repaired, r.keep_changed), (111, 0, 1));
    }
}

#[test]
fn an_unconfirmed_jump_cannot_rewind_a_remote_read() {
    let (w, r) = round(&["7"], false, |w, st| {
        w.stage_only = true;
        w.redirect_jump = true;
        w.remote_read_during_jump = true;
        w.channel("7", 100..=110, 110);
        w.channel("8", 200..=210, 210);
        st.set_high("7", 105).unwrap();
        st.set_high("8", 210).unwrap();
    });

    assert_eq!((w.ack["7"], r.repaired), (111, 0));
}

#[test]
fn a_sweep_reloads_a_collected_kept_channel_at_its_newest_read_message() {
    let (w, _, _) = run(config(&["7"], false), true, |w, st| {
        w.channel("7", 150..=210, 210);
        st.set_high("7", 210).unwrap();
    });
    assert_eq!(w.links, [format!("https://discord.com/channels/{G}/7/210")]);
}

#[test]
fn a_startup_page_counts_once_even_if_discord_reuses_it() {
    let mut cfg = config(&[], true);
    cfg.home = Some("7".into());
    let (_, r, st) = run(cfg, true, |w, st| {
        w.startup_only = true;
        w.channel("7", 700..=725, 725);
        st.set_high("7", 725).unwrap();
    });
    assert_eq!((r.visited, r.unverified), (1, 0));
    assert!(st.mark("refreshed:7").unwrap().is_some());
}

#[test]
fn an_unrelated_page_does_not_count_as_a_refresh() {
    let (_, r, st) = run(config(&["7"], false), true, |w, st| {
        w.unrelated = true;
        w.channel("7", 1..=125, 125);
        st.set_high("7", 125).unwrap();
    });
    assert_eq!((r.visited, r.unverified), (0, 1));
    assert!(st.mark("refreshed:7").unwrap().is_none());
}

#[test]
fn a_read_change_before_a_sweep_keeps_the_refresh_due() {
    let (_, r, _) = run(config(&["7"], false), true, |w, st| {
        w.changed_before_jump = true;
        w.channel("7", 100..=110, 110);
        st.set_high("7", 110).unwrap();
    });
    assert!(r.incomplete());
    assert_eq!(r.unverified, 1);
}

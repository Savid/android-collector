//! Visits Discord channels on the phone's screen, so the app fetches their messages
//! and the collector can read them.
//!
//! The app keeps only about the newest page of each channel, so messages that come while
//! nobody looks are lost. A round, about every `every_minutes` (within 30%, never in quiet
//! hours), opens each channel with something new since the last visit, in random order with
//! pauses, and collects after each page the app loads:
//!
//! - Opening a channel by link loads its newest 25 messages, and marks it read.
//! - A link to a message (`/channels/<server>/<channel>/<message>`) loads the messages
//!   around it, unless the app has them loaded already; an id one past the newest message
//!   collected is never loaded. Jumping to messages the user has read leaves the read state
//!   alone; a chain of such jumps up to the newest fills a gap exactly.
//!
//! Channels in `keep_unread` are read on other devices, and their read state must not change:
//! - read up to the newest: only jumps, to messages already read;
//! - unread or unknown: left alone until read.
//!
//! At most once an hour, Discord is restarted first (its read states learn of reads made on
//! other devices only then) into a channel not kept unread. The screen is worked through a
//! private android-harness session under a device-wide advisory lock.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::collect;
use crate::config::{Config, Scope, Visit};
use crate::discord::{self, GuildChannel, Page, ReadState};
use crate::record::Message;
use crate::state::State;

/// Channel types visited: text and announcement. Forum posts are threads.
const TEXT_TYPES: [i64; 2] = [0, 5];
/// DM, group DM.
const DM_TYPES: [i64; 2] = [1, 3];
/// Limit navigation to recently active conversations, including on sweeps.
const RECENT_DMS: usize = 10;
/// DMs attempted in one round at most, rotating within the recent set.
pub const MAX_DMS: usize = 5;
/// Jumps one channel gets in one round; a longer gap is filled over the next rounds.
pub const MAX_JUMPS: usize = 6;
/// Every channel is visited this often even with nothing new, for edits, deletes, reactions.
pub const SWEEP_SECS: i64 = 6 * 3600;
const MARK_UNREAD: &str = "Mark Unread";

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A small xorshift generator: jitter needs no more.
pub struct Rng(u64);

impl Rng {
    pub fn new() -> Rng {
        let t = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        Rng(t ^ (u64::from(std::process::id()) << 32) | 1)
    }

    pub fn seeded(seed: u64) -> Rng {
        Rng(seed | 1)
    }

    /// Uniform in [0, 1).
    pub fn unit(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn between(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.unit()
    }

    pub fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            let j = (self.unit() * (i + 1) as f64) as usize;
            v.swap(i, j.min(i));
        }
    }
}

impl Default for Rng {
    fn default() -> Self {
        Rng::new()
    }
}

/// Whether `minute` (after local midnight) falls in quiet hours [from, to), which may wrap.
pub fn in_quiet(minute: u32, quiet: Option<(u32, u32)>) -> bool {
    match quiet {
        Some((a, b)) if a <= b => minute >= a && minute < b,
        Some((a, b)) => minute >= a || minute < b,
        None => false,
    }
}

// --- what to visit

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Open it; it ends up read.
    Open,
    /// Kept unread and read up to the newest: only jump to messages already read.
    Jump,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub server: String,
    pub channel: String,
    pub mode: Mode,
    /// The channel's newest message (0: unknown).
    pub last: u64,
    /// The user's read position when the round began.
    pub ack: u64,
    /// How far it is collected.
    pub high: Option<u64>,
}

/// Keeps the messages of captured servers and channels (threads go with their parent),
/// and with `dms` every DM and group DM; with no capture list, keeps everything.
/// Skipped channels are dropped either way.
pub fn captured(st: &State, v: &Visit, messages: &mut Vec<Message>) -> crate::state::Result<()> {
    messages.retain(|m| !is_skipped(v, m));
    if v.capture.is_empty() {
        return Ok(());
    }
    // Some guilds have a channel with the guild's own ID. Equality alone
    // must never grant the DM exception, including on retries.
    let mut confirmed = HashMap::new();
    if v.dms {
        for m in messages.iter().filter(|m| m.chat_id == m.channel_id) {
            if let std::collections::hash_map::Entry::Vacant(e) =
                confirmed.entry(m.channel_id.clone())
            {
                let (guild, _, kind) = st.channel(&m.channel_id)?;
                e.insert(kind == "dm" && guild.is_empty());
            }
        }
    }
    messages.retain(|m| {
        (m.chat_id == m.channel_id && confirmed.get(&m.channel_id) == Some(&true))
            || in_scope(&v.capture, &m.chat_id, &m.channel_id, thread_parent(m))
    });
    Ok(())
}

pub(crate) fn is_skipped(v: &Visit, m: &Message) -> bool {
    skipped(v, &m.channel_id, thread_parent(m))
}

fn thread_parent(m: &Message) -> Option<&str> {
    m.extra.get("thread.parent").and_then(Value::as_str)
}

fn skipped(v: &Visit, channel: &str, parent: Option<&str>) -> bool {
    v.skip
        .iter()
        .any(|c| c == channel || Some(c.as_str()) == parent)
}

fn in_scope(scopes: &[Scope], server: &str, channel: &str, parent: Option<&str>) -> bool {
    scopes.iter().any(|s| {
        s.server == server
            && (s.channels.is_empty()
                || s.channels
                    .iter()
                    .any(|c| c == channel || Some(c.as_str()) == parent))
    })
}

/// Nothing sent before this is worth a visit.
fn oldest(v: &Visit) -> u64 {
    discord::first_id(now_ms() - v.days_back * 86_400_000)
}

/// What a round looks at besides new messages.
#[derive(Clone, Copy, Default)]
pub struct Pass {
    /// Visit every channel, for edits, deletes and reactions.
    pub sweep: bool,
    /// The read positions may be out of date, so plan protected chats as if they were read.
    pub stale: bool,
}

/// The channels to visit this round, in no particular order. `parents` maps each thread
/// to its parent channel ("" when not known); `high` is how far each channel is collected.
///
/// `attempts` is the last DM attempt per channel. Unvisited conversations take priority, then the
/// least recently attempted ones. Activity breaks ties within each round.
pub fn plan(
    v: &Visit,
    states: &[ReadState],
    channels: &[GuildChannel],
    parents: &HashMap<String, String>,
    high: &HashMap<String, u64>,
    pass: Pass,
    attempts: &HashMap<String, i64>,
) -> Vec<Plan> {
    let by_id: HashMap<&str, &ReadState> =
        states.iter().map(|s| (s.channel_id.as_str(), s)).collect();
    let oldest = oldest(v);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut consider = |server: &str, channel: &str, parent: Option<&str>, last: u64| {
        if !in_scope(&v.capture, server, channel, parent)
            || skipped(v, channel, parent)
            || !seen.insert(channel.to_string())
        {
            return;
        }
        let rs = by_id.get(channel);
        let last = rs.map_or(last, |s| s.last.max(last));
        let ack = rs.map(|s| s.ack).unwrap_or(0);
        let due = last > high.get(channel).copied().unwrap_or(0) || pass.sweep;
        if !due || last <= oldest {
            return;
        }
        // A thread whose parent is not known is kept unread if its server keeps any.
        let keep = in_scope(&v.keep_unread, server, channel, parent)
            || (parent == Some("") && v.keep_unread.iter().any(|s| s.server == server));
        if keep && (ack == 0 || (last > ack && !pass.stale)) {
            return;
        }
        let mode = if keep { Mode::Jump } else { Mode::Open };
        out.push(Plan {
            server: server.into(),
            channel: channel.into(),
            mode,
            last,
            ack,
            high: high.get(channel).copied(),
        });
    };
    for c in channels.iter().filter(|c| TEXT_TYPES.contains(&c.kind)) {
        consider(&c.guild_id, &c.id, None, c.last);
    }
    for s in states.iter().filter(|s| s.thread && s.active_thread) {
        let parent = channels
            .iter()
            .find(|c| c.id == s.channel_id && !c.parent_id.is_empty())
            .map(|c| c.parent_id.as_str())
            .or_else(|| parents.get(&s.channel_id).map(String::as_str))
            .unwrap_or("");
        consider(&s.guild_id, &s.channel_id, Some(parent), 0);
    }
    if v.dms {
        let dms = channels.iter().filter(|c| !skipped(v, &c.id, None));
        out.extend(plan_dms(&by_id, dms, high, oldest, pass.stale, attempts));
    }
    out
}

/// DMs with messages past how far they are collected, always kept unread. One with no
/// read state is left alone: where the user has read to is not known.
fn plan_dms<'a>(
    by_id: &HashMap<&str, &ReadState>,
    channels: impl Iterator<Item = &'a GuildChannel>,
    high: &HashMap<String, u64>,
    oldest: u64,
    stale: bool,
    attempts: &HashMap<String, i64>,
) -> Vec<Plan> {
    // Rank before checking read state, checkpoints or rotation. A caught-up
    // or unread chat still occupies its slot, so old history never fills in.
    let mut recent: Vec<_> = channels
        .filter(|c| c.guild_id.is_empty() && DM_TYPES.contains(&c.kind) && !c.request)
        .map(|c| {
            let last = by_id
                .get(c.id.as_str())
                .map_or(c.last, |rs| rs.last.max(c.last));
            (c, last)
        })
        .collect();
    recent.sort_unstable_by_key(|(c, last)| (std::cmp::Reverse(*last), &c.id));
    let mut dms: Vec<Plan> = recent
        .into_iter()
        .take(RECENT_DMS)
        .filter_map(|(c, last)| {
            let rs = by_id.get(c.id.as_str())?;
            if rs.ack == 0 || (last > rs.ack && !stale) {
                return None;
            }
            let high = high.get(&c.id).copied();
            (last > high.unwrap_or(0).max(oldest)).then(|| Plan {
                server: DM_SERVER.into(),
                channel: c.id.clone(),
                mode: Mode::Jump,
                last,
                ack: rs.ack,
                high,
            })
        })
        .collect();
    dms.sort_by_key(|p| {
        (
            attempts.get(&p.channel).copied().unwrap_or_default(),
            std::cmp::Reverse(p.last),
        )
    });
    dms.truncate(MAX_DMS);
    dms
}

/// How far a channel is collected after these pages: from `high`, each page that holds a
/// message at or before it and one after carries it on to its newest. With nothing collected
/// before, start with the oldest message on the available pages.
pub fn advance(high: Option<u64>, pages: &[&Page]) -> Option<u64> {
    let ranges = page_ranges(pages);
    let h = high.or_else(|| ranges.iter().map(|r| r.0).min())?;
    Some(connect(h, ranges).0)
}

fn page_ranges(pages: &[&Page]) -> Vec<(u64, u64)> {
    pages
        .iter()
        .filter_map(|p| Some((*p.ids.iter().min()?, *p.ids.iter().max()?)))
        .collect()
}

// Coalesce only overlapping pages. Consecutive snowflakes alone prove nothing.
fn connect(mut h: u64, mut ranges: Vec<(u64, u64)>) -> (u64, Vec<(u64, u64)>) {
    ranges.sort_unstable();
    let mut gaps: Vec<(u64, u64)> = Vec::new();
    for (lo, hi) in ranges {
        if lo <= h {
            h = h.max(hi);
        } else if let Some(last) = gaps.last_mut()
            && lo <= last.1
        {
            last.1 = last.1.max(hi);
        } else if lo < hi {
            gaps.push((lo, hi));
        }
    }
    (h, gaps)
}

/// A passive delivery proves that one message was sent. Only a complete page
/// can bridge the gap from an earlier message to a later one. A channel without a
/// checkpoint starts at the oldest message sent.
pub fn checkpoint(st: &State, accepted: &[Message], pages: &[Page]) -> crate::state::Result<()> {
    let mut ids: HashMap<&str, (&str, HashSet<u64>)> = HashMap::new();
    for m in accepted {
        if matches!(m.event.as_str(), "message" | "edit")
            && let Some(id) = discord::snowflake(&m.message_id)
        {
            ids.entry(&m.channel_id)
                .or_insert_with(|| (&m.chat_id, HashSet::new()))
                .1
                .insert(id);
        }
    }
    for (channel, (chat, delivered)) in ids {
        if st.history_pending(chat, channel)? {
            continue;
        }
        let high = st.high(channel)?;
        let anchor = match high {
            Some(h) => Some(h),
            None => st
                .archived(chat, channel)?
                .iter()
                .filter(|(_, event)| matches!(event.as_str(), "message" | "edit"))
                .filter_map(|(id, _)| discord::snowflake(id))
                .min(),
        };
        let Some(start) = anchor else { continue };
        let complete: Vec<_> = pages
            .iter()
            .filter(|p| p.channel_id == channel && p.ids.iter().all(|id| delivered.contains(id)))
            .collect();
        confirm(st, channel, start, &complete)?;
    }
    Ok(())
}

/// A cache eviction between staging and delivery cannot erase a witnessed overlap.
pub(crate) fn confirm_pages(st: &State) -> crate::state::Result<()> {
    let pending = st.pending_pages()?;
    let mut groups: HashMap<_, Vec<_>> = HashMap::new();
    for (chat, p) in &pending {
        groups
            .entry((chat.as_str(), p.channel_id.as_str()))
            .or_default()
            .push(p);
    }
    for ((chat, channel), mut pages) in groups {
        if st.history_pending(chat, channel)? {
            continue;
        }
        let ids: HashSet<_> = st
            .archived(chat, channel)?
            .into_iter()
            .filter(|(_, event)| matches!(event.as_str(), "message" | "edit"))
            .filter_map(|(id, _)| discord::snowflake(&id))
            .collect();
        pages.retain(|p| p.ids.iter().all(|id| ids.contains(id)));
        if !pages.is_empty()
            && let Some(start) = st.high(channel)?.or_else(|| ids.iter().copied().min())
        {
            confirm(st, channel, start, &pages)?;
            st.forget_pages(chat, &pages)?;
        }
    }
    Ok(())
}

fn confirm(st: &State, channel: &str, start: u64, complete: &[&Page]) -> crate::state::Result<()> {
    let high = st.high(channel)?;
    // A later scan can supply the missing bridge after the cache has evicted
    // a delivered page. Keep compact ranges, never text or speculative cursors.
    let key = format!("delivered-ranges:{channel}");
    let old: Vec<(u64, u64)> = st
        .mark(&key)?
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let mut ranges = page_ranges(complete);
    ranges.extend_from_slice(&old);
    let (verified, mut disconnected) = connect(start, ranges);
    if Some(verified) != high {
        st.set_high(channel, verified)?;
    }
    // Keep the nearest bridges. Dropping a distant one only requires a refetch.
    disconnected.truncate(64);
    if disconnected != old {
        st.set_mark(&key, &serde_json::to_string(&disconnected).unwrap())?;
    }
    // A deleted anchor can make overlap impossible. Only an accepted page
    // explicitly requested just past the cursor can start a new segment.
    // Never promote this speculative position to the verified checkpoint.
    let cursor = recovery(st, channel, verified)?;
    let target = format!("around={}", cursor.saturating_add(1));
    let seed = complete
        .iter()
        .filter(|p| p.query.split('&').any(|q| q == target))
        .flat_map(|p| p.ids.iter().copied())
        .max()
        .unwrap_or(cursor)
        .max(cursor);
    let next = advance(Some(seed), complete).unwrap_or(seed);
    if next > cursor {
        st.set_mark(
            &format!("recovery:{channel}"),
            &format!("{verified}:{next}"),
        )?;
    }
    Ok(())
}

/// The recovery cursor belongs to one specific gap. A new verified
/// checkpoint invalidates the old cursor even after a process restart.
fn recovery(st: &State, channel: &str, verified: u64) -> crate::state::Result<u64> {
    let cursor = st.mark(&format!("recovery:{channel}"))?.and_then(|s| {
        let (anchor, next) = s.split_once(':')?;
        (anchor.parse::<u64>().ok()? == verified).then_some(next.parse::<u64>().ok()?)
    });
    Ok(cursor.unwrap_or(verified).max(verified))
}

// --- the screen

/// An element of a look: `e12 view "Alex, 11:28" @371,1319 click`.
#[derive(Clone, Debug, PartialEq)]
pub struct Elem {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub x: i64,
    pub y: i64,
}

pub fn elements(view: &str) -> Vec<Elem> {
    view.lines()
        .filter_map(|l| {
            let (id, rest) = l.split_once(' ')?;
            if !id.starts_with('e') {
                return None;
            }
            let (kind, rest) = rest.split_once(' ').unwrap_or((rest, ""));
            let label = rest
                .strip_prefix('"')
                .and_then(|r| r.split_once('"'))
                .map(|(l, _)| l.to_string())
                .unwrap_or_default();
            let at = rest.rsplit_once('@')?.1;
            let at = at.split(' ').next()?;
            let (x, y) = at.split_once(',')?;
            Some(Elem {
                id: id.into(),
                kind: kind.into(),
                label,
                x: x.parse().ok()?,
                y: y.parse().ok()?,
            })
        })
        .collect()
}

/// A new HTTP page need not be the viewport Discord is showing. Match the
/// previous read message and the complete tail in order. If text is missing,
/// repeated or truncated we cannot tell which row to hold.
fn repair_row<'a>(elems: &'a [Elem], page: &Page, ack: u64) -> Option<&'a Elem> {
    let composer = elems.iter().find(|e| e.kind == "edit")?;
    let mut tail: Vec<_> = page
        .ids
        .iter()
        .zip(&page.bodies)
        .filter(|(id, _)| **id >= ack)
        .collect();
    tail.sort_unstable_by_key(|(id, _)| **id);
    if tail.len() < 2 || *tail[0].0 != ack || page.ids.len() != page.bodies.len() {
        return None;
    }
    let mut y = 160;
    let mut first = None;
    for (id, body) in tail {
        if body.trim().is_empty() || page.bodies.iter().filter(|other| *other == body).count() != 1
        {
            return None;
        }
        let mut hits = elems.iter().filter(|e| {
            e.y > 160
                && e.y < composer.y
                && (e.kind == "text" || e.kind == "view")
                && (e.label == *body
                    || (e.kind == "view"
                        && e.label
                            .strip_suffix(body)
                            .is_some_and(|prefix| prefix.ends_with(", "))))
        });
        let row = hits.next()?;
        if hits.next().is_some() || row.y <= y {
            return None;
        }
        y = row.y;
        if *id > ack && first.is_none() {
            first = Some(row);
        }
    }
    first
}

/// A channel that can be written to shows a message box, so a message saying
/// "No Access" there is only a message.
pub fn denied(elems: &[Elem]) -> bool {
    elems.iter().any(|e| e.label == "No Access" && e.y < 240)
        && !elems.iter().any(|e| e.kind == "edit")
}

fn matching_composer(view: &[Elem], name: &str) -> bool {
    let mut edits = view.iter().filter(|e| e.kind == "edit");
    edits.next().is_some_and(|e| e.label == name) && edits.next().is_none()
}

/// Whether a message's long-press menu is open.
fn is_menu(elems: &[Elem]) -> bool {
    elems
        .iter()
        .any(|e| e.label.starts_with("Add Reaction") || e.label == "Copy Text")
}

/// The screen and the shell, as a round uses them.
pub trait Phone {
    fn sh(&mut self, cmd: &str) -> Result<String, String>;
    /// One harness request; its reply.
    fn ui(&mut self, req: Value) -> Result<Value, String>;
    fn pause(&mut self, secs: f64) -> Result<(), String>;
    /// Why the screen is not free to use, if it is not.
    fn busy(&mut self) -> Option<String>;
    /// Only for a dedicated phone in dark mode with no manual light override.
    fn use_timeout_on_usb(&self) -> bool {
        false
    }

    /// Called only after checking the launcher. Forcing sleep here makes the
    /// next wake physically light the panel before the harness can darken it.
    fn finish_screen(&mut self) -> Result<(), String> {
        if self.use_timeout_on_usb()
            && self.sh(r#"test "$(cat /sys/class/power_supply/usb/online)" = 1 && dumpsys -t 2 SurfaceFlinger | grep -E '^[[:space:]]*powerMode='"#)
                .is_ok_and(|modes| modes.trim() == "powerMode=Off")
        {
            return Ok(());
        }
        self.sh("input keyevent KEYCODE_SLEEP").map(|_| ())
    }

    /// Gives the screen back; `clean` when no one else used it meanwhile.
    fn done(&mut self, clean: bool) -> Result<(), String>;
}

/// What a round reads of the app.
pub trait App {
    /// Returns complete pages from the snapshot just staged for delivery, with all those of
    /// `channel` among them.
    fn collect(&mut self, channel: &str) -> Result<Vec<Page>, String>;
    fn store(&mut self) -> Result<(Vec<ReadState>, Vec<GuildChannel>), String>;
    fn state(&self) -> &State;
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub skipped: Option<String>,
    pub visited: usize,
    pub messages: usize,
    pub jumps: usize,
    pub gaps_filled: usize,
    /// Recheck staged overlaps only after the display has been released and delivery finishes.
    pending_gaps: Vec<(String, u64)>,
    pub stalled: usize,
    pub unverified: usize,
    /// Kept-unread channels whose read position is where it was.
    pub verified: usize,
    /// Kept-unread channels read during the round and marked unread again.
    pub repaired: usize,
    /// Kept-unread channels whose read position moved after all.
    pub keep_changed: usize,
    pub aborted: Option<String>,
}

impl Report {
    fn skipped(why: &str) -> Report {
        Report {
            skipped: Some(why.into()),
            ..Report::default()
        }
    }

    fn aborted(why: String) -> Report {
        Report {
            aborted: Some(why),
            ..Report::default()
        }
    }

    fn delivered(&mut self, st: &State) -> Result<(), String> {
        for (channel, target) in self.pending_gaps.drain(..) {
            if st
                .high(&channel)
                .map_err(|e| e.to_string())?
                .is_some_and(|h| h >= target)
            {
                self.gaps_filled += 1;
            } else {
                self.stalled += 1;
            }
        }
        Ok(())
    }

    pub fn incomplete(&self) -> bool {
        self.aborted.is_some() || self.keep_changed > 0 || self.unverified > 0 || self.stalled > 0
    }

    pub fn summary(&self) -> String {
        if let Some(s) = &self.skipped {
            return format!("round skipped: {s}");
        }
        let mut s = format!(
            "round: {} channels visited, {} messages on loaded pages, {} jumps, {} gaps filled, {} kept channels unchanged, {} put back, {} changed",
            self.visited,
            self.messages,
            self.jumps,
            self.gaps_filled,
            self.verified,
            self.repaired,
            self.keep_changed
        );
        if self.unverified > 0 {
            s.push_str(&format!(
                ", {} visits without a fresh page",
                self.unverified
            ));
        }
        if self.stalled > 0 {
            s.push_str(&format!(", {} gaps stalled", self.stalled));
        }
        if let Some(a) = &self.aborted {
            s.push_str(&format!("; stopped early: {a}"));
        }
        s
    }
}

/// The server part of a DM's links.
const DM_SERVER: &str = "@me";

/// A channel's chat id in the archive: its server's, or for a DM its own.
fn chat_of<'a>(server: &'a str, channel: &'a str) -> &'a str {
    if server.is_empty() || server == DM_SERVER {
        channel
    } else {
        server
    }
}

fn link(server: &str, channel: &str, message: Option<u64>) -> String {
    let m = message.map(|m| format!("/{m}")).unwrap_or_default();
    format!("https://discord.com/channels/{server}/{channel}{m}")
}

#[derive(Clone, Copy)]
enum Screen {
    Initial,
    Discord,
    Home,
    Lost,
}

struct Round<'a> {
    screen: Screen,
    /// Start Discord anew first.
    start: bool,
    launcher: String,
    v: &'a Visit,
    phone: &'a mut dyn Phone,
    app: &'a mut dyn App,
    rng: &'a mut Rng,
    log: &'a mut dyn FnMut(&str),
    report: Report,
    /// Message ids on pages loaded this round.
    seen: HashSet<u64>,
    /// Those of the channel being visited.
    here: HashSet<u64>,
    /// Each DM attempted this round gets the same rotation timestamp.
    since: i64,
    /// Only a page received since this channel visit began proves a refresh.
    visit_started: i64,
    /// Kept-unread channels visited.
    keep: Vec<Plan>,
    /// Only an advance observed before leaving a chat is eligible for repair.
    observed: HashMap<String, (u64, u64)>,
}

pub(crate) fn view_of(reply: &Value) -> String {
    reply
        .get("view")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub(crate) fn foreground(view: &str) -> &str {
    view.lines()
        .next()
        .and_then(|l| l.split(',').next())
        .unwrap_or("")
}

impl Round<'_> {
    fn check_visit_time(&mut self) -> Result<(), String> {
        if quiet_now(self.phone, self.v.quiet_hours)? {
            return Err("quiet hours".into());
        }
        Ok(())
    }

    fn open(&mut self, url: &str) -> Result<(), String> {
        // The harness look wakes the phone and checks who owns the screen.
        self.check_screen()?;
        let output = self.phone.sh(&format!(
            "am start -W -a android.intent.action.VIEW -d {url} com.discord"
        ))?;
        if output.lines().any(|l| {
            l.starts_with("Error:") || (l.starts_with("Status:") && l.trim() != "Status: ok")
        }) {
            return Err("Discord did not open the requested link".into());
        }
        self.screen = Screen::Discord;
        let dwell = self.rng.between(3.0, 8.0);
        self.phone.pause(dwell)?;
        self.check_screen().map(|_| ())
    }

    /// Fail closed on an unknown foreground, including during cleanup.
    /// Never navigate or press a key after takeover.
    fn check_screen(&mut self) -> Result<String, String> {
        let expected = std::mem::replace(&mut self.screen, Screen::Lost);
        if matches!(expected, Screen::Lost) {
            return Err("screen ownership lost".into());
        }
        let view = view_of(&self.phone.ui(json!({"cmd": "look"}))?);
        let fg = foreground(&view);
        let package = fg.split_once('/').map(|(p, _)| p).unwrap_or("");
        self.screen = match (expected, package) {
            (Screen::Initial | Screen::Discord, "com.discord") => Screen::Discord,
            (Screen::Initial | Screen::Home, p) if !p.is_empty() && p == self.launcher => {
                Screen::Home
            }
            _ => return Err(format!("{fg} came in front")),
        };
        Ok(view)
    }

    fn look(&mut self) -> Result<Vec<Elem>, String> {
        let view = self.check_screen()?;
        Ok(elements(&view))
    }

    fn background(&mut self) -> Result<(), String> {
        self.check_screen()?;
        if matches!(self.screen, Screen::Discord) {
            self.phone
                .ui(json!({"cmd":"key", "key":"home","no_look":true}))?;
            self.screen = Screen::Home;
            self.phone.pause(1.0)?;
        }
        Ok(())
    }

    /// Only pages from the actual staging snapshot qualify, and only if
    /// they contain the head or answer this jump. A background history
    /// fetch for this same channel is not evidence that a sweep succeeded.
    fn observe(
        &mut self,
        plan: &Plan,
        pages: &[Page],
        target: Option<u64>,
        high: Option<u64>,
    ) -> (Option<u64>, Option<u64>) {
        let around = target.map(|id| format!("around={id}"));
        let mut matched = None;
        let mut complete = Vec::new();
        for page in pages.iter().filter(|p| p.channel_id == plan.channel) {
            complete.push(page);
            if page.received_ms < self.visit_started {
                continue;
            }
            let exact = around
                .as_ref()
                .is_some_and(|a| page.query.split('&').any(|q| q == a));
            let head = page.ids.contains(&plan.last);
            if !head && !(exact && target != Some(plan.last)) {
                continue;
            }
            self.seen.extend(&page.ids);
            self.here.extend(&page.ids);
            if exact {
                matched = matched.max(page.ids.iter().copied().max());
            }
        }
        // A disconnected segment may direct the next jump, never the acknowledged checkpoint.
        let overlap = advance(high, &complete);
        (overlap, matched)
    }

    fn read_state_matches(&mut self, p: &Plan) -> Result<bool, String> {
        let (states, channels) = self.app.store()?;
        let fresh = states.iter().find(|s| s.channel_id == p.channel);
        let channel = channels.iter().find(|c| c.id == p.channel);
        if p.server == DM_SERVER && channel.is_none_or(|c| c.request) {
            return Ok(false);
        }
        let last = channel.map_or(0, |c| c.last);
        Ok(fresh.is_some_and(|s| s.ack == p.ack && s.last.max(last) == p.last))
    }

    /// Jumps from `high` towards `last`, collecting after each and saving how far it got.
    fn chain(&mut self, plan: &Plan, mut high: Option<u64>) -> Result<(), String> {
        let gap = high.is_some_and(|h| h < plan.last);
        let position = |st: &State, high: Option<u64>| {
            high.map(|h| recovery(st, &plan.channel, h))
                .transpose()
                .map_err(|e| e.to_string())
        };
        let mut cursor = position(self.app.state(), high)?;
        // Once the separate segment is caught up, a sweep retries the gap.
        if cursor.is_some_and(|c| c >= plan.last) {
            cursor = high;
        }
        let mut jumps = 0;
        let mut stalled = false;
        while jumps < MAX_JUMPS {
            // Just past the newest message collected: the app has not loaded that, so it
            // fetches the messages around it (a jump to a loaded message fetches nothing).
            let target = match cursor {
                Some(h) if h >= plan.last => break,
                Some(h) => h + 1,
                None => plan.last,
            };
            // Kept unread and read: never jump past what the user has read.
            if plan.mode == Mode::Jump
                && (target > plan.ack || (jumps > 0 && !self.read_state_matches(plan)?))
            {
                break;
            }
            self.check_visit_time()?;
            self.visit_started = now_ms();
            self.open(&link(&plan.server, &plan.channel, Some(target)))?;
            jumps += 1;
            self.report.jumps += 1;
            let pages = self.app.collect(&plan.channel)?;
            let (h, matched) = self.observe(plan, &pages, Some(target), high);
            let next = position(self.app.state(), h)?.max(matched).max(cursor);
            if h == high && !stalled {
                self.report.stalled += 1;
                stalled = true;
                (self.log)(&format!(
                    "{}: gap did not advance at {target}, retaining checkpoint",
                    plan.channel
                ));
            }
            if next == cursor {
                break;
            }
            high = h;
            cursor = next;
        }
        if gap && high.is_some_and(|h| h >= plan.last) {
            if self
                .app
                .state()
                .high(&plan.channel)
                .map_err(|e| e.to_string())?
                .is_some_and(|h| h >= plan.last)
            {
                self.report.gaps_filled += 1;
            } else {
                self.report
                    .pending_gaps
                    .push((plan.channel.clone(), plan.last));
            }
        }
        Ok(())
    }

    /// Long-presses a message and taps Mark Unread; None when no message menu opened.
    fn press_mark_unread(
        &mut self,
        plan: &Plan,
        t: &Elem,
        tail: Option<&Page>,
    ) -> Result<Option<bool>, String> {
        // A successful Android intent can leave the previous channel visible.
        // Recheck a unique destination and the row immediately before the hold.
        let Some(composer) = self
            .app
            .state()
            .unique_composer(&plan.channel)
            .map_err(|e| e.to_string())?
        else {
            return Ok(Some(false));
        };
        let view = self.look()?;
        if !matching_composer(&view, &composer)
            || tail.is_some_and(|page| repair_row(&view, page, plan.ack) != Some(t))
            || !view
                .iter()
                .any(|e| e.kind == t.kind && e.label == t.label && e.x == t.x && e.y == t.y)
        {
            return Ok(Some(false));
        }
        self.phone.ui(json!({"cmd": "swipe", "from_x": t.x, "from_y": t.y, "to_x": t.x, "to_y": t.y, "ms": 800}))?;
        let mut menu = self.look()?;
        if !is_menu(&menu) {
            return Ok(None);
        }
        if !menu.iter().any(|e| e.label == MARK_UNREAD) {
            self.phone.ui(
                json!({"cmd": "swipe", "from_x": 371, "from_y": 1300, "to_x": 371, "to_y": 500}),
            )?;
            menu = self.look()?;
        }
        if let Some(b) = menu
            .iter()
            .find(|e| e.label == MARK_UNREAD && e.kind == "button")
        {
            self.phone.ui(json!({"cmd": "tap", "element": b.id}))?;
            return Ok(Some(true));
        }
        // Close the menu; a back with no menu open would leave the channel.
        if is_menu(&menu) {
            self.phone
                .ui(json!({"cmd": "key", "key": "back", "no_look": true}))?;
        }
        Ok(Some(false))
    }

    /// Marks a kept channel unread again after messages that came while it was on screen
    /// were read. Require both archive evidence and a matching visible tail.
    fn put_back(&mut self, plan: &Plan, last: u64) -> Result<bool, String> {
        self.app.collect(&plan.channel)?;
        let (states, channels) = self.app.store()?;
        let fresh = states.iter().find(|s| s.channel_id == plan.channel);
        if !fresh.is_some_and(|s| {
            self.observed.get(&plan.channel) == Some(&(s.ack, s.last))
                && s.last == last
                && s.ack >= last
        }) || channels
            .iter()
            .any(|c| c.id == plan.channel && (c.last > last || c.request))
        {
            return Ok(false);
        }
        let mut ids = HashSet::new();
        let mut deleted = HashSet::new();
        let archived = self
            .app
            .state()
            .known_discord(chat_of(&plan.server, &plan.channel), &plan.channel)
            .map_err(|e| e.to_string())?;
        for (m, event) in archived {
            if let Some(id) = discord::snowflake(&m) {
                if event == "delete" {
                    deleted.insert(id);
                } else if matches!(event.as_str(), "message" | "edit") {
                    ids.insert(id);
                }
            }
        }
        let n = ids
            .difference(&deleted)
            .filter(|i| **i > plan.ack && **i <= last)
            .count();
        if n == 0 || !ids.contains(&last) || deleted.contains(&last) {
            return Ok(false);
        }
        let since = now_ms();
        self.open(&link(&plan.server, &plan.channel, None))?;
        let pages = self.app.collect(&plan.channel)?;
        // Count the rows only on a fresh tail spanning the original read
        // position and the observed arrival, with no intervening new head.
        let Some(page) = pages.iter().rev().find(|p| {
            p.channel_id == plan.channel
                && p.received_ms >= since
                && p.ids.contains(&plan.ack)
                && p.ids.iter().copied().max() == Some(last)
        }) else {
            return Ok(false);
        };
        if page.ids.iter().filter(|id| **id > plan.ack).count() != n
            || !page
                .ids
                .iter()
                .filter(|id| **id > plan.ack)
                .all(|id| ids.contains(id) && !deleted.contains(id))
        {
            return Ok(false);
        }
        let (states, channels) = self.app.store()?;
        if !states
            .iter()
            .any(|s| s.channel_id == plan.channel && s.ack == last && s.last == last)
            || channels
                .iter()
                .any(|c| c.id == plan.channel && (c.request || c.last > last))
        {
            return Ok(false);
        }
        let elems = self.look()?;
        let Some(t) = repair_row(&elems, page, plan.ack) else {
            return Ok(false);
        };
        Ok(self.press_mark_unread(plan, t, Some(page))? == Some(true))
    }

    fn visit(&mut self, plan: &Plan, high: Option<u64>, startup: &[Page]) -> Result<(), String> {
        self.here.clear();
        self.visit_started = now_ms();
        // Give up what is too old to fetch, or the checkpoint would wait for it.
        let st = self.app.state();
        if let Some(h) = high
            && st.high(&plan.channel).map_err(|e| e.to_string())? < Some(h)
        {
            st.set_high(&plan.channel, h).map_err(|e| e.to_string())?;
        }
        match plan.mode {
            Mode::Jump if high.is_some_and(|h| h >= plan.last) => {
                // A sweep: load the newest messages again, all read already.
                self.open(&link(&plan.server, &plan.channel, Some(plan.last)))?;
                let pages = self.app.collect(&plan.channel)?;
                self.observe(plan, &pages, Some(plan.last), high);
                self.report.jumps += 1;
            }
            Mode::Jump => {
                self.chain(plan, high)?;
            }
            Mode::Open => {
                let reached = if startup
                    .iter()
                    .any(|p| p.channel_id == plan.channel && p.ids.contains(&plan.last))
                {
                    self.visit_started = self.since;
                    self.observe(plan, startup, None, high).0
                } else {
                    self.open(&link(&plan.server, &plan.channel, None))?;
                    let pages = self.app.collect(&plan.channel)?;
                    self.observe(plan, &pages, None, high).0
                };
                if reached.is_some_and(|h| h < plan.last) {
                    self.chain(plan, reached)?;
                }
            }
        }
        if self.here.is_empty() && denied(&self.look()?) {
            deny(self.app.state(), &plan.channel)?;
            (self.log)(&format!(
                "{}: no access, not opened again for hours",
                plan.channel
            ));
        } else if self.here.is_empty() {
            self.report.unverified += 1;
            (self.log)(&format!(
                "{}: no matching fresh page for head {}, leaving visit due",
                plan.channel, plan.last
            ));
        } else {
            self.report.visited += 1;
        }
        Ok(())
    }
}

/// The mark's time, when that is within the last sweep interval. The clock can jump.
fn recent(st: &State, mark: &str) -> Result<Option<i64>, String> {
    let at = st.time(mark).map_err(|e| e.to_string())?;
    Ok(at.filter(|at| (0..SWEEP_SECS).contains(&(crate::state::now() - at))))
}

fn deny(st: &State, channel: &str) -> Result<(), String> {
    let now = crate::state::now().to_string();
    st.set_mark(&format!("denied:{channel}"), &now)
        .map_err(|e| e.to_string())
}

/// Minutes after local midnight, by the phone's clock and zone.
pub(crate) fn local_minute(phone: &mut dyn Phone) -> Option<u32> {
    let s = phone.sh("date +%H%M").ok()?;
    let digits = s.trim();
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u32 = digits.parse().ok()?;
    (n / 100 < 24 && n % 100 < 60).then_some(n / 100 * 60 + n % 100)
}

fn quiet_now(phone: &mut dyn Phone, quiet: Option<(u32, u32)>) -> Result<bool, String> {
    if quiet.is_none() {
        return Ok(false);
    }
    let minute = local_minute(phone).ok_or("phone clock unavailable")?;
    Ok(in_quiet(minute, quiet))
}

/// Membership in the guild channel list doesn't prove read access. Prefer a
/// checkpoint in a channel we already read. A new install can bootstrap from
/// a known last message. Never choose a directory-only entry at random.
pub fn home(
    v: &Visit,
    channels: &[GuildChannel],
    states: &[ReadState],
    st: &State,
    rng: &mut Rng,
) -> Result<Option<(String, String)>, String> {
    let reads: HashMap<_, _> = states.iter().map(|r| (r.channel_id.as_str(), r)).collect();
    let mut choices = Vec::new();
    for c in channels.iter().filter(|c| {
        TEXT_TYPES.contains(&c.kind)
            && !c.guild_id.is_empty()
            && !c.request
            && v.home.as_ref().is_none_or(|h| h == &c.id)
            && in_scope(&v.capture, &c.guild_id, &c.id, None)
            && !skipped(v, &c.id, None)
            && !in_scope(&v.keep_unread, &c.guild_id, &c.id, None)
    }) {
        let seen = reads.get(c.id.as_str());
        let last = c.last.max(seen.map_or(0, |r| r.last));
        if v.home.is_none() && last == 0 {
            continue;
        }
        if recent(st, &format!("denied:{}", c.id))?.is_some() {
            continue;
        }
        let verified = st.high(&c.id).map_err(|e| e.to_string())?.is_some();
        let read = seen.is_some_and(|r| r.ack > 0 && r.ack >= last);
        choices.push(((verified, read), c));
    }
    let Some(best) = choices.iter().map(|(score, _)| *score).max() else {
        return Ok(None);
    };
    choices.retain(|(score, _)| *score == best);
    let c = choices[(rng.unit() * choices.len() as f64) as usize % choices.len()].1;
    Ok(Some((c.guild_id.clone(), c.id.clone())))
}

/// One round. `sweep` visits every channel, new messages or not.
pub fn round(
    v: &Visit,
    phone: &mut dyn Phone,
    app: &mut dyn App,
    rng: &mut Rng,
    sweep: bool,
    log: &mut dyn FnMut(&str),
) -> Report {
    match quiet_now(phone, v.quiet_hours) {
        Ok(false) => {}
        Ok(true) => return Report::skipped("quiet hours"),
        Err(e) => return Report::aborted(e),
    }
    // Read positions are only sure to be true after a restart. Messages that come while
    // Discord starts can be lost, so not every round does it.
    let refreshed = app
        .state()
        .time("visit-read-sync")
        .ok()
        .flatten()
        .unwrap_or(0);
    let stale = v.restart && !(0..3600).contains(&(crate::state::now() - refreshed));
    // A Discord that is not running learns of nothing, so its store proves nothing. After
    // a reboot nobody else starts it.
    let stopped = match stopped(v, phone) {
        Ok(stopped) => stopped,
        Err(e) => return Report::aborted(e),
    };
    match make_plans(v, app, Pass { sweep, stale }) {
        Ok(p) if !p.is_empty() => {}
        Ok(_) if stopped => log("Discord is not running, starting it"),
        Ok(_) => return Report::skipped("nothing new"),
        Err(e) => return Report::aborted(e),
    }
    let start = stale || stopped;
    if start {
        let home = app
            .store()
            .and_then(|(states, channels)| home(v, &channels, &states, app.state(), rng));
        match home {
            Ok(Some(_)) => {}
            Ok(None) => return Report::skipped("no channel to start Discord in"),
            Err(e) => return Report::aborted(e),
        }
    }
    if let Some(why) = phone.busy() {
        return Report::skipped(&why);
    }
    let launcher = launcher(|cmd| phone.sh(cmd)).unwrap_or_default();
    let mut r = Round {
        screen: Screen::Initial,
        start,
        launcher,
        v,
        phone,
        app,
        rng,
        log,
        report: Report::default(),
        seen: HashSet::new(),
        here: HashSet::new(),
        since: now_ms(),
        visit_started: 0,
        keep: Vec::new(),
        observed: HashMap::new(),
    };
    if let Err(e) = run(&mut r, sweep) {
        r.report.aborted = Some(e);
    }
    if !matches!(r.screen, Screen::Lost)
        && let Err(e) = finish(&mut r)
    {
        r.report.aborted.get_or_insert(e);
    }
    if let Err(e) = r
        .phone
        .done(r.report.aborted.is_none() && !matches!(r.screen, Screen::Lost))
    {
        r.report.aborted.get_or_insert(e);
    }
    r.report.messages = r.seen.len();
    r.report
}

fn finish(r: &mut Round) -> Result<(), String> {
    // Discord writes read states when it goes to the background.
    r.background()?;
    if !r.keep.is_empty() {
        r.phone.pause(5.0)?;
        let keep = r.keep.clone();
        let mut moved = verify(r, &keep);
        if !moved.is_empty() {
            for (p, last) in &moved {
                match r.put_back(p, *last) {
                    Ok(true) => {}
                    Ok(false) => (r.log)(&format!("{}: could not mark unread again", p.channel)),
                    Err(e) => {
                        (r.log)(&format!("{}: could not mark unread again: {e}", p.channel));
                        break;
                    }
                }
            }
            r.background()?;
            r.phone.pause(5.0)?;
            let again: Vec<Plan> = moved.iter().map(|(p, _)| p.clone()).collect();
            let before = r.report.verified;
            moved = verify(r, &again);
            r.report.repaired = r.report.verified - before;
        }
        r.report.keep_changed += moved.len();
    }
    r.check_screen()?;
    r.phone.finish_screen()
}

/// The channels due, from the app's read states and how far each is collected.
fn make_plans(v: &Visit, app: &mut dyn App, pass: Pass) -> Result<Vec<Plan>, String> {
    let (states, channels) = app.store()?;
    let st = app.state();
    let mut parents = HashMap::new();
    let mut high = HashMap::new();
    for s in &states {
        if s.thread {
            let p = st
                .thread_parent(&s.channel_id)
                .ok()
                .flatten()
                .unwrap_or_default();
            parents.insert(s.channel_id.clone(), p);
        }
    }
    // What waits for the receiver was seen. A channel is not opened again for it.
    let waiting = st.pending_pages().map_err(|e| e.to_string())?;
    for id in channels
        .iter()
        .map(|c| &c.id)
        .chain(states.iter().map(|s| &s.channel_id))
    {
        let mut seen = st.high(id).map_err(|e| e.to_string())?;
        if !pass.sweep
            && let Some(h) = seen
        {
            seen = Some(recovery(st, id, h).map_err(|e| e.to_string())?);
        }
        let pages: Vec<_> = waiting
            .iter()
            .map(|(_, p)| p)
            .filter(|p| p.channel_id == *id)
            .collect();
        seen = advance(seen, &pages);
        if let Some(h) = seen {
            high.insert(id.clone(), h);
        }
    }
    let mut attempts = HashMap::new();
    if v.dms {
        for c in channels
            .iter()
            .filter(|c| DM_TYPES.contains(&c.kind) && !c.request)
        {
            if let Some(at) = st
                .time(&format!("dm-attempt:{}", c.id))
                .map_err(|e| e.to_string())?
            {
                attempts.insert(c.id.clone(), at);
            }
        }
    }
    let mut plans = Vec::new();
    let oldest = oldest(v);
    // A partial sweep retries only the missing channels next round. Do
    // not delay new activity or let a failed sweep block refresh forever.
    let last_sweep = st
        .time("visit-sweep")
        .map_err(|e| e.to_string())?
        .unwrap_or(0);
    for mut plan in plan(v, &states, &channels, &parents, &high, pass, &attempts) {
        // Filter caught-up DMs before the per-round cap, but only report
        // the verified checkpoint to the visitor.
        plan.high = st.high(&plan.channel).map_err(|e| e.to_string())?;
        plan.high = plan.high.map(|h| h.max(oldest));
        if recent(st, &format!("denied:{}", plan.channel))?.is_some() {
            continue;
        }
        // What waits for the receiver was loaded lately, and is swept once delivered.
        let waiting = plan.high < high.get(&plan.channel).copied();
        if pass.sweep
            && high.get(&plan.channel).is_some_and(|h| *h >= plan.last)
            && (waiting
                || recent(st, &format!("refreshed:{}", plan.channel))?
                    .is_some_and(|t| t > last_sweep))
        {
            continue;
        }
        plans.push(plan);
    }
    Ok(plans)
}

// Only split discretionary pauses. Page loads, sync and unread repair need
// their full waits even when another session requests the screen.
fn idle(phone: &mut dyn Phone, mut seconds: f64) -> Result<(), String> {
    loop {
        if let Some(why) = phone.busy() {
            return Err(why);
        }
        if seconds <= 0.0 {
            return Ok(());
        }
        let step = seconds.min(1.0);
        phone.pause(step)?;
        seconds -= step;
    }
}

/// Whether Discord may be started and is not running.
fn stopped(v: &Visit, phone: &mut dyn Phone) -> Result<bool, String> {
    Ok(v.restart && phone.sh("pidof com.discord || true")?.trim().is_empty())
}

fn run(r: &mut Round, sweep: bool) -> Result<(), String> {
    r.check_screen()?;
    let (states, channels) = r.app.store()?;
    let home = home(r.v, &channels, &states, r.app.state(), r.rng)?;
    let mut startup_at = None;
    if r.start {
        let Some((g, c)) = &home else {
            return Err("no channel to start Discord in".into());
        };
        r.check_visit_time()?;
        r.check_screen()?;
        r.phone.sh("am force-stop com.discord")?;
        r.screen = Screen::Initial;
        let p = r.rng.between(1.0, 3.0);
        r.phone.pause(p)?;
        startup_at = Some(now_ms());
        r.open(&link(g, c, None))?;
        let p = r.rng.between(22.0, 30.0); // read states are true about 25 s after a start
        r.phone.pause(p)?;
        // Check only after Discord has synced. A loading placeholder at
        // startup is not sufficient evidence that the channel is denied.
        if denied(&elements(&r.check_screen()?)) {
            deny(r.app.state(), c)?;
            return Err(
                "Discord reported No Access after sync, deferring this startup channel".into(),
            );
        }
        r.app
            .state()
            .set_mark("visit-read-sync", &crate::state::now().to_string())
            .map_err(|e| e.to_string())?;
    }
    let mut startup = r.app.collect(home.as_ref().map_or("", |(_, id)| id))?;
    startup.retain(|p| {
        startup_at.is_some_and(|at| p.received_ms >= at)
            && home.as_ref().is_some_and(|(_, id)| id == &p.channel_id)
    });
    let pass = Pass {
        sweep,
        stale: false,
    };
    let mut plans = make_plans(r.v, r.app, pass)?;
    r.rng.shuffle(&mut plans);
    (r.log)(&format!(
        "round: {} channels to visit ({} jump only){}",
        plans.len(),
        plans.iter().filter(|p| p.mode == Mode::Jump).count(),
        if sweep { ", sweeping" } else { "" }
    ));
    for (i, p) in plans.iter().enumerate() {
        let wait = if i == 0 {
            r.rng.between(2.0, 6.0)
        } else {
            r.rng.between(4.0, 12.0)
        };
        idle(r.phone, wait)?;
        // A long round can cross into quiet hours. Finish any unread repair
        // and cleanup, but do not start another channel.
        r.check_visit_time()?;
        r.check_screen()?;
        // A round can take minutes. Never act on a stale read position.
        if p.mode != Mode::Open && !r.read_state_matches(p)? {
            r.report.unverified += 1;
            (r.log)("read state changed before visit, deferring");
            continue;
        }
        if p.server == DM_SERVER {
            r.app
                .state()
                .set_mark(&format!("dm-attempt:{}", p.channel), &r.since.to_string())
                .map_err(|e| e.to_string())?;
        }
        let result = r.visit(p, p.high, &startup);
        if p.mode != Mode::Open {
            r.keep.push(p.clone());
            if result.is_ok() && !r.here.is_empty() {
                let (states, _) = r.app.store()?;
                if let Some(s) = states
                    .iter()
                    .find(|s| s.channel_id == p.channel && s.ack > p.ack && s.ack >= s.last)
                    && let Some(name) = r
                        .app
                        .state()
                        .unique_composer(&p.channel)
                        .map_err(|e| e.to_string())?
                    && matching_composer(&r.look()?, &name)
                {
                    r.observed.insert(p.channel.clone(), (s.ack, s.last));
                }
            }
        }
        result?;
        if sweep && r.here.contains(&p.last) {
            r.app
                .state()
                .set_mark(
                    &format!("refreshed:{}", p.channel),
                    &crate::state::now().to_string(),
                )
                .map_err(|e| e.to_string())?;
        }
        // Messages coming into a kept channel left on screen would be read.
        if p.mode != Mode::Open
            && let Some((g, c)) = &home
        {
            r.open(&link(g, c, None))?;
        }
    }
    if let Some((g, c)) = &home
        && plans
            .last()
            .is_some_and(|p| p.mode == Mode::Open && &p.channel != c)
    {
        idle(r.phone, r.rng.between(4.0, 12.0))?;
        r.open(&link(g, c, None))?;
    }
    Ok(())
}

/// Counts the kept-unread channels whose read position is where it was; those read
/// further, with their newest message.
fn verify(r: &mut Round, keep: &[Plan]) -> Vec<(Plan, u64)> {
    let after = match r.app.store() {
        Ok((after, _)) => after,
        Err(e) => {
            (r.log)(&format!("read states after the round: {e}"));
            r.report.aborted = Some("could not verify read positions".into());
            return vec![];
        }
    };
    let now: HashMap<&str, (u64, u64)> = after
        .iter()
        .map(|s| (s.channel_id.as_str(), (s.ack, s.last)))
        .collect();
    let mut moved = vec![];
    for p in keep {
        match now.get(p.channel.as_str()) {
            Some((ack, _)) if *ack == p.ack => r.report.verified += 1,
            Some((ack, last)) if *ack > p.ack => {
                (r.log)(&format!("{}: read position moved", p.channel));
                if r.observed.get(&p.channel) == Some(&(*ack, *last)) {
                    moved.push((p.clone(), *last));
                } else {
                    // It may be a legitimate read on another device. Never rewind it.
                    (r.log)("read position changed outside the observed visit, leaving it alone");
                    r.report.keep_changed += 1;
                }
            }
            _ => {
                (r.log)(&format!("{}: read position moved back", p.channel));
                r.report.keep_changed += 1;
            }
        }
    }
    moved
}

// --- the real phone

/// The package of the phone's home screen.
pub(crate) fn launcher(
    read: impl FnOnce(&str) -> Result<String, String>,
) -> Result<String, String> {
    let home = read(
        "cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.HOME",
    )?;
    let package = home.lines().last().and_then(|l| l.split_once('/'));
    package
        .map(|(p, _)| p.to_owned())
        .filter(|p| !p.is_empty())
        .ok_or_else(|| "unknown launcher".into())
}

/// The parent owns the lock across all shell commands, harness calls, waits and cleanup.
/// The private harness has no lock policy of its own.
#[derive(Clone, Copy)]
pub enum Visitor {
    Discord,
    Telegram,
    Signal,
}

impl Visitor {
    fn accepts_foreground(
        self,
        mut read: impl FnMut(&str) -> Result<String, String>,
    ) -> Result<bool, String> {
        let home = launcher(&mut read)?;
        let top = read(
            "dumpsys activity activities | grep -E 'topResumedActivity=|mResumedActivity:|topActivity=|Hist #|mLastPausedActivity:' | head -n 1",
        )?;
        let package = top
            .split_once(" u0 ")
            .and_then(|(_, task)| task.split_once('/'))
            .map(|p| p.0);
        Ok(package.is_some()
            && (package == Some(&home)
                || matches!(
                    (self, package),
                    (Visitor::Telegram, Some("org.telegram.messenger"))
                        | (Visitor::Discord, Some("com.discord"))
                )))
    }

    fn name(self) -> &'static str {
        match self {
            Self::Discord => "Discord",
            Self::Telegram => "Telegram",
            Self::Signal => "Signal",
        }
    }
}

pub struct Device {
    harness: PathBuf,
    timeout_light: Option<PathBuf>,
    session: PathBuf,
    policy: String,
    intent: PathBuf,
    visitor: Visitor,
    guard: Option<crate::visit_guard::Guard>,
    status: PathBuf,
    blocked: bool,
    revoked: bool,
    screen_file: std::fs::File,
}

fn exclusive(path: &Path) -> Result<std::fs::File, String> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.try_lock()
        .map_err(|e| format!("screen is busy ({e})"))?;
    Ok(file)
}

// Opt in by provisioning the marker. Only the device guard takes it
// exclusively. A successful shared lock means the permit has been revoked.
fn screen_permitted(path: &Path) -> bool {
    match std::fs::File::open(path) {
        Ok(file) => matches!(
            file.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        ),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

pub fn screen_lock(cfg: &Config) -> Result<std::fs::File, String> {
    let screen = cfg.screen.as_ref().ok_or("active visits need [screen]")?;
    let path = cfg.phone_path(&screen.lock_file.to_string_lossy());
    // A paused guard also holds the intent lock. Name the real cause.
    if !screen_permitted(&path.with_added_extension("guard")) {
        return Err("screen is busy (device guard)".into());
    }
    let gate = exclusive(&path.with_added_extension("intent"))?;
    if !screen_permitted(&path.with_added_extension("guard")) {
        return Err("screen is busy (device guard)".into());
    }
    let lock = exclusive(&path);
    let _ = gate.unlock();
    lock
}

impl Device {
    pub fn from_config(cfg: &Config, visitor: Visitor) -> Result<Self, String> {
        Self::open_if_available(cfg, visitor, || {
            if !cfg!(target_os = "android") {
                return Ok(true);
            }
            // Read-only scheduling hint. A refused visit must not look like
            // a screen session and restart the device guard's idle timer.
            let screen = cfg.screen.as_ref().ok_or("active visits need [screen]")?;
            let marker = cfg
                .phone_path(&screen.lock_file.to_string_lossy())
                .with_added_extension("guard");
            visitor.accepts_foreground(|cmd| {
                if !screen_permitted(&marker) {
                    return Err("screen is busy (device guard)".into());
                }
                let mut probe = Command::new("/system/bin/sh");
                probe.stdin(std::process::Stdio::null()).args(["-c", cmd]);
                let (status, out) = crate::visit_guard::shell(probe, Duration::from_secs(3))
                    .map_err(|e| e.to_string())?;
                if !status.success() {
                    return Err("foreground probe failed".into());
                }
                Ok(String::from_utf8_lossy(&out).into_owned())
            })
        })
    }

    fn open_if_available(
        cfg: &Config,
        visitor: Visitor,
        probe: impl FnOnce() -> Result<bool, String>,
    ) -> Result<Self, String> {
        let screen = cfg.screen.as_ref().ok_or("active visits need [screen]")?;
        let status = cfg.state_dir.join(format!("visit-{}", visitor.name()));
        if !probe().inspect_err(|_| {
            let _ = std::fs::write(&status, "busy");
        })? {
            let _ = std::fs::write(&status, "foreground");
            return Err("another app is in front, return to Home".into());
        }
        // Admission still requires a fresh permit, the lease, and the
        // original under-lease preflight before the first UI request.
        let lock = screen_lock(cfg).inspect_err(|_| {
            let _ = std::fs::write(&status, "busy");
        })?;
        let mut policy = screen.policy.clone();
        policy["no_browser"] = json!(true);
        // All visitors share one watch PID. Publish just the current platform for the
        // dashboard. The kernel lock is authoritative even after an abrupt shutdown.
        let _ = lock.set_modified(SystemTime::now());
        let tmp = cfg.state_dir.join("screen-owner.tmp");
        if std::fs::write(&tmp, format!("{} {}\n", std::process::id(), visitor.name())).is_ok() {
            let _ = std::fs::rename(tmp, cfg.state_dir.join("screen-owner"));
        }
        Ok(Self {
            harness: cfg.phone_path(&screen.harness.to_string_lossy()),
            timeout_light: policy["light"]
                .as_str()
                .filter(|path| {
                    screen.use_timeout_on_usb
                        && policy["dark"] == true
                        && Path::new(path).is_absolute()
                })
                .map(|path| cfg.phone_path(path)),
            session: cfg.state_dir.join("android"),
            intent: cfg
                .phone_path(&screen.lock_file.to_string_lossy())
                .with_added_extension("intent"),
            policy: policy.to_string(),
            visitor,
            status,
            guard: None,
            blocked: false,
            revoked: false,
            screen_file: lock,
        })
    }
}

impl Device {
    pub(crate) fn blocked(&self) -> bool {
        self.blocked
    }

    pub(crate) fn note(&self, status: &str) {
        let _ = std::fs::write(&self.status, status);
    }

    /// Publish the same result for scheduled and manual rounds. Preserve
    /// foreground refusals and the UI guard's own cleanup result.
    fn note_discord(&self, report: &Report) {
        if self.blocked() {
            return;
        }
        if report.keep_changed > 0 {
            self.note("read-changed");
        } else if report.aborted.is_some() {
            self.note("failed");
        } else if report.unverified > 0 || report.stalled > 0 {
            self.note("partial");
        } else if let Some(s) = &report.skipped {
            self.note(if s.contains("quiet") { "quiet" } else { "idle" });
        }
    }

    /// Network delivery never holds the screen. Preserve any failure from cleanup
    /// and avoid overwriting a newer visit's status while finishing an upload.
    pub fn finish_discord(self, files: &Files, report: &mut Report) -> Result<(), String> {
        self.note_discord(report);
        let path = self.status.clone();
        let update = !self.blocked()
            && !report.incomplete()
            && report.skipped.is_none()
            && std::fs::read_to_string(&path).is_ok_and(|s| s == "ok");
        if update {
            self.note("pending");
        }
        let stamp = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        drop(self);
        let result = deliver(files.cfg, "discord").and_then(|()| report.delivered(&files.st));
        if update
            && stamp.is_some()
            && stamp == std::fs::metadata(&path).and_then(|m| m.modified()).ok()
        {
            let status = if result.is_err() {
                "pending"
            } else if report.incomplete() {
                "partial"
            } else {
                "ok"
            };
            let _ = std::fs::write(path, status);
        }
        result
    }

    fn check_permit(&mut self) -> Result<(), String> {
        if self.revoked || !screen_permitted(&self.intent.with_extension("guard")) {
            self.revoked = true;
            self.blocked = true;
            self.note("busy");
            return Err("screen is busy (device guard)".into());
        }
        Ok(())
    }

    // Read the top task without connecting UiAutomation, waking or changing the panel.
    // The per-step UI checks still catch a foreground change after this read.
    fn preflight(&mut self) -> Result<(), String> {
        if !self.visitor.accepts_foreground(|cmd| self.sh(cmd))? {
            self.blocked = true;
            let _ = std::fs::write(&self.status, "foreground");
            return Err("another app is in front, return to Home".into());
        }
        let _ = std::fs::write(&self.status, "active");
        Ok(())
    }
}
impl Drop for Device {
    fn drop(&mut self) {
        let _ = self.done(false);
        // All guarded work has ended. A concurrent fork can still have a
        // transient copy of our descriptor until exec closes it.
        let _ = self.screen_file.unlock();
    }
}

impl Phone for Device {
    fn sh(&mut self, cmd: &str) -> Result<String, String> {
        self.check_permit()?;
        let mut command = Command::new("/system/bin/sh");
        command
            .stdin(self.screen_file.try_clone().map_err(|e| e.to_string())?)
            // Android cmd forwards stdio to Binder, which rejects a private lock file.
            .args(["-c", &format!("exec 3<&0; exec </dev/null; {cmd}")]);
        let (status, out) = crate::visit_guard::shell(command, Duration::from_secs(20))
            .map_err(|e| format!("screen command: {e}"))?;
        if !status.success() {
            return Err(format!("{cmd}: exit {status}"));
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn ui(&mut self, req: Value) -> Result<Value, String> {
        if self.guard.is_none() {
            self.preflight()?;
            self.check_permit()?;
            self.guard = Some(
                crate::visit_guard::Guard::start(
                    &self.screen_file,
                    &self.harness,
                    &self.session,
                    &self.policy,
                )
                .map_err(|e| e.to_string())?,
            );
        }
        self.check_permit()?;
        let reply = self
            .guard
            .as_mut()
            .ok_or("missing UI session")?
            .request(&req)
            .map_err(|e| e.to_string())?;
        let code = reply.get("code").and_then(Value::as_i64).unwrap_or(1);
        if code == 1 || code == 64 {
            return Err(format!("harness: {}", reply["stopped"]["detail"]));
        }
        Ok(reply)
    }

    fn pause(&mut self, secs: f64) -> Result<(), String> {
        // A physical takeover must also interrupt a long startup sync.
        let until = std::time::Instant::now() + Duration::from_secs_f64(secs.max(0.0));
        loop {
            self.check_permit()?;
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(250)));
        }
    }

    fn busy(&mut self) -> Option<String> {
        if let Err(reason) = self.check_permit() {
            return Some(reason);
        }
        exclusive(&self.intent)
            .err()
            .map(|_| "screen requested by another session".into())
    }

    fn use_timeout_on_usb(&self) -> bool {
        self.timeout_light
            .as_ref()
            .is_some_and(|path| matches!(path.try_exists(), Ok(false)))
    }

    fn done(&mut self, clean: bool) -> Result<(), String> {
        if let Some(guard) = self.guard.take() {
            if let Err(e) = guard.stop(&self.harness, &self.session) {
                crate::say(&format!("UI cleanup: {e}"));
                let _ = std::fs::write(&self.status, "failed");
                return Err(format!("UI cleanup: {e}"));
            } else if !self.blocked {
                let _ = std::fs::write(&self.status, if clean { "ok" } else { "failed" });
            }
        }
        Ok(())
    }
}

fn say(s: &str) {
    crate::say(&format!("visit: {s}"));
}

/// The app's files on this phone, and the collector's state.
pub struct Files<'a> {
    pub cfg: &'a Config,
    pub st: State,
}

impl App for Files<'_> {
    fn collect(&mut self, channel: &str) -> Result<Vec<Page>, String> {
        let mut log = |s: &str| {
            // Each run's counts would drown the round's; failures still show.
            if !s.starts_with("read ") && !s.contains("new or changed records sent") {
                say(s);
            }
        };
        collect::stage_discord(self.cfg, channel, &mut log)
    }

    fn store(&mut self) -> Result<(Vec<ReadState>, Vec<GuildChannel>), String> {
        let root = self
            .cfg
            .phone_path("data/data/com.discord/files/kv-storage");
        let stores = collect::discord_stores(&root).map_err(|e| e.to_string())?;
        let dir = match stores.as_slice() {
            [dir] => dir,
            [] => return Err("no Discord account store".into()),
            _ => return Err("multiple Discord stores, cannot verify the active account".into()),
        };
        let copy = collect::copy_db(self.cfg, &dir.join("a")).map_err(|e| e.to_string())?;
        discord::read_store(&copy.path)
    }

    fn state(&self) -> &State {
        &self.st
    }
}

/// Preview the currently eligible visits without screen or network access.
pub fn preview(v: &Visit, app: &mut dyn App, sweep: bool) -> Result<String, String> {
    let pass = Pass {
        sweep,
        stale: false,
    };
    let plans = make_plans(v, app, pass)?;
    Ok(format!(
        "{} due, {} DMs",
        plans.len(),
        plans.iter().filter(|p| p.server == DM_SERVER).count()
    ))
}

pub fn deliver(cfg: &Config, platform: &str) -> Result<(), String> {
    if !collect::run(cfg, &[platform.to_string()].into(), false, &mut say)? {
        return Err(format!("{platform} delivery incomplete, will retry"));
    }
    Ok(())
}

/// Runs rounds until the process ends; logs to stdout.
pub fn run_loop(cfg: &Config) {
    let Some(v) = cfg.visit() else { return };
    let mut rng = Rng::new();
    let mut wait = rng.between(1.0, v.every_minutes.max(1.0));
    loop {
        std::thread::sleep(Duration::from_secs_f64(wait * 60.0));
        wait = v.every_minutes * rng.between(0.7, 1.3);
        let st = match State::open(&cfg.state_dir.join("state.db")) {
            Ok(s) => s,
            Err(e) => {
                say(&format!("state: {e}"));
                continue;
            }
        };
        let last_sweep: i64 = st.time("visit-sweep").ok().flatten().unwrap_or(0);
        let rest = (SWEEP_SECS as f64 * rng.between(0.85, 1.15)) as i64;
        let sweep = !(0..rest).contains(&(crate::state::now() - last_sweep));
        let mut files = Files { cfg, st };
        let mut device = match Device::from_config(cfg, Visitor::Discord) {
            Ok(device) => device,
            Err(e) => {
                say(&format!("round skipped: {e}"));
                wait = 1.;
                continue;
            }
        };
        let mut report = round(&v, &mut device, &mut files, &mut rng, sweep, &mut say);
        if device.blocked() {
            wait = 1.;
        }
        if let Err(e) = device.finish_discord(&files, &mut report) {
            say(&e);
            continue;
        }
        if sweep && !report.incomplete() && report.skipped.is_none() {
            let _ = files
                .st
                .set_mark("visit-sweep", &crate::state::now().to_string());
        }
        say(&report.summary());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_delivery_survives_until_the_bridge_arrives() {
        let st = State::open(Path::new(":memory:")).unwrap();
        st.set_high("6", 10).unwrap();
        let page = |ids| Page {
            channel_id: "6".into(),
            query: "limit=25".into(),
            ids,
            bodies: vec![],
            received_ms: 0,
        };
        confirm(&st, "6", 10, &[&page(vec![20, 30]), &page(vec![25, 40])]).unwrap();
        assert_eq!(st.high("6").unwrap(), Some(10));
        confirm(&st, "6", 10, &[&page(vec![10, 20])]).unwrap();
        assert_eq!(st.high("6").unwrap(), Some(40));
    }

    #[test]
    fn configured_quiet_hours_require_a_valid_phone_clock() {
        struct Clock(Option<&'static str>);
        impl Phone for Clock {
            fn sh(&mut self, cmd: &str) -> Result<String, String> {
                assert_eq!(cmd, "date +%H%M");
                self.0.map(String::from).ok_or_else(|| "date failed".into())
            }
            fn ui(&mut self, _: Value) -> Result<Value, String> {
                panic!("unexpected screen use")
            }
            fn pause(&mut self, _: f64) -> Result<(), String> {
                Ok(())
            }
            fn busy(&mut self) -> Option<String> {
                None
            }
            fn done(&mut self, _: bool) -> Result<(), String> {
                Ok(())
            }
        }
        let quiet = Some((0, 60));
        let mut phone = Clock(None);
        assert_eq!(quiet_now(&mut phone, None), Ok(false));
        assert!(quiet_now(&mut phone, quiet).is_err());
        for invalid in ["", "123", "+123", "1:00", "2400", "1260", "9999"] {
            phone.0 = Some(invalid);
            assert!(quiet_now(&mut phone, quiet).is_err(), "{invalid}");
        }
        phone.0 = Some("2359\n");
        assert_eq!(quiet_now(&mut phone, quiet), Ok(false));
        phone.0 = Some("0000\n");
        assert_eq!(quiet_now(&mut phone, quiet), Ok(true));
    }

    #[test]
    fn guard_can_revoke_an_existing_visit_and_fails_closed_on_exit() {
        let path = std::env::temp_dir().join(format!("visit-permit-{}", std::process::id()));
        assert!(screen_permitted(&path));
        let guard = std::fs::File::create_new(&path).unwrap();
        assert!(!screen_permitted(&path));
        guard.try_lock().unwrap();
        assert!(screen_permitted(&path));
        drop(guard);
        // A process started by another test can hold a copy until its exec.
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while screen_permitted(&path) {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn unrelated_foreground_does_not_take_or_publish_a_screen_lease() {
        let root = std::env::temp_dir().join(format!("visit-skip-{}", std::process::id()));
        std::fs::create_dir_all(root.join("state")).unwrap();
        let cfg = Config::parse(&format!(
            "collector='x'\nroot='{0}'\nstate_dir='{0}/state'\n[screen]\nlock_file='/screen.lock'\nharness='/ui'\npolicy={{}}",
            root.display()
        )).unwrap();
        for visitor in [Visitor::Signal, Visitor::Discord, Visitor::Telegram] {
            let eligible = |package: &str| {
                visitor.accepts_foreground(|cmd| {
                    Ok(if cmd.starts_with("cmd") {
                        "launcher/.Home".into()
                    } else {
                        format!("topResumedActivity=ActivityRecord{{0 u0 {package}/.Main}}")
                    })
                })
            };
            assert!(
                Device::open_if_available(&cfg, visitor, || eligible("com.android.settings"))
                    .is_err()
            );
            assert!(eligible("launcher").unwrap());
            assert_eq!(
                eligible("com.discord").unwrap(),
                matches!(visitor, Visitor::Discord)
            );
            assert_eq!(
                eligible("org.telegram.messenger").unwrap(),
                matches!(visitor, Visitor::Telegram)
            );
        }
        assert!(!root.join("screen.lock").exists());
        assert!(!root.join("state/screen-owner").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_revoked_permit_ends_the_visit_for_good() {
        let root = std::env::temp_dir().join(format!("visit-revoked-{}", std::process::id()));
        std::fs::create_dir_all(root.join("state")).unwrap();
        let cfg = Config::parse(&format!(
            "collector='x'\nroot='{0}'\nstate_dir='{0}/state'\n[screen]\nlock_file='/screen.lock'\nharness='/ui'\npolicy={{}}",
            root.display()
        ))
        .unwrap();
        let guard = std::fs::File::create(root.join("screen.lock.guard")).unwrap();
        assert!(Device::from_config(&cfg, Visitor::Signal).is_err());
        guard.try_lock().unwrap();
        let mut device = Device::from_config(&cfg, Visitor::Signal).unwrap();
        assert_eq!(device.busy(), None);
        guard.unlock().unwrap();
        assert!(device.busy().unwrap().contains("device guard"));
        // A permit that comes back belongs to the next visit.
        guard.try_lock().unwrap();
        assert!(device.pause(0.).is_err() && device.sh("true").is_err());
        drop(device);
        std::fs::remove_dir_all(root).unwrap();
    }
}

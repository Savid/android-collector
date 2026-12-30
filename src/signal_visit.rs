//! Ask Signal to export its own history without media. Only the private DocumentsProvider
//! is an acceptable destination. Never open a conversation, type, or approve a generic dialog.
use crate::{
    collect,
    config::{Config, quiet_hours},
    state::{State, now},
    visit::{self, Phone},
};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(crate) const INBOX: &str = "data/data/dev.savid.signalinbox/no_backup";
const SIGNAL: &str = "org.thoughtcrime.securesms/";
const SETTINGS: &str =
    "org.thoughtcrime.securesms/.components.settings.app.AppSettingsNavigationActivity";
const PICKER: &str = "com.android.documentsui/.picker.PickActivity";
const TITLE: &str = "Signal inbox";
const CONFIRM: &str = "Allow Signal to access files in Signal inbox?";
const STOP: &str = "unexpected screen, leaving it alone";
const WARNING: &str = "Export chat history?";
const NEEDS_AUTH: &str = "Signal needs the phone's PIN or password";

/// Signal asks for the screen lock's credential before every export.
pub enum Auth {
    /// A scheduled visit. It reports the prompt and closes it.
    Nobody,
    /// Someone was asked to answer it on the phone.
    Person,
    /// Run once. Something else on the phone, such as the device guard, has the PIN.
    Command(String),
}

fn folder(p: &Path) -> bool {
    let Some(s) = p
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("signal-export-"))
    else {
        return false;
    };
    s.len() == 19
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 4 | 7 | 10 | 13 | 16) {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
        && p.symlink_metadata().is_ok_and(|m| m.is_dir())
}

pub(crate) fn ready(p: &Path) -> bool {
    folder(p)
        && ["metadata.json", "main.jsonl"].iter().all(|f| {
            p.join(f)
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() > 0)
        })
}

pub(crate) fn confirmed(p: &Path) -> bool {
    folder(p)
        && p.join(".complete")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
}

fn folders(dir: &Path) -> Vec<PathBuf> {
    collect::glob(dir, "signal-export-", "")
        .into_iter()
        .filter(|p| folder(p))
        .collect()
}

fn look(phone: &mut dyn Phone) -> Result<String, String> {
    Ok(visit::view_of(
        &phone.ui(json!({"cmd":"look"})).map_err(|_| STOP)?,
    ))
}
/// Signal and the picker it opens. Nothing else is ours to act on or to leave.
fn ours(view: &str) -> bool {
    let activity = visit::foreground(view);
    activity == PICKER || activity.starts_with(SIGNAL)
}
fn has(v: &str, label: &str) -> bool {
    visit::elements(v).iter().any(|e| e.label == label)
}

// Read a fresh element table after each transition. The previous reply can still
// contain the last activity's controls for a frame, especially in the folder picker.
fn wait(
    phone: &mut dyn Phone,
    activity: &str,
    label: &str,
    seconds: u64,
) -> Result<String, String> {
    let start = Instant::now();
    loop {
        let view = look(phone)?;
        let fg = visit::foreground(&view);
        if fg == activity && has(&view, label) {
            return Ok(view);
        }
        if !ours(&view) || start.elapsed() >= Duration::from_secs(seconds) {
            return Err(format!("{STOP} (waiting for {label})"));
        }
        phone.pause(0.4)?;
    }
}
fn tap(phone: &mut dyn Phone, view: &str, activity: &str, label: &str) -> Result<(), String> {
    if visit::foreground(view) != activity {
        return Err(STOP.into());
    }
    let elems = visit::elements(view);
    let mut hits = elems.iter().filter(|e| {
        e.label == label
            || (label == "Export chat history" && e.label.starts_with("Export chat history · "))
    });
    let elem = hits.next().ok_or_else(|| format!("missing {label}"))?;
    if hits.next().is_some() {
        return Err(format!("ambiguous {label}"));
    }
    phone
        .ui(json!({"cmd":"tap","element":elem.id}))
        .map_err(|_| format!("could not select {label}"))?;
    Ok(())
}

/// Opens the next page of the settings. A tap on one that is still sliding in is
/// lost, so it is repeated as long as nothing else has appeared.
fn open(
    phone: &mut dyn Phone,
    mut view: String,
    label: &str,
    next: &dyn Fn(&mut dyn Phone) -> Result<String, String>,
) -> Result<String, String> {
    let mut lost = None;
    for _ in 0..3 {
        if let Err(e) = tap(phone, &view, SETTINGS, label) {
            return Err(lost.unwrap_or(e));
        }
        match next(phone) {
            Err(e) if e.starts_with(STOP) => lost = Some(e),
            result => return result,
        }
        view = look(phone)?;
    }
    Err(lost.unwrap_or_default())
}

fn proof(dir: &Path) -> Result<String, String> {
    let label =
        fs::read_to_string(dir.join(".picker")).map_err(|_| "private picker proof unavailable")?;
    if label.len() != 19
        || !label.starts_with("ID-")
        || !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("invalid private picker proof".into());
    }
    Ok(label)
}

fn select_folder(phone: &mut dyn Phone, dir: &Path, launcher: &str) -> Result<(), String> {
    let mut v = wait(phone, PICKER, "Use this folder", 6)?;
    if !has(&v, TITLE) {
        tap(phone, &v, PICKER, "Show roots")?;
        let roots = wait(phone, PICKER, TITLE, 5)?;
        tap(phone, &roots, PICKER, TITLE)?;
        v = wait(phone, PICKER, "Use this folder", 6)?;
    }
    // A same-name root cannot supply the fresh private marker.
    let start = Instant::now();
    let token = loop {
        if let Ok(t) = proof(dir)
            && has(&v, &t)
        {
            break t;
        }
        if start.elapsed() >= Duration::from_secs(4) || visit::foreground(&v) != PICKER {
            return Err("private picker identity unverified".into());
        }
        phone.pause(0.3)?;
        v = look(phone)?;
    };
    // DocumentsUI shows the active provider in both the header and destination bar.
    if visit::elements(&v)
        .iter()
        .filter(|e| e.label == TITLE)
        .count()
        != 2
        || !has(&v, "Show roots")
        || has(&v, "Can’t use this folder")
    {
        return Err("private Signal destination not confirmed".into());
    }
    // A tap can leave DocumentsUI on the same screen. Retry only the folder
    // button on that verified screen, never the permission grant.
    if has(&v, "Allow") || has(&v, "Cancel") {
        return Err(STOP.into());
    }
    let root = v.clone();
    for attempt in 0..2 {
        tap(phone, &v, PICKER, "Use this folder")?;
        for _ in 0..10 {
            phone.pause(0.4)?;
            v = look(phone)?;
            if visit::foreground(&v) != PICKER {
                return Err(STOP.into());
            }
            if has(&v, CONFIRM) {
                return allow_folder(phone, dir, &token, &v);
            }
            // A changed selection breaks the link between our private marker
            // and any later confirmation, even if its folder name matches.
            if v != root {
                return Err(STOP.into());
            }
        }
        if proof(dir)? != token {
            return Err(STOP.into());
        }
        if attempt == 1 || phone.busy().is_some() {
            // Leaving our picker in front blocks all three visitors.
            phone.ui(json!({"cmd":"key","key":"back","no_look":true}))?;
            phone.pause(0.4)?;
            home(phone, launcher)?;
            return Err("folder confirmation did not open, cancelled Signal export".into());
        }
    }
    Err(STOP.into())
}

fn allow_folder(
    phone: &mut dyn Phone,
    dir: &Path,
    token: &str,
    confirm: &str,
) -> Result<(), String> {
    if !has(
        confirm,
        "This will let Signal access current and future content stored in Signal inbox.",
    ) || !has(confirm, "Cancel")
    {
        return Err(STOP.into());
    }
    if proof(dir)? != token {
        return Err("private picker changed".into());
    }
    tap(phone, confirm, PICKER, "Allow")
}

// The prompt is a window of Android's System UI over Signal, so the activity in
// front does not change. Any app could give a window of its own the same name.
const PROMPT: &str =
    "dumpsys window | grep -E -A2 '^ *Window #.* BiometricPrompt[}]:$|mCurrentFocus='";

fn prompted(windows: &str) -> bool {
    let owners: Vec<_> = windows
        .split(" BiometricPrompt}:")
        .skip(1)
        .map(|w| w.lines().take(3).collect::<String>())
        .collect();
    windows
        .lines()
        .any(|l| l.contains("mCurrentFocus=") && l.ends_with(" BiometricPrompt}"))
        && !owners.is_empty()
        && owners
            .iter()
            .all(|w| w.contains(" package=com.android.systemui "))
}

/// From the tap on the export row to Signal's own warning.
fn authenticate(phone: &mut dyn Phone, auth: &Auth) -> Result<String, String> {
    const STEP: f64 = 0.5;
    let steps = |seconds: u32| seconds * 2;
    let (mut asked, mut left) = (false, steps(5));
    loop {
        let prompt = prompted(&phone.sh(PROMPT)?);
        if prompt && !asked {
            asked = true;
            left = match auth {
                Auth::Nobody => 0,
                Auth::Person => {
                    crate::say("signal visit: enter the phone's PIN or password within 3 minutes");
                    steps(180)
                }
                // Not an error yet: the prompt still has to be closed.
                Auth::Command(cmd) => match phone.sh(cmd) {
                    Ok(_) => steps(60),
                    Err(_) => 0,
                },
            };
        } else if !prompt {
            let view = look(phone)?;
            if visit::foreground(&view) != SETTINGS {
                return Err(format!("{STOP} (waiting for {WARNING})"));
            }
            if has(&view, WARNING) {
                return Ok(view);
            }
            // Closed without an answer. Signal takes a moment after a good one.
            left = left.min(steps(5));
        }
        if left == 0 {
            if prompt {
                phone.ui(json!({"cmd":"key","key":"back","no_look":true}))?;
                phone.pause(1.)?;
                if prompted(&phone.sh(PROMPT)?) {
                    return Err("the authentication prompt did not close".into());
                }
            }
            return Err(match (asked, auth) {
                (false, _) => format!("{STOP} (waiting for {WARNING})"),
                (_, Auth::Nobody) => NEEDS_AUTH.into(),
                (_, Auth::Person) => format!("{NEEDS_AUTH}, it was not entered"),
                (_, Auth::Command(_)) => format!("{NEEDS_AUTH}, the confirm command did not help"),
            });
        }
        left -= 1;
        phone.pause(STEP)?;
    }
}

fn export(phone: &mut dyn Phone, dir: &Path, launcher: &str, auth: &Auth) -> Result<(), String> {
    steps(phone, dir, launcher, auth).map_err(|why| match leave(phone, launcher) {
        Ok(()) => why,
        Err(e) => format!("{why}, {e}"),
    })
}

// An export can stop anywhere, such as at a slow start or a new Signal version.
// Signal left in front would block the other visitors as well.
fn leave(phone: &mut dyn Phone, launcher: &str) -> Result<(), String> {
    if phone.busy().is_none() && ours(&look(phone)?) {
        home(phone, launcher)?;
    }
    Ok(())
}

fn steps(phone: &mut dyn Phone, dir: &Path, launcher: &str, auth: &Auth) -> Result<(), String> {
    let before = folders(dir);
    let initial = look(phone)?;
    if visit::foreground(&initial).split_once('/').map(|x| x.0) != Some(launcher) {
        return Err("screen is busy, launcher not in front".into());
    }
    if let Some(why) = phone.busy() {
        return Err(why);
    }
    // Straight to its settings, past the chats and whatever is written in them,
    // and not to the page where an interrupted visit left it.
    phone
        .sh(&format!("am start --activity-clear-task -n {SETTINGS}"))
        .map_err(|_| "Signal launch failed")?;
    let settings = wait(phone, SETTINGS, "Account", 8)?;
    let chats = open(phone, settings, "Chats", &|p| {
        wait(p, SETTINGS, "Chat folders", 4)
    })?;
    let warning = open(phone, chats, "Export chat history", &|p| {
        authenticate(p, auth)
    })?;
    tap(phone, &warning, SETTINGS, "Export without media")?;
    let folder = wait(phone, SETTINGS, "Choose a folder", 5)?;
    let marker = dir.join(".picker");
    if let Err(e) = fs::remove_file(&marker)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err("cannot reset private picker proof".into());
    }
    tap(phone, &folder, SETTINGS, "Choose folder")?;
    select_folder(phone, dir, launcher)?;
    let success = wait(phone, SETTINGS, "Chat export complete", 90)?;
    let mut new = folders(dir).into_iter().filter(|p| !before.contains(p));
    let path = new
        .next()
        .filter(|p| ready(p))
        .ok_or("Signal did not finish a private export")?;
    if new.next().is_some() {
        return Err("multiple Signal exports appeared".into());
    }
    confirm(&path).map_err(|e| e.to_string())?;
    tap(phone, &success, SETTINGS, "OK")?;
    home(phone, launcher)
}

/// The marker must never outlive the data it vouches for in a power cut.
fn confirm(export: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(export)? {
        fs::File::open(entry?.path())?.sync_all()?;
    }
    fs::File::open(export)?.sync_all()?;
    fs::File::create_new(export.join(".complete"))?.sync_all()?;
    fs::File::open(export)?.sync_all()
}

/// After import. Without its marker an interrupted removal is ordinary stale
/// work for the next visit instead of an export that can never be read.
pub(crate) fn discard(export: &Path) -> std::io::Result<()> {
    fs::remove_file(export.join(".complete"))?;
    fs::remove_dir_all(export)
}

fn home(phone: &mut dyn Phone, launcher: &str) -> Result<(), String> {
    phone.ui(json!({"cmd":"key","key":"home","no_look":true}))?;
    phone.pause(0.8)?;
    if visit::foreground(&look(phone)?)
        .split_once('/')
        .map(|x| x.0)
        != Some(launcher)
    {
        return Err("Signal cleanup could not verify Home".into());
    }
    phone.finish_screen()
}

pub fn run(cfg: &Config, preview: bool, auth: &Auth) -> Result<String, String> {
    let v = cfg
        .signal_visit
        .as_ref()
        .ok_or("Signal visits are disabled")?;
    let dir = cfg.phone_path(INBOX);
    let pending = folders(&dir).iter().filter(|p| confirmed(p)).count();
    if preview {
        return Ok(format!(
            "{pending} completed private exports, interval {} minutes",
            v.every_minutes
        ));
    }
    if !dir.parent().is_some_and(Path::is_dir) {
        return Err("Signal inbox provider is missing".into());
    }
    if pending > 0 {
        // A retained failed snapshot is already a full history. Retry importing
        // it without touching the display or accumulating more plaintext copies.
        import(cfg, &dir)?;
        let _ = fs::write(cfg.state_dir.join("visit-Signal"), "ok");
        return Ok("recovered pending Signal export".into());
    }
    let mut phone = visit::Device::from_config(cfg, visit::Visitor::Signal)?;
    if folders(&dir).iter().any(|p| confirmed(p)) {
        return Ok("export awaiting import".into());
    }
    if visit::in_quiet(
        visit::local_minute(&mut phone).ok_or("phone clock unavailable")?,
        v.quiet_hours.as_deref().and_then(quiet_hours),
    ) {
        phone.note("quiet");
        return Ok("skipped: quiet hours".into());
    }
    let launcher = crate::visit::launcher(|cmd| phone.sh(cmd))?;
    // A crashed or canceled job never receives a completion marker. Remove only stale
    // unconfirmed work in this provider, never an export supplied by the user.
    for p in folders(&dir) {
        if !p.join(".complete").exists()
            && p.metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_secs() > 3600)
        {
            fs::remove_dir_all(p).map_err(|e| e.to_string())?;
        }
    }
    let result = export(&mut phone, &dir, &launcher, auth);
    let stopped = phone.done(result.is_ok());
    if stopped.is_ok() && needs_auth(&result) {
        phone.note("needs-auth");
    }
    if phone.blocked() {
        return Err("another app is in front, return to Home".into());
    }
    drop(phone);
    if folders(&dir).iter().any(|p| confirmed(p)) {
        import(cfg, &dir)?;
    }
    result?;
    stopped?;
    Ok("Signal export completed without media".into())
}

/// Stores and sends what was exported. Trouble with Signal's database, which an export makes
/// up for, is not the export's failure.
fn import(cfg: &Config, dir: &Path) -> Result<(), String> {
    collect::run(cfg, &["signal".into()].into(), false, &mut |s| {
        crate::say(&format!("signal visit: {s}"))
    })?;
    let st = State::open(&cfg.state_dir.join("state.db")).map_err(|e| e.to_string())?;
    if folders(dir).iter().any(|p| confirmed(p))
        || st.signal_count().map_err(|e| e.to_string())? > 0
    {
        let _ = fs::write(cfg.state_dir.join("visit-Signal"), "pending");
        return Err("Signal import or delivery incomplete, will retry".into());
    }
    Ok(())
}

fn needs_auth<T>(result: &Result<T, String>) -> bool {
    result.as_ref().is_err_and(|e| e.starts_with(NEEDS_AUTH))
}

/// When an export was last made, or not needed. With Signal's database, one is needed only
/// when that cannot be read, or for the rest of a long text.
fn last(cfg: &Config, st: &State) -> Option<i64> {
    let time = |name| st.mark(name).ok()??.parse::<i64>().ok();
    let exported = time("signal-exported");
    if cfg.signal_db() && !st.signal_cut_waits().unwrap_or(true) {
        return time("signal-read").max(exported);
    }
    exported
}

pub fn run_loop(cfg: &Config) {
    let Some(v) = cfg.signal_visit.as_ref() else {
        return;
    };
    let interval = v.every_minutes * 60;
    // The mark below keeps the interval between exports. Quiet hours or a failure
    // must not cost a whole one.
    let retry = interval.min(60 * 60);
    let auth = v.confirm.clone().map_or(Auth::Nobody, Auth::Command);
    let mut delay = 20;
    loop {
        std::thread::sleep(Duration::from_secs(delay));
        delay = retry;
        let st = State::open(&cfg.state_dir.join("state.db"));
        if let Ok(st) = st
            && let Some(t) = last(cfg, &st)
        {
            let elapsed = now().saturating_sub(t);
            if elapsed >= 0 && elapsed < interval as i64 {
                // With the database, an export can become due at any time.
                delay = (interval - elapsed as u64).min(retry);
                continue;
            }
        }
        let result = run(cfg, false, &auth);
        if needs_auth(&result) {
            // Every visit would end the same way. Look again tomorrow, in case
            // the phone's lock or Signal has changed.
            delay = 24 * 60 * 60;
        }
        match result {
            Ok(msg) => crate::say(&format!("signal visit: {msg}")),
            Err(e) => {
                if e.contains("screen is busy") || e.contains("return to Home") {
                    delay = 60;
                }
                crate::say(&format!("signal visit: stopped: {e}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::VecDeque;

    fn screen(activity: &str, labels: &[&str]) -> String {
        let mut s = format!("{activity}, screen 743x1568");
        for (i, label) in labels.iter().enumerate() {
            s.push_str(&format!("\ne{i} view \"{label}\" @123,456 click"));
        }
        s
    }

    struct Fake {
        views: VecDeque<String>,
        taps: Vec<String>,
        /// Folders that Signal has written once it reports success.
        exports: Vec<PathBuf>,
        /// Our provider writes this when the picker opens it.
        marker: Option<(PathBuf, &'static str)>,
        /// Whether the credential prompt shows, one per question; then it does not.
        prompts: VecDeque<bool>,
    }
    fn fake(views: impl Into<VecDeque<String>>) -> Fake {
        Fake {
            views: views.into(),
            taps: vec![],
            exports: vec![],
            marker: None,
            prompts: VecDeque::new(),
        }
    }
    impl Phone for Fake {
        fn sh(&mut self, cmd: &str) -> Result<String, String> {
            if cmd == PROMPT {
                let shown = self.prompts.pop_front().unwrap_or(false);
                return Ok(if shown { PROMPTED } else { UNLOCKED }.into());
            }
            self.taps.push(
                if cmd.starts_with("am start --activity-clear-task ") {
                    "open"
                } else if cmd == "guard confirm" {
                    "command"
                } else if cmd == "guard missing" {
                    return Err("shell failed".into());
                } else {
                    panic!("unexpected shell")
                }
                .into(),
            );
            Ok(String::new())
        }
        fn ui(&mut self, req: Value) -> Result<Value, String> {
            match req["cmd"].as_str() {
                Some("look") => {
                    let view = self.views.pop_front().unwrap();
                    if view.starts_with(PICKER)
                        && let Some((path, token)) = self.marker.take()
                    {
                        fs::write(path, token).unwrap();
                    }
                    if view.contains("Chat export complete") {
                        for path in self.exports.drain(..) {
                            fs::create_dir_all(&path).unwrap();
                            for file in ["metadata.json", "main.jsonl"] {
                                fs::write(path.join(file), "{}").unwrap();
                            }
                        }
                    }
                    Ok(json!({"view": view}))
                }
                Some("tap") => {
                    self.taps.push(req["element"].as_str().unwrap().into());
                    Ok(json!({}))
                }
                Some("key") => {
                    self.taps.push(req["key"].as_str().unwrap().into());
                    Ok(json!({}))
                }
                _ => panic!("unexpected action"),
            }
        }
        fn pause(&mut self, _: f64) -> Result<(), String> {
            Ok(())
        }
        fn busy(&mut self) -> Option<String> {
            None
        }
        fn finish_screen(&mut self) -> Result<(), String> {
            self.taps.push("finish".into());
            Ok(())
        }
        fn done(&mut self, _: bool) -> Result<(), String> {
            Ok(())
        }
    }

    const UNLOCKED: &str = "  mCurrentFocus=Window{8221591 u0 org.thoughtcrime.securesms/x}";
    const PROMPTED: &str = "  Window #5 Window{74e049b u0 BiometricPrompt}:
    mDisplayId=0 mSession=Session{bbafce6 7082:u0a10136}
    mOwnerUid=10136 showForAllUsers=true package=com.android.systemui appop=NONE
--
  mCurrentFocus=Window{74e049b u0 BiometricPrompt}";

    #[test]
    fn only_androids_own_prompt_in_front_counts() {
        assert!(prompted(PROMPTED));
        for other in [
            UNLOCKED.to_string(),
            PROMPTED.replace("com.android.systemui", "com.android.systemui.fake"),
            PROMPTED.replace("Focus=Window{74e049b u0 BiometricPrompt}", "Focus=null"),
            format!(
                "{}\n{PROMPTED}",
                PROMPTED.replace("com.android.systemui", "org.example")
            ),
        ] {
            assert!(!prompted(&other), "{other}");
        }
    }

    #[test]
    fn a_lost_tap_is_repeated_only_while_its_page_shows() {
        let page = || screen(SETTINGS, &["Chats"]);
        let gone = screen("dialer/.InCall", &["Chats"]);
        for (after, pressed) in [(vec![page(); 3], 3), (vec![page(), gone], 2)] {
            let mut phone = fake(after);
            let late = &|_: &mut dyn Phone| Err(format!("{STOP} (late)"));
            let error = open(&mut phone, page(), "Chats", late).unwrap_err();
            assert!(error.ends_with("(late)"));
            assert_eq!(phone.taps.len(), pressed);
        }
        let mut phone = fake([]);
        let asks = &|_: &mut dyn Phone| Err(NEEDS_AUTH.to_string());
        assert_eq!(
            open(&mut phone, page(), "Chats", asks).unwrap_err(),
            NEEDS_AUTH
        );
        assert_eq!(phone.taps, ["e0"]);
    }

    #[test]
    fn signals_credential_prompt_is_answered_once_or_closed() {
        let settings = || screen(SETTINGS, &["Export chat history"]);
        let warning = || screen(SETTINGS, &[WARNING]);
        let command = Auth::Command("guard confirm".into());
        let missing = Auth::Command("guard missing".into());
        let shown = |n| vec![true; n];
        // auth, prompts, views after it, what was pressed, how it ends
        for (auth, prompts, views, pressed, end) in [
            (
                &Auth::Nobody,
                vec![],
                vec![settings(), warning()],
                vec![],
                "",
            ),
            (&Auth::Nobody, shown(1), vec![], vec!["back"], NEEDS_AUTH),
            (&command, shown(80), vec![warning()], vec!["command"], ""),
            (
                &command,
                shown(121),
                vec![],
                vec!["command", "back"],
                "did not help",
            ),
            (&missing, shown(1), vec![], vec!["back"], "did not help"),
            (&Auth::Person, shown(300), vec![warning()], vec![], ""),
            (
                &Auth::Person,
                shown(361),
                vec![],
                vec!["back"],
                "not entered",
            ),
            // Closed by the person.
            (
                &Auth::Person,
                shown(9),
                vec![settings(); 11],
                vec![],
                "not entered",
            ),
            (
                &Auth::Nobody,
                shown(9),
                vec![],
                vec!["back"],
                "did not close",
            ),
            (
                &command,
                shown(2),
                vec![screen("dialer/.InCall", &[WARNING])],
                vec!["command"],
                STOP,
            ),
        ] {
            let mut phone = fake(views);
            phone.prompts = prompts.into();
            let result = authenticate(&mut phone, auth);
            match &result {
                Ok(view) => assert!(end.is_empty() && has(view, WARNING)),
                Err(e) => assert!(!end.is_empty() && e.contains(end), "{e}"),
            }
            assert_eq!(phone.taps, pressed);
            assert!(phone.views.is_empty());
        }
    }

    #[test]
    fn requires_private_picker_and_exact_permission() {
        let dir = std::env::temp_dir().join(format!("picker-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let token = "ID-abcdef1234567890";
        fs::write(dir.join(".picker"), token).unwrap();
        let picker = screen(
            PICKER,
            &["Show roots", TITLE, TITLE, "Use this folder", token],
        );
        let warning =
            "This will let Signal access current and future content stored in Signal inbox.";
        let mut phone = fake([
            picker.clone(),
            screen(PICKER, &[CONFIRM, warning, "Cancel", "Allow"]),
        ]);
        select_folder(&mut phone, &dir, "launcher").unwrap();
        assert_eq!(phone.taps, ["e3", "e3"]);
        let mut retry = fake(vec![picker.clone(); 11]);
        retry
            .views
            .push_back(screen(PICKER, &[CONFIRM, warning, "Cancel", "Allow"]));
        select_folder(&mut retry, &dir, "launcher").unwrap();
        assert_eq!(retry.taps, ["e3", "e3", "e3"]);

        // A wrong confirmation, an unselected folder, another app, and a root
        // of the same name without our private marker.
        for (views, taps) in [
            (
                vec![
                    picker.clone(),
                    screen(PICKER, &[CONFIRM, "Another folder", "Cancel", "Allow"]),
                ],
                vec!["e3"],
            ),
            (
                vec![screen(
                    PICKER,
                    &[TITLE, "Show roots", "Use this folder", token],
                )],
                vec![],
            ),
            (
                vec![screen(
                    "other/.Activity",
                    &[TITLE, TITLE, "Use this folder"],
                )],
                vec![],
            ),
            (
                vec![
                    screen(PICKER, &["Show roots", TITLE, TITLE, "Use this folder"]),
                    screen("other/.Activity", &[]),
                ],
                vec![],
            ),
        ] {
            let mut phone = fake(views);
            assert!(select_folder(&mut phone, &dir, "launcher").is_err());
            assert_eq!(phone.taps, taps);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stopped_export_leaves_signal_but_never_another_app() {
        let dir = std::env::temp_dir().join(format!("signal-stop-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let home = screen("launcher/.Home", &[]);
        let settings = screen(SETTINGS, &["Account", "Chats", "Chats"]);
        let call = screen("dialer/.InCall", &["Account", "Chats"]);
        for (views, error, pressed) in [
            (
                vec![home.clone(), settings.clone(), settings, home.clone()],
                "ambiguous Chats",
                vec!["open", "home", "finish"],
            ),
            (vec![home, call.clone(), call], STOP, vec!["open"]),
        ] {
            let mut phone = fake(views);
            let result = export(&mut phone, &dir, "launcher", &Auth::Nobody);
            assert!(result.unwrap_err().contains(error));
            assert_eq!(phone.taps, pressed);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_one_finished_export_is_confirmed_for_import() {
        let token = "ID-abcdef1234567890";
        let names = [
            "signal-export-2026-12-18-12-00-03",
            "signal-export-2026-12-18-12-00-04",
        ];
        for count in 0..=2 {
            let dir =
                std::env::temp_dir().join(format!("signal-ok-{count}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            let mut phone = fake([
                screen("launcher/.Home", &[]),
                screen(SETTINGS, &["Account", "Chats"]),
                screen(SETTINGS, &["Chat folders", "Export chat history"]),
                screen(SETTINGS, &[WARNING, "Export without media"]),
                screen(SETTINGS, &["Choose a folder", "Choose folder"]),
                screen(
                    PICKER,
                    &["Show roots", TITLE, TITLE, "Use this folder", token],
                ),
                screen(
                    PICKER,
                    &[
                        CONFIRM,
                        "This will let Signal access current and future content stored in Signal inbox.",
                        "Cancel",
                        "Allow",
                    ],
                ),
                screen(SETTINGS, &["Chat export complete", "OK"]),
            ]);
            if count != 1 {
                phone
                    .views
                    .push_back(screen(SETTINGS, &["Chat export complete", "OK"]));
            }
            phone.views.push_back(screen("launcher/.Home", &[]));
            phone.exports = names[..count].iter().map(|n| dir.join(n)).collect();
            phone.marker = Some((dir.join(".picker"), token));
            let result = export(&mut phone, &dir, "launcher", &Auth::Nobody);
            assert_eq!(result.is_ok(), count == 1, "{result:?}");
            let confirmed = folders(&dir).iter().filter(|p| confirmed(p)).count();
            assert_eq!(confirmed, usize::from(count == 1));
            assert_eq!(phone.taps.last().unwrap(), "finish");
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn home_must_actually_leave_signal() {
        let mut phone = fake([screen(SETTINGS, &["Account"])]);
        assert!(home(&mut phone, "launcher").is_err());
        assert_eq!(phone.taps, ["home"]);
    }

    #[test]
    fn unchanged_picker_retries_once_then_cancels_and_returns_home() {
        let dir = std::env::temp_dir().join(format!("picker-retry-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let token = "ID-abcdef1234567890";
        fs::write(dir.join(".picker"), token).unwrap();
        let root = screen(
            PICKER,
            &["Show roots", TITLE, TITLE, "Use this folder", token],
        );
        let mut phone = fake(vec![root.clone(); 21]);
        phone.views.push_back(screen("launcher/.Home", &[]));
        let error = select_folder(&mut phone, &dir, "launcher").unwrap_err();
        assert!(error.contains("cancelled"));
        assert_eq!(phone.taps, ["e3", "e3", "back", "home", "finish"]);

        for other in [
            screen("other/.Activity", &[]),
            screen(PICKER, &["Use this folder", TITLE]),
        ] {
            let mut changed = fake(vec![root.clone(); 10]);
            changed.views.push_back(other);
            assert_eq!(
                select_folder(&mut changed, &dir, "launcher").unwrap_err(),
                STOP
            );
            assert_eq!(changed.taps, ["e3"]);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn signal_visits_need_valid_settings_and_a_screen() {
        for bad in [
            "every_minutes=0",
            "every_minutes=15\nchats=[]",
            "every_minutes=20\nquiet_hours='x'",
        ] {
            assert!(Config::parse(&format!("collector='x'\n[screen]\nlock_file='/s'\nharness='/h'\npolicy={{}}\n[signal]\nenabled=true\n[signal.visit]\n{bad}")).is_err());
        }
        assert!(
            Config::parse(
                "collector='x'\n[signal]\nenabled=true\n[signal.visit]\nevery_minutes=10"
            )
            .is_err()
        );
    }

    #[test]
    fn an_export_is_due_only_for_what_the_database_cannot_give() {
        let dir = std::env::temp_dir().join(format!("signal-due-{}", std::process::id()));
        let st = State::open(&dir.join("state.db")).unwrap();
        let exports = Config::parse("collector='x'\n[signal]").unwrap();
        let both = Config::parse("collector='x'\n[signal]\ndb=true").unwrap();
        assert_eq!((last(&exports, &st), last(&both, &st)), (None, None));
        st.set_mark("signal-exported", "100").unwrap();
        st.set_mark("signal-read", "200").unwrap();
        assert_eq!(
            (last(&exports, &st), last(&both, &st)),
            (Some(100), Some(200))
        );
        let tx = st.signal_transaction().unwrap();
        st.note_cut(&tx, &[("k".into(), "h".into())], 150_000)
            .unwrap();
        st.signal_exported(&tx, 149_000).unwrap();
        tx.commit().unwrap();
        assert_eq!(last(&both, &st), Some(149));
        let tx = st.signal_transaction().unwrap();
        st.signal_exported(&tx, 160_000).unwrap();
        tx.commit().unwrap();
        assert_eq!(last(&both, &st), Some(200));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stored_export_is_a_success_without_the_database() {
        let dir = std::env::temp_dir().join(format!("signal-import-{}", std::process::id()));
        let visits = "[screen]\nlock_file='/s'\nharness='/h'\npolicy={}\n[signal]\nenabled=true\ndb=true\n[signal.visit]\nevery_minutes=15";
        let mut cfg = Config::parse(&format!("collector='http://127.0.0.1:1'\n{visits}")).unwrap();
        cfg.state_dir = dir.join("state");
        cfg.root = dir.join("phone");
        let inbox = cfg.phone_path(INBOX);
        let export = inbox.join("signal-export-2026-01-02-03-04-05");
        let write = |frames: &str| {
            fs::create_dir_all(&export).unwrap();
            for (name, content) in [
                ("main.jsonl", frames),
                ("metadata.json", "{}"),
                ("files", ""),
            ] {
                fs::write(export.join(name), content).unwrap();
            }
            fs::write(export.join(".complete"), "").unwrap();
        };
        write("{\"backupTimeMs\":\"1765530000000\"}");
        assert_eq!(import(&cfg, &inbox), Ok(()));
        assert!(!export.exists());
        write("damaged");
        assert!(import(&cfg, &inbox).is_err() && export.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}

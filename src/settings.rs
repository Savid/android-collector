//! File-backed Android settings. Expose only the fields managed by the app.
//! Do not return arbitrary TOML, authentication headers or receiver responses to the UI.
use android_collector::{
    config::{Config, PLATFORMS},
    http, otlp,
    record::Message,
    state::now,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};
use toml_edit::{DocumentMut, value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Form {
    revision: String,
    collector: String,
    device: String,
    enabled: [bool; PLATFORMS.len()],
    discord: Option<DiscordEdit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscordEdit {
    all: bool,
    dms: bool,
    rules: String,
}

fn capture_rules(doc: &DocumentMut) -> String {
    let mut rules = DocumentMut::new();
    if let Some(capture) = doc
        .get("discord")
        .and_then(|d| d.get("visit"))
        .and_then(|v| v.get("capture"))
    {
        rules["capture"] = capture.clone();
    }
    rules.to_string()
}

fn edit_scope(doc: &mut DocumentMut, edit: DiscordEdit) -> Result<(), String> {
    let discord = doc["discord"]
        .as_table_mut()
        .ok_or("Edit inline Discord settings in the file.")?;
    if edit.all {
        if let Some(v) = discord.get_mut("visit") {
            v.as_table_like_mut()
                .ok_or("Invalid Discord visit table.")?
                .remove("capture");
        }
        // Keep the DM visit preference and all unread rules intact.
        return Ok(());
    }
    let error =
        "Use [[capture]] with a server ID and optional channels. Empty lists are not allowed.";
    let mut rules = edit.rules.parse::<DocumentMut>().map_err(|_| error)?;
    if rules.len() != 1 {
        return Err(error.into());
    }
    let capture = rules.remove("capture").ok_or(error)?;
    if !discord.contains_key("visit") {
        let mut visit = toml_edit::Table::new();
        visit["enabled"] = value(false);
        discord["visit"] = toml_edit::Item::Table(visit);
    }
    let v = discord["visit"]
        .as_table_mut()
        .ok_or("Edit inline visit settings in the file.")?;
    v["capture"] = capture;
    discord["dms"] = value(edit.dms);
    // Reuse the file parser and fail closed on unknown keys and malformed IDs.
    let cfg = Config::parse(&doc.to_string()).map_err(|_| error)?;
    if cfg
        .discord
        .get("visit")
        .and_then(|v| v.get("capture"))
        .is_none()
    {
        return Err(error.into());
    }
    Ok(())
}

pub fn checked_config(path: &Path, revision: &str) -> Result<Config, String> {
    let text = fs::read_to_string(path).map_err(|_| "Cannot read settings.")?;
    if revision != android_collector::sha256(&text) {
        return Err("File changed. Reload before starting.".into());
    }
    let cfg = Config::parse(&text).map_err(|_| "Invalid settings.")?;
    if !PLATFORMS.iter().any(|s| cfg.enabled(s))
        || http::endpoint(&cfg.collector)?.host() == Some("collector.invalid")
    {
        return Err("Choose a source and destination.".into());
    }
    http::validate_headers(&cfg.headers)?;
    Ok(cfg)
}

fn describe(text: &str) -> Result<Value, String> {
    let cfg = Config::parse(text).map_err(|_| "Check collector.toml for invalid settings.")?;
    let doc = text.parse::<DocumentMut>().map_err(|_| "Invalid TOML.")?;
    let mut summary = json!({
        "rules": capture_rules(&doc),
        "rules_file_only":false,
        "dms": cfg.discord_dms(),
        "revision": android_collector::sha256(text),
        "device":cfg.device,
        "collector":cfg.collector,
        "enabled":PLATFORMS.map(|p|cfg.enabled(p)),
        "headers":!cfg.headers.is_empty()
    });
    // Keep the revision and destination available to Start even when a
    // hand-written scope is too large for a controller round trip.
    if summary.to_string().len() > 60_000 && summary["rules"] != "" {
        summary["rules_file_only"] = json!(true);
        summary["rules"] = json!("");
    }
    Ok(summary)
}

fn apply(text: &str, form: Form) -> Result<(String, Config), String> {
    let old = describe(text)?;
    if old["revision"] != form.revision {
        return Err("File changed. Reload before saving.".into());
    }
    let url = form.collector.trim();
    let uri = http::endpoint(url)?;
    if uri.host() == Some("collector.invalid") {
        return Err("Set your receiver address first.".into());
    }
    if old["headers"] == true && old["collector"] != url {
        return Err("Edit the URL and existing headers together in collector.toml.".into());
    }
    let name = form.device.trim();
    if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        return Err("Enter a short device name.".into());
    }
    let mut doc = text.parse::<DocumentMut>().map_err(|_| "Invalid TOML.")?;
    doc["collector"] = value(url);
    doc["device"] = value(name);
    for (p, on) in PLATFORMS.iter().zip(form.enabled) {
        if !doc.contains_key(p) {
            doc[*p] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        let table = doc[*p].as_table_like_mut().ok_or("Invalid source table.")?;
        table.insert("enabled", value(on));
    }
    if let Some(edit) = form.discord {
        if old["rules_file_only"] == true {
            return Err("Edit this Discord scope in collector.toml.".into());
        }
        edit_scope(&mut doc, edit)?;
    }
    let updated = doc.to_string();
    let cfg = Config::parse(&updated).map_err(|_| {
        "Check advanced settings. Disable scheduled visits in the file before turning off their source."
    })?;
    http::validate_headers(&cfg.headers)?;
    Ok((updated, cfg))
}

fn save(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension("toml.new");
    // A crashed writer may have left its temporary file behind. The
    // separate settings lock still names the same inode after rename.
    match fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("Cannot remove interrupted settings file.".into()),
    }
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|_| "Cannot create temporary settings file.")?;
    let result = file
        .write_all(text.as_bytes())
        .and_then(|_| file.sync_all())
        .and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result.map_err(|_| "Could not save settings.".into())
}

pub fn run(path: &Path, action: &str) -> Result<Value, String> {
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(path.with_extension("toml.lock"))
        .map_err(|_| "Cannot open settings lock.")?;
    file.try_lock().map_err(|_| "Settings are busy.")?;
    let text = fs::read_to_string(path).map_err(|_| "Cannot load collector.toml.")?;
    if action == "show" {
        return describe(&text);
    }
    let mut input = Vec::new();
    std::io::stdin()
        .lock()
        .take(65537)
        .read_to_end(&mut input)
        .map_err(|_| "Could not read settings request.")?;
    if input.len() > 65536 {
        return Err("Settings too large. Edit collector.toml directly.".into());
    }
    let form = serde_json::from_slice(&input).map_err(|_| "Invalid settings request.")?;
    let (updated, cfg) = apply(&text, form)?;
    match action {
        "save" => {
            save(path, &updated)?;
            describe(&updated)
        }
        "test" => {
            drop(file);
            // Built like every other record, so a receiver that accepts it accepts those too.
            let at = now() * 1000;
            let mut test = Message::new("collector", String::new(), String::new(), at, at, "");
            test.event = "test".into();
            test.text = "Collector connection test".into();
            otlp::post_batch(&cfg.collector, &[test], &cfg.device, &cfg.headers).map_err(|e| {
                match e {
                    otlp::PostError::Partial(_) => "Receiver rejected the test record.".to_string(),
                    otlp::PostError::TooLarge => "Receiver rejected the test size.".to_string(),
                    otlp::PostError::Other(s) if s.starts_with("collector unreachable: ") => s,
                    otlp::PostError::Refused(s) | otlp::PostError::Other(s) => {
                        s.split(':').next().unwrap_or("Test failed").to_string()
                    }
                }
            })?;
            Ok(json!({"accepted":true}))
        }
        _ => Err("Expected show, save or test.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SAMPLE: &str = include_str!("../deploy/collector.toml");
    #[test]
    fn save_recovers_from_interrupted_write() {
        let dir = std::env::temp_dir().join(format!("save-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("collector.toml");
        fs::write(&path, "old").unwrap();
        fs::write(path.with_extension("toml.new"), "partial").unwrap();
        save(&path, "complete").unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "complete");
        fs::remove_dir_all(dir).unwrap();
    }
    fn form(text: &str) -> Form {
        Form {
            revision: describe(text).unwrap()["revision"].as_str().unwrap().into(),
            collector: "https://logs.example.org/v1/logs".into(),
            device: "personal".into(),
            enabled: [true, false, false],
            discord: None,
        }
    }
    #[test]
    fn form_preserves_advanced_settings() {
        let text = format!("{SAMPLE}\n# Keep this\n[telegram.visit]\nevery_minutes=20\n");
        let (updated, cfg) = apply(&text, form(&text)).unwrap();
        assert!(updated.contains("# Keep this"));
        assert_eq!(cfg.telegram_visit().unwrap().minutes, 20);
        assert_eq!(cfg.device, "personal");
        assert_eq!(
            describe(&updated).unwrap()["enabled"],
            json!([true, false, false])
        );
        assert!(apply(&updated, form(&text)).is_err());
    }
    #[test]
    fn never_forward_existing_headers_to_a_new_destination() {
        let text = format!("{SAMPLE}\n[headers]\nAuthorization='private'\n");
        assert!(!describe(&text).unwrap().to_string().contains("private"));
        assert!(apply(&text, form(&text)).is_err());
    }

    fn custom(text: &str, rules: &str) -> Form {
        let mut f = form(text);
        f.enabled[1] = true;
        f.discord = Some(DiscordEdit {
            all: false,
            dms: true,
            rules: rules.into(),
        });
        f
    }

    #[test]
    fn large_scopes_remain_startable_but_are_edited_in_the_file() {
        let channels = (100000..110000)
            .map(|i| format!("'{i}'"))
            .collect::<Vec<_>>()
            .join(",");
        let text =
            format!("{SAMPLE}\n[[discord.visit.capture]]\nserver='123'\nchannels=[{channels}]");
        let summary = describe(&text).unwrap();
        assert!(summary.to_string().len() < 65000);
        assert_eq!(summary["rules_file_only"], true);
        assert_eq!(summary["revision"].as_str().unwrap().len(), 64);
        let (saved, _) = apply(&text, form(&text)).unwrap();
        assert!(saved.contains(&channels));
    }

    #[test]
    fn selected_scope_is_passive_until_visits_are_enabled() {
        let rules =
            "[[capture]]\nserver='123'\nchannels=['234','345']\n[[capture]]\nserver='456'\n";
        let (text, cfg) = apply(SAMPLE, custom(SAMPLE, rules)).unwrap();
        assert!(cfg.visit().is_none());
        let scope = cfg.discord_scope().unwrap();
        assert!(scope.dms);
        assert_eq!(scope.capture.len(), 2);
        assert_eq!(scope.capture[0].channels, ["234", "345"]);
        let saved = describe(&text).unwrap();
        let (_, again) = apply(&text, custom(&text, saved["rules"].as_str().unwrap())).unwrap();
        assert_eq!(again.discord_scope().unwrap().capture, scope.capture);
    }

    #[test]
    fn only_explicit_all_clears_restrictions_and_keeps_unread_rules() {
        let s = format!(
            "{SAMPLE}\n[discord.visit]\nevery_minutes=17\n[[discord.visit.capture]]\nserver='123'\n[[discord.visit.keep_unread]]\nserver='123'\nchannels=['234']\n"
        );
        for bad in [
            "",
            "capture=[]",
            "[[capture]]\nserver='oops'",
            "[[capture]]\nserver='123'\nchannel=['456']",
            "[headers]\ntest='1'",
        ] {
            assert!(apply(&s, custom(&s, bad)).is_err(), "{bad}");
        }
        let mut f = custom(&s, "");
        f.discord.as_mut().unwrap().all = true;
        let (out, cfg) = apply(&s, f).unwrap();
        let visit = cfg.visit().unwrap();
        assert!(visit.capture.is_empty());
        assert_eq!(visit.every_minutes, 17.0);
        assert_eq!(visit.keep_unread[0].channels, ["234"]);
        assert_eq!(describe(&out).unwrap()["rules"], "");
    }
}

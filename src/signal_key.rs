//! Recovers the key of Signal's database on the phone, for `signal_db`.

use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// Signal's package, its preferences file and the sealed database secret inside it.
const PACKAGE: &str = "org.thoughtcrime.securesms";
const PREF: &str = "pref_database_encrypted_secret";

/// The unseal helper, embedded so it does not rely on the APK's lib/ extraction.
const UNSEAL_JAR: &[u8] = include_bytes!("../android/signal-unseal/build/signal-unseal.jar");
/// Where Signal's user can read the helper and only root can change it.
const STAGE: &str = "/data/local/android-collector";
/// Seconds the helper may take. Every other source waits for it.
const LIMIT: u32 = 15;

/// Recovers the database key on the phone. Reads Signal's sealed `{iv, data}` from its
/// shared_prefs, then runs the unseal helper (`android/signal-unseal`) as Signal's uid, where
/// the AndroidKeyStore key "SignalSecret" is bound.
pub fn recover_key() -> Result<String, String> {
    let home = format!("/data/data/{PACKAGE}");
    let prefs = format!("{home}/shared_prefs/{PACKAGE}_preferences.xml");
    let xml = fs::read_to_string(&prefs).map_err(|e| format!("{prefs}: {e}"))?;
    let (iv, data) = sealed_secret(&xml)?;
    let uid = fs::metadata(&home)
        .map_err(|e| format!("{home}: {e}"))?
        .uid();
    let jar = stage(Path::new(STAGE)).map_err(|e| format!("{STAGE}: {e}"))?;
    let out = limited(LIMIT, "/system/bin/app_process64")
        .arg(format!("-Djava.class.path={}", jar.display()))
        .args([
            "/system/bin",
            "dev.savid.signalunseal.SignalUnseal",
            &iv,
            &data,
        ])
        .uid(uid)
        .gid(uid)
        .output()
        .map_err(|e| format!("unseal helper: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = |start: &str| text.lines().find_map(|l| l.strip_prefix(start));
    line("DB_KEY_HEX=")
        .filter(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_string)
        .ok_or_else(|| {
            let why = line("RESULT ").unwrap_or("no result");
            format!("unseal helper: {why}, {}", out.status)
        })
}

/// A program that is killed when it takes too long.
fn limited(seconds: u32, program: &str) -> Command {
    let mut c = Command::new("timeout");
    c.args(["-s", "KILL", &seconds.to_string(), program]);
    c
}

/// Puts the helper in `dir`, unless it is there already.
fn stage(dir: &Path) -> std::io::Result<PathBuf> {
    let jar = dir.join("signal-unseal.jar");
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, Permissions::from_mode(0o755))?;
    if !fs::read(&jar).is_ok_and(|old| old == UNSEAL_JAR) {
        fs::write(&jar, UNSEAL_JAR)?;
    }
    fs::set_permissions(&jar, Permissions::from_mode(0o644))?;
    Ok(jar)
}

/// The sealed `{iv, data}` pair from Signal's preferences, as base64 strings.
fn sealed_secret(xml: &str) -> Result<(String, String), String> {
    let open = format!("name=\"{PREF}\"");
    let Some(start) = xml.find(&open).map(|i| i + open.len()) else {
        return Err(format!("no {PREF} in Signal preferences"));
    };
    let rest = &xml[start..];
    let Some(gt) = rest.find('>') else {
        return Err("malformed preferences".into());
    };
    let Some(end) = rest[gt..].find("</string>") else {
        return Err("malformed preferences".into());
    };
    let raw = &rest[gt + 1..gt + end];
    let unescaped = raw
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let v: Value = serde_json::from_str(&unescaped).map_err(|e| e.to_string())?;
    let field = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| format!("sealed secret has no {k}"))
    };
    Ok((field("iv")?, field("data")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_hangs_is_ended() {
        let start = std::time::Instant::now();
        let out = limited(1, "sleep").arg("60").output().unwrap();
        assert!(!out.status.success() && start.elapsed().as_secs() < 10);
        assert!(limited(5, "true").status().unwrap().success());
    }

    #[test]
    fn only_the_owner_can_change_the_staged_helper() {
        let dir = std::env::temp_dir().join(format!("signal-stage-{}", std::process::id()));
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let jar = stage(&dir).unwrap();
        // One that was left open, and damaged.
        fs::set_permissions(&dir, Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(&jar, Permissions::from_mode(0o666)).unwrap();
        fs::write(&jar, "other").unwrap();
        assert_eq!(stage(&dir).unwrap(), jar);
        assert_eq!((mode(&dir), mode(&jar)), (0o755, 0o644));
        assert_eq!(fs::read(&jar).unwrap(), UNSEAL_JAR);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_sealed_secret_is_read_from_the_preferences() {
        let xml = |value: &str| {
            format!(
                "<map><string name=\"other\">x</string><string name=\"{PREF}\">{value}</string></map>"
            )
        };
        let good = xml("{&quot;data&quot;:&quot;ZGF0YQ==&quot;,&quot;iv&quot;:&quot;aXY=&quot;}");
        assert_eq!(sealed_secret(&good), Ok(("aXY=".into(), "ZGF0YQ==".into())));
        for bad in [
            "<map/>".to_string(),
            xml(""),
            xml("{&quot;iv&quot;:&quot;aXY=&quot;}"),
        ] {
            assert!(sealed_secret(&bad).is_err());
        }
    }
}

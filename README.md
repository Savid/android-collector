# android-collector

Copies new Discord, Telegram and Signal messages from a rooted Android phone to your own
receiver as OpenTelemetry logs (OTLP/HTTP JSON). Files from Discord messages can go to your own
S3-compatible store. It runs on the phone as root and never sends messages. Tested on one Galaxy
Note10 with LineageOS on Android 16.

It can also open the apps on a schedule so that they load more. These visits, and automatic Signal
exports, need a program that drives the UI and is not published. Everything else works without it.

Use it only on your own phone, and follow the law on storing other people's messages. It is not
affiliated with these apps. Discord forbids automating user accounts, so its visits can cost you the
account. The receiver, `state_dir`, Signal exports and `--dry-run` output contain private
conversations in plain text.

## Install

Needs Android 10+ (arm64 or x86_64) and a root manager with `su -c`.

1. Install the APK from [Releases](https://github.com/Savid/android-collector/releases), or
   [build it](#build-and-release). Open **Collector**, tap **Set up** and grant root. This creates
   `/data/adb/android-collector/collector.toml` with all sources off.
2. **Set destination**: enter the full logs URL and a device name. **Send test** sends one record
   without any messages.
3. Choose sources, limit Discord with **Scope**, then **Save changes** and **Start collection**.
   The first run sends the history the apps already hold, including DMs and
   Telegram secret chats. Signal also needs `db = true`
   under `[signal]` in `collector.toml`; without it only manual exports are read.
4. On Magisk, **Settings → Enable boot** resumes a running collector after a reboot, once you
   have unlocked the phone.

Closing the app does not stop collection; **Stop collection** does, also across reboots. Edit
other settings in `collector.toml` as root while stopped, then tap **Settings → Reload**. With
custom `[headers]`, change the URL in the file too.

**Update:** stop collection, install the APK, **Enable boot** again, start.
**Uninstall:** stop collection and **Disable boot** first. Then delete `/data/adb/android-collector`,
which holds the settings, credentials and any unsent messages.

## Commands

`android-collector [-c collector.toml] <command>`

| Command | Does |
|---|---|
| `watch` | Runs until stopped: collects seconds after an app writes, and everything every 10 minutes. Also runs visits and file copies |
| `collect [--only telegram,discord,signal] [--dry-run]` | Runs once. `--dry-run` prints the records instead of sending them |
| `status` | Shows what was sent, what waits, and Discord channels without a known server |
| `visit [--sweep] [--plan]` | One Discord visit round. `--sweep` includes channels with nothing new |
| `telegram-visit [--plan]`, `signal-visit [--plan]` | One Telegram round, one Signal export |
| `files` | Copies waiting files now |

`--plan` only previews, without using the screen or sending anything.

## Configuration

Restart `watch` after an edit. Unknown settings are errors. An omitted source is off. A source table, or any table below it,
turns the source on unless it says `enabled = false`.

| Top level | Default | |
|---|---|---|
| `collector` | required | Logs URL with its path |
| `state_dir` | `state` | Queues and history. The sample uses `/data/adb/android-collector/state` |
| `device` | `phone` | Sent as `capture.device` |
| `root` | `/` | Where the phone's filesystem is |
| `[headers]` | none | Sent with every request |

| `[telegram]` | Default | |
|---|---|---|
| `account` | own user ID | `chat.account` |
| `package` | `org.telegram.messenger` | Visits need this one |
| `keep_self_destructing` | `false` | Also store messages with a timer |

| `[discord]` | Default | |
|---|---|---|
| `account` | empty | `chat.account` |
| `dms` | `false` | With a capture list, also collect DMs and group DMs |
| `[discord.channels]` | none | `"channel ID" = "server ID"` or `"dm"`, for channels `status` lists |

| `[signal]` | Default | |
|---|---|---|
| `account` | empty | `chat.account` |
| `db` | `false` | Read Signal's own database |
| `days_back` | `7` | How far the first database read goes back |
| `keep_self_destructing` | `false` | Also store disappearing messages (database only) |
| `export_dir` | `Download` | Folder in shared storage with manual `signal-export-*` folders |

### Discord scope

**Without a capture list, every server, channel and DM the app has cached is collected.** The
filter works without visits if you set `enabled = false`:

```toml
[discord.visit]
enabled = false
skip = ["1100000000000000013"]        # never collected or visited, nor its threads

[[discord.visit.capture]]
server = "1100000000000000010"
channels = ["1100000000000000011"]    # leave out for the whole server
```

Threads follow their parent channel, once Discord has shown which one that is. The app's **Scope** edits the same entries.

### Visits

The apps keep little of what nobody opens. Visits open them on a schedule so they load it. Discord
visits need a capture list. All need a `[screen]` table and the unpublished harness.

| `[discord.visit]` | Default | |
|---|---|---|
| `enabled` | `true` | `false` keeps only the filters |
| `every_minutes` | `10` | Varies by 30% |
| `days_back` | `7` | Load nothing older |
| `quiet_hours` | none | Such as `"01:00-07:00"`, phone time |
| `skip`, `[[discord.visit.capture]]` | none | See above |
| `[[discord.visit.keep_unread]]` | none | `server` and optional `channels` whose read position is protected |
| `restart` | `true` | Restart Discord at most hourly to sync read positions, and start it when it is not running |
| `home` | automatic | Captured, unprotected channel to restart into |

| `[telegram.visit]` | Default | |
|---|---|---|
| `every_minutes` | `12` | 1 to 1440 |
| `days_back` | `7` | Open only chats active since then |
| `quiet_hours` | none | |
| `chats` | all | List of marked IDs. **Also limits passive collection.** Users are positive, groups negative, channels `-100…` |
| `limit`, `scrolls` | `4`, `4` | Chats per round, and jumps or swipes per chat; 1 to 20 |

| `[signal.visit]` | Default | |
|---|---|---|
| `every_minutes` | required | 1 to 1440 |
| `quiet_hours` | none | |
| `confirm` | none | Command that answers Signal's PIN prompt |

Signal visits also need an explicit `enabled = true` under `[signal]`.

| `[screen]` | Default | |
|---|---|---|
| `lock_file` | required | `/data/adb/locks/screen.lock`. Create the folder as root, mode 0700 |
| `harness` | required | Absolute path of the harness |
| `use_timeout_on_usb` | `false` | On USB power with a dark panel, let Android time out instead of pressing Sleep. Needs `dark = true` and a configured but absent `light` file |
| `[screen.policy]` | required | Harness policy, see the sample. No `screen_lock` or `screen_idle_ms` |

### Files

Without `[files]`, records only hold names and links, and Discord's links expire after about a day.

| `[files]` | Default | |
|---|---|---|
| `endpoint`, `bucket` | required | Store URL without a path. Path-style addresses |
| `access_key_id`, `secret_access_key` | required | Allow only putting objects |
| `prefix` | empty | Such as `files/` |
| `region` | `us-east-1` | |
| `max_mb` | `500` | Larger files are not stored; 1 to 5000 |
| `metered` | `false` | Also use mobile data and metered Wi-Fi |

An object is named `<prefix><SHA-256>`, so equal files are stored once. The store must support
`If-None-Match: *`. A proxy must accept `max_mb` and keep the `Host` header. Attachments, stickers
and custom emoji are fetched only from Discord's CDN. Downloads pause when free space falls below
2 GB plus `max_mb`.

## Record format

| Event | Meaning |
|---|---|
| `chat.message`, `chat.edit` | A message, or its state after an edit. The body is the text |
| `chat.delete` | It is gone. No text. Never sent for Telegram |
| `chat.reaction` | Reaction counts changed. Use only the reactions |
| `chat.file` | A file was stored or is unavailable |
| `chat.health` | Hourly, per source |
| `chat.test` | **Send test** in the app |

The timestamp is the sending time. Resource attributes are `service.name` (`discord`, `telegram`,
`signal`, or `collector` for a test), `chat.account` and `capture.device`. All attributes are
strings. Empty ones are left out.

| Attribute | Value |
|---|---|
| `log.record.uid` | SHA-256 of the content |
| `chat.id`, `chat.name`, `channel.id`, `channel.name` | Server, group or DM; channel, topic or thread |
| `message.id`, `message.reply_to` | The app's IDs |
| `message.version` | Milliseconds: last edit, else sending time. For deletions and reactions, when seen |
| `author.id`, `author.name` | |
| `message.attachments`, `message.reactions` | JSON lists |
| `capture.source` | `app-db`, `http-cache` or `export` |
| `thread.parent` | Parent channel of a Discord thread |
| `signal.long_text_truncated` | The database had only the first 2 KB. An export brings the rest |

Others appear where they apply, such as `message.embeds`, `message.stickers`,
`message.forwarded_from` and `telegram.grouped_id`.

A `chat.file` record names its message and has `file.kind` (`attachment`, `sticker`, `emoji`),
`file.id`, `file.name`, and either `file.sha256`, `file.size` and `content.type` or `file.missing`
(`not found`, `too large`). A later record can supply a missing file.

**Reading it back.** Delivery is at least once. Per `log.record.uid`, keep the record with the
latest `observedTimeUnixNano`. A message's current state is its highest `message.version` among
message, edit and delete; its reactions come from the highest version of all. On a tie, delete
beats edit, edit beats message, then the latest observed wins.

### Receiver

Answer 2xx with an empty body, `{}` or an OTLP `partialSuccess`. Anything else leaves the batch
queued. A batch that is refused as too large or invalid (400, 413, 422, 500, or rejected records) is
halved until only the bad records remain, and those retry every half hour. While the receiver does
not answer, attempts drop to one every ten minutes. Redirects are not
followed. HTTPS trusts only public certificate authorities, so a private one does not work. Plain
HTTP is unencrypted: use it only locally or in a tunnel.

### Health

Alert when no `chat.health` arrives for a few hours, or on these (times are Unix seconds):

| Attribute | Watch for |
|---|---|
| `health.last_run` | Old: collection fails |
| `health.last_new` | Old: the app may be signed out |
| `health.queued` | Growing: the receiver refuses records |
| `health.unread` | Growing: the app changed its format |
| `health.files` | Growing: the store fails |
| `health.visit` | Last visit: `ok`, `failed`, `needs-auth`, `partial`, `pending`, `read-changed`, `busy`, `foreground`, `active`, `quiet` or `idle` |

## What to expect per app

Apps' files are copied and never written. Undelivered records stay in `state_dir` and are retried,
even after the app drops them.

**Discord**
- Only what the app stored or cached. Visits catch up on the last `days_back` days, not older history.
- A deletion is inferred when a message is missing from a cached page that should hold it.
- DMs and `keep_unread` channels are opened only once you have read them. A message that arrives
  while one is on screen can still become read; the collector tries to undo that and logs it if it cannot.
- At most five of the ten most recent DMs are visited per round.
- More than one account store disables visits, not passive collection.

**Telegram**
- Secret chats **are** collected, with `chat.id` `secret:<id>`, unless `[telegram.visit]` is present.
- View-once media, deletions, media files and full topic histories are not collected. Visits can mark chats read and
  skip chats with an auto-delete timer.

**Signal**
- `db = true` delivers within about a minute. A helper running as Signal's user gets the database
  key, which can open every message on the phone. The key is kept only in memory. Tested with Signal 8.38.5.
- Never collected: view-once messages, stories, polls, calls, contacts and scheduled messages.
- With `keep_self_destructing`, disappearing messages stay with the receiver after they are gone for
  everyone else. Without it, a timer also drops queued copies, but not delivered ones.
- A contact known only by number can get a new `chat.id` later.

### Signal exports

`[signal.visit]` makes Signal export its history, without media, into a private inbox app. It needs
the unpublished harness. With
`db = true` this runs only for long texts or when the database cannot be read.

```sh
android/signal-inbox/build.sh
adb install -r android/signal-inbox/build/inbox.apk
```

It needs English labels in Signal and Android's own file picker. Imported exports are deleted;
malformed ones are kept and block new ones. Manual exports in `export_dir` are read only without
`[signal.visit]`, and stay in place.

If the phone has a PIN, Signal asks for it each time. With
[android-device-guard](https://github.com/Savid/android-device-guard) and Signal in its `auto-confirm` file, set
`confirm = "/data/adb/android-device-guard/guard confirm"`. Otherwise scheduled visits report
`needs-auth` and wait a day; run `signal-visit` and answer the prompt within 3 minutes.

## Sharing the screen

Visits start only from the launcher, or from the visited app itself for Discord and Telegram, and
stop when another app comes to the front. They cannot tell that someone is using the same app. Every program that drives the screen must take an exclusive
flock on `lock_file`, and hold a shared one on `<lock_file>.intent` to ask a visit to yield. If
`<lock_file>.guard` exists, visits run only while the device guard holds it. Delete these
files only when removing the guard, not when it is stopped. Other harness sessions can set `screen_lock` to the same path
and `screen_idle_ms = 120000` in their own policy.

## Troubleshooting

Logs are in `/data/adb/android-collector`: `collector.log` (one older copy) and, with the app,
`supervisor.log`. For `status`, in `adb shell`:

```sh
su -c 'cd "$(dirname "$(pm path dev.savid.androidcollector | cut -d: -f2)")"/lib/*/ &&
  ./libcollector.so -c /data/adb/android-collector/collector.toml status'
```

| Symptom | Do |
|---|---|
| App shows **REQUESTED** | The worker is down and will restart if boot is enabled. Otherwise stop, then start |
| **Check settings** | Fix `collector.toml` and reload. Stop and Disable boot still work |
| Settings file missing | Stop, then restore it or **Set up** again |
| Discord messages stay pending | Add the channels `status` lists to `[discord.channels]` |
| Visits never run | Check `health.visit`, the launcher, `[screen]` and the guard |

## Backup

Keep `collector.toml`, `.managed`, whether `watch.requested` exists, and `state/state.db`. Copy the
database with SQLite's `.backup` or while stopped. Leave out PID, lock and socket files. Restore
before starting.

## Build and release

On Linux x86_64: JDK 17, Rust (rustup), a C compiler, Perl, Make, Android SDK platform 34,
build-tools 34.0.0 and NDK 27. Set `ANDROID_HOME` and
`ANDROID_NDK_HOME` if they are elsewhere.

```sh
rustup target add aarch64-linux-android x86_64-linux-android
android/signal-unseal/build.sh        # before cargo, which embeds it
cargo test --locked
android/controller/test-boot.sh
android/controller/build.sh           # android/controller/build/android-collector.apk
android/controller/release.sh         # from a clean checkout
```

The release goes to `target/releases/android-collector-v<version>/` with the APK, the arm64 binary,
`SOURCE` and `SHA256SUMS`. Builds create signing keys on first use: `~/.android/collector.jks` and
`~/.android/signal-inbox.jks`. Keep them; updates need the same
key, so an APK you built cannot update one from Releases, or the other way round.

Set the version in `Cargo.toml` and `AndroidManifest.xml`, and raise `versionCode` there. Pushing a tag
such as `v0.0.1` then builds the APK on GitHub and attaches it to a release. That needs the
signing key as the repository secret `KEYSTORE`: `base64 -w0 ~/.android/collector.jks`.

## License

[MIT](LICENSE). See also [third-party notices](THIRD_PARTY_NOTICES.md). The APK contains the licenses
of the libraries it is built with, in `assets/LICENSES.txt`.

mod common;

use android_collector::{collect, config::Config, discord, state::State};
use common::*;
use serde_json::json;
use std::fs;

#[test]
fn incomplete_cache_cannot_prove_deletions() {
    let dir = tmpdir();
    let cache = dir.join(DISCORD);
    fs::create_dir_all(&cache).unwrap();
    // An invalid endpoint keeps the outbox available for inspection.
    let cfg = Config::parse(&format!(
        "collector='unused'\nroot='{}'\nstate_dir='{}/state'\n[discord.channels]\n'6'='900'",
        dir.display(),
        dir.display()
    ))
    .unwrap();
    let scan = || {
        assert!(!collect::run(&cfg, &Default::default(), false, &mut |_| {}).unwrap());
    };
    let state = State::open(&cfg.state_dir.join("state.db")).unwrap();
    let msg = |id| {
        dmsg(
            id,
            "6",
            &alice_d(),
            "2026-01-01T00:00:00Z",
            "hello",
            json!({}),
        )
    };
    let url = format!("{API}/channels/6/messages?limit=50");
    okhttp_entry(
        &cache,
        &url,
        &json!([msg("7"), msg("8"), msg("9")]),
        200,
        100,
    );
    scan();
    assert_eq!(state.queued_count().unwrap(), 3);
    okhttp_entry(&cache, &url, &json!([msg("7"), msg("9")]), 200, 200);
    let other = format!("{API}/channels/6/messages?around=8");
    for damage in [
        "gzip",
        "json",
        "missing body",
        "missing metadata",
        "bad metadata",
        "short headers",
        "partial message",
    ] {
        let (key, _) = okhttp_entry(&cache, &other, &json!([msg("8")]), 200, 300);
        let meta = cache.join(format!("{key}.0"));
        let body = cache.join(format!("{key}.1"));
        match damage {
            "gzip" => fs::write(body, b"broken gzip").unwrap(),
            "json" => fs::write(body, gzip(b"[{")).unwrap(),
            "missing body" => fs::remove_file(body).unwrap(),
            "missing metadata" => fs::remove_file(meta).unwrap(),
            "partial message" => {
                let partial = json!([{"id": "8", "channel_id": "6", "content": "hello", "timestamp": "2026-01-01T00:00:00Z"}]);
                fs::write(body, gzip(partial.to_string().as_bytes())).unwrap()
            }
            "bad metadata" => fs::write(meta, b"unknown format").unwrap(),
            "short headers" => {
                fs::write(meta, format!("{other}\nGET\n0\nHTTP/1.1 200 OK\n2\n")).unwrap()
            }
            _ => unreachable!(),
        }
        scan();
        assert!(
            !state.delete_sent("discord", "900", "8").unwrap(),
            "{damage}"
        );
    }
    fs::remove_file(cache.join(format!("{}.0", cache_key(&other)))).unwrap();
    fs::remove_file(cache.join(format!("{}.1", cache_key(&other)))).unwrap();
    scan();
    assert!(state.delete_sent("discord", "900", "8").unwrap());
}

#[test]
fn pending_reactions_survive_eviction_and_older_pages() {
    let dir = tmpdir();
    let state = State::open(&dir.join("state.db")).unwrap();
    let msg = |count, ms| {
        let mut m = discord::to_message(&dmsg(
            "8",
            "6",
            &alice_d(),
            "2026-01-01T00:00:00Z",
            "hello",
            json!({"reactions":[{"emoji":{"name":"x"},"count":count}]}),
        ))
        .unwrap();
        m.reactions_ms = ms;
        m
    };
    state.stage_discord(&[], &[msg(5, 200)], &[]).unwrap();
    let mut merged = discord::Merged::new();
    discord::put(&mut merged, state.pending().unwrap().pop().unwrap());
    discord::put(&mut merged, msg(2, 100));
    state.learn_channel("6", "900", "", "guild").unwrap();
    let (mut ready, pending) = discord::resolve(merged.into_values().collect(), &state).unwrap();
    let baseline = discord::reaction_rows(&mut ready, &state, 300).unwrap();
    assert_eq!(ready[0].reactions[0]["count"], 5);
    state.stage_discord(&ready, &pending, &baseline).unwrap();
    assert_eq!(state.reaction_baseline("8").unwrap().1, 200);
}

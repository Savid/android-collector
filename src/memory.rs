//! What the last scan of an app saw, so that the next one handles only what changed.
//!
//! It lives in this process alone. A scan takes it, and gives it back only after everything it
//! found was saved. So a full scan follows every start and every failure, and one an hour
//! makes up for anything a partial one cannot see.

use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use rusqlite::types::ValueRef;

use crate::config::Config;
use crate::state::{Result, State};

const FULL: Duration = Duration::from_secs(3600);

/// Names this process in the state. Another state, or one another process used since, does
/// not hold what is remembered here.
static PROCESS: LazyLock<String> = LazyLock::new(|| {
    let started = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}-{}", std::process::id(), started.as_nanos())
});

struct Kept<T> {
    state: PathBuf,
    config: String,
    full: Instant,
    seen: T,
}

pub(crate) struct Memory<T> {
    name: &'static str,
    kept: Mutex<Vec<Kept<T>>>,
}

fn fingerprint(cfg: &Config) -> String {
    crate::sha256(format!("{cfg:?}"))
}

impl<T> Memory<T> {
    pub const fn new(name: &'static str) -> Self {
        Memory {
            name,
            kept: Mutex::new(Vec::new()),
        }
    }

    fn kept(&self) -> MutexGuard<'_, Vec<Kept<T>>> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What was seen, and when the last full scan was. None: scan everything.
    pub fn take(&self, cfg: &Config, st: &State) -> Result<Option<(T, Instant)>> {
        let mut all = self.kept();
        let Some(i) = all.iter().position(|k| k.state == cfg.state_dir) else {
            return Ok(None);
        };
        let k = all.swap_remove(i);
        let valid = k.config == fingerprint(cfg)
            && k.full.elapsed() < FULL
            && st.mark(self.name)?.as_ref() == Some(&*PROCESS);
        Ok(valid.then_some((k.seen, k.full)))
    }

    pub fn keep(&self, cfg: &Config, st: &State, seen: T, full: Instant) -> Result<()> {
        if st.mark(self.name)?.as_ref() != Some(&*PROCESS) {
            st.set_mark(self.name, &PROCESS)?;
        }
        self.kept().push(Kept {
            state: cfg.state_dir.clone(),
            config: fingerprint(cfg),
            full,
            seen,
        });
        Ok(())
    }
}

/// Tells one row's content from another's.
pub(crate) struct Digest(ring::digest::Context);

impl Digest {
    pub fn new() -> Self {
        Digest(ring::digest::Context::new(&ring::digest::SHA256))
    }

    pub fn add(&mut self, v: ValueRef) {
        let (kind, bytes): (u8, &[u8]) = match v {
            ValueRef::Null => (0, &[]),
            ValueRef::Integer(n) => (1, &n.to_le_bytes()),
            ValueRef::Real(n) => (2, &n.to_le_bytes()),
            ValueRef::Text(b) => (3, b),
            ValueRef::Blob(b) => (4, b),
        };
        self.0.update(&[kind]);
        self.0.update(&(bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }

    pub fn finish(self) -> u64 {
        let d = self.0.finish();
        d.as_ref()
            .iter()
            .take(8)
            .fold(0, |n, b| n << 8 | u64::from(*b))
    }
}

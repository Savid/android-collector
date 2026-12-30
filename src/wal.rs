//! Earlier states of a copied SQLite database, from its write-ahead log.
//!
//! An app can replace a row moments after writing it. The log still holds each transaction
//! until SQLite starts it over: <https://www.sqlite.org/fileformat2.html#the_write_ahead_log>.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

const HEADER: usize = 32;
const FRAME: usize = 24;

/// How far a log has been read. A log that started over has another salt.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Place {
    salt: [u8; 8],
    end: usize,
}

/// The log of a copied database, where it starts, and where each of its transactions ends.
pub(crate) struct Log {
    db: PathBuf,
    data: Vec<u8>,
    commits: Vec<Place>,
}

fn beside(db: &Path, suffix: &str) -> PathBuf {
    let mut p = db.as_os_str().to_owned();
    p.push(suffix);
    p.into()
}

fn commits(data: &[u8]) -> Vec<Place> {
    let word = |b: &[u8]| b.try_into().map_or(0, u32::from_be_bytes) as usize;
    let mut out = Vec::new();
    let Some((header, frames)) = data.split_at_checked(HEADER) else {
        return out;
    };
    let page = match word(&header[8..12]) {
        1 => 65536,
        n => n,
    };
    let mut salt = [0; 8];
    salt.copy_from_slice(&header[16..24]);
    let mut end = HEADER;
    for f in frames.chunks_exact(FRAME + page) {
        // What follows is left from before the log started over.
        if f[8..16] != header[16..24] {
            break;
        }
        end += f.len();
        if word(&f[4..8]) != 0 {
            if out.is_empty() {
                // The database itself holds the end of the log before this one.
                out.push(Place { salt, end: HEADER });
            }
            out.push(Place { salt, end });
        }
    }
    out
}

impl Log {
    /// Read this before SQLite opens the copy.
    pub fn read(db: &Path) -> Log {
        let data = std::fs::read(beside(db, "-wal")).unwrap_or_default();
        Log {
            db: db.to_owned(),
            commits: commits(&data),
            data,
        }
    }

    pub fn place(&self) -> Place {
        self.commits.last().copied().unwrap_or_default()
    }

    /// Opens the database as it was at each of these places after `last`, but for the newest.
    /// This rewrites the copy's log. A state that SQLite cannot read is passed over: part of
    /// the log may already be in the database itself.
    pub fn replay(
        &self,
        last: Place,
        mut read: impl FnMut(&Connection) -> rusqlite::Result<()>,
    ) -> std::io::Result<()> {
        let Some((_, earlier)) = self.commits.split_last() else {
            return Ok(());
        };
        for c in earlier {
            if c.salt == last.salt && c.end <= last.end {
                continue;
            }
            let _ = std::fs::remove_file(beside(&self.db, "-shm"));
            std::fs::write(beside(&self.db, "-wal"), &self.data[..c.end])?;
            let _ = crate::open_copy(&self.db).and_then(|db| read(&db));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_row_is_found_in_the_log() {
        let dir = std::env::temp_dir().join(format!("wal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = Connection::open(dir.join("app")).unwrap();
        app.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
            .unwrap();
        app.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES(0)")
            .unwrap();
        let write = |x: i64| assert_eq!(app.execute("UPDATE t SET x=?", [x]).unwrap(), 1);
        // The place reached, and what the row held in each earlier state since `last`.
        let read = |last: Place| {
            let copy = dir.join("copy");
            std::fs::copy(dir.join("app"), &copy).unwrap();
            std::fs::copy(dir.join("app-wal"), dir.join("copy-wal")).unwrap();
            let log = Log::read(&copy);
            let mut seen = vec![];
            log.replay(last, |db| {
                seen.push(db.query_row("SELECT x FROM t", [], |r| r.get::<_, i64>(0))?);
                Ok(())
            })
            .unwrap();
            (log.place(), seen)
        };
        (1..=3).for_each(write);
        let (place, seen) = read(Place::default());
        assert_eq!(seen, [0, 1, 2]); // 3 is what the database holds now
        assert_eq!(read(place), (place, vec![]));
        (4..=6).for_each(write);
        let (place, seen) = read(place);
        assert_eq!(seen, [4, 5]);
        // The log starts over, and is longer than before.
        app.query_row("PRAGMA wal_checkpoint(RESTART)", [], |_| Ok(()))
            .unwrap();
        (7..=17).for_each(write);
        assert_eq!(read(place).1, (6..=16).collect::<Vec<_>>());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

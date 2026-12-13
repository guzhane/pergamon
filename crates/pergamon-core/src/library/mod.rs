//! Writable SQLite WAL state database (`library.db`) for local profiles, bookmarks,
//! reading progress, annotations, local wiki articles, and user uploads.

pub mod annotations;
pub mod bookmarks;
pub mod profiles;
pub mod schema;
pub mod sync;
pub mod uploads;
pub mod wiki;

use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use argon2::password_hash::rand_core::{OsRng, RngCore};
use rusqlite::Connection;

use crate::error::Result;

pub use profiles::Profile;

const LIBRARY_PRAGMAS: &str = "\
PRAGMA journal_mode = WAL;\n\
PRAGMA synchronous = NORMAL;\n\
PRAGMA foreign_keys = ON;\n\
PRAGMA cache_size = -1024;\n\
PRAGMA busy_timeout = 5000;\n";

/// Handle to the local writable Pergamon `library.db` SQLite database.
pub struct LibraryDb {
    conn: Mutex<Connection>,
}

impl LibraryDb {
    /// Opens (or creates) `library.db` at `path`, creates parent directories if needed,
    /// enables WAL mode with Pi-friendly pragmas, and idempotently initializes the M2 schema.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let conn = Connection::open(path)?;
        conn.execute_batch(LIBRARY_PRAGMAS)?;
        schema::init_schema(&conn)?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Opens an in-memory `LibraryDb` initialized with the full M2 schema for testing.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(LIBRARY_PRAGMAS)?;
        schema::init_schema(&conn)?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Acquires exclusive access to the underlying SQLite connection, recovering cleanly
    /// if a previous holder panicked.
    pub fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

static UUIDV7_TS_SEQ: AtomicU64 = AtomicU64::new(0);
static UUIDV7_NONCE: AtomicU64 = AtomicU64::new(0);
static UUIDV7_SEED: OnceLock<[u8; 32]> = OnceLock::new();

/// Generates a strictly monotonic RFC 9562 UUIDv7 string using the current Unix millisecond
/// timestamp, a 12-bit atomic sub-millisecond sequence, and BLAKE3-mixed OS entropy.
#[must_use]
pub fn uuidv7() -> String {
    let now_ms = unix_timestamp_ms() & 0xFFFF_FFFF_FFFF;

    let mut prev = UUIDV7_TS_SEQ.load(Ordering::Relaxed);
    let (ts_ms, seq) = loop {
        let prev_ms = prev >> 12;
        let prev_seq = prev & 0x0FFF;
        let (next_ms, next_seq) = if now_ms > prev_ms {
            (now_ms, 0)
        } else if prev_seq < 0x0FFF {
            (prev_ms, prev_seq + 1)
        } else {
            (prev_ms.wrapping_add(1) & 0xFFFF_FFFF_FFFF, 0)
        };
        let next = (next_ms << 12) | next_seq;
        match UUIDV7_TS_SEQ.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => break (next_ms, next_seq as u16),
            Err(actual) => prev = actual,
        }
    };

    let seed = UUIDV7_SEED.get_or_init(|| {
        let mut buf = [0u8; 32];
        OsRng.fill_bytes(&mut buf);
        buf
    });
    let nonce = UUIDV7_NONCE.fetch_add(1, Ordering::Relaxed);

    let mut hasher = blake3::Hasher::new();
    hasher.update(seed);
    hasher.update(&ts_ms.to_be_bytes());
    hasher.update(&seq.to_be_bytes());
    hasher.update(&nonce.to_le_bytes());
    hasher.update(&std::process::id().to_le_bytes());
    let digest = hasher.finalize();
    let rand_bytes = digest.as_bytes();

    let ts_bytes = ts_ms.to_be_bytes();
    let mut bytes = [0u8; 16];
    bytes[0..6].copy_from_slice(&ts_bytes[2..8]);
    bytes[6] = 0x70 | ((seq >> 8) as u8 & 0x0F);
    bytes[7] = (seq & 0xFF) as u8;
    bytes[8] = 0x80 | (rand_bytes[0] & 0x3F);
    bytes[9..16].copy_from_slice(&rand_bytes[1..8]);

    format_uuid(&bytes)
}

/// Returns the current UTC timestamp formatted as RFC 3339 / ISO-8601 (`YYYY-MM-DDTHH:MM:SSZ`).
#[must_use]
pub fn utc_now_iso8601() -> String {
    format_unix_secs_iso8601(unix_timestamp_secs())
}

/// Formats a Unix timestamp in seconds as an ISO-8601 UTC string (`YYYY-MM-DDTHH:MM:SSZ`).
#[must_use]
pub fn format_unix_secs_iso8601(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's proleptic Gregorian civil_from_days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Serializes a list of taxonomy slugs as compact JSON for `library.db` metadata columns.
#[must_use]
pub fn encode_taxonomy_json(taxa: &[String]) -> String {
    serde_json::to_string(taxa).unwrap_or_else(|_| "[]".to_owned())
}

/// Deserializes a JSON array of taxonomy slugs stored in `library.db`, falling back to empty.
#[must_use]
pub fn decode_taxonomy_json(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

pub(crate) fn unix_timestamp_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn unix_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn format_uuid(bytes: &[u8; 16]) -> String {
    let mut out = String::with_capacity(36);
    for (idx, b) in bytes.iter().enumerate() {
        if matches!(idx, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::PathBuf;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("pergamon_library_{name}_{pid}_{seq}"));
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn open_creates_parent_dirs_enables_wal_and_is_idempotent() {
        let guard = TempDirGuard::new("wal");
        let db_path = guard.path.join("nested").join("data").join("library.db");

        {
            let db = LibraryDb::open(&db_path).expect("open LibraryDb");
            let conn = db.conn();

            let journal_mode: String = conn
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .expect("query journal_mode");
            assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

            let foreign_keys: i64 = conn
                .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
                .expect("query foreign_keys");
            assert_eq!(foreign_keys, 1);

            let busy_timeout: i64 = conn
                .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
                .expect("query busy_timeout");
            assert_eq!(busy_timeout, 5000);

            let cache_size: i64 = conn
                .query_row("PRAGMA cache_size", [], |row| row.get(0))
                .expect("query cache_size");
            assert_eq!(cache_size, -1024);
        }

        // Re-opening existing DB must succeed idempotently.
        let reopened = LibraryDb::open(&db_path).expect("reopen LibraryDb");
        assert!(reopened.list_profiles().expect("list profiles").is_empty());
    }

    #[test]
    fn uuidv7_format_uniqueness_and_strict_monotonicity() {
        let mut prev = String::new();
        let mut seen = HashSet::with_capacity(5000);

        for _ in 0..5000 {
            let id = uuidv7();
            assert_eq!(id.len(), 36);
            let bytes = id.as_bytes();
            assert_eq!(bytes[8], b'-');
            assert_eq!(bytes[13], b'-');
            assert_eq!(bytes[18], b'-');
            assert_eq!(bytes[23], b'-');
            assert_eq!(bytes[14], b'7', "UUID version nibble must be 7: {id}");
            assert!(
                matches!(bytes[19], b'8' | b'9' | b'a' | b'b'),
                "UUID variant nibble must be RFC 9562 (8/9/a/b): {id}"
            );
            assert!(
                id.bytes()
                    .all(|b| b == b'-' || matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "UUID must be lowercase hex: {id}"
            );
            if !prev.is_empty() {
                assert!(
                    id > prev,
                    "UUIDv7 must be strictly monotonic: {prev} -> {id}"
                );
            }
            assert!(seen.insert(id.clone()), "duplicate UUIDv7 generated: {id}");
            prev = id;
        }
    }

    #[test]
    fn iso8601_formatting_handles_epoch_leap_days_and_now() {
        assert_eq!(format_unix_secs_iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_unix_secs_iso8601(951_782_400),
            "2000-02-29T00:00:00Z"
        );
        assert_eq!(
            format_unix_secs_iso8601(1_709_210_096),
            "2024-02-29T12:34:56Z"
        );

        let now = utc_now_iso8601();
        assert_eq!(now.len(), 20);
        assert!(now.ends_with('Z'));
        assert_eq!(&now[4..5], "-");
        assert_eq!(&now[7..8], "-");
        assert_eq!(&now[10..11], "T");
        assert_eq!(&now[13..14], ":");
        assert_eq!(&now[16..17], ":");
    }

    #[test]
    fn taxonomy_json_roundtrips_and_handles_invalid_input() {
        let taxa = vec!["medicine/first-aid".to_owned(), "water".to_owned()];
        let encoded = encode_taxonomy_json(&taxa);
        assert_eq!(decode_taxonomy_json(&encoded), taxa);
        assert!(decode_taxonomy_json("not-json").is_empty());
    }
}

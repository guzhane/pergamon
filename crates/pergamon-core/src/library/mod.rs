//! Writable SQLite WAL state database (`library.db`) for local profiles, bookmarks,
//! reading progress, annotations, local wiki articles, and user uploads.

pub mod annotations;
pub mod bookmarks;
pub mod keeper_chats;
pub mod profiles;
pub mod schema;
pub mod sync;
pub mod uploads;
pub mod wiki;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use argon2::password_hash::rand_core::{OsRng, RngCore};
use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::error::Result;

pub use profiles::Profile;

const LIBRARY_PRAGMAS: &str = "\
PRAGMA journal_mode = WAL;\n\
PRAGMA synchronous = NORMAL;\n\
PRAGMA foreign_keys = ON;\n\
PRAGMA cache_size = -1024;\n\
PRAGMA busy_timeout = 5000;\n";

const LIBRARY_READER_PRAGMAS: &str = "\
PRAGMA journal_mode = WAL;\n\
PRAGMA foreign_keys = ON;\n\
PRAGMA cache_size = -1024;\n\
PRAGMA busy_timeout = 5000;\n\
PRAGMA query_only = ON;\n";

/// Handle to the local writable Pergamon `library.db` SQLite database.
///
/// File-backed databases maintain one serialized writer connection plus a 2-connection
/// read-only WAL pool so concurrent reads never stall behind write transactions.
pub struct LibraryDb {
    writer: Mutex<Connection>,
    readers: Option<[Mutex<Connection>; 2]>,
    next_reader: AtomicUsize,
    pub(crate) pin_failures: Mutex<HashMap<String, (u32, Instant)>>,
}

impl LibraryDb {
    /// Opens (or creates) `library.db` at `path`, creates parent directories if needed,
    /// enables WAL mode with Pi-friendly pragmas, initializes/migrates the schema, and
    /// opens a 2-connection read-only WAL pool.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let writer = Connection::open(path)?;
        writer.execute_batch(LIBRARY_PRAGMAS)?;
        schema::init_schema(&writer)?;

        let reader0 = Connection::open(path)?;
        reader0.execute_batch(LIBRARY_READER_PRAGMAS)?;
        let reader1 = Connection::open(path)?;
        reader1.execute_batch(LIBRARY_READER_PRAGMAS)?;

        Ok(Self {
            writer: Mutex::new(writer),
            readers: Some([Mutex::new(reader0), Mutex::new(reader1)]),
            next_reader: AtomicUsize::new(0),
            pin_failures: Mutex::new(HashMap::new()),
        })
    }

    /// Opens an in-memory `LibraryDb` initialized with the full M2 schema for testing.
    pub fn open_in_memory() -> Result<Self> {
        let writer = Connection::open_in_memory()?;
        writer.execute_batch(LIBRARY_PRAGMAS)?;
        schema::init_schema(&writer)?;

        Ok(Self {
            writer: Mutex::new(writer),
            readers: None,
            next_reader: AtomicUsize::new(0),
            pin_failures: Mutex::new(HashMap::new()),
        })
    }

    /// Acquires exclusive access to the underlying SQLite writer connection, recovering cleanly
    /// if a previous holder panicked.
    pub fn conn(&self) -> MutexGuard<'_, Connection> {
        self.writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Acquires a read-only WAL pool connection (round-robin across 2 readers for file-backed
    /// databases, falling back to the writer connection for `:memory:` databases).
    pub fn read_conn(&self) -> MutexGuard<'_, Connection> {
        if let Some(ref readers) = self.readers {
            let idx = self.next_reader.fetch_add(1, Ordering::Relaxed) % readers.len();
            readers[idx]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        } else {
            self.conn()
        }
    }
}

/// Fills `buf` with cryptographically secure random bytes from the OS CSPRNG.
pub fn fill_os_random(buf: &mut [u8]) {
    OsRng.fill_bytes(buf);
}

/// Starts a `BEGIN IMMEDIATE` write transaction so concurrent multi-process CLI and server
/// writes honor `busy_timeout = 5000ms` instead of failing immediately with `SQLITE_BUSY_SNAPSHOT`.
pub(crate) fn write_tx(conn: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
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
        fill_os_random(&mut buf);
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

    #[test]
    fn fill_os_random_populates_non_zero_unique_buffers() {
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        fill_os_random(&mut a);
        fill_os_random(&mut b);
        assert_ne!(a, [0u8; 32]);
        assert_ne!(b, [0u8; 32]);
        assert_ne!(a, b);
    }

    #[test]
    fn wal_read_pool_allows_concurrent_reads_during_active_write_transaction() {
        use std::sync::{Arc, Barrier};

        let guard = TempDirGuard::new("wal_concurrent");
        let db_path = guard.path.join("library.db");
        let db = Arc::new(LibraryDb::open(&db_path).expect("open WAL LibraryDb"));

        // Seed initial data before starting concurrent write transaction.
        let seeded = db
            .create_wiki_article(
                "Solar Still",
                Some("solar-still"),
                "Collect clean condensation.",
                "Ada",
                &["water".to_owned()],
                "init",
            )
            .expect("seed article");

        // Verify readers enforce query_only = ON.
        {
            let rconn = db.read_conn();
            let qo: i64 = rconn
                .query_row("PRAGMA query_only", [], |r| r.get(0))
                .expect("query_only");
            assert_eq!(qo, 1);
            let write_err = rconn.execute(
                "INSERT INTO profiles (profile_id, username, display_name, pin_hash, created_at) \
                 VALUES ('bad', 'bad', 'Bad', NULL, '2026-12-13T00:00:00Z')",
                [],
            );
            assert!(write_err.is_err(), "reader connection must be read-only");
        }

        let tx_started = Arc::new(Barrier::new(2));
        let read_done = Arc::new(Barrier::new(2));

        let db_writer = Arc::clone(&db);
        let b_start_w = Arc::clone(&tx_started);
        let b_done_w = Arc::clone(&read_done);

        let writer_handle = std::thread::spawn(move || {
            let mut conn = db_writer.conn();
            let tx = write_tx(&mut conn).expect("begin immediate write tx");
            tx.execute(
                "INSERT INTO profiles (profile_id, username, display_name, pin_hash, created_at) \
                 VALUES ('p-concurrent', 'concurrent', 'Concurrent', NULL, '2026-12-13T00:00:00Z')",
                [],
            )
            .expect("insert inside open write tx");

            // Signal reader thread that the IMMEDIATE write transaction is open and uncommitted.
            b_start_w.wait();
            // Wait until reader thread finishes reading via the WAL read pool.
            b_done_w.wait();

            tx.commit().expect("commit write tx");
        });

        // Wait until writer holds the writer mutex and an active IMMEDIATE write transaction.
        tx_started.wait();

        // Pure reads MUST succeed concurrently without blocking on the writer mutex!
        let fetched = db
            .get_wiki_article("solar-still")
            .expect("concurrent get_wiki_article")
            .expect("seeded article visible");
        assert_eq!(fetched.article.article_id, seeded.article.article_id);

        let hits = db
            .search_local_fts("condensation", Some("wiki"), 10)
            .expect("concurrent search_local_fts");
        assert_eq!(hits.len(), 1);

        // Uncommitted profile must NOT be visible to readers yet.
        assert!(
            db.list_profiles()
                .expect("concurrent list_profiles")
                .is_empty()
        );

        read_done.wait();
        writer_handle.join().expect("writer thread joined");

        // After commit, the new profile is visible to readers.
        let profiles = db.list_profiles().expect("list_profiles after commit");
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].username, "concurrent");
    }
}

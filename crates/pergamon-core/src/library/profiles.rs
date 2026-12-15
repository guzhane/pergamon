//! Optional local user profiles with Argon2id PIN hashing and BLAKE3-hashed session tokens.

use std::fmt::Write as _;
use std::io::{Error as IoError, ErrorKind};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::error::{PergamonError, Result};
use crate::library::{
    LibraryDb, fill_os_random, format_unix_secs_iso8601, unix_timestamp_secs, utc_now_iso8601,
    uuidv7, write_tx,
};

/// Default session lifetime: 30 days in seconds.
pub const SESSION_TTL_SECS: i64 = 30 * 86_400;

/// Maximum accepted PIN/passphrase length in bytes to prevent oversized Argon2id inputs.
pub const MAX_PIN_BYTES: usize = 256;

/// Maximum active sessions retained per profile (newest sessions are kept).
pub const MAX_SESSIONS_PER_PROFILE: usize = 16;

/// Consecutive failed PIN attempts before enforcing exponential cooldown.
const PIN_BACKOFF_THRESHOLD: u32 = 5;

/// Maximum tracked usernames in the in-memory failed-PIN backoff map.
const MAX_PIN_BACKOFF_ENTRIES: usize = 256;

/// Maximum per-username failed-PIN cooldown duration in seconds.
const MAX_PIN_BACKOFF_SECS: u64 = 15;

/// Pi-friendly Argon2id memory parameter (8 MiB) to avoid stalling or OOM on Raspberry Pi 3.
const ARGON2_M_COST_KIB: u32 = 8192;
const ARGON2_T_COST: u32 = 2;
const ARGON2_P_COST: u32 = 1;

/// Serializes Argon2id hashing/verification so peak Argon2 memory stays capped at ~8 MiB.
static ARGON2_LOCK: Mutex<()> = Mutex::new(());

/// A lightweight local reader profile stored in `library.db`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub profile_id: String,
    pub username: String,
    pub display_name: String,
    pub has_pin: bool,
    pub created_at: String,
}

impl LibraryDb {
    /// Creates a new local profile with a validated lowercase username and optional Argon2id-hashed PIN.
    pub fn create_profile(
        &self,
        username: &str,
        display_name: &str,
        pin: Option<&str>,
    ) -> Result<Profile> {
        let normalized_username = validate_and_normalize_username(username)?;
        let trimmed_display = display_name.trim();
        let final_display_name = if trimmed_display.is_empty() {
            normalized_username.clone()
        } else {
            if trimmed_display.chars().count() > 80 {
                return Err(invalid_input("display name must be 80 characters or fewer"));
            }
            trimmed_display.to_owned()
        };

        let pin_hash = match pin.filter(|p| !p.is_empty()) {
            Some(raw_pin) => {
                if raw_pin.len() > MAX_PIN_BYTES {
                    return Err(invalid_input(
                        "PIN or passphrase must be 256 bytes or fewer",
                    ));
                }
                Some(hash_pin(raw_pin)?)
            }
            None => None,
        };

        let profile_id = uuidv7();
        let created_at = utc_now_iso8601();

        let conn = self.conn();
        conn.execute(
            "INSERT INTO profiles (profile_id, username, display_name, pin_hash, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                profile_id,
                normalized_username,
                final_display_name,
                pin_hash,
                created_at,
            ],
        )
        .map_err(|err| match err {
            rusqlite::Error::SqliteFailure(sqlite_err, _)
                if sqlite_err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                PergamonError::Io(IoError::new(
                    ErrorKind::AlreadyExists,
                    format!("username '{normalized_username}' is already taken"),
                ))
            }
            other => PergamonError::Sqlite(other),
        })?;

        Ok(Profile {
            profile_id,
            username: normalized_username,
            display_name: final_display_name,
            has_pin: pin_hash.is_some(),
            created_at,
        })
    }

    /// Authenticates a local profile by username and optional PIN.
    ///
    /// Profiles without a PIN authenticate directly; PIN-protected profiles verify against Argon2id
    /// with bounded per-username exponential backoff after repeated consecutive failures.
    pub fn authenticate_profile(
        &self,
        username: &str,
        pin: Option<&str>,
    ) -> Result<Option<Profile>> {
        let normalized = username.trim().to_ascii_lowercase();
        if normalized.is_empty() || normalized.starts_with("sync-") {
            return Ok(None);
        }

        if self.is_pin_in_cooldown(&normalized) {
            return Ok(None);
        }

        let row: Option<(String, String, String, Option<String>, String)> = {
            let conn = self.read_conn();
            conn.query_row(
                "SELECT profile_id, username, display_name, pin_hash, created_at \
                 FROM profiles WHERE username = ?1",
                params![normalized],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?
        };

        let Some((profile_id, uname, display_name, stored_hash, created_at)) = row else {
            return Ok(None);
        };

        let has_pin = stored_hash.is_some();
        if let Some(hash_str) = stored_hash {
            let Some(raw_pin) = pin.filter(|p| !p.is_empty()) else {
                return Ok(None);
            };
            if raw_pin.len() > MAX_PIN_BYTES {
                return Ok(None);
            }
            if !verify_pin(raw_pin, &hash_str)? {
                self.record_pin_failure(&normalized);
                return Ok(None);
            }
            self.clear_pin_failures(&normalized);
        }

        Ok(Some(Profile {
            profile_id,
            username: uname,
            display_name,
            has_pin,
            created_at,
        }))
    }

    /// Changes or removes the Argon2id PIN for `profile_id`.
    ///
    /// If the profile currently has a PIN, `current_pin` must verify against the stored hash.
    /// Passing `new_pin = None` or `Some("")` removes the PIN.
    pub fn change_pin(
        &self,
        profile_id: &str,
        current_pin: Option<&str>,
        new_pin: Option<&str>,
    ) -> Result<()> {
        let profile_id = profile_id.trim();
        if profile_id.is_empty() {
            return Err(invalid_input("profile_id must not be empty"));
        }

        let row: Option<(String, Option<String>)> = {
            let conn = self.read_conn();
            conn.query_row(
                "SELECT username, pin_hash FROM profiles WHERE profile_id = ?1",
                params![profile_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        };

        let Some((username, stored_hash)) = row else {
            return Err(PergamonError::NotFound(format!("profile '{profile_id}'")));
        };
        if username.starts_with("sync-") {
            return Err(invalid_input(
                "sync-* attribution profiles cannot set or change a PIN",
            ));
        }

        if let Some(ref hash_str) = stored_hash {
            if self.is_pin_in_cooldown(&username) {
                return Err(PergamonError::Io(IoError::new(
                    ErrorKind::PermissionDenied,
                    "too many failed PIN attempts; please wait before trying again",
                )));
            }
            let Some(raw_current) = current_pin.filter(|p| !p.is_empty()) else {
                return Err(PergamonError::Io(IoError::new(
                    ErrorKind::PermissionDenied,
                    "current PIN is incorrect",
                )));
            };
            if raw_current.len() > MAX_PIN_BYTES {
                return Err(PergamonError::Io(IoError::new(
                    ErrorKind::PermissionDenied,
                    "current PIN is incorrect",
                )));
            }
            if !verify_pin(raw_current, hash_str)? {
                self.record_pin_failure(&username);
                return Err(PergamonError::Io(IoError::new(
                    ErrorKind::PermissionDenied,
                    "current PIN is incorrect",
                )));
            }
            self.clear_pin_failures(&username);
        }

        let new_hash = match new_pin.filter(|p| !p.is_empty()) {
            Some(raw_new) => {
                if raw_new.len() > MAX_PIN_BYTES {
                    return Err(invalid_input(
                        "PIN or passphrase must be 256 bytes or fewer",
                    ));
                }
                Some(hash_pin(raw_new)?)
            }
            None => None,
        };

        let mut conn = self.conn();
        let tx = write_tx(&mut conn)?;
        let updated = tx.execute(
            "UPDATE profiles SET pin_hash = ?1 WHERE profile_id = ?2 AND pin_hash IS ?3",
            params![new_hash, profile_id, stored_hash],
        )?;
        if updated != 1 {
            return Err(invalid_input(
                "profile PIN was modified concurrently or profile no longer exists",
            ));
        }
        tx.execute(
            "DELETE FROM sessions WHERE profile_id = ?1",
            params![profile_id],
        )?;
        tx.commit()?;

        self.clear_pin_failures(&username);
        Ok(())
    }

    /// Creates a new 30-day session for `profile_id`, storing only the BLAKE3 hash of the
    /// 32-byte random hex token in `library.db`, and pruning expired sessions plus any active
    /// sessions beyond the newest [`MAX_SESSIONS_PER_PROFILE`] (16) for `profile_id`.
    pub fn create_session(&self, profile_id: &str) -> Result<String> {
        let mut raw = [0u8; 32];
        fill_os_random(&mut raw);
        let token = hex_encode(&raw);
        let token_hash = blake3::hash(token.as_bytes());

        let now_secs = unix_timestamp_secs();
        let created_at = format_unix_secs_iso8601(now_secs);
        let expires_at = format_unix_secs_iso8601(now_secs.saturating_add(SESSION_TTL_SECS));

        let mut conn = self.conn();
        let tx = write_tx(&mut conn)?;
        let username: Option<String> = tx
            .query_row(
                "SELECT username FROM profiles WHERE profile_id = ?1",
                params![profile_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(username) = username else {
            return Err(PergamonError::NotFound(format!("profile '{profile_id}'")));
        };
        if username.starts_with("sync-") {
            return Err(invalid_input(
                "sync-* attribution profiles cannot create sessions",
            ));
        }
        tx.execute(
            "DELETE FROM sessions WHERE expires_at <= ?1",
            params![created_at],
        )?;
        tx.execute(
            "INSERT INTO sessions (token_hash, profile_id, created_at, expires_at) \
             VALUES (?1, ?2, ?3, ?4)",
            params![
                token_hash.as_bytes().as_slice(),
                profile_id,
                created_at,
                expires_at,
            ],
        )?;
        tx.execute(
            "DELETE FROM sessions \
             WHERE profile_id = ?1 \
               AND token_hash NOT IN ( \
                   SELECT token_hash FROM sessions \
                   WHERE profile_id = ?1 \
                   ORDER BY created_at DESC, rowid DESC \
                   LIMIT ?2 \
               )",
            params![profile_id, MAX_SESSIONS_PER_PROFILE as i64],
        )?;
        tx.commit()?;

        Ok(token)
    }

    /// Looks up the active (non-expired) profile associated with a raw session token.
    pub fn get_session_profile(&self, token: &str) -> Result<Option<Profile>> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }

        let token_hash = blake3::hash(trimmed.as_bytes());
        let now = utc_now_iso8601();

        let conn = self.read_conn();
        let profile = conn
            .query_row(
                "SELECT p.profile_id, p.username, p.display_name, p.pin_hash IS NOT NULL, p.created_at \
                 FROM sessions s \
                 INNER JOIN profiles p ON p.profile_id = s.profile_id \
                 WHERE s.token_hash = ?1 AND s.expires_at > ?2",
                params![token_hash.as_bytes().as_slice(), now],
                |r| {
                    Ok(Profile {
                        profile_id: r.get(0)?,
                        username: r.get(1)?,
                        display_name: r.get(2)?,
                        has_pin: r.get(3)?,
                        created_at: r.get(4)?,
                    })
                },
            )
            .optional()?;

        Ok(profile)
    }

    /// Deletes a session by raw token (no-op if the token does not exist).
    pub fn delete_session(&self, token: &str) -> Result<()> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return Ok(());
        }

        let token_hash = blake3::hash(trimmed.as_bytes());
        let conn = self.conn();
        conn.execute(
            "DELETE FROM sessions WHERE token_hash = ?1",
            params![token_hash.as_bytes().as_slice()],
        )?;
        Ok(())
    }

    /// Deletes all active sessions belonging to `profile_id`, returning the number removed.
    pub fn delete_all_sessions_for_profile(&self, profile_id: &str) -> Result<usize> {
        let profile_id = profile_id.trim();
        if profile_id.is_empty() {
            return Ok(0);
        }

        let conn = self.conn();
        let deleted = conn.execute(
            "DELETE FROM sessions WHERE profile_id = ?1",
            params![profile_id],
        )?;
        Ok(deleted)
    }

    /// Lists all local profiles ordered by creation time and username.
    pub fn list_profiles(&self) -> Result<Vec<Profile>> {
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT profile_id, username, display_name, pin_hash IS NOT NULL, created_at \
             FROM profiles \
             WHERE username NOT LIKE 'sync-%' \
             ORDER BY created_at ASC, username ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Profile {
                profile_id: r.get(0)?,
                username: r.get(1)?,
                display_name: r.get(2)?,
                has_pin: r.get(3)?,
                created_at: r.get(4)?,
            })
        })?;

        let mut profiles = Vec::new();
        for row in rows {
            profiles.push(row?);
        }
        Ok(profiles)
    }

    fn is_pin_in_cooldown(&self, normalized_username: &str) -> bool {
        let map = self
            .pin_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(&(failures, last_failed)) = map.get(normalized_username) else {
            return false;
        };
        if failures < PIN_BACKOFF_THRESHOLD {
            return false;
        }
        let cooldown = pin_backoff_duration(failures);
        last_failed.elapsed() < cooldown
    }

    fn record_pin_failure(&self, normalized_username: &str) {
        let mut map = self
            .pin_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        if let Some(entry) = map.get_mut(normalized_username) {
            entry.0 = entry.0.saturating_add(1);
            entry.1 = now;
            return;
        }
        if map.len() >= MAX_PIN_BACKOFF_ENTRIES {
            // 1. Prune stale/expired entries first.
            map.retain(|_, &mut (failures, last_failed)| {
                let stale_window = pin_backoff_duration(failures).max(Duration::from_secs(60));
                last_failed.elapsed() < stale_window
            });
        }
        if map.len() >= MAX_PIN_BACKOFF_ENTRIES {
            // 2. Prefer evicting non-cooldown entries (oldest first) so spraying single failures
            //    on unrelated usernames cannot evict an actively cooled-down target.
            let evict_key = map
                .iter()
                .filter(|(_, (failures, last_failed))| {
                    *failures < PIN_BACKOFF_THRESHOLD
                        || last_failed.elapsed() >= pin_backoff_duration(*failures)
                })
                .min_by_key(|(_, (_, ts))| *ts)
                .map(|(k, _)| k.clone())
                .or_else(|| {
                    map.iter()
                        .min_by_key(|(_, (_, ts))| *ts)
                        .map(|(k, _)| k.clone())
                });
            if let Some(oldest_key) = evict_key {
                map.remove(&oldest_key);
            }
        }
        map.insert(normalized_username.to_owned(), (1, now));
    }

    fn clear_pin_failures(&self, normalized_username: &str) {
        let mut map = self
            .pin_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.remove(normalized_username);
    }
}

fn pin_backoff_duration(failures: u32) -> Duration {
    let shift = failures.saturating_sub(PIN_BACKOFF_THRESHOLD).min(4);
    let secs = (1u64 << shift).min(MAX_PIN_BACKOFF_SECS);
    Duration::from_secs(secs)
}

fn validate_and_normalize_username(username: &str) -> Result<String> {
    let normalized = username.trim().to_ascii_lowercase();
    if normalized.is_empty() || normalized.len() > 32 {
        return Err(invalid_input(
            "username must be 1 to 32 characters (letters, digits, '-' or '_')",
        ));
    }
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(invalid_input(
            "username may only contain ASCII letters, digits, '-' or '_'",
        ));
    }
    if normalized.starts_with("sync-") {
        return Err(invalid_input(
            "usernames starting with 'sync-' are reserved for sneakernet sync attribution",
        ));
    }
    Ok(normalized)
}

fn argon2_instance() -> Result<Argon2<'static>> {
    let params = Params::new(ARGON2_M_COST_KIB, ARGON2_T_COST, ARGON2_P_COST, None)
        .map_err(|err| PergamonError::Io(IoError::other(format!("argon2 params error: {err}"))))?;
    Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}

fn hash_pin(pin: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    let argon2 = argon2_instance()?;
    let _guard = ARGON2_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let hash = argon2
        .hash_password(pin.as_bytes(), &salt)
        .map_err(|err| PergamonError::Io(IoError::other(format!("argon2 hash error: {err}"))))?;
    Ok(hash.to_string())
}

fn verify_pin(pin: &str, phc_hash: &str) -> Result<bool> {
    let parsed = match PasswordHash::new(phc_hash) {
        Ok(hash) => hash,
        Err(_) => return Ok(false),
    };
    let argon2 = argon2_instance()?;
    let _guard = ARGON2_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Ok(argon2.verify_password(pin.as_bytes(), &parsed).is_ok())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn invalid_input(msg: &str) -> PergamonError {
    PergamonError::Io(IoError::new(ErrorKind::InvalidInput, msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_and_authenticate_profile_without_pin() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let created = db
            .create_profile("Ada_Lovelace", "Ada Lovelace", None)
            .expect("create profile");
        assert_eq!(created.username, "ada_lovelace");
        assert_eq!(created.display_name, "Ada Lovelace");
        assert!(!created.has_pin);
        assert_eq!(created.profile_id.len(), 36);

        let authed = db
            .authenticate_profile("ADA_LOVELACE", None)
            .expect("authenticate")
            .expect("should succeed without pin");
        assert_eq!(authed, created);

        let authed_empty = db
            .authenticate_profile("ada_lovelace", Some(""))
            .expect("authenticate with empty pin")
            .expect("should succeed without pin");
        assert_eq!(authed_empty, created);
    }

    #[test]
    fn create_and_authenticate_profile_with_argon2id_pin() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let created = db
            .create_profile("galen", "Dr. Galen", Some("field-42"))
            .expect("create pin-protected profile");
        assert!(created.has_pin);

        // Verify Argon2id PHC string is stored, never plaintext PIN.
        let stored_hash: String = db
            .conn()
            .query_row(
                "SELECT pin_hash FROM profiles WHERE profile_id = ?1",
                params![created.profile_id],
                |r| r.get(0),
            )
            .expect("read pin_hash");
        assert!(stored_hash.starts_with("$argon2id$"));
        assert!(!stored_hash.contains("field-42"));

        // Correct PIN succeeds.
        let ok = db
            .authenticate_profile("galen", Some("field-42"))
            .expect("verify correct pin");
        assert_eq!(ok, Some(created));

        // Wrong or missing PIN is rejected.
        assert_eq!(
            db.authenticate_profile("galen", Some("wrong-pin"))
                .expect("verify wrong pin"),
            None
        );
        assert_eq!(
            db.authenticate_profile("galen", None)
                .expect("verify missing pin"),
            None
        );
        assert_eq!(
            db.authenticate_profile("galen", Some(""))
                .expect("verify empty pin"),
            None
        );
    }

    #[test]
    fn duplicate_and_invalid_usernames_are_rejected() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");

        assert!(db.create_profile("", "Empty", None).is_err());
        assert!(db.create_profile("   ", "Spaces", None).is_err());
        assert!(db.create_profile("bad name", "Space Inside", None).is_err());
        assert!(db.create_profile("bad@name", "At Sign", None).is_err());
        assert!(
            db.create_profile(&"a".repeat(33), "Too Long", None)
                .is_err()
        );

        db.create_profile("archivist", "Archivist", None)
            .expect("first create");
        let dup_err = db
            .create_profile("ARCHIVIST", "Duplicate", None)
            .expect_err("duplicate username must fail");
        assert!(
            matches!(dup_err, PergamonError::Io(ref io) if io.kind() == ErrorKind::AlreadyExists)
        );
    }

    #[test]
    fn session_lifecycle_hashes_tokens_and_respects_expiry() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let profile = db
            .create_profile("reader1", "Reader One", None)
            .expect("create profile");

        let token = db
            .create_session(&profile.profile_id)
            .expect("create session");
        assert_eq!(
            token.len(),
            64,
            "32-byte random token should be 64 hex chars"
        );

        // Ensure raw token is NOT stored in sessions table, only its 32-byte BLAKE3 hash.
        let stored_blob: Vec<u8> = db
            .conn()
            .query_row(
                "SELECT token_hash FROM sessions WHERE profile_id = ?1",
                params![profile.profile_id],
                |r| r.get(0),
            )
            .expect("read token_hash");
        assert_eq!(stored_blob.len(), 32);
        assert_eq!(
            stored_blob.as_slice(),
            blake3::hash(token.as_bytes()).as_bytes()
        );
        assert_ne!(stored_blob.as_slice(), token.as_bytes());

        // Active lookup succeeds.
        assert_eq!(
            db.get_session_profile(&token).expect("lookup session"),
            Some(profile.clone())
        );
        assert_eq!(
            db.get_session_profile("nonexistent-token")
                .expect("lookup bad token"),
            None
        );

        // Expired session returns None.
        let expired_token = db
            .create_session(&profile.profile_id)
            .expect("create second session");
        let expired_hash = blake3::hash(expired_token.as_bytes());
        db.conn()
            .execute(
                "UPDATE sessions SET expires_at = '2000-01-01T00:00:00Z' WHERE token_hash = ?1",
                params![expired_hash.as_bytes().as_slice()],
            )
            .expect("force expiry");
        assert_eq!(
            db.get_session_profile(&expired_token)
                .expect("lookup expired session"),
            None
        );

        // Deleting active session revokes it.
        db.delete_session(&token).expect("delete session");
        assert_eq!(
            db.get_session_profile(&token)
                .expect("lookup deleted session"),
            None
        );
    }

    #[test]
    fn list_profiles_returns_all_profiles_in_order() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let p1 = db.create_profile("alpha", "Alpha", None).expect("p1");
        let p2 = db.create_profile("beta", "", Some("1234")).expect("p2");
        assert_eq!(p2.display_name, "beta");

        let list = db.list_profiles().expect("list_profiles");
        assert_eq!(list, vec![p1, p2]);
    }

    #[test]
    fn create_session_prunes_expired_sessions() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let profile = db
            .create_profile("pruner", "Pruner", None)
            .expect("create profile");

        let expired_token = db
            .create_session(&profile.profile_id)
            .expect("create first session");
        let expired_hash = blake3::hash(expired_token.as_bytes());
        db.conn()
            .execute(
                "UPDATE sessions SET expires_at = '2000-01-01T00:00:00Z' WHERE token_hash = ?1",
                params![expired_hash.as_bytes().as_slice()],
            )
            .expect("expire first session");

        let active_token = db
            .create_session(&profile.profile_id)
            .expect("create second session");

        let total_rows: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
            .expect("count sessions");
        assert_eq!(total_rows, 1, "expired session row must be pruned");

        let expired_rows: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE token_hash = ?1",
                params![expired_hash.as_bytes().as_slice()],
                |r| r.get(0),
            )
            .expect("count expired session");
        assert_eq!(expired_rows, 0);

        assert_eq!(
            db.get_session_profile(&active_token)
                .expect("active session lookup"),
            Some(profile)
        );
    }

    #[test]
    fn oversized_pin_is_rejected_on_create_and_authenticate() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let too_long = "x".repeat(MAX_PIN_BYTES + 1);

        let err = db
            .create_profile("longpin", "Long Pin", Some(&too_long))
            .expect_err("oversized PIN must be rejected");
        assert!(matches!(err, PergamonError::Io(ref io) if io.kind() == ErrorKind::InvalidInput));

        let exact_max = "p".repeat(MAX_PIN_BYTES);
        let created = db
            .create_profile("maxpin", "Max Pin", Some(&exact_max))
            .expect("256-byte PIN should be accepted");
        assert_eq!(
            db.authenticate_profile("maxpin", Some(&exact_max))
                .expect("verify max-length PIN"),
            Some(created)
        );
        assert_eq!(
            db.authenticate_profile("maxpin", Some(&too_long))
                .expect("oversized PIN must return None without hashing"),
            None
        );
    }

    #[test]
    fn sync_prefix_usernames_are_rejected_on_registration() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        for reserved in ["sync-alice", "SYNC-Bob", "  sync-community  "] {
            let err = db
                .create_profile(reserved, "Imposter", None)
                .expect_err("sync-* username must be rejected");
            assert!(
                matches!(err, PergamonError::Io(ref io) if io.kind() == ErrorKind::InvalidInput),
                "expected InvalidInput for '{reserved}', got {err:?}"
            );
        }
    }

    #[test]
    fn pin_backoff_enforces_cooldown_after_five_failures_and_clears_on_success() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let profile = db
            .create_profile("guardian", "Guardian", Some("secret-77"))
            .expect("create profile");

        // 4 consecutive failures do not trigger cooldown yet -> correct PIN still works and clears count.
        for _ in 0..4 {
            assert_eq!(
                db.authenticate_profile("guardian", Some("wrong"))
                    .expect("wrong pin"),
                None
            );
        }
        assert_eq!(
            db.authenticate_profile("guardian", Some("secret-77"))
                .expect("correct pin before threshold"),
            Some(profile.clone())
        );

        // 5 consecutive failures trigger cooldown -> even the correct PIN is denied immediately.
        for _ in 0..5 {
            assert_eq!(
                db.authenticate_profile("guardian", Some("wrong"))
                    .expect("wrong pin"),
                None
            );
        }
        assert_eq!(
            db.authenticate_profile("guardian", Some("secret-77"))
                .expect("cooldown must block even correct PIN"),
            None
        );

        // Simulate cooldown elapsed -> correct PIN succeeds and resets failure count.
        {
            let mut map = db.pin_failures.lock().expect("lock pin_failures");
            if let Some(entry) = map.get_mut("guardian") {
                entry.1 = Instant::now() - Duration::from_secs(30);
            }
        }
        assert_eq!(
            db.authenticate_profile("guardian", Some("secret-77"))
                .expect("correct pin after cooldown"),
            Some(profile)
        );
        assert!(
            !db.pin_failures
                .lock()
                .expect("lock")
                .contains_key("guardian")
        );
    }

    #[test]
    fn session_cap_keeps_newest_sixteen_and_change_pin_and_delete_all_sessions_work() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let profile = db
            .create_profile("keeper_user", "Keeper", Some("old-pin"))
            .expect("create profile");

        let mut tokens = Vec::new();
        for _ in 0..20 {
            tokens.push(
                db.create_session(&profile.profile_id)
                    .expect("create session"),
            );
        }

        let total_rows: i64 = db
            .read_conn()
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE profile_id = ?1",
                params![profile.profile_id],
                |r| r.get(0),
            )
            .expect("count sessions");
        assert_eq!(total_rows, MAX_SESSIONS_PER_PROFILE as i64);

        // Oldest 4 tokens were pruned; newest 16 remain valid.
        for old in &tokens[..4] {
            assert_eq!(
                db.get_session_profile(old).expect("lookup pruned"),
                None,
                "oldest sessions beyond 16 must be pruned"
            );
        }
        for recent in &tokens[4..] {
            assert_eq!(
                db.get_session_profile(recent).expect("lookup active"),
                Some(profile.clone())
            );
        }

        // change_pin rejects wrong current PIN and updates on correct current PIN.
        assert!(
            db.change_pin(&profile.profile_id, Some("wrong"), Some("new-pin"))
                .is_err()
        );
        db.change_pin(&profile.profile_id, Some("old-pin"), Some("new-pin"))
            .expect("change_pin");
        assert_eq!(
            db.authenticate_profile("keeper_user", Some("old-pin"))
                .expect("old pin invalid"),
            None
        );
        assert!(
            db.authenticate_profile("keeper_user", Some("new-pin"))
                .expect("new pin valid")
                .is_some()
        );

        // Remove PIN completely.
        db.change_pin(&profile.profile_id, Some("new-pin"), None)
            .expect("remove pin");
        let no_pin = db
            .authenticate_profile("keeper_user", None)
            .expect("auth without pin")
            .expect("profile authenticated");
        assert!(!no_pin.has_pin);

        // `change_pin` revokes all existing sessions; creating a new session after `change_pin`
        // and calling `delete_all_sessions_for_profile` revokes it cleanly.
        assert_eq!(
            db.get_session_profile(&tokens[19])
                .expect("lookup after change_pin"),
            None
        );
        let fresh = db
            .create_session(&profile.profile_id)
            .expect("create fresh session");
        let removed = db
            .delete_all_sessions_for_profile(&profile.profile_id)
            .expect("delete_all_sessions_for_profile");
        assert_eq!(removed, 1);
        assert_eq!(
            db.get_session_profile(&fresh)
                .expect("lookup after revoke all"),
            None
        );
    }

    #[test]
    fn pin_backoff_active_cooldown_cannot_be_evicted_by_single_failure_spray_or_empty_pins() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let target = db
            .create_profile("target", "Target User", Some("correct-pin"))
            .expect("create target");

        // Missing/empty/oversized PIN attempts must NOT trigger cooldown (no zero-CPU lockout).
        let huge_pin = "x".repeat(MAX_PIN_BYTES + 1);
        for _ in 0..10 {
            assert_eq!(db.authenticate_profile("target", None).expect("none"), None);
            assert_eq!(
                db.authenticate_profile("target", Some("")).expect("empty"),
                None
            );
            assert_eq!(
                db.authenticate_profile("target", Some(&huge_pin))
                    .expect("oversized"),
                None
            );
        }
        assert_eq!(
            db.authenticate_profile("target", Some("correct-pin"))
                .expect("correct pin still works after empty/oversized attempts"),
            Some(target)
        );

        // Place `target` into active cooldown via 5 real Argon2id mismatches.
        for _ in 0..PIN_BACKOFF_THRESHOLD {
            assert_eq!(
                db.authenticate_profile("target", Some("wrong-pin"))
                    .expect("wrong pin"),
                None
            );
        }
        assert!(db.is_pin_in_cooldown("target"));

        // Spray 256 `failures == 1` entries on unrelated usernames: must NOT evict `target`!
        for i in 0..MAX_PIN_BACKOFF_ENTRIES {
            db.record_pin_failure(&format!("spray_{i}"));
        }
        assert!(
            db.is_pin_in_cooldown("target"),
            "active cooldown entry must survive 256 single-failure spray entries"
        );
        assert_eq!(
            db.authenticate_profile("target", Some("correct-pin"))
                .expect("still in cooldown"),
            None
        );
        assert!(db.pin_failures.lock().expect("lock").len() <= MAX_PIN_BACKOFF_ENTRIES);
    }

    #[test]
    fn sync_profiles_are_blocked_from_auth_sessions_pin_changes_and_listing() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let local = db
            .create_profile("local_user", "Local User", None)
            .expect("create local");
        db.conn()
            .execute(
                "INSERT INTO profiles (profile_id, username, display_name, pin_hash, created_at) \
                 VALUES ('sync-pid-1', 'sync-alice', 'Alice (Sync)', NULL, '2026-12-13T00:00:00Z')",
                [],
            )
            .expect("insert sync attribution profile");

        assert_eq!(
            db.authenticate_profile("sync-alice", None)
                .expect("auth sync-alice"),
            None
        );
        assert_eq!(
            db.authenticate_profile("SYNC-ALICE", None)
                .expect("auth uppercase sync"),
            None
        );
        assert!(
            db.create_session("sync-pid-1").is_err(),
            "sync-* profile must not create session"
        );
        assert!(
            db.change_pin("sync-pid-1", None, Some("1234")).is_err(),
            "sync-* profile must not set PIN"
        );

        let listed = db.list_profiles().expect("list_profiles");
        assert_eq!(listed, vec![local]);
    }

    #[test]
    fn change_pin_revokes_existing_sessions_and_rejects_concurrent_pin_mismatch() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let profile = db
            .create_profile("dana", "Dana", None)
            .expect("create profile");
        let tok1 = db.create_session(&profile.profile_id).expect("session 1");
        let tok2 = db.create_session(&profile.profile_id).expect("session 2");
        assert!(db.get_session_profile(&tok1).expect("get tok1").is_some());

        // Adding a PIN revokes all existing sessions.
        db.change_pin(&profile.profile_id, None, Some("secret-1"))
            .expect("set initial pin");
        assert_eq!(db.get_session_profile(&tok1).expect("tok1 revoked"), None);
        assert_eq!(db.get_session_profile(&tok2).expect("tok2 revoked"), None);

        // Changing a PIN also revokes sessions created under the old PIN.
        let tok3 = db.create_session(&profile.profile_id).expect("session 3");
        assert!(db.get_session_profile(&tok3).expect("get tok3").is_some());
        db.change_pin(&profile.profile_id, Some("secret-1"), Some("secret-2"))
            .expect("rotate pin");
        assert_eq!(db.get_session_profile(&tok3).expect("tok3 revoked"), None);
    }
}

//! Optional local user profiles with Argon2id PIN hashing and BLAKE3-hashed session tokens.

use std::fmt::Write as _;
use std::io::{Error as IoError, ErrorKind};
use std::sync::Mutex;

use argon2::password_hash::rand_core::{OsRng, RngCore};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::error::{PergamonError, Result};
use crate::library::{
    LibraryDb, format_unix_secs_iso8601, unix_timestamp_secs, utc_now_iso8601, uuidv7,
};

/// Default session lifetime: 30 days in seconds.
pub const SESSION_TTL_SECS: i64 = 30 * 86_400;

/// Maximum accepted PIN/passphrase length in bytes to prevent oversized Argon2id inputs.
pub const MAX_PIN_BYTES: usize = 256;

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
    /// Profiles without a PIN authenticate directly; PIN-protected profiles verify against Argon2id.
    pub fn authenticate_profile(
        &self,
        username: &str,
        pin: Option<&str>,
    ) -> Result<Option<Profile>> {
        let normalized = username.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return Ok(None);
        }

        let row: Option<(String, String, String, Option<String>, String)> = {
            let conn = self.conn();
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
                return Ok(None);
            }
        }

        Ok(Some(Profile {
            profile_id,
            username: uname,
            display_name,
            has_pin,
            created_at,
        }))
    }

    /// Creates a new 30-day session for `profile_id`, storing only the BLAKE3 hash of the
    /// 32-byte random hex token in `library.db`.
    pub fn create_session(&self, profile_id: &str) -> Result<String> {
        let mut raw = [0u8; 32];
        OsRng.fill_bytes(&mut raw);
        let token = hex_encode(&raw);
        let token_hash = blake3::hash(token.as_bytes());

        let now_secs = unix_timestamp_secs();
        let created_at = format_unix_secs_iso8601(now_secs);
        let expires_at = format_unix_secs_iso8601(now_secs.saturating_add(SESSION_TTL_SECS));

        let conn = self.conn();
        conn.execute(
            "DELETE FROM sessions WHERE expires_at <= ?1",
            params![created_at],
        )?;
        conn.execute(
            "INSERT INTO sessions (token_hash, profile_id, created_at, expires_at) \
             VALUES (?1, ?2, ?3, ?4)",
            params![
                token_hash.as_bytes().as_slice(),
                profile_id,
                created_at,
                expires_at,
            ],
        )?;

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

        let conn = self.conn();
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

    /// Lists all local profiles ordered by creation time and username.
    pub fn list_profiles(&self) -> Result<Vec<Profile>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT profile_id, username, display_name, pin_hash IS NOT NULL, created_at \
             FROM profiles ORDER BY created_at ASC, username ASC",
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
}

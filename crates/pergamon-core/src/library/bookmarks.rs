//! Bookmarks, reading lists, and reading progress (PGM-402).

use std::collections::HashMap;
use std::io::{Error as IoError, ErrorKind};

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::error::{PergamonError, Result};
use crate::library::{LibraryDb, utc_now_iso8601, uuidv7};

/// Default reading list name when none is provided.
pub const DEFAULT_LIST_NAME: &str = "Saved";

/// Maximum allowed character length for a reading list name.
pub const MAX_LIST_NAME_CHARS: usize = 64;

/// Maximum allowed character length for a bookmark or reading progress title.
pub const MAX_TITLE_CHARS: usize = 256;

/// Maximum allowed character length for identifier fields (`profile_id`, `pack_id`, `slug`).
pub const MAX_IDENTIFIER_CHARS: usize = 256;

/// A saved document bookmark belonging to a local reader profile and reading list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub bookmark_id: String,
    pub profile_id: String,
    pub pack_id: String,
    pub slug: String,
    pub title: String,
    pub list_name: String,
    pub created_at: String,
}

/// Per-profile reading or viewing progress for a document inside a mounted pack.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingProgress {
    pub profile_id: String,
    pub pack_id: String,
    pub slug: String,
    pub title: String,
    pub chapter_slug: Option<String>,
    pub scroll_percent: u8,
    pub video_secs: u64,
    pub updated_at: String,
}

/// Merged recent reading progress and bookmark entry for "Jump Back In" surfaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JumpBackInItem {
    pub pack_id: String,
    pub slug: String,
    pub title: String,
    pub chapter_slug: Option<String>,
    pub scroll_percent: Option<u8>,
    pub video_secs: Option<u64>,
    pub list_name: Option<String>,
    pub timestamp: String,
}

impl LibraryDb {
    /// Adds a bookmark for `profile_id`, normalizing an empty `list_name` to `"Saved"` and
    /// cleanly ignoring/upserting duplicate `(profile_id, pack_id, slug, list_name)` entries.
    pub fn add_bookmark(
        &self,
        profile_id: &str,
        pack_id: &str,
        slug: &str,
        title: &str,
        list_name: &str,
    ) -> Result<Bookmark> {
        let profile_id = require_non_empty(profile_id, "profile_id")?;
        let pack_id = require_non_empty(pack_id, "pack_id")?;
        let slug = require_non_empty(slug, "slug")?;
        let title = normalize_title(title, slug)?;
        let list_name = normalize_list_name(list_name)?;

        let bookmark_id = uuidv7();
        let created_at = utc_now_iso8601();

        let conn = self.conn();
        let saved = conn.query_row(
            "INSERT INTO bookmarks (bookmark_id, profile_id, pack_id, slug, title, list_name, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(profile_id, pack_id, slug, list_name) DO UPDATE SET \
                 title = excluded.title \
             RETURNING bookmark_id, profile_id, pack_id, slug, title, list_name, created_at",
            params![
                bookmark_id,
                profile_id,
                pack_id,
                slug,
                title,
                list_name,
                created_at,
            ],
            row_to_bookmark,
        )?;

        Ok(saved)
    }

    /// Removes a bookmark by `bookmark_id`, strictly scoped to `profile_id`.
    ///
    /// Returns `true` if a matching bookmark was deleted, `false` otherwise.
    pub fn remove_bookmark(&self, profile_id: &str, bookmark_id: &str) -> Result<bool> {
        let profile_id = profile_id.trim();
        let bookmark_id = bookmark_id.trim();
        if profile_id.is_empty() || bookmark_id.is_empty() {
            return Ok(false);
        }

        let conn = self.conn();
        let affected = conn.execute(
            "DELETE FROM bookmarks WHERE profile_id = ?1 AND bookmark_id = ?2",
            params![profile_id, bookmark_id],
        )?;
        Ok(affected > 0)
    }

    /// Removes a bookmark matching `(profile_id, pack_id, slug, list_name)`.
    ///
    /// An empty `list_name` is normalized to `"Saved"`.
    pub fn remove_bookmark_by_doc(
        &self,
        profile_id: &str,
        pack_id: &str,
        slug: &str,
        list_name: &str,
    ) -> Result<bool> {
        let profile_id = profile_id.trim();
        let pack_id = pack_id.trim();
        let slug = slug.trim();
        if profile_id.is_empty() || pack_id.is_empty() || slug.is_empty() {
            return Ok(false);
        }
        let normalized_list = match list_name.trim() {
            "" => DEFAULT_LIST_NAME,
            other => other,
        };

        let conn = self.conn();
        let affected = conn.execute(
            "DELETE FROM bookmarks \
             WHERE profile_id = ?1 AND pack_id = ?2 AND slug = ?3 AND list_name = ?4",
            params![profile_id, pack_id, slug, normalized_list],
        )?;
        Ok(affected > 0)
    }

    /// Lists bookmarks for `profile_id` ordered newest first, optionally filtered by `list_name`.
    pub fn list_bookmarks(
        &self,
        profile_id: &str,
        list_name: Option<&str>,
    ) -> Result<Vec<Bookmark>> {
        let profile_id = profile_id.trim();
        if profile_id.is_empty() {
            return Ok(Vec::new());
        }

        let list_filter = list_name.map(str::trim).filter(|s| !s.is_empty());
        let conn = self.read_conn();

        let mut bookmarks = Vec::new();
        if let Some(list) = list_filter {
            let mut stmt = conn.prepare(
                "SELECT bookmark_id, profile_id, pack_id, slug, title, list_name, created_at \
                 FROM bookmarks \
                 WHERE profile_id = ?1 AND list_name = ?2 \
                 ORDER BY created_at DESC, bookmark_id DESC",
            )?;
            let rows = stmt.query_map(params![profile_id, list], row_to_bookmark)?;
            for row in rows {
                bookmarks.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT bookmark_id, profile_id, pack_id, slug, title, list_name, created_at \
                 FROM bookmarks \
                 WHERE profile_id = ?1 \
                 ORDER BY created_at DESC, bookmark_id DESC",
            )?;
            let rows = stmt.query_map(params![profile_id], row_to_bookmark)?;
            for row in rows {
                bookmarks.push(row?);
            }
        }

        Ok(bookmarks)
    }

    /// Returns distinct reading list names for `profile_id`, sorted alphabetically.
    pub fn list_reading_list_names(&self, profile_id: &str) -> Result<Vec<String>> {
        let profile_id = profile_id.trim();
        if profile_id.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT list_name FROM bookmarks \
             WHERE profile_id = ?1 \
             ORDER BY list_name ASC",
        )?;
        let rows = stmt.query_map(params![profile_id], |r| r.get::<_, String>(0))?;

        let mut names = Vec::new();
        for row in rows {
            names.push(row?);
        }
        Ok(names)
    }

    /// Returns `true` if `profile_id` has bookmarked `(pack_id, slug)` in any reading list.
    pub fn is_bookmarked(&self, profile_id: &str, pack_id: &str, slug: &str) -> Result<bool> {
        let profile_id = profile_id.trim();
        let pack_id = pack_id.trim();
        let slug = slug.trim();
        if profile_id.is_empty() || pack_id.is_empty() || slug.is_empty() {
            return Ok(false);
        }

        let conn = self.read_conn();
        let exists: bool = conn.query_row(
            "SELECT EXISTS( \
                 SELECT 1 FROM bookmarks \
                 WHERE profile_id = ?1 AND pack_id = ?2 AND slug = ?3 \
             )",
            params![profile_id, pack_id, slug],
            |r| r.get(0),
        )?;
        Ok(exists)
    }

    /// Inserts or updates reading progress for `(profile_id, pack_id, slug)`, clamping
    /// `scroll_percent` to `0..=100`.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_reading_progress(
        &self,
        profile_id: &str,
        pack_id: &str,
        slug: &str,
        title: &str,
        chapter_slug: Option<&str>,
        scroll_percent: u8,
        video_secs: u64,
    ) -> Result<ReadingProgress> {
        let profile_id = require_non_empty(profile_id, "profile_id")?;
        let pack_id = require_non_empty(pack_id, "pack_id")?;
        let slug = require_non_empty(slug, "slug")?;
        let title = normalize_title(title, slug)?;

        let chapter_slug = match chapter_slug.map(str::trim).filter(|s| !s.is_empty()) {
            Some(ch) => {
                if ch.chars().count() > MAX_TITLE_CHARS {
                    return Err(invalid_input(
                        "chapter_slug must be 256 characters or fewer",
                    ));
                }
                Some(ch.to_owned())
            }
            None => None,
        };

        let clamped_scroll = scroll_percent.min(100);
        let clamped_video_secs = video_secs.min(i64::MAX as u64);
        let updated_at = utc_now_iso8601();

        let conn = self.conn();
        conn.execute(
            "INSERT INTO reading_progress \
             (profile_id, pack_id, slug, title, chapter_slug, scroll_percent, video_secs, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(profile_id, pack_id, slug) DO UPDATE SET \
                 title = excluded.title, \
                 chapter_slug = excluded.chapter_slug, \
                 scroll_percent = excluded.scroll_percent, \
                 video_secs = excluded.video_secs, \
                 updated_at = excluded.updated_at",
            params![
                profile_id,
                pack_id,
                slug,
                title,
                chapter_slug,
                i64::from(clamped_scroll),
                clamped_video_secs as i64,
                updated_at,
            ],
        )?;

        Ok(ReadingProgress {
            profile_id: profile_id.to_owned(),
            pack_id: pack_id.to_owned(),
            slug: slug.to_owned(),
            title,
            chapter_slug,
            scroll_percent: clamped_scroll,
            video_secs: clamped_video_secs,
            updated_at,
        })
    }

    /// Lists reading progress entries for `profile_id` ordered most recently updated first.
    pub fn list_reading_progress(
        &self,
        profile_id: &str,
        limit: usize,
    ) -> Result<Vec<ReadingProgress>> {
        let profile_id = profile_id.trim();
        if profile_id.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }

        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT profile_id, pack_id, slug, title, chapter_slug, scroll_percent, video_secs, updated_at \
             FROM reading_progress \
             WHERE profile_id = ?1 \
             ORDER BY updated_at DESC, pack_id ASC, slug ASC \
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![profile_id, limit_i64], row_to_reading_progress)?;

        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }
        Ok(items)
    }

    /// Returns merged recent reading progress and bookmarks for `profile_id`, deduplicated by
    /// `(pack_id, slug)`, ordered by most recent timestamp, and capped at `limit`.
    pub fn jump_back_in(&self, profile_id: &str, limit: usize) -> Result<Vec<JumpBackInItem>> {
        let profile_id = profile_id.trim();
        if profile_id.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }

        let prog_limit = limit.clamp(1, 500) as i64;
        let bm_limit = limit.saturating_mul(4).clamp(16, 500) as i64;

        let conn = self.read_conn();
        let mut stmt = conn.prepare(
            "SELECT pack_id, slug, title, chapter_slug, scroll_percent, video_secs, list_name, ts \
             FROM ( \
                 SELECT rp.pack_id AS pack_id, \
                        rp.slug AS slug, \
                        rp.title AS title, \
                        rp.chapter_slug AS chapter_slug, \
                        rp.scroll_percent AS scroll_percent, \
                        rp.video_secs AS video_secs, \
                        (SELECT b.list_name FROM bookmarks b \
                         WHERE b.profile_id = rp.profile_id \
                           AND b.pack_id = rp.pack_id \
                           AND b.slug = rp.slug \
                         ORDER BY b.created_at DESC, b.bookmark_id DESC \
                         LIMIT 1) AS list_name, \
                        rp.updated_at AS ts \
                 FROM reading_progress rp \
                 WHERE rp.profile_id = ?1 \
                 ORDER BY rp.updated_at DESC, rp.pack_id ASC, rp.slug ASC \
                 LIMIT ?2 \
             ) \
             UNION ALL \
             SELECT pack_id, slug, title, chapter_slug, scroll_percent, video_secs, list_name, ts \
             FROM ( \
                 SELECT b.pack_id AS pack_id, \
                        b.slug AS slug, \
                        b.title AS title, \
                        rp.chapter_slug AS chapter_slug, \
                        rp.scroll_percent AS scroll_percent, \
                        rp.video_secs AS video_secs, \
                        b.list_name AS list_name, \
                        b.created_at AS ts \
                 FROM ( \
                     SELECT profile_id, pack_id, slug, title, list_name, created_at \
                     FROM bookmarks \
                     WHERE profile_id = ?1 \
                     ORDER BY created_at DESC, bookmark_id DESC \
                     LIMIT ?3 \
                 ) b \
                 LEFT JOIN reading_progress rp \
                   ON rp.profile_id = b.profile_id \
                  AND rp.pack_id = b.pack_id \
                  AND rp.slug = b.slug \
             )",
        )?;

        let rows = stmt.query_map(params![profile_id, prog_limit, bm_limit], |r| {
            let raw_scroll: Option<i64> = r.get(4)?;
            let raw_video: Option<i64> = r.get(5)?;
            Ok(JumpBackInItem {
                pack_id: r.get(0)?,
                slug: r.get(1)?,
                title: r.get(2)?,
                chapter_slug: r.get(3)?,
                scroll_percent: raw_scroll.map(|v| v.clamp(0, 100) as u8),
                video_secs: raw_video.map(|v| v.max(0) as u64),
                list_name: r.get(6)?,
                timestamp: r.get(7)?,
            })
        })?;

        let mut merged: HashMap<(String, String), JumpBackInItem> = HashMap::new();
        for row in rows {
            let item = row?;
            let key = (item.pack_id.clone(), item.slug.clone());
            if let Some(existing) = merged.get_mut(&key) {
                if existing.list_name.is_none() && item.list_name.is_some() {
                    existing.list_name = item.list_name;
                }
                if existing.scroll_percent.is_none() && item.scroll_percent.is_some() {
                    existing.scroll_percent = item.scroll_percent;
                    existing.video_secs = item.video_secs;
                    existing.chapter_slug = item.chapter_slug;
                }
                if item.timestamp > existing.timestamp {
                    existing.timestamp = item.timestamp;
                    existing.title = item.title;
                }
            } else {
                merged.insert(key, item);
            }
        }

        let mut items: Vec<JumpBackInItem> = merged.into_values().collect();
        items.sort_by(|a, b| {
            b.timestamp
                .cmp(&a.timestamp)
                .then_with(|| b.scroll_percent.is_some().cmp(&a.scroll_percent.is_some()))
                .then_with(|| a.pack_id.cmp(&b.pack_id))
                .then_with(|| a.slug.cmp(&b.slug))
        });
        items.truncate(limit);

        Ok(items)
    }
}

fn row_to_bookmark(r: &rusqlite::Row<'_>) -> rusqlite::Result<Bookmark> {
    Ok(Bookmark {
        bookmark_id: r.get(0)?,
        profile_id: r.get(1)?,
        pack_id: r.get(2)?,
        slug: r.get(3)?,
        title: r.get(4)?,
        list_name: r.get(5)?,
        created_at: r.get(6)?,
    })
}

fn row_to_reading_progress(r: &rusqlite::Row<'_>) -> rusqlite::Result<ReadingProgress> {
    let raw_scroll: i64 = r.get(5)?;
    let raw_video: i64 = r.get(6)?;
    Ok(ReadingProgress {
        profile_id: r.get(0)?,
        pack_id: r.get(1)?,
        slug: r.get(2)?,
        title: r.get(3)?,
        chapter_slug: r.get(4)?,
        scroll_percent: raw_scroll.clamp(0, 100) as u8,
        video_secs: raw_video.max(0) as u64,
        updated_at: r.get(7)?,
    })
}

fn require_non_empty<'a>(value: &'a str, field: &str) -> Result<&'a str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(invalid_input(&format!("{field} must not be empty")));
    }
    if trimmed.chars().count() > MAX_IDENTIFIER_CHARS {
        return Err(invalid_input(&format!(
            "{field} must be {MAX_IDENTIFIER_CHARS} characters or fewer"
        )));
    }
    Ok(trimmed)
}

fn normalize_list_name(list_name: &str) -> Result<String> {
    let trimmed = list_name.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_LIST_NAME.to_owned());
    }
    if trimmed.chars().count() > MAX_LIST_NAME_CHARS {
        return Err(invalid_input("list_name must be 64 characters or fewer"));
    }
    Ok(trimmed.to_owned())
}

fn normalize_title(title: &str, fallback_slug: &str) -> Result<String> {
    let trimmed = title.trim();
    let candidate = if trimmed.is_empty() {
        fallback_slug
    } else {
        trimmed
    };
    if candidate.chars().count() > MAX_TITLE_CHARS {
        return Err(invalid_input("title must be 256 characters or fewer"));
    }
    Ok(candidate.to_owned())
}

fn invalid_input(msg: &str) -> PergamonError {
    PergamonError::Io(IoError::new(ErrorKind::InvalidInput, msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_profile(db: &LibraryDb, username: &str) -> String {
        db.create_profile(username, username, None)
            .expect("create profile")
            .profile_id
    }

    #[test]
    fn add_duplicate_and_remove_bookmarks_with_default_list() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let pid = create_test_profile(&db, "ada");

        // Empty list_name normalizes to "Saved".
        let first = db
            .add_bookmark(&pid, "med-pack", "wound-care", "Wound Care", "   ")
            .expect("add bookmark");
        assert_eq!(first.list_name, "Saved");
        assert_eq!(first.title, "Wound Care");
        assert_eq!(first.bookmark_id.len(), 36);
        assert!(
            db.is_bookmarked(&pid, "med-pack", "wound-care")
                .expect("is_bookmarked")
        );

        // Duplicate (profile_id, pack_id, slug, list_name) is handled cleanly without error,
        // preserving bookmark_id and created_at.
        let dup = db
            .add_bookmark(
                &pid,
                "med-pack",
                "wound-care",
                "Emergency Wound Care",
                "Saved",
            )
            .expect("duplicate bookmark should upsert cleanly");
        assert_eq!(dup.bookmark_id, first.bookmark_id);
        assert_eq!(dup.created_at, first.created_at);
        assert_eq!(dup.title, "Emergency Wound Care");

        let all = db.list_bookmarks(&pid, None).expect("list_bookmarks");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0], dup);

        // Remove by bookmark_id.
        assert!(
            db.remove_bookmark(&pid, &first.bookmark_id)
                .expect("remove_bookmark")
        );
        assert!(
            !db.remove_bookmark(&pid, &first.bookmark_id)
                .expect("second remove returns false")
        );
        assert!(
            !db.is_bookmarked(&pid, "med-pack", "wound-care")
                .expect("is_bookmarked after remove")
        );
    }

    #[test]
    fn custom_reading_lists_sorting_filtering_and_remove_by_doc() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let pid = create_test_profile(&db, "galen");

        let b1 = db
            .add_bookmark(&pid, "med-pack", "triage", "Field Triage", "Water & Med")
            .expect("b1");
        let b2 = db
            .add_bookmark(&pid, "agri-pack", "compost", "Composting", "Agriculture")
            .expect("b2");
        let b3 = db
            .add_bookmark(&pid, "med-pack", "triage", "Field Triage", "Emergency")
            .expect("b3");

        let lists = db
            .list_reading_list_names(&pid)
            .expect("list_reading_list_names");
        assert_eq!(lists, vec!["Agriculture", "Emergency", "Water & Med"]);

        // Newest first (UUIDv7 tie-breaker guarantees strict ordering even in the same second).
        let all = db.list_bookmarks(&pid, None).expect("all bookmarks");
        assert_eq!(all, vec![b3.clone(), b2.clone(), b1.clone()]);

        // Filter by list name.
        let agri = db
            .list_bookmarks(&pid, Some("Agriculture"))
            .expect("filter Agriculture");
        assert_eq!(agri, vec![b2]);

        // Remove by doc only deletes from the specified list.
        assert!(
            db.remove_bookmark_by_doc(&pid, "med-pack", "triage", "Emergency")
                .expect("remove_bookmark_by_doc")
        );
        assert!(
            db.is_bookmarked(&pid, "med-pack", "triage")
                .expect("still bookmarked in Water & Med")
        );
        assert!(
            db.remove_bookmark_by_doc(&pid, "med-pack", "triage", "Water & Med")
                .expect("remove second list entry")
        );
        assert!(
            !db.is_bookmarked(&pid, "med-pack", "triage")
                .expect("no longer bookmarked")
        );
    }

    #[test]
    fn bookmarks_enforce_max_lengths_and_profile_isolation() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let alice = create_test_profile(&db, "alice");
        let bob = create_test_profile(&db, "bob");

        // Max length checks.
        let long_list = "L".repeat(MAX_LIST_NAME_CHARS + 1);
        assert!(matches!(
            db.add_bookmark(&alice, "p", "s", "Title", &long_list),
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));
        let long_title = "T".repeat(MAX_TITLE_CHARS + 1);
        assert!(matches!(
            db.add_bookmark(&alice, "p", "s", &long_title, "Saved"),
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));
        let long_id = "x".repeat(MAX_IDENTIFIER_CHARS + 1);
        assert!(matches!(
            db.add_bookmark(&long_id, "p", "s", "Title", "Saved"),
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));
        assert!(matches!(
            db.add_bookmark(&alice, &long_id, "s", "Title", "Saved"),
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));
        assert!(matches!(
            db.add_bookmark(&alice, "p", &long_id, "Title", "Saved"),
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));
        assert!(matches!(
            db.upsert_reading_progress(&long_id, "p", "s", "Title", None, 10, 0),
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));
        assert!(matches!(
            db.upsert_reading_progress(&alice, &long_id, "s", "Title", None, 10, 0),
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));
        assert!(matches!(
            db.upsert_reading_progress(&alice, "p", &long_id, "Title", None, 10, 0),
            Err(PergamonError::Io(ref io)) if io.kind() == ErrorKind::InvalidInput
        ));

        let alice_bm = db
            .add_bookmark(&alice, "med-pack", "splint", "Splinting", "Saved")
            .expect("alice bookmark");

        // Bob cannot see or delete Alice's bookmark.
        assert!(db.list_bookmarks(&bob, None).expect("bob list").is_empty());
        assert!(
            !db.is_bookmarked(&bob, "med-pack", "splint")
                .expect("bob is_bookmarked")
        );
        assert!(
            !db.remove_bookmark(&bob, &alice_bm.bookmark_id)
                .expect("bob cannot remove alice bookmark")
        );
        assert!(
            !db.remove_bookmark_by_doc(&bob, "med-pack", "splint", "Saved")
                .expect("bob cannot remove_by_doc alice bookmark")
        );
        assert!(
            db.is_bookmarked(&alice, "med-pack", "splint")
                .expect("alice bookmark still intact")
        );
    }

    #[test]
    fn reading_progress_upserts_clamps_scroll_and_orders_most_recent() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let pid = create_test_profile(&db, "reader");

        let p1 = db
            .upsert_reading_progress(
                &pid,
                "med-pack",
                "manual",
                "Field Manual",
                Some("ch-1"),
                145,
                90,
            )
            .expect("upsert p1");
        assert_eq!(p1.scroll_percent, 100, "scroll_percent must clamp to 100");
        assert_eq!(p1.chapter_slug.as_deref(), Some("ch-1"));
        assert_eq!(p1.video_secs, 90);

        let p2 = db
            .upsert_reading_progress(&pid, "agri-pack", "soil", "Soil Health", None, 42, 0)
            .expect("upsert p2");

        // Set explicit timestamps to verify ordering deterministically.
        db.conn()
            .execute(
                "UPDATE reading_progress SET updated_at = '2026-12-13T01:00:00Z' \
                 WHERE profile_id = ?1 AND pack_id = 'med-pack' AND slug = 'manual'",
                params![pid],
            )
            .expect("update p1 ts");
        db.conn()
            .execute(
                "UPDATE reading_progress SET updated_at = '2026-12-13T02:00:00Z' \
                 WHERE profile_id = ?1 AND pack_id = 'agri-pack' AND slug = 'soil'",
                params![pid],
            )
            .expect("update p2 ts");

        let recent = db
            .list_reading_progress(&pid, 10)
            .expect("list_reading_progress");
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].slug, p2.slug);
        assert_eq!(recent[1].slug, p1.slug);

        // Upserting p1 updates its chapter/scroll/video in place.
        let p1_updated = db
            .upsert_reading_progress(
                &pid,
                "med-pack",
                "manual",
                "Field Manual",
                Some("ch-2"),
                65,
                180,
            )
            .expect("update p1");
        assert_eq!(p1_updated.chapter_slug.as_deref(), Some("ch-2"));
        assert_eq!(p1_updated.scroll_percent, 65);
        assert_eq!(p1_updated.video_secs, 180);

        let limited = db.list_reading_progress(&pid, 1).expect("limit 1");
        assert_eq!(limited.len(), 1);
    }

    #[test]
    fn jump_back_in_merges_deduplicates_orders_and_caps_limit() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let pid = create_test_profile(&db, "archivist");

        // Doc A: both bookmarked (in two lists) AND has reading progress.
        db.add_bookmark(&pid, "med-pack", "doc-a", "Doc A", "Saved")
            .expect("bm a1");
        db.add_bookmark(&pid, "med-pack", "doc-a", "Doc A", "Urgent")
            .expect("bm a2");
        db.upsert_reading_progress(&pid, "med-pack", "doc-a", "Doc A", Some("ch-3"), 72, 15)
            .expect("prog a");

        // Doc B: bookmark only (newest).
        db.add_bookmark(&pid, "agri-pack", "doc-b", "Doc B", "Farming")
            .expect("bm b");

        // Doc C: progress only (oldest).
        db.upsert_reading_progress(&pid, "eng-pack", "doc-c", "Doc C", None, 20, 0)
            .expect("prog c");

        // Pin deterministic timestamps: Doc B (03:00) > Doc A progress (02:00) > Doc A bm (01:30) > Doc C (01:00).
        {
            let conn = db.conn();
            conn.execute(
                "UPDATE bookmarks SET created_at = '2026-12-13T01:30:00Z' \
                 WHERE profile_id = ?1 AND slug = 'doc-a'",
                params![pid],
            )
            .expect("ts bm a");
            conn.execute(
                "UPDATE reading_progress SET updated_at = '2026-12-13T02:00:00Z' \
                 WHERE profile_id = ?1 AND slug = 'doc-a'",
                params![pid],
            )
            .expect("ts prog a");
            conn.execute(
                "UPDATE bookmarks SET created_at = '2026-12-13T03:00:00Z' \
                 WHERE profile_id = ?1 AND slug = 'doc-b'",
                params![pid],
            )
            .expect("ts bm b");
            conn.execute(
                "UPDATE reading_progress SET updated_at = '2026-12-13T01:00:00Z' \
                 WHERE profile_id = ?1 AND slug = 'doc-c'",
                params![pid],
            )
            .expect("ts prog c");
        }

        let all = db.jump_back_in(&pid, 10).expect("jump_back_in");
        assert_eq!(all.len(), 3, "doc-a must be deduplicated across sources");
        assert_eq!(all[0].slug, "doc-b");
        assert_eq!(all[0].list_name.as_deref(), Some("Farming"));
        assert_eq!(all[0].scroll_percent, None);

        assert_eq!(all[1].slug, "doc-a");
        assert_eq!(all[1].scroll_percent, Some(72));
        assert_eq!(all[1].chapter_slug.as_deref(), Some("ch-3"));
        assert_eq!(all[1].video_secs, Some(15));
        assert!(all[1].list_name.is_some());
        assert_eq!(all[1].timestamp, "2026-12-13T02:00:00Z");

        assert_eq!(all[2].slug, "doc-c");
        assert_eq!(all[2].scroll_percent, Some(20));

        // Capped at limit.
        let top2 = db.jump_back_in(&pid, 2).expect("jump_back_in limit 2");
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].slug, "doc-b");
        assert_eq!(top2[1].slug, "doc-a");
    }

    #[test]
    fn jump_back_in_preserves_older_progress_promoted_by_newer_bookmark() {
        let db = LibraryDb::open_in_memory().expect("open in-memory db");
        let pid = create_test_profile(&db, "promoter");

        // Three documents with reading progress; doc-old is the oldest progress row (rank 3).
        db.upsert_reading_progress(
            &pid,
            "med-pack",
            "doc-old",
            "Older Manual",
            Some("ch-4"),
            68,
            245,
        )
        .expect("prog old");
        db.upsert_reading_progress(&pid, "med-pack", "doc-mid", "Middle Manual", None, 40, 0)
            .expect("prog mid");
        db.upsert_reading_progress(&pid, "med-pack", "doc-new", "Newer Manual", None, 15, 0)
            .expect("prog new");

        // A newer bookmark on doc-old promotes it into the top 1.
        db.add_bookmark(&pid, "med-pack", "doc-old", "Older Manual", "Favorites")
            .expect("bm old");

        {
            let conn = db.conn();
            conn.execute(
                "UPDATE reading_progress SET updated_at = '2026-12-13T01:00:00Z' \
                 WHERE profile_id = ?1 AND slug = 'doc-old'",
                params![pid],
            )
            .expect("ts old");
            conn.execute(
                "UPDATE reading_progress SET updated_at = '2026-12-13T02:00:00Z' \
                 WHERE profile_id = ?1 AND slug = 'doc-mid'",
                params![pid],
            )
            .expect("ts mid");
            conn.execute(
                "UPDATE reading_progress SET updated_at = '2026-12-13T03:00:00Z' \
                 WHERE profile_id = ?1 AND slug = 'doc-new'",
                params![pid],
            )
            .expect("ts new");
            conn.execute(
                "UPDATE bookmarks SET created_at = '2026-12-13T04:00:00Z' \
                 WHERE profile_id = ?1 AND slug = 'doc-old'",
                params![pid],
            )
            .expect("ts bm old");
        }

        let top1 = db.jump_back_in(&pid, 1).expect("jump_back_in limit 1");
        assert_eq!(top1.len(), 1);
        assert_eq!(top1[0].slug, "doc-old");
        assert_eq!(top1[0].list_name.as_deref(), Some("Favorites"));
        assert_eq!(top1[0].chapter_slug.as_deref(), Some("ch-4"));
        assert_eq!(top1[0].scroll_percent, Some(68));
        assert_eq!(top1[0].video_secs, Some(245));
        assert_eq!(top1[0].timestamp, "2026-12-13T04:00:00Z");
    }
}

//! Idempotent SQLite WAL schema initialization for the writable `library.db` state database.

use rusqlite::Connection;

use crate::error::Result;

const LIBRARY_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS profiles (
    profile_id   TEXT PRIMARY KEY,
    username     TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    pin_hash     TEXT,
    created_at   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    token_hash BLOB PRIMARY KEY,
    profile_id TEXT NOT NULL REFERENCES profiles(profile_id) ON DELETE CASCADE,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sessions_profile ON sessions(profile_id);
CREATE INDEX IF NOT EXISTS idx_sessions_expires ON sessions(expires_at);

CREATE TABLE IF NOT EXISTS bookmarks (
    bookmark_id TEXT PRIMARY KEY,
    profile_id  TEXT NOT NULL REFERENCES profiles(profile_id) ON DELETE CASCADE,
    pack_id     TEXT NOT NULL,
    slug        TEXT NOT NULL,
    title       TEXT NOT NULL,
    list_name   TEXT NOT NULL DEFAULT 'Saved',
    created_at  TEXT NOT NULL,
    UNIQUE(profile_id, pack_id, slug, list_name)
);
CREATE INDEX IF NOT EXISTS idx_bookmarks_profile ON bookmarks(profile_id, list_name, created_at);

CREATE TABLE IF NOT EXISTS reading_progress (
    profile_id     TEXT NOT NULL REFERENCES profiles(profile_id) ON DELETE CASCADE,
    pack_id        TEXT NOT NULL,
    slug           TEXT NOT NULL,
    title          TEXT NOT NULL,
    chapter_slug   TEXT,
    scroll_percent INTEGER NOT NULL DEFAULT 0,
    video_secs     INTEGER NOT NULL DEFAULT 0,
    updated_at     TEXT NOT NULL,
    PRIMARY KEY(profile_id, pack_id, slug)
);
CREATE INDEX IF NOT EXISTS idx_reading_progress_updated ON reading_progress(profile_id, updated_at);

CREATE TABLE IF NOT EXISTS annotations (
    annotation_id TEXT PRIMARY KEY,
    profile_id    TEXT NOT NULL REFERENCES profiles(profile_id) ON DELETE CASCADE,
    pack_id       TEXT NOT NULL,
    slug          TEXT NOT NULL,
    doc_title     TEXT NOT NULL,
    text_quote    TEXT NOT NULL,
    prefix        TEXT NOT NULL DEFAULT '',
    suffix        TEXT NOT NULL DEFAULT '',
    note_body     TEXT NOT NULL DEFAULT '',
    color         TEXT NOT NULL DEFAULT 'yellow',
    is_public     INTEGER NOT NULL DEFAULT 0,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_annotations_doc ON annotations(pack_id, slug);
CREATE INDEX IF NOT EXISTS idx_annotations_profile ON annotations(profile_id, updated_at);

CREATE TABLE IF NOT EXISTS wiki_articles (
    article_id     TEXT PRIMARY KEY,
    slug           TEXT NOT NULL UNIQUE,
    title          TEXT NOT NULL,
    summary        TEXT NOT NULL DEFAULT '',
    taxonomy_json  TEXT NOT NULL DEFAULT '[]',
    current_rev_id TEXT,
    has_conflict   INTEGER NOT NULL DEFAULT 0,
    created_at     TEXT NOT NULL,
    updated_at     TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_wiki_articles_updated ON wiki_articles(updated_at);

CREATE TABLE IF NOT EXISTS wiki_revisions (
    rev_id        TEXT PRIMARY KEY,
    article_id    TEXT NOT NULL REFERENCES wiki_articles(article_id) ON DELETE CASCADE,
    parent_rev_id TEXT,
    author_name   TEXT NOT NULL,
    body_md       TEXT NOT NULL,
    change_note   TEXT NOT NULL DEFAULT '',
    is_conflict   INTEGER NOT NULL DEFAULT 0,
    created_at    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_wiki_revisions_article ON wiki_revisions(article_id, created_at);

CREATE TABLE IF NOT EXISTS uploads (
    upload_id      TEXT PRIMARY KEY,
    blake3_hex     TEXT NOT NULL UNIQUE,
    filename       TEXT NOT NULL,
    mime_type      TEXT NOT NULL,
    size_bytes     INTEGER NOT NULL,
    title          TEXT NOT NULL,
    extracted_text TEXT NOT NULL DEFAULT '',
    body_html      TEXT NOT NULL DEFAULT '',
    taxonomy_json  TEXT NOT NULL DEFAULT '["local"]',
    is_public      INTEGER NOT NULL DEFAULT 1,
    uploaded_by    TEXT NOT NULL DEFAULT 'anonymous',
    created_at     TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_uploads_created ON uploads(created_at);

CREATE VIRTUAL TABLE IF NOT EXISTS fts_local USING fts5(
    kind UNINDEXED,
    item_id UNINDEXED,
    slug UNINDEXED,
    title,
    author,
    body_text,
    tags,
    tokenize='porter unicode61 remove_diacritics 2'
);
"#;

/// Initializes all M2 `library.db` tables, indexes, and FTS5 virtual tables idempotently.
pub fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(LIBRARY_SCHEMA_SQL)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    #[test]
    fn schema_initialization_is_idempotent_and_creates_all_tables() {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .expect("enable foreign keys");

        init_schema(&conn).expect("first init_schema");
        init_schema(&conn).expect("second init_schema must be idempotent");

        let expected_tables = [
            "profiles",
            "sessions",
            "bookmarks",
            "reading_progress",
            "annotations",
            "wiki_articles",
            "wiki_revisions",
            "uploads",
            "fts_local",
        ];

        for table in expected_tables {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    params![table],
                    |row| row.get(0),
                )
                .expect("query sqlite_master");
            assert_eq!(exists, 1, "expected table {table} to exist");
        }
    }

    #[test]
    fn foreign_key_cascades_and_fts_local_work() {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .expect("enable foreign keys");
        init_schema(&conn).expect("init_schema");

        conn.execute(
            "INSERT INTO profiles (profile_id, username, display_name, pin_hash, created_at) \
             VALUES ('p1', 'alice', 'Alice', NULL, '2026-12-13T00:00:00Z')",
            [],
        )
        .expect("insert profile");
        conn.execute(
            "INSERT INTO bookmarks (bookmark_id, profile_id, pack_id, slug, title, created_at) \
             VALUES ('b1', 'p1', 'med-pack', 'first-aid', 'First Aid', '2026-12-13T00:00:00Z')",
            [],
        )
        .expect("insert bookmark");

        conn.execute("DELETE FROM profiles WHERE profile_id = 'p1'", [])
            .expect("delete profile");
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM bookmarks", [], |row| row.get(0))
            .expect("count bookmarks");
        assert_eq!(remaining, 0, "deleting profile should cascade to bookmarks");

        conn.execute(
            "INSERT INTO fts_local (kind, item_id, slug, title, author, body_text, tags) \
             VALUES ('wiki', 'w1', 'water-filter', 'Solar Stills', 'Ada', 'Purifying rainwater with café filters', 'water survival')",
            [],
        )
        .expect("insert fts_local");

        let matched: String = conn
            .query_row(
                "SELECT item_id FROM fts_local WHERE fts_local MATCH 'purify cafe'",
                [],
                |row| row.get(0),
            )
            .expect("query fts_local MATCH");
        assert_eq!(matched, "w1");
    }
}

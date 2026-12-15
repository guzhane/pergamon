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
    rev_id                 TEXT PRIMARY KEY,
    article_id             TEXT NOT NULL REFERENCES wiki_articles(article_id) ON DELETE CASCADE,
    parent_rev_id          TEXT,
    conflict_parent_rev_id TEXT,
    author_name            TEXT NOT NULL,
    body_md                TEXT NOT NULL,
    change_note            TEXT NOT NULL DEFAULT '',
    is_conflict            INTEGER NOT NULL DEFAULT 0,
    created_at             TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_wiki_revisions_article ON wiki_revisions(article_id, created_at);

CREATE TABLE IF NOT EXISTS uploads (
    upload_id        TEXT PRIMARY KEY,
    blake3_hex       TEXT NOT NULL,
    filename         TEXT NOT NULL,
    mime_type        TEXT NOT NULL,
    size_bytes       INTEGER NOT NULL,
    title            TEXT NOT NULL,
    extracted_text   TEXT NOT NULL DEFAULT '',
    body_html        TEXT NOT NULL DEFAULT '',
    taxonomy_json    TEXT NOT NULL DEFAULT '["local"]',
    is_public        INTEGER NOT NULL DEFAULT 1,
    uploaded_by      TEXT NOT NULL DEFAULT 'anonymous',
    owner_profile_id TEXT REFERENCES profiles(profile_id) ON DELETE SET NULL,
    created_at       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_uploads_created ON uploads(created_at);
CREATE INDEX IF NOT EXISTS idx_uploads_blake3 ON uploads(blake3_hex);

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

CREATE TABLE IF NOT EXISTS keeper_chats (
    chat_id    TEXT PRIMARY KEY,
    profile_id TEXT REFERENCES profiles(profile_id) ON DELETE CASCADE,
    title      TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_keeper_chats_profile_updated ON keeper_chats(profile_id, updated_at DESC);

CREATE TABLE IF NOT EXISTS keeper_messages (
    message_id         TEXT PRIMARY KEY,
    chat_id            TEXT NOT NULL REFERENCES keeper_chats(chat_id) ON DELETE CASCADE,
    role               TEXT NOT NULL,
    content            TEXT NOT NULL,
    tier               TEXT NOT NULL DEFAULT '',
    model              TEXT NOT NULL DEFAULT '',
    citations_json     TEXT NOT NULL DEFAULT '[]',
    safety_banner_json TEXT NOT NULL DEFAULT '',
    created_at         TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_keeper_messages_chat_created ON keeper_messages(chat_id, created_at ASC);
"#;

/// Initializes all M2 `library.db` tables, indexes, FTS5 virtual tables, and idempotent
/// schema migrations inside a `BEGIN IMMEDIATE` transaction.
pub fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    let res = (|| -> Result<()> {
        conn.execute_batch(LIBRARY_SCHEMA_SQL)?;
        migrate_wiki_revisions_conflict_parent(conn)?;
        migrate_uploads_owner_and_non_unique_blake3(conn)?;
        Ok(())
    })();
    match res {
        Ok(()) => {
            conn.execute_batch("COMMIT;")?;
            Ok(())
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(err)
        }
    }
}

fn table_has_column(conn: &Connection, table_name: &str, column_name: &str) -> Result<bool> {
    let pragma = format!("PRAGMA table_info({table_name})");
    let mut stmt = conn.prepare(&pragma)?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for row in rows {
        if row?.eq_ignore_ascii_case(column_name) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn migrate_wiki_revisions_conflict_parent(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "wiki_revisions", "conflict_parent_rev_id")? {
        conn.execute(
            "ALTER TABLE wiki_revisions ADD COLUMN conflict_parent_rev_id TEXT",
            [],
        )?;
    }
    Ok(())
}

fn uploads_table_has_unique_blake3(conn: &Connection) -> Result<bool> {
    let mut stmt = conn.prepare("PRAGMA index_list(uploads)")?;
    let indexes: Vec<(String, i64)> = stmt
        .query_map([], |row| Ok((row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (idx_name, is_unique) in indexes {
        if is_unique == 0 {
            continue;
        }
        let info_sql = format!("PRAGMA index_info(\"{}\")", idx_name.replace('"', "\"\""));
        let mut info_stmt = conn.prepare(&info_sql)?;
        let cols: Vec<String> = info_stmt
            .query_map([], |row| row.get::<_, String>(2))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if cols.iter().any(|c| c.eq_ignore_ascii_case("blake3_hex")) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn migrate_uploads_owner_and_non_unique_blake3(conn: &Connection) -> Result<()> {
    let has_owner = table_has_column(conn, "uploads", "owner_profile_id")?;
    let has_unique_blake3 = uploads_table_has_unique_blake3(conn)?;

    if has_unique_blake3 {
        let owner_select = if has_owner {
            "owner_profile_id"
        } else {
            "NULL"
        };
        let migration_sql = format!(
            "SAVEPOINT migrate_uploads;\n\
             CREATE TABLE uploads_new (\n\
                 upload_id        TEXT PRIMARY KEY,\n\
                 blake3_hex       TEXT NOT NULL,\n\
                 filename         TEXT NOT NULL,\n\
                 mime_type        TEXT NOT NULL,\n\
                 size_bytes       INTEGER NOT NULL,\n\
                 title            TEXT NOT NULL,\n\
                 extracted_text   TEXT NOT NULL DEFAULT '',\n\
                 body_html        TEXT NOT NULL DEFAULT '',\n\
                 taxonomy_json    TEXT NOT NULL DEFAULT '[\"local\"]',\n\
                 is_public        INTEGER NOT NULL DEFAULT 1,\n\
                 uploaded_by      TEXT NOT NULL DEFAULT 'anonymous',\n\
                 owner_profile_id TEXT REFERENCES profiles(profile_id) ON DELETE SET NULL,\n\
                 created_at       TEXT NOT NULL\n\
             );\n\
             INSERT INTO uploads_new (\n\
                 upload_id, blake3_hex, filename, mime_type, size_bytes, title,\n\
                 extracted_text, body_html, taxonomy_json, is_public, uploaded_by,\n\
                 owner_profile_id, created_at\n\
             )\n\
             SELECT\n\
                 upload_id, blake3_hex, filename, mime_type, size_bytes, title,\n\
                 extracted_text, body_html, taxonomy_json, is_public, uploaded_by,\n\
                 {owner_select}, created_at\n\
             FROM uploads;\n\
             DROP TABLE uploads;\n\
             ALTER TABLE uploads_new RENAME TO uploads;\n\
             CREATE INDEX IF NOT EXISTS idx_uploads_created ON uploads(created_at);\n\
             CREATE INDEX IF NOT EXISTS idx_uploads_blake3 ON uploads(blake3_hex);\n\
             RELEASE SAVEPOINT migrate_uploads;\n"
        );
        if let Err(err) = conn.execute_batch(&migration_sql) {
            let _ = conn.execute_batch(
                "ROLLBACK TO SAVEPOINT migrate_uploads; RELEASE SAVEPOINT migrate_uploads;",
            );
            return Err(err.into());
        }
    } else {
        if !has_owner {
            conn.execute(
                "ALTER TABLE uploads ADD COLUMN owner_profile_id TEXT REFERENCES profiles(profile_id) ON DELETE SET NULL",
                [],
            )?;
        }
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_uploads_blake3 ON uploads(blake3_hex)",
            [],
        )?;
    }

    // Purge any legacy private uploads previously indexed into global `fts_local`.
    conn.execute(
        "DELETE FROM fts_local \
         WHERE kind = 'upload' \
           AND item_id IN (SELECT upload_id FROM uploads WHERE is_public = 0)",
        [],
    )?;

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
            "keeper_chats",
            "keeper_messages",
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

    #[test]
    fn migrates_legacy_wiki_revisions_and_unique_uploads_table_idempotently() {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .expect("enable foreign keys");

        // Seed legacy schema (missing conflict_parent_rev_id, missing owner_profile_id,
        // and having UNIQUE on uploads.blake3_hex).
        conn.execute_batch(
            r#"
            CREATE TABLE profiles (
                profile_id   TEXT PRIMARY KEY,
                username     TEXT NOT NULL UNIQUE,
                display_name TEXT NOT NULL,
                pin_hash     TEXT,
                created_at   TEXT NOT NULL
            );
            CREATE TABLE wiki_articles (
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
            CREATE TABLE wiki_revisions (
                rev_id        TEXT PRIMARY KEY,
                article_id    TEXT NOT NULL REFERENCES wiki_articles(article_id) ON DELETE CASCADE,
                parent_rev_id TEXT,
                author_name   TEXT NOT NULL,
                body_md       TEXT NOT NULL,
                change_note   TEXT NOT NULL DEFAULT '',
                is_conflict   INTEGER NOT NULL DEFAULT 0,
                created_at    TEXT NOT NULL
            );
            CREATE TABLE uploads (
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
            INSERT INTO uploads (
                upload_id, blake3_hex, filename, mime_type, size_bytes, title, created_at
            ) VALUES (
                'u1', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                'legacy.txt', 'text/plain', 12, 'Legacy', '2026-12-13T00:00:00Z'
            );
            "#,
        )
        .expect("seed legacy tables");

        init_schema(&conn).expect("migrate legacy schema");
        init_schema(&conn).expect("second init_schema idempotent");

        assert!(
            table_has_column(&conn, "wiki_revisions", "conflict_parent_rev_id")
                .expect("check conflict_parent_rev_id")
        );
        assert!(
            table_has_column(&conn, "uploads", "owner_profile_id").expect("check owner_profile_id")
        );
        assert!(
            !uploads_table_has_unique_blake3(&conn).expect("check non-unique blake3"),
            "legacy UNIQUE constraint on uploads.blake3_hex must be removed"
        );

        // Existing row preserved, and duplicate blake3_hex row now succeeds.
        conn.execute(
            "INSERT INTO uploads (
                upload_id, blake3_hex, filename, mime_type, size_bytes, title, is_public, owner_profile_id, created_at
             ) VALUES (
                'u2', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                'copy.txt', 'text/plain', 12, 'Copy', 0, NULL, '2026-12-13T00:01:00Z'
             )",
            [],
        )
        .expect("insert second row with same blake3_hex");

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM uploads", [], |r| r.get(0))
            .expect("count uploads");
        assert_eq!(count, 2);
    }
}

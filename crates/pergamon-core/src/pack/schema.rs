//! SQLite schema initialization, header validation, and read-only opening for `.perg` v1 packs.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::error::{PergamonError, Result};
use crate::pack::types::FtsDetail;

/// SQLite `application_id` magic bytes (`"PERG"`) identifying a `.perg` archive.
pub const PERG_APPLICATION_ID: i32 = 0x5045_5247;

/// Current `.perg` container format version.
pub const PERG_FORMAT_VERSION: &str = "1";

const SCHEMA_SQL: &str = r#"
CREATE TABLE pack_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE zstd_dicts (
    dict_id INTEGER PRIMARY KEY,
    dict    BLOB NOT NULL
);

CREATE TABLE solid_blocks (
    block_id INTEGER PRIMARY KEY,
    dict_id  INTEGER REFERENCES zstd_dicts(dict_id),
    codec    TEXT NOT NULL DEFAULT 'zstd',
    raw_size INTEGER NOT NULL,
    blake3   BLOB NOT NULL,
    data     BLOB NOT NULL
);

CREATE TABLE documents (
    doc_id         INTEGER PRIMARY KEY,
    slug           TEXT NOT NULL UNIQUE,
    parent_doc_id  INTEGER,
    doc_type       TEXT NOT NULL,
    title          TEXT NOT NULL,
    subtitle       TEXT,
    author         TEXT,
    published_year INTEGER,
    language       TEXT NOT NULL DEFAULT 'en',
    summary        TEXT,
    content_format TEXT NOT NULL,
    block_id       INTEGER REFERENCES solid_blocks(block_id),
    block_offset   INTEGER,
    block_length   INTEGER,
    toc_json       TEXT,
    metadata_json  TEXT,
    word_count     INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_documents_parent ON documents(parent_doc_id);
CREATE INDEX idx_documents_type ON documents(doc_type);

CREATE TABLE blobs (
    blob_id   INTEGER PRIMARY KEY,
    hash      BLOB NOT NULL UNIQUE,
    mime_type TEXT NOT NULL,
    encoding  TEXT NOT NULL,
    dict_id   INTEGER REFERENCES zstd_dicts(dict_id),
    raw_size  INTEGER NOT NULL,
    data      BLOB NOT NULL
);

CREATE TABLE asset_paths (
    path    TEXT PRIMARY KEY,
    blob_id INTEGER NOT NULL REFERENCES blobs(blob_id)
);

CREATE TABLE document_taxonomy (
    doc_id     INTEGER NOT NULL REFERENCES documents(doc_id),
    taxon_slug TEXT NOT NULL,
    PRIMARY KEY (doc_id, taxon_slug)
);
CREATE INDEX idx_doc_taxon_slug ON document_taxonomy(taxon_slug);

CREATE TABLE integrity_chunks (
    chunk_id    INTEGER PRIMARY KEY,
    target      TEXT NOT NULL,
    blake3_hash BLOB NOT NULL
);
"#;

/// Initializes a fresh `.perg` v1 SQLite database with default options (`page_size = 16384`,
/// `fts_detail = FtsDetail::Full`).
pub fn init_schema(conn: &Connection) -> Result<()> {
    init_schema_with_options(conn, 16_384, FtsDetail::Full)
}

/// Initializes a fresh `.perg` v1 SQLite database with explicit SQLite `page_size` and FTS5
/// `detail` mode.
///
/// `page_size` must be a power of two in `4096..=65536`.
pub fn init_schema_with_options(
    conn: &Connection,
    page_size: u32,
    fts_detail: FtsDetail,
) -> Result<()> {
    if !(4096..=65_536).contains(&page_size) || !page_size.is_power_of_two() {
        return Err(PergamonError::InvalidPack(format!(
            "invalid SQLite page_size {page_size} (must be a power of two in 4096..=65536)"
        )));
    }

    conn.execute_batch(&format!(
        "PRAGMA page_size = {page_size};\n\
         PRAGMA application_id = {PERG_APPLICATION_ID};\n\
         PRAGMA journal_mode = DELETE;\n\
         PRAGMA foreign_keys = ON;\n\
         {SCHEMA_SQL}\n\
         CREATE VIRTUAL TABLE fts_documents USING fts5(\n\
             title,\n\
             author,\n\
             body_text,\n\
             tags,\n\
             content='',\n\
             detail={fts_detail},\n\
             tokenize='porter unicode61 remove_diacritics 2'\n\
         );"
    ))?;

    conn.execute(
        "INSERT OR REPLACE INTO pack_meta (key, value) VALUES ('format_version', ?1)",
        params![PERG_FORMAT_VERSION],
    )?;

    Ok(())
}

/// Returns `true` when `solid_blocks` contains the `codec` column.
///
/// Legacy `.perg` v1 files created before `codec` was added remain readable and default
/// to `BlockCodec::Zstd`.
pub fn has_solid_blocks_codec_column(conn: &Connection) -> Result<bool> {
    let mut stmt = conn.prepare("PRAGMA table_info(solid_blocks)")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name.eq_ignore_ascii_case("codec") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Validates that `conn` has the `.perg` `application_id` magic and supported `format_version`.
pub fn validate_pack_header(conn: &Connection) -> Result<()> {
    let app_id: i32 = conn.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    if app_id != PERG_APPLICATION_ID {
        return Err(PergamonError::InvalidMagic(app_id as u32));
    }

    let version: Option<String> = conn
        .query_row(
            "SELECT value FROM pack_meta WHERE key = 'format_version'",
            [],
            |row| row.get(0),
        )
        .optional()?;

    match version {
        Some(v) if v == PERG_FORMAT_VERSION => Ok(()),
        Some(v) => Err(PergamonError::UnsupportedVersion(v)),
        None => Err(PergamonError::InvalidPack(
            "missing format_version in pack_meta".to_owned(),
        )),
    }
}

/// Opens an existing `.perg` file in strict read-only mode with bounded SQLite page cache and header validation.
pub fn open_readonly(path: &Path, cache_kb: usize) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;

    conn.execute_batch(&format!(
        "PRAGMA cache_size = -{cache_kb};\n\
         PRAGMA query_only = ON;"
    ))?;

    validate_pack_header(&conn)?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::types::{MediaTier, PackMeta};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempFileGuard {
        path: PathBuf,
    }

    impl TempFileGuard {
        fn new(name: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("pergamon_test_{name}_{pid}_{seq}.perg"));
            Self { path }
        }
    }

    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    #[test]
    fn init_schema_and_validate_header_succeeds() {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        init_schema(&conn).expect("init_schema");
        validate_pack_header(&conn).expect("validate_pack_header");
    }

    #[test]
    fn invalid_application_id_returns_invalid_magic() {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        init_schema(&conn).expect("init_schema");
        conn.execute_batch("PRAGMA application_id = 0x12345678;")
            .expect("overwrite application_id");

        let err = validate_pack_header(&conn).expect_err("expected InvalidMagic");
        assert!(matches!(err, PergamonError::InvalidMagic(0x1234_5678)));
    }

    #[test]
    fn unsupported_format_version_returns_error() {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        init_schema(&conn).expect("init_schema");
        conn.execute(
            "UPDATE pack_meta SET value = '99' WHERE key = 'format_version'",
            [],
        )
        .expect("update format_version");

        let err = validate_pack_header(&conn).expect_err("expected UnsupportedVersion");
        assert!(matches!(err, PergamonError::UnsupportedVersion(ref v) if v == "99"));
    }

    #[test]
    fn open_readonly_succeeds_and_rejects_writes() {
        let guard = TempFileGuard::new("readonly");
        {
            let conn = Connection::open(&guard.path).expect("create temp .perg");
            init_schema(&conn).expect("init_schema");
        }

        let ro = open_readonly(&guard.path, 2048).expect("open_readonly");
        let err = ro
            .execute(
                "INSERT INTO pack_meta (key, value) VALUES ('test', 'fail')",
                [],
            )
            .expect_err("writes must be rejected on readonly connection");
        assert!(matches!(err, rusqlite::Error::SqliteFailure(_, _)));
    }

    #[test]
    fn pack_meta_roundtrip() {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        init_schema(&conn).expect("init_schema");

        let meta = PackMeta {
            pack_id: "survival-core".to_owned(),
            title: "Survival Core".to_owned(),
            description: "Essential field manuals".to_owned(),
            source_url: "https://example.org/survival".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Diagrams,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
            document_count: 42,
            raw_bytes: 1_048_576,
            compressed_bytes: 262_144,
            root_hash: "deadbeef".to_owned(),
        };

        meta.write_to_conn(&conn).expect("write pack_meta");
        validate_pack_header(&conn).expect("format_version preserved");
        let loaded = PackMeta::read_from_conn(&conn).expect("read pack_meta");
        assert_eq!(loaded, meta);
    }

    #[test]
    fn fts_documents_insert_and_match_works() {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        init_schema(&conn).expect("init_schema");

        conn.execute(
            "INSERT INTO fts_documents (rowid, title, author, body_text, tags) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                1_i64,
                "Solar Water Disinfection",
                "Field Guide",
                "Clear PET bottles placed in direct sunlight purify drinking water.",
                "water purification survival"
            ],
        )
        .expect("insert into fts_documents");

        let matched_id: i64 = conn
            .query_row(
                "SELECT rowid FROM fts_documents WHERE fts_documents MATCH 'purify'",
                [],
                |row| row.get(0),
            )
            .expect("query fts_documents MATCH");
        assert_eq!(matched_id, 1);
    }

    #[test]
    fn init_schema_sets_default_page_size_16384_and_codec_column() {
        let guard = TempFileGuard::new("default_page_size");
        let conn = Connection::open(&guard.path).expect("open temp db");
        init_schema(&conn).expect("init_schema");

        let page_size: u32 = conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .expect("query page_size");
        assert_eq!(page_size, 16_384);
        assert!(has_solid_blocks_codec_column(&conn).expect("has_codec"));

        let fts_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'fts_documents'",
                [],
                |r| r.get(0),
            )
            .expect("query fts_documents sql");
        assert!(
            fts_sql.contains("detail=full"),
            "expected detail=full in DDL: {fts_sql}"
        );
    }

    #[test]
    fn init_schema_with_options_validates_page_size_and_fts_detail() {
        for bad in [0, 512, 2048, 5000, 12_288, 65_537, 131_072] {
            let conn = Connection::open_in_memory().expect("open in-memory");
            let err = init_schema_with_options(&conn, bad, FtsDetail::Column)
                .expect_err(&format!("page_size {bad} must fail"));
            assert!(matches!(err, PergamonError::InvalidPack(_)));
        }

        for valid_size in [4096_u32, 8192, 16_384, 32_768, 65_536] {
            let guard = TempFileGuard::new(&format!("page_{valid_size}"));
            let conn = Connection::open(&guard.path).expect("open temp db");
            init_schema_with_options(&conn, valid_size, FtsDetail::Column)
                .expect("init_schema_with_options");
            let actual: u32 = conn
                .query_row("PRAGMA page_size", [], |r| r.get(0))
                .expect("query page_size");
            assert_eq!(actual, valid_size);
        }

        for detail in [FtsDetail::Full, FtsDetail::Column, FtsDetail::None] {
            let conn = Connection::open_in_memory().expect("open in-memory");
            init_schema_with_options(&conn, 16_384, detail).expect("init_schema_with_options");
            let fts_sql: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE name = 'fts_documents'",
                    [],
                    |r| r.get(0),
                )
                .expect("query fts_documents sql");
            assert!(
                fts_sql.contains(&format!("detail={detail}")),
                "expected detail={detail} in DDL: {fts_sql}"
            );
        }
    }

    #[test]
    fn has_solid_blocks_codec_column_returns_false_for_legacy_schema() {
        let conn = Connection::open_in_memory().expect("open in-memory");
        conn.execute_batch(
            "CREATE TABLE solid_blocks (
                 block_id INTEGER PRIMARY KEY,
                 dict_id  INTEGER,
                 raw_size INTEGER NOT NULL,
                 blake3   BLOB NOT NULL,
                 data     BLOB NOT NULL
             );",
        )
        .expect("create legacy solid_blocks");

        assert!(!has_solid_blocks_codec_column(&conn).expect("check legacy codec column"));
    }
}

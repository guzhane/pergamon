//! Sneakernet sync (`.perg-delta` export and conflict-safe import) (PGM-406).
//!
//! Binary `.perg-delta` wire format:
//! - Bytes `0..12`:  ASCII magic header `b"PERGDELTA1\0\0"` (12 bytes)
//! - Bytes `12..44`: Raw 32-byte BLAKE3 digest of the uncompressed UTF-8 JSON [`DeltaBundle`]
//! - Bytes `44..`:   Zstd-compressed UTF-8 JSON [`DeltaBundle`]
//!
//! Security & Raspberry Pi 3 safety properties:
//! - Decompression is strictly capped at [`MAX_DELTA_DECOMPRESSED_BYTES`] (64 MiB) before
//!   deserialization to prevent zip-bomb OOMs.
//! - The 32-byte BLAKE3 checksum, JSON schema, and every synced upload blob's BLAKE3 digest
//!   are verified before `library.db` is touched.
//! - Private profiles, PIN hashes, sessions, bookmarks, reading progress, and private
//!   annotations (`is_public = 0`) are never exported.
//! - Concurrent divergent wiki edits never drop either author's work: both revisions are kept
//!   in `wiki_revisions` and a non-destructive conflict merge revision is set as current with
//!   `wiki_articles.has_conflict = 1`.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::Path;

use pulldown_cmark::{Event, Options, Parser};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::error::{PergamonError, Result};
use crate::library::annotations::normalize_color;
use crate::library::uploads::{detect_mime_type, extract_upload_content, is_valid_blake3_hex};
use crate::library::wiki::{DEFAULT_WIKI_AUTHOR, MAX_WIKI_BODY_BYTES, WikiRevision};
use crate::library::{
    LibraryDb, decode_taxonomy_json, encode_taxonomy_json, utc_now_iso8601, uuidv7,
};

/// 12-byte magic header identifying a Pergamon v1 `.perg-delta` bundle.
pub const PERG_DELTA_MAGIC: &[u8; 12] = b"PERGDELTA1\0\0";

/// Total binary header length: 12-byte magic + 32-byte raw BLAKE3 payload digest.
pub const PERG_DELTA_HEADER_LEN: usize = 12 + 32;

/// Current JSON schema version inside a `.perg-delta` bundle.
pub const PERG_DELTA_FORMAT_VERSION: u32 = 1;

/// Hard cap on decompressed `.perg-delta` JSON payload size (64 MiB) to prevent zip-bomb OOM
/// on memory-constrained Raspberry Pi 3 hardware.
pub const MAX_DELTA_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Hard cap on compressed `.perg-delta` file size read from disk (64 MiB + 1 MiB framing).
pub const MAX_DELTA_FILE_BYTES: usize = MAX_DELTA_DECOMPRESSED_BYTES + 1024 * 1024;

/// Maximum individual public upload blob size included in a `.perg-delta` bundle (10 MiB).
pub const MAX_SYNC_UPLOAD_BLOB_BYTES: usize = 10 * 1024 * 1024;

/// Zstd compression level balancing Pi 3 CPU speed and USB bundle compactness.
const DELTA_ZSTD_LEVEL: i32 = 3;

/// Maximum summary length in Unicode scalar values (mirrors `wiki.rs`).
const MAX_SUMMARY_CHARS: usize = 220;

/// Options controlling `.perg-delta` bundle export.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportOptions {
    /// Optional ISO-8601 UTC timestamp lower bound (inclusive). When `Some`, only records
    /// updated/created at or after this timestamp are included.
    pub since: Option<String>,
    /// Whether to include public uploaded files (`uploads.is_public = 1`) and their blobs.
    pub include_uploads: bool,
    /// Optional human-readable hostname or node label identifying the exporting Pergamon box.
    pub source_node: String,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            since: None,
            include_uploads: true,
            source_node: default_source_node(),
        }
    }
}

/// Summary returned after exporting a `.perg-delta` bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncExportReport {
    pub bundle_id: String,
    pub articles_exported: usize,
    pub revisions_exported: usize,
    pub annotations_exported: usize,
    pub uploads_exported: usize,
    pub bytes_written: usize,
    pub blake3_hex: String,
}

/// Summary returned after verifying and merging a `.perg-delta` bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncImportReport {
    pub bundle_id: String,
    pub articles_added: usize,
    pub articles_updated: usize,
    pub conflicts_created: usize,
    pub revisions_added: usize,
    pub annotations_added: usize,
    pub uploads_added: usize,
}

/// Top-level JSON payload stored (Zstd-compressed) inside a `.perg-delta` bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaBundle {
    pub format_version: u32,
    pub bundle_id: String,
    pub created_at: String,
    pub source_node: String,
    pub wiki_articles: Vec<SyncWikiArticle>,
    pub public_annotations: Vec<SyncAnnotation>,
    pub public_uploads: Vec<SyncUpload>,
}

/// Exported local wiki article bundled together with its full append-only revision graph.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncWikiArticle {
    pub article_id: String,
    pub slug: String,
    pub title: String,
    pub summary: String,
    pub taxonomy: Vec<String>,
    pub current_rev_id: Option<String>,
    pub has_conflict: bool,
    pub created_at: String,
    pub updated_at: String,
    pub revisions: Vec<WikiRevision>,
}

/// Exported public annotation (`is_public = 1`) with non-sensitive author attribution only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncAnnotation {
    pub annotation_id: String,
    pub author_username: String,
    pub author_display_name: String,
    pub pack_id: String,
    pub slug: String,
    pub doc_title: String,
    pub text_quote: String,
    pub prefix: String,
    pub suffix: String,
    pub note_body: String,
    pub color: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Exported public upload (`is_public = 1`) with metadata and base64-encoded content blob.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncUpload {
    pub upload_id: String,
    pub blake3_hex: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub title: String,
    pub extracted_text: String,
    pub body_html: String,
    pub taxonomy: Vec<String>,
    pub uploaded_by: String,
    pub created_at: String,
    pub blob_b64: String,
}

/// Returns a best-effort node label (from `HOSTNAME` / `/etc/hostname`, falling back to
/// `"pergamon-node"`).
#[must_use]
pub fn default_source_node() -> String {
    if let Ok(host) = std::env::var("HOSTNAME") {
        let trimmed = host.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(64).collect();
        }
    }
    if let Ok(raw) = fs::read_to_string("/etc/hostname") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(64).collect();
        }
    }
    "pergamon-node".to_owned()
}

/// Extracts the 64-character lowercase hex BLAKE3 digest from a `.perg-delta` header without
/// decompressing the payload.
pub fn peek_delta_blake3_hex(bytes: &[u8]) -> Result<String> {
    if bytes.len() < PERG_DELTA_HEADER_LEN {
        return Err(PergamonError::InvalidPack(
            "invalid .perg-delta bundle: truncated header".to_owned(),
        ));
    }
    if &bytes[..12] != PERG_DELTA_MAGIC {
        return Err(PergamonError::InvalidPack(
            "invalid .perg-delta bundle: bad magic header".to_owned(),
        ));
    }
    Ok(bytes_to_hex(&bytes[12..44]))
}

impl LibraryDb {
    /// Exports a `.perg-delta` bundle in memory, returning `(bundle_bytes, report)`.
    pub fn export_delta_bytes(
        &self,
        uploads_dir: &Path,
        opts: &ExportOptions,
    ) -> Result<(Vec<u8>, SyncExportReport)> {
        let since = opts
            .since
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (wiki_articles, public_annotations, upload_candidates) = {
            let conn = self.conn();
            let articles = query_sync_wiki_articles(&conn, since)?;
            let annotations = query_sync_public_annotations(&conn, since)?;
            let uploads = if opts.include_uploads {
                query_sync_public_uploads(&conn, since)?
            } else {
                Vec::new()
            };
            (articles, annotations, uploads)
        };

        let mut public_uploads = Vec::with_capacity(upload_candidates.len());
        for candidate in upload_candidates {
            if !is_valid_blake3_hex(&candidate.blake3_hex) {
                continue;
            }
            let blob_path = uploads_dir.join(&candidate.blake3_hex);
            let meta = match fs::metadata(&blob_path) {
                Ok(m) if m.is_file() => m,
                _ => continue,
            };
            if meta.len() == 0 || meta.len() > MAX_SYNC_UPLOAD_BLOB_BYTES as u64 {
                continue;
            }
            let raw_bytes = match fs::read(&blob_path) {
                Ok(b) if !b.is_empty() && b.len() <= MAX_SYNC_UPLOAD_BLOB_BYTES => b,
                _ => continue,
            };
            // Verify on-disk blob matches recorded BLAKE3 digest before bundling.
            if blake3::hash(&raw_bytes).to_hex().as_str() != candidate.blake3_hex {
                continue;
            }

            public_uploads.push(SyncUpload {
                upload_id: candidate.upload_id,
                blake3_hex: candidate.blake3_hex,
                filename: candidate.filename,
                mime_type: candidate.mime_type,
                size_bytes: raw_bytes.len() as u64,
                title: candidate.title,
                extracted_text: candidate.extracted_text,
                body_html: candidate.body_html,
                taxonomy: candidate.taxonomy,
                uploaded_by: candidate.uploaded_by,
                created_at: candidate.created_at,
                blob_b64: base64_encode(&raw_bytes),
            });
        }

        let revisions_exported: usize = wiki_articles.iter().map(|a| a.revisions.len()).sum();
        let bundle_id = uuidv7();
        let source_node = {
            let trimmed = opts.source_node.trim();
            if trimmed.is_empty() {
                default_source_node()
            } else {
                trimmed.chars().take(64).collect()
            }
        };

        let bundle = DeltaBundle {
            format_version: PERG_DELTA_FORMAT_VERSION,
            bundle_id: bundle_id.clone(),
            created_at: utc_now_iso8601(),
            source_node,
            wiki_articles,
            public_annotations,
            public_uploads,
        };

        let json_bytes = serde_json::to_vec(&bundle).map_err(|err| {
            PergamonError::InvalidPack(format!("failed to serialize .perg-delta JSON: {err}"))
        })?;
        if json_bytes.len() > MAX_DELTA_DECOMPRESSED_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                "exported .perg-delta payload ({} bytes) exceeds maximum allowed size ({} MiB); retry with --since or --no-uploads",
                json_bytes.len(),
                MAX_DELTA_DECOMPRESSED_BYTES / (1024 * 1024)
            )));
        }
        let digest = blake3::hash(&json_bytes);
        let blake3_hex = digest.to_hex().to_string();

        let compressed = zstd::stream::encode_all(Cursor::new(&json_bytes), DELTA_ZSTD_LEVEL)
            .map_err(|err| {
                PergamonError::Compression(format!("zstd compress .perg-delta failed: {err}"))
            })?;

        let mut out = Vec::with_capacity(PERG_DELTA_HEADER_LEN + compressed.len());
        out.extend_from_slice(PERG_DELTA_MAGIC);
        out.extend_from_slice(digest.as_bytes());
        out.extend_from_slice(&compressed);

        let report = SyncExportReport {
            bundle_id,
            articles_exported: bundle.wiki_articles.len(),
            revisions_exported,
            annotations_exported: bundle.public_annotations.len(),
            uploads_exported: bundle.public_uploads.len(),
            bytes_written: out.len(),
            blake3_hex,
        };

        Ok((out, report))
    }

    /// Exports a `.perg-delta` bundle atomically to `output_path` (temp file + fsync + rename).
    pub fn export_delta(
        &self,
        uploads_dir: &Path,
        output_path: &Path,
        opts: &ExportOptions,
    ) -> Result<SyncExportReport> {
        let (bytes, report) = self.export_delta_bytes(uploads_dir, opts)?;
        write_file_atomic(output_path, &bytes)?;
        Ok(report)
    }

    /// Reads, verifies, and conflict-safely merges a `.perg-delta` bundle file into `library.db`
    /// and `uploads_dir`.
    pub fn import_delta(&self, uploads_dir: &Path, input_path: &Path) -> Result<SyncImportReport> {
        let meta = fs::metadata(input_path)?;
        if meta.len() > MAX_DELTA_FILE_BYTES as u64 {
            return Err(PergamonError::InvalidPack(format!(
                ".perg-delta file exceeds maximum allowed size of {} MiB",
                MAX_DELTA_DECOMPRESSED_BYTES / (1024 * 1024)
            )));
        }
        let bytes = fs::read(input_path)?;
        self.import_delta_bytes(uploads_dir, &bytes)
    }

    /// Strictly verifies magic header, bounded Zstd decompression (max 64 MiB), BLAKE3 checksum,
    /// JSON schema, and upload blob digests before atomically merging into `library.db`.
    pub fn import_delta_bytes(&self, uploads_dir: &Path, bytes: &[u8]) -> Result<SyncImportReport> {
        let bundle = decode_and_verify_bundle(bytes)?;

        // Pre-validate every wiki article and decode/verify every upload blob BEFORE touching
        // either `uploads_dir` or `library.db`.
        validate_incoming_wiki_articles(&bundle.wiki_articles)?;
        let verified_uploads = verify_incoming_uploads(&bundle.public_uploads)?;

        // Persist newly verified upload blobs atomically (content-addressed by BLAKE3, so safe
        // and idempotent even if DB already contains some of them).
        for upload in &verified_uploads {
            let blob_path = uploads_dir.join(&upload.meta.blake3_hex);
            if !blob_path.exists() {
                write_blob_atomic(uploads_dir, &upload.meta.blake3_hex, &upload.raw_bytes)?;
            }
        }

        let source_label = if bundle.source_node.trim().is_empty() {
            "remote node".to_owned()
        } else {
            bundle.source_node.trim().chars().take(64).collect()
        };

        let mut report = SyncImportReport {
            bundle_id: bundle.bundle_id,
            articles_added: 0,
            articles_updated: 0,
            conflicts_created: 0,
            revisions_added: 0,
            annotations_added: 0,
            uploads_added: 0,
        };

        let mut conn = self.conn();
        let tx = conn.transaction()?;

        for incoming_article in &bundle.wiki_articles {
            merge_wiki_article(&tx, incoming_article, &source_label, &mut report)?;
        }

        for incoming_ann in &bundle.public_annotations {
            merge_public_annotation(&tx, incoming_ann, &mut report)?;
        }

        for verified_upload in &verified_uploads {
            merge_public_upload(&tx, verified_upload, &mut report)?;
        }

        tx.commit()?;
        Ok(report)
    }
}

struct UploadRowCandidate {
    upload_id: String,
    blake3_hex: String,
    filename: String,
    mime_type: String,
    title: String,
    extracted_text: String,
    body_html: String,
    taxonomy: Vec<String>,
    uploaded_by: String,
    created_at: String,
}

struct VerifiedSyncUpload<'a> {
    meta: &'a SyncUpload,
    clean_filename: String,
    mime_type: String,
    extracted_text: String,
    body_html: String,
    raw_bytes: Vec<u8>,
}

fn query_sync_wiki_articles(
    conn: &Connection,
    since: Option<&str>,
) -> Result<Vec<SyncWikiArticle>> {
    let mut articles = Vec::new();
    let map_article = |r: &rusqlite::Row<'_>| -> rusqlite::Result<SyncWikiArticle> {
        let taxonomy_json: String = r.get(4)?;
        let has_conflict: i64 = r.get(6)?;
        Ok(SyncWikiArticle {
            article_id: r.get(0)?,
            slug: r.get(1)?,
            title: r.get(2)?,
            summary: r.get(3)?,
            taxonomy: decode_taxonomy_json(&taxonomy_json),
            current_rev_id: r.get(5)?,
            has_conflict: has_conflict != 0,
            created_at: r.get(7)?,
            updated_at: r.get(8)?,
            revisions: Vec::new(),
        })
    };

    if let Some(since_ts) = since {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT a.article_id, a.slug, a.title, a.summary, a.taxonomy_json, \
                    a.current_rev_id, a.has_conflict, a.created_at, a.updated_at \
             FROM wiki_articles a \
             LEFT JOIN wiki_revisions r ON r.article_id = a.article_id \
             WHERE a.updated_at >= ?1 OR r.created_at >= ?1 \
             ORDER BY a.created_at ASC, a.article_id ASC",
        )?;
        let rows = stmt.query_map(params![since_ts], map_article)?;
        for row in rows {
            articles.push(row?);
        }
    } else {
        let mut stmt = conn.prepare(
            "SELECT article_id, slug, title, summary, taxonomy_json, \
                    current_rev_id, has_conflict, created_at, updated_at \
             FROM wiki_articles \
             ORDER BY created_at ASC, article_id ASC",
        )?;
        let rows = stmt.query_map([], map_article)?;
        for row in rows {
            articles.push(row?);
        }
    }

    let mut rev_stmt = conn.prepare(
        "SELECT rev_id, article_id, parent_rev_id, author_name, body_md, \
                change_note, is_conflict, created_at \
         FROM wiki_revisions \
         WHERE article_id = ?1 \
         ORDER BY created_at ASC, rev_id ASC",
    )?;

    for article in &mut articles {
        let rev_rows = rev_stmt.query_map(params![article.article_id], |r| {
            let is_conflict: i64 = r.get(6)?;
            Ok(WikiRevision {
                rev_id: r.get(0)?,
                article_id: r.get(1)?,
                parent_rev_id: r.get(2)?,
                author_name: r.get(3)?,
                body_md: r.get(4)?,
                change_note: r.get(5)?,
                is_conflict: is_conflict != 0,
                created_at: r.get(7)?,
            })
        })?;
        for rev in rev_rows {
            article.revisions.push(rev?);
        }
    }

    Ok(articles)
}

fn query_sync_public_annotations(
    conn: &Connection,
    since: Option<&str>,
) -> Result<Vec<SyncAnnotation>> {
    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<SyncAnnotation> {
        Ok(SyncAnnotation {
            annotation_id: r.get(0)?,
            author_username: r.get(1)?,
            author_display_name: r.get(2)?,
            pack_id: r.get(3)?,
            slug: r.get(4)?,
            doc_title: r.get(5)?,
            text_quote: r.get(6)?,
            prefix: r.get(7)?,
            suffix: r.get(8)?,
            note_body: r.get(9)?,
            color: r.get(10)?,
            created_at: r.get(11)?,
            updated_at: r.get(12)?,
        })
    };

    let mut out = Vec::new();
    if let Some(since_ts) = since {
        let mut stmt = conn.prepare(
            "SELECT a.annotation_id, \
                    COALESCE(p.username, 'community'), \
                    COALESCE(p.display_name, 'Community Reader'), \
                    a.pack_id, a.slug, a.doc_title, a.text_quote, a.prefix, a.suffix, \
                    a.note_body, a.color, a.created_at, a.updated_at \
             FROM annotations a \
             LEFT JOIN profiles p ON p.profile_id = a.profile_id \
             WHERE a.is_public = 1 AND a.updated_at >= ?1 \
             ORDER BY a.created_at ASC, a.annotation_id ASC",
        )?;
        let rows = stmt.query_map(params![since_ts], map_row)?;
        for row in rows {
            out.push(row?);
        }
    } else {
        let mut stmt = conn.prepare(
            "SELECT a.annotation_id, \
                    COALESCE(p.username, 'community'), \
                    COALESCE(p.display_name, 'Community Reader'), \
                    a.pack_id, a.slug, a.doc_title, a.text_quote, a.prefix, a.suffix, \
                    a.note_body, a.color, a.created_at, a.updated_at \
             FROM annotations a \
             LEFT JOIN profiles p ON p.profile_id = a.profile_id \
             WHERE a.is_public = 1 \
             ORDER BY a.created_at ASC, a.annotation_id ASC",
        )?;
        let rows = stmt.query_map([], map_row)?;
        for row in rows {
            out.push(row?);
        }
    }

    Ok(out)
}

fn query_sync_public_uploads(
    conn: &Connection,
    since: Option<&str>,
) -> Result<Vec<UploadRowCandidate>> {
    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<UploadRowCandidate> {
        let taxonomy_json: String = r.get(7)?;
        Ok(UploadRowCandidate {
            upload_id: r.get(0)?,
            blake3_hex: r.get(1)?,
            filename: r.get(2)?,
            mime_type: r.get(3)?,
            title: r.get(4)?,
            extracted_text: r.get(5)?,
            body_html: r.get(6)?,
            taxonomy: decode_taxonomy_json(&taxonomy_json),
            uploaded_by: r.get(8)?,
            created_at: r.get(9)?,
        })
    };

    let mut out = Vec::new();
    if let Some(since_ts) = since {
        let mut stmt = conn.prepare(
            "SELECT upload_id, blake3_hex, filename, mime_type, title, \
                    extracted_text, body_html, taxonomy_json, uploaded_by, created_at \
             FROM uploads \
             WHERE is_public = 1 AND created_at >= ?1 \
             ORDER BY created_at ASC, upload_id ASC",
        )?;
        let rows = stmt.query_map(params![since_ts], map_row)?;
        for row in rows {
            out.push(row?);
        }
    } else {
        let mut stmt = conn.prepare(
            "SELECT upload_id, blake3_hex, filename, mime_type, title, \
                    extracted_text, body_html, taxonomy_json, uploaded_by, created_at \
             FROM uploads \
             WHERE is_public = 1 \
             ORDER BY created_at ASC, upload_id ASC",
        )?;
        let rows = stmt.query_map([], map_row)?;
        for row in rows {
            out.push(row?);
        }
    }

    Ok(out)
}

fn decode_and_verify_bundle(bytes: &[u8]) -> Result<DeltaBundle> {
    if bytes.len() < PERG_DELTA_HEADER_LEN {
        return Err(PergamonError::InvalidPack(
            "invalid .perg-delta bundle: truncated header".to_owned(),
        ));
    }
    if &bytes[..12] != PERG_DELTA_MAGIC {
        return Err(PergamonError::InvalidPack(
            "invalid .perg-delta bundle: bad magic header".to_owned(),
        ));
    }

    let expected_hash = &bytes[12..44];
    let compressed = &bytes[44..];

    let decoder = zstd::stream::read::Decoder::new(Cursor::new(compressed)).map_err(|err| {
        PergamonError::Compression(format!("failed to initialize zstd decoder: {err}"))
    })?;

    let mut json_bytes = Vec::new();
    let max_plus_one = (MAX_DELTA_DECOMPRESSED_BYTES as u64).saturating_add(1);
    decoder
        .take(max_plus_one)
        .read_to_end(&mut json_bytes)
        .map_err(|err| {
            PergamonError::Compression(format!("failed to decompress .perg-delta payload: {err}"))
        })?;

    if json_bytes.len() > MAX_DELTA_DECOMPRESSED_BYTES {
        return Err(PergamonError::InvalidPack(format!(
            "decompressed .perg-delta payload exceeds maximum allowed size ({} MiB)",
            MAX_DELTA_DECOMPRESSED_BYTES / (1024 * 1024)
        )));
    }

    let actual_hash = blake3::hash(&json_bytes);
    if actual_hash.as_bytes() != expected_hash {
        return Err(PergamonError::IntegrityMismatch {
            target: ".perg-delta payload".to_owned(),
            expected: bytes_to_hex(expected_hash),
            actual: actual_hash.to_hex().to_string(),
        });
    }

    let bundle: DeltaBundle = serde_json::from_slice(&json_bytes).map_err(|err| {
        PergamonError::InvalidPack(format!("malformed .perg-delta JSON payload: {err}"))
    })?;

    if bundle.format_version != PERG_DELTA_FORMAT_VERSION {
        return Err(PergamonError::UnsupportedVersion(format!(
            "perg-delta format v{}",
            bundle.format_version
        )));
    }

    Ok(bundle)
}

fn is_valid_sync_wiki_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 120
        && !slug.eq_ignore_ascii_case("new")
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn validate_incoming_wiki_articles(articles: &[SyncWikiArticle]) -> Result<()> {
    for article in articles {
        if !is_valid_sync_wiki_slug(&article.slug) {
            return Err(PergamonError::InvalidPack(format!(
                "wiki article in .perg-delta has invalid slug '{}': must be 1..=120 ASCII [a-zA-Z0-9_-] characters and not 'new'",
                article.slug
            )));
        }
        if article.title.trim().is_empty() {
            return Err(PergamonError::InvalidPack(format!(
                "wiki article '{}' in .perg-delta has empty title",
                article.slug
            )));
        }
        if article.revisions.is_empty() {
            return Err(PergamonError::InvalidPack(format!(
                "wiki article '{}' in .perg-delta has no revisions",
                article.slug
            )));
        }
        for rev in &article.revisions {
            if rev.rev_id.trim().is_empty() {
                return Err(PergamonError::InvalidPack(format!(
                    "wiki article '{}' has a revision with empty rev_id",
                    article.slug
                )));
            }
            if rev.body_md.len() > MAX_WIKI_BODY_BYTES {
                return Err(PergamonError::InvalidPack(format!(
                    "wiki revision '{}' exceeds maximum body size",
                    rev.rev_id
                )));
            }
        }
    }
    Ok(())
}

fn verify_incoming_uploads<'a>(uploads: &'a [SyncUpload]) -> Result<Vec<VerifiedSyncUpload<'a>>> {
    let mut verified = Vec::with_capacity(uploads.len());
    for upload in uploads {
        if !is_valid_blake3_hex(&upload.blake3_hex) {
            return Err(PergamonError::InvalidPack(format!(
                "synced upload '{}' has invalid blake3_hex",
                upload.filename
            )));
        }
        let raw_bytes = base64_decode(&upload.blob_b64).map_err(|msg| {
            PergamonError::InvalidPack(format!(
                "synced upload '{}' has invalid base64 payload: {msg}",
                upload.filename
            ))
        })?;
        if raw_bytes.is_empty() || raw_bytes.len() > MAX_SYNC_UPLOAD_BLOB_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                "synced upload '{}' blob size {} bytes is out of bounds",
                upload.filename,
                raw_bytes.len()
            )));
        }
        let actual_hex = blake3::hash(&raw_bytes).to_hex().to_string();
        if actual_hex != upload.blake3_hex {
            return Err(PergamonError::IntegrityMismatch {
                target: format!("synced upload '{}'", upload.filename),
                expected: upload.blake3_hex.clone(),
                actual: actual_hex,
            });
        }

        let clean_filename = sanitize_filename(&upload.filename);
        let mime_type = detect_mime_type(&clean_filename, &raw_bytes).to_owned();
        let (extracted_text, body_html) =
            extract_upload_content(&clean_filename, &mime_type, &raw_bytes);

        verified.push(VerifiedSyncUpload {
            meta: upload,
            clean_filename,
            mime_type,
            extracted_text,
            body_html,
            raw_bytes,
        });
    }
    Ok(verified)
}

struct ExistingWikiRow {
    article_id: String,
    title: String,
    taxonomy_json: String,
    current_rev_id: Option<String>,
}

fn merge_wiki_article(
    tx: &Transaction<'_>,
    incoming: &SyncWikiArticle,
    source_label: &str,
    report: &mut SyncImportReport,
) -> Result<()> {
    let slug = incoming.slug.trim();
    let incoming_head = resolve_incoming_head_revision(incoming)?;

    let existing_article: Option<ExistingWikiRow> = tx
        .query_row(
            "SELECT article_id, title, taxonomy_json, current_rev_id \
             FROM wiki_articles WHERE slug = ?1",
            params![slug],
            |r| {
                Ok(ExistingWikiRow {
                    article_id: r.get(0)?,
                    title: r.get(1)?,
                    taxonomy_json: r.get(2)?,
                    current_rev_id: r.get(3)?,
                })
            },
        )
        .optional()?;

    match existing_article {
        None => {
            // Slug does not exist locally: insert new article + all its revisions + FTS entry.
            let local_article_id = resolve_new_article_id(tx, &incoming.article_id)?;
            let plain_text = extract_markdown_plain_text(&incoming_head.body_md);
            let summary = if incoming.summary.trim().is_empty() {
                build_summary(&plain_text)
            } else {
                incoming.summary.trim().to_owned()
            };
            let clean_taxa = normalize_taxonomy(&incoming.taxonomy);
            let taxonomy_json = encode_taxonomy_json(&clean_taxa);
            let tags = clean_taxa.join(" ");
            let created_at = non_empty_timestamp(&incoming.created_at);
            let updated_at = non_empty_timestamp(&incoming.updated_at);

            tx.execute(
                "INSERT INTO wiki_articles \
                 (article_id, slug, title, summary, taxonomy_json, current_rev_id, \
                  has_conflict, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    local_article_id,
                    slug,
                    incoming.title.trim(),
                    summary,
                    taxonomy_json,
                    incoming_head.rev_id,
                    i64::from(incoming.has_conflict),
                    created_at,
                    updated_at,
                ],
            )?;

            for rev in &incoming.revisions {
                let inserted = tx.execute(
                    "INSERT OR IGNORE INTO wiki_revisions \
                     (rev_id, article_id, parent_rev_id, author_name, body_md, \
                      change_note, is_conflict, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        rev.rev_id,
                        local_article_id,
                        rev.parent_rev_id,
                        normalize_author(&rev.author_name),
                        rev.body_md,
                        rev.change_note,
                        i64::from(rev.is_conflict),
                        non_empty_timestamp(&rev.created_at),
                    ],
                )?;
                report.revisions_added += inserted;
            }

            refresh_wiki_fts(
                tx,
                &local_article_id,
                slug,
                incoming.title.trim(),
                &normalize_author(&incoming_head.author_name),
                &plain_text,
                &tags,
            )?;

            report.articles_added += 1;
        }
        Some(ExistingWikiRow {
            article_id: local_article_id,
            title: local_title,
            taxonomy_json: local_taxonomy_json,
            current_rev_id: local_current_rev_id,
        }) => {
            // Snapshot local revisions BEFORE inserting incoming revisions so re-importing the
            // same bundle (even after a prior conflict merge) is strictly idempotent.
            let pre_existing_revs = load_article_rev_ids(tx, &local_article_id)?;

            // Insert any missing incoming revisions bound to `local_article_id`.
            for rev in &incoming.revisions {
                let inserted = tx.execute(
                    "INSERT OR IGNORE INTO wiki_revisions \
                     (rev_id, article_id, parent_rev_id, author_name, body_md, \
                      change_note, is_conflict, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        rev.rev_id,
                        local_article_id,
                        rev.parent_rev_id,
                        normalize_author(&rev.author_name),
                        rev.body_md,
                        rev.change_note,
                        i64::from(rev.is_conflict),
                        non_empty_timestamp(&rev.created_at),
                    ],
                )?;
                report.revisions_added += inserted;
            }

            // 1. Incoming head is already in local history -> already up to date (no-op).
            if pre_existing_revs.contains(&incoming_head.rev_id) {
                return Ok(());
            }

            let Some(local_head_id) = local_current_rev_id else {
                // Local article has no current revision: fast-forward to incoming head.
                apply_fast_forward(tx, &local_article_id, slug, incoming, incoming_head)?;
                report.articles_updated += 1;
                return Ok(());
            };

            let rev_graph = load_article_revision_graph(tx, &local_article_id)?;

            // 2. Incoming head is an ancestor of local head -> local is ahead (no-op).
            if is_ancestor(&incoming_head.rev_id, &local_head_id, &rev_graph.parents) {
                return Ok(());
            }

            // 3. Local head is an ancestor of incoming head -> clean fast-forward!
            if is_ancestor(&local_head_id, &incoming_head.rev_id, &rev_graph.parents) {
                apply_fast_forward(tx, &local_article_id, slug, incoming, incoming_head)?;
                report.articles_updated += 1;
                return Ok(());
            }

            // 3b. Post-conflict round-trip resolution: if the remote node already incorporated
            //     our `local_head_id` during a conflict merge (and `incoming_head` is either
            //     that conflict merge revision or a descendant resolving it), fast-forward cleanly
            //     instead of creating a second ping-pong conflict!
            let incoming_already_incorporated_local =
                incoming.revisions.iter().any(|r| r.rev_id == local_head_id)
                    && has_conflict_in_lineage(&incoming_head.rev_id, &rev_graph);
            if incoming_already_incorporated_local {
                apply_fast_forward(tx, &local_article_id, slug, incoming, incoming_head)?;
                report.articles_updated += 1;
                return Ok(());
            }

            // 4. Concurrent divergent edits (neither is an ancestor of the other):
            //    Preserve BOTH revisions in `wiki_revisions`, mark the incoming head revision
            //    with `is_conflict = 1`, create a non-destructive merged conflict revision as
            //    the new `current_rev_id`, set `wiki_articles.has_conflict = 1`, and re-index FTS.
            tx.execute(
                "UPDATE wiki_revisions SET is_conflict = 1 WHERE rev_id = ?1 AND article_id = ?2",
                params![incoming_head.rev_id, local_article_id],
            )?;

            let local_rev = load_revision(tx, &local_article_id, &local_head_id)?;
            let merged_body = build_conflict_merged_markdown(
                &local_rev.author_name,
                &local_rev.created_at,
                &local_rev.body_md,
                &normalize_author(&incoming_head.author_name),
                &non_empty_timestamp(&incoming_head.created_at),
                &incoming_head.body_md,
                source_label,
            );

            let merge_rev_id = uuidv7();
            let now = utc_now_iso8601();
            let change_note = format!(
                "Sync conflict from {source_label}: preserved local ({}) and incoming ({}) revisions",
                short_id(&local_head_id),
                short_id(&incoming_head.rev_id),
            );
            let plain_text = extract_markdown_plain_text(&merged_body);
            let summary = build_summary(&plain_text);

            let mut merged_taxa = decode_taxonomy_json(&local_taxonomy_json);
            for tag in normalize_taxonomy(&incoming.taxonomy) {
                if !merged_taxa.contains(&tag) {
                    merged_taxa.push(tag);
                }
            }
            let taxonomy_json = encode_taxonomy_json(&merged_taxa);
            let tags = merged_taxa.join(" ");

            tx.execute(
                "INSERT INTO wiki_revisions \
                 (rev_id, article_id, parent_rev_id, author_name, body_md, \
                  change_note, is_conflict, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)",
                params![
                    merge_rev_id,
                    local_article_id,
                    local_head_id,
                    "Sneakernet Sync",
                    merged_body,
                    change_note,
                    now,
                ],
            )?;
            report.revisions_added += 1;

            tx.execute(
                "UPDATE wiki_articles \
                 SET summary = ?1, taxonomy_json = ?2, current_rev_id = ?3, \
                     has_conflict = 1, updated_at = ?4 \
                 WHERE article_id = ?5",
                params![summary, taxonomy_json, merge_rev_id, now, local_article_id],
            )?;

            refresh_wiki_fts(
                tx,
                &local_article_id,
                slug,
                &local_title,
                "Sneakernet Sync",
                &plain_text,
                &tags,
            )?;

            report.conflicts_created += 1;
        }
    }

    Ok(())
}

fn apply_fast_forward(
    tx: &Transaction<'_>,
    local_article_id: &str,
    slug: &str,
    incoming: &SyncWikiArticle,
    incoming_head: &WikiRevision,
) -> Result<()> {
    let plain_text = extract_markdown_plain_text(&incoming_head.body_md);
    let summary = if incoming.summary.trim().is_empty() {
        build_summary(&plain_text)
    } else {
        incoming.summary.trim().to_owned()
    };
    let clean_taxa = normalize_taxonomy(&incoming.taxonomy);
    let taxonomy_json = encode_taxonomy_json(&clean_taxa);
    let tags = clean_taxa.join(" ");
    let updated_at = non_empty_timestamp(&incoming.updated_at);

    tx.execute(
        "UPDATE wiki_articles \
         SET title = ?1, summary = ?2, taxonomy_json = ?3, current_rev_id = ?4, \
             has_conflict = ?5, updated_at = ?6 \
         WHERE article_id = ?7",
        params![
            incoming.title.trim(),
            summary,
            taxonomy_json,
            incoming_head.rev_id,
            i64::from(incoming.has_conflict),
            updated_at,
            local_article_id,
        ],
    )?;

    refresh_wiki_fts(
        tx,
        local_article_id,
        slug,
        incoming.title.trim(),
        &normalize_author(&incoming_head.author_name),
        &plain_text,
        &tags,
    )?;

    Ok(())
}

fn merge_public_annotation(
    tx: &Transaction<'_>,
    incoming: &SyncAnnotation,
    report: &mut SyncImportReport,
) -> Result<()> {
    let annotation_id = incoming.annotation_id.trim();
    let pack_id = incoming.pack_id.trim();
    let slug = incoming.slug.trim();
    if annotation_id.is_empty() || pack_id.is_empty() || slug.is_empty() {
        return Ok(());
    }

    let exists: bool = tx
        .query_row(
            "SELECT 1 FROM annotations WHERE annotation_id = ?1",
            params![annotation_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if exists {
        return Ok(());
    }

    let profile_id = ensure_sync_attribution_profile(
        tx,
        &incoming.author_username,
        &incoming.author_display_name,
    )?;

    let doc_title = if incoming.doc_title.trim().is_empty() {
        slug
    } else {
        incoming.doc_title.trim()
    };
    let color = normalize_color(&incoming.color);
    let created_at = non_empty_timestamp(&incoming.created_at);
    let updated_at = non_empty_timestamp(&incoming.updated_at);

    let inserted = tx.execute(
        "INSERT OR IGNORE INTO annotations \
         (annotation_id, profile_id, pack_id, slug, doc_title, text_quote, prefix, suffix, \
          note_body, color, is_public, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, ?11, ?12)",
        params![
            annotation_id,
            profile_id,
            pack_id,
            slug,
            doc_title,
            incoming.text_quote,
            incoming.prefix,
            incoming.suffix,
            incoming.note_body,
            color,
            created_at,
            updated_at,
        ],
    )?;
    report.annotations_added += inserted;
    Ok(())
}

fn ensure_sync_attribution_profile(
    tx: &Transaction<'_>,
    author_username: &str,
    author_display_name: &str,
) -> Result<String> {
    let sync_username = build_sync_username(author_username);
    if let Some(existing_id) = tx
        .query_row(
            "SELECT profile_id FROM profiles WHERE username = ?1",
            params![sync_username],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        return Ok(existing_id);
    }

    let profile_id = uuidv7();
    let display_name = {
        let trimmed = author_display_name.trim();
        if trimmed.is_empty() {
            sync_username.clone()
        } else {
            trimmed.chars().take(80).collect()
        }
    };
    let now = utc_now_iso8601();

    tx.execute(
        "INSERT INTO profiles (profile_id, username, display_name, pin_hash, created_at) \
         VALUES (?1, ?2, ?3, NULL, ?4)",
        params![profile_id, sync_username, display_name, now],
    )?;

    Ok(profile_id)
}

fn build_sync_username(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    let candidate = if trimmed.is_empty() {
        "sync-community".to_owned()
    } else if trimmed.starts_with("sync-") {
        trimmed.to_owned()
    } else {
        format!("sync-{trimmed}")
    };
    candidate.chars().take(32).collect()
}

fn merge_public_upload(
    tx: &Transaction<'_>,
    verified: &VerifiedSyncUpload<'_>,
    report: &mut SyncImportReport,
) -> Result<()> {
    let exists: bool = tx
        .query_row(
            "SELECT 1 FROM uploads WHERE blake3_hex = ?1",
            params![verified.meta.blake3_hex],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if exists {
        return Ok(());
    }

    let upload_id = resolve_new_upload_id(tx, &verified.meta.upload_id)?;
    let title = {
        let t = verified.meta.title.trim();
        if t.is_empty() {
            verified.clean_filename.clone()
        } else {
            t.chars().take(200).collect()
        }
    };
    let mut clean_taxa = normalize_taxonomy(&verified.meta.taxonomy);
    if clean_taxa.is_empty() {
        clean_taxa.push("local".to_owned());
    }
    let taxonomy_json = encode_taxonomy_json(&clean_taxa);
    let uploaded_by = {
        let u = verified.meta.uploaded_by.trim();
        if u.is_empty() {
            "anonymous".to_owned()
        } else {
            u.chars().take(80).collect()
        }
    };
    let created_at = non_empty_timestamp(&verified.meta.created_at);
    let size_bytes = verified.raw_bytes.len() as i64;
    let fts_body = if verified.extracted_text.trim().is_empty() {
        verified.clean_filename.as_str()
    } else {
        verified.extracted_text.as_str()
    };
    let fts_tags = clean_taxa.join(" ");

    tx.execute(
        "INSERT INTO uploads \
         (upload_id, blake3_hex, filename, mime_type, size_bytes, title, \
          extracted_text, body_html, taxonomy_json, is_public, uploaded_by, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10, ?11)",
        params![
            upload_id,
            verified.meta.blake3_hex,
            verified.clean_filename,
            verified.mime_type,
            size_bytes,
            title,
            verified.extracted_text,
            verified.body_html,
            taxonomy_json,
            uploaded_by,
            created_at,
        ],
    )?;

    tx.execute(
        "INSERT INTO fts_local (kind, item_id, slug, title, author, body_text, tags) \
         VALUES ('upload', ?1, ?1, ?2, ?3, ?4, ?5)",
        params![upload_id, title, uploaded_by, fts_body, fts_tags],
    )?;

    report.uploads_added += 1;
    Ok(())
}

fn resolve_incoming_head_revision(article: &SyncWikiArticle) -> Result<&WikiRevision> {
    if let Some(ref cur_id) = article.current_rev_id
        && let Some(found) = article.revisions.iter().find(|r| r.rev_id == *cur_id)
    {
        return Ok(found);
    }

    article
        .revisions
        .iter()
        .max_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.rev_id.cmp(&b.rev_id))
        })
        .ok_or_else(|| {
            PergamonError::InvalidPack(format!(
                "wiki article '{}' has no head revision",
                article.slug
            ))
        })
}

fn resolve_new_article_id(tx: &Transaction<'_>, preferred: &str) -> Result<String> {
    let candidate = preferred.trim();
    if !candidate.is_empty() {
        let taken: bool = tx
            .query_row(
                "SELECT 1 FROM wiki_articles WHERE article_id = ?1",
                params![candidate],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !taken {
            return Ok(candidate.to_owned());
        }
    }
    Ok(uuidv7())
}

fn resolve_new_upload_id(tx: &Transaction<'_>, preferred: &str) -> Result<String> {
    let candidate = preferred.trim();
    if !candidate.is_empty() {
        let taken: bool = tx
            .query_row(
                "SELECT 1 FROM uploads WHERE upload_id = ?1",
                params![candidate],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !taken {
            return Ok(candidate.to_owned());
        }
    }
    Ok(uuidv7())
}

fn load_article_rev_ids(tx: &Transaction<'_>, article_id: &str) -> Result<HashSet<String>> {
    let mut stmt = tx.prepare("SELECT rev_id FROM wiki_revisions WHERE article_id = ?1")?;
    let rows = stmt.query_map(params![article_id], |r| r.get::<_, String>(0))?;
    let mut set = HashSet::new();
    for row in rows {
        set.insert(row?);
    }
    Ok(set)
}

struct RevisionGraph {
    parents: HashMap<String, Option<String>>,
    is_conflict: HashMap<String, bool>,
}

fn load_article_revision_graph(tx: &Transaction<'_>, article_id: &str) -> Result<RevisionGraph> {
    let mut stmt = tx.prepare(
        "SELECT rev_id, parent_rev_id, is_conflict FROM wiki_revisions WHERE article_id = ?1",
    )?;
    let rows = stmt.query_map(params![article_id], |r| {
        let is_conflict: i64 = r.get(2)?;
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            is_conflict != 0,
        ))
    })?;
    let mut parents = HashMap::new();
    let mut is_conflict = HashMap::new();
    for row in rows {
        let (rev_id, parent, conflict_flag) = row?;
        parents.insert(rev_id.clone(), parent);
        is_conflict.insert(rev_id, conflict_flag);
    }
    Ok(RevisionGraph {
        parents,
        is_conflict,
    })
}

/// Returns `true` if `head_rev_id` or any `parent_rev_id` ancestor of `head_rev_id` has
/// `is_conflict == true`. Guards against cycles.
fn has_conflict_in_lineage(head_rev_id: &str, graph: &RevisionGraph) -> bool {
    let mut visited = HashSet::new();
    let mut cursor = head_rev_id;
    while visited.insert(cursor) {
        if graph.is_conflict.get(cursor).copied().unwrap_or(false) {
            return true;
        }
        let Some(Some(parent)) = graph.parents.get(cursor) else {
            return false;
        };
        cursor = parent.as_str();
    }
    false
}

fn load_revision(tx: &Transaction<'_>, article_id: &str, rev_id: &str) -> Result<WikiRevision> {
    let rev = tx
        .query_row(
            "SELECT rev_id, article_id, parent_rev_id, author_name, body_md, \
                    change_note, is_conflict, created_at \
             FROM wiki_revisions WHERE article_id = ?1 AND rev_id = ?2",
            params![article_id, rev_id],
            |r| {
                let is_conflict: i64 = r.get(6)?;
                Ok(WikiRevision {
                    rev_id: r.get(0)?,
                    article_id: r.get(1)?,
                    parent_rev_id: r.get(2)?,
                    author_name: r.get(3)?,
                    body_md: r.get(4)?,
                    change_note: r.get(5)?,
                    is_conflict: is_conflict != 0,
                    created_at: r.get(7)?,
                })
            },
        )
        .optional()?;
    rev.ok_or_else(|| {
        PergamonError::NotFound(format!(
            "local wiki revision '{rev_id}' for article '{article_id}'"
        ))
    })
}

/// Returns `true` if `ancestor_id` is equal to `descendant_id` or reachable by following
/// `parent_rev_id` pointers upward from `descendant_id`. Guards against cycles.
fn is_ancestor(
    ancestor_id: &str,
    descendant_id: &str,
    parent_map: &HashMap<String, Option<String>>,
) -> bool {
    if ancestor_id == descendant_id {
        return true;
    }
    let mut visited = HashSet::new();
    let mut cursor = descendant_id;
    while visited.insert(cursor) {
        let Some(Some(parent)) = parent_map.get(cursor) else {
            return false;
        };
        if parent == ancestor_id {
            return true;
        }
        cursor = parent.as_str();
    }
    false
}

fn build_conflict_merged_markdown(
    local_author: &str,
    local_created_at: &str,
    local_body: &str,
    incoming_author: &str,
    incoming_created_at: &str,
    incoming_body: &str,
    source_label: &str,
) -> String {
    format!(
        "> **Sync Conflict Detected** — Both the local and incoming versions have been preserved below. Edit this article to merge them and clear the conflict flag.\n\n\
         <<<<<<< Local ({local_author}, {local_created_at})\n\
         {local_body}\n\
         =======\n\
         {incoming_body}\n\
         >>>>>>> Incoming ({incoming_author}, {incoming_created_at}, from {source_label})\n"
    )
}

fn refresh_wiki_fts(
    tx: &Transaction<'_>,
    article_id: &str,
    slug: &str,
    title: &str,
    author: &str,
    body_text: &str,
    tags: &str,
) -> Result<()> {
    tx.execute(
        "DELETE FROM fts_local WHERE kind = 'wiki' AND item_id = ?1",
        params![article_id],
    )?;
    tx.execute(
        "INSERT INTO fts_local (kind, item_id, slug, title, author, body_text, tags) \
         VALUES ('wiki', ?1, ?2, ?3, ?4, ?5, ?6)",
        params![article_id, slug, title, author, body_text, tags],
    )?;
    Ok(())
}

fn write_file_atomic(output_path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let file_name = output_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sync.perg-delta");
    let tmp_path = parent.join(format!(".tmp-{file_name}-{}", uuidv7()));

    let res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp_path, output_path)?;
        Ok(())
    })();

    if let Err(err) = res {
        let _ = fs::remove_file(&tmp_path);
        return Err(PergamonError::Io(err));
    }
    Ok(())
}

fn write_blob_atomic(uploads_dir: &Path, blake3_hex: &str, bytes: &[u8]) -> Result<()> {
    fs::create_dir_all(uploads_dir)?;
    let final_path = uploads_dir.join(blake3_hex);
    write_file_atomic(&final_path, bytes)
}

fn normalize_author(author_name: &str) -> String {
    let trimmed = author_name.trim();
    if trimmed.is_empty() {
        DEFAULT_WIKI_AUTHOR.to_owned()
    } else {
        trimmed.chars().take(80).collect()
    }
}

fn normalize_taxonomy(taxonomy: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in taxonomy {
        let clean = raw.trim().to_ascii_lowercase();
        if !clean.is_empty() && clean.len() <= 64 && !out.contains(&clean) {
            out.push(clean);
        }
    }
    out
}

fn non_empty_timestamp(ts: &str) -> String {
    let trimmed = ts.trim();
    if trimmed.is_empty() {
        utc_now_iso8601()
    } else {
        trimmed.to_owned()
    }
}

fn sanitize_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .filter(|&c| !c.is_control())
        .take(255)
        .collect::<String>();
    let trimmed = base.trim_matches('.');
    if trimmed.is_empty() {
        "upload.bin".to_owned()
    } else {
        base
    }
}

fn short_id(id: &str) -> String {
    let n = id.chars().count();
    id.chars().skip(n.saturating_sub(8)).collect()
}

fn extract_markdown_plain_text(md: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);

    let mut out = String::with_capacity(md.len());
    for event in Parser::new_ext(md, options) {
        match event {
            Event::Text(text) | Event::Code(text) => {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(text.as_ref());
            }
            Event::SoftBreak | Event::HardBreak | Event::Rule if !out.ends_with(' ') => {
                out.push(' ');
            }
            _ => {}
        }
    }

    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn build_summary(plain_text: &str) -> String {
    let normalized = plain_text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= MAX_SUMMARY_CHARS {
        return normalized;
    }
    let truncated: String = normalized.chars().take(MAX_SUMMARY_CHARS - 1).collect();
    format!("{}…", truncated.trim_end())
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes `input` using standard RFC 4648 base64 with `=` padding.
fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;

        out.push(B64_TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(B64_TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Decodes standard RFC 4648 base64 (ignoring ASCII whitespace).
fn base64_decode(input: &str) -> std::result::Result<Vec<u8>, &'static str> {
    let filtered: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if filtered.len() % 4 != 0 {
        return Err("base64 length must be a multiple of 4");
    }
    let mut out = Vec::with_capacity((filtered.len() / 4) * 3);
    for (idx, chunk) in filtered.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == filtered.len();
        let v0 = b64_val(chunk[0]).ok_or("invalid base64 character")?;
        let v1 = b64_val(chunk[1]).ok_or("invalid base64 character")?;

        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        if (pad2 || pad3) && !is_last {
            return Err("unexpected base64 padding before end");
        }
        if pad2 && !pad3 {
            return Err("invalid base64 padding sequence");
        }

        let v2 = if pad2 {
            0
        } else {
            b64_val(chunk[2]).ok_or("invalid base64 character")?
        };
        let v3 = if pad3 {
            0
        } else {
            b64_val(chunk[3]).ok_or("invalid base64 character")?
        };

        let n = ((v0 as u32) << 18) | ((v1 as u32) << 12) | ((v2 as u32) << 6) | (v3 as u32);
        out.push(((n >> 16) & 0xFF) as u8);
        if !pad2 {
            out.push(((n >> 8) & 0xFF) as u8);
        }
        if !pad3 {
            out.push((n & 0xFF) as u8);
        }
    }
    Ok(out)
}

fn b64_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::library::annotations::NewAnnotation;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct NodeSandbox {
        root: PathBuf,
        db: LibraryDb,
        uploads_dir: PathBuf,
    }

    impl NodeSandbox {
        fn new(name: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("pergamon_sync_{name}_{}_{seq}", std::process::id()));
            let uploads_dir = root.join("uploads");
            fs::create_dir_all(&uploads_dir).expect("create uploads dir");
            let db = LibraryDb::open(&root.join("library.db")).expect("open library.db");
            Self {
                root,
                db,
                uploads_dir,
            }
        }
    }

    impl Drop for NodeSandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn base64_roundtrips_all_byte_values_and_lengths() {
        for len in 0..=17 {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            let encoded = base64_encode(&data);
            let decoded = base64_decode(&encoded).expect("decode base64");
            assert_eq!(decoded, data, "roundtrip failed for len={len}");
        }
        let all_bytes: Vec<u8> = (0u8..=255).collect();
        assert_eq!(
            base64_decode(&base64_encode(&all_bytes)).expect("decode all bytes"),
            all_bytes
        );
        assert!(base64_decode("abc").is_err());
        assert!(base64_decode("@@@@").is_err());
    }

    #[test]
    fn export_pi_a_import_pi_b_merges_wiki_public_annotations_and_uploads_excluding_private() {
        let pi_a = NodeSandbox::new("pi_a_basic");
        let pi_b = NodeSandbox::new("pi_b_basic");

        // Pi A: create a PIN-protected profile with one PUBLIC and one PRIVATE annotation.
        let alice = pi_a
            .db
            .create_profile("alice", "Alice Med", Some("super-secret-pin-9999"))
            .expect("create alice");

        pi_a.db
            .create_annotation(NewAnnotation {
                profile_id: alice.profile_id.clone(),
                pack_id: "med-pack".to_owned(),
                slug: "wound-care".to_owned(),
                doc_title: "Wound Care".to_owned(),
                text_quote: "clean boiled water".to_owned(),
                prefix: "Use ".to_owned(),
                suffix: " immediately".to_owned(),
                note_body: "Community tip: boil 3 minutes above 2000m.".to_owned(),
                color: "green".to_owned(),
                is_public: true,
            })
            .expect("create public annotation");

        pi_a.db
            .create_annotation(NewAnnotation {
                profile_id: alice.profile_id.clone(),
                pack_id: "med-pack".to_owned(),
                slug: "wound-care".to_owned(),
                doc_title: "Wound Care".to_owned(),
                text_quote: "private note quote".to_owned(),
                prefix: String::new(),
                suffix: String::new(),
                note_body: "SECRET PRIVATE MEDICAL DIARY DO NOT EXPORT".to_owned(),
                color: "rose".to_owned(),
                is_public: false,
            })
            .expect("create private annotation");

        // Pi A: create a wiki article + edit revision.
        pi_a.db
            .create_wiki_article(
                "Biosand Water Filter",
                Some("biosand-filter"),
                "# Biosand Filter\n\nLayer coarse gravel, fine gravel, and washed sand.",
                "Alice Med",
                &["water".to_owned()],
                "Initial draft",
            )
            .expect("create wiki article");
        pi_a.db
            .edit_wiki_article(
                "biosand-filter",
                "Biosand Water Filter",
                "# Biosand Filter\n\nLayer coarse gravel, fine gravel, and washed sand.\n\nAllow schmutzdecke biolayer 2 weeks to mature.",
                "Alice Med",
                &["water".to_owned(), "sanitation".to_owned()],
                "Added biolayer maturity note",
            )
            .expect("edit wiki article");

        // Pi A: store one PUBLIC upload and one PRIVATE upload.
        let public_file =
            b"# Field Rainwater Checklist\n\nInspect gutters and first-flush diverter.";
        let pub_upload = pi_a
            .db
            .store_upload(
                &pi_a.uploads_dir,
                "rainwater_checklist.md",
                Some("Rainwater Checklist"),
                public_file,
                &["water".to_owned()],
                "Alice Med",
                true,
            )
            .expect("store public upload");

        let private_file = b"PRIVATE CACHE MAP COORDINATES";
        pi_a.db
            .store_upload(
                &pi_a.uploads_dir,
                "private_stash.txt",
                Some("Private Stash"),
                private_file,
                &["local".to_owned()],
                "Alice Med",
                false,
            )
            .expect("store private upload");

        // Export from Pi A to disk.
        let bundle_path = pi_a.root.join("usb_transfer.perg-delta");
        let export_report = pi_a
            .db
            .export_delta(
                &pi_a.uploads_dir,
                &bundle_path,
                &ExportOptions {
                    since: None,
                    include_uploads: true,
                    source_node: "pi-alpha".to_owned(),
                },
            )
            .expect("export delta from Pi A");

        assert_eq!(export_report.articles_exported, 1);
        assert_eq!(export_report.revisions_exported, 2);
        assert_eq!(export_report.annotations_exported, 1);
        assert_eq!(export_report.uploads_exported, 1);
        assert_eq!(export_report.blake3_hex.len(), 64);

        // Verify bundle never leaks private annotation, private upload, or PIN hash.
        let raw_bundle = fs::read(&bundle_path).expect("read bundle file");
        let decoded_bundle = decode_and_verify_bundle(&raw_bundle).expect("verify bundle");
        let json_dump = serde_json::to_string(&decoded_bundle).expect("serialize bundle");
        assert!(!json_dump.contains("SECRET PRIVATE MEDICAL DIARY"));
        assert!(!json_dump.contains("PRIVATE CACHE MAP"));
        assert!(!json_dump.contains("super-secret-pin"));
        assert!(!json_dump.contains("$argon2"));

        // Import into Pi B.
        let import_report = pi_b
            .db
            .import_delta(&pi_b.uploads_dir, &bundle_path)
            .expect("import delta into Pi B");

        assert_eq!(import_report.bundle_id, export_report.bundle_id);
        assert_eq!(import_report.articles_added, 1);
        assert_eq!(import_report.articles_updated, 0);
        assert_eq!(import_report.conflicts_created, 0);
        assert_eq!(import_report.revisions_added, 2);
        assert_eq!(import_report.annotations_added, 1);
        assert_eq!(import_report.uploads_added, 1);

        // Verify wiki article, revisions, and FTS5 on Pi B.
        let b_article = pi_b
            .db
            .get_wiki_article("biosand-filter")
            .expect("get wiki on Pi B")
            .expect("wiki article exists on Pi B");
        assert_eq!(b_article.article.title, "Biosand Water Filter");
        assert!(!b_article.article.has_conflict);
        assert!(b_article.revision.body_md.contains("schmutzdecke biolayer"));
        let b_revs = pi_b
            .db
            .list_wiki_revisions(&b_article.article.article_id)
            .expect("list revisions on Pi B");
        assert_eq!(b_revs.len(), 2);

        let wiki_hits = pi_b
            .db
            .search_local_fts("schmutzdecke", Some("wiki"), 10)
            .expect("fts wiki search on Pi B");
        assert_eq!(wiki_hits.len(), 1);
        assert_eq!(wiki_hits[0].slug, "biosand-filter");

        // Verify public annotation merged under synthetic `sync-alice` profile, without private note.
        let b_profiles = pi_b.db.list_profiles().expect("list profiles on Pi B");
        assert_eq!(b_profiles.len(), 1);
        assert_eq!(b_profiles[0].username, "sync-alice");
        assert_eq!(b_profiles[0].display_name, "Alice Med");
        assert!(!b_profiles[0].has_pin);

        let b_anns = pi_b
            .db
            .list_annotations_for_doc("nonexistent-local", "med-pack", "wound-care")
            .expect("list public annotations on Pi B");
        assert_eq!(b_anns.len(), 1);
        assert_eq!(
            b_anns[0].note_body,
            "Community tip: boil 3 minutes above 2000m."
        );
        assert!(b_anns[0].is_public);

        // Verify public upload + disk blob + FTS5 on Pi B, and private upload excluded.
        let b_uploads = pi_b.db.list_uploads(10).expect("list uploads on Pi B");
        assert_eq!(b_uploads.len(), 1);
        assert_eq!(b_uploads[0].blake3_hex, pub_upload.blake3_hex);
        assert_eq!(b_uploads[0].title, "Rainwater Checklist");
        let b_blob = fs::read(pi_b.uploads_dir.join(&pub_upload.blake3_hex))
            .expect("read synced upload blob on Pi B");
        assert_eq!(b_blob, public_file);

        let upload_hits = pi_b
            .db
            .search_local_fts("diverter", Some("upload"), 10)
            .expect("fts upload search on Pi B");
        assert_eq!(upload_hits.len(), 1);
    }

    #[test]
    fn tampered_bundle_fails_blake3_without_modifying_target_db() {
        let pi_a = NodeSandbox::new("pi_a_tamper");
        let pi_b = NodeSandbox::new("pi_b_tamper");

        pi_a.db
            .create_wiki_article(
                "Solar Oven",
                Some("solar-oven"),
                "Line a cardboard box with foil and glass lid.",
                "Sam",
                &["energy".to_owned()],
                "Initial",
            )
            .expect("create article");

        let (mut bundle_bytes, _) = pi_a
            .db
            .export_delta_bytes(&pi_a.uploads_dir, &ExportOptions::default())
            .expect("export delta");

        // 1. Tamper with a byte inside the 32-byte BLAKE3 digest header -> must return IntegrityMismatch.
        let mut bad_hash_bundle = bundle_bytes.clone();
        bad_hash_bundle[20] ^= 0xFF;
        let err = pi_b
            .db
            .import_delta_bytes(&pi_b.uploads_dir, &bad_hash_bundle)
            .expect_err("tampered BLAKE3 header must fail");
        assert!(
            matches!(err, PergamonError::IntegrityMismatch { .. }),
            "expected IntegrityMismatch, got {err:?}"
        );

        // 2. Tamper with a byte inside the compressed payload -> must fail cleanly.
        let last = bundle_bytes.len() - 1;
        bundle_bytes[last] ^= 0x55;
        let err2 = pi_b
            .db
            .import_delta_bytes(&pi_b.uploads_dir, &bundle_bytes)
            .expect_err("tampered compressed payload must fail");
        assert!(
            matches!(
                err2,
                PergamonError::Compression(_) | PergamonError::IntegrityMismatch { .. }
            ),
            "expected compression or integrity error, got {err2:?}"
        );

        // 3. Target Pi B DB must remain completely untouched.
        assert!(
            pi_b.db
                .list_wiki_articles(10)
                .expect("list articles on Pi B")
                .is_empty()
        );
        assert!(
            pi_b.db
                .list_uploads(10)
                .expect("list uploads on Pi B")
                .is_empty()
        );
        assert!(
            pi_b.db
                .list_profiles()
                .expect("list profiles on Pi B")
                .is_empty()
        );
    }

    #[test]
    fn reimporting_same_bundle_is_idempotent_and_supports_fast_forward() {
        let pi_a = NodeSandbox::new("pi_a_idem");
        let pi_b = NodeSandbox::new("pi_b_idem");

        let alice = pi_a
            .db
            .create_profile("alice", "Alice", None)
            .expect("profile");
        pi_a.db
            .create_annotation(NewAnnotation {
                profile_id: alice.profile_id,
                pack_id: "ag-pack".to_owned(),
                slug: "compost".to_owned(),
                doc_title: "Composting".to_owned(),
                text_quote: "carbon to nitrogen".to_owned(),
                prefix: String::new(),
                suffix: String::new(),
                note_body: "Aim for 30:1 ratio.".to_owned(),
                color: "yellow".to_owned(),
                is_public: true,
            })
            .expect("annotation");
        pi_a.db
            .create_wiki_article(
                "Root Cellar",
                Some("root-cellar"),
                "Maintain 0-4C and high humidity for winter roots.",
                "Alice",
                &["agriculture".to_owned()],
                "v1",
            )
            .expect("article");
        pi_a.db
            .store_upload(
                &pi_a.uploads_dir,
                "seed_chart.txt",
                Some("Seed Chart"),
                b"Tomatoes: 18-24C germination",
                &["agriculture".to_owned()],
                "Alice",
                true,
            )
            .expect("upload");

        let (bundle1, _) = pi_a
            .db
            .export_delta_bytes(&pi_a.uploads_dir, &ExportOptions::default())
            .expect("export 1");

        let first = pi_b
            .db
            .import_delta_bytes(&pi_b.uploads_dir, &bundle1)
            .expect("first import");
        assert_eq!(first.articles_added, 1);
        assert_eq!(first.annotations_added, 1);
        assert_eq!(first.uploads_added, 1);

        // Re-importing the exact same bundle must be a complete no-op.
        let second = pi_b
            .db
            .import_delta_bytes(&pi_b.uploads_dir, &bundle1)
            .expect("second import");
        assert_eq!(second.articles_added, 0);
        assert_eq!(second.articles_updated, 0);
        assert_eq!(second.conflicts_created, 0);
        assert_eq!(second.revisions_added, 0);
        assert_eq!(second.annotations_added, 0);
        assert_eq!(second.uploads_added, 0);

        // Now Pi A makes a sequential edit -> Pi B should fast-forward cleanly without conflict!
        pi_a.db
            .edit_wiki_article(
                "root-cellar",
                "Root Cellar Guide",
                "Maintain 0-4C and 90% humidity. Vent warm air at night.",
                "Alice",
                &["agriculture".to_owned(), "storage".to_owned()],
                "v2 venting tip",
            )
            .expect("edit on Pi A");

        let (bundle2, _) = pi_a
            .db
            .export_delta_bytes(&pi_a.uploads_dir, &ExportOptions::default())
            .expect("export 2");

        let ff = pi_b
            .db
            .import_delta_bytes(&pi_b.uploads_dir, &bundle2)
            .expect("fast-forward import");
        assert_eq!(ff.articles_added, 0);
        assert_eq!(ff.articles_updated, 1);
        assert_eq!(ff.conflicts_created, 0);
        assert_eq!(ff.revisions_added, 1);

        let updated = pi_b
            .db
            .get_wiki_article("root-cellar")
            .expect("get root-cellar")
            .expect("exists");
        assert_eq!(updated.article.title, "Root Cellar Guide");
        assert!(!updated.article.has_conflict);
        assert!(updated.revision.body_md.contains("Vent warm air at night."));
    }

    #[test]
    fn concurrent_divergent_wiki_edits_create_non_destructive_conflict_preserving_both_authors() {
        let pi_a = NodeSandbox::new("pi_a_conflict");
        let pi_b = NodeSandbox::new("pi_b_conflict");

        // Common ancestor created on Pi A and synced to Pi B.
        pi_a.db
            .create_wiki_article(
                "Emergency Radio Frequencies",
                Some("radio-freqs"),
                "Base schedule: check channel 1 at noon.",
                "Coordinator",
                &["comms".to_owned()],
                "Initial base",
            )
            .expect("create base");

        let (base_bundle, _) = pi_a
            .db
            .export_delta_bytes(&pi_a.uploads_dir, &ExportOptions::default())
            .expect("export base");
        pi_b.db
            .import_delta_bytes(&pi_b.uploads_dir, &base_bundle)
            .expect("import base to Pi B");

        // Divergent edit on Pi A (by Alice).
        let rev_a = pi_a
            .db
            .edit_wiki_article(
                "radio-freqs",
                "Emergency Radio Frequencies",
                "North Valley update: use 146.520 MHz simplex at 18:00 UTC.",
                "Alice",
                &["comms".to_owned(), "north".to_owned()],
                "North Valley schedule",
            )
            .expect("edit on Pi A");

        // Concurrent divergent edit on Pi B (by Bob).
        let rev_b = pi_b
            .db
            .edit_wiki_article(
                "radio-freqs",
                "Emergency Radio Frequencies",
                "River Camp update: monitor GMRS channel 7 every 4 hours.",
                "Bob",
                &["comms".to_owned(), "river".to_owned()],
                "River Camp schedule",
            )
            .expect("edit on Pi B");

        // Export Pi A -> import into Pi B.
        let (delta_a, _) = pi_a
            .db
            .export_delta_bytes(
                &pi_a.uploads_dir,
                &ExportOptions {
                    since: None,
                    include_uploads: true,
                    source_node: "pi-north".to_owned(),
                },
            )
            .expect("export Pi A");

        let report = pi_b
            .db
            .import_delta_bytes(&pi_b.uploads_dir, &delta_a)
            .expect("import divergent delta into Pi B");

        assert_eq!(report.articles_added, 0);
        assert_eq!(report.articles_updated, 0);
        assert_eq!(report.conflicts_created, 1);

        // Verify article on Pi B has `has_conflict = true` and BOTH authors' text preserved!
        let merged = pi_b
            .db
            .get_wiki_article("radio-freqs")
            .expect("get radio-freqs")
            .expect("exists");
        assert!(merged.article.has_conflict);
        assert!(merged.revision.is_conflict);
        assert!(
            merged
                .revision
                .body_md
                .contains("River Camp update: monitor GMRS channel 7 every 4 hours.")
        );
        assert!(
            merged
                .revision
                .body_md
                .contains("North Valley update: use 146.520 MHz simplex at 18:00 UTC.")
        );
        assert!(merged.revision.body_md.contains("<<<<<<< Local"));
        assert!(merged.revision.body_md.contains("======="));
        assert!(merged.revision.body_md.contains(">>>>>>> Incoming"));
        assert!(merged.article.taxonomy.contains(&"north".to_owned()));
        assert!(merged.article.taxonomy.contains(&"river".to_owned()));

        // Verify all 4 revisions exist in history: base, Bob's rev, Alice's conflict rev, and merged rev.
        let revs = pi_b
            .db
            .list_wiki_revisions(&merged.article.article_id)
            .expect("list revisions");
        assert_eq!(revs.len(), 4);
        let alice_stored = revs
            .iter()
            .find(|r| r.rev_id == rev_a.revision.rev_id)
            .expect("Alice's revision preserved");
        assert!(alice_stored.is_conflict);
        let bob_stored = revs
            .iter()
            .find(|r| r.rev_id == rev_b.revision.rev_id)
            .expect("Bob's revision preserved");
        assert!(!bob_stored.is_conflict);

        // Both versions must be searchable via FTS5.
        assert_eq!(
            pi_b.db
                .search_local_fts("simplex", Some("wiki"), 5)
                .expect("fts north")
                .len(),
            1
        );
        assert_eq!(
            pi_b.db
                .search_local_fts("GMRS", Some("wiki"), 5)
                .expect("fts river")
                .len(),
            1
        );

        // Re-importing the exact same divergent bundle must be idempotent (no second conflict!).
        let repeat = pi_b
            .db
            .import_delta_bytes(&pi_b.uploads_dir, &delta_a)
            .expect("re-import divergent bundle");
        assert_eq!(repeat.conflicts_created, 0);
        assert_eq!(repeat.revisions_added, 0);
        assert_eq!(
            pi_b.db
                .list_wiki_revisions(&merged.article.article_id)
                .expect("revs after repeat")
                .len(),
            4
        );
    }

    #[test]
    fn post_conflict_resolution_round_trip_fast_forwards_cleanly_without_ping_pong() {
        let pi_a = NodeSandbox::new("pi_a_roundtrip");
        let pi_b = NodeSandbox::new("pi_b_roundtrip");

        // 1. Common ancestor synced from A -> B.
        pi_a.db
            .create_wiki_article(
                "Clinic Triage Protocol",
                Some("clinic-triage"),
                "Base triage checklist.",
                "Coordinator",
                &["medicine".to_owned()],
                "Initial base",
            )
            .expect("create base");
        let (base_bundle, _) = pi_a
            .db
            .export_delta_bytes(&pi_a.uploads_dir, &ExportOptions::default())
            .expect("export base");
        pi_b.db
            .import_delta_bytes(&pi_b.uploads_dir, &base_bundle)
            .expect("import base");

        // 2. A & B diverge concurrently.
        pi_a.db
            .edit_wiki_article(
                "clinic-triage",
                "Clinic Triage Protocol",
                "Base triage checklist.\n\nA addition: check airway first.",
                "Alice",
                &["medicine".to_owned()],
                "Alice edit",
            )
            .expect("edit A");
        pi_b.db
            .edit_wiki_article(
                "clinic-triage",
                "Clinic Triage Protocol",
                "Base triage checklist.\n\nB addition: tag severe bleeding red.",
                "Bob",
                &["medicine".to_owned()],
                "Bob edit",
            )
            .expect("edit B");

        // 3. B imports A -> conflict created on B.
        let (delta_a, _) = pi_a
            .db
            .export_delta_bytes(&pi_a.uploads_dir, &ExportOptions::default())
            .expect("export A");
        let conflict_report = pi_b
            .db
            .import_delta_bytes(&pi_b.uploads_dir, &delta_a)
            .expect("import A into B");
        assert_eq!(conflict_report.conflicts_created, 1);

        // 4. B edits to resolve the conflict cleanly.
        let resolved_b = pi_b
            .db
            .edit_wiki_article(
                "clinic-triage",
                "Clinic Triage Protocol",
                "Base triage checklist.\n\n1. Check airway first.\n2. Tag severe bleeding red.",
                "Bob",
                &["medicine".to_owned()],
                "Resolved sync conflict combining Alice and Bob notes",
            )
            .expect("resolve on B");
        assert!(!resolved_b.article.has_conflict);

        // 5. A imports B -> MUST fast-forward cleanly with 0 conflicts (no ping-pong!).
        let (delta_b, _) = pi_b
            .db
            .export_delta_bytes(&pi_b.uploads_dir, &ExportOptions::default())
            .expect("export B");
        let resolved_import = pi_a
            .db
            .import_delta_bytes(&pi_a.uploads_dir, &delta_b)
            .expect("import resolved B into A");
        assert_eq!(resolved_import.articles_added, 0);
        assert_eq!(resolved_import.articles_updated, 1);
        assert_eq!(resolved_import.conflicts_created, 0);

        let final_a = pi_a
            .db
            .get_wiki_article("clinic-triage")
            .expect("get on A")
            .expect("exists on A");
        assert!(!final_a.article.has_conflict);
        assert_eq!(final_a.revision.rev_id, resolved_b.revision.rev_id);
        assert!(final_a.revision.body_md.contains("1. Check airway first."));
        assert!(
            final_a
                .revision
                .body_md
                .contains("2. Tag severe bleeding red.")
        );
    }

    #[test]
    fn incoming_invalid_wiki_slugs_are_rejected_before_touching_db() {
        let pi_b = NodeSandbox::new("pi_b_bad_slug");
        let too_long = "a".repeat(121);
        let bad_slugs = [
            "",
            "new",
            "NEW",
            "../etc/passwd",
            "nested/path",
            "slug?query=1",
            "slug#frag",
            "has space",
            "bad\nline",
            too_long.as_str(),
        ];

        for bad_slug in bad_slugs {
            let bundle = DeltaBundle {
                format_version: PERG_DELTA_FORMAT_VERSION,
                bundle_id: uuidv7(),
                created_at: utc_now_iso8601(),
                source_node: "untrusted".to_owned(),
                wiki_articles: vec![SyncWikiArticle {
                    article_id: uuidv7(),
                    slug: bad_slug.to_owned(),
                    title: "Malicious Slug".to_owned(),
                    summary: "test".to_owned(),
                    taxonomy: vec![],
                    current_rev_id: Some("rev-1".to_owned()),
                    has_conflict: false,
                    created_at: utc_now_iso8601(),
                    updated_at: utc_now_iso8601(),
                    revisions: vec![WikiRevision {
                        rev_id: "rev-1".to_owned(),
                        article_id: "art-1".to_owned(),
                        parent_rev_id: None,
                        author_name: "Mallory".to_owned(),
                        body_md: "body".to_owned(),
                        change_note: "init".to_owned(),
                        is_conflict: false,
                        created_at: utc_now_iso8601(),
                    }],
                }],
                public_annotations: vec![],
                public_uploads: vec![],
            };

            let json = serde_json::to_vec(&bundle).expect("serialize");
            let digest = blake3::hash(&json);
            let compressed = zstd::stream::encode_all(Cursor::new(&json), 1).expect("zstd");
            let mut raw = Vec::with_capacity(PERG_DELTA_HEADER_LEN + compressed.len());
            raw.extend_from_slice(PERG_DELTA_MAGIC);
            raw.extend_from_slice(digest.as_bytes());
            raw.extend_from_slice(&compressed);

            let err = pi_b
                .db
                .import_delta_bytes(&pi_b.uploads_dir, &raw)
                .expect_err(&format!("bad slug '{bad_slug}' must be rejected"));
            assert!(
                matches!(err, PergamonError::InvalidPack(_)),
                "expected InvalidPack for '{bad_slug}', got {err:?}"
            );
        }

        assert!(
            pi_b.db
                .list_wiki_articles(10)
                .expect("list articles")
                .is_empty()
        );
    }
}

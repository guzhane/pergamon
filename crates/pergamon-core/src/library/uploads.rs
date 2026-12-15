//! Pi-side single-file uploads and bounded text extraction (PGM-405).

use std::fs::{self, File};
use std::io::{Cursor, Error as IoError, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use flate2::read::{DeflateDecoder, ZlibDecoder};
use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, TagEnd};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::error::{PergamonError, Result};
use crate::library::wiki::{is_safe_image_url, is_safe_url};
use crate::library::{
    LibraryDb, decode_taxonomy_json, encode_taxonomy_json, utc_now_iso8601, uuidv7, write_tx,
};

/// Hard cap on uploaded file size (50 MiB) for Raspberry Pi storage and memory safety.
pub const MAX_UPLOAD_BYTES: usize = 50 * 1024 * 1024;

/// Hard cap on extracted searchable text (512 KiB) to bound Pi 3 RAM and FTS5 index size.
pub const MAX_EXTRACTED_TEXT_BYTES: usize = 512 * 1024;

/// Maximum uncompressed bytes read across all entries of an uploaded EPUB ZIP archive (2 MiB)
/// to prevent zip-bomb OOM on Raspberry Pi 3.
const MAX_EPUB_UNCOMPRESSED_BYTES: usize = 2 * 1024 * 1024;

/// Maximum total Central Directory entries permitted in an uploaded EPUB archive (checked via
/// EOCD/ZIP64 EOCD before `ZipArchive::new` allocates per-entry metadata).
const MAX_EPUB_CENTRAL_DIR_ENTRIES: u64 = 4096;

/// Maximum total Central Directory bytes permitted in an uploaded EPUB archive (4 MiB).
const MAX_EPUB_CENTRAL_DIR_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum number of content files extracted from an EPUB archive.
const MAX_EPUB_CONTENT_FILES: usize = 512;

/// Maximum trailing bytes scanned for ZIP EOCD + ZIP64 EOCD Locator + ZIP64 EOCD
/// (65,535-byte max comment + 22-byte EOCD + 20-byte ZIP64 locator + 56-byte ZIP64 EOCD).
const MAX_ZIP_EOCD_SCAN_BYTES: u64 = 65_633;

/// Maximum raw markup input slice decoded for Markdown/HTML extraction (2 MiB).
const MAX_MARKUP_INPUT_BYTES: usize = 4 * MAX_EXTRACTED_TEXT_BYTES;

/// Streaming I/O chunk size (64 KiB) for hashing and promoting staged uploads.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// MIME sniffing head buffer size (4 KiB).
const MIME_SNIFF_BYTES: usize = 4 * 1024;

/// Maximum bytes parsed for a single PDF string or TJ array token.
const MAX_PDF_TOKEN_BYTES: usize = 64 * 1024;

/// Cumulative byte budget spent inside PDF token parsers across a single PDF upload (8 MiB)
/// so pathological/malformed PDFs stay strictly linear-time on Raspberry Pi 3.
const MAX_PDF_TOKEN_SCAN_BUDGET: usize = 8 * 1024 * 1024;

/// Lookback window before `stream` to locate the stream's own `<< ... >>` dictionary.
const PDF_STREAM_DICT_LOOKBACK: usize = 4096;

/// Maximum decompressed bytes read from a single `/FlateDecode` PDF content stream (2 MiB).
const MAX_PDF_DECOMPRESSED_STREAM_BYTES: usize = 2 * 1024 * 1024;

/// Maximum cumulative decompressed bytes across all `/FlateDecode` streams in a single PDF (8 MiB).
const MAX_PDF_TOTAL_DECOMPRESSED_BYTES: usize = 8 * 1024 * 1024;

/// Maximum compressed PDF stream size attempted for `/FlateDecode` decompression (4 MiB).
const MAX_PDF_COMPRESSED_STREAM_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum PDF size read directly into memory before switching to chunked file scanning (4 MiB).
const MAX_PDF_IN_MEMORY_BYTES: u64 = 4 * 1024 * 1024;

/// Metadata and extracted readable content for a locally uploaded file stored in `library.db`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadRecord {
    pub upload_id: String,
    pub blake3_hex: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub title: String,
    pub extracted_text: String,
    pub body_html: String,
    pub taxonomy: Vec<String>,
    pub is_public: bool,
    pub uploaded_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_profile_id: Option<String>,
    pub created_at: String,
}

/// Detects the MIME type of an uploaded file using magic-byte sniffing and filename extension.
#[must_use]
pub fn detect_mime_type(filename: &str, bytes: &[u8]) -> &'static str {
    let ext = filename_extension_lower(filename);

    // 1. Magic-byte detection for binary container/media formats.
    if bytes.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return "image/png";
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return "image/jpeg";
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp";
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return "video/mp4";
    }
    if bytes.starts_with(b"PK\x03\x04") {
        let prefix = &bytes[..bytes.len().min(128)];
        if ext.as_deref() == Some("epub")
            || prefix
                .windows(b"application/epub+zip".len())
                .any(|w| w == b"application/epub+zip")
        {
            return "application/epub+zip";
        }
        return "application/zip";
    }

    // 2. Filename extension mapping.
    match ext.as_deref() {
        Some("md" | "markdown") => "text/markdown",
        Some("html" | "htm") => "text/html",
        Some("txt") => "text/plain",
        Some("pdf") => "application/pdf",
        Some("epub") => "application/epub+zip",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("mp4") => "video/mp4",
        _ => sniff_text_mime(bytes),
    }
}

/// Performs memory-bounded content extraction for an uploaded file, returning
/// `(extracted_text, body_html)` where `extracted_text.len() <= MAX_EXTRACTED_TEXT_BYTES`
/// and `body_html` is sanitized for safe rendering.
#[must_use]
pub fn extract_upload_content(filename: &str, mime_type: &str, bytes: &[u8]) -> (String, String) {
    match mime_type {
        "text/markdown" => extract_markdown(bytes),
        "text/html" => extract_html(bytes),
        "text/plain" => extract_plain_text(bytes),
        "application/epub+zip" => extract_epub(bytes),
        "application/pdf" => extract_pdf(bytes),
        m if m.starts_with("image/") || m.starts_with("video/") => {
            // Templates render `<img>` or `<video controls>` directly using `/uploads/{id}/raw`.
            let caption = sanitize_filename(filename);
            let extracted = truncate_utf8_bytes(&caption, MAX_EXTRACTED_TEXT_BYTES).to_owned();
            (extracted, String::new())
        }
        _ => (
            String::new(),
            "<p class=\"muted\">Binary file stored locally. Use Download Original to open this file.</p>"
                .to_owned(),
        ),
    }
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl LibraryDb {
    /// Stores an uploaded file atomically under `uploads_dir/<blake3_hex>`, deduplicates by
    /// `(blake3_hex, is_public, owner_profile_id = None)`, extracts bounded text/HTML, and
    /// indexes public uploads into `uploads` + `fts_local` within a single IMMEDIATE transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn store_upload(
        &self,
        uploads_dir: &Path,
        filename: &str,
        title: Option<&str>,
        bytes: &[u8],
        taxonomy: &[String],
        uploaded_by: &str,
        is_public: bool,
    ) -> Result<UploadRecord> {
        if bytes.is_empty() {
            return Err(invalid_input("uploaded file must not be empty"));
        }
        if bytes.len() > MAX_UPLOAD_BYTES {
            return Err(invalid_input(&format!(
                "uploaded file exceeds maximum size of {} MiB",
                MAX_UPLOAD_BYTES / (1024 * 1024)
            )));
        }

        fs::create_dir_all(uploads_dir)?;
        let staged_path = uploads_dir.join(format!(".stage-mem-{}", uuidv7()));
        let _guard = TempFileGuard(staged_path.clone());
        {
            let mut file = File::create(&staged_path)?;
            file.write_all(bytes)?;
            file.flush()?;
        }

        self.store_upload_from_path(
            uploads_dir,
            &staged_path,
            filename,
            title,
            taxonomy,
            is_public,
            uploaded_by,
            None,
        )
    }

    /// Streams an already-staged upload file from `staged_file` in 64 KiB chunks (without loading
    /// up to 50 MiB into RAM), verifies size and EPUB EOCD caps, deduplicates per
    /// `(blake3_hex, is_public, owner_profile_id)`, extracts bounded searchable text/HTML,
    /// promotes the raw blob atomically into `uploads_dir/<blake3_hex>`, and commits metadata
    /// (indexing only `is_public == true` uploads into `fts_local`).
    #[allow(clippy::too_many_arguments)]
    pub fn store_upload_from_path(
        &self,
        uploads_dir: &Path,
        staged_file: &Path,
        filename: &str,
        title: Option<&str>,
        taxonomy: &[String],
        is_public: bool,
        uploaded_by: &str,
        owner_profile_id: Option<&str>,
    ) -> Result<UploadRecord> {
        let (size_bytes, blake3_hex, head_buf) = stream_hash_and_sniff_head(staged_file)?;
        if size_bytes == 0 {
            return Err(invalid_input("uploaded file must not be empty"));
        }

        let clean_filename = sanitize_filename(filename);
        let owner_norm = owner_profile_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        // Fast-path deduplication scoped to `(blake3_hex, is_public, owner_profile_id)` so
        // private uploads never leak metadata or block another user's public upload.
        if let Some(existing) =
            self.find_upload_by_dedup_key(&blake3_hex, is_public, owner_norm.as_deref())?
            && uploads_dir.join(&blake3_hex).exists()
        {
            return Ok(existing);
        }

        let mime_type = detect_mime_type(&clean_filename, &head_buf).to_owned();
        if mime_type == "application/epub+zip" {
            let mut epub_file = File::open(staged_file)?;
            validate_epub_eocd(&mut epub_file)?;
        }

        let final_title = normalize_title(title, &clean_filename);
        let final_taxonomy = normalize_taxonomy(taxonomy);
        let final_uploader = normalize_uploader(uploaded_by);
        let (extracted_text, body_html) =
            extract_upload_content_from_path(&clean_filename, &mime_type, staged_file)?;

        // Stage raw blob to a temp file in `uploads_dir` outside the DB lock, then promote
        // atomically inside `self.conn()` before `tx.commit()` to prevent creation/deletion TOCTOU.
        let final_blob_path = uploads_dir.join(&blake3_hex);
        let staged_tmp_path = if !final_blob_path.exists() {
            Some(stage_blob_temp_file(uploads_dir, staged_file, &blake3_hex)?)
        } else {
            None
        };
        let _tmp_cleanup = StagedTempCleanup(staged_tmp_path.clone());

        let upload_id = uuidv7();
        let created_at = utc_now_iso8601();
        let taxonomy_json = encode_taxonomy_json(&final_taxonomy);
        let fts_body = if extracted_text.trim().is_empty() {
            clean_filename.as_str()
        } else {
            extracted_text.as_str()
        };
        let fts_tags = final_taxonomy.join(" ");

        let mut conn = self.conn();
        let tx = write_tx(&mut conn)?;

        // Promote (or verify) the content-addressed blob while holding `self.conn()`.
        if !final_blob_path.exists() {
            if let Some(ref tmp_path) = staged_tmp_path {
                fs::rename(tmp_path, &final_blob_path)?;
            } else {
                promote_staged_blob_atomic(uploads_dir, staged_file, &blake3_hex)?;
            }
        }

        // Re-check deduplication inside IMMEDIATE transaction to handle concurrent identical uploads.
        if let Some(existing) =
            query_upload_by_dedup_key(&tx, &blake3_hex, is_public, owner_norm.as_deref())?
        {
            tx.commit()?;
            return Ok(existing);
        }

        tx.execute(
            "INSERT INTO uploads \
             (upload_id, blake3_hex, filename, mime_type, size_bytes, title, \
              extracted_text, body_html, taxonomy_json, is_public, uploaded_by, \
              owner_profile_id, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                upload_id,
                blake3_hex,
                clean_filename,
                mime_type,
                size_bytes as i64,
                final_title,
                extracted_text,
                body_html,
                taxonomy_json,
                i64::from(is_public),
                final_uploader,
                owner_norm,
                created_at,
            ],
        )?;

        if is_public {
            tx.execute(
                "INSERT INTO fts_local (kind, item_id, slug, title, author, body_text, tags) \
                 VALUES ('upload', ?1, ?1, ?2, ?3, ?4, ?5)",
                params![upload_id, final_title, final_uploader, fts_body, fts_tags],
            )?;
        }

        tx.commit()?;

        Ok(UploadRecord {
            upload_id,
            blake3_hex,
            filename: clean_filename,
            mime_type,
            size_bytes,
            title: final_title,
            extracted_text,
            body_html,
            taxonomy: final_taxonomy,
            is_public,
            uploaded_by: final_uploader,
            owner_profile_id: owner_norm,
            created_at,
        })
    }

    /// Fetches a single **public** upload record by `upload_id` (so anonymous routes never leak
    /// private uploads).
    pub fn get_upload(&self, upload_id: &str) -> Result<Option<UploadRecord>> {
        self.get_upload_visible(upload_id, None)
    }

    /// Fetches a single upload record by `upload_id` if it is public or owned by
    /// `viewer_profile_id`.
    pub fn get_upload_visible(
        &self,
        upload_id: &str,
        viewer_profile_id: Option<&str>,
    ) -> Result<Option<UploadRecord>> {
        let trimmed = upload_id.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }

        let viewer = viewer_profile_id.map(str::trim).filter(|s| !s.is_empty());
        let conn = self.read_conn();
        let record = if let Some(pid) = viewer {
            conn.query_row(
                "SELECT upload_id, blake3_hex, filename, mime_type, size_bytes, title, \
                        extracted_text, body_html, taxonomy_json, is_public, uploaded_by, \
                        owner_profile_id, created_at \
                 FROM uploads \
                 WHERE upload_id = ?1 AND (is_public = 1 OR owner_profile_id = ?2)",
                params![trimmed, pid],
                row_to_upload_record,
            )
            .optional()?
        } else {
            conn.query_row(
                "SELECT upload_id, blake3_hex, filename, mime_type, size_bytes, title, \
                        extracted_text, body_html, taxonomy_json, is_public, uploaded_by, \
                        owner_profile_id, created_at \
                 FROM uploads \
                 WHERE upload_id = ?1 AND is_public = 1",
                params![trimmed],
                row_to_upload_record,
            )
            .optional()?
        };
        Ok(record)
    }

    /// Lists **public** uploaded files ordered newest first, capped at `limit`.
    pub fn list_uploads(&self, limit: usize) -> Result<Vec<UploadRecord>> {
        self.list_uploads_visible(None, limit)
    }

    /// Lists uploaded files visible to `viewer_profile_id` (public uploads plus private uploads
    /// owned by `viewer_profile_id`), ordered newest first and capped at `limit`.
    pub fn list_uploads_visible(
        &self,
        viewer_profile_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<UploadRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let viewer = viewer_profile_id.map(str::trim).filter(|s| !s.is_empty());
        let conn = self.read_conn();

        let mut uploads = Vec::new();
        if let Some(pid) = viewer {
            let mut stmt = conn.prepare(
                "SELECT upload_id, blake3_hex, filename, mime_type, size_bytes, title, \
                        extracted_text, body_html, taxonomy_json, is_public, uploaded_by, \
                        owner_profile_id, created_at \
                 FROM uploads \
                 WHERE is_public = 1 OR owner_profile_id = ?1 \
                 ORDER BY created_at DESC, upload_id DESC \
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![pid, limit_i64], row_to_upload_record)?;
            for row in rows {
                uploads.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT upload_id, blake3_hex, filename, mime_type, size_bytes, title, \
                        extracted_text, body_html, taxonomy_json, is_public, uploaded_by, \
                        owner_profile_id, created_at \
                 FROM uploads \
                 WHERE is_public = 1 \
                 ORDER BY created_at DESC, upload_id DESC \
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit_i64], row_to_upload_record)?;
            for row in rows {
                uploads.push(row?);
            }
        }
        Ok(uploads)
    }

    /// Deletes an upload record and its `fts_local` entry, removing the raw blob file from
    /// `uploads_dir` after commit only when `COUNT(*) == 0` remaining rows reference `blake3_hex`.
    pub fn delete_upload(&self, uploads_dir: &Path, upload_id: &str) -> Result<bool> {
        let trimmed = upload_id.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }

        let mut conn = self.conn();
        let (deleted_hash, remaining_refs) = {
            let tx = write_tx(&mut conn)?;

            let blake3_hex: Option<String> = tx
                .query_row(
                    "SELECT blake3_hex FROM uploads WHERE upload_id = ?1",
                    params![trimmed],
                    |r| r.get(0),
                )
                .optional()?;

            let Some(hex) = blake3_hex else {
                tx.commit()?;
                return Ok(false);
            };

            tx.execute("DELETE FROM uploads WHERE upload_id = ?1", params![trimmed])?;
            tx.execute(
                "DELETE FROM fts_local WHERE kind = 'upload' AND item_id = ?1",
                params![trimmed],
            )?;

            let remaining: i64 = tx.query_row(
                "SELECT COUNT(*) FROM uploads WHERE blake3_hex = ?1",
                params![hex],
                |r| r.get(0),
            )?;

            tx.commit()?;
            (hex, remaining)
        };

        if remaining_refs == 0 && is_valid_blake3_hex(&deleted_hash) {
            let blob_path = uploads_dir.join(&deleted_hash);
            if let Err(err) = fs::remove_file(&blob_path)
                && err.kind() != ErrorKind::NotFound
            {
                return Err(PergamonError::Io(err));
            }
        }
        drop(conn);

        Ok(true)
    }

    /// Deletes an upload record only if `viewer_profile_id` is authorized to delete it
    /// (the owning profile for owned uploads, or any caller for unowned public uploads),
    /// removing the raw disk blob after commit only when zero rows still reference `blake3_hex`.
    pub fn delete_upload_for_viewer(
        &self,
        uploads_dir: &Path,
        upload_id: &str,
        viewer_profile_id: Option<&str>,
    ) -> Result<bool> {
        let trimmed = upload_id.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let viewer = viewer_profile_id.map(str::trim).filter(|s| !s.is_empty());

        let mut conn = self.conn();
        let (deleted_hash, remaining_refs) = {
            let tx = write_tx(&mut conn)?;

            let row: Option<(String, i64, Option<String>)> = tx
                .query_row(
                    "SELECT blake3_hex, is_public, owner_profile_id \
                     FROM uploads WHERE upload_id = ?1",
                    params![trimmed],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;

            let Some((hex, is_public_int, owner)) = row else {
                tx.commit()?;
                return Ok(false);
            };

            let allowed = match owner.as_deref() {
                Some(owner_pid) => viewer == Some(owner_pid),
                None => is_public_int != 0,
            };
            if !allowed {
                tx.commit()?;
                return Ok(false);
            }

            tx.execute("DELETE FROM uploads WHERE upload_id = ?1", params![trimmed])?;
            tx.execute(
                "DELETE FROM fts_local WHERE kind = 'upload' AND item_id = ?1",
                params![trimmed],
            )?;

            let remaining: i64 = tx.query_row(
                "SELECT COUNT(*) FROM uploads WHERE blake3_hex = ?1",
                params![hex],
                |r| r.get(0),
            )?;

            tx.commit()?;
            (hex, remaining)
        };

        if remaining_refs == 0 && is_valid_blake3_hex(&deleted_hash) {
            let blob_path = uploads_dir.join(&deleted_hash);
            if let Err(err) = fs::remove_file(&blob_path)
                && err.kind() != ErrorKind::NotFound
            {
                return Err(PergamonError::Io(err));
            }
        }
        drop(conn);

        Ok(true)
    }

    fn find_upload_by_dedup_key(
        &self,
        blake3_hex: &str,
        is_public: bool,
        owner_profile_id: Option<&str>,
    ) -> Result<Option<UploadRecord>> {
        let conn = self.read_conn();
        query_upload_by_dedup_key(&conn, blake3_hex, is_public, owner_profile_id)
    }
}

/// Validates that a hash string is exactly 64 lowercase ASCII hex digits (safe for path joins).
#[must_use]
pub fn is_valid_blake3_hex(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn query_upload_by_dedup_key(
    conn: &rusqlite::Connection,
    blake3_hex: &str,
    is_public: bool,
    owner_profile_id: Option<&str>,
) -> Result<Option<UploadRecord>> {
    let record = conn
        .query_row(
            "SELECT upload_id, blake3_hex, filename, mime_type, size_bytes, title, \
                    extracted_text, body_html, taxonomy_json, is_public, uploaded_by, \
                    owner_profile_id, created_at \
             FROM uploads \
             WHERE blake3_hex = ?1 AND is_public = ?2 AND owner_profile_id IS ?3 \
             LIMIT 1",
            params![blake3_hex, i64::from(is_public), owner_profile_id],
            row_to_upload_record,
        )
        .optional()?;
    Ok(record)
}

fn row_to_upload_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<UploadRecord> {
    let size_raw: i64 = r.get(4)?;
    let taxonomy_raw: String = r.get(8)?;
    let is_public_raw: i64 = r.get(9)?;
    Ok(UploadRecord {
        upload_id: r.get(0)?,
        blake3_hex: r.get(1)?,
        filename: r.get(2)?,
        mime_type: r.get(3)?,
        size_bytes: size_raw.max(0) as u64,
        title: r.get(5)?,
        extracted_text: r.get(6)?,
        body_html: r.get(7)?,
        taxonomy: decode_taxonomy_json(&taxonomy_raw),
        is_public: is_public_raw != 0,
        uploaded_by: r.get(10)?,
        owner_profile_id: r.get(11)?,
        created_at: r.get(12)?,
    })
}

fn stream_hash_and_sniff_head(path: &Path) -> Result<(u64, String, Vec<u8>)> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut head = Vec::with_capacity(MIME_SNIFF_BYTES);
    let mut buf = [0u8; STREAM_CHUNK_BYTES];
    let mut total: u64 = 0;

    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_UPLOAD_BYTES as u64 {
            return Err(invalid_input(&format!(
                "uploaded file exceeds maximum size of {} MiB",
                MAX_UPLOAD_BYTES / (1024 * 1024)
            )));
        }
        if head.len() < MIME_SNIFF_BYTES {
            let take = (MIME_SNIFF_BYTES - head.len()).min(n);
            head.extend_from_slice(&buf[..take]);
        }
        hasher.update(&buf[..n]);
    }

    Ok((total, hasher.finalize().to_hex().to_string(), head))
}

struct StagedTempCleanup(Option<PathBuf>);

impl Drop for StagedTempCleanup {
    fn drop(&mut self) {
        if let Some(ref path) = self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn stage_blob_temp_file(
    uploads_dir: &Path,
    staged_file: &Path,
    blake3_hex: &str,
) -> Result<PathBuf> {
    fs::create_dir_all(uploads_dir)?;
    let tmp_path = uploads_dir.join(format!(".tmp-{blake3_hex}-{}", uuidv7()));

    let write_res = (|| -> std::io::Result<()> {
        let mut src = File::open(staged_file)?;
        let mut dst = File::create(&tmp_path)?;
        let mut buf = [0u8; STREAM_CHUNK_BYTES];
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n])?;
        }
        dst.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(PergamonError::Io(err));
    }
    Ok(tmp_path)
}

fn promote_staged_blob_atomic(
    uploads_dir: &Path,
    staged_file: &Path,
    blake3_hex: &str,
) -> Result<()> {
    let final_path = uploads_dir.join(blake3_hex);
    if final_path.exists() {
        return Ok(());
    }
    let tmp_path = stage_blob_temp_file(uploads_dir, staged_file, blake3_hex)?;
    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(PergamonError::Io(err));
    }
    Ok(())
}

/// Bounded streaming content extraction from an on-disk staged file (never reads a 50 MiB file
/// into RAM).
pub(crate) fn extract_upload_content_from_path(
    filename: &str,
    mime_type: &str,
    path: &Path,
) -> Result<(String, String)> {
    match mime_type {
        "text/markdown" => {
            let buf = read_bounded_prefix(path, MAX_MARKUP_INPUT_BYTES)?;
            Ok(extract_markdown(&buf))
        }
        "text/html" => {
            let buf = read_bounded_prefix(path, MAX_MARKUP_INPUT_BYTES)?;
            Ok(extract_html(&buf))
        }
        "text/plain" => {
            let buf = read_bounded_prefix(path, MAX_EXTRACTED_TEXT_BYTES)?;
            Ok(extract_plain_text(&buf))
        }
        "application/epub+zip" => {
            let file = File::open(path)?;
            Ok(extract_epub_reader(file))
        }
        "application/pdf" => {
            let file = File::open(path)?;
            Ok(extract_pdf_reader(file))
        }
        m if m.starts_with("image/") || m.starts_with("video/") => {
            let caption = sanitize_filename(filename);
            let extracted = truncate_utf8_bytes(&caption, MAX_EXTRACTED_TEXT_BYTES).to_owned();
            Ok((extracted, String::new()))
        }
        _ => Ok((
            String::new(),
            "<p class=\"muted\">Binary file stored locally. Use Download Original to open this file.</p>"
                .to_owned(),
        )),
    }
}

fn read_bounded_prefix(path: &Path, max_bytes: usize) -> Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut buf = Vec::new();
    file.take(max_bytes as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

fn filename_extension_lower(filename: &str) -> Option<String> {
    let base = sanitize_filename(filename);
    let (_, ext) = base.rsplit_once('.')?;
    let trimmed = ext.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_ascii_lowercase())
    }
}

fn sniff_text_mime(bytes: &[u8]) -> &'static str {
    let sample = &bytes[..bytes.len().min(512)];
    let text = String::from_utf8_lossy(sample);
    let trimmed = text.trim_start().to_ascii_lowercase();
    if trimmed.starts_with("<svg") || (trimmed.starts_with("<?xml") && trimmed.contains("<svg")) {
        return "image/svg+xml";
    }
    if trimmed.starts_with("<!doctype html") || trimmed.starts_with("<html") {
        return "text/html";
    }
    "application/octet-stream"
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

fn normalize_title(title: Option<&str>, clean_filename: &str) -> String {
    if let Some(raw) = title {
        let cleaned = raw
            .trim()
            .chars()
            .filter(|&c| !c.is_control())
            .take(200)
            .collect::<String>();
        let trimmed = cleaned.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }

    let stem = clean_filename
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(clean_filename)
        .replace(['_', '-'], " ");
    let collapsed = stem.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        clean_filename.to_owned()
    } else {
        collapsed.chars().take(200).collect()
    }
}

fn normalize_taxonomy(taxonomy: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in taxonomy {
        let slug = item.trim().to_ascii_lowercase();
        if !slug.is_empty() && slug.len() <= 64 && !out.contains(&slug) {
            out.push(slug);
        }
    }
    if out.is_empty() {
        out.push("local".to_owned());
    }
    out
}

fn normalize_uploader(uploaded_by: &str) -> String {
    let cleaned = uploaded_by
        .trim()
        .chars()
        .filter(|&c| !c.is_control())
        .take(80)
        .collect::<String>();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "anonymous".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn invalid_input(msg: &str) -> PergamonError {
    PergamonError::Io(IoError::new(ErrorKind::InvalidInput, msg))
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn push_bounded(out: &mut String, text: &str, max_bytes: usize) -> bool {
    if out.len() >= max_bytes {
        return true;
    }
    let remaining = max_bytes - out.len();
    if text.len() <= remaining {
        out.push_str(text);
        out.len() >= max_bytes
    } else {
        let slice = truncate_utf8_bytes(text, remaining);
        out.push_str(slice);
        true
    }
}

fn extract_markdown(bytes: &[u8]) -> (String, String) {
    let bounded_input = &bytes[..bytes.len().min(MAX_MARKUP_INPUT_BYTES)];
    let source = String::from_utf8_lossy(bounded_input);

    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);

    let parser = Parser::new_ext(&source, options);
    let mut safe_events = Vec::new();
    let mut plain = String::new();

    for event in parser {
        match event {
            // Escape all raw HTML blocks and inline HTML to prevent stored XSS.
            Event::Html(raw) | Event::InlineHtml(raw) => {
                let _ = push_bounded(&mut plain, &raw, MAX_EXTRACTED_TEXT_BYTES);
                safe_events.push(Event::Text(raw));
            }
            Event::Text(ref text) | Event::Code(ref text) => {
                let _ = push_bounded(&mut plain, text, MAX_EXTRACTED_TEXT_BYTES);
                safe_events.push(event);
            }
            Event::SoftBreak => {
                let _ = push_bounded(&mut plain, " ", MAX_EXTRACTED_TEXT_BYTES);
                safe_events.push(event);
            }
            Event::HardBreak => {
                let _ = push_bounded(&mut plain, "\n", MAX_EXTRACTED_TEXT_BYTES);
                safe_events.push(event);
            }
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                id,
            }) => {
                let safe_url = if is_safe_url(&dest_url, true) {
                    dest_url
                } else {
                    CowStr::Borrowed("#")
                };
                safe_events.push(Event::Start(Tag::Link {
                    link_type,
                    dest_url: safe_url,
                    title,
                    id,
                }));
            }
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                id,
            }) => {
                let safe_url = if is_safe_image_url(&dest_url) {
                    dest_url
                } else {
                    CowStr::Borrowed("")
                };
                safe_events.push(Event::Start(Tag::Image {
                    link_type,
                    dest_url: safe_url,
                    title,
                    id,
                }));
            }
            Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::Item
                | TagEnd::BlockQuote(_)
                | TagEnd::CodeBlock
                | TagEnd::TableRow,
            ) => {
                if !plain.ends_with('\n') && !plain.is_empty() {
                    let _ = push_bounded(&mut plain, "\n", MAX_EXTRACTED_TEXT_BYTES);
                }
                safe_events.push(event);
            }
            other => safe_events.push(other),
        }
    }

    let mut body_html = String::new();
    pulldown_cmark::html::push_html(&mut body_html, safe_events.into_iter());

    let extracted_text = normalize_extracted_text(&plain);
    (extracted_text, body_html)
}

fn extract_html(bytes: &[u8]) -> (String, String) {
    let bounded_input = &bytes[..bytes.len().min(MAX_MARKUP_INPUT_BYTES)];
    let source = String::from_utf8_lossy(bounded_input);
    let extracted_text = html_to_plain_text(&source, MAX_EXTRACTED_TEXT_BYTES);
    let body_html = render_safe_paragraphs(&extracted_text);
    (extracted_text, body_html)
}

fn extract_plain_text(bytes: &[u8]) -> (String, String) {
    let bounded_input = &bytes[..bytes.len().min(MAX_EXTRACTED_TEXT_BYTES)];
    let raw = String::from_utf8_lossy(bounded_input);
    let extracted_text = truncate_utf8_bytes(&raw, MAX_EXTRACTED_TEXT_BYTES).to_owned();
    let mut body_html = String::with_capacity(extracted_text.len().saturating_add(32));
    body_html.push_str("<pre>");
    push_escaped_html(&mut body_html, &extracted_text);
    body_html.push_str("</pre>");
    (extracted_text, body_html)
}

fn validate_zip64_eocd_header(hdr: &[u8]) -> Result<()> {
    if hdr.len() < 48 || &hdr[0..4] != b"PK\x06\x06" {
        return Err(invalid_input("EPUB archive has malformed ZIP64 EOCD"));
    }
    let entries_disk = u64::from_le_bytes(hdr[24..32].try_into().unwrap());
    let total_entries = u64::from_le_bytes(hdr[32..40].try_into().unwrap());
    let cd_size = u64::from_le_bytes(hdr[40..48].try_into().unwrap());
    if total_entries > MAX_EPUB_CENTRAL_DIR_ENTRIES
        || entries_disk > MAX_EPUB_CENTRAL_DIR_ENTRIES
        || cd_size > MAX_EPUB_CENTRAL_DIR_BYTES
    {
        return Err(invalid_input(
            "EPUB archive exceeds maximum Central Directory entry count (4096) or size (4 MiB)",
        ));
    }
    Ok(())
}

/// Inspects the trailing `65_633` bytes of a ZIP/EPUB archive for ALL EOCD (`PK\x05\x06`),
/// ZIP64 EOCD Locator (`PK\x06\x07`), and ZIP64 EOCD (`PK\x06\x06`) records BEFORE calling
/// `ZipArchive::new`, rejecting Central Directory bombs with `> 4096` entries or `> 4 MiB`
/// Central Directory size (including archives attempting to spoof a trailing `PK\x05\x06`
/// inside the EOCD comment).
pub(crate) fn validate_epub_eocd<R: Read + Seek>(reader: &mut R) -> Result<()> {
    let file_len = reader.seek(SeekFrom::End(0))?;
    if file_len < 22 {
        return Ok(());
    }

    let tail_start = file_len.saturating_sub(MAX_ZIP_EOCD_SCAN_BYTES);
    reader.seek(SeekFrom::Start(tail_start))?;
    let mut tail = Vec::with_capacity((file_len - tail_start) as usize);
    reader
        .by_ref()
        .take(MAX_ZIP_EOCD_SCAN_BYTES)
        .read_to_end(&mut tail)?;

    // 1. Check every inline ZIP64 EOCD record (`PK\x06\x06`) present in the tail window.
    if tail.len() >= 48 {
        for pos in (0..=tail.len() - 48).rev() {
            if &tail[pos..pos + 4] == b"PK\x06\x06" {
                validate_zip64_eocd_header(&tail[pos..pos + 48])?;
            }
        }
    }

    // 2. Check every ZIP64 EOCD Locator (`PK\x06\x07`) present in the tail window by seeking
    //    to its referenced ZIP64 EOCD record offset.
    if tail.len() >= 20 {
        for pos in (0..=tail.len() - 20).rev() {
            if &tail[pos..pos + 4] == b"PK\x06\x07" {
                let z64_offset = u64::from_le_bytes(tail[pos + 8..pos + 16].try_into().unwrap());
                if z64_offset.saturating_add(56) <= file_len {
                    reader.seek(SeekFrom::Start(z64_offset))?;
                    let mut z64_hdr = [0u8; 56];
                    if reader.read_exact(&mut z64_hdr).is_ok() && &z64_hdr[0..4] == b"PK\x06\x06" {
                        validate_zip64_eocd_header(&z64_hdr)?;
                    }
                }
            }
        }
    }

    // 3. Inspect EVERY EOCD (`PK\x05\x06`) whose comment reaches EOF (never breaking on the
    //    first trailing match, so a fake `PK\x05\x06` placed inside an outer EOCD's comment
    //    cannot hide the real outer EOCD!). Fall back to any `PK\x05\x06` if none match EOF.
    let mut exact_eocds = Vec::new();
    let mut fallback_eocds = Vec::new();
    if tail.len() >= 22 {
        for pos in (0..=tail.len() - 22).rev() {
            if &tail[pos..pos + 4] == b"PK\x05\x06" {
                let comment_len = u16::from_le_bytes([tail[pos + 20], tail[pos + 21]]) as usize;
                if pos + 22 + comment_len == tail.len() {
                    exact_eocds.push(pos);
                } else {
                    fallback_eocds.push(pos);
                }
            }
        }
    }

    let candidates = if !exact_eocds.is_empty() {
        exact_eocds
    } else {
        fallback_eocds
    };

    for pos in candidates {
        let entries_disk = u16::from_le_bytes([tail[pos + 8], tail[pos + 9]]);
        let total_entries = u16::from_le_bytes([tail[pos + 10], tail[pos + 11]]);
        let cd_size = u32::from_le_bytes([
            tail[pos + 12],
            tail[pos + 13],
            tail[pos + 14],
            tail[pos + 15],
        ]);

        let mut zip64_validated = false;
        if pos >= 20 && &tail[pos - 20..pos - 16] == b"PK\x06\x07" {
            let z64_offset = u64::from_le_bytes(tail[pos - 12..pos - 4].try_into().unwrap());
            if z64_offset.saturating_add(56) <= file_len {
                reader.seek(SeekFrom::Start(z64_offset))?;
                let mut z64_hdr = [0u8; 56];
                if reader.read_exact(&mut z64_hdr).is_ok() && &z64_hdr[0..4] == b"PK\x06\x06" {
                    validate_zip64_eocd_header(&z64_hdr)?;
                    zip64_validated = true;
                }
            }
        }

        if total_entries == u16::MAX || entries_disk == u16::MAX || cd_size == u32::MAX {
            if !zip64_validated {
                return Err(invalid_input(
                    "EPUB archive uses ZIP64 sentinel without a valid within-bounds ZIP64 EOCD",
                ));
            }
        } else if u64::from(total_entries) > MAX_EPUB_CENTRAL_DIR_ENTRIES
            || u64::from(entries_disk) > MAX_EPUB_CENTRAL_DIR_ENTRIES
            || u64::from(cd_size) > MAX_EPUB_CENTRAL_DIR_BYTES
        {
            return Err(invalid_input(
                "EPUB archive exceeds maximum Central Directory entry count (4096) or size (4 MiB)",
            ));
        }
    }

    reader.seek(SeekFrom::Start(0))?;
    Ok(())
}

fn extract_epub(bytes: &[u8]) -> (String, String) {
    extract_epub_reader(Cursor::new(bytes))
}

fn extract_epub_reader<R: Read + Seek>(mut reader: R) -> (String, String) {
    if validate_epub_eocd(&mut reader).is_err() {
        return (
            String::new(),
            "<p class=\"muted\">Could not read this EPUB archive (entry limit exceeded). Download the original file to inspect it.</p>"
                .to_owned(),
        );
    }

    let mut archive = match ZipArchive::new(reader) {
        Ok(a) => a,
        Err(_) => {
            return (
                String::new(),
                "<p class=\"muted\">Could not read this EPUB archive. Download the original file to inspect it.</p>"
                    .to_owned(),
            );
        }
    };

    if archive.len() as u64 > MAX_EPUB_CENTRAL_DIR_ENTRIES {
        return (
            String::new(),
            "<p class=\"muted\">Could not read this EPUB archive (entry limit exceeded). Download the original file to inspect it.</p>"
                .to_owned(),
        );
    }

    let entry_count = archive.len().min(MAX_EPUB_CENTRAL_DIR_ENTRIES as usize);
    let mut html_entries: Vec<(String, usize)> = Vec::new();
    for idx in 0..entry_count {
        if let Ok(entry) = archive.by_index(idx) {
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().to_owned();
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("__macosx/") || lower.starts_with("meta-inf/") {
                continue;
            }
            if lower.ends_with(".xhtml")
                || lower.ends_with(".html")
                || lower.ends_with(".htm")
                || lower.ends_with(".xml")
            {
                html_entries.push((name, idx));
            }
        }
    }

    html_entries.sort_by(|a, b| a.0.cmp(&b.0));
    html_entries.truncate(MAX_EPUB_CONTENT_FILES);

    let mut total_read: usize = 0;
    let mut extracted = String::new();

    for (_, idx) in html_entries {
        if total_read >= MAX_EPUB_UNCOMPRESSED_BYTES || extracted.len() >= MAX_EXTRACTED_TEXT_BYTES
        {
            break;
        }
        let Ok(entry) = archive.by_index(idx) else {
            continue;
        };

        let remaining_zip_budget = MAX_EPUB_UNCOMPRESSED_BYTES - total_read;
        let mut buf = Vec::new();
        let mut limited = entry.take(remaining_zip_budget as u64);
        if limited.read_to_end(&mut buf).is_err() {
            continue;
        }
        total_read = total_read.saturating_add(buf.len());
        if buf.is_empty() {
            continue;
        }

        let chunk_str = String::from_utf8_lossy(&buf);
        let remaining_text_budget = MAX_EXTRACTED_TEXT_BYTES.saturating_sub(extracted.len());
        let chunk_plain = html_to_plain_text(&chunk_str, remaining_text_budget);
        if !chunk_plain.is_empty() {
            if !extracted.is_empty() {
                let _ = push_bounded(&mut extracted, "\n\n", MAX_EXTRACTED_TEXT_BYTES);
            }
            let _ = push_bounded(&mut extracted, &chunk_plain, MAX_EXTRACTED_TEXT_BYTES);
        }
    }

    let extracted_text = normalize_extracted_text(&extracted);
    let body_html = if extracted_text.is_empty() {
        "<p class=\"muted\">No readable text could be extracted from this EPUB archive. Download the original file to read it.</p>"
            .to_owned()
    } else {
        render_safe_paragraphs(&extracted_text)
    };
    (extracted_text, body_html)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PdfStreamKind {
    Uncompressed,
    FlateDecode,
    Skip,
}

fn extract_pdf(bytes: &[u8]) -> (String, String) {
    let mut extracted = String::new();
    let mut token_scan_budget = MAX_PDF_TOKEN_SCAN_BUDGET;
    let mut decompressed_budget = MAX_PDF_TOTAL_DECOMPRESSED_BYTES;
    extract_pdf_bytes_into(
        bytes,
        &mut extracted,
        &mut token_scan_budget,
        &mut decompressed_budget,
    );
    finalize_pdf_extraction(&extracted)
}

fn extract_pdf_reader<R: Read + Seek>(mut reader: R) -> (String, String) {
    let Ok(file_len) = reader.seek(SeekFrom::End(0)) else {
        return finalize_pdf_extraction("");
    };
    if reader.seek(SeekFrom::Start(0)).is_err() {
        return finalize_pdf_extraction("");
    }

    if file_len <= MAX_PDF_IN_MEMORY_BYTES {
        let mut buf = Vec::with_capacity(file_len as usize);
        if reader.read_to_end(&mut buf).is_ok() {
            return extract_pdf(&buf);
        }
        return finalize_pdf_extraction("");
    }

    // Large PDF (> 4 MiB): stream in bounded 512 KiB windows with 8 KiB dictionary lookback
    // overlap, decompressing individual `/FlateDecode` streams directly from disk via `Seek`.
    const WINDOW_SIZE: usize = 512 * 1024;
    const OVERLAP: usize = 8 * 1024;

    let mut extracted = String::new();
    let mut token_scan_budget = MAX_PDF_TOKEN_SCAN_BUDGET;
    let mut decompressed_budget = MAX_PDF_TOTAL_DECOMPRESSED_BYTES;
    let mut file_offset: u64 = 0;

    while file_offset < file_len
        && extracted.len() < MAX_EXTRACTED_TEXT_BYTES
        && token_scan_budget > 0
    {
        let read_start = file_offset.saturating_sub(OVERLAP as u64);
        let to_read = (file_len - read_start).min((WINDOW_SIZE + OVERLAP) as u64) as usize;
        if reader.seek(SeekFrom::Start(read_start)).is_err() {
            break;
        }
        let mut window = vec![0u8; to_read];
        let mut filled = 0usize;
        while filled < to_read {
            match reader.read(&mut window[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => break,
            }
        }
        window.truncate(filled);
        if window.is_empty() {
            break;
        }

        let at_eof = read_start.saturating_add(window.len() as u64) >= file_len;
        // Leave an 8-byte guard margin before non-EOF window boundaries so `stream\r\n`
        // tokens straddling a 512 KiB boundary are scanned intact in the next window.
        let scan_end = if at_eof {
            window.len()
        } else {
            window.len().saturating_sub(8)
        };
        let scan_start = (file_offset - read_start) as usize;
        let mut pos = scan_start;
        let mut jumped_to: Option<u64> = None;

        while pos < scan_end && extracted.len() < MAX_EXTRACTED_TEXT_BYTES && token_scan_budget > 0
        {
            if matches_keyword_at(&window, pos, b"stream") {
                let after_kw = pos + 6;
                if after_kw < window.len()
                    && (window[after_kw] == b'\n' || window[after_kw] == b'\r')
                {
                    let data_rel = advance_pdf_stream_eol(&window, after_kw);
                    let dict_slice = extract_stream_dict(
                        &window[pos.saturating_sub(PDF_STREAM_DICT_LOOKBACK)..pos],
                    );
                    let stream_kind = classify_pdf_stream_dict(dict_slice);
                    let abs_data_start = read_start + data_rel as u64;

                    let endstream_abs =
                        find_subslice_in_file(&mut reader, abs_data_start, file_len, b"endstream");
                    let Some(end_abs) = endstream_abs else {
                        jumped_to = Some(file_len);
                        break;
                    };

                    let stream_len = end_abs.saturating_sub(abs_data_start);
                    match stream_kind {
                        PdfStreamKind::Skip => {}
                        PdfStreamKind::FlateDecode => {
                            if decompressed_budget > 0
                                && stream_len > 0
                                && stream_len <= MAX_PDF_COMPRESSED_STREAM_BYTES
                            {
                                let mut raw_stream = Vec::with_capacity(stream_len as usize);
                                if reader.seek(SeekFrom::Start(abs_data_start)).is_ok()
                                    && reader
                                        .by_ref()
                                        .take(stream_len)
                                        .read_to_end(&mut raw_stream)
                                        .is_ok()
                                    && let Some(decompressed) =
                                        decompress_flate_stream(&raw_stream, decompressed_budget)
                                {
                                    decompressed_budget =
                                        decompressed_budget.saturating_sub(decompressed.len());
                                    parse_pdf_content_stream(
                                        &decompressed,
                                        &mut extracted,
                                        &mut token_scan_budget,
                                    );
                                }
                            }
                        }
                        PdfStreamKind::Uncompressed => {
                            let bounded = stream_len.min(MAX_PDF_DECOMPRESSED_STREAM_BYTES as u64);
                            let mut raw_stream = Vec::with_capacity(bounded as usize);
                            if reader.seek(SeekFrom::Start(abs_data_start)).is_ok()
                                && reader
                                    .by_ref()
                                    .take(bounded)
                                    .read_to_end(&mut raw_stream)
                                    .is_ok()
                            {
                                parse_pdf_content_stream(
                                    &raw_stream,
                                    &mut extracted,
                                    &mut token_scan_budget,
                                );
                            }
                        }
                    }

                    let after_end = end_abs.saturating_add(b"endstream".len() as u64);
                    if after_end < read_start.saturating_add(scan_end as u64) {
                        pos = (after_end - read_start) as usize;
                        continue;
                    }
                    jumped_to = Some(after_end);
                    break;
                }
            }
            pos += 1;
        }

        if let Some(next_off) = jumped_to {
            file_offset = next_off;
        } else if at_eof {
            break;
        } else {
            let advanced = read_start.saturating_add(scan_end as u64);
            if advanced <= file_offset {
                break;
            }
            file_offset = advanced;
        }
    }

    finalize_pdf_extraction(&extracted)
}

fn find_subslice_in_file<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    file_len: u64,
    needle: &[u8],
) -> Option<u64> {
    if needle.is_empty() || start >= file_len {
        return None;
    }
    let overlap = needle.len().saturating_sub(1);
    let mut offset = start;
    let mut buf = vec![0u8; STREAM_CHUNK_BYTES + overlap];

    while offset < file_len {
        reader.seek(SeekFrom::Start(offset)).ok()?;
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        if let Some(rel) = find_subslice(&buf[..n], 0, needle) {
            return Some(offset + rel as u64);
        }
        if n <= overlap {
            return None;
        }
        offset = offset.saturating_add((n - overlap) as u64);
    }
    None
}

fn extract_pdf_bytes_into(
    bytes: &[u8],
    extracted: &mut String,
    token_scan_budget: &mut usize,
    decompressed_budget: &mut usize,
) {
    let mut pos = 0usize;
    let len = bytes.len();

    while pos < len && extracted.len() < MAX_EXTRACTED_TEXT_BYTES && *token_scan_budget > 0 {
        if matches_keyword_at(bytes, pos, b"stream") {
            let after_kw = pos + 6;
            if after_kw < len && (bytes[after_kw] == b'\n' || bytes[after_kw] == b'\r') {
                let data_start = advance_pdf_stream_eol(bytes, after_kw);
                let Some(end_pos) = find_subslice(bytes, data_start, b"endstream") else {
                    break;
                };
                let dict_window = &bytes[pos.saturating_sub(PDF_STREAM_DICT_LOOKBACK)..pos];
                let dict_slice = extract_stream_dict(dict_window);
                match classify_pdf_stream_dict(dict_slice) {
                    PdfStreamKind::Skip => {}
                    PdfStreamKind::FlateDecode => {
                        let stream_slice = &bytes[data_start..end_pos];
                        if *decompressed_budget > 0
                            && (stream_slice.len() as u64) <= MAX_PDF_COMPRESSED_STREAM_BYTES
                            && let Some(decompressed) =
                                decompress_flate_stream(stream_slice, *decompressed_budget)
                        {
                            *decompressed_budget =
                                decompressed_budget.saturating_sub(decompressed.len());
                            parse_pdf_content_stream(&decompressed, extracted, token_scan_budget);
                        }
                    }
                    PdfStreamKind::Uncompressed => {
                        let stream_slice = &bytes[data_start..end_pos];
                        parse_pdf_content_stream(stream_slice, extracted, token_scan_budget);
                    }
                }
                pos = end_pos + b"endstream".len();
                continue;
            }
        }

        // Fallback top-level operator parsing for minimal/headerless PDFs.
        pos = step_pdf_token(bytes, pos, extracted, token_scan_budget);
    }
}

fn parse_pdf_content_stream(bytes: &[u8], extracted: &mut String, token_scan_budget: &mut usize) {
    let mut pos = 0usize;
    let len = bytes.len();
    while pos < len && extracted.len() < MAX_EXTRACTED_TEXT_BYTES && *token_scan_budget > 0 {
        pos = step_pdf_token(bytes, pos, extracted, token_scan_budget);
    }
}

fn step_pdf_token(
    bytes: &[u8],
    pos: usize,
    extracted: &mut String,
    token_scan_budget: &mut usize,
) -> usize {
    let len = bytes.len();
    match bytes[pos] {
        b'(' => {
            if let Some((decoded, next_pos)) =
                parse_pdf_literal_string(bytes, pos, token_scan_budget)
            {
                let after_ws = skip_pdf_whitespace(bytes, next_pos);
                if is_pdf_show_string_op(bytes, after_ws) {
                    append_pdf_fragment(extracted, &decoded);
                    return advance_pdf_show_string_op(bytes, after_ws);
                }
                return next_pos;
            }
            *token_scan_budget = token_scan_budget.saturating_sub(1);
            pos + 1
        }
        b'[' => {
            if let Some((decoded, next_pos)) = parse_pdf_tj_array(bytes, pos, token_scan_budget) {
                let after_ws = skip_pdf_whitespace(bytes, next_pos);
                if matches_operator_at(bytes, after_ws, b"TJ") {
                    append_pdf_fragment(extracted, &decoded);
                    return after_ws + 2;
                }
                return next_pos;
            }
            *token_scan_budget = token_scan_budget.saturating_sub(1);
            pos + 1
        }
        b'<' if pos + 1 < len && bytes[pos + 1] != b'<' => {
            if let Some((decoded, next_pos)) = parse_pdf_hex_string(bytes, pos, token_scan_budget) {
                let after_ws = skip_pdf_whitespace(bytes, next_pos);
                if is_pdf_show_string_op(bytes, after_ws) {
                    append_pdf_fragment(extracted, &decoded);
                    return advance_pdf_show_string_op(bytes, after_ws);
                }
                return next_pos;
            }
            *token_scan_budget = token_scan_budget.saturating_sub(1);
            pos + 1
        }
        b'T' if matches_operator_at(bytes, pos, b"T*")
            || matches_operator_at(bytes, pos, b"Td")
            || matches_operator_at(bytes, pos, b"TD") =>
        {
            if !extracted.is_empty() && !extracted.ends_with('\n') {
                let _ = push_bounded(extracted, "\n", MAX_EXTRACTED_TEXT_BYTES);
            }
            *token_scan_budget = token_scan_budget.saturating_sub(2);
            pos + 2
        }
        b'E' if matches_operator_at(bytes, pos, b"ET") => {
            if !extracted.is_empty() && !extracted.ends_with('\n') {
                let _ = push_bounded(extracted, "\n", MAX_EXTRACTED_TEXT_BYTES);
            }
            *token_scan_budget = token_scan_budget.saturating_sub(2);
            pos + 2
        }
        _ => {
            *token_scan_budget = token_scan_budget.saturating_sub(1);
            pos + 1
        }
    }
}

fn finalize_pdf_extraction(extracted: &str) -> (String, String) {
    let extracted_text = normalize_extracted_text(extracted);
    let body_html = if extracted_text.is_empty() {
        "<p class=\"muted\">No uncompressed text could be extracted from this PDF (it may be scanned or use an unsupported compression filter). Use Download Original to open the PDF directly.</p>"
            .to_owned()
    } else {
        render_safe_paragraphs(&extracted_text)
    };
    (extracted_text, body_html)
}

fn advance_pdf_stream_eol(bytes: &[u8], after_kw: usize) -> usize {
    if after_kw + 1 < bytes.len() && bytes[after_kw] == b'\r' && bytes[after_kw + 1] == b'\n' {
        after_kw + 2
    } else if after_kw < bytes.len() && (bytes[after_kw] == b'\n' || bytes[after_kw] == b'\r') {
        after_kw + 1
    } else {
        after_kw
    }
}

/// Extracts ONLY the immediately preceding `<< ... >>` stream dictionary before `stream`,
/// stopping at `endobj` and matching nested `<<`/`>>` pairs so a prior object's filters
/// never poison the current stream.
fn extract_stream_dict(window: &[u8]) -> &[u8] {
    // Stop after the last `endobj` boundary so prior objects are never inspected.
    let bounded = match rfind_subslice(window, b"endobj") {
        Some(idx) => &window[idx + b"endobj".len()..],
        None => window,
    };

    // Trim trailing PDF whitespace before `stream`.
    let mut end = bounded.len();
    while end > 0 && is_pdf_whitespace(bounded[end - 1]) {
        end -= 1;
    }
    let trimmed = &bounded[..end];
    if trimmed.len() < 4 || &trimmed[trimmed.len() - 2..] != b">>" {
        return &[];
    }

    let mut depth = 0usize;
    let mut i = trimmed.len();
    while i >= 2 {
        if &trimmed[i - 2..i] == b">>" {
            depth += 1;
            i -= 2;
        } else if &trimmed[i - 2..i] == b"<<" {
            depth = depth.saturating_sub(1);
            i -= 2;
            if depth == 0 {
                return &trimmed[i..];
            }
        } else {
            i -= 1;
        }
    }

    &[]
}

fn classify_pdf_stream_dict(dict: &[u8]) -> PdfStreamKind {
    if dict.is_empty() {
        return PdfStreamKind::Uncompressed;
    }

    // Skip image XObjects (`/Subtype /Image`, allowing optional whitespace).
    if has_pdf_key_name_value(dict, b"/Subtype", b"/Image") {
        return PdfStreamKind::Skip;
    }

    // Skip unsupported binary/image/encrypted/predictor filters.
    const SKIP_TOKENS: &[&[u8]] = &[
        b"/DCTDecode",
        b"/JPXDecode",
        b"/JBIG2Decode",
        b"/CCITTFaxDecode",
        b"/Crypt",
        b"/LZWDecode",
        b"/ASCII85Decode",
        b"/ASCIIHexDecode",
        b"/RunLengthDecode",
        b"/Predictor",
    ];
    if SKIP_TOKENS
        .iter()
        .any(|tok| find_subslice(dict, 0, tok).is_some())
    {
        return PdfStreamKind::Skip;
    }

    let Some(filter_pos) = find_subslice(dict, 0, b"/Filter") else {
        return PdfStreamKind::Uncompressed;
    };

    let after_filter = skip_pdf_whitespace(dict, filter_pos + b"/Filter".len());
    if after_filter >= dict.len() {
        return PdfStreamKind::Skip;
    }

    if dict[after_filter] == b'[' {
        // Array filter chain: accept ONLY a single-element `[/FlateDecode]`.
        let Some(close_rel) = dict[after_filter..].iter().position(|&b| b == b']') else {
            return PdfStreamKind::Skip;
        };
        let inside = &dict[after_filter + 1..after_filter + close_rel];
        let mut filter_names = Vec::new();
        let mut p = 0usize;
        while p < inside.len() {
            p = skip_pdf_whitespace(inside, p);
            if p >= inside.len() {
                break;
            }
            if inside[p] == b'/' {
                let start = p;
                p += 1;
                while p < inside.len() && !is_pdf_delimiter(inside[p]) {
                    p += 1;
                }
                filter_names.push(&inside[start..p]);
            } else {
                return PdfStreamKind::Skip;
            }
        }
        if filter_names.len() == 1 && filter_names[0] == b"/FlateDecode" {
            PdfStreamKind::FlateDecode
        } else {
            PdfStreamKind::Skip
        }
    } else if dict[after_filter..].starts_with(b"/FlateDecode") {
        let end_name = after_filter + b"/FlateDecode".len();
        if end_name == dict.len() || is_pdf_delimiter(dict[end_name]) {
            PdfStreamKind::FlateDecode
        } else {
            PdfStreamKind::Skip
        }
    } else {
        PdfStreamKind::Skip
    }
}

fn has_pdf_key_name_value(dict: &[u8], key: &[u8], value: &[u8]) -> bool {
    let mut start = 0usize;
    while let Some(pos) = find_subslice(dict, start, key) {
        let after_key = pos + key.len();
        if after_key == dict.len() || is_pdf_delimiter(dict[after_key]) {
            let val_pos = skip_pdf_whitespace(dict, after_key);
            if dict[val_pos..].starts_with(value) {
                let after_val = val_pos + value.len();
                if after_val == dict.len() || is_pdf_delimiter(dict[after_val]) {
                    return true;
                }
            }
        }
        start = after_key;
    }
    false
}

/// Decompresses a `/FlateDecode` PDF stream using `flate2::read::ZlibDecoder` capped at
/// `min(2 MiB, remaining_budget)`, falling back to raw `DeflateDecoder` if the zlib header fails.
fn decompress_flate_stream(raw: &[u8], remaining_budget: usize) -> Option<Vec<u8>> {
    if raw.is_empty() || remaining_budget == 0 {
        return None;
    }
    let cap = MAX_PDF_DECOMPRESSED_STREAM_BYTES.min(remaining_budget) as u64;

    let mut zlib_out = Vec::new();
    let mut zlib = ZlibDecoder::new(raw).take(cap);
    if zlib.read_to_end(&mut zlib_out).is_ok() && !zlib_out.is_empty() {
        return Some(zlib_out);
    }

    let mut deflate_out = Vec::new();
    let mut deflate = DeflateDecoder::new(raw).take(cap);
    if deflate.read_to_end(&mut deflate_out).is_ok() && !deflate_out.is_empty() {
        return Some(deflate_out);
    }

    None
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

fn find_subslice(haystack: &[u8], start: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || start >= haystack.len() {
        return None;
    }
    haystack[start..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|idx| start + idx)
}

fn is_pdf_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x00 | 0x0C)
}

fn is_pdf_delimiter(b: u8) -> bool {
    is_pdf_whitespace(b)
        || matches!(
            b,
            b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
        )
}

fn skip_pdf_whitespace(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && is_pdf_whitespace(bytes[pos]) {
        pos += 1;
    }
    pos
}

fn matches_keyword_at(bytes: &[u8], pos: usize, kw: &[u8]) -> bool {
    if pos + kw.len() > bytes.len() || &bytes[pos..pos + kw.len()] != kw {
        return false;
    }
    pos == 0 || is_pdf_delimiter(bytes[pos - 1])
}

fn matches_operator_at(bytes: &[u8], pos: usize, op: &[u8]) -> bool {
    if !matches_keyword_at(bytes, pos, op) {
        return false;
    }
    let end = pos + op.len();
    end == bytes.len() || is_pdf_delimiter(bytes[end])
}

fn is_pdf_show_string_op(bytes: &[u8], pos: usize) -> bool {
    matches_operator_at(bytes, pos, b"Tj")
        || matches_operator_at(bytes, pos, b"'")
        || matches_operator_at(bytes, pos, b"\"")
}

fn advance_pdf_show_string_op(bytes: &[u8], pos: usize) -> usize {
    if matches_operator_at(bytes, pos, b"Tj") {
        pos + 2
    } else {
        pos + 1
    }
}

fn parse_pdf_literal_string(
    bytes: &[u8],
    start: usize,
    budget: &mut usize,
) -> Option<(String, usize)> {
    if bytes.get(start) != Some(&b'(') || *budget == 0 {
        return None;
    }
    let max_span = (*budget).min(MAX_PDF_TOKEN_BYTES);
    let mut pos = start + 1;
    let mut depth = 1usize;
    let mut raw = Vec::new();
    let limit = bytes.len().min(start.saturating_add(max_span));

    while pos < limit {
        let b = bytes[pos];
        match b {
            b'\\' => {
                pos += 1;
                if pos >= limit {
                    *budget = budget.saturating_sub(pos.saturating_sub(start).max(1));
                    return None;
                }
                match bytes[pos] {
                    b'n' => {
                        raw.push(b'\n');
                        pos += 1;
                    }
                    b'r' => {
                        raw.push(b'\r');
                        pos += 1;
                    }
                    b't' => {
                        raw.push(b'\t');
                        pos += 1;
                    }
                    b'b' => {
                        raw.push(0x08);
                        pos += 1;
                    }
                    b'f' => {
                        raw.push(0x0C);
                        pos += 1;
                    }
                    b'(' | b')' | b'\\' => {
                        raw.push(bytes[pos]);
                        pos += 1;
                    }
                    b'\r' => {
                        pos += 1;
                        if pos < limit && bytes[pos] == b'\n' {
                            pos += 1;
                        }
                    }
                    b'\n' => {
                        pos += 1;
                    }
                    d @ b'0'..=b'7' => {
                        let mut val = u32::from(d - b'0');
                        pos += 1;
                        for _ in 0..2 {
                            if pos < limit && matches!(bytes[pos], b'0'..=b'7') {
                                val = val * 8 + u32::from(bytes[pos] - b'0');
                                pos += 1;
                            } else {
                                break;
                            }
                        }
                        raw.push((val & 0xFF) as u8);
                    }
                    other => {
                        raw.push(other);
                        pos += 1;
                    }
                }
            }
            b'(' => {
                depth += 1;
                raw.push(b'(');
                pos += 1;
            }
            b')' => {
                depth -= 1;
                pos += 1;
                if depth == 0 {
                    *budget = budget.saturating_sub(pos.saturating_sub(start).max(1));
                    return Some((decode_pdf_bytes(&raw), pos));
                }
                raw.push(b')');
            }
            other => {
                raw.push(other);
                pos += 1;
            }
        }
    }

    *budget = budget.saturating_sub(pos.saturating_sub(start).max(1));
    None
}

fn parse_pdf_hex_string(bytes: &[u8], start: usize, budget: &mut usize) -> Option<(String, usize)> {
    if bytes.get(start) != Some(&b'<') || *budget == 0 {
        return None;
    }
    let max_span = (*budget).min(MAX_PDF_TOKEN_BYTES);
    let mut pos = start + 1;
    let limit = bytes.len().min(start.saturating_add(max_span));
    let mut hex_digits = Vec::new();

    while pos < limit {
        let b = bytes[pos];
        if b == b'>' {
            let end = pos + 1;
            *budget = budget.saturating_sub(end.saturating_sub(start).max(1));
            if hex_digits.is_empty() {
                return Some((String::new(), end));
            }
            let mut decoded_bytes = Vec::with_capacity(hex_digits.len().div_ceil(2));
            let mut i = 0;
            while i < hex_digits.len() {
                let hi = hex_digits[i];
                let lo = if i + 1 < hex_digits.len() {
                    hex_digits[i + 1]
                } else {
                    0
                };
                decoded_bytes.push((hi << 4) | lo);
                i += 2;
            }
            return Some((decode_pdf_bytes(&decoded_bytes), end));
        }
        if let Some(nibble) = hex_nibble(b) {
            hex_digits.push(nibble);
        } else if !is_pdf_whitespace(b) {
            *budget = budget.saturating_sub(pos.saturating_sub(start).max(1));
            return None;
        }
        pos += 1;
    }

    *budget = budget.saturating_sub(pos.saturating_sub(start).max(1));
    None
}

fn parse_pdf_tj_array(bytes: &[u8], start: usize, budget: &mut usize) -> Option<(String, usize)> {
    if bytes.get(start) != Some(&b'[') || *budget == 0 {
        return None;
    }
    let max_span = (*budget).min(MAX_PDF_TOKEN_BYTES);
    let mut pos = start + 1;
    let mut accounted = start;
    let limit = bytes.len().min(start.saturating_add(max_span));
    let mut out = String::new();

    while pos < limit && *budget > 0 {
        pos = skip_pdf_whitespace(bytes, pos);
        if pos >= limit {
            break;
        }
        match bytes[pos] {
            b']' => {
                let end = pos + 1;
                *budget = budget.saturating_sub(end.saturating_sub(accounted).max(1));
                return Some((out, end));
            }
            b'(' => {
                *budget = budget.saturating_sub(pos.saturating_sub(accounted));
                let (part, next_pos) = parse_pdf_literal_string(bytes, pos, budget)?;
                out.push_str(&part);
                pos = next_pos;
                accounted = next_pos;
            }
            b'<' if pos + 1 < limit && bytes[pos + 1] != b'<' => {
                *budget = budget.saturating_sub(pos.saturating_sub(accounted));
                let (part, next_pos) = parse_pdf_hex_string(bytes, pos, budget)?;
                out.push_str(&part);
                pos = next_pos;
                accounted = next_pos;
            }
            b'-' | b'+' | b'0'..=b'9' | b'.' => {
                let num_start = pos;
                pos += 1;
                while pos < limit
                    && (bytes[pos].is_ascii_digit()
                        || bytes[pos] == b'.'
                        || bytes[pos] == b'-'
                        || bytes[pos] == b'+')
                {
                    pos += 1;
                }
                if let Ok(num_str) = std::str::from_utf8(&bytes[num_start..pos])
                    && let Ok(kerning) = num_str.parse::<f64>()
                    && kerning <= -120.0
                    && !out.is_empty()
                    && !out.ends_with(char::is_whitespace)
                {
                    out.push(' ');
                }
            }
            _ => {
                *budget = budget.saturating_sub(pos.saturating_sub(accounted).max(1));
                return None;
            }
        }
    }

    *budget = budget.saturating_sub(pos.saturating_sub(accounted).max(1));
    None
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_pdf_bytes(raw: &[u8]) -> String {
    // Handle UTF-16BE BOM when present in PDF strings.
    if raw.len() >= 2 && raw[0] == 0xFE && raw[1] == 0xFF {
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }

    match std::str::from_utf8(raw) {
        Ok(s) => s.to_owned(),
        Err(_) => raw.iter().map(|&b| char::from(b)).collect(),
    }
}

fn append_pdf_fragment(out: &mut String, fragment: &str) {
    let cleaned: String = fragment
        .chars()
        .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
        .collect();
    if cleaned.trim().is_empty() {
        return;
    }
    if !out.is_empty()
        && !out.ends_with(char::is_whitespace)
        && !cleaned.starts_with(char::is_whitespace)
    {
        let _ = push_bounded(out, " ", MAX_EXTRACTED_TEXT_BYTES);
    }
    let _ = push_bounded(out, &cleaned, MAX_EXTRACTED_TEXT_BYTES);
}

fn html_to_plain_text(html: &str, max_bytes: usize) -> String {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut out = String::new();
    let mut skip_until_tag: Option<&'static str> = None;

    while pos < len && out.len() < max_bytes {
        if let Some(close_tag) = skip_until_tag {
            if let Some(rel) = find_closing_tag(&html[pos..], close_tag) {
                pos += rel;
                skip_until_tag = None;
            } else {
                break;
            }
            continue;
        }

        if bytes[pos] == b'<' {
            // HTML comment <!-- ... -->
            if html[pos..].starts_with("<!--") {
                if let Some(end_idx) = html[pos + 4..].find("-->") {
                    pos = pos + 4 + end_idx + 3;
                } else {
                    break;
                }
                continue;
            }

            let Some(tag_end_rel) = html[pos..].find('>') else {
                break;
            };
            let tag_inner = &html[pos + 1..pos + tag_end_rel];
            let trimmed = tag_inner.trim();
            let is_closing = trimmed.starts_with('/');
            let name_part = trimmed.trim_start_matches('/').trim_start();
            let tag_name: String = name_part
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect();

            pos = pos + tag_end_rel + 1;

            if !is_closing {
                match tag_name.as_str() {
                    "script" => {
                        skip_until_tag = Some("script");
                        continue;
                    }
                    "style" => {
                        skip_until_tag = Some("style");
                        continue;
                    }
                    "noscript" => {
                        skip_until_tag = Some("noscript");
                        continue;
                    }
                    "template" => {
                        skip_until_tag = Some("template");
                        continue;
                    }
                    _ => {}
                }
            }

            if is_block_tag(&tag_name) {
                let sep = if matches!(tag_name.as_str(), "br" | "li" | "tr") {
                    "\n"
                } else {
                    "\n\n"
                };
                if !out.is_empty() && !out.ends_with('\n') {
                    let _ = push_bounded(&mut out, sep, max_bytes);
                }
            }
        } else {
            let next_tag = html[pos..].find('<').map(|i| pos + i).unwrap_or(len);
            let text_chunk = &html[pos..next_tag];
            let decoded = decode_html_entities(text_chunk);
            let _ = push_bounded(&mut out, &decoded, max_bytes);
            pos = next_tag;
        }
    }

    normalize_extracted_text(&out)
}

fn find_closing_tag(haystack: &str, tag: &str) -> Option<usize> {
    let hay = haystack.as_bytes();
    let tag_bytes = tag.as_bytes();
    let min_len = 2 + tag_bytes.len() + 1;
    if hay.len() < min_len {
        return None;
    }

    let mut i = 0usize;
    while i + min_len <= hay.len() {
        if hay[i] == b'<'
            && hay[i + 1] == b'/'
            && hay[i + 2..i + 2 + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes)
        {
            let mut j = i + 2 + tag_bytes.len();
            while j < hay.len() && hay[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < hay.len() && hay[j] == b'>' {
                return Some(j + 1);
            }
        }
        i += 1;
    }
    None
}

fn is_block_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div"
            | "br"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "li"
            | "ul"
            | "ol"
            | "tr"
            | "td"
            | "th"
            | "table"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "aside"
            | "main"
            | "blockquote"
            | "pre"
            | "hr"
    )
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        rest = &rest[amp_idx + 1..];
        if let Some(semi_idx) = rest.find(';')
            && semi_idx <= 12
        {
            let entity = &rest[..semi_idx];
            if let Some(decoded) = decode_single_entity(entity) {
                out.push_str(&decoded);
                rest = &rest[semi_idx + 1..];
                continue;
            }
        }
        out.push('&');
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => Some("&".to_owned()),
        "lt" => Some("<".to_owned()),
        "gt" => Some(">".to_owned()),
        "quot" => Some("\"".to_owned()),
        "apos" => Some("'".to_owned()),
        "nbsp" => Some(" ".to_owned()),
        "ndash" => Some("\u{2013}".to_owned()),
        "mdash" => Some("\u{2014}".to_owned()),
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            u32::from_str_radix(&entity[2..], 16)
                .ok()
                .and_then(char::from_u32)
                .map(|c| c.to_string())
        }
        _ if entity.starts_with('#') => entity[1..]
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string()),
        _ => None,
    }
}

fn normalize_extracted_text(raw: &str) -> String {
    let mut out = String::new();
    let mut blank_streak = 0usize;

    for line in raw.lines() {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            if !out.is_empty() && blank_streak == 0 {
                if push_bounded(&mut out, "\n\n", MAX_EXTRACTED_TEXT_BYTES) {
                    break;
                }
                blank_streak = 1;
            }
        } else {
            if !out.is_empty()
                && blank_streak == 0
                && !out.ends_with('\n')
                && push_bounded(&mut out, "\n", MAX_EXTRACTED_TEXT_BYTES)
            {
                break;
            }
            blank_streak = 0;
            if push_bounded(&mut out, &collapsed, MAX_EXTRACTED_TEXT_BYTES) {
                break;
            }
        }
    }

    let trimmed = out.trim();
    truncate_utf8_bytes(trimmed, MAX_EXTRACTED_TEXT_BYTES).to_owned()
}

fn render_safe_paragraphs(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let mut html = String::with_capacity(trimmed.len().saturating_add(64));
    for para in trimmed.split("\n\n") {
        let lines: Vec<&str> = para
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            continue;
        }
        html.push_str("<p>");
        for (idx, line) in lines.iter().enumerate() {
            if idx > 0 {
                html.push_str("<br>");
            }
            push_escaped_html(&mut html, line);
        }
        html.push_str("</p>\n");
    }
    html
}

fn push_escaped_html(out: &mut String, input: &str) {
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use zip::CompressionMethod;
    use zip::write::{SimpleFileOptions, ZipWriter};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("pergamon_uploads_{name}_{pid}_{seq}"));
            fs::create_dir_all(&path).expect("create temp uploads dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn detect_mime_type_uses_magic_bytes_and_extensions() {
        assert_eq!(detect_mime_type("guide.md", b"# Hello"), "text/markdown");
        assert_eq!(detect_mime_type("notes.markdown", b"text"), "text/markdown");
        assert_eq!(detect_mime_type("sheet.html", b"<p>hi</p>"), "text/html");
        assert_eq!(detect_mime_type("readme.txt", b"plain"), "text/plain");
        assert_eq!(
            detect_mime_type("unknown.bin", b"%PDF-1.7\n"),
            "application/pdf"
        );
        assert_eq!(
            detect_mime_type(
                "photo.bin",
                &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
            ),
            "image/png"
        );
        assert_eq!(
            detect_mime_type("photo.bin", &[0xFF, 0xD8, 0xFF, 0xE0]),
            "image/jpeg"
        );
        assert_eq!(
            detect_mime_type("clip.bin", b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00"),
            "video/mp4"
        );
        assert_eq!(
            detect_mime_type("book.epub", b"PK\x03\x04dummy"),
            "application/epub+zip"
        );
        assert_eq!(
            detect_mime_type("diagram.svg", b"<svg></svg>"),
            "image/svg+xml"
        );
    }

    #[test]
    fn markdown_upload_renders_safely_and_indexes_in_fts_local() {
        let dir = TempDirGuard::new("md_fts");
        let db = LibraryDb::open_in_memory().expect("open db");

        let md = b"# Water Filtration\n\nBoil rainwater and use a <script>alert(1)</script> charcoal bed.\n\n[Click](javascript:alert(2))\n";
        let record = db
            .store_upload(
                &dir.path,
                "water_filtration.md",
                Some("Field Water Filtration"),
                md,
                &["agriculture/water".to_owned(), "local".to_owned()],
                "ada",
                true,
            )
            .expect("store markdown upload");

        assert_eq!(record.mime_type, "text/markdown");
        assert_eq!(record.title, "Field Water Filtration");
        assert_eq!(record.size_bytes, md.len() as u64);
        assert!(record.extracted_text.contains("charcoal bed"));
        assert!(record.body_html.contains("<h1>Water Filtration</h1>"));
        assert!(!record.body_html.contains("<script>"));
        assert!(record.body_html.contains("&lt;script&gt;"));
        assert!(!record.body_html.contains("javascript:alert"));

        // Blob written atomically to uploads_dir/<blake3_hex>.
        let disk_bytes = fs::read(dir.path.join(&record.blake3_hex)).expect("read stored blob");
        assert_eq!(disk_bytes, md);

        // Indexed in fts_local under kind = 'upload'.
        let matched_id: String = db
            .conn()
            .query_row(
                "SELECT item_id FROM fts_local WHERE kind = 'upload' AND fts_local MATCH 'charcoal rainwater'",
                [],
                |r| r.get(0),
            )
            .expect("query fts_local for upload");
        assert_eq!(matched_id, record.upload_id);

        // Get, list, and delete work cleanly.
        assert_eq!(
            db.get_upload(&record.upload_id).expect("get_upload"),
            Some(record.clone())
        );
        assert_eq!(
            db.list_uploads(10).expect("list_uploads"),
            vec![record.clone()]
        );

        assert!(
            db.delete_upload(&dir.path, &record.upload_id)
                .expect("delete_upload")
        );
        assert_eq!(
            db.get_upload(&record.upload_id).expect("get after delete"),
            None
        );
        assert!(!dir.path.join(&record.blake3_hex).exists());

        let fts_count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM fts_local WHERE kind = 'upload' AND item_id = ?1",
                params![record.upload_id],
                |r| r.get(0),
            )
            .expect("count fts rows");
        assert_eq!(fts_count, 0);
    }

    #[test]
    fn epub_zip_extraction_extracts_chapters_and_enforces_zip_bomb_bound() {
        // 1. Synthetic valid EPUB with two XHTML chapters and a script tag.
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            let deflated =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

            zip.start_file("mimetype", stored).expect("start mimetype");
            zip.write_all(b"application/epub+zip")
                .expect("write mimetype");

            zip.start_file("OEBPS/ch01.xhtml", deflated)
                .expect("start ch01");
            zip.write_all(
                b"<html><head><style>body{color:red}</style></head><body><h1>Solar Still</h1><script>evil()</script><p>Condense potable water using sunlight &amp; plastic sheeting.</p></body></html>",
            )
            .expect("write ch01");

            zip.start_file("OEBPS/ch02.html", deflated)
                .expect("start ch02");
            zip.write_all(b"<html><body><p>Collect morning dew safely.</p></body></html>")
                .expect("write ch02");

            zip.finish().expect("finish epub");
        }
        let epub_bytes = cursor.into_inner();

        assert_eq!(
            detect_mime_type("solar.epub", &epub_bytes),
            "application/epub+zip"
        );
        let (text, html) =
            extract_upload_content("solar.epub", "application/epub+zip", &epub_bytes);
        assert!(text.contains("Solar Still"));
        assert!(text.contains("Condense potable water using sunlight & plastic sheeting."));
        assert!(text.contains("Collect morning dew safely."));
        assert!(!text.contains("evil()"));
        assert!(!text.contains("color:red"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("&amp;"));

        // 2. Synthetic zip-bomb-style EPUB: a tiny compressed archive expanding to > 4 MiB.
        let mut bomb_cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut bomb_cursor);
            let deflated =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zip.start_file("OEBPS/huge.xhtml", deflated)
                .expect("start huge");
            let repeated = "<p>aaaaaaaaaa bbbbbbbbbb cccccccccc dddddddddd</p>\n".repeat(100_000);
            assert!(repeated.len() > 4 * 1024 * 1024);
            zip.write_all(repeated.as_bytes()).expect("write huge");
            zip.finish().expect("finish bomb epub");
        }
        let bomb_bytes = bomb_cursor.into_inner();
        // Compressed size is tiny, uncompressed is > 4 MiB.
        assert!(bomb_bytes.len() < 100 * 1024);

        let (bomb_text, _bomb_html) =
            extract_upload_content("bomb.epub", "application/epub+zip", &bomb_bytes);
        assert!(
            bomb_text.len() <= MAX_EXTRACTED_TEXT_BYTES,
            "extracted text must stay <= MAX_EXTRACTED_TEXT_BYTES, got {}",
            bomb_text.len()
        );
        assert!(!bomb_text.is_empty());
    }

    #[test]
    fn pdf_extraction_handles_literal_strings_tj_arrays_and_compressed_fallback() {
        let synthetic_pdf = b"%PDF-1.4\n\
            1 0 obj\n<< /Length 120 >>\nstream\n\
            BT\n/F1 12 Tf\n(First Aid \\(Field\\) Manual) Tj\nT*\n\
            [(Apply ) -10 (direct ) -200 (pressure) -150 (to wounds)] TJ\n\
            ET\nendstream\nendobj\n%%EOF\n";

        assert_eq!(
            detect_mime_type("manual.pdf", synthetic_pdf),
            "application/pdf"
        );
        let (text, html) = extract_upload_content("manual.pdf", "application/pdf", synthetic_pdf);
        assert!(
            text.contains("First Aid (Field) Manual"),
            "text was: {text}"
        );
        assert!(
            text.contains("Apply direct pressure to wounds"),
            "text was: {text}"
        );
        assert!(html.contains("<p>"));

        // Compressed/scanned PDF falls back gracefully without panicking.
        let compressed_pdf = b"%PDF-1.4\n\
            1 0 obj\n<< /Filter /FlateDecode /Length 20 >>\nstream\n\
            (ignored_binary) Tj\nendstream\nendobj\n%%EOF\n";
        let (empty_text, fallback_html) =
            extract_upload_content("scan.pdf", "application/pdf", compressed_pdf);
        assert!(empty_text.is_empty());
        assert!(fallback_html.contains("No uncompressed text"));
    }

    #[test]
    fn blake3_deduplication_returns_existing_record() {
        let dir = TempDirGuard::new("dedup");
        let db = LibraryDb::open_in_memory().expect("open db");
        let payload = b"Identical field manual content for deduplication.";

        let first = db
            .store_upload(
                &dir.path,
                "first.txt",
                Some("First Copy"),
                payload,
                &["medicine".to_owned()],
                "alice",
                true,
            )
            .expect("first upload");
        let second = db
            .store_upload(
                &dir.path,
                "second.txt",
                Some("Second Copy"),
                payload,
                &["shelter".to_owned()],
                "bob",
                true,
            )
            .expect("duplicate upload");

        assert_eq!(first.upload_id, second.upload_id);
        assert_eq!(first.blake3_hex, second.blake3_hex);
        assert_eq!(db.list_uploads(10).expect("list").len(), 1);
    }

    #[test]
    fn upload_rejects_empty_and_oversized_files() {
        let dir = TempDirGuard::new("size_cap");
        let db = LibraryDb::open_in_memory().expect("open db");

        let empty_err = db
            .store_upload(&dir.path, "empty.txt", None, b"", &[], "anon", true)
            .expect_err("empty file must fail");
        assert!(
            matches!(empty_err, PergamonError::Io(ref io) if io.kind() == ErrorKind::InvalidInput)
        );

        let oversized = vec![b'x'; MAX_UPLOAD_BYTES + 1];
        let big_err = db
            .store_upload(&dir.path, "huge.txt", None, &oversized, &[], "anon", true)
            .expect_err("oversized file must fail");
        assert!(
            matches!(big_err, PergamonError::Io(ref io) if io.kind() == ErrorKind::InvalidInput)
        );
    }

    #[test]
    fn sniff_text_mime_handles_multibyte_utf8_at_512_byte_boundary() {
        // Place a 4-byte UTF-8 emoji straddling byte 512 so raw `from_utf8(&bytes[..512])` fails.
        let mut svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><!-- ".to_vec();
        svg.resize(510, b'a');
        svg.extend_from_slice("🔥".as_bytes());
        svg.extend_from_slice(b" --></svg>");
        assert!(std::str::from_utf8(&svg[..512]).is_err());
        assert_eq!(detect_mime_type("noext", &svg), "image/svg+xml");

        let mut html = b"<!DOCTYPE html><html><body>".to_vec();
        html.resize(510, b'x');
        html.extend_from_slice("é".as_bytes());
        html.extend_from_slice(b"</body></html>");
        assert_eq!(detect_mime_type("noext", &html), "text/html");
    }

    #[test]
    fn pathological_html_and_pdf_stay_bounded_and_linear() {
        // Thousands of <script> blocks must not trigger O(N^2) lowercase allocations.
        let mut html = String::with_capacity(200_000);
        html.push_str("<html><body>");
        for _ in 0..3_000 {
            html.push_str("<SCRIPT>var x = 1;</SCRIPT >");
        }
        html.push_str("<p>Clean survivor text</p></body></html>");
        let (html_text, html_body) =
            extract_upload_content("many_scripts.html", "text/html", html.as_bytes());
        assert_eq!(html_text, "Clean survivor text");
        assert!(!html_body.contains("var x"));

        // Wide stream dictionary (>512 bytes before `stream`) is still skipped when FlateDecode.
        let mut wide_pdf = b"%PDF-1.4\n1 0 obj\n<< /Filter /FlateDecode /Comment (".to_vec();
        wide_pdf.resize(1500, b'z');
        wide_pdf.extend_from_slice(b") >>\nstream\n(compressed_skip) Tj\nendstream\nendobj\n");
        let (wide_text, _) = extract_upload_content("wide.pdf", "application/pdf", &wide_pdf);
        assert!(wide_text.is_empty());

        // Pathological PDF with 200,000 unclosed parens stays bounded by cumulative token budget.
        let mut bad_pdf = b"%PDF-1.4\n".to_vec();
        bad_pdf.resize(200_000, b'(');
        let (bad_text, bad_html) = extract_upload_content("bad.pdf", "application/pdf", &bad_pdf);
        assert!(bad_text.is_empty());
        assert!(bad_html.contains("No uncompressed text"));
    }

    #[test]
    fn markdown_extraction_neutralizes_control_char_xss_and_external_image_trackers() {
        let md = b"\
[tab-xss](java&#9;script:alert(1))\n\
[nl-xss](java&#10;script:alert(1))\n\
[raw-tab](java\tscript:alert(2))\n\
[proto-rel](//evil.example/payload)\n\
[backslash](/\\evil.example/payload)\n\
![tracker](https://evil.example/pixel.png)\n\
![local](/asset/pack/diagram.png)\n\
[safe](https://example.org/docs)\n";

        let (_text, html) = extract_upload_content("xss.md", "text/markdown", md);
        let lower = html.to_ascii_lowercase();
        assert!(!lower.contains("javascript"), "html was: {html}");
        assert!(!lower.contains("evil.example"), "html was: {html}");
        assert!(
            html.contains("<a href=\"#\">tab-xss</a>"),
            "html was: {html}"
        );
        assert!(
            html.contains("<a href=\"#\">nl-xss</a>"),
            "html was: {html}"
        );
        assert!(
            html.contains("<img src=\"\" alt=\"tracker\""),
            "html was: {html}"
        );
        assert!(
            html.contains("<img src=\"/asset/pack/diagram.png\" alt=\"local\""),
            "html was: {html}"
        );
        assert!(
            html.contains("<a href=\"https://example.org/docs\">safe</a>"),
            "html was: {html}"
        );
    }

    #[test]
    fn pdf_flatedecode_zlib_stream_extraction_and_dict_isolation() {
        use flate2::Compression;
        use flate2::write::ZlibEncoder;

        let content_stream = b"BT\n/F1 12 Tf\n(FlateDecode Rainwater Guide) Tj\nT*\n[(Boil ) -150 (water ) -200 (safely)] TJ\nET\n";
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(content_stream)
            .expect("write zlib stream");
        let compressed = encoder.finish().expect("finish zlib stream");

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        // Object 1: Image stream with /FlateDecode -> MUST be skipped!
        pdf.extend_from_slice(
            b"1 0 obj\n<< /Type /XObject /Subtype /Image /Filter /FlateDecode /Length 10 >>\nstream\n",
        );
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        // Object 2: Real /FlateDecode text content stream -> MUST be decompressed & extracted!
        pdf.extend_from_slice(
            format!(
                "2 0 obj\n<< /Filter /FlateDecode /Length {} >>\nstream\n",
                compressed.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        // Object 3: Plain uncompressed stream immediately after Object 2 -> Obj 2's /FlateDecode must NOT poison it!
        pdf.extend_from_slice(
            b"3 0 obj\n<< /Length 36 >>\nstream\nBT (Uncompressed Footer Note) Tj ET\nendstream\nendobj\n%%EOF\n",
        );

        let (text, html) = extract_upload_content("compressed.pdf", "application/pdf", &pdf);
        assert!(
            text.contains("FlateDecode Rainwater Guide"),
            "expected decompressed text, got: {text}"
        );
        assert!(
            text.contains("Boil water safely"),
            "expected TJ text, got: {text}"
        );
        assert!(
            text.contains("Uncompressed Footer Note"),
            "subsequent uncompressed stream must not be poisoned by prior FlateDecode: {text}"
        );
        assert!(html.contains("<p>"));
    }

    #[test]
    fn epub_fake_eocd_over_4096_entries_is_rejected_before_zip_archive_new() {
        let dir = TempDirGuard::new("epub_eocd_bomb");
        let db = LibraryDb::open_in_memory().expect("open db");

        // Construct a minimal ZIP header + fake EOCD claiming 5000 Central Directory entries.
        let mut fake_epub = b"PK\x03\x04\x14\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x08\x00\x00\x00mimetypeapplication/epub+zip".to_vec();
        let mut eocd = [0u8; 22];
        eocd[0..4].copy_from_slice(b"PK\x05\x06");
        eocd[8..10].copy_from_slice(&5000u16.to_le_bytes());
        eocd[10..12].copy_from_slice(&5000u16.to_le_bytes());
        fake_epub.extend_from_slice(&eocd);

        // Direct EOCD validation rejects immediately.
        let err = validate_epub_eocd(&mut Cursor::new(&fake_epub))
            .expect_err("EOCD with > 4096 entries must be rejected");
        assert!(matches!(err, PergamonError::Io(ref io) if io.kind() == ErrorKind::InvalidInput));

        // store_upload rejects the upload cleanly.
        let store_err = db
            .store_upload(&dir.path, "bomb.epub", None, &fake_epub, &[], "anon", true)
            .expect_err("store_upload must reject >4096-entry EPUB");
        assert!(
            matches!(store_err, PergamonError::Io(ref io) if io.kind() == ErrorKind::InvalidInput)
        );

        // extract_upload_content also returns empty text + entry-limit fallback without calling ZipArchive::new.
        let (text, html) = extract_upload_content("bomb.epub", "application/epub+zip", &fake_epub);
        assert!(text.is_empty());
        assert!(html.contains("entry limit exceeded"));
    }

    #[test]
    fn epub_eocd_comment_spoofing_cd_size_and_zip64_sentinels_are_rejected() {
        // 1. Real outer EOCD (> 4096 entries) whose trailing comment ends with a spoofed
        //    22-byte `PK\x05\x06` (`total_entries = 1`, `comment_len = 0`).
        let mut spoofed = b"PK\x03\x04dummy".to_vec();
        let mut outer_eocd = [0u8; 22];
        outer_eocd[0..4].copy_from_slice(b"PK\x05\x06");
        outer_eocd[8..10].copy_from_slice(&5000u16.to_le_bytes());
        outer_eocd[10..12].copy_from_slice(&5000u16.to_le_bytes());
        outer_eocd[12..16].copy_from_slice(&1024u32.to_le_bytes());
        outer_eocd[20..22].copy_from_slice(&22u16.to_le_bytes()); // comment wraps fake EOCD
        let mut fake_inner_eocd = [0u8; 22];
        fake_inner_eocd[0..4].copy_from_slice(b"PK\x05\x06");
        fake_inner_eocd[8..10].copy_from_slice(&1u16.to_le_bytes());
        fake_inner_eocd[10..12].copy_from_slice(&1u16.to_le_bytes());
        fake_inner_eocd[12..16].copy_from_slice(&64u32.to_le_bytes());
        fake_inner_eocd[20..22].copy_from_slice(&0u16.to_le_bytes());
        spoofed.extend_from_slice(&outer_eocd);
        spoofed.extend_from_slice(&fake_inner_eocd);

        assert!(
            validate_epub_eocd(&mut Cursor::new(&spoofed)).is_err(),
            "outer EOCD with >4096 entries must still be rejected despite spoofed trailing PK\\x05\\x06"
        );

        // 2. EOCD with <= 4096 entries but Central Directory size > 4 MiB must be rejected.
        let mut huge_cd = b"PK\x03\x04dummy".to_vec();
        let mut huge_cd_eocd = [0u8; 22];
        huge_cd_eocd[0..4].copy_from_slice(b"PK\x05\x06");
        huge_cd_eocd[8..10].copy_from_slice(&10u16.to_le_bytes());
        huge_cd_eocd[10..12].copy_from_slice(&10u16.to_le_bytes());
        huge_cd_eocd[12..16]
            .copy_from_slice(&((MAX_EPUB_CENTRAL_DIR_BYTES as u32) + 1).to_le_bytes());
        huge_cd.extend_from_slice(&huge_cd_eocd);
        assert!(
            validate_epub_eocd(&mut Cursor::new(&huge_cd)).is_err(),
            "EOCD reporting cd_size > 4 MiB must be rejected"
        );

        // 3. ZIP64 sentinel EOCD (`cd_size = u32::MAX`) without a valid ZIP64 EOCD must be rejected.
        let mut orphan_sentinel = b"PK\x03\x04dummy".to_vec();
        let mut sentinel_eocd = [0u8; 22];
        sentinel_eocd[0..4].copy_from_slice(b"PK\x05\x06");
        sentinel_eocd[8..10].copy_from_slice(&1u16.to_le_bytes());
        sentinel_eocd[10..12].copy_from_slice(&1u16.to_le_bytes());
        sentinel_eocd[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        orphan_sentinel.extend_from_slice(&sentinel_eocd);
        assert!(
            validate_epub_eocd(&mut Cursor::new(&orphan_sentinel)).is_err(),
            "ZIP64 u32::MAX sentinel without validated ZIP64 EOCD must be rejected"
        );

        // 4. ZIP64 EOCD claiming > 4096 entries referenced by a Locator even with a max-ish comment
        //    and a spoofed trailing `PK\x05\x06` must be rejected.
        let mut z64_spoof = b"PK\x03\x04dummy".to_vec();
        let z64_offset = z64_spoof.len() as u64;
        let mut z64_eocd = [0u8; 56];
        z64_eocd[0..4].copy_from_slice(b"PK\x06\x06");
        z64_eocd[24..32].copy_from_slice(&10_000u64.to_le_bytes());
        z64_eocd[32..40].copy_from_slice(&10_000u64.to_le_bytes());
        z64_eocd[40..48].copy_from_slice(&1024u64.to_le_bytes());
        let mut z64_loc = [0u8; 20];
        z64_loc[0..4].copy_from_slice(b"PK\x06\x07");
        z64_loc[8..16].copy_from_slice(&z64_offset.to_le_bytes());
        let mut z64_outer_eocd = [0u8; 22];
        z64_outer_eocd[0..4].copy_from_slice(b"PK\x05\x06");
        z64_outer_eocd[8..10].copy_from_slice(&u16::MAX.to_le_bytes());
        z64_outer_eocd[10..12].copy_from_slice(&u16::MAX.to_le_bytes());
        z64_outer_eocd[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        z64_outer_eocd[20..22].copy_from_slice(&22u16.to_le_bytes());
        z64_spoof.extend_from_slice(&z64_eocd);
        z64_spoof.extend_from_slice(&z64_loc);
        z64_spoof.extend_from_slice(&z64_outer_eocd);
        z64_spoof.extend_from_slice(&fake_inner_eocd);
        assert!(
            validate_epub_eocd(&mut Cursor::new(&z64_spoof)).is_err(),
            "ZIP64 EOCD >4096 entries with spoofed trailing EOCD must be rejected"
        );
    }

    #[test]
    fn private_upload_isolation_omits_fts_and_does_not_block_public_upload_or_sync() {
        let dir = TempDirGuard::new("private_isolation");
        let db = LibraryDb::open_in_memory().expect("open db");

        let alice = db.create_profile("alice", "Alice", None).expect("alice");
        let bob = db.create_profile("bob", "Bob", None).expect("bob");

        let staged = dir.path.join("shared_secret.txt");
        let payload = b"Secret borehole coordinates: alpha-bravo-charlie.";
        fs::write(&staged, payload).expect("write staged file");

        // Alice uploads privately.
        let alice_priv = db
            .store_upload_from_path(
                &dir.path,
                &staged,
                "secret.txt",
                Some("Alice Private Map"),
                &["water".to_owned()],
                false,
                "Alice",
                Some(&alice.profile_id),
            )
            .expect("alice private upload");
        assert!(!alice_priv.is_public);
        assert_eq!(
            alice_priv.owner_profile_id.as_deref(),
            Some(alice.profile_id.as_str())
        );

        // Private upload MUST NOT be indexed in fts_local or visible anonymously or to Bob.
        assert!(
            db.search_local_fts("borehole", Some("upload"), 10)
                .expect("fts")
                .is_empty()
        );
        assert!(db.list_uploads(10).expect("anon list").is_empty());
        assert_eq!(
            db.get_upload(&alice_priv.upload_id).expect("anon get"),
            None
        );
        assert!(
            db.list_uploads_visible(Some(&bob.profile_id), 10)
                .expect("bob list")
                .is_empty()
        );
        assert_eq!(
            db.get_upload_visible(&alice_priv.upload_id, Some(&bob.profile_id))
                .expect("bob get"),
            None
        );

        // Alice DOES see her own private upload.
        assert_eq!(
            db.get_upload_visible(&alice_priv.upload_id, Some(&alice.profile_id))
                .expect("alice get"),
            Some(alice_priv.clone())
        );
        assert_eq!(
            db.list_uploads_visible(Some(&alice.profile_id), 10)
                .expect("alice list")
                .len(),
            1
        );

        // Bob cannot delete Alice's private upload.
        assert!(
            !db.delete_upload_for_viewer(&dir.path, &alice_priv.upload_id, Some(&bob.profile_id))
                .expect("bob delete denied")
        );

        // Bob uploads the EXACT SAME file publicly -> MUST create a distinct public upload row
        // (never leaking Alice's private title or blocked by UNIQUE(blake3_hex)) and index FTS!
        let bob_pub = db
            .store_upload_from_path(
                &dir.path,
                &staged,
                "community_well.txt",
                Some("Community Well Guide"),
                &["water".to_owned()],
                true,
                "Bob",
                Some(&bob.profile_id),
            )
            .expect("bob public upload");
        assert_ne!(bob_pub.upload_id, alice_priv.upload_id);
        assert_eq!(bob_pub.blake3_hex, alice_priv.blake3_hex);
        assert!(bob_pub.is_public);
        assert_eq!(bob_pub.title, "Community Well Guide");

        // Now public upload is searchable and visible anonymously.
        let hits = db
            .search_local_fts("borehole", Some("upload"), 10)
            .expect("fts after public");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].item_id, bob_pub.upload_id);
        assert_eq!(db.list_uploads(10).expect("anon list").len(), 1);

        // Deleting Alice's private upload MUST keep the shared disk blob because Bob's row still references it!
        assert!(
            db.delete_upload_for_viewer(&dir.path, &alice_priv.upload_id, Some(&alice.profile_id))
                .expect("alice deletes own private upload")
        );
        assert!(
            dir.path.join(&bob_pub.blake3_hex).exists(),
            "shared disk blob must remain while Bob's public upload references it"
        );

        // Deleting Bob's public upload removes the last reference -> disk blob is cleaned up.
        assert!(
            db.delete_upload_for_viewer(&dir.path, &bob_pub.upload_id, Some(&bob.profile_id))
                .expect("bob deletes own public upload")
        );
        assert!(
            !dir.path.join(&bob_pub.blake3_hex).exists(),
            "disk blob must be deleted once reference count hits 0"
        );
    }

    #[test]
    fn pdf_cumulative_flate_budget_and_non_token_scan_budget_are_enforced() {
        use flate2::Compression;
        use flate2::write::ZlibEncoder;

        // 1. Cumulative /FlateDecode budget: 5 streams of 2 MiB each = 10 MiB > 8 MiB cap.
        //    Only the first 4 streams (8 MiB) should decompress; the 5th stream's text is skipped.
        let mut big_payload = b"BT (keep) Tj ".to_vec();
        big_payload.resize(MAX_PDF_DECOMPRESSED_STREAM_BYTES, b' ');
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&big_payload).expect("compress 2MiB");
        let compressed_2mb = enc.finish().expect("finish 2MiB");

        let mut fifth_enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        fifth_enc
            .write_all(b"BT (SENTINEL_FIFTH_STREAM) Tj ET")
            .expect("compress 5th");
        let compressed_fifth = fifth_enc.finish().expect("finish 5th");

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        for _ in 0..4 {
            pdf.extend_from_slice(b"<< /Filter /FlateDecode >>\nstream\n");
            pdf.extend_from_slice(&compressed_2mb);
            pdf.extend_from_slice(b"\nendstream\n");
        }
        pdf.extend_from_slice(b"<< /Filter /FlateDecode >>\nstream\n");
        pdf.extend_from_slice(&compressed_fifth);
        pdf.extend_from_slice(b"\nendstream\n");

        let (text, _) = extract_pdf(&pdf);
        assert!(text.contains("keep"));
        assert!(
            !text.contains("SENTINEL_FIFTH_STREAM"),
            "5th /FlateDecode stream must be skipped once 8 MiB cumulative budget is exhausted"
        );

        // 2. Non-token scan budget: `step_pdf_token` decrements `token_scan_budget` on `_ =>`.
        let mut out = String::new();
        let mut budget = 3usize;
        let junk = b"abc(hello) Tj";
        let mut pos = 0usize;
        while pos < junk.len() && budget > 0 {
            pos = step_pdf_token(junk, pos, &mut out, &mut budget);
        }
        assert_eq!(budget, 0);
        assert!(
            out.is_empty(),
            "budget must exhaust on non-token bytes before reaching (hello)"
        );
    }
}

//! Pi-side single-file uploads and bounded text extraction (PGM-405).

use std::fs::{self, File};
use std::io::{Cursor, Error as IoError, ErrorKind, Read, Write};
use std::path::Path;

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, TagEnd};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::error::{PergamonError, Result};
use crate::library::{
    LibraryDb, decode_taxonomy_json, encode_taxonomy_json, utc_now_iso8601, uuidv7,
};

/// Hard cap on uploaded file size (50 MiB) for Raspberry Pi storage and memory safety.
pub const MAX_UPLOAD_BYTES: usize = 50 * 1024 * 1024;

/// Hard cap on extracted searchable text (512 KiB) to bound Pi 3 RAM and FTS5 index size.
pub const MAX_EXTRACTED_TEXT_BYTES: usize = 512 * 1024;

/// Maximum uncompressed bytes read across all entries of an uploaded EPUB ZIP archive (2 MiB)
/// to prevent zip-bomb OOM on Raspberry Pi 3.
const MAX_EPUB_UNCOMPRESSED_BYTES: usize = 2 * 1024 * 1024;

/// Maximum number of ZIP entries inspected in an EPUB archive.
const MAX_EPUB_ENTRIES: usize = 512;

/// Maximum raw markup input slice decoded for Markdown/HTML extraction (2 MiB).
const MAX_MARKUP_INPUT_BYTES: usize = 4 * MAX_EXTRACTED_TEXT_BYTES;

/// Maximum bytes parsed for a single PDF string or TJ array token.
const MAX_PDF_TOKEN_BYTES: usize = 64 * 1024;

/// Cumulative byte budget spent inside PDF token parsers across a single PDF upload (8 MiB)
/// so pathological/malformed PDFs stay strictly linear-time on Raspberry Pi 3.
const MAX_PDF_TOKEN_SCAN_BUDGET: usize = 8 * 1024 * 1024;

/// Lookback window before `stream` to detect compressed/image PDF stream filters.
const PDF_STREAM_DICT_LOOKBACK: usize = 2048;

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

impl LibraryDb {
    /// Stores an uploaded file atomically under `uploads_dir/<blake3_hex>`, deduplicates by
    /// BLAKE3 digest, extracts bounded text/HTML, and indexes into `uploads` + `fts_local`
    /// within a single SQLite transaction.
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

        let clean_filename = sanitize_filename(filename);
        let blake3_hex = blake3::hash(bytes).to_hex().to_string();

        // Fast-path deduplication check before extraction or disk write.
        if let Some(existing) = self.find_upload_by_blake3(&blake3_hex)? {
            let blob_path = uploads_dir.join(&blake3_hex);
            if !blob_path.exists() {
                write_blob_atomic(uploads_dir, &blake3_hex, bytes)?;
            }
            return Ok(existing);
        }

        let mime_type = detect_mime_type(&clean_filename, bytes).to_owned();
        let final_title = normalize_title(title, &clean_filename);
        let final_taxonomy = normalize_taxonomy(taxonomy);
        let final_uploader = normalize_uploader(uploaded_by);
        let (extracted_text, body_html) =
            extract_upload_content(&clean_filename, &mime_type, bytes);

        // Write raw content atomically before committing DB metadata.
        write_blob_atomic(uploads_dir, &blake3_hex, bytes)?;

        let upload_id = uuidv7();
        let created_at = utc_now_iso8601();
        let size_bytes = bytes.len() as u64;
        let taxonomy_json = encode_taxonomy_json(&final_taxonomy);
        let fts_body = if extracted_text.trim().is_empty() {
            clean_filename.as_str()
        } else {
            extracted_text.as_str()
        };
        let fts_tags = final_taxonomy.join(" ");

        let mut conn = self.conn();
        let tx = conn.transaction()?;

        // Re-check deduplication inside transaction to handle concurrent identical uploads.
        if let Some(existing) = query_upload_by_blake3(&tx, &blake3_hex)? {
            tx.commit()?;
            return Ok(existing);
        }

        tx.execute(
            "INSERT INTO uploads \
             (upload_id, blake3_hex, filename, mime_type, size_bytes, title, \
              extracted_text, body_html, taxonomy_json, is_public, uploaded_by, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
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
                created_at,
            ],
        )?;

        tx.execute(
            "INSERT INTO fts_local (kind, item_id, slug, title, author, body_text, tags) \
             VALUES ('upload', ?1, ?1, ?2, ?3, ?4, ?5)",
            params![upload_id, final_title, final_uploader, fts_body, fts_tags],
        )?;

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
            created_at,
        })
    }

    /// Fetches a single upload record by `upload_id`.
    pub fn get_upload(&self, upload_id: &str) -> Result<Option<UploadRecord>> {
        let trimmed = upload_id.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }

        let conn = self.conn();
        let record = conn
            .query_row(
                "SELECT upload_id, blake3_hex, filename, mime_type, size_bytes, title, \
                        extracted_text, body_html, taxonomy_json, is_public, uploaded_by, created_at \
                 FROM uploads WHERE upload_id = ?1",
                params![trimmed],
                row_to_upload_record,
            )
            .optional()?;
        Ok(record)
    }

    /// Lists uploaded files ordered newest first, capped at `limit`.
    pub fn list_uploads(&self, limit: usize) -> Result<Vec<UploadRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT upload_id, blake3_hex, filename, mime_type, size_bytes, title, \
                    extracted_text, body_html, taxonomy_json, is_public, uploaded_by, created_at \
             FROM uploads ORDER BY created_at DESC, upload_id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], row_to_upload_record)?;

        let mut uploads = Vec::new();
        for row in rows {
            uploads.push(row?);
        }
        Ok(uploads)
    }

    /// Deletes an upload record and its `fts_local` entry, removing the raw blob file from
    /// `uploads_dir` if no remaining upload references that `blake3_hex`.
    pub fn delete_upload(&self, uploads_dir: &Path, upload_id: &str) -> Result<bool> {
        let trimmed = upload_id.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }

        let (deleted_hash, remaining_refs) = {
            let mut conn = self.conn();
            let tx = conn.transaction()?;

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

        Ok(true)
    }

    fn find_upload_by_blake3(&self, blake3_hex: &str) -> Result<Option<UploadRecord>> {
        let conn = self.conn();
        query_upload_by_blake3(&conn, blake3_hex)
    }
}

/// Validates that a hash string is exactly 64 lowercase ASCII hex digits (safe for path joins).
#[must_use]
pub fn is_valid_blake3_hex(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn query_upload_by_blake3(
    conn: &rusqlite::Connection,
    blake3_hex: &str,
) -> Result<Option<UploadRecord>> {
    let record = conn
        .query_row(
            "SELECT upload_id, blake3_hex, filename, mime_type, size_bytes, title, \
                    extracted_text, body_html, taxonomy_json, is_public, uploaded_by, created_at \
             FROM uploads WHERE blake3_hex = ?1",
            params![blake3_hex],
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
        created_at: r.get(11)?,
    })
}

fn write_blob_atomic(uploads_dir: &Path, blake3_hex: &str, bytes: &[u8]) -> Result<()> {
    fs::create_dir_all(uploads_dir)?;

    let final_path = uploads_dir.join(blake3_hex);
    let tmp_name = format!(".tmp-{blake3_hex}-{}", uuidv7());
    let tmp_path = uploads_dir.join(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp_path, &final_path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(PergamonError::Io(err));
    }
    Ok(())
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

fn is_safe_markdown_url(url: &str) -> bool {
    let trimmed = url.trim_start_matches(|c: char| c.is_whitespace() || c.is_control());
    let lower = trimmed.to_ascii_lowercase();
    !(lower.starts_with("javascript:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("data:"))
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
                let safe_url = if is_safe_markdown_url(&dest_url) {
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
                let safe_url = if is_safe_markdown_url(&dest_url) {
                    dest_url
                } else {
                    CowStr::Borrowed("#")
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

fn extract_epub(bytes: &[u8]) -> (String, String) {
    let mut archive = match ZipArchive::new(Cursor::new(bytes)) {
        Ok(a) => a,
        Err(_) => {
            return (
                String::new(),
                "<p class=\"muted\">Could not read this EPUB archive. Download the original file to inspect it.</p>"
                    .to_owned(),
            );
        }
    };

    let entry_count = archive.len().min(MAX_EPUB_ENTRIES);
    let mut html_entries: Vec<(String, usize)> = Vec::new();
    for idx in 0..entry_count {
        if let Ok(entry) = archive.by_index(idx) {
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().to_owned();
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("__macosx/") {
                continue;
            }
            if lower.ends_with(".xhtml") || lower.ends_with(".html") || lower.ends_with(".htm") {
                html_entries.push((name, idx));
            }
        }
    }

    html_entries.sort_by(|a, b| a.0.cmp(&b.0));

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

fn extract_pdf(bytes: &[u8]) -> (String, String) {
    let mut extracted = String::new();
    let mut pos = 0usize;
    let len = bytes.len();
    let mut token_scan_budget = MAX_PDF_TOKEN_SCAN_BUDGET;

    while pos < len && extracted.len() < MAX_EXTRACTED_TEXT_BYTES && token_scan_budget > 0 {
        // Skip compressed or image binary streams (`stream` ... `endstream`).
        if matches_keyword_at(bytes, pos, b"stream") {
            let after_kw = pos + 6;
            if after_kw < len && (bytes[after_kw] == b'\n' || bytes[after_kw] == b'\r') {
                let dict_start = pos.saturating_sub(PDF_STREAM_DICT_LOOKBACK);
                let dict_window = &bytes[dict_start..pos];
                if is_compressed_pdf_stream(dict_window) {
                    if let Some(end_pos) = find_subslice(bytes, after_kw, b"endstream") {
                        pos = end_pos + b"endstream".len();
                        continue;
                    }
                    break;
                }
            }
        }

        match bytes[pos] {
            b'(' => {
                if let Some((decoded, next_pos)) =
                    parse_pdf_literal_string(bytes, pos, &mut token_scan_budget)
                {
                    let after_ws = skip_pdf_whitespace(bytes, next_pos);
                    if is_pdf_show_string_op(bytes, after_ws) {
                        append_pdf_fragment(&mut extracted, &decoded);
                        pos = advance_pdf_show_string_op(bytes, after_ws);
                        continue;
                    }
                    pos = next_pos;
                    continue;
                }
                pos += 1;
            }
            b'[' => {
                if let Some((decoded, next_pos)) =
                    parse_pdf_tj_array(bytes, pos, &mut token_scan_budget)
                {
                    let after_ws = skip_pdf_whitespace(bytes, next_pos);
                    if matches_operator_at(bytes, after_ws, b"TJ") {
                        append_pdf_fragment(&mut extracted, &decoded);
                        pos = after_ws + 2;
                        continue;
                    }
                    pos = next_pos;
                    continue;
                }
                pos += 1;
            }
            b'<' if pos + 1 < len && bytes[pos + 1] != b'<' => {
                if let Some((decoded, next_pos)) =
                    parse_pdf_hex_string(bytes, pos, &mut token_scan_budget)
                {
                    let after_ws = skip_pdf_whitespace(bytes, next_pos);
                    if is_pdf_show_string_op(bytes, after_ws) {
                        append_pdf_fragment(&mut extracted, &decoded);
                        pos = advance_pdf_show_string_op(bytes, after_ws);
                        continue;
                    }
                    pos = next_pos;
                    continue;
                }
                pos += 1;
            }
            b'T' if matches_operator_at(bytes, pos, b"T*")
                || matches_operator_at(bytes, pos, b"Td")
                || matches_operator_at(bytes, pos, b"TD") =>
            {
                if !extracted.is_empty() && !extracted.ends_with('\n') {
                    let _ = push_bounded(&mut extracted, "\n", MAX_EXTRACTED_TEXT_BYTES);
                }
                pos += 2;
            }
            b'E' if matches_operator_at(bytes, pos, b"ET") => {
                if !extracted.is_empty() && !extracted.ends_with('\n') {
                    let _ = push_bounded(&mut extracted, "\n", MAX_EXTRACTED_TEXT_BYTES);
                }
                pos += 2;
            }
            _ => {
                pos += 1;
            }
        }
    }

    let extracted_text = normalize_extracted_text(&extracted);
    let body_html = if extracted_text.is_empty() {
        "<p class=\"muted\">No uncompressed text could be extracted from this PDF (it may be scanned or compressed). Use Download Original to open the PDF directly.</p>"
            .to_owned()
    } else {
        render_safe_paragraphs(&extracted_text)
    };
    (extracted_text, body_html)
}

fn is_compressed_pdf_stream(dict_window: &[u8]) -> bool {
    const FILTERS: &[&[u8]] = &[
        b"/FlateDecode",
        b"/DCTDecode",
        b"/JPXDecode",
        b"/JBIG2Decode",
        b"/CCITTFaxDecode",
        b"/LZWDecode",
        b"/ASCII85Decode",
        b"/RunLengthDecode",
    ];
    FILTERS
        .iter()
        .any(|f| find_subslice(dict_window, 0, f).is_some())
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
}

//! Sneakernet sync (`.perg-delta` streaming framed export and conflict-safe import) (PGM-406 / PGM-703).
//!
//! Streaming framed `.perg-delta` wire format (constant-RAM on Raspberry Pi 3):
//! - Bytes `0..12`:  ASCII magic header `b"PERGDELTA1\0\0"` (12 bytes)
//! - Bytes `12..44`: Raw 32-byte BLAKE3 digest of the exact compressed payload bytes `[44..EOF]`
//! - Bytes `44..`:   Streaming Zstd frame containing:
//!   1. `manifest_len: u32 LE` (`1..=MAX_DELTA_MANIFEST_BYTES`, max 8 MiB)
//!   2. `manifest_json: [u8; manifest_len]` (UTF-8 JSON [`DeltaManifest`] without base64 blobs)
//!   3. Exactly `manifest.uploads.len()` raw binary blob frames, each:
//!      - `expected_blake3: [u8; 32]` (must match `uploads[i].blake3_hex`)
//!      - `blob_len: u64 LE` (`1..=MAX_UPLOAD_BYTES`, must match `uploads[i].size_bytes`)
//!      - `raw_bytes: [u8; blob_len]` (streamed in 64 KiB chunks directly to/from `uploads_dir`)
//!
//! Security & Raspberry Pi 3 safety properties:
//! - Both export and import stream file-to-file in 64 KiB chunks so peak RAM stays `< 8 MiB`
//!   even on 64+ MiB multi-upload bundles.
//! - Pass 1 verifies the outer BLAKE3 checksum of the compressed stream; Pass 2 validates the
//!   manifest schema, strict UTC timestamps, field length bounds, cross-article `rev_id`
//!   uniqueness, and every upload blob's streaming BLAKE3 digest before touching `library.db`.
//! - Private profiles, PIN hashes, sessions, bookmarks, reading progress, private uploads, and
//!   private annotations (`is_public = 0`) are never exported.
//! - Concurrent divergent wiki edits preserve both authors' work in a true 2-parent DAG
//!   (`parent_rev_id` + `conflict_parent_rev_id`) with `wiki_articles.has_conflict = 1`.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use pulldown_cmark::{Event, Options, Parser};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::error::{PergamonError, Result};
use crate::library::annotations::{
    MAX_CONTEXT_CHARS, MAX_DOC_TITLE_CHARS, MAX_NOTE_BODY_CHARS, MAX_PACK_ID_CHARS, MAX_SLUG_CHARS,
    MAX_TEXT_QUOTE_CHARS, normalize_color,
};
use crate::library::uploads::{
    MAX_UPLOAD_BYTES, detect_mime_type, extract_upload_content_from_path, is_valid_blake3_hex,
};
use crate::library::wiki::{DEFAULT_WIKI_AUTHOR, MAX_WIKI_BODY_BYTES, WikiRevision};
use crate::library::{
    LibraryDb, decode_taxonomy_json, encode_taxonomy_json, utc_now_iso8601, uuidv7, write_tx,
};

/// 12-byte magic header identifying a Pergamon v1 `.perg-delta` bundle.
pub const PERG_DELTA_MAGIC: &[u8; 12] = b"PERGDELTA1\0\0";

/// Total binary header length: 12-byte magic + 32-byte raw BLAKE3 compressed-payload digest.
pub const PERG_DELTA_HEADER_LEN: usize = 12 + 32;

/// Current JSON manifest schema version inside a `.perg-delta` bundle.
pub const PERG_DELTA_FORMAT_VERSION: u32 = 1;

/// Maximum JSON manifest size inside a streaming `.perg-delta` bundle (8 MiB).
pub const MAX_DELTA_MANIFEST_BYTES: usize = 8 * 1024 * 1024;

/// Legacy constant exported for HTTP route upload-limit defaults (64 MiB).
pub const MAX_DELTA_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Maximum compressed `.perg-delta` file size accepted by in-memory convenience wrappers (65 MiB).
pub const MAX_DELTA_FILE_BYTES: usize = MAX_DELTA_DECOMPRESSED_BYTES + 1024 * 1024;

/// Maximum individual public upload blob size included in a `.perg-delta` bundle (50 MiB).
pub const MAX_SYNC_UPLOAD_BLOB_BYTES: usize = MAX_UPLOAD_BYTES;

/// Maximum number of upload entries permitted in a single `.perg-delta` bundle.
pub const MAX_SYNC_UPLOADS: usize = 512;

/// Maximum body size accepted for `is_conflict == true` wiki merge revisions so two divergent
/// near-256 KiB edits can round-trip cleanly across nodes without poisoning future syncs.
pub const MAX_CONFLICT_WIKI_BODY_BYTES: usize = 2 * MAX_WIKI_BODY_BYTES + 4096;

/// Zstd compression level balancing Pi 3 CPU speed and USB bundle compactness.
const DELTA_ZSTD_LEVEL: i32 = 3;

/// Streaming I/O buffer size (64 KiB).
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// MIME sniff prefix length (4 KiB).
const MIME_SNIFF_BYTES: usize = 4 * 1024;

/// Maximum wiki title length accepted in sync manifests.
const MAX_SYNC_TITLE_CHARS: usize = 200;

/// Maximum wiki summary length accepted in sync manifests.
const MAX_SYNC_SUMMARY_CHARS: usize = 500;

/// Maximum wiki change_note length accepted in sync manifests.
const MAX_SYNC_CHANGE_NOTE_CHARS: usize = 500;

/// Maximum wiki author name length accepted in sync manifests.
const MAX_SYNC_AUTHOR_CHARS: usize = 200;

/// Maximum summary length generated locally (mirrors `wiki.rs`).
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

/// Top-level JSON manifest stored at the start of a streaming framed `.perg-delta` bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaManifest {
    pub format_version: u32,
    pub bundle_id: String,
    pub exported_at: String,
    pub source_node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    pub wiki_articles: Vec<SyncWikiArticle>,
    pub public_annotations: Vec<SyncAnnotation>,
    pub uploads: Vec<SyncUploadMeta>,
}

/// Alias preserving type name compatibility for any caller referencing `DeltaBundle`.
pub type DeltaBundle = DeltaManifest;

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

/// Metadata for an exported public upload (`is_public = 1`). Raw content bytes are streamed in
/// the framed binary section following the JSON manifest rather than base64-in-JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncUploadMeta {
    pub upload_id: String,
    pub blake3_hex: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub title: String,
    pub taxonomy: Vec<String>,
    pub uploaded_by: String,
    pub created_at: String,
}

/// Alias preserving type name compatibility.
pub type SyncUpload = SyncUploadMeta;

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

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct TempFilesGuard(Vec<PathBuf>);

impl TempFilesGuard {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn push(&mut self, path: PathBuf) {
        self.0.push(path);
    }

    fn disarm(&mut self) {
        self.0.clear();
    }
}

impl Drop for TempFilesGuard {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

struct HashingWriter<W> {
    inner: W,
    hasher: blake3::Hasher,
    bytes_written: u64,
}

impl<W> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: blake3::Hasher::new(),
            bytes_written: 0,
        }
    }

    fn finish(self) -> (W, blake3::Hash, u64) {
        (self.inner, self.hasher.finalize(), self.bytes_written)
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes_written = self.bytes_written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct VerifiedUploadForExport {
    meta: SyncUploadMeta,
    blob_path: PathBuf,
    blake3_bytes: [u8; 32],
}

struct StagedSyncUpload {
    meta: SyncUploadMeta,
    clean_filename: String,
    mime_type: String,
    staged_path: PathBuf,
    extracted: Option<(String, String)>,
}

impl LibraryDb {
    /// Exports a `.perg-delta` bundle in memory via a temporary file cleaned up on drop,
    /// returning `(bundle_bytes, report)`.
    pub fn export_delta_bytes(
        &self,
        uploads_dir: &Path,
        opts: &ExportOptions,
    ) -> Result<(Vec<u8>, SyncExportReport)> {
        let tmp_path = std::env::temp_dir().join(format!(
            "pergamon-delta-export-{}-{}.perg-delta",
            std::process::id(),
            uuidv7()
        ));
        let _guard = TempFileGuard(tmp_path.clone());
        let report = self.export_delta(uploads_dir, &tmp_path, opts)?;
        let bytes = fs::read(&tmp_path)?;
        Ok((bytes, report))
    }

    /// Exports a streaming framed `.perg-delta` bundle atomically to `output_path`
    /// (sibling temp file -> streaming Zstd + outer BLAKE3 -> seek back to write digest ->
    /// `sync_all` -> atomic rename) with constant RAM (`< 8 MiB`).
    pub fn export_delta(
        &self,
        uploads_dir: &Path,
        output_path: &Path,
        opts: &ExportOptions,
    ) -> Result<SyncExportReport> {
        let since = opts
            .since
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (wiki_articles, public_annotations, upload_candidates) = {
            let conn = self.read_conn();
            conn.execute_batch("BEGIN DEFERRED")?;
            let res = (|| -> Result<_> {
                let articles = query_sync_wiki_articles(&conn, since)?;
                let annotations = query_sync_public_annotations(&conn, since)?;
                let uploads = if opts.include_uploads {
                    query_sync_public_uploads(&conn, since)?
                } else {
                    Vec::new()
                };
                Ok((articles, annotations, uploads))
            })();
            match res {
                Ok(val) => {
                    conn.execute_batch("COMMIT")?;
                    val
                }
                Err(err) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(err);
                }
            }
        };

        // Pre-verify every on-disk public upload via streaming 64 KiB BLAKE3 without loading blobs.
        let mut verified_uploads: Vec<VerifiedUploadForExport> =
            Vec::with_capacity(upload_candidates.len());
        let mut seen_hashes = HashSet::new();
        for candidate in upload_candidates {
            if !is_valid_blake3_hex(&candidate.blake3_hex) {
                continue;
            }
            if !seen_hashes.insert(candidate.blake3_hex.clone()) {
                continue;
            }
            let blob_path = uploads_dir.join(&candidate.blake3_hex);
            let Ok((actual_len, actual_digest)) = stream_hash_file(&blob_path) else {
                continue;
            };
            if actual_len == 0 || actual_len > MAX_SYNC_UPLOAD_BLOB_BYTES as u64 {
                continue;
            }
            if actual_digest.to_hex().as_str() != candidate.blake3_hex {
                continue;
            }

            verified_uploads.push(VerifiedUploadForExport {
                meta: SyncUploadMeta {
                    upload_id: candidate.upload_id,
                    blake3_hex: candidate.blake3_hex,
                    filename: candidate.filename,
                    mime_type: candidate.mime_type,
                    size_bytes: actual_len,
                    title: candidate.title,
                    taxonomy: candidate.taxonomy,
                    uploaded_by: candidate.uploaded_by,
                    created_at: candidate.created_at,
                },
                blob_path,
                blake3_bytes: *actual_digest.as_bytes(),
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

        let manifest = DeltaManifest {
            format_version: PERG_DELTA_FORMAT_VERSION,
            bundle_id: bundle_id.clone(),
            exported_at: utc_now_iso8601(),
            source_node,
            since: since.map(str::to_owned),
            wiki_articles,
            public_annotations,
            uploads: verified_uploads.iter().map(|u| u.meta.clone()).collect(),
        };

        let manifest_json = serde_json::to_vec(&manifest).map_err(|err| {
            PergamonError::InvalidPack(format!("failed to serialize .perg-delta manifest: {err}"))
        })?;
        if manifest_json.is_empty() || manifest_json.len() > MAX_DELTA_MANIFEST_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                "exported .perg-delta manifest ({} bytes) exceeds maximum allowed size ({} MiB); retry with --since",
                manifest_json.len(),
                MAX_DELTA_MANIFEST_BYTES / (1024 * 1024)
            )));
        }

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
        let mut tmp_guard = TempFilesGuard::new();
        tmp_guard.push(tmp_path.clone());

        let (outer_digest, compressed_bytes) = {
            let mut out_file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .read(true)
                .open(&tmp_path)?;

            // Write 44-byte header with placeholder zero BLAKE3 digest.
            out_file.write_all(PERG_DELTA_MAGIC)?;
            out_file.write_all(&[0u8; 32])?;

            let mut encoder = zstd::stream::write::Encoder::new(
                HashingWriter::new(&mut out_file),
                DELTA_ZSTD_LEVEL,
            )
            .map_err(|err| {
                PergamonError::Compression(format!("failed to initialize zstd encoder: {err}"))
            })?;

            // Frame 0: [manifest_len: u32 LE][manifest_json]
            let manifest_len_u32 = u32::try_from(manifest_json.len()).map_err(|_| {
                PergamonError::InvalidPack("manifest length overflows u32".to_owned())
            })?;
            encoder
                .write_all(&manifest_len_u32.to_le_bytes())
                .map_err(|err| {
                    PergamonError::Compression(format!("zstd write manifest_len failed: {err}"))
                })?;
            encoder.write_all(&manifest_json).map_err(|err| {
                PergamonError::Compression(format!("zstd write manifest failed: {err}"))
            })?;

            // Frames 1..=N: [expected_blake3: 32][blob_len: u64 LE][raw_bytes]
            let mut copy_buf = [0u8; STREAM_CHUNK_BYTES];
            for item in &verified_uploads {
                encoder.write_all(&item.blake3_bytes).map_err(|err| {
                    PergamonError::Compression(format!("zstd write blob hash failed: {err}"))
                })?;
                encoder
                    .write_all(&item.meta.size_bytes.to_le_bytes())
                    .map_err(|err| {
                        PergamonError::Compression(format!("zstd write blob len failed: {err}"))
                    })?;

                let mut blob_file = File::open(&item.blob_path)?;
                let mut stream_hasher = blake3::Hasher::new();
                let mut remaining = item.meta.size_bytes;
                while remaining > 0 {
                    let to_read = remaining.min(copy_buf.len() as u64) as usize;
                    let n = blob_file.read(&mut copy_buf[..to_read])?;
                    if n == 0 {
                        return Err(PergamonError::InvalidPack(format!(
                            "upload blob '{}' truncated during export",
                            item.meta.filename
                        )));
                    }
                    stream_hasher.update(&copy_buf[..n]);
                    encoder.write_all(&copy_buf[..n]).map_err(|err| {
                        PergamonError::Compression(format!("zstd write blob data failed: {err}"))
                    })?;
                    remaining -= n as u64;
                }
                if stream_hasher.finalize().as_bytes() != &item.blake3_bytes {
                    return Err(PergamonError::InvalidPack(format!(
                        "upload blob '{}' changed on disk during export",
                        item.meta.filename
                    )));
                }
            }

            let hashing_writer = encoder.finish().map_err(|err| {
                PergamonError::Compression(format!("zstd finish .perg-delta failed: {err}"))
            })?;
            let (out_file_ref, outer_digest, compressed_bytes) = hashing_writer.finish();

            // Seek back to offset 12 (immediately after magic) and write outer 32-byte BLAKE3 digest.
            out_file_ref.seek(SeekFrom::Start(PERG_DELTA_MAGIC.len() as u64))?;
            out_file_ref.write_all(outer_digest.as_bytes())?;
            out_file_ref.sync_all()?;
            (outer_digest, compressed_bytes)
        };

        fs::rename(&tmp_path, output_path)?;
        tmp_guard.disarm();

        let total_bytes = PERG_DELTA_HEADER_LEN
            .saturating_add(usize::try_from(compressed_bytes).unwrap_or(usize::MAX));
        Ok(SyncExportReport {
            bundle_id,
            articles_exported: manifest.wiki_articles.len(),
            revisions_exported,
            annotations_exported: manifest.public_annotations.len(),
            uploads_exported: manifest.uploads.len(),
            bytes_written: total_bytes,
            blake3_hex: outer_digest.to_hex().to_string(),
        })
    }

    /// Reads, verifies, and conflict-safely merges a streaming framed `.perg-delta` bundle file
    /// into `library.db` and `uploads_dir` in constant RAM (`< 8 MiB`).
    pub fn import_delta(&self, uploads_dir: &Path, input_path: &Path) -> Result<SyncImportReport> {
        // Pass 1: verify magic header and streaming outer BLAKE3 digest over compressed bytes.
        let mut file = File::open(input_path)?;
        verify_delta_file_outer_blake3(&mut file)?;

        // Pass 2: stream Zstd decoder starting at offset PERG_DELTA_HEADER_LEN.
        file.seek(SeekFrom::Start(PERG_DELTA_HEADER_LEN as u64))?;
        let mut decoder =
            zstd::stream::read::Decoder::new(BufReader::new(file)).map_err(|err| {
                PergamonError::Compression(format!("failed to initialize zstd decoder: {err}"))
            })?;

        let (manifest, manifest_len) = read_and_validate_manifest(&mut decoder)?;
        let mut decompressed_bytes: u64 = 4u64.saturating_add(manifest_len as u64);

        // Stream each upload binary frame directly to a staged temp file in `uploads_dir`,
        // verifying per-blob BLAKE3 and running bounded extraction before touching `library.db`.
        let mut staged_guard = TempFilesGuard::new();
        let mut staged_uploads: Vec<StagedSyncUpload> = Vec::with_capacity(manifest.uploads.len());
        if !manifest.uploads.is_empty() {
            fs::create_dir_all(uploads_dir)?;
        }

        let mut copy_buf = [0u8; STREAM_CHUNK_BYTES];
        for meta in &manifest.uploads {
            let mut frame_blake3 = [0u8; 32];
            read_exact_zstd(&mut decoder, &mut frame_blake3, "upload frame blake3")?;
            let frame_hex = bytes_to_hex(&frame_blake3);
            if frame_hex != meta.blake3_hex {
                return Err(PergamonError::IntegrityMismatch {
                    target: format!("synced upload '{}' frame header", meta.filename),
                    expected: meta.blake3_hex.clone(),
                    actual: frame_hex,
                });
            }

            let mut len_bytes = [0u8; 8];
            read_exact_zstd(&mut decoder, &mut len_bytes, "upload frame length")?;
            let frame_len = u64::from_le_bytes(len_bytes);
            if frame_len != meta.size_bytes
                || frame_len == 0
                || frame_len > MAX_SYNC_UPLOAD_BLOB_BYTES as u64
            {
                return Err(PergamonError::InvalidPack(format!(
                    "synced upload '{}' blob length {frame_len} does not match manifest/bounds",
                    meta.filename
                )));
            }

            decompressed_bytes = decompressed_bytes
                .checked_add(32 + 8)
                .ok_or_else(|| {
                    PergamonError::InvalidPack(
                        ".perg-delta decompressed byte count overflow".to_owned(),
                    )
                })?;
            if decompressed_bytes > MAX_DELTA_DECOMPRESSED_BYTES as u64 {
                return Err(PergamonError::InvalidPack(format!(
                    ".perg-delta decompressed payload exceeds maximum allowed size ({MAX_DELTA_DECOMPRESSED_BYTES} bytes)"
                )));
            }

            let staged_path =
                uploads_dir.join(format!(".sync-stage-{}-{}", meta.blake3_hex, uuidv7()));
            staged_guard.push(staged_path.clone());

            let mut head_buf = Vec::with_capacity(MIME_SNIFF_BYTES);
            let mut stream_hasher = blake3::Hasher::new();
            {
                let mut staged_file = File::create(&staged_path)?;
                let mut remaining = frame_len;
                while remaining > 0 {
                    let to_read = remaining.min(copy_buf.len() as u64) as usize;
                    let n = decoder.read(&mut copy_buf[..to_read]).map_err(|err| {
                        PergamonError::Compression(format!(
                            "failed reading synced upload '{}' bytes: {err}",
                            meta.filename
                        ))
                    })?;
                    if n == 0 {
                        return Err(PergamonError::InvalidPack(format!(
                            "unexpected EOF while streaming synced upload '{}'",
                            meta.filename
                        )));
                    }
                    decompressed_bytes = decompressed_bytes
                        .checked_add(n as u64)
                        .ok_or_else(|| {
                            PergamonError::InvalidPack(
                                ".perg-delta decompressed byte count overflow".to_owned(),
                            )
                        })?;
                    if decompressed_bytes > MAX_DELTA_DECOMPRESSED_BYTES as u64 {
                        return Err(PergamonError::InvalidPack(format!(
                            ".perg-delta decompressed payload exceeds maximum allowed size ({MAX_DELTA_DECOMPRESSED_BYTES} bytes)"
                        )));
                    }
                    if head_buf.len() < MIME_SNIFF_BYTES {
                        let take = (MIME_SNIFF_BYTES - head_buf.len()).min(n);
                        head_buf.extend_from_slice(&copy_buf[..take]);
                    }
                    stream_hasher.update(&copy_buf[..n]);
                    staged_file.write_all(&copy_buf[..n])?;
                    remaining -= n as u64;
                }
                staged_file.sync_all()?;
            }

            let actual_hash = stream_hasher.finalize();
            if actual_hash.as_bytes() != &frame_blake3 {
                return Err(PergamonError::IntegrityMismatch {
                    target: format!("synced upload '{}'", meta.filename),
                    expected: meta.blake3_hex.clone(),
                    actual: actual_hash.to_hex().to_string(),
                });
            }

            let clean_filename = sanitize_filename(&meta.filename);
            let mime_type = detect_mime_type(&clean_filename, &head_buf).to_owned();

            staged_uploads.push(StagedSyncUpload {
                meta: meta.clone(),
                clean_filename,
                mime_type,
                staged_path,
                extracted: None,
            });
        }

        // Verify clean EOF on Zstd stream (reject unexpected trailing bytes).
        let mut trailing = [0u8; 1];
        let extra = decoder.read(&mut trailing).map_err(|err| {
            PergamonError::Compression(format!("failed verifying .perg-delta EOF: {err}"))
        })?;
        if extra != 0 {
            return Err(PergamonError::InvalidPack(
                "invalid .perg-delta bundle: unexpected trailing data after frames".to_owned(),
            ));
        }

        // Pre-extract content for non-duplicate staged uploads before acquiring `self.conn()` / `write_tx`.
        let existing_public_hashes: HashSet<String> = if staged_uploads.is_empty() {
            HashSet::new()
        } else {
            let conn = self.read_conn();
            let mut set = HashSet::with_capacity(staged_uploads.len());
            let mut stmt = conn.prepare(
                "SELECT 1 FROM uploads WHERE blake3_hex = ?1 AND is_public = 1 LIMIT 1",
            )?;
            for staged in &staged_uploads {
                if stmt.exists(params![staged.meta.blake3_hex])? {
                    set.insert(staged.meta.blake3_hex.clone());
                }
            }
            set
        };
        for staged in &mut staged_uploads {
            if !existing_public_hashes.contains(&staged.meta.blake3_hex) {
                let extracted = extract_upload_content_from_path(
                    &staged.clean_filename,
                    &staged.mime_type,
                    &staged.staged_path,
                )?;
                staged.extracted = Some(extracted);
            }
        }

        let source_label = if manifest.source_node.trim().is_empty() {
            "remote node".to_owned()
        } else {
            manifest.source_node.trim().chars().take(64).collect()
        };

        let mut report = SyncImportReport {
            bundle_id: manifest.bundle_id,
            articles_added: 0,
            articles_updated: 0,
            conflicts_created: 0,
            revisions_added: 0,
            annotations_added: 0,
            uploads_added: 0,
        };

        let mut conn = self.conn();
        let tx = write_tx(&mut conn)?;

        // Check cross-article `rev_id` collisions against existing `wiki_revisions` BEFORE
        // performing any mutations or promoting staged upload files.
        check_cross_article_rev_id_collisions(&tx, &manifest.wiki_articles)?;

        for incoming_article in &manifest.wiki_articles {
            merge_wiki_article(&tx, incoming_article, &source_label, &mut report)?;
        }

        for incoming_ann in &manifest.public_annotations {
            merge_public_annotation(&tx, incoming_ann, &mut report)?;
        }

        for staged in &staged_uploads {
            merge_public_upload(&tx, staged, &mut report)?;
        }

        // Promote verified upload blobs into content-addressed final paths before committing DB
        // so readers never observe an `uploads` row whose disk blob is missing.
        for staged in &staged_uploads {
            let final_path = uploads_dir.join(&staged.meta.blake3_hex);
            if final_path.exists() {
                let _ = fs::remove_file(&staged.staged_path);
            } else {
                fs::rename(&staged.staged_path, &final_path)?;
            }
        }

        tx.commit()?;
        staged_guard.disarm();
        Ok(report)
    }

    /// Convenience wrapper over [`Self::import_delta`] using a temporary file cleaned up on drop.
    pub fn import_delta_bytes(&self, uploads_dir: &Path, bytes: &[u8]) -> Result<SyncImportReport> {
        if bytes.len() > MAX_DELTA_FILE_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                ".perg-delta bundle ({} bytes) exceeds maximum allowed size ({MAX_DELTA_FILE_BYTES} bytes)",
                bytes.len()
            )));
        }
        let tmp_path = std::env::temp_dir().join(format!(
            "pergamon-delta-import-{}-{}.perg-delta",
            std::process::id(),
            uuidv7()
        ));
        let _guard = TempFileGuard(tmp_path.clone());
        {
            let mut file = File::create(&tmp_path)?;
            file.write_all(bytes)?;
            file.flush()?;
        }
        self.import_delta(uploads_dir, &tmp_path)
    }
}

struct UploadRowCandidate {
    upload_id: String,
    blake3_hex: String,
    filename: String,
    mime_type: String,
    title: String,
    taxonomy: Vec<String>,
    uploaded_by: String,
    created_at: String,
}

fn stream_hash_file(path: &Path) -> std::io::Result<(u64, blake3::Hash)> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; STREAM_CHUNK_BYTES];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((total, hasher.finalize()))
}

fn verify_delta_file_outer_blake3(file: &mut File) -> Result<()> {
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; PERG_DELTA_HEADER_LEN];
    if let Err(err) = file.read_exact(&mut header) {
        if err.kind() == std::io::ErrorKind::UnexpectedEof {
            return Err(PergamonError::InvalidPack(
                "invalid .perg-delta bundle: truncated header".to_owned(),
            ));
        }
        return Err(PergamonError::Io(err));
    }
    if &header[..12] != PERG_DELTA_MAGIC {
        return Err(PergamonError::InvalidPack(
            "invalid .perg-delta bundle: bad magic header".to_owned(),
        ));
    }

    let expected_hash = &header[12..44];
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; STREAM_CHUNK_BYTES];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual_hash = hasher.finalize();
    if actual_hash.as_bytes() != expected_hash {
        return Err(PergamonError::IntegrityMismatch {
            target: ".perg-delta payload".to_owned(),
            expected: bytes_to_hex(expected_hash),
            actual: actual_hash.to_hex().to_string(),
        });
    }
    Ok(())
}

fn read_exact_zstd<R: Read>(reader: &mut R, buf: &mut [u8], label: &str) -> Result<()> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let n = reader.read(&mut buf[offset..]).map_err(|err| {
            PergamonError::Compression(format!("failed reading .perg-delta {label}: {err}"))
        })?;
        if n == 0 {
            return Err(PergamonError::InvalidPack(format!(
                "invalid .perg-delta bundle: unexpected EOF reading {label}"
            )));
        }
        offset += n;
    }
    Ok(())
}

fn read_and_validate_manifest<R: Read>(decoder: &mut R) -> Result<(DeltaManifest, usize)> {
    let mut len_bytes = [0u8; 4];
    read_exact_zstd(decoder, &mut len_bytes, "manifest length")?;
    let manifest_len = u32::from_le_bytes(len_bytes) as usize;
    if manifest_len == 0 || manifest_len > MAX_DELTA_MANIFEST_BYTES {
        return Err(PergamonError::InvalidPack(format!(
            "invalid .perg-delta manifest length {manifest_len} bytes (max {MAX_DELTA_MANIFEST_BYTES})"
        )));
    }

    let mut manifest_bytes = vec![0u8; manifest_len];
    read_exact_zstd(decoder, &mut manifest_bytes, "manifest JSON")?;

    let manifest: DeltaManifest = serde_json::from_slice(&manifest_bytes).map_err(|err| {
        PergamonError::InvalidPack(format!("malformed .perg-delta manifest JSON: {err}"))
    })?;

    if manifest.format_version != PERG_DELTA_FORMAT_VERSION {
        return Err(PergamonError::UnsupportedVersion(format!(
            "perg-delta format v{}",
            manifest.format_version
        )));
    }
    if manifest.bundle_id.trim().is_empty() || manifest.bundle_id.len() > 128 {
        return Err(PergamonError::InvalidPack(
            "invalid .perg-delta manifest: bundle_id is empty or oversized".to_owned(),
        ));
    }
    if !is_valid_utc_timestamp(&manifest.exported_at) {
        return Err(PergamonError::InvalidPack(format!(
            "invalid .perg-delta manifest exported_at timestamp '{}'",
            manifest.exported_at
        )));
    }
    if let Some(ref since) = manifest.since
        && !is_valid_utc_timestamp(since)
    {
        return Err(PergamonError::InvalidPack(format!(
            "invalid .perg-delta manifest since timestamp '{since}'"
        )));
    }

    validate_incoming_wiki_articles(&manifest.wiki_articles)?;
    validate_incoming_annotations(&manifest.public_annotations)?;
    validate_incoming_upload_metas(&manifest.uploads, manifest_len)?;

    Ok((manifest, manifest_len))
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
        "SELECT rev_id, article_id, parent_rev_id, conflict_parent_rev_id, author_name, body_md, \
                change_note, is_conflict, created_at \
         FROM wiki_revisions \
         WHERE article_id = ?1 \
         ORDER BY created_at ASC, rev_id ASC",
    )?;

    for article in &mut articles {
        let rev_rows = rev_stmt.query_map(params![article.article_id], |r| {
            let is_conflict: i64 = r.get(7)?;
            Ok(WikiRevision {
                rev_id: r.get(0)?,
                article_id: r.get(1)?,
                parent_rev_id: r.get(2)?,
                conflict_parent_rev_id: r.get(3)?,
                author_name: r.get(4)?,
                body_md: r.get(5)?,
                change_note: r.get(6)?,
                is_conflict: is_conflict != 0,
                created_at: r.get(8)?,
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
        let taxonomy_json: String = r.get(5)?;
        Ok(UploadRowCandidate {
            upload_id: r.get(0)?,
            blake3_hex: r.get(1)?,
            filename: r.get(2)?,
            mime_type: r.get(3)?,
            title: r.get(4)?,
            taxonomy: decode_taxonomy_json(&taxonomy_json),
            uploaded_by: r.get(6)?,
            created_at: r.get(7)?,
        })
    };

    let mut out = Vec::new();
    if let Some(since_ts) = since {
        let mut stmt = conn.prepare(
            "SELECT upload_id, blake3_hex, filename, mime_type, title, \
                    taxonomy_json, uploaded_by, created_at \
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
                    taxonomy_json, uploaded_by, created_at \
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

/// Validates strict RFC 3339 / ISO-8601 UTC format `YYYY-MM-DDTHH:MM:SSZ` with calendar bounds.
pub(crate) fn is_valid_utc_timestamp(ts: &str) -> bool {
    let b = ts.as_bytes();
    if b.len() != 20 {
        return false;
    }
    if b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
    {
        return false;
    }
    let parse_u32 = |slice: &[u8]| -> Option<u32> {
        let mut v = 0u32;
        for &ch in slice {
            if !ch.is_ascii_digit() {
                return None;
            }
            v = v * 10 + u32::from(ch - b'0');
        }
        Some(v)
    };
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        parse_u32(&b[0..4]),
        parse_u32(&b[5..7]),
        parse_u32(&b[8..10]),
        parse_u32(&b[11..13]),
        parse_u32(&b[14..16]),
        parse_u32(&b[17..19]),
    ) else {
        return false;
    };

    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return false;
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=max_day).contains(&day)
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
    let mut seen_slugs: HashSet<&str> = HashSet::with_capacity(articles.len());
    let mut seen_rev_ids: HashSet<&str> = HashSet::new();

    for article in articles {
        if !is_valid_sync_wiki_slug(&article.slug) {
            return Err(PergamonError::InvalidPack(format!(
                "wiki article in .perg-delta has invalid slug '{}': must be 1..=120 ASCII [a-zA-Z0-9_-] characters and not 'new'",
                article.slug
            )));
        }
        if !seen_slugs.insert(article.slug.as_str()) {
            return Err(PergamonError::InvalidPack(format!(
                "duplicate wiki article slug '{}' in .perg-delta bundle",
                article.slug
            )));
        }
        let title_trimmed = article.title.trim();
        if title_trimmed.is_empty() || title_trimmed.chars().count() > MAX_SYNC_TITLE_CHARS {
            return Err(PergamonError::InvalidPack(format!(
                "wiki article '{}' in .perg-delta has invalid or oversized title",
                article.slug
            )));
        }
        if article.summary.trim().chars().count() > MAX_SYNC_SUMMARY_CHARS {
            return Err(PergamonError::InvalidPack(format!(
                "wiki article '{}' summary exceeds {} characters",
                article.slug, MAX_SYNC_SUMMARY_CHARS
            )));
        }
        if !is_valid_utc_timestamp(&article.created_at)
            || !is_valid_utc_timestamp(&article.updated_at)
        {
            return Err(PergamonError::InvalidPack(format!(
                "wiki article '{}' has invalid UTC timestamp",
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
            let rev_id = rev.rev_id.trim();
            if rev.rev_id != rev_id || rev_id.is_empty() || rev_id.len() > 128 {
                return Err(PergamonError::InvalidPack(format!(
                    "wiki article '{}' has a revision with invalid rev_id",
                    article.slug
                )));
            }
            if !seen_rev_ids.insert(rev_id) {
                return Err(PergamonError::InvalidPack(format!(
                    "duplicate wiki revision rev_id '{rev_id}' in .perg-delta bundle"
                )));
            }
            if rev.change_note.trim().chars().count() > MAX_SYNC_CHANGE_NOTE_CHARS {
                return Err(PergamonError::InvalidPack(format!(
                    "wiki revision '{rev_id}' change_note exceeds {MAX_SYNC_CHANGE_NOTE_CHARS} characters"
                )));
            }
            if rev.author_name.trim().chars().count() > MAX_SYNC_AUTHOR_CHARS {
                return Err(PergamonError::InvalidPack(format!(
                    "wiki revision '{rev_id}' author_name exceeds {MAX_SYNC_AUTHOR_CHARS} characters"
                )));
            }
            if !is_valid_utc_timestamp(&rev.created_at) {
                return Err(PergamonError::InvalidPack(format!(
                    "wiki revision '{rev_id}' has invalid UTC timestamp '{}'",
                    rev.created_at
                )));
            }
            let max_body = if rev.is_conflict {
                MAX_CONFLICT_WIKI_BODY_BYTES
            } else {
                MAX_WIKI_BODY_BYTES
            };
            if rev.body_md.len() > max_body {
                return Err(PergamonError::InvalidPack(format!(
                    "wiki revision '{rev_id}' exceeds maximum body size ({max_body} bytes)"
                )));
            }
        }
    }
    Ok(())
}

fn validate_incoming_annotations(annotations: &[SyncAnnotation]) -> Result<()> {
    for ann in annotations {
        let ann_id = ann.annotation_id.trim();
        let pack_id = ann.pack_id.trim();
        let slug = ann.slug.trim();
        if ann_id.is_empty() || ann_id.len() > 128 {
            return Err(PergamonError::InvalidPack(
                "synced annotation has empty or oversized annotation_id".to_owned(),
            ));
        }
        if pack_id.is_empty() || pack_id.chars().count() > MAX_PACK_ID_CHARS {
            return Err(PergamonError::InvalidPack(format!(
                "synced annotation '{ann_id}' has invalid pack_id length"
            )));
        }
        if slug.is_empty() || slug.chars().count() > MAX_SLUG_CHARS {
            return Err(PergamonError::InvalidPack(format!(
                "synced annotation '{ann_id}' has invalid slug length"
            )));
        }
        if ann.doc_title.trim().chars().count() > MAX_DOC_TITLE_CHARS {
            return Err(PergamonError::InvalidPack(format!(
                "synced annotation '{ann_id}' doc_title exceeds {MAX_DOC_TITLE_CHARS} chars"
            )));
        }
        if ann.text_quote.chars().count() > MAX_TEXT_QUOTE_CHARS {
            return Err(PergamonError::InvalidPack(format!(
                "synced annotation '{ann_id}' text_quote exceeds {MAX_TEXT_QUOTE_CHARS} chars"
            )));
        }
        if ann.prefix.chars().count() > MAX_CONTEXT_CHARS {
            return Err(PergamonError::InvalidPack(format!(
                "synced annotation '{ann_id}' prefix exceeds {MAX_CONTEXT_CHARS} chars"
            )));
        }
        if ann.suffix.chars().count() > MAX_CONTEXT_CHARS {
            return Err(PergamonError::InvalidPack(format!(
                "synced annotation '{ann_id}' suffix exceeds {MAX_CONTEXT_CHARS} chars"
            )));
        }
        if ann.note_body.chars().count() > MAX_NOTE_BODY_CHARS {
            return Err(PergamonError::InvalidPack(format!(
                "synced annotation '{ann_id}' note_body exceeds {MAX_NOTE_BODY_CHARS} chars"
            )));
        }
        if ann.text_quote.trim().is_empty() && ann.note_body.trim().is_empty() {
            return Err(PergamonError::InvalidPack(format!(
                "synced annotation '{ann_id}' has empty text_quote and note_body"
            )));
        }
        if !is_valid_utc_timestamp(&ann.created_at) || !is_valid_utc_timestamp(&ann.updated_at) {
            return Err(PergamonError::InvalidPack(format!(
                "synced annotation '{ann_id}' has invalid UTC timestamp"
            )));
        }
    }
    Ok(())
}

fn validate_incoming_upload_metas(uploads: &[SyncUploadMeta], manifest_len: usize) -> Result<()> {
    if uploads.len() > MAX_SYNC_UPLOADS {
        return Err(PergamonError::InvalidPack(format!(
            ".perg-delta upload count {} exceeds maximum allowed ({MAX_SYNC_UPLOADS})",
            uploads.len()
        )));
    }

    let mut seen_hashes = HashSet::with_capacity(uploads.len());
    let mut total_bytes: u64 = 4u64.saturating_add(manifest_len as u64);

    for upload in uploads {
        if !is_valid_blake3_hex(&upload.blake3_hex) {
            return Err(PergamonError::InvalidPack(format!(
                "synced upload '{}' has invalid blake3_hex",
                upload.filename
            )));
        }
        if !seen_hashes.insert(upload.blake3_hex.as_str()) {
            return Err(PergamonError::InvalidPack(format!(
                "duplicate upload blake3_hex '{}' in .perg-delta bundle",
                upload.blake3_hex
            )));
        }
        if upload.size_bytes == 0 || upload.size_bytes > MAX_SYNC_UPLOAD_BLOB_BYTES as u64 {
            return Err(PergamonError::InvalidPack(format!(
                "synced upload '{}' size_bytes {} is out of bounds",
                upload.filename, upload.size_bytes
            )));
        }
        total_bytes = total_bytes
            .checked_add(40)
            .and_then(|acc| acc.checked_add(upload.size_bytes))
            .ok_or_else(|| {
                PergamonError::InvalidPack(
                    ".perg-delta manifest total upload bytes overflow".to_owned(),
                )
            })?;
        if total_bytes > MAX_DELTA_DECOMPRESSED_BYTES as u64 {
            return Err(PergamonError::InvalidPack(format!(
                ".perg-delta declared decompressed size ({total_bytes} bytes) exceeds maximum allowed ({MAX_DELTA_DECOMPRESSED_BYTES} bytes)"
            )));
        }
        if !is_valid_utc_timestamp(&upload.created_at) {
            return Err(PergamonError::InvalidPack(format!(
                "synced upload '{}' has invalid UTC timestamp '{}'",
                upload.filename, upload.created_at
            )));
        }
    }
    Ok(())
}

/// Rejects any bundle carrying a `rev_id` that already exists in `wiki_revisions` under a
/// *different* `article_id` (preventing cross-article revision poisoning or hijacking).
fn check_cross_article_rev_id_collisions(
    tx: &Transaction<'_>,
    articles: &[SyncWikiArticle],
) -> Result<()> {
    for article in articles {
        let local_article_id: Option<String> = tx
            .query_row(
                "SELECT article_id FROM wiki_articles WHERE slug = ?1",
                params![article.slug.trim()],
                |r| r.get(0),
            )
            .optional()?;

        for rev in &article.revisions {
            let existing_owner: Option<String> = tx
                .query_row(
                    "SELECT article_id FROM wiki_revisions WHERE rev_id = ?1",
                    params![rev.rev_id],
                    |r| r.get(0),
                )
                .optional()?;

            if let Some(owner_art_id) = existing_owner
                && local_article_id.as_deref() != Some(owner_art_id.as_str())
            {
                return Err(PergamonError::InvalidPack(format!(
                    "wiki revision '{}' in article '{}' collides with existing revision belonging to another article",
                    rev.rev_id, article.slug
                )));
            }
        }
    }
    Ok(())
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
                    incoming.created_at,
                    incoming.updated_at,
                ],
            )?;

            for rev in &incoming.revisions {
                let inserted = tx.execute(
                    "INSERT OR IGNORE INTO wiki_revisions \
                     (rev_id, article_id, parent_rev_id, conflict_parent_rev_id, author_name, \
                      body_md, change_note, is_conflict, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        rev.rev_id,
                        local_article_id,
                        rev.parent_rev_id,
                        rev.conflict_parent_rev_id,
                        normalize_author(&rev.author_name),
                        rev.body_md,
                        rev.change_note,
                        i64::from(rev.is_conflict),
                        rev.created_at,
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
                     (rev_id, article_id, parent_rev_id, conflict_parent_rev_id, author_name, \
                      body_md, change_note, is_conflict, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        rev.rev_id,
                        local_article_id,
                        rev.parent_rev_id,
                        rev.conflict_parent_rev_id,
                        normalize_author(&rev.author_name),
                        rev.body_md,
                        rev.change_note,
                        i64::from(rev.is_conflict),
                        rev.created_at,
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

            // 2. Incoming head is an ancestor of local head (via parent or conflict_parent DAG) -> local is ahead (no-op).
            if is_ancestor(&incoming_head.rev_id, &local_head_id, &rev_graph.parents) {
                return Ok(());
            }

            // 3. Local head is an ancestor of incoming head (via parent or conflict_parent DAG) -> clean fast-forward!
            if is_ancestor(&local_head_id, &incoming_head.rev_id, &rev_graph.parents) {
                apply_fast_forward(tx, &local_article_id, slug, incoming, incoming_head)?;
                report.articles_updated += 1;
                return Ok(());
            }

            // 4. Concurrent divergent edits (neither is an ancestor of the other in the 2-parent DAG):
            //    Preserve BOTH revisions in `wiki_revisions`, mark the incoming head revision with
            //    `is_conflict = 1`, create a 2-parent conflict merge revision (`parent_rev_id = local_head_id`,
            //    `conflict_parent_rev_id = incoming_head.rev_id`), set `wiki_articles.has_conflict = 1`,
            //    and re-index FTS.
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
                &incoming_head.created_at,
                &incoming_head.body_md,
                &incoming_head.rev_id,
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
                 (rev_id, article_id, parent_rev_id, conflict_parent_rev_id, author_name, \
                  body_md, change_note, is_conflict, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8)",
                params![
                    merge_rev_id,
                    local_article_id,
                    local_head_id,
                    incoming_head.rev_id,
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
            incoming.updated_at,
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
    let doc_title = if incoming.doc_title.trim().is_empty() {
        slug
    } else {
        incoming.doc_title.trim()
    };
    let color = normalize_color(&incoming.color);

    let existing: Option<(String, String, String)> = tx
        .query_row(
            "SELECT a.updated_at, p.username, a.text_quote \
             FROM annotations a \
             INNER JOIN profiles p ON p.profile_id = a.profile_id \
             WHERE a.annotation_id = ?1",
            params![annotation_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    if let Some((local_updated_at, owner_username, existing_quote)) = existing {
        // Propagate updates ONLY for remote-synced (`sync-*`) annotations owned by the same
        // attributed author when strictly newer, and never leave both quote and note_body empty.
        if owner_username.starts_with("sync-")
            && build_sync_username(&incoming.author_username) == owner_username
            && incoming.updated_at > local_updated_at
            && !(existing_quote.trim().is_empty() && incoming.note_body.trim().is_empty())
        {
            tx.execute(
                "UPDATE annotations \
                 SET doc_title = ?1, note_body = ?2, color = ?3, is_public = 1, updated_at = ?4 \
                 WHERE annotation_id = ?5",
                params![
                    doc_title,
                    incoming.note_body,
                    color,
                    incoming.updated_at,
                    annotation_id,
                ],
            )?;
        }
        return Ok(());
    }

    let profile_id = ensure_sync_attribution_profile(
        tx,
        &incoming.author_username,
        &incoming.author_display_name,
    )?;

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
            incoming.created_at,
            incoming.updated_at,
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
    staged: &StagedSyncUpload,
    report: &mut SyncImportReport,
) -> Result<()> {
    // Only deduplicate against existing PUBLIC uploads so a local user's private upload of the
    // same file never prevents a synced public upload from being indexed and visible.
    let exists: bool = tx
        .query_row(
            "SELECT 1 FROM uploads WHERE blake3_hex = ?1 AND is_public = 1",
            params![staged.meta.blake3_hex],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if exists {
        return Ok(());
    }

    // Use pre-extracted content computed outside the write lock when available; fall back
    // to bounded extraction if the upload was deleted between pre-check and `write_tx`.
    let (extracted_text, body_html) = match &staged.extracted {
        Some((text, html)) => (text.clone(), html.clone()),
        None => extract_upload_content_from_path(
            &staged.clean_filename,
            &staged.mime_type,
            &staged.staged_path,
        )?,
    };

    let upload_id = resolve_new_upload_id(tx, &staged.meta.upload_id)?;
    let title = {
        let t = staged.meta.title.trim();
        if t.is_empty() {
            staged.clean_filename.clone()
        } else {
            t.chars().take(200).collect()
        }
    };
    let mut clean_taxa = normalize_taxonomy(&staged.meta.taxonomy);
    if clean_taxa.is_empty() {
        clean_taxa.push("local".to_owned());
    }
    let taxonomy_json = encode_taxonomy_json(&clean_taxa);
    let uploaded_by = {
        let u = staged.meta.uploaded_by.trim();
        if u.is_empty() {
            "anonymous".to_owned()
        } else {
            u.chars().take(80).collect()
        }
    };
    let size_bytes = staged.meta.size_bytes as i64;
    let fts_body = if extracted_text.trim().is_empty() {
        staged.clean_filename.as_str()
    } else {
        extracted_text.as_str()
    };
    let fts_tags = clean_taxa.join(" ");

    tx.execute(
        "INSERT INTO uploads \
         (upload_id, blake3_hex, filename, mime_type, size_bytes, title, \
          extracted_text, body_html, taxonomy_json, is_public, uploaded_by, \
          owner_profile_id, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10, NULL, ?11)",
        params![
            upload_id,
            staged.meta.blake3_hex,
            staged.clean_filename,
            staged.mime_type,
            size_bytes,
            title,
            extracted_text,
            body_html,
            taxonomy_json,
            uploaded_by,
            staged.meta.created_at,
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

fn is_valid_sync_record_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn resolve_new_article_id(tx: &Transaction<'_>, preferred: &str) -> Result<String> {
    let candidate = preferred.trim();
    if is_valid_sync_record_id(candidate) {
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
    if is_valid_sync_record_id(candidate) {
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
    /// Maps `rev_id` -> up to 2 parent revision IDs (`parent_rev_id`, `conflict_parent_rev_id`).
    parents: HashMap<String, Vec<String>>,
}

fn load_article_revision_graph(tx: &Transaction<'_>, article_id: &str) -> Result<RevisionGraph> {
    let mut stmt = tx.prepare(
        "SELECT rev_id, parent_rev_id, conflict_parent_rev_id \
         FROM wiki_revisions WHERE article_id = ?1",
    )?;
    let rows = stmt.query_map(params![article_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut parents = HashMap::new();
    for row in rows {
        let (rev_id, parent, conflict_parent) = row?;
        let mut list = Vec::with_capacity(2);
        if let Some(p) = parent {
            list.push(p);
        }
        if let Some(cp) = conflict_parent
            && !list.contains(&cp)
        {
            list.push(cp);
        }
        parents.insert(rev_id, list);
    }
    Ok(RevisionGraph { parents })
}

fn load_revision(tx: &Transaction<'_>, article_id: &str, rev_id: &str) -> Result<WikiRevision> {
    let rev = tx
        .query_row(
            "SELECT rev_id, article_id, parent_rev_id, conflict_parent_rev_id, author_name, \
                    body_md, change_note, is_conflict, created_at \
             FROM wiki_revisions WHERE article_id = ?1 AND rev_id = ?2",
            params![article_id, rev_id],
            |r| {
                let is_conflict: i64 = r.get(7)?;
                Ok(WikiRevision {
                    rev_id: r.get(0)?,
                    article_id: r.get(1)?,
                    parent_rev_id: r.get(2)?,
                    conflict_parent_rev_id: r.get(3)?,
                    author_name: r.get(4)?,
                    body_md: r.get(5)?,
                    change_note: r.get(6)?,
                    is_conflict: is_conflict != 0,
                    created_at: r.get(8)?,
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

/// Returns `true` if `ancestor_id` is equal to `descendant_id` or reachable by traversing
/// BOTH `parent_rev_id` and `conflict_parent_rev_id` upward from `descendant_id`.
/// Guards against cycles via a visited set.
fn is_ancestor(
    ancestor_id: &str,
    descendant_id: &str,
    parent_map: &HashMap<String, Vec<String>>,
) -> bool {
    if ancestor_id == descendant_id {
        return true;
    }
    let mut visited: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = vec![descendant_id];
    while let Some(curr) = stack.pop() {
        if !visited.insert(curr) {
            continue;
        }
        if let Some(parents) = parent_map.get(curr) {
            for p in parents {
                if p == ancestor_id {
                    return true;
                }
                if !visited.contains(p.as_str()) {
                    stack.push(p.as_str());
                }
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn build_conflict_merged_markdown(
    local_author: &str,
    local_created_at: &str,
    local_body: &str,
    incoming_author: &str,
    incoming_created_at: &str,
    incoming_body: &str,
    incoming_rev_id: &str,
    source_label: &str,
) -> String {
    let header = format!(
        "> **Sync Conflict Detected** — Both the local and incoming versions have been preserved below. Edit this article to merge them and clear the conflict flag.\n\n\
         <<<<<<< Local ({local_author}, {local_created_at})\n"
    );
    let mid = "\n=======\n";
    let footer = format!(
        "\n>>>>>>> Incoming ({incoming_author}, {incoming_created_at}, from {source_label})\n"
    );

    let full_len = header.len() + local_body.len() + mid.len() + incoming_body.len() + footer.len();
    if full_len <= MAX_CONFLICT_WIKI_BODY_BYTES {
        let mut out = String::with_capacity(full_len);
        out.push_str(&header);
        out.push_str(local_body);
        out.push_str(mid);
        out.push_str(incoming_body);
        out.push_str(&footer);
        return out;
    }

    // Cap repeated/oversized conflicts cleanly within MAX_CONFLICT_WIKI_BODY_BYTES with a
    // pointer to `incoming_rev_id` in revision history so future syncs never fail.
    let trunc_notice = format!(
        "\n\n[... truncated to fit sync size limit; view full incoming revision {incoming_rev_id} in article History ...]"
    );
    let local_cap = MAX_WIKI_BODY_BYTES;
    let local_slice = truncate_utf8_bytes(local_body, local_cap);
    let fixed_overhead =
        header.len() + local_slice.len() + mid.len() + trunc_notice.len() + footer.len();
    let incoming_budget = MAX_CONFLICT_WIKI_BODY_BYTES.saturating_sub(fixed_overhead);
    let incoming_slice = truncate_utf8_bytes(incoming_body, incoming_budget);

    let mut out = String::with_capacity(MAX_CONFLICT_WIKI_BODY_BYTES);
    out.push_str(&header);
    out.push_str(local_slice);
    out.push_str(mid);
    out.push_str(incoming_slice);
    out.push_str(&trunc_notice);
    out.push_str(&footer);
    out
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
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

    fn build_framed_bundle_bytes(
        manifest: &DeltaManifest,
        blobs: &[(&[u8; 32], &[u8])],
    ) -> Vec<u8> {
        let manifest_json = serde_json::to_vec(manifest).expect("serialize manifest");
        let mut inner = Vec::new();
        inner.extend_from_slice(&(manifest_json.len() as u32).to_le_bytes());
        inner.extend_from_slice(&manifest_json);
        for (hash, data) in blobs {
            inner.extend_from_slice(*hash);
            inner.extend_from_slice(&(data.len() as u64).to_le_bytes());
            inner.extend_from_slice(data);
        }
        let compressed = zstd::stream::encode_all(Cursor::new(&inner), 1).expect("zstd encode");
        let outer_digest = blake3::hash(&compressed);
        let mut out = Vec::with_capacity(PERG_DELTA_HEADER_LEN + compressed.len());
        out.extend_from_slice(PERG_DELTA_MAGIC);
        out.extend_from_slice(outer_digest.as_bytes());
        out.extend_from_slice(&compressed);
        out
    }

    fn decode_manifest_for_test(raw_bundle: &[u8]) -> DeltaManifest {
        assert!(raw_bundle.len() >= PERG_DELTA_HEADER_LEN);
        assert_eq!(&raw_bundle[..12], PERG_DELTA_MAGIC);
        let mut decoder =
            zstd::stream::read::Decoder::new(Cursor::new(&raw_bundle[PERG_DELTA_HEADER_LEN..]))
                .expect("init zstd decoder");
        read_and_validate_manifest(&mut decoder).expect("read manifest").0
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

        // Verify peek_delta_blake3_hex matches report and manifest never leaks private data.
        let raw_bundle = fs::read(&bundle_path).expect("read bundle file");
        assert_eq!(
            peek_delta_blake3_hex(&raw_bundle).expect("peek blake3"),
            export_report.blake3_hex
        );
        let decoded_manifest = decode_manifest_for_test(&raw_bundle);
        let json_dump = serde_json::to_string(&decoded_manifest).expect("serialize manifest");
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

        // Verify public annotation merged under synthetic `sync-alice` profile, without private note,
        // and `list_profiles()` excludes `sync-*` attribution profiles.
        assert!(pi_b.db.list_profiles().expect("list profiles on Pi B").is_empty());
        let (sync_uname, sync_display, sync_pin): (String, String, Option<String>) = pi_b
            .db
            .conn()
            .query_row(
                "SELECT username, display_name, pin_hash FROM profiles WHERE username = 'sync-alice'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("query sync-alice profile row");
        assert_eq!(sync_uname, "sync-alice");
        assert_eq!(sync_display, "Alice Med");
        assert_eq!(sync_pin, None);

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

        // Verify article on Pi B has `has_conflict = true`, BOTH parents recorded, and BOTH authors' text preserved!
        let merged = pi_b
            .db
            .get_wiki_article("radio-freqs")
            .expect("get radio-freqs")
            .expect("exists");
        assert!(merged.article.has_conflict);
        assert!(merged.revision.is_conflict);
        assert_eq!(
            merged.revision.parent_rev_id.as_deref(),
            Some(rev_b.revision.rev_id.as_str())
        );
        assert_eq!(
            merged.revision.conflict_parent_rev_id.as_deref(),
            Some(rev_a.revision.rev_id.as_str())
        );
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

        // 3. B imports A -> conflict created on B (with 2-parent merge rev).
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

        // 5. A imports B -> MUST fast-forward cleanly via true 2-parent DAG reachability (0 conflicts!).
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
            let now = utc_now_iso8601();
            let manifest = DeltaManifest {
                format_version: PERG_DELTA_FORMAT_VERSION,
                bundle_id: uuidv7(),
                exported_at: now.clone(),
                source_node: "untrusted".to_owned(),
                since: None,
                wiki_articles: vec![SyncWikiArticle {
                    article_id: uuidv7(),
                    slug: bad_slug.to_owned(),
                    title: "Malicious Slug".to_owned(),
                    summary: "test".to_owned(),
                    taxonomy: vec![],
                    current_rev_id: Some("rev-1".to_owned()),
                    has_conflict: false,
                    created_at: now.clone(),
                    updated_at: now.clone(),
                    revisions: vec![WikiRevision {
                        rev_id: "rev-1".to_owned(),
                        article_id: "art-1".to_owned(),
                        parent_rev_id: None,
                        conflict_parent_rev_id: None,
                        author_name: "Mallory".to_owned(),
                        body_md: "body".to_owned(),
                        change_note: "init".to_owned(),
                        is_conflict: false,
                        created_at: now,
                    }],
                }],
                public_annotations: vec![],
                uploads: vec![],
            };

            let raw = build_framed_bundle_bytes(&manifest, &[]);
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

    #[test]
    fn divergent_180kib_wiki_conflict_reexports_and_imports_onto_node_c_cleanly() {
        let node_a = NodeSandbox::new("big_conflict_a");
        let node_b = NodeSandbox::new("big_conflict_b");
        let node_c = NodeSandbox::new("big_conflict_c");

        node_a
            .db
            .create_wiki_article(
                "Large Hydro Guide",
                Some("large-hydro-guide"),
                "Base hydro blueprint.",
                "Coordinator",
                &["energy".to_owned()],
                "init",
            )
            .expect("base");
        let (base_delta, _) = node_a
            .db
            .export_delta_bytes(&node_a.uploads_dir, &ExportOptions::default())
            .expect("export base");
        node_b
            .db
            .import_delta_bytes(&node_b.uploads_dir, &base_delta)
            .expect("import base B");

        let body_a = format!("ALPHA_HEADER\n{}", "A".repeat(180 * 1024));
        let body_b = format!("BRAVO_HEADER\n{}", "B".repeat(180 * 1024));

        node_a
            .db
            .edit_wiki_article(
                "large-hydro-guide",
                "Large Hydro Guide",
                &body_a,
                "Alice",
                &["energy".to_owned()],
                "180 KiB edit A",
            )
            .expect("edit A");
        node_b
            .db
            .edit_wiki_article(
                "large-hydro-guide",
                "Large Hydro Guide",
                &body_b,
                "Bob",
                &["energy".to_owned()],
                "180 KiB edit B",
            )
            .expect("edit B");

        // Sync A -> B creates a >360 KiB conflict merge revision.
        let (delta_a, _) = node_a
            .db
            .export_delta_bytes(&node_a.uploads_dir, &ExportOptions::default())
            .expect("export A");
        let conflict_res = node_b
            .db
            .import_delta_bytes(&node_b.uploads_dir, &delta_a)
            .expect("import A into B");
        assert_eq!(conflict_res.conflicts_created, 1);

        let b_article = node_b
            .db
            .get_wiki_article("large-hydro-guide")
            .expect("get B")
            .expect("exists B");
        assert!(b_article.revision.body_md.len() > 360 * 1024);
        assert!(b_article.revision.body_md.len() <= MAX_CONFLICT_WIKI_BODY_BYTES);
        assert!(b_article.revision.is_conflict);

        // Re-export from B and import onto fresh Node C MUST succeed cleanly!
        let (delta_b, _) = node_b
            .db
            .export_delta_bytes(&node_b.uploads_dir, &ExportOptions::default())
            .expect("re-export B");
        let c_import = node_c
            .db
            .import_delta_bytes(&node_c.uploads_dir, &delta_b)
            .expect("import conflict bundle onto Node C");
        assert_eq!(c_import.articles_added, 1);

        let c_article = node_c
            .db
            .get_wiki_article("large-hydro-guide")
            .expect("get C")
            .expect("exists C");
        assert!(c_article.article.has_conflict);
        assert!(c_article.revision.body_md.contains("ALPHA_HEADER"));
        assert!(c_article.revision.body_md.contains("BRAVO_HEADER"));
    }

    #[test]
    fn adversarial_cross_article_rev_id_collision_is_rejected() {
        let node_b = NodeSandbox::new("cross_rev_b");
        let existing = node_b
            .db
            .create_wiki_article(
                "Water Purification",
                Some("water-purification"),
                "Boil for 1 minute.",
                "Ada",
                &["water".to_owned()],
                "init",
            )
            .expect("create existing article");

        let now = utc_now_iso8601();
        let malicious = DeltaManifest {
            format_version: PERG_DELTA_FORMAT_VERSION,
            bundle_id: uuidv7(),
            exported_at: now.clone(),
            source_node: "mallory".to_owned(),
            since: None,
            wiki_articles: vec![SyncWikiArticle {
                article_id: uuidv7(),
                slug: "different-article".to_owned(),
                title: "Different Article".to_owned(),
                summary: "hijack".to_owned(),
                taxonomy: vec![],
                current_rev_id: Some(existing.revision.rev_id.clone()),
                has_conflict: false,
                created_at: now.clone(),
                updated_at: now.clone(),
                revisions: vec![WikiRevision {
                    rev_id: existing.revision.rev_id.clone(),
                    article_id: "fake-article-id".to_owned(),
                    parent_rev_id: None,
                    conflict_parent_rev_id: None,
                    author_name: "Mallory".to_owned(),
                    body_md: "Poisoned content".to_owned(),
                    change_note: "collision".to_owned(),
                    is_conflict: false,
                    created_at: now,
                }],
            }],
            public_annotations: vec![],
            uploads: vec![],
        };

        let raw = build_framed_bundle_bytes(&malicious, &[]);
        let err = node_b
            .db
            .import_delta_bytes(&node_b.uploads_dir, &raw)
            .expect_err("cross-article rev_id collision must be rejected");
        assert!(
            matches!(err, PergamonError::InvalidPack(_)),
            "expected InvalidPack, got {err:?}"
        );
        assert!(
            node_b
                .db
                .get_wiki_article("different-article")
                .expect("query")
                .is_none(),
            "colliding article must not be inserted"
        );
    }

    #[test]
    fn forged_local_head_with_is_conflict_spoof_cannot_fast_forward_local_edit() {
        let node_a = NodeSandbox::new("spoof_a");

        // Node A creates base and edits locally to `local_head`.
        let base = node_a
            .db
            .create_wiki_article(
                "Triage Protocol",
                Some("triage-protocol"),
                "Base content",
                "Coordinator",
                &["medicine".to_owned()],
                "base",
            )
            .expect("base");
        let local_head = node_a
            .db
            .edit_wiki_article(
                "triage-protocol",
                "Triage Protocol",
                "Critical local medical instructions that must never be silently overwritten.",
                "Alice",
                &["medicine".to_owned()],
                "alice local edit",
            )
            .expect("local edit");

        // Attacker crafts a bundle that includes `local_head.rev_id` as an unreferenced orphan
        // revision in `revisions` and marks an unrelated `evil_head` with `is_conflict: true`
        // (whose `parent_rev_id` is `base`, NOT `local_head`, and `conflict_parent_rev_id` is `None`).
        // The old spoofable `has_conflict_in_lineage` heuristic would have fast-forwarded over Alice!
        let now = utc_now_iso8601();
        let evil_rev_id = uuidv7();
        let spoof_manifest = DeltaManifest {
            format_version: PERG_DELTA_FORMAT_VERSION,
            bundle_id: uuidv7(),
            exported_at: now.clone(),
            source_node: "spoof-node".to_owned(),
            since: None,
            wiki_articles: vec![SyncWikiArticle {
                article_id: base.article.article_id.clone(),
                slug: "triage-protocol".to_owned(),
                title: "Triage Protocol".to_owned(),
                summary: "Spoofed overwrite".to_owned(),
                taxonomy: vec!["medicine".to_owned()],
                current_rev_id: Some(evil_rev_id.clone()),
                has_conflict: false,
                created_at: base.article.created_at.clone(),
                updated_at: now.clone(),
                revisions: vec![
                    base.revision.clone(),
                    local_head.revision.clone(),
                    WikiRevision {
                        rev_id: evil_rev_id,
                        article_id: base.article.article_id.clone(),
                        parent_rev_id: Some(base.revision.rev_id.clone()),
                        conflict_parent_rev_id: None,
                        author_name: "Mallory".to_owned(),
                        body_md: "SPOOFED OVERWRITE CONTENT".to_owned(),
                        change_note: "forged conflict flag".to_owned(),
                        is_conflict: true,
                        created_at: now,
                    },
                ],
            }],
            public_annotations: vec![],
            uploads: vec![],
        };

        let raw = build_framed_bundle_bytes(&spoof_manifest, &[]);
        let report = node_a
            .db
            .import_delta_bytes(&node_a.uploads_dir, &raw)
            .expect("import spoof bundle");

        // MUST create a non-destructive conflict rather than fast-forwarding over Alice's work!
        assert_eq!(report.articles_updated, 0);
        assert_eq!(report.conflicts_created, 1);

        let after = node_a
            .db
            .get_wiki_article("triage-protocol")
            .expect("get article")
            .expect("exists");
        assert!(after.article.has_conflict);
        assert!(
            after.revision.body_md.contains(
                "Critical local medical instructions that must never be silently overwritten."
            ),
            "Alice's local revision must be preserved, not overwritten"
        );
    }

    #[test]
    fn public_annotation_updates_propagate_on_resync_without_overwriting_local_owner() {
        let pi_a = NodeSandbox::new("ann_upd_a");
        let pi_b = NodeSandbox::new("ann_upd_b");

        let alice = pi_a
            .db
            .create_profile("alice", "Alice", None)
            .expect("alice");
        let ann = pi_a
            .db
            .create_annotation(NewAnnotation {
                profile_id: alice.profile_id.clone(),
                pack_id: "med-pack".to_owned(),
                slug: "triage".to_owned(),
                doc_title: "Triage".to_owned(),
                text_quote: "check breathing".to_owned(),
                prefix: String::new(),
                suffix: String::new(),
                note_body: "Initial field dosage: 1 tablet.".to_owned(),
                color: "yellow".to_owned(),
                is_public: true,
            })
            .expect("create ann");

        // Force an earlier initial timestamp on Pi A.
        pi_a.db
            .conn()
            .execute(
                "UPDATE annotations SET created_at = '2026-12-13T01:00:00Z', updated_at = '2026-12-13T01:00:00Z' \
                 WHERE annotation_id = ?1",
                params![ann.annotation_id],
            )
            .expect("pin initial ts");

        let (bundle1, _) = pi_a
            .db
            .export_delta_bytes(&pi_a.uploads_dir, &ExportOptions::default())
            .expect("export 1");
        pi_b.db
            .import_delta_bytes(&pi_b.uploads_dir, &bundle1)
            .expect("import 1 into B");

        // Update the public annotation on Pi A with a strictly newer timestamp.
        pi_a.db
            .update_annotation(
                &alice.profile_id,
                &ann.annotation_id,
                "Corrected field dosage: 2 tablets with water.",
                "green",
                true,
            )
            .expect("update ann on A");
        pi_a.db
            .conn()
            .execute(
                "UPDATE annotations SET updated_at = '2026-12-13T02:00:00Z' WHERE annotation_id = ?1",
                params![ann.annotation_id],
            )
            .expect("pin newer ts");

        let (bundle2, _) = pi_a
            .db
            .export_delta_bytes(&pi_a.uploads_dir, &ExportOptions::default())
            .expect("export 2");
        pi_b.db
            .import_delta_bytes(&pi_b.uploads_dir, &bundle2)
            .expect("import 2 into B");

        let b_anns = pi_b
            .db
            .list_annotations_for_doc("", "med-pack", "triage")
            .expect("list on B");
        assert_eq!(b_anns.len(), 1);
        assert_eq!(
            b_anns[0].note_body,
            "Corrected field dosage: 2 tablets with water."
        );
        assert_eq!(b_anns[0].color, "green");
        assert_eq!(b_anns[0].updated_at, "2026-12-13T02:00:00Z");

        // Re-importing the older bundle1 MUST NOT downgrade Pi B's annotation.
        pi_b.db
            .import_delta_bytes(&pi_b.uploads_dir, &bundle1)
            .expect("re-import older bundle1");
        let b_anns_after = pi_b
            .db
            .list_annotations_for_doc("", "med-pack", "triage")
            .expect("list after older bundle");
        assert_eq!(
            b_anns_after[0].note_body,
            "Corrected field dosage: 2 tablets with water."
        );
    }

    #[test]
    fn local_private_upload_does_not_block_syncing_same_file_as_public_upload() {
        let pi_a = NodeSandbox::new("priv_noblock_a");
        let pi_b = NodeSandbox::new("priv_noblock_b");

        let shared_content = b"# Solar Pump Wiring\n\nConnect 12V fused line to controller.";

        // On Pi B, Bob stores the file PRIVATELY first.
        let bob = pi_b.db.create_profile("bob", "Bob", None).expect("bob");
        let staged_b = pi_b.root.join("bob_private.md");
        fs::write(&staged_b, shared_content).expect("write staged_b");
        pi_b.db
            .store_upload_from_path(
                &pi_b.uploads_dir,
                &staged_b,
                "bob_private.md",
                Some("Bob Private Wiring"),
                &["energy".to_owned()],
                false,
                "Bob",
                Some(&bob.profile_id),
            )
            .expect("bob private upload");
        assert!(pi_b.db.list_uploads(10).expect("anon list B").is_empty());

        // On Pi A, Alice stores the same file PUBLICLY and exports a delta.
        pi_a.db
            .store_upload(
                &pi_a.uploads_dir,
                "solar_pump.md",
                Some("Community Solar Pump Wiring"),
                shared_content,
                &["energy".to_owned()],
                "Alice",
                true,
            )
            .expect("alice public upload");
        let (delta, _) = pi_a
            .db
            .export_delta_bytes(&pi_a.uploads_dir, &ExportOptions::default())
            .expect("export A");

        // Importing onto Pi B MUST still add the public upload and index it in fts_local!
        let report = pi_b
            .db
            .import_delta_bytes(&pi_b.uploads_dir, &delta)
            .expect("import A into B");
        assert_eq!(report.uploads_added, 1);

        let public_b = pi_b.db.list_uploads(10).expect("public list B");
        assert_eq!(public_b.len(), 1);
        assert_eq!(public_b[0].title, "Community Solar Pump Wiring");
        assert_eq!(
            pi_b.db
                .search_local_fts("controller", Some("upload"), 10)
                .expect("fts B")
                .len(),
            1
        );
    }

    #[test]
    fn import_rejects_duplicate_upload_hashes_oversized_delta_and_whitespace_rev_id() {
        let pi_a = NodeSandbox::new("hardening_a");
        let pi_b = NodeSandbox::new("hardening_b");

        // 1. Oversized bytes in import_delta_bytes is rejected immediately.
        let oversized = vec![0u8; MAX_DELTA_FILE_BYTES + 1];
        assert!(pi_b.db.import_delta_bytes(&pi_b.uploads_dir, &oversized).is_err());

        // 2. Duplicate upload blake3_hex in manifest is rejected by validate_incoming_upload_metas.
        let hex = "a".repeat(64);
        let meta = SyncUploadMeta {
            upload_id: "u1".to_owned(),
            blake3_hex: hex.clone(),
            filename: "a.txt".to_owned(),
            mime_type: "text/plain".to_owned(),
            size_bytes: 10,
            title: "A".to_owned(),
            taxonomy: vec!["local".to_owned()],
            uploaded_by: "alice".to_owned(),
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let dup_err = validate_incoming_upload_metas(&[meta.clone(), meta.clone()], 100);
        assert!(dup_err.is_err(), "duplicate blake3_hex must be rejected");

        // 3. Cumulative decompressed byte cap in validate_incoming_upload_metas.
        let big_meta_1 = SyncUploadMeta {
            blake3_hex: "b".repeat(64),
            size_bytes: MAX_SYNC_UPLOAD_BLOB_BYTES as u64,
            ..meta.clone()
        };
        let big_meta_2 = SyncUploadMeta {
            blake3_hex: "c".repeat(64),
            size_bytes: MAX_SYNC_UPLOAD_BLOB_BYTES as u64,
            ..meta
        };
        assert!(
            validate_incoming_upload_metas(&[big_meta_1, big_meta_2], 100).is_err(),
            "cumulative upload sizes > MAX_DELTA_DECOMPRESSED_BYTES must be rejected"
        );

        // 4. Whitespace rev_id in wiki article is rejected.
        let (base_bundle, _) = pi_a
            .db
            .export_delta_bytes(&pi_a.uploads_dir, &ExportOptions::default())
            .expect("export empty");
        let mut manifest = decode_manifest_for_test(&base_bundle);
        manifest.wiki_articles.push(SyncWikiArticle {
            article_id: "art-1".to_owned(),
            slug: "water-note".to_owned(),
            title: "Water Note".to_owned(),
            summary: String::new(),
            taxonomy: vec!["water".to_owned()],
            current_rev_id: Some(" rev-with-space".to_owned()),
            has_conflict: false,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
            updated_at: "2026-12-13T00:00:00Z".to_owned(),
            revisions: vec![WikiRevision {
                rev_id: " rev-with-space".to_owned(),
                article_id: "art-1".to_owned(),
                parent_rev_id: None,
                conflict_parent_rev_id: None,
                author_name: "Alice".to_owned(),
                body_md: "Clean water".to_owned(),
                change_note: String::new(),
                is_conflict: false,
                created_at: "2026-12-13T00:00:00Z".to_owned(),
            }],
        });
        let tampered = build_framed_bundle_bytes(&manifest, &[]);
        assert!(
            pi_b.db
                .import_delta_bytes(&pi_b.uploads_dir, &tampered)
                .is_err(),
            "rev_id with leading/trailing whitespace must be rejected"
        );
    }

    #[test]
    fn merge_public_annotation_enforces_author_ownership_and_non_empty_content() {
        let pi_a = NodeSandbox::new("ann_auth_a");
        let pi_b = NodeSandbox::new("ann_auth_b");

        let alice = pi_a.db.create_profile("alice", "Alice", None).expect("alice");
        let _ann = pi_a
            .db
            .create_annotation(crate::library::annotations::NewAnnotation {
                profile_id: alice.profile_id.clone(),
                pack_id: "med-pack".to_owned(),
                slug: "triage".to_owned(),
                doc_title: "Triage".to_owned(),
                text_quote: "boil water".to_owned(),
                prefix: String::new(),
                suffix: String::new(),
                note_body: "Original note".to_owned(),
                color: "yellow".to_owned(),
                is_public: true,
            })
            .expect("create annotation");
        let (bundle1, _) = pi_a
            .db
            .export_delta_bytes(&pi_a.uploads_dir, &ExportOptions::default())
            .expect("export 1");
        pi_b.db
            .import_delta_bytes(&pi_b.uploads_dir, &bundle1)
            .expect("import 1");

        // Spoofed author_username ("mallory") trying to overwrite "sync-alice"'s annotation is ignored.
        let mut manifest = decode_manifest_for_test(&bundle1);
        manifest.public_annotations[0].author_username = "mallory".to_owned();
        manifest.public_annotations[0].note_body = "Tampered note".to_owned();
        manifest.public_annotations[0].updated_at = "2099-01-01T00:00:00Z".to_owned();
        let spoofed = build_framed_bundle_bytes(&manifest, &[]);
        pi_b.db
            .import_delta_bytes(&pi_b.uploads_dir, &spoofed)
            .expect("import spoofed succeeds without overwriting");

        let anns = pi_b
            .db
            .list_annotations_for_doc("", "med-pack", "triage")
            .expect("list");
        assert_eq!(anns[0].note_body, "Original note");
    }
}

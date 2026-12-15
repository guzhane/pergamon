//! In-place `.perg` / `.perg.zdb` repacker.
//!
//! Re-compresses an existing `.perg` or `.perg.zdb` archive to a new [`SolidBlockConfig`]
//! (compression profile, block codec, FTS5 detail level, or SQLite page size) and/or container
//! format (`.perg` or `.perg.zdb`) without rebuilding from raw upstream sources.
//!
//! All pack metadata, documents, parent hierarchies, taxonomies, media blobs, asset path
//! mappings, and companion `media:*` / `map:*` integrity digests are preserved, FTS5 is
//! cleanly rebuilt from extracted document plain text, and output is atomically committed
//! after closing all input handles so true in-place repacking (`input == output`) is safe.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use pulldown_cmark::{Event, Options, Parser, TagEnd};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{PergamonError, Result};
use crate::pack::reader::PackReader;
use crate::pack::schema;
use crate::pack::types::{
    BlobEncoding, BlockCodec, ContentFormat, DocType, DocumentInput, DocumentRecord, FtsDetail,
    IndexMode, MAX_BLOB_RAW_BYTES, MAX_STORED_BLOB_BYTES, PackMetaInput, load_zstd_dicts_bounded,
};
use crate::pack::writer::{PackWriter, SolidBlockConfig};
use crate::pack::zdb::{self, DEFAULT_ZDB_CHUNK_SIZE, DEFAULT_ZDB_LEVEL};

/// SQLite read-only page-cache budget (KiB) used while streaming the source pack.
const REPACK_SQLITE_CACHE_KB: usize = 2048;

/// Solid-block LRU cache budget (MiB) for reading source document bodies sequentially
/// (covers a full `MAX_SOLID_BLOCK_RAW_BYTES` = 16 MiB solid block without re-decompressing
/// per document).
const REPACK_BLOCK_LRU_MB: usize = 16;

/// Minimum allowed ZDB chunk size (4 KiB), matching `zdb.rs`.
const MIN_ZDB_CHUNK_SIZE: u32 = 4096;

/// Maximum allowed ZDB chunk size (1 MiB), matching `zdb.rs`.
const MAX_ZDB_CHUNK_SIZE: u32 = 1_048_576;

/// Monotonic process-local counter for unique sibling temp file names.
static REPACK_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Configuration options for [`repack_pack`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepackOptions {
    /// Target solid-block compression, dictionary, FTS5 detail, and SQLite page-size settings.
    pub config: SolidBlockConfig,
    /// When `true`, wrap the repacked `.perg` into a `.perg.zdb` (`PERGZDB1`) container.
    pub zdb: bool,
    /// Uncompressed chunk size in bytes when `zdb == true` (default: [`DEFAULT_ZDB_CHUNK_SIZE`]).
    pub zdb_chunk_size: u32,
    /// Zstd compression level when `zdb == true` (default: [`DEFAULT_ZDB_LEVEL`]).
    pub zdb_level: i32,
}

impl Default for RepackOptions {
    fn default() -> Self {
        Self {
            config: SolidBlockConfig::default(),
            zdb: false,
            zdb_chunk_size: DEFAULT_ZDB_CHUNK_SIZE,
            zdb_level: DEFAULT_ZDB_LEVEL,
        }
    }
}

/// Summary statistics returned by [`repack_pack`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepackReport {
    /// On-disk byte length of the input `.perg` or `.perg.zdb` file before repacking.
    pub input_bytes: u64,
    /// On-disk byte length of the resulting output file after atomic commit.
    pub output_bytes: u64,
    /// Number of document rows repacked.
    pub documents_repacked: u64,
    /// Number of media blob rows repacked.
    pub blobs_repacked: u64,
    /// Final BLAKE3 `root_hash` recorded in the repacked `.perg`'s `pack_meta`.
    pub root_hash: String,
    /// Solid-block codec written to the repacked pack.
    pub codec: BlockCodec,
    /// FTS5 `detail` mode written to the repacked pack.
    pub fts_detail: FtsDetail,
    /// Hybrid FTS5 indexing mode written to the repacked pack.
    pub index_mode: IndexMode,
    /// Whether the output was wrapped in a `.perg.zdb` container.
    pub zdb: bool,
}

/// Builds a unique sibling temporary path in `target`'s parent directory.
fn sibling_temp_path(target: &Path, tag: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = REPACK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name: OsString = target
        .file_name()
        .map(OsString::from)
        .unwrap_or_else(|| OsString::from("pergamon"));
    name.push(format!(".{tag}-{pid}-{seq}.tmp"));
    match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

/// RAII cleanup guard that deletes a temporary file (and any SQLite sidecars) on drop
/// unless [`Self::commit`] atomically renames it into place.
struct TempFileGuard {
    path: PathBuf,
    committed: bool,
}

impl TempFileGuard {
    fn new_sibling(target: &Path, tag: &str) -> Self {
        Self {
            path: sibling_temp_path(target, tag),
            committed: false,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn commit(mut self, target: &Path) -> Result<()> {
        std::fs::rename(&self.path, target)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.path);
            for ext in ["-journal", "-wal", "-shm"] {
                let mut os = self.path.as_os_str().to_os_string();
                os.push(ext);
                let _ = std::fs::remove_file(PathBuf::from(os));
            }
        }
    }
}

/// Repacks an existing `.perg` or `.perg.zdb` archive at `input` into `output` using `options`.
///
/// Supports arbitrary source/target format combinations (`.perg` -> `.perg`, `.perg` -> `.perg.zdb`,
/// `.perg.zdb` -> `.perg`, `.perg.zdb` -> `.perg.zdb`) as well as true in-place repacking
/// (`input == output`). All input handles are closed before atomically renaming the new archive
/// into place, and temporary sibling files are cleaned up automatically on any error.
pub fn repack_pack(input: &Path, output: &Path, options: &RepackOptions) -> Result<RepackReport> {
    if options.zdb
        && (!(MIN_ZDB_CHUNK_SIZE..=MAX_ZDB_CHUNK_SIZE).contains(&options.zdb_chunk_size)
            || !options.zdb_chunk_size.is_power_of_two())
    {
        return Err(PergamonError::InvalidPack(format!(
            "invalid ZDB chunk_size {}: must be a power of two in \
             {MIN_ZDB_CHUNK_SIZE}..={MAX_ZDB_CHUNK_SIZE}",
            options.zdb_chunk_size
        )));
    }

    let input_bytes = std::fs::metadata(input)?.len();

    let temp_perg_guard = TempFileGuard::new_sibling(output, "repack-perg");

    // Release all input handles and caches immediately after streaming into `PackWriter`
    // (before `writer.finish()` runs dict training / compression / VACUUM, and before any
    // atomic rename onto `output` when `input == output`).
    let (meta, documents_repacked, blobs_repacked) = {
        let reader = PackReader::open(input, REPACK_SQLITE_CACHE_KB, REPACK_BLOCK_LRU_MB)?;
        let input_conn = schema::open_readonly(input, REPACK_SQLITE_CACHE_KB)?;

        let src_meta = reader.meta();
        let meta_input = PackMetaInput {
            pack_id: src_meta.pack_id.clone(),
            title: src_meta.title.clone(),
            description: src_meta.description.clone(),
            source_url: src_meta.source_url.clone(),
            license: src_meta.license.clone(),
            language: src_meta.language.clone(),
            media_tier: src_meta.media_tier,
            created_at: src_meta.created_at.clone(),
        };

        let mut writer =
            PackWriter::create(temp_perg_guard.path(), meta_input, options.config.clone())?;

        let dicts = load_zstd_dicts_bounded(&input_conn)?;
        let blobs_repacked = copy_blobs_and_assets(&input_conn, &dicts, &mut writer)?;
        copy_companion_integrity_chunks(&input_conn, &mut writer)?;
        let documents_repacked = copy_documents(&input_conn, &reader, &mut writer)?;

        drop(dicts);
        drop(input_conn);
        drop(reader);

        let finished_meta = writer.finish()?;
        (finished_meta, documents_repacked, blobs_repacked)
    };

    if options.zdb {
        let temp_zdb_guard = TempFileGuard::new_sibling(output, "repack-zdb");
        zdb::pack_zdb(
            temp_perg_guard.path(),
            temp_zdb_guard.path(),
            options.zdb_level,
            options.zdb_chunk_size,
        )?;
        // Remove intermediate `.perg` before committing `.perg.zdb` to minimize peak disk usage.
        drop(temp_perg_guard);
        temp_zdb_guard.commit(output)?;
    } else {
        temp_perg_guard.commit(output)?;
    }

    let output_bytes = std::fs::metadata(output)?.len();

    Ok(RepackReport {
        input_bytes,
        output_bytes,
        documents_repacked,
        blobs_repacked,
        root_hash: meta.root_hash,
        codec: options.config.codec,
        fts_detail: options.config.fts_detail,
        index_mode: options.config.index_mode,
        zdb: options.zdb,
    })
}

fn decompress_zstd(
    data: &[u8],
    dict_id: Option<i64>,
    dicts: &HashMap<i64, Vec<u8>>,
    capacity: usize,
) -> Result<Vec<u8>> {
    let map_err = |err: std::io::Error| PergamonError::Compression(err.to_string());
    let decoded = match dict_id {
        Some(id) => {
            let dict = dicts
                .get(&id)
                .ok_or_else(|| PergamonError::NotFound(format!("zstd dictionary {id}")))?;
            let mut decompressor =
                zstd::bulk::Decompressor::with_dictionary(dict).map_err(map_err)?;
            decompressor.decompress(data, capacity).map_err(map_err)?
        }
        None => zstd::bulk::decompress(data, capacity).map_err(map_err)?,
    };
    if decoded.len() != capacity {
        return Err(PergamonError::InvalidPack(format!(
            "decompressed blob size mismatch: declared {capacity} bytes, got {} bytes",
            decoded.len()
        )));
    }
    Ok(decoded)
}

fn copy_blobs_and_assets(
    input_conn: &Connection,
    dicts: &HashMap<i64, Vec<u8>>,
    writer: &mut PackWriter,
) -> Result<u64> {
    let max_stored_i64 = i64::try_from(MAX_STORED_BLOB_BYTES).unwrap_or(i64::MAX);
    let mut blob_stmt = input_conn.prepare(
        "SELECT blob_id, hash, mime_type, encoding, dict_id, raw_size, LENGTH(data),
                CASE WHEN LENGTH(data) <= ?1 THEN data ELSE NULL END
         FROM blobs
         ORDER BY blob_id",
    )?;
    let mut rows = blob_stmt.query(params![max_stored_i64])?;

    let mut blob_id_map: HashMap<i64, i64> = HashMap::new();
    let mut blobs_repacked: u64 = 0;

    while let Some(row) = rows.next()? {
        let old_blob_id: i64 = row.get(0)?;
        let expected_hash: Vec<u8> = row.get(1)?;
        let mime_type: String = row.get(2)?;
        let encoding_str: String = row.get(3)?;
        let dict_id: Option<i64> = row.get(4)?;
        let raw_size: i64 = row.get(5)?;
        let data_len: i64 = row.get(6)?;
        let data: Option<Vec<u8>> = row.get(7)?;

        let declared_raw_size = usize::try_from(raw_size).map_err(|_| {
            PergamonError::InvalidPack(format!(
                "blob:{old_blob_id} has invalid raw_size {raw_size}"
            ))
        })?;
        if declared_raw_size > MAX_BLOB_RAW_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                "blob:{old_blob_id} raw_size {declared_raw_size} exceeds maximum allowed {MAX_BLOB_RAW_BYTES} bytes"
            )));
        }

        let Some(data) = data else {
            return Err(PergamonError::InvalidPack(format!(
                "blob:{old_blob_id} stored length {data_len} exceeds maximum allowed {MAX_STORED_BLOB_BYTES} bytes"
            )));
        };

        let encoding = BlobEncoding::from_str(&encoding_str)?;
        let raw_data = match encoding {
            BlobEncoding::Raw => {
                if data.len() != declared_raw_size {
                    return Err(PergamonError::InvalidPack(format!(
                        "blob:{old_blob_id} raw size mismatch: declared {declared_raw_size} bytes, got {} bytes",
                        data.len()
                    )));
                }
                data
            }
            BlobEncoding::Zstd => decompress_zstd(&data, dict_id, dicts, declared_raw_size)?,
        };

        let actual_hash = blake3::hash(&raw_data);
        if actual_hash.as_bytes().as_slice() != expected_hash.as_slice() {
            return Err(PergamonError::IntegrityMismatch {
                target: format!("blob:{old_blob_id}"),
                expected: hex_encode(&expected_hash),
                actual: actual_hash.to_hex().to_string(),
            });
        }

        let new_blob_id = writer.add_blob(&mime_type, encoding, &raw_data)?;
        blob_id_map.insert(old_blob_id, new_blob_id);
        blobs_repacked += 1;
    }

    let mut asset_stmt =
        input_conn.prepare("SELECT path, blob_id FROM asset_paths ORDER BY path")?;
    let mut asset_rows = asset_stmt.query([])?;
    while let Some(row) = asset_rows.next()? {
        let path: String = row.get(0)?;
        let old_blob_id: i64 = row.get(1)?;
        let Some(&new_blob_id) = blob_id_map.get(&old_blob_id) else {
            return Err(PergamonError::InvalidPack(format!(
                "asset_paths entry '{path}' references missing blob_id {old_blob_id}"
            )));
        };
        writer.map_asset_path(&path, new_blob_id)?;
    }

    Ok(blobs_repacked)
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn copy_companion_integrity_chunks(input_conn: &Connection, writer: &mut PackWriter) -> Result<()> {
    let mut stmt = input_conn.prepare(
        "SELECT target, blake3_hash
         FROM integrity_chunks
         WHERE target LIKE 'media:%' OR target LIKE 'map:%'
         ORDER BY chunk_id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let target: String = row.get(0)?;
        let raw_hash: Vec<u8> = row.get(1)?;
        let hash: [u8; 32] = raw_hash.try_into().map_err(|v: Vec<u8>| {
            PergamonError::InvalidPack(format!(
                "integrity chunk '{target}' has invalid BLAKE3 hash length {} (expected 32)",
                v.len()
            ))
        })?;

        if let Some(rel_path) = target.strip_prefix("media:") {
            writer.register_media_file(rel_path, hash)?;
        } else if let Some(map_filename) = target.strip_prefix("map:") {
            writer.register_map_file(map_filename, hash)?;
        }
    }
    Ok(())
}

fn copy_documents(
    input_conn: &Connection,
    reader: &PackReader,
    writer: &mut PackWriter,
) -> Result<u64> {
    let mut parent_slug_stmt =
        input_conn.prepare("SELECT slug FROM documents WHERE doc_id = ?1")?;

    let mut taxon_stmt = input_conn.prepare(
        "SELECT taxon_slug
         FROM document_taxonomy
         WHERE doc_id = ?1
         ORDER BY taxon_slug",
    )?;

    let mut doc_stmt = input_conn.prepare(
        "SELECT doc_id, slug, parent_doc_id, doc_type, title, subtitle, author,
                published_year, language, summary, content_format,
                block_id, block_offset, block_length, toc_json, metadata_json, word_count
         FROM documents
         ORDER BY CASE WHEN block_id IS NULL THEN 0 ELSE 1 END,
                  block_id ASC,
                  block_offset ASC,
                  doc_id ASC",
    )?;

    let mut rows = doc_stmt.query([])?;
    let mut documents_repacked: u64 = 0;

    while let Some(row) = rows.next()? {
        let doc = read_document_record(row)?;

        let parent_slug = match doc.parent_doc_id {
            Some(pid) => {
                let slug: Option<String> = parent_slug_stmt
                    .query_row(params![pid], |r| r.get(0))
                    .optional()?;
                let slug = slug.ok_or_else(|| {
                    PergamonError::InvalidPack(format!(
                        "document '{}' references unknown parent_doc_id {pid}",
                        doc.slug
                    ))
                })?;
                Some(slug)
            }
            None => None,
        };

        let mut taxonomy = Vec::new();
        {
            let mut taxon_rows = taxon_stmt.query(params![doc.doc_id])?;
            while let Some(trow) = taxon_rows.next()? {
                taxonomy.push(trow.get::<_, String>(0)?);
            }
        }

        let body = if doc.block_id.is_some() {
            reader.read_document_body(&doc)?
        } else {
            Vec::new()
        };

        let plain_text = extract_plain_text(doc.content_format, &body);

        writer.add_document(DocumentInput {
            slug: doc.slug,
            parent_slug,
            doc_type: doc.doc_type,
            title: doc.title,
            subtitle: doc.subtitle,
            author: doc.author,
            published_year: doc.published_year,
            language: doc.language,
            summary: doc.summary,
            content_format: doc.content_format,
            body,
            plain_text,
            toc_json: doc.toc_json,
            metadata_json: doc.metadata_json,
            word_count: doc.word_count,
            taxonomy,
        });
        documents_repacked += 1;
    }

    Ok(documents_repacked)
}

fn read_document_record(row: &rusqlite::Row<'_>) -> Result<DocumentRecord> {
    let doc_id: i64 = row.get(0)?;
    let slug: String = row.get(1)?;
    let parent_doc_id: Option<i64> = row.get(2)?;
    let doc_type_str: String = row.get(3)?;
    let title: String = row.get(4)?;
    let subtitle: Option<String> = row.get(5)?;
    let author: Option<String> = row.get(6)?;
    let published_year: Option<i64> = row.get(7)?;
    let language: String = row.get(8)?;
    let summary: Option<String> = row.get(9)?;
    let content_format_str: String = row.get(10)?;
    let block_id: Option<i64> = row.get(11)?;
    let block_offset_raw: Option<i64> = row.get(12)?;
    let block_length_raw: Option<i64> = row.get(13)?;
    let toc_json: Option<String> = row.get(14)?;
    let metadata_json: Option<String> = row.get(15)?;
    let word_count_raw: i64 = row.get(16)?;

    let to_opt_u64 = |val: Option<i64>, field: &str| -> Result<Option<u64>> {
        val.map(|v| {
            u64::try_from(v).map_err(|_| {
                PergamonError::InvalidPack(format!("document '{slug}' has negative {field} ({v})"))
            })
        })
        .transpose()
    };

    let word_count = u64::try_from(word_count_raw).map_err(|_| {
        PergamonError::InvalidPack(format!(
            "document '{slug}' has negative word_count ({word_count_raw})"
        ))
    })?;

    Ok(DocumentRecord {
        doc_id,
        slug: slug.clone(),
        parent_doc_id,
        doc_type: DocType::from_str(&doc_type_str)?,
        title,
        subtitle,
        author,
        published_year,
        language,
        summary,
        content_format: ContentFormat::from_str(&content_format_str)?,
        block_id,
        block_offset: to_opt_u64(block_offset_raw, "block_offset")?,
        block_length: to_opt_u64(block_length_raw, "block_length")?,
        toc_json,
        metadata_json,
        word_count,
    })
}

/// Extracts clean, whitespace-normalized plain text from a document body for FTS5 indexing.
fn extract_plain_text(format: ContentFormat, body: &[u8]) -> String {
    if body.is_empty() {
        return String::new();
    }
    let text = String::from_utf8_lossy(body);
    match format {
        ContentFormat::Html | ContentFormat::PdfRef | ContentFormat::VideoRef => {
            extract_html_plain_text(&text)
        }
        ContentFormat::Markdown => extract_markdown_plain_text(&text),
    }
}

/// Returns `true` for HTML inline phrasing tags whose boundaries should not inject whitespace
/// (preserving words split by inline markup such as `<em>anti</em>biotic` and `H<sub>2</sub>O`).
fn is_inline_phrasing_tag(tag_name: &str) -> bool {
    const INLINE_TAGS: &[&str] = &[
        "a", "abbr", "b", "cite", "code", "dfn", "em", "i", "kbd", "mark", "q", "s", "samp",
        "small", "span", "strong", "sub", "sup", "time", "u", "var", "wbr",
    ];
    INLINE_TAGS.iter().any(|t| tag_name.eq_ignore_ascii_case(t))
}

/// Strips HTML tags (skipping `<script>`, `<style>`, and comments), decodes basic HTML entities,
/// and collapses runs of whitespace.
fn extract_html_plain_text(html: &str) -> String {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if bytes[i] == b'<' {
            // HTML comment: `<!-- ... -->`
            if html[i..].starts_with("<!--") {
                if let Some(rel) = html[i + 4..].find("-->") {
                    i = i + 4 + rel + 3;
                    out.push(' ');
                    continue;
                }
                break;
            }

            // Treat `<` as a tag start only when followed by ASCII tag-start syntax.
            if i + 1 < len
                && matches!(
                    bytes[i + 1],
                    b'a'..=b'z' | b'A'..=b'Z' | b'/' | b'!' | b'?'
                )
            {
                let is_closing = bytes[i + 1] == b'/';
                let tag_name_start = if is_closing { i + 2 } else { i + 1 };
                let mut name_end = tag_name_start;
                while name_end < len && bytes[name_end].is_ascii_alphanumeric() {
                    name_end += 1;
                }
                let tag_name = &html[tag_name_start..name_end];
                let is_tag_delim = name_end < len
                    && (bytes[name_end] == b'>'
                        || bytes[name_end] == b'/'
                        || bytes[name_end].is_ascii_whitespace());

                let skip_body_tag = if !is_closing && is_tag_delim {
                    if tag_name.eq_ignore_ascii_case("script") {
                        Some("script")
                    } else if tag_name.eq_ignore_ascii_case("style") {
                        Some("style")
                    } else {
                        None
                    }
                } else {
                    None
                };

                let is_inline = is_tag_delim && is_inline_phrasing_tag(tag_name);

                let Some(tag_end) = find_html_tag_end(bytes, i) else {
                    break;
                };
                i = tag_end + 1;
                if !is_inline {
                    out.push(' ');
                }

                // Per HTML5 parsing rules, `<script>` and `<style>` are raw-text elements and
                // never self-close on trailing `/` (`<script/>...`), so always scan to the
                // matching closing tag.
                if let Some(close_name) = skip_body_tag {
                    match find_closing_raw_tag(html, i, close_name) {
                        Some(after_close) => i = after_close,
                        None => break,
                    }
                }
                continue;
            }

            // Bare `<` in plain text (e.g., `x < 5`).
            out.push('<');
            i += 1;
            continue;
        }

        let next_lt = bytes[i..]
            .iter()
            .position(|&b| b == b'<')
            .map_or(len, |rel| i + rel);
        decode_html_entities_into(&html[i..next_lt], &mut out);
        i = next_lt;
    }

    collapse_whitespace(&out)
}

/// Finds the closing `>` of an HTML tag starting at `lt_pos`, respecting quoted attribute values
/// with a fallback to the first unquoted `>` for malformed tags with unclosed quotes.
fn find_html_tag_end(bytes: &[u8], lt_pos: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    let mut first_raw_gt: Option<usize> = None;
    let mut idx = lt_pos + 1;

    while idx < bytes.len() {
        let b = bytes[idx];
        if b == b'>' && first_raw_gt.is_none() {
            first_raw_gt = Some(idx);
        }
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(idx),
            None => {}
        }
        idx += 1;
    }

    first_raw_gt
}

/// Scans forward from `start` for a closing `</{tag_name}...>` tag (case-insensitive) and returns
/// the byte offset immediately after its closing `>`.
fn find_closing_raw_tag(html: &str, start: usize, tag_name: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let tag_len = tag_name.len();
    let mut idx = start;

    while idx + 2 + tag_len < bytes.len() {
        if bytes[idx] == b'<'
            && bytes[idx + 1] == b'/'
            && html
                .get(idx + 2..idx + 2 + tag_len)
                .is_some_and(|s| s.eq_ignore_ascii_case(tag_name))
        {
            let after_name = idx + 2 + tag_len;
            if after_name < bytes.len()
                && (bytes[after_name] == b'>' || bytes[after_name].is_ascii_whitespace())
            {
                let mut close = after_name;
                while close < bytes.len() {
                    if bytes[close] == b'>' {
                        return Some(close + 1);
                    }
                    close += 1;
                }
                return None;
            }
        }
        idx += 1;
    }
    None
}

/// Single-pass HTML entity decoder appending decoded text into `out`.
fn decode_html_entities_into(text: &str, out: &mut String) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        let Some(rel_amp) = bytes[i..].iter().position(|&b| b == b'&') else {
            out.push_str(&text[i..]);
            break;
        };
        out.push_str(&text[i..i + rel_amp]);
        let amp = i + rel_amp;

        let max_end = (amp + 16).min(len);
        let mut semi_pos = None;
        for (offset, &b) in bytes[amp + 1..max_end].iter().enumerate() {
            if b == b';' {
                semi_pos = Some(amp + 1 + offset);
                break;
            }
            if b == b'&' || b.is_ascii_whitespace() {
                break;
            }
        }

        if let Some(semi) = semi_pos
            && let Some(decoded) = decode_html_entity(&text[amp + 1..semi])
        {
            out.push(decoded);
            i = semi + 1;
            continue;
        }

        out.push('&');
        i = amp + 1;
    }
}

fn decode_html_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ => {
            let num = entity.strip_prefix('#')?;
            let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                num.parse::<u32>().ok()?
            };
            if code == 0 {
                return None;
            }
            char::from_u32(code)
        }
    }
}

/// Extracts clean plain text from Markdown via `pulldown_cmark` for FTS5 indexing.
fn extract_markdown_plain_text(md: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);

    let mut out = String::with_capacity(md.len());
    for event in Parser::new_ext(md, options) {
        match event {
            Event::Text(text) | Event::InlineMath(text) | Event::DisplayMath(text) => {
                out.push_str(text.as_ref());
            }
            Event::Code(code) => {
                if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
                out.push_str(code.as_ref());
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                let text = extract_html_plain_text(html.as_ref());
                if !text.is_empty() {
                    if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                        out.push(' ');
                    }
                    out.push_str(&text);
                    out.push(' ');
                }
            }
            Event::SoftBreak
            | Event::HardBreak
            | Event::Rule
            | Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::BlockQuote(_)
                | TagEnd::CodeBlock
                | TagEnd::Item
                | TagEnd::TableHead
                | TagEnd::TableRow
                | TagEnd::TableCell,
            ) if !out.is_empty() && !out.ends_with(char::is_whitespace) => {
                out.push(' ');
            }
            _ => {}
        }
    }

    collapse_whitespace(&out)
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::types::{CompressionProfile, MediaTier};
    use crate::pack::verify::verify_pack;
    use std::collections::HashSet;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("pergamon_repack_{name}_{pid}_{seq}"));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_meta_input() -> PackMetaInput {
        PackMetaInput {
            pack_id: "repack-fixture-v1".to_owned(),
            title: "Field Engineering Reference".to_owned(),
            description: "Multi-format fixture pack for repack verification".to_owned(),
            source_url: "https://example.org/field-engineering".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Standard,
            created_at: "2026-12-14T00:00:00Z".to_owned(),
        }
    }

    struct BuiltFixture {
        media_rel_path: String,
        media_hash: [u8; 32],
        map_filename: String,
        map_hash: [u8; 32],
        svg_bytes: Vec<u8>,
        raw_png_bytes: Vec<u8>,
    }

    /// Builds a rich Fast-profile `.perg` pack with HTML, Markdown, and empty-body documents,
    /// parent/child hierarchy, taxonomies, Zstd + Raw blobs, asset paths, and companion
    /// `media:*` and `map:*` files + hashes.
    fn build_fixture_pack(dir: &Path, stem: &str) -> (PathBuf, BuiltFixture) {
        let pack_path = dir.join(format!("{stem}.perg"));

        // Companion media file under `<stem>.media/video/solar-still.mp4`.
        let media_rel_path = "video/solar-still.mp4".to_owned();
        let media_full_path = dir.join(format!("{stem}.media")).join(&media_rel_path);
        fs::create_dir_all(media_full_path.parent().expect("media parent"))
            .expect("create media dir");
        let media_bytes = b"FTYP-DEMO-MP4-PAYLOAD-FOR-REPACK-INTEGRITY-CHECK".repeat(32);
        fs::write(&media_full_path, &media_bytes).expect("write companion media");
        let media_hash = *blake3::hash(&media_bytes).as_bytes();

        // Companion map file in the same parent directory.
        let map_filename = "alps-topo.pmtiles".to_owned();
        let map_full_path = dir.join(&map_filename);
        let map_bytes = b"PMTiles-v3-DEMO-REGION-DATA".repeat(48);
        fs::write(&map_full_path, &map_bytes).expect("write companion map");
        let map_hash = *blake3::hash(&map_bytes).as_bytes();

        let svg_bytes =
            b"<svg xmlns='http://www.w3.org/2000/svg'><circle cx='20' cy='20' r='16'/></svg>"
                .repeat(12);
        let raw_png_bytes = b"\x89PNG\r\n\x1a\nFAKE_PNG_BINARY_PAYLOAD_1234567890".to_vec();

        let fast_cfg = SolidBlockConfig {
            target_block_bytes: 4096,
            compression_level: 3,
            ..SolidBlockConfig::from_profile(CompressionProfile::Fast)
        };
        let mut writer =
            PackWriter::create(&pack_path, sample_meta_input(), fast_cfg).expect("create writer");

        // Blobs + asset paths.
        let svg_blob_id = writer
            .add_blob("image/svg+xml", BlobEncoding::Zstd, &svg_bytes)
            .expect("add zstd svg blob");
        let png_blob_id = writer
            .add_blob("image/png", BlobEncoding::Raw, &raw_png_bytes)
            .expect("add raw png blob");
        writer
            .map_asset_path("diagrams/solar-still.svg", svg_blob_id)
            .expect("map svg asset");
        writer
            .map_asset_path("images/thumbnail.png", png_blob_id)
            .expect("map png asset");

        // Companion integrity entries.
        writer
            .register_media_file(&media_rel_path, media_hash)
            .expect("register media file");
        writer
            .register_map_file(&map_filename, map_hash)
            .expect("register map file");

        // Parent Book (empty body).
        writer.add_document(DocumentInput {
            slug: "water-handbook".to_owned(),
            parent_slug: None,
            doc_type: DocType::Book,
            title: "Complete Water Purification Handbook".to_owned(),
            subtitle: Some("Field Edition".to_owned()),
            author: Some("Archival Guild".to_owned()),
            published_year: Some(2026),
            language: "en".to_owned(),
            summary: Some("Comprehensive water treatment reference.".to_owned()),
            content_format: ContentFormat::Html,
            body: Vec::new(),
            plain_text: String::new(),
            toc_json: Some(r#"[{"title":"SODIS","slug":"water-ch1-sodis"}]"#.to_owned()),
            metadata_json: Some(r#"{"edition":2}"#.to_owned()),
            word_count: 0,
            taxonomy: vec!["survival/water".to_owned(), "engineering".to_owned()],
        });

        // HTML chapter referencing parent Book.
        let html_repeated = "<p>Clear PET bottles exposed to direct ultraviolet sunlight \
            inactivate waterborne pathogens via pasteurization &amp; photolysis.</p>"
            .repeat(24);
        let html_body = format!(
            "<article><script>const hidden_script_marker = 42;</script>\
             <style>.hidden_style_marker {{ display: none; }}</style>\
             <h1>Solar Disinfection (SODIS)</h1>{html_repeated}</article>"
        );
        writer.add_document(DocumentInput {
            slug: "water-ch1-sodis".to_owned(),
            parent_slug: Some("water-handbook".to_owned()),
            doc_type: DocType::Chapter,
            title: "Solar Disinfection (SODIS)".to_owned(),
            subtitle: None,
            author: Some("Archival Guild".to_owned()),
            published_year: Some(2026),
            language: "en".to_owned(),
            summary: Some("UV-A disinfection in clear bottles.".to_owned()),
            content_format: ContentFormat::Html,
            body: html_body.into_bytes(),
            plain_text: "Solar Disinfection SODIS Clear PET bottles exposed to direct ultraviolet \
                sunlight inactivate waterborne pathogens via pasteurization & photolysis."
                .to_owned(),
            toc_json: None,
            metadata_json: None,
            word_count: 400,
            taxonomy: vec!["survival/water".to_owned(), "energy/solar".to_owned()],
        });

        // Markdown chapter referencing parent Book.
        let md_repeated = "Layered **gravel**, coarse sand, and a fine biological \
            `schmutzdecke` biofilm remove turbidity and enteric bacteria.\n\n"
            .repeat(24);
        let md_body = format!("# Biosand Filtration\n\n{md_repeated}");
        writer.add_document(DocumentInput {
            slug: "water-ch2-biosand".to_owned(),
            parent_slug: Some("water-handbook".to_owned()),
            doc_type: DocType::Chapter,
            title: "Biosand Filtration".to_owned(),
            subtitle: None,
            author: Some("Hydrology Team".to_owned()),
            published_year: Some(2025),
            language: "en".to_owned(),
            summary: Some("Slow sand filtration for household use.".to_owned()),
            content_format: ContentFormat::Markdown,
            body: md_body.into_bytes(),
            plain_text: "Biosand Filtration Layered gravel coarse sand biological schmutzdecke \
                biofilm remove turbidity and enteric bacteria."
                .to_owned(),
            toc_json: None,
            metadata_json: None,
            word_count: 350,
            taxonomy: vec!["survival/water".to_owned(), "filtration".to_owned()],
        });

        // Additional HTML articles to ensure realistic size & compression savings.
        for idx in 0..8 {
            let repeated = format!(
                "<p>Timber framing chapter {idx}: mortise and tenon joinery distributes roof loads \
                 across seasoned oak beams without requiring forged steel fasteners. Compacted \
                 rammed earth walls provide high thermal mass stabilizing diurnal swings.</p>"
            )
            .repeat(18);
            let body = format!("<article><h1>Shelter Technique {idx}</h1>{repeated}</article>");
            writer.add_document(DocumentInput {
                slug: format!("shelter-technique-{idx}"),
                parent_slug: None,
                doc_type: DocType::Article,
                title: format!("Shelter Technique {idx}"),
                subtitle: None,
                author: Some("Carpentry Guild".to_owned()),
                published_year: Some(2024),
                language: "en".to_owned(),
                summary: Some(format!("Timber & earth construction method {idx}.")),
                content_format: ContentFormat::Html,
                body: body.into_bytes(),
                plain_text: format!(
                    "Shelter Technique {idx} Timber framing mortise and tenon joinery oak beams \
                     rammed earth thermal mass"
                ),
                toc_json: None,
                metadata_json: None,
                word_count: 300,
                taxonomy: vec!["shelter/carpentry".to_owned()],
            });
        }

        // VideoRef document storing rendered transcript HTML (matching `build_video_pack`).
        let video_transcript_html = "<section class=\"video-transcript\">\
            <ol class=\"vtt-cues\">\
            <li data-start=\"00:00:05\">Dig a shallow catchment basin and anchor clear polyethylene film.</li>\
            <li data-start=\"00:00:18\">Place a weighted pebble directly above the cup for condensate drip.</li>\
            </ol></section>";
        writer.add_document(DocumentInput {
            slug: "video-solar-still".to_owned(),
            parent_slug: Some("water-ch1-sodis".to_owned()),
            doc_type: DocType::Video,
            title: "Solar Still Construction Walkthrough".to_owned(),
            subtitle: None,
            author: Some("Archival Guild".to_owned()),
            published_year: Some(2026),
            language: "en".to_owned(),
            summary: Some("Video demonstration of pit condensation.".to_owned()),
            content_format: ContentFormat::VideoRef,
            body: video_transcript_html.as_bytes().to_vec(),
            plain_text: "Dig a shallow catchment basin and anchor clear polyethylene film. \
                Place a weighted pebble directly above the cup for condensate drip."
                .to_owned(),
            toc_json: None,
            metadata_json: Some(
                r#"{"duration_sec":180,"media_path":"video/solar-still.mp4"}"#.to_owned(),
            ),
            word_count: 23,
            taxonomy: vec!["survival/water".to_owned()],
        });

        writer.finish().expect("finish fixture .perg");

        (
            pack_path,
            BuiltFixture {
                media_rel_path,
                media_hash,
                map_filename,
                map_hash,
                svg_bytes,
                raw_png_bytes,
            },
        )
    }

    fn assert_pack_contents_match(
        repacked_path: &Path,
        original_reader: &PackReader,
        fixture: &BuiltFixture,
    ) {
        let reader = PackReader::open(repacked_path, 2048, 4).expect("open repacked reader");

        // Pack metadata preserved.
        assert_eq!(reader.meta().pack_id, original_reader.meta().pack_id);
        assert_eq!(reader.meta().title, original_reader.meta().title);
        assert_eq!(
            reader.meta().description,
            original_reader.meta().description
        );
        assert_eq!(reader.meta().source_url, original_reader.meta().source_url);
        assert_eq!(reader.meta().license, original_reader.meta().license);
        assert_eq!(reader.meta().language, original_reader.meta().language);
        assert_eq!(reader.meta().media_tier, original_reader.meta().media_tier);
        assert_eq!(reader.meta().created_at, original_reader.meta().created_at);
        assert_eq!(
            reader.meta().document_count,
            original_reader.meta().document_count
        );

        // Documents, bodies, metadata, and taxonomies match.
        let slugs = [
            "water-handbook",
            "water-ch1-sodis",
            "water-ch2-biosand",
            "video-solar-still",
            "shelter-technique-0",
            "shelter-technique-7",
        ];
        for slug in slugs {
            let orig = original_reader
                .get_document_by_slug(slug)
                .expect("orig doc");
            let rep = reader.get_document_by_slug(slug).expect("repacked doc");
            assert_eq!(rep.title, orig.title);
            assert_eq!(rep.subtitle, orig.subtitle);
            assert_eq!(rep.author, orig.author);
            assert_eq!(rep.published_year, orig.published_year);
            assert_eq!(rep.language, orig.language);
            assert_eq!(rep.summary, orig.summary);
            assert_eq!(rep.doc_type, orig.doc_type);
            assert_eq!(rep.content_format, orig.content_format);
            assert_eq!(rep.toc_json, orig.toc_json);
            assert_eq!(rep.metadata_json, orig.metadata_json);
            assert_eq!(rep.word_count, orig.word_count);

            let orig_body = original_reader
                .read_document_body(&orig)
                .expect("orig body");
            let rep_body = reader.read_document_body(&rep).expect("repacked body");
            assert_eq!(rep_body, orig_body, "body mismatch for {slug}");

            let orig_taxa = original_reader
                .list_document_taxa(orig.doc_id)
                .expect("orig taxa");
            let rep_taxa = reader
                .list_document_taxa(rep.doc_id)
                .expect("repacked taxa");
            assert_eq!(rep_taxa, orig_taxa, "taxonomy mismatch for {slug}");
        }

        // Parent/child hierarchy preserved (2-level tree: handbook -> sodis -> video).
        let handbook = reader
            .get_document_by_slug("water-handbook")
            .expect("handbook");
        let children = reader
            .list_child_documents(handbook.doc_id)
            .expect("handbook children");
        let child_slugs: HashSet<String> = children.into_iter().map(|d| d.slug).collect();
        assert_eq!(
            child_slugs,
            HashSet::from(["water-ch1-sodis".to_owned(), "water-ch2-biosand".to_owned()])
        );

        let sodis = reader
            .get_document_by_slug("water-ch1-sodis")
            .expect("sodis");
        let sodis_children = reader
            .list_child_documents(sodis.doc_id)
            .expect("sodis children");
        assert_eq!(sodis_children.len(), 1);
        assert_eq!(sodis_children[0].slug, "video-solar-still");

        // Blobs and asset paths match.
        let (svg_mime, svg_data) = reader
            .get_asset_by_path("diagrams/solar-still.svg")
            .expect("svg asset");
        assert_eq!(svg_mime, "image/svg+xml");
        assert_eq!(svg_data, fixture.svg_bytes);

        let (png_mime, png_data) = reader
            .get_asset_by_path("images/thumbnail.png")
            .expect("png asset");
        assert_eq!(png_mime, "image/png");
        assert_eq!(png_data, fixture.raw_png_bytes);

        // FTS5 search matches expected HTML & Markdown terms and skips <script>/<style>.
        let sodis_hits = reader.search_fts("photolysis", 5).expect("search HTML");
        assert_eq!(sodis_hits.len(), 1);
        assert_eq!(sodis_hits[0].slug, "water-ch1-sodis");

        let biosand_hits = reader
            .search_fts("schmutzdecke", 5)
            .expect("search Markdown");
        assert_eq!(biosand_hits.len(), 1);
        assert_eq!(biosand_hits[0].slug, "water-ch2-biosand");

        assert!(
            reader
                .search_fts("hidden_script_marker", 5)
                .expect("search script")
                .is_empty(),
            "<script> contents must not be indexed into FTS5"
        );
        assert!(
            reader
                .search_fts("hidden_style_marker", 5)
                .expect("search style")
                .is_empty(),
            "<style> contents must not be indexed into FTS5"
        );

        // VideoRef transcript HTML spoken terms are searchable, while HTML tag/attribute tokens are not.
        let video_hits = reader
            .search_fts("polyethylene", 5)
            .expect("search VideoRef spoken term");
        assert_eq!(video_hits.len(), 1);
        assert_eq!(video_hits[0].slug, "video-solar-still");

        for html_noise in ["vtt", "cues", "transcript", "section"] {
            assert!(
                reader
                    .search_fts(html_noise, 5)
                    .expect("search VideoRef HTML attribute noise")
                    .is_empty(),
                "VideoRef HTML tag/attribute token '{html_noise}' must not be indexed into FTS5"
            );
        }

        // Companion media:* and map:* integrity chunks preserved with exact BLAKE3 digests.
        let conn = schema::open_readonly(repacked_path, 2048).expect("open raw conn");
        let media_hash: Vec<u8> = conn
            .query_row(
                "SELECT blake3_hash FROM integrity_chunks WHERE target = ?1",
                params![format!("media:{}", fixture.media_rel_path)],
                |r| r.get(0),
            )
            .expect("media integrity chunk");
        assert_eq!(media_hash.as_slice(), &fixture.media_hash[..]);

        let map_hash: Vec<u8> = conn
            .query_row(
                "SELECT blake3_hash FROM integrity_chunks WHERE target = ?1",
                params![format!("map:{}", fixture.map_filename)],
                |r| r.get(0),
            )
            .expect("map integrity chunk");
        assert_eq!(map_hash.as_slice(), &fixture.map_hash[..]);
    }

    #[test]
    fn repack_perg_fast_to_archive_lzma2_preserves_everything_and_verifies() {
        let dir = TempDirGuard::new("fast_to_archive");
        let (input_path, fixture) = build_fixture_pack(&dir.path, "field");
        let orig_reader = PackReader::open(&input_path, 2048, 4).expect("open original");

        // Place output in a sibling dir with matching companion files so verify_pack checks them too.
        let out_dir = TempDirGuard::new("fast_to_archive_out");
        let output_path = out_dir.path.join("field.perg");
        let dst_media = out_dir
            .path
            .join("field.media")
            .join(&fixture.media_rel_path);
        fs::create_dir_all(dst_media.parent().expect("dst media parent")).expect("mkdir");
        fs::copy(
            dir.path.join("field.media").join(&fixture.media_rel_path),
            &dst_media,
        )
        .expect("copy media");
        fs::copy(
            dir.path.join(&fixture.map_filename),
            out_dir.path.join(&fixture.map_filename),
        )
        .expect("copy map");

        let opts = RepackOptions {
            config: SolidBlockConfig {
                compression_level: 1, // Fast XZ preset for quick unit tests
                ..SolidBlockConfig::from_profile(CompressionProfile::Archive)
            },
            zdb: false,
            ..RepackOptions::default()
        };

        let report = repack_pack(&input_path, &output_path, &opts).expect("repack to archive");
        assert_eq!(report.documents_repacked, 12);
        assert_eq!(report.blobs_repacked, 2);
        assert_eq!(report.codec, BlockCodec::Lzma2);
        assert_eq!(report.fts_detail, FtsDetail::Column);
        assert!(!report.zdb);
        assert!(!report.root_hash.is_empty());
        assert_eq!(
            report.input_bytes,
            fs::metadata(&input_path).expect("stat input").len()
        );
        assert_eq!(
            report.output_bytes,
            fs::metadata(&output_path).expect("stat output").len()
        );
        assert!(!zdb::is_zdb_file(&output_path).expect("check not zdb"));

        // Verify solid_blocks actually used lzma2 codec.
        let conn = schema::open_readonly(&output_path, 2048).expect("open output conn");
        let codec: String = conn
            .query_row("SELECT codec FROM solid_blocks LIMIT 1", [], |r| r.get(0))
            .expect("query codec");
        assert_eq!(codec, "lzma2");
        drop(conn);

        let verify = verify_pack(&output_path).expect("verify archive pack");
        assert!(verify.is_ok(), "verify errors: {:?}", verify.errors);
        assert_eq!(verify.root_hash, report.root_hash);
        assert_eq!(verify.media_files_checked, 2);

        assert_pack_contents_match(&output_path, &orig_reader, &fixture);
    }

    #[test]
    fn repack_perg_to_zdb_is_smaller_verifies_and_reads_identically() {
        let dir = TempDirGuard::new("perg_to_zdb");
        let (input_path, fixture) = build_fixture_pack(&dir.path, "field");
        let orig_reader = PackReader::open(&input_path, 2048, 4).expect("open original");

        // Same stem (`field.perg.zdb`) shares `field.media/` and `alps-topo.pmtiles` directly!
        let output_zdb = dir.path.join("field.perg.zdb");
        let opts = RepackOptions {
            config: SolidBlockConfig {
                compression_level: 6,
                ..SolidBlockConfig::from_profile(CompressionProfile::Compact)
            },
            zdb: true,
            zdb_chunk_size: DEFAULT_ZDB_CHUNK_SIZE,
            zdb_level: 9,
        };

        let report = repack_pack(&input_path, &output_zdb, &opts).expect("repack to zdb");
        assert!(report.zdb);
        assert_eq!(report.codec, BlockCodec::Zstd);
        assert_eq!(report.fts_detail, FtsDetail::Column);
        assert_eq!(report.documents_repacked, 12);
        assert_eq!(report.blobs_repacked, 2);
        assert!(zdb::is_zdb_file(&output_zdb).expect("is_zdb_file"));
        assert!(
            report.output_bytes < report.input_bytes,
            "expected .perg.zdb ({}) to be smaller than original .perg ({})",
            report.output_bytes,
            report.input_bytes
        );

        let verify = verify_pack(&output_zdb).expect("verify .perg.zdb");
        assert!(verify.is_ok(), "verify errors: {:?}", verify.errors);
        assert_eq!(verify.root_hash, report.root_hash);
        assert_eq!(verify.media_files_checked, 2);

        assert_pack_contents_match(&output_zdb, &orig_reader, &fixture);
    }

    #[test]
    fn repack_zdb_back_to_perg_roundtrip_verifies_and_reads_identically() {
        let dir = TempDirGuard::new("zdb_to_perg");
        let (orig_perg, fixture) = build_fixture_pack(&dir.path, "field");
        let orig_reader = PackReader::open(&orig_perg, 2048, 4).expect("open original");

        let zdb_path = dir.path.join("field.perg.zdb");
        let to_zdb_opts = RepackOptions {
            config: SolidBlockConfig {
                compression_level: 3,
                ..SolidBlockConfig::from_profile(CompressionProfile::Compact)
            },
            zdb: true,
            zdb_chunk_size: DEFAULT_ZDB_CHUNK_SIZE,
            zdb_level: 3,
        };
        repack_pack(&orig_perg, &zdb_path, &to_zdb_opts).expect("repack perg -> zdb");
        assert!(zdb::is_zdb_file(&zdb_path).expect("is_zdb_file"));

        // Repack .perg.zdb back to a standard .perg file.
        let back_perg = dir.path.join("field-unpacked.perg");
        let dst_media = dir
            .path
            .join("field-unpacked.media")
            .join(&fixture.media_rel_path);
        fs::create_dir_all(dst_media.parent().expect("dst media parent")).expect("mkdir");
        fs::copy(
            dir.path.join("field.media").join(&fixture.media_rel_path),
            &dst_media,
        )
        .expect("copy media");

        let to_perg_opts = RepackOptions {
            config: SolidBlockConfig {
                compression_level: 3,
                ..SolidBlockConfig::from_profile(CompressionProfile::Fast)
            },
            zdb: false,
            ..RepackOptions::default()
        };
        let report = repack_pack(&zdb_path, &back_perg, &to_perg_opts).expect("repack zdb -> perg");
        assert!(!report.zdb);
        assert!(!zdb::is_zdb_file(&back_perg).expect("check not zdb"));
        assert_eq!(report.documents_repacked, 12);
        assert_eq!(report.blobs_repacked, 2);

        let verify = verify_pack(&back_perg).expect("verify round-tripped .perg");
        assert!(verify.is_ok(), "verify errors: {:?}", verify.errors);
        assert_eq!(verify.root_hash, report.root_hash);

        assert_pack_contents_match(&back_perg, &orig_reader, &fixture);
    }

    #[test]
    fn repack_in_place_for_perg_and_zdb_leaves_no_temp_files() {
        let dir = TempDirGuard::new("in_place");
        let (perg_path, fixture) = build_fixture_pack(&dir.path, "field");

        // Snapshot expected file entries in `dir` before in-place repack.
        let list_entries = |d: &Path| -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(d)
                .expect("read_dir")
                .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };

        // Keep an unmodified reference copy in a separate dir for comparison.
        let ref_dir = TempDirGuard::new("in_place_ref");
        let ref_perg = ref_dir.path.join("field.perg");
        fs::copy(&perg_path, &ref_perg).expect("copy ref");
        let ref_reader = PackReader::open(&ref_perg, 2048, 4).expect("open ref");

        let expected_perg_entries = list_entries(&dir.path);

        // 1. In-place `.perg` -> `.perg` (Fast -> Archive/LZMA2).
        let archive_opts = RepackOptions {
            config: SolidBlockConfig {
                compression_level: 1,
                ..SolidBlockConfig::from_profile(CompressionProfile::Archive)
            },
            zdb: false,
            ..RepackOptions::default()
        };
        let r1 = repack_pack(&perg_path, &perg_path, &archive_opts).expect("in-place .perg repack");
        assert_eq!(r1.codec, BlockCodec::Lzma2);
        assert!(!zdb::is_zdb_file(&perg_path).expect("still .perg"));
        assert_eq!(
            list_entries(&dir.path),
            expected_perg_entries,
            "temp files left behind after in-place .perg repack"
        );
        let v1 = verify_pack(&perg_path).expect("verify in-place .perg");
        assert!(v1.is_ok(), "verify errors: {:?}", v1.errors);
        assert_pack_contents_match(&perg_path, &ref_reader, &fixture);

        // 2. Create `.perg.zdb` and then repack it in place (`input == output`).
        let zdb_path = dir.path.join("field.perg.zdb");
        let initial_zdb_opts = RepackOptions {
            config: SolidBlockConfig {
                compression_level: 3,
                ..SolidBlockConfig::from_profile(CompressionProfile::Fast)
            },
            zdb: true,
            zdb_chunk_size: DEFAULT_ZDB_CHUNK_SIZE,
            zdb_level: 3,
        };
        repack_pack(&perg_path, &zdb_path, &initial_zdb_opts).expect("create initial .perg.zdb");
        let expected_zdb_entries = list_entries(&dir.path);

        let inplace_zdb_opts = RepackOptions {
            config: SolidBlockConfig {
                compression_level: 3,
                ..SolidBlockConfig::from_profile(CompressionProfile::Compact)
            },
            zdb: true,
            zdb_chunk_size: 32_768,
            zdb_level: 6,
        };
        let r2 = repack_pack(&zdb_path, &zdb_path, &inplace_zdb_opts).expect("in-place .perg.zdb");
        assert!(r2.zdb);
        assert_eq!(r2.fts_detail, FtsDetail::Column);
        assert!(zdb::is_zdb_file(&zdb_path).expect("still .perg.zdb"));
        assert_eq!(
            list_entries(&dir.path),
            expected_zdb_entries,
            "temp files left behind after in-place .perg.zdb repack"
        );
        let v2 = verify_pack(&zdb_path).expect("verify in-place .perg.zdb");
        assert!(v2.is_ok(), "verify errors: {:?}", v2.errors);
        assert_pack_contents_match(&zdb_path, &ref_reader, &fixture);
    }

    #[test]
    fn html_and_markdown_plain_text_extraction_handles_edge_cases() {
        let html = "<!-- ignored comment --><article>\
            <SCRIPT type=\"text/javascript\">var a = 1 < 2; console.log('nope');</SCRIPT>\
            <script/>leaked_token</script>\
            <Style>body { color: red; }</Style>\
            <style/>leaked_css_token</style>\
            <style-guide>Keep custom tag</style-guide>\
            <h1 title=\"a > b\">Tom &amp; Jerry</h1>\
            <p>Use <em>anti</em>biotic solutions in H<sub>2</sub>O.</p>\
            <p>Values: &lt;5&gt; &quot;ok&quot; &#39;yes&#39;&nbsp;now &amp;lt; and x < 5.</p>\
            </article>";
        let plain = extract_html_plain_text(html);
        assert_eq!(
            plain,
            "Keep custom tag Tom & Jerry Use antibiotic solutions in H2O. Values: <5> \"ok\" 'yes' now &lt; and x < 5."
        );
        assert!(!plain.contains("leaked_token"));
        assert!(!plain.contains("leaked_css_token"));

        let md = "# Heading One\n\n\
            Paragraph with **bold**, *italic*, `inline_code`, and [a link](https://example.org).\n\n\
            | Col A | Col B |\n| --- | --- |\n| Alpha | Beta |\n\n\
            <span>Inline HTML</span>\n";
        let md_plain = extract_markdown_plain_text(md);
        assert_eq!(
            md_plain,
            "Heading One Paragraph with bold, italic, inline_code, and a link. Col A Col B Alpha Beta Inline HTML"
        );
    }

    #[test]
    fn repack_preserves_dict_compressed_blobs() {
        let dir = TempDirGuard::new("dict_blob");
        let src_path = dir.path.join("dict_src.perg");
        let dst_path = dir.path.join("dict_dst.perg");

        // Build a minimal pack, then manually insert a Zstd dictionary and dict-compressed blob.
        let mut writer =
            PackWriter::create(&src_path, sample_meta_input(), SolidBlockConfig::default())
                .expect("create writer");
        writer.add_document(DocumentInput {
            slug: "doc-1".to_owned(),
            parent_slug: None,
            doc_type: DocType::Article,
            title: "Dict Blob Doc".to_owned(),
            subtitle: None,
            author: None,
            published_year: None,
            language: "en".to_owned(),
            summary: None,
            content_format: ContentFormat::Html,
            body: b"<p>Dictionary blob preservation test.</p>".to_vec(),
            plain_text: "Dictionary blob preservation test.".to_owned(),
            toc_json: None,
            metadata_json: None,
            word_count: 4,
            taxonomy: vec!["testing".to_owned()],
        });
        writer.finish().expect("finish base pack");

        let sample_payload =
            b"<svg><g id='layer'><rect x='0' y='0' width='100' height='50'/></g></svg>".repeat(20);
        let samples: Vec<&[u8]> = vec![&sample_payload[..]; 8];
        let dict_bytes = zstd::dict::from_samples(&samples, 4096).expect("train dict");
        let mut comp =
            zstd::bulk::Compressor::with_dictionary(3, &dict_bytes).expect("dict compressor");
        let compressed = comp.compress(&sample_payload).expect("compress with dict");
        let payload_hash = blake3::hash(&sample_payload);

        {
            let conn = Connection::open(&src_path).expect("open rw");
            conn.execute(
                "INSERT INTO zstd_dicts (dict_id, dict) VALUES (42, ?1)",
                params![&dict_bytes],
            )
            .expect("insert dict");
            conn.execute(
                "INSERT INTO blobs (hash, mime_type, encoding, dict_id, raw_size, data)
                 VALUES (?1, 'image/svg+xml', 'zstd', 42, ?2, ?3)",
                params![
                    &payload_hash.as_bytes()[..],
                    sample_payload.len() as i64,
                    &compressed,
                ],
            )
            .expect("insert dict blob");
            let blob_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO asset_paths (path, blob_id) VALUES ('diagrams/dict.svg', ?1)",
                params![blob_id],
            )
            .expect("map dict asset");
        }

        let report = repack_pack(&src_path, &dst_path, &RepackOptions::default())
            .expect("repack with dict blob");
        assert_eq!(report.blobs_repacked, 1);

        let verify = verify_pack(&dst_path).expect("verify repacked dict blob pack");
        assert!(verify.is_ok(), "verify errors: {:?}", verify.errors);

        let reader = PackReader::open(&dst_path, 2048, 4).expect("open repacked");
        let (mime, bytes) = reader
            .get_asset_by_path("diagrams/dict.svg")
            .expect("get dict asset");
        assert_eq!(mime, "image/svg+xml");
        assert_eq!(bytes, sample_payload);
    }

    #[test]
    fn repack_rejects_invalid_zdb_chunk_size_without_leaving_temp_files() {
        let dir = TempDirGuard::new("bad_chunk_size");
        let (perg_path, _fixture) = build_fixture_pack(&dir.path, "field");
        let output_path = dir.path.join("out.perg.zdb");

        let opts = RepackOptions {
            zdb: true,
            zdb_chunk_size: 12_345, // not power of two
            ..RepackOptions::default()
        };
        let err = repack_pack(&perg_path, &output_path, &opts)
            .expect_err("invalid zdb_chunk_size must fail");
        assert!(matches!(err, PergamonError::InvalidPack(_)));
        assert!(!output_path.exists());
    }

    #[test]
    fn repack_rejects_corrupted_raw_blob_with_integrity_mismatch_without_touching_output() {
        let dir = TempDirGuard::new("corrupt_raw_blob");
        let (perg_path, fixture) = build_fixture_pack(&dir.path, "field");

        // Flip a single bit in the stored Raw PNG blob without updating `blobs.hash`.
        {
            let conn = Connection::open(&perg_path).expect("open rw to corrupt blob");
            let mut corrupted = fixture.raw_png_bytes.clone();
            corrupted[10] ^= 0x01;
            let updated = conn
                .execute(
                    "UPDATE blobs SET data = ?1 WHERE encoding = 'raw'",
                    params![&corrupted],
                )
                .expect("corrupt raw blob");
            assert_eq!(updated, 1);
        }

        // Pre-populate a sentinel file at `output_path` to verify it is left untouched on failure.
        let output_path = dir.path.join("existing_output.perg");
        let sentinel = b"EXISTING-OUTPUT-SENTINEL-MUST-NOT-BE-OVERWRITTEN";
        fs::write(&output_path, sentinel).expect("write sentinel");

        let err = repack_pack(&perg_path, &output_path, &RepackOptions::default())
            .expect_err("bit-flipped Raw blob must fail repack");
        assert!(
            matches!(
                err,
                PergamonError::IntegrityMismatch { ref target, .. } if target.starts_with("blob:")
            ),
            "expected IntegrityMismatch for blob, got: {err:?}"
        );
        assert_eq!(
            fs::read(&output_path).expect("read sentinel"),
            sentinel,
            "existing output file must not be modified when repack fails"
        );
    }

    #[test]
    fn repack_transitions_full_keywords_metadata_full_cleanly() {
        let dir = TempDirGuard::new("index_mode_transitions");
        let (pack_path, _fixture) = build_fixture_pack(&dir.path, "field");

        let verify_ok = |path: &Path, expected_mode: IndexMode| {
            let report = verify_pack(path).expect("verify_pack");
            assert!(
                report.is_ok(),
                "mode {expected_mode} verify_pack errors: {:?}",
                report.errors
            );
            let conn = schema::open_readonly(path, 1024).expect("open_readonly");
            let stored_mode: Option<String> = conn
                .query_row(
                    "SELECT value FROM pack_meta WHERE key = 'index_mode'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .expect("query index_mode");
            if expected_mode == IndexMode::Full {
                assert_eq!(stored_mode, None);
            } else {
                assert_eq!(
                    stored_mode.as_deref(),
                    Some(expected_mode.to_string().as_str())
                );
            }
        };

        let kw_opts = RepackOptions {
            config: SolidBlockConfig {
                index_mode: IndexMode::Keywords,
                ..SolidBlockConfig::default()
            },
            ..RepackOptions::default()
        };
        let r_kw = repack_pack(&pack_path, &pack_path, &kw_opts).expect("repack to Keywords");
        assert_eq!(r_kw.index_mode, IndexMode::Keywords);
        verify_ok(&pack_path, IndexMode::Keywords);

        let kw_reader = PackReader::open(&pack_path, 1024, 4).expect("open Keywords pack");
        assert!(
            !kw_reader
                .search_fts("gravel", 5)
                .expect("search bold term")
                .is_empty()
        );
        drop(kw_reader);

        let meta_opts = RepackOptions {
            config: SolidBlockConfig {
                index_mode: IndexMode::Metadata,
                ..SolidBlockConfig::default()
            },
            ..RepackOptions::default()
        };
        let r_meta = repack_pack(&pack_path, &pack_path, &meta_opts).expect("repack to Metadata");
        assert_eq!(r_meta.index_mode, IndexMode::Metadata);
        verify_ok(&pack_path, IndexMode::Metadata);

        let meta_reader = PackReader::open(&pack_path, 1024, 4).expect("open Metadata pack");
        assert!(
            !meta_reader
                .search_fts("Biosand", 5)
                .expect("search heading")
                .is_empty()
        );
        drop(meta_reader);

        let full_opts = RepackOptions {
            config: SolidBlockConfig {
                index_mode: IndexMode::Full,
                ..SolidBlockConfig::default()
            },
            ..RepackOptions::default()
        };
        let r_full = repack_pack(&pack_path, &pack_path, &full_opts).expect("repack back to Full");
        assert_eq!(r_full.index_mode, IndexMode::Full);
        verify_ok(&pack_path, IndexMode::Full);

        let full_reader = PackReader::open(&pack_path, 1024, 4).expect("open Full pack");
        assert!(
            !full_reader
                .search_fts("schmutzdecke", 5)
                .expect("full body search restored")
                .is_empty()
        );
        assert!(
            full_reader
                .search_fts("hidden_script_marker", 5)
                .expect("script still excluded")
                .is_empty()
        );
    }
}

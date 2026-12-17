//! Bounded-RAM solid-block `.perg` reader with LRU block caching and FTS5 search.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use lzma_rust2::XzReader;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter, types::Value};

use crate::error::{PergamonError, Result};
use crate::pack::schema;
use crate::pack::types::{
    BlobEncoding, BlockCodec, ContentFormat, DocType, DocumentRecord, MAX_STORED_BLOB_BYTES,
    PackMeta, SearchHit, load_zstd_dicts_bounded,
};
pub use crate::pack::types::{MAX_BLOB_RAW_BYTES, MAX_SOLID_BLOCK_RAW_BYTES};

/// Maximum number of alphanumeric tokens accepted by [`sanitize_fts_query`].
pub const MAX_FTS_QUERY_TOKENS: usize = 64;

/// Process-local unique identifier assigned to each opened [`PackReader`] for [`SharedBlockCache`] keying.
static NEXT_READER_ID: AtomicU64 = AtomicU64::new(1);

/// Byte-bounded LRU cache for decompressed `solid_blocks` payloads.
#[derive(Debug)]
pub struct BlockLruCache {
    max_bytes: usize,
    current_bytes: usize,
    tick: u64,
    entries: HashMap<i64, (Arc<Vec<u8>>, u64)>,
}

impl BlockLruCache {
    /// Creates a new cache capped at `max_bytes` decompressed bytes.
    ///
    /// When `max_bytes == 0`, caching is bypassed completely.
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            current_bytes: 0,
            tick: 0,
            entries: HashMap::new(),
        }
    }

    /// Returns a cached block if present and updates its recency timestamp.
    pub fn get(&mut self, block_id: i64) -> Option<Arc<Vec<u8>>> {
        if self.max_bytes == 0 {
            return None;
        }
        let entry = self.entries.get_mut(&block_id)?;
        self.tick = self.tick.saturating_add(1);
        entry.1 = self.tick;
        Some(Arc::clone(&entry.0))
    }

    /// Inserts a decompressed block, evicting least-recently-used entries until
    /// `current_bytes <= max_bytes`.
    pub fn insert(&mut self, block_id: i64, data: Arc<Vec<u8>>) {
        let len = cached_block_bytes(&data);
        if self.max_bytes == 0 || len > self.max_bytes {
            return;
        }

        if let Some((old, _)) = self.entries.remove(&block_id) {
            self.current_bytes = self.current_bytes.saturating_sub(cached_block_bytes(&old));
        }

        self.tick = self.tick.saturating_add(1);
        self.entries.insert(block_id, (data, self.tick));
        self.current_bytes += len;

        while self.current_bytes > self.max_bytes {
            let Some(&lru_id) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, ts))| *ts)
                .map(|(id, _)| id)
            else {
                break;
            };
            if let Some((evicted, _)) = self.entries.remove(&lru_id) {
                self.current_bytes = self
                    .current_bytes
                    .saturating_sub(cached_block_bytes(&evicted));
            }
        }
    }

    /// Returns `(entries, current_bytes)` currently held in the cache.
    #[must_use]
    pub fn stats(&self) -> (usize, usize) {
        (self.entries.len(), self.current_bytes)
    }
}

/// Cache key identifying a solid block within a specific [`PackReader`] instance.
type SharedBlockKey = (u64, i64);

/// Cached decompressed solid block paired with its last-access LRU tick.
type CachedBlockEntry = (Arc<Vec<u8>>, u64);

/// Global byte-bounded LRU map keyed by `(reader_id, block_id)`.
#[derive(Debug)]
struct GlobalBlockLru {
    max_bytes: usize,
    current_bytes: usize,
    tick: u64,
    entries: HashMap<SharedBlockKey, CachedBlockEntry>,
}

impl GlobalBlockLru {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            current_bytes: 0,
            tick: 0,
            entries: HashMap::new(),
        }
    }

    fn get(&mut self, key: (u64, i64)) -> Option<Arc<Vec<u8>>> {
        if self.max_bytes == 0 {
            return None;
        }
        let entry = self.entries.get_mut(&key)?;
        self.tick = self.tick.saturating_add(1);
        entry.1 = self.tick;
        Some(Arc::clone(&entry.0))
    }

    fn insert(&mut self, key: (u64, i64), data: Arc<Vec<u8>>) {
        let len = cached_block_bytes(&data);
        if self.max_bytes == 0 || len > self.max_bytes {
            return;
        }

        if let Some((old, _)) = self.entries.remove(&key) {
            self.current_bytes = self.current_bytes.saturating_sub(cached_block_bytes(&old));
        }

        self.tick = self.tick.saturating_add(1);
        self.entries.insert(key, (data, self.tick));
        self.current_bytes += len;

        while self.current_bytes > self.max_bytes {
            let Some(&lru_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, ts))| *ts)
                .map(|(k, _)| k)
            else {
                break;
            };
            if let Some((evicted, _)) = self.entries.remove(&lru_key) {
                self.current_bytes = self
                    .current_bytes
                    .saturating_sub(cached_block_bytes(&evicted));
            }
        }
    }

    fn stats(&self) -> (usize, usize) {
        (self.entries.len(), self.current_bytes)
    }
}

/// Accounts for the full heap allocation of a cached block buffer (`capacity.max(len)`).
fn cached_block_bytes(data: &Vec<u8>) -> usize {
    data.capacity().max(data.len())
}

/// Thread-safe global byte-bounded LRU cache shared across multiple [`PackReader`] instances.
///
/// Keyed by `(reader_id, block_id)` so multiple mounted packs share a single RAM budget
/// without cross-pack block ID collisions.
#[derive(Clone, Debug)]
pub struct SharedBlockCache(Arc<Mutex<GlobalBlockLru>>);

impl SharedBlockCache {
    /// Creates a new shared block cache capped at `max_bytes` decompressed bytes.
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self(Arc::new(Mutex::new(GlobalBlockLru::new(max_bytes))))
    }

    /// Returns `(entries, current_bytes)` currently held in the shared cache.
    #[must_use]
    pub fn stats(&self) -> (usize, usize) {
        self.lock().stats()
    }

    fn get(&self, reader_id: u64, block_id: i64) -> Option<Arc<Vec<u8>>> {
        self.lock().get((reader_id, block_id))
    }

    fn insert(&self, reader_id: u64, block_id: i64, data: Arc<Vec<u8>>) {
        self.lock().insert((reader_id, block_id), data);
    }

    fn lock(&self) -> MutexGuard<'_, GlobalBlockLru> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Optional SQL-level facet filters for [`PackReader::search_fts_filtered`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PackSearchFilter<'a> {
    pub taxon: Option<&'a str>,
    pub doc_type: Option<DocType>,
    pub language: Option<&'a str>,
}

/// Sanitizes raw user input into a safe SQLite FTS5 query string.
///
/// Splits on non-alphanumeric characters, caps at [`MAX_FTS_QUERY_TOKENS`] (64) tokens,
/// wraps each token in double quotes (`"tok"`), and joins them with spaces (implicit
/// FTS5 `AND`) so punctuation such as `C++`, `first-aid`, `foo:bar`, or unmatched quotes
/// never triggers SQLite FTS5 syntax errors. Returns `None` if no alphanumeric tokens remain.
#[must_use]
/// Extracts up to 6 distinct lowercase alphanumeric search terms from an FTS5 `MATCH`
/// expression so `execute_fts_match` can rank exact/partial title matches ahead of
/// body-only matches before `LIMIT` — critical for compact packs built with `detail=none`
/// where SQLite FTS5 `bm25()` returns tied scores across matching rows.
fn extract_title_ranking_terms(match_expr: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for raw_part in match_expr.split_whitespace() {
        let trimmed = raw_part.trim_matches(|c: char| matches!(c, '(' | ')' | '"' | '*' | ','));
        if trimmed.is_empty()
            || matches!(trimmed, "AND" | "OR" | "NOT" | "NEAR")
            || trimmed.starts_with("NEAR/")
        {
            continue;
        }
        // Strip optional FTS5 column qualifier such as `title:"foo"`.
        let value_part = match trimmed.split_once(':') {
            Some((col, rest))
                if matches!(
                    col.to_ascii_lowercase().as_str(),
                    "title" | "summary" | "body_text" | "keywords" | "author"
                ) =>
            {
                rest
            }
            _ => trimmed,
        };
        for tok in value_part.split(|c: char| !c.is_alphanumeric()) {
            let lower = tok.to_ascii_lowercase();
            if lower.len() < 2 || matches!(lower.as_str(), "and" | "or" | "not") {
                continue;
            }
            if !terms.contains(&lower) {
                terms.push(lower);
                if terms.len() >= 6 {
                    return terms;
                }
            }
        }
    }
    terms
}

pub fn sanitize_fts_query(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut count = 0usize;
    for tok in raw.split(|c: char| !c.is_alphanumeric()) {
        if tok.is_empty() {
            continue;
        }
        if count >= MAX_FTS_QUERY_TOKENS {
            break;
        }
        if count > 0 {
            out.push(' ');
        }
        out.push('"');
        out.push_str(tok);
        out.push('"');
        count += 1;
    }
    if count == 0 { None } else { Some(out) }
}

/// Maximum LZMA2/XZ decoder memory limit in KiB (17 MiB: covers the 16 MiB
/// `MAX_SOLID_BLOCK_RAW_BYTES` bound plus decoder overhead while blocking 32/64 MiB+
/// XZ header dictionary OOM attacks before allocation to stay within Pi 3 `< 64 MiB` RSS).
const MAX_LZMA2_DECODER_MEM_KB: u32 = 17 * 1024;

/// Maximum stored compressed byte length permitted for a `solid_blocks.data` cell before
/// materializing it from SQLite (`MAX_SOLID_BLOCK_RAW_BYTES` + 64 KiB framing headroom).
const MAX_STORED_SOLID_BLOCK_BYTES: usize = MAX_SOLID_BLOCK_RAW_BYTES + 64 * 1024;

/// Thread-safe, bounded-RAM random-access reader for `.perg` v1 archives.
pub struct PackReader {
    reader_id: u64,
    meta: PackMeta,
    dicts: HashMap<i64, Vec<u8>>,
    has_codec_column: bool,
    conn: Mutex<Connection>,
    cache: SharedBlockCache,
}

/// Sort order for topic catalog browsing.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum TopicSort {
    #[default]
    Featured,
    TitleAsc,
    TitleDesc,
    AuthorAsc,
    Longest,
    Shortest,
    YearDesc,
    YearAsc,
    Relevance,
}

/// Filter and sort options for [`PackReader::query_documents_by_taxon`].
#[derive(Clone, Debug, Default)]
pub struct TopicQueryOptions<'a> {
    pub doc_types: Option<&'a [DocType]>,
    pub language: Option<&'a str>,
    /// Optional author substring filter (all whitespace-separated terms must match `author`).
    pub author: Option<&'a str>,
    /// Optional single ASCII letter `"A"`..`"Z"` or `"#"` for non-alphabetic titles.
    pub letter: Option<&'a str>,
    /// Optional in-topic search text (uses FTS5 when sanitizable).
    pub search: Option<&'a str>,
    pub sort: TopicSort,
}

impl PackReader {
    /// Opens an existing `.perg` archive in read-only mode with bounded SQLite page cache
    /// and a private solid-block LRU cache sized to `block_lru_mb` megabytes.
    pub fn open(path: &Path, sqlite_cache_kb: usize, block_lru_mb: usize) -> Result<Self> {
        let block_lru_bytes = block_lru_mb.saturating_mul(1024 * 1024);
        Self::open_with_lru_bytes(path, sqlite_cache_kb, block_lru_bytes)
    }

    /// Opens an existing `.perg` archive with an exact byte cap for a private solid-block LRU cache.
    pub fn open_with_lru_bytes(
        path: &Path,
        sqlite_cache_kb: usize,
        block_lru_bytes: usize,
    ) -> Result<Self> {
        Self::open_with_shared_cache(
            path,
            sqlite_cache_kb,
            SharedBlockCache::new(block_lru_bytes),
        )
    }

    /// Opens an existing `.perg` archive sharing a global [`SharedBlockCache`] across readers.
    pub fn open_with_shared_cache(
        path: &Path,
        sqlite_cache_kb: usize,
        cache: SharedBlockCache,
    ) -> Result<Self> {
        let conn = schema::open_readonly(path, sqlite_cache_kb)?;
        let meta = PackMeta::read_from_conn(&conn)?;
        let dicts = load_zstd_dicts_bounded(&conn)?;
        let has_codec_column = schema::has_solid_blocks_codec_column(&conn)?;
        let reader_id = NEXT_READER_ID.fetch_add(1, Ordering::Relaxed);

        Ok(Self {
            reader_id,
            meta,
            dicts,
            has_codec_column,
            conn: Mutex::new(conn),
            cache,
        })
    }

    /// Returns the pack-level metadata loaded from `pack_meta`.
    #[must_use]
    pub fn meta(&self) -> &PackMeta {
        &self.meta
    }

    /// Returns `(entries, current_bytes)` currently held in the solid-block LRU cache.
    pub fn cache_stats(&self) -> (usize, usize) {
        self.cache.stats()
    }

    /// Looks up a document record by its unique `slug`.
    pub fn get_document_by_slug(&self, slug: &str) -> Result<DocumentRecord> {
        let conn = self.lock_conn();
        let row = conn
            .query_row(
                "SELECT doc_id, slug, parent_doc_id, doc_type, title, subtitle, author,
                        published_year, language, summary, content_format,
                        block_id, block_offset, block_length, toc_json, metadata_json, word_count
                 FROM documents
                 WHERE slug = ?1",
                params![slug],
                raw_document_from_row,
            )
            .optional()?;

        let raw = row.ok_or_else(|| PergamonError::NotFound(format!("document '{slug}'")))?;
        raw.into_record()
    }

    /// Reads and slices the decompressed body bytes for `doc`.
    ///
    /// Returns an empty `Vec` if `doc.block_id` is `None`.
    pub fn read_document_body(&self, doc: &DocumentRecord) -> Result<Vec<u8>> {
        let Some(block_id) = doc.block_id else {
            return Ok(Vec::new());
        };

        let offset = doc.block_offset.ok_or_else(|| {
            PergamonError::InvalidPack(format!("document '{}' missing block_offset", doc.slug))
        })?;
        let length = doc.block_length.ok_or_else(|| {
            PergamonError::InvalidPack(format!("document '{}' missing block_length", doc.slug))
        })?;

        let start = usize::try_from(offset).map_err(|_| {
            PergamonError::InvalidPack(format!("document '{}' block_offset overflow", doc.slug))
        })?;
        let len = usize::try_from(length).map_err(|_| {
            PergamonError::InvalidPack(format!("document '{}' block_length overflow", doc.slug))
        })?;
        let end = start.checked_add(len).ok_or_else(|| {
            PergamonError::InvalidPack(format!("document '{}' block range overflow", doc.slug))
        })?;

        let block = self.load_solid_block(block_id)?;
        block.get(start..end).map(ToOwned::to_owned).ok_or_else(|| {
            PergamonError::InvalidPack(format!(
                "document '{}' slice {start}..{end} out of bounds for block {block_id} ({} bytes)",
                doc.slug,
                block.len()
            ))
        })
    }

    /// Fetches an asset by its pack-relative `path`, returning `(mime_type, raw_bytes)`.
    pub fn get_asset_by_path(&self, path: &str) -> Result<(String, Vec<u8>)> {
        let max_stored_i64 = i64::try_from(MAX_STORED_BLOB_BYTES).unwrap_or(i64::MAX);
        let row = {
            let conn = self.lock_conn();
            conn.query_row(
                "SELECT b.mime_type, b.encoding, b.dict_id, b.raw_size, LENGTH(b.data),
                        CASE WHEN LENGTH(b.data) <= ?2 THEN b.data ELSE NULL END
                 FROM asset_paths a
                 JOIN blobs b ON b.blob_id = a.blob_id
                 WHERE a.path = ?1",
                params![path, max_stored_i64],
                |r| {
                    Ok(RawAssetRow {
                        mime_type: r.get(0)?,
                        encoding: r.get(1)?,
                        dict_id: r.get(2)?,
                        raw_size: r.get(3)?,
                        data_len: r.get(4)?,
                        data: r.get(5)?,
                    })
                },
            )
            .optional()?
        };

        let raw = row.ok_or_else(|| PergamonError::NotFound(format!("asset '{path}'")))?;

        let declared_raw_size = usize::try_from(raw.raw_size).map_err(|_| {
            PergamonError::InvalidPack(format!(
                "asset '{path}' has invalid raw_size {}",
                raw.raw_size
            ))
        })?;
        if declared_raw_size > MAX_BLOB_RAW_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                "asset '{path}' raw_size {declared_raw_size} exceeds maximum allowed {MAX_BLOB_RAW_BYTES} bytes"
            )));
        }

        let Some(data) = raw.data else {
            return Err(PergamonError::InvalidPack(format!(
                "asset '{path}' stored blob length {} exceeds maximum allowed {MAX_STORED_BLOB_BYTES} bytes",
                raw.data_len
            )));
        };

        let encoding = BlobEncoding::from_str(&raw.encoding)?;
        let raw_bytes = match encoding {
            BlobEncoding::Raw => {
                if data.len() != declared_raw_size {
                    return Err(PergamonError::InvalidPack(format!(
                        "asset '{path}' raw blob size mismatch: declared {declared_raw_size} bytes, got {} bytes",
                        data.len()
                    )));
                }
                data
            }
            BlobEncoding::Zstd => {
                decompress_zstd(&data, raw.dict_id, &self.dicts, declared_raw_size)?
            }
        };

        Ok((raw.mime_type, raw_bytes))
    }

    /// Searches `fts_documents` ordered by `bm25(fts_documents)` ascending, up to `limit` hits.
    ///
    /// Applies [`sanitize_fts_query`] to arbitrary user queries so punctuation like `C++`,
    /// `first-aid`, or `foo:bar` never triggers SQLite FTS5 syntax errors. Structured column
    /// queries targeting real `fts_documents` columns (e.g. `tags:medicine`) and quoted `OR`
    /// keyword queries remain supported with safe fallback.
    pub fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        if query.trim().is_empty() || limit == 0 {
            return Ok(Vec::new());
        }

        let trimmed = query.trim();
        if let Some((col, val)) = parse_structured_column_query(trimmed) {
            match self.execute_fts_match(trimmed, PackSearchFilter::default(), limit) {
                Ok(hits) => return Ok(hits),
                Err(PergamonError::Sqlite(_)) => {}
                Err(err) => return Err(err),
            }

            if let Some(col_expr) = sanitize_column_fts_query(col, val) {
                match self.execute_fts_match(&col_expr, PackSearchFilter::default(), limit) {
                    Ok(hits) => return Ok(hits),
                    Err(PergamonError::Sqlite(_)) => {}
                    Err(err) => return Err(err),
                }
            }

            let Some(sanitized_val) = sanitize_fts_query(val) else {
                return Ok(Vec::new());
            };
            return self.execute_fts_match(&sanitized_val, PackSearchFilter::default(), limit);
        }

        if is_structured_fts_query(trimmed) {
            match self.execute_fts_match(trimmed, PackSearchFilter::default(), limit) {
                Ok(hits) => return Ok(hits),
                Err(PergamonError::Sqlite(_)) => {}
                Err(err) => return Err(err),
            }
        }

        let Some(sanitized) = sanitize_fts_query(trimmed) else {
            return Ok(Vec::new());
        };
        self.execute_fts_match(&sanitized, PackSearchFilter::default(), limit)
    }

    /// Searches `fts_documents` with SQL-level `taxon`, `doc_type`, and `language` filters,
    /// eliminating N+1 taxon lookups. Always sanitizes `query` via [`sanitize_fts_query`].
    pub fn search_fts_filtered(
        &self,
        query: &str,
        filter: PackSearchFilter<'_>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(sanitized) = sanitize_fts_query(query) else {
            return Ok(Vec::new());
        };
        self.execute_fts_match(&sanitized, filter, limit)
    }

    fn execute_fts_match(
        &self,
        match_expr: &str,
        filter: PackSearchFilter<'_>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let mut sql = String::from(
            "SELECT d.doc_id, d.slug, d.title, d.author, d.doc_type, d.summary,
                    bm25(fts_documents, 10.0, 5.0, 1.0, 3.0) AS score
             FROM fts_documents
             JOIN documents d ON d.doc_id = fts_documents.rowid
             WHERE fts_documents MATCH ?1",
        );
        let mut bind_values: Vec<Value> = vec![Value::Text(match_expr.to_owned())];

        if let Some(taxon) = filter.taxon.map(str::trim).filter(|s| !s.is_empty()) {
            let (range_start, range_end) = taxon_range_bounds(taxon);
            let p1 = bind_values.len() + 1;
            let p2 = p1 + 1;
            let p3 = p1 + 2;
            sql.push_str(&format!(
                " AND EXISTS (SELECT 1 FROM document_taxonomy dt \
                 WHERE dt.doc_id = d.doc_id \
                 AND (dt.taxon_slug = ?{p1} OR (dt.taxon_slug >= ?{p2} AND dt.taxon_slug < ?{p3})))"
            ));
            bind_values.push(Value::Text(taxon.to_owned()));
            bind_values.push(Value::Text(range_start));
            bind_values.push(Value::Text(range_end));
        }

        if let Some(doc_type) = filter.doc_type {
            let p = bind_values.len() + 1;
            sql.push_str(&format!(" AND d.doc_type = ?{p}"));
            bind_values.push(Value::Text(doc_type.to_string()));
        }

        if let Some(lang) = filter.language.map(str::trim).filter(|s| !s.is_empty()) {
            let p = bind_values.len() + 1;
            sql.push_str(&format!(" AND LOWER(d.language) = LOWER(?{p})"));
            bind_values.push(Value::Text(lang.to_owned()));
        }

        let title_terms = extract_title_ranking_terms(match_expr);
        let order_expr = if title_terms.is_empty() {
            "score ASC".to_owned()
        } else {
            let full_phrase = title_terms.join(" ");
            let p_full = bind_values.len() + 1;
            bind_values.push(Value::Text(full_phrase));

            let mut expr = format!(
                "(CASE WHEN LOWER(d.title) = ?{p_full} THEN -100.0 \
                 WHEN INSTR(LOWER(d.title), ?{p_full}) > 0 THEN -40.0 \
                 ELSE 0.0 END"
            );
            for term in &title_terms {
                let p_term = bind_values.len() + 1;
                bind_values.push(Value::Text(term.clone()));
                expr.push_str(&format!(
                    " + CASE WHEN INSTR(LOWER(d.title), ?{p_term}) > 0 THEN -15.0 ELSE 0.0 END"
                ));
            }
            expr.push_str(" + score) ASC");
            expr
        };

        let limit_param = bind_values.len() + 1;
        sql.push_str(&format!(" ORDER BY {order_expr} LIMIT ?{limit_param}"));
        bind_values.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));

        let conn = self.lock_conn();
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(bind_values.iter()))?;
        let mut hits = Vec::new();
        while let Some(row) = rows.next()? {
            let doc_type_str: String = row.get(4)?;
            hits.push(SearchHit {
                doc_id: row.get(0)?,
                slug: row.get(1)?,
                title: row.get(2)?,
                author: row.get(3)?,
                doc_type: DocType::from_str(&doc_type_str)?,
                summary: row.get(5)?,
                score: row.get(6)?,
            });
        }
        Ok(hits)
    }

    /// Lists distinct documents matching exact `taxon_slug` or subtopic prefix `"{taxon_slug}/..."`,
    /// ordered by `title ASC` with pagination using a B-tree index range scan.
    pub fn list_documents_by_taxon(
        &self,
        taxon_slug: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<DocumentRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let (range_start, range_end) = taxon_range_bounds(taxon_slug);
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let offset_i64 = i64::try_from(offset).unwrap_or(i64::MAX);

        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT d.doc_id, d.slug, d.parent_doc_id, d.doc_type, d.title, d.subtitle,
                             d.author, d.published_year, d.language, d.summary, d.content_format,
                             d.block_id, d.block_offset, d.block_length, d.toc_json,
                             d.metadata_json, d.word_count
             FROM documents d
             JOIN document_taxonomy dt ON dt.doc_id = d.doc_id
             WHERE dt.taxon_slug = ?1 OR (dt.taxon_slug >= ?2 AND dt.taxon_slug < ?3)
             ORDER BY d.title ASC
             LIMIT ?4 OFFSET ?5",
        )?;

        let mut rows = stmt.query(params![
            taxon_slug,
            range_start,
            range_end,
            limit_i64,
            offset_i64
        ])?;
        let mut docs = Vec::new();
        while let Some(row) = rows.next()? {
            docs.push(raw_document_from_row(row)?.into_record()?);
        }
        Ok(docs)
    }

    /// Fast index-backed variant of [`list_documents_by_taxon`] for interactive topic
    /// browsing. Stops after `limit` B-tree hits in `document_taxonomy(taxon_slug)`
    /// without full-scanning and sorting hundreds of thousands of rows by `d.title`.
    pub fn list_documents_by_taxon_fast(
        &self,
        taxon_slug: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<DocumentRecord>> {
        self.list_documents_by_taxon_fast_filtered(taxon_slug, None, limit, offset)
    }

    /// Fast index-backed variant of [`list_documents_by_taxon`] with an optional
    /// `doc_type` whitelist (`None` returns all document types).
    pub fn list_documents_by_taxon_fast_filtered(
        &self,
        taxon_slug: &str,
        doc_types: Option<&[DocType]>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<DocumentRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if matches!(doc_types, Some([])) {
            return Ok(Vec::new());
        }

        let (range_start, range_end) = taxon_range_bounds(taxon_slug);
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let offset_i64 = i64::try_from(offset).unwrap_or(i64::MAX);

        let conn = self.lock_conn();
        let mut docs = Vec::new();

        match doc_types {
            None => {
                let mut stmt = conn.prepare(
                    "SELECT d.doc_id, d.slug, d.parent_doc_id, d.doc_type, d.title, d.subtitle,
                            d.author, d.published_year, d.language, d.summary, d.content_format,
                            d.block_id, d.block_offset, d.block_length, d.toc_json,
                            d.metadata_json, d.word_count
                     FROM documents d
                     WHERE d.doc_id IN (
                         SELECT DISTINCT dt.doc_id
                         FROM document_taxonomy dt
                         WHERE dt.taxon_slug = ?1 OR (dt.taxon_slug >= ?2 AND dt.taxon_slug < ?3)
                         LIMIT ?4 OFFSET ?5
                     )
                     ORDER BY d.doc_id ASC",
                )?;

                let mut rows = stmt.query(params![
                    taxon_slug,
                    range_start,
                    range_end,
                    limit_i64,
                    offset_i64
                ])?;
                while let Some(row) = rows.next()? {
                    docs.push(raw_document_from_row(row)?.into_record()?);
                }
            }
            Some(types) => {
                // O(1) index probe on idx_documents_type so single-type packs (e.g. Wikipedia
                // article packs) exit immediately without scanning document_taxonomy.
                let probe_placeholders = (1..=types.len())
                    .map(|idx| format!("?{idx}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let probe_sql = format!(
                    "SELECT 1 FROM documents WHERE doc_type IN ({probe_placeholders}) LIMIT 1"
                );
                let type_values: Vec<Value> = types
                    .iter()
                    .map(|dt| Value::Text(dt.to_string()))
                    .collect();
                let has_any: Option<i64> = conn
                    .query_row(&probe_sql, params_from_iter(type_values.iter()), |r| {
                        r.get(0)
                    })
                    .optional()?;
                if has_any.is_none() {
                    return Ok(Vec::new());
                }

                let filter_placeholders = (0..types.len())
                    .map(|idx| format!("?{}", idx + 6))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT d.doc_id, d.slug, d.parent_doc_id, d.doc_type, d.title, d.subtitle,
                            d.author, d.published_year, d.language, d.summary, d.content_format,
                            d.block_id, d.block_offset, d.block_length, d.toc_json,
                            d.metadata_json, d.word_count
                     FROM documents d
                     WHERE d.doc_id IN (
                         SELECT DISTINCT dt.doc_id
                         FROM document_taxonomy dt
                         JOIN documents d2 ON d2.doc_id = dt.doc_id
                         WHERE (dt.taxon_slug = ?1 OR (dt.taxon_slug >= ?2 AND dt.taxon_slug < ?3))
                           AND d2.doc_type IN ({filter_placeholders})
                         LIMIT ?4 OFFSET ?5
                     )
                     ORDER BY d.doc_id ASC"
                );

                let mut bind_values = vec![
                    Value::Text(taxon_slug.to_owned()),
                    Value::Text(range_start),
                    Value::Text(range_end),
                    Value::Integer(limit_i64),
                    Value::Integer(offset_i64),
                ];
                bind_values.extend(type_values);

                let mut stmt = conn.prepare(&sql)?;
                let mut rows = stmt.query(params_from_iter(bind_values.iter()))?;
                while let Some(row) = rows.next()? {
                    docs.push(raw_document_from_row(row)?.into_record()?);
                }
            }
        }

        Ok(docs)
    }

        /// Returns the distinct [`DocType`] values present in this pack via `idx_documents_type`.
    pub fn distinct_doc_types(&self) -> Result<Vec<DocType>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare("SELECT DISTINCT doc_type FROM documents")?;
        let mut rows = stmt.query([])?;
        let mut types = Vec::new();
        while let Some(row) = rows.next()? {
            let raw: String = row.get(0)?;
            if let Ok(dt) = DocType::from_str(&raw) {
                types.push(dt);
            }
        }
        Ok(types)
    }

    /// Returns the distinct non-empty language codes present in this pack, sorted ascending.
    pub fn distinct_languages(&self) -> Result<Vec<String>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT LOWER(TRIM(language)) AS lang
             FROM documents
             WHERE language IS NOT NULL AND TRIM(language) != ''
             ORDER BY lang ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut langs = Vec::new();
        while let Some(row) = rows.next()? {
            let lang: String = row.get(0)?;
            if !lang.is_empty() {
                langs.push(lang);
            }
        }
        Ok(langs)
    }

    /// Queries documents matching `taxon_slug` (exact or subtopic prefix) with optional
    /// document type, language, starting letter, in-topic search, and sort order.
    ///
    /// Returns `(page_docs, total_matching_count)`.
    pub fn query_documents_by_taxon(
        &self,
        taxon_slug: &str,
        opts: &TopicQueryOptions<'_>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<DocumentRecord>, u64)> {
        self.query_documents_by_taxon_with_known_total(taxon_slug, opts, limit, offset, None)
    }

    /// Like [`Self::query_documents_by_taxon`], but skips the `SELECT COUNT(*)` scan when
    /// `known_total` is already known from the in-memory pack catalog cache.
    pub fn query_documents_by_taxon_with_known_total(
        &self,
        taxon_slug: &str,
        opts: &TopicQueryOptions<'_>,
        limit: usize,
        offset: usize,
        known_total: Option<u64>,
    ) -> Result<(Vec<DocumentRecord>, u64)> {
        if matches!(opts.doc_types, Some([])) {
            return Ok((Vec::new(), 0));
        }

        let (range_start, range_end) = taxon_range_bounds(taxon_slug);
        let conn = self.lock_conn();

        // Fast O(1) probe on idx_documents_type when filtering by doc_types.
        if let Some(types) = opts.doc_types {
            let probe_placeholders = (1..=types.len())
                .map(|idx| format!("?{idx}"))
                .collect::<Vec<_>>()
                .join(", ");
            let probe_sql = format!(
                "SELECT 1 FROM documents WHERE doc_type IN ({probe_placeholders}) LIMIT 1"
            );
            let type_values: Vec<Value> = types
                .iter()
                .map(|dt| Value::Text(dt.to_string()))
                .collect();
            let has_any: Option<i64> = conn
                .query_row(&probe_sql, params_from_iter(type_values.iter()), |r| {
                    r.get(0)
                })
                .optional()?;
            if has_any.is_none() {
                return Ok((Vec::new(), 0));
            }
        }

        let mut bind_values: Vec<Value> = vec![
            Value::Text(taxon_slug.to_owned()),
            Value::Text(range_start),
            Value::Text(range_end),
        ];
        let mut clauses: Vec<String> = vec![
            "d.doc_id IN (SELECT DISTINCT dt.doc_id FROM document_taxonomy dt \
             WHERE dt.taxon_slug = ?1 OR (dt.taxon_slug >= ?2 AND dt.taxon_slug < ?3))"
                .to_owned(),
        ];

        if let Some(types) = opts.doc_types {
            let mut phs = Vec::with_capacity(types.len());
            for dt in types {
                bind_values.push(Value::Text(dt.to_string()));
                phs.push(format!("?{}", bind_values.len()));
            }
            clauses.push(format!("d.doc_type IN ({})", phs.join(", ")));
        }

        if let Some(lang) = opts.language.map(str::trim).filter(|s| !s.is_empty()) {
            bind_values.push(Value::Text(lang.to_ascii_lowercase()));
            clauses.push(format!("LOWER(TRIM(d.language)) = ?{}", bind_values.len()));
        }

        if let Some(author_q) = opts.author.map(str::trim).filter(|s| !s.is_empty()) {
            for term in author_q.split_whitespace() {
                bind_values.push(Value::Text(format!("%{}%", term.to_ascii_lowercase())));
                clauses.push(format!(
                    "LOWER(COALESCE(d.author, '')) LIKE ?{}",
                    bind_values.len()
                ));
            }
        }

        if let Some(letter) = opts.letter.map(str::trim).filter(|s| !s.is_empty()) {
            if letter == "#" {
                clauses.push(
                    "UPPER(SUBSTR(LTRIM(d.title, '''\"([ '), 1, 1)) NOT BETWEEN 'A' AND 'Z'"
                        .to_owned(),
                );
            } else if letter.len() == 1 && letter.as_bytes()[0].is_ascii_alphabetic() {
                bind_values.push(Value::Text(letter.to_ascii_uppercase()));
                clauses.push(format!(
                    "UPPER(SUBSTR(LTRIM(d.title, '''\"([ '), 1, 1)) = ?{}",
                    bind_values.len()
                ));
            }
        }

        if let Some(raw_q) = opts.search.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(fts_q) = sanitize_fts_query(raw_q) {
                bind_values.push(Value::Text(fts_q));
                clauses.push(format!(
                    "d.doc_id IN (SELECT rowid FROM fts_documents WHERE fts_documents MATCH ?{})",
                    bind_values.len()
                ));
            } else {
                let pattern = format!("%{}%", raw_q.to_ascii_lowercase());
                bind_values.push(Value::Text(pattern));
                let idx = bind_values.len();
                clauses.push(format!(
                    "(LOWER(d.title) LIKE ?{idx} OR LOWER(COALESCE(d.author, '')) LIKE ?{idx})"
                ));
            }
        }

        let where_sql = clauses.join(" AND ");
        let total_u64 = if let Some(cached) = known_total {
            cached
        } else {
            let count_sql = format!("SELECT COUNT(*) FROM documents d WHERE {where_sql}");
            let total: i64 = conn.query_row(
                &count_sql,
                params_from_iter(bind_values.iter()),
                |r| r.get(0),
            )?;
            u64::try_from(total).unwrap_or(0)
        };

        if limit == 0 || total_u64 == 0 {
            return Ok((Vec::new(), total_u64));
        }

        let order_sql: String = match opts.sort {
            TopicSort::Featured => {
                "CASE \
                 WHEN LOWER(d.title) LIKE 'list of %' \
                   OR LOWER(d.title) LIKE 'timeline of %' \
                   OR LOWER(d.title) LIKE 'index of %' \
                   OR LOWER(d.title) LIKE 'glossary of %' \
                   OR LOWER(d.title) LIKE 'outline of %' \
                   OR LOWER(d.title) LIKE '% episodes' \
                   OR LOWER(d.title) LIKE '% characters' \
                   OR LOWER(d.title) LIKE '% season' \
                 THEN 3 \
                 WHEN d.word_count >= 15000 \
                  AND d.author IS NOT NULL AND TRIM(d.author) != '' AND LOWER(TRIM(d.author)) != 'unknown' \
                  AND LENGTH(d.title) <= 80 \
                  AND UPPER(SUBSTR(d.title, 1, 1)) BETWEEN 'A' AND 'Z' \
                  AND LOWER(d.title) NOT LIKE '%project gutenberg%' \
                  AND LOWER(d.title) NOT LIKE '%complete works%' \
                  AND LOWER(d.title) NOT LIKE '%works of %' \
                  AND LOWER(d.title) NOT LIKE '%world factbook%' \
                 THEN 0 \
                 WHEN d.word_count >= 3000 THEN 1 \
                 ELSE 2 END ASC, \
                 CASE WHEN d.published_year IS NOT NULL AND d.published_year BETWEEN 1971 AND 2002 THEN 0 ELSE 1 END ASC, \
                 d.word_count DESC, LOWER(d.title) ASC, d.doc_id ASC"
                    .to_owned()
            }
            TopicSort::TitleAsc => {
                "LOWER(LTRIM(d.title, '''\"([ ')) ASC, LOWER(d.title) ASC, d.doc_id ASC".to_owned()
            }
            TopicSort::TitleDesc => {
                "LOWER(LTRIM(d.title, '''\"([ ')) DESC, LOWER(d.title) DESC, d.doc_id DESC"
                    .to_owned()
            }
            TopicSort::AuthorAsc => {
                "CASE WHEN d.author IS NULL OR TRIM(d.author) = '' \
                 OR LOWER(TRIM(d.author)) = 'unknown' THEN 1 ELSE 0 END ASC, \
                 LOWER(COALESCE(d.author, '')) ASC, LOWER(d.title) ASC, d.doc_id ASC"
                    .to_owned()
            }
            TopicSort::Longest => "d.word_count DESC, LOWER(d.title) ASC, d.doc_id ASC".to_owned(),
            TopicSort::Shortest => {
                "CASE WHEN d.word_count <= 0 THEN 1 ELSE 0 END ASC, \
                 d.word_count ASC, LOWER(d.title) ASC, d.doc_id ASC"
                    .to_owned()
            }
            TopicSort::YearDesc => {
                "CASE WHEN d.published_year IS NULL THEN 1 ELSE 0 END ASC, \
                 d.published_year DESC, LOWER(d.title) ASC, d.doc_id ASC"
                    .to_owned()
            }
            TopicSort::YearAsc => {
                "CASE WHEN d.published_year IS NULL THEN 1 ELSE 0 END ASC, \
                 d.published_year ASC, LOWER(d.title) ASC, d.doc_id ASC"
                    .to_owned()
            }
            TopicSort::Relevance => {
                let terms: Vec<String> = opts
                    .search
                    .map(str::trim)
                    .unwrap_or("")
                    .split_whitespace()
                    .take(6)
                    .map(|t| format!("%{}%", t.to_ascii_lowercase()))
                    .collect();
                if terms.is_empty() {
                    "LOWER(LTRIM(d.title, '''\"([ ')) ASC, LOWER(d.title) ASC, d.doc_id ASC"
                        .to_owned()
                } else {
                    let mut term_phs = Vec::with_capacity(terms.len());
                    for t in terms {
                        bind_values.push(Value::Text(t));
                        term_phs.push(bind_values.len());
                    }
                    let all_author = term_phs
                        .iter()
                        .map(|i| format!("LOWER(COALESCE(d.author, '')) LIKE ?{i}"))
                        .collect::<Vec<_>>()
                        .join(" AND ");
                    let all_title = term_phs
                        .iter()
                        .map(|i| format!("LOWER(d.title) LIKE ?{i}"))
                        .collect::<Vec<_>>()
                        .join(" AND ");
                    let any_meta = term_phs
                        .iter()
                        .map(|i| {
                            format!(
                                "(LOWER(COALESCE(d.author, '')) LIKE ?{i} OR LOWER(d.title) LIKE ?{i})"
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(" OR ");
                    format!(
                        "CASE WHEN ({all_author}) THEN 0 WHEN ({all_title}) THEN 1 \
                         WHEN ({any_meta}) THEN 2 ELSE 3 END ASC, \
                         LOWER(LTRIM(d.title, '''\"([ ')) ASC, LOWER(d.title) ASC, d.doc_id ASC"
                    )
                }
            }
        };

        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let offset_i64 = i64::try_from(offset).unwrap_or(i64::MAX);
        bind_values.push(Value::Integer(limit_i64));
        let limit_idx = bind_values.len();
        bind_values.push(Value::Integer(offset_i64));
        let offset_idx = bind_values.len();

        let sql = format!(
            "SELECT d.doc_id, d.slug, d.parent_doc_id, d.doc_type, d.title, d.subtitle,
                    d.author, d.published_year, d.language, d.summary, d.content_format,
                    d.block_id, d.block_offset, d.block_length, d.toc_json,
                    d.metadata_json, d.word_count
             FROM documents d
             WHERE {where_sql}
             ORDER BY {order_sql}
             LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
        );

        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(bind_values.iter()))?;
        let mut docs = Vec::new();
        while let Some(row) = rows.next()? {
            docs.push(raw_document_from_row(row)?.into_record()?);
        }

        Ok((docs, total_u64))
    }

    /// Fast FTS5 title-scoped lookup for topic browsing in large general-purpose
    /// encyclopedia packs (e.g., sharded Wikipedia). Uses the FTS5 inverted index on
    /// `title` intersected with `document_taxonomy` to return genuinely on-topic
    /// articles in milliseconds without scanning hundreds of thousands of rows.
    pub fn query_documents_by_title_keywords(
        &self,
        taxon_slug: &str,
        keywords: &[&str],
        doc_types: Option<&[DocType]>,
        limit: usize,
    ) -> Result<Vec<DocumentRecord>> {
        if limit == 0 || matches!(doc_types, Some([])) {
            return Ok(Vec::new());
        }
        // Filter out short/homonymous English words that match unrelated proper nouns
        // (e.g. "wells" -> H. G. Wells, "assembly" -> Legislative Assembly, "burn" -> Burn Notice).
        const AMBIGUOUS_TITLE_KWS: &[&str] = &[
            "assembly", "bleed", "bleeding", "burn", "burning", "burns", "cell", "code",
            "culture", "earth", "field", "filter", "fire", "food", "grain", "ground",
            "heart", "heat", "home", "house", "iron", "kernel", "land", "lead", "light",
            "line", "link", "list", "load", "mail", "map", "mass", "mine", "mode", "moon",
            "net", "node", "note", "oil", "pack", "pipe", "plan", "plant", "play", "plot",
            "port", "post", "power", "press", "pump", "radio", "rail", "ring", "road",
            "rock", "root", "rust", "salt", "sand", "scale", "seed", "shell", "shock",
            "shop", "shot", "sign", "site", "skin", "soil", "sound", "space", "spring",
            "star", "state", "steam", "steel", "stone", "storm", "stream", "sun", "table",
            "tank", "tape", "test", "text", "thread", "time", "tool", "tower", "track",
            "trade", "train", "tree", "tube", "unit", "valve", "wall", "war", "water",
            "wave", "well", "wells", "wheel", "wind", "wire", "wood", "work", "wound",
        ];
        let mut clean_terms: Vec<String> = keywords
            .iter()
            .filter_map(|kw| {
                let t = kw.trim().to_ascii_lowercase();
                if t.len() >= 5
                    && t.bytes().all(|b| b.is_ascii_alphanumeric())
                    && !AMBIGUOUS_TITLE_KWS.contains(&t.as_str())
                {
                    Some(format!("\"{t}\""))
                } else {
                    None
                }
            })
            .collect();
        // Sort longest (most specific) domain keywords first so they aren't truncated.
        clean_terms.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        clean_terms.dedup();
        clean_terms.truncate(32);
        if clean_terms.is_empty() {
            return Ok(Vec::new());
        }

        let fts_query = format!("title : ({})", clean_terms.join(" OR "));
        let (range_start, range_end) = taxon_range_bounds(taxon_slug);
        let conn = self.lock_conn();

        // Candidate cap keeps FTS5 + taxonomy check + ORDER BY sub-20ms on 450k-doc shards.
        let candidate_cap = i64::try_from(limit.saturating_mul(24).clamp(200, 800)).unwrap_or(500);
        let limit_i64 = i64::try_from(limit).unwrap_or(25);
        let mut bind_values: Vec<Value> = vec![
            Value::Text(fts_query),
            Value::Integer(candidate_cap),
            Value::Text(taxon_slug.to_owned()),
            Value::Text(range_start),
            Value::Text(range_end),
        ];
        let mut type_clause = String::new();
        if let Some(types) = doc_types {
            let mut phs = Vec::with_capacity(types.len());
            for dt in types {
                bind_values.push(Value::Text(dt.to_string()));
                phs.push(format!("?{}", bind_values.len()));
            }
            type_clause = format!("AND d.doc_type IN ({})", phs.join(", "));
        }
        bind_values.push(Value::Integer(limit_i64));
        let limit_idx = bind_values.len();

        let sql = format!(
            "WITH cands AS (
                 SELECT rowid AS doc_id FROM fts_documents WHERE fts_documents MATCH ?1 LIMIT ?2
             )
             SELECT d.doc_id, d.slug, d.parent_doc_id, d.doc_type, d.title, d.subtitle,
                    d.author, d.published_year, d.language, d.summary, d.content_format,
                    d.block_id, d.block_offset, d.block_length, d.toc_json,
                    d.metadata_json, d.word_count
             FROM cands c
             JOIN documents d ON d.doc_id = c.doc_id
             WHERE EXISTS (
                 SELECT 1 FROM document_taxonomy dt
                 WHERE dt.doc_id = d.doc_id
                   AND (dt.taxon_slug = ?3 OR (dt.taxon_slug >= ?4 AND dt.taxon_slug < ?5))
             )
             {type_clause}
             ORDER BY
               CASE
                 WHEN LOWER(d.title) LIKE 'list of %'
                   OR LOWER(d.title) LIKE 'timeline of %'
                   OR LOWER(d.title) LIKE 'index of %'
                   OR LOWER(d.title) LIKE 'glossary of %'
                   OR LOWER(d.title) LIKE 'outline of %'
                   OR LOWER(d.title) LIKE '% episodes'
                   OR LOWER(d.title) LIKE '% characters'
                   OR LOWER(d.title) LIKE '% season'
                   OR LOWER(d.title) LIKE '% election'
                   OR LOWER(d.title) GLOB '[0-9][0-9][0-9][0-9] in *'
                 THEN 2
                 WHEN LENGTH(d.title) <= 45 AND d.word_count >= 1200 THEN 0
                 ELSE 1
               END ASC,
               d.word_count DESC, LOWER(d.title) ASC
             LIMIT ?{limit_idx}"
        );

        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(bind_values.iter()))?;
        let mut docs = Vec::new();
        while let Some(row) = rows.next()? {
            docs.push(raw_document_from_row(row)?.into_record()?);
        }
        Ok(docs)
    }

    /// Fast sampler for flagship encyclopedia articles (no full-table sort, < 15 ms).
    /// Returns rich, canonical non-list/non-bibliography articles from `documents`.
    pub fn query_featured_encyclopedia_articles(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<DocumentRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.lock_conn();
        let limit_i64 = i64::try_from(limit).unwrap_or(25);
        let offset_i64 = i64::try_from(offset).unwrap_or(0);
        let sql = "SELECT d.doc_id, d.slug, d.parent_doc_id, d.doc_type, d.title, d.subtitle,
                          d.author, d.published_year, d.language, d.summary, d.content_format,
                          d.block_id, d.block_offset, d.block_length, d.toc_json,
                          d.metadata_json, d.word_count
                   FROM documents d
                   WHERE d.doc_type = 'article'
                     AND d.word_count >= 6000
                     AND LENGTH(d.title) <= 42
                     AND UPPER(SUBSTR(d.title, 1, 1)) BETWEEN 'A' AND 'Z'
                     AND LOWER(d.title) NOT LIKE 'list of %'
                     AND LOWER(d.title) NOT LIKE 'timeline of %'
                     AND LOWER(d.title) NOT LIKE 'index of %'
                     AND LOWER(d.title) NOT LIKE 'glossary of %'
                     AND LOWER(d.title) NOT LIKE 'outline of %'
                     AND LOWER(d.title) NOT LIKE '%bibliography%'
                     AND LOWER(d.title) NOT LIKE '% episodes'
                     AND LOWER(d.title) NOT LIKE '% characters'
                     AND LOWER(d.title) NOT LIKE '% season'
                     AND LOWER(d.title) NOT LIKE '% election'
                     AND LOWER(d.title) NOT GLOB '[0-9][0-9][0-9][0-9] in *'
                   LIMIT ?1 OFFSET ?2";
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query(params![limit_i64, offset_i64])?;
        let mut docs = Vec::new();
        while let Some(row) = rows.next()? {
            docs.push(raw_document_from_row(row)?.into_record()?);
        }
        Ok(docs)
    }

    /// Fast sampled browse for large Q&A packs (`>= 50k` threads such as Stack Exchange):
    /// returns high-voted Q&A threads with accepted answers in primary-key order without a
    /// full-table `ORDER BY` sort across hundreds of thousands of rows.
    ///
    /// Falls back to a lower score threshold if fewer than `limit` rows match.
    pub fn query_featured_qa_documents(
        &self,
        taxon_slug: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<DocumentRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (range_start, range_end) = taxon_range_bounds(taxon_slug);
        let conn = self.lock_conn();
        let limit_i64 = i64::try_from(limit).unwrap_or(25);
        let offset_i64 = i64::try_from(offset).unwrap_or(0);

        // Pass 1: high-voted questions with an accepted answer.
        let sql_high = "SELECT d.doc_id, d.slug, d.parent_doc_id, d.doc_type, d.title, d.subtitle,
                               d.author, d.published_year, d.language, d.summary, d.content_format,
                               d.block_id, d.block_offset, d.block_length, d.toc_json,
                               d.metadata_json, d.word_count
                        FROM documents d
                        WHERE d.doc_type = 'qa'
                          AND d.doc_id IN (
                              SELECT dt.doc_id FROM document_taxonomy dt
                              WHERE dt.taxon_slug = ?1 OR (dt.taxon_slug >= ?2 AND dt.taxon_slug < ?3)
                          )
                          AND CAST(COALESCE(json_extract(d.metadata_json, '$.score'), 0) AS INTEGER) >= 15
                          AND json_extract(d.metadata_json, '$.accepted_answer_id') IS NOT NULL
                        LIMIT ?4 OFFSET ?5";
        let mut stmt = conn.prepare(sql_high)?;
        let mut rows = stmt.query(params![
            taxon_slug,
            range_start.as_str(),
            range_end.as_str(),
            limit_i64,
            offset_i64
        ])?;
        let mut docs = Vec::new();
        while let Some(row) = rows.next()? {
            docs.push(raw_document_from_row(row)?.into_record()?);
        }
        if docs.len() >= limit {
            return Ok(docs);
        }

        // Pass 2 fallback: any Q&A in this taxon (for niche subtopics or low-vote packs).
        let sql_any = "SELECT d.doc_id, d.slug, d.parent_doc_id, d.doc_type, d.title, d.subtitle,
                              d.author, d.published_year, d.language, d.summary, d.content_format,
                              d.block_id, d.block_offset, d.block_length, d.toc_json,
                              d.metadata_json, d.word_count
                       FROM documents d
                       WHERE d.doc_type = 'qa'
                         AND d.doc_id IN (
                             SELECT dt.doc_id FROM document_taxonomy dt
                             WHERE dt.taxon_slug = ?1 OR (dt.taxon_slug >= ?2 AND dt.taxon_slug < ?3)
                         )
                       LIMIT ?4 OFFSET ?5";
        let mut stmt2 = conn.prepare(sql_any)?;
        let mut rows2 = stmt2.query(params![
            taxon_slug,
            range_start.as_str(),
            range_end.as_str(),
            limit_i64,
            offset_i64
        ])?;
        let mut seen: std::collections::HashSet<i64> = docs.iter().map(|d| d.doc_id).collect();
        while let Some(row) = rows2.next()? {
            let rec = raw_document_from_row(row)?.into_record()?;
            if seen.insert(rec.doc_id) {
                docs.push(rec);
                if docs.len() >= limit {
                    break;
                }
            }
        }
        Ok(docs)
    }

    /// Fast sampled browse for large gazetteer packs (`>= 50k` places such as GeoNames):
    /// returns major populated places (`population >= 100_000`) first without a full-table
    /// sort, falling back to any place in the taxon if fewer than `limit` match.
    pub fn query_featured_place_documents(
        &self,
        taxon_slug: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<DocumentRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (range_start, range_end) = taxon_range_bounds(taxon_slug);
        let conn = self.lock_conn();
        let limit_i64 = i64::try_from(limit).unwrap_or(25);
        let offset_i64 = i64::try_from(offset).unwrap_or(0);

        let sql_major = "SELECT d.doc_id, d.slug, d.parent_doc_id, d.doc_type, d.title, d.subtitle,
                                d.author, d.published_year, d.language, d.summary, d.content_format,
                                d.block_id, d.block_offset, d.block_length, d.toc_json,
                                d.metadata_json, d.word_count
                         FROM documents d
                         WHERE d.doc_type = 'place'
                           AND d.doc_id IN (
                               SELECT dt.doc_id FROM document_taxonomy dt
                               WHERE dt.taxon_slug = ?1 OR (dt.taxon_slug >= ?2 AND dt.taxon_slug < ?3)
                           )
                           AND CAST(COALESCE(json_extract(d.metadata_json, '$.population'), 0) AS INTEGER) >= 100000
                         LIMIT ?4 OFFSET ?5";
        let mut stmt = conn.prepare(sql_major)?;
        let mut rows = stmt.query(params![
            taxon_slug,
            range_start.as_str(),
            range_end.as_str(),
            limit_i64,
            offset_i64
        ])?;
        let mut docs = Vec::new();
        while let Some(row) = rows.next()? {
            docs.push(raw_document_from_row(row)?.into_record()?);
        }
        if docs.len() >= limit {
            return Ok(docs);
        }

        let sql_any = "SELECT d.doc_id, d.slug, d.parent_doc_id, d.doc_type, d.title, d.subtitle,
                              d.author, d.published_year, d.language, d.summary, d.content_format,
                              d.block_id, d.block_offset, d.block_length, d.toc_json,
                              d.metadata_json, d.word_count
                       FROM documents d
                       WHERE d.doc_type = 'place'
                         AND d.doc_id IN (
                             SELECT dt.doc_id FROM document_taxonomy dt
                             WHERE dt.taxon_slug = ?1 OR (dt.taxon_slug >= ?2 AND dt.taxon_slug < ?3)
                         )
                       LIMIT ?4 OFFSET ?5";
        let mut stmt2 = conn.prepare(sql_any)?;
        let mut rows2 = stmt2.query(params![
            taxon_slug,
            range_start.as_str(),
            range_end.as_str(),
            limit_i64,
            offset_i64
        ])?;
        let mut seen: std::collections::HashSet<i64> = docs.iter().map(|d| d.doc_id).collect();
        while let Some(row) = rows2.next()? {
            let rec = raw_document_from_row(row)?.into_record()?;
            if seen.insert(rec.doc_id) {
                docs.push(rec);
                if docs.len() >= limit {
                    break;
                }
            }
        }
        Ok(docs)
    }

    /// Counts distinct matching documents for `pillar_slug` and every subtopic under it
    /// (`"{pillar_slug}/..."`), applying the same filters as [`Self::query_documents_by_taxon`].
    ///
    /// Returns a map from `taxon_slug` (including `pillar_slug` itself) to matching doc count.
    pub fn count_taxa_under_pillar_filtered(
        &self,
        pillar_slug: &str,
        opts: &TopicQueryOptions<'_>,
    ) -> Result<HashMap<String, u64>> {
        if matches!(opts.doc_types, Some([])) {
            return Ok(HashMap::new());
        }

        let (range_start, range_end) = taxon_range_bounds(pillar_slug);
        let conn = self.lock_conn();

        if let Some(types) = opts.doc_types {
            let probe_placeholders = (1..=types.len())
                .map(|idx| format!("?{idx}"))
                .collect::<Vec<_>>()
                .join(", ");
            let probe_sql = format!(
                "SELECT 1 FROM documents WHERE doc_type IN ({probe_placeholders}) LIMIT 1"
            );
            let type_values: Vec<Value> = types
                .iter()
                .map(|dt| Value::Text(dt.to_string()))
                .collect();
            let has_any: Option<i64> = conn
                .query_row(&probe_sql, params_from_iter(type_values.iter()), |r| {
                    r.get(0)
                })
                .optional()?;
            if has_any.is_none() {
                return Ok(HashMap::new());
            }
        }

        let mut bind_values: Vec<Value> = vec![
            Value::Text(pillar_slug.to_owned()),
            Value::Text(range_start),
            Value::Text(range_end),
        ];
        let mut clauses: Vec<String> = vec![
            "(dt.taxon_slug = ?1 OR (dt.taxon_slug >= ?2 AND dt.taxon_slug < ?3))".to_owned(),
        ];

        if let Some(types) = opts.doc_types {
            let mut phs = Vec::with_capacity(types.len());
            for dt in types {
                bind_values.push(Value::Text(dt.to_string()));
                phs.push(format!("?{}", bind_values.len()));
            }
            clauses.push(format!("d.doc_type IN ({})", phs.join(", ")));
        }

        if let Some(lang) = opts.language.map(str::trim).filter(|s| !s.is_empty()) {
            bind_values.push(Value::Text(lang.to_ascii_lowercase()));
            clauses.push(format!("LOWER(TRIM(d.language)) = ?{}", bind_values.len()));
        }

        if let Some(author_q) = opts.author.map(str::trim).filter(|s| !s.is_empty()) {
            for term in author_q.split_whitespace() {
                bind_values.push(Value::Text(format!("%{}%", term.to_ascii_lowercase())));
                clauses.push(format!(
                    "LOWER(COALESCE(d.author, '')) LIKE ?{}",
                    bind_values.len()
                ));
            }
        }

        if let Some(letter) = opts.letter.map(str::trim).filter(|s| !s.is_empty()) {
            if letter == "#" {
                clauses.push(
                    "UPPER(SUBSTR(LTRIM(d.title, '''\"([ '), 1, 1)) NOT BETWEEN 'A' AND 'Z'"
                        .to_owned(),
                );
            } else if letter.len() == 1 && letter.as_bytes()[0].is_ascii_alphabetic() {
                bind_values.push(Value::Text(letter.to_ascii_uppercase()));
                clauses.push(format!(
                    "UPPER(SUBSTR(LTRIM(d.title, '''\"([ '), 1, 1)) = ?{}",
                    bind_values.len()
                ));
            }
        }

        if let Some(raw_q) = opts.search.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(fts_q) = sanitize_fts_query(raw_q) {
                bind_values.push(Value::Text(fts_q));
                clauses.push(format!(
                    "d.doc_id IN (SELECT rowid FROM fts_documents WHERE fts_documents MATCH ?{})",
                    bind_values.len()
                ));
            } else {
                let pattern = format!("%{}%", raw_q.to_ascii_lowercase());
                bind_values.push(Value::Text(pattern));
                let idx = bind_values.len();
                clauses.push(format!(
                    "(LOWER(d.title) LIKE ?{idx} OR LOWER(COALESCE(d.author, '')) LIKE ?{idx})"
                ));
            }
        }

        let where_sql = clauses.join(" AND ");
        let sql = format!(
            "SELECT dt.taxon_slug, COUNT(DISTINCT d.doc_id)
             FROM documents d
             JOIN document_taxonomy dt ON dt.doc_id = d.doc_id
             WHERE {where_sql}
             GROUP BY dt.taxon_slug"
        );

        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(bind_values.iter()))?;
        let mut counts = HashMap::new();
        while let Some(row) = rows.next()? {
            let slug: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            counts.insert(slug, u64::try_from(count).unwrap_or(0));
        }
        Ok(counts)
    }

    /// Counts distinct documents matching exact `taxon_slug` or subtopic prefix `"{taxon_slug}/..."`
    /// using a B-tree index range scan.
    pub fn count_documents_by_taxon(&self, taxon_slug: &str) -> Result<u64> {
        let (range_start, range_end) = taxon_range_bounds(taxon_slug);
        let conn = self.lock_conn();
        let count: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT dt.doc_id)
             FROM document_taxonomy dt
             WHERE dt.taxon_slug = ?1 OR (dt.taxon_slug >= ?2 AND dt.taxon_slug < ?3)",
            params![taxon_slug, range_start, range_end],
            |r| r.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// Lists child documents of `parent_doc_id`, ordered by `doc_id ASC`.
    pub fn list_child_documents(&self, parent_doc_id: i64) -> Result<Vec<DocumentRecord>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT doc_id, slug, parent_doc_id, doc_type, title, subtitle, author,
                    published_year, language, summary, content_format,
                    block_id, block_offset, block_length, toc_json, metadata_json, word_count
             FROM documents
             WHERE parent_doc_id = ?1
             ORDER BY doc_id ASC",
        )?;

        let mut rows = stmt.query(params![parent_doc_id])?;
        let mut docs = Vec::new();
        while let Some(row) = rows.next()? {
            docs.push(raw_document_from_row(row)?.into_record()?);
        }
        Ok(docs)
    }

    /// Lists all taxonomy slugs associated with `doc_id`, ordered by `taxon_slug ASC`.
    pub fn list_document_taxa(&self, doc_id: i64) -> Result<Vec<String>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(
            "SELECT taxon_slug
             FROM document_taxonomy
             WHERE doc_id = ?1
             ORDER BY taxon_slug ASC",
        )?;

        let mut rows = stmt.query(params![doc_id])?;
        let mut taxa = Vec::new();
        while let Some(row) = rows.next()? {
            taxa.push(row.get(0)?);
        }
        Ok(taxa)
    }

    fn load_solid_block(&self, block_id: i64) -> Result<Arc<Vec<u8>>> {
        if let Some(cached) = self.cache.get(self.reader_id, block_id) {
            return Ok(cached);
        }

        let max_stored_i64 = i64::try_from(MAX_STORED_SOLID_BLOCK_BYTES).unwrap_or(i64::MAX);
        let row: Option<RawSolidBlockRow> = {
            let conn = self.lock_conn();
            if self.has_codec_column {
                conn.query_row(
                    "SELECT dict_id, codec, raw_size, LENGTH(data),
                            CASE WHEN LENGTH(data) <= ?2 THEN data ELSE NULL END
                     FROM solid_blocks
                     WHERE block_id = ?1",
                    params![block_id, max_stored_i64],
                    |r| {
                        Ok(RawSolidBlockRow {
                            dict_id: r.get(0)?,
                            codec: r.get(1)?,
                            raw_size: r.get(2)?,
                            data_len: r.get(3)?,
                            data: r.get(4)?,
                        })
                    },
                )
                .optional()?
            } else {
                conn.query_row(
                    "SELECT dict_id, raw_size, LENGTH(data),
                            CASE WHEN LENGTH(data) <= ?2 THEN data ELSE NULL END
                     FROM solid_blocks
                     WHERE block_id = ?1",
                    params![block_id, max_stored_i64],
                    |r| {
                        Ok(RawSolidBlockRow {
                            dict_id: r.get(0)?,
                            codec: "zstd".to_owned(),
                            raw_size: r.get(1)?,
                            data_len: r.get(2)?,
                            data: r.get(3)?,
                        })
                    },
                )
                .optional()?
            }
        };

        let raw_row =
            row.ok_or_else(|| PergamonError::NotFound(format!("solid_block {block_id}")))?;
        let codec = BlockCodec::from_str(&raw_row.codec)?;
        let capacity = usize::try_from(raw_row.raw_size).map_err(|_| {
            PergamonError::InvalidPack(format!(
                "solid_block {block_id} invalid raw_size {}",
                raw_row.raw_size
            ))
        })?;
        if capacity > MAX_SOLID_BLOCK_RAW_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                "solid_block {block_id} raw_size {capacity} exceeds maximum allowed {MAX_SOLID_BLOCK_RAW_BYTES} bytes"
            )));
        }
        let Some(data) = raw_row.data else {
            return Err(PergamonError::InvalidPack(format!(
                "solid_block {block_id} stored length {} exceeds maximum allowed {MAX_STORED_SOLID_BLOCK_BYTES} bytes",
                raw_row.data_len
            )));
        };

        let raw = match codec {
            BlockCodec::Zstd => decompress_zstd(&data, raw_row.dict_id, &self.dicts, capacity)?,
            BlockCodec::Lzma2 => decompress_lzma2(&data, capacity)?,
        };
        let arc = Arc::new(raw);
        self.cache
            .insert(self.reader_id, block_id, Arc::clone(&arc));
        Ok(arc)
    }

    fn lock_conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Returns B-tree prefix range bounds `(inclusive_start, exclusive_end)` matching
/// `"{taxon_slug}/..."` (`'/' + 1 == '0'` in ASCII).
fn taxon_range_bounds(taxon_slug: &str) -> (String, String) {
    (format!("{taxon_slug}/"), format!("{taxon_slug}0"))
}

/// Parses a well-formed structured column FTS5 query (`col:value` or `col:"value"`)
/// targeting one of the real `fts_documents` columns (`title`, `author`, `body_text`, `tags`).
fn parse_structured_column_query(q: &str) -> Option<(&str, &str)> {
    const FTS_COLUMNS: [&str; 4] = ["title", "author", "body_text", "tags"];

    let (col, val) = q.split_once(':')?;
    if !FTS_COLUMNS.contains(&col) || val.is_empty() {
        return None;
    }
    if let Some(inner) = val.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        if !inner.is_empty() && !inner.contains('"') && !inner.bytes().any(|b| b.is_ascii_control())
        {
            return Some((col, inner));
        }
        return None;
    }
    if val.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Some((col, val));
    }
    None
}

/// Tokenizes `val` into up to [`MAX_FTS_QUERY_TOKENS`] alphanumeric tokens scoped to `col`
/// (`col:"tok1" col:"tok2" ...`) so multi-token column queries work under `detail=column`
/// without requiring phrase positions.
fn sanitize_column_fts_query(col: &str, val: &str) -> Option<String> {
    let mut out = String::new();
    let mut count = 0usize;
    for tok in val.split(|c: char| !c.is_alphanumeric()) {
        if tok.is_empty() {
            continue;
        }
        if count >= MAX_FTS_QUERY_TOKENS {
            break;
        }
        if count > 0 {
            out.push(' ');
        }
        out.push_str(col);
        out.push_str(":\"");
        out.push_str(tok);
        out.push('"');
        count += 1;
    }
    if count == 0 { None } else { Some(out) }
}

/// Detects well-formed structured FTS5 queries used by internal callers (`tags:medicine`,
/// `tags:"energy/electronics"`, or `"tok1" OR "tok2"`). Arbitrary raw user queries like
/// `C++`, `first-aid`, or `foo:bar` return `false` and go directly through [`sanitize_fts_query`].
fn is_structured_fts_query(q: &str) -> bool {
    if parse_structured_column_query(q).is_some() {
        return true;
    }

    if q.contains(" OR ") {
        let mut count = 0usize;
        for part in q.split(" OR ") {
            let trimmed = part.trim();
            let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
                return false;
            };
            if inner.is_empty() || !inner.chars().all(char::is_alphanumeric) {
                return false;
            }
            count += 1;
            if count > MAX_FTS_QUERY_TOKENS {
                return false;
            }
        }
        return count >= 2;
    }

    false
}

struct RawSolidBlockRow {
    dict_id: Option<i64>,
    codec: String,
    raw_size: i64,
    data_len: i64,
    data: Option<Vec<u8>>,
}

struct RawAssetRow {
    mime_type: String,
    encoding: String,
    dict_id: Option<i64>,
    raw_size: i64,
    data_len: i64,
    data: Option<Vec<u8>>,
}

struct RawDocumentRow {
    doc_id: i64,
    slug: String,
    parent_doc_id: Option<i64>,
    doc_type: String,
    title: String,
    subtitle: Option<String>,
    author: Option<String>,
    published_year: Option<i64>,
    language: String,
    summary: Option<String>,
    content_format: String,
    block_id: Option<i64>,
    block_offset: Option<i64>,
    block_length: Option<i64>,
    toc_json: Option<String>,
    metadata_json: Option<String>,
    word_count: i64,
}

fn raw_document_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawDocumentRow> {
    Ok(RawDocumentRow {
        doc_id: r.get(0)?,
        slug: r.get(1)?,
        parent_doc_id: r.get(2)?,
        doc_type: r.get(3)?,
        title: r.get(4)?,
        subtitle: r.get(5)?,
        author: r.get(6)?,
        published_year: r.get(7)?,
        language: r.get(8)?,
        summary: r.get(9)?,
        content_format: r.get(10)?,
        block_id: r.get(11)?,
        block_offset: r.get(12)?,
        block_length: r.get(13)?,
        toc_json: r.get(14)?,
        metadata_json: r.get(15)?,
        word_count: r.get(16)?,
    })
}

impl RawDocumentRow {
    fn into_record(self) -> Result<DocumentRecord> {
        let to_opt_u64 = |val: Option<i64>, field: &str| -> Result<Option<u64>> {
            val.map(|v| {
                u64::try_from(v).map_err(|_| {
                    PergamonError::InvalidPack(format!(
                        "document '{}' has negative {field} ({v})",
                        self.slug
                    ))
                })
            })
            .transpose()
        };

        let word_count = u64::try_from(self.word_count).map_err(|_| {
            PergamonError::InvalidPack(format!(
                "document '{}' has negative word_count ({})",
                self.slug, self.word_count
            ))
        })?;

        Ok(DocumentRecord {
            doc_id: self.doc_id,
            slug: self.slug.clone(),
            parent_doc_id: self.parent_doc_id,
            doc_type: DocType::from_str(&self.doc_type)?,
            title: self.title,
            subtitle: self.subtitle,
            author: self.author,
            published_year: self.published_year,
            language: self.language,
            summary: self.summary,
            content_format: ContentFormat::from_str(&self.content_format)?,
            block_id: self.block_id,
            block_offset: to_opt_u64(self.block_offset, "block_offset")?,
            block_length: to_opt_u64(self.block_length, "block_length")?,
            toc_json: self.toc_json,
            metadata_json: self.metadata_json,
            word_count,
        })
    }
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
            "decompressed size mismatch: declared {capacity} bytes, got {} bytes",
            decoded.len()
        )));
    }
    Ok(decoded)
}

/// Strictly bounded XZ/LZMA2 solid-block decoder.
///
/// Rejects streams that exceed `expected_len` (or [`MAX_SOLID_BLOCK_RAW_BYTES`]),
/// truncate early, fail XZ CRC64 / footer verification, contain trailing bytes after
/// the XZ stream, or request an excessive LZMA2 dictionary allocation.
pub(crate) fn decompress_lzma2(data: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    if expected_len > MAX_SOLID_BLOCK_RAW_BYTES {
        return Err(PergamonError::InvalidPack(format!(
            "lzma2 declared raw_size {expected_len} exceeds maximum allowed {MAX_SOLID_BLOCK_RAW_BYTES} bytes"
        )));
    }

    let mut decoder = XzReader::new_mem_limit(data, false, MAX_LZMA2_DECODER_MEM_KB);
    let mut out = Vec::with_capacity(expected_len.min(64 * 1024));
    let mut buf = [0u8; 16 * 1024];

    loop {
        let max_read = (expected_len - out.len()).saturating_add(1).min(buf.len());
        match decoder.read(&mut buf[..max_read]) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() + n > expected_len {
                    return Err(PergamonError::InvalidPack(format!(
                        "lzma2 stream expanded beyond declared raw_size {expected_len} bytes"
                    )));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(PergamonError::Compression(err.to_string())),
        }
    }

    if !decoder.into_inner().is_empty() {
        return Err(PergamonError::InvalidPack(
            "lzma2 stream contains unexpected trailing bytes".to_owned(),
        ));
    }

    if out.len() != expected_len {
        return Err(PergamonError::InvalidPack(format!(
            "decompressed size mismatch: declared {expected_len} bytes, got {} bytes",
            out.len()
        )));
    }

    out.shrink_to_fit();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::types::{DocumentInput, MediaTier, PackMetaInput};
    use crate::pack::verify::verify_pack;
    use crate::pack::writer::{PackWriter, SolidBlockConfig};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    const SVG_DIAGRAM: &[u8] =
        b"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 20 20'><circle cx='10' cy='10' r='8'/></svg>";

    struct TempFileGuard {
        path: PathBuf,
    }

    impl TempFileGuard {
        fn new(name: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path =
                std::env::temp_dir().join(format!("pergamon_reader_{name}_{pid}_{seq}.perg"));
            Self { path }
        }
    }

    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn make_doc(
        slug: &str,
        title: &str,
        body_text: &str,
        taxonomy: &[&str],
        empty_body: bool,
    ) -> DocumentInput {
        let html = if empty_body {
            Vec::new()
        } else {
            format!("<article><h1>{title}</h1><p>{body_text}</p></article>").into_bytes()
        };
        DocumentInput {
            slug: slug.to_owned(),
            parent_slug: None,
            doc_type: DocType::Article,
            title: title.to_owned(),
            subtitle: None,
            author: Some("Archival Guild".to_owned()),
            published_year: Some(2026),
            language: "en".to_owned(),
            summary: Some(format!("Summary: {title}")),
            content_format: ContentFormat::Html,
            body: html,
            plain_text: body_text.to_owned(),
            toc_json: None,
            metadata_json: None,
            word_count: body_text.split_whitespace().count() as u64,
            taxonomy: taxonomy.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn build_sample_pack(path: &Path, target_block_bytes: usize) -> Vec<(String, Vec<u8>)> {
        let meta_input = PackMetaInput {
            pack_id: "reader-test-pack".to_owned(),
            title: "Reader Test Pack".to_owned(),
            description: "End-to-end PackReader test fixture".to_owned(),
            source_url: "https://example.org/reader-test".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Diagrams,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let config = SolidBlockConfig {
            target_block_bytes,
            compression_level: 3,
            train_dict: true,
            dict_max_bytes: 16 * 1024,
            ..SolidBlockConfig::default()
        };

        let mut writer = PackWriter::create(path, meta_input, config).expect("create writer");
        let docs = vec![
            make_doc(
                "alpha-solar",
                "Solar Water Disinfection",
                &"Solar ultraviolet radiation disinfects clear water bottles in sunlight. "
                    .repeat(18),
                &["water", "solar"],
                false,
            ),
            make_doc(
                "beta-solar-brief",
                "Solar Panel Tilt",
                &"Adjust photovoltaic solar tilt angle seasonally for peak irradiance. ".repeat(18),
                &["energy", "solar"],
                false,
            ),
            make_doc(
                "gamma-filtration",
                "Biosand Water Filtration",
                &"Layered gravel and sand remove turbidity and pathogens from surface water. "
                    .repeat(18),
                &["water", "filtration"],
                false,
            ),
            make_doc(
                "delta-shelter",
                "Timber Framing Joinery",
                &"Mortise and tenon timber joints transfer structural roof loads cleanly. "
                    .repeat(18),
                &["shelter", "carpentry"],
                false,
            ),
            make_doc(
                "epsilon-medical",
                "Oral Rehydration Therapy",
                &"Clean water, sugar, and salt restore hydration during acute illness. ".repeat(18),
                &["medical", "hydration"],
                false,
            ),
            make_doc(
                "zeta-agri",
                "Thermophilic Composting",
                &"Carbon and nitrogen balance drives thermophilic microbial decomposition. "
                    .repeat(18),
                &["agriculture", "soil"],
                false,
            ),
            make_doc("omega-empty", "Empty Appendix", "", &["appendix"], true),
        ];

        let expected: Vec<(String, Vec<u8>)> = docs
            .iter()
            .map(|d| (d.slug.clone(), d.body.clone()))
            .collect();

        for doc in docs {
            writer.add_document(doc);
        }

        let blob_id = writer
            .add_blob("image/svg+xml", BlobEncoding::Zstd, SVG_DIAGRAM)
            .expect("add svg blob");
        writer
            .map_asset_path("images/diagram.svg", blob_id)
            .expect("map asset path");

        writer.finish().expect("finish pack");
        expected
    }

    #[test]
    fn pack_reader_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<PackReader>();
    }

    #[test]
    fn end_to_end_writer_verify_and_reader() {
        let guard = TempFileGuard::new("e2e");
        let expected = build_sample_pack(&guard.path, 2048);

        let report = verify_pack(&guard.path).expect("verify_pack");
        assert!(report.is_ok(), "verify errors: {:?}", report.errors);

        let reader = PackReader::open(&guard.path, 2048, 4).expect("open PackReader");
        assert_eq!(reader.meta().pack_id, "reader-test-pack");
        assert_eq!(reader.meta().document_count, expected.len() as u64);

        for (slug, expected_body) in &expected {
            let doc = reader
                .get_document_by_slug(slug)
                .expect("get_document_by_slug");
            let body = reader.read_document_body(&doc).expect("read_document_body");
            assert_eq!(&body, expected_body, "body mismatch for {slug}");
        }

        let missing_doc = reader.get_document_by_slug("does-not-exist");
        assert!(matches!(missing_doc, Err(PergamonError::NotFound(_))));

        let (mime, svg_bytes) = reader
            .get_asset_by_path("images/diagram.svg")
            .expect("get_asset_by_path");
        assert_eq!(mime, "image/svg+xml");
        assert_eq!(svg_bytes.as_slice(), SVG_DIAGRAM);

        let missing_asset = reader.get_asset_by_path("images/missing.svg");
        assert!(matches!(missing_asset, Err(PergamonError::NotFound(_))));

        let hits = reader.search_fts("solar", 10).expect("search_fts");
        assert_eq!(hits.len(), 2);
        assert!(hits[0].score <= hits[1].score, "BM25 must be ascending");

        let empty_hits = reader.search_fts("   \t\n ", 10).expect("empty query");
        assert!(empty_hits.is_empty());
    }

    #[test]
    fn bounded_lru_evicts_and_reuses_cached_blocks() {
        let guard = TempFileGuard::new("lru_evict");
        let expected = build_sample_pack(&guard.path, 1600);

        // Determine block sizes and pick documents across 3 distinct solid blocks.
        let conn = schema::open_readonly(&guard.path, 1024).expect("open_readonly");
        let mut stmt = conn
            .prepare(
                "SELECT d.slug, s.block_id, s.raw_size
                 FROM documents d
                 JOIN solid_blocks s ON s.block_id = d.block_id
                 ORDER BY s.block_id ASC, d.doc_id ASC",
            )
            .expect("prepare block query");
        let mut rows = stmt.query([]).expect("query blocks");
        let mut by_block: Vec<(i64, usize, String)> = Vec::new();
        while let Some(row) = rows.next().expect("next row") {
            let slug: String = row.get(0).expect("slug");
            let block_id: i64 = row.get(1).expect("block_id");
            let raw_size: usize = row.get::<_, i64>(2).expect("raw_size") as usize;
            if by_block.last().map(|b| b.0) != Some(block_id) {
                by_block.push((block_id, raw_size, slug));
            }
        }
        assert!(
            by_block.len() >= 3,
            "expected at least 3 blocks, got {}",
            by_block.len()
        );

        let block_cap = by_block.iter().take(3).map(|b| b.1).max().expect("max");
        let reader =
            PackReader::open_with_lru_bytes(&guard.path, 1024, block_cap).expect("open reader");

        let expected_map: HashMap<String, Vec<u8>> = expected.into_iter().collect();

        for (_, _, slug) in by_block.iter().take(3) {
            let doc = reader.get_document_by_slug(slug).expect("get doc");
            let body = reader.read_document_body(&doc).expect("read body");
            assert_eq!(body, expected_map[slug]);

            let (entries, bytes) = reader.cache_stats();
            assert!(
                bytes <= block_cap,
                "cache bytes {bytes} exceeded cap {block_cap}"
            );
            assert!(entries <= 1, "cap only fits 1 block, got {entries}");
        }

        // Re-reading the most recently accessed doc must be a cache hit without changing stats.
        let last_slug = &by_block[2].2;
        let before = reader.cache_stats();
        let doc = reader.get_document_by_slug(last_slug).expect("get doc");
        let body = reader.read_document_body(&doc).expect("read cached body");
        assert_eq!(body, expected_map[last_slug]);
        assert_eq!(reader.cache_stats(), before);
    }

    #[test]
    fn zero_byte_lru_cache_bypasses_caching() {
        let guard = TempFileGuard::new("lru_zero");
        let expected = build_sample_pack(&guard.path, 1600);

        let reader = PackReader::open_with_lru_bytes(&guard.path, 1024, 0).expect("open reader");
        for (slug, expected_body) in &expected {
            let doc = reader.get_document_by_slug(slug).expect("get doc");
            let body = reader.read_document_body(&doc).expect("read body");
            assert_eq!(&body, expected_body);
            assert_eq!(reader.cache_stats(), (0, 0));
        }
    }

    #[test]
    fn tampered_solid_block_is_detected_by_verify_pack() {
        let guard = TempFileGuard::new("tamper");
        build_sample_pack(&guard.path, 1600);

        {
            let conn = Connection::open(&guard.path).expect("open writable");
            let mut data: Vec<u8> = conn
                .query_row(
                    "SELECT data FROM solid_blocks WHERE block_id = 1",
                    [],
                    |r| r.get(0),
                )
                .expect("read solid_block 1");
            let idx = data.len() / 2;
            data[idx] ^= 0x01;
            conn.execute(
                "UPDATE solid_blocks SET data = ?1 WHERE block_id = 1",
                params![data],
            )
            .expect("corrupt solid_block 1");
        }

        let report = verify_pack(&guard.path).expect("verify_pack");
        assert!(!report.is_ok(), "tampered pack must fail verification");
        assert!(report.errors.iter().any(|e| e.contains("solid_block:1")));
    }

    #[test]
    fn taxonomy_and_child_document_helpers() {
        let guard = TempFileGuard::new("taxonomy_children");
        let meta_input = PackMetaInput {
            pack_id: "tax-test-pack".to_owned(),
            title: "Taxonomy Test Pack".to_owned(),
            description: "Tests taxonomy and child document queries".to_owned(),
            source_url: "https://example.org/tax-test".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let config = SolidBlockConfig {
            target_block_bytes: 2048,
            compression_level: 3,
            train_dict: false,
            dict_max_bytes: 0,
            ..SolidBlockConfig::default()
        };

        let mut writer =
            PackWriter::create(&guard.path, meta_input, config).expect("create writer");

        let mut book = make_doc(
            "field-med-book",
            "Field Medicine Manual",
            "Overview of field medicine.",
            &["medicine", "medicine/first-aid"],
            false,
        );
        book.doc_type = DocType::Book;
        writer.add_document(book);

        let mut ch1 = make_doc(
            "field-med-ch1",
            "Chapter 1: Bleeding Control",
            "Apply direct pressure to wounds.",
            &["medicine/first-aid", "trauma"],
            false,
        );
        ch1.doc_type = DocType::Chapter;
        ch1.parent_slug = Some("field-med-book".to_owned());
        writer.add_document(ch1);

        let mut ch2 = make_doc(
            "field-med-ch2",
            "Chapter 2: Splinting Fractures",
            "Immobilize the joint above and below.",
            &["medicine/orthopedics"],
            false,
        );
        ch2.doc_type = DocType::Chapter;
        ch2.parent_slug = Some("field-med-book".to_owned());
        writer.add_document(ch2);

        let other = make_doc(
            "water-boiling",
            "Boiling Water",
            "Bring water to a rolling boil.",
            &["water/purification"],
            false,
        );
        writer.add_document(other);

        writer.finish().expect("finish pack");

        let reader = PackReader::open(&guard.path, 1024, 2).expect("open reader");

        // Exact + prefix matching ("medicine" matches "medicine", "medicine/first-aid", "medicine/orthopedics")
        // Book has both "medicine" and "medicine/first-aid", so DISTINCT must return 3 unique docs.
        assert_eq!(
            reader.count_documents_by_taxon("medicine").expect("count"),
            3
        );
        assert_eq!(
            reader
                .count_documents_by_taxon("medicine/first-aid")
                .expect("count sub"),
            2
        );
        assert_eq!(
            reader
                .count_documents_by_taxon("nonexistent")
                .expect("count empty"),
            0
        );

        let med_docs = reader
            .list_documents_by_taxon("medicine", 10, 0)
            .expect("list medicine");
        let titles: Vec<&str> = med_docs.iter().map(|d| d.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Chapter 1: Bleeding Control",
                "Chapter 2: Splinting Fractures",
                "Field Medicine Manual",
            ]
        );

        // Pagination check
        let page2 = reader
            .list_documents_by_taxon("medicine", 1, 1)
            .expect("list page 2");
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].title, "Chapter 2: Splinting Fractures");

        // Child documents ordered by doc_id ASC
        let book_doc = reader
            .get_document_by_slug("field-med-book")
            .expect("get book");
        let children = reader
            .list_child_documents(book_doc.doc_id)
            .expect("list children");
        let child_slugs: Vec<&str> = children.iter().map(|d| d.slug.as_str()).collect();
        assert_eq!(child_slugs, vec!["field-med-ch1", "field-med-ch2"]);

        // Document taxa ordered by taxon_slug ASC
        let ch1_doc = reader
            .get_document_by_slug("field-med-ch1")
            .expect("get ch1");
        let ch1_taxa = reader
            .list_document_taxa(ch1_doc.doc_id)
            .expect("list ch1 taxa");
        assert_eq!(ch1_taxa, vec!["medicine/first-aid", "trauma"]);
    }

    #[test]
    fn sanitize_fts_query_and_punctuation_queries_never_error() {
        assert_eq!(sanitize_fts_query("C++"), Some("\"C\"".to_owned()));
        assert_eq!(
            sanitize_fts_query("first-aid"),
            Some("\"first\" \"aid\"".to_owned())
        );
        assert_eq!(
            sanitize_fts_query("foo:bar"),
            Some("\"foo\" \"bar\"".to_owned())
        );
        assert_eq!(sanitize_fts_query("---!!!"), None);
        assert_eq!(sanitize_fts_query("   "), None);

        // Token cap at 64.
        let many = (0..100)
            .map(|i| format!("tok{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let sanitized = sanitize_fts_query(&many).expect("sanitized");
        assert_eq!(sanitized.split_whitespace().count(), MAX_FTS_QUERY_TOKENS);

        let guard = TempFileGuard::new("fts_punct");
        build_sample_pack(&guard.path, 2048);
        let reader = PackReader::open(&guard.path, 1024, 2).expect("open reader");

        // None of these punctuation-heavy queries may trigger SQLite FTS5 syntax errors.
        for raw in [
            "C++",
            "first-aid",
            "foo:bar",
            "solar:water \"unclosed -()",
            "---",
            "",
        ] {
            reader
                .search_fts(raw, 10)
                .unwrap_or_else(|e| panic!("query '{raw}' failed: {e}"));
        }

        // Structured column & OR queries continue to work.
        let tag_hits = reader.search_fts("tags:solar", 10).expect("tags:solar");
        assert_eq!(tag_hits.len(), 2);
        let or_hits = reader
            .search_fts("\"Composting\" OR \"Joinery\"", 10)
            .expect("OR query");
        assert_eq!(or_hits.len(), 2);
    }

    #[test]
    fn list_documents_by_taxon_fast_filtered_and_distinct_doc_types() {
        let guard = TempFileGuard::new("taxon_filtered");
        let meta_input = PackMetaInput {
            pack_id: "mixed-types".to_owned(),
            title: "Mixed Types".to_owned(),
            description: "Mixed doc types for taxon filtering".to_owned(),
            source_url: "https://example.org/mixed".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-04-01T00:00:00Z".to_owned(),
        };

        let mut writer =
            PackWriter::create(&guard.path, meta_input, SolidBlockConfig::default())
                .expect("create pack");

        for (slug, doc_type, title) in [
            ("wiki-stub", DocType::Article, "Wiki Stub Article"),
            ("field-book", DocType::Book, "Complete Field Book"),
            ("field-book-ch1", DocType::Chapter, "Chapter 1"),
            ("trauma-manual", DocType::Manual, "Trauma Manual"),
            ("qa-thread", DocType::Qa, "First Aid Q&A"),
        ] {
            let mut doc = make_doc(slug, title, title, &["medicine/first-aid"], false);
            doc.doc_type = doc_type;
            writer.add_document(doc);
        }
        writer.finish().expect("finish pack");

        let reader = PackReader::open(&guard.path, 1024, 2).expect("open reader");

        let distinct = reader.distinct_doc_types().expect("distinct_doc_types");
        assert_eq!(distinct.len(), 5);
        assert!(distinct.contains(&DocType::Book));
        assert!(distinct.contains(&DocType::Manual));
        assert!(distinct.contains(&DocType::Article));
        assert!(distinct.contains(&DocType::Chapter));
        assert!(distinct.contains(&DocType::Qa));

        let books_and_manuals = reader
            .list_documents_by_taxon_fast_filtered(
                "medicine",
                Some(&[DocType::Book, DocType::Manual]),
                10,
                0,
            )
            .expect("books & manuals");
        let slugs: Vec<&str> = books_and_manuals.iter().map(|d| d.slug.as_str()).collect();
        assert_eq!(slugs, vec!["field-book", "trauma-manual"]);

        let articles = reader
            .list_documents_by_taxon_fast_filtered("medicine", Some(&[DocType::Article]), 10, 0)
            .expect("articles");
        let article_slugs: Vec<&str> = articles.iter().map(|d| d.slug.as_str()).collect();
        assert_eq!(article_slugs, vec!["wiki-stub"]);

        let videos = reader
            .list_documents_by_taxon_fast_filtered("medicine", Some(&[DocType::Video]), 10, 0)
            .expect("videos");
        assert!(videos.is_empty());

        let all = reader
            .list_documents_by_taxon_fast_filtered("medicine", None, 10, 0)
            .expect("all");
        assert_eq!(all.len(), 5);
    }

    #[test]
    fn search_fts_filtered_and_btree_taxon_range_avoid_prefix_bleed() {
        let guard = TempFileGuard::new("filtered_search");
        let meta_input = PackMetaInput {
            pack_id: "filter-pack".to_owned(),
            title: "Filter Pack".to_owned(),
            description: "Tests SQL-level filtered search and B-tree taxon range".to_owned(),
            source_url: "https://example.org/filter".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let mut writer = PackWriter::create(
            &guard.path,
            meta_input,
            SolidBlockConfig {
                target_block_bytes: 2048,
                compression_level: 3,
                train_dict: false,
                dict_max_bytes: 0,
                ..SolidBlockConfig::default()
            },
        )
        .expect("create writer");

        let mut d1 = make_doc(
            "med-en",
            "Water Sterilization Manual",
            "Boiling water prevents waterborne disease.",
            &["medicine/sanitation"],
            false,
        );
        d1.doc_type = DocType::Manual;
        d1.language = "en".to_owned();
        writer.add_document(d1);

        let mut d2 = make_doc(
            "med-es",
            "Agua Esterilizacion",
            "Boiling water prevents waterborne disease in Spanish guide.",
            &["medicine/sanitation"],
            false,
        );
        d2.doc_type = DocType::Article;
        d2.language = "es".to_owned();
        writer.add_document(d2);

        // Adjacent prefix slug "medicine-alt" must NOT match "medicine" range query!
        let d3 = make_doc(
            "med-alt",
            "Water Alt",
            "Boiling water in an unrelated taxon.",
            &["medicine-alt/other"],
            false,
        );
        writer.add_document(d3);

        writer.finish().expect("finish pack");

        let reader = PackReader::open(&guard.path, 1024, 2).expect("open reader");

        // B-tree taxon count & list exclude "medicine-alt/other".
        assert_eq!(reader.count_documents_by_taxon("medicine").unwrap(), 2);
        let listed = reader.list_documents_by_taxon("medicine", 10, 0).unwrap();
        assert_eq!(listed.len(), 2);

        // Filtered FTS5 by taxon + doc_type + language.
        let hits = reader
            .search_fts_filtered(
                "boiling water",
                PackSearchFilter {
                    taxon: Some("medicine"),
                    doc_type: Some(DocType::Manual),
                    language: Some("EN"),
                },
                10,
            )
            .expect("filtered search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].slug, "med-en");

        let es_hits = reader
            .search_fts_filtered(
                "boiling water",
                PackSearchFilter {
                    taxon: Some("medicine"),
                    doc_type: None,
                    language: Some("es"),
                },
                10,
            )
            .expect("filtered es search");
        assert_eq!(es_hits.len(), 1);
        assert_eq!(es_hits[0].slug, "med-es");
    }

    #[test]
    fn shared_block_cache_enforces_global_budget_without_cross_pack_collisions() {
        let guard_a = TempFileGuard::new("shared_a");
        let guard_b = TempFileGuard::new("shared_b");
        let expected_a = build_sample_pack(&guard_a.path, 4096);
        let expected_b = build_sample_pack(&guard_b.path, 4096);

        let shared = SharedBlockCache::new(64 * 1024);
        let reader_a =
            PackReader::open_with_shared_cache(&guard_a.path, 1024, shared.clone()).unwrap();
        let reader_b =
            PackReader::open_with_shared_cache(&guard_b.path, 1024, shared.clone()).unwrap();

        let doc_a = reader_a.get_document_by_slug(&expected_a[0].0).unwrap();
        let doc_b = reader_b.get_document_by_slug(&expected_b[0].0).unwrap();

        assert_eq!(
            reader_a.read_document_body(&doc_a).unwrap(),
            expected_a[0].1
        );
        assert_eq!(
            reader_b.read_document_body(&doc_b).unwrap(),
            expected_b[0].1
        );

        let (entries, bytes) = shared.stats();
        assert_eq!(
            entries, 2,
            "distinct reader_ids must not collide on block_id 1"
        );
        assert!(bytes <= 64 * 1024);
        assert_eq!(reader_a.cache_stats(), (entries, bytes));
    }

    #[test]
    fn inflated_solid_block_raw_size_and_oversized_raw_blobs_are_rejected() {
        let guard = TempFileGuard::new("raw_size_mismatch_and_raw_blob");
        build_sample_pack(&guard.path, 4096);

        // 1. Inflate alpha-solar's solid_block raw_size above its actual decompressed byte length (still <= 16 MiB).
        {
            let conn = Connection::open(&guard.path).expect("open writable");
            let (block_id, actual_raw_size): (i64, i64) = conn
                .query_row(
                    "SELECT s.block_id, s.raw_size
                     FROM documents d
                     JOIN solid_blocks s ON s.block_id = d.block_id
                     WHERE d.slug = 'alpha-solar'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .expect("read alpha-solar block raw_size");
            conn.execute(
                "UPDATE solid_blocks SET raw_size = ?1 WHERE block_id = ?2",
                params![actual_raw_size + 4096, block_id],
            )
            .expect("inflate raw_size");

            // 2. Insert an oversized BlobEncoding::Raw blob (> MAX_BLOB_RAW_BYTES) via SQLite ZEROBLOB
            //    so the SQL CASE guard prevents Rust from materializing it.
            let oversized = (MAX_BLOB_RAW_BYTES + 1) as i64;
            conn.execute(
                "INSERT INTO blobs (blob_id, hash, mime_type, encoding, dict_id, raw_size, data)
                 VALUES (100, X'01020304', 'application/octet-stream', 'raw', NULL, ?1, ZEROBLOB(?1))",
                params![oversized],
            )
            .expect("insert oversized raw blob");
            conn.execute(
                "INSERT INTO asset_paths (path, blob_id) VALUES ('assets/huge.bin', 100)",
                [],
            )
            .expect("map huge.bin");

            // 3. Insert a Raw blob whose declared raw_size is small but stored LENGTH(data) > MAX_BLOB_RAW_BYTES.
            conn.execute(
                "INSERT INTO blobs (blob_id, hash, mime_type, encoding, dict_id, raw_size, data)
                 VALUES (101, X'05060708', 'application/octet-stream', 'raw', NULL, 16, ZEROBLOB(?1))",
                params![oversized],
            )
            .expect("insert stealth oversized raw blob");
            conn.execute(
                "INSERT INTO asset_paths (path, blob_id) VALUES ('assets/stealth-huge.bin', 101)",
                [],
            )
            .expect("map stealth-huge.bin");

            // 4. Insert a Raw blob whose declared raw_size != data.len().
            conn.execute(
                "INSERT INTO blobs (blob_id, hash, mime_type, encoding, dict_id, raw_size, data)
                 VALUES (102, X'090A0B0C', 'text/plain', 'raw', NULL, 99, X'616263')",
                [],
            )
            .expect("insert mismatched raw blob");
            conn.execute(
                "INSERT INTO asset_paths (path, blob_id) VALUES ('assets/mismatch.txt', 102)",
                [],
            )
            .expect("map mismatch.txt");
        }

        let reader = PackReader::open(&guard.path, 1024, 2).expect("open reader");

        // Solid block with inflated raw_size must fail with InvalidPack and NOT cache the block.
        let doc = reader.get_document_by_slug("alpha-solar").expect("get doc");
        let err = reader
            .read_document_body(&doc)
            .expect_err("inflated solid_block raw_size must be rejected");
        assert!(matches!(err, PergamonError::InvalidPack(_)), "{err:?}");
        assert_eq!(reader.cache_stats(), (0, 0));

        // Oversized and mismatched BlobEncoding::Raw assets must fail with InvalidPack.
        for asset in [
            "assets/huge.bin",
            "assets/stealth-huge.bin",
            "assets/mismatch.txt",
        ] {
            let err = reader
                .get_asset_by_path(asset)
                .expect_err(&format!("{asset} must be rejected"));
            assert!(
                matches!(err, PergamonError::InvalidPack(_)),
                "expected InvalidPack for {asset}, got {err:?}"
            );
        }
    }

    #[test]
    fn fts_detail_full_column_and_none_support_search_and_bm25_ranking() {
        use crate::pack::types::FtsDetail;

        for detail in [FtsDetail::Full, FtsDetail::Column, FtsDetail::None] {
            let guard = TempFileGuard::new(&format!("fts_detail_{detail}"));
            let meta_input = PackMetaInput {
                pack_id: format!("fts-{detail}"),
                title: "FTS Detail Test".to_owned(),
                description: "Tests FTS5 detail levels".to_owned(),
                source_url: "https://example.org/fts".to_owned(),
                license: "CC0-1.0".to_owned(),
                language: "en".to_owned(),
                media_tier: MediaTier::Text,
                created_at: "2026-12-13T00:00:00Z".to_owned(),
            };
            let config = SolidBlockConfig {
                target_block_bytes: 4096,
                compression_level: 3,
                train_dict: false,
                dict_max_bytes: 0,
                fts_detail: detail,
                ..SolidBlockConfig::default()
            };

            let mut writer =
                PackWriter::create(&guard.path, meta_input, config).expect("create writer");
            writer.add_document(make_doc(
                "high-relevance",
                "Water Purification",
                "Purification removes turbidity. Water purification and boiling ensure safe drinking water.",
                &["water", "purification"],
                false,
            ));
            writer.add_document(make_doc(
                "low-relevance",
                "General Wilderness Field Notes",
                "Shelter construction, timber framing, knot tying, compass navigation, celestial bearings, \
                 thermal mass masonry, cordage weaving, foraging safety, stove ventilation, and a brief \
                 passing mention of purification at the end of this long chapter.",
                &["shelter"],
                false,
            ));
            for i in 0..4 {
                writer.add_document(make_doc(
                    &format!("unrelated-{i}"),
                    &format!("Timber Joinery Part {i}"),
                    "Mortise and tenon joinery distributes roof loads cleanly without metal fasteners.",
                    &["carpentry"],
                    false,
                ));
            }
            writer.finish().expect("finish pack");

            let report = verify_pack(&guard.path).expect("verify_pack");
            assert!(
                report.is_ok(),
                "detail={detail} verify errors: {:?}",
                report.errors
            );

            let reader = PackReader::open(&guard.path, 1024, 2).expect("open reader");
            let hits = reader.search_fts("purification", 10).expect("search_fts");
            assert_eq!(hits.len(), 2, "detail={detail} expected 2 hits");
            assert!(
                hits[0].score.is_finite() && hits[1].score.is_finite(),
                "detail={detail} BM25 scores must be finite"
            );
            assert!(
                hits[0].score <= hits[1].score,
                "detail={detail} BM25 must be ordered ascending"
            );
            let slugs: Vec<&str> = hits.iter().map(|h| h.slug.as_str()).collect();
            assert!(slugs.contains(&"high-relevance"));
            assert!(slugs.contains(&"low-relevance"));
            if detail == FtsDetail::Full {
                assert!(
                    hits[0].score < hits[1].score,
                    "detail=full must differentiate BM25 scores: {} vs {}",
                    hits[0].score,
                    hits[1].score
                );
                assert_eq!(
                    hits[0].slug, "high-relevance",
                    "detail=full higher term density doc must rank first"
                );
            }

            let filtered = reader
                .search_fts_filtered(
                    "purification",
                    PackSearchFilter {
                        taxon: Some("water"),
                        doc_type: None,
                        language: None,
                    },
                    10,
                )
                .expect("filtered search");
            assert_eq!(filtered.len(), 1);
            assert_eq!(filtered[0].slug, "high-relevance");

            let multi = reader
                .search_fts("water purification", 10)
                .expect("multi-term search");
            assert_eq!(multi.len(), 1);
            assert_eq!(multi[0].slug, "high-relevance");

            let col_hits = reader
                .search_fts("tags:\"water/purification\"", 10)
                .expect("tags:\"water/purification\"");
            assert_eq!(
                col_hits.len(),
                1,
                "detail={detail} tags:\"water/purification\" must match"
            );
            assert_eq!(col_hits[0].slug, "high-relevance");

            if detail != FtsDetail::None {
                let single_col_hits = reader.search_fts("tags:water", 10).expect("tags:water");
                assert_eq!(single_col_hits.len(), 1);
                assert_eq!(single_col_hits[0].slug, "high-relevance");
            }
        }
    }

    #[test]
    fn legacy_v1_schema_without_codec_column_opens_reads_and_verifies() {
        use crate::pack::verify::{compute_all_table_digests, compute_root_hash};

        let guard = TempFileGuard::new("legacy_v1_no_codec");
        let raw_body = b"<article><h1>Legacy V1</h1><p>Pure zstd solid block without codec column.</p></article>";
        let comp_body = zstd::bulk::compress(raw_body, 3).expect("compress legacy block");
        let block_hash = *blake3::hash(raw_body).as_bytes();

        {
            let conn = Connection::open(&guard.path).expect("create legacy db");
            conn.execute_batch(&format!(
                "PRAGMA page_size = 4096;\n\
                 PRAGMA application_id = {};\n\
                 PRAGMA journal_mode = DELETE;\n\
                 PRAGMA foreign_keys = ON;\n\
                 CREATE TABLE pack_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);\n\
                 CREATE TABLE zstd_dicts (dict_id INTEGER PRIMARY KEY, dict BLOB NOT NULL);\n\
                 CREATE TABLE solid_blocks (\n\
                     block_id INTEGER PRIMARY KEY,\n\
                     dict_id  INTEGER REFERENCES zstd_dicts(dict_id),\n\
                     raw_size INTEGER NOT NULL,\n\
                     blake3   BLOB NOT NULL,\n\
                     data     BLOB NOT NULL\n\
                 );\n\
                 CREATE TABLE documents (\n\
                     doc_id         INTEGER PRIMARY KEY,\n\
                     slug           TEXT NOT NULL UNIQUE,\n\
                     parent_doc_id  INTEGER,\n\
                     doc_type       TEXT NOT NULL,\n\
                     title          TEXT NOT NULL,\n\
                     subtitle       TEXT,\n\
                     author         TEXT,\n\
                     published_year INTEGER,\n\
                     language       TEXT NOT NULL DEFAULT 'en',\n\
                     summary        TEXT,\n\
                     content_format TEXT NOT NULL,\n\
                     block_id       INTEGER REFERENCES solid_blocks(block_id),\n\
                     block_offset   INTEGER,\n\
                     block_length   INTEGER,\n\
                     toc_json       TEXT,\n\
                     metadata_json  TEXT,\n\
                     word_count     INTEGER NOT NULL DEFAULT 0\n\
                 );\n\
                 CREATE TABLE blobs (\n\
                     blob_id   INTEGER PRIMARY KEY,\n\
                     hash      BLOB NOT NULL UNIQUE,\n\
                     mime_type TEXT NOT NULL,\n\
                     encoding  TEXT NOT NULL,\n\
                     dict_id   INTEGER REFERENCES zstd_dicts(dict_id),\n\
                     raw_size  INTEGER NOT NULL,\n\
                     data      BLOB NOT NULL\n\
                 );\n\
                 CREATE TABLE asset_paths (\n\
                     path    TEXT PRIMARY KEY,\n\
                     blob_id INTEGER NOT NULL REFERENCES blobs(blob_id)\n\
                 );\n\
                 CREATE TABLE document_taxonomy (\n\
                     doc_id     INTEGER NOT NULL REFERENCES documents(doc_id),\n\
                     taxon_slug TEXT NOT NULL,\n\
                     PRIMARY KEY (doc_id, taxon_slug)\n\
                 );\n\
                 CREATE VIRTUAL TABLE fts_documents USING fts5(\n\
                     title, author, body_text, tags,\n\
                     content='',\n\
                     tokenize='porter unicode61 remove_diacritics 2'\n\
                 );\n\
                 CREATE TABLE integrity_chunks (\n\
                     chunk_id    INTEGER PRIMARY KEY,\n\
                     target      TEXT NOT NULL,\n\
                     blake3_hash BLOB NOT NULL\n\
                 );",
                schema::PERG_APPLICATION_ID
            ))
            .expect("init legacy schema");

            assert!(
                !schema::has_solid_blocks_codec_column(&conn).expect("check codec column"),
                "legacy schema must not have codec column"
            );

            conn.execute(
                "INSERT INTO pack_meta (key, value) VALUES ('format_version', '1')",
                [],
            )
            .expect("insert format_version");
            conn.execute(
                "INSERT INTO solid_blocks (block_id, dict_id, raw_size, blake3, data) VALUES (1, NULL, ?1, ?2, ?3)",
                params![raw_body.len() as i64, &block_hash[..], &comp_body],
            )
            .expect("insert solid_block");
            conn.execute(
                "INSERT INTO documents (
                    doc_id, slug, parent_doc_id, doc_type, title, subtitle, author, published_year,
                    language, summary, content_format, block_id, block_offset, block_length,
                    toc_json, metadata_json, word_count
                 ) VALUES (
                    1, 'legacy-doc', NULL, 'article', 'Legacy V1', NULL, 'Archivist', 2025,
                    'en', 'Legacy summary', 'html', 1, 0, ?1, NULL, NULL, 8
                 )",
                params![raw_body.len() as i64],
            )
            .expect("insert document");
            conn.execute(
                "INSERT INTO fts_documents (rowid, title, author, body_text, tags)
                 VALUES (1, 'Legacy V1', 'Archivist', 'Pure zstd solid block without codec column.', 'legacy')",
                [],
            )
            .expect("insert fts");
            conn.execute(
                "INSERT INTO integrity_chunks (target, blake3_hash) VALUES ('solid_block:1', ?1)",
                params![&block_hash[..]],
            )
            .expect("insert block chunk");

            PackMeta {
                pack_id: "legacy-v1".to_owned(),
                title: "Legacy V1 Pack".to_owned(),
                description: "Pre-codec schema".to_owned(),
                source_url: "https://example.org/legacy".to_owned(),
                license: "CC0-1.0".to_owned(),
                language: "en".to_owned(),
                media_tier: MediaTier::Text,
                created_at: "2025-01-01T00:00:00Z".to_owned(),
                document_count: 1,
                raw_bytes: raw_body.len() as u64,
                compressed_bytes: comp_body.len() as u64,
                root_hash: String::new(),
            }
            .write_to_conn(&conn)
            .expect("write pack_meta");

            for (target, digest) in compute_all_table_digests(&conn).expect("table digests") {
                conn.execute(
                    "INSERT INTO integrity_chunks (target, blake3_hash) VALUES (?1, ?2)",
                    params![target, digest.as_slice()],
                )
                .expect("insert table chunk");
            }
            let root_hash = compute_root_hash(&conn).expect("root hash");
            conn.execute(
                "INSERT OR REPLACE INTO pack_meta (key, value) VALUES ('root_hash', ?1)",
                params![root_hash],
            )
            .expect("update root_hash");
        }

        let report = verify_pack(&guard.path).expect("verify legacy pack");
        assert!(report.is_ok(), "legacy verify errors: {:?}", report.errors);

        let reader = PackReader::open(&guard.path, 1024, 2).expect("open legacy pack");
        let doc = reader.get_document_by_slug("legacy-doc").expect("get doc");
        let body = reader.read_document_body(&doc).expect("read legacy body");
        assert_eq!(body.as_slice(), raw_body);

        let hits = reader.search_fts("zstd", 5).expect("search legacy fts");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].slug, "legacy-doc");
    }

    #[test]
    fn lzma2_zip_bomb_corrupted_truncated_and_trailing_payloads_rejected_by_reader() {
        use lzma_rust2::{XzOptions, XzWriter};
        use std::io::Write;

        let guard = TempFileGuard::new("lzma2_bomb_and_corrupt");
        let meta_input = PackMetaInput {
            pack_id: "lzma2-sec".to_owned(),
            title: "LZMA2 Security Test".to_owned(),
            description: "Tests bounded LZMA2 decoding".to_owned(),
            source_url: "https://example.org/lzma2-sec".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let config = SolidBlockConfig {
            target_block_bytes: 4096,
            compression_level: 1,
            train_dict: false,
            dict_max_bytes: 0,
            codec: BlockCodec::Lzma2,
            ..SolidBlockConfig::default()
        };

        let mut writer =
            PackWriter::create(&guard.path, meta_input, config).expect("create writer");
        writer.add_document(make_doc(
            "target-doc",
            "Target",
            "Sample LZMA2 document body for bounded decoding tests.",
            &["water"],
            false,
        ));
        writer.finish().expect("finish pack");

        let (orig_raw_size, orig_xz): (i64, Vec<u8>) = {
            let conn = Connection::open(&guard.path).expect("open db");
            conn.query_row(
                "SELECT raw_size, data FROM solid_blocks WHERE block_id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("read original block")
        };

        // 1. Zip bomb: 256 KiB of zeros compressed into a tiny XZ stream, claiming raw_size = 64.
        let mut bomb_writer =
            XzWriter::new(Vec::new(), XzOptions::with_preset(0)).expect("xz writer");
        bomb_writer
            .write_all(&vec![0u8; 256 * 1024])
            .expect("write bomb");
        let bomb_xz = bomb_writer.finish().expect("finish bomb");
        {
            let conn = Connection::open(&guard.path).expect("open writable");
            conn.execute(
                "UPDATE solid_blocks SET raw_size = 64, data = ?1 WHERE block_id = 1",
                params![&bomb_xz],
            )
            .expect("write bomb");
        }
        let reader = PackReader::open(&guard.path, 1024, 2).expect("open reader");
        let doc = reader.get_document_by_slug("target-doc").expect("get doc");
        let err = reader
            .read_document_body(&doc)
            .expect_err("zip bomb must be rejected");
        assert!(matches!(err, PergamonError::InvalidPack(_)), "{err:?}");
        assert_eq!(reader.cache_stats(), (0, 0));

        // 2. Corrupted byte in valid XZ stream.
        let mut corrupted = orig_xz.clone();
        let mid = corrupted.len() / 2;
        corrupted[mid] ^= 0xFF;
        {
            let conn = Connection::open(&guard.path).expect("open writable");
            conn.execute(
                "UPDATE solid_blocks SET raw_size = ?1, data = ?2 WHERE block_id = 1",
                params![orig_raw_size, &corrupted],
            )
            .expect("write corrupted");
        }
        let reader = PackReader::open(&guard.path, 1024, 2).expect("open reader");
        let err = reader
            .read_document_body(&doc)
            .expect_err("corrupted xz must be rejected");
        assert!(matches!(err, PergamonError::Compression(_)), "{err:?}");

        // 3. Truncated XZ stream.
        let truncated = &orig_xz[..orig_xz.len() / 2];
        {
            let conn = Connection::open(&guard.path).expect("open writable");
            conn.execute(
                "UPDATE solid_blocks SET raw_size = ?1, data = ?2 WHERE block_id = 1",
                params![orig_raw_size, truncated],
            )
            .expect("write truncated");
        }
        let reader = PackReader::open(&guard.path, 1024, 2).expect("open reader");
        let err = reader
            .read_document_body(&doc)
            .expect_err("truncated xz must be rejected");
        assert!(matches!(err, PergamonError::Compression(_)), "{err:?}");

        // 4. Inflated raw_size > actual stream output length.
        {
            let conn = Connection::open(&guard.path).expect("open writable");
            conn.execute(
                "UPDATE solid_blocks SET raw_size = ?1, data = ?2 WHERE block_id = 1",
                params![orig_raw_size + 128, &orig_xz],
            )
            .expect("write inflated raw_size");
        }
        let reader = PackReader::open(&guard.path, 1024, 2).expect("open reader");
        let err = reader
            .read_document_body(&doc)
            .expect_err("inflated raw_size must be rejected");
        assert!(matches!(err, PergamonError::InvalidPack(_)), "{err:?}");

        // 5. Trailing bytes after valid XZ stream.
        let mut trailing = orig_xz.clone();
        trailing.extend_from_slice(b"junk");
        {
            let conn = Connection::open(&guard.path).expect("open writable");
            conn.execute(
                "UPDATE solid_blocks SET raw_size = ?1, data = ?2 WHERE block_id = 1",
                params![orig_raw_size, &trailing],
            )
            .expect("write trailing bytes");
        }
        let reader = PackReader::open(&guard.path, 1024, 2).expect("open reader");
        let err = reader
            .read_document_body(&doc)
            .expect_err("trailing bytes must be rejected");
        assert!(matches!(err, PergamonError::InvalidPack(_)), "{err:?}");
    }

    #[test]
    fn lzma2_rejects_unclamped_64mib_dict_header_and_clamps_high_preset_writes() {
        use lzma_rust2::{XzOptions, XzWriter};
        use std::io::Write;

        // Unclamped preset 9 encodes a 64 MiB dictionary header, exceeding MAX_LZMA2_DECODER_MEM_KB (17 MiB).
        let payload = b"small payload wrapped in an oversized 64 MiB LZMA2 dictionary header";
        let mut writer =
            XzWriter::new(Vec::new(), XzOptions::with_preset(9)).expect("xz writer preset 9");
        writer.write_all(payload).expect("write payload");
        let huge_dict_xz = writer.finish().expect("finish xz");

        let err = decompress_lzma2(&huge_dict_xz, payload.len())
            .expect_err("64 MiB dict header must be rejected before allocation");
        assert!(matches!(err, PergamonError::Compression(_)), "{err:?}");

        // PackWriter with BlockCodec::Lzma2 and compression_level 19 clamps preset & dict_size
        // so reading and verification succeed well within the 17 MiB decoder cap.
        let guard = TempFileGuard::new("lzma2_clamped_level19");
        let meta_input = PackMetaInput {
            pack_id: "lzma2-clamped".to_owned(),
            title: "LZMA2 Clamped".to_owned(),
            description: "Tests LZMA2 dict_size clamping at high compression levels".to_owned(),
            source_url: "https://example.org/lzma2-clamped".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let config = SolidBlockConfig {
            target_block_bytes: 8192,
            compression_level: 19,
            train_dict: false,
            dict_max_bytes: 0,
            codec: BlockCodec::Lzma2,
            ..SolidBlockConfig::default()
        };
        let mut pack_writer =
            PackWriter::create(&guard.path, meta_input, config).expect("create writer");
        let doc_in = make_doc(
            "clamped-doc",
            "Clamped LZMA2",
            &"Solar water disinfection field notes compressed with clamped LZMA2 dictionary. "
                .repeat(20),
            &["water"],
            false,
        );
        let expected_body = doc_in.body.clone();
        pack_writer.add_document(doc_in);
        pack_writer.finish().expect("finish pack");

        let report = verify_pack(&guard.path).expect("verify_pack");
        assert!(report.is_ok(), "unexpected errors: {:?}", report.errors);

        let reader = PackReader::open(&guard.path, 1024, 2).expect("open reader");
        let doc = reader.get_document_by_slug("clamped-doc").expect("get doc");
        let body = reader.read_document_body(&doc).expect("read body");
        assert_eq!(body, expected_body);
    }

    #[test]
    fn oversized_solid_block_zeroblob_is_rejected_without_materializing() {
        let guard = TempFileGuard::new("oversized_solid_block_zeroblob");
        build_sample_pack(&guard.path, 4096);

        let oversized = (MAX_STORED_SOLID_BLOCK_BYTES + 1) as i64;
        let block_id: i64 = {
            let conn = Connection::open(&guard.path).expect("open writable");
            let bid: i64 = conn
                .query_row(
                    "SELECT block_id FROM documents WHERE slug = 'alpha-solar'",
                    [],
                    |r| r.get(0),
                )
                .expect("lookup alpha-solar block_id");
            conn.execute(
                "UPDATE solid_blocks SET raw_size = 16, data = ZEROBLOB(?1) WHERE block_id = ?2",
                params![oversized, bid],
            )
            .expect("inject oversized solid_block zeroblob");
            bid
        };

        let reader = PackReader::open(&guard.path, 1024, 2).expect("open reader");
        let doc = reader.get_document_by_slug("alpha-solar").expect("get doc");
        let err = reader
            .read_document_body(&doc)
            .expect_err("oversized solid_block zeroblob must be rejected");
        assert!(matches!(err, PergamonError::InvalidPack(_)), "{err:?}");
        assert_eq!(reader.cache_stats(), (0, 0));

        let report = verify_pack(&guard.path).expect("verify_pack must not OOM");
        assert!(!report.is_ok());
        assert!(
            report.errors.iter().any(|e| {
                e.contains(&format!("solid_block:{block_id}"))
                    && e.contains("exceeds maximum allowed")
            }),
            "errors: {:?}",
            report.errors
        );
    }

    #[test]
    fn get_asset_by_path_allows_zstd_framing_headroom_and_rejects_above_stored_cap() {
        use crate::pack::types::{MAX_STORED_BLOB_BYTES, MediaTier};

        let guard = TempFileGuard::new("asset_headroom");
        let meta_input = PackMetaInput {
            pack_id: "asset-headroom".to_owned(),
            title: "Asset Headroom".to_owned(),
            description: "Tests MAX_STORED_BLOB_BYTES headroom".to_owned(),
            source_url: "https://example.org/headroom".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let writer = PackWriter::create(&guard.path, meta_input, SolidBlockConfig::default())
            .expect("create writer");
        writer.finish().expect("finish empty pack");

        // Build a valid Zstd-compressed payload whose uncompressed size is MAX_BLOB_RAW_BYTES
        // and whose stored size exceeds MAX_BLOB_RAW_BYTES (incompressible random-like data? No,
        // we can wrap raw_size = MAX_BLOB_RAW_BYTES or use a stored size > MAX_BLOB_RAW_BYTES
        // by appending a skippable Zstd frame, which is valid Zstd framing!).
        let raw_payload = vec![0x41u8; MAX_BLOB_RAW_BYTES];
        let mut compressed = zstd::bulk::compress(&raw_payload, 1).expect("compress 32MiB");
        // Append a valid Zstd skippable frame (magic 0x184D2A50, size 64 KiB - compressed.len() + 100)
        // so stored length > MAX_BLOB_RAW_BYTES while <= MAX_STORED_BLOB_BYTES.
        let pad_len = (MAX_BLOB_RAW_BYTES - compressed.len()) + 128;
        compressed.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
        compressed.extend_from_slice(&(pad_len as u32).to_le_bytes());
        compressed.resize(compressed.len() + pad_len, 0u8);
        assert!(compressed.len() > MAX_BLOB_RAW_BYTES);
        assert!(compressed.len() <= MAX_STORED_BLOB_BYTES);

        {
            let conn = rusqlite::Connection::open(&guard.path).expect("open rw");
            conn.execute(
                "INSERT INTO blobs (blob_id, hash, mime_type, encoding, dict_id, raw_size, data)
                 VALUES (1, X'01020304', 'application/octet-stream', 'zstd', NULL, ?1, ?2)",
                params![MAX_BLOB_RAW_BYTES as i64, &compressed],
            )
            .expect("insert zstd blob with headroom");
            conn.execute(
                "INSERT INTO asset_paths (path, blob_id) VALUES ('assets/max-zstd.bin', 1)",
                [],
            )
            .expect("map max-zstd.bin");

            // Also insert a blob exceeding MAX_STORED_BLOB_BYTES via ZEROBLOB.
            let over_stored = (MAX_STORED_BLOB_BYTES + 1) as i64;
            conn.execute(
                "INSERT INTO blobs (blob_id, hash, mime_type, encoding, dict_id, raw_size, data)
                 VALUES (2, X'05060708', 'application/octet-stream', 'zstd', NULL, 16, ZEROBLOB(?1))",
                params![over_stored],
            )
            .expect("insert over-stored blob");
            conn.execute(
                "INSERT INTO asset_paths (path, blob_id) VALUES ('assets/over-stored.bin', 2)",
                [],
            )
            .expect("map over-stored.bin");
        }

        let reader = PackReader::open(&guard.path, 1024, 1).expect("open reader");
        let (mime, decoded) = reader
            .get_asset_by_path("assets/max-zstd.bin")
            .expect("zstd blob with framing headroom must succeed");
        assert_eq!(mime, "application/octet-stream");
        assert_eq!(decoded.len(), MAX_BLOB_RAW_BYTES);

        let err = reader
            .get_asset_by_path("assets/over-stored.bin")
            .expect_err("blob > MAX_STORED_BLOB_BYTES must be rejected");
        assert!(matches!(err, PergamonError::InvalidPack(_)), "{err:?}");
    }

    #[test]
    fn fts_detail_none_ranks_exact_title_ahead_of_alphabetical_body_matches() {
        use crate::pack::types::FtsDetail;

        let guard = TempFileGuard::new("fts_detail_none_title_order");
        let meta_input = PackMetaInput {
            pack_id: "compact-med".to_owned(),
            title: "Compact Medical Pack".to_owned(),
            description: "Tests detail=none title ranking before LIMIT".to_owned(),
            source_url: "https://example.org/med".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-16T00:00:00Z".to_owned(),
        };
        let config = SolidBlockConfig {
            target_block_bytes: 4096,
            compression_level: 3,
            train_dict: false,
            dict_max_bytes: 0,
            fts_detail: FtsDetail::None,
            ..SolidBlockConfig::default()
        };

        let mut writer =
            PackWriter::create(&guard.path, meta_input, config).expect("create writer");
        // Insert 15 alphabetically earlier body-only mentions before the canonical article.
        for i in 0..15 {
            writer.add_document(make_doc(
                &format!("a-drug-{i:02}"),
                &format!("Acne Drug {i:02}"),
                "Rare adverse reactions include anaphylaxis and skin rash.",
                &["medicine"],
                false,
            ));
        }
        writer.add_document(make_doc(
            "anaphylaxis",
            "Anaphylaxis",
            "Anaphylaxis is a severe allergic reaction treated with epinephrine.",
            &["medicine"],
            false,
        ));
        writer.finish().expect("finish pack");

        let reader = PackReader::open(&guard.path, 2048, 4).expect("open pack");
        let hits = reader.search_fts("anaphylaxis", 3).expect("search");
        assert_eq!(hits.len(), 3);
        assert_eq!(
            hits[0].slug, "anaphylaxis",
            "exact title match must outrank earlier rowid body-only matches on detail=none packs"
        );
    }
}

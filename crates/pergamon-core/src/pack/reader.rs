//! Bounded-RAM solid-block `.perg` reader with LRU block caching and FTS5 search.

use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{Connection, OptionalExtension, params, params_from_iter, types::Value};

use crate::error::{PergamonError, Result};
use crate::pack::schema;
use crate::pack::types::{
    BlobEncoding, ContentFormat, DocType, DocumentRecord, PackMeta, SearchHit,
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

/// Thread-safe, bounded-RAM random-access reader for `.perg` v1 archives.
pub struct PackReader {
    reader_id: u64,
    meta: PackMeta,
    dicts: HashMap<i64, Vec<u8>>,
    conn: Mutex<Connection>,
    cache: SharedBlockCache,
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
        let dicts = load_dicts(&conn)?;
        let reader_id = NEXT_READER_ID.fetch_add(1, Ordering::Relaxed);

        Ok(Self {
            reader_id,
            meta,
            dicts,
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
        let max_blob_i64 = i64::try_from(MAX_BLOB_RAW_BYTES).unwrap_or(i64::MAX);
        let row = {
            let conn = self.lock_conn();
            conn.query_row(
                "SELECT b.mime_type, b.encoding, b.dict_id, b.raw_size, LENGTH(b.data),
                        CASE WHEN LENGTH(b.data) <= ?2 THEN b.data ELSE NULL END
                 FROM asset_paths a
                 JOIN blobs b ON b.blob_id = a.blob_id
                 WHERE a.path = ?1",
                params![path, max_blob_i64],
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
                "asset '{path}' stored blob length {} exceeds maximum allowed {MAX_BLOB_RAW_BYTES} bytes",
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
                    bm25(fts_documents) AS score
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

        let limit_param = bind_values.len() + 1;
        sql.push_str(&format!(" ORDER BY score ASC LIMIT ?{limit_param}"));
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

        let row: Option<(Option<i64>, i64, Vec<u8>)> = {
            let conn = self.lock_conn();
            conn.query_row(
                "SELECT dict_id, raw_size, data FROM solid_blocks WHERE block_id = ?1",
                params![block_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
        };

        let (dict_id, raw_size, data) =
            row.ok_or_else(|| PergamonError::NotFound(format!("solid_block {block_id}")))?;
        let capacity = usize::try_from(raw_size).map_err(|_| {
            PergamonError::InvalidPack(format!(
                "solid_block {block_id} invalid raw_size {raw_size}"
            ))
        })?;
        if capacity > MAX_SOLID_BLOCK_RAW_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                "solid_block {block_id} raw_size {capacity} exceeds maximum allowed {MAX_SOLID_BLOCK_RAW_BYTES} bytes"
            )));
        }

        let raw = decompress_zstd(&data, dict_id, &self.dicts, capacity)?;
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

/// Detects well-formed structured FTS5 queries used by internal callers (`tags:medicine`,
/// `tags:"energy/electronics"`, or `"tok1" OR "tok2"`). Arbitrary raw user queries like
/// `C++`, `first-aid`, or `foo:bar` return `false` and go directly through [`sanitize_fts_query`].
fn is_structured_fts_query(q: &str) -> bool {
    const FTS_COLUMNS: [&str; 4] = ["title", "author", "body_text", "tags"];

    if let Some((col, val)) = q.split_once(':') {
        if FTS_COLUMNS.contains(&col) && !val.is_empty() {
            if let Some(inner) = val.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                return !inner.is_empty()
                    && !inner.contains('"')
                    && !inner.bytes().any(|b| b.is_ascii_control());
            }
            return val.chars().all(|c| c.is_alphanumeric() || c == '_');
        }
        return false;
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

fn load_dicts(conn: &Connection) -> Result<HashMap<i64, Vec<u8>>> {
    let mut stmt = conn.prepare("SELECT dict_id, dict FROM zstd_dicts")?;
    let mut rows = stmt.query([])?;
    let mut dicts = HashMap::new();
    while let Some(row) = rows.next()? {
        let dict_id: i64 = row.get(0)?;
        let dict: Vec<u8> = row.get(1)?;
        dicts.insert(dict_id, dict);
    }
    Ok(dicts)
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
}

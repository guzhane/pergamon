//! Topic-sorted solid-block Zstd writer with streaming SQLite staging, deterministic
//! reservoir dictionary sampling, complete table/asset integrity digests, and atomic commits.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use lzma_rust2::{XzOptions, XzWriter};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{PergamonError, Result};
use crate::pack::index_mode::build_fts_body_for_mode;
use crate::pack::schema;
use crate::pack::types::{
    BlobEncoding, BlockCodec, CompressionProfile, ContentFormat, DocType, DocumentInput, FtsDetail,
    IndexMode, MAX_BLOB_RAW_BYTES, MAX_SOLID_BLOCK_RAW_BYTES, PackMeta, PackMetaInput,
};
use crate::pack::verify;

/// Deterministic PRNG seed (`"PERGDICT"`) for Algorithm-R Zstd dictionary reservoir sampling.
const DICT_RESERVOIR_SEED: u64 = 0x5045_5247_4449_4354;

/// Maximum number of document bodies retained in the dictionary training reservoir.
const DICT_RESERVOIR_MAX_SAMPLES: usize = 4096;

/// Maximum byte prefix copied per sampled document body (16 KiB -> <= 64 MiB worst-case RAM).
const DICT_RESERVOIR_MAX_SAMPLE_BYTES: usize = 16 * 1024;

/// Monotonic process-local counter for sibling temp file names.
static WRITER_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Configuration for solid-block compression, dictionary training, FTS5 detail, and SQLite page size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SolidBlockConfig {
    /// Target uncompressed size for each solid block in bytes (default: 128 KiB).
    pub target_block_bytes: usize,
    /// Compression level: Zstd `1..=22` or LZMA2/XZ preset `0..=9` (default: 19).
    pub compression_level: i32,
    /// Whether to train a shared Zstd dictionary across document bodies (default: true).
    pub train_dict: bool,
    /// Maximum trained dictionary size in bytes (default: 112 KiB).
    pub dict_max_bytes: usize,
    /// Solid-block compression codec (default: [`BlockCodec::Zstd`]).
    pub codec: BlockCodec,
    /// SQLite FTS5 `detail` storage mode (default: [`FtsDetail::Full`]).
    pub fts_detail: FtsDetail,
    /// Hybrid FTS5 indexing mode controlling `fts_documents.body_text` density (default: [`IndexMode::Full`]).
    pub index_mode: IndexMode,
    /// SQLite database page size in bytes, power of two in `4096..=65536` (default: 16384).
    pub page_size: u32,
}

impl SolidBlockConfig {
    /// Constructs a [`SolidBlockConfig`] preset from a [`CompressionProfile`].
    #[must_use]
    pub fn from_profile(profile: CompressionProfile) -> Self {
        match profile {
            CompressionProfile::Fast => Self {
                target_block_bytes: 131_072,
                compression_level: 19,
                train_dict: true,
                dict_max_bytes: 112 * 1024,
                codec: BlockCodec::Zstd,
                fts_detail: FtsDetail::Full,
                index_mode: IndexMode::Full,
                page_size: 16_384,
            },
            CompressionProfile::Compact => Self {
                target_block_bytes: 524_288,
                compression_level: 22,
                train_dict: true,
                dict_max_bytes: 256 * 1024,
                codec: BlockCodec::Zstd,
                fts_detail: FtsDetail::Column,
                index_mode: IndexMode::Full,
                page_size: 16_384,
            },
            CompressionProfile::Archive => Self {
                target_block_bytes: 2 * 1024 * 1024,
                compression_level: 6,
                train_dict: false,
                dict_max_bytes: 0,
                codec: BlockCodec::Lzma2,
                fts_detail: FtsDetail::Column,
                index_mode: IndexMode::Full,
                page_size: 16_384,
            },
        }
    }
}

impl Default for SolidBlockConfig {
    fn default() -> Self {
        Self::from_profile(CompressionProfile::Fast)
    }
}

/// Deterministic Algorithm-R reservoir sampler for bounded-RAM Zstd dictionary training.
struct ReservoirSampler {
    rng_state: u64,
    seen: u64,
    samples: Vec<Vec<u8>>,
}

impl ReservoirSampler {
    fn new() -> Self {
        Self {
            rng_state: DICT_RESERVOIR_SEED,
            seen: 0,
            samples: Vec::new(),
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.rng_state = self.rng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn consider(&mut self, body: &[u8]) {
        if body.is_empty() {
            return;
        }
        self.seen += 1;
        let capped = &body[..body.len().min(DICT_RESERVOIR_MAX_SAMPLE_BYTES)];
        if self.samples.len() < DICT_RESERVOIR_MAX_SAMPLES {
            self.samples.push(capped.to_vec());
        } else {
            let slot = (self.next_u64() % self.seen) as usize;
            if slot < DICT_RESERVOIR_MAX_SAMPLES {
                self.samples[slot] = capped.to_vec();
            }
        }
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.samples.shrink_to_fit();
    }
}

/// Streaming builder for `.perg` v1 archives.
///
/// Spools document inputs into a temporary sibling SQLite staging database instead of
/// retaining all bodies in RAM, builds into a sibling `.building-*.tmp` file, writes
/// complete bi-directional and `table:*` BLAKE3 integrity chunks, and atomically renames
/// the finished archive into place on [`Self::finish`].
pub struct PackWriter {
    target_path: PathBuf,
    building_path: PathBuf,
    staging_path: PathBuf,
    conn: Option<Connection>,
    staging_conn: Option<Connection>,
    meta: PackMetaInput,
    config: SolidBlockConfig,
    reservoir: ReservoirSampler,
    doc_count: u64,
    blob_hashes: HashMap<[u8; 32], i64>,
    media_files: HashMap<String, [u8; 32]>,
    map_files: HashMap<String, [u8; 32]>,
    raw_bytes: u64,
    compressed_bytes: u64,
    deferred_err: Option<PergamonError>,
    committed: bool,
}

impl Drop for PackWriter {
    fn drop(&mut self) {
        self.conn.take();
        self.staging_conn.take();
        remove_sqlite_file_and_sidecars(&self.staging_path);
        if !self.committed {
            remove_sqlite_file_and_sidecars(&self.building_path);
        }
    }
}

impl PackWriter {
    /// Creates a fresh streaming `.perg` archive builder targeting `path`.
    ///
    /// Writes to sibling temporary files until [`Self::finish`] succeeds and atomically
    /// renames the completed `.perg` into `path`.
    pub fn create(path: &Path, meta: PackMetaInput, config: SolidBlockConfig) -> Result<Self> {
        let pid = std::process::id();
        let seq = WRITER_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let building_path = sibling_temp_path(path, &format!(".building-{pid}-{seq}.tmp"));
        let staging_path = sibling_temp_path(path, &format!(".staging-{pid}-{seq}.tmp"));

        remove_sqlite_file_and_sidecars(&building_path);
        remove_sqlite_file_and_sidecars(&staging_path);

        let conn = match Connection::open(&building_path) {
            Ok(c) => c,
            Err(err) => {
                remove_sqlite_file_and_sidecars(&building_path);
                return Err(err.into());
            }
        };

        if let Err(err) = init_building_db(&conn, &config) {
            drop(conn);
            remove_sqlite_file_and_sidecars(&building_path);
            return Err(err);
        }

        let staging_conn = match Connection::open(&staging_path) {
            Ok(c) => c,
            Err(err) => {
                drop(conn);
                remove_sqlite_file_and_sidecars(&building_path);
                remove_sqlite_file_and_sidecars(&staging_path);
                return Err(err.into());
            }
        };

        if let Err(err) = init_staging_db(&staging_conn) {
            drop(staging_conn);
            drop(conn);
            remove_sqlite_file_and_sidecars(&building_path);
            remove_sqlite_file_and_sidecars(&staging_path);
            return Err(err);
        }

        Ok(Self {
            target_path: path.to_path_buf(),
            building_path,
            staging_path,
            conn: Some(conn),
            staging_conn: Some(staging_conn),
            meta,
            config,
            reservoir: ReservoirSampler::new(),
            doc_count: 0,
            blob_hashes: HashMap::new(),
            media_files: HashMap::new(),
            map_files: HashMap::new(),
            raw_bytes: 0,
            compressed_bytes: 0,
            deferred_err: None,
            committed: false,
        })
    }

    /// Spools a document into the on-disk staging database to be sorted, compressed into
    /// solid blocks, and indexed on [`Self::finish`].
    ///
    /// Any I/O or SQLite error encountered while staging is recorded and returned at the
    /// start of [`Self::finish`].
    pub fn add_document(&mut self, doc: DocumentInput) {
        if self.deferred_err.is_some() {
            return;
        }

        if doc.body.len() > MAX_SOLID_BLOCK_RAW_BYTES {
            self.deferred_err = Some(PergamonError::InvalidPack(format!(
                "document '{}' body size {} exceeds maximum solid block size {} bytes",
                doc.slug,
                doc.body.len(),
                MAX_SOLID_BLOCK_RAW_BYTES
            )));
            return;
        }

        if self.config.train_dict && self.config.codec == BlockCodec::Zstd {
            self.reservoir.consider(&doc.body);
        }

        let primary_taxon = doc.taxonomy.first().map(String::as_str).unwrap_or("");
        let rank = doc_type_rank(doc.doc_type);
        let taxonomy_json = match serde_json::to_string(&doc.taxonomy) {
            Ok(s) => s,
            Err(err) => {
                self.deferred_err = Some(PergamonError::InvalidPack(format!(
                    "failed to serialize taxonomy for '{}': {err}",
                    doc.slug
                )));
                return;
            }
        };

        let Some(staging) = self.staging_conn.as_ref() else {
            self.deferred_err = Some(PergamonError::InvalidPack(
                "staging database already closed".to_owned(),
            ));
            return;
        };

        let res = staging.execute(
            "INSERT INTO staging_docs (
                primary_taxon, doc_type_rank, slug, parent_slug, doc_type, title, subtitle,
                author, published_year, language, summary, content_format, body, plain_text,
                toc_json, metadata_json, word_count, taxonomy_json
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                ?15, ?16, ?17, ?18
             )",
            params![
                primary_taxon,
                rank,
                &doc.slug,
                &doc.parent_slug,
                doc.doc_type.to_string(),
                &doc.title,
                &doc.subtitle,
                &doc.author,
                doc.published_year,
                &doc.language,
                &doc.summary,
                doc.content_format.to_string(),
                &doc.body,
                &doc.plain_text,
                &doc.toc_json,
                &doc.metadata_json,
                doc.word_count as i64,
                &taxonomy_json,
            ],
        );

        match res {
            Ok(_) => {
                self.doc_count += 1;
            }
            Err(err) => {
                self.deferred_err = Some(PergamonError::Sqlite(err));
            }
        }
    }

    /// Stores a content-addressed media blob, deduplicating identical raw payloads via BLAKE3.
    pub fn add_blob(
        &mut self,
        mime_type: &str,
        encoding: BlobEncoding,
        raw_data: &[u8],
    ) -> Result<i64> {
        if raw_data.len() > MAX_BLOB_RAW_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                "blob size {} exceeds maximum allowed {} bytes",
                raw_data.len(),
                MAX_BLOB_RAW_BYTES
            )));
        }

        let hash = blake3::hash(raw_data);
        let hash_bytes = *hash.as_bytes();

        if let Some(&existing_id) = self.blob_hashes.get(&hash_bytes) {
            return Ok(existing_id);
        }

        let stored_data = match encoding {
            BlobEncoding::Zstd => zstd::bulk::compress(raw_data, self.config.compression_level)
                .map_err(|err| PergamonError::Compression(err.to_string()))?,
            BlobEncoding::Raw => raw_data.to_vec(),
        };

        let encoding_str = encoding.to_string();
        let conn = self.conn_ref()?;
        conn.execute(
            "INSERT INTO blobs (hash, mime_type, encoding, dict_id, raw_size, data)
             VALUES (?1, ?2, ?3, NULL, ?4, ?5)",
            params![
                &hash_bytes[..],
                mime_type,
                encoding_str,
                raw_data.len() as i64,
                &stored_data,
            ],
        )?;
        let blob_id = conn.last_insert_rowid();

        let target = format!("blob:{blob_id}");
        conn.execute(
            "INSERT INTO integrity_chunks (target, blake3_hash) VALUES (?1, ?2)",
            params![target, &hash_bytes[..]],
        )?;

        self.blob_hashes.insert(hash_bytes, blob_id);
        self.raw_bytes += raw_data.len() as u64;
        self.compressed_bytes += stored_data.len() as u64;

        Ok(blob_id)
    }

    /// Maps a pack-relative asset path to an already-stored `blob_id`.
    pub fn map_asset_path(&mut self, path: &str, blob_id: i64) -> Result<()> {
        let conn = self.conn_ref()?;
        conn.execute(
            "INSERT OR REPLACE INTO asset_paths (path, blob_id) VALUES (?1, ?2)",
            params![path, blob_id],
        )?;
        Ok(())
    }

    /// Registers a companion media file (located under `<pack_without_ext>.media/<rel_path>`)
    /// in `integrity_chunks` so [`Self::finish`] folds it into `root_hash` and
    /// `verify_pack` verifies its BLAKE3 digest.
    ///
    /// Repeated registrations of the same `rel_path` with an identical `blake3_hash` are
    /// deduplicated; a conflicting hash for the same path returns an error.
    pub fn register_media_file(&mut self, rel_path: &str, blake3_hash: [u8; 32]) -> Result<()> {
        if !verify::is_safe_relative_media_path(rel_path) {
            return Err(PergamonError::InvalidPack(format!(
                "unsafe media relative path '{rel_path}'"
            )));
        }

        if let Some(&existing_hash) = self.media_files.get(rel_path) {
            if existing_hash == blake3_hash {
                return Ok(());
            }
            return Err(PergamonError::InvalidPack(format!(
                "conflicting BLAKE3 hash for media file '{rel_path}'"
            )));
        }

        let target = format!("media:{rel_path}");
        let conn = self.conn_ref()?;
        conn.execute(
            "INSERT INTO integrity_chunks (target, blake3_hash) VALUES (?1, ?2)",
            params![target, &blake3_hash[..]],
        )?;
        self.media_files.insert(rel_path.to_owned(), blake3_hash);
        Ok(())
    }

    /// Registers a sibling `.perg-map` or `.pmtiles` map archive file in `integrity_chunks`
    /// under `target = "map:<map_filename>"` so [`Self::finish`] folds it into `root_hash`
    /// and `verify_pack` verifies it via streaming BLAKE3.
    ///
    /// Repeated registrations of the same `map_filename` with an identical `blake3_hash` are
    /// deduplicated; a conflicting hash returns an error.
    pub fn register_map_file(&mut self, map_filename: &str, blake3_hash: [u8; 32]) -> Result<()> {
        if !verify::is_safe_map_filename(map_filename) {
            return Err(PergamonError::InvalidPack(format!(
                "unsafe or invalid map filename '{map_filename}' (expected single filename ending in .perg-map or .pmtiles)"
            )));
        }

        if let Some(&existing_hash) = self.map_files.get(map_filename) {
            if existing_hash == blake3_hash {
                return Ok(());
            }
            return Err(PergamonError::InvalidPack(format!(
                "conflicting BLAKE3 hash for map file '{map_filename}'"
            )));
        }

        let target = format!("map:{map_filename}");
        let conn = self.conn_ref()?;
        conn.execute(
            "INSERT INTO integrity_chunks (target, blake3_hash) VALUES (?1, ?2)",
            params![target, &blake3_hash[..]],
        )?;
        self.map_files.insert(map_filename.to_owned(), blake3_hash);
        Ok(())
    }

    /// Sorts staged documents, trains an optional Zstd dictionary from the bounded reservoir,
    /// streams documents into solid blocks and FTS5, optimizes FTS5, writes all `table:*`
    /// integrity digests and `root_hash`, runs `ANALYZE`, commits, and atomically renames
    /// the `.perg` file into place.
    pub fn finish(mut self) -> Result<PackMeta> {
        if let Some(err) = self.deferred_err.take() {
            return Err(err);
        }

        {
            let staging = self.staging_conn_ref()?;
            staging.execute_batch(
                "COMMIT;\n\
                 CREATE INDEX idx_staging_order
                     ON staging_docs(primary_taxon, doc_type_rank, slug, seq_id);\n\
                 BEGIN IMMEDIATE;",
            )?;
        }

        let dict = self.train_and_store_dict()?;
        // Release reservoir sample buffers before block compression begins.
        self.reservoir.clear();

        self.stream_staged_documents(dict.as_ref())?;
        self.resolve_pending_parents()?;

        let meta = {
            let conn = self.conn_ref()?;
            conn.execute(
                "INSERT INTO fts_documents(fts_documents) VALUES('optimize')",
                [],
            )?;

            let mut meta = self.meta.clone().into_meta(
                self.doc_count,
                self.raw_bytes,
                self.compressed_bytes,
                String::new(),
            );
            meta.write_to_conn(conn)?;
            if self.config.index_mode != IndexMode::Full {
                let mode_str = self.config.index_mode.to_string();
                conn.execute(
                    "INSERT OR REPLACE INTO pack_meta (key, value) VALUES ('index_mode', ?1)",
                    params![mode_str],
                )?;
            }

            let table_digests = verify::compute_all_table_digests(conn)?;
            {
                let mut chunk_stmt = conn.prepare(
                    "INSERT INTO integrity_chunks (target, blake3_hash) VALUES (?1, ?2)",
                )?;
                for (target, digest) in table_digests {
                    chunk_stmt.execute(params![target, digest.as_slice()])?;
                }
            }

            let root_hash = verify::compute_root_hash(conn)?;
            conn.execute(
                "INSERT OR REPLACE INTO pack_meta (key, value) VALUES ('root_hash', ?1)",
                params![&root_hash],
            )?;
            meta.root_hash = root_hash;

            conn.execute_batch("ANALYZE;\nCOMMIT;")?;
            conn.execute_batch("VACUUM;")?;
            meta
        };

        // Close SQLite connections before removing staging DB and atomically renaming output.
        self.conn.take();
        if let Some(staging) = self.staging_conn.take() {
            let _ = staging.execute_batch("COMMIT;");
            drop(staging);
        }
        remove_sqlite_file_and_sidecars(&self.staging_path);

        std::fs::rename(&self.building_path, &self.target_path)?;
        self.committed = true;

        Ok(meta)
    }

    fn conn_ref(&self) -> Result<&Connection> {
        self.conn
            .as_ref()
            .ok_or_else(|| PergamonError::InvalidPack("pack writer connection closed".to_owned()))
    }

    fn staging_conn_ref(&self) -> Result<&Connection> {
        self.staging_conn.as_ref().ok_or_else(|| {
            PergamonError::InvalidPack("pack writer staging connection closed".to_owned())
        })
    }

    fn train_and_store_dict(&self) -> Result<Option<(i64, Vec<u8>)>> {
        if !self.config.train_dict || self.config.codec != BlockCodec::Zstd {
            return Ok(None);
        }

        let samples: Vec<&[u8]> = self.reservoir.samples.iter().map(Vec::as_slice).collect();
        let total_sample_bytes: usize = samples.iter().map(|s| s.len()).sum();
        if samples.len() < 4 || total_sample_bytes < 8192 {
            return Ok(None);
        }

        let Ok(dict_bytes) = zstd::dict::from_samples(&samples, self.config.dict_max_bytes) else {
            return Ok(None);
        };
        if dict_bytes.is_empty() {
            return Ok(None);
        }

        let dict_id = 1_i64;
        self.conn_ref()?.execute(
            "INSERT INTO zstd_dicts (dict_id, dict) VALUES (?1, ?2)",
            params![dict_id, &dict_bytes],
        )?;

        Ok(Some((dict_id, dict_bytes)))
    }

    fn stream_staged_documents(&mut self, dict: Option<&(i64, Vec<u8>)>) -> Result<()> {
        let conn = self.conn.as_ref().ok_or_else(|| {
            PergamonError::InvalidPack("pack writer connection closed".to_owned())
        })?;
        let staging = self.staging_conn.as_ref().ok_or_else(|| {
            PergamonError::InvalidPack("pack writer staging connection closed".to_owned())
        })?;

        let mut dict_compressor = match (self.config.codec, dict) {
            (BlockCodec::Zstd, Some((_, dict_bytes))) => Some(
                zstd::bulk::Compressor::with_dictionary(self.config.compression_level, dict_bytes)
                    .map_err(|err| PergamonError::Compression(err.to_string()))?,
            ),
            _ => None,
        };
        let dict_id = if self.config.codec == BlockCodec::Zstd {
            dict.map(|(id, _)| *id)
        } else {
            None
        };
        let effective_block_cap = self
            .config
            .target_block_bytes
            .min(MAX_SOLID_BLOCK_RAW_BYTES);

        let mut read_stmt = staging.prepare(
            "SELECT slug, parent_slug, doc_type, title, subtitle, author, published_year,
                    language, summary, content_format, body, plain_text, toc_json,
                    metadata_json, word_count, taxonomy_json
             FROM staging_docs
             ORDER BY primary_taxon ASC, doc_type_rank ASC, slug ASC, seq_id ASC",
        )?;
        let mut pending_parent_stmt = staging.prepare(
            "INSERT INTO pending_parents (doc_id, slug, parent_slug) VALUES (?1, ?2, ?3)",
        )?;

        let mut doc_stmt = conn.prepare(
            "INSERT INTO documents (
                slug, parent_doc_id, doc_type, title, subtitle, author, published_year,
                language, summary, content_format, block_id, block_offset, block_length,
                toc_json, metadata_json, word_count
            ) VALUES (
                ?1, NULL, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, NULL, NULL, NULL,
                ?10, ?11, ?12
            )",
        )?;
        let mut update_doc_block_stmt = conn.prepare(
            "UPDATE documents SET block_id = ?1, block_offset = ?2, block_length = ?3 WHERE doc_id = ?4",
        )?;
        let mut taxon_stmt = conn.prepare(
            "INSERT OR IGNORE INTO document_taxonomy (doc_id, taxon_slug) VALUES (?1, ?2)",
        )?;
        let mut fts_stmt = conn.prepare(
            "INSERT INTO fts_documents (rowid, title, author, body_text, tags)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut block_stmt = conn.prepare(
            "INSERT INTO solid_blocks (dict_id, codec, raw_size, blake3, data) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut chunk_stmt =
            conn.prepare("INSERT INTO integrity_chunks (target, blake3_hash) VALUES (?1, ?2)")?;

        let mut current_buf: Vec<u8> = Vec::new();
        let mut current_entries: Vec<(i64, u64, u64)> = Vec::new();
        let mut added_raw_bytes: u64 = 0;
        let mut added_compressed_bytes: u64 = 0;

        let mut rows = read_stmt.query([])?;
        while let Some(row) = rows.next()? {
            let slug: String = row.get(0)?;
            let parent_slug: Option<String> = row.get(1)?;
            let doc_type: String = row.get(2)?;
            let title: String = row.get(3)?;
            let subtitle: Option<String> = row.get(4)?;
            let author: Option<String> = row.get(5)?;
            let published_year: Option<i64> = row.get(6)?;
            let language: String = row.get(7)?;
            let summary: Option<String> = row.get(8)?;
            let content_format: String = row.get(9)?;
            let body: Vec<u8> = row.get(10)?;
            let plain_text: String = row.get(11)?;
            let toc_json: Option<String> = row.get(12)?;
            let metadata_json: Option<String> = row.get(13)?;
            let word_count: i64 = row.get(14)?;
            let taxonomy_json: String = row.get(15)?;

            let taxonomy: Vec<String> = serde_json::from_str(&taxonomy_json).map_err(|err| {
                PergamonError::InvalidPack(format!(
                    "failed to deserialize staged taxonomy for '{slug}': {err}"
                ))
            })?;

            doc_stmt.execute(params![
                &slug,
                &doc_type,
                &title,
                &subtitle,
                &author,
                published_year,
                &language,
                &summary,
                &content_format,
                &toc_json,
                &metadata_json,
                word_count,
            ])?;
            let doc_id = conn.last_insert_rowid();

            if let Some(ps) = parent_slug.as_deref() {
                pending_parent_stmt.execute(params![doc_id, &slug, ps])?;
            }

            for taxon in &taxonomy {
                taxon_stmt.execute(params![doc_id, taxon])?;
            }

            let tags = taxonomy.join(" ");
            let fts_body: Cow<'_, str> = if self.config.index_mode == IndexMode::Full {
                Cow::Borrowed(plain_text.as_str())
            } else {
                let fmt = ContentFormat::from_str(&content_format)?;
                let raw_body = String::from_utf8_lossy(&body);
                Cow::Owned(build_fts_body_for_mode(
                    self.config.index_mode,
                    &title,
                    &raw_body,
                    &plain_text,
                    fmt,
                    &taxonomy,
                    author.as_deref(),
                ))
            };
            fts_stmt.execute(params![
                doc_id,
                &title,
                author.as_deref().unwrap_or(""),
                fts_body.as_ref(),
                tags,
            ])?;

            if !body.is_empty() {
                if !current_buf.is_empty()
                    && (current_buf.len() + body.len() > effective_block_cap
                        || current_buf.len() + body.len() > MAX_SOLID_BLOCK_RAW_BYTES)
                {
                    let (raw_len, comp_len) = flush_block(
                        conn,
                        &mut block_stmt,
                        &mut chunk_stmt,
                        &mut update_doc_block_stmt,
                        self.config.codec,
                        &mut dict_compressor,
                        dict_id,
                        self.config.compression_level,
                        &mut current_buf,
                        &mut current_entries,
                    )?;
                    added_raw_bytes += raw_len;
                    added_compressed_bytes += comp_len;
                }

                let offset = current_buf.len() as u64;
                let length = body.len() as u64;
                current_buf.extend_from_slice(&body);
                current_entries.push((doc_id, offset, length));
            }
        }

        if !current_buf.is_empty() {
            let (raw_len, comp_len) = flush_block(
                conn,
                &mut block_stmt,
                &mut chunk_stmt,
                &mut update_doc_block_stmt,
                self.config.codec,
                &mut dict_compressor,
                dict_id,
                self.config.compression_level,
                &mut current_buf,
                &mut current_entries,
            )?;
            added_raw_bytes += raw_len;
            added_compressed_bytes += comp_len;
        }

        self.raw_bytes += added_raw_bytes;
        self.compressed_bytes += added_compressed_bytes;
        Ok(())
    }

    fn resolve_pending_parents(&self) -> Result<()> {
        let conn = self.conn_ref()?;
        let staging = self.staging_conn_ref()?;

        let mut pending_stmt = staging
            .prepare("SELECT doc_id, slug, parent_slug FROM pending_parents ORDER BY doc_id ASC")?;
        let mut lookup_stmt = conn.prepare("SELECT doc_id FROM documents WHERE slug = ?1")?;
        let mut update_stmt =
            conn.prepare("UPDATE documents SET parent_doc_id = ?1 WHERE doc_id = ?2")?;

        let mut rows = pending_stmt.query([])?;
        while let Some(row) = rows.next()? {
            let doc_id: i64 = row.get(0)?;
            let slug: String = row.get(1)?;
            let parent_slug: String = row.get(2)?;

            let parent_id: Option<i64> = lookup_stmt
                .query_row(params![&parent_slug], |r| r.get(0))
                .optional()?;
            let parent_id = parent_id.ok_or_else(|| {
                PergamonError::InvalidPack(format!(
                    "document '{slug}' references unknown parent_slug '{parent_slug}'"
                ))
            })?;
            update_stmt.execute(params![parent_id, doc_id])?;
        }
        Ok(())
    }
}

fn doc_type_rank(doc_type: DocType) -> i64 {
    match doc_type {
        DocType::Book => 0,
        DocType::Manual => 1,
        DocType::Article => 2,
        DocType::Chapter => 3,
        DocType::Qa => 4,
        DocType::Video => 5,
        DocType::Place => 6,
    }
}

fn init_building_db(conn: &Connection, config: &SolidBlockConfig) -> Result<()> {
    schema::init_schema_with_options(conn, config.page_size, config.fts_detail)?;
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    Ok(())
}

fn init_staging_db(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = OFF;\n\
         PRAGMA synchronous = OFF;\n\
         PRAGMA temp_store = FILE;\n\
         PRAGMA cache_size = -2048;\n\
         CREATE TABLE staging_docs (\n\
             seq_id         INTEGER PRIMARY KEY AUTOINCREMENT,\n\
             primary_taxon  TEXT NOT NULL,\n\
             doc_type_rank  INTEGER NOT NULL,\n\
             slug           TEXT NOT NULL,\n\
             parent_slug    TEXT,\n\
             doc_type       TEXT NOT NULL,\n\
             title          TEXT NOT NULL,\n\
             subtitle       TEXT,\n\
             author         TEXT,\n\
             published_year INTEGER,\n\
             language       TEXT NOT NULL,\n\
             summary        TEXT,\n\
             content_format TEXT NOT NULL,\n\
             body           BLOB NOT NULL,\n\
             plain_text     TEXT NOT NULL,\n\
             toc_json       TEXT,\n\
             metadata_json  TEXT,\n\
             word_count     INTEGER NOT NULL,\n\
             taxonomy_json  TEXT NOT NULL\n\
         );\n\
         CREATE TABLE pending_parents (\n\
             doc_id      INTEGER NOT NULL,\n\
             slug        TEXT NOT NULL,\n\
             parent_slug TEXT NOT NULL\n\
         );\n\
         BEGIN IMMEDIATE;",
    )?;
    Ok(())
}

fn sibling_temp_path(target: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = target.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn remove_sqlite_file_and_sidecars(path: &Path) {
    let _ = std::fs::remove_file(path);
    for ext in ["-journal", "-wal", "-shm"] {
        let sidecar = sibling_temp_path(path, ext);
        let _ = std::fs::remove_file(sidecar);
    }
}

fn compress_lzma2(raw: &[u8], level: i32) -> Result<Vec<u8>> {
    let preset = level.clamp(0, 9) as u32;
    let mut options = XzOptions::with_preset(preset);
    let max_dict = raw.len().clamp(4096, MAX_SOLID_BLOCK_RAW_BYTES) as u32;
    options.lzma_options.dict_size = options.lzma_options.dict_size.min(max_dict);
    let mut writer = XzWriter::new(Vec::new(), options)
        .map_err(|err| PergamonError::Compression(err.to_string()))?;
    writer
        .write_all(raw)
        .map_err(|err| PergamonError::Compression(err.to_string()))?;
    writer
        .finish()
        .map_err(|err| PergamonError::Compression(err.to_string()))
}

#[allow(clippy::too_many_arguments)]
fn flush_block(
    conn: &Connection,
    block_stmt: &mut rusqlite::Statement<'_>,
    chunk_stmt: &mut rusqlite::Statement<'_>,
    update_doc_block_stmt: &mut rusqlite::Statement<'_>,
    codec: BlockCodec,
    dict_compressor: &mut Option<zstd::bulk::Compressor<'_>>,
    dict_id: Option<i64>,
    compression_level: i32,
    current_buf: &mut Vec<u8>,
    current_entries: &mut Vec<(i64, u64, u64)>,
) -> Result<(u64, u64)> {
    let raw_len = current_buf.len() as u64;
    let block_hash = blake3::hash(current_buf);
    let (stored_dict_id, compressed) = match codec {
        BlockCodec::Zstd => {
            let comp = match dict_compressor {
                Some(compressor) => compressor
                    .compress(current_buf)
                    .map_err(|err| PergamonError::Compression(err.to_string()))?,
                None => zstd::bulk::compress(current_buf, compression_level)
                    .map_err(|err| PergamonError::Compression(err.to_string()))?,
            };
            (dict_id, comp)
        }
        BlockCodec::Lzma2 => (None, compress_lzma2(current_buf, compression_level)?),
    };
    let comp_len = compressed.len() as u64;
    let codec_str = codec.to_string();

    block_stmt.execute(params![
        stored_dict_id,
        codec_str,
        raw_len as i64,
        &block_hash.as_bytes()[..],
        &compressed,
    ])?;
    let block_id = conn.last_insert_rowid();

    let target = format!("solid_block:{block_id}");
    chunk_stmt.execute(params![target, &block_hash.as_bytes()[..]])?;

    for (doc_id, offset, len) in current_entries.drain(..) {
        update_doc_block_stmt.execute(params![block_id, offset as i64, len as i64, doc_id])?;
    }
    current_buf.clear();

    Ok((raw_len, comp_len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::types::{ContentFormat, DocType, MediaTier};
    use crate::pack::verify::{REQUIRED_TABLE_TARGETS, verify_pack};
    use std::collections::HashSet;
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
            let path =
                std::env::temp_dir().join(format!("pergamon_writer_{name}_{pid}_{seq}.perg"));
            Self { path }
        }
    }

    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn sample_meta_input() -> PackMetaInput {
        PackMetaInput {
            pack_id: "field-manual-v1".to_owned(),
            title: "Field Manual".to_owned(),
            description: "Multi-topic survival and engineering reference".to_owned(),
            source_url: "https://example.org/field-manual".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Diagrams,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        }
    }

    fn make_doc(
        slug: &str,
        parent_slug: Option<&str>,
        doc_type: DocType,
        title: &str,
        body_text: &str,
        taxonomy: &[&str],
    ) -> DocumentInput {
        let html = format!(
            "<article><h1>{title}</h1><p>{body_text}</p>\
             <p>Detailed archival notes on {title}: boiling, filtration, solar disinfection, \
             structural bracing, thermal mass, and emergency triage protocols.</p></article>"
        );
        DocumentInput {
            slug: slug.to_owned(),
            parent_slug: parent_slug.map(str::to_owned),
            doc_type,
            title: title.to_owned(),
            subtitle: None,
            author: Some("Archival Guild".to_owned()),
            published_year: Some(2026),
            language: "en".to_owned(),
            summary: Some(format!("Summary for {title}")),
            content_format: ContentFormat::Html,
            body: html.into_bytes(),
            plain_text: body_text.to_owned(),
            toc_json: None,
            metadata_json: None,
            word_count: body_text.split_whitespace().count() as u64,
            taxonomy: taxonomy.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn writer_creates_solid_blocks_dedups_blobs_and_indexes_fts() {
        let guard = TempFileGuard::new("multi_topic");
        let config = SolidBlockConfig {
            target_block_bytes: 2048,
            compression_level: 3,
            train_dict: true,
            dict_max_bytes: 16 * 1024,
            ..SolidBlockConfig::default()
        };

        let mut writer =
            PackWriter::create(&guard.path, sample_meta_input(), config).expect("create writer");

        // 13 realistic multi-topic documents (~10+ KiB total so dict training activates).
        let mut docs = vec![
            make_doc(
                "water-guide",
                None,
                DocType::Book,
                "Complete Water Purification Guide",
                &"Boiling water at rolling boil for one minute inactivates pathogens. ".repeat(14),
                &["water", "survival"],
            ),
            make_doc(
                "water-ch1-solar",
                Some("water-guide"),
                DocType::Chapter,
                "Solar Disinfection (SODIS)",
                &"Clear PET bottles in direct sunlight use UV-A radiation to disinfect water. "
                    .repeat(14),
                &["water", "solar"],
            ),
            make_doc(
                "water-ch2-sand",
                Some("water-guide"),
                DocType::Chapter,
                "Biosand Filtration",
                &"Layered gravel, coarse sand, and fine biological schmutzdecke filter turbidity. "
                    .repeat(14),
                &["water", "filtration"],
            ),
            make_doc(
                "shelter-timber",
                None,
                DocType::Manual,
                "Timber Framing Basics",
                &"Mortise and tenon joinery distributes roof loads without steel fasteners. "
                    .repeat(14),
                &["shelter", "carpentry"],
            ),
            make_doc(
                "shelter-earth",
                Some("shelter-timber"),
                DocType::Chapter,
                "Rammed Earth Thermal Mass",
                &"Compacted subsoil walls stabilize indoor temperatures across diurnal swings. "
                    .repeat(14),
                &["shelter", "masonry"],
            ),
            make_doc(
                "medical-triage",
                None,
                DocType::Manual,
                "Field Triage and Wound Care",
                &"Irrigate lacerations with clean isotonic saline before sterile dressing. "
                    .repeat(14),
                &["medical", "first-aid"],
            ),
            make_doc(
                "medical-rehydration",
                Some("medical-triage"),
                DocType::Chapter,
                "Oral Rehydration Salts",
                &"Six level teaspoons of sugar and half teaspoon of salt per liter of water. "
                    .repeat(14),
                &["medical", "hydration"],
            ),
            make_doc(
                "agri-compost",
                None,
                DocType::Article,
                "Thermophilic Composting",
                &"Balancing carbon-rich browns and nitrogen-rich greens reaches 60C core heat. "
                    .repeat(14),
                &["agriculture", "soil"],
            ),
            make_doc(
                "agri-seed-saving",
                None,
                DocType::Article,
                "Open-Pollinated Seed Saving",
                &"Dry heirloom seeds below ten percent moisture and store in sealed glass jars. "
                    .repeat(14),
                &["agriculture", "seeds"],
            ),
            make_doc(
                "energy-microhydro",
                None,
                DocType::Article,
                "Micro-Hydro Penstock Sizing",
                &"Head pressure and volumetric flow rate determine Pelton turbine output watts. "
                    .repeat(14),
                &["energy", "hydro"],
            ),
            make_doc(
                "energy-battery",
                None,
                DocType::Article,
                "LiFePO4 Charge Controller Setup",
                &"Configure absorption voltage to 14.2V and disable equalize on lithium banks. "
                    .repeat(14),
                &["energy", "solar"],
            ),
            make_doc(
                "radio-hf-propagation",
                None,
                DocType::Article,
                "NVIS HF Radio Propagation",
                &"Near-vertical incidence skywave antennas bridge 50 to 400 kilometer terrain. "
                    .repeat(14),
                &["comms", "radio"],
            ),
            make_doc(
                "empty-placeholder",
                None,
                DocType::Article,
                "Empty Appendix",
                "",
                &["appendix"],
            ),
        ];
        // Make the last doc explicitly empty-body to verify empty-body handling.
        docs.last_mut().expect("non-empty").body.clear();

        let expected_bodies: HashMap<String, Vec<u8>> = docs
            .iter()
            .map(|d| (d.slug.clone(), d.body.clone()))
            .collect();

        for doc in docs {
            writer.add_document(doc);
        }

        // Duplicate blob test.
        let svg_payload =
            b"<svg xmlns='http://www.w3.org/2000/svg'><circle r='10'/></svg>".repeat(4);
        let blob1 = writer
            .add_blob("image/svg+xml", BlobEncoding::Zstd, &svg_payload)
            .expect("add_blob 1");
        let blob2 = writer
            .add_blob("image/svg+xml", BlobEncoding::Zstd, &svg_payload)
            .expect("add_blob 2 (duplicate)");
        assert_eq!(blob1, blob2, "duplicate blob must return identical blob_id");

        writer
            .map_asset_path("images/diagram-a.svg", blob1)
            .expect("map_asset_path a");
        writer
            .map_asset_path("images/diagram-b.svg", blob2)
            .expect("map_asset_path b");

        let meta = writer.finish().expect("finish pack");
        assert_eq!(meta.document_count, 13);
        assert!(
            meta.raw_bytes > meta.compressed_bytes,
            "raw_bytes ({}) must exceed compressed_bytes ({})",
            meta.raw_bytes,
            meta.compressed_bytes
        );
        assert_eq!(meta.root_hash.len(), 64);

        // Full verification must pass cleanly.
        let report = verify_pack(&guard.path).expect("verify_pack");
        assert!(report.is_ok(), "unexpected errors: {:?}", report.errors);

        // Inspect written SQLite database directly.
        let conn = schema::open_readonly(&guard.path, 2048).expect("open_readonly");
        let loaded_meta = PackMeta::read_from_conn(&conn).expect("read PackMeta");
        assert_eq!(loaded_meta, meta);

        // Only 1 row in blobs despite 2 add_blob calls.
        let blob_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM blobs", [], |r| r.get(0))
            .expect("count blobs");
        assert_eq!(blob_count, 1);

        // Parent/child resolution check.
        let (guide_id, child_parent_id): (i64, Option<i64>) = conn
            .query_row(
                "SELECT (SELECT doc_id FROM documents WHERE slug = 'water-guide'),
                        (SELECT parent_doc_id FROM documents WHERE slug = 'water-ch1-solar')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("query parent_doc_id");
        assert_eq!(child_parent_id, Some(guide_id));

        // Load optional dictionary and decompress every solid block.
        let dict_bytes: Option<Vec<u8>> = conn
            .query_row("SELECT dict FROM zstd_dicts WHERE dict_id = 1", [], |r| {
                r.get(0)
            })
            .ok();

        let mut decompressed_blocks: HashMap<i64, Vec<u8>> = HashMap::new();
        {
            let mut stmt = conn
                .prepare("SELECT block_id, raw_size, blake3, data FROM solid_blocks")
                .expect("prepare solid_blocks");
            let mut rows = stmt.query([]).expect("query solid_blocks");
            while let Some(row) = rows.next().expect("next solid_block") {
                let block_id: i64 = row.get(0).expect("block_id");
                let raw_size: usize = row.get::<_, i64>(1).expect("raw_size") as usize;
                let expected_hash: Vec<u8> = row.get(2).expect("blake3");
                let data: Vec<u8> = row.get(3).expect("data");

                let raw = match dict_bytes.as_deref() {
                    Some(dict) => {
                        let mut dec = zstd::bulk::Decompressor::with_dictionary(dict)
                            .expect("decompressor with dict");
                        dec.decompress(&data, raw_size).expect("decompress block")
                    }
                    None => zstd::bulk::decompress(&data, raw_size).expect("decompress block"),
                };
                assert_eq!(
                    blake3::hash(&raw).as_bytes().as_slice(),
                    expected_hash.as_slice()
                );
                decompressed_blocks.insert(block_id, raw);
            }
        }
        assert!(
            decompressed_blocks.len() > 1,
            "expected multiple solid blocks"
        );

        // Verify every document's slice matches its original body.
        {
            let mut stmt = conn
                .prepare("SELECT slug, block_id, block_offset, block_length FROM documents")
                .expect("prepare documents");
            let mut rows = stmt.query([]).expect("query documents");
            while let Some(row) = rows.next().expect("next document") {
                let slug: String = row.get(0).expect("slug");
                let block_id: Option<i64> = row.get(1).expect("block_id");
                let offset: Option<i64> = row.get(2).expect("block_offset");
                let length: Option<i64> = row.get(3).expect("block_length");

                let expected = &expected_bodies[&slug];
                match (block_id, offset, length) {
                    (Some(bid), Some(off), Some(len)) => {
                        let block = &decompressed_blocks[&bid];
                        let slice = &block[off as usize..(off + len) as usize];
                        assert_eq!(slice, expected.as_slice(), "body mismatch for {slug}");
                    }
                    (None, None, None) => {
                        assert!(expected.is_empty(), "non-empty doc {slug} had no block");
                    }
                    _ => panic!("inconsistent block columns for {slug}"),
                }
            }
        }

        // Verify FTS5 returns matching doc_id.
        let expected_sodis_id: i64 = conn
            .query_row(
                "SELECT doc_id FROM documents WHERE slug = 'water-ch1-solar'",
                [],
                |r| r.get(0),
            )
            .expect("query water-ch1-solar doc_id");
        let fts_id: i64 = conn
            .query_row(
                "SELECT rowid FROM fts_documents WHERE fts_documents MATCH 'sunlight'",
                [],
                |r| r.get(0),
            )
            .expect("fts match");
        assert_eq!(fts_id, expected_sodis_id);

        // Verify integrity_chunks includes 1 blob + N solid blocks + 7 table:* digests.
        let mut stmt = conn
            .prepare("SELECT target, blake3_hash FROM integrity_chunks ORDER BY target ASC, chunk_id ASC")
            .expect("prepare integrity_chunks");
        let mut rows = stmt.query([]).expect("query integrity_chunks");
        let mut hasher = blake3::Hasher::new();
        let mut targets = HashSet::new();
        let mut chunk_count = 0usize;
        while let Some(row) = rows.next().expect("next chunk") {
            let target: String = row.get(0).expect("target");
            let hash_bytes: Vec<u8> = row.get(1).expect("hash");
            hasher.update(target.as_bytes());
            hasher.update(&[0u8]);
            hasher.update(&hash_bytes);
            targets.insert(target);
            chunk_count += 1;
        }
        assert_eq!(
            chunk_count,
            1 + decompressed_blocks.len() + REQUIRED_TABLE_TARGETS.len()
        );
        for req in REQUIRED_TABLE_TARGETS {
            assert!(targets.contains(req), "missing table digest {req}");
        }
        assert_eq!(hasher.finalize().to_hex().to_string(), meta.root_hash);
    }

    #[test]
    fn register_media_file_validates_deduplicates_and_verifies() {
        let guard = TempFileGuard::new("media_register");
        let mut media_root = guard.path.with_extension("").into_os_string();
        media_root.push(".media");
        let media_dir = PathBuf::from(media_root);
        let _ = std::fs::remove_dir_all(&media_dir);
        std::fs::create_dir_all(&media_dir).expect("create media dir");

        let payload = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2";
        let hash = *blake3::hash(payload).as_bytes();
        let filename = format!("{}.mp4", blake3::Hash::from_bytes(hash).to_hex());
        std::fs::write(media_dir.join(&filename), payload).expect("write companion media");

        let mut writer = PackWriter::create(
            &guard.path,
            sample_meta_input(),
            SolidBlockConfig::default(),
        )
        .expect("create writer");

        // Unsafe or non-canonical paths must be rejected.
        assert!(writer.register_media_file("", hash).is_err());
        assert!(writer.register_media_file("../escape.mp4", hash).is_err());
        assert!(writer.register_media_file("/abs/video.mp4", hash).is_err());
        assert!(writer.register_media_file("./dot.mp4", hash).is_err());
        assert!(writer.register_media_file("sub\\win.mp4", hash).is_err());
        assert!(writer.register_media_file("dir/", hash).is_err());
        assert!(writer.register_media_file("a//b.mp4", hash).is_err());
        assert!(writer.register_media_file("bad\0name.mp4", hash).is_err());

        // Deduplicated identical registration succeeds once.
        writer
            .register_media_file(&filename, hash)
            .expect("register media 1");
        writer
            .register_media_file(&filename, hash)
            .expect("register media 2 (dedup)");

        // Conflicting hash for the same path must error.
        let mut other_hash = hash;
        other_hash[0] ^= 0xFF;
        assert!(writer.register_media_file(&filename, other_hash).is_err());

        writer.finish().expect("finish pack");

        let report = verify_pack(&guard.path).expect("verify pack");
        assert!(report.is_ok(), "unexpected errors: {:?}", report.errors);
        assert_eq!(report.media_files_checked, 1);

        let _ = std::fs::remove_dir_all(&media_dir);
    }

    #[test]
    fn register_map_file_validates_deduplicates_and_verifies() {
        let dir = std::env::temp_dir().join(format!(
            "pergamon_writer_map_{}_{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let pack_path = dir.join("gazetteer.perg");
        let map_filename = "alps.perg-map";
        let map_bytes = b"PMTiles\x03synthetic-map-payload";
        let map_hash = *blake3::hash(map_bytes).as_bytes();
        std::fs::write(dir.join(map_filename), map_bytes).expect("write map file");

        let mut writer =
            PackWriter::create(&pack_path, sample_meta_input(), SolidBlockConfig::default())
                .expect("create writer");

        assert!(writer.register_map_file("", map_hash).is_err());
        assert!(
            writer
                .register_map_file("../alps.perg-map", map_hash)
                .is_err()
        );
        assert!(
            writer
                .register_map_file("sub/alps.perg-map", map_hash)
                .is_err()
        );
        assert!(writer.register_map_file("alps.txt", map_hash).is_err());
        assert!(writer.register_map_file(".perg-map", map_hash).is_err());

        writer
            .register_map_file(map_filename, map_hash)
            .expect("register map 1");
        writer
            .register_map_file(map_filename, map_hash)
            .expect("register map 2 (dedup)");

        let mut bad_hash = map_hash;
        bad_hash[0] ^= 0xAA;
        assert!(writer.register_map_file(map_filename, bad_hash).is_err());

        writer.finish().expect("finish pack");

        let report = verify_pack(&pack_path).expect("verify pack");
        assert!(report.is_ok(), "unexpected errors: {:?}", report.errors);
        assert_eq!(report.media_files_checked, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn aborted_writer_cleans_up_temp_files_without_clobbering_target() {
        let dir = std::env::temp_dir().join(format!(
            "pergamon_writer_drop_{}_{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let pack_path = dir.join("existing.perg");
        std::fs::write(&pack_path, b"original-good-pack").expect("write existing");

        {
            let mut writer =
                PackWriter::create(&pack_path, sample_meta_input(), SolidBlockConfig::default())
                    .expect("create writer");
            writer.add_document(make_doc(
                "draft-doc",
                None,
                DocType::Article,
                "Draft",
                "Unfinished draft",
                &["water"],
            ));
            // Drop without calling finish().
        }

        // Original file is preserved untouched, and no .building/.staging temp files remain.
        assert_eq!(
            std::fs::read(&pack_path).expect("read existing"),
            b"original-good-pack"
        );
        let remaining: Vec<String> = std::fs::read_dir(&dir)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining, vec!["existing.perg".to_owned()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reservoir_sampler_is_deterministic_and_bounded() {
        let mut a = ReservoirSampler::new();
        let mut b = ReservoirSampler::new();
        for i in 0..5000u32 {
            let sample = vec![(i % 251) as u8; 20_000];
            a.consider(&sample);
            b.consider(&sample);
        }
        assert_eq!(a.samples.len(), DICT_RESERVOIR_MAX_SAMPLES);
        assert!(
            a.samples
                .iter()
                .all(|s| s.len() == DICT_RESERVOIR_MAX_SAMPLE_BYTES)
        );
        assert_eq!(a.samples, b.samples);
    }

    #[test]
    fn compression_profiles_fast_compact_archive_roundtrip_and_vacuum_page_size() {
        use crate::pack::reader::PackReader;

        let fast = SolidBlockConfig::from_profile(CompressionProfile::Fast);
        assert_eq!(fast, SolidBlockConfig::default());
        assert_eq!(fast.target_block_bytes, 131_072);
        assert_eq!(fast.compression_level, 19);
        assert!(fast.train_dict);
        assert_eq!(fast.dict_max_bytes, 112 * 1024);
        assert_eq!(fast.codec, BlockCodec::Zstd);
        assert_eq!(fast.fts_detail, FtsDetail::Full);
        assert_eq!(fast.page_size, 16_384);

        let compact = SolidBlockConfig::from_profile(CompressionProfile::Compact);
        assert_eq!(compact.target_block_bytes, 524_288);
        assert_eq!(compact.compression_level, 22);
        assert!(compact.train_dict);
        assert_eq!(compact.dict_max_bytes, 256 * 1024);
        assert_eq!(compact.codec, BlockCodec::Zstd);
        assert_eq!(compact.fts_detail, FtsDetail::Column);
        assert_eq!(compact.page_size, 16_384);

        let archive = SolidBlockConfig::from_profile(CompressionProfile::Archive);
        assert_eq!(archive.target_block_bytes, 2 * 1024 * 1024);
        assert_eq!(archive.compression_level, 6);
        assert!(!archive.train_dict);
        assert_eq!(archive.dict_max_bytes, 0);
        assert_eq!(archive.codec, BlockCodec::Lzma2);
        assert_eq!(archive.fts_detail, FtsDetail::Column);
        assert_eq!(archive.page_size, 16_384);

        for profile in [
            CompressionProfile::Fast,
            CompressionProfile::Compact,
            CompressionProfile::Archive,
        ] {
            let guard = TempFileGuard::new(&format!("profile_{profile}"));
            let config = SolidBlockConfig::from_profile(profile);
            let expected_codec = config.codec;

            let mut writer = PackWriter::create(&guard.path, sample_meta_input(), config)
                .expect("create writer");
            let docs = vec![
                make_doc(
                    "water-boil",
                    None,
                    DocType::Article,
                    "Boiling Water Safety",
                    &"Rolling boil for one minute inactivates enteric pathogens cleanly. "
                        .repeat(24),
                    &["water", "survival"],
                ),
                make_doc(
                    "solar-sodis",
                    None,
                    DocType::Article,
                    "Solar Water Disinfection",
                    &"Direct sunlight through clear PET bottles disinfects drinking water. "
                        .repeat(24),
                    &["water", "solar"],
                ),
                make_doc(
                    "timber-brace",
                    None,
                    DocType::Manual,
                    "Timber Frame Bracing",
                    &"Diagonal knee braces resist lateral wind loads in timber structures. "
                        .repeat(24),
                    &["shelter", "carpentry"],
                ),
                make_doc(
                    "oral-rehydration",
                    None,
                    DocType::Manual,
                    "Oral Rehydration Formula",
                    &"Mix six teaspoons sugar and half teaspoon salt per liter of clean water. "
                        .repeat(24),
                    &["medical", "hydration"],
                ),
            ];
            let expected_bodies: Vec<(String, Vec<u8>)> = docs
                .iter()
                .map(|d| (d.slug.clone(), d.body.clone()))
                .collect();
            for doc in docs {
                writer.add_document(doc);
            }
            let meta = writer.finish().expect("finish pack");
            assert_eq!(meta.document_count, 4);

            // Verify SQLite page_size=16384, VACUUM (freelist_count=0), and stored codec.
            let conn = schema::open_readonly(&guard.path, 1024).expect("open_readonly");
            let page_size: u32 = conn
                .query_row("PRAGMA page_size", [], |r| r.get(0))
                .expect("query page_size");
            assert_eq!(page_size, 16_384, "profile {profile} page_size");
            let freelist: i64 = conn
                .query_row("PRAGMA freelist_count", [], |r| r.get(0))
                .expect("query freelist_count");
            assert_eq!(
                freelist, 0,
                "profile {profile} VACUUM must reclaim freelist"
            );

            let (codec_str, dict_id, data): (String, Option<i64>, Vec<u8>) = conn
                .query_row(
                    "SELECT codec, dict_id, data FROM solid_blocks WHERE block_id = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .expect("query solid_block 1");
            assert_eq!(codec_str, expected_codec.to_string());
            if expected_codec == BlockCodec::Lzma2 {
                assert_eq!(dict_id, None, "LZMA2 blocks must not attach a zstd dict");
                assert!(
                    data.starts_with(b"\xfd7zXZ\x00"),
                    "LZMA2 solid block must be standard XZ stream"
                );
                let dict_rows: i64 = conn
                    .query_row("SELECT COUNT(*) FROM zstd_dicts", [], |r| r.get(0))
                    .expect("count dicts");
                assert_eq!(dict_rows, 0);
            }

            // Full integrity verification must pass.
            let report = verify_pack(&guard.path).expect("verify_pack");
            assert!(
                report.is_ok(),
                "profile {profile} verify errors: {:?}",
                report.errors
            );

            // PackReader round-trip must return exact document bodies and FTS hits.
            let reader = PackReader::open(&guard.path, 1024, 4).expect("open PackReader");
            for (slug, expected_body) in &expected_bodies {
                let doc = reader.get_document_by_slug(slug).expect("get doc");
                let body = reader.read_document_body(&doc).expect("read body");
                assert_eq!(
                    &body, expected_body,
                    "profile {profile} mismatch for {slug}"
                );
            }
            let hits = reader.search_fts("pathogens", 5).expect("search_fts");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].slug, "water-boil");
        }
    }

    #[test]
    fn lzma2_never_trains_or_attaches_zstd_dict_even_when_train_dict_enabled() {
        let guard = TempFileGuard::new("lzma2_no_dict");
        let config = SolidBlockConfig {
            target_block_bytes: 2048,
            compression_level: 1,
            train_dict: true,
            dict_max_bytes: 16 * 1024,
            codec: BlockCodec::Lzma2,
            ..SolidBlockConfig::default()
        };

        let mut writer =
            PackWriter::create(&guard.path, sample_meta_input(), config).expect("create writer");
        for i in 0..8 {
            writer.add_document(make_doc(
                &format!("doc-{i}"),
                None,
                DocType::Article,
                &format!("Field Note {i}"),
                &"Boiling water and solar disinfection purify drinking water in emergencies. "
                    .repeat(20),
                &["water"],
            ));
        }
        writer.finish().expect("finish pack");

        let conn = schema::open_readonly(&guard.path, 1024).expect("open_readonly");
        let dict_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM zstd_dicts", [], |r| r.get(0))
            .expect("count dicts");
        assert_eq!(dict_count, 0);

        let attached_dicts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM solid_blocks WHERE dict_id IS NOT NULL OR codec != 'lzma2'",
                [],
                |r| r.get(0),
            )
            .expect("check solid_blocks");
        assert_eq!(attached_dicts, 0);

        let report = verify_pack(&guard.path).expect("verify_pack");
        assert!(report.is_ok(), "unexpected errors: {:?}", report.errors);
    }

    #[test]
    fn index_modes_full_keywords_and_metadata_verify_and_reduce_fts_size() {
        use crate::pack::reader::PackReader;

        let make_verbose_doc = |slug: &str, title: &str, heading: &str, bold: &str, kw: &str| {
            let prefix = slug.replace('-', "");
            let unique_filler: String = (0..120)
                .map(|i| format!("{prefix}term{i:03}"))
                .collect::<Vec<_>>()
                .join(" ");
            let verbose_filler = format!("{unique_filler} ").repeat(2);
            let html = format!(
                "<article><h1>{title}</h1><h2>{heading}</h2>\
                 <p>Essential protocol: <strong>{bold}</strong>.</p>\
                 <p>{kw} {kw} {kw} {kw} {kw} {kw} {verbose_filler}</p></article>"
            );
            let plain = format!(
                "{title} {heading} Essential protocol: {bold}. {kw} {kw} {kw} {kw} {kw} {kw} {verbose_filler}"
            );
            DocumentInput {
                slug: slug.to_owned(),
                parent_slug: None,
                doc_type: DocType::Article,
                title: title.to_owned(),
                subtitle: None,
                author: Some("Archival Guild".to_owned()),
                published_year: Some(2026),
                language: "en".to_owned(),
                summary: None,
                content_format: ContentFormat::Html,
                body: html.into_bytes(),
                plain_text: plain,
                toc_json: None,
                metadata_json: None,
                word_count: 800,
                taxonomy: vec!["survival/field".to_owned()],
            }
        };

        let build_for_mode = |mode: IndexMode| -> (TempFileGuard, u64, i64) {
            let guard = TempFileGuard::new(&format!("index_mode_{mode}"));
            let config = SolidBlockConfig {
                target_block_bytes: 16 * 1024,
                compression_level: 3,
                train_dict: false,
                index_mode: mode,
                ..SolidBlockConfig::default()
            };
            let mut writer = PackWriter::create(&guard.path, sample_meta_input(), config)
                .expect("create writer");
            writer.add_document(make_verbose_doc(
                "water-sodis",
                "Solar Disinfection",
                "Ultraviolet Photolysis",
                "polyethylene",
                "pasteurization",
            ));
            writer.add_document(make_verbose_doc(
                "shelter-earth",
                "Rammed Earth",
                "Thermal Mass",
                "laterite",
                "compaction",
            ));
            writer.add_document(make_verbose_doc(
                "medical-triage",
                "Wound Irrigation",
                "Isotonic Saline",
                "debridement",
                "antisepsis",
            ));
            for i in 0..10 {
                writer.add_document(make_verbose_doc(
                    &format!("appendix-{i}"),
                    &format!("Appendix Topic {i}"),
                    &format!("Section {i}"),
                    &format!("emphasis{i}"),
                    &format!("keyword{i}"),
                ));
            }
            writer.finish().expect("finish pack");

            let report = verify_pack(&guard.path).expect("verify_pack");
            assert!(
                report.is_ok(),
                "mode {mode} verify_pack errors: {:?}",
                report.errors
            );

            let conn = schema::open_readonly(&guard.path, 1024).expect("open_readonly");
            let stored_mode: Option<String> = conn
                .query_row(
                    "SELECT value FROM pack_meta WHERE key = 'index_mode'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .expect("query index_mode");
            if mode == IndexMode::Full {
                assert_eq!(stored_mode, None);
            } else {
                assert_eq!(stored_mode.as_deref(), Some(mode.to_string().as_str()));
            }

            let fts_bytes: i64 = conn
                .query_row(
                    "SELECT COALESCE(SUM(LENGTH(block)), 0) FROM fts_documents_data",
                    [],
                    |r| r.get(0),
                )
                .expect("sum fts_documents_data");
            let file_bytes = std::fs::metadata(&guard.path).expect("metadata").len();
            (guard, file_bytes, fts_bytes)
        };

        let (full_guard, full_bytes, full_fts) = build_for_mode(IndexMode::Full);
        let (kw_guard, kw_bytes, kw_fts) = build_for_mode(IndexMode::Keywords);
        let (meta_guard, meta_bytes, meta_fts) = build_for_mode(IndexMode::Metadata);

        assert!(
            kw_fts < full_fts,
            "expected Keywords FTS ({kw_fts}) < Full FTS ({full_fts})"
        );
        assert!(
            meta_fts <= kw_fts,
            "expected Metadata FTS ({meta_fts}) <= Keywords FTS ({kw_fts})"
        );
        assert!(
            kw_bytes < full_bytes && meta_bytes < full_bytes,
            "expected reduced pack sizes: full={full_bytes}, kw={kw_bytes}, meta={meta_bytes}"
        );

        for guard in [&full_guard, &kw_guard, &meta_guard] {
            let reader = PackReader::open(&guard.path, 1024, 4).expect("open PackReader");
            assert_eq!(
                reader.search_fts("Solar", 5).expect("search title")[0].slug,
                "water-sodis"
            );
            assert_eq!(
                reader.search_fts("Photolysis", 5).expect("search heading")[0].slug,
                "water-sodis"
            );
            assert_eq!(
                reader
                    .search_fts("pasteurization", 5)
                    .expect("search keyword")[0]
                    .slug,
                "water-sodis"
            );
        }

        let kw_reader = PackReader::open(&kw_guard.path, 1024, 4).expect("open kw PackReader");
        assert_eq!(
            kw_reader
                .search_fts("polyethylene", 5)
                .expect("search bold")[0]
                .slug,
            "water-sodis"
        );
    }
}

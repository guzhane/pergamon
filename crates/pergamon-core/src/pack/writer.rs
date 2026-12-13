//! Topic-sorted solid-block Zstd writer with dictionary training and BLAKE3 deduplication.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Component, Path};

use rusqlite::{Connection, params};

use crate::error::{PergamonError, Result};
use crate::pack::schema;
use crate::pack::types::{BlobEncoding, DocumentInput, PackMeta, PackMetaInput};

/// Configuration for solid-block Zstd compression and dictionary training.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SolidBlockConfig {
    /// Target uncompressed size for each solid block in bytes (default: 128 KiB).
    pub target_block_bytes: usize,
    /// Zstd compression level (default: 19).
    pub compression_level: i32,
    /// Whether to train a shared Zstd dictionary across document bodies (default: true).
    pub train_dict: bool,
    /// Maximum trained dictionary size in bytes (default: 112 KiB).
    pub dict_max_bytes: usize,
}

impl Default for SolidBlockConfig {
    fn default() -> Self {
        Self {
            target_block_bytes: 131_072,
            compression_level: 19,
            train_dict: true,
            dict_max_bytes: 112 * 1024,
        }
    }
}

/// Streaming builder for `.perg` v1 archives.
pub struct PackWriter {
    conn: Connection,
    meta: PackMetaInput,
    config: SolidBlockConfig,
    docs: Vec<DocumentInput>,
    blob_hashes: HashMap<[u8; 32], i64>,
    media_files: HashMap<String, [u8; 32]>,
    raw_bytes: u64,
    compressed_bytes: u64,
}

impl PackWriter {
    /// Creates a fresh `.perg` archive at `path`, removing any existing file first.
    pub fn create(path: &Path, meta: PackMetaInput, config: SolidBlockConfig) -> Result<Self> {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        let conn = Connection::open(path)?;
        schema::init_schema(&conn)?;
        conn.execute_batch("BEGIN IMMEDIATE;")?;

        Ok(Self {
            conn,
            meta,
            config,
            docs: Vec::new(),
            blob_hashes: HashMap::new(),
            media_files: HashMap::new(),
            raw_bytes: 0,
            compressed_bytes: 0,
        })
    }

    /// Buffers a document to be sorted, compressed into solid blocks, and indexed on [`Self::finish`].
    pub fn add_document(&mut self, doc: DocumentInput) {
        self.docs.push(doc);
    }

    /// Stores a content-addressed media blob, deduplicating identical raw payloads via BLAKE3.
    pub fn add_blob(
        &mut self,
        mime_type: &str,
        encoding: BlobEncoding,
        raw_data: &[u8],
    ) -> Result<i64> {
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
        self.conn.execute(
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
        let blob_id = self.conn.last_insert_rowid();

        let target = format!("blob:{blob_id}");
        self.conn.execute(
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
        self.conn.execute(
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
        if !is_safe_relative_media_path(rel_path) {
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
        self.conn.execute(
            "INSERT INTO integrity_chunks (target, blake3_hash) VALUES (?1, ?2)",
            params![target, &blake3_hash[..]],
        )?;
        self.media_files.insert(rel_path.to_owned(), blake3_hash);
        Ok(())
    }

    /// Sorts buffered documents, trains an optional Zstd dictionary, writes solid blocks,
    /// populates document/FTS indexes, computes `root_hash`, and commits the `.perg` file.
    pub fn finish(mut self) -> Result<PackMeta> {
        self.docs.sort_by(|a, b| {
            let ta = a.taxonomy.first().map(String::as_str).unwrap_or("");
            let tb = b.taxonomy.first().map(String::as_str).unwrap_or("");
            (ta, a.slug.as_str()).cmp(&(tb, b.slug.as_str()))
        });

        let document_count = self.docs.len() as u64;
        let dict = self.train_and_store_dict()?;
        let doc_locations = self.write_solid_blocks(dict.as_ref())?;
        self.write_documents_and_indexes(&doc_locations)?;
        let root_hash = self.compute_root_hash()?;

        let meta = self.meta.into_meta(
            document_count,
            self.raw_bytes,
            self.compressed_bytes,
            root_hash,
        );
        meta.write_to_conn(&self.conn)?;
        self.conn.execute_batch("COMMIT;")?;

        Ok(meta)
    }

    fn train_and_store_dict(&self) -> Result<Option<(i64, Vec<u8>)>> {
        if !self.config.train_dict {
            return Ok(None);
        }

        let samples: Vec<&[u8]> = self
            .docs
            .iter()
            .filter(|doc| !doc.body.is_empty())
            .map(|doc| doc.body.as_slice())
            .collect();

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
        self.conn.execute(
            "INSERT INTO zstd_dicts (dict_id, dict) VALUES (?1, ?2)",
            params![dict_id, &dict_bytes],
        )?;

        Ok(Some((dict_id, dict_bytes)))
    }

    fn write_solid_blocks(
        &mut self,
        dict: Option<&(i64, Vec<u8>)>,
    ) -> Result<Vec<Option<(i64, u64, u64)>>> {
        let mut doc_locations = vec![None; self.docs.len()];
        let mut dict_compressor = match dict {
            Some((_, dict_bytes)) => Some(
                zstd::bulk::Compressor::with_dictionary(self.config.compression_level, dict_bytes)
                    .map_err(|err| PergamonError::Compression(err.to_string()))?,
            ),
            None => None,
        };
        let dict_id = dict.map(|(id, _)| *id);

        let mut block_stmt = self.conn.prepare(
            "INSERT INTO solid_blocks (dict_id, raw_size, blake3, data) VALUES (?1, ?2, ?3, ?4)",
        )?;
        let mut chunk_stmt = self
            .conn
            .prepare("INSERT INTO integrity_chunks (target, blake3_hash) VALUES (?1, ?2)")?;

        let mut current_buf: Vec<u8> = Vec::new();
        let mut current_entries: Vec<(usize, u64, u64)> = Vec::new();

        for (idx, doc) in self.docs.iter().enumerate() {
            if doc.body.is_empty() {
                continue;
            }

            if !current_buf.is_empty()
                && current_buf.len() + doc.body.len() > self.config.target_block_bytes
            {
                let (raw_len, comp_len) = flush_block(
                    &self.conn,
                    &mut block_stmt,
                    &mut chunk_stmt,
                    &mut dict_compressor,
                    dict_id,
                    self.config.compression_level,
                    &mut current_buf,
                    &mut current_entries,
                    &mut doc_locations,
                )?;
                self.raw_bytes += raw_len;
                self.compressed_bytes += comp_len;
            }

            let offset = current_buf.len() as u64;
            let length = doc.body.len() as u64;
            current_buf.extend_from_slice(&doc.body);
            current_entries.push((idx, offset, length));
        }

        if !current_buf.is_empty() {
            let (raw_len, comp_len) = flush_block(
                &self.conn,
                &mut block_stmt,
                &mut chunk_stmt,
                &mut dict_compressor,
                dict_id,
                self.config.compression_level,
                &mut current_buf,
                &mut current_entries,
                &mut doc_locations,
            )?;
            self.raw_bytes += raw_len;
            self.compressed_bytes += comp_len;
        }

        Ok(doc_locations)
    }

    fn write_documents_and_indexes(&self, doc_locations: &[Option<(i64, u64, u64)>]) -> Result<()> {
        let mut doc_stmt = self.conn.prepare(
            "INSERT INTO documents (
                slug, parent_doc_id, doc_type, title, subtitle, author, published_year,
                language, summary, content_format, block_id, block_offset, block_length,
                toc_json, metadata_json, word_count
            ) VALUES (
                ?1, NULL, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15
            )",
        )?;
        let mut taxon_stmt = self.conn.prepare(
            "INSERT OR IGNORE INTO document_taxonomy (doc_id, taxon_slug) VALUES (?1, ?2)",
        )?;
        let mut fts_stmt = self.conn.prepare(
            "INSERT INTO fts_documents (rowid, title, author, body_text, tags)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;

        let mut slug_to_id: HashMap<&str, i64> = HashMap::with_capacity(self.docs.len());
        let mut pending_parents: Vec<(i64, &str, &str)> = Vec::new();

        for (idx, doc) in self.docs.iter().enumerate() {
            let (block_id, block_offset, block_length) = match doc_locations[idx] {
                Some((id, offset, len)) => (Some(id), Some(offset as i64), Some(len as i64)),
                None => (None, None, None),
            };

            doc_stmt.execute(params![
                &doc.slug,
                doc.doc_type.to_string(),
                &doc.title,
                &doc.subtitle,
                &doc.author,
                doc.published_year,
                &doc.language,
                &doc.summary,
                doc.content_format.to_string(),
                block_id,
                block_offset,
                block_length,
                &doc.toc_json,
                &doc.metadata_json,
                doc.word_count as i64,
            ])?;
            let doc_id = self.conn.last_insert_rowid();
            slug_to_id.insert(doc.slug.as_str(), doc_id);

            if let Some(parent_slug) = doc.parent_slug.as_deref() {
                pending_parents.push((doc_id, doc.slug.as_str(), parent_slug));
            }

            for taxon in &doc.taxonomy {
                taxon_stmt.execute(params![doc_id, taxon])?;
            }

            let tags = doc.taxonomy.join(" ");
            fts_stmt.execute(params![
                doc_id,
                &doc.title,
                doc.author.as_deref().unwrap_or(""),
                &doc.plain_text,
                tags,
            ])?;
        }

        let mut update_parent_stmt = self
            .conn
            .prepare("UPDATE documents SET parent_doc_id = ?1 WHERE doc_id = ?2")?;
        for (doc_id, slug, parent_slug) in pending_parents {
            let parent_id = slug_to_id.get(parent_slug).copied().ok_or_else(|| {
                PergamonError::InvalidPack(format!(
                    "document '{slug}' references unknown parent_slug '{parent_slug}'"
                ))
            })?;
            update_parent_stmt.execute(params![parent_id, doc_id])?;
        }

        Ok(())
    }

    fn compute_root_hash(&self) -> Result<String> {
        let mut stmt = self.conn.prepare(
            "SELECT target, blake3_hash FROM integrity_chunks ORDER BY target ASC, chunk_id ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut hasher = blake3::Hasher::new();

        while let Some(row) = rows.next()? {
            let target: String = row.get(0)?;
            let hash_bytes: Vec<u8> = row.get(1)?;
            hasher.update(target.as_bytes());
            hasher.update(&[0u8]);
            hasher.update(&hash_bytes);
        }

        Ok(hasher.finalize().to_hex().to_string())
    }
}

/// Validates that a companion media path is non-empty, canonical, and stays strictly inside `.media/`.
fn is_safe_relative_media_path(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.contains('\\')
        && !rel.contains('\0')
        && rel
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

#[allow(clippy::too_many_arguments)]
fn flush_block(
    conn: &Connection,
    block_stmt: &mut rusqlite::Statement<'_>,
    chunk_stmt: &mut rusqlite::Statement<'_>,
    dict_compressor: &mut Option<zstd::bulk::Compressor<'_>>,
    dict_id: Option<i64>,
    compression_level: i32,
    current_buf: &mut Vec<u8>,
    current_entries: &mut Vec<(usize, u64, u64)>,
    doc_locations: &mut [Option<(i64, u64, u64)>],
) -> Result<(u64, u64)> {
    let raw_len = current_buf.len() as u64;
    let block_hash = blake3::hash(current_buf);
    let compressed = match dict_compressor {
        Some(compressor) => compressor
            .compress(current_buf)
            .map_err(|err| PergamonError::Compression(err.to_string()))?,
        None => zstd::bulk::compress(current_buf, compression_level)
            .map_err(|err| PergamonError::Compression(err.to_string()))?,
    };
    let comp_len = compressed.len() as u64;

    block_stmt.execute(params![
        dict_id,
        raw_len as i64,
        &block_hash.as_bytes()[..],
        &compressed,
    ])?;
    let block_id = conn.last_insert_rowid();

    let target = format!("solid_block:{block_id}");
    chunk_stmt.execute(params![target, &block_hash.as_bytes()[..]])?;

    for (doc_idx, offset, len) in current_entries.drain(..) {
        doc_locations[doc_idx] = Some((block_id, offset, len));
    }
    current_buf.clear();

    Ok((raw_len, comp_len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::types::{ContentFormat, DocType, MediaTier};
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
        };

        let mut writer =
            PackWriter::create(&guard.path, sample_meta_input(), config).expect("create writer");

        // 14 realistic multi-topic documents (~10+ KiB total so dict training activates).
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

        // Verify integrity_chunks and root_hash match deterministic calculation.
        let mut stmt = conn
            .prepare("SELECT target, blake3_hash FROM integrity_chunks ORDER BY target ASC, chunk_id ASC")
            .expect("prepare integrity_chunks");
        let mut rows = stmt.query([]).expect("query integrity_chunks");
        let mut hasher = blake3::Hasher::new();
        let mut chunk_count = 0usize;
        while let Some(row) = rows.next().expect("next chunk") {
            let target: String = row.get(0).expect("target");
            let hash_bytes: Vec<u8> = row.get(1).expect("hash");
            hasher.update(target.as_bytes());
            hasher.update(&[0u8]);
            hasher.update(&hash_bytes);
            chunk_count += 1;
        }
        assert_eq!(chunk_count, 1 + decompressed_blocks.len());
        assert_eq!(hasher.finalize().to_hex().to_string(), meta.root_hash);
    }

    #[test]
    fn register_media_file_validates_deduplicates_and_verifies() {
        use crate::pack::verify::verify_pack;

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
}

//! Complete BLAKE3 integrity verifier for `.perg` v1 packs.
//!
//! Verification never aborts on the first mismatch: every solid block, blob,
//! document block reference, metadata/FTS table digest, integrity chunk,
//! companion media file, and companion `.perg-map` file is checked, and each
//! failure is recorded as a human-readable string in [`VerifyReport::errors`].
//! Only structural failures (unreadable file, bad header, malformed `pack_meta`,
//! SQLite errors) are returned as `Err`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use rusqlite::{Connection, params};

use crate::error::{PergamonError, Result};
use crate::pack::reader::decompress_lzma2;
use crate::pack::schema;
use crate::pack::types::{
    BlobEncoding, BlockCodec, MAX_BLOB_RAW_BYTES, MAX_SOLID_BLOCK_RAW_BYTES,
    MAX_STORED_BLOB_BYTES, MAX_ZSTD_DICT_BYTES, MAX_ZSTD_DICTS_TOTAL_BYTES, PackMeta, VerifyReport,
    load_zstd_dicts_bounded, pack_stem_path,
};

/// SQLite page-cache budget (KiB) used when opening a pack for verification.
const VERIFY_CACHE_KB: usize = 2048;

/// Streaming chunk size (64 KiB) used when hashing companion media and map files.
const HASH_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum stored byte length permitted for a `solid_blocks.data` cell before materializing
/// it from SQLite (`MAX_SOLID_BLOCK_RAW_BYTES` + 64 KiB framing headroom).
const MAX_STORED_SOLID_BLOCK_BYTES: usize = MAX_SOLID_BLOCK_RAW_BYTES + 64 * 1024;

/// Required `table:*` targets that must exist in `integrity_chunks` for every `.perg` v1 pack.
pub(crate) const REQUIRED_TABLE_TARGETS: [&str; 7] = [
    "table:pack_meta",
    "table:zstd_dicts",
    "table:documents",
    "table:blobs_meta",
    "table:asset_paths",
    "table:document_taxonomy",
    "table:fts_documents",
];

/// Zstd dictionaries keyed by `zstd_dicts.dict_id`.
type Dicts = HashMap<i64, Vec<u8>>;

/// Stored solid-block metadata `(raw_size, blake3_hash)` keyed by `block_id`.
type BlockIndex = HashMap<i64, (i64, Vec<u8>)>;

/// Stored payload that must decode to `raw_size` bytes before hashing.
enum Payload<'a> {
    Zstd {
        data: &'a [u8],
        dict_id: Option<i64>,
    },
    Lzma2(&'a [u8]),
    Raw(&'a [u8]),
}

/// Computes the deterministic pack root hash over `integrity_chunks`.
///
/// Rows are fed in `(target ASC, chunk_id ASC)` order as
/// `target || 0x00 || blake3_hash`, and the hex-encoded BLAKE3 digest is returned.
pub fn compute_root_hash(conn: &Connection) -> Result<String> {
    let mut stmt = conn.prepare(
        "SELECT target, blake3_hash FROM integrity_chunks ORDER BY target ASC, chunk_id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut hasher = blake3::Hasher::new();
    while let Some(row) = rows.next()? {
        let target: String = row.get(0)?;
        let hash: Vec<u8> = row.get(1)?;
        hasher.update(target.as_bytes());
        hasher.update(&[0u8]);
        hasher.update(&hash);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Computes all seven canonical length-prefixed `table:*` BLAKE3 digests for a `.perg` database.
pub(crate) fn compute_all_table_digests(
    conn: &Connection,
) -> Result<[(&'static str, [u8; 32]); 7]> {
    Ok([
        (
            "table:pack_meta",
            compute_table_digest(conn, "table:pack_meta")?,
        ),
        (
            "table:zstd_dicts",
            compute_table_digest(conn, "table:zstd_dicts")?,
        ),
        (
            "table:documents",
            compute_table_digest(conn, "table:documents")?,
        ),
        (
            "table:blobs_meta",
            compute_table_digest(conn, "table:blobs_meta")?,
        ),
        (
            "table:asset_paths",
            compute_table_digest(conn, "table:asset_paths")?,
        ),
        (
            "table:document_taxonomy",
            compute_table_digest(conn, "table:document_taxonomy")?,
        ),
        (
            "table:fts_documents",
            compute_table_digest(conn, "table:fts_documents")?,
        ),
    ])
}

/// Computes the deterministic length-prefixed BLAKE3 digest for one `table:*` integrity target.
pub(crate) fn compute_table_digest(conn: &Connection, target: &str) -> Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(target.as_bytes());
    hasher.update(&[0u8]);

    match target {
        "table:pack_meta" => {
            let mut stmt = conn.prepare(
                "SELECT key, value FROM pack_meta WHERE key != 'root_hash' ORDER BY key",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                hasher.update(&[1u8]);
                let key: String = row.get(0)?;
                let value: String = row.get(1)?;
                hash_str(&mut hasher, &key);
                hash_str(&mut hasher, &value);
            }
            hasher.update(&[0u8]);
        }
        "table:zstd_dicts" => {
            let max_dict_i64 = i64::try_from(MAX_ZSTD_DICT_BYTES).unwrap_or(i64::MAX);
            let mut stmt = conn.prepare(
                "SELECT dict_id, LENGTH(dict),
                        CASE WHEN LENGTH(dict) <= ?1 THEN dict ELSE NULL END
                 FROM zstd_dicts
                 ORDER BY dict_id",
            )?;
            let mut rows = stmt.query(params![max_dict_i64])?;
            let mut total_bytes: usize = 0;
            while let Some(row) = rows.next()? {
                hasher.update(&[1u8]);
                let dict_id: i64 = row.get(0)?;
                let dict_len_i64: i64 = row.get(1)?;
                let dict_opt: Option<Vec<u8>> = row.get(2)?;
                let Some(dict) = dict_opt else {
                    return Err(PergamonError::InvalidPack(format!(
                        "zstd dictionary {dict_id} length {dict_len_i64} exceeds maximum allowed {MAX_ZSTD_DICT_BYTES} bytes"
                    )));
                };
                total_bytes = total_bytes.checked_add(dict.len()).ok_or_else(|| {
                    PergamonError::InvalidPack(format!(
                        "total zstd dictionary bytes exceeds maximum allowed {MAX_ZSTD_DICTS_TOTAL_BYTES} bytes"
                    ))
                })?;
                if total_bytes > MAX_ZSTD_DICTS_TOTAL_BYTES {
                    return Err(PergamonError::InvalidPack(format!(
                        "total zstd dictionary bytes ({total_bytes}) exceeds maximum allowed {MAX_ZSTD_DICTS_TOTAL_BYTES} bytes"
                    )));
                }
                hash_i64(&mut hasher, dict_id);
                hash_bytes(&mut hasher, &dict);
            }
            hasher.update(&[0u8]);
        }
        "table:documents" => {
            let mut stmt = conn.prepare(
                "SELECT doc_id, slug, parent_doc_id, doc_type, title, subtitle, author,
                        published_year, language, summary, content_format, block_id,
                        block_offset, block_length, toc_json, metadata_json, word_count
                 FROM documents
                 ORDER BY doc_id",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                hasher.update(&[1u8]);
                let doc_id: i64 = row.get(0)?;
                let slug: String = row.get(1)?;
                let parent_doc_id: Option<i64> = row.get(2)?;
                let doc_type: String = row.get(3)?;
                let title: String = row.get(4)?;
                let subtitle: Option<String> = row.get(5)?;
                let author: Option<String> = row.get(6)?;
                let published_year: Option<i64> = row.get(7)?;
                let language: String = row.get(8)?;
                let summary: Option<String> = row.get(9)?;
                let content_format: String = row.get(10)?;
                let block_id: Option<i64> = row.get(11)?;
                let block_offset: Option<i64> = row.get(12)?;
                let block_length: Option<i64> = row.get(13)?;
                let toc_json: Option<String> = row.get(14)?;
                let metadata_json: Option<String> = row.get(15)?;
                let word_count: i64 = row.get(16)?;

                hash_i64(&mut hasher, doc_id);
                hash_str(&mut hasher, &slug);
                hash_opt_i64(&mut hasher, parent_doc_id);
                hash_str(&mut hasher, &doc_type);
                hash_str(&mut hasher, &title);
                hash_opt_str(&mut hasher, subtitle.as_deref());
                hash_opt_str(&mut hasher, author.as_deref());
                hash_opt_i64(&mut hasher, published_year);
                hash_str(&mut hasher, &language);
                hash_opt_str(&mut hasher, summary.as_deref());
                hash_str(&mut hasher, &content_format);
                hash_opt_i64(&mut hasher, block_id);
                hash_opt_i64(&mut hasher, block_offset);
                hash_opt_i64(&mut hasher, block_length);
                hash_opt_str(&mut hasher, toc_json.as_deref());
                hash_opt_str(&mut hasher, metadata_json.as_deref());
                hash_i64(&mut hasher, word_count);
            }
            hasher.update(&[0u8]);
        }
        "table:blobs_meta" => {
            let mut stmt = conn.prepare(
                "SELECT blob_id, hash, mime_type, encoding, dict_id, raw_size
                 FROM blobs
                 ORDER BY blob_id",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                hasher.update(&[1u8]);
                let blob_id: i64 = row.get(0)?;
                let hash: Vec<u8> = row.get(1)?;
                let mime_type: String = row.get(2)?;
                let encoding: String = row.get(3)?;
                let dict_id: Option<i64> = row.get(4)?;
                let raw_size: i64 = row.get(5)?;

                hash_i64(&mut hasher, blob_id);
                hash_bytes(&mut hasher, &hash);
                hash_str(&mut hasher, &mime_type);
                hash_str(&mut hasher, &encoding);
                hash_opt_i64(&mut hasher, dict_id);
                hash_i64(&mut hasher, raw_size);
            }
            hasher.update(&[0u8]);
        }
        "table:asset_paths" => {
            let mut stmt = conn.prepare("SELECT path, blob_id FROM asset_paths ORDER BY path")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                hasher.update(&[1u8]);
                let path: String = row.get(0)?;
                let blob_id: i64 = row.get(1)?;
                hash_str(&mut hasher, &path);
                hash_i64(&mut hasher, blob_id);
            }
            hasher.update(&[0u8]);
        }
        "table:document_taxonomy" => {
            let mut stmt = conn.prepare(
                "SELECT doc_id, taxon_slug FROM document_taxonomy ORDER BY doc_id, taxon_slug",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                hasher.update(&[1u8]);
                let doc_id: i64 = row.get(0)?;
                let taxon_slug: String = row.get(1)?;
                hash_i64(&mut hasher, doc_id);
                hash_str(&mut hasher, &taxon_slug);
            }
            hasher.update(&[0u8]);
        }
        "table:fts_documents" => {
            {
                let mut stmt =
                    conn.prepare("SELECT id, block FROM fts_documents_data ORDER BY id")?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    hasher.update(&[1u8]);
                    let id: i64 = row.get(0)?;
                    let block: Vec<u8> = row.get(1)?;
                    hash_i64(&mut hasher, id);
                    hash_bytes(&mut hasher, &block);
                }
            }
            hasher.update(b"\x00fts_documents_docsize\x00");
            {
                let mut stmt =
                    conn.prepare("SELECT id, sz FROM fts_documents_docsize ORDER BY id")?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    hasher.update(&[1u8]);
                    let id: i64 = row.get(0)?;
                    let sz: Vec<u8> = row.get(1)?;
                    hash_i64(&mut hasher, id);
                    hash_bytes(&mut hasher, &sz);
                }
            }
            hasher.update(&[0u8]);
        }
        other => {
            return Err(PergamonError::InvalidPack(format!(
                "unknown table integrity target '{other}'"
            )));
        }
    }

    Ok(*hasher.finalize().as_bytes())
}

fn hash_bytes(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn hash_str(hasher: &mut blake3::Hasher, s: &str) {
    hash_bytes(hasher, s.as_bytes());
}

fn hash_i64(hasher: &mut blake3::Hasher, val: i64) {
    hasher.update(&val.to_le_bytes());
}

fn hash_opt_str(hasher: &mut blake3::Hasher, opt: Option<&str>) {
    match opt {
        Some(s) => {
            hasher.update(&[1u8]);
            hash_str(hasher, s);
        }
        None => {
            hasher.update(&[0u8]);
        }
    }
}

fn hash_opt_i64(hasher: &mut blake3::Hasher, opt: Option<i64>) {
    match opt {
        Some(v) => {
            hasher.update(&[1u8]);
            hash_i64(hasher, v);
        }
        None => {
            hasher.update(&[0u8]);
        }
    }
}

/// Validates that a companion media path is non-empty, canonical, and stays strictly inside `.media/`.
pub(crate) fn is_safe_relative_media_path(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.contains('\\')
        && !rel.contains('\0')
        && !rel.bytes().any(|b| b.is_ascii_control())
        && rel
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// Validates that a companion map target is a single normal filename ending in `.perg-map` or `.pmtiles`.
pub(crate) fn is_safe_map_filename(filename: &str) -> bool {
    if filename.is_empty()
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains('\0')
        || filename == "."
        || filename == ".."
        || filename.bytes().any(|b| b.is_ascii_control())
    {
        return false;
    }

    let mut comps = Path::new(filename).components();
    let single_normal = match (comps.next(), comps.next()) {
        (Some(Component::Normal(seg)), None) => seg == filename,
        _ => false,
    };
    if !single_normal {
        return false;
    }

    let lower = filename.to_ascii_lowercase();
    (lower.ends_with(".perg-map") && filename.len() > ".perg-map".len())
        || (lower.ends_with(".pmtiles") && filename.len() > ".pmtiles".len())
}

/// Verifies every solid block, blob, document block range, canonical table digest,
/// integrity chunk, companion media/map file, and the root hash of a `.perg` pack.
///
/// Mismatches are collected into the returned report's `errors`; `Err` is reserved
/// for conditions that prevent verification from running at all.
pub fn verify_pack(path: &Path) -> Result<VerifyReport> {
    if crate::pack::zdb::is_zdb_file(path)? {
        crate::pack::zdb::verify_zdb_container(path)?;
    }

    let conn = schema::open_readonly(path, VERIFY_CACHE_KB)?;
    let meta = PackMeta::read_from_conn(&conn)?;
    let dicts = load_zstd_dicts_bounded(&conn)?;

    let mut report = VerifyReport {
        path: path.to_path_buf(),
        pack_id: meta.pack_id.clone(),
        blocks_checked: 0,
        blobs_checked: 0,
        media_files_checked: 0,
        root_hash: String::new(),
        errors: Vec::new(),
    };

    let block_index = verify_solid_blocks(&conn, &dicts, &mut report)?;
    let blob_hashes = verify_blobs(&conn, &dicts, &mut report)?;
    verify_document_block_bounds(&conn, &block_index, &mut report)?;
    verify_integrity_chunks(&conn, path, &block_index, &blob_hashes, &mut report)?;

    let root_hash = compute_root_hash(&conn)?;
    if root_hash != meta.root_hash {
        report.errors.push(
            PergamonError::IntegrityMismatch {
                target: "root_hash".to_owned(),
                expected: meta.root_hash.clone(),
                actual: root_hash.clone(),
            }
            .to_string(),
        );
    }
    report.root_hash = root_hash;
    Ok(report)
}


/// Checks every `solid_blocks` row and returns `(raw_size, blake3_hash)` keyed by `block_id`.
fn verify_solid_blocks(
    conn: &Connection,
    dicts: &Dicts,
    report: &mut VerifyReport,
) -> Result<BlockIndex> {
    let has_codec = schema::has_solid_blocks_codec_column(conn)?;
    let max_stored_i64 = i64::try_from(MAX_STORED_SOLID_BLOCK_BYTES).unwrap_or(i64::MAX);
    let sql = if has_codec {
        "SELECT block_id, dict_id, codec, raw_size, blake3, LENGTH(data),
                CASE WHEN LENGTH(data) <= ?1 THEN data ELSE NULL END
         FROM solid_blocks
         ORDER BY block_id"
    } else {
        "SELECT block_id, dict_id, 'zstd', raw_size, blake3, LENGTH(data),
                CASE WHEN LENGTH(data) <= ?1 THEN data ELSE NULL END
         FROM solid_blocks
         ORDER BY block_id"
    };
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(params![max_stored_i64])?;
    let mut stored = HashMap::new();
    while let Some(row) = rows.next()? {
        let block_id: i64 = row.get(0)?;
        let dict_id: Option<i64> = row.get(1)?;
        let codec_str: String = row.get(2)?;
        let raw_size: i64 = row.get(3)?;
        let blake3_hash: Vec<u8> = row.get(4)?;
        let data_len: i64 = row.get(5)?;
        let data: Option<Vec<u8>> = row.get(6)?;

        let label = format!("solid_block:{block_id}");
        if let Some(data) = data {
            let payload = match codec_str.parse::<BlockCodec>() {
                Ok(BlockCodec::Zstd) => Some(Payload::Zstd {
                    data: &data,
                    dict_id,
                }),
                Ok(BlockCodec::Lzma2) => Some(Payload::Lzma2(&data)),
                Err(err) => {
                    report.errors.push(format!("{label}: {err}"));
                    None
                }
            };
            if let Some(payload) = payload
                && let Some(err) = check_payload(
                    &label,
                    payload,
                    raw_size,
                    MAX_SOLID_BLOCK_RAW_BYTES,
                    &blake3_hash,
                    dicts,
                )
            {
                report.errors.push(err);
            }
        } else {
            report.errors.push(format!(
                "{label}: stored length {data_len} exceeds maximum allowed {MAX_STORED_SOLID_BLOCK_BYTES} bytes"
            ));
        }
        report.blocks_checked += 1;
        stored.insert(block_id, (raw_size, blake3_hash));
    }
    Ok(stored)
}

/// Checks every `blobs` row and returns each blob's stored BLAKE3 hash keyed by `blob_id`.
fn verify_blobs(
    conn: &Connection,
    dicts: &Dicts,
    report: &mut VerifyReport,
) -> Result<HashMap<i64, Vec<u8>>> {
    let max_stored_i64 = i64::try_from(MAX_STORED_BLOB_BYTES).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(
        "SELECT blob_id, hash, encoding, dict_id, raw_size, LENGTH(data),
                CASE WHEN LENGTH(data) <= ?1 THEN data ELSE NULL END
         FROM blobs
         ORDER BY blob_id",
    )?;
    let mut rows = stmt.query(params![max_stored_i64])?;
    let mut stored = HashMap::new();
    while let Some(row) = rows.next()? {
        let blob_id: i64 = row.get(0)?;
        let hash: Vec<u8> = row.get(1)?;
        let encoding: String = row.get(2)?;
        let dict_id: Option<i64> = row.get(3)?;
        let raw_size: i64 = row.get(4)?;
        let data_len: i64 = row.get(5)?;
        let data: Option<Vec<u8>> = row.get(6)?;

        let label = format!("blob:{blob_id}");
        if let Some(data) = data {
            let payload = match encoding.parse::<BlobEncoding>() {
                Ok(BlobEncoding::Zstd) => Some(Payload::Zstd {
                    data: &data,
                    dict_id,
                }),
                Ok(BlobEncoding::Raw) => Some(Payload::Raw(&data)),
                Err(err) => {
                    report.errors.push(format!("{label}: {err}"));
                    None
                }
            };
            if let Some(payload) = payload
                && let Some(err) =
                    check_payload(&label, payload, raw_size, MAX_BLOB_RAW_BYTES, &hash, dicts)
            {
                report.errors.push(err);
            }
        } else {
            report.errors.push(format!(
                "{label}: stored length {data_len} exceeds maximum allowed {MAX_STORED_BLOB_BYTES} bytes"
            ));
        }
        report.blobs_checked += 1;
        stored.insert(blob_id, hash);
    }
    Ok(stored)
}

/// Verifies every `documents` row referencing a `solid_blocks` entry has valid,
/// non-negative `(block_offset, block_length)` within `solid_blocks.raw_size`.
fn verify_document_block_bounds(
    conn: &Connection,
    blocks: &BlockIndex,
    report: &mut VerifyReport,
) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT doc_id, slug, block_id, block_offset, block_length FROM documents ORDER BY doc_id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let doc_id: i64 = row.get(0)?;
        let slug: String = row.get(1)?;
        let block_id: Option<i64> = row.get(2)?;
        let block_offset: Option<i64> = row.get(3)?;
        let block_length: Option<i64> = row.get(4)?;

        match (block_id, block_offset, block_length) {
            (None, None, None) => {}
            (Some(bid), Some(offset), Some(length)) => {
                if offset < 0 || length < 0 {
                    report.errors.push(format!(
                        "document:{doc_id} ({slug}): negative block range offset={offset}, length={length}"
                    ));
                    continue;
                }
                let Some(&(block_raw_size, _)) = blocks.get(&bid) else {
                    report.errors.push(format!(
                        "document:{doc_id} ({slug}): references missing solid_block:{bid}"
                    ));
                    continue;
                };
                if block_raw_size < 0 {
                    report.errors.push(format!(
                        "document:{doc_id} ({slug}): solid_block:{bid} has negative raw_size {block_raw_size}"
                    ));
                    continue;
                }
                match offset.checked_add(length) {
                    Some(end) if end <= block_raw_size => {}
                    _ => {
                        report.errors.push(format!(
                            "document:{doc_id} ({slug}): slice {offset}..+{length} exceeds solid_block:{bid} raw_size {block_raw_size}"
                        ));
                    }
                }
            }
            _ => {
                report.errors.push(format!(
                    "document:{doc_id} ({slug}): inconsistent block columns (block_id={block_id:?}, block_offset={block_offset:?}, block_length={block_length:?})"
                ));
            }
        }
    }
    Ok(())
}

/// Checks every `integrity_chunks` row bi-directionally against `solid_blocks`, `blobs`,
/// all seven canonical `table:*` digests, companion `media:*` files, and companion `map:*` files.
fn verify_integrity_chunks(
    conn: &Connection,
    path: &Path,
    blocks: &BlockIndex,
    blobs: &HashMap<i64, Vec<u8>>,
    report: &mut VerifyReport,
) -> Result<()> {
    let media_root = media_root_for(path);
    let pack_parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let mut seen_targets: HashSet<String> = HashSet::new();
    let mut seen_block_ids: HashSet<i64> = HashSet::new();
    let mut seen_blob_ids: HashSet<i64> = HashSet::new();
    let mut seen_tables: HashSet<String> = HashSet::new();

    let mut stmt =
        conn.prepare("SELECT target, blake3_hash FROM integrity_chunks ORDER BY chunk_id")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let target: String = row.get(0)?;
        let expected: Vec<u8> = row.get(1)?;

        if !seen_targets.insert(target.clone()) {
            report
                .errors
                .push(format!("{target}: duplicate integrity_chunks target"));
        }

        if let Some(id) = target.strip_prefix("solid_block:") {
            if let Some(row_id) = check_block_reference(&target, id, blocks, &expected, report) {
                seen_block_ids.insert(row_id);
            }
        } else if let Some(id) = target.strip_prefix("blob:") {
            if let Some(row_id) = check_blob_reference(&target, id, blobs, &expected, report) {
                seen_blob_ids.insert(row_id);
            }
        } else if let Some(rel) = target.strip_prefix("media:") {
            check_media(&target, &media_root, rel, &expected, report);
        } else if let Some(map_filename) = target.strip_prefix("map:") {
            check_map(&target, pack_parent, map_filename, &expected, report);
        } else if target.starts_with("table:") {
            if REQUIRED_TABLE_TARGETS.contains(&target.as_str()) {
                seen_tables.insert(target.clone());
                let actual = compute_table_digest(conn, &target)?;
                if actual.as_slice() != expected.as_slice() {
                    report
                        .errors
                        .push(integrity_error(&target, &expected, &actual));
                }
            } else {
                report
                    .errors
                    .push(format!("{target}: unknown table integrity target"));
            }
        } else {
            report
                .errors
                .push(format!("{target}: unknown integrity target"));
        }
    }

    // Bi-directional checks: every solid_block and blob row MUST have an integrity_chunks entry.
    let mut block_ids: Vec<i64> = blocks.keys().copied().collect();
    block_ids.sort_unstable();
    for block_id in block_ids {
        if !seen_block_ids.contains(&block_id) {
            report.errors.push(format!(
                "solid_block:{block_id}: missing integrity_chunks entry"
            ));
        }
    }

    let mut blob_ids: Vec<i64> = blobs.keys().copied().collect();
    blob_ids.sort_unstable();
    for blob_id in blob_ids {
        if !seen_blob_ids.contains(&blob_id) {
            report
                .errors
                .push(format!("blob:{blob_id}: missing integrity_chunks entry"));
        }
    }

    // Every required canonical table digest MUST be present.
    for required_table in REQUIRED_TABLE_TARGETS {
        if !seen_tables.contains(required_table) {
            report.errors.push(format!(
                "{required_table}: missing required table integrity chunk"
            ));
        }
    }

    Ok(())
}

/// Compares a `solid_block:<id>` integrity chunk against the stored hash of that block row.
fn check_block_reference(
    target: &str,
    id: &str,
    stored: &BlockIndex,
    expected: &[u8],
    report: &mut VerifyReport,
) -> Option<i64> {
    let Ok(row_id) = id.parse::<i64>() else {
        report
            .errors
            .push(format!("{target}: invalid row id '{id}'"));
        return None;
    };
    match stored.get(&row_id) {
        None => report
            .errors
            .push(format!("{target}: no matching row for id {row_id}")),
        Some((_, actual)) if actual.as_slice() != expected => {
            report
                .errors
                .push(integrity_error(target, expected, actual));
        }
        Some(_) => {}
    }
    Some(row_id)
}

/// Compares a `blob:<id>` integrity chunk against the stored hash of that blob row.
fn check_blob_reference(
    target: &str,
    id: &str,
    stored: &HashMap<i64, Vec<u8>>,
    expected: &[u8],
    report: &mut VerifyReport,
) -> Option<i64> {
    let Ok(row_id) = id.parse::<i64>() else {
        report
            .errors
            .push(format!("{target}: invalid row id '{id}'"));
        return None;
    };
    match stored.get(&row_id) {
        None => report
            .errors
            .push(format!("{target}: no matching row for id {row_id}")),
        Some(actual) if actual.as_slice() != expected => {
            report
                .errors
                .push(integrity_error(target, expected, actual));
        }
        Some(_) => {}
    }
    Some(row_id)
}

/// Streams a companion media file through BLAKE3 and compares it with the integrity chunk.
fn check_media(
    target: &str,
    media_root: &Path,
    rel: &str,
    expected: &[u8],
    report: &mut VerifyReport,
) {
    if !is_safe_relative_media_path(rel) {
        report
            .errors
            .push(format!("{target}: unsafe media path '{rel}'"));
        return;
    }

    let media_path = media_root.join(rel);
    match hash_file(&media_path) {
        Ok(actual) => {
            report.media_files_checked += 1;
            if actual.as_bytes().as_slice() != expected {
                report
                    .errors
                    .push(integrity_error(target, expected, actual.as_bytes()));
            }
        }
        Err(err) => report.errors.push(format!(
            "{target}: cannot read {}: {err}",
            media_path.display()
        )),
    }
}

/// Streams a sibling `.perg-map` / `.pmtiles` file through 64 KiB BLAKE3 and compares with `expected`.
fn check_map(
    target: &str,
    pack_parent: &Path,
    map_filename: &str,
    expected: &[u8],
    report: &mut VerifyReport,
) {
    if !is_safe_map_filename(map_filename) {
        report
            .errors
            .push(format!("{target}: unsafe map filename '{map_filename}'"));
        return;
    }

    let map_path = pack_parent.join(map_filename);
    match hash_file(&map_path) {
        Ok(actual) => {
            report.media_files_checked += 1;
            if actual.as_bytes().as_slice() != expected {
                report
                    .errors
                    .push(integrity_error(target, expected, actual.as_bytes()));
            }
        }
        Err(err) => report.errors.push(format!(
            "{target}: cannot read {}: {err}",
            map_path.display()
        )),
    }
}

/// Decodes a payload to `raw_size` bytes (enforcing `max_raw_bytes` before allocation)
/// and compares its BLAKE3 digest with `expected`.
///
/// Returns a description of the first failure, or `None` when the payload verifies.
fn check_payload(
    label: &str,
    payload: Payload<'_>,
    raw_size: i64,
    max_raw_bytes: usize,
    expected: &[u8],
    dicts: &Dicts,
) -> Option<String> {
    let Ok(expected_len) = usize::try_from(raw_size) else {
        return Some(format!("{label}: invalid raw_size {raw_size}"));
    };
    if expected_len > max_raw_bytes {
        return Some(format!(
            "{label}: raw_size {expected_len} exceeds maximum allowed {max_raw_bytes} bytes"
        ));
    }

    let raw: Cow<'_, [u8]> = match payload {
        Payload::Raw(data) => Cow::Borrowed(data),
        Payload::Zstd { data, dict_id } => {
            match decompress_zstd(data, dict_id, dicts, expected_len) {
                Ok(decoded) => Cow::Owned(decoded),
                Err(err) => return Some(format!("{label}: {err}")),
            }
        }
        Payload::Lzma2(data) => match decompress_lzma2(data, expected_len) {
            Ok(decoded) => Cow::Owned(decoded),
            Err(err) => return Some(format!("{label}: {err}")),
        },
    };

    if raw.len() != expected_len {
        return Some(format!(
            "{label}: raw size mismatch: expected {expected_len} bytes, got {}",
            raw.len()
        ));
    }

    let actual = blake3::hash(&raw);
    if actual.as_bytes().as_slice() != expected {
        return Some(integrity_error(label, expected, actual.as_bytes()));
    }
    None
}

fn decompress_zstd(
    data: &[u8],
    dict_id: Option<i64>,
    dicts: &Dicts,
    capacity: usize,
) -> Result<Vec<u8>> {
    let map_err = |err: io::Error| PergamonError::Compression(err.to_string());
    match dict_id {
        Some(id) => {
            let dict = dicts
                .get(&id)
                .ok_or_else(|| PergamonError::NotFound(format!("zstd dictionary {id}")))?;
            let mut decompressor =
                zstd::bulk::Decompressor::with_dictionary(dict).map_err(map_err)?;
            decompressor.decompress(data, capacity).map_err(map_err)
        }
        None => zstd::bulk::decompress(data, capacity).map_err(map_err),
    }
}

/// Companion media directory: `<pack_stem>.media/`.
fn media_root_for(path: &Path) -> PathBuf {
    let mut root = pack_stem_path(path).into_os_string();
    root.push(".media");
    PathBuf::from(root)
}

fn hash_file(path: &Path) -> io::Result<blake3::Hash> {
    let link_meta = std::fs::symlink_metadata(path)?;
    if link_meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to follow symlink '{}'", path.display()),
        ));
    }
    if !link_meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("'{}' is not a regular file", path.display()),
        ));
    }
    let mut file = File::open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("'{}' is not a regular file", path.display()),
        ));
    }
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; HASH_CHUNK_BYTES];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(hasher.finalize())
}

fn integrity_error(target: &str, expected: &[u8], actual: &[u8]) -> String {
    PergamonError::IntegrityMismatch {
        target: target.to_owned(),
        expected: to_hex(expected),
        actual: to_hex(actual),
    }
    .to_string()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::reader::PackReader;
    use crate::pack::schema::init_schema;
    use crate::pack::types::MediaTier;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    const DICT: &[u8] =
        b"solar water disinfection field manual: clear bottles, sunlight, drinking water. ";
    const MEDIA_REL: &str = "img/diagram.svg";
    const MEDIA_BYTES: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>";
    const MAP_FILENAME: &str = "alps-topo.perg-map";
    const MAP_BYTES: &[u8] = b"PMTiles\x03synthetic-map-archive-bytes-for-verify";

    /// Temporary directory holding `pack.perg`, its companion `pack.media/` directory, and sibling maps.
    struct Fixture {
        dir: PathBuf,
        path: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let dir = std::env::temp_dir().join(format!("pergamon_verify_{name}_{pid}_{seq}"));
            fs::create_dir_all(&dir).expect("create fixture dir");
            let path = dir.join("pack.perg");
            Self { dir, path }
        }

        fn media_root(&self) -> PathBuf {
            self.dir.join("pack.media")
        }

        fn map_path(&self) -> PathBuf {
            self.dir.join(MAP_FILENAME)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn sample_text(seed: u32) -> Vec<u8> {
        format!("Solar water disinfection field notes {seed}. ")
            .repeat(64)
            .into_bytes()
    }

    fn zstd_with_dict(raw: &[u8]) -> Vec<u8> {
        let mut compressor =
            zstd::bulk::Compressor::with_dictionary(3, DICT).expect("dict compressor");
        compressor.compress(raw).expect("compress with dict")
    }

    fn insert_block(
        conn: &Connection,
        block_id: i64,
        dict_id: Option<i64>,
        raw: &[u8],
        data: &[u8],
    ) {
        conn.execute(
            "INSERT INTO solid_blocks (block_id, dict_id, raw_size, blake3, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                block_id,
                dict_id,
                i64::try_from(raw.len()).expect("raw len"),
                blake3::hash(raw).as_bytes().to_vec(),
                data
            ],
        )
        .expect("insert solid block");
    }

    fn insert_blob(
        conn: &Connection,
        blob_id: i64,
        encoding: &str,
        dict_id: Option<i64>,
        raw: &[u8],
        data: &[u8],
    ) {
        conn.execute(
            "INSERT INTO blobs (blob_id, hash, mime_type, encoding, dict_id, raw_size, data) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                blob_id,
                blake3::hash(raw).as_bytes().to_vec(),
                "image/svg+xml",
                encoding,
                dict_id,
                i64::try_from(raw.len()).expect("raw len"),
                data
            ],
        )
        .expect("insert blob");
    }

    fn insert_chunk(conn: &Connection, target: &str, hash_source: &[u8]) {
        conn.execute(
            "INSERT INTO integrity_chunks (target, blake3_hash) VALUES (?1, ?2)",
            params![target, blake3::hash(hash_source).as_bytes().to_vec()],
        )
        .expect("insert integrity chunk");
    }

    fn insert_raw_chunk(conn: &Connection, target: &str, digest: &[u8; 32]) {
        conn.execute(
            "INSERT INTO integrity_chunks (target, blake3_hash) VALUES (?1, ?2)",
            params![target, digest.as_slice()],
        )
        .expect("insert raw integrity chunk");
    }

    /// Builds a minimal valid pack: dict-compressed and plain solid blocks, zstd and raw blobs,
    /// a document, asset path, taxonomy, FTS5 row, media & map companion files, all 7 table:*
    /// digests, integrity chunks, and a correct root hash.
    fn build_valid_pack(fx: &Fixture) {
        let media_path = fx.media_root().join(MEDIA_REL);
        fs::create_dir_all(media_path.parent().expect("media parent")).expect("create media dir");
        fs::write(&media_path, MEDIA_BYTES).expect("write media file");
        fs::write(fx.map_path(), MAP_BYTES).expect("write map file");

        let conn = Connection::open(&fx.path).expect("create pack");
        init_schema(&conn).expect("init_schema");
        conn.execute(
            "INSERT INTO zstd_dicts (dict_id, dict) VALUES (1, ?1)",
            params![DICT],
        )
        .expect("insert dict");

        let block_one = sample_text(1);
        let block_two = sample_text(2);
        let blob_zstd = sample_text(3);
        let blob_raw = sample_text(4);

        insert_block(&conn, 1, Some(1), &block_one, &zstd_with_dict(&block_one));
        insert_block(
            &conn,
            2,
            None,
            &block_two,
            &zstd::bulk::compress(&block_two, 3).expect("compress block"),
        );
        insert_blob(
            &conn,
            1,
            "zstd",
            Some(1),
            &blob_zstd,
            &zstd_with_dict(&blob_zstd),
        );
        insert_blob(&conn, 2, "raw", None, &blob_raw, &blob_raw);

        conn.execute(
            "INSERT INTO documents (
                doc_id, slug, parent_doc_id, doc_type, title, subtitle, author, published_year,
                language, summary, content_format, block_id, block_offset, block_length,
                toc_json, metadata_json, word_count
            ) VALUES (
                1, 'solar-water', NULL, 'article', 'Solar Water Disinfection', NULL, 'Field Guild', 2026,
                'en', 'Disinfection notes', 'html', 1, 0, ?1, NULL, NULL, 12
            )",
            params![i64::try_from(block_one.len()).expect("len")],
        )
        .expect("insert document");
        conn.execute(
            "INSERT INTO asset_paths (path, blob_id) VALUES ('images/diagram.svg', 1)",
            [],
        )
        .expect("insert asset_path");
        conn.execute(
            "INSERT INTO document_taxonomy (doc_id, taxon_slug) VALUES (1, 'agriculture/water')",
            [],
        )
        .expect("insert document_taxonomy");
        conn.execute(
            "INSERT INTO fts_documents (rowid, title, author, body_text, tags)
             VALUES (1, 'Solar Water Disinfection', 'Field Guild', 'Sunlight purifies drinking water.', 'agriculture/water')",
            [],
        )
        .expect("insert fts");
        conn.execute(
            "INSERT INTO fts_documents(fts_documents) VALUES('optimize')",
            [],
        )
        .expect("optimize fts");

        insert_chunk(&conn, "solid_block:1", &block_one);
        insert_chunk(&conn, "solid_block:2", &block_two);
        insert_chunk(&conn, "blob:1", &blob_zstd);
        insert_chunk(&conn, "blob:2", &blob_raw);
        insert_chunk(&conn, &format!("media:{MEDIA_REL}"), MEDIA_BYTES);
        insert_chunk(&conn, &format!("map:{MAP_FILENAME}"), MAP_BYTES);

        PackMeta {
            pack_id: "test-pack".to_owned(),
            title: "Test Pack".to_owned(),
            description: "Verifier fixture".to_owned(),
            source_url: "https://example.org/test".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
            document_count: 1,
            raw_bytes: block_one.len() as u64,
            compressed_bytes: 256,
            root_hash: String::new(),
        }
        .write_to_conn(&conn)
        .expect("write pack_meta");

        for (target, digest) in compute_all_table_digests(&conn).expect("compute table digests") {
            insert_raw_chunk(&conn, target, &digest);
        }

        let root_hash = compute_root_hash(&conn).expect("compute root hash");
        conn.execute(
            "INSERT OR REPLACE INTO pack_meta (key, value) VALUES ('root_hash', ?1)",
            params![root_hash],
        )
        .expect("update root_hash");
    }

    #[test]
    fn valid_pack_passes() {
        let fx = Fixture::new("valid");
        build_valid_pack(&fx);

        let report = verify_pack(&fx.path).expect("verify_pack");
        assert!(report.is_ok(), "unexpected errors: {:?}", report.errors);
        assert_eq!(report.pack_id, "test-pack");
        assert_eq!(report.blocks_checked, 2);
        assert_eq!(report.blobs_checked, 2);
        assert_eq!(report.media_files_checked, 2); // 1 media + 1 map
        assert_eq!(report.root_hash.len(), 64);
    }

    #[test]
    fn corrupted_solid_block_byte_reports_error() {
        let fx = Fixture::new("corrupt_block");
        build_valid_pack(&fx);
        {
            let conn = Connection::open(&fx.path).expect("open pack");
            let mut data: Vec<u8> = conn
                .query_row(
                    "SELECT data FROM solid_blocks WHERE block_id = 1",
                    [],
                    |row| row.get(0),
                )
                .expect("read block");
            let mid = data.len() / 2;
            data[mid] ^= 0xFF;
            conn.execute(
                "UPDATE solid_blocks SET data = ?1 WHERE block_id = 1",
                params![data],
            )
            .expect("corrupt block");
        }

        let report = verify_pack(&fx.path).expect("verify_pack");
        assert!(!report.is_ok());
        assert!(!report.errors.is_empty());
        assert!(report.errors.iter().any(|e| e.contains("solid_block:1")));
    }

    #[test]
    fn corrupted_raw_blob_reports_error() {
        let fx = Fixture::new("corrupt_blob");
        build_valid_pack(&fx);
        {
            let conn = Connection::open(&fx.path).expect("open pack");
            conn.execute(
                "UPDATE blobs SET data = ?1 WHERE blob_id = 2",
                params![b"tampered".as_slice()],
            )
            .expect("corrupt blob");
        }

        let report = verify_pack(&fx.path).expect("verify_pack");
        assert!(!report.is_ok());
        assert!(report.errors.iter().any(|e| e.contains("blob:2")));
    }

    #[test]
    fn root_hash_mismatch_reports_error() {
        let fx = Fixture::new("root_mismatch");
        build_valid_pack(&fx);
        {
            let conn = Connection::open(&fx.path).expect("open pack");
            conn.execute(
                "UPDATE pack_meta SET value = ?1 WHERE key = 'root_hash'",
                params!["00".repeat(32)],
            )
            .expect("corrupt root_hash");
        }

        let report = verify_pack(&fx.path).expect("verify_pack");
        assert_eq!(report.errors.len(), 1, "errors: {:?}", report.errors);
        assert!(report.errors[0].contains("integrity mismatch in root_hash"));
    }

    #[test]
    fn missing_media_file_reports_error() {
        let fx = Fixture::new("missing_media");
        build_valid_pack(&fx);
        fs::remove_file(fx.media_root().join(MEDIA_REL)).expect("remove media");

        let report = verify_pack(&fx.path).expect("verify_pack");
        assert!(!report.is_ok());
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains(&format!("media:{MEDIA_REL}")))
        );
        assert_eq!(report.media_files_checked, 1); // map still checked
    }

    #[test]
    fn corrupted_media_file_reports_error() {
        let fx = Fixture::new("corrupt_media");
        build_valid_pack(&fx);
        fs::write(fx.media_root().join(MEDIA_REL), b"tampered").expect("tamper media");

        let report = verify_pack(&fx.path).expect("verify_pack");
        assert_eq!(report.errors.len(), 1, "errors: {:?}", report.errors);
        assert!(report.errors[0].contains(&format!("integrity mismatch in media:{MEDIA_REL}")));
        assert_eq!(report.media_files_checked, 2);
    }

    #[test]
    fn corrupted_map_file_reports_error() {
        let fx = Fixture::new("corrupt_map");
        build_valid_pack(&fx);
        fs::write(fx.map_path(), b"PMTiles\x03tampered-map").expect("tamper map");

        let report = verify_pack(&fx.path).expect("verify_pack");
        assert_eq!(report.errors.len(), 1, "errors: {:?}", report.errors);
        assert!(report.errors[0].contains(&format!("integrity mismatch in map:{MAP_FILENAME}")));
        assert_eq!(report.media_files_checked, 2);
    }

    #[test]
    fn injected_unreferenced_solid_block_is_caught() {
        let fx = Fixture::new("injected_block");
        build_valid_pack(&fx);
        {
            let conn = Connection::open(&fx.path).expect("open pack");
            let evil = b"injected unverified payload";
            let comp = zstd::bulk::compress(evil, 3).expect("compress evil");
            insert_block(&conn, 99, None, evil, &comp);
        }

        let report = verify_pack(&fx.path).expect("verify_pack");
        assert!(!report.is_ok());
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("solid_block:99") && e.contains("missing integrity_chunks")),
            "errors: {:?}",
            report.errors
        );
    }

    #[test]
    fn tampered_documents_title_and_block_offset_are_caught() {
        let fx = Fixture::new("tampered_doc");
        build_valid_pack(&fx);
        {
            let conn = Connection::open(&fx.path).expect("open pack");
            conn.execute(
                "UPDATE documents SET title = 'Poisoned Title', block_offset = 999999 WHERE doc_id = 1",
                [],
            )
            .expect("tamper document");
        }

        let report = verify_pack(&fx.path).expect("verify_pack");
        assert!(!report.is_ok());
        assert!(
            report.errors.iter().any(|e| e.contains("table:documents")),
            "expected table:documents mismatch, got {:?}",
            report.errors
        );
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("document:1") && e.contains("exceeds solid_block:1")),
            "expected block range bounds error, got {:?}",
            report.errors
        );
    }

    #[test]
    fn tampered_blob_mime_type_asset_paths_and_pack_meta_are_caught() {
        let fx = Fixture::new("tampered_meta_tables");
        build_valid_pack(&fx);
        {
            let conn = Connection::open(&fx.path).expect("open pack");
            conn.execute(
                "UPDATE blobs SET mime_type = 'text/html' WHERE blob_id = 1",
                [],
            )
            .expect("tamper mime_type");
            conn.execute(
                "UPDATE asset_paths SET path = 'evil.html' WHERE blob_id = 1",
                [],
            )
            .expect("tamper asset_paths");
            conn.execute(
                "UPDATE pack_meta SET value = 'Tampered Title' WHERE key = 'title'",
                [],
            )
            .expect("tamper pack_meta");
        }

        let report = verify_pack(&fx.path).expect("verify_pack");
        assert!(!report.is_ok());
        assert!(
            report.errors.iter().any(|e| e.contains("table:blobs_meta")),
            "errors: {:?}",
            report.errors
        );
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("table:asset_paths")),
            "errors: {:?}",
            report.errors
        );
        assert!(
            report.errors.iter().any(|e| e.contains("table:pack_meta")),
            "errors: {:?}",
            report.errors
        );
    }

    #[test]
    fn huge_raw_size_varint_bomb_is_rejected_without_oom_in_verifier_and_reader() {
        let fx = Fixture::new("raw_size_bomb");
        build_valid_pack(&fx);
        let huge_size: i64 = 100 * 1024 * 1024 * 1024; // 100 GiB
        {
            let conn = Connection::open(&fx.path).expect("open pack");
            conn.execute(
                "UPDATE solid_blocks SET raw_size = ?1 WHERE block_id = 1",
                params![huge_size],
            )
            .expect("set huge block raw_size");
            conn.execute(
                "UPDATE blobs SET raw_size = ?1 WHERE blob_id = 1",
                params![huge_size],
            )
            .expect("set huge blob raw_size");
        }

        let report = verify_pack(&fx.path).expect("verify_pack must not OOM");
        assert!(!report.is_ok());
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("solid_block:1") && e.contains("exceeds maximum allowed")),
            "errors: {:?}",
            report.errors
        );
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("blob:1") && e.contains("exceeds maximum allowed")),
            "errors: {:?}",
            report.errors
        );

        let reader = PackReader::open(&fx.path, 1024, 1).expect("open reader");
        let doc = reader.get_document_by_slug("solar-water").expect("get doc");
        let block_err = reader
            .read_document_body(&doc)
            .expect_err("reader must reject huge block raw_size");
        assert!(matches!(block_err, PergamonError::InvalidPack(_)));

        let blob_err = reader
            .get_asset_by_path("images/diagram.svg")
            .expect_err("reader must reject huge blob raw_size");
        assert!(matches!(blob_err, PergamonError::InvalidPack(_)));
    }

    #[test]
    fn lzma2_solid_blocks_verify_and_reject_corruption_zip_bomb_and_unknown_codec() {
        use crate::pack::types::{ContentFormat, DocType, DocumentInput, PackMetaInput};
        use crate::pack::writer::{PackWriter, SolidBlockConfig};
        use lzma_rust2::{XzOptions, XzWriter};
        use std::io::Write;

        let fx = Fixture::new("lzma2_verify");
        let meta = PackMetaInput {
            pack_id: "lzma2-verify".to_owned(),
            title: "LZMA2 Verify".to_owned(),
            description: "Tests LZMA2 block verification".to_owned(),
            source_url: "https://example.org/lzma2".to_owned(),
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
        let mut writer = PackWriter::create(&fx.path, meta, config).expect("create writer");
        let body = b"<article><p>LZMA2 verified archival payload.</p></article>".repeat(8);
        writer.add_document(DocumentInput {
            slug: "lzma2-doc".to_owned(),
            parent_slug: None,
            doc_type: DocType::Article,
            title: "LZMA2 Doc".to_owned(),
            subtitle: None,
            author: None,
            published_year: None,
            language: "en".to_owned(),
            summary: None,
            content_format: ContentFormat::Html,
            body,
            plain_text: "LZMA2 verified archival payload.".to_owned(),
            toc_json: None,
            metadata_json: None,
            word_count: 4,
            taxonomy: vec!["archive".to_owned()],
        });
        writer.finish().expect("finish pack");

        let report = verify_pack(&fx.path).expect("verify valid lzma2 pack");
        assert!(report.is_ok(), "unexpected errors: {:?}", report.errors);

        let (orig_raw_size, orig_xz): (i64, Vec<u8>) = {
            let conn = Connection::open(&fx.path).expect("open db");
            conn.query_row(
                "SELECT raw_size, data FROM solid_blocks WHERE block_id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("read block 1")
        };

        // 1. Corrupt a byte in the XZ payload.
        let mut corrupted = orig_xz.clone();
        let mid = corrupted.len() / 2;
        corrupted[mid] ^= 0xFF;
        {
            let conn = Connection::open(&fx.path).expect("open writable");
            conn.execute(
                "UPDATE solid_blocks SET data = ?1 WHERE block_id = 1",
                params![&corrupted],
            )
            .expect("corrupt block");
        }
        let report = verify_pack(&fx.path).expect("verify corrupted lzma2");
        assert!(!report.is_ok());
        assert!(
            report.errors.iter().any(|e| e.contains("solid_block:1")),
            "errors: {:?}",
            report.errors
        );

        // 2. Replace with an XZ zip bomb (256 KiB of zeros declaring raw_size = 64).
        let mut bomb_writer =
            XzWriter::new(Vec::new(), XzOptions::with_preset(0)).expect("xz writer");
        bomb_writer
            .write_all(&vec![0u8; 256 * 1024])
            .expect("write bomb");
        let bomb_xz = bomb_writer.finish().expect("finish bomb");
        {
            let conn = Connection::open(&fx.path).expect("open writable");
            conn.execute(
                "UPDATE solid_blocks SET raw_size = 64, data = ?1 WHERE block_id = 1",
                params![&bomb_xz],
            )
            .expect("write bomb");
        }
        let report = verify_pack(&fx.path).expect("verify lzma2 zip bomb");
        assert!(!report.is_ok());
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("solid_block:1")
                    && e.contains("expanded beyond declared raw_size")),
            "errors: {:?}",
            report.errors
        );

        // 3. Unknown codec name is reported cleanly.
        {
            let conn = Connection::open(&fx.path).expect("open writable");
            conn.execute(
                "UPDATE solid_blocks SET raw_size = ?1, data = ?2, codec = 'brotli' WHERE block_id = 1",
                params![orig_raw_size, &orig_xz],
            )
            .expect("set unknown codec");
        }
        let report = verify_pack(&fx.path).expect("verify unknown codec");
        assert!(!report.is_ok());
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("solid_block:1") && e.contains("unknown block codec")),
            "errors: {:?}",
            report.errors
        );
    }

    #[test]
    fn media_root_for_handles_perg_and_perg_zdb() {
        assert_eq!(
            media_root_for(Path::new("/packs/wiki.perg")),
            PathBuf::from("/packs/wiki.media")
        );
        assert_eq!(
            media_root_for(Path::new("/packs/wiki.perg.zdb")),
            PathBuf::from("/packs/wiki.media")
        );
        assert_eq!(
            media_root_for(Path::new("/packs/wiki.PERG.ZDB")),
            PathBuf::from("/packs/wiki.media")
        );
    }

    #[test]
    fn oversized_stored_zeroblobs_in_solid_blocks_and_blobs_are_rejected_without_oom() {
        let fx = Fixture::new("oversized_zeroblobs");
        build_valid_pack(&fx);

        let oversized_block = (MAX_STORED_SOLID_BLOCK_BYTES + 1) as i64;
        let oversized_blob = (MAX_STORED_BLOB_BYTES + 1) as i64;
        {
            let conn = Connection::open(&fx.path).expect("open writable");
            conn.execute(
                "UPDATE solid_blocks SET raw_size = 16, data = ZEROBLOB(?1) WHERE block_id = 1",
                params![oversized_block],
            )
            .expect("set oversized solid_block zeroblob");
            conn.execute(
                "UPDATE blobs SET raw_size = 16, data = ZEROBLOB(?1) WHERE blob_id = 1",
                params![oversized_blob],
            )
            .expect("set oversized blob zeroblob");
        }

        let report = verify_pack(&fx.path).expect("verify_pack must not OOM");
        assert!(!report.is_ok());
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("solid_block:1") && e.contains("exceeds maximum allowed")),
            "errors: {:?}",
            report.errors
        );
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("blob:1") && e.contains("exceeds maximum allowed")),
            "errors: {:?}",
            report.errors
        );
    }

    #[test]
    fn verify_pack_succeeds_on_valid_zdb_and_fails_on_corrupted_zdb() {
        use crate::pack::zdb::{DEFAULT_ZDB_CHUNK_SIZE, pack_zdb};

        let fx = Fixture::new("zdb_verify");
        build_valid_pack(&fx);

        let zdb_path = fx.dir.join("pack.perg.zdb");
        pack_zdb(&fx.path, &zdb_path, 3, DEFAULT_ZDB_CHUNK_SIZE).expect("pack_zdb");

        let report = verify_pack(&zdb_path).expect("verify_pack on valid .perg.zdb");
        assert!(report.is_ok(), "unexpected errors: {:?}", report.errors);
        assert_eq!(report.pack_id, "test-pack");
        assert_eq!(report.blocks_checked, 2);
        assert_eq!(report.blobs_checked, 2);
        assert_eq!(report.media_files_checked, 2);
        assert_eq!(report.root_hash.len(), 64);

        // Flip a byte inside the compressed chunk payload (after the 64-byte header).
        let original = fs::read(&zdb_path).expect("read valid zdb");
        let mut flipped_chunk = original.clone();
        flipped_chunk[64 + 8] ^= 0xFF;
        fs::write(&zdb_path, &flipped_chunk).expect("write byte-flipped zdb");

        let err = verify_pack(&zdb_path).expect_err("corrupted ZDB chunk must return Err");
        assert!(
            matches!(
                err,
                PergamonError::Compression(_)
                    | PergamonError::IntegrityMismatch { .. }
                    | PergamonError::InvalidPack(_)
            ),
            "unexpected error variant: {err:?}"
        );

        // Flip a byte in the header raw_blake3 digest (bytes 32..64).
        let mut flipped_hash = original;
        flipped_hash[40] ^= 0x01;
        fs::write(&zdb_path, &flipped_hash).expect("write hash-flipped zdb");

        let hash_err =
            verify_pack(&zdb_path).expect_err("ZDB header raw_blake3 mismatch must return Err");
        assert!(
            matches!(hash_err, PergamonError::IntegrityMismatch { .. }),
            "expected IntegrityMismatch, got {hash_err:?}"
        );
    }

    #[test]
    fn oversized_zstd_dicts_rejected_without_oom_in_loader_and_verify_pack() {
        use crate::pack::types::{MAX_ZSTD_DICT_BYTES, MAX_ZSTD_DICTS_TOTAL_BYTES};

        let fx = Fixture::new("oversized_dicts");
        build_valid_pack(&fx);

        // Single dict exceeding MAX_ZSTD_DICT_BYTES via ZEROBLOB.
        {
            let conn = Connection::open(&fx.path).expect("open rw");
            let too_big = (MAX_ZSTD_DICT_BYTES + 1) as i64;
            conn.execute(
                "INSERT OR REPLACE INTO zstd_dicts (dict_id, dict) VALUES (1, ZEROBLOB(?1))",
                params![too_big],
            )
            .expect("insert oversized dict");
        }

        let err = verify_pack(&fx.path).expect_err("oversized single zstd_dict must fail");
        assert!(matches!(err, PergamonError::InvalidPack(_)), "{err:?}");

        // Multiple dicts each <= MAX_ZSTD_DICT_BYTES whose sum > MAX_ZSTD_DICTS_TOTAL_BYTES.
        let fx2 = Fixture::new("oversized_dicts_total");
        build_valid_pack(&fx2);
        {
            let conn = Connection::open(&fx2.path).expect("open rw");
            let chunk = MAX_ZSTD_DICT_BYTES as i64;
            let count = (MAX_ZSTD_DICTS_TOTAL_BYTES / MAX_ZSTD_DICT_BYTES) + 1;
            for i in 1..=count {
                conn.execute(
                    "INSERT OR REPLACE INTO zstd_dicts (dict_id, dict) VALUES (?1, ZEROBLOB(?2))",
                    params![i as i64, chunk],
                )
                .expect("insert dict chunk");
            }
            let digest_err = compute_table_digest(&conn, "table:zstd_dicts")
                .expect_err("compute_table_digest must reject cumulative oversized dicts");
            assert!(
                matches!(digest_err, PergamonError::InvalidPack(_)),
                "{digest_err:?}"
            );
        }

        let err2 = verify_pack(&fx2.path).expect_err("cumulative oversized zstd_dicts must fail");
        assert!(matches!(err2, PergamonError::InvalidPack(_)), "{err2:?}");
    }

    #[cfg(unix)]
    #[test]
    fn verify_pack_rejects_symlinks_in_companion_media_and_map() {
        let fx = Fixture::new("symlink_reject");
        build_valid_pack(&fx);

        // Replace companion media file with a symlink to a real file.
        let target_file = fx.dir.join("real_target.bin");
        fs::write(&target_file, b"symlink-target").expect("write target");
        let media_file = media_root_for(&fx.path).join(MEDIA_REL);
        fs::remove_file(&media_file).expect("remove original media");
        std::os::unix::fs::symlink(&target_file, &media_file).expect("create media symlink");

        let report = verify_pack(&fx.path).expect("verify_pack returns report");
        assert!(!report.is_ok());
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("refusing to follow symlink")),
            "expected symlink error, got: {:?}",
            report.errors
        );
    }
}

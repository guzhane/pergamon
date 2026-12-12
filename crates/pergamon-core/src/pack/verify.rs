//! BLAKE3 integrity verifier for `.perg` v1 packs (PGM-104).
//!
//! Verification never aborts on the first mismatch: every solid block, blob,
//! integrity chunk, and companion media file is checked, and each failure is
//! recorded as a human-readable string in [`VerifyReport::errors`]. Only
//! structural failures (unreadable file, bad header, malformed `pack_meta`,
//! SQLite errors) are returned as `Err`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Component, Path, PathBuf};

use rusqlite::Connection;

use crate::error::{PergamonError, Result};
use crate::pack::schema;
use crate::pack::types::{BlobEncoding, PackMeta, VerifyReport};

/// SQLite page-cache budget (KiB) used when opening a pack for verification.
const VERIFY_CACHE_KB: usize = 2048;

/// Zstd dictionaries keyed by `zstd_dicts.dict_id`.
type Dicts = HashMap<i64, Vec<u8>>;

/// Stored payload that must decode to `raw_size` bytes before hashing.
enum Payload<'a> {
    Zstd {
        data: &'a [u8],
        dict_id: Option<i64>,
    },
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

/// Verifies every solid block, blob, integrity chunk, companion media file, and the root hash of a `.perg` pack.
///
/// Mismatches are collected into the returned report's `errors`; `Err` is reserved
/// for conditions that prevent verification from running at all.
pub fn verify_pack(path: &Path) -> Result<VerifyReport> {
    let conn = schema::open_readonly(path, VERIFY_CACHE_KB)?;
    let meta = PackMeta::read_from_conn(&conn)?;
    let dicts = load_dicts(&conn)?;

    let mut report = VerifyReport {
        path: path.to_path_buf(),
        pack_id: meta.pack_id.clone(),
        blocks_checked: 0,
        blobs_checked: 0,
        media_files_checked: 0,
        root_hash: String::new(),
        errors: Vec::new(),
    };

    let block_hashes = verify_solid_blocks(&conn, &dicts, &mut report)?;
    let blob_hashes = verify_blobs(&conn, &dicts, &mut report)?;
    verify_integrity_chunks(&conn, path, &block_hashes, &blob_hashes, &mut report)?;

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

fn load_dicts(conn: &Connection) -> Result<Dicts> {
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

/// Checks every `solid_blocks` row and returns each block's stored BLAKE3 hash keyed by `block_id`.
fn verify_solid_blocks(
    conn: &Connection,
    dicts: &Dicts,
    report: &mut VerifyReport,
) -> Result<HashMap<i64, Vec<u8>>> {
    let mut stmt = conn.prepare(
        "SELECT block_id, dict_id, raw_size, blake3, data FROM solid_blocks ORDER BY block_id",
    )?;
    let mut rows = stmt.query([])?;
    let mut stored = HashMap::new();
    while let Some(row) = rows.next()? {
        let block_id: i64 = row.get(0)?;
        let dict_id: Option<i64> = row.get(1)?;
        let raw_size: i64 = row.get(2)?;
        let blake3_hash: Vec<u8> = row.get(3)?;
        let data: Vec<u8> = row.get(4)?;

        let label = format!("solid_block:{block_id}");
        let payload = Payload::Zstd {
            data: &data,
            dict_id,
        };
        if let Some(err) = check_payload(&label, payload, raw_size, &blake3_hash, dicts) {
            report.errors.push(err);
        }
        report.blocks_checked += 1;
        stored.insert(block_id, blake3_hash);
    }
    Ok(stored)
}

/// Checks every `blobs` row and returns each blob's stored BLAKE3 hash keyed by `blob_id`.
fn verify_blobs(
    conn: &Connection,
    dicts: &Dicts,
    report: &mut VerifyReport,
) -> Result<HashMap<i64, Vec<u8>>> {
    let mut stmt = conn.prepare(
        "SELECT blob_id, hash, encoding, dict_id, raw_size, data FROM blobs ORDER BY blob_id",
    )?;
    let mut rows = stmt.query([])?;
    let mut stored = HashMap::new();
    while let Some(row) = rows.next()? {
        let blob_id: i64 = row.get(0)?;
        let hash: Vec<u8> = row.get(1)?;
        let encoding: String = row.get(2)?;
        let dict_id: Option<i64> = row.get(3)?;
        let raw_size: i64 = row.get(4)?;
        let data: Vec<u8> = row.get(5)?;

        let label = format!("blob:{blob_id}");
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
            && let Some(err) = check_payload(&label, payload, raw_size, &hash, dicts)
        {
            report.errors.push(err);
        }
        report.blobs_checked += 1;
        stored.insert(blob_id, hash);
    }
    Ok(stored)
}

/// Checks every `integrity_chunks` row against the verified block/blob hashes or the companion media file.
fn verify_integrity_chunks(
    conn: &Connection,
    path: &Path,
    blocks: &HashMap<i64, Vec<u8>>,
    blobs: &HashMap<i64, Vec<u8>>,
    report: &mut VerifyReport,
) -> Result<()> {
    let media_root = media_root_for(path);
    let mut stmt =
        conn.prepare("SELECT target, blake3_hash FROM integrity_chunks ORDER BY chunk_id")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let target: String = row.get(0)?;
        let expected: Vec<u8> = row.get(1)?;

        if let Some(id) = target.strip_prefix("solid_block:") {
            check_reference(&target, id, blocks, &expected, report);
        } else if let Some(id) = target.strip_prefix("blob:") {
            check_reference(&target, id, blobs, &expected, report);
        } else if let Some(rel) = target.strip_prefix("media:") {
            check_media(&target, &media_root, rel, &expected, report);
        } else {
            report
                .errors
                .push(format!("{target}: unknown integrity target"));
        }
    }
    Ok(())
}

/// Compares an integrity chunk against the stored hash of the row it references.
fn check_reference(
    target: &str,
    id: &str,
    stored: &HashMap<i64, Vec<u8>>,
    expected: &[u8],
    report: &mut VerifyReport,
) {
    let Ok(row_id) = id.parse::<i64>() else {
        report
            .errors
            .push(format!("{target}: invalid row id '{id}'"));
        return;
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
}

/// Streams a companion media file through BLAKE3 and compares it with the integrity chunk.
fn check_media(
    target: &str,
    media_root: &Path,
    rel: &str,
    expected: &[u8],
    report: &mut VerifyReport,
) {
    if !is_safe_relative(rel) {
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

/// Decodes a payload to `raw_size` bytes and compares its BLAKE3 digest with `expected`.
///
/// Returns a description of the first failure, or `None` when the payload verifies.
fn check_payload(
    label: &str,
    payload: Payload<'_>,
    raw_size: i64,
    expected: &[u8],
    dicts: &Dicts,
) -> Option<String> {
    let Ok(expected_len) = usize::try_from(raw_size) else {
        return Some(format!("{label}: invalid raw_size {raw_size}"));
    };

    let raw: Cow<'_, [u8]> = match payload {
        Payload::Raw(data) => Cow::Borrowed(data),
        Payload::Zstd { data, dict_id } => {
            match decompress_zstd(data, dict_id, dicts, expected_len) {
                Ok(decoded) => Cow::Owned(decoded),
                Err(err) => return Some(format!("{label}: {err}")),
            }
        }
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

/// Companion media directory: `<pack_without_ext>.media/`.
fn media_root_for(path: &Path) -> PathBuf {
    let mut root = path.with_extension("").into_os_string();
    root.push(".media");
    PathBuf::from(root)
}

/// Rejects absolute paths, `..`, and empty relative paths so media lookups stay inside the media directory.
fn is_safe_relative(rel: &str) -> bool {
    !rel.is_empty()
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

fn hash_file(path: &Path) -> io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    let mut reader = BufReader::new(File::open(path)?);
    io::copy(&mut reader, &mut hasher)?;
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
    use crate::pack::schema::init_schema;
    use crate::pack::types::MediaTier;
    use rusqlite::params;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    const DICT: &[u8] =
        b"solar water disinfection field manual: clear bottles, sunlight, drinking water. ";
    const MEDIA_REL: &str = "img/diagram.svg";
    const MEDIA_BYTES: &[u8] = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>";

    /// Temporary directory holding `pack.perg` and its companion `pack.media/` directory.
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

    fn insert_chunk(conn: &Connection, chunk_id: i64, target: &str, hash_source: &[u8]) {
        conn.execute(
            "INSERT INTO integrity_chunks (chunk_id, target, blake3_hash) VALUES (?1, ?2, ?3)",
            params![
                chunk_id,
                target,
                blake3::hash(hash_source).as_bytes().to_vec()
            ],
        )
        .expect("insert integrity chunk");
    }

    /// Builds a minimal valid pack: dict-compressed and plain solid blocks, zstd and raw blobs,
    /// a media companion file, integrity chunks, and a correct root hash.
    fn build_valid_pack(fx: &Fixture) {
        let media_path = fx.media_root().join(MEDIA_REL);
        fs::create_dir_all(media_path.parent().expect("media parent")).expect("create media dir");
        fs::write(&media_path, MEDIA_BYTES).expect("write media file");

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

        insert_chunk(&conn, 1, "solid_block:1", &block_one);
        insert_chunk(&conn, 2, "solid_block:2", &block_two);
        insert_chunk(&conn, 3, "blob:1", &blob_zstd);
        insert_chunk(&conn, 4, "blob:2", &blob_raw);
        insert_chunk(&conn, 5, &format!("media:{MEDIA_REL}"), MEDIA_BYTES);

        let root_hash = compute_root_hash(&conn).expect("compute root hash");
        PackMeta {
            pack_id: "test-pack".to_owned(),
            title: "Test Pack".to_owned(),
            description: "Verifier fixture".to_owned(),
            source_url: "https://example.org/test".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
            document_count: 0,
            raw_bytes: 0,
            compressed_bytes: 0,
            root_hash,
        }
        .write_to_conn(&conn)
        .expect("write pack_meta");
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
        assert_eq!(report.media_files_checked, 1);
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
        assert_eq!(report.media_files_checked, 0);
    }

    #[test]
    fn corrupted_media_file_reports_error() {
        let fx = Fixture::new("corrupt_media");
        build_valid_pack(&fx);
        fs::write(fx.media_root().join(MEDIA_REL), b"tampered").expect("tamper media");

        let report = verify_pack(&fx.path).expect("verify_pack");
        assert_eq!(report.errors.len(), 1, "errors: {:?}", report.errors);
        assert!(report.errors[0].contains(&format!("integrity mismatch in media:{MEDIA_REL}")));
        assert_eq!(report.media_files_checked, 1);
    }
}

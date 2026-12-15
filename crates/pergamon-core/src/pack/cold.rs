//! Optional `.perg.cold` ultra-compressed transfer wrapper (PGM-106).
//!
//! Wraps an existing `.perg` archive in a streaming, checksummed, ultra-compressed
//! container with a pluggable codec header (`PERGCOLD1\0`). Unpacking streams in
//! fixed 64 KiB chunks, enforces the declared uncompressed size bound to prevent
//! zip-bomb expansion, and verifies the full BLAKE3 digest before atomically
//! moving the restored `.perg` file into place.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{PergamonError, Result};

/// 10-byte magic prefix identifying `.perg.cold` v1 containers.
const MAGIC: &[u8; 10] = b"PERGCOLD1\0";

/// Byte offset of `original_size` (u64 LE) inside the fixed header.
const HEADER_SIZE_OFFSET: u64 = 12;

/// Total fixed header length in bytes:
/// `magic(10) + codec_id(1) + reserved(1) + original_size(8) + original_blake3(32)`.
const HEADER_LEN: usize = 52;

/// Streaming buffer size (64 KiB) for bounded-memory pack and unpack operations.
const CHUNK_SIZE: usize = 64 * 1024;

/// Zstd compression level for [`ColdCodec::ZstdMax`].
const COLD_ZSTD_LEVEL: i32 = 22;

/// Zstd long-distance matching window log (2^25 = 32 MiB) for [`ColdCodec::ZstdMax`].
const COLD_ZSTD_WINDOW_LOG: u32 = 25;

/// Reserved codec ID for future LZMA2 support.
const CODEC_ID_LZMA2: u8 = 2;

/// Reserved codec ID for future neural compression support.
const CODEC_ID_NEURAL: u8 = 3;

/// Process-local counter used to generate unique sibling temp file names.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Compression codec stored in the `.perg.cold` header.
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ColdCodec {
    /// Zstandard level 22 with long-distance matching and frame checksums.
    ZstdMax = 1,
}

impl ColdCodec {
    /// Returns the wire-format codec identifier byte.
    #[must_use]
    pub const fn id(self) -> u8 {
        self as u8
    }

    /// Parses a wire-format codec identifier byte into a supported [`ColdCodec`].
    pub fn from_id(id: u8) -> Result<Self> {
        match id {
            1 => Ok(Self::ZstdMax),
            CODEC_ID_LZMA2 => Err(PergamonError::UnsupportedVersion(
                "unsupported .perg.cold codec_id 2 (LZMA2 is reserved for a future version)"
                    .to_owned(),
            )),
            CODEC_ID_NEURAL => Err(PergamonError::UnsupportedVersion(
                "unsupported .perg.cold codec_id 3 (Neural codec is reserved for a future version)"
                    .to_owned(),
            )),
            other => Err(PergamonError::UnsupportedVersion(format!(
                "unsupported .perg.cold codec_id {other}"
            ))),
        }
    }
}

/// Summary returned by [`pack_cold`] and [`unpack_cold`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColdPackReport {
    pub codec: ColdCodec,
    pub raw_bytes: u64,
    pub cold_bytes: u64,
    pub blake3_hex: String,
}

/// RAII guard that deletes a temporary file unless explicitly disarmed after atomic rename.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> &Path {
        self.path.as_deref().expect("temp file guard still armed")
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Creates a unique temporary file in the same directory as `target` for atomic replacement.
fn create_sibling_temp(target: &Path) -> Result<(File, TempFileGuard)> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();

    loop {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(".perg_cold_tmp_{pid}_{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((file, TempFileGuard::new(temp_path))),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
}

/// Compresses `input_perg` into an ultra-compressed `.perg.cold` transfer file at `output_cold`.
///
/// Streams the input in 64 KiB chunks through both a BLAKE3 hasher and the selected
/// codec encoder, writes to a sibling temporary file, patches the final size and
/// BLAKE3 digest into the header, calls `sync_all`, and atomically renames into place.
pub fn pack_cold(
    input_perg: &Path,
    output_cold: &Path,
    codec: ColdCodec,
) -> Result<ColdPackReport> {
    let input_file = File::open(input_perg)?;
    let mut reader = BufReader::with_capacity(CHUNK_SIZE, input_file);

    let (mut temp_file, mut guard) = create_sibling_temp(output_cold)?;

    let mut header = [0u8; HEADER_LEN];
    header[..MAGIC.len()].copy_from_slice(MAGIC);
    header[10] = codec.id();
    header[11] = 0;
    temp_file.write_all(&header)?;

    let mut hasher = blake3::Hasher::new();
    let mut raw_bytes: u64 = 0;
    let mut buf = vec![0u8; CHUNK_SIZE];

    let mut temp_file = match codec {
        ColdCodec::ZstdMax => {
            let mut encoder = zstd::Encoder::new(temp_file, COLD_ZSTD_LEVEL)
                .map_err(|err| PergamonError::Compression(err.to_string()))?;
            encoder
                .include_checksum(true)
                .map_err(|err| PergamonError::Compression(err.to_string()))?;
            encoder
                .long_distance_matching(true)
                .map_err(|err| PergamonError::Compression(err.to_string()))?;
            encoder
                .window_log(COLD_ZSTD_WINDOW_LOG)
                .map_err(|err| PergamonError::Compression(err.to_string()))?;

            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                encoder
                    .write_all(&buf[..n])
                    .map_err(|err| PergamonError::Compression(err.to_string()))?;
                raw_bytes += n as u64;
            }

            encoder
                .finish()
                .map_err(|err| PergamonError::Compression(err.to_string()))?
        }
    };

    let cold_bytes = temp_file.stream_position()?;
    let digest = hasher.finalize();

    temp_file.seek(SeekFrom::Start(HEADER_SIZE_OFFSET))?;
    temp_file.write_all(&raw_bytes.to_le_bytes())?;
    temp_file.write_all(digest.as_bytes())?;
    temp_file.sync_all()?;
    drop(temp_file);

    fs::rename(guard.path(), output_cold)?;
    guard.disarm();

    Ok(ColdPackReport {
        codec,
        raw_bytes,
        cold_bytes,
        blake3_hex: digest.to_hex().to_string(),
    })
}

/// Maximum uncompressed `.perg` size permitted when unpacking a `.perg.cold` file (16 GiB).
pub const MAX_COLD_UNCOMPRESSED_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// Decompresses a `.perg.cold` transfer file back to a byte-identical `.perg` pack at `output_perg`.
///
/// Validates the `PERGCOLD1\0` header and codec, enforces [`MAX_COLD_UNCOMPRESSED_BYTES`],
/// streams decompressed output in 64 KiB chunks bounded strictly to `original_size`, and
/// verifies both exact byte count and the full BLAKE3 digest before atomically moving the
/// output file into place.
pub fn unpack_cold(input_cold: &Path, output_perg: &Path) -> Result<ColdPackReport> {
    unpack_cold_with_max_bytes(input_cold, output_perg, MAX_COLD_UNCOMPRESSED_BYTES)
}

/// Decompresses a `.perg.cold` transfer file back to a byte-identical `.perg` pack at `output_perg`,
/// rejecting headers whose declared `original_size` exceeds `max_bytes` before decompressing.
pub fn unpack_cold_with_max_bytes(
    input_cold: &Path,
    output_perg: &Path,
    max_bytes: u64,
) -> Result<ColdPackReport> {
    let input_file = File::open(input_cold)?;
    let cold_bytes = input_file.metadata()?.len();
    let mut reader = BufReader::with_capacity(CHUNK_SIZE, input_file);

    let mut header = [0u8; HEADER_LEN];
    reader.read_exact(&mut header).map_err(|err| {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            PergamonError::InvalidPack(format!(
                "truncated .perg.cold header: expected {HEADER_LEN} bytes"
            ))
        } else {
            PergamonError::Io(err)
        }
    })?;

    if &header[..MAGIC.len()] != MAGIC {
        return Err(PergamonError::InvalidPack(
            "invalid .perg.cold magic header: expected PERGCOLD1".to_owned(),
        ));
    }

    let codec = ColdCodec::from_id(header[10])?;
    if header[11] != 0 {
        return Err(PergamonError::InvalidPack(format!(
            "invalid .perg.cold reserved header byte: expected 0, got {}",
            header[11]
        )));
    }

    let original_size = u64::from_le_bytes(
        header[12..20]
            .try_into()
            .expect("8-byte slice converts to [u8; 8]"),
    );
    if original_size > max_bytes {
        return Err(PergamonError::InvalidPack(format!(
            ".perg.cold declared original_size ({original_size} bytes) exceeds maximum allowed {max_bytes} bytes"
        )));
    }
    let expected_blake3: [u8; 32] = header[20..52]
        .try_into()
        .expect("32-byte slice converts to [u8; 32]");

    let (temp_file, mut guard) = create_sibling_temp(output_perg)?;
    let mut writer = BufWriter::with_capacity(CHUNK_SIZE, temp_file);
    let mut hasher = blake3::Hasher::new();
    let mut bytes_written: u64 = 0;
    let mut buf = vec![0u8; CHUNK_SIZE];

    match codec {
        ColdCodec::ZstdMax => {
            let mut decoder = zstd::Decoder::with_buffer(reader)
                .map_err(|err| PergamonError::Compression(err.to_string()))?;
            decoder
                .window_log_max(COLD_ZSTD_WINDOW_LOG)
                .map_err(|err| PergamonError::Compression(err.to_string()))?;

            loop {
                let remaining = original_size - bytes_written;
                if remaining == 0 {
                    let mut extra = [0u8; 1];
                    let extra_read = decoder
                        .read(&mut extra)
                        .map_err(|err| PergamonError::Compression(err.to_string()))?;
                    if extra_read > 0 {
                        return Err(PergamonError::IntegrityMismatch {
                            target: "cold unpack size".to_owned(),
                            expected: original_size.to_string(),
                            actual: format!(">{original_size}"),
                        });
                    }
                    break;
                }

                let to_read = usize::try_from(remaining)
                    .unwrap_or(CHUNK_SIZE)
                    .min(CHUNK_SIZE);
                let n = decoder
                    .read(&mut buf[..to_read])
                    .map_err(|err| PergamonError::Compression(err.to_string()))?;
                if n == 0 {
                    break;
                }

                hasher.update(&buf[..n]);
                writer.write_all(&buf[..n])?;
                bytes_written += n as u64;
            }
        }
    }

    if bytes_written != original_size {
        return Err(PergamonError::IntegrityMismatch {
            target: "cold unpack size".to_owned(),
            expected: original_size.to_string(),
            actual: bytes_written.to_string(),
        });
    }

    let actual_digest = hasher.finalize();
    if actual_digest.as_bytes() != &expected_blake3 {
        let expected_hex = blake3::Hash::from_bytes(expected_blake3)
            .to_hex()
            .to_string();
        return Err(PergamonError::IntegrityMismatch {
            target: "cold unpack blake3".to_owned(),
            expected: expected_hex,
            actual: actual_digest.to_hex().to_string(),
        });
    }

    let temp_file = writer
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    temp_file.sync_all()?;
    drop(temp_file);

    fs::rename(guard.path(), output_perg)?;
    guard.disarm();

    Ok(ColdPackReport {
        codec,
        raw_bytes: original_size,
        cold_bytes,
        blake3_hex: actual_digest.to_hex().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::types::{
        BlobEncoding, ContentFormat, DocType, DocumentInput, MediaTier, PackMetaInput,
    };
    use crate::pack::verify::verify_pack;
    use crate::pack::writer::{PackWriter, SolidBlockConfig};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(name: &str) -> Self {
            let seq = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("pergamon_cold_{name}_{pid}_{seq}"));
            fs::create_dir_all(&path).expect("create test dir");
            Self { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn build_synthetic_perg(path: &Path) {
        let meta = PackMetaInput {
            pack_id: "cold-test-pack".to_owned(),
            title: "Cold Transfer Test Pack".to_owned(),
            description: "Synthetic pack for .perg.cold round-trip verification".to_owned(),
            source_url: "https://example.org/cold-test".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Diagrams,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };

        let mut writer = PackWriter::create(
            path,
            meta,
            SolidBlockConfig {
                target_block_bytes: 16 * 1024,
                compression_level: 3,
                train_dict: false,
                dict_max_bytes: 0,
                ..SolidBlockConfig::default()
            },
        )
        .expect("create pack writer");

        for i in 0..24 {
            let body = format!(
                "# Chapter {i}: Water Purification\n\n\
                 Boiling water for at least one minute at sea level inactivates pathogens. \
                 Solar disinfection uses clear PET bottles exposed to direct sunlight.\n"
            )
            .repeat(12);

            let word_count = body.split_whitespace().count() as u64;
            writer.add_document(DocumentInput {
                slug: format!("water/chapter-{i:02}"),
                parent_slug: None,
                doc_type: DocType::Article,
                title: format!("Water Purification Chapter {i}"),
                subtitle: None,
                author: Some("Pergamon Test".to_owned()),
                published_year: Some(2026),
                language: "en".to_owned(),
                summary: Some(format!("Field manual chapter {i}")),
                content_format: ContentFormat::Markdown,
                plain_text: body.clone(),
                body: body.into_bytes(),
                toc_json: None,
                metadata_json: None,
                word_count,
                taxonomy: vec!["survival/water".to_owned()],
            });
        }

        writer
            .add_blob(
                "image/svg+xml",
                BlobEncoding::Zstd,
                b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 100 100\"><circle cx=\"50\" cy=\"50\" r=\"40\"/></svg>",
            )
            .expect("add blob");

        writer.finish().expect("finish pack");
    }

    #[test]
    fn round_trip_pack_cold_and_unpack_cold_preserves_bytes_and_verifies() {
        let dir = TestDir::new("round_trip");
        let original_perg = dir.join("sample.perg");
        let cold_path = dir.join("sample.perg.cold");
        let restored_perg = dir.join("restored.perg");

        build_synthetic_perg(&original_perg);
        let original_bytes = fs::read(&original_perg).expect("read original .perg");
        let expected_hex = blake3::hash(&original_bytes).to_hex().to_string();

        let pack_report =
            pack_cold(&original_perg, &cold_path, ColdCodec::ZstdMax).expect("pack_cold");
        assert_eq!(pack_report.codec, ColdCodec::ZstdMax);
        assert_eq!(pack_report.raw_bytes, original_bytes.len() as u64);
        assert_eq!(
            pack_report.cold_bytes,
            fs::metadata(&cold_path).expect("cold metadata").len()
        );
        assert_eq!(pack_report.blake3_hex, expected_hex);

        let unpack_report = unpack_cold(&cold_path, &restored_perg).expect("unpack_cold");
        assert_eq!(unpack_report, pack_report);

        let restored_bytes = fs::read(&restored_perg).expect("read restored .perg");
        assert_eq!(restored_bytes, original_bytes);
        assert_eq!(
            blake3::hash(&restored_bytes).to_hex().to_string(),
            expected_hex
        );

        let verify_report = verify_pack(&restored_perg).expect("verify restored .perg");
        assert!(
            verify_report.errors.is_empty(),
            "unexpected verify errors: {:?}",
            verify_report.errors
        );
        assert!(verify_report.blocks_checked > 0);
        assert!(verify_report.blobs_checked > 0);
    }

    #[test]
    fn flipped_byte_in_cold_file_fails_without_writing_output() {
        let dir = TestDir::new("flipped_byte");
        let original_perg = dir.join("sample.perg");
        let cold_path = dir.join("sample.perg.cold");

        build_synthetic_perg(&original_perg);
        pack_cold(&original_perg, &cold_path, ColdCodec::ZstdMax).expect("pack_cold");

        let clean_cold = fs::read(&cold_path).expect("read .perg.cold");
        assert!(clean_cold.len() > HEADER_LEN + 8);

        // Flip a byte in the compressed payload.
        let mut corrupt_payload = clean_cold.clone();
        let payload_idx = HEADER_LEN + (corrupt_payload.len() - HEADER_LEN) / 2;
        corrupt_payload[payload_idx] ^= 0xFF;
        let corrupt_payload_path = dir.join("corrupt_payload.perg.cold");
        fs::write(&corrupt_payload_path, &corrupt_payload).expect("write corrupt payload");

        let out_payload = dir.join("out_payload.perg");
        let err = unpack_cold(&corrupt_payload_path, &out_payload)
            .expect_err("corrupt payload must fail");
        assert!(
            matches!(
                err,
                PergamonError::Compression(_) | PergamonError::IntegrityMismatch { .. }
            ),
            "unexpected error variant: {err:?}"
        );
        assert!(
            !out_payload.exists(),
            "corrupt unpack must not leave output file behind"
        );

        // Flip a byte in the stored BLAKE3 digest in the header.
        let mut corrupt_hash = clean_cold;
        corrupt_hash[20] ^= 0x01;
        let corrupt_hash_path = dir.join("corrupt_hash.perg.cold");
        fs::write(&corrupt_hash_path, &corrupt_hash).expect("write corrupt hash");

        let out_hash = dir.join("out_hash.perg");
        let err = unpack_cold(&corrupt_hash_path, &out_hash).expect_err("corrupt hash must fail");
        assert!(
            matches!(err, PergamonError::IntegrityMismatch { .. }),
            "expected IntegrityMismatch, got: {err:?}"
        );
        assert!(
            !out_hash.exists(),
            "hash mismatch must not leave output file behind"
        );
    }

    #[test]
    fn unsupported_codec_id_returns_descriptive_error() {
        let dir = TestDir::new("bad_codec");
        let bad_cold = dir.join("bad_codec.perg.cold");
        let out_perg = dir.join("out.perg");

        let mut header = [0u8; HEADER_LEN];
        header[..MAGIC.len()].copy_from_slice(MAGIC);
        header[10] = 99;
        fs::write(&bad_cold, header).expect("write bad codec header");

        let err = unpack_cold(&bad_cold, &out_perg).expect_err("codec 99 must fail");
        assert!(
            matches!(err, PergamonError::UnsupportedVersion(_)),
            "expected UnsupportedVersion, got: {err:?}"
        );
        assert!(
            err.to_string().contains("99"),
            "error message should mention codec id 99: {err}"
        );
        assert!(!out_perg.exists());
    }

    #[test]
    fn zip_bomb_expansion_past_declared_size_is_rejected() {
        let dir = TestDir::new("zip_bomb");
        let original_perg = dir.join("sample.perg");
        let cold_path = dir.join("sample.perg.cold");
        let out_perg = dir.join("out.perg");

        build_synthetic_perg(&original_perg);
        pack_cold(&original_perg, &cold_path, ColdCodec::ZstdMax).expect("pack_cold");

        let mut tampered = fs::read(&cold_path).expect("read .perg.cold");
        // Shrink declared original_size to 16 bytes while payload still decompresses to full .perg.
        tampered[12..20].copy_from_slice(&16u64.to_le_bytes());
        let tampered_path = dir.join("tampered_size.perg.cold");
        fs::write(&tampered_path, tampered).expect("write tampered .perg.cold");

        let err = unpack_cold(&tampered_path, &out_perg)
            .expect_err("decompression past original_size must fail");
        assert!(
            matches!(err, PergamonError::IntegrityMismatch { .. }),
            "expected IntegrityMismatch, got: {err:?}"
        );
        assert!(!out_perg.exists());
    }

    #[test]
    fn oversized_declared_original_size_is_rejected_before_decompressing() {
        let dir = TestDir::new("oversized_header");
        let cold_path = dir.join("oversized.perg.cold");
        let out_perg = dir.join("out.perg");

        let mut header = [0u8; HEADER_LEN];
        header[..MAGIC.len()].copy_from_slice(MAGIC);
        header[10] = ColdCodec::ZstdMax.id();
        header[11] = 0;
        header[12..20].copy_from_slice(&(MAX_COLD_UNCOMPRESSED_BYTES + 1).to_le_bytes());
        fs::write(&cold_path, header).expect("write oversized header");

        let err = unpack_cold(&cold_path, &out_perg)
            .expect_err("declared original_size > MAX_COLD_UNCOMPRESSED_BYTES must fail");
        assert!(
            matches!(err, PergamonError::InvalidPack(_)),
            "expected InvalidPack, got: {err:?}"
        );
        assert!(!out_perg.exists());

        // Custom smaller cap via unpack_cold_with_max_bytes also rejects before decompressing.
        let err_custom = unpack_cold_with_max_bytes(&cold_path, &out_perg, 1024)
            .expect_err("custom max_bytes must reject");
        assert!(matches!(err_custom, PergamonError::InvalidPack(_)));
        assert!(!out_perg.exists());
    }
}

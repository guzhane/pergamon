//! Signed pack catalog publisher and BitTorrent/WebSeed `.torrent` generator (PGM-604).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use argon2::password_hash::rand_core::OsRng;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::error::{PergamonError, Result};
use crate::models::{GGUF_HEADER_LEN, ModelManifest, parse_gguf_header};
use crate::pack::reader::PackReader;

/// Fixed byte length of a PMTiles v3 archive header.
const PMTILES_V3_HEADER_LEN: usize = 127;

/// 8-byte magic prefix identifying a PMTiles v3 archive (`"PMTiles\x03"`).
const PMTILES_V3_MAGIC: &[u8; 8] = b"PMTiles\x03";

/// Maximum piece count targeted when auto-scaling BitTorrent piece lengths.
const MAX_AUTO_TORRENT_PIECES: u64 = 32_768;

/// File size threshold (8 GiB) above which BitTorrent piece lengths auto-scale.
const AUTO_SCALE_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Current signed catalog schema version.
pub const CATALOG_VERSION: u32 = 1;

/// Default BitTorrent piece length (256 KiB).
pub const DEFAULT_PIECE_LENGTH: u32 = 256 * 1024;

/// Minimum allowed BitTorrent piece length (16 KiB).
pub const MIN_PIECE_LENGTH: u32 = 16 * 1024;

/// Maximum allowed BitTorrent piece length (16 MiB).
pub const MAX_PIECE_LENGTH: u32 = 16 * 1024 * 1024;

/// Streaming buffer size (64 KiB) used for BLAKE3 and SHA-1 hashing.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// SQLite page-cache budget (KiB) used when inspecting `.perg` metadata.
const PUBLISH_SQLITE_CACHE_KB: usize = 2048;

/// Domain separation prefix prepended to the canonical catalog signing payload.
const CATALOG_SIGNING_DOMAIN: &[u8] = b"pergamon-catalog-v1\n";

/// Process-local monotonic counter for unique sibling temp filenames during atomic writes.
static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Hex-encoded Ed25519 signing and verifying keypair.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeypairHex {
    pub signing_key_hex: String,
    pub verifying_key_hex: String,
}

impl fmt::Debug for KeypairHex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeypairHex")
            .field("signing_key_hex", &"[REDACTED]")
            .field("verifying_key_hex", &self.verifying_key_hex)
            .finish()
    }
}

/// Generates a fresh Ed25519 signing keypair using the OS CSPRNG.
#[must_use]
pub fn generate_signing_keypair() -> KeypairHex {
    let signing_key = SigningKey::generate(&mut OsRng);
    let verifying_key = signing_key.verifying_key();
    KeypairHex {
        signing_key_hex: encode_hex(&signing_key.to_bytes()),
        verifying_key_hex: encode_hex(&verifying_key.to_bytes()),
    }
}

/// Decodes a 64-character hex string into an Ed25519 [`SigningKey`].
pub fn signing_key_from_hex(hex: &str) -> Result<SigningKey> {
    let bytes: [u8; 32] = decode_hex_array(hex, "Ed25519 signing key")?;
    Ok(SigningKey::from_bytes(&bytes))
}

/// Decodes a 64-character hex string into an Ed25519 [`VerifyingKey`].
pub fn verifying_key_from_hex(hex: &str) -> Result<VerifyingKey> {
    let bytes: [u8; 32] = decode_hex_array(hex, "Ed25519 verifying key")?;
    VerifyingKey::from_bytes(&bytes)
        .map_err(|err| PergamonError::InvalidPack(format!("invalid Ed25519 verifying key: {err}")))
}

/// Single downloadable artifact entry inside a Pergamon `catalog.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogEntry {
    pub id: String,
    pub kind: String,
    pub filename: String,
    pub title: String,
    pub description: String,
    pub license: String,
    pub language: String,
    pub media_tier: String,
    pub source_url: String,
    pub document_count: u64,
    pub size_bytes: u64,
    pub blake3: String,
    pub root_hash: String,
    #[serde(default)]
    pub urls: Vec<String>,
    pub torrent: Option<String>,
    pub magnet: Option<String>,
}

/// Unsigned Pergamon catalog payload ready to be signed with an Ed25519 key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsignedCatalog {
    pub catalog_version: u32,
    pub published_at: String,
    #[serde(default)]
    pub entries: Vec<CatalogEntry>,
}

/// Ed25519-signed Pergamon `catalog.toml` manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedCatalog {
    pub catalog_version: u32,
    pub published_at: String,
    pub public_key: String,
    pub signature: String,
    #[serde(default)]
    pub entries: Vec<CatalogEntry>,
}

impl SignedCatalog {
    /// Serializes this signed catalog to pretty-printed TOML.
    pub fn to_toml_pretty(&self) -> Result<String> {
        toml::to_string_pretty(self).map_err(|err| {
            PergamonError::InvalidPack(format!("failed to serialize catalog: {err}"))
        })
    }

    /// Parses a [`SignedCatalog`] from TOML text.
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        toml::from_str(raw)
            .map_err(|err| PergamonError::InvalidPack(format!("failed to parse catalog: {err}")))
    }
}

fn canonical_catalog_payload(
    catalog_version: u32,
    published_at: &str,
    public_key: &str,
    entries: &[CatalogEntry],
) -> Result<Vec<u8>> {
    let mut bencode_entries = Vec::with_capacity(entries.len());
    for entry in entries {
        let doc_count = i64::try_from(entry.document_count).map_err(|_| {
            PergamonError::InvalidPack(format!(
                "document_count overflow for catalog entry '{}'",
                entry.id
            ))
        })?;
        let size_bytes = i64::try_from(entry.size_bytes).map_err(|_| {
            PergamonError::InvalidPack(format!(
                "size_bytes overflow for catalog entry '{}'",
                entry.id
            ))
        })?;

        let mut map = BTreeMap::new();
        map.insert(
            b"id".to_vec(),
            BencodeValue::Bytes(entry.id.as_bytes().to_vec()),
        );
        map.insert(
            b"kind".to_vec(),
            BencodeValue::Bytes(entry.kind.as_bytes().to_vec()),
        );
        map.insert(
            b"filename".to_vec(),
            BencodeValue::Bytes(entry.filename.as_bytes().to_vec()),
        );
        map.insert(
            b"title".to_vec(),
            BencodeValue::Bytes(entry.title.as_bytes().to_vec()),
        );
        map.insert(
            b"description".to_vec(),
            BencodeValue::Bytes(entry.description.as_bytes().to_vec()),
        );
        map.insert(
            b"license".to_vec(),
            BencodeValue::Bytes(entry.license.as_bytes().to_vec()),
        );
        map.insert(
            b"language".to_vec(),
            BencodeValue::Bytes(entry.language.as_bytes().to_vec()),
        );
        map.insert(
            b"media_tier".to_vec(),
            BencodeValue::Bytes(entry.media_tier.as_bytes().to_vec()),
        );
        map.insert(
            b"source_url".to_vec(),
            BencodeValue::Bytes(entry.source_url.as_bytes().to_vec()),
        );
        map.insert(b"document_count".to_vec(), BencodeValue::Int(doc_count));
        map.insert(b"size_bytes".to_vec(), BencodeValue::Int(size_bytes));
        map.insert(
            b"blake3".to_vec(),
            BencodeValue::Bytes(entry.blake3.as_bytes().to_vec()),
        );
        map.insert(
            b"root_hash".to_vec(),
            BencodeValue::Bytes(entry.root_hash.as_bytes().to_vec()),
        );
        map.insert(
            b"urls".to_vec(),
            BencodeValue::List(
                entry
                    .urls
                    .iter()
                    .map(|u| BencodeValue::Bytes(u.as_bytes().to_vec()))
                    .collect(),
            ),
        );
        if let Some(ref torrent) = entry.torrent {
            map.insert(
                b"torrent".to_vec(),
                BencodeValue::Bytes(torrent.as_bytes().to_vec()),
            );
        }
        if let Some(ref magnet) = entry.magnet {
            map.insert(
                b"magnet".to_vec(),
                BencodeValue::Bytes(magnet.as_bytes().to_vec()),
            );
        }
        bencode_entries.push(BencodeValue::Dict(map));
    }

    let mut root = BTreeMap::new();
    root.insert(
        b"catalog_version".to_vec(),
        BencodeValue::Int(i64::from(catalog_version)),
    );
    root.insert(
        b"published_at".to_vec(),
        BencodeValue::Bytes(published_at.as_bytes().to_vec()),
    );
    root.insert(
        b"public_key".to_vec(),
        BencodeValue::Bytes(public_key.as_bytes().to_vec()),
    );
    root.insert(b"entries".to_vec(), BencodeValue::List(bencode_entries));

    let body = bencode_encode(&BencodeValue::Dict(root));
    let mut payload = Vec::with_capacity(CATALOG_SIGNING_DOMAIN.len() + body.len());
    payload.extend_from_slice(CATALOG_SIGNING_DOMAIN);
    payload.extend_from_slice(&body);
    Ok(payload)
}

/// Signs an [`UnsignedCatalog`] with `signing_key`, returning a [`SignedCatalog`].
pub fn sign_catalog(unsigned: &UnsignedCatalog, signing_key: &SigningKey) -> Result<SignedCatalog> {
    if unsigned.catalog_version != CATALOG_VERSION {
        return Err(PergamonError::UnsupportedVersion(format!(
            "unsupported catalog_version {} (expected {CATALOG_VERSION})",
            unsigned.catalog_version
        )));
    }

    let public_key = encode_hex(&signing_key.verifying_key().to_bytes());
    let payload = canonical_catalog_payload(
        unsigned.catalog_version,
        &unsigned.published_at,
        &public_key,
        &unsigned.entries,
    )?;
    let signature = signing_key.sign(&payload);

    Ok(SignedCatalog {
        catalog_version: unsigned.catalog_version,
        published_at: unsigned.published_at.clone(),
        public_key,
        signature: encode_hex(&signature.to_bytes()),
        entries: unsigned.entries.clone(),
    })
}

/// Verifies that `catalog.public_key` matches `expected_public_key_hex` and that
/// `catalog.signature` is a valid Ed25519 signature over the canonical catalog payload.
pub fn verify_catalog(catalog: &SignedCatalog, expected_public_key_hex: &str) -> Result<()> {
    if catalog.catalog_version != CATALOG_VERSION {
        return Err(PergamonError::UnsupportedVersion(format!(
            "unsupported catalog_version {} (expected {CATALOG_VERSION})",
            catalog.catalog_version
        )));
    }

    let expected_vk = verifying_key_from_hex(expected_public_key_hex)?;
    let catalog_vk = verifying_key_from_hex(&catalog.public_key)?;
    if catalog_vk.to_bytes() != expected_vk.to_bytes() {
        return Err(PergamonError::IntegrityMismatch {
            target: "catalog.public_key".to_owned(),
            expected: encode_hex(&expected_vk.to_bytes()),
            actual: encode_hex(&catalog_vk.to_bytes()),
        });
    }

    let sig_bytes: [u8; 64] = decode_hex_array(&catalog.signature, "Ed25519 catalog signature")?;
    let signature = Signature::from_bytes(&sig_bytes);

    let payload = canonical_catalog_payload(
        catalog.catalog_version,
        &catalog.published_at,
        &catalog.public_key,
        &catalog.entries,
    )?;

    expected_vk
        .verify_strict(&payload, &signature)
        .map_err(|_| PergamonError::IntegrityMismatch {
            target: "catalog.signature".to_owned(),
            expected: "valid Ed25519 signature".to_owned(),
            actual: catalog.signature.clone(),
        })
}

/// Pure-Rust incremental RFC 3174 SHA-1 hasher (used for BEP 3 piece hashes and info_hash).
#[derive(Clone, Debug)]
struct Sha1Hasher {
    state: [u32; 5],
    total_bytes: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Sha1Hasher {
    const fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xEFCD_AB89,
                0x98BA_DCFE,
                0x1032_5476,
                0xC3D2_E1F0,
            ],
            total_bytes: 0,
            buf: [0u8; 64],
            buf_len: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(input.len() as u64);

        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(input.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&input[..take]);
            self.buf_len += take;
            input = &input[take..];

            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }

        while input.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&input[..64]);
            self.compress(&block);
            input = &input[64..];
        }

        if !input.is_empty() {
            self.buf[..input.len()].copy_from_slice(input);
            self.buf_len = input.len();
        }
    }

    fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.update(&[0x80]);

        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }

        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 20];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for t in 16..80 {
            w[t] = (w[t - 3] ^ w[t - 8] ^ w[t - 14] ^ w[t - 16]).rotate_left(1);
        }

        let [mut a, mut b, mut c, mut d, mut e] = self.state;
        for (t, &wt) in w.iter().enumerate() {
            let (f, k) = match t {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wt);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
    }
}

/// Computes the RFC 3174 SHA-1 digest of `data`.
#[must_use]
pub fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut hasher = Sha1Hasher::new();
    hasher.update(data);
    hasher.finalize()
}

/// BEP 3 Bencode value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BencodeValue {
    Bytes(Vec<u8>),
    Int(i64),
    List(Vec<BencodeValue>),
    Dict(BTreeMap<Vec<u8>, BencodeValue>),
}

impl BencodeValue {
    /// Encodes this value into canonical BEP 3 Bencode bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        encode_bencode_into(self, &mut out);
        out
    }
}

/// Encodes a [`BencodeValue`] into canonical BEP 3 Bencode bytes.
#[must_use]
pub fn bencode_encode(value: &BencodeValue) -> Vec<u8> {
    value.encode()
}

fn encode_bencode_into(value: &BencodeValue, out: &mut Vec<u8>) {
    match value {
        BencodeValue::Bytes(bytes) => {
            out.extend_from_slice(bytes.len().to_string().as_bytes());
            out.push(b':');
            out.extend_from_slice(bytes);
        }
        BencodeValue::Int(num) => {
            out.push(b'i');
            out.extend_from_slice(num.to_string().as_bytes());
            out.push(b'e');
        }
        BencodeValue::List(items) => {
            out.push(b'l');
            for item in items {
                encode_bencode_into(item, out);
            }
            out.push(b'e');
        }
        BencodeValue::Dict(entries) => {
            out.push(b'd');
            for (key, val) in entries {
                out.extend_from_slice(key.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(key);
                encode_bencode_into(val, out);
            }
            out.push(b'e');
        }
    }
}

/// Generated BitTorrent v1 metainfo payload, info-hash, and magnet URI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentMetadata {
    pub torrent_bytes: Vec<u8>,
    pub info_hash_hex: String,
    pub magnet_uri: String,
    pub piece_length: u32,
    pub piece_count: usize,
}

/// Normalizes a requested piece length to a power of 2 in `16 KiB..=16 MiB` (default 256 KiB).
#[must_use]
fn normalize_piece_length(requested: u32) -> u32 {
    if requested == 0 {
        return DEFAULT_PIECE_LENGTH;
    }
    let clamped = requested.clamp(MIN_PIECE_LENGTH, MAX_PIECE_LENGTH);
    clamped.next_power_of_two().min(MAX_PIECE_LENGTH)
}

/// Chooses an effective BitTorrent piece length for `file_size`, auto-scaling when
/// `requested == 0` or `file_size > 8 GiB` so piece count stays `<= 32_768`.
#[must_use]
fn choose_piece_length(requested: u32, file_size: u64) -> u32 {
    let mut piece_len = normalize_piece_length(requested);
    if requested == 0 || file_size > AUTO_SCALE_THRESHOLD_BYTES {
        piece_len = piece_len.max(DEFAULT_PIECE_LENGTH);
        while piece_len < MAX_PIECE_LENGTH
            && file_size.div_ceil(u64::from(piece_len)) > MAX_AUTO_TORRENT_PIECES
        {
            piece_len = piece_len.saturating_mul(2).min(MAX_PIECE_LENGTH);
        }
    }
    piece_len
}

struct BuiltTorrent {
    meta: TorrentMetadata,
    size_bytes: u64,
    blake3_hex: Option<String>,
}

fn build_torrent_internal(
    file_path: &Path,
    trackers: &[String],
    webseeds: &[String],
    piece_length: u32,
    compute_blake3: bool,
) -> Result<BuiltTorrent> {
    let filename = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| {
            PergamonError::InvalidPack(format!(
                "cannot determine UTF-8 filename for {}",
                file_path.display()
            ))
        })?;

    let mut file = File::open(file_path)?;
    let declared_file_size = file.metadata()?.len();
    if declared_file_size == 0 {
        return Err(PergamonError::InvalidPack(format!(
            "cannot build torrent for empty 0-byte file {}",
            file_path.display()
        )));
    }

    let piece_len = choose_piece_length(piece_length, declared_file_size);
    let piece_len_usize = piece_len as usize;
    let mut read_buf = [0u8; STREAM_CHUNK_BYTES];
    let mut pieces = Vec::new();
    let mut piece_count = 0usize;
    let mut total_len = 0u64;
    let mut piece_hasher = Sha1Hasher::new();
    let mut blake3_hasher = compute_blake3.then(blake3::Hasher::new);
    let mut piece_filled = 0usize;

    loop {
        let max_read = read_buf.len().min(piece_len_usize - piece_filled);
        let n = match file.read(&mut read_buf[..max_read]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(PergamonError::Io(err)),
        };

        let chunk = &read_buf[..n];
        piece_hasher.update(chunk);
        if let Some(hasher) = blake3_hasher.as_mut() {
            hasher.update(chunk);
        }
        piece_filled += n;
        total_len = total_len.checked_add(n as u64).ok_or_else(|| {
            PergamonError::InvalidPack("file size overflow while hashing torrent pieces".to_owned())
        })?;

        if piece_filled == piece_len_usize {
            pieces.extend_from_slice(&piece_hasher.finalize());
            piece_count += 1;
            piece_hasher = Sha1Hasher::new();
            piece_filled = 0;
        }
    }

    if total_len == 0 {
        return Err(PergamonError::InvalidPack(format!(
            "cannot build torrent for empty 0-byte file {}",
            file_path.display()
        )));
    }

    if piece_filled > 0 {
        pieces.extend_from_slice(&piece_hasher.finalize());
        piece_count += 1;
    }

    let total_len_i64 = i64::try_from(total_len).map_err(|_| {
        PergamonError::InvalidPack(format!(
            "file length {total_len} exceeds bencode integer limit"
        ))
    })?;

    let mut info_map = BTreeMap::new();
    info_map.insert(b"length".to_vec(), BencodeValue::Int(total_len_i64));
    info_map.insert(
        b"name".to_vec(),
        BencodeValue::Bytes(filename.as_bytes().to_vec()),
    );
    info_map.insert(
        b"piece length".to_vec(),
        BencodeValue::Int(i64::from(piece_len)),
    );
    info_map.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
    let info_value = BencodeValue::Dict(info_map);

    let info_bytes = bencode_encode(&info_value);
    let info_hash = sha1_digest(&info_bytes);
    let info_hash_hex = encode_hex(&info_hash);

    let clean_trackers: Vec<&str> = trackers
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let clean_webseeds: Vec<&str> = webseeds
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    let mut root_map = BTreeMap::new();
    if let Some(&first_tracker) = clean_trackers.first() {
        root_map.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(first_tracker.as_bytes().to_vec()),
        );
        let tiers = clean_trackers
            .iter()
            .map(|t| BencodeValue::List(vec![BencodeValue::Bytes(t.as_bytes().to_vec())]))
            .collect();
        root_map.insert(b"announce-list".to_vec(), BencodeValue::List(tiers));
    }

    root_map.insert(
        b"created by".to_vec(),
        BencodeValue::Bytes(b"Pergamon Publisher".to_vec()),
    );
    let creation_date = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    root_map.insert(b"creation date".to_vec(), BencodeValue::Int(creation_date));
    root_map.insert(b"encoding".to_vec(), BencodeValue::Bytes(b"UTF-8".to_vec()));
    root_map.insert(b"info".to_vec(), info_value);

    if !clean_webseeds.is_empty() {
        let ws_values = clean_webseeds
            .iter()
            .map(|url| BencodeValue::Bytes(url.as_bytes().to_vec()))
            .collect();
        root_map.insert(b"url-list".to_vec(), BencodeValue::List(ws_values));
    }

    let torrent_bytes = bencode_encode(&BencodeValue::Dict(root_map));

    let mut magnet_uri = format!(
        "magnet:?xt=urn:btih:{info_hash_hex}&dn={}",
        percent_encode(filename)
    );
    for tracker in &clean_trackers {
        let _ = write!(magnet_uri, "&tr={}", percent_encode(tracker));
    }
    for webseed in &clean_webseeds {
        let _ = write!(magnet_uri, "&ws={}", percent_encode(webseed));
    }

    Ok(BuiltTorrent {
        meta: TorrentMetadata {
            torrent_bytes,
            info_hash_hex,
            magnet_uri,
            piece_length: piece_len,
            piece_count,
        },
        size_bytes: total_len,
        blake3_hex: blake3_hasher.map(|h| h.finalize().to_hex().to_string()),
    })
}

/// Builds a BitTorrent v1 `.torrent` file (BEP 3 + BEP 12 + BEP 19 WebSeeds) and magnet URI
/// by streaming `file_path` in bounded memory.
///
/// Rejects empty (0-byte) files with [`PergamonError::InvalidPack`].
pub fn build_torrent(
    file_path: &Path,
    trackers: &[String],
    webseeds: &[String],
    piece_length: u32,
) -> Result<TorrentMetadata> {
    build_torrent_internal(file_path, trackers, webseeds, piece_length, false)
        .map(|built| built.meta)
}

/// Options controlling catalog publishing and `.torrent` generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishOptions {
    pub webseed_bases: Vec<String>,
    pub trackers: Vec<String>,
    pub piece_length: u32,
}

impl Default for PublishOptions {
    fn default() -> Self {
        Self {
            webseed_bases: Vec::new(),
            trackers: Vec::new(),
            piece_length: DEFAULT_PIECE_LENGTH,
        }
    }
}

/// Summary produced after publishing a directory of Pergamon artifacts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishReport {
    pub catalog_path: PathBuf,
    pub attribution_path: PathBuf,
    pub entries_published: usize,
    pub torrents_written: usize,
    pub public_key_hex: String,
}

/// Kind of published artifact recorded in `catalog.toml`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CatalogArtifactKind {
    Pack,
    Map,
    Media,
    Model,
}

impl CatalogArtifactKind {
    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("perg") {
            Some(Self::Pack)
        } else if ext.eq_ignore_ascii_case("perg-map") {
            Some(Self::Map)
        } else if ext.eq_ignore_ascii_case("gguf") {
            Some(Self::Model)
        } else {
            None
        }
    }

    /// Returns the canonical lowercase string recorded in `CatalogEntry::kind`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pack => "pack",
            Self::Map => "map",
            Self::Media => "media",
            Self::Model => "model",
        }
    }
}

/// Scans `packs_dir` for `*.perg`, `*.perg-map`, `*.gguf`, and `<pack_stem>.media/*`
/// artifacts, validates headers/metadata/sidecars and unique IDs, computes single-pass
/// streaming BLAKE3 and SHA-1 piece hashes, and then atomically commits `<filename>.torrent`
/// files, `LICENSE-ATTRIBUTION.txt`, and signed `catalog.toml` (last) into `output_dir`.
pub fn publish_directory(
    packs_dir: &Path,
    output_dir: &Path,
    signing_key: &SigningKey,
    opts: &PublishOptions,
) -> Result<PublishReport> {
    let mut candidates: Vec<(String, PathBuf, CatalogArtifactKind)> = Vec::new();
    let mut media_dirs: Vec<(String, PathBuf)> = Vec::new();

    for entry in fs::read_dir(packs_dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        if !file_type.is_symlink()
            && file_type.is_dir()
            && name.ends_with(".media")
            && name.len() > ".media".len()
        {
            media_dirs.push((name.to_owned(), path));
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let Some(kind) = CatalogArtifactKind::from_path(&path) else {
            continue;
        };
        candidates.push((name.to_owned(), path, kind));
    }

    media_dirs.sort_by(|a, b| a.0.cmp(&b.0));
    for (dir_name, dir_path) in media_dirs {
        let mut media_files: Vec<(String, PathBuf)> = Vec::new();
        for entry in fs::read_dir(&dir_path)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_symlink() || !file_type.is_file() {
                continue;
            }
            let file_path = entry.path();
            let Some(file_name) = file_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if file_name.starts_with('.') {
                continue;
            }
            media_files.push((file_name.to_owned(), file_path));
        }
        media_files.sort_by(|a, b| a.0.cmp(&b.0));
        for (file_name, file_path) in media_files {
            let rel = format!("{dir_name}/{file_name}");
            candidates.push((rel, file_path, CatalogArtifactKind::Media));
        }
    }

    candidates.sort_by(|a, b| a.0.cmp(&b.0));

    let clean_webseed_bases: Vec<&str> = opts
        .webseed_bases
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|base| !base.is_empty())
        .collect();

    let mut entries = Vec::with_capacity(candidates.len());
    let mut staged_torrents: Vec<(String, Vec<u8>)> = Vec::with_capacity(candidates.len());
    let mut seen_ids = BTreeSet::new();

    for (filename, path, kind) in candidates {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&filename)
            .to_owned();

        let urls: Vec<String> = clean_webseed_bases
            .iter()
            .map(|base| join_url_base(base, &filename))
            .collect();

        let torrent_filename = format!("{filename}.torrent");
        let torrent_ref = clean_webseed_bases
            .first()
            .map(|base| join_url_base(base, &torrent_filename))
            .unwrap_or_else(|| torrent_filename.clone());

        // Validate artifact headers / pack metadata / model sidecar before hashing and before creating output_dir.
        let (entry_id, mut entry_template) = match kind {
            CatalogArtifactKind::Pack => {
                let reader = PackReader::open(&path, PUBLISH_SQLITE_CACHE_KB, 0)?;
                let meta = reader.meta();
                (
                    meta.pack_id.clone(),
                    CatalogEntry {
                        id: meta.pack_id.clone(),
                        kind: kind.as_str().to_owned(),
                        filename,
                        title: meta.title.clone(),
                        description: meta.description.clone(),
                        license: meta.license.clone(),
                        language: meta.language.clone(),
                        media_tier: meta.media_tier.to_string(),
                        source_url: meta.source_url.clone(),
                        document_count: meta.document_count,
                        size_bytes: 0,
                        blake3: String::new(),
                        root_hash: meta.root_hash.clone(),
                        urls: urls.clone(),
                        torrent: Some(torrent_ref),
                        magnet: None,
                    },
                )
            }
            CatalogArtifactKind::Map => {
                validate_pmtiles_v3_header(&path)?;
                (
                    stem.clone(),
                    CatalogEntry {
                        id: stem.clone(),
                        kind: kind.as_str().to_owned(),
                        filename,
                        title: stem,
                        description: "Offline PMTiles map archive".to_owned(),
                        license: "ODbL-1.0".to_owned(),
                        language: "mul".to_owned(),
                        media_tier: "map".to_owned(),
                        source_url: String::new(),
                        document_count: 0,
                        size_bytes: 0,
                        blake3: String::new(),
                        root_hash: String::new(),
                        urls: urls.clone(),
                        torrent: Some(torrent_ref),
                        magnet: None,
                    },
                )
            }
            CatalogArtifactKind::Media => {
                let media_id = filename.replace('/', ":");
                (
                    media_id.clone(),
                    CatalogEntry {
                        id: media_id,
                        kind: kind.as_str().to_owned(),
                        filename: filename.clone(),
                        title: filename,
                        description: "Companion pack media asset".to_owned(),
                        license: "see-pack-license".to_owned(),
                        language: "mul".to_owned(),
                        media_tier: "media".to_owned(),
                        source_url: String::new(),
                        document_count: 0,
                        size_bytes: 0,
                        blake3: String::new(),
                        root_hash: String::new(),
                        urls: urls.clone(),
                        torrent: Some(torrent_ref),
                        magnet: None,
                    },
                )
            }
            CatalogArtifactKind::Model => {
                validate_gguf_file_header(&path)?;
                let title = load_model_sidecar_name(&path)?.unwrap_or_else(|| stem.clone());
                (
                    stem.clone(),
                    CatalogEntry {
                        id: stem,
                        kind: kind.as_str().to_owned(),
                        filename,
                        title,
                        description: "Offline GGUF model".to_owned(),
                        license: "see-model-card".to_owned(),
                        language: "mul".to_owned(),
                        media_tier: "model".to_owned(),
                        source_url: String::new(),
                        document_count: 0,
                        size_bytes: 0,
                        blake3: String::new(),
                        root_hash: String::new(),
                        urls: urls.clone(),
                        torrent: Some(torrent_ref),
                        magnet: None,
                    },
                )
            }
        };

        if !seen_ids.insert(entry_id.clone()) {
            return Err(PergamonError::InvalidPack(format!(
                "duplicate catalog entry id '{entry_id}' (file '{}')",
                entry_template.filename
            )));
        }

        // Single-pass streaming read computes matching size_bytes, BLAKE3, and SHA-1 piece hashes.
        let built = build_torrent_internal(&path, &opts.trackers, &urls, opts.piece_length, true)?;
        let blake3 = built.blake3_hex.ok_or_else(|| {
            PergamonError::InvalidPack("missing BLAKE3 digest from single-pass hash".to_owned())
        })?;

        entry_template.size_bytes = built.size_bytes;
        entry_template.blake3 = blake3.clone();
        if !matches!(kind, CatalogArtifactKind::Pack) {
            entry_template.root_hash = blake3;
        }
        entry_template.magnet = Some(built.meta.magnet_uri);

        staged_torrents.push((torrent_filename, built.meta.torrent_bytes));
        entries.push(entry_template);
    }

    let unsigned = UnsignedCatalog {
        catalog_version: CATALOG_VERSION,
        published_at: utc_now_iso8601(),
        entries,
    };
    let signed = sign_catalog(&unsigned, signing_key)?;
    let catalog_toml = signed.to_toml_pretty()?;
    let attribution = render_license_attribution(&signed);

    // All validation, hashing, signing, and serialization succeeded; now commit atomically.
    fs::create_dir_all(output_dir)?;

    let mut torrents_written = 0usize;
    for (torrent_filename, torrent_bytes) in staged_torrents {
        let torrent_path = output_dir.join(torrent_filename);
        if let Some(parent) = torrent_path.parent() {
            fs::create_dir_all(parent)?;
        }
        write_file_atomic(&torrent_path, &torrent_bytes)?;
        torrents_written += 1;
    }

    let attribution_path = output_dir.join("LICENSE-ATTRIBUTION.txt");
    write_file_atomic(&attribution_path, attribution.as_bytes())?;

    let catalog_path = output_dir.join("catalog.toml");
    write_file_atomic(&catalog_path, catalog_toml.as_bytes())?;

    Ok(PublishReport {
        catalog_path,
        attribution_path,
        entries_published: signed.entries.len(),
        torrents_written,
        public_key_hex: signed.public_key,
    })
}

fn write_file_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dest.parent().ok_or_else(|| {
        PergamonError::InvalidPack(format!(
            "cannot determine parent directory for {}",
            dest.display()
        ))
    })?;
    let base_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| {
            PergamonError::InvalidPack(format!(
                "cannot determine UTF-8 filename for {}",
                dest.display()
            ))
        })?;

    let pid = std::process::id();
    let (tmp_path, mut file) = loop {
        let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{base_name}.tmp.{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(PergamonError::Io(err)),
        }
    };

    let commit_result = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, dest)?;
        Ok(())
    })();

    if let Err(err) = commit_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(PergamonError::Io(err));
    }

    Ok(())
}

fn load_model_sidecar_name(gguf_path: &Path) -> Result<Option<String>> {
    let sidecar_path = gguf_path.with_extension("toml");
    let raw = match fs::read_to_string(&sidecar_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(PergamonError::Io(err)),
    };

    let manifest: ModelManifest = toml::from_str(&raw).map_err(|err| {
        PergamonError::InvalidPack(format!(
            "invalid model sidecar manifest {}: {err}",
            sidecar_path.display()
        ))
    })?;
    Ok(manifest.name)
}

fn render_license_attribution(catalog: &SignedCatalog) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Pergamon Pack Catalog — License & Source Attribution");
    let _ = writeln!(out, "Published: {}", catalog.published_at);
    let _ = writeln!(out, "Catalog Public Key (Ed25519): {}", catalog.public_key);
    let _ = writeln!(out, "Entries: {}", catalog.entries.len());
    let _ = writeln!(out);

    for (idx, entry) in catalog.entries.iter().enumerate() {
        let source = if entry.source_url.trim().is_empty() {
            "(none)"
        } else {
            entry.source_url.as_str()
        };
        let _ = writeln!(out, "[{}] {} ({})", idx + 1, entry.title, entry.id);
        let _ = writeln!(out, "    Kind:       {}", entry.kind);
        let _ = writeln!(out, "    Filename:   {}", entry.filename);
        let _ = writeln!(out, "    License:    {}", entry.license);
        let _ = writeln!(out, "    Source URL: {source}");
        let _ = writeln!(out, "    BLAKE3:     {}", entry.blake3);
        let _ = writeln!(out, "    Size:       {} bytes", entry.size_bytes);
        let _ = writeln!(out);
    }

    out
}

fn validate_pmtiles_v3_header(path: &Path) -> Result<()> {
    let mut file = File::open(path)?;
    let mut header = [0u8; PMTILES_V3_HEADER_LEN];
    file.read_exact(&mut header).map_err(|_| {
        PergamonError::InvalidPack(format!(
            "invalid .perg-map archive {}: truncated header (expected at least {PMTILES_V3_HEADER_LEN} bytes)",
            path.display()
        ))
    })?;
    if &header[..PMTILES_V3_MAGIC.len()] != PMTILES_V3_MAGIC {
        return Err(PergamonError::InvalidPack(format!(
            "invalid .perg-map archive {}: expected PMTiles v3 magic header",
            path.display()
        )));
    }
    Ok(())
}

fn validate_gguf_file_header(path: &Path) -> Result<()> {
    let mut file = File::open(path)?;
    let mut header = [0u8; GGUF_HEADER_LEN];
    file.read_exact(&mut header).map_err(|_| {
        PergamonError::InvalidPack(format!(
            "invalid .gguf model {}: truncated header (expected at least {GGUF_HEADER_LEN} bytes)",
            path.display()
        ))
    })?;
    parse_gguf_header(&header)?;
    Ok(())
}

fn join_url_base(base: &str, rel_path: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    let encoded = rel_path
        .split('/')
        .map(percent_encode)
        .collect::<Vec<_>>()
        .join("/");
    format!("{trimmed}/{encoded}")
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn decode_hex_array<const N: usize>(hex: &str, label: &str) -> Result<[u8; N]> {
    let trimmed = hex.trim();
    let expected_len = N * 2;
    if trimmed.len() != expected_len {
        return Err(PergamonError::InvalidPack(format!(
            "invalid {label}: expected {expected_len} hex chars, got {}",
            trimmed.len()
        )));
    }

    let bytes = trimmed.as_bytes();
    let mut out = [0u8; N];
    for i in 0..N {
        let hi = decode_nibble(bytes[i * 2], label)?;
        let lo = decode_nibble(bytes[i * 2 + 1], label)?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn decode_nibble(byte: u8, label: &str) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(PergamonError::InvalidPack(format!(
            "invalid {label}: unexpected non-hex byte 0x{byte:02X}"
        ))),
    }
}

fn utc_now_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::build_minimal_gguf_header;
    use crate::pack::types::{ContentFormat, DocType, DocumentInput, MediaTier, PackMetaInput};
    use crate::pack::writer::{PackWriter, SolidBlockConfig};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(label: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pergamon-publish-test-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn build_synthetic_pack_with_id(path: &Path, pack_id: &str) {
        let meta = PackMetaInput {
            pack_id: pack_id.to_owned(),
            title: "Water & Sanitation Field Manual".to_owned(),
            description: "Offline drinking water treatment and biosand filtration reference"
                .to_owned(),
            source_url: "https://example.org/sources/water-sanitation".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Diagrams,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let mut writer =
            PackWriter::create(path, meta, SolidBlockConfig::default()).expect("create PackWriter");
        let text = "Boiling water for at least one minute inactivates waterborne pathogens. ";
        writer.add_document(DocumentInput {
            slug: "boiling-water".to_owned(),
            parent_slug: None,
            doc_type: DocType::Article,
            title: "Boiling Water Disinfection".to_owned(),
            subtitle: None,
            author: Some("Field Hygiene Guild".to_owned()),
            published_year: Some(2026),
            language: "en".to_owned(),
            summary: Some("Emergency thermal disinfection steps".to_owned()),
            content_format: ContentFormat::Html,
            body: format!("<article><p>{}</p></article>", text.repeat(8)).into_bytes(),
            plain_text: text.repeat(8),
            toc_json: None,
            metadata_json: None,
            word_count: 80,
            taxonomy: vec!["water".to_owned()],
        });
        writer.finish().expect("finish synthetic pack");
    }

    fn build_synthetic_pack(path: &Path) {
        build_synthetic_pack_with_id(path, "water-sanitation-v1");
    }

    #[test]
    fn sha1_rfc3174_test_vectors() {
        assert_eq!(
            encode_hex(&sha1_digest(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            encode_hex(&sha1_digest(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            encode_hex(&sha1_digest(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );

        // Padding boundary vectors: 55 bytes (fits in 1 block), 56/63 bytes (spill into 2 blocks),
        // and 64 bytes (exact block boundary).
        assert_eq!(
            encode_hex(&sha1_digest(&[b'a'; 55])),
            "c1c8bbdc22796e28c0e15163d20899b65621d65a"
        );
        assert_eq!(
            encode_hex(&sha1_digest(&[b'a'; 56])),
            "c2db330f6083854c99d4b5bfb6e8f29f201be699"
        );
        assert_eq!(
            encode_hex(&sha1_digest(&[b'a'; 63])),
            "03f09f5b158a7a8cdad920bddc29b81c18a551f5"
        );
        assert_eq!(
            encode_hex(&sha1_digest(&[b'a'; 64])),
            "0098ba824b5c16427bd7a1122a5a442a25ec644d"
        );

        // Large single-pass and incremental multi-chunk streaming.
        let million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            encode_hex(&sha1_digest(&million_a)),
            "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
        );

        let mut incremental = Sha1Hasher::new();
        for chunk in b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq".chunks(7) {
            incremental.update(chunk);
        }
        assert_eq!(
            encode_hex(&incremental.finalize()),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn bencode_encoding_is_deterministic_with_sorted_dict_keys() {
        let mut dict_a = BTreeMap::new();
        dict_a.insert(b"zeta".to_vec(), BencodeValue::Int(42));
        dict_a.insert(b"alpha".to_vec(), BencodeValue::Bytes(b"pergamon".to_vec()));
        dict_a.insert(
            b"middle".to_vec(),
            BencodeValue::List(vec![
                BencodeValue::Int(-7),
                BencodeValue::Bytes(b"hi".to_vec()),
            ]),
        );

        let mut dict_b = BTreeMap::new();
        dict_b.insert(
            b"middle".to_vec(),
            BencodeValue::List(vec![
                BencodeValue::Int(-7),
                BencodeValue::Bytes(b"hi".to_vec()),
            ]),
        );
        dict_b.insert(b"alpha".to_vec(), BencodeValue::Bytes(b"pergamon".to_vec()));
        dict_b.insert(b"zeta".to_vec(), BencodeValue::Int(42));

        let encoded_a = bencode_encode(&BencodeValue::Dict(dict_a));
        let encoded_b = bencode_encode(&BencodeValue::Dict(dict_b));
        assert_eq!(encoded_a, encoded_b);
        assert_eq!(
            encoded_a,
            b"d5:alpha8:pergamon6:middleli-7e2:hie4:zetai42ee"
        );
    }

    #[test]
    fn keypair_hex_roundtrip_validation_and_debug_redaction() {
        let kp = generate_signing_keypair();
        assert_eq!(kp.signing_key_hex.len(), 64);
        assert_eq!(kp.verifying_key_hex.len(), 64);

        let debug_rendered = format!("{kp:?}");
        assert!(
            !debug_rendered.contains(&kp.signing_key_hex),
            "Debug output must never leak signing_key_hex"
        );
        assert!(debug_rendered.contains("[REDACTED]"));
        assert!(debug_rendered.contains(&kp.verifying_key_hex));

        let sk = signing_key_from_hex(&kp.signing_key_hex).expect("parse signing key");
        let vk = verifying_key_from_hex(&kp.verifying_key_hex).expect("parse verifying key");
        assert_eq!(sk.verifying_key().to_bytes(), vk.to_bytes());

        assert!(signing_key_from_hex("deadbeef").is_err());
        assert!(signing_key_from_hex(&"zz".repeat(32)).is_err());
        assert!(verifying_key_from_hex("00").is_err());
    }

    #[test]
    fn catalog_schemas_reject_unknown_fields() {
        let bad_signed = r#"
catalog_version = 1
published_at = "2026-12-13T00:00:00Z"
public_key = "00"
signature = "00"
unexpected = "boom"
"#;
        assert!(SignedCatalog::from_toml_str(bad_signed).is_err());

        let bad_unsigned = r#"
catalog_version = 1
published_at = "2026-12-13T00:00:00Z"
unexpected = true
"#;
        assert!(toml::from_str::<UnsignedCatalog>(bad_unsigned).is_err());

        let bad_entry = r#"
id = "x"
kind = "pack"
filename = "x.perg"
title = "X"
description = ""
license = "CC0-1.0"
language = "en"
media_tier = "text"
source_url = ""
document_count = 0
size_bytes = 1
blake3 = "aa"
root_hash = "aa"
urls = []
extra_field = 123
"#;
        assert!(toml::from_str::<CatalogEntry>(bad_entry).is_err());
    }

    #[test]
    fn build_torrent_normalizes_piece_length_populates_bep_fields_and_rejects_empty_file() {
        let dir = TempTestDir::new("torrent");

        // 0-byte file must be rejected with InvalidPack.
        let empty_path = dir.path().join("empty.perg");
        fs::write(&empty_path, b"").expect("write empty file");
        let empty_err = build_torrent(&empty_path, &[], &[], 0).unwrap_err();
        assert!(matches!(empty_err, PergamonError::InvalidPack(_)));

        let file_path = dir.path().join("sample.perg");
        let payload = vec![0x5Au8; 40 * 1024]; // 40 KiB -> 3 pieces at 16 KiB
        fs::write(&file_path, &payload).expect("write payload");

        let trackers = vec![
            "udp://tracker.opentrackr.org:1337/announce".to_owned(),
            "https://tracker.example.org/announce".to_owned(),
        ];
        let webseeds = vec![
            "https://archive.org/download/pergamon/sample.perg".to_owned(),
            "https://r2.example.org/packs/sample.perg".to_owned(),
        ];

        // Request below 16 KiB -> clamped to 16 KiB.
        let meta = build_torrent(&file_path, &trackers, &webseeds, 1024).expect("build torrent");
        assert_eq!(meta.piece_length, MIN_PIECE_LENGTH);
        assert_eq!(meta.piece_count, 3);
        assert_eq!(meta.info_hash_hex.len(), 40);
        assert!(meta.magnet_uri.starts_with(&format!(
            "magnet:?xt=urn:btih:{}&dn=sample.perg",
            meta.info_hash_hex
        )));
        assert!(meta.magnet_uri.contains("&tr="));
        assert!(meta.magnet_uri.contains("&ws="));

        // Verify raw bencode contains expected BEP 3/12/19 keys and exact piece SHA-1 digests.
        let mut expected_pieces = Vec::with_capacity(60);
        expected_pieces.extend_from_slice(&sha1_digest(&payload[..16 * 1024]));
        expected_pieces.extend_from_slice(&sha1_digest(&payload[16 * 1024..32 * 1024]));
        expected_pieces.extend_from_slice(&sha1_digest(&payload[32 * 1024..]));
        assert!(contains_subslice(&meta.torrent_bytes, &expected_pieces));

        assert!(contains_subslice(&meta.torrent_bytes, b"8:announce"));
        assert!(contains_subslice(&meta.torrent_bytes, b"13:announce-list"));
        assert!(contains_subslice(&meta.torrent_bytes, b"8:url-list"));
        assert!(contains_subslice(&meta.torrent_bytes, b"4:infod"));
        assert!(contains_subslice(
            &meta.torrent_bytes,
            b"10:created by18:Pergamon Publisher"
        ));

        // Non-power-of-two piece length rounds up to next power of two within bounds.
        let rounded_meta = build_torrent(&file_path, &[], &[], 20_000).expect("rounded piece len");
        assert_eq!(rounded_meta.piece_length, 32 * 1024);
        assert_eq!(rounded_meta.piece_count, 2);

        // Request 0 -> defaults to 256 KiB.
        let default_meta = build_torrent(&file_path, &[], &[], 0).expect("default piece length");
        assert_eq!(default_meta.piece_length, DEFAULT_PIECE_LENGTH);
        assert_eq!(default_meta.piece_count, 1);

        // Request above 16 MiB -> clamped to 16 MiB.
        let max_meta =
            build_torrent(&file_path, &[], &[], 64 * 1024 * 1024).expect("max piece length");
        assert_eq!(max_meta.piece_length, MAX_PIECE_LENGTH);
    }

    #[test]
    fn publish_directory_validates_all_inputs_before_creating_output_dir() {
        let kp = generate_signing_keypair();
        let signing_key = signing_key_from_hex(&kp.signing_key_hex).expect("signing key");
        let opts = PublishOptions::default();

        // 1. Malformed model sidecar .toml fails fast without creating output_dir.
        {
            let dir = TempTestDir::new("bad-sidecar");
            let packs_dir = dir.path().join("packs");
            let out_dir = dir.path().join("out");
            fs::create_dir_all(&packs_dir).expect("create packs dir");

            build_synthetic_pack(&packs_dir.join("aaa-valid.perg"));
            fs::write(
                packs_dir.join("zzz-model.gguf"),
                build_minimal_gguf_header(3, 8, 2),
            )
            .expect("write gguf");
            fs::write(packs_dir.join("zzz-model.toml"), "name = [broken toml")
                .expect("write malformed sidecar");

            let err = publish_directory(&packs_dir, &out_dir, &signing_key, &opts).unwrap_err();
            assert!(matches!(err, PergamonError::InvalidPack(_)));
            assert!(
                !out_dir.exists(),
                "output_dir must not be created when input validation fails"
            );
        }

        // 2. Duplicate CatalogEntry.id across two .perg packs fails fast without creating output_dir.
        {
            let dir = TempTestDir::new("dup-id");
            let packs_dir = dir.path().join("packs");
            let out_dir = dir.path().join("out");
            fs::create_dir_all(&packs_dir).expect("create packs dir");

            build_synthetic_pack_with_id(&packs_dir.join("first.perg"), "shared-pack-id");
            build_synthetic_pack_with_id(&packs_dir.join("second.perg"), "shared-pack-id");

            let err = publish_directory(&packs_dir, &out_dir, &signing_key, &opts).unwrap_err();
            assert!(matches!(err, PergamonError::InvalidPack(_)));
            assert!(
                !out_dir.exists(),
                "output_dir must not be created on duplicate catalog entry id"
            );
        }

        // 3. 0-byte map file fails fast without creating output_dir.
        {
            let dir = TempTestDir::new("empty-artifact");
            let packs_dir = dir.path().join("packs");
            let out_dir = dir.path().join("out");
            fs::create_dir_all(&packs_dir).expect("create packs dir");

            build_synthetic_pack(&packs_dir.join("aaa-valid.perg"));
            fs::write(packs_dir.join("empty.perg-map"), b"").expect("write 0-byte map");

            let err = publish_directory(&packs_dir, &out_dir, &signing_key, &opts).unwrap_err();
            assert!(matches!(err, PergamonError::InvalidPack(_)));
            assert!(
                !out_dir.exists(),
                "output_dir must not be created when an artifact is 0 bytes"
            );
        }
    }

    #[test]
    fn publish_directory_end_to_end_signing_tamper_detection_and_attribution() {
        let dir = TempTestDir::new("e2e");
        let packs_dir = dir.path().join("packs");
        let out_dir = dir.path().join("out");
        fs::create_dir_all(&packs_dir).expect("create packs dir");

        let pack_path = packs_dir.join("water-sanitation.perg");
        build_synthetic_pack(&pack_path);

        // Add companion map (valid 127-byte PMTiles v3 header), model, and .media/ asset.
        let map_path = packs_dir.join("alps-topo.perg-map");
        let mut map_bytes = vec![0u8; PMTILES_V3_HEADER_LEN];
        map_bytes[..PMTILES_V3_MAGIC.len()].copy_from_slice(PMTILES_V3_MAGIC);
        map_bytes.extend_from_slice(b"synthetic-map-bytes");
        fs::write(&map_path, &map_bytes).expect("write map");

        let media_dir = packs_dir.join("water-sanitation.media");
        fs::create_dir_all(&media_dir).expect("create media dir");
        fs::write(media_dir.join("clip.mp4"), b"\x00\x00\x00\x18ftypisomclip").expect("write mp4");
        // Hidden dotfiles inside .media/ must be skipped cleanly.
        fs::write(media_dir.join(".DS_Store"), b"macos-junk").expect("write hidden dotfile");
        fs::write(media_dir.join(".upload.part"), b"partial").expect("write hidden partial");
        #[cfg(unix)]
        std::os::unix::fs::symlink(media_dir.join("clip.mp4"), media_dir.join("link.mp4"))
            .expect("create symlink in .media");

        let model_path = packs_dir.join("tiny-keeper.gguf");
        let mut gguf_bytes = build_minimal_gguf_header(3, 16, 4).to_vec();
        gguf_bytes.extend_from_slice(b"synthetic-weights");
        fs::write(&model_path, &gguf_bytes).expect("write gguf");
        fs::write(
            packs_dir.join("tiny-keeper.toml"),
            "name = \"Tiny Keeper 0.5B\"\n",
        )
        .expect("write model sidecar");

        // Non-artifact file must be ignored.
        fs::write(packs_dir.join("notes.txt"), b"ignore me").expect("write notes");

        let kp = generate_signing_keypair();
        let signing_key = signing_key_from_hex(&kp.signing_key_hex).expect("signing key");
        let opts = PublishOptions {
            webseed_bases: vec![
                "https://archive.org/download/pergamon-v1/".to_owned(),
                "https://cdn.example.org/pergamon".to_owned(),
            ],
            trackers: vec!["udp://tracker.opentrackr.org:1337/announce".to_owned()],
            piece_length: 0,
        };

        let report = publish_directory(&packs_dir, &out_dir, &signing_key, &opts)
            .expect("publish_directory");
        assert_eq!(report.entries_published, 4);
        assert_eq!(report.torrents_written, 4);
        assert_eq!(report.public_key_hex, kp.verifying_key_hex);
        assert!(report.catalog_path.is_file());
        assert!(report.attribution_path.is_file());

        // Atomic writes must leave no temporary sibling files behind.
        for entry in fs::read_dir(&out_dir).expect("list output dir") {
            let name = entry.expect("dir entry").file_name();
            let name_str = name.to_string_lossy();
            assert!(
                !name_str.contains(".tmp."),
                "leftover temp file in output_dir: {name_str}"
            );
        }

        let raw_catalog = fs::read_to_string(&report.catalog_path).expect("read catalog.toml");
        let catalog = SignedCatalog::from_toml_str(&raw_catalog).expect("parse catalog.toml");
        assert_eq!(catalog.catalog_version, CATALOG_VERSION);
        assert_eq!(catalog.entries.len(), 4);

        // Valid signature passes verification against publisher public key.
        verify_catalog(&catalog, &kp.verifying_key_hex).expect("verify valid catalog");

        // Wrong expected public key must fail verification.
        let other_kp = generate_signing_keypair();
        assert!(verify_catalog(&catalog, &other_kp.verifying_key_hex).is_err());

        // Inspect published .perg entry metadata.
        let pack_entry = catalog
            .entries
            .iter()
            .find(|e| e.filename == "water-sanitation.perg")
            .expect("pack entry present");
        assert_eq!(pack_entry.id, "water-sanitation-v1");
        assert_eq!(pack_entry.kind, "pack");
        assert_eq!(pack_entry.title, "Water & Sanitation Field Manual");
        assert_eq!(pack_entry.license, "CC-BY-SA-4.0");
        assert_eq!(
            pack_entry.source_url,
            "https://example.org/sources/water-sanitation"
        );
        assert_eq!(pack_entry.document_count, 1);
        assert_eq!(pack_entry.media_tier, "diagrams");
        assert_eq!(pack_entry.blake3.len(), 64);
        assert_eq!(
            pack_entry.size_bytes,
            fs::metadata(&pack_path).expect("pack metadata").len()
        );
        assert_eq!(
            pack_entry.urls,
            vec![
                "https://archive.org/download/pergamon-v1/water-sanitation.perg".to_owned(),
                "https://cdn.example.org/pergamon/water-sanitation.perg".to_owned(),
            ]
        );
        assert_eq!(
            pack_entry.torrent.as_deref(),
            Some("https://archive.org/download/pergamon-v1/water-sanitation.perg.torrent")
        );

        let media_entry = catalog
            .entries
            .iter()
            .find(|e| e.kind == "media")
            .expect("media entry present");
        assert_eq!(media_entry.filename, "water-sanitation.media/clip.mp4");
        assert_eq!(
            media_entry.urls[0],
            "https://archive.org/download/pergamon-v1/water-sanitation.media/clip.mp4"
        );
        assert_eq!(
            media_entry.torrent.as_deref(),
            Some(
                "https://archive.org/download/pergamon-v1/water-sanitation.media/clip.mp4.torrent"
            )
        );
        assert!(
            out_dir
                .join("water-sanitation.media/clip.mp4.torrent")
                .is_file()
        );
        assert!(
            pack_entry
                .magnet
                .as_deref()
                .is_some_and(|m| m.starts_with("magnet:?xt=urn:btih:"))
        );

        let model_entry = catalog
            .entries
            .iter()
            .find(|e| e.filename == "tiny-keeper.gguf")
            .expect("model entry present");
        assert_eq!(model_entry.title, "Tiny Keeper 0.5B");

        // Tampering with blake3 must fail verification.
        let mut tampered_blake3 = catalog.clone();
        tampered_blake3.entries[0].blake3 = "00".repeat(32);
        assert!(verify_catalog(&tampered_blake3, &kp.verifying_key_hex).is_err());

        // Tampering with urls must fail verification.
        let mut tampered_urls = catalog.clone();
        tampered_urls.entries[0]
            .urls
            .push("https://evil.example.org/fake.perg".to_owned());
        assert!(verify_catalog(&tampered_urls, &kp.verifying_key_hex).is_err());

        // Tampering with top-level metadata or numeric fields must fail verification.
        let mut tampered_time = catalog.clone();
        tampered_time.published_at = "2099-01-01T00:00:00Z".to_owned();
        assert!(verify_catalog(&tampered_time, &kp.verifying_key_hex).is_err());

        let mut tampered_size = catalog.clone();
        tampered_size.entries[0].size_bytes += 1;
        assert!(verify_catalog(&tampered_size, &kp.verifying_key_hex).is_err());

        // Verify generated .torrent file contains url-list, announce, and info bytes.
        let torrent_bytes =
            fs::read(out_dir.join("water-sanitation.perg.torrent")).expect("read .torrent");
        assert!(contains_subslice(&torrent_bytes, b"8:url-list"));
        assert!(contains_subslice(&torrent_bytes, b"8:announce"));
        assert!(contains_subslice(&torrent_bytes, b"4:infod"));
        assert!(contains_subslice(
            &torrent_bytes,
            b"https://archive.org/download/pergamon-v1/water-sanitation.perg"
        ));

        // Verify LICENSE-ATTRIBUTION.txt includes title, license, source_url, and BLAKE3 hash.
        let attribution =
            fs::read_to_string(&report.attribution_path).expect("read LICENSE-ATTRIBUTION.txt");
        assert!(attribution.contains("Water & Sanitation Field Manual"));
        assert!(attribution.contains("CC-BY-SA-4.0"));
        assert!(attribution.contains("https://example.org/sources/water-sanitation"));
        assert!(attribution.contains(&pack_entry.blake3));
    }

    fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn publish_rejects_invalid_pmtiles_and_gguf_and_scales_large_piece_lengths() {
        let kp = generate_signing_keypair();
        let signing_key = signing_key_from_hex(&kp.signing_key_hex).expect("signing key");
        let opts = PublishOptions::default();

        // Invalid/truncated PMTiles header rejected before output_dir is created.
        {
            let dir = TempTestDir::new("bad-pmtiles");
            let packs_dir = dir.path().join("packs");
            let out_dir = dir.path().join("out");
            fs::create_dir_all(&packs_dir).unwrap();
            fs::write(packs_dir.join("bad.perg-map"), b"PMTiles\x03too-short").unwrap();
            assert!(publish_directory(&packs_dir, &out_dir, &signing_key, &opts).is_err());
            assert!(!out_dir.exists());
        }

        // Invalid GGUF magic rejected before output_dir is created.
        {
            let dir = TempTestDir::new("bad-gguf");
            let packs_dir = dir.path().join("packs");
            let out_dir = dir.path().join("out");
            fs::create_dir_all(&packs_dir).unwrap();
            fs::write(packs_dir.join("bad.gguf"), b"NOT_GGUF_HEADER_PADDING_12345").unwrap();
            assert!(publish_directory(&packs_dir, &out_dir, &signing_key, &opts).is_err());
            assert!(!out_dir.exists());
        }

        // Piece length auto-scaling for >8 GiB archives keeps piece count <= 32_768.
        let size_20gib = 20u64 * 1024 * 1024 * 1024;
        let auto_pl = choose_piece_length(0, size_20gib);
        assert_eq!(auto_pl, 1024 * 1024);
        assert!(size_20gib.div_ceil(u64::from(auto_pl)) <= MAX_AUTO_TORRENT_PIECES);

        let forced_scale = choose_piece_length(DEFAULT_PIECE_LENGTH, size_20gib);
        assert_eq!(forced_scale, 1024 * 1024);
    }
}

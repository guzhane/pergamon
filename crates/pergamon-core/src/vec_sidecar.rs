//! Optional `.perg-vec` quantized embedding sidecar for Tier 3+ hybrid search (PGM-504).
//!
//! Packs remain 100% functional without a `.perg-vec` sidecar. When present alongside
//! `<pack_stem>.perg` as `<pack_stem>.perg-vec`, this module provides compact int8-quantized
//! vector storage with BLAKE3 integrity verification, fast cosine similarity search, and
//! Reciprocal Rank Fusion (RRF) for combining BM25 and semantic rankings.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{PergamonError, Result};

/// File magic for `.perg-vec` format v1.
pub const VEC_SIDECAR_MAGIC: &[u8; 8] = b"PERGVEC1";

/// Minimum supported embedding dimension.
pub const MIN_DIM: usize = 1;

/// Maximum supported embedding dimension.
pub const MAX_DIM: usize = 4096;

/// Maximum UTF-8 byte length stored per chunk excerpt.
pub const MAX_EXCERPT_BYTES: usize = 512;

/// Maximum `.perg-vec` file size accepted by [`VecSidecarReader::open`] (512 MiB).
const MAX_SIDECAR_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// Size of the trailing BLAKE3 integrity digest in bytes.
const BLAKE3_DIGEST_LEN: usize = 32;

/// Minimum possible valid `.perg-vec` file size:
/// 8 (magic) + 4 (dim) + 4 (entry_count) + 2 (model_name_len) + 32 (blake3 digest).
const MIN_FILE_BYTES: usize = 8 + 4 + 4 + 2 + BLAKE3_DIGEST_LEN;

/// Minimum fixed bytes per entry excluding `dim` and `excerpt`:
/// 8 (doc_id) + 2 (chunk_idx) + 4 (scale) + 4 (norm) + 2 (excerpt_len).
const ENTRY_FIXED_OVERHEAD: usize = 8 + 2 + 4 + 4 + 2;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A single quantized embedding entry stored in a `.perg-vec` sidecar.
#[derive(Debug, Clone, PartialEq)]
pub struct VecEntry {
    pub doc_id: i64,
    pub chunk_idx: u16,
    pub excerpt: String,
    pub qvec: Vec<i8>,
    pub scale: f32,
    pub norm: f32,
}

/// A search hit returned by [`VecSidecarReader::search`].
#[derive(Debug, Clone, PartialEq)]
pub struct VecHit {
    pub doc_id: i64,
    pub chunk_idx: u16,
    pub excerpt: String,
    pub score: f32,
}

/// Symmetrically quantizes an `f32` embedding into `i8` values in `[-127, 127]`.
///
/// Returns `(qvec, scale, norm)` where `scale = max_abs / 127.0` and `norm` is the
/// precomputed L2 norm of `qvec`. Empty, all-zero, and non-finite (`NaN`/`Inf`)
/// inputs are handled safely without panicking or propagating `NaN`.
pub fn quantize_f32_to_i8(vec: &[f32]) -> (Vec<i8>, f32, f32) {
    let max_abs = vec
        .iter()
        .copied()
        .filter(|v| v.is_finite())
        .map(f32::abs)
        .fold(0.0_f32, f32::max);

    if max_abs == 0.0 {
        return (vec![0i8; vec.len()], 0.0, 0.0);
    }

    let scale = max_abs / 127.0;
    if !scale.is_finite() || scale == 0.0 {
        return (vec![0i8; vec.len()], 0.0, 0.0);
    }
    let mut qvec = Vec::with_capacity(vec.len());
    let mut sum_sq: f64 = 0.0;

    for &v in vec {
        let clean = if v.is_finite() { v } else { 0.0 };
        let q = (clean / scale).round().clamp(-127.0, 127.0) as i8;
        qvec.push(q);
        let qf = f64::from(q);
        sum_sq += qf * qf;
    }

    let norm = sum_sq.sqrt() as f32;
    (qvec, scale, norm)
}

/// Computes cosine similarity between two `i8`-quantized vectors using precomputed L2 norms.
///
/// Returns `0.0` if either norm is zero/negative/non-finite, the slices are empty,
/// or their lengths differ.
pub fn cosine_similarity_i8(a: &[i8], a_norm: f32, b: &[i8], b_norm: f32) -> f32 {
    if a.is_empty()
        || a.len() != b.len()
        || !a_norm.is_finite()
        || !b_norm.is_finite()
        || a_norm <= 0.0
        || b_norm <= 0.0
    {
        return 0.0;
    }

    let dot: i64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| i64::from(x) * i64::from(y))
        .sum();

    let denom = f64::from(a_norm) * f64::from(b_norm);
    if !denom.is_finite() || denom <= 0.0 {
        return 0.0;
    }

    (dot as f64 / denom).clamp(-1.0, 1.0) as f32
}

/// Returns the `.perg-vec` sidecar path corresponding to a `.perg` or `.perg.zdb` pack path
/// (`<pack_stem>.perg-vec`).
pub fn sidecar_path_for_pack(pack_path: &Path) -> PathBuf {
    let mut stem = crate::pack::types::pack_stem_path(pack_path).into_os_string();
    stem.push(".perg-vec");
    PathBuf::from(stem)
}

/// Combines ranked document ID lists from BM25 and vector search using Reciprocal Rank Fusion:
/// `score(doc) = sum(1.0 / (k + rank))` with 1-based ranks.
///
/// Results are sorted descending by fused score with deterministic ascending `doc_id` tie-breaking.
pub fn hybrid_rrf_scores(bm25_ids: &[i64], vec_ids: &[i64], k: f64) -> Vec<(i64, f64)> {
    let k = if k.is_finite() && k >= 0.0 { k } else { 60.0 };
    let mut scores: HashMap<i64, f64> = HashMap::new();

    for list in [bm25_ids, vec_ids] {
        let mut seen = HashSet::with_capacity(list.len());
        for (idx, &doc_id) in list.iter().enumerate() {
            if seen.insert(doc_id) {
                let rank = (idx + 1) as f64;
                *scores.entry(doc_id).or_insert(0.0) += 1.0 / (k + rank);
            }
        }
    }

    let mut ranked: Vec<(i64, f64)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked
}

/// Builder and atomic writer for `.perg-vec` v1 sidecar files.
#[derive(Debug, Clone)]
pub struct VecSidecarWriter {
    dim: usize,
    model_name: String,
    entries: Vec<VecEntry>,
}

impl VecSidecarWriter {
    /// Creates a new sidecar writer for embeddings of dimension `dim` produced by `model_name`.
    pub fn new(dim: usize, model_name: impl Into<String>) -> Self {
        Self {
            dim,
            model_name: model_name.into(),
            entries: Vec::new(),
        }
    }

    /// Quantizes and appends an embedding entry for `(doc_id, chunk_idx)`.
    ///
    /// Excerpts longer than [`MAX_EXCERPT_BYTES`] are truncated on a valid UTF-8 boundary.
    pub fn add_embedding(
        &mut self,
        doc_id: i64,
        chunk_idx: u16,
        excerpt: &str,
        embedding: &[f32],
    ) -> Result<()> {
        validate_dim(self.dim)?;
        if embedding.len() != self.dim {
            return Err(PergamonError::InvalidPack(format!(
                "embedding dimension mismatch: expected {}, got {}",
                self.dim,
                embedding.len()
            )));
        }

        let (qvec, scale, norm) = quantize_f32_to_i8(embedding);
        let truncated_excerpt = truncate_utf8(excerpt, MAX_EXCERPT_BYTES).to_owned();

        self.entries.push(VecEntry {
            doc_id,
            chunk_idx,
            excerpt: truncated_excerpt,
            qvec,
            scale,
            norm,
        });
        Ok(())
    }

    /// Writes the `.perg-vec` file atomically via a temporary file in the target directory
    /// followed by rename.
    pub fn write_to_file(&self, path: &Path) -> Result<()> {
        validate_dim(self.dim)?;

        let model_bytes = self.model_name.as_bytes();
        let model_name_len = u16::try_from(model_bytes.len()).map_err(|_| {
            PergamonError::InvalidPack(format!(
                "model_name exceeds maximum length of {} bytes",
                u16::MAX
            ))
        })?;
        let entry_count = u32::try_from(self.entries.len()).map_err(|_| {
            PergamonError::InvalidPack(format!("entry count exceeds maximum of {}", u32::MAX))
        })?;

        let tmp_path = temp_path_for(path);
        let write_result = (|| -> Result<()> {
            let file = File::create(&tmp_path)?;
            let mut writer = HashingWriter::new(BufWriter::new(file));

            writer.write_all(VEC_SIDECAR_MAGIC)?;
            writer.write_all(&(self.dim as u32).to_le_bytes())?;
            writer.write_all(&entry_count.to_le_bytes())?;
            writer.write_all(&model_name_len.to_le_bytes())?;
            writer.write_all(model_bytes)?;

            for entry in &self.entries {
                if entry.qvec.len() != self.dim {
                    return Err(PergamonError::InvalidPack(format!(
                        "entry qvec length mismatch: expected {}, got {}",
                        self.dim,
                        entry.qvec.len()
                    )));
                }
                let excerpt_bytes = truncate_utf8(&entry.excerpt, MAX_EXCERPT_BYTES).as_bytes();
                let excerpt_len = u16::try_from(excerpt_bytes.len()).map_err(|_| {
                    PergamonError::InvalidPack("excerpt length exceeds u16::MAX".to_owned())
                })?;

                writer.write_all(&entry.doc_id.to_le_bytes())?;
                writer.write_all(&entry.chunk_idx.to_le_bytes())?;
                writer.write_all(&entry.scale.to_le_bytes())?;
                writer.write_all(&entry.norm.to_le_bytes())?;

                let raw_qvec: Vec<u8> = entry.qvec.iter().map(|&v| v as u8).collect();
                writer.write_all(&raw_qvec)?;

                writer.write_all(&excerpt_len.to_le_bytes())?;
                writer.write_all(excerpt_bytes)?;
            }

            let digest = writer.finalize_hash();
            let mut inner = writer.into_inner();
            inner.write_all(digest.as_bytes())?;
            inner.flush()?;
            inner
                .into_inner()
                .map_err(|e| PergamonError::Io(e.into_error()))?
                .sync_all()?;

            fs::rename(&tmp_path, path)?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }

        write_result
    }
}

/// Compact per-entry metadata paired with [`VecSidecarReader`]'s flat `qvecs_flat` arena.
#[derive(Debug, Clone)]
struct VecEntryMeta {
    doc_id: i64,
    chunk_idx: u16,
    excerpt: String,
    norm: f32,
}

/// Reader and in-memory search index for `.perg-vec` v1 sidecar files.
///
/// Quantized vectors are stored contiguously in a single flat `Vec<i8>` arena (`dim * len`)
/// to avoid per-entry heap allocation overhead on low-RAM Raspberry Pi targets.
#[derive(Debug, Clone)]
pub struct VecSidecarReader {
    dim: usize,
    model_name: String,
    entries: Vec<VecEntryMeta>,
    qvecs_flat: Vec<i8>,
}

impl VecSidecarReader {
    /// Opens and validates a `.perg-vec` file, verifying its magic header, BLAKE3 checksum,
    /// and internal bounds, and recomputing each entry's L2 norm directly from its quantized vector.
    pub fn open(path: &Path) -> Result<Self> {
        use std::io::Read;

        let file = fs::File::open(path)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(PergamonError::InvalidPack(format!(
                ".perg-vec path '{}' is not a regular file",
                path.display()
            )));
        }
        if meta.len() > MAX_SIDECAR_FILE_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                ".perg-vec file exceeds maximum allowed size of {} bytes (got {} bytes)",
                MAX_SIDECAR_FILE_BYTES,
                meta.len()
            )));
        }

        let mut bytes = Vec::with_capacity(meta.len().min(MAX_SIDECAR_FILE_BYTES) as usize);
        file.take(MAX_SIDECAR_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_SIDECAR_FILE_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                ".perg-vec file exceeds maximum allowed size of {} bytes",
                MAX_SIDECAR_FILE_BYTES
            )));
        }
        if bytes.len() < MIN_FILE_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                ".perg-vec file is too short ({} bytes, minimum {})",
                bytes.len(),
                MIN_FILE_BYTES
            )));
        }

        let split_at = bytes.len() - BLAKE3_DIGEST_LEN;
        let (payload, expected_digest) = bytes.split_at(split_at);

        let actual_digest = blake3::hash(payload);
        if actual_digest.as_bytes() != expected_digest {
            return Err(PergamonError::IntegrityMismatch {
                target: path.display().to_string(),
                expected: hex_encode(expected_digest),
                actual: actual_digest.to_hex().to_string(),
            });
        }

        let mut cursor = ByteCursor::new(payload);

        let magic = cursor.read_exact(VEC_SIDECAR_MAGIC.len())?;
        if magic != VEC_SIDECAR_MAGIC {
            return Err(PergamonError::InvalidPack(
                "invalid .perg-vec magic header".to_owned(),
            ));
        }

        let dim = cursor.read_u32_le()? as usize;
        validate_dim(dim)?;

        let entry_count = cursor.read_u32_le()? as usize;
        let model_name_len = cursor.read_u16_le()? as usize;
        let model_name_bytes = cursor.read_exact(model_name_len)?;
        let model_name = std::str::from_utf8(model_name_bytes)
            .map_err(|e| PergamonError::InvalidPack(format!("invalid UTF-8 in model_name: {e}")))?
            .to_owned();

        let min_entry_bytes = ENTRY_FIXED_OVERHEAD + dim;
        let required_min = entry_count.checked_mul(min_entry_bytes).ok_or_else(|| {
            PergamonError::InvalidPack("entry_count overflows sidecar size".to_owned())
        })?;
        if required_min > cursor.remaining() {
            return Err(PergamonError::InvalidPack(format!(
                ".perg-vec truncated: entry_count={} requires at least {} bytes, only {} remaining",
                entry_count,
                required_min,
                cursor.remaining()
            )));
        }

        let total_qvec_elems = entry_count.checked_mul(dim).ok_or_else(|| {
            PergamonError::InvalidPack("entry_count * dim overflows allocation size".to_owned())
        })?;
        let mut entries = Vec::with_capacity(entry_count);
        let mut qvecs_flat = Vec::with_capacity(total_qvec_elems);

        for _ in 0..entry_count {
            let doc_id = cursor.read_i64_le()?;
            let chunk_idx = cursor.read_u16_le()?;
            let scale = cursor.read_f32_le()?;
            let stored_norm = cursor.read_f32_le()?;

            if !scale.is_finite() || scale < 0.0 {
                return Err(PergamonError::InvalidPack(format!(
                    "invalid quantization scale {scale} for doc_id={doc_id}"
                )));
            }
            if !stored_norm.is_finite() || stored_norm < 0.0 {
                return Err(PergamonError::InvalidPack(format!(
                    "invalid vector norm {stored_norm} for doc_id={doc_id}"
                )));
            }

            let raw_qvec = cursor.read_exact(dim)?;
            let mut sum_sq: i64 = 0;
            for &b in raw_qvec {
                let q = b as i8;
                qvecs_flat.push(q);
                let qi = i64::from(q);
                sum_sq += qi * qi;
            }
            let actual_norm = (sum_sq as f64).sqrt() as f32;

            let excerpt_len = cursor.read_u16_le()? as usize;
            if excerpt_len > MAX_EXCERPT_BYTES {
                return Err(PergamonError::InvalidPack(format!(
                    "excerpt length {excerpt_len} exceeds maximum {MAX_EXCERPT_BYTES}"
                )));
            }
            let excerpt_bytes = cursor.read_exact(excerpt_len)?;
            let excerpt = std::str::from_utf8(excerpt_bytes)
                .map_err(|e| PergamonError::InvalidPack(format!("invalid UTF-8 in excerpt: {e}")))?
                .to_owned();

            entries.push(VecEntryMeta {
                doc_id,
                chunk_idx,
                excerpt,
                norm: actual_norm,
            });
        }

        if cursor.remaining() != 0 {
            return Err(PergamonError::InvalidPack(format!(
                "unexpected trailing {} bytes in .perg-vec payload",
                cursor.remaining()
            )));
        }

        Ok(Self {
            dim,
            model_name,
            entries,
            qvecs_flat,
        })
    }

    /// Returns the embedding dimension stored in this sidecar.
    pub fn dim(&self) -> usize {
        self.dim
    }

    /// Returns the embedding model identifier recorded in the header.
    pub fn model_name(&self) -> &str {
        &self.model_name
    }

    /// Returns `true` when this sidecar's recorded embedding model matches `configured_model`
    /// under case-insensitive normalization (stripping optional `.gguf` suffix and `:latest` tag).
    #[must_use]
    pub fn matches_model(&self, configured_model: &str) -> bool {
        let a = normalize_model_name(&self.model_name);
        let b = normalize_model_name(configured_model);
        !a.is_empty() && !b.is_empty() && a == b
    }

    /// Returns the number of chunk embeddings in this sidecar.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if this sidecar contains no embeddings.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Searches for the top `top_k` documents most similar to `query_embedding`.
    ///
    /// Multiple chunks belonging to the same `doc_id` are deduplicated, keeping the chunk
    /// with the highest cosine similarity score. Results are sorted descending by score.
    pub fn search(&self, query_embedding: &[f32], top_k: usize) -> Vec<VecHit> {
        if top_k == 0 || self.entries.is_empty() || query_embedding.len() != self.dim {
            return Vec::new();
        }

        let (q_query, _q_scale, q_norm) = quantize_f32_to_i8(query_embedding);
        if q_norm <= 0.0 {
            return Vec::new();
        }

        let mut best_by_doc: HashMap<i64, (&VecEntryMeta, f32)> = HashMap::new();
        for (idx, entry) in self.entries.iter().enumerate() {
            let start = idx * self.dim;
            let qvec = &self.qvecs_flat[start..start + self.dim];
            let score = cosine_similarity_i8(&q_query, q_norm, qvec, entry.norm);
            best_by_doc
                .entry(entry.doc_id)
                .and_modify(|current| {
                    let is_better = match score.total_cmp(&current.1) {
                        std::cmp::Ordering::Greater => true,
                        std::cmp::Ordering::Equal => entry.chunk_idx < current.0.chunk_idx,
                        std::cmp::Ordering::Less => false,
                    };
                    if is_better {
                        *current = (entry, score);
                    }
                })
                .or_insert((entry, score));
        }

        let mut hits: Vec<VecHit> = best_by_doc
            .into_values()
            .map(|(entry, score)| VecHit {
                doc_id: entry.doc_id,
                chunk_idx: entry.chunk_idx,
                excerpt: entry.excerpt.clone(),
                score,
            })
            .collect();

        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.doc_id.cmp(&b.doc_id))
                .then_with(|| a.chunk_idx.cmp(&b.chunk_idx))
        });
        hits.truncate(top_k);
        hits
    }
}

fn normalize_model_name(raw: &str) -> String {
    let basename = raw
        .trim()
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or("");
    let mut s = basename.to_ascii_lowercase();
    loop {
        if let Some(stripped) = s.strip_suffix(".gguf") {
            s = stripped.to_owned();
        } else if let Some(stripped) = s.strip_suffix(":latest") {
            s = stripped.to_owned();
        } else {
            break;
        }
    }
    s
}

fn validate_dim(dim: usize) -> Result<()> {
    if !(MIN_DIM..=MAX_DIM).contains(&dim) {
        return Err(PergamonError::InvalidPack(format!(
            "embedding dim {dim} out of supported range {MIN_DIM}..={MAX_DIM}"
        )));
    }
    Ok(())
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn temp_path_for(target: &Path) -> PathBuf {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sidecar");
    let tmp_name = format!(".{file_name}.{pid}.{seq}.tmp");
    match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

struct HashingWriter<W: Write> {
    inner: W,
    hasher: blake3::Hasher,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: blake3::Hasher::new(),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        self.hasher.update(buf);
        self.inner.write_all(buf)?;
        Ok(())
    }

    fn finalize_hash(&self) -> blake3::Hash {
        self.hasher.finalize()
    }

    fn into_inner(self) -> W {
        self.inner
    }
}

struct ByteCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read_exact(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| PergamonError::InvalidPack("cursor overflow".to_owned()))?;
        if end > self.data.len() {
            return Err(PergamonError::InvalidPack(format!(
                "unexpected EOF in .perg-vec: needed {len} bytes, only {} remaining",
                self.remaining()
            )));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u16_le(&mut self) -> Result<u16> {
        let bytes: [u8; 2] = self.read_exact(2)?.try_into().expect("2-byte slice");
        Ok(u16::from_le_bytes(bytes))
    }

    fn read_u32_le(&mut self) -> Result<u32> {
        let bytes: [u8; 4] = self.read_exact(4)?.try_into().expect("4-byte slice");
        Ok(u32::from_le_bytes(bytes))
    }

    fn read_i64_le(&mut self) -> Result<i64> {
        let bytes: [u8; 8] = self.read_exact(8)?.try_into().expect("8-byte slice");
        Ok(i64::from_le_bytes(bytes))
    }

    fn read_f32_le(&mut self) -> Result<f32> {
        let bytes: [u8; 4] = self.read_exact(4)?.try_into().expect("4-byte slice");
        Ok(f32::from_le_bytes(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn float_cosine(a: &[f32], b: &[f32]) -> f32 {
        let dot: f64 = a
            .iter()
            .zip(b.iter())
            .map(|(&x, &y)| f64::from(x) * f64::from(y))
            .sum();
        let na: f64 = a
            .iter()
            .map(|&x| f64::from(x) * f64::from(x))
            .sum::<f64>()
            .sqrt();
        let nb: f64 = b
            .iter()
            .map(|&y| f64::from(y) * f64::from(y))
            .sum::<f64>()
            .sqrt();
        if na == 0.0 || nb == 0.0 {
            return 0.0;
        }
        (dot / (na * nb)) as f32
    }

    fn unique_test_path(label: &str) -> PathBuf {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "pergamon-vec-sidecar-{label}-{}-{seq}.perg-vec",
            std::process::id()
        ))
    }

    #[test]
    fn quantization_preserves_cosine_similarity_within_tolerance() {
        let dim = 384;
        let a: Vec<f32> = (0..dim)
            .map(|i| ((i as f32) * 0.13).sin() + 0.5 * ((i as f32) * 0.07).cos())
            .collect();
        let b: Vec<f32> = (0..dim)
            .map(|i| ((i as f32) * 0.13 + 0.4).sin() - 0.3 * ((i as f32) * 0.11).cos())
            .collect();
        let c: Vec<f32> = (0..dim)
            .map(|i| -((i as f32) * 0.13).sin() + 0.2 * ((i as f32) * 0.19).cos())
            .collect();

        let (qa, _sa, na) = quantize_f32_to_i8(&a);
        let (qb, _sb, nb) = quantize_f32_to_i8(&b);
        let (qc, _sc, nc) = quantize_f32_to_i8(&c);

        let ab_diff = (float_cosine(&a, &b) - cosine_similarity_i8(&qa, na, &qb, nb)).abs();
        let ac_diff = (float_cosine(&a, &c) - cosine_similarity_i8(&qa, na, &qc, nc)).abs();

        assert!(
            ab_diff < 0.02,
            "quantized cosine drift too large for (a, b): {ab_diff}"
        );
        assert!(
            ac_diff < 0.02,
            "quantized cosine drift too large for (a, c): {ac_diff}"
        );
    }

    #[test]
    fn quantization_and_cosine_handle_zero_nan_and_mismatch_safely() {
        let (q_zero, s_zero, n_zero) = quantize_f32_to_i8(&[0.0, 0.0, 0.0]);
        assert_eq!(q_zero, vec![0, 0, 0]);
        assert_eq!(s_zero, 0.0);
        assert_eq!(n_zero, 0.0);

        let (q_nan, s_nan, n_nan) =
            quantize_f32_to_i8(&[f32::NAN, f32::INFINITY, f32::NEG_INFINITY]);
        assert_eq!(q_nan, vec![0, 0, 0]);
        assert_eq!(s_nan, 0.0);
        assert_eq!(n_nan, 0.0);

        let (q_mixed, _, n_mixed) = quantize_f32_to_i8(&[1.0, f32::NAN, -1.0]);
        assert_eq!(q_mixed, vec![127, 0, -127]);
        assert!(n_mixed > 0.0);

        assert_eq!(
            cosine_similarity_i8(&q_zero, n_zero, &q_mixed, n_mixed),
            0.0
        );
        assert_eq!(cosine_similarity_i8(&[1, 2], 2.0, &[1, 2, 3], 3.0), 0.0);
    }

    #[test]
    fn writer_reader_roundtrip_and_deduplicated_search() {
        let path = unique_test_path("roundtrip");
        let mut writer = VecSidecarWriter::new(4, "bge-small-en-v1.5");

        writer
            .add_embedding(
                10,
                0,
                "Solar battery charging overview",
                &[0.9, 0.1, 0.0, 0.0],
            )
            .expect("add doc 10 chunk 0");
        writer
            .add_embedding(
                10,
                1,
                "Off-grid LiFePO4 battery sizing",
                &[1.0, 0.0, 0.0, 0.0],
            )
            .expect("add doc 10 chunk 1");
        writer
            .add_embedding(
                20,
                0,
                "Water filtration with ceramic candles",
                &[0.0, 1.0, 0.0, 0.0],
            )
            .expect("add doc 20 chunk 0");
        writer
            .add_embedding(
                30,
                0,
                "Sourdough starter fermentation",
                &[0.0, 0.0, 1.0, 0.0],
            )
            .expect("add doc 30 chunk 0");

        writer.write_to_file(&path).expect("write sidecar");

        let reader = VecSidecarReader::open(&path).expect("open sidecar");
        assert_eq!(reader.dim(), 4);
        assert_eq!(reader.model_name(), "bge-small-en-v1.5");
        assert_eq!(reader.len(), 4);
        assert!(!reader.is_empty());

        let hits = reader.search(&[0.98, 0.05, 0.0, 0.0], 2);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].doc_id, 10);
        assert_eq!(hits[0].chunk_idx, 1);
        assert_eq!(hits[0].excerpt, "Off-grid LiFePO4 battery sizing");
        assert!(hits[0].score > 0.99);
        assert_eq!(hits[1].doc_id, 20);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn tampered_byte_fails_blake3_verification() {
        let path = unique_test_path("tamper");
        let mut writer = VecSidecarWriter::new(3, "test-model");
        writer
            .add_embedding(1, 0, "First aid tourniquet guide", &[0.5, 0.5, 0.5])
            .expect("add embedding");
        writer.write_to_file(&path).expect("write sidecar");

        let mut raw = fs::read(&path).expect("read sidecar bytes");
        let mid = raw.len() / 2;
        raw[mid] ^= 0xFF;
        fs::write(&path, &raw).expect("write tampered bytes");

        let err = VecSidecarReader::open(&path).expect_err("tampered file must fail");
        assert!(
            matches!(err, PergamonError::IntegrityMismatch { .. }),
            "expected IntegrityMismatch, got {err:?}"
        );

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn sidecar_path_replaces_pack_extension() {
        assert_eq!(
            sidecar_path_for_pack(Path::new("/packs/survival.perg")),
            PathBuf::from("/packs/survival.perg-vec")
        );
        assert_eq!(
            sidecar_path_for_pack(Path::new("packs/medical.v2.perg")),
            PathBuf::from("packs/medical.v2.perg-vec")
        );
        assert_eq!(
            sidecar_path_for_pack(Path::new("foo.perg")),
            PathBuf::from("foo.perg-vec")
        );
        assert_eq!(
            sidecar_path_for_pack(Path::new("foo.perg.zdb")),
            PathBuf::from("foo.perg-vec")
        );
        assert_eq!(
            sidecar_path_for_pack(Path::new("/dir.v1/foo.PERG.ZDB")),
            PathBuf::from("/dir.v1/foo.perg-vec")
        );
        assert_eq!(
            sidecar_path_for_pack(Path::new("/dir.v1/foo.v2.perg.zdb")),
            PathBuf::from("/dir.v1/foo.v2.perg-vec")
        );
        assert_eq!(
            sidecar_path_for_pack(Path::new("/dir.v1/noext")),
            PathBuf::from("/dir.v1/noext.perg-vec")
        );
    }

    #[test]
    fn hybrid_rrf_boosts_shared_docs_and_preserves_unique_hits() {
        let bm25 = [101, 102, 103];
        let semantic = [201, 102, 202];

        let fused = hybrid_rrf_scores(&bm25, &semantic, 60.0);

        // Doc 102 appears at rank 2 in both lists -> 2 / 62 = 0.032258...
        // Docs 101 and 201 appear at rank 1 in one list -> 1 / 61 = 0.016393...
        assert_eq!(fused.len(), 5);
        assert_eq!(fused[0].0, 102);
        assert_eq!(fused[1].0, 101);
        assert_eq!(fused[2].0, 201);
        assert!((fused[1].1 - fused[2].1).abs() < 1e-12);
        assert_eq!(fused[3].0, 103);
        assert_eq!(fused[4].0, 202);
    }

    #[test]
    fn subnormal_scale_underflow_returns_zeros_without_nan() {
        let tiny = f32::from_bits(1); // smallest positive subnormal; tiny / 127.0 == 0.0
        assert_eq!(tiny / 127.0, 0.0);
        let (q, scale, norm) = quantize_f32_to_i8(&[tiny, -tiny, 0.0]);
        assert_eq!(q, vec![0, 0, 0]);
        assert_eq!(scale, 0.0);
        assert_eq!(norm, 0.0);
    }

    #[test]
    fn reader_recomputes_norm_and_matches_normalized_model_names() {
        let path = unique_test_path("recompute-norm");
        let mut writer = VecSidecarWriter::new(2, "BGE-Small-En-v1.5.gguf");
        writer
            .add_embedding(1, 0, "Weak orthogonal match", &[0.1, 1.0])
            .expect("add doc 1");
        writer
            .add_embedding(2, 0, "Strong aligned match", &[1.0, 0.0])
            .expect("add doc 2");
        writer.write_to_file(&path).expect("write sidecar");

        // Tamper doc 1's serialized norm to 1e-38 and recompute trailing BLAKE3 to simulate
        // a crafted sidecar attempting cosine score inflation.
        let mut raw = fs::read(&path).expect("read sidecar");
        let model_len = "BGE-Small-En-v1.5.gguf".len();
        let entry0_norm_offset = 8 + 4 + 4 + 2 + model_len + 8 + 2 + 4;
        raw[entry0_norm_offset..entry0_norm_offset + 4].copy_from_slice(&1e-38_f32.to_le_bytes());
        let payload_len = raw.len() - BLAKE3_DIGEST_LEN;
        let new_digest = blake3::hash(&raw[..payload_len]);
        raw[payload_len..].copy_from_slice(new_digest.as_bytes());
        fs::write(&path, &raw).expect("write modified sidecar");

        let reader = VecSidecarReader::open(&path).expect("open sidecar");
        assert_eq!(reader.qvecs_flat.len(), 2 * 2);

        // Doc 2 must still outrank doc 1 because norm was recomputed from qvec.
        let hits = reader.search(&[1.0, 0.0], 2);
        assert_eq!(hits[0].doc_id, 2);
        assert!(hits[0].score > 0.99);
        assert_eq!(hits[1].doc_id, 1);
        assert!(
            hits[1].score < 0.2,
            "recomputed norm should prevent clamping: {}",
            hits[1].score
        );

        // Normalized model matching (including filesystem paths and namespace prefixes).
        assert!(reader.matches_model("bge-small-en-v1.5"));
        assert!(reader.matches_model("bge-small-en-v1.5:latest"));
        assert!(reader.matches_model("  BGE-Small-En-v1.5.gguf  "));
        assert!(reader.matches_model("/mnt/pergamon/models/bge-small-en-v1.5.gguf"));
        assert!(reader.matches_model("BAAI/bge-small-en-v1.5"));
        assert!(reader.matches_model("C:\\models\\bge-small-en-v1.5.gguf:latest"));
        assert!(!reader.matches_model("nomic-embed-text"));
        assert!(!reader.matches_model(""));
        assert!(!reader.matches_model("///"));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn open_rejects_non_regular_file_and_oversized_file() {
        let dir_path = unique_test_path("dir-not-file");
        fs::create_dir_all(&dir_path).expect("create dir");
        let err_dir =
            VecSidecarReader::open(&dir_path).expect_err("directory must not open as sidecar");
        assert!(matches!(err_dir, PergamonError::InvalidPack(_)), "{err_dir:?}");
        let _ = fs::remove_dir_all(&dir_path);

        // Sparse file > MAX_SIDECAR_FILE_BYTES (no actual disk blocks allocated on Linux).
        let huge_path = unique_test_path("huge-sparse");
        {
            let file = fs::File::create(&huge_path).expect("create sparse file");
            file.set_len(MAX_SIDECAR_FILE_BYTES + 1)
                .expect("set sparse len");
        }
        let err_huge =
            VecSidecarReader::open(&huge_path).expect_err("oversized sidecar must be rejected");
        assert!(matches!(err_huge, PergamonError::InvalidPack(_)), "{err_huge:?}");
        let _ = fs::remove_file(&huge_path);
    }
}

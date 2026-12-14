//! Self-contained, random-access, read-only Zstd-paged SQLite VFS container (`.perg.zdb` / `PERGZDB1`).
//!
//! Compresses an entire `.perg` SQLite file in independent fixed-size Zstd chunks so SQLite can
//! execute `SELECT`, `FTS5 MATCH`, and `bm25()` queries directly in place via a custom read-only
//! SQLite VFS (`pergamon_zdb`) without unpacking to disk, while staying losslessly convertible back
//! to a standard `.perg` file and bounded well under the Pi 3 `<64 MiB` RSS budget.
//!
//! # Binary Layout (`PERGZDB1`)
//!
//! 1. **Header (64 bytes, little-endian):**
//!    - `0..10`: `magic` (`b"PERGZDB1\0\x01"`)
//!    - `10..14`: `chunk_size: u32` (power of two in `4096..=1_048_576`, default `65_536`)
//!    - `14..16`: `reserved: u16` (`0`, keeps 8-byte alignment for `raw_size` and exact 64-byte header)
//!    - `16..24`: `raw_size: u64` (exact uncompressed `.perg` SQLite file size)
//!    - `24..28`: `chunk_count: u32` (`raw_size.div_ceil(chunk_size as u64)`)
//!    - `28..32`: `flags: u32` (`0`)
//!    - `32..64`: `raw_blake3: [u8; 32]` (BLAKE3 digest of the full uncompressed `.perg` file)
//! 2. **Compressed Chunk Payloads:**
//!    - `chunk_count` consecutive standard Zstd frames starting at offset `64`.
//!    - Chunk `i` decompresses to `min(chunk_size, raw_size - i * chunk_size)` bytes.
//! 3. **Seek Table & Footer (at EOF):**
//!    - `(chunk_count + 1)` × `u64 LE` file offsets (`offsets[0] == 64`, `offsets[i] < offsets[i + 1]`,
//!      `offsets[chunk_count] == seek_table_offset`).
//!    - `seek_table_offset: u64 LE`
//!    - `footer_magic[8]`: `b"ZDBEND01"`

use std::ffi::{CStr, OsString, c_char, c_int, c_void};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, ffi};

use crate::error::{PergamonError, Result};

/// Name under which the read-only ZDB SQLite VFS is registered.
pub const ZDB_VFS_NAME: &str = "pergamon_zdb";

/// Default uncompressed chunk size in bytes (64 KiB).
pub const DEFAULT_ZDB_CHUNK_SIZE: u32 = 65_536;

/// Default Zstd compression level used by [`pack_zdb`].
pub const DEFAULT_ZDB_LEVEL: i32 = 19;

/// Default minimum disk-space savings percentage required for [`optimize_pack_in_place`] to wrap a
/// `.perg` file in a ZDB container.
pub const DEFAULT_AUTO_ZDB_MIN_SAVINGS_PCT: u8 = 10;

const HEADER_MAGIC: [u8; 10] = *b"PERGZDB1\0\x01";
const FOOTER_MAGIC: [u8; 8] = *b"ZDBEND01";
const HEADER_LEN: usize = 64;
const FOOTER_LEN: usize = 16;
const MIN_FILE_LEN: u64 = (HEADER_LEN + 8 + FOOTER_LEN) as u64;

const MIN_CHUNK_SIZE: u32 = 4096;
const MAX_CHUNK_SIZE: u32 = 1_048_576;

/// Maximum Zstd window log accepted when decompressing chunks (`2^21 = 2 MiB >= MAX_CHUNK_SIZE`).
const MAX_ZSTD_WINDOW_LOG: u32 = 21;

/// Maximum seek table size accepted in bytes (32 MiB = ~4M chunks = ~256 GiB at 64 KiB chunks).
const MAX_SEEK_TABLE_BYTES: u64 = 32 * 1024 * 1024;

/// Per-handle chunk LRU caps: max 16 chunks and max 1 MiB decompressed bytes.
const MAX_CACHED_CHUNKS: usize = 16;
const MAX_CACHE_BYTES: usize = 1024 * 1024;

/// Static NUL-terminated VFS name passed to SQLite.
const ZDB_VFS_NAME_CSTR: &CStr = c"pergamon_zdb";

/// Monotonic counter for unique sibling temporary file names.
static ZDB_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// One-time VFS registration status.
static VFS_REGISTERED: OnceLock<std::result::Result<(), String>> = OnceLock::new();

/// Summary statistics returned by [`pack_zdb`], [`unpack_zdb`], and [`verify_zdb_container`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZdbReport {
    /// Uncompressed `.perg` SQLite file size in bytes.
    pub raw_bytes: u64,
    /// Compressed `.perg.zdb` container size on disk in bytes.
    pub zdb_bytes: u64,
    /// Uncompressed chunk size in bytes.
    pub chunk_size: u32,
    /// Total number of compressed chunks.
    pub chunk_count: u32,
    /// Hex-encoded BLAKE3 digest of the full uncompressed `.perg` file.
    pub blake3_hex: String,
}

/// Summary returned by [`optimize_pack_in_place`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptimizeReport {
    /// Original `.perg` file size in bytes before optimization.
    pub raw_bytes: u64,
    /// Final `.perg` file size in bytes on disk after optimization.
    pub final_bytes: u64,
    /// Whether the file on disk is ZDB-encoded (`true` if wrapped in place or already ZDB).
    pub applied_zdb: bool,
    /// Hex-encoded BLAKE3 digest of the uncompressed `.perg` bytes when newly wrapped, or `None`
    /// if skipped or already ZDB.
    pub blake3_hex: Option<String>,
}

/// Parsed and validated `.perg.zdb` container metadata (header + seek table).
#[derive(Clone, Debug)]
struct ZdbMetadata {
    chunk_size: u32,
    raw_size: u64,
    chunk_count: u32,
    raw_blake3: [u8; 32],
    file_len: u64,
    offsets: Vec<u64>,
}

impl ZdbMetadata {
    fn parse(file: &mut File) -> Result<Self> {
        let file_len = file.metadata()?.len();
        if file_len < MIN_FILE_LEN {
            return Err(PergamonError::InvalidPack(format!(
                "ZDB container too small: {file_len} bytes (minimum {MIN_FILE_LEN})"
            )));
        }

        // Read and validate 64-byte header.
        file.seek(SeekFrom::Start(0))?;
        let mut header = [0u8; HEADER_LEN];
        file.read_exact(&mut header)?;

        if header[0..10] != HEADER_MAGIC {
            return Err(PergamonError::InvalidPack(
                "invalid ZDB header magic".to_owned(),
            ));
        }

        let chunk_size = u32::from_le_bytes([header[10], header[11], header[12], header[13]]);
        validate_chunk_size(chunk_size)?;

        let reserved = u16::from_le_bytes([header[14], header[15]]);
        if reserved != 0 {
            return Err(PergamonError::InvalidPack(format!(
                "unsupported non-zero ZDB reserved header field: {reserved}"
            )));
        }

        let raw_size = u64::from_le_bytes([
            header[16], header[17], header[18], header[19], header[20], header[21], header[22],
            header[23],
        ]);
        let chunk_count = u32::from_le_bytes([header[24], header[25], header[26], header[27]]);
        let flags = u32::from_le_bytes([header[28], header[29], header[30], header[31]]);
        if flags != 0 {
            return Err(PergamonError::InvalidPack(format!(
                "unsupported non-zero ZDB flags: 0x{flags:08X}"
            )));
        }

        let expected_chunks_u64 = raw_size.div_ceil(u64::from(chunk_size));
        let expected_chunks = u32::try_from(expected_chunks_u64).map_err(|_| {
            PergamonError::InvalidPack(format!(
                "ZDB raw_size {raw_size} with chunk_size {chunk_size} exceeds u32 chunk_count"
            ))
        })?;
        if chunk_count != expected_chunks {
            return Err(PergamonError::InvalidPack(format!(
                "ZDB chunk_count mismatch: header has {chunk_count}, expected {expected_chunks} \
                 for raw_size {raw_size} and chunk_size {chunk_size}"
            )));
        }

        let mut raw_blake3 = [0u8; 32];
        raw_blake3.copy_from_slice(&header[32..64]);

        // Read and validate 16-byte footer at EOF.
        let footer_pos = file_len - FOOTER_LEN as u64;
        file.seek(SeekFrom::Start(footer_pos))?;
        let mut footer = [0u8; FOOTER_LEN];
        file.read_exact(&mut footer)?;

        if footer[8..16] != FOOTER_MAGIC {
            return Err(PergamonError::InvalidPack(
                "invalid ZDB footer magic".to_owned(),
            ));
        }

        let seek_table_offset = u64::from_le_bytes([
            footer[0], footer[1], footer[2], footer[3], footer[4], footer[5], footer[6], footer[7],
        ]);

        let offset_count_u64 = u64::from(chunk_count) + 1;
        let seek_table_bytes = offset_count_u64
            .checked_mul(8)
            .ok_or_else(|| PergamonError::InvalidPack("ZDB seek table size overflow".to_owned()))?;
        if seek_table_bytes > MAX_SEEK_TABLE_BYTES {
            return Err(PergamonError::InvalidPack(format!(
                "ZDB seek table size {seek_table_bytes} exceeds maximum {MAX_SEEK_TABLE_BYTES} bytes"
            )));
        }

        if seek_table_offset < HEADER_LEN as u64 {
            return Err(PergamonError::InvalidPack(format!(
                "invalid ZDB seek_table_offset {seek_table_offset} (must be >= {HEADER_LEN})"
            )));
        }

        let expected_end = seek_table_offset
            .checked_add(seek_table_bytes)
            .and_then(|v| v.checked_add(FOOTER_LEN as u64));
        if expected_end != Some(file_len) {
            return Err(PergamonError::InvalidPack(format!(
                "ZDB seek table layout mismatch: seek_table_offset={seek_table_offset}, \
                 seek_table_bytes={seek_table_bytes}, file_len={file_len}"
            )));
        }

        // Stream and validate seek table without allocating a duplicate byte buffer.
        let offset_count = usize::try_from(offset_count_u64).map_err(|_| {
            PergamonError::InvalidPack("ZDB seek table length exceeds usize".to_owned())
        })?;

        file.seek(SeekFrom::Start(seek_table_offset))?;
        let mut reader =
            BufReader::with_capacity(64 * 1024, Read::by_ref(file).take(seek_table_bytes));
        let mut offsets = Vec::with_capacity(offset_count);
        let mut entry = [0u8; 8];
        for _ in 0..offset_count {
            reader.read_exact(&mut entry)?;
            offsets.push(u64::from_le_bytes(entry));
        }

        if offsets.first().copied() != Some(HEADER_LEN as u64) {
            return Err(PergamonError::InvalidPack(format!(
                "invalid ZDB seek table start offset {:?} (expected {HEADER_LEN})",
                offsets.first()
            )));
        }

        for pair in offsets.windows(2) {
            if pair[0] >= pair[1] {
                return Err(PergamonError::InvalidPack(format!(
                    "non-strictly-increasing ZDB seek table offsets: {} >= {}",
                    pair[0], pair[1]
                )));
            }
        }

        if offsets.last().copied() != Some(seek_table_offset) {
            return Err(PergamonError::InvalidPack(format!(
                "invalid ZDB seek table end offset {:?} (expected {seek_table_offset})",
                offsets.last()
            )));
        }

        Ok(Self {
            chunk_size,
            raw_size,
            chunk_count,
            raw_blake3,
            file_len,
            offsets,
        })
    }

    fn expected_chunk_raw_len(&self, chunk_index: u32) -> usize {
        let start = u64::from(chunk_index) * u64::from(self.chunk_size);
        let remaining = self.raw_size.saturating_sub(start);
        remaining.min(u64::from(self.chunk_size)) as usize
    }

    fn chunk_range(&self, chunk_index: u32) -> Result<(u64, u64)> {
        let idx = chunk_index as usize;
        if idx >= self.chunk_count as usize {
            return Err(PergamonError::InvalidPack(format!(
                "ZDB chunk index {chunk_index} out of bounds (chunk_count={})",
                self.chunk_count
            )));
        }
        let start = self.offsets[idx];
        let end = self.offsets[idx + 1];
        Ok((start, end - start))
    }

    fn blake3_hex(&self) -> String {
        blake3::Hash::from_bytes(self.raw_blake3)
            .to_hex()
            .to_string()
    }
}

/// Validates that `chunk_size` is a power of two within `4096..=1_048_576`.
fn validate_chunk_size(chunk_size: u32) -> Result<()> {
    if !(MIN_CHUNK_SIZE..=MAX_CHUNK_SIZE).contains(&chunk_size) || !chunk_size.is_power_of_two() {
        return Err(PergamonError::InvalidPack(format!(
            "invalid ZDB chunk_size {chunk_size}: must be a power of two in \
             {MIN_CHUNK_SIZE}..={MAX_CHUNK_SIZE}"
        )));
    }
    Ok(())
}

/// Encodes the 64-byte `PERGZDB1` header.
fn encode_header(
    chunk_size: u32,
    raw_size: u64,
    chunk_count: u32,
    raw_blake3: &[u8; 32],
) -> [u8; HEADER_LEN] {
    let mut header = [0u8; HEADER_LEN];
    header[0..10].copy_from_slice(&HEADER_MAGIC);
    header[10..14].copy_from_slice(&chunk_size.to_le_bytes());
    // bytes 14..16: reserved u16 = 0
    header[16..24].copy_from_slice(&raw_size.to_le_bytes());
    header[24..28].copy_from_slice(&chunk_count.to_le_bytes());
    // bytes 28..32: flags u32 = 0
    header[32..64].copy_from_slice(raw_blake3);
    header
}

/// Builds a unique hidden sibling temp path next to `target` (e.g. `.<filename>.<tag>-<pid>-<seq>.tmp`).
fn sibling_temp_path(target: &Path, tag: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = ZDB_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = OsString::from(".");
    name.push(
        target
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("pergamon")),
    );
    name.push(format!(".{tag}-{pid}-{seq}.tmp"));
    match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

/// Maximum number of `AlreadyExists` retries when creating a sibling temporary file.
const MAX_TEMP_CREATE_ATTEMPTS: usize = 64;

/// RAII guard that removes a sibling temporary file unless [`Self::commit`] succeeds.
struct TempFileGuard {
    path: PathBuf,
    committed: bool,
}

impl TempFileGuard {
    fn create_sibling(target: &Path, tag: &str) -> Result<(Self, File)> {
        let mut last_err = None;
        for _ in 0..MAX_TEMP_CREATE_ATTEMPTS {
            let path = sibling_temp_path(target, tag);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    return Ok((
                        Self {
                            path,
                            committed: false,
                        },
                        file,
                    ));
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    last_err = Some(err);
                }
                Err(err) => return Err(err.into()),
            }
        }
        Err(last_err
            .unwrap_or_else(|| {
                io::Error::new(
                    ErrorKind::AlreadyExists,
                    "exhausted sibling temp file attempts",
                )
            })
            .into())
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
        }
    }
}

/// Reads up to `buf.len()` bytes, retrying on `EINTR`, returning `0` only at EOF.
fn read_full_chunk(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

/// Decompresses a single ZDB chunk with strict output-size and Zstd window bounds.
///
/// Rejects zip-bomb expansion, truncated output, corrupt frames, and unconsumed trailing bytes.
fn decompress_chunk_from_file(
    file: &mut File,
    chunk_index: u32,
    comp_start: u64,
    comp_len: u64,
    expected_len: usize,
) -> Result<Vec<u8>> {
    if comp_len == 0 {
        return Err(PergamonError::Compression(format!(
            "ZDB chunk {chunk_index} has zero compressed length"
        )));
    }

    file.seek(SeekFrom::Start(comp_start))?;
    let limited = Read::by_ref(file).take(comp_len);
    let mut decoder = zstd::stream::read::Decoder::new(limited).map_err(|err| {
        PergamonError::Compression(format!(
            "failed to initialize Zstd decoder for ZDB chunk {chunk_index}: {err}"
        ))
    })?;
    decoder.window_log_max(MAX_ZSTD_WINDOW_LOG).map_err(|err| {
        PergamonError::Compression(format!(
            "failed to configure Zstd window limit for ZDB chunk {chunk_index}: {err}"
        ))
    })?;

    let mut out = vec![0u8; expected_len];
    let n = read_full_chunk(&mut decoder, &mut out).map_err(|err| {
        PergamonError::Compression(format!(
            "failed to decompress ZDB chunk {chunk_index}: {err}"
        ))
    })?;
    if n < expected_len {
        return Err(PergamonError::Compression(format!(
            "ZDB chunk {chunk_index} truncated: expected {expected_len} bytes, got {n}"
        )));
    }

    let mut extra = [0u8; 1];
    let extra_read = read_full_chunk(&mut decoder, &mut extra).map_err(|err| {
        PergamonError::Compression(format!(
            "failed to decompress ZDB chunk {chunk_index}: {err}"
        ))
    })?;
    if extra_read > 0 {
        return Err(PergamonError::Compression(format!(
            "ZDB chunk {chunk_index} expanded beyond expected {expected_len} bytes \
             (possible zip bomb or tampered raw_size)"
        )));
    }

    debug_assert_eq!(out.capacity(), expected_len);

    // Ensure the entire compressed slice was consumed with no trailing garbage bytes.
    let buf_reader = decoder.finish();
    let remaining_buffered = buf_reader.buffer().len();
    let remaining_take = buf_reader.into_inner().limit();
    if remaining_buffered != 0 || remaining_take != 0 {
        return Err(PergamonError::Compression(format!(
            "ZDB chunk {chunk_index} has {} unconsumed trailing bytes",
            remaining_buffered as u64 + remaining_take
        )));
    }

    Ok(out)
}

/// Returns `Ok(true)` if `path` starts with the 10-byte `PERGZDB1\0\x01` container magic,
/// `Ok(false)` if the file is shorter than 10 bytes or does not match, or `Err` on I/O error.
pub fn is_zdb_file(path: &Path) -> Result<bool> {
    let mut file = File::open(path)?;
    let mut magic = [0u8; HEADER_MAGIC.len()];
    let read = read_full_chunk(&mut file, &mut magic)?;
    if read < HEADER_MAGIC.len() {
        return Ok(false);
    }
    Ok(magic == HEADER_MAGIC)
}

/// Streams `input_perg` into an exclusively-created hidden sibling temp file next to
/// `sibling_target`, syncing it before returning the RAII [`TempFileGuard`] and [`ZdbReport`].
fn pack_zdb_to_sibling_temp(
    input_perg: &Path,
    sibling_target: &Path,
    tag: &str,
    zstd_level: i32,
    chunk_size: u32,
) -> Result<(TempFileGuard, ZdbReport)> {
    validate_chunk_size(chunk_size)?;

    let mut in_file = File::open(input_perg)?;
    let (guard, mut out_file) = TempFileGuard::create_sibling(sibling_target, tag)?;

    // Reserve 64-byte header slot.
    out_file.write_all(&[0u8; HEADER_LEN])?;

    let mut compressor = zstd::bulk::Compressor::new(zstd_level).map_err(|err| {
        PergamonError::Compression(format!(
            "failed to create Zstd compressor at level {zstd_level}: {err}"
        ))
    })?;
    compressor.include_checksum(true).map_err(|err| {
        PergamonError::Compression(format!("failed to enable Zstd frame checksum: {err}"))
    })?;

    let mut hasher = blake3::Hasher::new();
    let mut offsets: Vec<u64> = Vec::new();
    offsets.push(HEADER_LEN as u64);

    let mut current_offset = HEADER_LEN as u64;
    let mut raw_size: u64 = 0;
    let mut chunk_buf = vec![0u8; chunk_size as usize];

    loop {
        let n = read_full_chunk(&mut in_file, &mut chunk_buf)?;
        if n == 0 {
            break;
        }
        let slice = &chunk_buf[..n];
        hasher.update(slice);
        raw_size = raw_size
            .checked_add(n as u64)
            .ok_or_else(|| PergamonError::InvalidPack("input file size overflow".to_owned()))?;

        let compressed = compressor.compress(slice).map_err(|err| {
            PergamonError::Compression(format!(
                "failed to compress ZDB chunk {}: {err}",
                offsets.len() - 1
            ))
        })?;
        out_file.write_all(&compressed)?;

        current_offset = current_offset
            .checked_add(compressed.len() as u64)
            .ok_or_else(|| PergamonError::InvalidPack("ZDB file offset overflow".to_owned()))?;
        offsets.push(current_offset);
    }

    let chunk_count_usize = offsets.len() - 1;
    let chunk_count = u32::try_from(chunk_count_usize).map_err(|_| {
        PergamonError::InvalidPack(format!("chunk_count {chunk_count_usize} exceeds u32::MAX"))
    })?;
    debug_assert_eq!(
        u64::from(chunk_count),
        raw_size.div_ceil(u64::from(chunk_size))
    );

    // Write seek table and 16-byte footer.
    let seek_table_offset = current_offset;
    {
        let mut tail_writer = BufWriter::new(&mut out_file);
        for off in &offsets {
            tail_writer.write_all(&off.to_le_bytes())?;
        }
        tail_writer.write_all(&seek_table_offset.to_le_bytes())?;
        tail_writer.write_all(&FOOTER_MAGIC)?;
        tail_writer.flush()?;
    }

    let seek_table_bytes = (offsets.len() as u64) * 8;
    let zdb_bytes = seek_table_offset + seek_table_bytes + FOOTER_LEN as u64;

    let hash = hasher.finalize();
    let raw_blake3 = *hash.as_bytes();
    let blake3_hex = hash.to_hex().to_string();

    // Patch finalized 64-byte header at offset 0.
    let header = encode_header(chunk_size, raw_size, chunk_count, &raw_blake3);
    out_file.seek(SeekFrom::Start(0))?;
    out_file.write_all(&header)?;
    out_file.sync_all()?;

    drop(out_file);
    drop(in_file);

    Ok((
        guard,
        ZdbReport {
            raw_bytes: raw_size,
            zdb_bytes,
            chunk_size,
            chunk_count,
            blake3_hex,
        },
    ))
}

/// Compresses `input_perg` into a random-access `.perg.zdb` (`PERGZDB1`) container at `output_zdb`.
///
/// Streams the input in `chunk_size` slices, computes the full uncompressed BLAKE3 digest,
/// writes to a hidden sibling temporary file with RAII cleanup, calls `sync_all()`, and atomically
/// renames into `output_zdb`.
pub fn pack_zdb(
    input_perg: &Path,
    output_zdb: &Path,
    zstd_level: i32,
    chunk_size: u32,
) -> Result<ZdbReport> {
    let (guard, report) =
        pack_zdb_to_sibling_temp(input_perg, output_zdb, "zdb-pack", zstd_level, chunk_size)?;
    guard.commit(output_zdb)?;
    Ok(report)
}

/// Automatically optimizes a `.perg` pack file in place by wrapping it in a ZDB container if and
/// only if doing so saves at least `min_savings_pct` percent of disk space.
///
/// - If `perg_path` is already a ZDB container, returns immediately with `applied_zdb: true` and
///   `blake3_hex: None` without rewriting the file.
/// - Otherwise packs `perg_path` directly into an exclusively-created hidden sibling temp file,
///   checks whether the compressed size meets the savings threshold using overflow-safe `u128`
///   arithmetic, and atomically renames the temp file over `perg_path` if so.
/// - If the savings threshold is not met (or on any error), the temporary file is removed and
///   `perg_path` is left untouched as plain SQLite.
pub fn optimize_pack_in_place(
    perg_path: &Path,
    zstd_level: i32,
    chunk_size: u32,
    min_savings_pct: u8,
) -> Result<OptimizeReport> {
    let raw_bytes = std::fs::metadata(perg_path)?.len();
    if is_zdb_file(perg_path)? {
        return Ok(OptimizeReport {
            raw_bytes,
            final_bytes: raw_bytes,
            applied_zdb: true,
            blake3_hex: None,
        });
    }

    let (guard, report) =
        pack_zdb_to_sibling_temp(perg_path, perg_path, "zdb-opt", zstd_level, chunk_size)?;

    let saved_enough = report.zdb_bytes < report.raw_bytes
        && u128::from(report.zdb_bytes) * 100
            <= u128::from(report.raw_bytes)
                * u128::from(100u8.saturating_sub(min_savings_pct.min(100)));

    if saved_enough {
        guard.commit(perg_path)?;
        Ok(OptimizeReport {
            raw_bytes: report.raw_bytes,
            final_bytes: report.zdb_bytes,
            applied_zdb: true,
            blake3_hex: Some(report.blake3_hex),
        })
    } else {
        drop(guard);
        Ok(OptimizeReport {
            raw_bytes: report.raw_bytes,
            final_bytes: report.raw_bytes,
            applied_zdb: false,
            blake3_hex: None,
        })
    }
}

/// Decompresses and verifies a `.perg.zdb` container back into a standard `.perg` SQLite file.
///
/// Validates the header, footer, seek table, bounded per-chunk decompression, and full `raw_blake3`
/// before calling `sync_all()` and atomically renaming into `output_perg`. On any failure, no
/// partial output file is left behind.
pub fn unpack_zdb(input_zdb: &Path, output_perg: &Path) -> Result<ZdbReport> {
    let mut in_file = File::open(input_zdb)?;
    let meta = ZdbMetadata::parse(&mut in_file)?;

    let (guard, out_file) = TempFileGuard::create_sibling(output_perg, "zdb-unpack")?;
    let mut out_writer = BufWriter::new(out_file);

    let mut hasher = blake3::Hasher::new();
    let mut total_written: u64 = 0;

    for chunk_idx in 0..meta.chunk_count {
        let expected_len = meta.expected_chunk_raw_len(chunk_idx);
        let (comp_start, comp_len) = meta.chunk_range(chunk_idx)?;
        let raw = decompress_chunk_from_file(
            &mut in_file,
            chunk_idx,
            comp_start,
            comp_len,
            expected_len,
        )?;
        hasher.update(&raw);
        out_writer.write_all(&raw)?;
        total_written += raw.len() as u64;
    }

    if total_written != meta.raw_size {
        return Err(PergamonError::InvalidPack(format!(
            "ZDB unpacked size mismatch: expected {}, got {total_written}",
            meta.raw_size
        )));
    }

    let actual_hash = hasher.finalize();
    if actual_hash.as_bytes() != &meta.raw_blake3 {
        return Err(PergamonError::IntegrityMismatch {
            target: input_zdb.display().to_string(),
            expected: meta.blake3_hex(),
            actual: actual_hash.to_hex().to_string(),
        });
    }

    let out_file = out_writer.into_inner().map_err(|err| err.into_error())?;
    out_file.sync_all()?;
    drop(out_file);
    drop(in_file);

    guard.commit(output_perg)?;

    Ok(ZdbReport {
        raw_bytes: meta.raw_size,
        zdb_bytes: meta.file_len,
        chunk_size: meta.chunk_size,
        chunk_count: meta.chunk_count,
        blake3_hex: meta.blake3_hex(),
    })
}

/// Verifies the header, footer, seek table, every compressed chunk (strictly bounded), and full
/// `raw_blake3` digest of a `.perg.zdb` container without writing anything to disk.
pub fn verify_zdb_container(path: &Path) -> Result<ZdbReport> {
    let mut file = File::open(path)?;
    let meta = ZdbMetadata::parse(&mut file)?;

    let mut hasher = blake3::Hasher::new();
    let mut total_bytes: u64 = 0;

    for chunk_idx in 0..meta.chunk_count {
        let expected_len = meta.expected_chunk_raw_len(chunk_idx);
        let (comp_start, comp_len) = meta.chunk_range(chunk_idx)?;
        let raw =
            decompress_chunk_from_file(&mut file, chunk_idx, comp_start, comp_len, expected_len)?;
        hasher.update(&raw);
        total_bytes += raw.len() as u64;
    }

    if total_bytes != meta.raw_size {
        return Err(PergamonError::InvalidPack(format!(
            "ZDB verified size mismatch: expected {}, got {total_bytes}",
            meta.raw_size
        )));
    }

    let actual_hash = hasher.finalize();
    if actual_hash.as_bytes() != &meta.raw_blake3 {
        return Err(PergamonError::IntegrityMismatch {
            target: path.display().to_string(),
            expected: meta.blake3_hex(),
            actual: actual_hash.to_hex().to_string(),
        });
    }

    Ok(ZdbReport {
        raw_bytes: meta.raw_size,
        zdb_bytes: meta.file_len,
        chunk_size: meta.chunk_size,
        chunk_count: meta.chunk_count,
        blake3_hex: meta.blake3_hex(),
    })
}

/// Opens a `.perg.zdb` container directly as a read-only SQLite [`Connection`] via the
/// `pergamon_zdb` VFS without unpacking to disk.
pub fn open_zdb_readonly(path: &Path, cache_kb: usize) -> Result<Connection> {
    ensure_vfs_registered()?;

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags_and_vfs(path, flags, ZDB_VFS_NAME)?;
    let cache_kb_capped = u64::try_from(cache_kb)
        .unwrap_or(u64::MAX)
        .min(i32::MAX as u64);
    conn.execute_batch(&format!(
        "PRAGMA cache_size = -{cache_kb_capped};\n\
         PRAGMA query_only = ON;"
    ))?;
    Ok(conn)
}

// ============================================================================
// Bounded Per-Handle Chunk LRU Cache
// ============================================================================

/// Strictly bounded LRU cache of decompressed ZDB chunks (max 16 chunks, max 1 MiB).
struct ChunkLruCache {
    max_chunks: usize,
    max_bytes: usize,
    current_bytes: usize,
    /// Entries ordered from least-recently-used (`index 0`) to most-recently-used (`last`).
    entries: Vec<(u32, Vec<u8>)>,
}

impl ChunkLruCache {
    fn new(max_chunks: usize, max_bytes: usize) -> Self {
        Self {
            max_chunks,
            max_bytes,
            current_bytes: 0,
            entries: Vec::with_capacity(max_chunks.min(MAX_CACHED_CHUNKS)),
        }
    }

    fn position(&self, chunk_idx: u32) -> Option<usize> {
        self.entries.iter().position(|(idx, _)| *idx == chunk_idx)
    }

    fn touch_and_get(&mut self, pos: usize) -> &[u8] {
        let last = self.entries.len() - 1;
        if pos != last {
            let entry = self.entries.remove(pos);
            self.entries.push(entry);
        }
        &self.entries[last].1
    }

    fn insert_and_get(&mut self, chunk_idx: u32, data: Vec<u8>) -> &[u8] {
        if let Some(pos) = self.position(chunk_idx) {
            let (_, old) = self.entries.remove(pos);
            self.current_bytes = self.current_bytes.saturating_sub(old.capacity());
        }

        let new_bytes = data.capacity();
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_chunks
                || self.current_bytes.saturating_add(new_bytes) > self.max_bytes)
        {
            let (_, evicted) = self.entries.remove(0);
            self.current_bytes = self.current_bytes.saturating_sub(evicted.capacity());
        }

        self.current_bytes = self.current_bytes.saturating_add(new_bytes);
        self.entries.push((chunk_idx, data));
        &self.entries.last().expect("just pushed").1
    }

    #[cfg(test)]
    fn stats(&self) -> (usize, usize) {
        (self.entries.len(), self.current_bytes)
    }

    #[cfg(test)]
    fn total_capacity(&self) -> usize {
        self.entries.iter().map(|(_, v)| v.capacity()).sum()
    }
}

// ============================================================================
// Custom Read-Only SQLite VFS (`pergamon_zdb`)
// ============================================================================

/// Rust-side open file state attached to each [`ZdbSqliteFile`].
struct ZdbFileHandle {
    file: File,
    meta: ZdbMetadata,
    cache: ChunkLruCache,
}

impl ZdbFileHandle {
    fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let meta = ZdbMetadata::parse(&mut file)?;
        Ok(Self {
            file,
            meta,
            cache: ChunkLruCache::new(MAX_CACHED_CHUNKS, MAX_CACHE_BYTES),
        })
    }

    fn get_chunk(&mut self, chunk_idx: u32) -> Result<&[u8]> {
        if let Some(pos) = self.cache.position(chunk_idx) {
            return Ok(self.cache.touch_and_get(pos));
        }

        let expected_len = self.meta.expected_chunk_raw_len(chunk_idx);
        let (comp_start, comp_len) = self.meta.chunk_range(chunk_idx)?;
        let data = decompress_chunk_from_file(
            &mut self.file,
            chunk_idx,
            comp_start,
            comp_len,
            expected_len,
        )?;
        Ok(self.cache.insert_and_get(chunk_idx, data))
    }

    fn read_at(&mut self, offset: u64, out: &mut [u8]) -> c_int {
        if out.is_empty() {
            return ffi::SQLITE_OK;
        }

        let raw_size = self.meta.raw_size;
        if offset >= raw_size {
            out.fill(0);
            return ffi::SQLITE_IOERR_SHORT_READ;
        }

        let avail = (raw_size - offset).min(out.len() as u64) as usize;
        let short_read = avail < out.len();
        let chunk_size = u64::from(self.meta.chunk_size);

        let mut written = 0usize;
        while written < avail {
            let cur_off = offset + written as u64;
            let Ok(chunk_idx) = u32::try_from(cur_off / chunk_size) else {
                return ffi::SQLITE_IOERR_READ;
            };
            let in_chunk_off = (cur_off % chunk_size) as usize;
            let Ok(chunk) = self.get_chunk(chunk_idx) else {
                return ffi::SQLITE_IOERR_READ;
            };
            let chunk_avail = chunk.len().saturating_sub(in_chunk_off);
            let to_copy = (avail - written).min(chunk_avail);
            if to_copy == 0 {
                return ffi::SQLITE_IOERR_READ;
            }
            out[written..written + to_copy]
                .copy_from_slice(&chunk[in_chunk_off..in_chunk_off + to_copy]);
            written += to_copy;
        }

        if short_read {
            out[avail..].fill(0);
            ffi::SQLITE_IOERR_SHORT_READ
        } else {
            ffi::SQLITE_OK
        }
    }
}

/// SQLite `sqlite3_file` subclass for the `pergamon_zdb` VFS.
#[repr(C)]
struct ZdbSqliteFile {
    base: ffi::sqlite3_file,
    state: *mut ZdbFileHandle,
}

static ZDB_IO_METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(zdb_x_close),
    xRead: Some(zdb_x_read),
    xWrite: Some(zdb_x_write),
    xTruncate: Some(zdb_x_truncate),
    xSync: Some(zdb_x_sync),
    xFileSize: Some(zdb_x_file_size),
    xLock: Some(zdb_x_lock),
    xUnlock: Some(zdb_x_unlock),
    xCheckReservedLock: Some(zdb_x_check_reserved_lock),
    xFileControl: Some(zdb_x_file_control),
    xSectorSize: Some(zdb_x_sector_size),
    xDeviceCharacteristics: Some(zdb_x_device_characteristics),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
};

/// Registers the `pergamon_zdb` SQLite VFS once per process.
fn ensure_vfs_registered() -> Result<()> {
    let status = VFS_REGISTERED.get_or_init(|| {
        // SAFETY: `sqlite3_initialize`, `sqlite3_vfs_find`, and `sqlite3_vfs_register` are
        // thread-safe SQLite C APIs. The leaked `sqlite3_vfs` lives for `'static`, matching
        // SQLite's requirement that registered VFS structs remain valid until process exit.
        unsafe {
            let init_rc = ffi::sqlite3_initialize();
            if init_rc != ffi::SQLITE_OK {
                return Err(format!("sqlite3_initialize failed with rc={init_rc}"));
            }

            let default_vfs = ffi::sqlite3_vfs_find(std::ptr::null());
            if default_vfs.is_null() {
                return Err("sqlite3_vfs_find returned null default VFS".to_owned());
            }

            let sz_zdb_file = c_int::try_from(std::mem::size_of::<ZdbSqliteFile>())
                .map_err(|_| "ZdbSqliteFile exceeds c_int".to_owned())?;
            let sz_os_file = sz_zdb_file.max((*default_vfs).szOsFile);
            let mx_pathname = (*default_vfs).mxPathname;

            let vfs = Box::new(ffi::sqlite3_vfs {
                iVersion: 2,
                szOsFile: sz_os_file,
                mxPathname: mx_pathname,
                pNext: std::ptr::null_mut(),
                zName: ZDB_VFS_NAME_CSTR.as_ptr(),
                pAppData: default_vfs.cast::<c_void>(),
                xOpen: Some(zdb_x_open),
                xDelete: Some(zdb_x_delete),
                xAccess: Some(zdb_x_access),
                xFullPathname: Some(zdb_x_full_pathname),
                xDlOpen: None,
                xDlError: None,
                xDlSym: None,
                xDlClose: None,
                xRandomness: Some(zdb_x_randomness),
                xSleep: Some(zdb_x_sleep),
                xCurrentTime: Some(zdb_x_current_time),
                xGetLastError: Some(zdb_x_get_last_error),
                xCurrentTimeInt64: Some(zdb_x_current_time_int64),
                xSetSystemCall: None,
                xGetSystemCall: None,
                xNextSystemCall: None,
            });

            let vfs_ptr = Box::into_raw(vfs);
            let rc = ffi::sqlite3_vfs_register(vfs_ptr, 0);
            if rc != ffi::SQLITE_OK {
                drop(Box::from_raw(vfs_ptr));
                return Err(format!("sqlite3_vfs_register failed with rc={rc}"));
            }
            Ok(())
        }
    });

    match status {
        Ok(()) => Ok(()),
        Err(msg) => Err(PergamonError::InvalidPack(msg.clone())),
    }
}

/// Converts a C path string from SQLite into a `PathBuf`.
///
/// # Safety
/// `z_name` must be a valid non-null NUL-terminated C string.
unsafe fn c_path_to_pathbuf(z_name: *const c_char) -> Option<PathBuf> {
    let bytes = unsafe { CStr::from_ptr(z_name) }.to_bytes();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(PathBuf::from)
    }
}

/// Extracts `&mut ZdbFileHandle` from a `sqlite3_file` pointer if both pointers are non-null.
///
/// # Safety
/// `p_file` must point to an initialized [`ZdbSqliteFile`] created by [`zdb_x_open`].
unsafe fn handle_mut<'a>(p_file: *mut ffi::sqlite3_file) -> Option<&'a mut ZdbFileHandle> {
    if p_file.is_null() {
        return None;
    }
    let zdb_file = p_file.cast::<ZdbSqliteFile>();
    let state = unsafe { (*zdb_file).state };
    if state.is_null() {
        return None;
    }
    Some(unsafe { &mut *state })
}

unsafe extern "C" fn zdb_x_open(
    p_vfs: *mut ffi::sqlite3_vfs,
    z_name: *const c_char,
    p_file: *mut ffi::sqlite3_file,
    flags: c_int,
    p_out_flags: *mut c_int,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if p_file.is_null() {
            return ffi::SQLITE_CANTOPEN;
        }

        // Always clear pMethods and state up front so SQLite never calls xClose on an
        // uninitialized handle if xOpen returns an error.
        let zdb_file = p_file.cast::<ZdbSqliteFile>();
        unsafe {
            (*zdb_file).base.pMethods = std::ptr::null();
            (*zdb_file).state = std::ptr::null_mut();
        }

        // Delegate anonymous/ephemeral/sorter temporary file opens directly to the default OS VFS
        // so large ORDER BY sorts (VdbeSorter) and DISTINCT/GROUP BY temp B-trees (OP_OpenEphemeral)
        // can spill to disk cleanly under small page caches.
        const TEMP_OPEN_FLAGS: c_int = ffi::SQLITE_OPEN_TEMP_DB
            | ffi::SQLITE_OPEN_TRANSIENT_DB
            | ffi::SQLITE_OPEN_TEMP_JOURNAL
            | ffi::SQLITE_OPEN_SUBJOURNAL;
        if z_name.is_null() || (flags & TEMP_OPEN_FLAGS) != 0 {
            if p_vfs.is_null() {
                return ffi::SQLITE_CANTOPEN;
            }
            let default_vfs = unsafe { (*p_vfs).pAppData.cast::<ffi::sqlite3_vfs>() };
            if default_vfs.is_null() {
                return ffi::SQLITE_CANTOPEN;
            }
            let Some(open_fn) = (unsafe { (*default_vfs).xOpen }) else {
                return ffi::SQLITE_CANTOPEN;
            };
            return unsafe { open_fn(default_vfs, z_name, p_file, flags, p_out_flags) };
        }

        if (flags & (ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE)) != 0 {
            return ffi::SQLITE_READONLY;
        }

        let Some(path) = (unsafe { c_path_to_pathbuf(z_name) }) else {
            return ffi::SQLITE_CANTOPEN;
        };

        let Ok(handle) = ZdbFileHandle::open(&path) else {
            return ffi::SQLITE_CANTOPEN;
        };

        let boxed = Box::into_raw(Box::new(handle));
        unsafe {
            (*zdb_file).state = boxed;
            (*zdb_file).base.pMethods = &ZDB_IO_METHODS;
            if !p_out_flags.is_null() {
                *p_out_flags = (flags & !(ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE))
                    | ffi::SQLITE_OPEN_READONLY;
            }
        }
        ffi::SQLITE_OK
    }));

    res.unwrap_or(ffi::SQLITE_CANTOPEN)
}

unsafe extern "C" fn zdb_x_close(p_file: *mut ffi::sqlite3_file) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if p_file.is_null() {
            return ffi::SQLITE_OK;
        }
        let zdb_file = p_file.cast::<ZdbSqliteFile>();
        unsafe {
            let state = (*zdb_file).state;
            (*zdb_file).state = std::ptr::null_mut();
            (*zdb_file).base.pMethods = std::ptr::null();
            if !state.is_null() {
                drop(Box::from_raw(state));
            }
        }
        ffi::SQLITE_OK
    }));

    res.unwrap_or(ffi::SQLITE_IOERR_CLOSE)
}

unsafe extern "C" fn zdb_x_read(
    p_file: *mut ffi::sqlite3_file,
    z_buf: *mut c_void,
    i_amt: c_int,
    i_ofst: ffi::sqlite3_int64,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if i_amt < 0 || i_ofst < 0 {
            return ffi::SQLITE_IOERR_READ;
        }
        if i_amt == 0 {
            return ffi::SQLITE_OK;
        }
        if z_buf.is_null() {
            return ffi::SQLITE_IOERR_READ;
        }
        let Some(handle) = (unsafe { handle_mut(p_file) }) else {
            return ffi::SQLITE_IOERR_READ;
        };
        let out = unsafe { std::slice::from_raw_parts_mut(z_buf.cast::<u8>(), i_amt as usize) };
        handle.read_at(i_ofst as u64, out)
    }));

    res.unwrap_or(ffi::SQLITE_IOERR_READ)
}

unsafe extern "C" fn zdb_x_write(
    _p_file: *mut ffi::sqlite3_file,
    _z_buf: *const c_void,
    _i_amt: c_int,
    _i_ofst: ffi::sqlite3_int64,
) -> c_int {
    ffi::SQLITE_READONLY
}

unsafe extern "C" fn zdb_x_truncate(
    _p_file: *mut ffi::sqlite3_file,
    _size: ffi::sqlite3_int64,
) -> c_int {
    ffi::SQLITE_READONLY
}

unsafe extern "C" fn zdb_x_sync(_p_file: *mut ffi::sqlite3_file, _flags: c_int) -> c_int {
    ffi::SQLITE_READONLY
}

unsafe extern "C" fn zdb_x_file_size(
    p_file: *mut ffi::sqlite3_file,
    p_size: *mut ffi::sqlite3_int64,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if p_size.is_null() {
            return ffi::SQLITE_IOERR_FSTAT;
        }
        let Some(handle) = (unsafe { handle_mut(p_file) }) else {
            return ffi::SQLITE_IOERR_FSTAT;
        };
        let Ok(size) = ffi::sqlite3_int64::try_from(handle.meta.raw_size) else {
            return ffi::SQLITE_IOERR_FSTAT;
        };
        unsafe {
            *p_size = size;
        }
        ffi::SQLITE_OK
    }));

    res.unwrap_or(ffi::SQLITE_IOERR_FSTAT)
}

unsafe extern "C" fn zdb_x_lock(_p_file: *mut ffi::sqlite3_file, _e_lock: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn zdb_x_unlock(_p_file: *mut ffi::sqlite3_file, _e_lock: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn zdb_x_check_reserved_lock(
    _p_file: *mut ffi::sqlite3_file,
    p_res_out: *mut c_int,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if p_res_out.is_null() {
            return ffi::SQLITE_IOERR_CHECKRESERVEDLOCK;
        }
        unsafe {
            *p_res_out = 0;
        }
        ffi::SQLITE_OK
    }));

    res.unwrap_or(ffi::SQLITE_IOERR_CHECKRESERVEDLOCK)
}

unsafe extern "C" fn zdb_x_file_control(
    _p_file: *mut ffi::sqlite3_file,
    op: c_int,
    p_arg: *mut c_void,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if op == ffi::SQLITE_FCNTL_MMAP_SIZE {
            if p_arg.is_null() {
                return ffi::SQLITE_ERROR;
            }
            unsafe {
                p_arg.cast::<ffi::sqlite3_int64>().write_unaligned(0);
            }
            return ffi::SQLITE_OK;
        }
        ffi::SQLITE_NOTFOUND
    }));

    res.unwrap_or(ffi::SQLITE_ERROR)
}

unsafe extern "C" fn zdb_x_sector_size(p_file: *mut ffi::sqlite3_file) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        let Some(handle) = (unsafe { handle_mut(p_file) }) else {
            return 4096;
        };
        c_int::try_from(handle.meta.chunk_size).unwrap_or(4096)
    }));

    res.unwrap_or(4096)
}

unsafe extern "C" fn zdb_x_device_characteristics(_p_file: *mut ffi::sqlite3_file) -> c_int {
    ffi::SQLITE_IOCAP_IMMUTABLE
}

unsafe extern "C" fn zdb_x_delete(
    _p_vfs: *mut ffi::sqlite3_vfs,
    _z_name: *const c_char,
    _sync_dir: c_int,
) -> c_int {
    ffi::SQLITE_READONLY
}

unsafe extern "C" fn zdb_x_access(
    _p_vfs: *mut ffi::sqlite3_vfs,
    z_name: *const c_char,
    flags: c_int,
    p_res_out: *mut c_int,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if z_name.is_null() || p_res_out.is_null() {
            return ffi::SQLITE_IOERR_ACCESS;
        }

        let name_bytes = unsafe { CStr::from_ptr(z_name) }.to_bytes();
        if name_bytes.ends_with(b"-journal")
            || name_bytes.ends_with(b"-wal")
            || name_bytes.ends_with(b"-shm")
        {
            unsafe {
                *p_res_out = 0;
            }
            return ffi::SQLITE_OK;
        }

        if flags == ffi::SQLITE_ACCESS_READWRITE {
            unsafe {
                *p_res_out = 0;
            }
            return ffi::SQLITE_OK;
        }

        let exists = unsafe { c_path_to_pathbuf(z_name) }
            .map(|p| p.exists())
            .unwrap_or(false);
        unsafe {
            *p_res_out = c_int::from(exists);
        }
        ffi::SQLITE_OK
    }));

    res.unwrap_or(ffi::SQLITE_IOERR_ACCESS)
}

unsafe extern "C" fn zdb_x_full_pathname(
    p_vfs: *mut ffi::sqlite3_vfs,
    z_name: *const c_char,
    n_out: c_int,
    z_out: *mut c_char,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if z_name.is_null() || z_out.is_null() || n_out <= 0 {
            return ffi::SQLITE_CANTOPEN;
        }

        if !p_vfs.is_null() {
            let default_vfs = unsafe { (*p_vfs).pAppData.cast::<ffi::sqlite3_vfs>() };
            if !default_vfs.is_null()
                && let Some(full_pathname_fn) = unsafe { (*default_vfs).xFullPathname }
            {
                return unsafe { full_pathname_fn(default_vfs, z_name, n_out, z_out) };
            }
        }

        let Some(input_path) = (unsafe { c_path_to_pathbuf(z_name) }) else {
            return ffi::SQLITE_CANTOPEN;
        };

        let resolved = std::fs::canonicalize(&input_path).unwrap_or_else(|_| {
            if input_path.is_absolute() {
                input_path
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(&input_path))
                    .unwrap_or(input_path)
            }
        });

        #[cfg(unix)]
        let resolved_bytes: Vec<u8> = {
            use std::os::unix::ffi::OsStrExt;
            resolved.as_os_str().as_bytes().to_vec()
        };
        #[cfg(not(unix))]
        let resolved_bytes: Vec<u8> = match resolved.to_str() {
            Some(s) => s.as_bytes().to_vec(),
            None => return ffi::SQLITE_CANTOPEN,
        };

        if resolved_bytes.contains(&0) || resolved_bytes.len() >= n_out as usize {
            return ffi::SQLITE_CANTOPEN;
        }

        unsafe {
            std::ptr::copy_nonoverlapping(
                resolved_bytes.as_ptr().cast::<c_char>(),
                z_out,
                resolved_bytes.len(),
            );
            *z_out.add(resolved_bytes.len()) = 0;
        }
        ffi::SQLITE_OK
    }));

    res.unwrap_or(ffi::SQLITE_CANTOPEN)
}

unsafe extern "C" fn zdb_x_randomness(
    p_vfs: *mut ffi::sqlite3_vfs,
    n_byte: c_int,
    z_out: *mut c_char,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if n_byte <= 0 || z_out.is_null() {
            return 0;
        }
        if !p_vfs.is_null() {
            let default_vfs = unsafe { (*p_vfs).pAppData.cast::<ffi::sqlite3_vfs>() };
            if !default_vfs.is_null()
                && let Some(func) = unsafe { (*default_vfs).xRandomness }
            {
                return unsafe { func(default_vfs, n_byte, z_out) };
            }
        }
        let mut hasher = blake3::Hasher::new();
        let now_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        hasher.update(&now_nanos.to_le_bytes());
        hasher.update(&std::process::id().to_le_bytes());
        hasher.update(&ZDB_TMP_SEQ.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        let out = unsafe { std::slice::from_raw_parts_mut(z_out.cast::<u8>(), n_byte as usize) };
        hasher.finalize_xof().fill(out);
        n_byte
    }));

    res.unwrap_or(0)
}

unsafe extern "C" fn zdb_x_sleep(p_vfs: *mut ffi::sqlite3_vfs, microseconds: c_int) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if microseconds <= 0 {
            return 0;
        }
        if !p_vfs.is_null() {
            let default_vfs = unsafe { (*p_vfs).pAppData.cast::<ffi::sqlite3_vfs>() };
            if !default_vfs.is_null()
                && let Some(func) = unsafe { (*default_vfs).xSleep }
            {
                return unsafe { func(default_vfs, microseconds) };
            }
        }
        std::thread::sleep(Duration::from_micros(microseconds as u64));
        microseconds
    }));

    res.unwrap_or(0)
}

unsafe extern "C" fn zdb_x_current_time(p_vfs: *mut ffi::sqlite3_vfs, pr_now: *mut f64) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if pr_now.is_null() {
            return ffi::SQLITE_ERROR;
        }
        if !p_vfs.is_null() {
            let default_vfs = unsafe { (*p_vfs).pAppData.cast::<ffi::sqlite3_vfs>() };
            if !default_vfs.is_null()
                && let Some(func) = unsafe { (*default_vfs).xCurrentTime }
            {
                return unsafe { func(default_vfs, pr_now) };
            }
        }
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        unsafe {
            *pr_now = 2_440_587.5 + (secs / 86_400.0);
        }
        ffi::SQLITE_OK
    }));

    res.unwrap_or(ffi::SQLITE_ERROR)
}

unsafe extern "C" fn zdb_x_get_last_error(
    _p_vfs: *mut ffi::sqlite3_vfs,
    n_buf: c_int,
    z_buf: *mut c_char,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if !z_buf.is_null() && n_buf > 0 {
            unsafe {
                *z_buf = 0;
            }
        }
        0
    }));

    res.unwrap_or(0)
}

unsafe extern "C" fn zdb_x_current_time_int64(
    p_vfs: *mut ffi::sqlite3_vfs,
    pi_now: *mut ffi::sqlite3_int64,
) -> c_int {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if pi_now.is_null() {
            return ffi::SQLITE_ERROR;
        }
        if !p_vfs.is_null() {
            let default_vfs = unsafe { (*p_vfs).pAppData.cast::<ffi::sqlite3_vfs>() };
            if !default_vfs.is_null()
                && let Some(func) = unsafe { (*default_vfs).xCurrentTimeInt64 }
            {
                return unsafe { func(default_vfs, pi_now) };
            }
        }
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        // Unix epoch (1970-01-01T00:00:00Z) in Julian milliseconds = 2440587.5 * 86_400_000.
        unsafe {
            *pi_now = 210_866_760_000_000 + millis;
        }
        ffi::SQLITE_OK
    }));

    res.unwrap_or(ffi::SQLITE_ERROR)
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::{Seek, SeekFrom, Write};
    use std::sync::Arc;
    use std::thread;

    use rusqlite::{Connection, params};

    use super::*;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let pid = std::process::id();
            let seq = ZDB_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("pergamon-zdb-{label}-{pid}-{seq}"));
            fs::create_dir_all(&path).expect("create test dir");
            Self { path }
        }

        fn join(&self, name: impl AsRef<Path>) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// Creates a realistic SQLite database with regular tables + FTS5 index + bm25() support.
    fn create_sample_sqlite_db(path: &Path, doc_count: usize) {
        let conn = Connection::open(path).expect("open sqlite db");
        conn.execute_batch(
            "PRAGMA page_size = 4096;
             PRAGMA journal_mode = DELETE;
             CREATE TABLE articles (
                 id INTEGER PRIMARY KEY,
                 slug TEXT NOT NULL UNIQUE,
                 title TEXT NOT NULL,
                 category TEXT NOT NULL,
                 body TEXT NOT NULL
             );
             CREATE VIRTUAL TABLE fts_articles USING fts5(
                 title,
                 body,
                 tokenize='porter unicode61 remove_diacritics 2'
             );",
        )
        .expect("init sample schema");

        let tx = conn.unchecked_transaction().expect("begin tx");
        {
            let mut ins_art = tx
                .prepare(
                    "INSERT INTO articles (id, slug, title, category, body)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .expect("prepare articles");
            let mut ins_fts = tx
                .prepare("INSERT INTO fts_articles (rowid, title, body) VALUES (?1, ?2, ?3)")
                .expect("prepare fts");

            for i in 1..=doc_count {
                let topic = match i % 5 {
                    0 => "solar photovoltaic desalination distillation cistern filtration",
                    1 => "composting permaculture nitrogen fixation orchard grafting",
                    2 => "first aid triage tourniquet sterile dressing splinting",
                    3 => "blacksmithing forge anvil tempering carbon steel quenching",
                    _ => "radio transceiver dipole antenna propagation morse code",
                };
                let slug = format!("article-{i:04}");
                let title = format!("Field Manual Chapter {i}: {topic}");
                let category = format!("cat-{}", i % 5);
                let body = format!(
                    "Article {i} practical reference notes on {topic}. \
                     Repeating structured field guidance to make the SQLite database large enough \
                     to span multiple 64 KiB ZDB chunks and exercise FTS5 BM25 ranking. \
                     Section A: {topic}. Section B: {topic}. Section C: emergency preparedness \
                     manual entry #{i} with detailed measurements and checklists."
                );
                ins_art
                    .execute(params![i as i64, &slug, &title, &category, &body])
                    .expect("insert article");
                ins_fts
                    .execute(params![i as i64, &title, &body])
                    .expect("insert fts");
            }
        }
        tx.commit().expect("commit tx");
        conn.execute_batch("INSERT INTO fts_articles(fts_articles) VALUES('optimize'); VACUUM;")
            .expect("optimize and vacuum");
    }

    #[test]
    fn pack_unpack_roundtrip_is_byte_identical() {
        let dir = TestDir::new("roundtrip");
        let raw_path = dir.join("sample.perg");
        let zdb_path = dir.join("sample.perg.zdb");
        let unpacked_path = dir.join("unpacked.perg");

        create_sample_sqlite_db(&raw_path, 350);
        let original_bytes = fs::read(&raw_path).expect("read original");
        assert!(
            original_bytes.len() > DEFAULT_ZDB_CHUNK_SIZE as usize * 3,
            "test DB should span multiple chunks (got {} bytes)",
            original_bytes.len()
        );

        assert!(!is_zdb_file(&raw_path).expect("is_zdb_file raw"));

        let pack_report =
            pack_zdb(&raw_path, &zdb_path, 6, DEFAULT_ZDB_CHUNK_SIZE).expect("pack_zdb");
        assert!(is_zdb_file(&zdb_path).expect("is_zdb_file zdb"));
        assert_eq!(pack_report.raw_bytes, original_bytes.len() as u64);
        assert_eq!(
            pack_report.zdb_bytes,
            fs::metadata(&zdb_path).expect("zdb meta").len()
        );
        assert_eq!(pack_report.chunk_size, DEFAULT_ZDB_CHUNK_SIZE);
        assert_eq!(
            pack_report.chunk_count as u64,
            (original_bytes.len() as u64).div_ceil(u64::from(DEFAULT_ZDB_CHUNK_SIZE))
        );
        assert_eq!(
            pack_report.blake3_hex,
            blake3::hash(&original_bytes).to_hex().to_string()
        );

        let verify_report = verify_zdb_container(&zdb_path).expect("verify_zdb_container");
        assert_eq!(verify_report, pack_report);

        let unpack_report = unpack_zdb(&zdb_path, &unpacked_path).expect("unpack_zdb");
        assert_eq!(unpack_report, pack_report);

        let unpacked_bytes = fs::read(&unpacked_path).expect("read unpacked");
        assert_eq!(unpacked_bytes, original_bytes);
    }

    #[test]
    fn is_zdb_file_handles_short_and_missing_files() {
        let dir = TestDir::new("magic");
        let short_path = dir.join("short.bin");
        fs::write(&short_path, b"PERGZDB").expect("write short");
        assert!(!is_zdb_file(&short_path).expect("short file"));

        let empty_path = dir.join("empty.bin");
        fs::write(&empty_path, b"").expect("write empty");
        assert!(!is_zdb_file(&empty_path).expect("empty file"));

        let missing = dir.join("does-not-exist.zdb");
        assert!(is_zdb_file(&missing).is_err());
    }

    #[test]
    fn open_zdb_readonly_queries_select_fts5_and_bm25_and_compresses_db() {
        let dir = TestDir::new("vfs-query");
        let raw_path = dir.join("knowledge.perg");
        let zdb_path = dir.join("knowledge.perg.zdb");

        create_sample_sqlite_db(&raw_path, 450);
        let report = pack_zdb(
            &raw_path,
            &zdb_path,
            DEFAULT_ZDB_LEVEL,
            DEFAULT_ZDB_CHUNK_SIZE,
        )
        .expect("pack_zdb");

        // Verify significant on-disk compression of full SQLite DB + FTS5 index.
        assert!(
            report.zdb_bytes * 2 < report.raw_bytes,
            "expected .perg.zdb ({}) to be less than half of uncompressed .perg ({})",
            report.zdb_bytes,
            report.raw_bytes
        );

        // Remove original uncompressed file to prove queries run directly from .perg.zdb.
        fs::remove_file(&raw_path).expect("remove raw db");

        let conn = open_zdb_readonly(&zdb_path, 2048).expect("open_zdb_readonly");

        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM articles", [], |row| row.get(0))
            .expect("count articles");
        assert_eq!(total, 450);

        let (slug, category): (String, String) = conn
            .query_row(
                "SELECT slug, category FROM articles WHERE id = 250",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("point lookup");
        assert_eq!(slug, "article-0250");
        assert_eq!(category, "cat-0");

        // FTS5 MATCH + bm25() ranking query directly on compressed .perg.zdb.
        let mut stmt = conn
            .prepare(
                "SELECT a.slug, bm25(fts_articles) AS rank
                 FROM fts_articles
                 JOIN articles a ON a.id = fts_articles.rowid
                 WHERE fts_articles MATCH 'desalination AND filtration'
                 ORDER BY rank ASC
                 LIMIT 10",
            )
            .expect("prepare fts5 bm25 query");
        let hits: Vec<(String, f64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query fts5")
            .collect::<std::result::Result<_, _>>()
            .expect("collect hits");
        assert_eq!(hits.len(), 10);
        for (hit_slug, rank) in &hits {
            assert!(hit_slug.starts_with("article-"));
            assert!(rank.is_finite());
        }

        // Confirm read-only enforcement.
        let write_err = conn.execute(
            "INSERT INTO articles (id, slug, title, category, body) VALUES (9999, 'x', 'x', 'x', 'x')",
            [],
        );
        assert!(write_err.is_err(), "writes on ZDB connection must fail");
    }

    #[test]
    fn corruption_in_header_chunk_seek_table_or_footer_fails_cleanly() {
        let dir = TestDir::new("corrupt");
        let raw_path = dir.join("base.perg");
        let zdb_path = dir.join("base.perg.zdb");

        create_sample_sqlite_db(&raw_path, 200);
        pack_zdb(&raw_path, &zdb_path, 3, 16_384).expect("pack_zdb");
        let clean_bytes = fs::read(&zdb_path).expect("read clean zdb");

        let seek_table_offset = u64::from_le_bytes(
            clean_bytes[clean_bytes.len() - 16..clean_bytes.len() - 8]
                .try_into()
                .expect("8 bytes"),
        ) as usize;

        let flip_positions = [
            ("header-magic", 4usize),
            ("header-chunk-size", 10usize),
            ("header-blake3", 40usize),
            ("chunk-payload", HEADER_LEN + 20),
            ("seek-table", seek_table_offset + 8),
            ("footer-offset", clean_bytes.len() - 12),
            ("footer-magic", clean_bytes.len() - 2),
        ];

        for (label, pos) in flip_positions {
            let mut mutated = clean_bytes.clone();
            mutated[pos] ^= 0xFF;

            let bad_zdb = dir.join(format!("bad-{label}.perg.zdb"));
            let out_perg = dir.join(format!("out-{label}.perg"));
            fs::write(&bad_zdb, &mutated).expect("write mutated zdb");

            assert!(
                verify_zdb_container(&bad_zdb).is_err(),
                "verify_zdb_container must fail on {label} corruption"
            );
            assert!(
                unpack_zdb(&bad_zdb, &out_perg).is_err(),
                "unpack_zdb must fail on {label} corruption"
            );
            assert!(
                !out_perg.exists(),
                "unpack_zdb must not leave partial output for {label}"
            );
        }

        // Verify no leftover temp files remain in dir.
        for entry in fs::read_dir(&dir.path).expect("read dir") {
            let name = entry.expect("entry").file_name();
            let name_str = name.to_string_lossy();
            assert!(
                !name_str.contains(".zdb-unpack-") && !name_str.contains(".zdb-pack-"),
                "temp file leaked: {name_str}"
            );
        }
    }

    #[test]
    fn zip_bomb_and_tampered_raw_size_are_rejected() {
        let dir = TestDir::new("zipbomb");
        let raw_path = dir.join("small.perg");
        let zdb_path = dir.join("small.perg.zdb");

        // Create a 32 KiB zero-filled payload packed with chunk_size = 16 KiB (2 chunks).
        let raw = vec![0u8; 32 * 1024];
        fs::write(&raw_path, &raw).expect("write raw");
        pack_zdb(&raw_path, &zdb_path, 3, 16_384).expect("pack_zdb");

        // Case 1: Tamper header raw_size downwards (from 32 KiB to 20 KiB) so chunk 1 decompresses
        // to 16 KiB while header claims chunk 1 should only be 4 KiB -> expansion rejection!
        let tampered_small = dir.join("tampered-small.perg.zdb");
        fs::copy(&zdb_path, &tampered_small).expect("copy zdb");
        {
            let mut f = OpenOptions::new()
                .write(true)
                .open(&tampered_small)
                .expect("open tampered");
            f.seek(SeekFrom::Start(16)).expect("seek raw_size");
            f.write_all(&(20_480u64).to_le_bytes())
                .expect("patch raw_size");
        }
        let err = verify_zdb_container(&tampered_small).expect_err("must reject expansion");
        assert!(
            matches!(err, PergamonError::Compression(_)),
            "expected Compression error on expansion, got: {err:?}"
        );

        // Case 2: Construct an explicit zip-bomb container where a 4 KiB chunk_size header wraps
        // a Zstd frame that expands to 256 KiB of zeros.
        let bomb_path = dir.join("bomb.perg.zdb");
        let bomb_payload = zstd::bulk::compress(&vec![0u8; 256 * 1024], 3).expect("compress bomb");
        let fake_raw_size = 4096u64;
        let fake_hash = *blake3::hash(&vec![0u8; 4096]).as_bytes();
        let header = encode_header(4096, fake_raw_size, 1, &fake_hash);
        let seek_table_offset = HEADER_LEN as u64 + bomb_payload.len() as u64;

        let mut bomb_bytes = Vec::new();
        bomb_bytes.extend_from_slice(&header);
        bomb_bytes.extend_from_slice(&bomb_payload);
        bomb_bytes.extend_from_slice(&(HEADER_LEN as u64).to_le_bytes());
        bomb_bytes.extend_from_slice(&seek_table_offset.to_le_bytes());
        bomb_bytes.extend_from_slice(&seek_table_offset.to_le_bytes());
        bomb_bytes.extend_from_slice(&FOOTER_MAGIC);
        fs::write(&bomb_path, &bomb_bytes).expect("write bomb");

        let bomb_out = dir.join("bomb.perg");
        let err = unpack_zdb(&bomb_path, &bomb_out).expect_err("must reject zip bomb");
        assert!(
            matches!(err, PergamonError::Compression(_)),
            "expected Compression error on zip bomb, got: {err:?}"
        );
        assert!(!bomb_out.exists(), "zip bomb must not leave output file");
    }

    #[test]
    fn concurrent_multithreaded_reads_against_shared_zdb() {
        let dir = TestDir::new("concurrent");
        let raw_path = dir.join("shared.perg");
        let zdb_path = Arc::new(dir.join("shared.perg.zdb"));

        create_sample_sqlite_db(&raw_path, 300);
        pack_zdb(&raw_path, &zdb_path, 6, 16_384).expect("pack_zdb");

        let mut handles = Vec::new();
        for thread_id in 0..8usize {
            let path = Arc::clone(&zdb_path);
            handles.push(thread::spawn(move || {
                let conn = open_zdb_readonly(&path, 512).expect("open_zdb_readonly");
                let count: i64 = conn
                    .query_row("SELECT COUNT(*) FROM articles", [], |row| row.get(0))
                    .expect("count");
                assert_eq!(count, 300);

                // Exercise random point lookups across chunks.
                for step in 0..25usize {
                    let id = ((thread_id * 37 + step * 13) % 300 + 1) as i64;
                    let slug: String = conn
                        .query_row(
                            "SELECT slug FROM articles WHERE id = ?1",
                            params![id],
                            |row| row.get(0),
                        )
                        .expect("lookup slug");
                    assert_eq!(slug, format!("article-{id:04}"));
                }

                // Exercise FTS5 MATCH + bm25() concurrently.
                let query = match thread_id % 5 {
                    0 => "desalination",
                    1 => "permaculture",
                    2 => "tourniquet",
                    3 => "blacksmithing",
                    _ => "transceiver",
                };
                let fts_count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM fts_articles WHERE fts_articles MATCH ?1",
                        params![query],
                        |row| row.get(0),
                    )
                    .expect("fts count");
                assert_eq!(fts_count, 60);
            }));
        }

        for h in handles {
            h.join().expect("worker thread panicked");
        }
    }

    #[test]
    fn chunk_lru_cache_enforces_chunk_and_byte_caps() {
        // 4 KiB chunks -> capped at 16 chunks (64 KiB).
        let mut small_cache = ChunkLruCache::new(MAX_CACHED_CHUNKS, MAX_CACHE_BYTES);
        for i in 0..32u32 {
            small_cache.insert_and_get(i, vec![i as u8; 4096]);
        }
        let (count, bytes) = small_cache.stats();
        assert_eq!(count, 16);
        assert_eq!(bytes, 16 * 4096);
        assert!(small_cache.total_capacity() <= MAX_CACHE_BYTES);
        assert!(small_cache.position(0).is_none());
        assert!(small_cache.position(31).is_some());

        // 256 KiB chunks -> capped at 4 chunks (1 MiB).
        let mut large_cache = ChunkLruCache::new(MAX_CACHED_CHUNKS, MAX_CACHE_BYTES);
        for i in 0..8u32 {
            large_cache.insert_and_get(i, vec![i as u8; 256 * 1024]);
        }
        let (count, bytes) = large_cache.stats();
        assert_eq!(count, 4);
        assert_eq!(bytes, MAX_CACHE_BYTES);
        assert!(large_cache.total_capacity() <= MAX_CACHE_BYTES);

        // Verify real decompressed 64 KiB chunks have exact capacity (no Vec doubling) and stay <= 1 MiB.
        let dir = TestDir::new("lru-cap");
        let raw_path = dir.join("chunks.bin");
        let zdb_path = dir.join("chunks.perg.zdb");
        let raw_data: Vec<u8> = (0..(DEFAULT_ZDB_CHUNK_SIZE as usize * 20))
            .map(|i| (i.wrapping_mul(31) ^ (i >> 8)) as u8)
            .collect();
        fs::write(&raw_path, &raw_data).expect("write raw");
        pack_zdb(&raw_path, &zdb_path, 3, DEFAULT_ZDB_CHUNK_SIZE).expect("pack_zdb");

        let mut handle = ZdbFileHandle::open(&zdb_path).expect("open handle");
        for chunk_idx in 0..20u32 {
            let chunk = handle.get_chunk(chunk_idx).expect("get_chunk");
            assert_eq!(chunk.len(), DEFAULT_ZDB_CHUNK_SIZE as usize);
        }
        let (count, bytes) = handle.cache.stats();
        assert_eq!(count, MAX_CACHED_CHUNKS);
        assert_eq!(bytes, MAX_CACHE_BYTES);
        assert_eq!(handle.cache.total_capacity(), MAX_CACHE_BYTES);
    }

    #[test]
    fn vfs_sorter_and_ephemeral_temp_spills_succeed() {
        let dir = TestDir::new("temp-spill");
        let raw_path = dir.join("spill.perg");
        let zdb_path = dir.join("spill.perg.zdb");

        // Build > 2 MiB of unindexed rows so ORDER BY (VdbeSorter) and SELECT DISTINCT
        // (OP_OpenEphemeral) both spill temporary files to disk under a 16 KiB cache.
        const ROW_COUNT: i64 = 1200;
        {
            let conn = Connection::open(&raw_path).expect("open sqlite");
            conn.execute_batch(
                "PRAGMA page_size = 4096;
                 PRAGMA journal_mode = DELETE;
                 CREATE TABLE spill_rows (
                     id INTEGER PRIMARY KEY,
                     sort_key INTEGER NOT NULL,
                     payload TEXT NOT NULL
                 );",
            )
            .expect("init spill schema");

            let tx = conn.unchecked_transaction().expect("tx");
            {
                let mut ins = tx
                    .prepare("INSERT INTO spill_rows (id, sort_key, payload) VALUES (?1, ?2, ?3)")
                    .expect("prepare");
                let filler = "abcdefghij0123456789".repeat(100); // 2000 bytes
                for i in 1..=ROW_COUNT {
                    // Scrambled unindexed sort key so SQLite must sort the entire > 2 MiB dataset.
                    let sort_key = (i * 7919) % ROW_COUNT;
                    let payload = format!("row-{i:05}-{filler}");
                    ins.execute(params![i, sort_key, payload]).expect("insert");
                }
            }
            tx.commit().expect("commit");
            conn.execute_batch("VACUUM;").expect("vacuum");
        }

        pack_zdb(&raw_path, &zdb_path, 3, DEFAULT_ZDB_CHUNK_SIZE).expect("pack_zdb");

        let conn = open_zdb_readonly(&zdb_path, 16).expect("open_zdb_readonly");
        conn.execute_batch("PRAGMA temp_store = FILE;")
            .expect("force temp_store=FILE");

        // 1. > 1.5 MiB ORDER BY sort (exercises VdbeSorter temp-file spill).
        let mut sort_stmt = conn
            .prepare("SELECT sort_key, payload FROM spill_rows ORDER BY sort_key ASC, payload DESC")
            .expect("prepare order by");
        let mut prev_key = i64::MIN;
        let mut sorted_rows = 0i64;
        let mut total_payload_bytes = 0usize;
        let mut rows = sort_stmt.query([]).expect("query order by");
        while let Some(row) = rows.next().expect("next sorted row") {
            let key: i64 = row.get(0).expect("sort_key");
            let payload: String = row.get(1).expect("payload");
            assert!(key >= prev_key, "ORDER BY result out of order");
            prev_key = key;
            sorted_rows += 1;
            total_payload_bytes += payload.len();
        }
        assert_eq!(sorted_rows, ROW_COUNT);
        assert!(
            total_payload_bytes > 2 * 1024 * 1024,
            "expected > 2 MiB sorted payload, got {total_payload_bytes}"
        );

        // 2. Spilling SELECT DISTINCT over > 2 MiB of distinct strings (exercises OP_OpenEphemeral).
        let distinct_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM (SELECT DISTINCT payload FROM spill_rows)",
                [],
                |row| row.get(0),
            )
            .expect("select distinct");
        assert_eq!(distinct_count, ROW_COUNT);
    }

    #[test]
    fn empty_file_and_invalid_chunk_size_handling() {
        let dir = TestDir::new("edge");
        let empty = dir.join("empty.bin");
        let zdb = dir.join("empty.zdb");
        let out = dir.join("empty.out");
        fs::write(&empty, b"").expect("write empty");

        // Invalid chunk sizes must be rejected.
        assert!(pack_zdb(&empty, &zdb, 3, 2048).is_err());
        assert!(pack_zdb(&empty, &zdb, 3, 5000).is_err());
        assert!(pack_zdb(&empty, &zdb, 3, 2 * 1024 * 1024).is_err());

        // Empty file round-trips cleanly.
        let report = pack_zdb(&empty, &zdb, 3, DEFAULT_ZDB_CHUNK_SIZE).expect("pack empty");
        assert_eq!(report.raw_bytes, 0);
        assert_eq!(report.chunk_count, 0);
        assert_eq!(verify_zdb_container(&zdb).expect("verify empty"), report);
        assert_eq!(unpack_zdb(&zdb, &out).expect("unpack empty"), report);
        assert!(fs::read(&out).expect("read out").is_empty());
    }

    #[test]
    fn vfs_cross_chunk_pages_short_reads_and_write_rejection() {
        let dir = TestDir::new("vfs-edge");
        let raw_path = dir.join("pages16k.perg");
        let zdb_path = dir.join("pages16k.perg.zdb");

        // Create a SQLite DB with 16 KiB pages and pack with 4 KiB ZDB chunks so every
        // SQLite page read spans 4 ZDB chunks.
        {
            let conn = Connection::open(&raw_path).expect("open sqlite");
            conn.execute_batch(
                "PRAGMA page_size = 16384;
                 PRAGMA journal_mode = DELETE;
                 CREATE TABLE items (id INTEGER PRIMARY KEY, val TEXT NOT NULL);",
            )
            .expect("init 16k db");
            let tx = conn.unchecked_transaction().expect("tx");
            for i in 1..=200i64 {
                tx.execute(
                    "INSERT INTO items (id, val) VALUES (?1, ?2)",
                    params![i, format!("payload-{i:04}-{}", "x".repeat(200))],
                )
                .expect("insert");
            }
            tx.commit().expect("commit");
            conn.execute_batch("VACUUM;").expect("vacuum");
        }

        let raw_bytes = fs::read(&raw_path).expect("read raw");
        pack_zdb(&raw_path, &zdb_path, 3, 4096).expect("pack 4k chunks");

        // Query over VFS across 4-chunk SQLite pages.
        let conn = open_zdb_readonly(&zdb_path, 512).expect("open_zdb_readonly");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .expect("count items");
        assert_eq!(count, 200);
        let val: String = conn
            .query_row("SELECT val FROM items WHERE id = 150", [], |r| r.get(0))
            .expect("lookup 150");
        assert!(val.starts_with("payload-0150-"));
        drop(conn);

        // Opening the VFS with write flags must be rejected.
        let rw_res = Connection::open_with_flags_and_vfs(
            &zdb_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
            ZDB_VFS_NAME,
        );
        assert!(rw_res.is_err(), "VFS must reject READWRITE | CREATE");

        // Direct handle test: unaligned cross-chunk read and short reads past EOF.
        let mut handle = ZdbFileHandle::open(&zdb_path).expect("open handle");
        let mut cross_buf = vec![0u8; 5000];
        let rc = handle.read_at(3000, &mut cross_buf);
        assert_eq!(rc, ffi::SQLITE_OK);
        assert_eq!(&cross_buf[..], &raw_bytes[3000..8000]);

        // Partial read crossing EOF must copy remaining bytes, zero-fill tail, and return SHORT_READ.
        let tail_offset = (raw_bytes.len() - 100) as u64;
        let mut partial_buf = vec![0xAAu8; 256];
        let rc = handle.read_at(tail_offset, &mut partial_buf);
        assert_eq!(rc, ffi::SQLITE_IOERR_SHORT_READ);
        assert_eq!(&partial_buf[..100], &raw_bytes[raw_bytes.len() - 100..]);
        assert!(partial_buf[100..].iter().all(|&b| b == 0));

        // Read starting at/past EOF must zero-fill entire buffer and return SHORT_READ.
        let mut past_buf = vec![0xBBu8; 64];
        let rc = handle.read_at(raw_bytes.len() as u64 + 16, &mut past_buf);
        assert_eq!(rc, ffi::SQLITE_IOERR_SHORT_READ);
        assert!(past_buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn optimize_pack_in_place_wraps_compressible_sqlite_and_keeps_perg_name() {
        let dir = TestDir::new("opt-wrap");
        let perg_path = dir.join("sample.perg");

        create_sample_sqlite_db(&perg_path, 350);
        let original_bytes = fs::read(&perg_path).expect("read original");
        let expected_blake3 = blake3::hash(&original_bytes).to_hex().to_string();
        assert!(!is_zdb_file(&perg_path).expect("not zdb before"));

        let report = optimize_pack_in_place(
            &perg_path,
            6,
            DEFAULT_ZDB_CHUNK_SIZE,
            DEFAULT_AUTO_ZDB_MIN_SAVINGS_PCT,
        )
        .expect("optimize_pack_in_place");

        assert!(report.applied_zdb);
        assert_eq!(report.raw_bytes, original_bytes.len() as u64);
        assert!(report.final_bytes < report.raw_bytes);
        assert_eq!(
            report.final_bytes,
            fs::metadata(&perg_path).expect("meta").len()
        );
        assert_eq!(report.blake3_hex.as_deref(), Some(expected_blake3.as_str()));
        assert!(is_zdb_file(&perg_path).expect("is zdb after"));

        let verified = verify_zdb_container(&perg_path).expect("verify_zdb_container");
        assert_eq!(verified.raw_bytes, report.raw_bytes);
        assert_eq!(verified.zdb_bytes, report.final_bytes);
        assert_eq!(verified.blake3_hex, expected_blake3);

        let conn = open_zdb_readonly(&perg_path, 512).expect("open_zdb_readonly");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM articles", [], |row| row.get(0))
            .expect("count articles");
        assert_eq!(count, 350);

        let entries: Vec<_> = fs::read_dir(&dir.path)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from("sample.perg")]);
    }

    #[test]
    fn optimize_pack_in_place_skips_incompressible_file_without_modifying_or_leaking() {
        let dir = TestDir::new("opt-skip");
        let perg_path = dir.join("incompressible.perg");

        // Generate 192 KiB of deterministic high-entropy pseudo-random bytes via splitmix64.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut payload = Vec::with_capacity(192 * 1024);
        for _ in 0..(192 * 1024 / 8) {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            payload.extend_from_slice(&z.to_le_bytes());
        }
        fs::write(&perg_path, &payload).expect("write incompressible");

        let report = optimize_pack_in_place(
            &perg_path,
            3,
            DEFAULT_ZDB_CHUNK_SIZE,
            DEFAULT_AUTO_ZDB_MIN_SAVINGS_PCT,
        )
        .expect("optimize_pack_in_place");

        assert!(!report.applied_zdb);
        assert_eq!(report.raw_bytes, payload.len() as u64);
        assert_eq!(report.final_bytes, payload.len() as u64);
        assert_eq!(report.blake3_hex, None);
        assert!(!is_zdb_file(&perg_path).expect("still not zdb"));
        assert_eq!(fs::read(&perg_path).expect("read after"), payload);

        let entries: Vec<_> = fs::read_dir(&dir.path)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from("incompressible.perg")]);
    }

    #[test]
    fn optimize_pack_in_place_is_noop_for_already_zdb_file() {
        let dir = TestDir::new("opt-noop");
        let perg_path = dir.join("already.perg");

        create_sample_sqlite_db(&perg_path, 200);
        let first = optimize_pack_in_place(
            &perg_path,
            6,
            DEFAULT_ZDB_CHUNK_SIZE,
            DEFAULT_AUTO_ZDB_MIN_SAVINGS_PCT,
        )
        .expect("first optimize");
        assert!(first.applied_zdb);
        assert!(first.blake3_hex.is_some());

        let zdb_bytes = fs::read(&perg_path).expect("read zdb bytes");
        assert!(is_zdb_file(&perg_path).expect("is zdb"));

        let second = optimize_pack_in_place(
            &perg_path,
            6,
            DEFAULT_ZDB_CHUNK_SIZE,
            DEFAULT_AUTO_ZDB_MIN_SAVINGS_PCT,
        )
        .expect("second optimize");
        assert_eq!(
            second,
            OptimizeReport {
                raw_bytes: zdb_bytes.len() as u64,
                final_bytes: zdb_bytes.len() as u64,
                applied_zdb: true,
                blake3_hex: None,
            }
        );
        assert_eq!(fs::read(&perg_path).expect("read after noop"), zdb_bytes);

        let entries: Vec<_> = fs::read_dir(&dir.path)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from("already.perg")]);
    }

    #[test]
    fn optimize_pack_in_place_boundary_and_temp_collision_edge_cases() {
        // (a) Missing perg_path returns Err without creating any files.
        let missing_dir = TestDir::new("opt-missing");
        let missing_path = missing_dir.join("does-not-exist.perg");
        let err = optimize_pack_in_place(
            &missing_path,
            3,
            DEFAULT_ZDB_CHUNK_SIZE,
            DEFAULT_AUTO_ZDB_MIN_SAVINGS_PCT,
        );
        assert!(err.is_err(), "missing perg_path must return Err");
        assert_eq!(
            fs::read_dir(&missing_dir.path).expect("read dir").count(),
            0,
            "missing perg_path must not create any files"
        );

        // (b) 0-byte file with min_savings_pct = 0 returns applied_zdb: false without wrapping or leaking.
        let empty_dir = TestDir::new("opt-empty");
        let empty_path = empty_dir.join("empty.perg");
        fs::write(&empty_path, b"").expect("write empty");
        let empty_report =
            optimize_pack_in_place(&empty_path, 3, DEFAULT_ZDB_CHUNK_SIZE, 0).expect("opt empty");
        assert_eq!(
            empty_report,
            OptimizeReport {
                raw_bytes: 0,
                final_bytes: 0,
                applied_zdb: false,
                blake3_hex: None,
            }
        );
        assert!(!is_zdb_file(&empty_path).expect("empty not zdb"));
        assert!(fs::read(&empty_path).expect("read empty").is_empty());
        let empty_entries: Vec<_> = fs::read_dir(&empty_dir.path)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(empty_entries, vec![OsString::from("empty.perg")]);

        // (c) min_savings_pct = 100 and 250 on a compressible SQLite DB saturate cleanly to applied_zdb: false.
        let sat_dir = TestDir::new("opt-sat");
        let sat_path = sat_dir.join("sat.perg");
        create_sample_sqlite_db(&sat_path, 200);
        let original_bytes = fs::read(&sat_path).expect("read original");
        for pct in [100u8, 250u8] {
            let rep = optimize_pack_in_place(&sat_path, 6, DEFAULT_ZDB_CHUNK_SIZE, pct)
                .expect("opt high pct");
            assert_eq!(
                rep,
                OptimizeReport {
                    raw_bytes: original_bytes.len() as u64,
                    final_bytes: original_bytes.len() as u64,
                    applied_zdb: false,
                    blake3_hex: None,
                }
            );
            assert!(!is_zdb_file(&sat_path).expect("still plain sqlite"));
            assert_eq!(
                fs::read(&sat_path).expect("bytes unchanged"),
                original_bytes
            );
        }
        let sat_entries: Vec<_> = fs::read_dir(&sat_dir.path)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(sat_entries, vec![OsString::from("sat.perg")]);

        // (d) Pre-existing colliding sibling .tmp files are skipped cleanly via AlreadyExists retry
        // without being clobbered or deleted.
        let collide_dir = TestDir::new("opt-collide");
        let collide_path = collide_dir.join("collide.perg");
        create_sample_sqlite_db(&collide_path, 150);

        let pid = std::process::id();
        let base_seq = ZDB_TMP_SEQ.load(Ordering::Relaxed);
        let sentinel = b"do-not-clobber";
        let mut sentinel_paths = Vec::new();
        for seq in base_seq..base_seq + 32 {
            let p = collide_dir.join(format!(".collide.perg.zdb-opt-{pid}-{seq}.tmp"));
            fs::write(&p, sentinel).expect("write sentinel");
            sentinel_paths.push(p);
        }

        let collide_report = optimize_pack_in_place(
            &collide_path,
            6,
            DEFAULT_ZDB_CHUNK_SIZE,
            DEFAULT_AUTO_ZDB_MIN_SAVINGS_PCT,
        )
        .expect("optimize with colliding sibling temps");
        assert!(collide_report.applied_zdb);
        assert!(is_zdb_file(&collide_path).expect("is zdb after collide"));
        verify_zdb_container(&collide_path).expect("verify zdb after collide");

        for p in &sentinel_paths {
            assert_eq!(
                fs::read(p).expect("sentinel must still exist"),
                sentinel,
                "colliding sibling temp file must not be clobbered or deleted: {}",
                p.display()
            );
        }
    }
}

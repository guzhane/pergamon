//! Option A 5-partition GPT layout planner, pure-Rust GPT expander, image verification,
//! and cross-platform OS image flasher.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::catalog::{OS_PARTITIONS_OVERHEAD_BYTES, perg_data_reservation_bytes};
use crate::drives::{self, DriveError};

/// GPT Type GUID constants for Option A layout (`docs/IMAGER.md` & `docs/LIVE_USB.md`).
pub const GUID_BIOS_BOOT: &str = "21686148-6449-6E6F-744E-656564454649";
pub const GUID_EFI_SYSTEM: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
pub const GUID_LINUX_FS: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
pub const GUID_MS_BASIC_DATA: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
const SECTOR_SIZE: u64 = 512;
const ALIGN_LBAS_1MIB: u64 = MIB / SECTOR_SIZE; // 2048 sectors
const RAW_WRITE_ALIGN_BYTES: usize = 4096;
const STREAM_BUF_BYTES: usize = 64 * 1024;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
const FLASH_IO_BUF_BYTES: usize = 4 * 1024 * 1024;
const SUPERBLOCK_WIPE_HEAD_BYTES: u64 = MIB;
const SUPERBLOCK_WIPE_TAIL_BYTES: u64 = 64 * 1024;

/// Minimum supported drive capacity for Option A layout (`16 GiB`).
pub const MIN_DRIVE_CAPACITY_BYTES: u64 = 16 * GIB;

/// Single GPT partition entry in an Option A disk plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionEntry {
    pub index: u8,
    pub label: Option<String>,
    pub type_guid: String,
    pub filesystem: String,
    pub size_bytes: u64,
}

/// Computed 5-partition Option A GPT layout for a target USB drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionPlan {
    pub drive_id: String,
    pub drive_capacity_bytes: u64,
    pub perg_data_bytes: u64,
    pub pergamon_bytes: u64,
    pub partitions: Vec<PartitionEntry>,
}

impl PartitionPlan {
    /// Size of Partition 5 (`PERG-DATA`) in whole GiB (`8`, `16`, or `32`).
    pub fn perg_data_gib(&self) -> u64 {
        self.perg_data_bytes / GIB
    }
}

/// Parameters required to flash the Live OS image and format `PERGAMON`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlashRequest {
    pub drive_id: String,
    pub drive_capacity_bytes: u64,
    pub os_image_path: String,
    pub expected_blake3: Option<String>,
}

/// Result returned after planning (dry-run) or executing a raw-disk flash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlashOutcome {
    pub drive_id: String,
    pub pergamon_mount_path: Option<String>,
    pub plan: PartitionPlan,
    pub verified_blake3: Option<String>,
    pub dry_run: bool,
    pub planned_steps: Vec<String>,
}

/// Concrete LBA geometry written by the pure-Rust GPT expander for Option A p4/p5.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GptOptionALayout {
    pub p4_start_lba: u64,
    pub p4_end_lba: u64,
    pub p5_start_lba: u64,
    pub p5_end_lba: u64,
    pub last_usable_lba: u64,
    pub backup_header_lba: u64,
    pub backup_array_lba: u64,
}

/// Errors returned while planning, verifying, or executing a raw-disk flash.
#[derive(Debug, Error)]
pub enum FlashError {
    #[error("drive capacity ({0} bytes) is too small for Option A layout (minimum 16 GiB)")]
    DriveTooSmall(u64),
    #[error("unsafe or invalid target drive: {0}")]
    UnsafeTarget(#[from] DriveError),
    #[error("OS image not found or unreadable at '{0}': {1}")]
    InvalidImage(String, String),
    #[error("OS image BLAKE3 mismatch: expected {expected}, got {actual}")]
    IntegrityMismatch { expected: String, actual: String },
    #[error("Ed25519 signature verification failed: {0}")]
    InvalidSignature(String),
    #[error("invalid GPT table: {0}")]
    InvalidGpt(String),
    #[error("flash execution failed: {0}")]
    ExecutionFailed(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Compute the Option A 5-partition GPT layout for a drive of `drive_capacity_bytes`.
///
/// Enforces a minimum drive capacity of `16 GiB` and reserves:
/// - p1: `1 MiB` BIOS boot (`21686148-6449-6E6F-744E-656564454649`)
/// - p2: `512 MiB` `PERG-EFI` FAT32 (`C12A7328-F81F-11D2-BA4B-00A0C93EC93B`)
/// - p3: `2 GiB` `PERG-SYS` ext4 (`0FC63DAF-8483-4772-8E79-3D69D8477DE4`)
/// - p4: remainder minus `PERG-DATA`, `PERGAMON` exFAT (`EBD0A0A2-B9E5-4433-87C0-68B6B72699C7`)
/// - p5: `8 / 16 / 32 GiB` proportional `PERG-DATA` (`0FC63DAF-8483-4772-8E79-3D69D8477DE4`,
///   left unformatted at flash time so Live OS initializes `ext4` on first boot)
pub fn compute_option_a_plan(
    drive_id: &str,
    drive_capacity_bytes: u64,
) -> Result<PartitionPlan, FlashError> {
    let perg_data_bytes = perg_data_reservation_bytes(drive_capacity_bytes);
    let min_required = OS_PARTITIONS_OVERHEAD_BYTES
        .saturating_add(perg_data_bytes)
        .saturating_add(GIB)
        .max(MIN_DRIVE_CAPACITY_BYTES);

    if drive_capacity_bytes < min_required {
        return Err(FlashError::DriveTooSmall(drive_capacity_bytes));
    }

    let pergamon_bytes = drive_capacity_bytes
        .saturating_sub(OS_PARTITIONS_OVERHEAD_BYTES)
        .saturating_sub(perg_data_bytes);

    let partitions = vec![
        PartitionEntry {
            index: 1,
            label: None,
            type_guid: GUID_BIOS_BOOT.to_string(),
            filesystem: "none".to_string(),
            size_bytes: MIB,
        },
        PartitionEntry {
            index: 2,
            label: Some("PERG-EFI".to_string()),
            type_guid: GUID_EFI_SYSTEM.to_string(),
            filesystem: "fat32".to_string(),
            size_bytes: 512 * MIB,
        },
        PartitionEntry {
            index: 3,
            label: Some("PERG-SYS".to_string()),
            type_guid: GUID_LINUX_FS.to_string(),
            filesystem: "ext4".to_string(),
            size_bytes: 2 * GIB,
        },
        PartitionEntry {
            index: 4,
            label: Some("PERGAMON".to_string()),
            type_guid: GUID_MS_BASIC_DATA.to_string(),
            filesystem: "exfat".to_string(),
            size_bytes: pergamon_bytes,
        },
        PartitionEntry {
            index: 5,
            label: Some("PERG-DATA".to_string()),
            type_guid: GUID_LINUX_FS.to_string(),
            filesystem: "ext4".to_string(),
            size_bytes: perg_data_bytes,
        },
    ];

    Ok(PartitionPlan {
        drive_id: drive_id.to_string(),
        drive_capacity_bytes,
        perg_data_bytes,
        pergamon_bytes,
        partitions,
    })
}

/// Stream-hash an already-open `File` from offset 0 with BLAKE3 (64 KiB chunks) and
/// rewind the handle back to offset 0.
pub fn compute_open_file_blake3(file: &mut File) -> Result<String, FlashError> {
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; STREAM_BUF_BYTES];

    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(FlashError::Io(e)),
        };
        hasher.update(&buf[..n]);
    }

    file.seek(SeekFrom::Start(0))?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// Stream-hash a file path with BLAKE3 (64 KiB chunks) and return the lowercase 64-char hex digest.
pub fn compute_file_blake3(path: &Path) -> Result<String, FlashError> {
    let mut file = File::open(path)
        .map_err(|e| FlashError::InvalidImage(path.display().to_string(), e.to_string()))?;
    compute_open_file_blake3(&mut file)
}

/// Verify an already-open `File` handle against `expected_hex` (constant-time comparison),
/// rewinding `file` back to offset 0 for immediate TOCTOU-free streaming.
pub fn verify_open_file_blake3(
    file: &mut File,
    display_path: &str,
    expected_hex: &str,
) -> Result<String, FlashError> {
    let normalized = expected_hex.trim().to_ascii_lowercase();
    let expected_hash = blake3::Hash::from_hex(&normalized).map_err(|e| {
        FlashError::InvalidImage(
            display_path.to_string(),
            format!("invalid expected BLAKE3 hex '{expected_hex}': {e}"),
        )
    })?;

    let actual_hex = compute_open_file_blake3(file)?;
    let actual_hash = blake3::Hash::from_hex(&actual_hex).map_err(|e| {
        FlashError::ExecutionFailed(format!("internal BLAKE3 hex parse error: {e}"))
    })?;

    if actual_hash != expected_hash {
        return Err(FlashError::IntegrityMismatch {
            expected: normalized,
            actual: actual_hex,
        });
    }

    Ok(actual_hex)
}

/// Verify that `path` matches `expected_hex` (64-character hex BLAKE3 digest) using
/// constant-time digest comparison.
pub fn verify_image_blake3(path: &Path, expected_hex: &str) -> Result<String, FlashError> {
    let mut file = File::open(path)
        .map_err(|e| FlashError::InvalidImage(path.display().to_string(), e.to_string()))?;
    verify_open_file_blake3(&mut file, &path.display().to_string(), expected_hex)
}

/// Verify a detached Ed25519 signature (`signature_hex`, 128 hex chars) over `message`
/// against a pinned Ed25519 release public key (`public_key_hex`, 64 hex chars).
pub fn verify_image_ed25519(
    message: &[u8],
    signature_hex: &str,
    public_key_hex: &str,
) -> Result<(), FlashError> {
    let vk = pergamon_core::publish::verifying_key_from_hex(public_key_hex.trim())
        .map_err(|e| FlashError::InvalidSignature(e.to_string()))?;
    let sig_bytes = decode_hex_64(signature_hex.trim())?;
    vk.verify_strict(message, &sig_bytes.into())
        .map_err(|e| FlashError::InvalidSignature(format!("signature did not verify: {e}")))
}

/// Verify an Ed25519 signature over a BLAKE3 hex digest string (UTF-8 lowercase hex bytes).
pub fn verify_digest_ed25519(
    blake3_hex: &str,
    signature_hex: &str,
    public_key_hex: &str,
) -> Result<(), FlashError> {
    let normalized = blake3_hex.trim().to_ascii_lowercase();
    verify_image_ed25519(normalized.as_bytes(), signature_hex, public_key_hex)
}

fn decode_hex_64(hex: &str) -> Result<[u8; 64], FlashError> {
    if hex.len() != 128 {
        return Err(FlashError::InvalidSignature(format!(
            "Ed25519 signature must be 128 hex characters, got {}",
            hex.len()
        )));
    }
    let mut out = [0u8; 64];
    let bytes = hex.as_bytes();
    for i in 0..64 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, FlashError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(FlashError::InvalidSignature(
            "non-hex character in hex string".to_string(),
        )),
    }
}

/// Compute the platform-appropriate partition node path for partition `part_num` on `device_path`.
pub fn partition_device_path(device_path: &str, part_num: u8) -> String {
    if device_path.starts_with("/dev/disk/by-id/") {
        return format!("{device_path}-part{part_num}");
    }
    if drives::is_macos_disk_path(device_path) {
        return format!("{device_path}s{part_num}");
    }
    if device_path
        .as_bytes()
        .last()
        .is_some_and(u8::is_ascii_digit)
    {
        format!("{device_path}p{part_num}")
    } else {
        format!("{device_path}{part_num}")
    }
}

// ============================================================================
// Pure-Rust GPT Expander + Option A p4/p5 Writer + Stale Superblock Wiper
// ============================================================================

/// Compute IEEE 802.3 CRC32 (polynomial `0xEDB88320`, standard GPT CRC32).
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}

/// Parse a canonical UUID/GUID string (`XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX`)
/// into UEFI GPT mixed-endian 16-byte layout (fields 1-3 little-endian, fields 4-5 big-endian).
pub fn parse_gpt_guid(guid: &str) -> Result<[u8; 16], FlashError> {
    let parts: Vec<&str> = guid.trim().split('-').collect();
    if parts.len() != 5
        || parts[0].len() != 8
        || parts[1].len() != 4
        || parts[2].len() != 4
        || parts[3].len() != 4
        || parts[4].len() != 12
    {
        return Err(FlashError::InvalidGpt(format!(
            "invalid GUID format '{guid}'"
        )));
    }

    let parse_hex_bytes = |s: &str| -> Result<Vec<u8>, FlashError> {
        let mut out = Vec::with_capacity(s.len() / 2);
        let b = s.as_bytes();
        for i in (0..b.len()).step_by(2) {
            let hi = hex_nibble(b[i])
                .map_err(|_| FlashError::InvalidGpt(format!("non-hex char in GUID '{guid}'")))?;
            let lo = hex_nibble(b[i + 1])
                .map_err(|_| FlashError::InvalidGpt(format!("non-hex char in GUID '{guid}'")))?;
            out.push((hi << 4) | lo);
        }
        Ok(out)
    };

    let mut f1 = parse_hex_bytes(parts[0])?;
    let mut f2 = parse_hex_bytes(parts[1])?;
    let mut f3 = parse_hex_bytes(parts[2])?;
    let f4 = parse_hex_bytes(parts[3])?;
    let f5 = parse_hex_bytes(parts[4])?;

    // Mixed-endian: reverse first 3 fields for LE storage.
    f1.reverse();
    f2.reverse();
    f3.reverse();

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&f1);
    out[4..6].copy_from_slice(&f2);
    out[6..8].copy_from_slice(&f3);
    out[8..10].copy_from_slice(&f4);
    out[10..16].copy_from_slice(&f5);
    Ok(out)
}

fn encode_utf16le_gpt_name(name: &str) -> [u8; 72] {
    let mut out = [0u8; 72];
    for (i, unit) in name.encode_utf16().take(36).enumerate() {
        out[i * 2..i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
    }
    out
}

fn derive_unique_partition_guid(disk_guid: &[u8; 16], part_index: u8) -> [u8; 16] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"pergamon-option-a-gpt-part-guid-v1:");
    hasher.update(disk_guid);
    hasher.update(&[part_index]);
    let digest = hasher.finalize();
    let mut guid = [0u8; 16];
    guid.copy_from_slice(&digest.as_bytes()[..16]);
    // Stamp RFC 4122 version 4 and variant 10xx bits (stored mixed-endian in bytes 7 & 8).
    guid[7] = (guid[7] & 0x0F) | 0x40;
    guid[8] = (guid[8] & 0x3F) | 0x80;
    guid
}

fn align_up(val: u64, align: u64) -> u64 {
    val.div_ceil(align).saturating_mul(align)
}

/// Pure-Rust GPT expander and Option A Partition 4 (`PERGAMON`) / Partition 5 (`PERG-DATA`)
/// writer + stale-superblock wiper.
///
/// Operates directly on any `Read + Write + Seek` raw disk handle (or synthetic disk image file):
/// 1. Validates the existing Primary GPT header written by the OS image (LBA 1) and partitions 1-3.
/// 2. Updates Protective MBR (LBA 0, type `0xEE`, `0x55AA`) to span the full target disk.
/// 3. Computes 1 MiB-aligned Partition 4 (`PERGAMON`, `GUID_MS_BASIC_DATA`) and Partition 5
///    (`PERG-DATA`, `GUID_LINUX_FS`, tail `plan.perg_data_bytes`) entries with UTF-16LE labels.
/// 4. Relocates the backup partition array and Secondary GPT header to the true end of the target
///    disk (`LastUsableLBA`, `AlternateLBA`, IEEE CRC32s for both headers and partition array).
/// 5. Zeroes the first 1 MiB and last 64 KiB of both Partition 4 and Partition 5 using 4096-byte
///    aligned writes to eliminate any stale filesystem superblocks on macOS and Windows.
pub fn expand_gpt_and_add_option_a_partitions<F: Read + Write + Seek>(
    disk: &mut F,
    disk_capacity_bytes: u64,
    plan: &PartitionPlan,
) -> Result<GptOptionALayout, FlashError> {
    let total_lbas = disk_capacity_bytes / SECTOR_SIZE;
    if total_lbas < 2048 * 16 {
        return Err(FlashError::DriveTooSmall(disk_capacity_bytes));
    }

    // 1. Read and validate Primary GPT header at LBA 1.
    let mut primary_hdr = [0u8; 512];
    disk.seek(SeekFrom::Start(SECTOR_SIZE))?;
    disk.read_exact(&mut primary_hdr)?;

    if &primary_hdr[0..8] != b"EFI PART" {
        return Err(FlashError::InvalidGpt(
            "missing 'EFI PART' signature at LBA 1".to_string(),
        ));
    }

    let header_size = u32::from_le_bytes(primary_hdr[12..16].try_into().unwrap()) as usize;
    if !(92..=512).contains(&header_size) {
        return Err(FlashError::InvalidGpt(format!(
            "unsupported GPT header size {header_size}"
        )));
    }

    let stored_hdr_crc = u32::from_le_bytes(primary_hdr[16..20].try_into().unwrap());
    let mut crc_check = primary_hdr[..header_size].to_vec();
    crc_check[16..20].fill(0);
    let computed_hdr_crc = crc32_ieee(&crc_check);
    if stored_hdr_crc != computed_hdr_crc {
        return Err(FlashError::InvalidGpt(format!(
            "primary GPT header CRC32 mismatch (stored {stored_hdr_crc:#010x}, computed {computed_hdr_crc:#010x})"
        )));
    }

    let first_usable_lba = u64::from_le_bytes(primary_hdr[40..48].try_into().unwrap());
    let mut disk_guid = [0u8; 16];
    disk_guid.copy_from_slice(&primary_hdr[56..72]);
    let part_entry_lba = u64::from_le_bytes(primary_hdr[72..80].try_into().unwrap());
    let num_entries = u32::from_le_bytes(primary_hdr[80..84].try_into().unwrap());
    let entry_size = u32::from_le_bytes(primary_hdr[84..88].try_into().unwrap());

    if num_entries < 5 || entry_size < 128 || !entry_size.is_multiple_of(8) {
        return Err(FlashError::InvalidGpt(format!(
            "invalid GPT partition entry layout (count={num_entries}, size={entry_size})"
        )));
    }

    let array_bytes_u64 = u64::from(num_entries)
        .checked_mul(u64::from(entry_size))
        .ok_or_else(|| FlashError::InvalidGpt("partition array size overflow".to_string()))?;
    let array_bytes = usize::try_from(array_bytes_u64)
        .map_err(|_| FlashError::InvalidGpt("partition array too large".to_string()))?;
    let array_sectors = array_bytes_u64.div_ceil(SECTOR_SIZE);

    // 2. Read primary partition entry array and verify existing array CRC32.
    let mut part_array = vec![0u8; array_bytes];
    disk.seek(SeekFrom::Start(part_entry_lba * SECTOR_SIZE))?;
    disk.read_exact(&mut part_array)?;

    let stored_array_crc = u32::from_le_bytes(primary_hdr[88..92].try_into().unwrap());
    let computed_array_crc = crc32_ieee(&part_array);
    if stored_array_crc != computed_array_crc {
        return Err(FlashError::InvalidGpt(format!(
            "primary GPT partition array CRC32 mismatch (stored {stored_array_crc:#010x}, computed {computed_array_crc:#010x})"
        )));
    }

    // 3. Validate OS partitions 1..=3 exist and find the highest ending LBA among them.
    let es = entry_size as usize;
    let mut max_os_end_lba = first_usable_lba.saturating_sub(1);
    for idx in 0..3usize {
        let entry = &part_array[idx * es..(idx + 1) * es];
        if entry[0..16].iter().all(|&b| b == 0) {
            return Err(FlashError::InvalidGpt(format!(
                "expected OS partition {} in base image GPT, found empty entry",
                idx + 1
            )));
        }
        let start_lba = u64::from_le_bytes(entry[32..40].try_into().unwrap());
        let end_lba = u64::from_le_bytes(entry[40..48].try_into().unwrap());
        if end_lba < start_lba {
            return Err(FlashError::InvalidGpt(format!(
                "corrupt OS partition {} LBA range ({start_lba}..={end_lba})",
                idx + 1
            )));
        }
        max_os_end_lba = max_os_end_lba.max(end_lba);
    }

    // Clear any pre-existing p4/p5 entries.
    part_array[3 * es..4 * es].fill(0);
    part_array[4 * es..5 * es].fill(0);

    // 4. Compute expanded GPT geometry and 1 MiB-aligned p4 + p5 LBA boundaries.
    let backup_header_lba = total_lbas - 1;
    if backup_header_lba <= array_sectors + first_usable_lba {
        return Err(FlashError::DriveTooSmall(disk_capacity_bytes));
    }
    let backup_array_lba = backup_header_lba - array_sectors;
    let last_usable_lba = backup_array_lba - 1;

    let p4_start_lba = align_up(max_os_end_lba + 1, ALIGN_LBAS_1MIB).max(first_usable_lba);
    let p5_sectors = plan.perg_data_bytes / SECTOR_SIZE;
    let usable_end_exclusive = ((last_usable_lba + 1) / ALIGN_LBAS_1MIB) * ALIGN_LBAS_1MIB;

    if usable_end_exclusive <= p5_sectors || usable_end_exclusive - p5_sectors <= p4_start_lba {
        return Err(FlashError::DriveTooSmall(disk_capacity_bytes));
    }

    let p5_start_lba = usable_end_exclusive - p5_sectors;
    let p5_end_lba = usable_end_exclusive - 1;
    let p4_end_lba = p5_start_lba - 1;

    let p4_bytes = (p4_end_lba - p4_start_lba + 1) * SECTOR_SIZE;
    if p4_bytes < GIB {
        return Err(FlashError::DriveTooSmall(disk_capacity_bytes));
    }

    // 5. Populate Partition 4 (`PERGAMON`) and Partition 5 (`PERG-DATA`) entries.
    let ms_basic_guid = parse_gpt_guid(GUID_MS_BASIC_DATA)?;
    let linux_fs_guid = parse_gpt_guid(GUID_LINUX_FS)?;

    write_gpt_entry(
        &mut part_array[3 * es..4 * es],
        &ms_basic_guid,
        &derive_unique_partition_guid(&disk_guid, 4),
        p4_start_lba,
        p4_end_lba,
        "PERGAMON",
    );
    write_gpt_entry(
        &mut part_array[4 * es..5 * es],
        &linux_fs_guid,
        &derive_unique_partition_guid(&disk_guid, 5),
        p5_start_lba,
        p5_end_lba,
        "PERG-DATA",
    );

    let new_array_crc = crc32_ieee(&part_array);

    // 6. Update Protective MBR (LBA 0) with type 0xEE spanning the target disk.
    let mut mbr = [0u8; 512];
    disk.seek(SeekFrom::Start(0))?;
    disk.read_exact(&mut mbr)?;
    mbr[446..510].fill(0);
    let pmbr_size = (total_lbas - 1).min(u64::from(u32::MAX)) as u32;
    mbr[446] = 0x00;
    mbr[447..450].copy_from_slice(&[0x00, 0x02, 0x00]); // Starting CHS (LBA 1)
    mbr[450] = 0xEE; // GPT Protective MBR type
    mbr[451..454].copy_from_slice(&[0xFF, 0xFF, 0xFF]); // Ending CHS
    mbr[454..458].copy_from_slice(&1u32.to_le_bytes()); // Starting LBA = 1
    mbr[458..462].copy_from_slice(&pmbr_size.to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;

    // 7. Update Primary GPT header (LBA 1) and construct Secondary GPT header (backup_header_lba).
    primary_hdr[24..32].copy_from_slice(&1u64.to_le_bytes()); // MyLBA
    primary_hdr[32..40].copy_from_slice(&backup_header_lba.to_le_bytes()); // AlternateLBA
    primary_hdr[48..56].copy_from_slice(&last_usable_lba.to_le_bytes()); // LastUsableLBA
    primary_hdr[72..80].copy_from_slice(&2u64.to_le_bytes()); // PartitionEntryLBA
    primary_hdr[88..92].copy_from_slice(&new_array_crc.to_le_bytes());
    primary_hdr[16..20].fill(0);
    let primary_crc = crc32_ieee(&primary_hdr[..header_size]);
    primary_hdr[16..20].copy_from_slice(&primary_crc.to_le_bytes());

    let mut backup_hdr = primary_hdr;
    backup_hdr[24..32].copy_from_slice(&backup_header_lba.to_le_bytes()); // MyLBA
    backup_hdr[32..40].copy_from_slice(&1u64.to_le_bytes()); // AlternateLBA
    backup_hdr[72..80].copy_from_slice(&backup_array_lba.to_le_bytes()); // PartitionEntryLBA
    backup_hdr[16..20].fill(0);
    let backup_crc = crc32_ieee(&backup_hdr[..header_size]);
    backup_hdr[16..20].copy_from_slice(&backup_crc.to_le_bytes());

    // 8. Write Protective MBR, Primary GPT + array, Backup array + Secondary GPT.
    //    Write LBA 0 + LBA 1 + primary partition array in a single contiguous 4096-byte aligned
    //    region (for standard 128x128 = 32 sectors: 1 + 1 + 32 = 34 sectors -> pad to 40 sectors
    //    when writing or write sector-aligned buffers).
    write_gpt_tables(
        disk,
        &mbr,
        &primary_hdr,
        &part_array,
        &backup_hdr,
        backup_array_lba,
        backup_header_lba,
    )?;

    // 9. Zero the first 1 MiB and last 64 KiB of both p4 and p5 to wipe any stale superblocks.
    wipe_partition_edges(disk, p4_start_lba, p4_end_lba)?;
    wipe_partition_edges(disk, p5_start_lba, p5_end_lba)?;

    disk.flush()?;

    Ok(GptOptionALayout {
        p4_start_lba,
        p4_end_lba,
        p5_start_lba,
        p5_end_lba,
        last_usable_lba,
        backup_header_lba,
        backup_array_lba,
    })
}

fn write_gpt_entry(
    slot: &mut [u8],
    type_guid: &[u8; 16],
    unique_guid: &[u8; 16],
    start_lba: u64,
    end_lba: u64,
    name: &str,
) {
    slot.fill(0);
    slot[0..16].copy_from_slice(type_guid);
    slot[16..32].copy_from_slice(unique_guid);
    slot[32..40].copy_from_slice(&start_lba.to_le_bytes());
    slot[40..48].copy_from_slice(&end_lba.to_le_bytes());
    slot[48..56].copy_from_slice(&0u64.to_le_bytes());
    slot[56..128].copy_from_slice(&encode_utf16le_gpt_name(name));
}

fn write_gpt_tables<F: Write + Seek>(
    disk: &mut F,
    mbr: &[u8; 512],
    primary_hdr: &[u8; 512],
    part_array: &[u8],
    backup_hdr: &[u8; 512],
    backup_array_lba: u64,
    backup_header_lba: u64,
) -> io::Result<()> {
    // Primary region: LBA 0 (MBR) + LBA 1 (Primary Header) + LBA 2.. (Primary Array).
    // Pad trailing bytes to a 512-byte sector boundary (and 4096-byte boundary if within LBA 0..first_usable).
    let mut primary_block = Vec::with_capacity(1024 + part_array.len());
    primary_block.extend_from_slice(mbr);
    primary_block.extend_from_slice(primary_hdr);
    primary_block.extend_from_slice(part_array);
    let rem = primary_block.len() % 512;
    if rem != 0 {
        primary_block.resize(primary_block.len() + (512 - rem), 0);
    }
    disk.seek(SeekFrom::Start(0))?;
    disk.write_all(&primary_block)?;

    // Backup region: backup_array_lba..backup_header_lba + backup_header_lba (contiguous!).
    let backup_array_bytes = ((backup_header_lba - backup_array_lba) * SECTOR_SIZE) as usize;
    let mut backup_block = vec![0u8; backup_array_bytes + 512];
    backup_block[..part_array.len()].copy_from_slice(part_array);
    backup_block[backup_array_bytes..backup_array_bytes + 512].copy_from_slice(backup_hdr);
    disk.seek(SeekFrom::Start(backup_array_lba * SECTOR_SIZE))?;
    disk.write_all(&backup_block)?;

    Ok(())
}

fn wipe_partition_edges<F: Write + Seek>(
    disk: &mut F,
    start_lba: u64,
    end_lba: u64,
) -> io::Result<()> {
    let part_start = start_lba * SECTOR_SIZE;
    let part_end_exclusive = (end_lba + 1) * SECTOR_SIZE;
    let part_len = part_end_exclusive.saturating_sub(part_start);

    let head_len = SUPERBLOCK_WIPE_HEAD_BYTES.min(part_len);
    write_zero_region_aligned(disk, part_start, head_len)?;

    let tail_len = SUPERBLOCK_WIPE_TAIL_BYTES.min(part_len);
    let tail_start = part_end_exclusive.saturating_sub(tail_len);
    if tail_start >= part_start + head_len {
        write_zero_region_aligned(disk, tail_start, tail_len)?;
    }

    Ok(())
}

fn write_zero_region_aligned<F: Write + Seek>(
    disk: &mut F,
    offset: u64,
    len: u64,
) -> io::Result<()> {
    let zero_buf = [0u8; 64 * 1024]; // 64 KiB, multiple of 4096 bytes.
    disk.seek(SeekFrom::Start(offset))?;
    let mut remaining = len;
    while remaining > 0 {
        let chunk = (remaining as usize).min(zero_buf.len());
        disk.write_all(&zero_buf[..chunk])?;
        remaining -= chunk as u64;
    }
    Ok(())
}

/// Copy all bytes from `reader` to `writer` using a caller-supplied buffer (`buf.len()` MUST be
/// a non-zero multiple of `4096`), filling `buf` completely before each write and zero-padding
/// any trailing sub-4096-byte remainder at EOF so every raw write is 4096-byte aligned.
pub fn copy_aligned_4k<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    buf: &mut [u8],
) -> io::Result<u64> {
    assert!(
        !buf.is_empty() && buf.len().is_multiple_of(RAW_WRITE_ALIGN_BYTES),
        "copy_aligned_4k buffer length must be a positive multiple of 4096"
    );

    let mut total_written = 0u64;
    loop {
        let mut filled = 0usize;
        while filled < buf.len() {
            match reader.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }

        if filled == 0 {
            break;
        }

        let aligned_len = if filled.is_multiple_of(RAW_WRITE_ALIGN_BYTES) {
            filled
        } else {
            let padded = filled.div_ceil(RAW_WRITE_ALIGN_BYTES) * RAW_WRITE_ALIGN_BYTES;
            buf[filled..padded].fill(0);
            padded
        };

        writer.write_all(&buf[..aligned_len])?;
        total_written = total_written.saturating_add(aligned_len as u64);

        if filled < buf.len() {
            break;
        }
    }

    Ok(total_written)
}

/// Validate all safety checks, verify the OS image on a single open file descriptor (no TOCTOU),
/// and (unless `dry_run` is true) execute the Option A raw-disk flash, GPT partitioning,
/// exFAT formatting, and mount.
pub fn execute_flash_plan(
    request: &FlashRequest,
    dry_run: bool,
) -> Result<FlashOutcome, FlashError> {
    let resolved_drive = drives::validate_target_device_path(&request.drive_id)?;
    let plan = compute_option_a_plan(&resolved_drive, request.drive_capacity_bytes)?;

    let image_path = Path::new(&request.os_image_path);
    let mut image_file = File::open(image_path)
        .map_err(|e| FlashError::InvalidImage(request.os_image_path.clone(), e.to_string()))?;
    if !image_file.metadata()?.is_file() {
        return Err(FlashError::InvalidImage(
            request.os_image_path.clone(),
            "path is not a regular file".to_string(),
        ));
    }

    let verified_blake3 = if let Some(ref expected) = request.expected_blake3 {
        Some(verify_open_file_blake3(
            &mut image_file,
            &request.os_image_path,
            expected,
        )?)
    } else {
        None
    };

    let data_gib = plan.perg_data_gib();
    let p4 = partition_device_path(&resolved_drive, 4);
    let p5 = partition_device_path(&resolved_drive, 5);
    let planned_steps = vec![
        format!("Unmount all active partitions on {resolved_drive}"),
        format!(
            "Stream-write OS image '{}' to {resolved_drive} (partitions 1-3: BIOS boot, PERG-EFI, PERG-SYS)",
            request.os_image_path
        ),
        format!(
            "Create Option A GPT p4 PERGAMON (0700 / {GUID_MS_BASIC_DATA}, remainder - {data_gib} GiB) and p5 PERG-DATA (8300 / {GUID_LINUX_FS}, {data_gib} GiB)"
        ),
        format!("Wipe stale filesystem headers on {p4} and {p5}"),
        format!(
            "Format {p4} as exFAT with label PERGAMON (leaving {p5} unformatted for first-boot ext4)"
        ),
        format!("Mount {p4} (PERGAMON) and return mount path"),
    ];

    if dry_run {
        return Ok(FlashOutcome {
            drive_id: resolved_drive,
            pergamon_mount_path: None,
            plan,
            verified_blake3,
            dry_run: true,
            planned_steps,
        });
    }

    let is_zst = image_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zst"));

    #[cfg(target_os = "linux")]
    let mount_path = execute_flash_linux(&resolved_drive, image_file, is_zst, &plan)?;

    #[cfg(target_os = "macos")]
    let mount_path = execute_flash_macos(&resolved_drive, image_file, is_zst, &plan)?;

    #[cfg(target_os = "windows")]
    let mount_path = execute_flash_windows(&resolved_drive, image_file, is_zst, &plan)?;

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let mount_path: String = {
        let _ = (image_file, is_zst);
        return Err(FlashError::ExecutionFailed(
            "raw disk flashing is not supported on this platform".to_string(),
        ));
    };

    Ok(FlashOutcome {
        drive_id: resolved_drive,
        pergamon_mount_path: Some(mount_path),
        plan,
        verified_blake3,
        dry_run: false,
        planned_steps,
    })
}

/// Stream an already-opened, already-verified OS image `File` (`.img.zst` fed via stdin to
/// `zstd -dc`, or raw `.img` read directly) to `target_device` using 4096-byte aligned writes
/// and flush with `sync_all()`.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn stream_os_image_to_device(
    mut image_file: File,
    is_zst: bool,
    target_device: &str,
) -> Result<u64, FlashError> {
    use std::fs::OpenOptions;

    image_file.seek(SeekFrom::Start(0))?;

    let mut dst = OpenOptions::new()
        .write(true)
        .open(target_device)
        .map_err(|e| {
            FlashError::ExecutionFailed(format!(
                "failed to open target device '{target_device}' for writing: {e}"
            ))
        })?;

    let mut buf = vec![0u8; FLASH_IO_BUF_BYTES];

    let total_written = if is_zst {
        let mut child = Command::new("zstd")
            .arg("-dc")
            .stdin(Stdio::from(image_file))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                FlashError::ExecutionFailed(format!("failed to launch zstd decompressor: {e}"))
            })?;

        let mut stdout = child.stdout.take().ok_or_else(|| {
            FlashError::ExecutionFailed("zstd stdout pipe was unavailable".to_string())
        })?;

        let copy_res = copy_aligned_4k(&mut stdout, &mut dst, &mut buf);
        if let Err(err) = copy_res {
            let _ = child.kill();
            let _ = child.wait();
            return Err(FlashError::Io(err));
        }

        let output = child.wait_with_output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(FlashError::ExecutionFailed(format!(
                "zstd decompression failed: {}",
                stderr.trim()
            )));
        }
        copy_res?
    } else {
        copy_aligned_4k(&mut image_file, &mut dst, &mut buf)?
    };

    dst.flush()?;
    dst.sync_all()?;
    Ok(total_written)
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn run_checked(program: &str, args: &[&str]) -> Result<String, FlashError> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| FlashError::ExecutionFailed(format!("failed to run '{program}': {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(FlashError::ExecutionFailed(format!(
            "'{program} {}' exited with {}: {}{}",
            args.join(" "),
            output.status,
            stderr.trim(),
            if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                ""
            }
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

// ============================================================================
// Linux `lsblk --json` Mountpoint Parser & `/etc/passwd` GID Lookup
// ============================================================================

#[derive(Debug, Deserialize)]
struct LsblkMountRoot {
    #[serde(default)]
    blockdevices: Vec<LsblkMountNode>,
}

#[derive(Debug, Deserialize)]
struct LsblkMountNode {
    #[serde(default)]
    mountpoint: Option<String>,
    #[serde(default)]
    mountpoints: Option<Vec<Option<String>>>,
    #[serde(default)]
    children: Option<Vec<LsblkMountNode>>,
}

/// Recursively extract all active mountpoints from `lsblk --json -o NAME,MOUNTPOINT,MOUNTPOINTS`
/// without `--raw` `\x20` escaping (preserving spaces such as `/run/media/user/NO NAME`).
pub fn parse_lsblk_mountpoints_json(json: &str) -> Result<Vec<String>, FlashError> {
    let root: LsblkMountRoot = serde_json::from_str(json).map_err(|e| {
        FlashError::ExecutionFailed(format!("failed to parse lsblk mountpoints JSON: {e}"))
    })?;
    let mut mounts = Vec::new();
    for node in &root.blockdevices {
        collect_lsblk_node_mounts(node, &mut mounts);
    }
    // Reverse sort so deeper/nested mountpoints are unmounted before parents.
    mounts.sort();
    mounts.reverse();
    mounts.dedup();
    Ok(mounts)
}

fn collect_lsblk_node_mounts(node: &LsblkMountNode, mounts: &mut Vec<String>) {
    if let Some(ref mp) = node.mountpoint {
        let trimmed = mp.trim();
        if !trimmed.is_empty() {
            mounts.push(trimmed.to_string());
        }
    }
    if let Some(ref mps) = node.mountpoints {
        for mp in mps.iter().flatten() {
            let trimmed = mp.trim();
            if !trimmed.is_empty() {
                mounts.push(trimmed.to_string());
            }
        }
    }
    if let Some(ref children) = node.children {
        for child in children {
            collect_lsblk_node_mounts(child, mounts);
        }
    }
}

/// Look up the primary GID for a numeric UID in `/etc/passwd`-formatted text.
pub fn lookup_gid_in_passwd(passwd_text: &str, uid: u32) -> Option<u32> {
    for line in passwd_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut fields = trimmed.split(':');
        let _user = fields.next()?;
        let _pw = fields.next()?;
        let entry_uid = fields.next()?.parse::<u32>().ok();
        let entry_gid = fields.next()?.parse::<u32>().ok();
        if entry_uid == Some(uid) {
            return entry_gid;
        }
    }
    None
}

// ============================================================================
// Linux Flash Execution
// ============================================================================

#[cfg(target_os = "linux")]
fn execute_flash_linux(
    device: &str,
    image_file: File,
    is_zst: bool,
    plan: &PartitionPlan,
) -> Result<String, FlashError> {
    use std::os::unix::fs::FileTypeExt;
    use std::thread;
    use std::time::Duration;

    let meta = std::fs::metadata(device).map_err(|e| {
        FlashError::ExecutionFailed(format!("target device '{device}' is not accessible: {e}"))
    })?;
    if !meta.file_type().is_block_device() {
        return Err(FlashError::ExecutionFailed(format!(
            "target '{device}' is not a block device"
        )));
    }

    // 1. Unmount any currently mounted partitions on the target drive (deepest first).
    unmount_device_partitions_linux(device)?;

    // 2. Stream-decompress `.img.zst` (or raw `.img`) directly from the verified handle.
    stream_os_image_to_device(image_file, is_zst, device)?;

    // 3. Re-read partition table and wait for udev.
    settle_partitions_linux(device);

    // 4. Create Option A p4 (PERGAMON, 0700 exFAT) + p5 (PERG-DATA, 8300 Linux FS).
    let data_gib = plan.perg_data_gib();
    let p4_spec = format!("4:0:-{data_gib}G");
    run_checked("sgdisk", &["-e", device])?;
    let _ = Command::new("sgdisk").args(["-d", "5", device]).output();
    let _ = Command::new("sgdisk").args(["-d", "4", device]).output();
    run_checked(
        "sgdisk",
        &["-n", &p4_spec, "-t", "4:0700", "-c", "4:PERGAMON", device],
    )?;
    run_checked(
        "sgdisk",
        &["-n", "5:0:0", "-t", "5:8300", "-c", "5:PERG-DATA", device],
    )?;

    // 5. Inform kernel and wait for partition nodes to appear.
    settle_partitions_linux(device);
    let p4 = partition_device_path(device, 4);
    let p5 = partition_device_path(device, 5);
    for _ in 0..25 {
        if Path::new(&p4).exists() && Path::new(&p5).exists() {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    if !Path::new(&p4).exists() || !Path::new(&p5).exists() {
        return Err(FlashError::ExecutionFailed(format!(
            "partition nodes '{p4}' and '{p5}' did not appear after partitioning {device}"
        )));
    }

    // 6. Wipe old filesystem headers on p4 & p5, format p4 as exFAT, and leave p5 unformatted
    //    for automatic first-boot `mkfs.ext4 -L PERG-DATA` by the Live OS.
    run_checked("wipefs", &["-a", &p4, &p5])?;
    run_checked("mkfs.exfat", &["-L", "PERGAMON", &p4])?;

    // 7. Mount `PERGAMON` (p4) with invoking-user ownership and return the mount path.
    mount_pergamon_linux(&p4)
}

#[cfg(target_os = "linux")]
fn unmount_device_partitions_linux(device: &str) -> Result<(), FlashError> {
    let json_output = match Command::new("lsblk")
        .args(["--json", "-o", "NAME,MOUNTPOINT,MOUNTPOINTS", device])
        .output()
    {
        Ok(out) if out.status.success() => out,
        Ok(_) => Command::new("lsblk")
            .args(["--json", "-o", "NAME,MOUNTPOINT", device])
            .output()
            .map_err(|e| FlashError::ExecutionFailed(format!("failed to invoke lsblk: {e}")))?,
        Err(e) => {
            return Err(FlashError::ExecutionFailed(format!(
                "failed to invoke lsblk: {e}"
            )));
        }
    };

    if !json_output.status.success() {
        return Ok(());
    }

    let stdout = String::from_utf8_lossy(&json_output.stdout);
    let mounts = parse_lsblk_mountpoints_json(&stdout)?;

    for mnt in mounts {
        if mnt.eq_ignore_ascii_case("[SWAP]") {
            return Err(FlashError::ExecutionFailed(format!(
                "refusing to flash '{device}': active swap partition detected"
            )));
        }
        run_checked("umount", &[&mnt])?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn settle_partitions_linux(device: &str) {
    let _ = Command::new("partprobe").arg(device).output();
    match Command::new("udevadm").arg("settle").output() {
        Ok(out) if out.status.success() => {}
        _ => std::thread::sleep(std::time::Duration::from_secs(2)),
    }
}

#[cfg(target_os = "linux")]
fn resolve_invoking_user_ids_linux() -> Option<(u32, u32)> {
    let (uid, from_sudo) = if let Ok(v) = std::env::var("PKEXEC_UID")
        && let Ok(u) = v.trim().parse::<u32>()
        && u > 0
    {
        (u, false)
    } else if let Ok(v) = std::env::var("SUDO_UID")
        && let Ok(u) = v.trim().parse::<u32>()
        && u > 0
    {
        (u, true)
    } else {
        return None;
    };

    if from_sudo
        && let Ok(g_str) = std::env::var("SUDO_GID")
        && let Ok(gid) = g_str.trim().parse::<u32>()
    {
        return Some((uid, gid));
    }

    if let Ok(out) = Command::new("id").args(["-g", &uid.to_string()]).output()
        && out.status.success()
        && let Ok(gid) = String::from_utf8_lossy(&out.stdout).trim().parse::<u32>()
    {
        return Some((uid, gid));
    }

    if let Ok(passwd) = std::fs::read_to_string("/etc/passwd")
        && let Some(gid) = lookup_gid_in_passwd(&passwd, uid)
    {
        return Some((uid, gid));
    }

    Some((uid, uid))
}

#[cfg(target_os = "linux")]
fn mount_pergamon_linux(p4: &str) -> Result<String, FlashError> {
    use std::os::unix::fs::PermissionsExt;

    let dev_tag = Path::new(p4)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("pergamon");

    // When invoked as root on behalf of a non-zero desktop user (via pkexec/sudo), do NOT
    // call `udisksctl mount` as root (which mounts root-owned under `/run/media/root/`).
    // Instead mount directly at a 0755-traversable path owned by the invoking UID/GID.
    if let Some((uid, gid)) = resolve_invoking_user_ids_linux() {
        let mount_dir = format!("/mnt/pergamon-imager-{dev_tag}");
        std::fs::create_dir_all(&mount_dir)?;
        let _ = std::fs::set_permissions(&mount_dir, std::fs::Permissions::from_mode(0o755));
        let mount_opts = format!("noatime,uid={uid},gid={gid},umask=022");
        run_checked("mount", &["-t", "exfat", "-o", &mount_opts, p4, &mount_dir])?;
        return Ok(mount_dir);
    }

    // Non-elevated or root-desktop invocation: prefer `udisksctl` if available.
    if let Ok(out) = Command::new("udisksctl")
        .args(["mount", "-b", p4, "--no-user-interaction"])
        .output()
        && out.status.success()
    {
        if let Ok(findmnt) = Command::new("findmnt")
            .args(["-nr", "-o", "TARGET", "-S", p4])
            .output()
            && findmnt.status.success()
            && let Some(target) = String::from_utf8_lossy(&findmnt.stdout)
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
        {
            return Ok(target.to_string());
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        if let Some(idx) = stdout.find(" at ") {
            let mnt = stdout[idx + 4..].trim().trim_end_matches('.');
            if !mnt.is_empty() {
                return Ok(mnt.to_string());
            }
        }
    }

    let mount_dir = format!("/mnt/pergamon-imager-{dev_tag}");
    std::fs::create_dir_all(&mount_dir)?;
    let _ = std::fs::set_permissions(&mount_dir, std::fs::Permissions::from_mode(0o755));
    run_checked(
        "mount",
        &["-t", "exfat", "-o", "noatime,umask=000", p4, &mount_dir],
    )?;
    Ok(mount_dir)
}

// ============================================================================
// macOS Flash Execution
// ============================================================================

#[cfg(target_os = "macos")]
fn execute_flash_macos(
    device: &str,
    image_file: File,
    is_zst: bool,
    plan: &PartitionPlan,
) -> Result<String, FlashError> {
    use std::fs::OpenOptions;

    let disk_dev = if let Some(rest) = device.strip_prefix("/dev/rdisk") {
        format!("/dev/disk{rest}")
    } else {
        device.to_string()
    };
    let raw_dev = if let Some(rest) = disk_dev.strip_prefix("/dev/disk") {
        format!("/dev/rdisk{rest}")
    } else {
        disk_dev.clone()
    };

    // 1. Unmount all volumes on the disk.
    run_checked("diskutil", &["unmountDisk", "force", &disk_dev])?;

    // 2. Write OS image (partitions 1-3) to raw device (`/dev/rdiskN`) using 4096-byte writes.
    stream_os_image_to_device(image_file, is_zst, &raw_dev)?;

    // 3. Expand GPT, write Option A p4 (`PERGAMON`) + p5 (`PERG-DATA`), and wipe stale
    //    superblocks at head/tail of p4 and p5 in pure Rust.
    {
        let mut raw_handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&raw_dev)
            .map_err(|e| {
                FlashError::ExecutionFailed(format!(
                    "failed to open '{raw_dev}' for GPT expansion: {e}"
                ))
            })?;
        expand_gpt_and_add_option_a_partitions(&mut raw_handle, plan.drive_capacity_bytes, plan)?;
        raw_handle.sync_all()?;
    }

    // 4. Refresh kernel view of partitions, format p4 as exFAT, leave p5 unformatted.
    run_checked("diskutil", &["unmountDisk", "force", &disk_dev])?;
    let raw_p4 = partition_device_path(&raw_dev, 4);
    let disk_p4 = partition_device_path(&disk_dev, 4);
    run_checked("newfs_exfat", &["-v", "PERGAMON", &raw_p4])?;

    // 5. Mount `PERGAMON` and query its mount point.
    run_checked("diskutil", &["mount", &disk_p4])?;
    let info = run_checked("diskutil", &["info", &disk_p4])?;
    for line in info.lines() {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("Mount Point")
        {
            let mp = v.trim();
            if !mp.is_empty() {
                return Ok(mp.to_string());
            }
        }
    }

    Err(FlashError::ExecutionFailed(format!(
        "mounted {disk_p4} but could not determine macOS Mount Point"
    )))
}

// ============================================================================
// Windows Flash Execution
// ============================================================================

#[cfg(target_os = "windows")]
fn execute_flash_windows(
    device: &str,
    image_file: File,
    is_zst: bool,
    plan: &PartitionPlan,
) -> Result<String, FlashError> {
    use std::fs::OpenOptions;

    let disk_num = device
        .strip_prefix(r"\\.\PhysicalDrive")
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| {
            FlashError::ExecutionFailed(format!("invalid Windows physical drive '{device}'"))
        })?;

    // 1. Bring disk online and dismount/clean existing partitions so raw writes succeed.
    run_diskpart_script(&format!(
        "select disk {disk_num}\nonline disk noerr\nattributes disk clear readonly noerr\nclean\n"
    ))?;

    // 2. Write OS image (partitions 1-3) directly to `\\.\PhysicalDriveN` using 4096-byte writes.
    stream_os_image_to_device(image_file, is_zst, device)?;

    // 3. Expand GPT, write Option A p4 (`PERGAMON`) + p5 (`PERG-DATA` with Linux FS GUID),
    //    and wipe stale superblocks at head/tail of p4 and p5 in pure Rust.
    {
        let mut raw_handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(device)
            .map_err(|e| {
                FlashError::ExecutionFailed(format!(
                    "failed to open '{device}' for GPT expansion: {e}"
                ))
            })?;
        expand_gpt_and_add_option_a_partitions(&mut raw_handle, plan.drive_capacity_bytes, plan)?;
        raw_handle.sync_all()?;
    }

    // 4. Rescan disk so Windows discovers the newly written Option A GPT table, assign a drive
    //    letter to Partition 4 (`PERGAMON`), and format it as exFAT (leaving Partition 5 raw).
    run_diskpart_script(&format!("rescan\nselect disk {disk_num}\n"))?;
    let assign_and_letter_script = format!(
        "Update-HostStorageCache; \
         $p = Get-Partition -DiskNumber {disk_num} -PartitionNumber 4 -ErrorAction Stop; \
         if (-not $p.DriveLetter) {{ $p | Add-PartitionAccessPath -AssignDriveLetter; $p = Get-Partition -DiskNumber {disk_num} -PartitionNumber 4 -ErrorAction Stop }}; \
         $p.DriveLetter"
    );
    let drive_letter = run_checked(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &assign_and_letter_script,
        ],
    )?;
    let letter = drive_letter.trim().chars().next().ok_or_else(|| {
        FlashError::ExecutionFailed(format!(
            "partition 4 on PhysicalDrive{disk_num} was not assigned a Windows drive letter"
        ))
    })?;

    let vol = format!("{letter}:");
    run_checked(
        "format.com",
        &[&vol, "/FS:exFAT", "/V:PERGAMON", "/Q", "/Y"],
    )?;

    Ok(format!("{letter}:\\"))
}

#[cfg(target_os = "windows")]
fn run_diskpart_script(script: &str) -> Result<String, FlashError> {
    let mut child = Command::new("diskpart")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| FlashError::ExecutionFailed(format!("failed to invoke diskpart: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(script.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(FlashError::ExecutionFailed(format!(
            "diskpart failed: {} {}",
            stderr.trim(),
            stdout.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1_000_000_000;

    #[test]
    fn option_a_partition_math_across_drive_sizes() {
        // 256 GB class (< 384 GB) -> 8 GiB PERG-DATA
        let plan_256 = compute_option_a_plan("/dev/sdb", 256 * GB).expect("256 GB plan");
        assert_eq!(plan_256.partitions.len(), 5);
        assert_eq!(plan_256.perg_data_bytes, 8 * GIB);
        assert_eq!(plan_256.perg_data_gib(), 8);
        assert_eq!(
            plan_256.pergamon_bytes,
            256 * GB - OS_PARTITIONS_OVERHEAD_BYTES - 8 * GIB
        );

        assert_eq!(plan_256.partitions[0].index, 1);
        assert_eq!(plan_256.partitions[0].label, None);
        assert_eq!(plan_256.partitions[0].type_guid, GUID_BIOS_BOOT);
        assert_eq!(plan_256.partitions[0].size_bytes, MIB);

        assert_eq!(plan_256.partitions[1].index, 2);
        assert_eq!(plan_256.partitions[1].label.as_deref(), Some("PERG-EFI"));
        assert_eq!(plan_256.partitions[1].type_guid, GUID_EFI_SYSTEM);
        assert_eq!(plan_256.partitions[1].size_bytes, 512 * MIB);

        assert_eq!(plan_256.partitions[2].index, 3);
        assert_eq!(plan_256.partitions[2].label.as_deref(), Some("PERG-SYS"));
        assert_eq!(plan_256.partitions[2].type_guid, GUID_LINUX_FS);
        assert_eq!(plan_256.partitions[2].size_bytes, 2 * GIB);

        assert_eq!(plan_256.partitions[3].index, 4);
        assert_eq!(plan_256.partitions[3].label.as_deref(), Some("PERGAMON"));
        assert_eq!(plan_256.partitions[3].type_guid, GUID_MS_BASIC_DATA);
        assert_eq!(plan_256.partitions[3].filesystem, "exfat");
        assert_eq!(plan_256.partitions[3].size_bytes, plan_256.pergamon_bytes);

        assert_eq!(plan_256.partitions[4].index, 5);
        assert_eq!(plan_256.partitions[4].label.as_deref(), Some("PERG-DATA"));
        assert_eq!(plan_256.partitions[4].type_guid, GUID_LINUX_FS);
        assert_eq!(plan_256.partitions[4].size_bytes, 8 * GIB);

        let sum_256: u64 = plan_256.partitions.iter().map(|p| p.size_bytes).sum();
        assert_eq!(sum_256, 256 * GB);

        // 512 GB class (384 GB .. < 768 GB) -> 16 GiB PERG-DATA
        let plan_512 = compute_option_a_plan("/dev/sdb", 512 * GB).expect("512 GB plan");
        assert_eq!(plan_512.perg_data_bytes, 16 * GIB);
        assert_eq!(plan_512.perg_data_gib(), 16);
        assert_eq!(
            plan_512.pergamon_bytes,
            512 * GB - OS_PARTITIONS_OVERHEAD_BYTES - 16 * GIB
        );
        let sum_512: u64 = plan_512.partitions.iter().map(|p| p.size_bytes).sum();
        assert_eq!(sum_512, 512 * GB);

        // 1 TB class (>= 768 GB) -> 32 GiB PERG-DATA
        let plan_1tb = compute_option_a_plan("/dev/sdb", 1000 * GB).expect("1 TB plan");
        assert_eq!(plan_1tb.perg_data_bytes, 32 * GIB);
        assert_eq!(plan_1tb.perg_data_gib(), 32);
        assert_eq!(
            plan_1tb.pergamon_bytes,
            1000 * GB - OS_PARTITIONS_OVERHEAD_BYTES - 32 * GIB
        );
        let sum_1tb: u64 = plan_1tb.partitions.iter().map(|p| p.size_bytes).sum();
        assert_eq!(sum_1tb, 1000 * GB);

        // Minimum boundary (16 GiB) succeeds; below 16 GiB fails.
        assert!(compute_option_a_plan("/dev/sdb", 16 * GIB).is_ok());
        assert!(matches!(
            compute_option_a_plan("/dev/sdb", 16 * GIB - 1),
            Err(FlashError::DriveTooSmall(_))
        ));
        assert!(matches!(
            compute_option_a_plan("/dev/sdb", 8 * GIB),
            Err(FlashError::DriveTooSmall(_))
        ));
    }

    #[test]
    fn blake3_image_verification_valid_and_tampered() {
        let tmp_path =
            std::env::temp_dir().join(format!("pergamon-flasher-test-{}.img", std::process::id()));
        let payload = b"pergamon-live-os-test-image-payload-0123456789";
        {
            let mut f = File::create(&tmp_path).expect("create temp image");
            f.write_all(payload).expect("write temp image");
        }

        let expected = blake3::hash(payload).to_hex().to_string();
        let verified = verify_image_blake3(&tmp_path, &expected).expect("valid blake3 must pass");
        assert_eq!(verified, expected);

        // Uppercase expected hex should also verify cleanly.
        assert!(verify_image_blake3(&tmp_path, &expected.to_ascii_uppercase()).is_ok());

        // Tamper 1 byte in file -> must fail with IntegrityMismatch.
        {
            let mut f = File::create(&tmp_path).expect("overwrite temp image");
            let mut tampered = payload.to_vec();
            tampered[0] ^= 0xff;
            f.write_all(&tampered).expect("write tampered image");
        }
        let err = verify_image_blake3(&tmp_path, &expected).expect_err("tampered image must fail");
        assert!(matches!(err, FlashError::IntegrityMismatch { .. }));

        // Invalid hex digest format must fail.
        assert!(verify_image_blake3(&tmp_path, "not-a-valid-hex").is_err());

        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn ed25519_verification_uses_rfc8032_vector() {
        // RFC 8032 Section 7.1 Test Vector 1 (empty message) & Test Vector 2 (1-byte 0x72).
        let pk_v1 = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
        let sig_v1 = "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
                      5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b";
        verify_image_ed25519(b"", sig_v1, pk_v1).expect("RFC 8032 vector 1 must verify");

        // Tampered message must fail.
        assert!(verify_image_ed25519(b"tampered", sig_v1, pk_v1).is_err());

        // RFC 8032 Test Vector 2 (`0x72`).
        let pk_v2 = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";
        let sig_v2 = "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
                      085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00";
        verify_image_ed25519(&[0x72], sig_v2, pk_v2).expect("RFC 8032 vector 2 must verify");
        assert!(verify_image_ed25519(&[0x73], sig_v2, pk_v2).is_err());
    }

    #[test]
    fn partition_device_path_handles_scsi_nvme_mmc_by_id_and_macos() {
        assert_eq!(partition_device_path("/dev/sdb", 4), "/dev/sdb4");
        assert_eq!(partition_device_path("/dev/nvme1n1", 5), "/dev/nvme1n1p5");
        assert_eq!(partition_device_path("/dev/mmcblk0", 4), "/dev/mmcblk0p4");
        assert_eq!(
            partition_device_path("/dev/disk/by-id/usb-SanDisk", 4),
            "/dev/disk/by-id/usb-SanDisk-part4"
        );
        assert_eq!(partition_device_path("/dev/disk2", 4), "/dev/disk2s4");
        assert_eq!(partition_device_path("/dev/rdisk2", 4), "/dev/rdisk2s4");
    }

    #[test]
    fn pure_rust_gpt_expander_creates_valid_option_a_layout_and_wipes_superblocks() {
        let disk_size = 16 * GIB;
        let total_lbas = disk_size / SECTOR_SIZE;
        let tmp_img = std::env::temp_dir().join(format!(
            "pergamon-gpt-expand-test-{}.img",
            std::process::id()
        ));
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_img)
            .expect("create synthetic disk image");
        f.set_len(disk_size).expect("set sparse disk length");

        // Build a synthetic 3-partition base OS image GPT (1 MiB BIOS + 512 MiB EFI + 2 GiB SYS).
        let num_entries = 128u32;
        let entry_size = 128u32;
        let mut part_array = vec![0u8; (num_entries * entry_size) as usize];
        let disk_guid: [u8; 16] = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
            0xff, 0x01,
        ];
        // p1: LBA 2048..4095 (1 MiB)
        write_gpt_entry(
            &mut part_array[0..128],
            &parse_gpt_guid(GUID_BIOS_BOOT).unwrap(),
            &derive_unique_partition_guid(&disk_guid, 1),
            2048,
            4095,
            "",
        );
        // p2: LBA 4096..1_052_671 (512 MiB)
        write_gpt_entry(
            &mut part_array[128..256],
            &parse_gpt_guid(GUID_EFI_SYSTEM).unwrap(),
            &derive_unique_partition_guid(&disk_guid, 2),
            4096,
            4096 + 512 * 2048 - 1,
            "PERG-EFI",
        );
        // p3: LBA 1_052_672..5_246_975 (2 GiB)
        let p3_start = 4096 + 512 * 2048;
        let p3_end = p3_start + 2 * 1024 * 2048 - 1;
        write_gpt_entry(
            &mut part_array[256..384],
            &parse_gpt_guid(GUID_LINUX_FS).unwrap(),
            &derive_unique_partition_guid(&disk_guid, 3),
            p3_start,
            p3_end,
            "PERG-SYS",
        );

        let initial_array_crc = crc32_ieee(&part_array);
        let initial_last_usable = p3_end + 100;
        let initial_backup_lba = initial_last_usable + 33;

        let mut hdr = [0u8; 512];
        hdr[0..8].copy_from_slice(b"EFI PART");
        hdr[8..12].copy_from_slice(&[0x00, 0x00, 0x01, 0x00]);
        hdr[12..16].copy_from_slice(&92u32.to_le_bytes());
        hdr[24..32].copy_from_slice(&1u64.to_le_bytes());
        hdr[32..40].copy_from_slice(&initial_backup_lba.to_le_bytes());
        hdr[40..48].copy_from_slice(&34u64.to_le_bytes());
        hdr[48..56].copy_from_slice(&initial_last_usable.to_le_bytes());
        hdr[56..72].copy_from_slice(&disk_guid);
        hdr[72..80].copy_from_slice(&2u64.to_le_bytes());
        hdr[80..84].copy_from_slice(&num_entries.to_le_bytes());
        hdr[84..88].copy_from_slice(&entry_size.to_le_bytes());
        hdr[88..92].copy_from_slice(&initial_array_crc.to_le_bytes());
        let hdr_crc = crc32_ieee(&hdr[..92]);
        hdr[16..20].copy_from_slice(&hdr_crc.to_le_bytes());

        f.seek(SeekFrom::Start(SECTOR_SIZE)).unwrap();
        f.write_all(&hdr).unwrap();
        f.seek(SeekFrom::Start(2 * SECTOR_SIZE)).unwrap();
        f.write_all(&part_array).unwrap();

        // Plant non-zero stale superblock junk at the expected head/tail of p4 and p5.
        let expected_p4_start = p3_end + 1; // already 2048-sector aligned
        let expected_usable_end = ((total_lbas - 34 + 1) / ALIGN_LBAS_1MIB) * ALIGN_LBAS_1MIB;
        let expected_p5_start = expected_usable_end - (8 * GIB / SECTOR_SIZE);
        for offset in [
            expected_p4_start * SECTOR_SIZE,
            expected_p5_start * SECTOR_SIZE - 4096,
            expected_p5_start * SECTOR_SIZE,
            expected_usable_end * SECTOR_SIZE - 4096,
        ] {
            f.seek(SeekFrom::Start(offset)).unwrap();
            f.write_all(&[0xAB; 4096]).unwrap();
        }

        let plan = compute_option_a_plan("/dev/sdzz", disk_size).expect("16 GiB plan");
        let layout = expand_gpt_and_add_option_a_partitions(&mut f, disk_size, &plan)
            .expect("GPT expansion must succeed");

        // Verify 1 MiB alignment and Option A boundaries.
        assert_eq!(layout.p4_start_lba % ALIGN_LBAS_1MIB, 0);
        assert_eq!(layout.p5_start_lba % ALIGN_LBAS_1MIB, 0);
        assert_eq!(layout.p4_end_lba + 1, layout.p5_start_lba);
        assert_eq!(
            (layout.p5_end_lba - layout.p5_start_lba + 1) * SECTOR_SIZE,
            8 * GIB
        );
        assert_eq!(layout.backup_header_lba, total_lbas - 1);
        assert_eq!(layout.backup_array_lba, total_lbas - 33);
        assert_eq!(layout.last_usable_lba, total_lbas - 34);

        // Verify Protective MBR at LBA 0.
        let mut mbr = [0u8; 512];
        f.seek(SeekFrom::Start(0)).unwrap();
        f.read_exact(&mut mbr).unwrap();
        assert_eq!(mbr[450], 0xEE);
        assert_eq!(&mbr[510..512], &[0x55, 0xAA]);

        // Verify Primary & Secondary GPT headers and CRC32s.
        let mut pri = [0u8; 512];
        f.seek(SeekFrom::Start(SECTOR_SIZE)).unwrap();
        f.read_exact(&mut pri).unwrap();
        assert_eq!(&pri[0..8], b"EFI PART");
        assert_eq!(
            u64::from_le_bytes(pri[32..40].try_into().unwrap()),
            total_lbas - 1
        );
        let pri_stored_crc = u32::from_le_bytes(pri[16..20].try_into().unwrap());
        let mut pri_check = pri[..92].to_vec();
        pri_check[16..20].fill(0);
        assert_eq!(pri_stored_crc, crc32_ieee(&pri_check));

        let mut bak = [0u8; 512];
        f.seek(SeekFrom::Start((total_lbas - 1) * SECTOR_SIZE))
            .unwrap();
        f.read_exact(&mut bak).unwrap();
        assert_eq!(&bak[0..8], b"EFI PART");
        assert_eq!(
            u64::from_le_bytes(bak[24..32].try_into().unwrap()),
            total_lbas - 1
        );
        assert_eq!(u64::from_le_bytes(bak[32..40].try_into().unwrap()), 1);
        let bak_stored_crc = u32::from_le_bytes(bak[16..20].try_into().unwrap());
        let mut bak_check = bak[..92].to_vec();
        bak_check[16..20].fill(0);
        assert_eq!(bak_stored_crc, crc32_ieee(&bak_check));

        // Verify primary and backup partition arrays match and contain p4 + p5 GUIDs & UTF-16LE labels.
        let mut pri_arr = vec![0u8; (num_entries * entry_size) as usize];
        f.seek(SeekFrom::Start(2 * SECTOR_SIZE)).unwrap();
        f.read_exact(&mut pri_arr).unwrap();
        let mut bak_arr = vec![0u8; (num_entries * entry_size) as usize];
        f.seek(SeekFrom::Start(layout.backup_array_lba * SECTOR_SIZE))
            .unwrap();
        f.read_exact(&mut bak_arr).unwrap();
        assert_eq!(pri_arr, bak_arr);
        assert_eq!(
            u32::from_le_bytes(pri[88..92].try_into().unwrap()),
            crc32_ieee(&pri_arr)
        );
        assert_eq!(
            &pri_arr[3 * 128..3 * 128 + 16],
            &parse_gpt_guid(GUID_MS_BASIC_DATA).unwrap()
        );
        assert_eq!(
            &pri_arr[3 * 128 + 56..3 * 128 + 128],
            &encode_utf16le_gpt_name("PERGAMON")
        );
        assert_eq!(
            &pri_arr[4 * 128..4 * 128 + 16],
            &parse_gpt_guid(GUID_LINUX_FS).unwrap()
        );
        assert_eq!(
            &pri_arr[4 * 128 + 56..4 * 128 + 128],
            &encode_utf16le_gpt_name("PERG-DATA")
        );

        // Verify stale superblocks at head & tail of p4 and p5 were wiped to zero.
        let mut check_4k = [0xFFu8; 4096];
        for offset in [
            layout.p4_start_lba * SECTOR_SIZE,
            (layout.p4_end_lba + 1) * SECTOR_SIZE - 4096,
            layout.p5_start_lba * SECTOR_SIZE,
            (layout.p5_end_lba + 1) * SECTOR_SIZE - 4096,
        ] {
            f.seek(SeekFrom::Start(offset)).unwrap();
            f.read_exact(&mut check_4k).unwrap();
            assert!(
                check_4k.iter().all(|&b| b == 0),
                "expected wiped zero bytes at offset {offset}"
            );
        }

        let _ = std::fs::remove_file(&tmp_img);
    }

    #[test]
    fn copy_aligned_4k_pads_and_aligns_irregular_reads() {
        struct ChunkyReader<'a> {
            data: &'a [u8],
            pos: usize,
            chunks: &'a [usize],
            idx: usize,
        }
        impl Read for ChunkyReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let step = self.chunks[self.idx % self.chunks.len()];
                self.idx += 1;
                let n = step.min(buf.len()).min(self.data.len() - self.pos);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        struct RecordingWriter {
            writes: Vec<usize>,
            out: Vec<u8>,
        }
        impl Write for RecordingWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.writes.push(buf.len());
                self.out.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        // 10_000 bytes is not a multiple of 4096 -> padded to 12_288 bytes.
        let payload: Vec<u8> = (0..10_000u32).map(|i| ((i % 251) + 1) as u8).collect();
        let mut reader = ChunkyReader {
            data: &payload,
            pos: 0,
            chunks: &[13, 777, 3000, 511],
            idx: 0,
        };
        let mut writer = RecordingWriter {
            writes: Vec::new(),
            out: Vec::new(),
        };
        let mut buf = vec![0u8; 8192]; // 2 * 4096

        let written = copy_aligned_4k(&mut reader, &mut writer, &mut buf).expect("aligned copy");
        assert_eq!(written, 12_288);
        assert_eq!(writer.writes, vec![8192, 4096]);
        assert!(writer.writes.iter().all(|w| w % 4096 == 0));
        assert_eq!(&writer.out[..10_000], payload.as_slice());
        assert!(writer.out[10_000..].iter().all(|&b| b == 0));
    }

    #[test]
    fn lsblk_mountpoints_json_preserves_spaces_and_passwd_gid_lookup() {
        let json = r#"{
            "blockdevices": [
                {
                    "name": "sdb",
                    "mountpoint": null,
                    "mountpoints": [null],
                    "children": [
                        {
                            "name": "sdb1",
                            "mountpoint": "/run/media/alice/NO NAME",
                            "mountpoints": ["/run/media/alice/NO NAME"]
                        },
                        {
                            "name": "sdb2",
                            "mountpoint": "/run/media/alice/NO NAME/sub",
                            "mountpoints": ["/run/media/alice/NO NAME/sub"]
                        }
                    ]
                }
            ]
        }"#;
        let mounts = parse_lsblk_mountpoints_json(json).expect("parse mounts json");
        assert_eq!(
            mounts,
            vec!["/run/media/alice/NO NAME/sub", "/run/media/alice/NO NAME"]
        );

        let passwd =
            "root:x:0:0:root:/root:/bin/bash\nalice:x:1000:1001:Alice:/home/alice:/bin/zsh\n";
        assert_eq!(lookup_gid_in_passwd(passwd, 1000), Some(1001));
        assert_eq!(lookup_gid_in_passwd(passwd, 9999), None);
    }

    #[test]
    fn dry_run_validates_image_and_plan_without_modifying_disk() {
        let tmp_img =
            std::env::temp_dir().join(format!("pergamon-dryrun-img-{}.img", std::process::id()));
        let data = b"dry-run-os-image-bytes";
        std::fs::write(&tmp_img, data).expect("write dry-run image");
        let digest = blake3::hash(data).to_hex().to_string();

        let req = FlashRequest {
            drive_id: "/dev/sdzz".to_string(),
            drive_capacity_bytes: 256 * GB,
            os_image_path: tmp_img.to_string_lossy().to_string(),
            expected_blake3: Some(digest.clone()),
        };

        let outcome = execute_flash_plan(&req, true).expect("dry-run should succeed");
        assert!(outcome.dry_run);
        assert_eq!(outcome.verified_blake3.as_deref(), Some(digest.as_str()));
        assert_eq!(outcome.pergamon_mount_path, None);
        assert!(!outcome.planned_steps.is_empty());

        // Partition path must still be rejected even in dry-run!
        let bad_req = FlashRequest {
            drive_id: "/dev/sdzz1".to_string(),
            ..req
        };
        assert!(execute_flash_plan(&bad_req, true).is_err());

        let _ = std::fs::remove_file(&tmp_img);
    }
}

//! Cross-platform removable USB drive enumeration and strict system-disk safety guards.

use std::collections::{HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use std::process::Command;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Mount points whose backing disks MUST NEVER be exposed or flashed.
pub const PROTECTED_MOUNT_POINTS: &[&str] = &[
    "/",
    "/boot",
    "/boot/efi",
    "/usr",
    "/var",
    "/home",
    "/run/live/medium",
];

/// Metadata for a detected storage drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveInfo {
    /// Platform-specific raw device identifier (used internally; never shown in main UI).
    pub id: String,
    /// Human-friendly model name (e.g. `"SanDisk Extreme Pro"`).
    pub name: String,
    /// Total advertised capacity in bytes.
    pub capacity_bytes: u64,
    /// Transport bus label (e.g. `"USB 3.0"`, `"USB"`, `"NVMe"`, `"SATA"`).
    pub bus_type: String,
    /// Whether the OS marks this block device as removable.
    pub removable: bool,
    /// Whether this disk hosts the OS root, boot, EFI, or swap partition.
    pub is_system_disk: bool,
    /// Currently mounted paths on this drive, if any.
    #[serde(default)]
    pub mount_points: Vec<String>,
    /// True if an existing `PERGAMON` partition was detected on this drive.
    #[serde(default)]
    pub has_pergamon_partition: bool,
}

/// Errors encountered while enumerating or validating removable drives.
#[derive(Debug, Error)]
pub enum DriveError {
    #[error("drive enumeration failed: {0}")]
    EnumerationFailed(String),
    #[error("drive '{0}' rejected by system-disk safety guard")]
    UnsafeTargetDrive(String),
    #[error("invalid target device path '{0}': {1}")]
    InvalidDevicePath(String, String),
}

/// Enumerate removable USB drives safe to use as Pergamon vault targets.
pub fn list_removable_drives() -> Result<Vec<DriveInfo>, DriveError> {
    #[cfg(target_os = "linux")]
    {
        list_removable_drives_linux()
    }
    #[cfg(target_os = "macos")]
    {
        list_removable_drives_macos()
    }
    #[cfg(target_os = "windows")]
    {
        list_removable_drives_windows()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Err(DriveError::EnumerationFailed(
            "removable drive discovery is not supported on this platform".to_string(),
        ))
    }
}

/// Safety predicate that MUST pass before any drive is shown or flashed.
///
/// Rejects internal, boot/system, non-removable, zero-capacity, non-USB disks,
/// invalid device paths, and drives with protected system mount points.
pub fn is_safe_target_drive(drive: &DriveInfo) -> bool {
    if !drive.removable || drive.is_system_disk || drive.capacity_bytes == 0 {
        return false;
    }
    if !drive.bus_type.to_ascii_uppercase().contains("USB") {
        return false;
    }
    if has_protected_mount_point(&drive.mount_points) {
        return false;
    }
    validate_device_path_syntax(&drive.id).is_ok()
}

fn is_canonical_uint(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'))
}

fn is_canonical_positive_uint(s: &str) -> bool {
    is_canonical_uint(s) && s != "0"
}

/// Returns `true` if `path` is a canonical macOS whole-disk device path (`/dev/diskN` or
/// `/dev/rdiskN` where `N` is a canonical decimal index without leading zeros).
pub fn is_macos_disk_path(path: &str) -> bool {
    let Some(rest) = path
        .strip_prefix("/dev/rdisk")
        .or_else(|| path.strip_prefix("/dev/disk"))
    else {
        return false;
    };
    is_canonical_uint(rest)
}

/// Validate only the syntactic structure of a whole-disk device path across platforms.
///
/// Rejects empty strings, whitespace, control characters, shell metacharacters, path
/// traversal (`..`), leading-zero device index aliases (`PhysicalDrive00`, `disk00`),
/// virtual devices (`loop`, `ram`, `zram`, `dm-*`, `mapper`, `md`, `lvm-*`),
/// and partition paths (`/dev/sdb1`, `/dev/nvme0n1p1`, `/dev/disk2s1`, `-part1`).
pub fn validate_device_path_syntax(device_path: &str) -> Result<String, DriveError> {
    let raw = device_path;
    if raw.is_empty() || raw != raw.trim() {
        return Err(DriveError::InvalidDevicePath(
            raw.to_string(),
            "device path must be non-empty without surrounding whitespace".to_string(),
        ));
    }

    if raw.bytes().any(|b| {
        b < 0x20
            || b == 0x7f
            || matches!(
                b,
                b';' | b'|' | b'&' | b'$' | b'`' | b'\'' | b'"' | b'<' | b'>' | b' ' | b'\t'
            )
    }) {
        return Err(DriveError::InvalidDevicePath(
            raw.to_string(),
            "device path contains disallowed control or shell characters".to_string(),
        ));
    }

    if raw.contains("..") {
        return Err(DriveError::InvalidDevicePath(
            raw.to_string(),
            "path traversal ('..') is forbidden".to_string(),
        ));
    }

    // Windows physical drive: `\\.\PhysicalDriveN` (rejecting leading zeros such as `00`).
    if let Some(rest) = raw.strip_prefix(r"\\.\PhysicalDrive") {
        if is_canonical_uint(rest) {
            return Ok(raw.to_string());
        }
        return Err(DriveError::InvalidDevicePath(
            raw.to_string(),
            "Windows target must be of the form \\\\.\\PhysicalDrive<N> without leading zeros"
                .to_string(),
        ));
    }

    // POSIX device paths under `/dev/`
    let Some(dev_rel) = raw.strip_prefix("/dev/") else {
        return Err(DriveError::InvalidDevicePath(
            raw.to_string(),
            "target must be a whole-disk device under /dev/ or \\\\.\\PhysicalDrive<N>".to_string(),
        ));
    };

    if dev_rel.is_empty() || dev_rel.contains("//") || dev_rel.ends_with('/') {
        return Err(DriveError::InvalidDevicePath(
            raw.to_string(),
            "malformed /dev/ path".to_string(),
        ));
    }

    // Allow `/dev/disk/by-id/<id>` whole-disk symlinks (rejecting `-partN` and virtual
    // device-mapper/LVM/MDRAID identifiers).
    if let Some(by_id) = dev_rel.strip_prefix("disk/by-id/") {
        if by_id.is_empty()
            || by_id.contains('/')
            || !by_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'+'))
        {
            return Err(DriveError::InvalidDevicePath(
                raw.to_string(),
                "malformed /dev/disk/by-id/ identifier".to_string(),
            ));
        }
        let lower_id = by_id.to_ascii_lowercase();
        for forbidden in ["dm-", "lvm-", "md-"] {
            if lower_id.starts_with(forbidden) {
                return Err(DriveError::InvalidDevicePath(
                    raw.to_string(),
                    format!("virtual device-mapper/LVM/RAID by-id '{by_id}' is forbidden"),
                ));
            }
        }
        if is_by_id_partition_name(by_id) {
            return Err(DriveError::InvalidDevicePath(
                raw.to_string(),
                "target must be a whole disk, not a partition".to_string(),
            ));
        }
        return Ok(raw.to_string());
    }

    // All other accepted POSIX device paths live directly under `/dev/<name>`.
    if dev_rel.contains('/') {
        return Err(DriveError::InvalidDevicePath(
            raw.to_string(),
            "unexpected subdirectory under /dev/".to_string(),
        ));
    }

    // Explicitly block virtual, loop, RAM, mapper, RAID, and optical devices.
    for forbidden_prefix in [
        "loop", "ram", "zram", "dm-", "md", "sr", "fd", "null", "zero", "random", "urandom",
    ] {
        if dev_rel.starts_with(forbidden_prefix) {
            return Err(DriveError::InvalidDevicePath(
                raw.to_string(),
                format!("virtual or unsupported block device '{dev_rel}' is forbidden"),
            ));
        }
    }

    // macOS whole disks: `/dev/diskN` or `/dev/rdiskN` (canonical digits, no `sM` slice suffix).
    if let Some(num) = dev_rel
        .strip_prefix("rdisk")
        .or_else(|| dev_rel.strip_prefix("disk"))
    {
        if is_canonical_uint(num) {
            return Ok(raw.to_string());
        }
        return Err(DriveError::InvalidDevicePath(
            raw.to_string(),
            "macOS target must be a canonical whole disk (/dev/diskN or /dev/rdiskN), not a slice"
                .to_string(),
        ));
    }

    // Linux SCSI/USB/VirtIO/IDE disks: `/dev/sd[a-z]+`, `/dev/vd[a-z]+`, `/dev/hd[a-z]+`, `/dev/xvd[a-z]+`
    for prefix in ["xvd", "sd", "vd", "hd"] {
        if let Some(suffix) = dev_rel.strip_prefix(prefix) {
            if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_lowercase()) {
                return Ok(raw.to_string());
            }
            return Err(DriveError::InvalidDevicePath(
                raw.to_string(),
                "target must be a whole disk (e.g. /dev/sdb), not a partition".to_string(),
            ));
        }
    }

    // Linux NVMe whole disks: `/dev/nvme<ctrl>n<ns>` (canonical ctrl >= 0, ns >= 1, no `p<part>`).
    if let Some(rest) = dev_rel.strip_prefix("nvme") {
        if let Some((ctrl, ns)) = rest.split_once('n')
            && is_canonical_uint(ctrl)
            && is_canonical_positive_uint(ns)
        {
            return Ok(raw.to_string());
        }
        return Err(DriveError::InvalidDevicePath(
            raw.to_string(),
            "NVMe target must be a whole namespace (e.g. /dev/nvme0n1), not a partition"
                .to_string(),
        ));
    }

    // Linux MMC/SD whole disks: `/dev/mmcblk<N>` (canonical digits, no `p<part>`).
    if let Some(rest) = dev_rel.strip_prefix("mmcblk") {
        if is_canonical_uint(rest) {
            return Ok(raw.to_string());
        }
        return Err(DriveError::InvalidDevicePath(
            raw.to_string(),
            "MMC target must be a whole disk (e.g. /dev/mmcblk0), not a partition".to_string(),
        ));
    }

    Err(DriveError::InvalidDevicePath(
        raw.to_string(),
        "unrecognized whole-disk device path".to_string(),
    ))
}

/// Validate a target device path against syntax rules AND a supplied set of protected system disks.
pub fn validate_target_device_path_with_protected(
    device_path: &str,
    protected_disks: &HashSet<String>,
) -> Result<String, DriveError> {
    let validated = validate_device_path_syntax(device_path)?;

    let canonical = canonicalize_if_exists(&validated);
    for protected in protected_disks {
        if is_same_or_partition_of(&validated, protected) {
            return Err(DriveError::UnsafeTargetDrive(validated));
        }
        if let Some(ref canon_target) = canonical {
            if is_same_or_partition_of(canon_target, protected) {
                return Err(DriveError::UnsafeTargetDrive(validated));
            }
            if let Some(canon_prot) = canonicalize_if_exists(protected)
                && is_same_or_partition_of(canon_target, &canon_prot)
            {
                return Err(DriveError::UnsafeTargetDrive(validated));
            }
        }
    }

    // If symlink resolved on POSIX, re-validate resolved target syntax as well
    // (catches e.g. `/dev/disk/by-id/foo` pointing to `/dev/sdb1` or `/dev/dm-0`).
    if let Some(ref canon_target) = canonical {
        validate_device_path_syntax(canon_target)?;
    }

    Ok(canonical.unwrap_or(validated))
}

/// Validate a target device path against live OS protected system disks and hardware checks.
///
/// Used both by the unprivileged Imager before elevation and independently by
/// `pergamon-imager-helper` for defense-in-depth.
pub fn validate_target_device_path(device_path: &str) -> Result<String, DriveError> {
    let protected = collect_protected_system_disks();
    let resolved = validate_target_device_path_with_protected(device_path, &protected)?;

    // On Linux, if the block device actually exists in sysfs, also enforce that it is
    // removable or USB-attached (blocks unmounted secondary internal NVMe/SATA/MMC disks).
    #[cfg(target_os = "linux")]
    if let Some(dev_name) = resolved.strip_prefix("/dev/") {
        let sys_entry = Path::new("/sys/block").join(dev_name);
        if sys_entry.exists() {
            if sys_entry.join("partition").exists() {
                return Err(DriveError::InvalidDevicePath(
                    resolved,
                    "target is a partition, not a whole disk".to_string(),
                ));
            }
            let removable = read_sysfs_removable(dev_name).unwrap_or(false);
            let is_usb = is_sysfs_usb_device(dev_name);
            if !removable && !is_usb {
                return Err(DriveError::UnsafeTargetDrive(resolved));
            }
        }
    }

    // On macOS, when the target device node exists on host, fail closed unless `diskutil info`
    // confirms an external, non-virtual, non-synthesized whole USB disk without system mounts.
    #[cfg(target_os = "macos")]
    if Path::new(&resolved).exists() {
        let output = Command::new("diskutil")
            .args(["info", &resolved])
            .output()
            .map_err(|_| DriveError::UnsafeTargetDrive(resolved.clone()))?;
        if !output.status.success() {
            return Err(DriveError::UnsafeTargetDrive(resolved));
        }
        let info_text = String::from_utf8_lossy(&output.stdout);
        validate_macos_disk_info_safe(&resolved, &info_text)?;
    }

    // On Windows, query PowerShell `Get-Disk -Number <N>` and fail closed if PowerShell
    // cannot run or if the disk exists on host and is not a non-boot, non-system USB disk.
    #[cfg(target_os = "windows")]
    {
        let disk_num = resolved
            .strip_prefix(r"\\.\PhysicalDrive")
            .filter(|s| is_canonical_uint(s))
            .ok_or_else(|| DriveError::UnsafeTargetDrive(resolved.clone()))?;
        let script = format!(
            "$d = Get-Disk -Number {disk_num} -ErrorAction SilentlyContinue; \
             if ($null -eq $d) {{ 'NOT_FOUND' }} else {{ \
                 [PSCustomObject]@{{ \
                     Number = $d.Number; \
                     BusType = \"$($d.BusType)\"; \
                     IsBoot = [bool]$d.IsBoot; \
                     IsSystem = [bool]$d.IsSystem; \
                     IsOffline = [bool]$d.IsOffline; \
                     Size = $d.Size \
                 }} | ConvertTo-Json -Compress \
             }}"
        );
        let output = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .map_err(|_| DriveError::UnsafeTargetDrive(resolved.clone()))?;
        if !output.status.success() {
            return Err(DriveError::UnsafeTargetDrive(resolved));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        validate_windows_disk_probe_safe(&resolved, &stdout)?;
    }

    Ok(resolved)
}

/// Validate `diskutil info <dev>` output for a live macOS device, failing closed on any
/// internal, virtual, synthesized, non-whole, non-USB, zero-size, or system-mounted disk.
pub fn validate_macos_disk_info_safe(resolved: &str, info_text: &str) -> Result<(), DriveError> {
    let fields = parse_diskutil_info_kv(info_text);
    if fields.is_empty() {
        return Err(DriveError::UnsafeTargetDrive(resolved.to_string()));
    }
    if fields
        .get("whole")
        .is_some_and(|v| !v.eq_ignore_ascii_case("yes"))
    {
        return Err(DriveError::UnsafeTargetDrive(resolved.to_string()));
    }
    if fields
        .get("internal")
        .is_some_and(|v| v.eq_ignore_ascii_case("yes"))
    {
        return Err(DriveError::UnsafeTargetDrive(resolved.to_string()));
    }
    if fields
        .get("device location")
        .is_some_and(|v| v.to_ascii_lowercase().contains("internal"))
    {
        return Err(DriveError::UnsafeTargetDrive(resolved.to_string()));
    }
    if fields
        .get("virtual")
        .is_some_and(|v| v.eq_ignore_ascii_case("yes"))
    {
        return Err(DriveError::UnsafeTargetDrive(resolved.to_string()));
    }
    if info_text.to_ascii_lowercase().contains("synthesized") {
        return Err(DriveError::UnsafeTargetDrive(resolved.to_string()));
    }
    let protocol = fields.get("protocol").map(String::as_str).unwrap_or("");
    if !protocol.to_ascii_uppercase().contains("USB") {
        return Err(DriveError::UnsafeTargetDrive(resolved.to_string()));
    }
    if let Some(mp) = fields.get("mount point")
        && is_protected_mount_point(mp)
    {
        return Err(DriveError::UnsafeTargetDrive(resolved.to_string()));
    }
    let size = fields
        .get("disk size")
        .or_else(|| fields.get("total size"))
        .and_then(|s| parse_diskutil_bytes(s))
        .unwrap_or(0);
    if size == 0 {
        return Err(DriveError::UnsafeTargetDrive(resolved.to_string()));
    }
    Ok(())
}

/// Validate a live Windows `Get-Disk -Number <N>` JSON probe (or `"NOT_FOUND"` for synthetic
/// dry-run targets), failing closed unless `!IsBoot && !IsSystem && BusType == USB && Size > 0`.
pub fn validate_windows_disk_probe_safe(
    resolved: &str,
    probe_stdout: &str,
) -> Result<(), DriveError> {
    let trimmed = probe_stdout.trim();
    if trimmed == "NOT_FOUND" {
        return Ok(());
    }
    if trimmed.is_empty() || trimmed == "null" {
        return Err(DriveError::UnsafeTargetDrive(resolved.to_string()));
    }
    let rec: WindowsDiskRecord = serde_json::from_str(trimmed)
        .map_err(|_| DriveError::UnsafeTargetDrive(resolved.to_string()))?;
    if rec.is_boot.unwrap_or(true) || rec.is_system.unwrap_or(true) {
        return Err(DriveError::UnsafeTargetDrive(resolved.to_string()));
    }
    let bus = parse_windows_bus_type(rec.bus_type.as_ref());
    if !bus.to_ascii_uppercase().contains("USB") {
        return Err(DriveError::UnsafeTargetDrive(resolved.to_string()));
    }
    let size = parse_json_u64(rec.size.as_ref()).unwrap_or(0);
    if size == 0 {
        return Err(DriveError::UnsafeTargetDrive(resolved.to_string()));
    }
    Ok(())
}

/// Collect the set of protected system disk device paths on the running host.
pub fn collect_protected_system_disks() -> HashSet<String> {
    #[cfg(target_os = "linux")]
    {
        collect_protected_system_disks_linux()
    }
    #[cfg(target_os = "macos")]
    {
        collect_protected_system_disks_macos()
    }
    #[cfg(target_os = "windows")]
    {
        collect_protected_system_disks_windows()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        HashSet::new()
    }
}

/// Returns `true` if `target` is identical to `disk` or is a partition/slice of `disk`.
pub fn is_same_or_partition_of(target: &str, disk: &str) -> bool {
    if target.is_empty() || disk.is_empty() {
        return false;
    }

    let t = normalize_disk_path_for_compare(target);
    let d = normalize_disk_path_for_compare(disk);

    if t == d {
        return true;
    }

    // macOS slice format: `/dev/disk0s1` or `/dev/disk0s1s2` (only for `/dev/disk<N>`).
    if is_macos_disk_path(&d)
        && let Some(rest) = t.strip_prefix(&d)
        && let Some(slice) = rest.strip_prefix('s')
        && !slice.is_empty()
        && slice.bytes().all(|b| b.is_ascii_digit() || b == b's')
    {
        return true;
    }

    // Linux partition naming: digit-ending disks append `p<N>`, letter-ending disks append `<N>`.
    if d.as_bytes().last().is_some_and(u8::is_ascii_digit) {
        if let Some(rest) = t.strip_prefix(&d)
            && let Some(part) = rest.strip_prefix('p')
            && !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
    } else if let Some(part) = t.strip_prefix(&d)
        && !part.is_empty()
        && part.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }

    false
}

/// Strip a trailing btrfs/bind subvolume annotation such as `/dev/mapper/root[/@]`.
pub fn strip_subvolume_suffix(source: &str) -> &str {
    source.split('[').next().unwrap_or(source).trim()
}

/// Parse `lsblk -nrpo NAME,TYPE -s <src>` output and extract every ancestor `"disk"` device path.
pub fn parse_lsblk_ancestors_output(output: &str) -> Vec<String> {
    let mut disks = Vec::new();
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(dev_type) = parts.next() else {
            continue;
        };
        if dev_type == "disk" && !name.is_empty() && !disks.iter().any(|d| d == name) {
            disks.push(name.to_string());
        }
    }
    disks
}

/// Returns `true` if any mount point in `mount_points` is a protected system mount point.
pub fn has_protected_mount_point(mount_points: &[String]) -> bool {
    mount_points.iter().any(|mp| is_protected_mount_point(mp))
}

fn is_protected_mount_point(mp: &str) -> bool {
    let trimmed = mp.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.eq_ignore_ascii_case("[SWAP]") {
        return true;
    }
    PROTECTED_MOUNT_POINTS.iter().any(|&p| {
        trimmed == p
            || (p != "/"
                && trimmed.starts_with(p)
                && trimmed.as_bytes().get(p.len()) == Some(&b'/'))
    })
}

fn normalize_disk_path_for_compare(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("/dev/rdisk") {
        return format!("/dev/disk{rest}");
    }
    path.to_string()
}

fn is_by_id_partition_name(name: &str) -> bool {
    if let Some((_, suffix)) = name.rsplit_once("-part") {
        return !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn canonicalize_if_exists(path: &str) -> Option<String> {
    if path.starts_with(r"\\.\") {
        return None;
    }
    std::fs::canonicalize(path)
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
}

// ============================================================================
// Linux `lsblk` JSON + sysfs enumeration & parser
// ============================================================================

#[derive(Debug, Deserialize)]
struct LsblkRoot {
    #[serde(default)]
    blockdevices: Vec<LsblkDevice>,
}

#[derive(Debug, Deserialize)]
struct LsblkDevice {
    name: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    size: Option<serde_json::Value>,
    #[serde(default)]
    rm: Option<serde_json::Value>,
    #[serde(default)]
    tran: Option<String>,
    #[serde(rename = "type", default)]
    dev_type: Option<String>,
    #[serde(default)]
    mountpoint: Option<String>,
    #[serde(default)]
    mountpoints: Option<Vec<Option<String>>>,
    #[serde(default)]
    #[allow(dead_code)]
    pkname: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    partlabel: Option<String>,
    #[serde(default)]
    children: Option<Vec<LsblkDevice>>,
}

/// Parse `lsblk --json --bytes --output NAME,PATH,MODEL,SIZE,RM,TRAN,TYPE,MOUNTPOINT,MOUNTPOINTS,PKNAME`
/// output, filtering to removable/USB non-zero whole disks that are not in `protected_disks`.
pub fn parse_lsblk_json(
    json: &str,
    protected_disks: &HashSet<String>,
) -> Result<Vec<DriveInfo>, DriveError> {
    parse_lsblk_json_internal(json, protected_disks, false)
}

fn parse_lsblk_json_internal(
    json: &str,
    protected_disks: &HashSet<String>,
    allow_sysfs_fallback: bool,
) -> Result<Vec<DriveInfo>, DriveError> {
    let parsed: LsblkRoot = serde_json::from_str(json)
        .map_err(|e| DriveError::EnumerationFailed(format!("failed to parse lsblk JSON: {e}")))?;

    let mut drives = Vec::new();
    for dev in parsed.blockdevices {
        if !dev
            .dev_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("disk"))
        {
            continue;
        }

        let dev_path = dev
            .path
            .clone()
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(|| format!("/dev/{}", dev.name));

        // Reject virtual/loop/ram/zram/dm devices defensively.
        if validate_device_path_syntax(&dev_path).is_err() {
            continue;
        }

        let capacity_bytes = parse_json_u64(dev.size.as_ref()).unwrap_or(0);
        if capacity_bytes == 0 {
            continue;
        }

        let mut mount_points = Vec::new();
        let mut has_pergamon = false;
        let mut descendant_protected = false;
        collect_lsblk_tree_info(
            &dev,
            protected_disks,
            &mut mount_points,
            &mut has_pergamon,
            &mut descendant_protected,
        );

        let is_protected_path = protected_disks.iter().any(|prot| {
            is_same_or_partition_of(&dev_path, prot)
                || canonicalize_if_exists(&dev_path)
                    .is_some_and(|canon| is_same_or_partition_of(&canon, prot))
        });

        let is_system_disk =
            is_protected_path || descendant_protected || has_protected_mount_point(&mount_points);
        if is_system_disk {
            continue;
        }

        let mut tran = dev
            .tran
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let rm_from_json = parse_json_bool(dev.rm.as_ref());
        let rm = match rm_from_json {
            Some(val) => val,
            None if allow_sysfs_fallback => {
                #[cfg(target_os = "linux")]
                {
                    read_sysfs_removable(&dev.name).unwrap_or(false)
                }
                #[cfg(not(target_os = "linux"))]
                {
                    false
                }
            }
            None => false,
        };

        if tran.is_none() && allow_sysfs_fallback {
            #[cfg(target_os = "linux")]
            if is_sysfs_usb_device(&dev.name) {
                tran = Some("usb".to_string());
            }
        }

        let is_usb = tran
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("usb"));

        // Include only removable disks or USB-attached disks.
        if !rm && !is_usb {
            continue;
        }

        let bus_type = normalize_bus_type(tran.as_deref());
        let name = dev
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Removable Drive ({})", dev.name));

        drives.push(DriveInfo {
            id: dev_path,
            name,
            capacity_bytes,
            bus_type,
            removable: rm || is_usb,
            is_system_disk: false,
            mount_points,
            has_pergamon_partition: has_pergamon,
        });
    }

    Ok(drives)
}

fn collect_lsblk_tree_info(
    dev: &LsblkDevice,
    protected_disks: &HashSet<String>,
    mount_points: &mut Vec<String>,
    has_pergamon: &mut bool,
    descendant_protected: &mut bool,
) {
    let dev_path = dev
        .path
        .clone()
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| format!("/dev/{}", dev.name));

    if protected_disks
        .iter()
        .any(|prot| is_same_or_partition_of(&dev_path, prot))
    {
        *descendant_protected = true;
    }

    if let Some(ref mp) = dev.mountpoint {
        push_unique_mountpoint(mount_points, mp);
    }
    if let Some(ref mps) = dev.mountpoints {
        for mp in mps.iter().flatten() {
            push_unique_mountpoint(mount_points, mp);
        }
    }

    if dev
        .label
        .as_deref()
        .is_some_and(|l| l.trim().eq_ignore_ascii_case("PERGAMON"))
        || dev
            .partlabel
            .as_deref()
            .is_some_and(|l| l.trim().eq_ignore_ascii_case("PERGAMON"))
    {
        *has_pergamon = true;
    }

    if let Some(ref children) = dev.children {
        for child in children {
            collect_lsblk_tree_info(
                child,
                protected_disks,
                mount_points,
                has_pergamon,
                descendant_protected,
            );
        }
    }
}

fn push_unique_mountpoint(mount_points: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && !mount_points.iter().any(|existing| existing == trimmed) {
        mount_points.push(trimmed.to_string());
    }
}

fn parse_json_u64(val: Option<&serde_json::Value>) -> Option<u64> {
    match val? {
        serde_json::Value::Number(n) => n.as_u64(),
        serde_json::Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn parse_json_bool(val: Option<&serde_json::Value>) -> Option<bool> {
    match val? {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::Number(n) => n.as_u64().map(|v| v != 0),
        serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => Some(true),
            "0" | "false" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn normalize_bus_type(raw: Option<&str>) -> String {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("usb") => "USB".to_string(),
        Some("nvme") => "NVMe".to_string(),
        Some("sata") => "SATA".to_string(),
        Some("sas") => "SAS".to_string(),
        Some("scsi") => "SCSI".to_string(),
        Some("mmc") => "MMC".to_string(),
        Some("ata") => "ATA".to_string(),
        Some(other) if !other.is_empty() => other.to_ascii_uppercase(),
        _ => "Unknown".to_string(),
    }
}

#[cfg(target_os = "linux")]
fn read_sysfs_removable(dev_name: &str) -> Option<bool> {
    let content = fs::read_to_string(format!("/sys/block/{dev_name}/removable")).ok()?;
    match content.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn is_sysfs_usb_device(dev_name: &str) -> bool {
    fs::canonicalize(format!("/sys/block/{dev_name}"))
        .ok()
        .and_then(|p| p.to_str().map(|s| s.contains("/usb")))
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn collect_protected_system_disks_linux() -> HashSet<String> {
    let mut protected = HashSet::new();

    for mp in PROTECTED_MOUNT_POINTS {
        let Ok(output) = Command::new("findmnt")
            .args(["-vno", "SOURCE", "--mountpoint", mp])
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let Some(last_line) = stdout.lines().rev().find(|l| !l.trim().is_empty()) else {
            continue;
        };
        let src = strip_subvolume_suffix(last_line);
        if src.is_empty() || !src.starts_with('/') {
            continue;
        }
        record_ancestors_as_protected(src, &mut protected);
    }

    // Also protect disks hosting active swap partitions.
    if let Ok(swaps) = fs::read_to_string("/proc/swaps") {
        for line in swaps.lines().skip(1) {
            if let Some(src) = line.split_whitespace().next()
                && src.starts_with("/dev/")
            {
                record_ancestors_as_protected(src, &mut protected);
            }
        }
    }

    protected
}

#[cfg(target_os = "linux")]
fn record_ancestors_as_protected(src: &str, protected: &mut HashSet<String>) {
    let mut found_disk = false;
    if let Ok(output) = Command::new("lsblk")
        .args(["-nrpo", "NAME,TYPE", "-s", src])
        .output()
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        for disk in parse_lsblk_ancestors_output(&stdout) {
            if let Some(canon) = canonicalize_if_exists(&disk) {
                protected.insert(canon);
            }
            protected.insert(disk);
            found_disk = true;
        }
    }

    if !found_disk {
        if let Some(canon) = canonicalize_if_exists(src) {
            protected.insert(canon);
        }
        protected.insert(src.to_string());
    }
}

#[cfg(target_os = "linux")]
fn list_removable_drives_linux() -> Result<Vec<DriveInfo>, DriveError> {
    let protected = collect_protected_system_disks_linux();

    // Try modern `lsblk` column set including MOUNTPOINTS, LABEL, and PARTLABEL.
    let modern_cols =
        "NAME,PATH,MODEL,SIZE,RM,TRAN,TYPE,MOUNTPOINT,MOUNTPOINTS,PKNAME,LABEL,PARTLABEL";
    let fallback_cols = "NAME,PATH,MODEL,SIZE,RM,TRAN,TYPE,MOUNTPOINT,PKNAME";

    let lsblk_attempt = Command::new("lsblk")
        .args(["--json", "--bytes", "--output", modern_cols])
        .output();

    match lsblk_attempt {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            return parse_lsblk_json_internal(&stdout, &protected, true);
        }
        Ok(_) => {
            if let Ok(out) = Command::new("lsblk")
                .args(["--json", "--bytes", "--output", fallback_cols])
                .output()
                && out.status.success()
            {
                let stdout = String::from_utf8_lossy(&out.stdout);
                return parse_lsblk_json_internal(&stdout, &protected, true);
            }
        }
        Err(_) => {}
    }

    // Sysfs `/sys/block` fallback when `lsblk` is unavailable.
    list_removable_drives_sysfs_fallback(&protected)
}

#[cfg(target_os = "linux")]
fn list_removable_drives_sysfs_fallback(
    protected_disks: &HashSet<String>,
) -> Result<Vec<DriveInfo>, DriveError> {
    let entries = fs::read_dir("/sys/block").map_err(|e| {
        DriveError::EnumerationFailed(format!("failed to read /sys/block fallback: {e}"))
    })?;

    let mut drives = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let dev_path = format!("/dev/{name}");
        if validate_device_path_syntax(&dev_path).is_err() {
            continue;
        }
        if protected_disks
            .iter()
            .any(|p| is_same_or_partition_of(&dev_path, p))
        {
            continue;
        }

        let rm = read_sysfs_removable(&name).unwrap_or(false);
        let is_usb = is_sysfs_usb_device(&name);
        if !rm && !is_usb {
            continue;
        }

        let sectors = fs::read_to_string(format!("/sys/block/{name}/size"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let capacity_bytes = sectors.saturating_mul(512);
        if capacity_bytes == 0 {
            continue;
        }

        let model = fs::read_to_string(format!("/sys/block/{name}/device/model"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Removable Drive ({name})"));

        drives.push(DriveInfo {
            id: dev_path,
            name: model,
            capacity_bytes,
            bus_type: if is_usb {
                "USB".to_string()
            } else {
                "Unknown".to_string()
            },
            removable: true,
            is_system_disk: false,
            mount_points: Vec::new(),
            has_pergamon_partition: false,
        });
    }

    Ok(drives)
}

// ============================================================================
// Windows PowerShell `Get-Disk` JSON enumeration & parser
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WindowsDiskRecord {
    number: u32,
    #[serde(default)]
    friendly_name: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    size: Option<serde_json::Value>,
    #[serde(default)]
    bus_type: Option<serde_json::Value>,
    #[serde(default)]
    is_boot: Option<bool>,
    #[serde(default)]
    is_system: Option<bool>,
    #[serde(default)]
    is_offline: Option<bool>,
    #[serde(default)]
    mount_points: Option<serde_json::Value>,
    #[serde(default)]
    has_pergamon_partition: Option<bool>,
}

/// Parse JSON output from PowerShell `Get-Disk ... | ConvertTo-Json`.
///
/// Handles PowerShell's single-object vs array vs empty/null serialization quirks and
/// excludes boot, system, offline, zero-capacity, and non-USB disks.
pub fn parse_windows_disks_json(json: &str) -> Result<Vec<DriveInfo>, DriveError> {
    let trimmed = json.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(Vec::new());
    }

    let val: serde_json::Value = serde_json::from_str(trimmed).map_err(|e| {
        DriveError::EnumerationFailed(format!("failed to parse Windows Get-Disk JSON: {e}"))
    })?;

    let records: Vec<WindowsDiskRecord> = match val {
        serde_json::Value::Null => Vec::new(),
        serde_json::Value::Array(items) => items
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| {
                DriveError::EnumerationFailed(format!("invalid Windows disk entry: {e}"))
            })?,
        serde_json::Value::Object(_) => {
            let rec: WindowsDiskRecord = serde_json::from_value(val).map_err(|e| {
                DriveError::EnumerationFailed(format!("invalid Windows disk object: {e}"))
            })?;
            vec![rec]
        }
        _ => {
            return Err(DriveError::EnumerationFailed(
                "unexpected JSON type from Get-Disk".to_string(),
            ));
        }
    };

    let mut drives = Vec::new();
    for rec in records {
        let is_boot = rec.is_boot.unwrap_or(false);
        let is_system = rec.is_system.unwrap_or(false);
        let is_offline = rec.is_offline.unwrap_or(false);
        if is_boot || is_system || is_offline {
            continue;
        }

        let capacity_bytes = parse_json_u64(rec.size.as_ref()).unwrap_or(0);
        if capacity_bytes == 0 {
            continue;
        }

        let bus_type = parse_windows_bus_type(rec.bus_type.as_ref());
        if !bus_type.to_ascii_uppercase().contains("USB") {
            continue;
        }

        let mount_points = parse_string_or_array(rec.mount_points.as_ref());
        let name = rec
            .friendly_name
            .or(rec.model)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("USB Drive {}", rec.number));

        drives.push(DriveInfo {
            id: format!(r"\\.\PhysicalDrive{}", rec.number),
            name,
            capacity_bytes,
            bus_type,
            removable: true,
            is_system_disk: false,
            mount_points,
            has_pergamon_partition: rec.has_pergamon_partition.unwrap_or(false),
        });
    }

    Ok(drives)
}

fn parse_windows_bus_type(val: Option<&serde_json::Value>) -> String {
    match val {
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.eq_ignore_ascii_case("usb") {
                "USB".to_string()
            } else {
                trimmed.to_string()
            }
        }
        // Windows Storage BusType enum: 7 = USB, 11 = SATA, 17 = NVMe, 12 = SD, 13 = MMC.
        Some(serde_json::Value::Number(n)) => match n.as_u64() {
            Some(7) => "USB".to_string(),
            Some(11) => "SATA".to_string(),
            Some(12) => "SD".to_string(),
            Some(13) => "MMC".to_string(),
            Some(17) => "NVMe".to_string(),
            Some(other) => format!("Bus({other})"),
            None => "Unknown".to_string(),
        },
        _ => "Unknown".to_string(),
    }
}

fn parse_string_or_array(val: Option<&serde_json::Value>) -> Vec<String> {
    match val {
        Some(serde_json::Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                Vec::new()
            } else {
                vec![t.to_string()]
            }
        }
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::trim))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(target_os = "windows")]
fn collect_protected_system_disks_windows() -> HashSet<String> {
    let mut protected = HashSet::new();
    let script =
        "Get-Disk | Where-Object { $_.IsBoot -or $_.IsSystem } | ForEach-Object { $_.Number }";
    if let Ok(output) = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        && output.status.success()
    {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let num = line.trim();
            if is_canonical_uint(num) {
                protected.insert(format!(r"\\.\PhysicalDrive{num}"));
            }
        }
    }
    if protected.is_empty() {
        protected.insert(r"\\.\PhysicalDrive0".to_string());
    }
    protected
}

#[cfg(target_os = "windows")]
fn list_removable_drives_windows() -> Result<Vec<DriveInfo>, DriveError> {
    let script = r#"
$disks = Get-Disk | Where-Object { $_.BusType -eq 'USB' -and -not $_.IsBoot -and -not $_.IsSystem } | ForEach-Object {
    $parts = Get-Partition -DiskNumber $_.Number -ErrorAction SilentlyContinue
    $vols = $parts | Get-Volume -ErrorAction SilentlyContinue
    $mounts = @($parts | Where-Object { $_.DriveLetter } | ForEach-Object { "$($_.DriveLetter):\" })
    $hasPerg = [bool]($vols | Where-Object { $_.FileSystemLabel -eq 'PERGAMON' })
    [PSCustomObject]@{
        Number = $_.Number
        FriendlyName = $_.FriendlyName
        Model = $_.Model
        Size = $_.Size
        BusType = "$($_.BusType)"
        IsBoot = [bool]$_.IsBoot
        IsSystem = [bool]$_.IsSystem
        IsOffline = [bool]$_.IsOffline
        MountPoints = $mounts
        HasPergamonPartition = $hasPerg
    }
}
$disks | ConvertTo-Json -Depth 4
"#;

    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .map_err(|e| DriveError::EnumerationFailed(format!("failed to invoke PowerShell: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(DriveError::EnumerationFailed(format!(
            "PowerShell Get-Disk failed: {}",
            stderr.trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_windows_disks_json(&stdout)
}

// ============================================================================
// macOS `diskutil` enumeration & parser
// ============================================================================

/// Extract whole-disk identifiers (e.g. `["disk2", "disk3"]`) from
/// `diskutil list -plist external physical` XML output.
pub fn parse_macos_diskutil_list_plist(plist: &str) -> Result<Vec<String>, DriveError> {
    let mut whole_disks = Vec::new();
    let Some(key_pos) = plist.find("<key>WholeDisks</key>") else {
        // Empty plist with no external physical disks is valid.
        if plist.contains("<plist") {
            return Ok(whole_disks);
        }
        return Err(DriveError::EnumerationFailed(
            "invalid macOS diskutil plist output".to_string(),
        ));
    };

    let after_key = &plist[key_pos..];
    let Some(arr_start) = after_key.find("<array>") else {
        return Ok(whole_disks);
    };
    let arr_body = &after_key[arr_start + "<array>".len()..];
    let Some(arr_end) = arr_body.find("</array>") else {
        return Err(DriveError::EnumerationFailed(
            "unterminated <array> in diskutil WholeDisks plist".to_string(),
        ));
    };
    let slice = &arr_body[..arr_end];

    let mut rest = slice;
    while let Some(s_start) = rest.find("<string>") {
        let after_open = &rest[s_start + "<string>".len()..];
        let Some(s_end) = after_open.find("</string>") else {
            break;
        };
        let disk_id = after_open[..s_end].trim();
        if !disk_id.is_empty() && !whole_disks.iter().any(|d| d == disk_id) {
            whole_disks.push(disk_id.to_string());
        }
        rest = &after_open[s_end + "</string>".len()..];
    }

    Ok(whole_disks)
}

fn macos_whole_disk_name(dev_id: &str) -> Option<String> {
    let clean = dev_id
        .trim()
        .trim_start_matches("/dev/")
        .trim_start_matches('r');
    let after_disk = clean.strip_prefix("disk")?;
    let digits: String = after_disk
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        return None;
    }
    Some(format!("disk{digits}"))
}

/// Extract per-disk mount points and `PERGAMON` volume detection from
/// `diskutil list -plist external physical` XML.
fn parse_macos_plist_partitions(plist: &str) -> (HashMap<String, Vec<String>>, HashSet<String>) {
    let mut mounts: HashMap<String, Vec<String>> = HashMap::new();
    let mut has_pergamon: HashSet<String> = HashSet::new();

    // Scan each `DeviceIdentifier` entry in the plist, bounding its inspection to
    // the current `<dict>` or the next `DeviceIdentifier` so nested partition dicts
    // are always visited individually.
    let mut rest = plist;
    while let Some(dev_key) = rest.find("<key>DeviceIdentifier</key>") {
        let after_dev = &rest[dev_key + "<key>DeviceIdentifier</key>".len()..];
        let Some(dev_id) = extract_next_plist_string(after_dev) else {
            rest = after_dev;
            continue;
        };

        let next_dev = after_dev
            .find("<key>DeviceIdentifier</key>")
            .unwrap_or(after_dev.len());
        let dict_end = after_dev.find("</dict>").unwrap_or(after_dev.len());
        let bound = next_dev.min(dict_end);
        let block = &after_dev[..bound];

        if let Some(whole_disk) = macos_whole_disk_name(&dev_id) {
            if let Some(mp_key) = block.find("<key>MountPoint</key>")
                && let Some(mp) =
                    extract_next_plist_string(&block[mp_key + "<key>MountPoint</key>".len()..])
                && !mp.is_empty()
            {
                let entry = mounts.entry(whole_disk.clone()).or_default();
                push_unique_mountpoint(entry, &mp);
            }

            if let Some(vol_key) = block.find("<key>VolumeName</key>")
                && let Some(vol) =
                    extract_next_plist_string(&block[vol_key + "<key>VolumeName</key>".len()..])
                && vol.trim().eq_ignore_ascii_case("PERGAMON")
            {
                has_pergamon.insert(whole_disk);
            }
        }

        rest = &after_dev[bound..];
    }

    (mounts, has_pergamon)
}

fn extract_next_plist_string(text: &str) -> Option<String> {
    let start = text.find("<string>")?;
    // Do not jump past another `<key>` tag.
    if let Some(next_key) = text.find("<key>")
        && next_key < start
    {
        return None;
    }
    let after = &text[start + "<string>".len()..];
    let end = after.find("</string>")?;
    Some(after[..end].trim().to_string())
}

/// Parse macOS `diskutil list -plist external physical` output combined with per-disk
/// `diskutil info <diskN>` text outputs, excluding internal, virtual/synthesized,
/// non-USB, zero-size, and root/protected disks.
pub fn parse_macos_diskutil_output(
    list_plist: &str,
    disk_infos: &HashMap<String, String>,
    protected_disks: &HashSet<String>,
) -> Result<Vec<DriveInfo>, DriveError> {
    let whole_disks = parse_macos_diskutil_list_plist(list_plist)?;
    let (plist_mounts, plist_pergamon) = parse_macos_plist_partitions(list_plist);

    let mut drives = Vec::new();
    for disk_id in whole_disks {
        let dev_path = format!("/dev/{disk_id}");
        if validate_device_path_syntax(&dev_path).is_err() {
            continue;
        }
        if protected_disks
            .iter()
            .any(|p| is_same_or_partition_of(&dev_path, p))
        {
            continue;
        }

        let Some(info_text) = disk_infos.get(&disk_id) else {
            continue;
        };
        let fields = parse_diskutil_info_kv(info_text);

        // Exclude non-whole, internal, virtual, or synthesized disks.
        if let Some(whole) = fields.get("whole")
            && whole.eq_ignore_ascii_case("no")
        {
            continue;
        }
        if let Some(internal) = fields.get("internal")
            && internal.eq_ignore_ascii_case("yes")
        {
            continue;
        }
        if let Some(loc) = fields.get("device location")
            && loc.to_ascii_lowercase().contains("internal")
        {
            continue;
        }
        if let Some(virt) = fields.get("virtual")
            && virt.eq_ignore_ascii_case("yes")
        {
            continue;
        }
        if info_text.to_ascii_lowercase().contains("synthesized") {
            continue;
        }

        let protocol = fields
            .get("protocol")
            .cloned()
            .unwrap_or_else(|| "Unknown".to_string());
        if !protocol.to_ascii_uppercase().contains("USB") {
            continue;
        }

        let capacity_bytes = fields
            .get("disk size")
            .or_else(|| fields.get("total size"))
            .and_then(|s| parse_diskutil_bytes(s))
            .unwrap_or(0);
        if capacity_bytes == 0 {
            continue;
        }

        let mut mount_points = plist_mounts.get(&disk_id).cloned().unwrap_or_default();
        if let Some(mp) = fields.get("mount point") {
            push_unique_mountpoint(&mut mount_points, mp);
        }
        if has_protected_mount_point(&mount_points) {
            continue;
        }

        let removable = fields
            .get("removable media")
            .map(|v| {
                let low = v.to_ascii_lowercase();
                low.contains("removable") || low == "yes"
            })
            .unwrap_or(true)
            || protocol.to_ascii_uppercase().contains("USB");

        let name = fields
            .get("device / media name")
            .or_else(|| fields.get("media name"))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("USB Drive ({disk_id})"));

        let has_pergamon_partition = plist_pergamon.contains(&disk_id)
            || fields
                .get("volume name")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("PERGAMON"));

        drives.push(DriveInfo {
            id: dev_path,
            name,
            capacity_bytes,
            bus_type: protocol,
            removable,
            is_system_disk: false,
            mount_points,
            has_pergamon_partition,
        });
    }

    Ok(drives)
}

fn parse_diskutil_info_kv(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().to_string();
        if !key.is_empty() && !val.is_empty() {
            map.insert(key, val);
        }
    }
    map
}

/// Extract exact byte count from a `diskutil info` size line such as:
/// `"256.1 GB (256060514304 Bytes) (exactly 500118192 512-Byte-Units)"`.
fn parse_diskutil_bytes(size_line: &str) -> Option<u64> {
    let lower = size_line.to_ascii_lowercase();
    if let Some(bytes_idx) = lower.find(" bytes)") {
        let prefix = &size_line[..bytes_idx];
        let open_paren = prefix.rfind('(')?;
        let digits: String = prefix[open_paren + 1..]
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        return digits.parse::<u64>().ok();
    }
    size_line.trim().parse::<u64>().ok()
}

/// Parse root disk identifiers from `diskutil info /` text output.
pub fn parse_macos_root_disks(diskutil_info: &str) -> HashSet<String> {
    let mut disks = HashSet::new();
    let fields = parse_diskutil_info_kv(diskutil_info);
    for key in ["part of whole", "device identifier", "apfs physical store"] {
        if let Some(val) = fields.get(key)
            && let Some(whole) = macos_whole_disk_name(val)
        {
            disks.insert(format!("/dev/{whole}"));
            disks.insert(format!("/dev/r{whole}"));
        }
    }
    disks
}

#[cfg(target_os = "macos")]
fn collect_protected_system_disks_macos() -> HashSet<String> {
    let mut protected = HashSet::new();
    // Always protect disk0 if diskutil fails.
    for target in ["/", "/System/Volumes/Data"] {
        if let Ok(output) = Command::new("diskutil").args(["info", target]).output()
            && output.status.success()
        {
            let text = String::from_utf8_lossy(&output.stdout);
            protected.extend(parse_macos_root_disks(&text));
        }
    }
    if protected.is_empty() {
        protected.insert("/dev/disk0".to_string());
        protected.insert("/dev/rdisk0".to_string());
    }
    protected
}

#[cfg(target_os = "macos")]
fn list_removable_drives_macos() -> Result<Vec<DriveInfo>, DriveError> {
    let protected = collect_protected_system_disks_macos();

    let output = Command::new("diskutil")
        .args(["list", "-plist", "external", "physical"])
        .output()
        .map_err(|e| DriveError::EnumerationFailed(format!("failed to invoke diskutil: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(DriveError::EnumerationFailed(format!(
            "diskutil list failed: {}",
            stderr.trim()
        )));
    }

    let list_plist = String::from_utf8_lossy(&output.stdout).to_string();
    let whole_disks = parse_macos_diskutil_list_plist(&list_plist)?;

    let mut disk_infos = HashMap::new();
    for disk_id in &whole_disks {
        if let Ok(info_out) = Command::new("diskutil").args(["info", disk_id]).output()
            && info_out.status.success()
        {
            disk_infos.insert(
                disk_id.clone(),
                String::from_utf8_lossy(&info_out.stdout).to_string(),
            );
        }
    }

    parse_macos_diskutil_output(&list_plist, &disk_infos, &protected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsblk_json_filters_internal_luks_loop_zero_size_and_keeps_usb() {
        let lsblk_json = r#"{
            "blockdevices": [
                {
                    "name": "nvme0n1",
                    "path": "/dev/nvme0n1",
                    "model": "Samsung SSD 990 PRO 1TB   ",
                    "size": 1000204886016,
                    "rm": false,
                    "tran": "nvme",
                    "type": "disk",
                    "mountpoint": null,
                    "mountpoints": [null],
                    "pkname": null,
                    "children": [
                        {
                            "name": "nvme0n1p1",
                            "path": "/dev/nvme0n1p1",
                            "type": "part",
                            "mountpoint": "/boot/efi",
                            "mountpoints": ["/boot/efi"]
                        },
                        {
                            "name": "nvme0n1p2",
                            "path": "/dev/nvme0n1p2",
                            "type": "part",
                            "mountpoint": null,
                            "mountpoints": [null],
                            "children": [
                                {
                                    "name": "cryptroot",
                                    "path": "/dev/mapper/cryptroot",
                                    "type": "crypt",
                                    "mountpoint": "/",
                                    "mountpoints": ["/"]
                                }
                            ]
                        }
                    ]
                },
                {
                    "name": "sda",
                    "path": "/dev/sda",
                    "model": "External LUKS Root",
                    "size": 512110190592,
                    "rm": true,
                    "tran": "usb",
                    "type": "disk",
                    "mountpoint": null,
                    "mountpoints": []
                },
                {
                    "name": "loop0",
                    "path": "/dev/loop0",
                    "model": null,
                    "size": 104857600,
                    "rm": true,
                    "tran": "usb",
                    "type": "loop",
                    "mountpoint": "/snap/core",
                    "mountpoints": ["/snap/core"]
                },
                {
                    "name": "zram0",
                    "path": "/dev/zram0",
                    "model": null,
                    "size": 8589934592,
                    "rm": false,
                    "tran": null,
                    "type": "disk",
                    "mountpoint": "[SWAP]",
                    "mountpoints": ["[SWAP]"]
                },
                {
                    "name": "sdc",
                    "path": "/dev/sdc",
                    "model": "Empty Card Reader",
                    "size": 0,
                    "rm": true,
                    "tran": "usb",
                    "type": "disk",
                    "mountpoint": null,
                    "mountpoints": []
                },
                {
                    "name": "sdb",
                    "path": "/dev/sdb",
                    "model": "SanDisk Extreme Pro  ",
                    "size": 256060514304,
                    "rm": true,
                    "tran": "usb",
                    "type": "disk",
                    "mountpoint": null,
                    "mountpoints": [],
                    "children": [
                        {
                            "name": "sdb4",
                            "path": "/dev/sdb4",
                            "type": "part",
                            "label": "PERGAMON",
                            "mountpoint": "/run/media/user/PERGAMON",
                            "mountpoints": ["/run/media/user/PERGAMON"]
                        }
                    ]
                },
                {
                    "name": "sdd",
                    "path": "/dev/sdd",
                    "model": "Samsung T7 USB SSD",
                    "size": "500107862016",
                    "rm": "0",
                    "tran": "usb",
                    "type": "disk",
                    "mountpoint": null,
                    "mountpoints": []
                }
            ]
        }"#;

        // Simulate LUKS/btrfs ancestor discovery protecting `/dev/sda` and `/dev/nvme0n1`.
        let ancestors = parse_lsblk_ancestors_output(
            "/dev/mapper/cryptroot crypt\n/dev/sda2 part\n/dev/sda disk\n",
        );
        assert_eq!(ancestors, vec!["/dev/sda"]);

        let mut protected = HashSet::new();
        protected.insert("/dev/nvme0n1".to_string());
        protected.extend(ancestors);

        let drives = parse_lsblk_json(lsblk_json, &protected).expect("lsblk json should parse");
        assert_eq!(drives.len(), 2, "only sdb and sdd should remain");

        assert_eq!(drives[0].id, "/dev/sdb");
        assert_eq!(drives[0].name, "SanDisk Extreme Pro");
        assert_eq!(drives[0].capacity_bytes, 256_060_514_304);
        assert_eq!(drives[0].bus_type, "USB");
        assert!(drives[0].removable);
        assert!(!drives[0].is_system_disk);
        assert!(drives[0].has_pergamon_partition);
        assert_eq!(drives[0].mount_points, vec!["/run/media/user/PERGAMON"]);
        assert!(is_safe_target_drive(&drives[0]));

        // USB SSD with rm=0, tran=usb and string size should still be accepted.
        assert_eq!(drives[1].id, "/dev/sdd");
        assert_eq!(drives[1].name, "Samsung T7 USB SSD");
        assert_eq!(drives[1].capacity_bytes, 500_107_862_016);
        assert_eq!(drives[1].bus_type, "USB");
        assert!(drives[1].removable);
        assert!(!drives[1].has_pergamon_partition);
        assert!(is_safe_target_drive(&drives[1]));
    }

    #[test]
    fn strip_btrfs_subvolume_and_ancestors_handling() {
        assert_eq!(
            strip_subvolume_suffix("/dev/mapper/vg0-root[/@]"),
            "/dev/mapper/vg0-root"
        );
        assert_eq!(strip_subvolume_suffix("/dev/nvme0n1p2"), "/dev/nvme0n1p2");

        let lsblk_s = "\
/dev/mapper/vg0-root lvm
/dev/mapper/luks-root crypt
/dev/nvme0n1p2 part
/dev/nvme0n1 disk
";
        assert_eq!(parse_lsblk_ancestors_output(lsblk_s), vec!["/dev/nvme0n1"]);
    }

    #[test]
    fn windows_disks_json_parses_array_single_object_and_filters_system() {
        let array_json = r#"[
            {
                "Number": 0,
                "FriendlyName": "Samsung NVMe SSD",
                "Size": 1000204886016,
                "BusType": "NVMe",
                "IsBoot": true,
                "IsSystem": true
            },
            {
                "Number": 1,
                "FriendlyName": "USB Boot Disk",
                "Size": 256060514304,
                "BusType": "USB",
                "IsBoot": true,
                "IsSystem": false
            },
            {
                "Number": 2,
                "FriendlyName": "SanDisk Ultra Fit",
                "Size": 256060514304,
                "BusType": "USB",
                "IsBoot": false,
                "IsSystem": false,
                "MountPoints": ["E:\\"],
                "HasPergamonPartition": true
            },
            {
                "Number": 3,
                "FriendlyName": "Empty Reader",
                "Size": 0,
                "BusType": 7,
                "IsBoot": false,
                "IsSystem": false
            }
        ]"#;

        let drives = parse_windows_disks_json(array_json).expect("windows array json");
        assert_eq!(drives.len(), 1);
        assert_eq!(drives[0].id, r"\\.\PhysicalDrive2");
        assert_eq!(drives[0].name, "SanDisk Ultra Fit");
        assert_eq!(drives[0].bus_type, "USB");
        assert_eq!(drives[0].mount_points, vec![r"E:\"]);
        assert!(drives[0].has_pergamon_partition);
        assert!(is_safe_target_drive(&drives[0]));

        // PowerShell returns a single JSON object (not array) when 1 disk matches.
        let single_obj = r#"{
            "Number": 4,
            "Model": "Samsung BAR Plus",
            "Size": 512110190592,
            "BusType": 7,
            "IsBoot": false,
            "IsSystem": false,
            "MountPoints": "F:\\"
        }"#;
        let single = parse_windows_disks_json(single_obj).expect("windows single obj");
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].id, r"\\.\PhysicalDrive4");
        assert_eq!(single[0].name, "Samsung BAR Plus");
        assert_eq!(single[0].mount_points, vec![r"F:\"]);
        assert!(is_safe_target_drive(&single[0]));

        assert!(parse_windows_disks_json("").unwrap().is_empty());
        assert!(parse_windows_disks_json("null").unwrap().is_empty());
    }

    #[test]
    fn macos_diskutil_plist_and_info_parsing() {
        let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>AllDisksAndPartitions</key>
    <array>
        <dict>
            <key>DeviceIdentifier</key>
            <string>disk0</string>
            <key>Size</key>
            <integer>1000204886016</integer>
        </dict>
        <dict>
            <key>DeviceIdentifier</key>
            <string>disk3</string>
            <key>Size</key>
            <integer>512110190592</integer>
        </dict>
        <dict>
            <key>DeviceIdentifier</key>
            <string>disk4</string>
            <key>Partitions</key>
            <array>
                <dict>
                    <key>DeviceIdentifier</key>
                    <string>disk4s4</string>
                    <key>MountPoint</key>
                    <string>/Volumes/PERGAMON</string>
                    <key>VolumeName</key>
                    <string>PERGAMON</string>
                </dict>
            </array>
            <key>Size</key>
            <integer>256060514304</integer>
        </dict>
    </array>
    <key>WholeDisks</key>
    <array>
        <string>disk0</string>
        <string>disk3</string>
        <string>disk4</string>
    </array>
</dict>
</plist>"#;

        let mut infos = HashMap::new();
        infos.insert(
            "disk0".to_string(),
            "   Device Identifier: disk0\n   Whole: Yes\n   Internal: Yes\n   Protocol: Apple Fabric\n   Disk Size: 1.0 TB (1000204886016 Bytes)\n".to_string(),
        );
        infos.insert(
            "disk3".to_string(),
            "   Device Identifier: disk3\n   Whole: Yes\n   Internal: No\n   Virtual: Yes\n   Synthesized: Yes\n   Protocol: USB\n   Disk Size: 512.1 GB (512110190592 Bytes)\n".to_string(),
        );
        infos.insert(
            "disk4".to_string(),
            "   Device Identifier: disk4\n   Whole: Yes\n   Internal: No\n   Virtual: No\n   Device / Media Name: SanDisk Extreme Pro\n   Protocol: USB\n   Removable Media: Removable\n   Disk Size: 256.1 GB (256060514304 Bytes) (exactly 500118192 512-Byte-Units)\n".to_string(),
        );

        let protected = parse_macos_root_disks(
            "   Device Identifier: disk1s1\n   Part of Whole: disk1\n   APFS Physical Store: disk0s2\n",
        );
        assert!(protected.contains("/dev/disk0"));
        assert!(protected.contains("/dev/rdisk0"));

        let drives =
            parse_macos_diskutil_output(plist, &infos, &protected).expect("macos diskutil parse");
        assert_eq!(drives.len(), 1);
        assert_eq!(drives[0].id, "/dev/disk4");
        assert_eq!(drives[0].name, "SanDisk Extreme Pro");
        assert_eq!(drives[0].capacity_bytes, 256_060_514_304);
        assert_eq!(drives[0].bus_type, "USB");
        assert!(drives[0].removable);
        assert!(drives[0].has_pergamon_partition);
        assert_eq!(drives[0].mount_points, vec!["/Volumes/PERGAMON"]);
        assert!(is_safe_target_drive(&drives[0]));
    }

    #[test]
    fn validate_target_device_path_rejects_partitions_traversal_and_system_disks() {
        let mut protected = HashSet::new();
        protected.insert("/dev/nvme0n1".to_string());
        protected.insert("/dev/sda".to_string());
        protected.insert("/dev/disk0".to_string());
        protected.insert(r"\\.\PhysicalDrive0".to_string());

        // Valid whole-disk targets not in protected set.
        assert!(validate_target_device_path_with_protected("/dev/sdb", &protected).is_ok());
        assert!(validate_target_device_path_with_protected("/dev/nvme1n1", &protected).is_ok());
        assert!(validate_target_device_path_with_protected("/dev/disk2", &protected).is_ok());
        assert!(validate_target_device_path_with_protected("/dev/rdisk2", &protected).is_ok());
        assert!(
            validate_target_device_path_with_protected(r"\\.\PhysicalDrive1", &protected).is_ok()
        );
        assert!(
            validate_target_device_path_with_protected(
                "/dev/disk/by-id/usb-SanDisk_01",
                &protected
            )
            .is_ok()
        );

        // Protected system disks MUST be rejected.
        assert!(validate_target_device_path_with_protected("/dev/nvme0n1", &protected).is_err());
        assert!(validate_target_device_path_with_protected("/dev/sda", &protected).is_err());
        assert!(validate_target_device_path_with_protected("/dev/disk0", &protected).is_err());
        assert!(validate_target_device_path_with_protected("/dev/rdisk0", &protected).is_err());
        assert!(
            validate_target_device_path_with_protected(r"\\.\PhysicalDrive0", &protected).is_err()
        );

        // Partitions, path traversal, leading-zero aliases, virtual devices, and shell
        // metacharacters MUST be rejected.
        for bad in [
            "",
            "/dev/sdb1",
            "/dev/nvme1n1p1",
            "/dev/nvme00n1",
            "/dev/nvme0n0",
            "/dev/nvme0n01",
            "/dev/mmcblk0p2",
            "/dev/mmcblk00",
            "/dev/disk00",
            "/dev/rdisk00",
            "/dev/disk01",
            "/dev/disk2s1",
            "/dev/rdisk2s4",
            "/dev/disk/by-id/usb-SanDisk_01-part1",
            "/dev/disk/by-id/dm-uuid-mpath-36000",
            "/dev/disk/by-id/lvm-pv-uuid-abcd",
            "/dev/disk/by-id/md-uuid-1234",
            "/dev/../etc/passwd",
            "/dev/sdb; rm -rf /",
            "/dev/loop0",
            "/dev/zram0",
            "/dev/dm-0",
            "/dev/mapper/cryptroot",
            r"\\.\PhysicalDrive00",
            r"\\.\PhysicalDrive01",
            r"\\.\PhysicalDrive1\extra",
        ] {
            assert!(
                validate_target_device_path_with_protected(bad, &protected).is_err(),
                "expected '{bad}' to be rejected"
            );
        }

        // `/dev/disk/by-id/...` must never be misclassified as a macOS `/dev/diskN` path.
        assert!(!is_macos_disk_path("/dev/disk/by-id/usb-SanDisk"));
        assert!(is_macos_disk_path("/dev/disk2"));
        assert!(is_macos_disk_path("/dev/rdisk2"));
        assert!(!is_macos_disk_path("/dev/disk00"));
        assert!(!is_same_or_partition_of(
            "/dev/disk/by-id/usb-SanDisks1",
            "/dev/disk/by-id/usb-SanDisk"
        ));
    }

    #[test]
    fn live_macos_and_windows_disk_safety_probes_fail_closed() {
        // macOS live probe: valid external USB whole disk passes; internal/virtual/non-USB fail.
        let ok_mac = "\
   Device Identifier: disk4
   Whole: Yes
   Internal: No
   Virtual: No
   Protocol: USB
   Disk Size: 256.1 GB (256060514304 Bytes)
";
        assert!(validate_macos_disk_info_safe("/dev/disk4", ok_mac).is_ok());
        assert!(validate_macos_disk_info_safe("/dev/disk4", "").is_err());
        assert!(
            validate_macos_disk_info_safe(
                "/dev/disk4",
                "Whole: Yes\nInternal: Yes\nProtocol: USB\nDisk Size: 256 GB (256000000000 Bytes)\n"
            )
            .is_err()
        );
        assert!(
            validate_macos_disk_info_safe(
                "/dev/disk4",
                "Whole: Yes\nInternal: No\nProtocol: PCI-Express\nDisk Size: 256 GB (256000000000 Bytes)\n"
            )
            .is_err()
        );
        assert!(
            validate_macos_disk_info_safe(
                "/dev/disk4",
                "Whole: Yes\nInternal: No\nSynthesized: Yes\nProtocol: USB\nDisk Size: 256 GB (256000000000 Bytes)\n"
            )
            .is_err()
        );

        // Windows live probe: USB non-boot non-system passes; boot/system/NVMe/empty fail; NOT_FOUND ok.
        let ok_win = r#"{"Number":2,"BusType":"USB","IsBoot":false,"IsSystem":false,"IsOffline":false,"Size":256060514304}"#;
        assert!(validate_windows_disk_probe_safe(r"\\.\PhysicalDrive2", ok_win).is_ok());
        assert!(validate_windows_disk_probe_safe(r"\\.\PhysicalDrive99", "NOT_FOUND").is_ok());
        assert!(validate_windows_disk_probe_safe(r"\\.\PhysicalDrive2", "").is_err());
        assert!(
            validate_windows_disk_probe_safe(
                r"\\.\PhysicalDrive0",
                r#"{"Number":0,"BusType":"USB","IsBoot":true,"IsSystem":false,"Size":256060514304}"#
            )
            .is_err()
        );
        assert!(
            validate_windows_disk_probe_safe(
                r"\\.\PhysicalDrive1",
                r#"{"Number":1,"BusType":"NVMe","IsBoot":false,"IsSystem":false,"Size":512000000000}"#
            )
            .is_err()
        );
    }
}

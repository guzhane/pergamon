//! Cross-platform removable USB drive enumeration and strict system-disk safety guards.

use serde::{Deserialize, Serialize};
use thiserror::Error;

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
}

/// Enumerate removable USB drives safe to use as Pergamon vault targets.
///
/// Platform-specific enumeration (Windows WMI/Win32, macOS `diskutil`, Linux `/sys/block`)
/// is implemented in a dedicated follow-up ticket.
pub fn list_removable_drives() -> Result<Vec<DriveInfo>, DriveError> {
    Ok(Vec::new())
}

/// Safety predicate that MUST pass before any drive is shown or flashed.
///
/// Rejects internal, boot/system, non-removable, zero-capacity, and non-USB disks.
pub fn is_safe_target_drive(drive: &DriveInfo) -> bool {
    if !drive.removable || drive.is_system_disk || drive.capacity_bytes == 0 {
        return false;
    }
    let bus = drive.bus_type.to_ascii_uppercase();
    bus.contains("USB")
}

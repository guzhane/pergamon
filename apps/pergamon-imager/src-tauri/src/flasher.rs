//! Option A 5-partition GPT layout planner and OS image flasher contracts.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::catalog::{OS_PARTITIONS_OVERHEAD_BYTES, perg_data_reservation_bytes};

/// GPT Type GUID constants for Option A layout (`docs/IMAGER.md` & `docs/LIVE_USB.md`).
pub const GUID_BIOS_BOOT: &str = "21686148-6449-6E6F-744E-656564454649";
pub const GUID_EFI_SYSTEM: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
pub const GUID_LINUX_FS: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
pub const GUID_MS_BASIC_DATA: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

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

/// Parameters required to flash the Live OS image and format `PERGAMON`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlashRequest {
    pub drive_id: String,
    pub drive_capacity_bytes: u64,
    pub os_image_path: String,
    pub expected_blake3: Option<String>,
}

/// Errors returned while planning or executing a raw-disk flash.
#[derive(Debug, Error)]
pub enum FlashError {
    #[error("drive capacity ({0} bytes) is too small for Option A layout")]
    DriveTooSmall(u64),
    #[error("flash execution failed: {0}")]
    ExecutionFailed(String),
}

/// Compute the Option A 5-partition GPT layout for a drive of `drive_capacity_bytes`.
pub fn compute_option_a_plan(
    drive_id: &str,
    drive_capacity_bytes: u64,
) -> Result<PartitionPlan, FlashError> {
    let perg_data_bytes = perg_data_reservation_bytes(drive_capacity_bytes);
    let min_required = OS_PARTITIONS_OVERHEAD_BYTES
        .saturating_add(perg_data_bytes)
        .saturating_add(GIB);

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

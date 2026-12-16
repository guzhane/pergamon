//! Existing-stick inspection (resume/add/update packs) and offline stick-to-stick cloning.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Summary of an existing mounted Pergamon USB stick.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExistingStickInfo {
    pub mount_path: String,
    pub has_pergamon_layout: bool,
    pub installed_packs: Vec<String>,
    pub incomplete_parts: Vec<String>,
    pub installed_models: Vec<String>,
    pub used_bytes: u64,
    pub free_bytes: u64,
}

/// Request to clone an existing Pergamon stick onto a second removable USB drive offline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneRequest {
    pub source_mount_path: String,
    pub target_drive_id: String,
    pub target_capacity_bytes: u64,
    #[serde(default)]
    pub copy_personal_data: bool,
}

/// Errors returned while inspecting or cloning a Pergamon stick.
#[derive(Debug, Error)]
pub enum CloneError {
    #[error("mount path does not exist: {0}")]
    MountPathNotFound(String),
    #[error("offline stick cloning is not yet implemented")]
    NotImplemented,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Inspect a mounted directory to determine whether it contains a Pergamon vault
/// and which packs/models are installed or partially downloaded.
pub fn inspect_stick(mount_path: &str) -> Result<ExistingStickInfo, CloneError> {
    let path = std::path::Path::new(mount_path);
    if !path.exists() {
        return Err(CloneError::MountPathNotFound(mount_path.to_string()));
    }

    Ok(ExistingStickInfo {
        mount_path: mount_path.to_string(),
        has_pergamon_layout: path.join("packs").is_dir(),
        installed_packs: Vec::new(),
        incomplete_parts: Vec::new(),
        installed_models: Vec::new(),
        used_bytes: 0,
        free_bytes: 0,
    })
}

/// Clone an existing Pergamon stick onto a target removable USB drive offline.
pub async fn clone_stick(_request: &CloneRequest) -> Result<(), CloneError> {
    Err(CloneError::NotImplemented)
}

//! Privileged helper invocation wrapper (Windows UAC / macOS admin / Linux `pkexec`).

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::flasher::PartitionPlan;

/// Serialized payload passed to `pergamon-imager-helper`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelperRequest {
    pub drive_id: String,
    pub drive_capacity_bytes: u64,
    pub os_image_path: String,
    pub plan: PartitionPlan,
}

/// Structured result returned by `pergamon-imager-helper`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelperResult {
    pub success: bool,
    pub pergamon_mount_path: Option<String>,
    pub message: String,
}

/// Errors returned while invoking the privileged disk-flashing helper.
#[derive(Debug, Error)]
pub enum HelperError {
    #[error("privileged helper is not yet implemented")]
    NotImplemented,
    #[error("elevation was cancelled by the user")]
    ElevationCancelled,
    #[error("helper failed: {0}")]
    ExecutionFailed(String),
}

/// Invoke `pergamon-imager-helper` with OS privilege elevation to write the Live OS
/// image, create the Option A GPT partitions, and mount `PERGAMON`.
pub async fn invoke_privileged_flash(
    _request: &HelperRequest,
) -> Result<HelperResult, HelperError> {
    Err(HelperError::NotImplemented)
}

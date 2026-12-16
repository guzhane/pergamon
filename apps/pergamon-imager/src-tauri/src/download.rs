//! Direct-to-USB resumable HTTPS downloader, streaming BLAKE3 verifier, and
//! pause/resume/cancel controller.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A single verifiable file to stream onto the mounted `PERGAMON` partition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadItem {
    pub id: String,
    pub filename: String,
    /// Target subdirectory under `<PERGAMON>/` (e.g. `"packs"`, `"models"`).
    pub subdir: String,
    pub size_bytes: u64,
    pub blake3: String,
    pub urls: Vec<String>,
    pub torrent: Option<String>,
}

/// Request to download and verify a list of vault files directly to USB.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRequest {
    pub mount_path: String,
    pub items: Vec<DownloadItem>,
    pub enable_p2p: bool,
}

/// Lifecycle phase emitted over the `imager://progress` Tauri event channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressPhase {
    OsDownload,
    Flashing,
    Packs,
    Verifying,
    Cloning,
    Done,
    Paused,
    Error,
}

/// Progress event payload emitted to the UI on `imager://progress`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub phase: ProgressPhase,
    pub current_item: String,
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub message: String,
}

/// Errors encountered during direct-to-USB downloads or verification.
#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("download engine is not yet implemented")]
    NotImplemented,
    #[error("operation cancelled by user")]
    Cancelled,
    #[error("verification failed for {item}: {reason}")]
    VerificationFailed { item: String, reason: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("core error: {0}")]
    Core(#[from] pergamon_core::error::PergamonError),
}

/// Shared thread-safe pause/resume/cancel/P2P controller for active downloads.
#[derive(Debug, Clone, Default)]
pub struct DownloadController {
    paused: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    p2p_enabled: Arc<AtomicBool>,
}

impl DownloadController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn set_p2p_enabled(&self, enabled: bool) {
        self.p2p_enabled.store(enabled, Ordering::SeqCst);
    }

    pub fn is_p2p_enabled(&self) -> bool {
        self.p2p_enabled.load(Ordering::SeqCst)
    }

    pub fn reset(&self) {
        self.paused.store(false, Ordering::SeqCst);
        self.cancelled.store(false, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

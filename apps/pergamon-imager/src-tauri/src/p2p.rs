//! Optional BitTorrent + WebSeed P2P download accelerator (opt-in, off by default).

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Configuration for optional P2P acceleration.
///
/// `enabled` defaults to `false`; zero BitTorrent/DHT/tracker traffic may be
/// generated unless explicitly opted in by the user.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct P2pOptions {
    pub enabled: bool,
    pub max_connections: u32,
    #[serde(default)]
    pub webseed_urls: Vec<String>,
}

impl Default for P2pOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            max_connections: 32,
            webseed_urls: Vec::new(),
        }
    }
}

/// Result of a verified P2P download.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct P2pDownloadResult {
    pub output_path: String,
    pub bytes_downloaded: u64,
    pub used_p2p: bool,
    pub verified_blake3: String,
}

/// Errors returned by the P2P accelerator.
#[derive(Debug, Error)]
pub enum P2pError {
    #[error("P2P acceleration is disabled")]
    Disabled,
    #[error("P2P acceleration is not yet implemented")]
    NotImplemented,
    #[error("P2P transfer failed: {0}")]
    TransferFailed(String),
}

/// Download and verify an artifact using BitTorrent + WebSeed when opted in.
pub async fn download_with_p2p(
    _torrent_url: &str,
    _dest_path: &str,
    _expected_blake3: &str,
    options: &P2pOptions,
) -> Result<P2pDownloadResult, P2pError> {
    if !options.enabled {
        return Err(P2pError::Disabled);
    }
    Err(P2pError::NotImplemented)
}

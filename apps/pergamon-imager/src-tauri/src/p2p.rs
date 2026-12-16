//! Optional BitTorrent + HTTP WebSeed P2P download accelerator (opt-in, off by default).
//!
//! # Strict Off-by-Default Invariant
//!
//! When [`P2pOptions::enabled`] is `false` (the default), every entry point in this module
//! immediately returns [`P2pError::Disabled`] with **zero** network, DHT, tracker,
//! subprocess, or filesystem activity.
//!
//! # Architecture
//!
//! When opted in by the user, transfers are executed via an `aria2c` sidecar binary:
//! 1. Binary discovery checks `PERGAMON_ARIA2C_BIN`, a sibling sidecar next to the current
//!    executable (`aria2c` / `aria2c.exe`), and `PATH`. If unavailable, returns
//!    [`P2pError::Unavailable`] so callers seamlessly fall back to HTTPS mirrors.
//! 2. For `http(s)://` `.torrent` URLs, Step 1 fetches `.pergamon-meta.torrent` into the
//!    isolated staging directory, validates its bencoded single-file `info` dictionary
//!    upfront, and Step 2 executes the BitTorrent + HTTP WebSeed transfer using
//!    `--torrent-file=<meta_path>` and `--index-out=1=<part_name>`.
//! 3. Downloads stage directly onto the target USB mount inside an isolated per-file
//!    staging directory (using `--file-allocation=none` for fast `exFAT` writes,
//!    `--continue=true`, `--check-integrity=true`, and `--auto-save-interval=10` for
//!    resilient pause/resume).
//! 4. Completed staged files are stream-verified asynchronously with a 64 KiB
//!    `blake3::Hasher` before `sync_all` + atomic `rename` to the final filename.
//!    Corrupt files are deleted immediately without touching any existing final file.

use std::collections::HashSet;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::download::DownloadController;

/// Streaming BLAKE3 verification chunk size (64 KiB).
pub const IO_CHUNK_BYTES: usize = 64 * 1024;

/// Environment variable overriding the `aria2c` sidecar binary path.
pub const ARIA2C_BIN_ENV: &str = "PERGAMON_ARIA2C_BIN";

/// Default maximum P2P peer / connection count.
pub const DEFAULT_MAX_CONNECTIONS: u32 = 32;

/// Filename used for Step-1 fetched `.torrent` metadata inside the staging directory.
const META_TORRENT_FILENAME: &str = ".pergamon-meta.torrent";

/// Hard upper bound for `aria2c --max-connection-per-server`.
const MAX_HTTP_CONNECTIONS_PER_SERVER: u32 = 16;

/// Hard upper bound for `aria2c --bt-max-peers`.
const MAX_BT_PEERS: u32 = 128;

/// Maximum stderr bytes captured from external `aria2c` invocations.
const MAX_ARIA2_STDERR_BYTES: u64 = 16 * 1024;

/// Maximum local or fetched `.torrent` metadata file size accepted (16 MiB).
const MAX_LOCAL_TORRENT_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum bencode nesting depth allowed when validating `.torrent` metadata.
const MAX_BENCODE_DEPTH: usize = 32;

/// Poll interval while waiting on `aria2c` so pause/cancel/toggle signals take effect promptly.
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Configuration for optional P2P acceleration.
///
/// `enabled` defaults to `false`; zero BitTorrent/DHT/tracker/subprocess traffic may be
/// generated unless explicitly opted in by the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
            max_connections: DEFAULT_MAX_CONNECTIONS,
            webseed_urls: Vec::new(),
        }
    }
}

/// Structured request for a BitTorrent + HTTP WebSeed transfer via `aria2c`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct P2pTransferRequest {
    /// Torrent source: `http(s)://` `.torrent` URL, `magnet:?` URI, or local `.torrent` path.
    pub torrent_source: String,
    /// Optional HTTP/HTTPS WebSeed URLs (BEP 19) so downloads proceed even with 0 peers.
    #[serde(default)]
    pub webseed_urls: Vec<String>,
    /// Target directory on the USB mount (e.g. `<PERGAMON>` or `<PERGAMON>/packs`).
    pub dest_dir: PathBuf,
    /// Optional relative subdirectory under `dest_dir` (e.g. `"packs"`, `"models"`).
    #[serde(default)]
    pub subdir: Option<String>,
    /// Final output filename (must be a single safe path component).
    pub output_filename: String,
    /// Expected 64-character hexadecimal BLAKE3 digest.
    pub expected_blake3: String,
    /// Optional expected file size in bytes (enforced when `Some(n)` with `n > 0`).
    #[serde(default)]
    pub expected_size_bytes: Option<u64>,
}

/// Result of a verified P2P download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct P2pDownloadResult {
    pub output_path: String,
    pub bytes_downloaded: u64,
    pub used_p2p: bool,
    pub verified_blake3: String,
}

/// Cooperative cancellation, pause, and live P2P-toggle hooks for an active P2P transfer.
#[derive(Debug, Clone, Copy, Default)]
pub struct P2pControl<'a> {
    pub cancelled: Option<&'a AtomicBool>,
    pub paused: Option<&'a AtomicBool>,
    pub controller: Option<&'a DownloadController>,
}

impl<'a> P2pControl<'a> {
    /// Creates a control hook backed by a single cancellation [`AtomicBool`].
    #[must_use]
    pub fn with_cancel(cancelled: &'a AtomicBool) -> Self {
        Self {
            cancelled: Some(cancelled),
            paused: None,
            controller: None,
        }
    }

    /// Creates a control hook backed by separate cancel and pause [`AtomicBool`] flags.
    #[must_use]
    pub fn with_flags(cancelled: &'a AtomicBool, paused: &'a AtomicBool) -> Self {
        Self {
            cancelled: Some(cancelled),
            paused: Some(paused),
            controller: None,
        }
    }

    /// Creates a control hook delegating to a shared [`DownloadController`].
    #[must_use]
    pub fn from_controller(controller: &'a DownloadController) -> Self {
        Self {
            cancelled: None,
            paused: None,
            controller: Some(controller),
        }
    }

    /// Returns `true` if cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
            || self
                .controller
                .is_some_and(DownloadController::is_cancelled)
    }

    /// Returns `true` if pause has been requested.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused.is_some_and(|flag| flag.load(Ordering::SeqCst))
            || self.controller.is_some_and(DownloadController::is_paused)
    }
}

/// Errors returned by the P2P accelerator.
#[derive(Debug, Error)]
pub enum P2pError {
    #[error("P2P acceleration is disabled")]
    Disabled,
    #[error("P2P acceleration is unavailable: {0}")]
    Unavailable(String),
    #[error("P2P transfer cancelled by user")]
    Cancelled,
    #[error("P2P transfer paused by user (partial files preserved for resume)")]
    Paused,
    #[error("invalid P2P transfer request: {0}")]
    InvalidRequest(String),
    #[error("BLAKE3 verification failed: expected {expected}, got {actual}")]
    IntegrityMismatch { expected: String, actual: String },
    #[error("file size mismatch: expected {expected} bytes, got {actual} bytes")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("P2P acceleration is not yet implemented")]
    NotImplemented,
    #[error("P2P transfer failed: {0}")]
    TransferFailed(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TorrentSourceKind {
    HttpUrl,
    MagnetUri,
    LocalFile,
}

/// Detects the `aria2c` sidecar binary in strict priority order:
/// 1. `PERGAMON_ARIA2C_BIN` environment variable override
/// 2. Sibling sidecar next to the current executable (`aria2c` / `aria2c.exe`)
/// 3. System `PATH`
#[must_use]
pub fn detect_aria2c() -> Option<PathBuf> {
    let env_override = env::var_os(ARIA2C_BIN_ENV);
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let path_env = env::var_os("PATH");
    detect_aria2c_with(
        env_override.as_deref(),
        exe_dir.as_deref(),
        path_env.as_deref(),
    )
}

fn detect_aria2c_with(
    env_override: Option<&OsStr>,
    exe_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    // 1. Explicit env override. If set to a non-empty value, honor it strictly.
    if let Some(raw) = env_override
        && !raw.is_empty()
    {
        let candidate = PathBuf::from(raw);
        return is_executable_file(&candidate).then_some(candidate);
    }

    let bin_names = aria2c_candidate_names();

    // 2. Sibling sidecar next to the current executable.
    if let Some(dir) = exe_dir {
        for name in bin_names {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    // 3. System PATH.
    if let Some(paths) = path_env {
        for dir in env::split_paths(paths) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            for name in bin_names {
                let candidate = dir.join(name);
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

const fn aria2c_candidate_names() -> &'static [&'static str] {
    if cfg!(windows) {
        &["aria2c.exe", "aria2c"]
    } else {
        &["aria2c", "aria2c.exe"]
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn validate_safe_path_segment(
    segment: &str,
    field: &str,
    full_value: &str,
) -> Result<(), P2pError> {
    let err =
        |reason: &str| P2pError::InvalidRequest(format!("unsafe {field} '{full_value}': {reason}"));

    if segment.is_empty() || segment.trim().is_empty() {
        return Err(err("path component must not be empty"));
    }
    if segment.starts_with('-') {
        return Err(err("path component must not start with '-'"));
    }
    if segment.ends_with(' ') || segment.ends_with('.') {
        return Err(err("path component must not end with a space or '.'"));
    }
    if segment.contains('\0') {
        return Err(err("path component must not contain NUL bytes"));
    }
    if segment.contains('/') || segment.contains('\\') {
        return Err(err("path component must not contain path separators"));
    }
    if segment
        .chars()
        .any(|c| matches!(c, ':' | '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return Err(err(
            "path component contains exFAT/Windows-illegal characters",
        ));
    }
    if segment.contains("..") {
        return Err(err("path component must not contain '..'"));
    }
    if segment == "." {
        return Err(err("path component must not be '.'"));
    }
    if segment.bytes().any(|b| b.is_ascii_control()) {
        return Err(err("path component must not contain control characters"));
    }
    if is_windows_reserved_name(segment) {
        return Err(err("path component is a reserved Windows device name"));
    }

    let path = Path::new(segment);
    if path.is_absolute() {
        return Err(err("path component must not be an absolute path"));
    }

    let mut comps = path.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(seg)), None) if seg == segment => Ok(()),
        _ => Err(err("path component must be a single normal path component")),
    }
}

/// Validates that `filename` is a single safe path component with no traversal,
/// separators, drive prefixes, leading `-`, `exFAT`-illegal characters, Windows
/// reserved device names, trailing spaces/dots, NUL bytes, or ASCII control characters.
pub fn validate_safe_filename(filename: &str) -> Result<(), P2pError> {
    validate_safe_path_segment(filename, "filename", filename)
}

/// Validates that `subdir` is a safe relative subdirectory under the target USB mount.
pub fn validate_safe_subdir(subdir: &str) -> Result<(), P2pError> {
    let err =
        |reason: &str| P2pError::InvalidRequest(format!("unsafe subdir '{subdir}': {reason}"));

    if subdir.is_empty() || subdir.trim().is_empty() {
        return Err(err("subdir must not be empty"));
    }
    if subdir.contains('\0') {
        return Err(err("subdir must not contain NUL bytes"));
    }
    if subdir.contains('\\') {
        return Err(err("subdir must not contain backslashes"));
    }
    if subdir.starts_with('/') || subdir.ends_with('/') {
        return Err(err("subdir must not start or end with '/'"));
    }

    let path = Path::new(subdir);
    if path.is_absolute() {
        return Err(err("subdir must not be an absolute path"));
    }

    let mut seg_count = 0usize;
    for seg in subdir.split('/') {
        validate_safe_path_segment(seg, "subdir", subdir)?;
        seg_count += 1;
    }

    if seg_count == 0
        || !path
            .components()
            .all(|comp| matches!(comp, Component::Normal(_)))
    {
        return Err(err("subdir must consist solely of normal path components"));
    }

    Ok(())
}

/// Validates that `blake3` is a 64-character ASCII hexadecimal digest.
pub fn validate_blake3_hex(blake3: &str) -> Result<(), P2pError> {
    if blake3.len() != 64 || !blake3.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(P2pError::InvalidRequest(format!(
            "invalid BLAKE3 digest '{blake3}' (expected 64 hex characters)"
        )));
    }
    Ok(())
}

fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix_bytes = prefix.as_bytes();
    let s_bytes = s.as_bytes();
    if s_bytes.len() < prefix_bytes.len()
        || !s_bytes[..prefix_bytes.len()].eq_ignore_ascii_case(prefix_bytes)
        || !s.is_char_boundary(prefix_bytes.len())
    {
        return None;
    }
    Some(&s[prefix_bytes.len()..])
}

fn validate_http_url(url: &str, label: &str) -> Result<(), P2pError> {
    let err = |reason: &str| P2pError::InvalidRequest(format!("invalid {label} '{url}': {reason}"));

    if url.is_empty()
        || url.starts_with('-')
        || url.contains('\0')
        || url
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(err(
            "URL must be non-empty, must not start with '-', and must not contain whitespace or control characters",
        ));
    }

    let rest = strip_prefix_ascii_ci(url, "https://")
        .or_else(|| strip_prefix_ascii_ci(url, "http://"))
        .ok_or_else(|| err("URL scheme must be http:// or https://"))?;

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err(err("URL is missing host"));
    }
    if authority.contains('@') {
        return Err(err("URL userinfo is not supported"));
    }

    Ok(())
}

fn validate_torrent_source(source: &str) -> Result<TorrentSourceKind, P2pError> {
    let err = |reason: &str| {
        P2pError::InvalidRequest(format!("invalid torrent source '{source}': {reason}"))
    };

    if source.is_empty()
        || source.starts_with('-')
        || source.contains('\0')
        || source
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(err(
            "torrent source must be non-empty, must not start with '-', and must not contain whitespace or control characters",
        ));
    }

    if strip_prefix_ascii_ci(source, "http://").is_some()
        || strip_prefix_ascii_ci(source, "https://").is_some()
    {
        validate_http_url(source, "torrent URL")?;
        return Ok(TorrentSourceKind::HttpUrl);
    }

    if source.starts_with("magnet:?") {
        if source.len() <= "magnet:?".len() {
            return Err(err("magnet URI must contain query parameters"));
        }
        return Ok(TorrentSourceKind::MagnetUri);
    }

    if source.contains("://") || !source.to_ascii_lowercase().ends_with(".torrent") {
        return Err(err(
            "torrent source must be an http(s):// URL, magnet:? URI, or local .torrent file path",
        ));
    }

    if Path::new(source)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(err("local .torrent path must not contain '..'"));
    }

    Ok(TorrentSourceKind::LocalFile)
}

fn validate_staging_dir_arg(staging_dir: &Path) -> Result<&str, P2pError> {
    let staging_dir_str = staging_dir.to_str().ok_or_else(|| {
        P2pError::InvalidRequest("staging directory path must be valid UTF-8".to_owned())
    })?;
    if staging_dir_str.is_empty()
        || staging_dir_str.starts_with('-')
        || staging_dir_str.contains('\0')
    {
        return Err(P2pError::InvalidRequest(
            "staging directory path must be non-empty, must not start with '-', and must be free of NUL bytes"
                .to_owned(),
        ));
    }
    Ok(staging_dir_str)
}

/// Computes the deterministic `.part` staging filename for `output_filename`.
#[must_use]
pub fn part_filename_for(output_filename: &str) -> String {
    format!("{output_filename}.part")
}

/// Computes the deterministic isolated staging directory on the same USB mount as `final_path`.
///
/// Keeping the directory name deterministic allows `aria2c --continue=true` to resume
/// partial transfers cleanly after a user pause or cancellation.
#[must_use]
pub fn staging_dir_for(final_path: &Path) -> PathBuf {
    let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = final_path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("artifact");
    parent.join(format!(".pergamon-p2p-{file_name}.part"))
}

/// Builds the Step-1 `aria2c` argument list for fetching an `http(s)://` `.torrent`
/// metadata file into `staging_dir` as `.pergamon-meta.torrent` without following it.
pub fn build_aria2c_meta_fetch_args(
    torrent_url: &str,
    staging_dir: &Path,
) -> Result<Vec<String>, P2pError> {
    validate_http_url(torrent_url, "torrent URL")?;
    let staging_dir_str = validate_staging_dir_arg(staging_dir)?;

    Ok(vec![
        "--no-conf=true".to_owned(),
        "--follow-torrent=false".to_owned(),
        "--auto-save-interval=0".to_owned(),
        "--allow-overwrite=true".to_owned(),
        "--auto-file-renaming=false".to_owned(),
        "--file-allocation=none".to_owned(),
        format!("--dir={staging_dir_str}"),
        format!("--out={META_TORRENT_FILENAME}"),
        "--".to_owned(),
        torrent_url.to_owned(),
    ])
}

/// Builds a clean, injection-free `aria2c` argument list for a [`P2pTransferRequest`].
///
/// - For local `.torrent` files and Step-2 `http(s)://` `.torrent` transfers (after
///   `.pergamon-meta.torrent` is fetched into `staging_dir`), passes `--torrent-file=...`
///   and `--index-out=1=<part_name>`, followed by `--` and deduplicated HTTP/HTTPS WebSeeds
///   when non-empty.
/// - For `magnet:?` URIs, rejects external `webseed_urls`, omits `--out`, and passes the
///   magnet URI after `--`.
/// - All BitTorrent transfers include `--check-integrity=true` and `--auto-save-interval=10`
///   so partial progress survives pause/cancel and resumes cleanly via HTTP `206`.
pub fn build_aria2c_args(
    request: &P2pTransferRequest,
    options: &P2pOptions,
    staging_dir: &Path,
) -> Result<Vec<String>, P2pError> {
    validate_safe_filename(&request.output_filename)?;
    if let Some(ref subdir) = request.subdir {
        validate_safe_subdir(subdir)?;
    }
    validate_blake3_hex(&request.expected_blake3)?;
    let source_kind = validate_torrent_source(&request.torrent_source)?;
    let staging_dir_str = validate_staging_dir_arg(staging_dir)?;

    let mut deduped_webseeds: Vec<String> = Vec::new();
    let mut seen_webseeds: HashSet<&str> = HashSet::new();
    for url in request
        .webseed_urls
        .iter()
        .chain(options.webseed_urls.iter())
    {
        validate_http_url(url, "WebSeed URL")?;
        if seen_webseeds.insert(url.as_str()) {
            deduped_webseeds.push(url.clone());
        }
    }

    if source_kind == TorrentSourceKind::MagnetUri && !deduped_webseeds.is_empty() {
        return Err(P2pError::InvalidRequest(
            "external webseed_urls are not supported with magnet:? URIs".to_owned(),
        ));
    }

    let max_peers = options.max_connections.clamp(1, MAX_BT_PEERS);
    let max_per_server = max_peers.min(MAX_HTTP_CONNECTIONS_PER_SERVER);
    let part_name = part_filename_for(&request.output_filename);

    let mut args = vec![
        "--no-conf=true".to_owned(),
        "--bt-save-metadata=false".to_owned(),
        "--auto-save-interval=10".to_owned(),
        "--check-integrity=true".to_owned(),
        "--seed-time=0".to_owned(),
        "--max-overall-upload-limit=1K".to_owned(),
        format!("--max-connection-per-server={max_per_server}"),
        format!("--split={max_per_server}"),
        format!("--bt-max-peers={max_peers}"),
        "--continue=true".to_owned(),
        "--allow-overwrite=true".to_owned(),
        "--auto-file-renaming=false".to_owned(),
        "--file-allocation=none".to_owned(),
        "--summary-interval=1".to_owned(),
        format!("--dir={staging_dir_str}"),
    ];

    match source_kind {
        TorrentSourceKind::LocalFile => {
            args.push(format!("--torrent-file={}", request.torrent_source));
            args.push(format!("--index-out=1={part_name}"));
            if !deduped_webseeds.is_empty() {
                args.push("--".to_owned());
                args.extend(deduped_webseeds);
            }
        }
        TorrentSourceKind::HttpUrl => {
            let meta_path = staging_dir.join(META_TORRENT_FILENAME);
            let meta_path_str = meta_path.to_str().ok_or_else(|| {
                P2pError::InvalidRequest("staging metadata path must be valid UTF-8".to_owned())
            })?;
            args.push(format!("--torrent-file={meta_path_str}"));
            args.push(format!("--index-out=1={part_name}"));
            if !deduped_webseeds.is_empty() {
                args.push("--".to_owned());
                args.extend(deduped_webseeds);
            }
        }
        TorrentSourceKind::MagnetUri => {
            args.push("--".to_owned());
            args.push(request.torrent_source.clone());
        }
    }

    Ok(args)
}

/// Download and verify an artifact using BitTorrent + HTTP WebSeed when opted in.
///
/// Immediately returns [`P2pError::Disabled`] with zero network, DHT, tracker, or
/// subprocess activity whenever `options.enabled` is `false`.
pub async fn download_with_p2p(
    torrent_url: &str,
    dest_path: &str,
    expected_blake3: &str,
    options: &P2pOptions,
) -> Result<P2pDownloadResult, P2pError> {
    if !options.enabled {
        return Err(P2pError::Disabled);
    }

    let (dest_dir, output_filename) = split_dest_path(dest_path)?;
    let request = P2pTransferRequest {
        torrent_source: torrent_url.to_owned(),
        webseed_urls: options.webseed_urls.clone(),
        dest_dir,
        subdir: None,
        output_filename,
        expected_blake3: expected_blake3.to_owned(),
        expected_size_bytes: None,
    };

    download_transfer_with_p2p(&request, options, P2pControl::default()).await
}

/// Download and verify a structured [`P2pTransferRequest`] with cooperative cancel/pause hooks.
///
/// Immediately returns [`P2pError::Disabled`] with zero activity when `options.enabled` is `false`.
/// Returns [`P2pError::Unavailable`] when `aria2c` is not installed so callers can fall back to HTTPS.
pub async fn download_transfer_with_p2p(
    request: &P2pTransferRequest,
    options: &P2pOptions,
    control: P2pControl<'_>,
) -> Result<P2pDownloadResult, P2pError> {
    if !options.enabled {
        return Err(P2pError::Disabled);
    }

    let controller_started_p2p = control
        .controller
        .is_some_and(DownloadController::is_p2p_enabled);
    check_control(control, controller_started_p2p)?;

    let aria2c_bin = detect_aria2c().ok_or_else(|| {
        P2pError::Unavailable(
            "aria2c sidecar not found (checked PERGAMON_ARIA2C_BIN, sibling sidecar, and PATH)"
                .to_owned(),
        )
    })?;

    run_p2p_transfer_with_binary(&aria2c_bin, request, options, control).await
}

async fn run_p2p_transfer_with_binary(
    aria2c_bin: &Path,
    request: &P2pTransferRequest,
    options: &P2pOptions,
    control: P2pControl<'_>,
) -> Result<P2pDownloadResult, P2pError> {
    if !options.enabled {
        return Err(P2pError::Disabled);
    }

    let controller_started_p2p = control
        .controller
        .is_some_and(DownloadController::is_p2p_enabled);
    check_control(control, controller_started_p2p)?;

    validate_safe_filename(&request.output_filename)?;
    if let Some(ref subdir) = request.subdir {
        validate_safe_subdir(subdir)?;
    }
    validate_blake3_hex(&request.expected_blake3)?;
    let source_kind = validate_torrent_source(&request.torrent_source)?;

    if request.dest_dir.as_os_str().is_empty() || request.dest_dir.to_string_lossy().contains('\0')
    {
        return Err(P2pError::InvalidRequest(
            "destination directory must be non-empty and free of NUL bytes".to_owned(),
        ));
    }
    if request
        .dest_dir
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(P2pError::InvalidRequest(format!(
            "destination directory '{}' must not contain '..'",
            request.dest_dir.display()
        )));
    }

    let final_dir = match request.subdir {
        Some(ref sub) => request.dest_dir.join(sub),
        None => request.dest_dir.clone(),
    };
    let final_path = final_dir.join(&request.output_filename);
    let staging_dir = staging_dir_for(&final_path);
    let part_name = part_filename_for(&request.output_filename);

    // Build and validate args upfront before touching the filesystem or spawning aria2c.
    let meta_fetch_args = if source_kind == TorrentSourceKind::HttpUrl {
        Some(build_aria2c_meta_fetch_args(
            &request.torrent_source,
            &staging_dir,
        )?)
    } else {
        None
    };
    let transfer_args = build_aria2c_args(request, options, &staging_dir)?;

    if source_kind == TorrentSourceKind::LocalFile {
        validate_single_file_torrent(
            Path::new(&request.torrent_source),
            request.expected_size_bytes,
        )?;
    }

    // Verify dest_dir's deepest existing directory is not a symlink (without walking OS root
    // ancestors above it), then create and verify any missing dest_dir tail segments, subdir
    // segments, and staging_dir one segment at a time.
    prepare_verified_staging_dir(&request.dest_dir, request.subdir.as_deref(), &staging_dir)?;

    // Step 1 (for http(s):// .torrent URLs): download and validate .pergamon-meta.torrent.
    let meta_torrent_path = staging_dir.join(META_TORRENT_FILENAME);
    if let Some(ref fetch_args) = meta_fetch_args {
        run_aria2c_process(aria2c_bin, fetch_args, control, controller_started_p2p).await?;
        if let Err(err) =
            validate_single_file_torrent(&meta_torrent_path, request.expected_size_bytes)
        {
            let _ = fs::remove_file(&meta_torrent_path);
            return Err(err);
        }
    }

    // Step 2: run the BitTorrent + HTTP WebSeed transfer.
    run_aria2c_process(aria2c_bin, &transfer_args, control, controller_started_p2p).await?;

    // Clean up Step-1 metadata file before promotion.
    if source_kind == TorrentSourceKind::HttpUrl {
        let _ = fs::remove_file(&meta_torrent_path);
    }

    let staged_file = match find_single_staged_regular_file(&staging_dir, &part_name) {
        Ok(path) => path,
        Err(err) => {
            safe_remove_staging_dir(&staging_dir);
            return Err(err);
        }
    };

    let actual_size = fs::symlink_metadata(&staged_file)?.len();
    if let Some(expected_size) = request.expected_size_bytes
        && expected_size > 0
        && actual_size != expected_size
    {
        let _ = fs::remove_file(&staged_file);
        safe_remove_staging_dir(&staging_dir);
        return Err(P2pError::SizeMismatch {
            expected: expected_size,
            actual: actual_size,
        });
    }

    let actual_blake3 =
        hash_file_blake3_controlled(&staged_file, control, controller_started_p2p).await?;
    if !actual_blake3.eq_ignore_ascii_case(&request.expected_blake3) {
        let _ = fs::remove_file(&staged_file);
        safe_remove_staging_dir(&staging_dir);
        return Err(P2pError::IntegrityMismatch {
            expected: request.expected_blake3.to_ascii_lowercase(),
            actual: actual_blake3,
        });
    }

    sync_and_rename(&staged_file, &final_path)?;
    safe_remove_staging_dir(&staging_dir);

    Ok(P2pDownloadResult {
        output_path: final_path.to_string_lossy().into_owned(),
        bytes_downloaded: actual_size,
        used_p2p: true,
        verified_blake3: actual_blake3,
    })
}

async fn run_aria2c_process(
    aria2c_bin: &Path,
    args: &[String],
    control: P2pControl<'_>,
    controller_started_p2p: bool,
) -> Result<(), P2pError> {
    check_control(control, controller_started_p2p)?;

    let mut child = Command::new(aria2c_bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                P2pError::Unavailable(format!(
                    "aria2c binary '{}' not found: {err}",
                    aria2c_bin.display()
                ))
            } else {
                P2pError::Io(err)
            }
        })?;

    let stderr_task = child
        .stderr
        .take()
        .map(|stderr| tokio::spawn(drain_bounded_stderr(stderr, MAX_ARIA2_STDERR_BYTES)));

    let status = loop {
        if let Err(ctrl_err) = check_control(control, controller_started_p2p) {
            terminate_child(&mut child).await;
            if let Some(task) = stderr_task {
                task.abort();
            }
            return Err(ctrl_err);
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        tokio::time::sleep(CHILD_POLL_INTERVAL).await;
    };

    let stderr = match stderr_task {
        Some(task) => task.await.unwrap_or_default(),
        None => String::new(),
    };

    if !status.success() {
        return Err(P2pError::TransferFailed(format!(
            "aria2c exited with {status}: {stderr}"
        )));
    }

    Ok(())
}

fn check_control(control: P2pControl<'_>, controller_started_p2p: bool) -> Result<(), P2pError> {
    if control.is_cancelled() {
        return Err(P2pError::Cancelled);
    }
    if control.is_paused() {
        return Err(P2pError::Paused);
    }
    if controller_started_p2p && control.controller.is_some_and(|c| !c.is_p2p_enabled()) {
        return Err(P2pError::Disabled);
    }
    Ok(())
}

fn prepare_verified_staging_dir(
    dest_dir: &Path,
    subdir: Option<&str>,
    staging_dir: &Path,
) -> Result<(), P2pError> {
    let mut base = PathBuf::new();
    let mut dest_segments: Vec<&OsStr> = Vec::new();

    for comp in dest_dir.components() {
        match comp {
            Component::Prefix(prefix) => base.push(prefix.as_os_str()),
            Component::RootDir => base.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(P2pError::InvalidRequest(format!(
                    "destination directory '{}' must not contain '..'",
                    dest_dir.display()
                )));
            }
            Component::Normal(seg) => dest_segments.push(seg),
        }
    }

    let (start_idx, mut acc) = find_deepest_existing_dest_ancestor(&base, &dest_segments)?;

    for seg in &dest_segments[start_idx..] {
        acc.push(seg);
        create_and_verify_dir_segment(&acc)?;
    }

    if let Some(sub) = subdir {
        for seg in sub.split('/') {
            acc.push(seg);
            create_and_verify_dir_segment(&acc)?;
        }
    }

    let staging_name = staging_dir.file_name().ok_or_else(|| {
        P2pError::InvalidRequest("staging directory path is missing a directory name".to_owned())
    })?;
    acc.push(staging_name);
    create_and_verify_dir_segment(&acc)?;

    Ok(())
}

fn build_dest_prefix(base: &Path, segments: &[&OsStr]) -> PathBuf {
    let mut path = base.to_path_buf();
    for seg in segments {
        path.push(seg);
    }
    path
}

fn find_deepest_existing_dest_ancestor(
    base: &Path,
    dest_segments: &[&OsStr],
) -> Result<(usize, PathBuf), P2pError> {
    for idx in (0..=dest_segments.len()).rev() {
        let candidate = build_dest_prefix(base, &dest_segments[..idx]);
        let probe_path = if candidate.as_os_str().is_empty() {
            Path::new(".")
        } else {
            candidate.as_path()
        };

        match fs::symlink_metadata(probe_path) {
            Ok(meta) => {
                verify_dir_metadata(probe_path, &meta)?;
                let deepest_path = if candidate.as_os_str().is_empty() && dest_segments.is_empty() {
                    PathBuf::from(".")
                } else {
                    candidate
                };
                return Ok((idx, deepest_path));
            }
            Err(err)
                if idx > 0
                    && matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
            Err(err) => return Err(P2pError::Io(err)),
        }
    }

    Err(P2pError::InvalidRequest(
        "unable to resolve destination directory ancestor".to_owned(),
    ))
}

fn create_and_verify_dir_segment(path: &Path) -> Result<(), P2pError> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            if fs::symlink_metadata(path).is_err() {
                return Err(P2pError::Io(err));
            }
        }
    }
    check_existing_dir_not_symlink(path)
}

fn check_existing_dir_not_symlink(path: &Path) -> Result<(), P2pError> {
    let meta = fs::symlink_metadata(path)?;
    verify_dir_metadata(path, &meta)
}

fn verify_dir_metadata(path: &Path, meta: &fs::Metadata) -> Result<(), P2pError> {
    if meta.file_type().is_symlink() {
        return Err(P2pError::InvalidRequest(format!(
            "path '{}' is a symlink (refusing symlinked destination or staging path)",
            path.display()
        )));
    }
    if !meta.is_dir() {
        return Err(P2pError::InvalidRequest(format!(
            "path '{}' exists and is not a directory",
            path.display()
        )));
    }
    Ok(())
}

fn safe_remove_staging_dir(staging_dir: &Path) {
    if let Ok(meta) = fs::symlink_metadata(staging_dir)
        && !meta.file_type().is_symlink()
        && meta.is_dir()
    {
        let _ = fs::remove_dir_all(staging_dir);
    }
}

fn split_dest_path(dest_path: &str) -> Result<(PathBuf, String), P2pError> {
    if dest_path.is_empty() || dest_path.trim().is_empty() || dest_path.contains('\0') {
        return Err(P2pError::InvalidRequest(
            "destination path must be non-empty and free of NUL bytes".to_owned(),
        ));
    }
    if dest_path.ends_with('/') || dest_path.ends_with('\\') {
        return Err(P2pError::InvalidRequest(format!(
            "destination path '{dest_path}' must include a filename"
        )));
    }

    let path = Path::new(dest_path);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(P2pError::InvalidRequest(format!(
            "destination path '{dest_path}' must not contain '..'"
        )));
    }

    let filename = path.file_name().and_then(OsStr::to_str).ok_or_else(|| {
        P2pError::InvalidRequest(format!(
            "destination path '{dest_path}' does not end with a valid UTF-8 filename"
        ))
    })?;
    validate_safe_filename(filename)?;

    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };

    Ok((parent, filename.to_owned()))
}

/// Validates a local or Step-1 fetched `.torrent` file upfront:
/// - Regular non-symlink file, non-empty, `<= MAX_LOCAL_TORRENT_BYTES`
/// - Valid depth-bounded bencoded root dictionary containing an `info` dictionary
/// - Single-file torrent only (rejects `info.files`; requires positive `info.length`)
/// - When `expected_size_bytes` is `Some(n)` with `n > 0`, verifies `info.length == n`
fn validate_single_file_torrent(
    torrent_path: &Path,
    expected_size_bytes: Option<u64>,
) -> Result<u64, P2pError> {
    let meta = fs::symlink_metadata(torrent_path).map_err(|_| {
        P2pError::InvalidRequest(format!(
            ".torrent file '{}' does not exist",
            torrent_path.display()
        ))
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(P2pError::InvalidRequest(format!(
            ".torrent path '{}' is not a regular file",
            torrent_path.display()
        )));
    }
    if meta.len() == 0 {
        return Err(P2pError::InvalidRequest(format!(
            ".torrent file '{}' is empty",
            torrent_path.display()
        )));
    }
    if meta.len() > MAX_LOCAL_TORRENT_BYTES {
        return Err(P2pError::InvalidRequest(format!(
            ".torrent file '{}' exceeds maximum allowed {MAX_LOCAL_TORRENT_BYTES} bytes",
            torrent_path.display()
        )));
    }

    let bytes = fs::read(torrent_path)?;
    let info_length = parse_single_file_torrent_length(&bytes)?;

    if let Some(expected) = expected_size_bytes
        && expected > 0
        && info_length != expected
    {
        return Err(P2pError::SizeMismatch {
            expected,
            actual: info_length,
        });
    }

    Ok(info_length)
}

#[derive(Debug)]
enum BencodeItem<'a> {
    Int(i64),
    Bytes,
    List,
    Dict(Vec<(&'a [u8], BencodeItem<'a>)>),
}

fn parse_single_file_torrent_length(data: &[u8]) -> Result<u64, P2pError> {
    let mut pos = 0usize;
    let root = parse_bencode_item(data, &mut pos, 0)?;
    if pos != data.len() {
        return Err(P2pError::InvalidRequest(
            "invalid .torrent metadata: trailing bytes after bencoded root dictionary".to_owned(),
        ));
    }

    let BencodeItem::Dict(entries) = root else {
        return Err(P2pError::InvalidRequest(
            "invalid .torrent metadata: root element must be a bencoded dictionary".to_owned(),
        ));
    };

    let info = entries
        .iter()
        .find(|(k, _)| *k == b"info")
        .map(|(_, v)| v)
        .ok_or_else(|| {
            P2pError::InvalidRequest(
                "invalid .torrent metadata: missing 'info' dictionary".to_owned(),
            )
        })?;

    let BencodeItem::Dict(info_entries) = info else {
        return Err(P2pError::InvalidRequest(
            "invalid .torrent metadata: 'info' must be a bencoded dictionary".to_owned(),
        ));
    };

    if info_entries.iter().any(|(k, _)| *k == b"files") {
        return Err(P2pError::InvalidRequest(
            "multi-file .torrent archives are not supported; expected a single-file torrent"
                .to_owned(),
        ));
    }

    let length_val = info_entries
        .iter()
        .find(|(k, _)| *k == b"length")
        .map(|(_, v)| v)
        .ok_or_else(|| {
            P2pError::InvalidRequest(
                "invalid single-file .torrent metadata: missing 'info.length'".to_owned(),
            )
        })?;

    match length_val {
        BencodeItem::Int(n) if *n > 0 => Ok(*n as u64),
        _ => Err(P2pError::InvalidRequest(
            "invalid single-file .torrent metadata: 'info.length' must be a positive integer"
                .to_owned(),
        )),
    }
}

fn parse_bencode_item<'a>(
    data: &'a [u8],
    pos: &mut usize,
    depth: usize,
) -> Result<BencodeItem<'a>, P2pError> {
    if depth > MAX_BENCODE_DEPTH {
        return Err(P2pError::InvalidRequest(format!(
            "invalid .torrent metadata: bencode nesting depth exceeded limit ({MAX_BENCODE_DEPTH})"
        )));
    }
    let &first = data.get(*pos).ok_or_else(|| {
        P2pError::InvalidRequest("invalid .torrent metadata: unexpected EOF".to_owned())
    })?;

    match first {
        b'i' => {
            *pos += 1;
            let end_rel = data[*pos..]
                .iter()
                .position(|&b| b == b'e')
                .ok_or_else(|| {
                    P2pError::InvalidRequest(
                        "invalid .torrent metadata: unterminated bencoded integer".to_owned(),
                    )
                })?;
            let raw = &data[*pos..*pos + end_rel];
            *pos += end_rel + 1;
            let s = std::str::from_utf8(raw).map_err(|_| {
                P2pError::InvalidRequest(
                    "invalid .torrent metadata: non-UTF-8 bencoded integer".to_owned(),
                )
            })?;
            let val = s.parse::<i64>().map_err(|_| {
                P2pError::InvalidRequest(format!(
                    "invalid .torrent metadata: malformed bencoded integer '{s}'"
                ))
            })?;
            Ok(BencodeItem::Int(val))
        }
        b'l' => {
            *pos += 1;
            loop {
                let &b = data.get(*pos).ok_or_else(|| {
                    P2pError::InvalidRequest(
                        "invalid .torrent metadata: unterminated bencoded list".to_owned(),
                    )
                })?;
                if b == b'e' {
                    *pos += 1;
                    return Ok(BencodeItem::List);
                }
                let _ = parse_bencode_item(data, pos, depth + 1)?;
            }
        }
        b'd' => {
            *pos += 1;
            let mut entries = Vec::new();
            loop {
                let &b = data.get(*pos).ok_or_else(|| {
                    P2pError::InvalidRequest(
                        "invalid .torrent metadata: unterminated bencoded dict".to_owned(),
                    )
                })?;
                if b == b'e' {
                    *pos += 1;
                    return Ok(BencodeItem::Dict(entries));
                }
                let key = parse_bencode_bytes(data, pos)?;
                let val = parse_bencode_item(data, pos, depth + 1)?;
                entries.push((key, val));
            }
        }
        b'0'..=b'9' => {
            let _ = parse_bencode_bytes(data, pos)?;
            Ok(BencodeItem::Bytes)
        }
        other => Err(P2pError::InvalidRequest(format!(
            "invalid .torrent metadata: unexpected bencode token 0x{other:02X}"
        ))),
    }
}

fn parse_bencode_bytes<'a>(data: &'a [u8], pos: &mut usize) -> Result<&'a [u8], P2pError> {
    let colon_rel = data[*pos..]
        .iter()
        .position(|&b| b == b':')
        .ok_or_else(|| {
            P2pError::InvalidRequest(
                "invalid .torrent metadata: unterminated bencoded byte string length".to_owned(),
            )
        })?;
    let len_raw = &data[*pos..*pos + colon_rel];
    let len_str = std::str::from_utf8(len_raw).map_err(|_| {
        P2pError::InvalidRequest(
            "invalid .torrent metadata: non-UTF-8 byte string length".to_owned(),
        )
    })?;
    let len = len_str.parse::<usize>().map_err(|_| {
        P2pError::InvalidRequest(format!(
            "invalid .torrent metadata: malformed byte string length '{len_str}'"
        ))
    })?;
    let start = *pos + colon_rel + 1;
    let end = start.checked_add(len).ok_or_else(|| {
        P2pError::InvalidRequest(
            "invalid .torrent metadata: byte string length overflow".to_owned(),
        )
    })?;
    if end > data.len() {
        return Err(P2pError::InvalidRequest(
            "invalid .torrent metadata: byte string exceeds buffer".to_owned(),
        ));
    }
    *pos = end;
    Ok(&data[start..end])
}

async fn terminate_child(child: &mut tokio::process::Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

async fn drain_bounded_stderr(mut stderr: tokio::process::ChildStderr, max_bytes: u64) -> String {
    let mut buf = Vec::new();
    {
        let mut limited = (&mut stderr).take(max_bytes);
        let _ = limited.read_to_end(&mut buf).await;
    }
    let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
    String::from_utf8_lossy(&buf).trim().to_owned()
}

/// Finds the single regular downloaded file inside an isolated `aria2c` staging directory,
/// rejecting symlinks, subdirectories, non-regular entries, or multi-file trees.
///
/// Skips ONLY the exact `<part_name>.aria2` control file and `.pergamon-meta.torrent`
/// (if still present), never arbitrary `*.aria2` files.
fn find_single_staged_regular_file(
    staging_dir: &Path,
    expected_part_name: &str,
) -> Result<PathBuf, P2pError> {
    let expected_aria2_ctrl = format!("{expected_part_name}.aria2");
    let mut found: Option<PathBuf> = None;

    for entry in fs::read_dir(staging_dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(P2pError::TransferFailed(format!(
                "aria2c staging directory contained symlink '{}'",
                path.display()
            )));
        }
        if meta.is_dir() {
            return Err(P2pError::TransferFailed(format!(
                "aria2c produced multi-file directory '{}' instead of a single file",
                path.display()
            )));
        }
        if !meta.is_file() {
            return Err(P2pError::TransferFailed(format!(
                "aria2c produced non-regular filesystem entry '{}'",
                path.display()
            )));
        }
        if let Some(name) = path.file_name().and_then(OsStr::to_str)
            && (name == expected_aria2_ctrl || name == META_TORRENT_FILENAME)
        {
            continue;
        }
        if found.is_some() {
            return Err(P2pError::TransferFailed(
                "aria2c produced multiple files in staging directory".to_owned(),
            ));
        }
        found = Some(path);
    }

    found.ok_or_else(|| {
        P2pError::TransferFailed(
            "aria2c completed without writing any file in staging directory".to_owned(),
        )
    })
}

/// Asynchronously computes the streaming 64 KiB BLAKE3 digest of `path` without blocking
/// a Tokio worker thread, checking cooperative pause/cancel/toggle hooks on every chunk.
async fn hash_file_blake3_controlled(
    path: &Path,
    control: P2pControl<'_>,
    controller_started_p2p: bool,
) -> Result<String, P2pError> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; IO_CHUNK_BYTES];
    loop {
        check_control(control, controller_started_p2p)?;
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn sync_and_rename(staged_path: &Path, final_path: &Path) -> Result<(), P2pError> {
    let staged_meta = fs::symlink_metadata(staged_path)?;
    if staged_meta.file_type().is_symlink() || !staged_meta.file_type().is_file() {
        return Err(P2pError::TransferFailed(format!(
            "staged path '{}' is not a regular non-symlink file",
            staged_path.display()
        )));
    }

    let existing_dest_meta = match fs::symlink_metadata(final_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(P2pError::TransferFailed(format!(
                    "refusing to overwrite symlink destination '{}'",
                    final_path.display()
                )));
            }
            if meta.is_dir() {
                return Err(P2pError::TransferFailed(format!(
                    "refusing to overwrite directory destination '{}'",
                    final_path.display()
                )));
            }
            if !meta.file_type().is_file() {
                return Err(P2pError::TransferFailed(format!(
                    "refusing to overwrite non-regular destination '{}'",
                    final_path.display()
                )));
            }
            Some(meta)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(P2pError::Io(err)),
    };

    // Open with read+write so FlushFileBuffers / sync_all succeeds on Windows without
    // ERROR_ACCESS_DENIED.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(staged_path)?;
    file.sync_all()?;
    drop(file);

    #[cfg(windows)]
    {
        if let Err(first_err) = fs::rename(staged_path, final_path) {
            if let Some(dest_meta) = existing_dest_meta {
                let mut perms = dest_meta.permissions();
                if perms.readonly() {
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(final_path, perms);
                }
                fs::remove_file(final_path)?;
                fs::rename(staged_path, final_path)?;
            } else {
                return Err(P2pError::Io(first_err));
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = existing_dest_meta;
        fs::rename(staged_path, final_path)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(prefix: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "pergamon-imager-p2p-{prefix}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self { path: dir }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn blake3_hex(bytes: &[u8]) -> String {
        blake3::hash(bytes).to_hex().to_string()
    }

    fn write_valid_single_file_torrent(path: &Path, file_name: &str, length: u64) {
        let mut info = std::collections::BTreeMap::new();
        info.insert(
            b"length".to_vec(),
            pergamon_core::publish::BencodeValue::Int(length as i64),
        );
        info.insert(
            b"name".to_vec(),
            pergamon_core::publish::BencodeValue::Bytes(file_name.as_bytes().to_vec()),
        );
        info.insert(
            b"piece length".to_vec(),
            pergamon_core::publish::BencodeValue::Int(16384),
        );
        info.insert(
            b"pieces".to_vec(),
            pergamon_core::publish::BencodeValue::Bytes(vec![0u8; 20]),
        );
        let mut root = std::collections::BTreeMap::new();
        root.insert(
            b"info".to_vec(),
            pergamon_core::publish::BencodeValue::Dict(info),
        );
        let bytes = pergamon_core::publish::bencode_encode(
            &pergamon_core::publish::BencodeValue::Dict(root),
        );
        fs::write(path, bytes).expect("write test torrent");
    }

    #[cfg(unix)]
    fn write_executable_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, body).expect("write mock script");
        let mut perms = fs::metadata(path).expect("stat mock script").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).expect("chmod +x mock script");
    }

    #[tokio::test]
    async fn disabled_returns_immediately_with_zero_subprocess_or_fs_activity() {
        let tmp = TestTempDir::new("disabled");
        let sentinel = tmp.path().join("subprocess-ran.txt");
        let fake_bin = tmp.path().join("mock-aria2c");
        #[cfg(unix)]
        write_executable_script(
            &fake_bin,
            &format!("#!/bin/sh\necho ran > '{}'\nexit 0\n", sentinel.display()),
        );

        let opts = P2pOptions::default();
        assert!(!opts.enabled);

        let expected = blake3_hex(b"never-downloaded");
        let dest_path = tmp.path().join("packs").join("core.perg");
        let err = download_with_p2p(
            "https://mirrors.example.org/core.perg.torrent",
            &dest_path.to_string_lossy(),
            &expected,
            &opts,
        )
        .await
        .expect_err("disabled P2P must return Err(P2pError::Disabled)");
        assert!(matches!(err, P2pError::Disabled));

        let req = P2pTransferRequest {
            torrent_source: "https://mirrors.example.org/core.perg.torrent".to_owned(),
            webseed_urls: vec!["https://cdn.example.org/core.perg".to_owned()],
            dest_dir: tmp.path().to_path_buf(),
            subdir: Some("packs".to_owned()),
            output_filename: "core.perg".to_owned(),
            expected_blake3: expected,
            expected_size_bytes: Some(16),
        };
        let err = run_p2p_transfer_with_binary(&fake_bin, &req, &opts, P2pControl::default())
            .await
            .expect_err("disabled P2P must never spawn mock aria2c");
        assert!(matches!(err, P2pError::Disabled));
        assert!(
            !sentinel.exists(),
            "subprocess must never execute when options.enabled == false"
        );
        assert!(
            !staging_dir_for(&dest_path).exists(),
            "staging directory must not be created when options.enabled == false"
        );
    }

    #[cfg(unix)]
    #[test]
    fn detect_aria2c_respects_priority_order() {
        let tmp = TestTempDir::new("detect");
        let override_bin = tmp.path().join("override-aria2c");
        let exe_dir = tmp.path().join("exe-dir");
        let path_dir = tmp.path().join("path-dir");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&path_dir).unwrap();

        let sibling_bin = exe_dir.join("aria2c");
        let path_bin = path_dir.join("aria2c");
        write_executable_script(&override_bin, "#!/bin/sh\nexit 0\n");
        write_executable_script(&sibling_bin, "#!/bin/sh\nexit 0\n");
        write_executable_script(&path_bin, "#!/bin/sh\nexit 0\n");

        // 1. Env override wins over sibling and PATH.
        let found = detect_aria2c_with(
            Some(override_bin.as_os_str()),
            Some(&exe_dir),
            Some(path_dir.as_os_str()),
        );
        assert_eq!(found, Some(override_bin));

        // Explicit invalid env override returns None rather than silently falling through.
        let missing = tmp.path().join("does-not-exist");
        let found = detect_aria2c_with(
            Some(missing.as_os_str()),
            Some(&exe_dir),
            Some(path_dir.as_os_str()),
        );
        assert_eq!(found, None);

        // 2. Sibling sidecar wins over PATH.
        let found = detect_aria2c_with(None, Some(&exe_dir), Some(path_dir.as_os_str()));
        assert_eq!(found, Some(sibling_bin));

        // 3. Falls back to PATH when sibling is absent.
        let empty_dir = tmp.path().join("empty-exe");
        fs::create_dir_all(&empty_dir).unwrap();
        let found = detect_aria2c_with(None, Some(&empty_dir), Some(path_dir.as_os_str()));
        assert_eq!(found, Some(path_bin));

        // 4. Returns None when unavailable everywhere.
        let found = detect_aria2c_with(None, Some(&empty_dir), Some(empty_dir.as_os_str()));
        assert_eq!(found, None);
    }

    #[test]
    fn build_aria2c_args_produces_exact_safe_flags_for_torrent_http_and_magnet() {
        let staging = Path::new("/mnt/pergamon/packs/.pergamon-p2p-wiki-en.perg.part");

        // 1. Step-1 metadata fetch args for http(s):// .torrent URL.
        let meta_args = build_aria2c_meta_fetch_args(
            "https://releases.pergamon.org/packs/wiki-en.perg.torrent",
            staging,
        )
        .expect("build meta fetch args");
        assert_eq!(
            meta_args,
            vec![
                "--no-conf=true",
                "--follow-torrent=false",
                "--auto-save-interval=0",
                "--allow-overwrite=true",
                "--auto-file-renaming=false",
                "--file-allocation=none",
                "--dir=/mnt/pergamon/packs/.pergamon-p2p-wiki-en.perg.part",
                "--out=.pergamon-meta.torrent",
                "--",
                "https://releases.pergamon.org/packs/wiki-en.perg.torrent",
            ]
        );

        // 2. Step-2 transfer args for http(s):// .torrent URL (uses --torrent-file=<meta> and --index-out=1=...).
        let req_http = P2pTransferRequest {
            torrent_source: "https://releases.pergamon.org/packs/wiki-en.perg.torrent".to_owned(),
            webseed_urls: vec![
                "https://r2.pergamon.org/packs/wiki-en.perg".to_owned(),
                "https://hf.co/pergamon/packs/wiki-en.perg".to_owned(),
            ],
            dest_dir: PathBuf::from("/mnt/pergamon"),
            subdir: Some("packs".to_owned()),
            output_filename: "wiki-en.perg".to_owned(),
            expected_blake3: blake3_hex(b"wiki"),
            expected_size_bytes: Some(4),
        };
        let opts = P2pOptions {
            enabled: true,
            max_connections: 32,
            webseed_urls: vec![
                "https://hf.co/pergamon/packs/wiki-en.perg".to_owned(), // duplicate, deduplicated
                "https://archive.org/download/pergamon/wiki-en.perg".to_owned(),
            ],
        };
        let args_http = build_aria2c_args(&req_http, &opts, staging).expect("build http bt args");
        assert_eq!(
            args_http,
            vec![
                "--no-conf=true",
                "--bt-save-metadata=false",
                "--auto-save-interval=10",
                "--check-integrity=true",
                "--seed-time=0",
                "--max-overall-upload-limit=1K",
                "--max-connection-per-server=16",
                "--split=16",
                "--bt-max-peers=32",
                "--continue=true",
                "--allow-overwrite=true",
                "--auto-file-renaming=false",
                "--file-allocation=none",
                "--summary-interval=1",
                "--dir=/mnt/pergamon/packs/.pergamon-p2p-wiki-en.perg.part",
                "--torrent-file=/mnt/pergamon/packs/.pergamon-p2p-wiki-en.perg.part/.pergamon-meta.torrent",
                "--index-out=1=wiki-en.perg.part",
                "--",
                "https://r2.pergamon.org/packs/wiki-en.perg",
                "https://hf.co/pergamon/packs/wiki-en.perg",
                "https://archive.org/download/pergamon/wiki-en.perg",
            ]
        );

        // 3. Local .torrent file args.
        let req_local = P2pTransferRequest {
            torrent_source: "/tmp/wiki-en.perg.torrent".to_owned(),
            webseed_urls: vec!["https://r2.pergamon.org/packs/wiki-en.perg".to_owned()],
            dest_dir: PathBuf::from("/mnt/pergamon"),
            subdir: Some("packs".to_owned()),
            output_filename: "wiki-en.perg".to_owned(),
            expected_blake3: blake3_hex(b"wiki"),
            expected_size_bytes: Some(4),
        };
        let opts_no_extra = P2pOptions {
            enabled: true,
            max_connections: 16,
            webseed_urls: Vec::new(),
        };
        let args_local =
            build_aria2c_args(&req_local, &opts_no_extra, staging).expect("build local bt args");
        assert!(args_local.contains(&"--torrent-file=/tmp/wiki-en.perg.torrent".to_owned()));
        assert!(args_local.contains(&"--index-out=1=wiki-en.perg.part".to_owned()));
        assert!(!args_local.iter().any(|a| a.starts_with("--out=")));
        assert!(
            !args_local
                .iter()
                .any(|a| a.starts_with("--follow-torrent="))
        );

        // 4. Magnet URI: rejects external webseed_urls; omits --out when webseed_urls is empty.
        let req_magnet_with_ws = P2pTransferRequest {
            torrent_source: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
                .to_owned(),
            webseed_urls: vec!["https://r2.pergamon.org/packs/wiki-en.perg".to_owned()],
            dest_dir: PathBuf::from("/mnt/pergamon"),
            subdir: Some("packs".to_owned()),
            output_filename: "wiki-en.perg".to_owned(),
            expected_blake3: blake3_hex(b"wiki"),
            expected_size_bytes: None,
        };
        assert!(matches!(
            build_aria2c_args(&req_magnet_with_ws, &opts_no_extra, staging),
            Err(P2pError::InvalidRequest(_))
        ));

        let req_magnet_ok = P2pTransferRequest {
            webseed_urls: Vec::new(),
            ..req_magnet_with_ws
        };
        let args_magnet =
            build_aria2c_args(&req_magnet_ok, &opts_no_extra, staging).expect("build magnet args");
        assert!(!args_magnet.iter().any(|a| a.starts_with("--out=")));
        assert!(!args_magnet.iter().any(|a| a.starts_with("--index-out=")));
        assert_eq!(
            args_magnet.last().map(String::as_str),
            Some("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567")
        );
    }

    #[test]
    fn build_aria2c_args_rejects_flag_injection_and_bad_schemes() {
        let valid_hash = blake3_hex(b"sample");
        let opts = P2pOptions {
            enabled: true,
            max_connections: 8,
            webseed_urls: Vec::new(),
        };
        let staging = Path::new("/mnt/pergamon/packs/.pergamon-p2p-core.perg.part");

        // Reject staging_dir starting with '-'.
        let req_ok = P2pTransferRequest {
            torrent_source: "https://releases.pergamon.org/core.perg.torrent".to_owned(),
            webseed_urls: Vec::new(),
            dest_dir: PathBuf::from("/mnt/pergamon"),
            subdir: Some("packs".to_owned()),
            output_filename: "core.perg".to_owned(),
            expected_blake3: valid_hash.clone(),
            expected_size_bytes: None,
        };
        assert!(matches!(
            build_aria2c_args(&req_ok, &opts, Path::new("-evil-staging")),
            Err(P2pError::InvalidRequest(_))
        ));

        for bad_torrent in [
            "--on-download-complete=/bin/sh",
            "-d/tmp",
            "ftp://example.org/core.torrent",
            "magnet:?",
            "../escape.torrent",
            "https://example.org/core.torrent --evil",
            "",
        ] {
            let req = P2pTransferRequest {
                torrent_source: bad_torrent.to_owned(),
                webseed_urls: Vec::new(),
                dest_dir: PathBuf::from("/mnt/pergamon"),
                subdir: Some("packs".to_owned()),
                output_filename: "core.perg".to_owned(),
                expected_blake3: valid_hash.clone(),
                expected_size_bytes: None,
            };
            assert!(
                matches!(
                    build_aria2c_args(&req, &opts, staging),
                    Err(P2pError::InvalidRequest(_))
                ),
                "expected torrent '{bad_torrent}' to be rejected"
            );
        }

        for bad_webseed in [
            "--allow-overwrite=false",
            "file:///etc/passwd",
            "ftp://mirror.example.org/core.perg",
            "https://user:pass@mirror.example.org/core.perg",
            "https://mirror.example.org/core.perg\n--evil",
        ] {
            let req = P2pTransferRequest {
                torrent_source: "https://releases.pergamon.org/core.perg.torrent".to_owned(),
                webseed_urls: vec![bad_webseed.to_owned()],
                dest_dir: PathBuf::from("/mnt/pergamon"),
                subdir: Some("packs".to_owned()),
                output_filename: "core.perg".to_owned(),
                expected_blake3: valid_hash.clone(),
                expected_size_bytes: None,
            };
            assert!(
                matches!(
                    build_aria2c_args(&req, &opts, staging),
                    Err(P2pError::InvalidRequest(_))
                ),
                "expected webseed '{bad_webseed}' to be rejected"
            );
        }
    }

    #[test]
    fn rejects_path_traversal_exfat_illegal_and_windows_reserved_names() {
        for bad_filename in [
            "",
            "   ",
            ".",
            "..",
            "../evil.perg",
            "packs/evil.perg",
            "packs\\evil.perg",
            "evil\0.perg",
            "C:evil.perg",
            "foo..bar.perg",
            "bad\nname.perg",
            "-leading-dash.perg",
            "bad<char.perg",
            "bad>char.perg",
            "bad\"quote.perg",
            "bad|pipe.perg",
            "bad?q.perg",
            "bad*star.perg",
            "trailing-space.perg ",
            "trailing-dot.perg.",
            "CON",
            "prn.perg",
            "AUX.perg",
            "nul",
            "COM1.perg",
            "lpt9.perg",
        ] {
            assert!(
                matches!(
                    validate_safe_filename(bad_filename),
                    Err(P2pError::InvalidRequest(_))
                ),
                "expected filename '{bad_filename}' to be rejected"
            );
        }
        assert!(validate_safe_filename("en-wiki-core.perg").is_ok());

        for bad_subdir in [
            "",
            "   ",
            "..",
            "../packs",
            "packs/../models",
            "/packs",
            "packs/",
            "packs\\models",
            "packs\0models",
            "C:packs",
            "packs/./models",
            "-packs",
            "packs/COM1",
            "packs/bad*dir",
            "packs/trailing.",
            "packs/trailing ",
        ] {
            assert!(
                matches!(
                    validate_safe_subdir(bad_subdir),
                    Err(P2pError::InvalidRequest(_))
                ),
                "expected subdir '{bad_subdir}' to be rejected"
            );
        }
        assert!(validate_safe_subdir("packs").is_ok());
        assert!(validate_safe_subdir("packs/wiki.media").is_ok());

        assert!(matches!(
            split_dest_path("/mnt/pergamon/packs/../escape.perg"),
            Err(P2pError::InvalidRequest(_))
        ));
        assert!(matches!(
            split_dest_path("/mnt/pergamon/packs/"),
            Err(P2pError::InvalidRequest(_))
        ));
    }

    #[test]
    fn upfront_bencode_validation_rejects_multifile_depth_and_size_mismatch() {
        let tmp = TestTempDir::new("bencode");

        // Multi-file torrent (contains info.files).
        let multifile_path = tmp.path().join("multi.torrent");
        fs::write(
            &multifile_path,
            b"d4:infod5:filesld6:lengthi10e4:pathl1:aeeee4:name3:diree",
        )
        .unwrap();
        assert!(matches!(
            validate_single_file_torrent(&multifile_path, None),
            Err(P2pError::InvalidRequest(_))
        ));

        // Missing info.length.
        let missing_len_path = tmp.path().join("nolength.torrent");
        fs::write(&missing_len_path, b"d4:infod4:name4:testee").unwrap();
        assert!(matches!(
            validate_single_file_torrent(&missing_len_path, None),
            Err(P2pError::InvalidRequest(_))
        ));

        // Excessive nesting depth (> MAX_BENCODE_DEPTH).
        let deep_path = tmp.path().join("deep.torrent");
        let mut deep = vec![b'l'; MAX_BENCODE_DEPTH + 4];
        deep.extend(std::iter::repeat_n(b'e', MAX_BENCODE_DEPTH + 4));
        fs::write(&deep_path, &deep).unwrap();
        assert!(matches!(
            validate_single_file_torrent(&deep_path, None),
            Err(P2pError::InvalidRequest(_))
        ));

        // Valid single-file torrent, but expected_size_bytes disagrees with info.length.
        let single_path = tmp.path().join("single.torrent");
        write_valid_single_file_torrent(&single_path, "pack.perg", 4096);
        assert_eq!(
            validate_single_file_torrent(&single_path, Some(4096)).unwrap(),
            4096
        );
        assert!(matches!(
            validate_single_file_torrent(&single_path, Some(8192)),
            Err(P2pError::SizeMismatch {
                expected: 8192,
                actual: 4096
            })
        ));
    }

    #[test]
    fn find_single_staged_file_skips_only_exact_aria2_control_and_meta() {
        let tmp = TestTempDir::new("staged-scan");
        let part_name = "pack.perg.part";
        fs::write(tmp.path().join(part_name), b"payload").unwrap();
        fs::write(tmp.path().join(format!("{part_name}.aria2")), b"ctrl").unwrap();
        fs::write(tmp.path().join(META_TORRENT_FILENAME), b"meta").unwrap();

        let found = find_single_staged_regular_file(tmp.path(), part_name).unwrap();
        assert_eq!(found, tmp.path().join(part_name));

        // An unrelated *.aria2 file must NOT be silently skipped.
        fs::write(tmp.path().join("rogue.aria2"), b"extra").unwrap();
        assert!(matches!(
            find_single_staged_regular_file(tmp.path(), part_name),
            Err(P2pError::TransferFailed(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_symlinked_subdir_staging_and_destination() {
        use std::os::unix::fs::symlink;

        let tmp = TestTempDir::new("symlinks");
        let real_dir = tmp.path().join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let linked_subdir = tmp.path().join("packs");
        symlink(&real_dir, &linked_subdir).unwrap();

        let torrent_path = tmp.path().join("core.perg.torrent");
        write_valid_single_file_torrent(&torrent_path, "core.perg", 16);

        let fake_bin = tmp.path().join("mock-aria2c");
        write_executable_script(&fake_bin, "#!/bin/sh\nexit 0\n");

        let req = P2pTransferRequest {
            torrent_source: torrent_path.to_string_lossy().into_owned(),
            webseed_urls: Vec::new(),
            dest_dir: tmp.path().to_path_buf(),
            subdir: Some("packs".to_owned()),
            output_filename: "core.perg".to_owned(),
            expected_blake3: blake3_hex(b"0123456789abcdef"),
            expected_size_bytes: Some(16),
        };
        let opts = P2pOptions {
            enabled: true,
            ..P2pOptions::default()
        };

        let err = run_p2p_transfer_with_binary(&fake_bin, &req, &opts, P2pControl::default())
            .await
            .expect_err("symlinked subdir must be rejected");
        assert!(matches!(err, P2pError::InvalidRequest(_)));

        // sync_and_rename must refuse a symlink destination.
        let staged = tmp.path().join("staged.part");
        let target = tmp.path().join("target.bin");
        let link_dest = tmp.path().join("dest-link.perg");
        fs::write(&staged, b"abc").unwrap();
        fs::write(&target, b"orig").unwrap();
        symlink(&target, &link_dest).unwrap();
        assert!(matches!(
            sync_and_rename(&staged, &link_dest),
            Err(P2pError::TransferFailed(_))
        ));
        assert_eq!(fs::read(&target).unwrap(), b"orig");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn allows_symlinked_ancestor_above_dest_dir_while_rejecting_symlink_targets_and_parent_dir()
     {
        use std::os::unix::fs::symlink;

        let tmp = TestTempDir::new("symlink-ancestor");
        let payload = b"0123456789abcdef";
        let expected_hash = blake3_hex(payload);
        let source_payload = tmp.path().join("source.bin");
        fs::write(&source_payload, payload).unwrap();

        let torrent_path = tmp.path().join("core.perg.torrent");
        write_valid_single_file_torrent(&torrent_path, "core.perg", payload.len() as u64);

        let mock_aria2c = tmp.path().join("mock-aria2c");
        write_executable_script(
            &mock_aria2c,
            &format!(
                r#"#!/bin/sh
set -eu
dir=""
out=""
for arg in "$@"; do
  case "$arg" in
    --dir=*) dir="${{arg#--dir=}}" ;;
    --index-out=1=*) out="${{arg#--index-out=1=}}" ;;
  esac
done
cp '{}' "$dir/$out"
exit 0
"#,
                source_payload.display()
            ),
        );

        let opts = P2pOptions {
            enabled: true,
            ..P2pOptions::default()
        };

        // 1a. Symlinked ancestor ABOVE an existing dest_dir (simulating macOS `/var -> private/var`
        //     where the USB mount or temp directory already exists) must succeed.
        let private_var = tmp.path().join("private").join("var");
        let real_mount = private_var.join("folders").join("usb-mount");
        fs::create_dir_all(&real_mount).unwrap();
        let var_symlink = tmp.path().join("var");
        symlink(&private_var, &var_symlink).unwrap();

        let existing_mount_via_var = var_symlink.join("folders").join("usb-mount");
        let req_existing_mount = P2pTransferRequest {
            torrent_source: torrent_path.to_string_lossy().into_owned(),
            webseed_urls: Vec::new(),
            dest_dir: existing_mount_via_var.clone(),
            subdir: Some("packs".to_owned()),
            output_filename: "core.perg".to_owned(),
            expected_blake3: expected_hash.clone(),
            expected_size_bytes: Some(payload.len() as u64),
        };
        let res_existing = run_p2p_transfer_with_binary(
            &mock_aria2c,
            &req_existing_mount,
            &opts,
            P2pControl::default(),
        )
        .await
        .expect("existing dest_dir under symlinked OS ancestor must succeed");
        let promoted_existing = existing_mount_via_var.join("packs").join("core.perg");
        assert_eq!(
            res_existing.output_path,
            promoted_existing.to_string_lossy()
        );
        assert_eq!(fs::read(&promoted_existing).unwrap(), payload);
        assert!(!staging_dir_for(&promoted_existing).exists());

        // 1b. Symlinked ancestor ABOVE dest_dir's deepest existing directory with missing tail
        //     segments created one segment at a time must also succeed.
        let dest_via_symlink_ancestor = existing_mount_via_var.join("missing-tail");
        let req_ancestor_ok = P2pTransferRequest {
            torrent_source: torrent_path.to_string_lossy().into_owned(),
            webseed_urls: Vec::new(),
            dest_dir: dest_via_symlink_ancestor.clone(),
            subdir: Some("packs/nested".to_owned()),
            output_filename: "core.perg".to_owned(),
            expected_blake3: expected_hash.clone(),
            expected_size_bytes: Some(payload.len() as u64),
        };
        let res = run_p2p_transfer_with_binary(
            &mock_aria2c,
            &req_ancestor_ok,
            &opts,
            P2pControl::default(),
        )
        .await
        .expect("symlinked ancestor above dest_dir must succeed");
        let promoted = dest_via_symlink_ancestor
            .join("packs")
            .join("nested")
            .join("core.perg");
        assert_eq!(res.output_path, promoted.to_string_lossy());
        assert_eq!(fs::read(&promoted).unwrap(), payload);
        assert!(!staging_dir_for(&promoted).exists());

        // 2. Symlink AT dest_dir itself (including with a trailing slash) must be rejected.
        let symlink_target = tmp.path().join("symlink-target");
        fs::create_dir_all(&symlink_target).unwrap();
        let symlink_dest = tmp.path().join("symlink-dest");
        symlink(&symlink_target, &symlink_dest).unwrap();

        for bad_dest in [
            symlink_dest.clone(),
            PathBuf::from(format!("{}/", symlink_dest.display())),
        ] {
            let req_bad_dest = P2pTransferRequest {
                dest_dir: bad_dest,
                subdir: Some("packs".to_owned()),
                ..req_ancestor_ok.clone()
            };
            let err = run_p2p_transfer_with_binary(
                &mock_aria2c,
                &req_bad_dest,
                &opts,
                P2pControl::default(),
            )
            .await
            .expect_err("symlink at dest_dir must be rejected");
            assert!(matches!(err, P2pError::InvalidRequest(_)));
        }

        // 3. Symlink AT subdir must be rejected.
        let clean_dest_sub = tmp.path().join("clean-dest-sub");
        fs::create_dir_all(&clean_dest_sub).unwrap();
        symlink(&symlink_target, clean_dest_sub.join("packs")).unwrap();
        let req_bad_subdir = P2pTransferRequest {
            dest_dir: clean_dest_sub,
            subdir: Some("packs".to_owned()),
            ..req_ancestor_ok.clone()
        };
        let err = run_p2p_transfer_with_binary(
            &mock_aria2c,
            &req_bad_subdir,
            &opts,
            P2pControl::default(),
        )
        .await
        .expect_err("symlink at subdir must be rejected");
        assert!(matches!(err, P2pError::InvalidRequest(_)));

        // 4. Symlink AT staging_dir must be rejected.
        let clean_dest_staging = tmp.path().join("clean-dest-staging");
        let clean_packs = clean_dest_staging.join("packs");
        fs::create_dir_all(&clean_packs).unwrap();
        let staged_symlink = staging_dir_for(&clean_packs.join("core.perg"));
        symlink(&symlink_target, &staged_symlink).unwrap();
        let req_bad_staging = P2pTransferRequest {
            dest_dir: clean_dest_staging,
            subdir: Some("packs".to_owned()),
            ..req_ancestor_ok.clone()
        };
        let err = run_p2p_transfer_with_binary(
            &mock_aria2c,
            &req_bad_staging,
            &opts,
            P2pControl::default(),
        )
        .await
        .expect_err("symlink at staging_dir must be rejected");
        assert!(matches!(err, P2pError::InvalidRequest(_)));

        // 5. `..` (Component::ParentDir) in dest_dir must be rejected.
        let req_parent_dir = P2pTransferRequest {
            dest_dir: real_mount.join("..").join("usb-mount"),
            subdir: Some("packs".to_owned()),
            ..req_ancestor_ok
        };
        let err = run_p2p_transfer_with_binary(
            &mock_aria2c,
            &req_parent_dir,
            &opts,
            P2pControl::default(),
        )
        .await
        .expect_err("ParentDir ('..') in dest_dir must be rejected");
        assert!(matches!(err, P2pError::InvalidRequest(_)));
    }

    #[tokio::test]
    async fn missing_aria2c_returns_unavailable_for_https_fallback() {
        let tmp = TestTempDir::new("unavailable");
        let missing_bin = tmp.path().join("nonexistent-aria2c");
        let req = P2pTransferRequest {
            torrent_source: "https://releases.pergamon.org/core.perg.torrent".to_owned(),
            webseed_urls: vec!["https://cdn.pergamon.org/core.perg".to_owned()],
            dest_dir: tmp.path().to_path_buf(),
            subdir: Some("packs".to_owned()),
            output_filename: "core.perg".to_owned(),
            expected_blake3: blake3_hex(b"core"),
            expected_size_bytes: None,
        };
        let opts = P2pOptions {
            enabled: true,
            ..P2pOptions::default()
        };

        let err = run_p2p_transfer_with_binary(&missing_bin, &req, &opts, P2pControl::default())
            .await
            .expect_err("missing aria2c should return Unavailable");
        assert!(matches!(err, P2pError::Unavailable(_)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn end_to_end_mock_aria2c_verifies_blake3_and_promotes_atomically() {
        let tmp = TestTempDir::new("e2e-ok");
        // > 64 KiB payload to exercise multi-chunk async streaming BLAKE3 verification.
        let mut payload = Vec::with_capacity(IO_CHUNK_BYTES * 2 + 1234);
        for i in 0..(IO_CHUNK_BYTES * 2 + 1234) {
            payload.push((i % 251) as u8);
        }
        let expected_hash = blake3_hex(&payload);
        let source_payload = tmp.path().join("source.bin");
        fs::write(&source_payload, &payload).unwrap();

        let torrent_path = tmp.path().join("medical.perg.torrent");
        write_valid_single_file_torrent(&torrent_path, "medical.perg", payload.len() as u64);

        let mock_aria2c = tmp.path().join("mock-aria2c");
        write_executable_script(
            &mock_aria2c,
            &format!(
                r#"#!/bin/sh
set -eu
dir=""
out=""
for arg in "$@"; do
  case "$arg" in
    --dir=*) dir="${{arg#--dir=}}" ;;
    --index-out=1=*) out="${{arg#--index-out=1=}}" ;;
  esac
done
cp '{}' "$dir/$out"
exit 0
"#,
                source_payload.display()
            ),
        );

        let req = P2pTransferRequest {
            torrent_source: torrent_path.to_string_lossy().into_owned(),
            webseed_urls: vec!["https://cdn.pergamon.org/packs/medical.perg".to_owned()],
            dest_dir: tmp.path().to_path_buf(),
            subdir: Some("packs".to_owned()),
            output_filename: "medical.perg".to_owned(),
            expected_blake3: expected_hash.clone(),
            expected_size_bytes: Some(payload.len() as u64),
        };
        let opts = P2pOptions {
            enabled: true,
            max_connections: 16,
            webseed_urls: Vec::new(),
        };

        let result = run_p2p_transfer_with_binary(&mock_aria2c, &req, &opts, P2pControl::default())
            .await
            .expect("mock P2P transfer should succeed");

        let final_path = tmp.path().join("packs").join("medical.perg");
        assert_eq!(result.output_path, final_path.to_string_lossy());
        assert_eq!(result.bytes_downloaded, payload.len() as u64);
        assert!(result.used_p2p);
        assert_eq!(result.verified_blake3, expected_hash);
        assert_eq!(fs::read(&final_path).unwrap(), payload);
        assert!(
            !staging_dir_for(&final_path).exists(),
            "staging directory must be cleaned up after atomic promotion"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn end_to_end_mock_aria2c_corrupt_bytes_removes_part_and_leaves_final_untouched() {
        let tmp = TestTempDir::new("e2e-corrupt");
        let packs_dir = tmp.path().join("packs");
        fs::create_dir_all(&packs_dir).unwrap();

        let final_path = packs_dir.join("medical.perg");
        let original_contents = b"existing-verified-pack-contents";
        fs::write(&final_path, original_contents).unwrap();

        let expected_payload = b"expected-valid-bytes";
        let expected_hash = blake3_hex(expected_payload);

        let torrent_path = tmp.path().join("medical.perg.torrent");
        write_valid_single_file_torrent(
            &torrent_path,
            "medical.perg",
            expected_payload.len() as u64,
        );

        let mock_aria2c = tmp.path().join("mock-aria2c-corrupt");
        write_executable_script(
            &mock_aria2c,
            r#"#!/bin/sh
set -eu
dir=""
out=""
for arg in "$@"; do
  case "$arg" in
    --dir=*) dir="${arg#--dir=}" ;;
    --index-out=1=*) out="${arg#--index-out=1=}" ;;
  esac
done
printf 'corrupted-tampered!!' > "$dir/$out"
exit 0
"#,
        );

        let req = P2pTransferRequest {
            torrent_source: torrent_path.to_string_lossy().into_owned(),
            webseed_urls: vec!["https://cdn.pergamon.org/packs/medical.perg".to_owned()],
            dest_dir: tmp.path().to_path_buf(),
            subdir: Some("packs".to_owned()),
            output_filename: "medical.perg".to_owned(),
            expected_blake3: expected_hash,
            expected_size_bytes: Some(expected_payload.len() as u64),
        };
        let opts = P2pOptions {
            enabled: true,
            ..P2pOptions::default()
        };

        let err = run_p2p_transfer_with_binary(&mock_aria2c, &req, &opts, P2pControl::default())
            .await
            .expect_err("corrupt bytes must fail BLAKE3 verification");
        assert!(matches!(err, P2pError::IntegrityMismatch { .. }));

        let staging = staging_dir_for(&final_path);
        assert!(
            !staging.exists(),
            "staging dir and corrupt .part file must be removed on BLAKE3 failure"
        );
        assert_eq!(
            fs::read(&final_path).unwrap(),
            original_contents,
            "existing final destination file must remain untouched on BLAKE3 failure"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pause_cancel_and_live_p2p_toggle_off_preserve_partial_for_resume() {
        let tmp = TestTempDir::new("e2e-pause-cancel-toggle");
        let torrent_path = tmp.path().join("resume.perg.torrent");
        write_valid_single_file_torrent(&torrent_path, "resume.perg", 4096);

        let mock_aria2c = tmp.path().join("mock-aria2c-slow");
        write_executable_script(
            &mock_aria2c,
            r#"#!/bin/sh
set -eu
dir=""
out=""
for arg in "$@"; do
  case "$arg" in
    --dir=*) dir="${arg#--dir=}" ;;
    --index-out=1=*) out="${arg#--index-out=1=}" ;;
  esac
done
printf 'partial-chunk-bytes' > "$dir/$out"
exec sleep 30
"#,
        );

        let req = P2pTransferRequest {
            torrent_source: torrent_path.to_string_lossy().into_owned(),
            webseed_urls: vec!["https://cdn.pergamon.org/packs/resume.perg".to_owned()],
            dest_dir: tmp.path().to_path_buf(),
            subdir: Some("packs".to_owned()),
            output_filename: "resume.perg".to_owned(),
            expected_blake3: blake3_hex(b"full-file"),
            expected_size_bytes: Some(4096),
        };
        let opts = P2pOptions {
            enabled: true,
            ..P2pOptions::default()
        };

        let final_path = tmp.path().join("packs").join("resume.perg");
        let staged_part = staging_dir_for(&final_path).join(part_filename_for("resume.perg"));

        // 1. Pause via DownloadController preserves partial file.
        let controller = DownloadController::new();
        controller.set_p2p_enabled(true);
        let ctrl_clone = controller.clone();
        let part_watch = staged_part.clone();
        let trigger = tokio::spawn(async move {
            for _ in 0..100 {
                if part_watch.is_file() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            ctrl_clone.pause();
        });

        let err = run_p2p_transfer_with_binary(
            &mock_aria2c,
            &req,
            &opts,
            P2pControl::from_controller(&controller),
        )
        .await
        .expect_err("paused transfer should return P2pError::Paused");
        trigger.await.unwrap();
        assert!(matches!(err, P2pError::Paused));
        assert!(staged_part.is_file());
        assert!(!final_path.exists());

        // 2. Live P2P toggle-off (true -> false) mid-transfer terminates aria2c, preserves .part,
        //    and returns P2pError::Disabled for immediate HTTPS fallback.
        controller.reset();
        controller.set_p2p_enabled(true);
        let ctrl_toggle = controller.clone();
        let toggle_bg = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            ctrl_toggle.set_p2p_enabled(false);
        });
        let err = run_p2p_transfer_with_binary(
            &mock_aria2c,
            &req,
            &opts,
            P2pControl::from_controller(&controller),
        )
        .await
        .expect_err("live P2P toggle-off should return P2pError::Disabled");
        toggle_bg.await.unwrap();
        assert!(matches!(err, P2pError::Disabled));
        assert!(staged_part.is_file());
        assert!(!final_path.exists());

        // 3. Cancel via AtomicBool preserves partial file.
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_flag_bg = Arc::clone(&cancel_flag);
        let bg = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            cancel_flag_bg.store(true, Ordering::SeqCst);
        });
        let err = run_p2p_transfer_with_binary(
            &mock_aria2c,
            &req,
            &opts,
            P2pControl::with_cancel(cancel_flag.as_ref()),
        )
        .await
        .expect_err("cancelled transfer should return P2pError::Cancelled");
        bg.await.unwrap();
        assert!(matches!(err, P2pError::Cancelled));
        assert!(staged_part.is_file());
        assert!(!final_path.exists());
    }

    /// Exercises real `aria2c` (when installed) against a localhost `127.0.0.1` HTTP/1.1
    /// 206 Range server with 0 BitTorrent peers, verifying the 2-step HTTP `.torrent` fetch,
    /// CLI WebSeed download, `--index-out=1=<part>`, BLAKE3 verification, and atomic promotion.
    #[tokio::test]
    async fn real_aria2c_localhost_webseed_download_and_blake3_promotion() {
        let Some(aria2c_bin) = detect_aria2c() else {
            return;
        };

        let tmp = TestTempDir::new("real-aria2c");
        let mut payload = Vec::with_capacity(IO_CHUNK_BYTES * 3 + 777);
        for i in 0..(IO_CHUNK_BYTES * 3 + 777) {
            payload.push(((i * 31) % 251) as u8);
        }
        let expected_hash = blake3_hex(&payload);
        let payload_src = tmp.path().join("webseed-pack.perg");
        fs::write(&payload_src, &payload).unwrap();

        // Build a real single-file .torrent with 0 trackers and 0 embedded url-list so aria2c
        // MUST use the CLI WebSeed URL passed after `--`.
        let torrent_meta = pergamon_core::publish::build_torrent(&payload_src, &[], &[], 16 * 1024)
            .expect("build real .torrent");
        let torrent_bytes = Arc::new(torrent_meta.torrent_bytes);
        let payload_arc = Arc::new(payload.clone());

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost HTTP server");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let torrent_srv = Arc::clone(&torrent_bytes);
        let payload_srv = Arc::clone(&payload_arc);

        let server_thread = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let t = Arc::clone(&torrent_srv);
                        let p = Arc::clone(&payload_srv);
                        std::thread::spawn(move || {
                            let _ = handle_range_http_request(&mut stream, &t, &p);
                        });
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let req = P2pTransferRequest {
            torrent_source: format!("http://127.0.0.1:{port}/webseed-pack.perg.torrent"),
            webseed_urls: vec![format!("http://127.0.0.1:{port}/webseed-pack.perg")],
            dest_dir: tmp.path().to_path_buf(),
            subdir: Some("packs".to_owned()),
            output_filename: "webseed-pack.perg".to_owned(),
            expected_blake3: expected_hash.clone(),
            expected_size_bytes: Some(payload.len() as u64),
        };
        let opts = P2pOptions {
            enabled: true,
            max_connections: 4,
            webseed_urls: Vec::new(),
        };

        let result =
            run_p2p_transfer_with_binary(&aria2c_bin, &req, &opts, P2pControl::default()).await;

        stop.store(true, Ordering::Relaxed);
        let _ = server_thread.join();

        let result = result.expect("real aria2c WebSeed download should succeed");

        let final_path = tmp.path().join("packs").join("webseed-pack.perg");
        assert_eq!(result.output_path, final_path.to_string_lossy());
        assert_eq!(result.bytes_downloaded, payload.len() as u64);
        assert!(result.used_p2p);
        assert_eq!(result.verified_blake3, expected_hash);
        assert_eq!(fs::read(&final_path).unwrap(), payload);
        assert!(
            !staging_dir_for(&final_path).exists(),
            "staging directory (and .pergamon-meta.torrent) must be cleaned up"
        );
    }

    fn handle_range_http_request(
        stream: &mut std::net::TcpStream,
        torrent_bytes: &[u8],
        payload_bytes: &[u8],
    ) -> io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut req_line = String::new();
        if reader.read_line(&mut req_line)? == 0 {
            return Ok(());
        }
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");

        let mut range_header: Option<String> = None;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("range")
            {
                range_header = Some(v.trim().to_owned());
            }
        }

        let body: &[u8] = match path {
            "/webseed-pack.perg.torrent" => torrent_bytes,
            "/webseed-pack.perg" => payload_bytes,
            _ => {
                stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )?;
                return Ok(());
            }
        };

        let total = body.len();
        if let Some(range) = range_header
            && let Some(spec) = range.strip_prefix("bytes=")
            && let Some((s, e)) = spec.split_once('-')
            && let Ok(start) = s.parse::<usize>()
        {
            let end = if e.is_empty() {
                total.saturating_sub(1)
            } else {
                e.parse::<usize>()
                    .unwrap_or(total.saturating_sub(1))
                    .min(total.saturating_sub(1))
            };
            if start <= end && start < total {
                let slice = &body[start..=end];
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    slice.len(),
                    start,
                    end,
                    total
                );
                stream.write_all(header.as_bytes())?;
                if method != "HEAD" {
                    stream.write_all(slice)?;
                }
                stream.flush()?;
                return Ok(());
            }
        }

        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(header.as_bytes())?;
        if method != "HEAD" {
            stream.write_all(body)?;
        }
        stream.flush()?;
        Ok(())
    }
}

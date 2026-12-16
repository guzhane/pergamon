//! Direct-to-USB resumable HTTP/1.1 + HTTPS downloader, streaming 64 KiB BLAKE3
//! verifier, multi-mirror failover engine, and pause/resume/cancel controller.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Streaming I/O and BLAKE3 verification chunk size (64 KiB).
pub const IO_CHUNK_BYTES: usize = 64 * 1024;

/// Default network connect/read timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// Default minimum interval between throttled progress callback invocations.
pub const DEFAULT_PROGRESS_INTERVAL_MS: u64 = 150;

/// Maximum HTTP redirect hops followed per mirror attempt.
const MAX_REDIRECTS: usize = 5;

/// Maximum cumulative HTTP response header bytes accepted before aborting.
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Maximum number of HTTP response header lines accepted.
const MAX_HEADER_LINES: usize = 128;

/// Maximum stderr bytes captured from external `curl` invocations.
const MAX_CURL_STDERR_BYTES: u64 = 16 * 1024;

/// Socket read poll slice so pause/cancel signals wake promptly even on slow links.
const SOCKET_POLL_TIMEOUT: Duration = Duration::from_millis(200);

/// Sleep interval while suspended in paused state.
const PAUSE_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Maximum number of transparent range reconnects allowed when a server closes
/// an idle HTTP connection during a user pause.
const MAX_POST_PAUSE_RECONNECTS: usize = 4;

/// A single verifiable file to stream onto the mounted `PERGAMON` partition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadItem {
    pub id: String,
    pub filename: String,
    /// Target subdirectory under `<PERGAMON>/` (e.g. `"packs"`, `"models"`, `"bin"`).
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

/// Runtime options controlling timeouts and progress callback throttling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadOptions {
    pub timeout: Duration,
    pub progress_interval: Duration,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            progress_interval: Duration::from_millis(DEFAULT_PROGRESS_INTERVAL_MS),
        }
    }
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

/// Final disposition of a single downloaded or already-verified item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemDisposition {
    /// Destination file already existed and passed streaming BLAKE3 verification.
    AlreadyVerified,
    /// Download resumed from an existing `.part` file and passed BLAKE3 verification.
    Resumed,
    /// File was downloaded cleanly from byte 0 and passed BLAKE3 verification.
    Downloaded,
}

/// Verification and transfer outcome for one [`DownloadItem`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemDownloadOutcome {
    pub id: String,
    pub dest_path: PathBuf,
    pub disposition: ItemDisposition,
    pub bytes_downloaded: u64,
    pub total_bytes: u64,
    pub blake3_hex: String,
}

/// Aggregate result of a [`download_vault_items`] run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadSummary {
    pub outcomes: Vec<ItemDownloadOutcome>,
    pub total_bytes: u64,
    pub bytes_downloaded: u64,
    pub skipped_count: usize,
    pub resumed_count: usize,
    pub downloaded_count: usize,
}

/// Errors encountered during direct-to-USB downloads or verification.
#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("download engine is not yet implemented")]
    NotImplemented,
    #[error("operation cancelled by user")]
    Cancelled,
    #[error("invalid download request: {0}")]
    InvalidRequest(String),
    #[error("unsafe {field} '{value}' for item '{item}': {reason}")]
    InvalidPath {
        item: String,
        field: String,
        value: String,
        reason: String,
    },
    #[error("invalid BLAKE3 digest '{blake3}' for item '{item}' (expected 64 hex characters)")]
    InvalidBlake3 { item: String, blake3: String },
    #[error("invalid URL '{url}': {reason}")]
    InvalidUrl { url: String, reason: String },
    #[error("HTTP error {status} from {url}")]
    HttpStatus { url: String, status: u16 },
    #[error("HTTP protocol error from {url}: {reason}")]
    HttpProtocol { url: String, reason: String },
    #[error("too many redirects (max {MAX_REDIRECTS}) while fetching {url}")]
    TooManyRedirects { url: String },
    #[error(
        "file size mismatch for '{item}' from {source_url}: expected {expected} bytes, got {actual} bytes"
    )]
    SizeMismatch {
        item: String,
        source_url: String,
        expected: u64,
        actual: u64,
    },
    #[error("verification failed for {item}: {reason}")]
    VerificationFailed { item: String, reason: String },
    #[error("all mirrors failed for '{item}': {details}")]
    AllMirrorsFailed { item: String, details: String },
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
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

/// Returns `true` if `segment` matches a Windows reserved DOS device name
/// (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`), with or without extensions.
fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .trim_end_matches(' ');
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

/// Validates a single cross-platform path segment for trailing spaces/dots and
/// Windows reserved device stems.
fn validate_cross_platform_segment(
    item_id: &str,
    field: &str,
    full_value: &str,
    segment: &str,
) -> Result<(), DownloadError> {
    let err = |reason: &str| DownloadError::InvalidPath {
        item: item_id.to_owned(),
        field: field.to_owned(),
        value: full_value.to_owned(),
        reason: reason.to_owned(),
    };

    if segment.ends_with(' ') || segment.ends_with('.') {
        return Err(err("path component must not end with a space or '.'"));
    }
    if is_windows_reserved_name(segment) {
        return Err(err(
            "path component uses a reserved Windows DOS device name",
        ));
    }
    Ok(())
}

/// Validates that `filename` is a single safe path component with no traversal,
/// separators, drive prefixes, NUL bytes, ASCII control characters, trailing
/// spaces/dots, or Windows reserved device names.
pub fn validate_safe_filename(item_id: &str, filename: &str) -> Result<(), DownloadError> {
    let err = |reason: &str| DownloadError::InvalidPath {
        item: item_id.to_owned(),
        field: "filename".to_owned(),
        value: filename.to_owned(),
        reason: reason.to_owned(),
    };

    if filename.is_empty() || filename.trim().is_empty() {
        return Err(err("filename must not be empty"));
    }
    if filename.contains('\0') {
        return Err(err("filename must not contain NUL bytes"));
    }
    if filename.contains('/') || filename.contains('\\') {
        return Err(err("filename must not contain path separators"));
    }
    if filename.contains(':') {
        return Err(err("filename must not contain ':'"));
    }
    if filename.contains("..") {
        return Err(err("filename must not contain '..'"));
    }
    if filename == "." {
        return Err(err("filename must not be '.'"));
    }
    if filename.bytes().any(|b| b.is_ascii_control()) {
        return Err(err("filename must not contain control characters"));
    }

    validate_cross_platform_segment(item_id, "filename", filename, filename)?;

    let path = Path::new(filename);
    if path.is_absolute() {
        return Err(err("filename must not be an absolute path"));
    }

    let mut comps = path.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(seg)), None) if seg == filename => Ok(()),
        _ => Err(err("filename must be a single normal path component")),
    }
}

/// Validates that `subdir` is a safe relative subdirectory under the USB mount
/// (e.g. `"packs"`, `"models"`, `"bin"`, or `"packs/wiki.media"`).
pub fn validate_safe_subdir(item_id: &str, subdir: &str) -> Result<(), DownloadError> {
    let err = |reason: &str| DownloadError::InvalidPath {
        item: item_id.to_owned(),
        field: "subdir".to_owned(),
        value: subdir.to_owned(),
        reason: reason.to_owned(),
    };

    if subdir.is_empty() || subdir.trim().is_empty() {
        return Err(err("subdir must not be empty"));
    }
    if subdir.contains('\0') {
        return Err(err("subdir must not contain NUL bytes"));
    }
    if subdir.contains('\\') {
        return Err(err("subdir must not contain backslashes"));
    }
    if subdir.contains(':') {
        return Err(err("subdir must not contain ':'"));
    }
    if subdir.starts_with('/') || subdir.ends_with('/') {
        return Err(err("subdir must not start or end with '/'"));
    }
    if subdir.contains("..") {
        return Err(err("subdir must not contain '..'"));
    }
    if subdir.bytes().any(|b| b.is_ascii_control()) {
        return Err(err("subdir must not contain control characters"));
    }

    let path = Path::new(subdir);
    if path.is_absolute() {
        return Err(err("subdir must not be an absolute path"));
    }

    let mut seg_count = 0usize;
    for seg in subdir.split('/') {
        if seg.is_empty() || seg.trim().is_empty() || seg == "." || seg == ".." {
            return Err(err("subdir contains an empty or relative segment"));
        }
        validate_cross_platform_segment(item_id, "subdir", subdir, seg)?;
        let mut comps = Path::new(seg).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(s)), None) if s == seg => {}
            _ => return Err(err("subdir segment must be a normal path component")),
        }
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
pub fn validate_blake3_hex(item_id: &str, blake3: &str) -> Result<(), DownloadError> {
    if blake3.len() != 64 || !blake3.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(DownloadError::InvalidBlake3 {
            item: item_id.to_owned(),
            blake3: blake3.to_owned(),
        });
    }
    Ok(())
}

/// Validates a [`DownloadItem`]'s identifier, path components, and BLAKE3 digest.
pub fn validate_item(item: &DownloadItem) -> Result<(), DownloadError> {
    if item.id.trim().is_empty() {
        return Err(DownloadError::InvalidRequest(
            "download item has an empty id".to_owned(),
        ));
    }
    validate_safe_subdir(&item.id, &item.subdir)?;
    validate_safe_filename(&item.id, &item.filename)?;
    validate_blake3_hex(&item.id, &item.blake3)?;
    Ok(())
}

/// Resolves and validates `<mount_path>/<subdir>/<filename>` against traversal.
pub fn resolve_item_path(mount_path: &Path, item: &DownloadItem) -> Result<PathBuf, DownloadError> {
    validate_safe_subdir(&item.id, &item.subdir)?;
    validate_safe_filename(&item.id, &item.filename)?;
    Ok(mount_path.join(&item.subdir).join(&item.filename))
}

/// Computes the direct-to-USB `.part` staging path for `dest_path`.
#[must_use]
pub fn part_path_for(dest_path: &Path) -> PathBuf {
    let mut os = dest_path.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

/// Computes the streaming 64 KiB BLAKE3 digest of `path` as lowercase 64-char hex.
pub fn hash_file_blake3(path: &Path) -> Result<String, DownloadError> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; IO_CHUNK_BYTES];
    loop {
        let n = read_retry_eintr(&mut file, &mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Stream-verifies `path` in 64 KiB chunks against a 64-hex `expected_blake3` digest.
pub fn verify_file_blake3(path: &Path, expected_blake3: &str) -> Result<bool, DownloadError> {
    validate_blake3_hex(&path.display().to_string(), expected_blake3)?;
    let actual = hash_file_blake3(path)?;
    Ok(actual.eq_ignore_ascii_case(expected_blake3))
}

/// Downloads and verifies all items in `request` directly onto the target USB mount
/// using default timeouts and progress throttling (~150 ms).
pub fn download_vault_items<F>(
    request: &DownloadRequest,
    controller: &DownloadController,
    on_progress: F,
) -> Result<DownloadSummary, DownloadError>
where
    F: FnMut(ProgressEvent),
{
    download_vault_items_with_options(
        request,
        controller,
        &DownloadOptions::default(),
        on_progress,
    )
}

/// Downloads and verifies all items in `request` directly onto the target USB mount
/// with custom timeout and progress-throttling options.
pub fn download_vault_items_with_options<F>(
    request: &DownloadRequest,
    controller: &DownloadController,
    options: &DownloadOptions,
    on_progress: F,
) -> Result<DownloadSummary, DownloadError>
where
    F: FnMut(ProgressEvent),
{
    if controller.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }

    if options.timeout.is_zero() {
        return Err(DownloadError::InvalidRequest(
            "download timeout must be greater than zero".to_owned(),
        ));
    }

    if request.mount_path.trim().is_empty() || request.mount_path.contains('\0') {
        return Err(DownloadError::InvalidRequest(
            "mount_path must be a valid non-empty directory path".to_owned(),
        ));
    }

    // Validate every item before touching the filesystem or network.
    let mut seen_destinations: HashSet<(String, String)> = HashSet::new();
    for item in &request.items {
        validate_item(item)?;
        let key = (item.subdir.clone(), item.filename.clone());
        if !seen_destinations.insert(key) {
            return Err(DownloadError::InvalidRequest(format!(
                "duplicate destination '{}/{}' in download request",
                item.subdir, item.filename
            )));
        }
    }

    let mount_dir = Path::new(&request.mount_path);
    validate_mount_dir(mount_dir, &request.mount_path)?;

    let total_bytes: u64 = request
        .items
        .iter()
        .fold(0u64, |acc, item| acc.saturating_add(item.size_bytes));
    let mut tracker = ProgressTracker::new(on_progress, total_bytes, options.progress_interval);

    if request.items.is_empty() {
        tracker.emit_done("No items to download.".to_owned());
        return Ok(DownloadSummary {
            outcomes: Vec::new(),
            total_bytes: 0,
            bytes_downloaded: 0,
            skipped_count: 0,
            resumed_count: 0,
            downloaded_count: 0,
        });
    }

    let mut outcomes = Vec::with_capacity(request.items.len());
    let mut total_downloaded_bytes: u64 = 0;
    let mut skipped_count = 0usize;
    let mut resumed_count = 0usize;
    let mut downloaded_count = 0usize;

    for item in &request.items {
        let outcome = match download_single_item(mount_dir, item, controller, options, &mut tracker)
        {
            Ok(outcome) => outcome,
            Err(DownloadError::Cancelled) => return Err(DownloadError::Cancelled),
            Err(err) => {
                tracker.emit_immediate(ProgressPhase::Error, &item.filename, err.to_string());
                return Err(err);
            }
        };

        total_downloaded_bytes = total_downloaded_bytes.saturating_add(outcome.bytes_downloaded);
        match outcome.disposition {
            ItemDisposition::AlreadyVerified => skipped_count += 1,
            ItemDisposition::Resumed => resumed_count += 1,
            ItemDisposition::Downloaded => downloaded_count += 1,
        }
        outcomes.push(outcome);
    }

    let summary_msg = format!(
        "Verified {} item(s) ({} downloaded, {} resumed, {} skipped).",
        outcomes.len(),
        downloaded_count,
        resumed_count,
        skipped_count
    );
    tracker.emit_done(summary_msg);

    Ok(DownloadSummary {
        outcomes,
        total_bytes: tracker.total_bytes.max(tracker.completed_before_current),
        bytes_downloaded: total_downloaded_bytes,
        skipped_count,
        resumed_count,
        downloaded_count,
    })
}

/// Validates that the mount leaf directory itself exists, is a directory, and is not a symlink
/// (checking only the leaf via `symlink_metadata` so OS temp ancestors like macOS `/var` work).
fn validate_mount_dir(mount_dir: &Path, raw_mount_path: &str) -> Result<(), DownloadError> {
    match fs::symlink_metadata(mount_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(DownloadError::InvalidPath {
                    item: "<mount>".to_owned(),
                    field: "mount_path".to_owned(),
                    value: raw_mount_path.to_owned(),
                    reason: "mount path must not be a symlink".to_owned(),
                });
            }
            if !meta.is_dir() {
                return Err(DownloadError::InvalidRequest(format!(
                    "mount path '{raw_mount_path}' is not a directory"
                )));
            }
            Ok(())
        }
        Err(_) => Err(DownloadError::InvalidRequest(format!(
            "mount path '{raw_mount_path}' does not exist or is not a directory"
        ))),
    }
}

/// Walks and creates `item.subdir` segment-by-segment beneath `mount_dir`,
/// checking `symlink_metadata` at every step to reject symlink traversal.
fn ensure_safe_subdir(mount_dir: &Path, item: &DownloadItem) -> Result<PathBuf, DownloadError> {
    validate_safe_subdir(&item.id, &item.subdir)?;
    let mut current = mount_dir.to_path_buf();
    for seg in item.subdir.split('/') {
        current.push(seg);
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(DownloadError::InvalidPath {
                        item: item.id.clone(),
                        field: "subdir".to_owned(),
                        value: current.display().to_string(),
                        reason: "subdirectory component must not be a symlink".to_owned(),
                    });
                }
                if !meta.is_dir() {
                    return Err(DownloadError::InvalidPath {
                        item: item.id.clone(),
                        field: "subdir".to_owned(),
                        value: current.display().to_string(),
                        reason: "subdirectory component exists and is not a directory".to_owned(),
                    });
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => match fs::create_dir(&current) {
                Ok(()) => {}
                Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(&current)?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(DownloadError::InvalidPath {
                            item: item.id.clone(),
                            field: "subdir".to_owned(),
                            value: current.display().to_string(),
                            reason: "subdirectory component is a symlink or non-directory"
                                .to_owned(),
                        });
                    }
                }
                Err(create_err) => return Err(DownloadError::Io(create_err)),
            },
            Err(err) => return Err(DownloadError::Io(err)),
        }
    }
    Ok(current)
}

/// Inspects `path` using `symlink_metadata` without following symlinks.
/// Returns `Ok(Some(meta))` if a regular file exists, `Ok(None)` if not found,
/// or `Err(DownloadError::InvalidPath)` if `path` is a symlink or non-regular entry.
fn inspect_regular_file_no_symlink(
    path: &Path,
    item_id: &str,
    field: &str,
) -> Result<Option<fs::Metadata>, DownloadError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(DownloadError::InvalidPath {
                    item: item_id.to_owned(),
                    field: field.to_owned(),
                    value: path.display().to_string(),
                    reason: format!("{field} must not be a symlink"),
                });
            }
            if !meta.file_type().is_file() {
                return Err(DownloadError::InvalidPath {
                    item: item_id.to_owned(),
                    field: field.to_owned(),
                    value: path.display().to_string(),
                    reason: format!("{field} exists and is not a regular file"),
                });
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(DownloadError::Io(err)),
    }
}

/// Removes `part_path` only if it is an existing regular file (never following/removing symlinks).
fn remove_part_if_regular(part_path: &Path, item_id: &str) -> Result<(), DownloadError> {
    if inspect_regular_file_no_symlink(part_path, item_id, "part_path")?.is_some() {
        fs::remove_file(part_path)?;
    }
    Ok(())
}

/// Opens `part_path` for append after verifying it is a non-symlink regular file.
fn open_part_for_append(part_path: &Path, item_id: &str) -> Result<File, DownloadError> {
    inspect_regular_file_no_symlink(part_path, item_id, "part_path")?;
    Ok(OpenOptions::new().append(true).open(part_path)?)
}

/// Creates/truncates `part_path` after verifying no symlink exists at that path.
fn create_part_file(part_path: &Path, item_id: &str) -> Result<File, DownloadError> {
    inspect_regular_file_no_symlink(part_path, item_id, "part_path")?;
    Ok(File::create(part_path)?)
}

fn download_single_item<F: FnMut(ProgressEvent)>(
    mount_dir: &Path,
    item: &DownloadItem,
    controller: &DownloadController,
    options: &DownloadOptions,
    tracker: &mut ProgressTracker<F>,
) -> Result<ItemDownloadOutcome, DownloadError> {
    check_control_state(controller, tracker, &item.filename, ProgressPhase::Packs)?;

    validate_safe_filename(&item.id, &item.filename)?;
    let subdir_path = ensure_safe_subdir(mount_dir, item)?;
    let dest_path = subdir_path.join(&item.filename);
    let part_path = part_path_for(&dest_path);

    // Reject symlinks or non-regular files at destination and `.part` paths before any I/O.
    let dest_meta = inspect_regular_file_no_symlink(&dest_path, &item.id, "filename")?;
    let mut part_meta = inspect_regular_file_no_symlink(&part_path, &item.id, "part_path")?;

    // 1. Skip already-verified destination file with zero network requests.
    if let Some(meta) = dest_meta {
        let existing_len = meta.len();
        if item.size_bytes == 0 || existing_len == item.size_bytes {
            tracker.emit_immediate(
                ProgressPhase::Verifying,
                &item.filename,
                format!("Verifying existing {}...", item.filename),
            );
            let existing_hash =
                hash_file_blake3_controlled(&dest_path, controller, tracker, &item.filename)?;
            if existing_hash.eq_ignore_ascii_case(&item.blake3) {
                if part_meta.is_some() {
                    let _ = remove_part_if_regular(&part_path, &item.id);
                }
                let accounted = if item.size_bytes > 0 {
                    item.size_bytes
                } else {
                    existing_len
                };
                tracker.finish_item(accounted);
                tracker.emit_immediate(
                    ProgressPhase::Packs,
                    &item.filename,
                    format!("Verified existing {} (skipped)", item.filename),
                );
                return Ok(ItemDownloadOutcome {
                    id: item.id.clone(),
                    dest_path,
                    disposition: ItemDisposition::AlreadyVerified,
                    bytes_downloaded: 0,
                    total_bytes: existing_len,
                    blake3_hex: existing_hash,
                });
            }
        }
    }

    // 2. Inspect any pre-existing direct-to-USB `.part` staging file.
    if let Some(meta) = part_meta.take() {
        let part_len = meta.len();
        if item.size_bytes > 0 && part_len > item.size_bytes {
            // Oversized `.part` cannot be valid; discard and restart from byte 0.
            remove_part_if_regular(&part_path, &item.id)?;
        } else if (item.size_bytes > 0 && part_len == item.size_bytes)
            || (item.size_bytes == 0 && part_len > 0)
        {
            tracker.emit_immediate(
                ProgressPhase::Verifying,
                &item.filename,
                format!("Checking partial {}...", item.filename),
            );
            let hash =
                hash_file_blake3_controlled(&part_path, controller, tracker, &item.filename)?;
            if hash.eq_ignore_ascii_case(&item.blake3) {
                sync_and_rename(&item.id, &part_path, &dest_path)?;
                let accounted = if item.size_bytes > 0 {
                    item.size_bytes
                } else {
                    part_len
                };
                tracker.finish_item(accounted);
                tracker.emit_immediate(
                    ProgressPhase::Packs,
                    &item.filename,
                    format!("Promoted verified {}", item.filename),
                );
                return Ok(ItemDownloadOutcome {
                    id: item.id.clone(),
                    dest_path,
                    disposition: ItemDisposition::Resumed,
                    bytes_downloaded: 0,
                    total_bytes: part_len,
                    blake3_hex: hash,
                });
            } else if item.size_bytes > 0 && part_len == item.size_bytes {
                // Full-size `.part` failed BLAKE3; discard and re-download from byte 0.
                remove_part_if_regular(&part_path, &item.id)?;
            }
        }
    }

    if item.urls.is_empty() {
        return Err(DownloadError::AllMirrorsFailed {
            item: item.id.clone(),
            details: "no download URLs configured".to_owned(),
        });
    }

    // Capture pre-existing `.part` state once before the mirror loop so disposition and
    // cumulative `bytes_downloaded` remain accurate across mid-transfer mirror failovers.
    let initial_preexisting_part_len =
        inspect_regular_file_no_symlink(&part_path, &item.id, "part_path")?
            .map(|m| m.len())
            .unwrap_or(0);
    let mut started_from_preexisting_part = initial_preexisting_part_len > 0
        && (item.size_bytes == 0 || initial_preexisting_part_len < item.size_bytes);
    let mut cumulative_bytes_downloaded: u64 = 0;

    let mut failures: Vec<String> = Vec::new();
    let mirror_count = item.urls.len();

    for (idx, url) in item.urls.iter().enumerate() {
        check_control_state(controller, tracker, &item.filename, ProgressPhase::Packs)?;

        let current_part_len = inspect_regular_file_no_symlink(&part_path, &item.id, "part_path")?
            .map(|m| m.len())
            .unwrap_or(0);
        let had_part_before_attempt =
            current_part_len > 0 && (item.size_bytes == 0 || current_part_len < item.size_bytes);

        match attempt_mirror(
            url,
            item,
            &part_path,
            &dest_path,
            started_from_preexisting_part,
            &mut cumulative_bytes_downloaded,
            controller,
            options,
            tracker,
        ) {
            Ok(outcome) => return Ok(outcome),
            Err(DownloadError::Cancelled) => return Err(DownloadError::Cancelled),
            Err(err @ DownloadError::InvalidPath { .. }) => return Err(err),
            Err(err) => {
                // If we resumed from a pre-existing `.part` that turned out corrupt on disk,
                // wipe `.part` and retry this mirror once from byte 0 before blaming it.
                if had_part_before_attempt && should_discard_part_on_error(&err) {
                    remove_part_if_regular(&part_path, &item.id)?;
                    started_from_preexisting_part = false;
                    tracker.set_current_item_bytes(0);
                    match attempt_mirror(
                        url,
                        item,
                        &part_path,
                        &dest_path,
                        false,
                        &mut cumulative_bytes_downloaded,
                        controller,
                        options,
                        tracker,
                    ) {
                        Ok(outcome) => return Ok(outcome),
                        Err(DownloadError::Cancelled) => return Err(DownloadError::Cancelled),
                        Err(retry_err @ DownloadError::InvalidPath { .. }) => {
                            return Err(retry_err);
                        }
                        Err(retry_err) => {
                            if should_discard_part_on_error(&retry_err) {
                                let _ = remove_part_if_regular(&part_path, &item.id);
                                started_from_preexisting_part = false;
                            }
                            failures.push(format!("{url}: {retry_err}"));
                        }
                    }
                } else {
                    if should_discard_part_on_error(&err) {
                        let _ = remove_part_if_regular(&part_path, &item.id);
                        started_from_preexisting_part = false;
                    }
                    failures.push(format!("{url}: {err}"));
                }

                if idx + 1 < mirror_count {
                    let remaining_part =
                        inspect_regular_file_no_symlink(&part_path, &item.id, "part_path")?
                            .map(|m| m.len())
                            .unwrap_or(0);
                    if remaining_part == 0 {
                        started_from_preexisting_part = false;
                    }
                    tracker.set_current_item_bytes(remaining_part);
                    tracker.emit_immediate(
                        ProgressPhase::Packs,
                        &item.filename,
                        format!(
                            "Mirror {}/{} failed for {}, trying next mirror...",
                            idx + 1,
                            mirror_count,
                            item.filename
                        ),
                    );
                }
            }
        }
    }

    Err(DownloadError::AllMirrorsFailed {
        item: item.id.clone(),
        details: failures.join("; "),
    })
}

fn should_discard_part_on_error(err: &DownloadError) -> bool {
    matches!(
        err,
        DownloadError::VerificationFailed { .. } | DownloadError::SizeMismatch { .. }
    )
}

#[allow(clippy::too_many_arguments)]
fn attempt_mirror<F: FnMut(ProgressEvent)>(
    url: &str,
    item: &DownloadItem,
    part_path: &Path,
    dest_path: &Path,
    started_from_preexisting_part: bool,
    cumulative_bytes_downloaded: &mut u64,
    controller: &DownloadController,
    options: &DownloadOptions,
    tracker: &mut ProgressTracker<F>,
) -> Result<ItemDownloadOutcome, DownloadError> {
    let initial_offset = compute_initial_offset(part_path, &item.id, item.size_bytes)?;
    tracker.set_current_item_bytes(initial_offset);

    let parsed = ParsedUrl::parse(url)?;
    let start_msg = if initial_offset > 0 {
        format!(
            "Resuming {} from {} bytes...",
            item.filename, initial_offset
        )
    } else {
        format!("Downloading {}...", item.filename)
    };
    tracker.emit_immediate(ProgressPhase::Packs, &item.filename, start_msg);
    tracker.resume_timer();

    let transfer_result = match parsed.scheme {
        UrlScheme::Http => download_http_url(
            item,
            &parsed,
            part_path,
            initial_offset,
            cumulative_bytes_downloaded,
            controller,
            options,
            tracker,
        ),
        UrlScheme::Https => download_https_via_curl(
            item,
            url,
            part_path,
            initial_offset,
            cumulative_bytes_downloaded,
            controller,
            options,
            tracker,
        ),
    };
    tracker.pause_timer();
    let transfer = transfer_result?;

    let effective_resumed = started_from_preexisting_part && transfer.resumed;
    verify_and_promote_part(
        item,
        url,
        part_path,
        dest_path,
        effective_resumed,
        *cumulative_bytes_downloaded,
        controller,
        tracker,
    )
}

fn compute_initial_offset(
    part_path: &Path,
    item_id: &str,
    expected_size: u64,
) -> Result<u64, DownloadError> {
    let Some(meta) = inspect_regular_file_no_symlink(part_path, item_id, "part_path")? else {
        return Ok(0);
    };
    let len = meta.len();
    if expected_size > 0 && len >= expected_size {
        remove_part_if_regular(part_path, item_id)?;
        Ok(0)
    } else {
        Ok(len)
    }
}

#[allow(clippy::too_many_arguments)]
fn verify_and_promote_part<F: FnMut(ProgressEvent)>(
    item: &DownloadItem,
    source_url: &str,
    part_path: &Path,
    dest_path: &Path,
    resumed: bool,
    total_bytes_downloaded: u64,
    controller: &DownloadController,
    tracker: &mut ProgressTracker<F>,
) -> Result<ItemDownloadOutcome, DownloadError> {
    check_control_state(
        controller,
        tracker,
        &item.filename,
        ProgressPhase::Verifying,
    )?;

    tracker.emit_immediate(
        ProgressPhase::Verifying,
        &item.filename,
        format!("Verifying BLAKE3 for {}...", item.filename),
    );

    let part_meta =
        inspect_regular_file_no_symlink(part_path, &item.id, "part_path")?.ok_or_else(|| {
            DownloadError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                format!("staged .part file missing at '{}'", part_path.display()),
            ))
        })?;
    let actual_size = part_meta.len();
    if item.size_bytes > 0 && actual_size != item.size_bytes {
        let _ = remove_part_if_regular(part_path, &item.id);
        return Err(DownloadError::SizeMismatch {
            item: item.id.clone(),
            source_url: source_url.to_owned(),
            expected: item.size_bytes,
            actual: actual_size,
        });
    }

    let actual_blake3 =
        hash_file_blake3_controlled(part_path, controller, tracker, &item.filename)?;
    if !actual_blake3.eq_ignore_ascii_case(&item.blake3) {
        let _ = remove_part_if_regular(part_path, &item.id);
        return Err(DownloadError::VerificationFailed {
            item: item.id.clone(),
            reason: format!(
                "BLAKE3 mismatch from {source_url}: expected {}, got {actual_blake3}",
                item.blake3.to_ascii_lowercase()
            ),
        });
    }

    sync_and_rename(&item.id, part_path, dest_path)?;

    let accounted = if item.size_bytes > 0 {
        item.size_bytes
    } else {
        actual_size
    };
    tracker.finish_item(accounted);
    tracker.emit_immediate(
        ProgressPhase::Packs,
        &item.filename,
        format!("Verified {}", item.filename),
    );

    Ok(ItemDownloadOutcome {
        id: item.id.clone(),
        dest_path: dest_path.to_path_buf(),
        disposition: if resumed {
            ItemDisposition::Resumed
        } else {
            ItemDisposition::Downloaded
        },
        bytes_downloaded: total_bytes_downloaded,
        total_bytes: actual_size,
        blake3_hex: actual_blake3,
    })
}

fn sync_and_rename(item_id: &str, part_path: &Path, dest_path: &Path) -> Result<(), DownloadError> {
    // Reject symlinks on both source `.part` and target destination before syncing/renaming.
    inspect_regular_file_no_symlink(part_path, item_id, "part_path")?;
    inspect_regular_file_no_symlink(dest_path, item_id, "filename")?;

    // Open with read+write so Win32 `FlushFileBuffers` (`sync_all`) succeeds with GENERIC_WRITE.
    let file = OpenOptions::new().read(true).write(true).open(part_path)?;
    file.sync_all()?;
    drop(file);

    match fs::rename(part_path, dest_path) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(rename_err) => {
            if let Some(meta) = inspect_regular_file_no_symlink(dest_path, item_id, "filename")? {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    #[allow(clippy::permissions_set_readonly_false)]
                    perms.set_readonly(false);
                    fs::set_permissions(dest_path, perms)?;
                }
                fs::remove_file(dest_path)?;
                fs::rename(part_path, dest_path)?;
                return Ok(());
            }
            Err(DownloadError::Io(rename_err))
        }
        #[cfg(not(windows))]
        Err(rename_err) => Err(DownloadError::Io(rename_err)),
    }
}

fn hash_file_blake3_controlled<F: FnMut(ProgressEvent)>(
    path: &Path,
    controller: &DownloadController,
    tracker: &mut ProgressTracker<F>,
    current_item: &str,
) -> Result<String, DownloadError> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; IO_CHUNK_BYTES];
    loop {
        check_control_state(controller, tracker, current_item, ProgressPhase::Verifying)?;
        let n = read_retry_eintr(&mut file, &mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn read_retry_eintr<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Checks cancellation and pause flags, suspending cleanly while paused and
/// emitting `ProgressPhase::Paused` / resume transitions.
///
/// Returns `Ok(true)` if the caller actually suspended in a paused state.
fn check_control_state<F: FnMut(ProgressEvent)>(
    controller: &DownloadController,
    tracker: &mut ProgressTracker<F>,
    current_item: &str,
    resume_phase: ProgressPhase,
) -> Result<bool, DownloadError> {
    if controller.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    if !controller.is_paused() {
        return Ok(false);
    }

    tracker.pause_timer();
    tracker.emit_immediate(
        ProgressPhase::Paused,
        current_item,
        format!("Paused {current_item}"),
    );

    while controller.is_paused() {
        if controller.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        thread::sleep(PAUSE_POLL_INTERVAL);
    }

    if controller.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }

    if resume_phase == ProgressPhase::Packs {
        tracker.resume_timer();
    }
    tracker.emit_immediate(
        resume_phase,
        current_item,
        format!("Resuming {current_item}"),
    );
    Ok(true)
}

/// Tracks overall bytes, transfer throughput, ETA, and callback throttling.
struct ProgressTracker<F: FnMut(ProgressEvent)> {
    callback: F,
    total_bytes: u64,
    completed_before_current: u64,
    current_item_completed: u64,
    session_downloaded_bytes: u64,
    active_duration: Duration,
    timer_started: Option<Instant>,
    last_emit: Option<Instant>,
    throttle_interval: Duration,
}

impl<F: FnMut(ProgressEvent)> ProgressTracker<F> {
    fn new(callback: F, total_bytes: u64, throttle_interval: Duration) -> Self {
        Self {
            callback,
            total_bytes,
            completed_before_current: 0,
            current_item_completed: 0,
            session_downloaded_bytes: 0,
            active_duration: Duration::ZERO,
            timer_started: None,
            last_emit: None,
            throttle_interval,
        }
    }

    fn resume_timer(&mut self) {
        if self.timer_started.is_none() {
            self.timer_started = Some(Instant::now());
        }
    }

    fn pause_timer(&mut self) {
        if let Some(started) = self.timer_started.take() {
            self.active_duration = self.active_duration.saturating_add(started.elapsed());
        }
    }

    fn active_elapsed(&self) -> Duration {
        match self.timer_started {
            Some(started) => self.active_duration.saturating_add(started.elapsed()),
            None => self.active_duration,
        }
    }

    fn set_current_item_bytes(&mut self, bytes: u64) {
        self.current_item_completed = bytes;
    }

    fn record_bytes(&mut self, delta: u64) {
        self.current_item_completed = self.current_item_completed.saturating_add(delta);
        self.session_downloaded_bytes = self.session_downloaded_bytes.saturating_add(delta);
    }

    fn finish_item(&mut self, item_bytes: u64) {
        self.completed_before_current = self.completed_before_current.saturating_add(item_bytes);
        self.current_item_completed = 0;
    }

    fn current_completed(&self) -> u64 {
        let sum = self
            .completed_before_current
            .saturating_add(self.current_item_completed);
        if self.total_bytes > 0 {
            sum.min(self.total_bytes)
        } else {
            sum
        }
    }

    fn current_speed_bps(&self) -> u64 {
        let secs = self.active_elapsed().as_secs_f64();
        if self.session_downloaded_bytes > 0 && secs > 0.001 {
            (self.session_downloaded_bytes as f64 / secs) as u64
        } else {
            0
        }
    }

    fn emit_immediate(&mut self, phase: ProgressPhase, current_item: &str, message: String) {
        let completed = self.current_completed();
        let total = self.total_bytes.max(completed);
        let (speed_bps, eta_secs) = match phase {
            ProgressPhase::Paused | ProgressPhase::Error => (0, None),
            ProgressPhase::Done => (self.current_speed_bps(), Some(0)),
            _ => {
                let speed = self.current_speed_bps();
                let eta = total.saturating_sub(completed).checked_div(speed);
                (speed, eta)
            }
        };

        (self.callback)(ProgressEvent {
            phase,
            current_item: current_item.to_owned(),
            completed_bytes: completed,
            total_bytes: total,
            speed_bps,
            eta_secs,
            message,
        });
        self.last_emit = Some(Instant::now());
    }

    fn emit_throttled(&mut self, phase: ProgressPhase, current_item: &str, message: String) {
        let should_emit = self
            .last_emit
            .is_none_or(|prev| prev.elapsed() >= self.throttle_interval);
        if should_emit {
            self.emit_immediate(phase, current_item, message);
        }
    }

    fn emit_done(&mut self, message: String) {
        self.pause_timer();
        let completed = self.completed_before_current;
        let total = self.total_bytes.max(completed);
        let speed = self.current_speed_bps();
        (self.callback)(ProgressEvent {
            phase: ProgressPhase::Done,
            current_item: String::new(),
            completed_bytes: total,
            total_bytes: total,
            speed_bps: speed,
            eta_secs: Some(0),
            message,
        });
        self.last_emit = Some(Instant::now());
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum UrlScheme {
    Http,
    Https,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedUrl {
    scheme: UrlScheme,
    host: String,
    port: u16,
    path_and_query: String,
    raw: String,
}

impl ParsedUrl {
    fn parse(raw: &str) -> Result<Self, DownloadError> {
        let invalid = |reason: &str| DownloadError::InvalidUrl {
            url: raw.to_owned(),
            reason: reason.to_owned(),
        };

        if raw.is_empty()
            || raw
                .bytes()
                .any(|b| b.is_ascii_control() || b == b' ' || b == b'\t')
        {
            return Err(invalid(
                "URL must not be empty or contain whitespace/control chars",
            ));
        }

        let (scheme, rest) = if let Some(r) = strip_prefix_ascii_ci(raw, "http://") {
            (UrlScheme::Http, r)
        } else if let Some(r) = strip_prefix_ascii_ci(raw, "https://") {
            (UrlScheme::Https, r)
        } else {
            return Err(invalid("URL scheme must be http:// or https://"));
        };

        // Strip any URL fragment.
        let rest = rest.split('#').next().unwrap_or(rest);

        let (authority, path_and_query) = match rest.find(['/', '?']) {
            Some(idx) => {
                let (auth, tail) = rest.split_at(idx);
                let pq = if tail.starts_with('?') {
                    format!("/{tail}")
                } else {
                    tail.to_owned()
                };
                (auth, pq)
            }
            None => (rest, "/".to_owned()),
        };

        if authority.is_empty() {
            return Err(invalid("missing host"));
        }
        if authority.contains('@') {
            return Err(invalid("userinfo in URL is not supported"));
        }

        let default_port = match scheme {
            UrlScheme::Http => 80,
            UrlScheme::Https => 443,
        };

        let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
            let close = after_open
                .find(']')
                .ok_or_else(|| invalid("unterminated IPv6 host bracket"))?;
            let host = &after_open[..close];
            if host.is_empty() {
                return Err(invalid("empty IPv6 host"));
            }
            let port_part = &after_open[close + 1..];
            let port = if port_part.is_empty() {
                default_port
            } else if let Some(p) = port_part.strip_prefix(':') {
                p.parse::<u16>()
                    .map_err(|_| invalid("invalid TCP port number"))?
            } else {
                return Err(invalid("unexpected characters after IPv6 host"));
            };
            (host.to_owned(), port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            if h.is_empty() || h.contains(':') {
                return Err(invalid("invalid host:port syntax"));
            }
            let port = p
                .parse::<u16>()
                .map_err(|_| invalid("invalid TCP port number"))?;
            (h.to_owned(), port)
        } else {
            (authority.to_owned(), default_port)
        };

        if host.is_empty() || port == 0 {
            return Err(invalid("host must be non-empty and port must be > 0"));
        }

        Ok(Self {
            scheme,
            host,
            port,
            path_and_query,
            raw: raw.to_owned(),
        })
    }

    fn host_header(&self) -> String {
        let is_default_port = matches!(
            (self.scheme, self.port),
            (UrlScheme::Http, 80) | (UrlScheme::Https, 443)
        );
        let formatted_host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if is_default_port {
            formatted_host
        } else {
            format!("{formatted_host}:{}", self.port)
        }
    }

    fn resolve_redirect(&self, location: &str) -> Result<Self, DownloadError> {
        let loc = location.trim();
        if loc.is_empty() {
            return Err(DownloadError::InvalidUrl {
                url: location.to_owned(),
                reason: "redirect Location header must not be empty".to_owned(),
            });
        }

        // Detect any RFC 3986 scheme prefix (`scheme:`) before '/', '?', or '#'.
        if let Some(scheme) = extract_uri_scheme(loc) {
            if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
                return Self::parse(loc);
            }
            return Err(DownloadError::InvalidUrl {
                url: loc.to_owned(),
                reason: format!("unsupported redirect URL scheme '{scheme}:'"),
            });
        }

        let scheme_str = match self.scheme {
            UrlScheme::Http => "http",
            UrlScheme::Https => "https",
        };

        if let Some(schemeless) = loc.strip_prefix("//") {
            return Self::parse(&format!("{scheme_str}://{schemeless}"));
        }

        let base_origin = format!("{scheme_str}://{}", self.host_header());
        let loc_no_frag = loc.split('#').next().unwrap_or(loc);

        let path_only = self
            .path_and_query
            .split('?')
            .next()
            .unwrap_or(&self.path_and_query);

        if loc_no_frag.is_empty() {
            return Self::parse(&format!("{base_origin}{}", self.path_and_query));
        }

        if loc_no_frag.starts_with('?') {
            let normalized = remove_dot_segments(path_only);
            return Self::parse(&format!("{base_origin}{normalized}{loc_no_frag}"));
        }

        let (raw_path, query) = match loc_no_frag.find('?') {
            Some(idx) => (&loc_no_frag[..idx], Some(&loc_no_frag[idx..])),
            None => (loc_no_frag, None),
        };

        let merged_path = if raw_path.starts_with('/') {
            raw_path.to_owned()
        } else {
            let dir = match path_only.rfind('/') {
                Some(idx) => &path_only[..=idx],
                None => "/",
            };
            format!("{dir}{raw_path}")
        };

        let normalized = remove_dot_segments(&merged_path);
        let query_suffix = query.unwrap_or("");
        Self::parse(&format!("{base_origin}{normalized}{query_suffix}"))
    }
}

/// Extracts an RFC 3986 URI scheme (`[A-Za-z][A-Za-z0-9+.-]*:`) if one appears
/// before any `/`, `?`, or `#` delimiter.
fn extract_uri_scheme(s: &str) -> Option<&str> {
    let prefix_end = s.find(['/', '?', '#']).unwrap_or(s.len());
    let prefix = &s[..prefix_end];
    let colon_pos = prefix.find(':')?;
    let scheme = &prefix[..colon_pos];
    let mut bytes = scheme.bytes();
    let first = bytes.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) {
        Some(scheme)
    } else {
        None
    }
}

/// Normalizes `.` and `..` path segments according to RFC 3986 §5.2.4.
fn remove_dot_segments(path: &str) -> String {
    let mut input = path;
    let mut output: Vec<&str> = Vec::new();
    let mut trailing_slash = false;

    while !input.is_empty() {
        if let Some(rest) = input.strip_prefix("../") {
            input = rest;
            trailing_slash = false;
        } else if let Some(rest) = input.strip_prefix("./") {
            input = rest;
            trailing_slash = false;
        } else if let Some(rest) = input.strip_prefix("/./") {
            input = &input[2..];
            let _ = rest;
            trailing_slash = true;
        } else if input == "/." {
            input = "";
            trailing_slash = true;
        } else if let Some(rest) = input.strip_prefix("/../") {
            input = &input[3..];
            let _ = rest;
            output.pop();
            trailing_slash = true;
        } else if input == "/.." {
            input = "";
            output.pop();
            trailing_slash = true;
        } else if input == "." || input == ".." {
            input = "";
            trailing_slash = false;
        } else {
            let trimmed = input.strip_prefix('/').unwrap_or(input);
            match trimmed.find('/') {
                Some(idx) => {
                    let seg = &trimmed[..idx];
                    if !seg.is_empty() {
                        output.push(seg);
                    }
                    input = &trimmed[idx..];
                    trailing_slash = true;
                }
                None => {
                    if !trimmed.is_empty() {
                        output.push(trimmed);
                    }
                    input = "";
                    trailing_slash = false;
                }
            }
        }
    }

    if output.is_empty() {
        "/".to_owned()
    } else {
        let mut res = String::new();
        for seg in &output {
            res.push('/');
            res.push_str(seg);
        }
        if trailing_slash {
            res.push('/');
        }
        res
    }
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

struct TransferResult {
    resumed: bool,
}

#[allow(clippy::too_many_arguments)]
fn download_http_url<F: FnMut(ProgressEvent)>(
    item: &DownloadItem,
    initial_url: &ParsedUrl,
    part_path: &Path,
    initial_offset: u64,
    cumulative_bytes_downloaded: &mut u64,
    controller: &DownloadController,
    options: &DownloadOptions,
    tracker: &mut ProgressTracker<F>,
) -> Result<TransferResult, DownloadError> {
    let mut offset = initial_offset;
    let mut resumed_overall = initial_offset > 0;
    let mut retried_after_416 = false;
    let mut post_pause_reconnects = 0usize;

    loop {
        let mut current_url = initial_url.clone();
        let mut redirect_count = 0usize;

        let step_result = loop {
            check_control_state(controller, tracker, &item.filename, ProgressPhase::Packs)?;

            if current_url.scheme == UrlScheme::Https {
                let res = download_https_via_curl(
                    item,
                    &current_url.raw,
                    part_path,
                    offset,
                    cumulative_bytes_downloaded,
                    controller,
                    options,
                    tracker,
                )?;
                return Ok(TransferResult {
                    resumed: resumed_overall && res.resumed,
                });
            }

            let stream = connect_with_timeout(
                &current_url.host,
                current_url.port,
                options.timeout,
                controller,
            )?;
            let poll_timeout = SOCKET_POLL_TIMEOUT.min(options.timeout);
            stream.set_read_timeout(Some(poll_timeout))?;
            stream.set_write_timeout(Some(options.timeout))?;

            let mut request = format!(
                "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: pergamon-imager/0.1\r\nAccept: */*\r\nConnection: close\r\n",
                current_url.path_and_query,
                current_url.host_header()
            );
            if offset > 0 {
                request.push_str(&format!("Range: bytes={offset}-\r\n"));
            }
            request.push_str("\r\n");

            let mut stream = stream;
            stream.write_all(request.as_bytes())?;
            stream.flush()?;

            let mut reader = BufReader::with_capacity(IO_CHUNK_BYTES, stream);
            let response = read_http_response_head(
                &mut reader,
                &current_url.raw,
                &item.filename,
                controller,
                options.timeout,
                tracker,
            )?;

            match response.status {
                301 | 302 | 303 | 307 | 308 => {
                    if redirect_count == MAX_REDIRECTS {
                        return Err(DownloadError::TooManyRedirects {
                            url: current_url.raw,
                        });
                    }
                    redirect_count += 1;
                    let location =
                        response
                            .header("location")
                            .ok_or_else(|| DownloadError::HttpProtocol {
                                url: current_url.raw.clone(),
                                reason: format!(
                                    "HTTP {} redirect missing Location header",
                                    response.status
                                ),
                            })?;
                    current_url = current_url.resolve_redirect(location)?;
                    continue;
                }
                206 => {
                    if offset == 0 {
                        return Err(DownloadError::HttpProtocol {
                            url: current_url.raw,
                            reason: "received unexpected 206 Partial Content without Range request"
                                .to_owned(),
                        });
                    }
                    let content_range = response.header("content-range").ok_or_else(|| {
                        DownloadError::HttpProtocol {
                            url: current_url.raw.clone(),
                            reason: "206 Partial Content missing Content-Range header".to_owned(),
                        }
                    })?;
                    let parsed_range = parse_content_range(content_range).ok_or_else(|| {
                        DownloadError::HttpProtocol {
                            url: current_url.raw.clone(),
                            reason: format!("malformed Content-Range header '{content_range}'"),
                        }
                    })?;
                    if parsed_range.start != offset {
                        return Err(DownloadError::HttpProtocol {
                            url: current_url.raw,
                            reason: format!(
                                "Content-Range start {} does not match requested offset {offset}",
                                parsed_range.start
                            ),
                        });
                    }
                    if item.size_bytes > 0
                        && let Some(total) = parsed_range.total
                        && total != item.size_bytes
                    {
                        return Err(DownloadError::SizeMismatch {
                            item: item.id.clone(),
                            source_url: current_url.raw,
                            expected: item.size_bytes,
                            actual: total,
                        });
                    }

                    if item.size_bytes > 0
                        && !response.is_chunked()
                        && let Some(content_len) = response.content_length(&current_url.raw)?
                        && content_len > item.size_bytes.saturating_sub(offset)
                    {
                        return Err(DownloadError::SizeMismatch {
                            item: item.id.clone(),
                            source_url: current_url.raw,
                            expected: item.size_bytes,
                            actual: offset.saturating_add(content_len),
                        });
                    }

                    let mut part_file = open_part_for_append(part_path, &item.id)?;
                    let outcome = stream_response_body(
                        item,
                        &mut reader,
                        &response,
                        &mut part_file,
                        offset,
                        &current_url.raw,
                        cumulative_bytes_downloaded,
                        controller,
                        options.timeout,
                        tracker,
                    );
                    break (true, part_file, outcome);
                }
                200 => {
                    if item.size_bytes > 0
                        && !response.is_chunked()
                        && let Some(content_len) = response.content_length(&current_url.raw)?
                        && content_len > item.size_bytes
                    {
                        return Err(DownloadError::SizeMismatch {
                            item: item.id.clone(),
                            source_url: current_url.raw,
                            expected: item.size_bytes,
                            actual: content_len,
                        });
                    }

                    // Server fell back to full 200 OK; truncate `.part` and reset item offset.
                    resumed_overall = false;
                    tracker.set_current_item_bytes(0);
                    let mut part_file = create_part_file(part_path, &item.id)?;
                    let outcome = stream_response_body(
                        item,
                        &mut reader,
                        &response,
                        &mut part_file,
                        0,
                        &current_url.raw,
                        cumulative_bytes_downloaded,
                        controller,
                        options.timeout,
                        tracker,
                    );
                    break (false, part_file, outcome);
                }
                416 if offset > 0 && !retried_after_416 => {
                    retried_after_416 = true;
                    remove_part_if_regular(part_path, &item.id)?;
                    resumed_overall = false;
                    offset = 0;
                    tracker.set_current_item_bytes(0);
                    continue;
                }
                status => {
                    return Err(DownloadError::HttpStatus {
                        url: current_url.raw,
                        status,
                    });
                }
            }
        };

        let (used_resume, mut part_file, body_result) = step_result;
        match body_result {
            Ok(_) => {
                part_file.sync_all()?;
                return Ok(TransferResult {
                    resumed: resumed_overall && used_resume,
                });
            }
            Err(BodyStreamError::Cancelled) => {
                let _ = part_file.flush();
                return Err(DownloadError::Cancelled);
            }
            Err(BodyStreamError::ReconnectAfterPause { .. })
                if post_pause_reconnects < MAX_POST_PAUSE_RECONNECTS =>
            {
                let _ = part_file.flush();
                drop(part_file);
                post_pause_reconnects += 1;
                let new_len = inspect_regular_file_no_symlink(part_path, &item.id, "part_path")?
                    .map(|m| m.len())
                    .unwrap_or(0);
                if item.size_bytes > 0 && new_len >= item.size_bytes {
                    return Ok(TransferResult {
                        resumed: resumed_overall,
                    });
                }
                offset = new_len;
                tracker.set_current_item_bytes(new_len);
                continue;
            }
            Err(BodyStreamError::ReconnectAfterPause { .. }) => {
                let _ = part_file.flush();
                return Err(DownloadError::Io(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "connection dropped repeatedly after pause/resume",
                )));
            }
            Err(BodyStreamError::Fatal(err)) => {
                let _ = part_file.flush();
                return Err(err);
            }
        }
    }
}

fn connect_with_timeout(
    host: &str,
    port: u16,
    timeout: Duration,
    controller: &DownloadController,
) -> Result<TcpStream, DownloadError> {
    if controller.is_cancelled() {
        return Err(DownloadError::Cancelled);
    }
    let addrs: Vec<_> = (host, port).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(DownloadError::Io(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            format!("no addresses resolved for {host}:{port}"),
        )));
    }

    let mut last_err = None;
    for addr in addrs {
        if controller.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }

    Err(DownloadError::Io(last_err.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::ConnectionRefused, "connection failed")
    })))
}

struct HttpResponseHead {
    status: u16,
    headers: Vec<(String, String)>,
}

impl HttpResponseHead {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn is_chunked(&self) -> bool {
        self.headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("transfer-encoding")
                && v.split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
        })
    }

    fn content_length(&self, url: &str) -> Result<Option<u64>, DownloadError> {
        match self.header("content-length") {
            None => Ok(None),
            Some(raw) => {
                raw.trim()
                    .parse::<u64>()
                    .map(Some)
                    .map_err(|_| DownloadError::HttpProtocol {
                        url: url.to_owned(),
                        reason: format!("invalid Content-Length header '{raw}'"),
                    })
            }
        }
    }
}

fn read_http_response_head<R: BufRead, F: FnMut(ProgressEvent)>(
    reader: &mut R,
    url: &str,
    current_item: &str,
    controller: &DownloadController,
    timeout: Duration,
    tracker: &mut ProgressTracker<F>,
) -> Result<HttpResponseHead, DownloadError> {
    let mut total_bytes = 0usize;
    let mut status_line = String::new();
    let mut saw_pause = false;
    let n = read_bounded_line_controlled(
        reader,
        &mut status_line,
        MAX_HEADER_BYTES,
        current_item,
        controller,
        timeout,
        tracker,
        &mut saw_pause,
    )?;
    if n == 0 {
        return Err(DownloadError::HttpProtocol {
            url: url.to_owned(),
            reason: "empty HTTP response (connection closed before status line)".to_owned(),
        });
    }
    total_bytes += n;

    let trimmed = status_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.split_ascii_whitespace();
    let version = parts.next().ok_or_else(|| DownloadError::HttpProtocol {
        url: url.to_owned(),
        reason: format!("malformed HTTP status line '{trimmed}'"),
    })?;
    if !version.starts_with("HTTP/1.") {
        return Err(DownloadError::HttpProtocol {
            url: url.to_owned(),
            reason: format!("unsupported HTTP version '{version}'"),
        });
    }
    let status = parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| DownloadError::HttpProtocol {
            url: url.to_owned(),
            reason: format!("malformed HTTP status code in '{trimmed}'"),
        })?;

    let mut headers = Vec::new();
    for _ in 0..MAX_HEADER_LINES {
        let mut line = String::new();
        let remaining = MAX_HEADER_BYTES.saturating_sub(total_bytes);
        if remaining == 0 {
            return Err(DownloadError::HttpProtocol {
                url: url.to_owned(),
                reason: "HTTP response headers exceeded maximum size".to_owned(),
            });
        }
        let read = read_bounded_line_controlled(
            reader,
            &mut line,
            remaining,
            current_item,
            controller,
            timeout,
            tracker,
            &mut saw_pause,
        )?;
        if read == 0 {
            return Err(DownloadError::HttpProtocol {
                url: url.to_owned(),
                reason: "unexpected EOF while reading HTTP response headers".to_owned(),
            });
        }
        total_bytes += read;

        let header_line = line.trim_end_matches(['\r', '\n']);
        if header_line.is_empty() {
            return Ok(HttpResponseHead { status, headers });
        }
        if let Some((name, value)) = header_line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        } else {
            return Err(DownloadError::HttpProtocol {
                url: url.to_owned(),
                reason: format!("malformed HTTP header line '{header_line}'"),
            });
        }
    }

    Err(DownloadError::HttpProtocol {
        url: url.to_owned(),
        reason: "HTTP response exceeded maximum header count".to_owned(),
    })
}

#[allow(clippy::too_many_arguments)]
fn read_bounded_line_controlled<R: BufRead, F: FnMut(ProgressEvent)>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
    current_item: &str,
    controller: &DownloadController,
    timeout: Duration,
    tracker: &mut ProgressTracker<F>,
    saw_pause: &mut bool,
) -> Result<usize, DownloadError> {
    let mut bytes = Vec::new();
    let mut last_activity = Instant::now();
    loop {
        if check_control_state(controller, tracker, current_item, ProgressPhase::Packs)? {
            *saw_pause = true;
            last_activity = Instant::now();
        }
        let available = match reader.fill_buf() {
            Ok(buf) => {
                last_activity = Instant::now();
                buf
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if last_activity.elapsed() >= timeout {
                    return Err(DownloadError::Io(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out reading HTTP response",
                    )));
                }
                continue;
            }
            Err(err) => return Err(DownloadError::Io(err)),
        };
        if available.is_empty() {
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if bytes.len() + take > max_bytes {
                return Err(DownloadError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP header line exceeded limit",
                )));
            }
            bytes.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        } else {
            let len = available.len();
            if bytes.len() + len > max_bytes {
                return Err(DownloadError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP header line exceeded limit",
                )));
            }
            bytes.extend_from_slice(available);
            reader.consume(len);
        }
    }
    let count = bytes.len();
    let s = String::from_utf8(bytes).map_err(|_| {
        DownloadError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "non-UTF-8 HTTP header line",
        ))
    })?;
    out.push_str(&s);
    Ok(count)
}

struct ContentRange {
    start: u64,
    total: Option<u64>,
}

fn parse_content_range(raw: &str) -> Option<ContentRange> {
    let rest = strip_prefix_ascii_ci(raw.trim(), "bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_str, end_str) = range_part.split_once('-')?;
    let start = start_str.trim().parse::<u64>().ok()?;
    let end = end_str.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total = if total_part.trim() == "*" {
        None
    } else {
        let t = total_part.trim().parse::<u64>().ok()?;
        if end >= t {
            return None;
        }
        Some(t)
    };
    Some(ContentRange { start, total })
}

struct BodyStreamSuccess;

enum BodyStreamError {
    Cancelled,
    ReconnectAfterPause {
        #[allow(dead_code)]
        bytes_written: u64,
    },
    Fatal(DownloadError),
}

fn is_transient_drop(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::TimedOut
    )
}

fn map_controlled_line_error(
    err: DownloadError,
    saw_pause: bool,
    bytes_written: u64,
) -> BodyStreamError {
    match err {
        DownloadError::Cancelled => BodyStreamError::Cancelled,
        DownloadError::Io(ref io_err) if saw_pause && is_transient_drop(io_err) => {
            BodyStreamError::ReconnectAfterPause { bytes_written }
        }
        other => BodyStreamError::Fatal(other),
    }
}

#[allow(clippy::too_many_arguments)]
fn read_body_chunk_controlled<R: Read, W: Write, F: FnMut(ProgressEvent)>(
    reader: &mut R,
    writer: &mut W,
    buf: &mut [u8],
    current_item: &str,
    controller: &DownloadController,
    timeout: Duration,
    tracker: &mut ProgressTracker<F>,
    saw_pause: &mut bool,
    written_so_far: u64,
) -> Result<usize, BodyStreamError> {
    let mut last_activity = Instant::now();
    loop {
        if controller.is_cancelled() {
            let _ = writer.flush();
            return Err(BodyStreamError::Cancelled);
        }
        if controller.is_paused() {
            let _ = writer.flush();
            *saw_pause = true;
            match check_control_state(controller, tracker, current_item, ProgressPhase::Packs) {
                Ok(_) => {
                    last_activity = Instant::now();
                }
                Err(DownloadError::Cancelled) => return Err(BodyStreamError::Cancelled),
                Err(err) => return Err(BodyStreamError::Fatal(err)),
            }
        }

        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if last_activity.elapsed() >= timeout {
                    if *saw_pause {
                        return Err(BodyStreamError::ReconnectAfterPause {
                            bytes_written: written_so_far,
                        });
                    }
                    return Err(BodyStreamError::Fatal(DownloadError::Io(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for HTTP response body",
                    ))));
                }
                continue;
            }
            Err(err) => {
                if *saw_pause && is_transient_drop(&err) {
                    return Err(BodyStreamError::ReconnectAfterPause {
                        bytes_written: written_so_far,
                    });
                }
                return Err(BodyStreamError::Fatal(DownloadError::Io(err)));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_response_body<R: BufRead, W: Write, F: FnMut(ProgressEvent)>(
    item: &DownloadItem,
    reader: &mut R,
    response: &HttpResponseHead,
    writer: &mut W,
    initial_offset: u64,
    url: &str,
    cumulative_bytes_downloaded: &mut u64,
    controller: &DownloadController,
    timeout: Duration,
    tracker: &mut ProgressTracker<F>,
) -> Result<BodyStreamSuccess, BodyStreamError> {
    if response.is_chunked() {
        return stream_chunked_body(
            item,
            reader,
            writer,
            initial_offset,
            url,
            cumulative_bytes_downloaded,
            controller,
            timeout,
            tracker,
        );
    }

    let max_expected_bytes = if item.size_bytes > 0 {
        Some(item.size_bytes.saturating_sub(initial_offset))
    } else {
        None
    };

    let mut buf = [0u8; IO_CHUNK_BYTES];
    let mut written: u64 = 0;
    let mut saw_pause = false;

    let content_len = response
        .content_length(url)
        .map_err(BodyStreamError::Fatal)?;

    if let Some(content_len) = content_len {
        if let Some(max_bytes) = max_expected_bytes
            && content_len > max_bytes
        {
            return Err(BodyStreamError::Fatal(DownloadError::SizeMismatch {
                item: item.id.clone(),
                source_url: url.to_owned(),
                expected: item.size_bytes,
                actual: initial_offset.saturating_add(content_len),
            }));
        }

        let mut remaining = content_len;
        while remaining > 0 {
            let to_read = usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
            let n = read_body_chunk_controlled(
                reader,
                writer,
                &mut buf[..to_read],
                &item.filename,
                controller,
                timeout,
                tracker,
                &mut saw_pause,
                written,
            )?;
            if n == 0 {
                if saw_pause {
                    return Err(BodyStreamError::ReconnectAfterPause {
                        bytes_written: written,
                    });
                }
                return Err(BodyStreamError::Fatal(DownloadError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("connection closed after {written} of {content_len} bytes from {url}"),
                ))));
            }
            writer
                .write_all(&buf[..n])
                .map_err(|e| BodyStreamError::Fatal(DownloadError::Io(e)))?;
            written += n as u64;
            remaining -= n as u64;
            *cumulative_bytes_downloaded = cumulative_bytes_downloaded.saturating_add(n as u64);
            tracker.record_bytes(n as u64);
            tracker.emit_throttled(
                ProgressPhase::Packs,
                &item.filename,
                format!("Downloading {}", item.filename),
            );
        }

        return Ok(BodyStreamSuccess);
    }

    // Close-delimited HTTP/1.x body.
    loop {
        let n = read_body_chunk_controlled(
            reader,
            writer,
            &mut buf,
            &item.filename,
            controller,
            timeout,
            tracker,
            &mut saw_pause,
            written,
        )?;
        if n == 0 {
            break;
        }
        let next_total = written.saturating_add(n as u64);
        if let Some(max_bytes) = max_expected_bytes
            && next_total > max_bytes
        {
            return Err(BodyStreamError::Fatal(DownloadError::SizeMismatch {
                item: item.id.clone(),
                source_url: url.to_owned(),
                expected: item.size_bytes,
                actual: initial_offset.saturating_add(next_total),
            }));
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| BodyStreamError::Fatal(DownloadError::Io(e)))?;
        written = next_total;
        *cumulative_bytes_downloaded = cumulative_bytes_downloaded.saturating_add(n as u64);
        tracker.record_bytes(n as u64);
        tracker.emit_throttled(
            ProgressPhase::Packs,
            &item.filename,
            format!("Downloading {}", item.filename),
        );
    }

    Ok(BodyStreamSuccess)
}

#[allow(clippy::too_many_arguments)]
fn stream_chunked_body<R: BufRead, W: Write, F: FnMut(ProgressEvent)>(
    item: &DownloadItem,
    reader: &mut R,
    writer: &mut W,
    initial_offset: u64,
    url: &str,
    cumulative_bytes_downloaded: &mut u64,
    controller: &DownloadController,
    timeout: Duration,
    tracker: &mut ProgressTracker<F>,
) -> Result<BodyStreamSuccess, BodyStreamError> {
    let max_expected_bytes = if item.size_bytes > 0 {
        Some(item.size_bytes.saturating_sub(initial_offset))
    } else {
        None
    };

    let mut buf = [0u8; IO_CHUNK_BYTES];
    let mut total_written: u64 = 0;
    let mut saw_pause = false;

    loop {
        if controller.is_cancelled() {
            let _ = writer.flush();
            return Err(BodyStreamError::Cancelled);
        }
        if controller.is_paused() {
            let _ = writer.flush();
            saw_pause = true;
            match check_control_state(controller, tracker, &item.filename, ProgressPhase::Packs) {
                Ok(_) => {}
                Err(DownloadError::Cancelled) => return Err(BodyStreamError::Cancelled),
                Err(err) => return Err(BodyStreamError::Fatal(err)),
            }
        }

        let mut size_line = String::new();
        let read = read_bounded_line_controlled(
            reader,
            &mut size_line,
            4096,
            &item.filename,
            controller,
            timeout,
            tracker,
            &mut saw_pause,
        )
        .map_err(|err| map_controlled_line_error(err, saw_pause, total_written))?;
        if read == 0 {
            if saw_pause {
                return Err(BodyStreamError::ReconnectAfterPause {
                    bytes_written: total_written,
                });
            }
            return Err(BodyStreamError::Fatal(DownloadError::HttpProtocol {
                url: url.to_owned(),
                reason: "unexpected EOF while reading chunk size".to_owned(),
            }));
        }

        let trimmed = size_line.trim_end_matches(['\r', '\n']);
        let hex_part = trimmed.split(';').next().unwrap_or("").trim();
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BodyStreamError::Fatal(DownloadError::HttpProtocol {
                url: url.to_owned(),
                reason: format!("invalid chunked transfer size '{trimmed}'"),
            }));
        }
        let chunk_size = u64::from_str_radix(hex_part, 16).map_err(|_| {
            BodyStreamError::Fatal(DownloadError::HttpProtocol {
                url: url.to_owned(),
                reason: format!("invalid chunked transfer size '{trimmed}'"),
            })
        })?;

        if chunk_size == 0 {
            let mut saw_terminator = false;
            for _ in 0..MAX_HEADER_LINES {
                let mut trailer = String::new();
                let n = read_bounded_line_controlled(
                    reader,
                    &mut trailer,
                    4096,
                    &item.filename,
                    controller,
                    timeout,
                    tracker,
                    &mut saw_pause,
                )
                .map_err(|err| map_controlled_line_error(err, saw_pause, total_written))?;
                if n == 0 {
                    if saw_pause {
                        return Err(BodyStreamError::ReconnectAfterPause {
                            bytes_written: total_written,
                        });
                    }
                    return Err(BodyStreamError::Fatal(DownloadError::HttpProtocol {
                        url: url.to_owned(),
                        reason: "unexpected EOF while reading terminating chunked trailer"
                            .to_owned(),
                    }));
                }
                if trailer.trim_end_matches(['\r', '\n']).is_empty() {
                    saw_terminator = true;
                    break;
                }
            }
            if !saw_terminator {
                return Err(BodyStreamError::Fatal(DownloadError::HttpProtocol {
                    url: url.to_owned(),
                    reason: "chunked transfer trailers exceeded maximum line count".to_owned(),
                }));
            }
            return Ok(BodyStreamSuccess);
        }

        let next_total = total_written.saturating_add(chunk_size);
        if let Some(max_bytes) = max_expected_bytes
            && next_total > max_bytes
        {
            return Err(BodyStreamError::Fatal(DownloadError::SizeMismatch {
                item: item.id.clone(),
                source_url: url.to_owned(),
                expected: item.size_bytes,
                actual: initial_offset.saturating_add(next_total),
            }));
        }

        let mut remaining = chunk_size;
        while remaining > 0 {
            let to_read = usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
            let n = read_body_chunk_controlled(
                reader,
                writer,
                &mut buf[..to_read],
                &item.filename,
                controller,
                timeout,
                tracker,
                &mut saw_pause,
                total_written,
            )?;
            if n == 0 {
                if saw_pause {
                    return Err(BodyStreamError::ReconnectAfterPause {
                        bytes_written: total_written,
                    });
                }
                return Err(BodyStreamError::Fatal(DownloadError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("unexpected EOF inside chunked body from {url}"),
                ))));
            }
            writer
                .write_all(&buf[..n])
                .map_err(|e| BodyStreamError::Fatal(DownloadError::Io(e)))?;
            total_written += n as u64;
            remaining -= n as u64;
            *cumulative_bytes_downloaded = cumulative_bytes_downloaded.saturating_add(n as u64);
            tracker.record_bytes(n as u64);
            tracker.emit_throttled(
                ProgressPhase::Packs,
                &item.filename,
                format!("Downloading {}", item.filename),
            );
        }

        let mut crlf = String::new();
        let end_n = read_bounded_line_controlled(
            reader,
            &mut crlf,
            8,
            &item.filename,
            controller,
            timeout,
            tracker,
            &mut saw_pause,
        )
        .map_err(|err| map_controlled_line_error(err, saw_pause, total_written))?;
        if end_n == 0 {
            if saw_pause {
                return Err(BodyStreamError::ReconnectAfterPause {
                    bytes_written: total_written,
                });
            }
            return Err(BodyStreamError::Fatal(DownloadError::HttpProtocol {
                url: url.to_owned(),
                reason: "unexpected EOF waiting for CRLF after chunk data".to_owned(),
            }));
        }
        if !crlf.trim_end_matches(['\r', '\n']).is_empty() {
            return Err(BodyStreamError::Fatal(DownloadError::HttpProtocol {
                url: url.to_owned(),
                reason: "missing CRLF after chunk data".to_owned(),
            }));
        }
    }
}

/// RAII process and worker-thread guard for external `curl` invocations.
///
/// Guarantees that the child process is killed and reaped and that both stdout/stderr
/// worker threads are joined cleanly on normal exit, early error return, or panic.
struct CurlProcessGuard {
    rx: Option<Receiver<io::Result<Vec<u8>>>>,
    child: Option<Child>,
    stdout_thread: Option<thread::JoinHandle<()>>,
    stderr_thread: Option<thread::JoinHandle<String>>,
}

impl CurlProcessGuard {
    fn new(
        child: Child,
        rx: Receiver<io::Result<Vec<u8>>>,
        stdout_thread: thread::JoinHandle<()>,
        stderr_thread: Option<thread::JoinHandle<String>>,
    ) -> Self {
        Self {
            rx: Some(rx),
            child: Some(child),
            stdout_thread: Some(stdout_thread),
            stderr_thread,
        }
    }

    fn recv_timeout(&self, timeout: Duration) -> Result<io::Result<Vec<u8>>, RecvTimeoutError> {
        match &self.rx {
            Some(rx) => rx.recv_timeout(timeout),
            None => Err(RecvTimeoutError::Disconnected),
        }
    }

    fn terminate(&mut self) {
        // Drop channel receiver first so stdout reader thread cannot block in `send()`.
        self.rx.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }

    fn finish(mut self) -> Result<(ExitStatus, String), io::Error> {
        self.rx.take();
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        let status = match self.child.take() {
            Some(mut child) => child.wait()?,
            None => {
                return Err(io::Error::other("curl child already terminated"));
            }
        };
        let stderr = self
            .stderr_thread
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        Ok((status, stderr))
    }
}

impl Drop for CurlProcessGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

enum CurlStepError {
    RangeUnsupported,
    Paused,
    Cancelled,
    Download(DownloadError),
}

#[allow(clippy::too_many_arguments)]
fn download_https_via_curl<F: FnMut(ProgressEvent)>(
    item: &DownloadItem,
    url: &str,
    part_path: &Path,
    initial_offset: u64,
    cumulative_bytes_downloaded: &mut u64,
    controller: &DownloadController,
    options: &DownloadOptions,
    tracker: &mut ProgressTracker<F>,
) -> Result<TransferResult, DownloadError> {
    let mut offset = initial_offset;
    let mut resumed_overall = initial_offset > 0;
    let mut retried_full = false;

    loop {
        check_control_state(controller, tracker, &item.filename, ProgressPhase::Packs)?;

        match run_curl_once(
            item,
            url,
            part_path,
            offset,
            cumulative_bytes_downloaded,
            controller,
            options.timeout,
            tracker,
        ) {
            Ok(res) => {
                return Ok(TransferResult {
                    resumed: resumed_overall && res.resumed,
                });
            }
            Err(CurlStepError::Cancelled) => return Err(DownloadError::Cancelled),
            Err(CurlStepError::Paused) => {
                // Allow range fallback again if a future post-pause `--continue-at` returns exit 33.
                retried_full = false;
                // Wait while paused, then seamlessly resume curl from the updated `.part` offset.
                check_control_state(controller, tracker, &item.filename, ProgressPhase::Packs)?;
                let new_len = inspect_regular_file_no_symlink(part_path, &item.id, "part_path")?
                    .map(|m| m.len())
                    .unwrap_or(0);
                if item.size_bytes > 0 && new_len >= item.size_bytes {
                    return Ok(TransferResult {
                        resumed: resumed_overall,
                    });
                }
                offset = new_len;
                tracker.set_current_item_bytes(new_len);
                continue;
            }
            Err(CurlStepError::RangeUnsupported) if offset > 0 && !retried_full => {
                retried_full = true;
                remove_part_if_regular(part_path, &item.id)?;
                offset = 0;
                resumed_overall = false;
                tracker.set_current_item_bytes(0);
                continue;
            }
            Err(CurlStepError::RangeUnsupported) => {
                return Err(DownloadError::HttpProtocol {
                    url: url.to_owned(),
                    reason: "curl exited with status 33 (range error)".to_owned(),
                });
            }
            Err(CurlStepError::Download(err)) => return Err(err),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_curl_once<F: FnMut(ProgressEvent)>(
    item: &DownloadItem,
    url: &str,
    part_path: &Path,
    initial_offset: u64,
    cumulative_bytes_downloaded: &mut u64,
    controller: &DownloadController,
    timeout: Duration,
    tracker: &mut ProgressTracker<F>,
) -> Result<TransferResult, CurlStepError> {
    let max_remaining = if item.size_bytes > 0 {
        Some(item.size_bytes.saturating_sub(initial_offset))
    } else {
        None
    };

    let timeout_secs = timeout.as_secs().max(1).to_string();
    let max_redirs = MAX_REDIRECTS.to_string();

    let mut cmd = Command::new("curl");
    // `-q` MUST be the very first argument so `~/.curlrc` cannot alter behavior or pollute stdout.
    cmd.arg("-q").args([
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--proto",
        "=http,https",
        "--proto-redir",
        "=http,https",
        "--max-redirs",
        &max_redirs,
        "--connect-timeout",
        &timeout_secs,
        "--speed-time",
        &timeout_secs,
        "--speed-limit",
        "1",
    ]);
    if let Some(max_bytes) = max_remaining {
        let max_filesize = max_bytes.to_string();
        cmd.args(["--max-filesize", &max_filesize]);
    }
    if initial_offset > 0 {
        let offset_str = initial_offset.to_string();
        cmd.args(["--continue-at", &offset_str]);
    }
    cmd.arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            CurlStepError::Download(DownloadError::HttpProtocol {
                url: url.to_owned(),
                reason: "HTTPS downloads require `curl` on PATH (HTTP works natively)".to_owned(),
            })
        } else {
            CurlStepError::Download(DownloadError::Io(err))
        }
    })?;

    let mut stdout = child.stdout.take().ok_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        CurlStepError::Download(DownloadError::HttpProtocol {
            url: url.to_owned(),
            reason: "failed to capture curl stdout pipe".to_owned(),
        })
    })?;

    let stderr_handle = child
        .stderr
        .take()
        .map(|stderr| thread::spawn(move || drain_bounded_stderr(stderr, MAX_CURL_STDERR_BYTES)));

    let (tx, rx) = mpsc::sync_channel::<io::Result<Vec<u8>>>(4);
    let stdout_handle = thread::spawn(move || {
        let mut buf = [0u8; IO_CHUNK_BYTES];
        loop {
            match read_retry_eintr(&mut stdout, &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(Ok(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err));
                    break;
                }
            }
        }
    });

    // RAII guard ensures curl is killed/reaped and threads are joined on any early return or panic.
    let guard = CurlProcessGuard::new(child, rx, stdout_handle, stderr_handle);

    let mut part_file = if initial_offset > 0 {
        open_part_for_append(part_path, &item.id).map_err(CurlStepError::Download)?
    } else {
        create_part_file(part_path, &item.id).map_err(CurlStepError::Download)?
    };

    let poll_slice = SOCKET_POLL_TIMEOUT.min(timeout);
    let mut written: u64 = 0;

    loop {
        if controller.is_cancelled() {
            let _ = part_file.flush();
            return Err(CurlStepError::Cancelled);
        }
        if controller.is_paused() {
            let _ = part_file.flush();
            return Err(CurlStepError::Paused);
        }

        let chunk = match guard.recv_timeout(poll_slice) {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(err)) => {
                let _ = part_file.flush();
                return Err(CurlStepError::Download(DownloadError::Io(err)));
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };

        let n = chunk.len() as u64;
        let next_total = written.saturating_add(n);
        if let Some(max_bytes) = max_remaining
            && next_total > max_bytes
        {
            return Err(CurlStepError::Download(DownloadError::SizeMismatch {
                item: item.id.clone(),
                source_url: url.to_owned(),
                expected: item.size_bytes,
                actual: initial_offset.saturating_add(next_total),
            }));
        }

        part_file
            .write_all(&chunk)
            .map_err(|err| CurlStepError::Download(DownloadError::Io(err)))?;
        written = next_total;
        *cumulative_bytes_downloaded = cumulative_bytes_downloaded.saturating_add(n);
        tracker.record_bytes(n);
        tracker.emit_throttled(
            ProgressPhase::Packs,
            &item.filename,
            format!("Downloading {}", item.filename),
        );
    }

    let (status, stderr) = guard
        .finish()
        .map_err(|err| CurlStepError::Download(DownloadError::Io(err)))?;

    if !status.success() {
        if initial_offset > 0 && status.code() == Some(33) {
            return Err(CurlStepError::RangeUnsupported);
        }
        if status.code() == Some(63) {
            return Err(CurlStepError::Download(DownloadError::SizeMismatch {
                item: item.id.clone(),
                source_url: url.to_owned(),
                expected: item.size_bytes,
                actual: initial_offset.saturating_add(written),
            }));
        }
        return Err(CurlStepError::Download(DownloadError::HttpProtocol {
            url: url.to_owned(),
            reason: format!("curl failed ({status}): {stderr}"),
        }));
    }

    part_file
        .sync_all()
        .map_err(|err| CurlStepError::Download(DownloadError::Io(err)))?;

    Ok(TransferResult {
        resumed: initial_offset > 0,
    })
}

fn drain_bounded_stderr<R: Read>(mut stderr: R, max_bytes: u64) -> String {
    let mut buf = Vec::new();
    {
        let mut limited = (&mut stderr).take(max_bytes);
        let _ = limited.read_to_end(&mut buf);
    }
    let _ = io::copy(&mut stderr, &mut io::sink());
    String::from_utf8_lossy(&buf).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::net::{SocketAddr, TcpListener};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "pergamon-imager-dl-{label}-{}-{nanos}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp mount dir");
            Self { path }
        }

        fn path_str(&self) -> String {
            self.path.to_string_lossy().into_owned()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[derive(Clone)]
    enum MockRoute {
        /// Standard static payload supporting optional `Range: bytes=N-` (`206`).
        Bytes { data: Vec<u8>, support_range: bool },
        /// Streams payload in fixed slices with a per-slice delay (supports `Range`).
        SlowBytes {
            data: Vec<u8>,
            slice_size: usize,
            slice_delay: Duration,
            support_range: bool,
        },
        /// Always serves `200 OK` with `Transfer-Encoding: chunked`.
        Chunked { data: Vec<u8>, chunk_size: usize },
        /// Redirects with given HTTP status to `location`.
        Redirect { status: u16, location: String },
        /// Returns an HTTP error status code (e.g. 500, 503).
        Error { status: u16 },
        /// Sends `Content-Length: data.len()` but closes the socket after `cut_after` bytes.
        TruncatedBytes { data: Vec<u8>, cut_after: usize },
        /// Writes raw HTTP response bytes verbatim.
        Raw { bytes: Vec<u8> },
    }

    type RecordedRequests = Arc<Mutex<Vec<(String, Option<String>)>>>;

    struct MockHttpServer {
        base_url: String,
        request_count: Arc<AtomicUsize>,
        recorded: RecordedRequests,
        shutdown: Arc<AtomicBool>,
        addr: SocketAddr,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockHttpServer {
        fn start(routes: HashMap<String, MockRoute>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock TcpListener");
            let addr = listener.local_addr().expect("mock local_addr");
            listener
                .set_nonblocking(true)
                .expect("set_nonblocking on mock listener");

            let request_count = Arc::new(AtomicUsize::new(0));
            let recorded: RecordedRequests = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(AtomicBool::new(false));

            let rc = Arc::clone(&request_count);
            let rr = Arc::clone(&recorded);
            let sd = Arc::clone(&shutdown);

            let handle = thread::spawn(move || {
                while !sd.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if sd.load(Ordering::Acquire) {
                                break;
                            }
                            let routes_clone = routes.clone();
                            let rc_clone = Arc::clone(&rc);
                            let rr_clone = Arc::clone(&rr);
                            thread::spawn(move || {
                                handle_mock_connection(stream, &routes_clone, &rc_clone, &rr_clone);
                            });
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                base_url: format!("http://{addr}"),
                request_count,
                recorded,
                shutdown,
                addr,
                handle: Some(handle),
            }
        }

        fn url(&self, path: &str) -> String {
            format!("{}{path}", self.base_url)
        }

        fn requests(&self) -> usize {
            self.request_count.load(Ordering::SeqCst)
        }

        fn recorded_ranges(&self) -> Vec<(String, Option<String>)> {
            self.recorded.lock().expect("lock recorded").clone()
        }
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn handle_mock_connection(
        mut stream: TcpStream,
        routes: &HashMap<String, MockRoute>,
        request_count: &AtomicUsize,
        recorded: &RecordedRequests,
    ) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut req_line = String::new();
        if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
            return;
        }
        let path = req_line
            .split_ascii_whitespace()
            .nth(1)
            .unwrap_or("/")
            .to_owned();

        let mut range_header: Option<String> = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':')
                && k.trim().eq_ignore_ascii_case("range")
            {
                range_header = Some(v.trim().to_owned());
            }
        }

        request_count.fetch_add(1, Ordering::SeqCst);
        recorded
            .lock()
            .expect("lock recorded")
            .push((path.clone(), range_header.clone()));

        let Some(route) = routes.get(&path) else {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            return;
        };

        match route {
            MockRoute::Bytes {
                data,
                support_range,
            } => {
                serve_bytes_response(&mut stream, data, *support_range, range_header.as_deref());
            }
            MockRoute::SlowBytes {
                data,
                slice_size,
                slice_delay,
                support_range,
            } => {
                let (slice, header) =
                    prepare_bytes_response(data, *support_range, range_header.as_deref());
                if stream.write_all(header.as_bytes()).is_err() {
                    return;
                }
                for chunk in slice.chunks((*slice_size).max(1)) {
                    if stream.write_all(chunk).is_err() || stream.flush().is_err() {
                        return;
                    }
                    if !slice_delay.is_zero() {
                        thread::sleep(*slice_delay);
                    }
                }
            }
            MockRoute::Chunked { data, chunk_size } => {
                let header =
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                if stream.write_all(header.as_bytes()).is_err() {
                    return;
                }
                for chunk in data.chunks((*chunk_size).max(1)) {
                    let prefix = format!("{:x}\r\n", chunk.len());
                    if stream.write_all(prefix.as_bytes()).is_err()
                        || stream.write_all(chunk).is_err()
                        || stream.write_all(b"\r\n").is_err()
                    {
                        return;
                    }
                }
                let _ = stream.write_all(b"0\r\n\r\n");
            }
            MockRoute::Redirect { status, location } => {
                let resp = format!(
                    "HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            MockRoute::Error { status } => {
                let resp = format!(
                    "HTTP/1.1 {status} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            MockRoute::TruncatedBytes { data, cut_after } => {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let cut = (*cut_after).min(data.len());
                let _ = stream.write_all(&data[..cut]);
                let _ = stream.flush();
            }
            MockRoute::Raw { bytes } => {
                let _ = stream.write_all(bytes);
                let _ = stream.flush();
            }
        }
    }

    fn prepare_bytes_response<'a>(
        data: &'a [u8],
        support_range: bool,
        range_header: Option<&str>,
    ) -> (&'a [u8], String) {
        if support_range
            && let Some(range) = range_header
            && let Some(spec) = range.strip_prefix("bytes=")
            && let Some((start_str, _end_str)) = spec.split_once('-')
            && let Ok(start) = start_str.trim().parse::<usize>()
        {
            if start < data.len() {
                let slice = &data[start..];
                let end = data.len() - 1;
                let total = data.len();
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                return (slice, header);
            } else {
                let header = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                return (&[], header);
            }
        }

        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            data.len()
        );
        (data, header)
    }

    fn serve_bytes_response(
        stream: &mut TcpStream,
        data: &[u8],
        support_range: bool,
        range_header: Option<&str>,
    ) {
        let (slice, header) = prepare_bytes_response(data, support_range, range_header);
        let _ = stream.write_all(header.as_bytes());
        if !slice.is_empty() {
            let _ = stream.write_all(slice);
        }
    }

    fn sample_payload(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i % 251) as u8).wrapping_mul(31))
            .collect()
    }

    fn blake3_hex(bytes: &[u8]) -> String {
        blake3::hash(bytes).to_hex().to_string()
    }

    #[test]
    fn fresh_download_verifies_blake3_and_promotes_atomically() {
        let mount = TempDir::new("fresh");
        let payload = sample_payload(160 * 1024 + 37, 7);
        // Use uppercase BLAKE3 to verify case-insensitive matching.
        let expected_hash = blake3_hex(&payload).to_ascii_uppercase();

        let mut routes = HashMap::new();
        routes.insert(
            "/packs/core.perg".to_owned(),
            MockRoute::Bytes {
                data: payload.clone(),
                support_range: true,
            },
        );
        let server = MockHttpServer::start(routes);

        let request = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "core-pack".to_owned(),
                filename: "core.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash,
                urls: vec![server.url("/packs/core.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };

        let controller = DownloadController::new();
        let mut events = Vec::new();
        let summary = download_vault_items(&request, &controller, |ev| events.push(ev))
            .expect("fresh download must succeed");

        assert_eq!(summary.downloaded_count, 1);
        assert_eq!(summary.resumed_count, 0);
        assert_eq!(summary.skipped_count, 0);
        assert_eq!(summary.bytes_downloaded, payload.len() as u64);
        assert_eq!(summary.outcomes.len(), 1);
        assert_eq!(summary.outcomes[0].disposition, ItemDisposition::Downloaded);

        let dest = mount.path.join("packs").join("core.perg");
        let part = part_path_for(&dest);
        assert!(dest.is_file(), "final destination file must exist");
        assert!(
            !part.exists(),
            "no .part file should remain after promotion"
        );
        assert_eq!(fs::read(&dest).expect("read final file"), payload);

        assert!(
            events.iter().any(|e| e.phase == ProgressPhase::Packs),
            "expected Packs progress event"
        );
        assert!(
            events.iter().any(|e| e.phase == ProgressPhase::Verifying),
            "expected Verifying progress event"
        );
        let last = events.last().expect("at least one progress event");
        assert_eq!(last.phase, ProgressPhase::Done);
        assert_eq!(last.completed_bytes, payload.len() as u64);
        assert_eq!(last.total_bytes, payload.len() as u64);
        assert_eq!(last.eta_secs, Some(0));
    }

    #[test]
    fn resumes_existing_part_file_via_range_206() {
        let mount = TempDir::new("resume-206");
        let payload = sample_payload(150_000, 19);
        let expected_hash = blake3_hex(&payload);
        let prefix_len = 70_000usize;

        let packs_dir = mount.path.join("packs");
        fs::create_dir_all(&packs_dir).expect("create packs dir");
        let dest = packs_dir.join("med.perg");
        let part = part_path_for(&dest);
        fs::write(&part, &payload[..prefix_len]).expect("write preexisting .part");

        let mut routes = HashMap::new();
        routes.insert(
            "/packs/med.perg".to_owned(),
            MockRoute::Bytes {
                data: payload.clone(),
                support_range: true,
            },
        );
        let server = MockHttpServer::start(routes);

        let request = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "med".to_owned(),
                filename: "med.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash,
                urls: vec![server.url("/packs/med.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };

        let controller = DownloadController::new();
        let summary =
            download_vault_items(&request, &controller, |_| {}).expect("range resume must succeed");

        assert_eq!(summary.resumed_count, 1);
        assert_eq!(summary.downloaded_count, 0);
        assert_eq!(
            summary.bytes_downloaded,
            (payload.len() - prefix_len) as u64
        );
        assert_eq!(summary.outcomes[0].disposition, ItemDisposition::Resumed);
        assert_eq!(fs::read(&dest).expect("read final"), payload);
        assert!(!part.exists());

        let ranges = server.recorded_ranges();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].1.as_deref(), Some("bytes=70000-"));
    }

    #[test]
    fn handles_200_ok_fallback_and_oversized_part_cleanly() {
        // Case 1: server ignores Range and returns 200 OK.
        let mount = TempDir::new("resume-200-fallback");
        let payload = sample_payload(90_000, 41);
        let expected_hash = blake3_hex(&payload);

        let packs_dir = mount.path.join("packs");
        fs::create_dir_all(&packs_dir).expect("create packs dir");
        let dest = packs_dir.join("fallback.perg");
        let part = part_path_for(&dest);
        fs::write(&part, &payload[..30_000]).expect("write preexisting .part");

        let mut routes = HashMap::new();
        routes.insert(
            "/fallback.perg".to_owned(),
            MockRoute::Bytes {
                data: payload.clone(),
                support_range: false,
            },
        );
        let server = MockHttpServer::start(routes);

        let request = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "fallback".to_owned(),
                filename: "fallback.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash.clone(),
                urls: vec![server.url("/fallback.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };

        let controller = DownloadController::new();
        let summary = download_vault_items(&request, &controller, |_| {})
            .expect("200 OK fallback must succeed");
        assert_eq!(summary.downloaded_count, 1);
        assert_eq!(summary.bytes_downloaded, payload.len() as u64);
        assert_eq!(fs::read(&dest).expect("read fallback"), payload);
        assert!(!part.exists());

        // Case 2: oversized `.part` is discarded and downloaded from byte 0 without Range.
        let mount2 = TempDir::new("oversized-part");
        let models_dir = mount2.path.join("models");
        fs::create_dir_all(&models_dir).expect("create models dir");
        let dest2 = models_dir.join("keeper.gguf");
        let part2 = part_path_for(&dest2);
        fs::write(&part2, vec![0xAAu8; payload.len() + 4096]).expect("write oversized .part");

        let mut routes2 = HashMap::new();
        routes2.insert(
            "/keeper.gguf".to_owned(),
            MockRoute::Bytes {
                data: payload.clone(),
                support_range: true,
            },
        );
        let server2 = MockHttpServer::start(routes2);

        let request2 = DownloadRequest {
            mount_path: mount2.path_str(),
            items: vec![DownloadItem {
                id: "keeper".to_owned(),
                filename: "keeper.gguf".to_owned(),
                subdir: "models".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash,
                urls: vec![server2.url("/keeper.gguf")],
                torrent: None,
            }],
            enable_p2p: false,
        };

        let summary2 = download_vault_items(&request2, &controller, |_| {})
            .expect("oversized part restart must succeed");
        assert_eq!(summary2.downloaded_count, 1);
        assert_eq!(fs::read(&dest2).expect("read model"), payload);
        assert!(!part2.exists());
        assert_eq!(server2.recorded_ranges()[0].1, None);
    }

    #[test]
    fn skips_already_verified_file_with_zero_http_requests() {
        let mount = TempDir::new("skip-verified");
        let payload = sample_payload(80_000, 53);
        let expected_hash = blake3_hex(&payload);

        let packs_dir = mount.path.join("packs");
        fs::create_dir_all(&packs_dir).expect("create packs dir");
        let dest = packs_dir.join("existing.perg");
        fs::write(&dest, &payload).expect("write already-verified file");

        let mut routes = HashMap::new();
        routes.insert(
            "/existing.perg".to_owned(),
            MockRoute::Bytes {
                data: payload.clone(),
                support_range: true,
            },
        );
        let server = MockHttpServer::start(routes);

        let request = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "existing".to_owned(),
                filename: "existing.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash,
                urls: vec![server.url("/existing.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };

        let controller = DownloadController::new();
        let mut events = Vec::new();
        let summary = download_vault_items(&request, &controller, |ev| events.push(ev))
            .expect("skip verified must succeed");

        assert_eq!(server.requests(), 0, "must perform zero HTTP requests");
        assert_eq!(summary.skipped_count, 1);
        assert_eq!(summary.bytes_downloaded, 0);
        assert_eq!(
            summary.outcomes[0].disposition,
            ItemDisposition::AlreadyVerified
        );
        let last = events.last().expect("done event");
        assert_eq!(last.phase, ProgressPhase::Done);
        assert_eq!(last.completed_bytes, payload.len() as u64);
    }

    #[test]
    fn mirror_failover_on_500_and_corrupted_blake3_succeeds_on_mirror_2() {
        let mount = TempDir::new("failover");
        let good_payload = sample_payload(128 * 1024 + 13, 97);
        let mut corrupt_payload = good_payload.clone();
        corrupt_payload[1024] ^= 0xFF;
        let expected_hash = blake3_hex(&good_payload);

        let mut routes = HashMap::new();
        routes.insert("/m1-500.perg".to_owned(), MockRoute::Error { status: 500 });
        routes.insert(
            "/m1-corrupt.perg".to_owned(),
            MockRoute::Bytes {
                data: corrupt_payload,
                support_range: true,
            },
        );
        routes.insert(
            "/m2-good.perg".to_owned(),
            MockRoute::Bytes {
                data: good_payload.clone(),
                support_range: true,
            },
        );
        let server = MockHttpServer::start(routes);

        // Item 1: mirror 1 returns 500 -> mirror 2 succeeds.
        // Item 2: mirror 1 returns corrupted bytes (BLAKE3 mismatch) -> mirror 2 succeeds.
        let request = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![
                DownloadItem {
                    id: "failover-500".to_owned(),
                    filename: "from-500.perg".to_owned(),
                    subdir: "packs".to_owned(),
                    size_bytes: good_payload.len() as u64,
                    blake3: expected_hash.clone(),
                    urls: vec![server.url("/m1-500.perg"), server.url("/m2-good.perg")],
                    torrent: None,
                },
                DownloadItem {
                    id: "failover-corrupt".to_owned(),
                    filename: "from-corrupt.perg".to_owned(),
                    subdir: "packs".to_owned(),
                    size_bytes: good_payload.len() as u64,
                    blake3: expected_hash,
                    urls: vec![server.url("/m1-corrupt.perg"), server.url("/m2-good.perg")],
                    torrent: None,
                },
            ],
            enable_p2p: false,
        };

        let controller = DownloadController::new();
        let summary = download_vault_items(&request, &controller, |_| {})
            .expect("mirror failover must succeed");

        assert_eq!(summary.downloaded_count, 2);
        assert_eq!(server.requests(), 4);

        let dest1 = mount.path.join("packs").join("from-500.perg");
        let dest2 = mount.path.join("packs").join("from-corrupt.perg");
        assert_eq!(fs::read(&dest1).expect("read dest1"), good_payload);
        assert_eq!(fs::read(&dest2).expect("read dest2"), good_payload);
        assert!(!part_path_for(&dest1).exists());
        assert!(!part_path_for(&dest2).exists());
    }

    #[test]
    fn follows_http_redirect_and_decodes_chunked_response() {
        let mount = TempDir::new("redirect-chunked");
        let payload = sample_payload(100_000, 123);
        let expected_hash = blake3_hex(&payload);

        let mut routes = HashMap::new();
        routes.insert(
            "/old/pack.perg".to_owned(),
            MockRoute::Redirect {
                status: 302,
                location: "/cdn/pack.perg".to_owned(),
            },
        );
        routes.insert(
            "/cdn/pack.perg".to_owned(),
            MockRoute::Chunked {
                data: payload.clone(),
                chunk_size: 16 * 1024,
            },
        );
        let server = MockHttpServer::start(routes);

        let request = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "redirected".to_owned(),
                filename: "pack.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash,
                urls: vec![server.url("/old/pack.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };

        let controller = DownloadController::new();
        let summary = download_vault_items(&request, &controller, |_| {})
            .expect("redirect + chunked must succeed");

        assert_eq!(summary.downloaded_count, 1);
        assert_eq!(server.requests(), 2);
        let dest = mount.path.join("packs").join("pack.perg");
        assert_eq!(fs::read(&dest).expect("read dest"), payload);
    }

    #[test]
    fn rejects_path_traversal_and_invalid_inputs() {
        let mount = TempDir::new("traversal");
        let valid_hash = "0".repeat(64);

        let bad_filenames = [
            "../evil.perg",
            "/etc/passwd",
            "a/b.perg",
            "a\\b.perg",
            "",
            "   ",
            ".",
            "..",
            "evil\0.perg",
            "C:evil.perg",
        ];
        for bad in bad_filenames {
            let res = validate_safe_filename("test", bad);
            assert!(
                matches!(res, Err(DownloadError::InvalidPath { .. })),
                "expected InvalidPath for filename '{bad}', got {res:?}"
            );
        }

        let bad_subdirs = [
            "../packs",
            "/etc",
            "packs/../models",
            "packs\\models",
            "",
            "   ",
            ".",
            "packs/",
            "/packs",
            "packs//models",
            "packs\0evil",
            "C:/packs",
        ];
        for bad in bad_subdirs {
            let res = validate_safe_subdir("test", bad);
            assert!(
                matches!(res, Err(DownloadError::InvalidPath { .. })),
                "expected InvalidPath for subdir '{bad}', got {res:?}"
            );
        }

        // Valid single-segment and nested relative subdirs are accepted.
        assert!(validate_safe_subdir("ok", "packs").is_ok());
        assert!(validate_safe_subdir("ok", "models").is_ok());
        assert!(validate_safe_subdir("ok", "bin").is_ok());
        assert!(validate_safe_subdir("ok", "packs/wikipedia.media").is_ok());

        // End-to-end download_vault_items rejects traversal without touching network/disk.
        let server = MockHttpServer::start(HashMap::new());
        let bad_request = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "evil".to_owned(),
                filename: "../evil.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: 16,
                blake3: valid_hash,
                urls: vec![server.url("/evil.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };
        let controller = DownloadController::new();
        let err = download_vault_items(&bad_request, &controller, |_| {})
            .expect_err("traversal request must fail");
        assert!(matches!(err, DownloadError::InvalidPath { .. }));
        assert_eq!(server.requests(), 0);
        assert!(!mount.path.join("packs").exists());
    }

    #[test]
    fn controller_state_transitions_work_as_expected() {
        let controller = DownloadController::new();
        assert!(!controller.is_paused());
        assert!(!controller.is_cancelled());
        assert!(!controller.is_p2p_enabled());

        controller.pause();
        assert!(controller.is_paused());
        controller.resume();
        assert!(!controller.is_paused());

        controller.set_p2p_enabled(true);
        assert!(controller.is_p2p_enabled());
        controller.set_p2p_enabled(false);
        assert!(!controller.is_p2p_enabled());

        controller.pause();
        controller.cancel();
        assert!(controller.is_paused());
        assert!(controller.is_cancelled());

        controller.reset();
        assert!(!controller.is_paused());
        assert!(!controller.is_cancelled());
    }

    #[test]
    fn live_pause_and_resume_emits_paused_phase_and_completes() {
        let mount = TempDir::new("pause-resume");
        let payload = sample_payload(256 * 1024, 11);
        let expected_hash = blake3_hex(&payload);

        let mut routes = HashMap::new();
        routes.insert(
            "/slow.perg".to_owned(),
            MockRoute::SlowBytes {
                data: payload.clone(),
                slice_size: 32 * 1024,
                slice_delay: Duration::from_millis(15),
                support_range: true,
            },
        );
        let server = MockHttpServer::start(routes);

        let request = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "slow".to_owned(),
                filename: "slow.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash,
                urls: vec![server.url("/slow.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };

        let controller = DownloadController::new();
        let options = DownloadOptions {
            timeout: Duration::from_secs(10),
            progress_interval: Duration::from_millis(1),
        };

        let mut triggered_pause = false;
        let mut saw_paused_event = false;
        let mut unpause_handle: Option<thread::JoinHandle<()>> = None;

        let summary = download_vault_items_with_options(&request, &controller, &options, |ev| {
            if ev.phase == ProgressPhase::Packs && ev.completed_bytes > 0 && !triggered_pause {
                triggered_pause = true;
                controller.pause();
            } else if ev.phase == ProgressPhase::Paused && !saw_paused_event {
                saw_paused_event = true;
                let ctrl = controller.clone();
                unpause_handle = Some(thread::spawn(move || {
                    thread::sleep(Duration::from_millis(60));
                    ctrl.resume();
                }));
            }
        })
        .expect("paused and resumed download must complete");

        if let Some(h) = unpause_handle {
            h.join().expect("join unpause thread");
        }

        assert!(triggered_pause, "expected pause trigger during streaming");
        assert!(saw_paused_event, "expected ProgressPhase::Paused event");
        assert_eq!(summary.downloaded_count, 1);
        let dest = mount.path.join("packs").join("slow.perg");
        assert_eq!(fs::read(&dest).expect("read completed file"), payload);
        assert!(!part_path_for(&dest).exists());
    }

    #[test]
    fn live_cancel_preserves_part_file_and_allows_subsequent_resume() {
        let mount = TempDir::new("cancel-resume");
        let payload = sample_payload(320 * 1024, 71);
        let expected_hash = blake3_hex(&payload);

        let mut routes = HashMap::new();
        routes.insert(
            "/cancel.perg".to_owned(),
            MockRoute::SlowBytes {
                data: payload.clone(),
                slice_size: 32 * 1024,
                slice_delay: Duration::from_millis(15),
                support_range: true,
            },
        );
        let server = MockHttpServer::start(routes);

        let request = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "cancel-item".to_owned(),
                filename: "cancel.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash,
                urls: vec![server.url("/cancel.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };

        let controller = DownloadController::new();
        let options = DownloadOptions {
            timeout: Duration::from_secs(10),
            progress_interval: Duration::from_millis(1),
        };

        let err = download_vault_items_with_options(&request, &controller, &options, |ev| {
            if ev.phase == ProgressPhase::Packs && ev.completed_bytes >= 64 * 1024 {
                controller.cancel();
            }
        })
        .expect_err("cancelled download must return Err(Cancelled)");
        assert!(matches!(err, DownloadError::Cancelled));

        let dest = mount.path.join("packs").join("cancel.perg");
        let part = part_path_for(&dest);
        assert!(!dest.exists(), "final file must not exist after cancel");
        assert!(part.is_file(), ".part must remain on disk for later resume");
        let saved_part_len = fs::metadata(&part).expect("part metadata").len();
        assert!(
            saved_part_len >= 64 * 1024 && saved_part_len < payload.len() as u64,
            "expected partial .part between 64 KiB and full length, got {saved_part_len}"
        );

        // Reset controller and resume from the preserved `.part`.
        controller.reset();
        let summary = download_vault_items_with_options(&request, &controller, &options, |_| {})
            .expect("resume after cancel must succeed");

        assert_eq!(summary.resumed_count, 1);
        assert_eq!(
            summary.bytes_downloaded,
            payload.len() as u64 - saved_part_len
        );
        assert!(dest.is_file());
        assert!(!part.exists());
        assert_eq!(fs::read(&dest).expect("read resumed file"), payload);

        let ranges = server.recorded_ranges();
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges[0].1, None);
        assert_eq!(
            ranges[1].1.as_deref(),
            Some(format!("bytes={saved_part_len}-").as_str())
        );
    }

    #[test]
    fn retries_same_mirror_from_zero_when_preexisting_part_is_corrupt() {
        let mount = TempDir::new("corrupt-part");
        let payload = sample_payload(120_000, 89);
        let expected_hash = blake3_hex(&payload);

        let packs_dir = mount.path.join("packs");
        fs::create_dir_all(&packs_dir).expect("create packs dir");
        let dest = packs_dir.join("heal.perg");
        let part = part_path_for(&dest);
        // Write corrupt bytes into preexisting `.part`.
        fs::write(&part, vec![0xDEu8; 40_000]).expect("write corrupt .part");

        let mut routes = HashMap::new();
        routes.insert(
            "/heal.perg".to_owned(),
            MockRoute::Bytes {
                data: payload.clone(),
                support_range: true,
            },
        );
        let server = MockHttpServer::start(routes);

        let request = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "heal".to_owned(),
                filename: "heal.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash,
                urls: vec![server.url("/heal.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };

        let controller = DownloadController::new();
        let summary = download_vault_items(&request, &controller, |_| {})
            .expect("corrupt .part must self-heal via retry from byte 0");

        assert_eq!(summary.downloaded_count, 1);
        assert_eq!(fs::read(&dest).expect("read healed file"), payload);
        assert!(!part.exists());

        // First request resumed from 40_000 (failed BLAKE3), second request restarted from 0.
        let ranges = server.recorded_ranges();
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges[0].1.as_deref(), Some("bytes=40000-"));
        assert_eq!(ranges[1].1, None);
    }

    #[test]
    fn rejects_windows_reserved_and_trailing_char_names() {
        let reserved_and_trailing = [
            "CON",
            "con.perg",
            "PRN",
            "prn.tar.gz",
            "AUX",
            "aux.bin",
            "NUL",
            "nul.perg",
            "COM1",
            "com9.perg",
            "LPT1",
            "lpt9.gguf",
            "pack.perg ",
            "pack.perg.",
            "trail ",
            "trail.",
        ];
        for bad in reserved_and_trailing {
            assert!(
                matches!(
                    validate_safe_filename("win", bad),
                    Err(DownloadError::InvalidPath { .. })
                ),
                "expected InvalidPath for filename '{bad}'"
            );
            assert!(
                matches!(
                    validate_safe_subdir("win", bad),
                    Err(DownloadError::InvalidPath { .. })
                ),
                "expected InvalidPath for subdir '{bad}'"
            );
            let nested = format!("packs/{bad}");
            assert!(
                matches!(
                    validate_safe_subdir("win", &nested),
                    Err(DownloadError::InvalidPath { .. })
                ),
                "expected InvalidPath for nested subdir '{nested}'"
            );
        }

        // Look-alike normal filenames must remain valid.
        for ok in ["console.perg", "com10.perg", "lpt0.bin", "auxiliary.perg"] {
            assert!(
                validate_safe_filename("ok", ok).is_ok(),
                "expected valid filename '{ok}'"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_at_mount_subdir_dest_and_part_paths() {
        use std::os::unix::fs::symlink;

        let outside = TempDir::new("symlink-outside");
        let payload = sample_payload(16 * 1024, 33);
        let expected_hash = blake3_hex(&payload);
        let outside_file = outside.path.join("secret.txt");
        fs::write(&outside_file, b"do-not-touch").expect("write outside sentinel");

        let mut routes = HashMap::new();
        routes.insert(
            "/pack.perg".to_owned(),
            MockRoute::Bytes {
                data: payload.clone(),
                support_range: true,
            },
        );
        let server = MockHttpServer::start(routes);
        let controller = DownloadController::new();

        // 1. Symlink at mount_path leaf itself.
        let mount_parent = TempDir::new("symlink-mount-parent");
        let symlink_mount = mount_parent.path.join("mount-link");
        symlink(&outside.path, &symlink_mount).expect("create mount symlink");
        let req_mount = DownloadRequest {
            mount_path: symlink_mount.to_string_lossy().into_owned(),
            items: vec![DownloadItem {
                id: "sym-mount".to_owned(),
                filename: "pack.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash.clone(),
                urls: vec![server.url("/pack.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };
        let err = download_vault_items(&req_mount, &controller, |_| {})
            .expect_err("symlink mount_path must fail");
        assert!(matches!(err, DownloadError::InvalidPath { .. }));

        // 2. Symlink at subdir component under mount_path.
        let mount_sub = TempDir::new("symlink-subdir");
        symlink(&outside.path, mount_sub.path.join("packs")).expect("create subdir symlink");
        let req_sub = DownloadRequest {
            mount_path: mount_sub.path_str(),
            items: vec![DownloadItem {
                id: "sym-sub".to_owned(),
                filename: "pack.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash.clone(),
                urls: vec![server.url("/pack.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };
        let err = download_vault_items(&req_sub, &controller, |_| {})
            .expect_err("symlink subdir must fail");
        assert!(matches!(err, DownloadError::InvalidPath { .. }));

        // 3. Symlink at dest_path.
        let mount_dest = TempDir::new("symlink-dest");
        fs::create_dir_all(mount_dest.path.join("packs")).expect("create packs dir");
        symlink(
            &outside_file,
            mount_dest.path.join("packs").join("pack.perg"),
        )
        .expect("create dest symlink");
        let req_dest = DownloadRequest {
            mount_path: mount_dest.path_str(),
            items: vec![DownloadItem {
                id: "sym-dest".to_owned(),
                filename: "pack.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash.clone(),
                urls: vec![server.url("/pack.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };
        let err = download_vault_items(&req_dest, &controller, |_| {})
            .expect_err("symlink dest_path must fail");
        assert!(matches!(err, DownloadError::InvalidPath { .. }));

        // 4. Symlink at part_path.
        let mount_part = TempDir::new("symlink-part");
        fs::create_dir_all(mount_part.path.join("packs")).expect("create packs dir");
        symlink(
            &outside_file,
            mount_part.path.join("packs").join("pack.perg.part"),
        )
        .expect("create part symlink");
        let req_part = DownloadRequest {
            mount_path: mount_part.path_str(),
            items: vec![DownloadItem {
                id: "sym-part".to_owned(),
                filename: "pack.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash,
                urls: vec![server.url("/pack.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };
        let err = download_vault_items(&req_part, &controller, |_| {})
            .expect_err("symlink part_path must fail");
        assert!(matches!(err, DownloadError::InvalidPath { .. }));

        // Sentinel outside mount must remain untouched and zero HTTP requests were sent.
        assert_eq!(
            fs::read(&outside_file).expect("read sentinel"),
            b"do-not-touch"
        );
        assert_eq!(server.requests(), 0);
    }

    #[test]
    fn resolve_redirect_handles_relative_dot_segments_queries_and_rejects_bad_schemes() {
        let base = ParsedUrl::parse("http://127.0.0.1:8080/a/b/old.perg?v=1").expect("parse base");

        // Relative `../` redirect normalizes dot segments.
        let rel = base
            .resolve_redirect("../c/./new.perg?mirror=2")
            .expect("resolve relative ../");
        assert_eq!(rel.path_and_query, "/a/c/new.perg?mirror=2");

        // `?query` redirect preserves normalized `path_only`.
        let qry = base
            .resolve_redirect("?v=2&sig=abc")
            .expect("resolve ?query");
        assert_eq!(qry.path_and_query, "/a/b/old.perg?v=2&sig=abc");

        // Empty Location is rejected.
        assert!(matches!(
            base.resolve_redirect("   "),
            Err(DownloadError::InvalidUrl { .. })
        ));

        // Non-http(s) schemes are rejected.
        for bad in [
            "ftp://example.com/pack.perg",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/plain,hello",
        ] {
            assert!(
                matches!(
                    base.resolve_redirect(bad),
                    Err(DownloadError::InvalidUrl { .. })
                ),
                "expected InvalidUrl for redirect '{bad}'"
            );
        }

        // End-to-end live HTTP test with `../` redirect -> `?query` redirect -> payload.
        let mount = TempDir::new("rel-redirect-live");
        let payload = sample_payload(32 * 1024, 61);
        let expected_hash = blake3_hex(&payload);

        let mut routes = HashMap::new();
        routes.insert(
            "/v1/legacy/pack.perg".to_owned(),
            MockRoute::Redirect {
                status: 302,
                location: "../current/pack.perg".to_owned(),
            },
        );
        routes.insert(
            "/v1/current/pack.perg".to_owned(),
            MockRoute::Redirect {
                status: 302,
                location: "?token=ok".to_owned(),
            },
        );
        routes.insert(
            "/v1/current/pack.perg?token=ok".to_owned(),
            MockRoute::Bytes {
                data: payload.clone(),
                support_range: true,
            },
        );
        let server = MockHttpServer::start(routes);

        let req = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "rel-redir".to_owned(),
                filename: "pack.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash,
                urls: vec![server.url("/v1/legacy/pack.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };
        let controller = DownloadController::new();
        let summary = download_vault_items(&req, &controller, |_| {})
            .expect("relative and query redirects must succeed");
        assert_eq!(summary.downloaded_count, 1);
        assert_eq!(server.requests(), 3);
        assert_eq!(
            fs::read(mount.path.join("packs").join("pack.perg")).expect("read file"),
            payload
        );
    }

    #[test]
    fn rejects_malformed_chunked_plus_size_and_truncated_trailer() {
        let mount = TempDir::new("bad-chunked");
        let payload = b"hello";
        let expected_hash = blake3_hex(payload);

        let mut routes = HashMap::new();
        routes.insert(
            "/plus-chunk.perg".to_owned(),
            MockRoute::Raw {
                bytes: b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n+5\r\nhello\r\n0\r\n\r\n"
                    .to_vec(),
            },
        );
        routes.insert(
            "/eof-trailer.perg".to_owned(),
            MockRoute::Raw {
                bytes: b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n"
                    .to_vec(),
            },
        );
        let server = MockHttpServer::start(routes);
        let controller = DownloadController::new();

        let req_plus = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "plus".to_owned(),
                filename: "plus.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash.clone(),
                urls: vec![server.url("/plus-chunk.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };
        let err_plus = download_vault_items(&req_plus, &controller, |_| {})
            .expect_err("leading '+' chunk size must fail");
        assert!(matches!(err_plus, DownloadError::AllMirrorsFailed { .. }));

        let req_trailer = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "trailer".to_owned(),
                filename: "trailer.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash,
                urls: vec![server.url("/eof-trailer.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };
        let err_trailer = download_vault_items(&req_trailer, &controller, |_| {})
            .expect_err("truncated chunked trailer must fail");
        assert!(matches!(
            err_trailer,
            DownloadError::AllMirrorsFailed { .. }
        ));
    }

    #[test]
    fn mid_transfer_mirror_failover_accounts_bytes_and_preserves_disposition() {
        let mount = TempDir::new("mid-failover-accounting");
        let payload = sample_payload(128 * 1024, 43);
        let expected_hash = blake3_hex(&payload);
        let cut_after = 64 * 1024;

        let mut routes = HashMap::new();
        routes.insert(
            "/m1-trunc.perg".to_owned(),
            MockRoute::TruncatedBytes {
                data: payload.clone(),
                cut_after,
            },
        );
        routes.insert(
            "/m2-range.perg".to_owned(),
            MockRoute::Bytes {
                data: payload.clone(),
                support_range: true,
            },
        );
        let server = MockHttpServer::start(routes);

        // Fresh download (no pre-existing `.part`): mirror 1 writes 64 KiB and drops,
        // mirror 2 finishes the remaining 64 KiB via Range 206.
        // Disposition must remain `Downloaded` and `bytes_downloaded` must be the full 128 KiB.
        let req = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "mid-failover".to_owned(),
                filename: "mid.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: payload.len() as u64,
                blake3: expected_hash,
                urls: vec![server.url("/m1-trunc.perg"), server.url("/m2-range.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };

        let controller = DownloadController::new();
        let summary = download_vault_items(&req, &controller, |_| {})
            .expect("mid-transfer mirror failover must succeed");

        assert_eq!(summary.downloaded_count, 1);
        assert_eq!(summary.resumed_count, 0);
        assert_eq!(summary.outcomes[0].disposition, ItemDisposition::Downloaded);
        assert_eq!(summary.bytes_downloaded, payload.len() as u64);
        assert_eq!(summary.outcomes[0].bytes_downloaded, payload.len() as u64);
        assert_eq!(
            fs::read(mount.path.join("packs").join("mid.perg")).expect("read mid"),
            payload
        );

        let ranges = server.recorded_ranges();
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges[0], ("/m1-trunc.perg".to_owned(), None));
        assert_eq!(
            ranges[1],
            (
                "/m2-range.perg".to_owned(),
                Some(format!("bytes={cut_after}-"))
            )
        );
    }

    #[test]
    fn precancelled_controller_aborts_before_fs_or_network_io() {
        let mount = TempDir::new("precancelled");
        let server = MockHttpServer::start(HashMap::new());
        let controller = DownloadController::new();
        controller.cancel();

        let req = DownloadRequest {
            mount_path: mount.path_str(),
            items: vec![DownloadItem {
                id: "cancelled".to_owned(),
                filename: "core.perg".to_owned(),
                subdir: "packs".to_owned(),
                size_bytes: 64,
                blake3: "0".repeat(64),
                urls: vec![server.url("/core.perg")],
                torrent: None,
            }],
            enable_p2p: false,
        };

        let err = download_vault_items(&req, &controller, |_| {})
            .expect_err("pre-cancelled download must return Err(Cancelled)");
        assert!(matches!(err, DownloadError::Cancelled));
        assert_eq!(server.requests(), 0);
        assert!(!mount.path.join("packs").exists());
    }
}

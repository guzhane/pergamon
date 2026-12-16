//! Existing-stick inspection (resume/add/update packs), pack delta planning,
//! and offline stick-to-stick cloning with streaming 64 KiB BLAKE3 verification.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::download::{
    DownloadController, DownloadError, DownloadItem, IO_CHUNK_BYTES, ProgressEvent, ProgressPhase,
    hash_file_blake3, part_path_for, resolve_item_path, validate_item,
};
use crate::drives::{self, DriveInfo};

/// Minimum interval between throttled progress callback emissions during cloning.
const DEFAULT_CLONE_PROGRESS_INTERVAL: Duration = Duration::from_millis(150);

/// Sleep interval while suspended in a paused state.
const PAUSE_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Number of 64 KiB chunks copied between cooperative async runtime yields (1 MiB).
const YIELD_EVERY_CHUNKS: usize = 16;

/// Summary of an existing mounted Pergamon USB stick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExistingStickInfo {
    pub mount_path: String,
    pub has_pergamon_layout: bool,
    /// Present `.perg` and `.perg-map` pack files under `packs/` (sorted).
    pub installed_packs: Vec<String>,
    /// Incomplete `.part` files found under `packs/` or `models/` (relative paths, sorted).
    pub incomplete_parts: Vec<String>,
    /// Present `.gguf` model files under `models/` (sorted).
    pub installed_models: Vec<String>,
    /// Total existing bytes across detected Pergamon vault files.
    pub used_bytes: u64,
    /// Available free bytes on the filesystem hosting `mount_path` (`0` if unavailable).
    pub free_bytes: u64,
    /// Present `.perg-map` map files under `packs/` (sorted).
    #[serde(default)]
    pub installed_maps: Vec<String>,
    /// Whether the `bin/` runtime directory is present.
    #[serde(default)]
    pub has_bin: bool,
    /// Whether `README.txt` is present at the stick root.
    #[serde(default)]
    pub has_readme: bool,
    /// Whether a `data/` directory (or sibling mounted `PERG-DATA`) is present.
    #[serde(default)]
    pub has_data_dir: bool,
    /// Whether `data/` contains user data files beyond `data/live/pergamon.toml` and SQLite sidecars.
    #[serde(default)]
    pub has_user_data: bool,
    /// Detected `data/` or mounted `PERG-DATA` directory path, if present.
    #[serde(default)]
    pub data_path: Option<String>,
    /// Whether this directory represents a valid Pergamon vault stick.
    #[serde(default)]
    pub is_valid_vault: bool,
    /// Whether at least one incomplete `.part` download can be resumed.
    #[serde(default)]
    pub can_resume: bool,
}

/// An existing file on the stick that matches a desired catalog item's size and BLAKE3 digest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifiedStickItem {
    pub item: DownloadItem,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub blake3_hex: String,
}

/// An incomplete `.part` file on the stick that can be resumed for a desired catalog item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumableStickItem {
    pub item: DownloadItem,
    pub part_path: PathBuf,
    pub existing_part_bytes: u64,
    pub remaining_bytes: u64,
}

/// An extra file present on the stick under `packs/` or `models/` that is not in the
/// desired selection. Reported for user confirmation and never auto-deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovableStickFile {
    /// Relative path under the stick mount (e.g. `"packs/legacy.perg"`).
    pub relative_path: String,
    pub path: PathBuf,
    pub size_bytes: u64,
}

/// Delta plan comparing desired catalog [`DownloadItem`]s against an existing mounted stick.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackDeltaPlan {
    pub mount_path: String,
    /// Desired items already on the stick with verified size and BLAKE3 digest (skipped).
    pub already_verified: Vec<VerifiedStickItem>,
    /// Desired items with an existing `.part` file ready for HTTP Range resume.
    pub resumable: Vec<ResumableStickItem>,
    /// Desired items absent from the stick (or present with corrupt size/digest).
    pub missing: Vec<DownloadItem>,
    /// Extra files under `packs/` or `models/` not in the desired selection (never auto-deleted).
    pub removable: Vec<RemovableStickFile>,
    /// Total bytes already verified on the stick (zero re-download).
    pub bytes_already_verified: u64,
    /// Total remaining bytes to download across `resumable` and `missing` items.
    pub bytes_to_download: u64,
}

impl PackDeltaPlan {
    /// Returns the combined list of items that still need downloading (`resumable` + `missing`).
    #[must_use]
    pub fn items_to_download(&self) -> Vec<DownloadItem> {
        let mut items = Vec::with_capacity(self.resumable.len() + self.missing.len());
        items.extend(self.resumable.iter().map(|r| r.item.clone()));
        items.extend(self.missing.iter().cloned());
        items
    }

    /// Returns `true` when every desired item is already verified on the stick.
    #[must_use]
    pub fn is_up_to_date(&self) -> bool {
        self.resumable.is_empty() && self.missing.is_empty()
    }
}

/// Request to clone an existing Pergamon stick onto a second removable USB drive offline.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CloneRequest {
    pub source_mount_path: String,
    pub target_drive_id: String,
    /// Optional mounted `PERGAMON` directory on the target stick. When omitted and
    /// `target_drive_id` is a mounted directory path, `target_drive_id` is used directly.
    #[serde(default)]
    pub target_mount_path: Option<String>,
    #[serde(default)]
    pub target_capacity_bytes: u64,
    /// Alias for `include_user_data` kept for IPC compatibility.
    #[serde(default)]
    pub copy_personal_data: bool,
    /// Copy user notes / database from `data/` when `true`, while strictly excluding
    /// `data/live/pergamon.toml` (fresh `admin_token` on first boot) and SQLite lock files.
    #[serde(default)]
    pub include_user_data: bool,
}

impl CloneRequest {
    /// Returns `true` if user data under `data/` should be cloned (still strictly excluding
    /// `data/live/pergamon.toml` and SQLite `-wal`/`-shm`/`-journal` sidecars).
    #[must_use]
    pub fn should_copy_user_data(&self) -> bool {
        self.include_user_data || self.copy_personal_data
    }
}

/// Verification record for one file copied during an offline stick clone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClonedFileRecord {
    pub relative_path: String,
    pub size_bytes: u64,
    pub blake3_hex: String,
}

/// Aggregate result returned after an offline stick-to-stick clone succeeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneSummary {
    pub source_mount_path: String,
    pub target_mount_path: String,
    pub files_copied: usize,
    pub bytes_copied: u64,
    pub user_data_copied: bool,
    pub skipped_part_files: usize,
    pub skipped_symlinks: usize,
    pub excluded_files: Vec<String>,
    pub files: Vec<ClonedFileRecord>,
}

/// Errors returned while inspecting, planning updates for, or cloning a Pergamon stick.
#[derive(Debug, Error)]
pub enum CloneError {
    #[error("mount path does not exist: {0}")]
    MountPathNotFound(String),
    #[error("mount path is not a directory: {0}")]
    NotADirectory(String),
    #[error("source mount '{0}' does not contain a valid Pergamon vault layout")]
    InvalidSourceLayout(String),
    #[error("refusing to clone stick onto itself: '{0}'")]
    SameSourceAndTarget(String),
    #[error("source path '{source_path}' and target path '{target_path}' overlap")]
    OverlappingPaths {
        source_path: String,
        target_path: String,
    },
    #[error("unsafe or invalid clone target '{0}': {1}")]
    UnsafeTarget(String, String),
    #[error("target drive '{0}' is not mounted; format and mount PERGAMON before cloning")]
    TargetNotMounted(String),
    #[error(
        "target capacity ({available} bytes) is smaller than required clone size ({required} bytes)"
    )]
    InsufficientTargetCapacity { required: u64, available: u64 },
    #[error("clone operation cancelled by user")]
    Cancelled,
    #[error(
        "BLAKE3 verification failed for cloned file '{path}': expected {expected}, got {actual}"
    )]
    VerificationFailed {
        path: String,
        expected: String,
        actual: String,
    },
    #[error("invalid catalog item: {0}")]
    InvalidItem(#[from] DownloadError),
    #[error("offline stick cloning is not yet implemented")]
    NotImplemented,
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Inspect a mounted directory to determine whether it contains a Pergamon vault
/// and which packs, maps, models, runtime assets, user data, or incomplete `.part`
/// files are present.
pub fn inspect_stick(mount_path: &str) -> Result<ExistingStickInfo, CloneError> {
    let path = Path::new(mount_path);
    validate_non_symlink_mount_dir(path)?;

    let packs_dir = path.join("packs");
    let models_dir = path.join("models");
    let bin_dir = path.join("bin");
    let readme_path = path.join("README.txt");

    let has_packs_dir = is_real_dir(&packs_dir);
    let has_models_dir = is_real_dir(&models_dir);
    let has_bin = is_real_dir(&bin_dir);
    let has_readme = is_real_file(&readme_path);

    let data_dir = locate_data_dir(path);
    let has_data_dir = data_dir.is_some();

    let mut installed_packs = Vec::new();
    let mut installed_maps = Vec::new();
    let mut installed_models = Vec::new();
    let mut incomplete_parts = Vec::new();
    let mut used_bytes = 0u64;

    if has_packs_dir {
        let mut pack_files = Vec::new();
        collect_regular_files_recursive(&packs_dir, Path::new(""), false, &mut pack_files)?;
        for (rel, abs, size) in pack_files {
            used_bytes = used_bytes.saturating_add(size);
            let rel_str = path_to_slash_string(&rel);
            if is_part_filename(&rel_str) {
                incomplete_parts.push(format!("packs/{rel_str}"));
            } else if has_ascii_ext_ignore_case(&abs, "perg") {
                installed_packs.push(rel_str);
            } else if has_ascii_ext_ignore_case(&abs, "perg-map") {
                installed_maps.push(rel_str.clone());
                installed_packs.push(rel_str);
            }
        }
    }

    if has_models_dir {
        let mut model_files = Vec::new();
        collect_regular_files_recursive(&models_dir, Path::new(""), false, &mut model_files)?;
        for (rel, abs, size) in model_files {
            used_bytes = used_bytes.saturating_add(size);
            let rel_str = path_to_slash_string(&rel);
            if is_part_filename(&rel_str) {
                incomplete_parts.push(format!("models/{rel_str}"));
            } else if has_ascii_ext_ignore_case(&abs, "gguf") {
                installed_models.push(rel_str);
            }
        }
    }

    if has_bin {
        let mut bin_files = Vec::new();
        collect_regular_files_recursive(&bin_dir, Path::new(""), false, &mut bin_files)?;
        for (_, _, size) in bin_files {
            used_bytes = used_bytes.saturating_add(size);
        }
    }

    if has_readme && let Ok(meta) = fs::symlink_metadata(&readme_path) {
        used_bytes = used_bytes.saturating_add(meta.len());
    }

    let mut has_user_data = false;
    if let Some(ref ddir) = data_dir {
        let mut data_files = Vec::new();
        collect_regular_files_recursive(ddir, Path::new(""), true, &mut data_files)?;
        for (rel, _, size) in data_files {
            used_bytes = used_bytes.saturating_add(size);
            if !is_excluded_data_relative_path(&rel) {
                has_user_data = true;
            }
        }
    }

    installed_packs.sort();
    installed_maps.sort();
    installed_models.sort();
    incomplete_parts.sort();

    let can_resume = !incomplete_parts.is_empty();
    let has_pergamon_layout = has_packs_dir;
    let is_valid_vault = has_pergamon_layout
        && (!installed_packs.is_empty()
            || !incomplete_parts.is_empty()
            || !installed_models.is_empty()
            || has_bin
            || has_readme);
    let free_bytes = query_free_bytes(path);

    Ok(ExistingStickInfo {
        mount_path: mount_path.to_string(),
        has_pergamon_layout,
        installed_packs,
        incomplete_parts,
        installed_models,
        used_bytes,
        free_bytes,
        installed_maps,
        has_bin,
        has_readme,
        has_data_dir,
        has_user_data,
        data_path: data_dir.map(|p| p.to_string_lossy().to_string()),
        is_valid_vault,
        can_resume,
    })
}

/// Compare desired catalog [`DownloadItem`]s against an existing mounted stick using
/// file size and streaming 64 KiB BLAKE3 verification.
///
/// - Already-verified files are placed in `already_verified` (zero re-download, zero re-flash).
/// - Incomplete `.part` files are placed in `resumable`.
/// - Missing or corrupt files are placed in `missing`.
/// - Extra files on the stick under `packs/` or `models/` not in `desired_items` are reported
///   in `removable` and are NEVER auto-deleted.
pub fn plan_pack_delta(
    mount_path: &Path,
    desired_items: &[DownloadItem],
) -> Result<PackDeltaPlan, CloneError> {
    validate_non_symlink_mount_dir(mount_path)?;

    let mut seen_destinations: HashSet<(String, String)> = HashSet::new();
    let mut desired_rel_paths: HashSet<String> = HashSet::new();
    let mut desired_part_rel_paths: HashSet<String> = HashSet::new();

    for item in desired_items {
        validate_item(item)?;
        let key = (item.subdir.clone(), item.filename.clone());
        if !seen_destinations.insert(key) {
            return Err(CloneError::InvalidItem(DownloadError::InvalidRequest(
                format!(
                    "duplicate destination '{}/{}' in delta plan",
                    item.subdir, item.filename
                ),
            )));
        }
        let rel = format!("{}/{}", item.subdir, item.filename);
        desired_part_rel_paths.insert(format!("{rel}.part"));
        desired_rel_paths.insert(rel);
    }

    let mut already_verified = Vec::new();
    let mut resumable = Vec::new();
    let mut missing = Vec::new();
    let mut bytes_already_verified = 0u64;
    let mut bytes_to_download = 0u64;

    for item in desired_items {
        // Walk `item.subdir` segment-by-segment so symlinked subdirectories are always rejected.
        let subdir_exists = validate_existing_subdir_no_symlinks(mount_path, &item.subdir)?;
        let dest_path = resolve_item_path(mount_path, item)?;
        let part_path = part_path_for(&dest_path);

        if subdir_exists {
            // Reject any symlink or non-regular file occupying destination or `.part` slots.
            validate_safe_target_file_slot(&dest_path, "destination file")?;
            validate_safe_target_file_slot(&part_path, "staging .part file")?;

            // 1. Check whether final destination file exists and matches size + BLAKE3.
            if let Ok(meta) = fs::symlink_metadata(&dest_path)
                && meta.file_type().is_file()
            {
                let existing_len = meta.len();
                if item.size_bytes == 0 || existing_len == item.size_bytes {
                    let actual_hex = hash_file_blake3(&dest_path)?;
                    if actual_hex.eq_ignore_ascii_case(&item.blake3) {
                        bytes_already_verified =
                            bytes_already_verified.saturating_add(existing_len);
                        already_verified.push(VerifiedStickItem {
                            item: item.clone(),
                            path: dest_path,
                            size_bytes: existing_len,
                            blake3_hex: actual_hex,
                        });
                        continue;
                    }
                }
            }

            // 2. Check whether a valid incomplete `.part` file exists for HTTP Range resume.
            if let Ok(meta) = fs::symlink_metadata(&part_path)
                && meta.file_type().is_file()
            {
                let part_len = meta.len();
                if item.size_bytes > 0 && part_len == item.size_bytes {
                    // Full-size `.part`: verify BLAKE3 so corrupt full-size `.part` files
                    // are classified as `missing` with full `item.size_bytes` download cost.
                    let part_hash = hash_file_blake3(&part_path)?;
                    if part_hash.eq_ignore_ascii_case(&item.blake3) {
                        resumable.push(ResumableStickItem {
                            item: item.clone(),
                            part_path,
                            existing_part_bytes: part_len,
                            remaining_bytes: 0,
                        });
                        continue;
                    }
                } else if item.size_bytes == 0 || part_len < item.size_bytes {
                    let remaining_bytes = item.size_bytes.saturating_sub(part_len);
                    bytes_to_download = bytes_to_download.saturating_add(remaining_bytes);
                    resumable.push(ResumableStickItem {
                        item: item.clone(),
                        part_path,
                        existing_part_bytes: part_len,
                        remaining_bytes,
                    });
                    continue;
                }
            }
        }

        // 3. Otherwise the file is missing (or corrupt/oversized) and must be fetched fresh.
        bytes_to_download = bytes_to_download.saturating_add(item.size_bytes);
        missing.push(item.clone());
    }

    // 4. Identify extra files in `packs/` and `models/` not in the desired selection.
    let mut removable = Vec::new();
    for subdir in ["packs", "models"] {
        let root = mount_path.join(subdir);
        if !is_real_dir(&root) {
            continue;
        }
        let mut found = Vec::new();
        collect_regular_files_recursive(&root, Path::new(""), false, &mut found)?;
        for (rel, abs, size) in found {
            let full_rel = format!("{subdir}/{}", path_to_slash_string(&rel));
            if !desired_rel_paths.contains(&full_rel) && !desired_part_rel_paths.contains(&full_rel)
            {
                removable.push(RemovableStickFile {
                    relative_path: full_rel,
                    path: abs,
                    size_bytes: size,
                });
            }
        }
    }
    removable.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

    Ok(PackDeltaPlan {
        mount_path: mount_path.display().to_string(),
        already_verified,
        resumable,
        missing,
        removable,
        bytes_already_verified,
        bytes_to_download,
    })
}

/// Alias for [`plan_pack_delta`]: compute the resume/update delta plan for an existing stick.
pub fn compute_update_plan(
    mount_path: &Path,
    desired_items: &[DownloadItem],
) -> Result<PackDeltaPlan, CloneError> {
    plan_pack_delta(mount_path, desired_items)
}

/// Validate a [`DriveInfo`] candidate before using it as a clone target.
pub fn validate_clone_target_drive(drive: &DriveInfo) -> Result<(), CloneError> {
    if !drives::is_safe_target_drive(drive) {
        return Err(CloneError::UnsafeTarget(
            drive.id.clone(),
            "drive rejected by removable USB system-disk safety guard".to_string(),
        ));
    }
    Ok(())
}

/// Clone an existing Pergamon stick onto a target removable USB drive offline.
///
/// Preserves the signature expected by `commands::start_clone_stick`.
pub async fn clone_stick(request: &CloneRequest) -> Result<(), CloneError> {
    let controller = DownloadController::new();
    clone_stick_with_progress(request, &controller, |_| {})
        .await
        .map(|_| ())
}

/// Clone an existing Pergamon stick onto a target stick offline with zero network access,
/// streaming 64 KiB BLAKE3 verification of every copied file, atomic `.part` promotion,
/// pause/resume/cancel support, and real-time [`ProgressEvent`] notifications.
pub async fn clone_stick_with_progress<F>(
    request: &CloneRequest,
    controller: &DownloadController,
    on_progress: F,
) -> Result<CloneSummary, CloneError>
where
    F: FnMut(ProgressEvent),
{
    let enumerated_drives = drives::list_removable_drives().unwrap_or_default();
    let targets = resolve_and_validate_clone_paths_with_drives(request, &enumerated_drives)?;
    let include_user_data = request.should_copy_user_data();

    let plan = build_clone_manifest(
        &targets.source_dir,
        targets.source_data_dir.as_deref(),
        include_user_data,
        targets.target_data_dir.is_some(),
    )?;
    if request.target_capacity_bytes > 0 && plan.total_bytes > request.target_capacity_bytes {
        return Err(CloneError::InsufficientTargetCapacity {
            required: plan.total_bytes,
            available: request.target_capacity_bytes,
        });
    }

    let mut tracker = CloneProgressTracker::new(
        on_progress,
        plan.total_bytes,
        DEFAULT_CLONE_PROGRESS_INTERVAL,
    );

    if controller.is_cancelled() {
        return Err(CloneError::Cancelled);
    }

    if plan.files.is_empty() {
        tracker.emit_done("Clone complete (no files to copy).".to_string());
        return Ok(CloneSummary {
            source_mount_path: targets.source_dir.display().to_string(),
            target_mount_path: targets.target_dir.display().to_string(),
            files_copied: 0,
            bytes_copied: 0,
            user_data_copied: false,
            skipped_part_files: plan.skipped_part_files,
            skipped_symlinks: plan.skipped_symlinks,
            excluded_files: plan.excluded_files,
            files: Vec::new(),
        });
    }

    tracker.emit_immediate(
        ProgressPhase::Cloning,
        &plan.files[0].relative_path,
        format!("Starting offline clone of {} file(s)...", plan.files.len()),
    );
    tracker.resume_timer();

    let mut copied_records = Vec::with_capacity(plan.files.len());
    let mut total_copied_bytes = 0u64;

    for entry in &plan.files {
        let copy_root = if entry.route_to_target_data_dir {
            targets
                .target_data_dir
                .as_deref()
                .unwrap_or(targets.target_dir.as_path())
        } else {
            targets.target_dir.as_path()
        };
        let result = copy_and_verify_file(entry, copy_root, controller, &mut tracker).await;
        match result {
            Ok(record) => {
                total_copied_bytes = total_copied_bytes.saturating_add(record.size_bytes);
                copied_records.push(record);
            }
            Err(CloneError::Cancelled) => return Err(CloneError::Cancelled),
            Err(err) => {
                tracker.emit_immediate(ProgressPhase::Error, &entry.relative_path, err.to_string());
                return Err(err);
            }
        }
    }

    tracker.pause_timer();
    let done_msg = format!(
        "Cloned and verified {} file(s) ({} bytes) offline.",
        copied_records.len(),
        total_copied_bytes
    );
    tracker.emit_done(done_msg);

    Ok(CloneSummary {
        source_mount_path: targets.source_dir.display().to_string(),
        target_mount_path: targets.target_dir.display().to_string(),
        files_copied: copied_records.len(),
        bytes_copied: total_copied_bytes,
        user_data_copied: include_user_data && plan.has_user_data_files,
        skipped_part_files: plan.skipped_part_files,
        skipped_symlinks: plan.skipped_symlinks,
        excluded_files: plan.excluded_files,
        files: copied_records,
    })
}

// ============================================================================
// Internal validation, manifest building, and verified copy primitives
// ============================================================================

struct CloneFilePlan {
    src_path: PathBuf,
    relative_path: String,
    target_relative_path: PathBuf,
    route_to_target_data_dir: bool,
}

struct CloneManifest {
    files: Vec<CloneFilePlan>,
    total_bytes: u64,
    has_user_data_files: bool,
    skipped_part_files: usize,
    skipped_symlinks: usize,
    excluded_files: Vec<String>,
}

struct ResolvedCloneTargets {
    source_dir: PathBuf,
    target_dir: PathBuf,
    source_data_dir: Option<PathBuf>,
    target_data_dir: Option<PathBuf>,
}

struct ResolvedTargetMount {
    mount_dir: PathBuf,
    matched_drive: Option<DriveInfo>,
}

fn resolve_and_validate_clone_paths_with_drives(
    request: &CloneRequest,
    enumerated_drives: &[DriveInfo],
) -> Result<ResolvedCloneTargets, CloneError> {
    if request.source_mount_path.trim().is_empty() || request.source_mount_path.contains('\0') {
        return Err(CloneError::MountPathNotFound(
            request.source_mount_path.clone(),
        ));
    }

    let source_raw = Path::new(&request.source_mount_path);
    validate_non_symlink_mount_dir(source_raw)?;

    // Require source to have a Pergamon vault layout (`packs/` directory).
    if !is_real_dir(&source_raw.join("packs")) {
        return Err(CloneError::InvalidSourceLayout(
            request.source_mount_path.clone(),
        ));
    }

    let canon_source = fs::canonicalize(source_raw)?;
    let resolved_target = resolve_target_mount_dir_with_drives(
        request,
        source_raw,
        &canon_source,
        enumerated_drives,
    )?;
    let target_raw = resolved_target.mount_dir;

    // Reject symlink leaves on `target_raw` BEFORE canonicalizing so a symlink target can
    // never redirect writes outside the intended mount path.
    if let Ok(target_meta) = fs::symlink_metadata(&target_raw)
        && target_meta.file_type().is_symlink()
    {
        return Err(CloneError::UnsafeTarget(
            target_raw.display().to_string(),
            "target mount path must not be a symlink".to_string(),
        ));
    }

    // Reject protected OS system directories before touching anything.
    if is_protected_target_dir(&target_raw) {
        return Err(CloneError::UnsafeTarget(
            target_raw.display().to_string(),
            "target path points to a protected system directory".to_string(),
        ));
    }

    // Canonicalize target (even if it does not exist yet) to strictly block self-cloning
    // or cloning into a subdirectory / ancestor directory of source.
    let canon_target = canonicalize_best_effort(&target_raw)?;

    if is_protected_target_dir(&canon_target) {
        return Err(CloneError::UnsafeTarget(
            canon_target.display().to_string(),
            "canonical target path points to a protected system directory".to_string(),
        ));
    }

    check_no_path_overlap(&canon_source, &canon_target)?;
    validate_non_symlink_mount_dir(&target_raw)?;

    // Resolve source and target `data/` / sibling `PERG-DATA` roots when `include_user_data` is enabled.
    let include_user_data = request.should_copy_user_data();
    let source_data_dir = if include_user_data {
        if let Some(src_data_raw) = locate_data_dir_with_drives(source_raw, enumerated_drives) {
            validate_non_symlink_mount_dir(&src_data_raw)?;
            let canon_src_data = fs::canonicalize(&src_data_raw)?;
            check_no_path_overlap(&canon_src_data, &canon_target)?;
            Some(canon_src_data)
        } else {
            None
        }
    } else {
        None
    };

    let target_data_dir = if include_user_data {
        resolve_target_sibling_data_dir(
            &target_raw,
            &canon_source,
            source_data_dir.as_deref(),
            resolved_target.matched_drive.as_ref(),
            enumerated_drives,
        )?
    } else {
        None
    };

    Ok(ResolvedCloneTargets {
        source_dir: canon_source,
        target_dir: canon_target,
        source_data_dir,
        target_data_dir,
    })
}

fn check_no_path_overlap(a: &Path, b: &Path) -> Result<(), CloneError> {
    if a == b {
        return Err(CloneError::SameSourceAndTarget(a.display().to_string()));
    }
    if b.starts_with(a) || a.starts_with(b) {
        return Err(CloneError::OverlappingPaths {
            source_path: a.display().to_string(),
            target_path: b.display().to_string(),
        });
    }
    Ok(())
}

fn resolve_target_sibling_data_dir(
    target_raw: &Path,
    canon_source: &Path,
    canon_source_data: Option<&Path>,
    matched_target_drive: Option<&DriveInfo>,
    enumerated_drives: &[DriveInfo],
) -> Result<Option<PathBuf>, CloneError> {
    let target_drive =
        matched_target_drive.or_else(|| find_drive_for_mount(target_raw, enumerated_drives));

    let candidate = if let Some(drive) = target_drive {
        find_sibling_perg_data_on_drive(target_raw, drive)
    } else if target_raw
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("PERGAMON"))
    {
        target_raw
            .parent()
            .map(|p| p.join("PERG-DATA"))
            .filter(|p| fs::symlink_metadata(p).is_ok())
    } else {
        None
    };

    let Some(cand) = candidate else {
        return Ok(None);
    };

    // Validate no symlink leaf and must be a real directory.
    let meta = fs::symlink_metadata(&cand)?;
    if meta.file_type().is_symlink() {
        return Err(CloneError::UnsafeTarget(
            cand.display().to_string(),
            "target PERG-DATA path must not be a symlink".to_string(),
        ));
    }
    if !meta.file_type().is_dir() {
        return Err(CloneError::UnsafeTarget(
            cand.display().to_string(),
            "target PERG-DATA path is not a directory".to_string(),
        ));
    }

    if is_protected_target_dir(&cand) {
        return Err(CloneError::UnsafeTarget(
            cand.display().to_string(),
            "target PERG-DATA path points to a protected system directory".to_string(),
        ));
    }

    let canon_target_data = fs::canonicalize(&cand)?;
    if is_protected_target_dir(&canon_target_data) {
        return Err(CloneError::UnsafeTarget(
            canon_target_data.display().to_string(),
            "canonical target PERG-DATA path points to a protected system directory".to_string(),
        ));
    }

    check_no_path_overlap(canon_source, &canon_target_data)?;
    if let Some(src_data) = canon_source_data {
        check_no_path_overlap(src_data, &canon_target_data)?;
    }

    Ok(Some(canon_target_data))
}

fn resolve_target_mount_dir_with_drives(
    request: &CloneRequest,
    source_raw: &Path,
    canon_source: &Path,
    enumerated_drives: &[DriveInfo],
) -> Result<ResolvedTargetMount, CloneError> {
    let drive_id = request.target_drive_id.trim();
    if drive_id.contains('\0') {
        return Err(CloneError::UnsafeTarget(
            request.target_drive_id.clone(),
            "target drive identifier contains NUL byte".to_string(),
        ));
    }

    let explicit_mount = request
        .target_mount_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(mp) = explicit_mount
        && mp.contains('\0')
    {
        return Err(CloneError::UnsafeTarget(
            mp.to_string(),
            "target mount path contains NUL byte".to_string(),
        ));
    }

    if is_block_device_like(drive_id) {
        // Always enforce whole-disk + system-disk safety on block devices.
        let resolved_dev = drives::validate_target_device_path(drive_id)
            .map_err(|e| CloneError::UnsafeTarget(drive_id.to_string(), e.to_string()))?;

        // If removable drive enumeration reports this disk, also enforce `is_safe_target_drive`,
        // block self-cloning onto the same physical stick, and validate mount ownership.
        let matched_drive = enumerated_drives
            .iter()
            .find(|d| {
                drives::is_same_or_partition_of(&d.id, &resolved_dev)
                    || drives::is_same_or_partition_of(&d.id, drive_id)
            })
            .cloned();

        if let Some(ref drive) = matched_drive {
            validate_clone_target_drive(drive)?;

            // Reject self-cloning when `source_mount_path` resides on `matched_drive`.
            if mount_resides_on_drive(source_raw, Some(canon_source), drive) {
                return Err(CloneError::SameSourceAndTarget(
                    canon_source.display().to_string(),
                ));
            }

            if let Some(mp) = explicit_mount {
                if is_excluded_perg_partition_mount(mp) {
                    return Err(CloneError::UnsafeTarget(
                        mp.to_string(),
                        "explicit target mount path points to a reserved PERG-EFI/PERG-SYS/PERG-DATA partition"
                            .to_string(),
                    ));
                }
                if !mount_belongs_to_drive(Path::new(mp), drive) {
                    return Err(CloneError::UnsafeTarget(
                        mp.to_string(),
                        format!(
                            "explicit target mount path does not belong to target drive '{}'",
                            drive.id
                        ),
                    ));
                }
                return Ok(ResolvedTargetMount {
                    mount_dir: PathBuf::from(mp),
                    matched_drive,
                });
            }

            if let Some(perg_mp) = select_pergamon_mount_from_drive(drive) {
                return Ok(ResolvedTargetMount {
                    mount_dir: perg_mp,
                    matched_drive,
                });
            }

            return Err(CloneError::TargetNotMounted(resolved_dev));
        }

        if let Some(mp) = explicit_mount {
            return Ok(ResolvedTargetMount {
                mount_dir: PathBuf::from(mp),
                matched_drive: None,
            });
        }

        return Err(CloneError::TargetNotMounted(resolved_dev));
    }

    if let Some(mp) = explicit_mount {
        let matched_drive = find_drive_for_mount(Path::new(mp), enumerated_drives).cloned();
        if let Some(ref drive) = matched_drive {
            validate_clone_target_drive(drive)?;
            if mount_resides_on_drive(source_raw, Some(canon_source), drive) {
                return Err(CloneError::SameSourceAndTarget(
                    canon_source.display().to_string(),
                ));
            }
        }
        return Ok(ResolvedTargetMount {
            mount_dir: PathBuf::from(mp),
            matched_drive,
        });
    }

    if !drive_id.is_empty() {
        let target_path = PathBuf::from(drive_id);
        let matched_drive = find_drive_for_mount(&target_path, enumerated_drives).cloned();
        if let Some(ref drive) = matched_drive {
            validate_clone_target_drive(drive)?;
            if mount_resides_on_drive(source_raw, Some(canon_source), drive) {
                return Err(CloneError::SameSourceAndTarget(
                    canon_source.display().to_string(),
                ));
            }
        }
        return Ok(ResolvedTargetMount {
            mount_dir: target_path,
            matched_drive,
        });
    }

    Err(CloneError::UnsafeTarget(
        String::new(),
        "target drive or mount path must not be empty".to_string(),
    ))
}

/// Select the `PERGAMON` data partition mount point from an enumerated drive's mount points:
/// 1. Filter out `PERG-EFI*`, `PERG-SYS*`, and `PERG-DATA*` mounts (and protected system dirs).
/// 2. Prefer a mount whose basename matches `"PERGAMON"` case-insensitively as exact name or
///    disambiguated prefix (`"PERGAMON 1"`, `"PERGAMON1"`, `"PERGAMON_1"`, `"PERGAMON-1"`).
/// 3. Otherwise fall back to the first non-`PERG-*` volume root (e.g. Windows `E:\`).
fn select_pergamon_mount_from_drive(drive: &DriveInfo) -> Option<PathBuf> {
    let candidates: Vec<&str> = drive
        .mount_points
        .iter()
        .map(String::as_str)
        .filter(|mp| !mp.trim().is_empty())
        .filter(|mp| !is_excluded_perg_partition_mount(mp))
        .filter(|mp| !is_protected_target_dir(Path::new(mp)))
        .collect();

    if let Some(perg_mp) = candidates.iter().find(|&&mp| is_pergamon_mount_name(mp)) {
        return Some(PathBuf::from(perg_mp));
    }

    candidates
        .iter()
        .find(|&&mp| {
            mount_basename(mp).is_none_or(|name| !name.to_ascii_uppercase().starts_with("PERG-"))
        })
        .map(PathBuf::from)
}

fn mount_basename(mp: &str) -> Option<&str> {
    let trimmed = mp.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    // Windows drive roots like `E:` (after trimming `\`) have no directory basename.
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        return None;
    }
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|seg| !seg.is_empty())
}

fn matches_label_prefix(name: &str, label_upper: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let Some(rest) = upper.strip_prefix(label_upper) else {
        return false;
    };
    rest.is_empty()
        || rest.starts_with(' ')
        || rest.starts_with('_')
        || rest.starts_with('-')
        || rest.as_bytes()[0].is_ascii_digit()
}

fn is_pergamon_mount_name(mp: &str) -> bool {
    mount_basename(mp).is_some_and(|name| matches_label_prefix(name, "PERGAMON"))
}

fn is_perg_data_mount_name(mp: &str) -> bool {
    mount_basename(mp).is_some_and(|name| matches_label_prefix(name, "PERG-DATA"))
}

fn is_excluded_perg_partition_mount(mp: &str) -> bool {
    mount_basename(mp).is_some_and(|name| {
        matches_label_prefix(name, "PERG-EFI")
            || matches_label_prefix(name, "PERG-SYS")
            || matches_label_prefix(name, "PERG-DATA")
    })
}

fn find_drive_for_mount<'a>(
    mount_path: &Path,
    enumerated_drives: &'a [DriveInfo],
) -> Option<&'a DriveInfo> {
    enumerated_drives
        .iter()
        .find(|d| mount_belongs_to_drive(mount_path, d))
}

fn mount_belongs_to_drive(path: &Path, drive: &DriveInfo) -> bool {
    let canon_path = fs::canonicalize(path).ok();
    drive.mount_points.iter().any(|mp| {
        let mp_path = Path::new(mp);
        if paths_equal_normalized(path, mp_path) {
            return true;
        }
        if let (Some(cp), Ok(cmp)) = (&canon_path, fs::canonicalize(mp_path))
            && cp == &cmp
        {
            return true;
        }
        false
    })
}

fn mount_resides_on_drive(path: &Path, canon_path: Option<&Path>, drive: &DriveInfo) -> bool {
    drive.mount_points.iter().any(|mp| {
        let mp_path = Path::new(mp);
        if paths_equal_normalized(path, mp_path) || path.starts_with(mp_path) {
            return true;
        }
        if let Some(cp) = canon_path {
            if cp == mp_path || cp.starts_with(mp_path) {
                return true;
            }
            if let Ok(cmp) = fs::canonicalize(mp_path)
                && (cp == cmp || cp.starts_with(&cmp))
            {
                return true;
            }
        }
        false
    })
}

fn paths_equal_normalized(a: &Path, b: &Path) -> bool {
    let sa = a.to_string_lossy();
    let sb = b.to_string_lossy();
    let na = if sa.len() > 1 {
        sa.trim_end_matches(['/', '\\'])
    } else {
        sa.as_ref()
    };
    let nb = if sb.len() > 1 {
        sb.trim_end_matches(['/', '\\'])
    } else {
        sb.as_ref()
    };
    na == nb
}

fn is_block_device_like(value: &str) -> bool {
    value.starts_with("/dev/") || value.starts_with(r"\\.\")
}

fn is_protected_target_dir(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }

    let normalized = if trimmed.len() > 1 {
        trimmed.trim_end_matches(['/', '\\'])
    } else {
        trimmed
    };

    const EXACT_PROTECTED: &[&str] = &[
        "/",
        "/boot",
        "/boot/efi",
        "/usr",
        "/var",
        "/home",
        "/run/live/medium",
        "/etc",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/proc",
        "/sys",
        "/dev",
        "/root",
        "/System",
        "/Library",
        r"C:",
        r"C:\",
        r"C:\Windows",
    ];
    if EXACT_PROTECTED
        .iter()
        .any(|p| normalized.eq_ignore_ascii_case(p))
    {
        return true;
    }

    const PREFIX_PROTECTED: &[&str] = &[
        "/boot/",
        "/usr/",
        "/etc/",
        "/proc/",
        "/sys/",
        "/dev/",
        "/run/live/medium/",
        "/System/",
        r"C:\Windows\",
    ];
    let lower = normalized.to_ascii_lowercase();
    PREFIX_PROTECTED
        .iter()
        .any(|prefix| lower.starts_with(&prefix.to_ascii_lowercase()))
}

fn canonicalize_best_effort(path: &Path) -> Result<PathBuf, CloneError> {
    if path.exists() {
        return Ok(fs::canonicalize(path)?);
    }

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    let mut existing = abs.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent;
    }

    let mut base = if existing.exists() {
        fs::canonicalize(existing)?
    } else {
        existing.to_path_buf()
    };

    for seg in tail.into_iter().rev() {
        if seg == ".." {
            base.pop();
        } else if seg != "." {
            base.push(seg);
        }
    }
    Ok(base)
}

fn build_clone_manifest(
    source_dir: &Path,
    source_data_dir: Option<&Path>,
    include_user_data: bool,
    route_data_to_target_perg_data: bool,
) -> Result<CloneManifest, CloneError> {
    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    let mut skipped_part_files = 0usize;
    let mut skipped_symlinks = 0usize;
    let mut excluded_files = Vec::new();
    let mut has_user_data_files = false;

    // 1. Root `README.txt` (skip if symlink).
    let readme_path = source_dir.join("README.txt");
    if let Ok(meta) = fs::symlink_metadata(&readme_path) {
        if meta.file_type().is_symlink() {
            skipped_symlinks += 1;
        } else if meta.file_type().is_file() {
            let size = meta.len();
            total_bytes = total_bytes.saturating_add(size);
            files.push(CloneFilePlan {
                src_path: readme_path,
                relative_path: "README.txt".to_string(),
                target_relative_path: PathBuf::from("README.txt"),
                route_to_target_data_dir: false,
            });
        }
    }

    // 2. Runtime & corpus directories: `bin/`, `models/`, `packs/`.
    for top in ["bin", "models", "packs"] {
        let top_dir = source_dir.join(top);
        if let Ok(meta) = fs::symlink_metadata(&top_dir) {
            if meta.file_type().is_symlink() {
                skipped_symlinks += 1;
                continue;
            }
            if !meta.file_type().is_dir() {
                continue;
            }
        } else {
            continue;
        }

        let mut dir_entries = Vec::new();
        scan_dir_for_clone(
            &top_dir,
            Path::new(""),
            false,
            &mut dir_entries,
            &mut skipped_part_files,
            &mut skipped_symlinks,
            &mut excluded_files,
        )?;
        dir_entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (rel, src_path, size) in dir_entries {
            total_bytes = total_bytes.saturating_add(size);
            let rel_str = format!("{top}/{}", path_to_slash_string(&rel));
            let target_rel = Path::new(top).join(&rel);
            files.push(CloneFilePlan {
                src_path,
                relative_path: rel_str,
                target_relative_path: target_rel,
                route_to_target_data_dir: false,
            });
        }
    }

    // 3. Optional `data/` directory (ONLY when `include_user_data == true`; NEVER copy
    //    `data/live/pergamon.toml`, top-level `lost+found`, or SQLite `-wal`/`-shm`/`-journal` sidecars).
    if include_user_data && let Some(data_root) = source_data_dir {
        let mut data_entries = Vec::new();
        scan_dir_for_clone(
            data_root,
            Path::new(""),
            true,
            &mut data_entries,
            &mut skipped_part_files,
            &mut skipped_symlinks,
            &mut excluded_files,
        )?;
        data_entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (rel, src_path, size) in data_entries {
            has_user_data_files = true;
            total_bytes = total_bytes.saturating_add(size);
            let rel_str = format!("data/{}", path_to_slash_string(&rel));
            let target_rel = if route_data_to_target_perg_data {
                rel
            } else {
                Path::new("data").join(&rel)
            };
            files.push(CloneFilePlan {
                src_path,
                relative_path: rel_str,
                target_relative_path: target_rel,
                route_to_target_data_dir: route_data_to_target_perg_data,
            });
        }
    }

    excluded_files.sort();

    Ok(CloneManifest {
        files,
        total_bytes,
        has_user_data_files,
        skipped_part_files,
        skipped_symlinks,
        excluded_files,
    })
}

fn scan_dir_for_clone(
    dir: &Path,
    rel_prefix: &Path,
    is_data_tree: bool,
    out: &mut Vec<(PathBuf, PathBuf, u64)>,
    skipped_part_files: &mut usize,
    skipped_symlinks: &mut usize,
    excluded_files: &mut Vec<String>,
) -> Result<(), CloneError> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();

        // Never descend into root-owned ext4 `lost+found` at the root of `data/` / `PERG-DATA`.
        if is_data_tree
            && rel_prefix.as_os_str().is_empty()
            && name_str.eq_ignore_ascii_case("lost+found")
        {
            continue;
        }

        let rel = if rel_prefix.as_os_str().is_empty() {
            PathBuf::from(&file_name)
        } else {
            rel_prefix.join(&file_name)
        };
        let abs = entry.path();
        let meta = fs::symlink_metadata(&abs)?;
        let ftype = meta.file_type();

        if ftype.is_symlink() {
            *skipped_symlinks += 1;
            continue;
        }
        if ftype.is_dir() {
            scan_dir_for_clone(
                &abs,
                &rel,
                is_data_tree,
                out,
                skipped_part_files,
                skipped_symlinks,
                excluded_files,
            )?;
            continue;
        }
        if !ftype.is_file() {
            continue;
        }

        if is_part_filename(&name_str) {
            *skipped_part_files += 1;
            continue;
        }

        if is_data_tree && is_excluded_data_relative_path(&rel) {
            excluded_files.push(format!("data/{}", path_to_slash_string(&rel)));
            continue;
        }

        out.push((rel, abs, meta.len()));
    }
    Ok(())
}

async fn copy_and_verify_file<F: FnMut(ProgressEvent)>(
    entry: &CloneFilePlan,
    target_root: &Path,
    controller: &DownloadController,
    tracker: &mut CloneProgressTracker<F>,
) -> Result<ClonedFileRecord, CloneError> {
    wait_if_paused_or_cancelled(
        controller,
        tracker,
        &entry.relative_path,
        ProgressPhase::Cloning,
    )
    .await?;

    // Walk and create subdirectories segment-by-segment under `target_root`, rejecting
    // any symlink, non-directory, or non-normal path component.
    let dest_path = ensure_safe_target_parent_dir(target_root, &entry.target_relative_path)?;
    let part_path = part_path_for(&dest_path);

    // Reject symlinks or non-regular files at destination and `.part` paths before writing.
    validate_safe_target_file_slot(&dest_path, "destination file")?;
    validate_safe_target_file_slot(&part_path, "staging .part file")?;

    // Remove any stale regular `.part` file so `create_new(true)` (`O_CREAT | O_EXCL`)
    // guarantees we never follow a symlink raced into `part_path`.
    if let Ok(meta) = fs::symlink_metadata(&part_path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(CloneError::UnsafeTarget(
                part_path.display().to_string(),
                "refusing to overwrite symlinked or non-regular staging .part file".to_string(),
            ));
        }
        fs::remove_file(&part_path)?;
    }

    tracker.emit_immediate(
        ProgressPhase::Cloning,
        &entry.relative_path,
        format!("Copying {}...", entry.relative_path),
    );

    // Pass 1: Stream 64 KiB chunks from source -> compute source BLAKE3 -> write target `.part`.
    let src_perms = fs::symlink_metadata(&entry.src_path)?.permissions();
    let mut src_file = File::open(&entry.src_path)?;
    let mut dst_part = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)?;

    let mut src_hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; IO_CHUNK_BYTES];
    let mut copied_this_file = 0u64;
    let mut chunks_since_yield = 0usize;

    loop {
        if let Err(err) = wait_if_paused_or_cancelled(
            controller,
            tracker,
            &entry.relative_path,
            ProgressPhase::Cloning,
        )
        .await
        {
            drop(dst_part);
            remove_regular_file_if_present(&part_path);
            return Err(err);
        }

        let n = match read_retry_eintr(&mut src_file, &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                drop(dst_part);
                remove_regular_file_if_present(&part_path);
                return Err(CloneError::Io(e));
            }
        };

        src_hasher.update(&buf[..n]);
        if let Err(e) = dst_part.write_all(&buf[..n]) {
            drop(dst_part);
            remove_regular_file_if_present(&part_path);
            return Err(CloneError::Io(e));
        }

        copied_this_file = copied_this_file.saturating_add(n as u64);
        tracker.advance_bytes(n as u64, &entry.relative_path);

        chunks_since_yield += 1;
        if chunks_since_yield >= YIELD_EVERY_CHUNKS {
            chunks_since_yield = 0;
            tokio::task::yield_now().await;
        }
    }

    if let Err(e) = dst_part.flush().and_then(|()| dst_part.sync_all()) {
        drop(dst_part);
        remove_regular_file_if_present(&part_path);
        return Err(CloneError::Io(e));
    }
    drop(dst_part);
    drop(src_file);

    let src_hash = src_hasher.finalize();
    let src_hex = src_hash.to_hex().to_string();

    // Pass 2: Read back target `.part` in 64 KiB chunks and verify BLAKE3 matches source digest.
    tracker.pause_timer();
    tracker.emit_immediate(
        ProgressPhase::Verifying,
        &entry.relative_path,
        format!("Verifying BLAKE3 for {}...", entry.relative_path),
    );

    validate_existing_regular_file(&part_path, "staging .part file")?;
    let mut verify_file = File::open(&part_path)?;
    let mut dst_hasher = blake3::Hasher::new();
    chunks_since_yield = 0;

    loop {
        if let Err(err) = wait_if_paused_or_cancelled(
            controller,
            tracker,
            &entry.relative_path,
            ProgressPhase::Verifying,
        )
        .await
        {
            drop(verify_file);
            remove_regular_file_if_present(&part_path);
            return Err(err);
        }

        let n = match read_retry_eintr(&mut verify_file, &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                drop(verify_file);
                remove_regular_file_if_present(&part_path);
                return Err(CloneError::Io(e));
            }
        };
        dst_hasher.update(&buf[..n]);

        chunks_since_yield += 1;
        if chunks_since_yield >= YIELD_EVERY_CHUNKS {
            chunks_since_yield = 0;
            tokio::task::yield_now().await;
        }
    }
    drop(verify_file);

    let dst_hash = dst_hasher.finalize();
    if dst_hash != src_hash {
        remove_regular_file_if_present(&part_path);
        return Err(CloneError::VerificationFailed {
            path: entry.relative_path.clone(),
            expected: src_hex,
            actual: dst_hash.to_hex().to_string(),
        });
    }

    // Pass 3: Re-validate both slots, atomically promote `.part` to final destination,
    // and clean up `.part` if promotion fails.
    if let Err(err) = atomic_promote_part(&part_path, &dest_path) {
        remove_regular_file_if_present(&part_path);
        return Err(err);
    }
    let _ = fs::set_permissions(&dest_path, src_perms);

    tracker.resume_timer();
    Ok(ClonedFileRecord {
        relative_path: entry.relative_path.clone(),
        size_bytes: copied_this_file,
        blake3_hex: src_hex,
    })
}

fn atomic_promote_part(part_path: &Path, dest_path: &Path) -> Result<(), CloneError> {
    validate_existing_regular_file(part_path, "staging .part file")?;
    validate_safe_target_file_slot(dest_path, "destination file")?;

    #[cfg(windows)]
    if let Err(first_err) = fs::rename(part_path, dest_path) {
        match fs::symlink_metadata(dest_path) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_symlink() || !ft.is_file() {
                    return Err(CloneError::UnsafeTarget(
                        dest_path.display().to_string(),
                        "refusing to overwrite symlinked or non-regular destination file"
                            .to_string(),
                    ));
                }
                let mut perms = meta.permissions();
                if perms.readonly() {
                    perms.set_readonly(false);
                    fs::set_permissions(dest_path, perms)?;
                }
                fs::remove_file(dest_path)?;
                fs::rename(part_path, dest_path)?;
            }
            Err(_) => return Err(CloneError::Io(first_err)),
        }
    }

    #[cfg(not(windows))]
    fs::rename(part_path, dest_path)?;

    #[cfg(unix)]
    if let Some(parent) = dest_path.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }

    Ok(())
}

/// Reject missing, symlinked, or non-directory mount paths without following symlinks.
fn validate_non_symlink_mount_dir(path: &Path) -> Result<(), CloneError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(CloneError::MountPathNotFound(path.display().to_string()));
        }
        Err(e) => return Err(CloneError::Io(e)),
    };
    if meta.file_type().is_symlink() {
        return Err(CloneError::UnsafeTarget(
            path.display().to_string(),
            "mount path must not be a symlink".to_string(),
        ));
    }
    if !meta.file_type().is_dir() {
        return Err(CloneError::NotADirectory(path.display().to_string()));
    }
    Ok(())
}

/// Walk `rel_path` under `target_root` segment-by-segment, rejecting non-normal components,
/// symlinks, and non-directories, creating missing parent directories along the way, and
/// returning the validated destination file path.
fn ensure_safe_target_parent_dir(
    target_root: &Path,
    rel_path: &Path,
) -> Result<PathBuf, CloneError> {
    let mut segments = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(seg) => segments.push(seg),
            _ => {
                return Err(CloneError::UnsafeTarget(
                    rel_path.display().to_string(),
                    "target relative path contains disallowed non-normal component".to_string(),
                ));
            }
        }
    }

    let Some((file_name, parent_segs)) = segments.split_last() else {
        return Err(CloneError::UnsafeTarget(
            rel_path.display().to_string(),
            "target relative path must not be empty".to_string(),
        ));
    };

    let mut cur = target_root.to_path_buf();
    for seg in parent_segs {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_symlink() {
                    return Err(CloneError::UnsafeTarget(
                        cur.display().to_string(),
                        "refusing to traverse symlinked target subdirectory".to_string(),
                    ));
                }
                if !ft.is_dir() {
                    return Err(CloneError::UnsafeTarget(
                        cur.display().to_string(),
                        "target subdirectory path exists and is not a directory".to_string(),
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&cur)?;
                let created_meta = fs::symlink_metadata(&cur)?;
                if created_meta.file_type().is_symlink() || !created_meta.file_type().is_dir() {
                    return Err(CloneError::UnsafeTarget(
                        cur.display().to_string(),
                        "created target subdirectory is not a real directory".to_string(),
                    ));
                }
            }
            Err(e) => return Err(CloneError::Io(e)),
        }
    }

    Ok(cur.join(file_name))
}

/// Walk `subdir` under `mount_path` segment-by-segment without creating directories.
/// Returns `Ok(true)` if every segment exists and is a real directory, `Ok(false)` if a
/// segment does not exist yet, and `Err(CloneError::UnsafeTarget)` if any segment is a
/// symlink, non-directory, or non-normal component.
fn validate_existing_subdir_no_symlinks(
    mount_path: &Path,
    subdir: &str,
) -> Result<bool, CloneError> {
    let mut cur = mount_path.to_path_buf();
    let mut saw_segment = false;

    for comp in Path::new(subdir).components() {
        let Component::Normal(seg) = comp else {
            return Err(CloneError::UnsafeTarget(
                subdir.to_string(),
                "subdirectory path contains disallowed non-normal component".to_string(),
            ));
        };
        saw_segment = true;
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_symlink() {
                    return Err(CloneError::UnsafeTarget(
                        cur.display().to_string(),
                        "refusing to traverse symlinked subdirectory".to_string(),
                    ));
                }
                if !ft.is_dir() {
                    return Err(CloneError::UnsafeTarget(
                        cur.display().to_string(),
                        "subdirectory path component is not a directory".to_string(),
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(CloneError::Io(e)),
        }
    }

    if !saw_segment {
        return Err(CloneError::UnsafeTarget(
            subdir.to_string(),
            "subdirectory path must not be empty".to_string(),
        ));
    }

    Ok(true)
}

/// Verify that `path`, if it exists, is a regular non-symlink file.
fn validate_safe_target_file_slot(path: &Path, role: &str) -> Result<(), CloneError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let ft = meta.file_type();
            if ft.is_symlink() {
                return Err(CloneError::UnsafeTarget(
                    path.display().to_string(),
                    format!("refusing to access or overwrite symlinked {role}"),
                ));
            }
            if !ft.is_file() {
                return Err(CloneError::UnsafeTarget(
                    path.display().to_string(),
                    format!("existing {role} is not a regular file"),
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(CloneError::Io(e)),
    }
}

/// Verify that `path` exists and is a regular non-symlink file.
fn validate_existing_regular_file(path: &Path, role: &str) -> Result<(), CloneError> {
    let meta = fs::symlink_metadata(path)?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(CloneError::UnsafeTarget(
            path.display().to_string(),
            format!("refusing to use symlinked {role}"),
        ));
    }
    if !ft.is_file() {
        return Err(CloneError::UnsafeTarget(
            path.display().to_string(),
            format!("{role} is not a regular file"),
        ));
    }
    Ok(())
}

fn remove_regular_file_if_present(path: &Path) {
    if is_real_file(path) {
        let _ = fs::remove_file(path);
    }
}

async fn wait_if_paused_or_cancelled<F: FnMut(ProgressEvent)>(
    controller: &DownloadController,
    tracker: &mut CloneProgressTracker<F>,
    current_item: &str,
    resume_phase: ProgressPhase,
) -> Result<(), CloneError> {
    if controller.is_cancelled() {
        return Err(CloneError::Cancelled);
    }

    if controller.is_paused() {
        tracker.pause_timer();
        tracker.emit_immediate(
            ProgressPhase::Paused,
            current_item,
            format!("Paused during {current_item}"),
        );
        while controller.is_paused() {
            if controller.is_cancelled() {
                return Err(CloneError::Cancelled);
            }
            tokio::time::sleep(PAUSE_POLL_INTERVAL).await;
        }
        if controller.is_cancelled() {
            return Err(CloneError::Cancelled);
        }
        tracker.resume_timer();
        tracker.emit_immediate(
            resume_phase,
            current_item,
            format!("Resumed {current_item}"),
        );
    }

    Ok(())
}

/// Progress tracker for throttled real-time [`ProgressEvent`] emission during cloning.
struct CloneProgressTracker<F: FnMut(ProgressEvent)> {
    callback: F,
    total_bytes: u64,
    completed_bytes: u64,
    active_elapsed: Duration,
    timer_started_at: Option<Instant>,
    last_emit: Option<Instant>,
    emit_interval: Duration,
}

impl<F: FnMut(ProgressEvent)> CloneProgressTracker<F> {
    fn new(callback: F, total_bytes: u64, emit_interval: Duration) -> Self {
        Self {
            callback,
            total_bytes,
            completed_bytes: 0,
            active_elapsed: Duration::ZERO,
            timer_started_at: None,
            last_emit: None,
            emit_interval,
        }
    }

    fn resume_timer(&mut self) {
        if self.timer_started_at.is_none() {
            self.timer_started_at = Some(Instant::now());
        }
    }

    fn pause_timer(&mut self) {
        if let Some(started) = self.timer_started_at.take() {
            self.active_elapsed = self.active_elapsed.saturating_add(started.elapsed());
        }
    }

    fn advance_bytes(&mut self, delta: u64, current_item: &str) {
        self.completed_bytes = self.completed_bytes.saturating_add(delta);
        let should_emit = self
            .last_emit
            .is_none_or(|t| t.elapsed() >= self.emit_interval);
        if should_emit {
            self.emit_immediate(
                ProgressPhase::Cloning,
                current_item,
                format!("Copying {current_item}..."),
            );
        }
    }

    fn emit_immediate(&mut self, phase: ProgressPhase, current_item: &str, message: String) {
        let elapsed = self.total_active_elapsed();
        let speed_bps = if elapsed.as_secs_f64() > 0.001 && self.completed_bytes > 0 {
            (self.completed_bytes as f64 / elapsed.as_secs_f64()) as u64
        } else {
            0
        };
        let remaining = self.total_bytes.saturating_sub(self.completed_bytes);
        let eta_secs = if speed_bps > 0 && remaining > 0 {
            Some(remaining.div_ceil(speed_bps))
        } else if remaining == 0 {
            Some(0)
        } else {
            None
        };

        (self.callback)(ProgressEvent {
            phase,
            current_item: current_item.to_string(),
            completed_bytes: self.completed_bytes,
            total_bytes: self.total_bytes.max(self.completed_bytes),
            speed_bps,
            eta_secs,
            message,
        });
        self.last_emit = Some(Instant::now());
    }

    fn emit_done(&mut self, message: String) {
        self.pause_timer();
        let total = self.total_bytes.max(self.completed_bytes);
        self.completed_bytes = total;
        (self.callback)(ProgressEvent {
            phase: ProgressPhase::Done,
            current_item: String::new(),
            completed_bytes: total,
            total_bytes: total,
            speed_bps: 0,
            eta_secs: Some(0),
            message,
        });
        self.last_emit = Some(Instant::now());
    }

    fn total_active_elapsed(&self) -> Duration {
        match self.timer_started_at {
            Some(started) => self.active_elapsed.saturating_add(started.elapsed()),
            None => self.active_elapsed,
        }
    }
}

// ============================================================================
// Filesystem inspection helpers
// ============================================================================

/// Returns `true` if `rel_under_data` must NEVER be copied onto a cloned stick.
///
/// Strictly excludes:
/// - `live/pergamon.toml` (so every cloned stick generates a fresh `admin_token` on first boot)
/// - ext4 top-level `lost+found` directory and its contents
/// - SQLite WAL / SHM / journal lock sidecar files (`*-wal`, `*-shm`, `*-journal`)
/// - Temporary `.part` files
fn is_excluded_data_relative_path(rel_under_data: &Path) -> bool {
    let parts: Vec<String> = rel_under_data
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();

    if parts.first().is_some_and(|p| p == "lost+found") {
        return true;
    }

    if parts.len() == 2 && parts[0] == "live" && parts[1] == "pergamon.toml" {
        return true;
    }

    if let Some(fname) = parts.last()
        && (fname.ends_with("-wal")
            || fname.ends_with("-shm")
            || fname.ends_with("-journal")
            || fname.ends_with(".part"))
    {
        return true;
    }

    false
}

fn locate_data_dir(mount_path: &Path) -> Option<PathBuf> {
    let enumerated = drives::list_removable_drives().unwrap_or_default();
    locate_data_dir_with_drives(mount_path, &enumerated)
}

fn locate_data_dir_with_drives(
    mount_path: &Path,
    enumerated_drives: &[DriveInfo],
) -> Option<PathBuf> {
    let sibling_perg_data = if let Some(drive) = find_drive_for_mount(mount_path, enumerated_drives)
    {
        find_sibling_perg_data_on_drive(mount_path, drive).filter(|p| is_real_dir(p))
    } else if mount_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("PERGAMON"))
    {
        mount_path
            .parent()
            .map(|p| p.join("PERG-DATA"))
            .filter(|p| is_real_dir(p))
    } else {
        None
    };

    let inline_data = mount_path.join("data");
    let has_inline = is_real_dir(&inline_data);

    // Prefer mounted sibling `PERG-DATA` whenever `mount_path/data` is absent or an empty
    // mountpoint stub (ignoring ext4 `lost+found`).
    if let Some(sibling) = sibling_perg_data
        && (!has_inline || is_dir_empty_ignoring_lost_and_found(&inline_data))
    {
        return Some(sibling);
    }

    if has_inline {
        return Some(inline_data);
    }

    None
}

fn find_sibling_perg_data_on_drive(mount_path: &Path, drive: &DriveInfo) -> Option<PathBuf> {
    let canon_mount = fs::canonicalize(mount_path).ok();
    drive.mount_points.iter().find_map(|mp| {
        if !is_perg_data_mount_name(mp) {
            return None;
        }
        let mp_path = Path::new(mp);
        if paths_equal_normalized(mount_path, mp_path) {
            return None;
        }
        if let (Some(cm), Ok(cmp)) = (&canon_mount, fs::canonicalize(mp_path))
            && cm == &cmp
        {
            return None;
        }
        Some(mp_path.to_path_buf())
    })
}

fn is_dir_empty_ignoring_lost_and_found(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        if !entry
            .file_name()
            .to_string_lossy()
            .eq_ignore_ascii_case("lost+found")
        {
            return false;
        }
    }
    true
}

fn collect_regular_files_recursive(
    dir: &Path,
    rel_prefix: &Path,
    skip_root_lost_and_found: bool,
    out: &mut Vec<(PathBuf, PathBuf, u64)>,
) -> Result<(), CloneError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_name = entry.file_name();
        if skip_root_lost_and_found
            && rel_prefix.as_os_str().is_empty()
            && file_name
                .to_string_lossy()
                .eq_ignore_ascii_case("lost+found")
        {
            continue;
        }
        let abs = entry.path();
        let meta = fs::symlink_metadata(&abs)?;
        let ftype = meta.file_type();
        if ftype.is_symlink() {
            continue;
        }
        let rel = if rel_prefix.as_os_str().is_empty() {
            PathBuf::from(file_name)
        } else {
            rel_prefix.join(file_name)
        };
        if ftype.is_dir() {
            collect_regular_files_recursive(&abs, &rel, false, out)?;
        } else if ftype.is_file() {
            out.push((rel, abs, meta.len()));
        }
    }
    Ok(())
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

fn is_real_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

fn is_part_filename(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".part")
}

fn has_ascii_ext_ignore_case(path: &Path, ext: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

fn path_to_slash_string(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn read_retry_eintr<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Best-effort query for available free space on the filesystem hosting `path`.
fn query_free_bytes(path: &Path) -> u64 {
    #[cfg(unix)]
    {
        use std::process::Command;
        if let Ok(output) = Command::new("df").arg("-k").arg("-P").arg(path).output()
            && output.status.success()
        {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(line) = stdout.lines().nth(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() >= 4
                    && let Ok(avail_kib) = cols[3].parse::<u64>()
                {
                    return avail_kib.saturating_mul(1024);
                }
            }
        }
        0
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        0
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let seq = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pergamon-imager-clone-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self { path: dir }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_bytes(path: &Path, data: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, data).expect("write test file");
    }

    fn blake3_hex(data: &[u8]) -> String {
        blake3::hash(data).to_hex().to_string()
    }

    fn make_item(id: &str, subdir: &str, filename: &str, data: &[u8]) -> DownloadItem {
        DownloadItem {
            id: id.to_string(),
            filename: filename.to_string(),
            subdir: subdir.to_string(),
            size_bytes: data.len() as u64,
            blake3: blake3_hex(data),
            urls: vec![format!("https://mirror.example/{filename}")],
            torrent: None,
        }
    }

    fn make_usb_drive(id: &str, mount_points: Vec<String>) -> DriveInfo {
        DriveInfo {
            id: id.to_string(),
            name: "SanDisk Extreme Pro".to_string(),
            capacity_bytes: 256_000_000_000,
            bus_type: "USB 3.0".to_string(),
            removable: true,
            is_system_disk: false,
            mount_points,
            has_pergamon_partition: true,
        }
    }

    #[test]
    fn inspect_stick_empty_valid_and_incomplete_part_states() {
        // 1. Missing path returns MountPathNotFound.
        let missing = std::env::temp_dir().join("pergamon-clone-does-not-exist-999999");
        assert!(matches!(
            inspect_stick(&missing.to_string_lossy()),
            Err(CloneError::MountPathNotFound(_))
        ));

        // 2. Empty directory is not a Pergamon vault.
        let empty = TempDirGuard::new("inspect-empty");
        let empty_info = inspect_stick(&empty.path().to_string_lossy()).expect("inspect empty dir");
        assert!(!empty_info.has_pergamon_layout);
        assert!(!empty_info.is_valid_vault);
        assert!(!empty_info.can_resume);
        assert!(empty_info.installed_packs.is_empty());
        assert!(empty_info.installed_maps.is_empty());
        assert!(empty_info.installed_models.is_empty());
        assert!(empty_info.incomplete_parts.is_empty());
        assert!(!empty_info.has_bin);
        assert!(!empty_info.has_readme);
        assert!(!empty_info.has_data_dir);
        assert!(!empty_info.has_user_data);
        assert_eq!(empty_info.used_bytes, 0);

        // 3. Valid Pergamon stick with packs, maps, models, bin, README.txt, and data/.
        let valid = TempDirGuard::new("inspect-valid");
        let med_bytes = b"medicine-pack-bytes";
        let map_bytes = b"north-america-pmtiles-bytes";
        let model_bytes = b"gguf-weights-bytes";
        let bin_bytes = b"#!/bin/sh\necho pergamon\n";
        let readme_bytes = b"Pergamon Live USB README\n";
        let toml_bytes = b"admin_token = \"0123456789abcdef0123456789abcdef\"\n";
        let notes_bytes = b"# Field notes\n";

        write_bytes(&valid.path().join("packs/medicine.perg"), med_bytes);
        write_bytes(&valid.path().join("packs/na.perg-map"), map_bytes);
        write_bytes(&valid.path().join("models/qwen2.5-1.5b.gguf"), model_bytes);
        write_bytes(&valid.path().join("bin/run.sh"), bin_bytes);
        write_bytes(&valid.path().join("README.txt"), readme_bytes);
        write_bytes(&valid.path().join("data/live/pergamon.toml"), toml_bytes);
        write_bytes(&valid.path().join("data/notes.md"), notes_bytes);

        let valid_info =
            inspect_stick(&valid.path().to_string_lossy()).expect("inspect valid stick");
        assert!(valid_info.has_pergamon_layout);
        assert!(valid_info.is_valid_vault);
        assert!(!valid_info.can_resume);
        assert_eq!(
            valid_info.installed_packs,
            vec!["medicine.perg", "na.perg-map"]
        );
        assert_eq!(valid_info.installed_maps, vec!["na.perg-map"]);
        assert_eq!(valid_info.installed_models, vec!["qwen2.5-1.5b.gguf"]);
        assert!(valid_info.incomplete_parts.is_empty());
        assert!(valid_info.has_bin);
        assert!(valid_info.has_readme);
        assert!(valid_info.has_data_dir);
        assert!(valid_info.has_user_data);

        let expected_bytes = (med_bytes.len()
            + map_bytes.len()
            + model_bytes.len()
            + bin_bytes.len()
            + readme_bytes.len()
            + toml_bytes.len()
            + notes_bytes.len()) as u64;
        assert_eq!(valid_info.used_bytes, expected_bytes);

        // 4. Stick with incomplete `.part` files reports `can_resume == true`.
        let partial = TempDirGuard::new("inspect-partial");
        write_bytes(&partial.path().join("packs/medicine.perg"), med_bytes);
        write_bytes(
            &partial.path().join("packs/wiki.perg.part"),
            b"partial-wiki",
        );
        write_bytes(
            &partial.path().join("models/qwen.gguf.part"),
            b"partial-model",
        );

        let partial_info =
            inspect_stick(&partial.path().to_string_lossy()).expect("inspect partial stick");
        assert!(partial_info.has_pergamon_layout);
        assert!(partial_info.is_valid_vault);
        assert!(partial_info.can_resume);
        assert_eq!(partial_info.installed_packs, vec!["medicine.perg"]);
        assert_eq!(
            partial_info.incomplete_parts,
            vec!["models/qwen.gguf.part", "packs/wiki.perg.part"]
        );
    }

    #[test]
    fn plan_pack_delta_classifies_verified_resumable_missing_corrupt_and_removable() {
        let stick = TempDirGuard::new("delta-plan");

        // Multi-chunk (>64 KiB) verified pack so streaming BLAKE3 crosses chunk boundaries.
        let verified_data: Vec<u8> = (0..(140 * 1024)).map(|i| (i % 251) as u8).collect();
        let resumable_full = b"full-wikipedia-pack-contents-for-resume-check";
        let resumable_part = &resumable_full[..16];
        let full_valid_part = b"full-size-valid-part-ready-for-promote";
        let full_corrupt_expected = b"full-size-corrupt-part-expected-bytes!";
        let full_corrupt_on_disk = b"full-size-corrupt-part-WRONG-CONTENT!!"; // same length, wrong digest!
        let missing_full = b"missing-engineering-pack";
        let corrupt_full = b"expected-good-model-weights-0123456789";
        let corrupt_on_disk = b"corrupted-bad-model-weights-0123456789"; // same length, wrong digest!
        let extra_pack = b"old-unused-pack-bytes";

        write_bytes(&stick.path().join("packs/medicine.perg"), &verified_data);
        write_bytes(&stick.path().join("packs/wiki.perg.part"), resumable_part);
        write_bytes(
            &stick.path().join("packs/promote.perg.part"),
            full_valid_part,
        );
        write_bytes(
            &stick.path().join("packs/corrupt-part.perg.part"),
            full_corrupt_on_disk,
        );
        write_bytes(&stick.path().join("models/qwen.gguf"), corrupt_on_disk);
        write_bytes(&stick.path().join("packs/legacy-extra.perg"), extra_pack);

        let desired = vec![
            make_item("medicine", "packs", "medicine.perg", &verified_data),
            make_item("wiki", "packs", "wiki.perg", resumable_full),
            make_item("promote", "packs", "promote.perg", full_valid_part),
            make_item(
                "corrupt_part",
                "packs",
                "corrupt-part.perg",
                full_corrupt_expected,
            ),
            make_item("eng", "packs", "engineering.perg", missing_full),
            make_item("qwen", "models", "qwen.gguf", corrupt_full),
        ];

        let plan = compute_update_plan(stick.path(), &desired).expect("compute delta plan");

        // 1. Already-verified item is skipped with zero re-download.
        assert_eq!(plan.already_verified.len(), 1);
        assert_eq!(plan.already_verified[0].item.id, "medicine");
        assert_eq!(
            plan.already_verified[0].size_bytes,
            verified_data.len() as u64
        );
        assert_eq!(
            plan.already_verified[0].blake3_hex,
            blake3_hex(&verified_data)
        );
        assert_eq!(plan.bytes_already_verified, verified_data.len() as u64);

        // 2. Partial `.part` and full-size valid `.part` are flagged as resumable.
        assert_eq!(plan.resumable.len(), 2);
        assert_eq!(plan.resumable[0].item.id, "wiki");
        assert_eq!(
            plan.resumable[0].existing_part_bytes,
            resumable_part.len() as u64
        );
        assert_eq!(
            plan.resumable[0].remaining_bytes,
            (resumable_full.len() - resumable_part.len()) as u64
        );
        assert_eq!(plan.resumable[1].item.id, "promote");
        assert_eq!(plan.resumable[1].remaining_bytes, 0);

        // 3. Full-size CORRUPT `.part`, missing file, and hash-corrupt final file are `missing`.
        let missing_ids: Vec<&str> = plan.missing.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(missing_ids, vec!["corrupt_part", "eng", "qwen"]);

        // 4. Extra file not in desired selection is reported as removable and NEVER auto-deleted.
        assert_eq!(plan.removable.len(), 1);
        assert_eq!(plan.removable[0].relative_path, "packs/legacy-extra.perg");
        assert_eq!(plan.removable[0].size_bytes, extra_pack.len() as u64);
        assert!(
            stick.path().join("packs/legacy-extra.perg").is_file(),
            "removable files must never be auto-deleted"
        );

        let expected_to_download = (resumable_full.len() - resumable_part.len()) as u64
            + full_corrupt_expected.len() as u64
            + missing_full.len() as u64
            + corrupt_full.len() as u64;
        assert_eq!(plan.bytes_to_download, expected_to_download);
        assert!(!plan.is_up_to_date());
        assert_eq!(plan.items_to_download().len(), 5);
    }

    #[tokio::test]
    async fn clone_stick_copies_assets_verified_with_blake3_and_excludes_data_by_default() {
        let src = TempDirGuard::new("clone-src-default");
        let dst = TempDirGuard::new("clone-dst-default");

        // Multi-chunk pack (>128 KiB) to exercise multi-chunk streaming BLAKE3 copy + read-back.
        let pack_bytes: Vec<u8> = (0..(150 * 1024)).map(|i| ((i * 31) % 256) as u8).collect();
        let map_bytes = b"europe-offline-map-pmtiles";
        let model_bytes = b"qwen2.5-1.5b-q4-gguf-payload";
        let bin_bytes = b"#!/bin/sh\nexec ./pergamon serve\n";
        let readme_bytes = b"Pergamon Offline Vault\n";
        let secret_toml = b"admin_token = \"deadbeefdeadbeefdeadbeefdeadbeef\"\n";
        let user_note = b"Private field note that must not copy when include_user_data=false";

        write_bytes(&src.path().join("packs/medicine.perg"), &pack_bytes);
        write_bytes(&src.path().join("packs/europe.perg-map"), map_bytes);
        write_bytes(&src.path().join("packs/unfinished.perg.part"), b"partial");
        write_bytes(&src.path().join("models/qwen.gguf"), model_bytes);
        write_bytes(&src.path().join("bin/run.sh"), bin_bytes);
        write_bytes(&src.path().join("README.txt"), readme_bytes);
        write_bytes(&src.path().join("data/live/pergamon.toml"), secret_toml);
        write_bytes(&src.path().join("data/notes.md"), user_note);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(
                src.path().join("README.txt"),
                src.path().join("packs/link.perg"),
            )
            .expect("create test symlink");
        }

        let req = CloneRequest {
            source_mount_path: src.path().to_string_lossy().to_string(),
            target_drive_id: dst.path().to_string_lossy().to_string(),
            target_mount_path: None,
            target_capacity_bytes: 0,
            copy_personal_data: false,
            include_user_data: false,
        };

        let controller = DownloadController::new();
        let mut events = Vec::new();
        let summary = clone_stick_with_progress(&req, &controller, |ev| events.push(ev))
            .await
            .expect("offline clone should succeed");

        assert_eq!(summary.files_copied, 5);
        assert!(!summary.user_data_copied);
        assert_eq!(summary.skipped_part_files, 1);
        #[cfg(unix)]
        assert_eq!(summary.skipped_symlinks, 1);

        // Verify byte-identical BLAKE3 digests on every copied asset.
        assert_eq!(
            hash_file_blake3(&dst.path().join("packs/medicine.perg")).expect("hash pack"),
            blake3_hex(&pack_bytes)
        );
        assert_eq!(
            hash_file_blake3(&dst.path().join("packs/europe.perg-map")).expect("hash map"),
            blake3_hex(map_bytes)
        );
        assert_eq!(
            hash_file_blake3(&dst.path().join("models/qwen.gguf")).expect("hash model"),
            blake3_hex(model_bytes)
        );
        assert_eq!(
            hash_file_blake3(&dst.path().join("bin/run.sh")).expect("hash bin"),
            blake3_hex(bin_bytes)
        );
        assert_eq!(
            hash_file_blake3(&dst.path().join("README.txt")).expect("hash readme"),
            blake3_hex(readme_bytes)
        );

        // `.part` temp files, symlinks, and `data/` must NOT exist on target.
        assert!(!dst.path().join("packs/unfinished.perg.part").exists());
        assert!(!dst.path().join("packs/medicine.perg.part").exists());
        assert!(!dst.path().join("packs/link.perg").exists());
        assert!(!dst.path().join("data").exists());

        // Progress events must include Cloning, Verifying, and final Done.
        assert!(events.iter().any(|e| e.phase == ProgressPhase::Cloning));
        assert!(events.iter().any(|e| e.phase == ProgressPhase::Verifying));
        assert_eq!(
            events.last().map(|e| e.phase),
            Some(ProgressPhase::Done),
            "last progress event must be Done"
        );
    }

    #[tokio::test]
    async fn clone_stick_with_user_data_copies_notes_but_strictly_excludes_admin_token_and_wal() {
        let src = TempDirGuard::new("clone-src-userdata");
        let dst = TempDirGuard::new("clone-dst-userdata");

        write_bytes(&src.path().join("packs/core.perg"), b"core-pack");
        write_bytes(&src.path().join("README.txt"), b"readme");
        write_bytes(
            &src.path().join("data/live/pergamon.toml"),
            b"admin_token = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n",
        );
        write_bytes(&src.path().join("data/notes/journal.md"), b"day 1 notes");
        write_bytes(&src.path().join("data/library.db"), b"sqlite-db-bytes");
        write_bytes(&src.path().join("data/library.db-wal"), b"wal-bytes");
        write_bytes(&src.path().join("data/library.db-shm"), b"shm-bytes");
        write_bytes(&src.path().join("data/library.db-journal"), b"jrnl-bytes");

        let req = CloneRequest {
            source_mount_path: src.path().to_string_lossy().to_string(),
            target_drive_id: dst.path().to_string_lossy().to_string(),
            target_mount_path: None,
            target_capacity_bytes: 0,
            copy_personal_data: false,
            include_user_data: true,
        };

        let controller = DownloadController::new();
        let summary = clone_stick_with_progress(&req, &controller, |_| {})
            .await
            .expect("clone with user data should succeed");

        assert!(summary.user_data_copied);
        assert!(dst.path().join("data/notes/journal.md").is_file());
        assert_eq!(
            fs::read(dst.path().join("data/notes/journal.md")).expect("read cloned note"),
            b"day 1 notes"
        );
        assert_eq!(
            fs::read(dst.path().join("data/library.db")).expect("read cloned db"),
            b"sqlite-db-bytes"
        );

        // Fresh `admin_token` invariant & SQLite lock exclusion invariant.
        assert!(
            !dst.path().join("data/live/pergamon.toml").exists(),
            "data/live/pergamon.toml MUST NEVER be cloned"
        );
        assert!(!dst.path().join("data/library.db-wal").exists());
        assert!(!dst.path().join("data/library.db-shm").exists());
        assert!(!dst.path().join("data/library.db-journal").exists());
        assert!(
            summary
                .excluded_files
                .iter()
                .any(|p| p == "data/live/pergamon.toml")
        );
    }

    #[tokio::test]
    async fn clone_stick_rejects_self_subdirectory_unsafe_targets_and_honors_cancellation() {
        let src = TempDirGuard::new("clone-guard-src");
        write_bytes(&src.path().join("packs/base.perg"), b"base-pack");

        // 1. Reject cloning a directory onto itself.
        let self_req = CloneRequest {
            source_mount_path: src.path().to_string_lossy().to_string(),
            target_drive_id: src.path().to_string_lossy().to_string(),
            ..Default::default()
        };
        assert!(matches!(
            clone_stick(&self_req).await,
            Err(CloneError::SameSourceAndTarget(_))
        ));

        // 2. Reject cloning into a subdirectory of itself (existing AND non-existing).
        let nested = src.path().join("nested_clone_target");
        fs::create_dir_all(&nested).expect("create nested dir");
        let nested_req = CloneRequest {
            source_mount_path: src.path().to_string_lossy().to_string(),
            target_drive_id: nested.to_string_lossy().to_string(),
            ..Default::default()
        };
        assert!(matches!(
            clone_stick(&nested_req).await,
            Err(CloneError::OverlappingPaths { .. })
        ));

        let uncreated_nested_req = CloneRequest {
            source_mount_path: src.path().to_string_lossy().to_string(),
            target_drive_id: src
                .path()
                .join("deep/uncreated")
                .to_string_lossy()
                .to_string(),
            ..Default::default()
        };
        assert!(matches!(
            clone_stick(&uncreated_nested_req).await,
            Err(CloneError::OverlappingPaths { .. })
        ));

        // 3. Reject cloning into protected system paths and non-removable system drives.
        let root_req = CloneRequest {
            source_mount_path: src.path().to_string_lossy().to_string(),
            target_drive_id: "/".to_string(),
            ..Default::default()
        };
        assert!(matches!(
            clone_stick(&root_req).await,
            Err(CloneError::UnsafeTarget(_, _))
        ));

        let loop_req = CloneRequest {
            source_mount_path: src.path().to_string_lossy().to_string(),
            target_drive_id: "/dev/loop0".to_string(),
            ..Default::default()
        };
        assert!(matches!(
            clone_stick(&loop_req).await,
            Err(CloneError::UnsafeTarget(_, _))
        ));

        let internal_drive = DriveInfo {
            id: "/dev/nvme0n1".to_string(),
            name: "Internal SSD".to_string(),
            capacity_bytes: 512_000_000_000,
            bus_type: "NVMe".to_string(),
            removable: false,
            is_system_disk: true,
            mount_points: vec!["/".to_string()],
            has_pergamon_partition: false,
        };
        assert!(matches!(
            validate_clone_target_drive(&internal_drive),
            Err(CloneError::UnsafeTarget(_, _))
        ));

        // 4. Honor cancellation cleanly without leaving partial files on target.
        let dst = TempDirGuard::new("clone-guard-cancel");
        let big_payload = vec![0xABu8; 512 * 1024];
        write_bytes(&src.path().join("packs/large.perg"), &big_payload);

        let cancel_req = CloneRequest {
            source_mount_path: src.path().to_string_lossy().to_string(),
            target_drive_id: dst.path().to_string_lossy().to_string(),
            ..Default::default()
        };

        let controller = DownloadController::new();
        controller.cancel();
        let res = clone_stick_with_progress(&cancel_req, &controller, |_| {}).await;
        assert!(matches!(res, Err(CloneError::Cancelled)));
        assert!(!dst.path().join("packs/large.perg").exists());
        assert!(!dst.path().join("packs/large.perg.part").exists());

        // 5. Honor mid-transfer cancellation triggered from progress callback.
        let dst_mid = TempDirGuard::new("clone-guard-cancel-mid");
        let mid_req = CloneRequest {
            source_mount_path: src.path().to_string_lossy().to_string(),
            target_drive_id: dst_mid.path().to_string_lossy().to_string(),
            ..Default::default()
        };
        let mid_controller = DownloadController::new();
        let cancel_handle = mid_controller.clone();
        let mid_res = clone_stick_with_progress(&mid_req, &mid_controller, move |ev| {
            if ev.phase == ProgressPhase::Cloning && ev.completed_bytes > 0 {
                cancel_handle.cancel();
            }
        })
        .await;
        assert!(matches!(mid_res, Err(CloneError::Cancelled)));
        assert!(!dst_mid.path().join("packs/large.perg.part").exists());
    }

    #[tokio::test]
    async fn clone_stick_supports_pause_resume_capacity_guard_and_sibling_perg_data() {
        // 1. Sibling `PERG-DATA` detection when mounted next to `PERGAMON` — even when
        //    `PERGAMON/data/` exists as an empty stub mountpoint (Option A).
        let mount_parent = TempDirGuard::new("sibling-data");
        let perg_dir = mount_parent.path().join("PERGAMON");
        let perg_data_dir = mount_parent.path().join("PERG-DATA");
        write_bytes(&perg_dir.join("packs/core.perg"), b"core-bytes");
        // Create an empty `PERGAMON/data` mountpoint stub that previously shadowed `PERG-DATA`.
        fs::create_dir_all(perg_dir.join("data")).expect("create empty data stub");
        write_bytes(
            &perg_data_dir.join("live/pergamon.toml"),
            b"admin_token = \"11111111111111111111111111111111\"\n",
        );
        write_bytes(&perg_data_dir.join("field-notes.txt"), b"important note");

        let info = inspect_stick(&perg_dir.to_string_lossy()).expect("inspect sibling PERG-DATA");
        assert!(info.has_pergamon_layout);
        assert!(info.is_valid_vault);
        assert!(info.has_data_dir);
        assert!(info.has_user_data);
        assert_eq!(
            info.data_path.as_deref(),
            Some(perg_data_dir.to_string_lossy().as_ref())
        );

        // 2. Reject clone when target_capacity_bytes is smaller than source content.
        let dst = TempDirGuard::new("clone-pause-dst");
        let small_req = CloneRequest {
            source_mount_path: perg_dir.to_string_lossy().to_string(),
            target_drive_id: dst.path().to_string_lossy().to_string(),
            target_capacity_bytes: 2,
            copy_personal_data: true,
            ..Default::default()
        };
        assert!(matches!(
            clone_stick(&small_req).await,
            Err(CloneError::InsufficientTargetCapacity { .. })
        ));

        // 3. Pause + resume + `copy_personal_data` alias copies sibling PERG-DATA notes
        //    while strictly excluding `data/live/pergamon.toml`.
        let controller = DownloadController::new();
        controller.pause();
        let resumer = controller.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            resumer.resume();
        });

        let ok_req = CloneRequest {
            source_mount_path: perg_dir.to_string_lossy().to_string(),
            target_drive_id: dst.path().to_string_lossy().to_string(),
            target_capacity_bytes: 1024 * 1024,
            copy_personal_data: true,
            include_user_data: false,
            ..Default::default()
        };
        let mut events = Vec::new();
        let summary = clone_stick_with_progress(&ok_req, &controller, |ev| events.push(ev))
            .await
            .expect("paused then resumed clone should succeed");

        assert!(events.iter().any(|e| e.phase == ProgressPhase::Paused));
        assert_eq!(events.last().map(|e| e.phase), Some(ProgressPhase::Done));
        assert!(summary.user_data_copied);
        assert_eq!(
            fs::read(dst.path().join("data/field-notes.txt")).expect("read sibling note"),
            b"important note"
        );
        assert!(!dst.path().join("data/live/pergamon.toml").exists());

        // 4. When target also has a sibling `PERG-DATA` mount, `include_user_data` routes
        //    `data/<rel>` entries directly into target's sibling `PERG-DATA` (excluding toml).
        let dst_parent = TempDirGuard::new("sibling-dst-mount");
        let dst_perg = dst_parent.path().join("PERGAMON");
        let dst_perg_data = dst_parent.path().join("PERG-DATA");
        fs::create_dir_all(&dst_perg).expect("create target PERGAMON");
        fs::create_dir_all(&dst_perg_data).expect("create target PERG-DATA");

        let routed_req = CloneRequest {
            source_mount_path: perg_dir.to_string_lossy().to_string(),
            target_drive_id: dst_perg.to_string_lossy().to_string(),
            include_user_data: true,
            ..Default::default()
        };
        let routed_summary =
            clone_stick_with_progress(&routed_req, &DownloadController::new(), |_| {})
                .await
                .expect("clone into target sibling PERG-DATA");
        assert!(routed_summary.user_data_copied);
        assert_eq!(
            fs::read(dst_perg_data.join("field-notes.txt")).expect("read routed note"),
            b"important note"
        );
        assert!(!dst_perg_data.join("live/pergamon.toml").exists());
        assert!(!dst_perg.join("data/field-notes.txt").exists());

        // 5. Reject cloning into an ancestor directory of source.
        let parent_req = CloneRequest {
            source_mount_path: perg_dir.to_string_lossy().to_string(),
            target_drive_id: mount_parent.path().to_string_lossy().to_string(),
            ..Default::default()
        };
        assert!(matches!(
            clone_stick(&parent_req).await,
            Err(CloneError::OverlappingPaths { .. })
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_traversal_blocked_in_clone_inspect_and_delta_plan() {
        use std::os::unix::fs::symlink;

        let outside = TempDirGuard::new("symlink-outside-victim");
        let victim_file = outside.path().join("host-secret.txt");
        write_bytes(&victim_file, b"DO-NOT-OVERWRITE");

        let src = TempDirGuard::new("symlink-src");
        let pack_bytes = b"real-pack-payload";
        write_bytes(&src.path().join("packs/core.perg"), pack_bytes);

        // 1. Symlinked mount leaf rejected by inspect_stick, plan_pack_delta, and clone_stick.
        let link_holder = TempDirGuard::new("symlink-leaves");
        let src_link = link_holder.path().join("src-link");
        symlink(src.path(), &src_link).expect("symlink src");
        let dst_real = TempDirGuard::new("symlink-dst-real");
        let dst_link = link_holder.path().join("dst-link");
        symlink(dst_real.path(), &dst_link).expect("symlink dst");

        assert!(matches!(
            inspect_stick(&src_link.to_string_lossy()),
            Err(CloneError::UnsafeTarget(_, _))
        ));
        let item = make_item("core", "packs", "core.perg", pack_bytes);
        assert!(matches!(
            plan_pack_delta(&src_link, std::slice::from_ref(&item)),
            Err(CloneError::UnsafeTarget(_, _))
        ));
        assert!(matches!(
            clone_stick(&CloneRequest {
                source_mount_path: src_link.to_string_lossy().to_string(),
                target_drive_id: dst_real.path().to_string_lossy().to_string(),
                ..Default::default()
            })
            .await,
            Err(CloneError::UnsafeTarget(_, _))
        ));
        assert!(matches!(
            clone_stick(&CloneRequest {
                source_mount_path: src.path().to_string_lossy().to_string(),
                target_drive_id: dst_link.to_string_lossy().to_string(),
                ..Default::default()
            })
            .await,
            Err(CloneError::UnsafeTarget(_, _))
        ));

        // 2. Symlinked target subdirectory (`dst/packs -> outside`) rejected before any write.
        let dst_subdir_link = TempDirGuard::new("symlink-dst-subdir");
        symlink(outside.path(), dst_subdir_link.path().join("packs"))
            .expect("symlink target packs");
        assert!(matches!(
            clone_stick(&CloneRequest {
                source_mount_path: src.path().to_string_lossy().to_string(),
                target_drive_id: dst_subdir_link.path().to_string_lossy().to_string(),
                ..Default::default()
            })
            .await,
            Err(CloneError::UnsafeTarget(_, _))
        ));
        assert!(!outside.path().join("core.perg").exists());

        // 3. Symlinked target `.part` file rejected and victim file untouched.
        let dst_part_link = TempDirGuard::new("symlink-dst-part");
        fs::create_dir_all(dst_part_link.path().join("packs")).expect("create packs");
        symlink(
            &victim_file,
            dst_part_link.path().join("packs/core.perg.part"),
        )
        .expect("symlink target .part");
        assert!(matches!(
            clone_stick(&CloneRequest {
                source_mount_path: src.path().to_string_lossy().to_string(),
                target_drive_id: dst_part_link.path().to_string_lossy().to_string(),
                ..Default::default()
            })
            .await,
            Err(CloneError::UnsafeTarget(_, _))
        ));
        assert_eq!(
            fs::read(&victim_file).expect("read victim"),
            b"DO-NOT-OVERWRITE"
        );

        // 4. Symlinked target destination file rejected and victim file untouched.
        let dst_dest_link = TempDirGuard::new("symlink-dst-dest");
        fs::create_dir_all(dst_dest_link.path().join("packs")).expect("create packs");
        symlink(&victim_file, dst_dest_link.path().join("packs/core.perg"))
            .expect("symlink target dest");
        assert!(matches!(
            clone_stick(&CloneRequest {
                source_mount_path: src.path().to_string_lossy().to_string(),
                target_drive_id: dst_dest_link.path().to_string_lossy().to_string(),
                ..Default::default()
            })
            .await,
            Err(CloneError::UnsafeTarget(_, _))
        ));
        assert_eq!(
            fs::read(&victim_file).expect("read victim"),
            b"DO-NOT-OVERWRITE"
        );

        // 5. `plan_pack_delta` rejects symlinked subdir, symlinked dest, and symlinked `.part`.
        assert!(matches!(
            plan_pack_delta(dst_subdir_link.path(), std::slice::from_ref(&item)),
            Err(CloneError::UnsafeTarget(_, _))
        ));
        assert!(matches!(
            plan_pack_delta(dst_dest_link.path(), std::slice::from_ref(&item)),
            Err(CloneError::UnsafeTarget(_, _))
        ));
        assert!(matches!(
            plan_pack_delta(dst_part_link.path(), std::slice::from_ref(&item)),
            Err(CloneError::UnsafeTarget(_, _))
        ));

        // 6. `atomic_promote_part` rejects symlinked dest and does not overwrite victim.
        let promote_dir = TempDirGuard::new("atomic-promote-symlink");
        let real_part = promote_dir.path().join("x.perg.part");
        write_bytes(&real_part, b"staged");
        let symlink_dest = promote_dir.path().join("x.perg");
        symlink(&victim_file, &symlink_dest).expect("symlink promote dest");
        assert!(matches!(
            atomic_promote_part(&real_part, &symlink_dest),
            Err(CloneError::UnsafeTarget(_, _))
        ));
        assert_eq!(
            fs::read(&victim_file).expect("read victim"),
            b"DO-NOT-OVERWRITE"
        );

        // 7. Symlinked sibling `PERG-DATA` on target stick is rejected when `include_user_data` is true.
        write_bytes(&src.path().join("data/note.txt"), b"user-note");
        let dst_perg_parent = TempDirGuard::new("symlink-target-perg-data");
        let dst_perg = dst_perg_parent.path().join("PERGAMON");
        fs::create_dir_all(&dst_perg).expect("create target PERGAMON");
        symlink(outside.path(), dst_perg_parent.path().join("PERG-DATA"))
            .expect("symlink target PERG-DATA");
        assert!(matches!(
            clone_stick(&CloneRequest {
                source_mount_path: src.path().to_string_lossy().to_string(),
                target_drive_id: dst_perg.to_string_lossy().to_string(),
                include_user_data: true,
                ..Default::default()
            })
            .await,
            Err(CloneError::UnsafeTarget(_, _))
        ));
        assert!(!outside.path().join("note.txt").exists());
    }

    #[tokio::test]
    async fn ext4_lost_and_found_is_skipped_and_dual_stick_mount_selection_is_safe() {
        // 1. Top-level `lost+found` under `data/` (even unreadable 0o000 on Unix) never causes
        //    PermissionDenied in `inspect_stick` or `clone_stick`, and is excluded.
        assert!(is_excluded_data_relative_path(Path::new("lost+found")));
        assert!(is_excluded_data_relative_path(Path::new(
            "lost+found/#12345"
        )));

        let src = TempDirGuard::new("lost-found-src");
        let dst = TempDirGuard::new("lost-found-dst");
        write_bytes(&src.path().join("packs/core.perg"), b"core");
        write_bytes(&src.path().join("data/notes.md"), b"user note");
        let lf = src.path().join("data/lost+found");
        fs::create_dir_all(&lf).expect("create lost+found");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&lf, fs::Permissions::from_mode(0o000))
                .expect("chmod 000 lost+found");
        }

        let inspect_res = inspect_stick(&src.path().to_string_lossy());
        let clone_res = clone_stick_with_progress(
            &CloneRequest {
                source_mount_path: src.path().to_string_lossy().to_string(),
                target_drive_id: dst.path().to_string_lossy().to_string(),
                include_user_data: true,
                ..Default::default()
            },
            &DownloadController::new(),
            |_| {},
        )
        .await;

        // Restore permissions before assertions/drop so TempDirGuard cleans up cleanly.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&lf, fs::Permissions::from_mode(0o700));
        }

        let info =
            inspect_res.expect("inspect_stick must skip lost+found without PermissionDenied");
        assert!(info.has_user_data);
        let summary = clone_res.expect("clone_stick must skip lost+found without PermissionDenied");
        assert!(summary.user_data_copied);
        assert!(dst.path().join("data/notes.md").is_file());
        assert!(!dst.path().join("data/lost+found").exists());

        // 2. Dual-stick mount selection & `locate_data_dir_with_drives` isolation.
        let media = TempDirGuard::new("dual-stick-media");
        let s1_efi = media.path().join("PERG-EFI");
        let s1_sys = media.path().join("PERG-SYS");
        let s1_perg = media.path().join("PERGAMON");
        let s1_data = media.path().join("PERG-DATA");
        let s2_efi = media.path().join("PERG-EFI 1");
        let s2_perg = media.path().join("PERGAMON 1");
        let s2_data = media.path().join("PERG-DATA 1");
        for d in [
            &s1_efi, &s1_sys, &s1_perg, &s1_data, &s2_efi, &s2_perg, &s2_data,
        ] {
            fs::create_dir_all(d).expect("create simulated mount");
        }
        write_bytes(&s1_perg.join("packs/core.perg"), b"core");
        fs::create_dir_all(s1_perg.join("data")).expect("empty data stub on stick 1");
        write_bytes(&s1_data.join("s1.txt"), b"stick1");
        write_bytes(&s2_data.join("s2.txt"), b"stick2");

        let drive1 = make_usb_drive(
            "/dev/sdx",
            vec![
                s1_efi.to_string_lossy().to_string(),
                s1_sys.to_string_lossy().to_string(),
                s1_data.to_string_lossy().to_string(),
                s1_perg.to_string_lossy().to_string(),
            ],
        );
        let drive2 = make_usb_drive(
            "/dev/sdy",
            vec![
                s2_efi.to_string_lossy().to_string(),
                s2_data.to_string_lossy().to_string(),
                s2_perg.to_string_lossy().to_string(),
            ],
        );
        let drives_list = vec![drive1.clone(), drive2.clone()];

        // `select_pergamon_mount_from_drive` filters PERG-EFI/PERG-SYS/PERG-DATA and picks
        // PERGAMON / PERGAMON 1 / PERGAMON1 / PERGAMON_1, falling back to Windows `E:\`.
        assert_eq!(
            select_pergamon_mount_from_drive(&drive1),
            Some(s1_perg.clone())
        );
        assert_eq!(
            select_pergamon_mount_from_drive(&drive2),
            Some(s2_perg.clone())
        );

        let drive_underscore = make_usb_drive(
            "/dev/sdz",
            vec![
                "/media/u/PERG-EFI".to_string(),
                "/media/u/PERGAMON_1".to_string(),
            ],
        );
        assert_eq!(
            select_pergamon_mount_from_drive(&drive_underscore),
            Some(PathBuf::from("/media/u/PERGAMON_1"))
        );

        let drive_num = make_usb_drive(
            "/dev/sdaa",
            vec![
                "/media/u/PERG-DATA1".to_string(),
                "/media/u/PERGAMON1".to_string(),
            ],
        );
        assert_eq!(
            select_pergamon_mount_from_drive(&drive_num),
            Some(PathBuf::from("/media/u/PERGAMON1"))
        );

        let drive_win = make_usb_drive(r"\\.\PhysicalDrive2", vec![r"E:\".to_string()]);
        assert_eq!(
            select_pergamon_mount_from_drive(&drive_win),
            Some(PathBuf::from(r"E:\"))
        );

        let drive_only_reserved = make_usb_drive(
            "/dev/sdab",
            vec![
                "/media/u/PERG-EFI".to_string(),
                "/media/u/PERG-SYS".to_string(),
                "/media/u/PERG-DATA".to_string(),
            ],
        );
        assert_eq!(select_pergamon_mount_from_drive(&drive_only_reserved), None);

        // `locate_data_dir_with_drives` binds each stick to its OWN `PERG-DATA` mount.
        assert_eq!(
            locate_data_dir_with_drives(&s1_perg, &drives_list),
            Some(s1_data.clone())
        );
        assert_eq!(
            locate_data_dir_with_drives(&s2_perg, &drives_list),
            Some(s2_data.clone())
        );

        // Self-cloning onto the same enumerated drive (even via block device id) is rejected.
        let canon_s1 = fs::canonicalize(&s1_perg).expect("canon s1");
        let same_drive_req = CloneRequest {
            source_mount_path: s1_perg.to_string_lossy().to_string(),
            target_drive_id: "/dev/sdx".to_string(),
            ..Default::default()
        };
        assert!(matches!(
            resolve_target_mount_dir_with_drives(
                &same_drive_req,
                &s1_perg,
                &canon_s1,
                &drives_list
            ),
            Err(CloneError::SameSourceAndTarget(_))
        ));

        // Explicit mount that does NOT belong to `matched_drive` is rejected.
        let wrong_mount_req = CloneRequest {
            source_mount_path: s1_perg.to_string_lossy().to_string(),
            target_drive_id: "/dev/sdy".to_string(),
            target_mount_path: Some(dst.path().to_string_lossy().to_string()),
            ..Default::default()
        };
        assert!(matches!(
            resolve_target_mount_dir_with_drives(
                &wrong_mount_req,
                &s1_perg,
                &canon_s1,
                &drives_list
            ),
            Err(CloneError::UnsafeTarget(_, _))
        ));

        // Explicit mount pointing to `PERG-DATA 1` is rejected as a target PERGAMON mount.
        let reserved_mount_req = CloneRequest {
            source_mount_path: s1_perg.to_string_lossy().to_string(),
            target_drive_id: "/dev/sdy".to_string(),
            target_mount_path: Some(s2_data.to_string_lossy().to_string()),
            ..Default::default()
        };
        assert!(matches!(
            resolve_target_mount_dir_with_drives(
                &reserved_mount_req,
                &s1_perg,
                &canon_s1,
                &drives_list
            ),
            Err(CloneError::UnsafeTarget(_, _))
        ));

        // Valid cross-stick resolution selects `s2_perg` and routes user data to `s2_data`.
        let valid_cross_req = CloneRequest {
            source_mount_path: s1_perg.to_string_lossy().to_string(),
            target_drive_id: "/dev/sdy".to_string(),
            include_user_data: true,
            ..Default::default()
        };
        let resolved = resolve_and_validate_clone_paths_with_drives(&valid_cross_req, &drives_list)
            .expect("valid cross-stick target resolution");
        assert_eq!(
            resolved.target_dir,
            fs::canonicalize(&s2_perg).expect("canon s2")
        );
        assert_eq!(
            resolved.source_data_dir,
            Some(fs::canonicalize(&s1_data).expect("canon s1_data"))
        );
        assert_eq!(
            resolved.target_data_dir,
            Some(fs::canonicalize(&s2_data).expect("canon s2_data"))
        );
    }
}

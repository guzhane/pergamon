//! Tauri IPC command handlers exposed to the Pergamon Imager frontend.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State};

use crate::catalog::{Catalog, CatalogView, VaultEstimate, load_embedded_catalog};
use crate::clone::{CloneRequest, ExistingStickInfo, clone_stick_with_progress, inspect_stick};
use crate::download::{
    DownloadController, DownloadError, DownloadItem, DownloadRequest, IO_CHUNK_BYTES,
    ProgressEvent, ProgressPhase, download_vault_items, validate_blake3_hex, validate_item,
};
use crate::drives::{
    DriveInfo, is_safe_target_drive, list_removable_drives, validate_target_device_path,
};
use crate::flasher::{PartitionPlan, compute_option_a_plan};
use crate::helper::{HelperRequest, invoke_privileged_flash};
use crate::p2p::{
    P2pControl, P2pError, P2pOptions, P2pTransferRequest, detect_aria2c, download_transfer_with_p2p,
};
use crate::vault_code::{
    VaultSelection, decode_vault_code as decode_code, encode_vault_code as encode_code,
    parse_deep_link,
};

/// Event name used for streaming live progress updates to the frontend.
pub const PROGRESS_EVENT_NAME: &str = "imager://progress";

/// Environment variable overriding the local Pergamon Live OS image path.
pub const OS_IMAGE_PATH_ENV: &str = "PERGAMON_OS_IMAGE_PATH";

/// Environment variable overriding the expected 64-hex BLAKE3 digest for the OS image.
pub const OS_IMAGE_BLAKE3_ENV: &str = "PERGAMON_OS_IMAGE_BLAKE3";

/// Poll interval while waiting for the user to resume a paused P2P transfer.
const PAUSE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Managed Tauri application state shared across IPC commands.
pub struct AppState {
    pub controller: DownloadController,
    pub operation_running: Arc<AtomicBool>,
    pub launch_deep_link: Mutex<Option<String>>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::with_launch_deep_link(None)
    }
}

impl AppState {
    /// Create a new [`AppState`] optionally pre-populated with a `pergamon://` CLI deep link.
    #[must_use]
    pub fn with_launch_deep_link(launch_deep_link: Option<String>) -> Self {
        Self {
            controller: DownloadController::default(),
            operation_running: Arc::new(AtomicBool::new(false)),
            launch_deep_link: Mutex::new(launch_deep_link),
        }
    }
}

/// RAII guard ensuring only one vault creation or clone task runs at a time and
/// guaranteeing `operation_running` resets to `false` on completion, error, or panic.
struct OperationGuard {
    running: Arc<AtomicBool>,
}

impl OperationGuard {
    fn try_acquire(running: &Arc<AtomicBool>) -> Result<Self, String> {
        if running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(
                "Another vault creation or clone operation is already running.".to_string(),
            );
        }
        Ok(Self {
            running: Arc::clone(running),
        })
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

/// Request payload sent by the UI when starting vault creation, resume, or update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateVaultRequest {
    pub selection: VaultSelection,
    #[serde(default)]
    pub drive_id: String,
    #[serde(default)]
    pub drive_capacity_bytes: u64,
    #[serde(default)]
    pub enable_p2p: bool,
    #[serde(default)]
    pub skip_flash: bool,
    #[serde(default)]
    pub existing_mount_path: Option<String>,
    #[serde(default)]
    pub os_image_path: Option<String>,
    #[serde(default)]
    pub os_image_blake3: Option<String>,
}

#[tauri::command]
pub fn list_catalog() -> Result<CatalogView, String> {
    let catalog = load_embedded_catalog().map_err(|e| e.to_string())?;
    catalog.to_view().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn estimate_vault(
    selection: VaultSelection,
    drive_capacity_bytes: Option<u64>,
) -> Result<VaultEstimate, String> {
    let catalog = load_embedded_catalog().map_err(|e| e.to_string())?;
    catalog
        .estimate_vault(&selection, drive_capacity_bytes)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn encode_vault_code(selection: VaultSelection) -> Result<String, String> {
    encode_code(&selection).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn decode_vault_code(input: String) -> Result<VaultSelection, String> {
    let trimmed = input.trim();
    let result = if trimmed
        .get(..11)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("pergamon://"))
    {
        parse_deep_link(&input)
    } else {
        decode_code(&input)
    };
    result.map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_launch_deep_link(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let guard = state
        .launch_deep_link
        .lock()
        .map_err(|_| "failed to read launch deep link state".to_string())?;
    Ok(guard.clone())
}

#[tauri::command]
pub async fn list_drives() -> Result<Vec<DriveInfo>, String> {
    tokio::task::spawn_blocking(|| {
        let drives = list_removable_drives().map_err(|e| e.to_string())?;
        Ok(drives.into_iter().filter(is_safe_target_drive).collect())
    })
    .await
    .map_err(|e| format!("drive enumeration task failed: {e}"))?
}

#[tauri::command]
pub async fn inspect_existing_stick(mount_path: String) -> Result<ExistingStickInfo, String> {
    tokio::task::spawn_blocking(move || inspect_stick(&mount_path).map_err(|e| e.to_string()))
        .await
        .map_err(|e| format!("stick inspection task failed: {e}"))?
}

/// Convert a [`Catalog`] and [`VaultSelection`] into validated [`DownloadItem`] entries
/// covering selected knowledge packs, `full`-tier companion `media_files`, offline map
/// regions, additional language packs, the selected Keeper AI model, and any specialist models.
pub fn build_download_items_for_selection(
    catalog: &Catalog,
    selection: &VaultSelection,
) -> Result<Vec<DownloadItem>, String> {
    let tier = selection.media_tier.as_str();
    if !matches!(tier, "diagrams" | "standard" | "full") {
        return Err(format!("unknown media tier '{}'", selection.media_tier));
    }

    let mut items = Vec::new();

    // 1. Knowledge packs (+ companion media_files when tier == "full").
    let effective_pack_ids: HashSet<&str> = selection.pack_ids.iter().map(String::as_str).collect();
    for pillar in &catalog.pillars {
        for pack in &pillar.packs {
            if !effective_pack_ids.contains(pack.id.as_str()) {
                continue;
            }
            let size_bytes = *pack.sizes_bytes.get(tier).ok_or_else(|| {
                format!(
                    "catalog pack '{}' is missing size for tier '{tier}'",
                    pack.id
                )
            })?;
            let blake3 = pack.blake3.get(tier).cloned().ok_or_else(|| {
                format!(
                    "catalog pack '{}' is missing BLAKE3 digest for tier '{tier}'",
                    pack.id
                )
            })?;
            let (subdir, filename) = split_relative_path("packs", &pack.filename)?;
            let item = DownloadItem {
                id: pack.id.clone(),
                filename,
                subdir,
                size_bytes,
                blake3,
                urls: pack.urls.clone(),
                torrent: pack.torrent.clone(),
            };
            validate_item(&item).map_err(|e| e.to_string())?;
            items.push(item);

            if tier == "full" {
                for media in &pack.media_files {
                    let (media_subdir, media_filename) =
                        split_relative_path("packs", &media.filename)?;
                    let media_item = DownloadItem {
                        id: media.id.clone(),
                        filename: media_filename,
                        subdir: media_subdir,
                        size_bytes: media.size_bytes,
                        blake3: media.blake3.clone(),
                        urls: media.urls.clone(),
                        torrent: media.torrent.clone(),
                    };
                    validate_item(&media_item).map_err(|e| e.to_string())?;
                    items.push(media_item);
                }
            }
        }
    }

    // 2. Offline regional vector maps (`.perg-map` files stored under `packs/`).
    let selected_regions: HashSet<&str> = selection.regions.iter().map(String::as_str).collect();
    for region in &catalog.regions {
        if !selected_regions.contains(region.id.as_str()) {
            continue;
        }
        let (subdir, filename) = split_relative_path("packs", &region.filename)?;
        let item = DownloadItem {
            id: region.id.clone(),
            filename,
            subdir,
            size_bytes: region.size_bytes,
            blake3: region.blake3.clone(),
            urls: region.urls.clone(),
            torrent: region.torrent.clone(),
        };
        validate_item(&item).map_err(|e| e.to_string())?;
        items.push(item);
    }

    // 3. Extra non-base language packs (stored under `packs/`).
    let selected_langs: HashSet<String> = selection
        .languages
        .iter()
        .map(|l| l.trim().to_ascii_lowercase())
        .collect();
    for lang in &catalog.languages {
        if lang.included_in_base || !selected_langs.contains(&lang.code.to_ascii_lowercase()) {
            continue;
        }
        if let Some(pack) = &lang.pack {
            let size_bytes = *pack.sizes_bytes.get(tier).ok_or_else(|| {
                format!(
                    "language pack '{}' is missing size for tier '{tier}'",
                    pack.id
                )
            })?;
            let blake3 = pack.blake3.get(tier).cloned().ok_or_else(|| {
                format!(
                    "language pack '{}' is missing BLAKE3 digest for tier '{tier}'",
                    pack.id
                )
            })?;
            let (subdir, filename) = split_relative_path("packs", &pack.filename)?;
            let item = DownloadItem {
                id: pack.id.clone(),
                filename,
                subdir,
                size_bytes,
                blake3,
                urls: pack.urls.clone(),
                torrent: pack.torrent.clone(),
            };
            validate_item(&item).map_err(|e| e.to_string())?;
            items.push(item);
        }
    }

    // 4. Primary Keeper AI model (`.gguf` stored under `models/`).
    if let Some(model) = catalog
        .keeper_models
        .iter()
        .find(|m| m.id == selection.keeper_model_id)
        && model.size_bytes > 0
    {
        let raw_filename = model
            .filename
            .as_deref()
            .ok_or_else(|| format!("keeper model '{}' is missing filename", model.id))?;
        let blake3 = model
            .blake3
            .clone()
            .ok_or_else(|| format!("keeper model '{}' is missing BLAKE3 digest", model.id))?;
        let (subdir, filename) = split_relative_path("models", raw_filename)?;
        let item = DownloadItem {
            id: model.id.clone(),
            filename,
            subdir,
            size_bytes: model.size_bytes,
            blake3,
            urls: model.urls.clone(),
            torrent: model.torrent.clone(),
        };
        validate_item(&item).map_err(|e| e.to_string())?;
        items.push(item);
    }

    // 5. Specialist AI models (`.gguf` stored under `models/`).
    let selected_specialists: HashSet<&str> = selection
        .specialist_ids
        .iter()
        .map(String::as_str)
        .collect();
    for spec in &catalog.keeper_specialists {
        if !selected_specialists.contains(spec.id.as_str()) {
            continue;
        }
        let (subdir, filename) = split_relative_path("models", &spec.filename)?;
        let item = DownloadItem {
            id: spec.id.clone(),
            filename,
            subdir,
            size_bytes: spec.size_bytes,
            blake3: spec.blake3.clone(),
            urls: spec.urls.clone(),
            torrent: spec.torrent.clone(),
        };
        validate_item(&item).map_err(|e| e.to_string())?;
        items.push(item);
    }

    Ok(items)
}

/// Split a catalog-relative filename (which may contain `/` subdirectories such as
/// `"open-skills-video.media/first-aid-tourniquet-480p.mp4"`) into `(subdir, leaf_filename)`.
fn split_relative_path(base_subdir: &str, raw_filename: &str) -> Result<(String, String), String> {
    let trimmed = raw_filename.trim();
    if trimmed.is_empty() {
        return Err("catalog entry has an empty filename".to_string());
    }
    if let Some((prefix, leaf)) = trimmed.rsplit_once('/') {
        if prefix.is_empty() || leaf.is_empty() {
            return Err(format!("malformed catalog filename '{raw_filename}'"));
        }
        Ok((format!("{base_subdir}/{prefix}"), leaf.to_string()))
    } else {
        Ok((base_subdir.to_string(), trimmed.to_string()))
    }
}

enum CreateVaultTarget {
    ExistingMount(String),
    FlashDrive {
        drive_id: String,
        drive_capacity_bytes: u64,
        plan: PartitionPlan,
        os_image_path: String,
        os_image_blake3: String,
    },
}

fn resolve_os_image_spec(request: &CreateVaultRequest) -> Result<(String, String), String> {
    let image_path = request
        .os_image_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var(OS_IMAGE_PATH_ENV)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|dir| dir.join("pergamon-live.img.zst")))
                .filter(|p| p.is_file())
                .map(|p| p.to_string_lossy().to_string())
        })
        .ok_or_else(|| {
            "Pergamon Live OS image (pergamon-live.img.zst) not found. Set PERGAMON_OS_IMAGE_PATH or use Update Existing Stick on an already-flashed Pergamon drive.".to_string()
        })?;

    if !Path::new(&image_path).is_file() {
        return Err(format!(
            "Pergamon Live OS image not found at '{image_path}'."
        ));
    }

    let expected_blake3 = request
        .os_image_blake3
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var(OS_IMAGE_BLAKE3_ENV)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            let sidecar = format!("{image_path}.blake3");
            fs::read_to_string(sidecar).ok().and_then(|raw| {
                raw.split_whitespace()
                    .next()
                    .filter(|tok| !tok.is_empty())
                    .map(str::to_string)
            })
        })
        .ok_or_else(|| {
            "Missing verified BLAKE3 digest for Pergamon Live OS image (set PERGAMON_OS_IMAGE_BLAKE3 or provide a .blake3 digest file).".to_string()
        })?;

    validate_blake3_hex("os_image", &expected_blake3).map_err(|e| e.to_string())?;
    Ok((image_path, expected_blake3))
}

#[tauri::command]
pub async fn start_create_vault(
    app: AppHandle,
    state: State<'_, AppState>,
    request: CreateVaultRequest,
) -> Result<(), String> {
    let guard = OperationGuard::try_acquire(&state.operation_running)?;

    let catalog = load_embedded_catalog().map_err(|e| e.to_string())?;
    let items = build_download_items_for_selection(&catalog, &request.selection)?;

    let existing_mount = request
        .existing_mount_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let skip_flash = request.skip_flash || existing_mount.is_some();

    let target = if skip_flash {
        let mount_path = existing_mount.ok_or_else(|| {
            "existing_mount_path is required when resuming or updating an existing stick."
                .to_string()
        })?;
        // Validate the mount path exists and is a non-symlink directory off the async runtime.
        let mount_for_check = mount_path.clone();
        tokio::task::spawn_blocking(move || {
            inspect_stick(&mount_for_check).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("stick inspection task failed: {e}"))??;
        if request.drive_capacity_bytes > 0 {
            let estimate = catalog
                .estimate_vault(&request.selection, Some(request.drive_capacity_bytes))
                .map_err(|e| e.to_string())?;
            if !estimate.fits_drive {
                return Err(
                    "Selected USB drive is smaller than the required vault size.".to_string(),
                );
            }
        }
        CreateVaultTarget::ExistingMount(mount_path)
    } else {
        let estimate = catalog
            .estimate_vault(&request.selection, Some(request.drive_capacity_bytes))
            .map_err(|e| e.to_string())?;
        if !estimate.fits_drive {
            return Err("Selected USB drive is smaller than the required vault size.".to_string());
        }
        let req_for_check = request.clone();
        tokio::task::spawn_blocking(move || {
            let resolved_drive =
                validate_target_device_path(&req_for_check.drive_id).map_err(|e| e.to_string())?;
            let plan = compute_option_a_plan(&resolved_drive, req_for_check.drive_capacity_bytes)
                .map_err(|e| e.to_string())?;
            let (os_image_path, os_image_blake3) = resolve_os_image_spec(&req_for_check)?;
            Ok::<CreateVaultTarget, String>(CreateVaultTarget::FlashDrive {
                drive_id: resolved_drive,
                drive_capacity_bytes: req_for_check.drive_capacity_bytes,
                plan,
                os_image_path,
                os_image_blake3,
            })
        })
        .await
        .map_err(|e| format!("drive preflight task failed: {e}"))??
    };

    state.controller.reset();
    state.controller.set_p2p_enabled(request.enable_p2p);
    let controller = state.controller.clone();

    tokio::spawn(async move {
        let _guard = guard;
        let total_bytes: u64 = items
            .iter()
            .fold(0u64, |acc, item| acc.saturating_add(item.size_bytes));

        if let Err(err_msg) =
            run_create_vault_task(&app, &controller, target, &items, total_bytes).await
            && !controller.is_cancelled()
        {
            emit_progress(
                &app,
                ProgressEvent {
                    phase: ProgressPhase::Error,
                    current_item: String::new(),
                    completed_bytes: 0,
                    total_bytes,
                    speed_bps: 0,
                    eta_secs: None,
                    message: err_msg,
                },
            );
        }
    });

    Ok(())
}

async fn run_create_vault_task(
    app: &AppHandle,
    controller: &DownloadController,
    target: CreateVaultTarget,
    items: &[DownloadItem],
    total_bytes: u64,
) -> Result<(), String> {
    if controller.is_cancelled() {
        return Err(DownloadError::Cancelled.to_string());
    }

    let mount_path = match target {
        CreateVaultTarget::ExistingMount(mount_path) => {
            emit_progress(
                app,
                ProgressEvent {
                    phase: ProgressPhase::Packs,
                    current_item: "Inspecting existing stick".to_string(),
                    completed_bytes: 0,
                    total_bytes,
                    speed_bps: 0,
                    eta_secs: None,
                    message: format!("Using existing mounted Pergamon stick at {mount_path}."),
                },
            );
            mount_path
        }
        CreateVaultTarget::FlashDrive {
            drive_id,
            drive_capacity_bytes,
            plan,
            os_image_path,
            os_image_blake3,
        } => {
            emit_progress(
                app,
                ProgressEvent {
                    phase: ProgressPhase::Flashing,
                    current_item: "Flashing Pergamon Live OS".to_string(),
                    completed_bytes: 0,
                    total_bytes,
                    speed_bps: 0,
                    eta_secs: None,
                    message: format!(
                        "Flashing bootable Pergamon OS and Option A partitions onto {drive_id}…"
                    ),
                },
            );

            let helper_req = HelperRequest {
                drive_id,
                drive_capacity_bytes,
                os_image_path,
                plan,
                expected_blake3: Some(os_image_blake3),
                dry_run: false,
            };

            let helper_res = invoke_privileged_flash(&helper_req)
                .await
                .map_err(|e| e.to_string())?;
            if !helper_res.success {
                return Err(helper_res.message);
            }
            helper_res
                .pergamon_mount_path
                .filter(|p| !p.trim().is_empty())
                .ok_or_else(|| {
                    "Privileged flash completed, but the PERGAMON partition mount path was not returned.".to_string()
                })?
        }
    };

    if items.is_empty() {
        emit_progress(
            app,
            ProgressEvent {
                phase: ProgressPhase::Done,
                current_item: "Complete".to_string(),
                completed_bytes: 0,
                total_bytes: 0,
                speed_bps: 0,
                eta_secs: None,
                message: "Vault ready (no content packs selected).".to_string(),
            },
        );
        return Ok(());
    }

    let mut completed_before_current = 0u64;
    let mut verified_count = 0usize;

    for item in items {
        wait_if_paused(
            app,
            controller,
            &item.filename,
            completed_before_current,
            total_bytes,
        )
        .await?;

        let item_completed_bytes = download_single_item_with_p2p_fallback(
            app,
            controller,
            &mount_path,
            item,
            completed_before_current,
            total_bytes,
        )
        .await?;

        completed_before_current = completed_before_current.saturating_add(item_completed_bytes);
        verified_count += 1;
    }

    emit_progress(
        app,
        ProgressEvent {
            phase: ProgressPhase::Done,
            current_item: "Vault verified".to_string(),
            completed_bytes: total_bytes.max(completed_before_current),
            total_bytes: total_bytes.max(completed_before_current),
            speed_bps: 0,
            eta_secs: Some(0),
            message: format!(
                "Verified {verified_count} vault item(s) directly on {mount_path}. Safe to eject."
            ),
        },
    );

    Ok(())
}

async fn wait_if_paused(
    app: &AppHandle,
    controller: &DownloadController,
    current_item: &str,
    completed_bytes: u64,
    total_bytes: u64,
) -> Result<(), String> {
    if controller.is_cancelled() {
        return Err(DownloadError::Cancelled.to_string());
    }
    if !controller.is_paused() {
        return Ok(());
    }

    emit_progress(
        app,
        ProgressEvent {
            phase: ProgressPhase::Paused,
            current_item: current_item.to_string(),
            completed_bytes: completed_bytes.min(total_bytes),
            total_bytes,
            speed_bps: 0,
            eta_secs: None,
            message: format!("Paused while processing {current_item}."),
        },
    );

    while controller.is_paused() {
        if controller.is_cancelled() {
            return Err(DownloadError::Cancelled.to_string());
        }
        tokio::time::sleep(PAUSE_POLL_INTERVAL).await;
    }

    if controller.is_cancelled() {
        return Err(DownloadError::Cancelled.to_string());
    }

    Ok(())
}

async fn is_item_already_verified(
    mount_path: &str,
    item: &DownloadItem,
    controller: &DownloadController,
) -> Result<bool, String> {
    let mount_dir = PathBuf::from(mount_path);
    let item_clone = item.clone();
    let ctrl = controller.clone();

    tokio::task::spawn_blocking(move || -> Result<bool, String> {
        if ctrl.is_cancelled() {
            return Err(DownloadError::Cancelled.to_string());
        }

        validate_item(&item_clone).map_err(|e| e.to_string())?;

        // Verify mount_dir leaf itself exists, is a real directory, and is not a symlink.
        let mount_meta = fs::symlink_metadata(&mount_dir)
            .map_err(|e| format!("mount path '{}' is inaccessible: {e}", mount_dir.display()))?;
        if mount_meta.file_type().is_symlink() {
            return Err(format!(
                "mount path '{}' must not be a symlink",
                mount_dir.display()
            ));
        }
        if !mount_meta.is_dir() {
            return Err(format!(
                "mount path '{}' is not a directory",
                mount_dir.display()
            ));
        }

        // Walk each `/`-separated segment of `item.subdir` without following symlinks.
        let mut current = mount_dir;
        for seg in item_clone.subdir.split('/') {
            current.push(seg);
            match fs::symlink_metadata(&current) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "subdirectory '{}' must not be a symlink",
                            current.display()
                        ));
                    }
                    if !meta.is_dir() {
                        return Err(format!(
                            "subdirectory '{}' exists and is not a directory",
                            current.display()
                        ));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e.to_string()),
            }
        }

        // Inspect destination leaf without following symlinks.
        let dest_path = current.join(&item_clone.filename);
        let dest_meta = match fs::symlink_metadata(&dest_path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.to_string()),
        };
        if dest_meta.file_type().is_symlink() {
            return Err(format!(
                "destination file '{}' must not be a symlink",
                dest_path.display()
            ));
        }
        if !dest_meta.file_type().is_file() {
            return Err(format!(
                "destination '{}' is not a regular file",
                dest_path.display()
            ));
        }
        if item_clone.size_bytes > 0 && dest_meta.len() != item_clone.size_bytes {
            return Ok(false);
        }

        // Stream-hash in 64 KiB chunks while honoring pause and cancellation signals.
        let mut file = File::open(&dest_path).map_err(|e| e.to_string())?;
        let mut hasher = blake3::Hasher::new();
        let mut buf = [0u8; IO_CHUNK_BYTES];

        loop {
            if ctrl.is_cancelled() {
                return Err(DownloadError::Cancelled.to_string());
            }
            while ctrl.is_paused() {
                if ctrl.is_cancelled() {
                    return Err(DownloadError::Cancelled.to_string());
                }
                std::thread::sleep(PAUSE_POLL_INTERVAL);
            }
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    hasher.update(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
        }

        if ctrl.is_cancelled() {
            return Err(DownloadError::Cancelled.to_string());
        }

        let actual_hex = hasher.finalize().to_hex();
        Ok(actual_hex.as_str().eq_ignore_ascii_case(&item_clone.blake3))
    })
    .await
    .map_err(|e| format!("verification task failed: {e}"))?
}

async fn download_single_item_with_p2p_fallback(
    app: &AppHandle,
    controller: &DownloadController,
    mount_path: &str,
    item: &DownloadItem,
    completed_before_current: u64,
    overall_total_bytes: u64,
) -> Result<u64, String> {
    loop {
        wait_if_paused(
            app,
            controller,
            &item.filename,
            completed_before_current,
            overall_total_bytes,
        )
        .await?;

        let should_try_p2p = controller.is_p2p_enabled()
            && item
                .torrent
                .as_deref()
                .map(str::trim)
                .is_some_and(|t| !t.is_empty())
            && detect_aria2c().is_some();

        if should_try_p2p {
            // Skip network transfer if the destination file is already verified on the stick.
            emit_progress(
                app,
                ProgressEvent {
                    phase: ProgressPhase::Verifying,
                    current_item: item.filename.clone(),
                    completed_bytes: completed_before_current.min(overall_total_bytes),
                    total_bytes: overall_total_bytes,
                    speed_bps: 0,
                    eta_secs: None,
                    message: format!("Checking existing {}…", item.filename),
                },
            );
            if is_item_already_verified(mount_path, item, controller).await? {
                let accounted = item.size_bytes;
                emit_progress(
                    app,
                    ProgressEvent {
                        phase: ProgressPhase::Packs,
                        current_item: item.filename.clone(),
                        completed_bytes: completed_before_current
                            .saturating_add(accounted)
                            .min(overall_total_bytes),
                        total_bytes: overall_total_bytes,
                        speed_bps: 0,
                        eta_secs: None,
                        message: format!("Verified existing {} (skipped).", item.filename),
                    },
                );
                return Ok(accounted);
            }

            let torrent_source = item
                .torrent
                .as_deref()
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            let webseed_urls = if torrent_source.starts_with("magnet:?") {
                Vec::new()
            } else {
                item.urls.clone()
            };

            let p2p_req = P2pTransferRequest {
                torrent_source,
                webseed_urls,
                dest_dir: PathBuf::from(mount_path),
                subdir: Some(item.subdir.clone()),
                output_filename: item.filename.clone(),
                expected_blake3: item.blake3.clone(),
                expected_size_bytes: (item.size_bytes > 0).then_some(item.size_bytes),
            };
            let p2p_opts = P2pOptions {
                enabled: true,
                ..P2pOptions::default()
            };

            emit_progress(
                app,
                ProgressEvent {
                    phase: ProgressPhase::Packs,
                    current_item: item.filename.clone(),
                    completed_bytes: completed_before_current.min(overall_total_bytes),
                    total_bytes: overall_total_bytes,
                    speed_bps: 0,
                    eta_secs: None,
                    message: format!(
                        "Downloading {} via P2P (BitTorrent + WebSeed)…",
                        item.filename
                    ),
                },
            );

            match download_transfer_with_p2p(
                &p2p_req,
                &p2p_opts,
                P2pControl::from_controller(controller),
            )
            .await
            {
                Ok(res) => {
                    let accounted = if item.size_bytes > 0 {
                        item.size_bytes
                    } else {
                        res.bytes_downloaded
                    };
                    emit_progress(
                        app,
                        ProgressEvent {
                            phase: ProgressPhase::Packs,
                            current_item: item.filename.clone(),
                            completed_bytes: completed_before_current
                                .saturating_add(accounted)
                                .min(overall_total_bytes),
                            total_bytes: overall_total_bytes,
                            speed_bps: 0,
                            eta_secs: None,
                            message: format!("Verified {} via P2P.", item.filename),
                        },
                    );
                    return Ok(accounted);
                }
                Err(P2pError::Cancelled) => {
                    return Err(DownloadError::Cancelled.to_string());
                }
                Err(P2pError::Paused) => {
                    // Loop back to wait_if_paused; if P2P remains enabled after resume,
                    // aria2c resumes from its staging directory, otherwise falls back to HTTPS.
                    continue;
                }
                Err(p2p_err) => {
                    emit_progress(
                        app,
                        ProgressEvent {
                            phase: ProgressPhase::Packs,
                            current_item: item.filename.clone(),
                            completed_bytes: completed_before_current.min(overall_total_bytes),
                            total_bytes: overall_total_bytes,
                            speed_bps: 0,
                            eta_secs: None,
                            message: format!(
                                "P2P fallback for {} ({p2p_err}); continuing over HTTPS mirrors…",
                                item.filename
                            ),
                        },
                    );
                }
            }
        }

        // Direct-to-USB HTTPS mirror streaming with real-time progress forwarding.
        let single_req = DownloadRequest {
            mount_path: mount_path.to_string(),
            items: vec![item.clone()],
            enable_p2p: false,
        };
        let app_for_cb = app.clone();
        let ctrl_for_blocking = controller.clone();
        let expected_size = item.size_bytes;

        let summary = tokio::task::spawn_blocking(move || {
            download_vault_items(&single_req, &ctrl_for_blocking, move |ev| {
                // Suppress per-item Done/Error; the outer orchestrator emits the final
                // Done or Error event once for the entire batch.
                if matches!(ev.phase, ProgressPhase::Done | ProgressPhase::Error) {
                    return;
                }
                let agg_completed = completed_before_current
                    .saturating_add(ev.completed_bytes)
                    .min(overall_total_bytes);
                let eta_secs = overall_total_bytes
                    .saturating_sub(agg_completed)
                    .checked_div(ev.speed_bps)
                    .or(ev.eta_secs);
                emit_progress(
                    &app_for_cb,
                    ProgressEvent {
                        phase: ev.phase,
                        current_item: ev.current_item,
                        completed_bytes: agg_completed,
                        total_bytes: overall_total_bytes,
                        speed_bps: ev.speed_bps,
                        eta_secs,
                        message: ev.message,
                    },
                );
            })
        })
        .await
        .map_err(|e| format!("download worker panicked: {e}"))?
        .map_err(|e| e.to_string())?;

        let accounted = if expected_size > 0 {
            expected_size
        } else {
            summary.total_bytes
        };
        return Ok(accounted);
    }
}

fn emit_progress(app: &AppHandle, event: ProgressEvent) {
    let _ = app.emit(PROGRESS_EVENT_NAME, &event);
}

#[tauri::command]
pub fn pause_download(state: State<'_, AppState>) -> Result<(), String> {
    state.controller.pause();
    Ok(())
}

#[tauri::command]
pub fn resume_download(state: State<'_, AppState>) -> Result<(), String> {
    state.controller.resume();
    Ok(())
}

#[tauri::command]
pub fn cancel_operation(state: State<'_, AppState>) -> Result<(), String> {
    state.controller.cancel();
    Ok(())
}

#[tauri::command]
pub fn set_p2p_enabled(state: State<'_, AppState>, enabled: bool) -> Result<(), String> {
    state.controller.set_p2p_enabled(enabled);
    Ok(())
}

#[tauri::command]
pub async fn start_clone_stick(
    app: AppHandle,
    state: State<'_, AppState>,
    request: CloneRequest,
) -> Result<(), String> {
    let guard = OperationGuard::try_acquire(&state.operation_running)?;

    if request.source_mount_path.trim().is_empty() {
        return Err("Source stick mount path is required.".to_string());
    }
    let has_target_drive = !request.target_drive_id.trim().is_empty();
    let has_target_mount = request
        .target_mount_path
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty());
    if !has_target_drive && !has_target_mount {
        return Err("Select a target USB drive or enter a target mount path.".to_string());
    }

    // Fail fast off the async runtime if the source stick is missing or lacks a Pergamon layout.
    let source_for_check = request.source_mount_path.clone();
    let source_info = tokio::task::spawn_blocking(move || {
        inspect_stick(&source_for_check).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("stick inspection task failed: {e}"))??;
    if !source_info.has_pergamon_layout {
        return Err(format!(
            "Source path '{}' does not contain a Pergamon vault layout (missing packs/ directory).",
            request.source_mount_path
        ));
    }

    state.controller.reset();
    let controller = state.controller.clone();
    let handle = tokio::runtime::Handle::current();

    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        handle.block_on(async move {
            let emitted_error = Arc::new(AtomicBool::new(false));
            let emitted_error_cb = Arc::clone(&emitted_error);
            let app_cb = app.clone();

            let result = clone_stick_with_progress(&request, &controller, move |ev| {
                if ev.phase == ProgressPhase::Error {
                    emitted_error_cb.store(true, Ordering::SeqCst);
                }
                emit_progress(&app_cb, ev);
            })
            .await;

            if let Err(err) = result
                && !controller.is_cancelled()
                && !emitted_error.load(Ordering::SeqCst)
            {
                emit_progress(
                    &app,
                    ProgressEvent {
                        phase: ProgressPhase::Error,
                        current_item: String::new(),
                        completed_bytes: 0,
                        total_bytes: 0,
                        speed_bps: 0,
                        eta_secs: None,
                        message: err.to_string(),
                    },
                );
            }
        });
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_download_items_for_selection_converts_packs_media_regions_languages_and_models() {
        let catalog = load_embedded_catalog().expect("embedded catalog must parse");

        // 1. 256 GB Core preset (diagrams tier): 21 packs + 2 regions + 1 keeper model = 24 items.
        let sel_256 = catalog
            .default_selection_for_preset("256")
            .expect("256 preset");
        let est_256 = catalog
            .estimate_vault(&sel_256, None)
            .expect("estimate 256");
        let items_256 =
            build_download_items_for_selection(&catalog, &sel_256).expect("items for 256 preset");

        assert_eq!(items_256.len(), est_256.download_item_count);
        assert_eq!(items_256.len(), 24);
        assert!(
            items_256
                .iter()
                .all(|item| validate_item(item).is_ok() && !item.urls.is_empty()),
            "every 256 preset DownloadItem must pass download::validate_item and have URLs"
        );
        // No companion media_files should be included in `diagrams` tier.
        assert!(
            !items_256.iter().any(|item| item.subdir.contains(".media")),
            "diagrams tier must not include full-tier media_files"
        );
        assert!(items_256.iter().any(|i| {
            i.id == "open-trauma-midwifery"
                && i.subdir == "packs"
                && i.filename == "open-trauma-midwifery.perg"
        }));
        assert!(items_256.iter().any(|i| {
            i.id == "north-america"
                && i.subdir == "packs"
                && i.filename == "osm-north-america.perg-map"
        }));
        assert!(items_256.iter().any(|i| {
            i.id == "qwen2.5-1.5b"
                && i.subdir == "models"
                && i.filename == "qwen2.5-1.5b-instruct-q4_k_m.gguf"
        }));

        // 2. 1 TB full tier + extra language (`es`) + specialist (`whisper-base`):
        //    21 packs + 2 media_files + 3 regions + 1 language + 1 keeper + 1 specialist = 29 items.
        let mut sel_full = catalog
            .default_selection_for_preset("1000")
            .expect("1000 preset");
        sel_full.languages.push("es".to_string());
        sel_full.specialist_ids.push("whisper-base".to_string());

        let est_full = catalog
            .estimate_vault(&sel_full, None)
            .expect("estimate full");
        let items_full =
            build_download_items_for_selection(&catalog, &sel_full).expect("items for full preset");

        assert_eq!(items_full.len(), est_full.download_item_count);
        assert_eq!(items_full.len(), 29);

        for item in &items_full {
            validate_item(item).unwrap_or_else(|e| {
                panic!("DownloadItem '{}' failed validation: {e}", item.id);
            });
            assert!(!item.urls.is_empty(), "item '{}' missing URLs", item.id);
            assert!(
                !item.filename.contains('/'),
                "item '{}' filename must not contain '/'",
                item.id
            );
        }

        // Verify full-tier companion media_files split cleanly into `packs/<dir>` + leaf filename.
        let media_items: Vec<&DownloadItem> = items_full
            .iter()
            .filter(|i| i.subdir == "packs/open-skills-video.media")
            .collect();
        assert_eq!(media_items.len(), 2);
        assert!(
            media_items
                .iter()
                .any(|m| m.filename == "first-aid-tourniquet-480p.mp4")
        );
        assert!(
            media_items
                .iter()
                .any(|m| m.filename == "biosand-water-filter-480p.mp4")
        );

        // Verify extra language pack, Keeper model, and specialist model.
        assert!(items_full.iter().any(|i| {
            i.id == "lang-core-es" && i.subdir == "packs" && i.filename == "pergamon-core-es.perg"
        }));
        assert!(items_full.iter().any(|i| {
            i.id == "qwen2.5-7b"
                && i.subdir == "models"
                && i.filename == "qwen2.5-7b-instruct-q4_k_m.gguf"
        }));
        assert!(items_full.iter().any(|i| {
            i.id == "whisper-base" && i.subdir == "models" && i.filename == "whisper-base-q5_1.gguf"
        }));

        // 3. Explicit empty selection yields zero items cleanly.
        let empty_sel = VaultSelection {
            preset_id: "256".to_string(),
            media_tier: "diagrams".to_string(),
            regions: Vec::new(),
            languages: vec!["en".to_string()],
            pack_ids: Vec::new(),
            keeper_model_id: "none".to_string(),
            specialist_ids: Vec::new(),
        };
        let empty_items =
            build_download_items_for_selection(&catalog, &empty_sel).expect("empty selection");
        assert!(empty_items.is_empty());
    }

    #[test]
    fn decode_vault_code_preserves_p0_empty_packs_hydrates_all_and_handles_deep_links() {
        let catalog = load_embedded_catalog().expect("embedded catalog");
        let total_catalog_packs: usize = catalog.pillars.iter().map(|p| p.packs.len()).sum();

        // P0 explicitly encodes an empty pack list and must NOT be hydrated with defaults.
        let p0 = decode_vault_code("256G-NA-EN-P0".to_string()).expect("decode P0");
        assert!(
            p0.pack_ids.is_empty(),
            "P0 must preserve explicit empty pack_ids, got {:?}",
            p0.pack_ids
        );
        assert_eq!(p0.preset_id, "256");
        assert_eq!(p0.keeper_model_id, "qwen2.5-1.5b");

        // ALL must hydrate all canonical catalog packs directly from vault_code.rs.
        let all = decode_vault_code("256G-NA-EN-ALL".to_string()).expect("decode ALL");
        assert_eq!(all.pack_ids.len(), total_catalog_packs);

        // Deep link (case-insensitive `PERGAMON://` scheme) with P0 and ALL.
        let dl_all = decode_vault_code("PERGAMON://vault/512G-EU-EN+ES-ALL".to_string())
            .expect("decode pergamon://vault deep link");
        assert_eq!(dl_all.preset_id, "512");
        assert_eq!(dl_all.pack_ids.len(), total_catalog_packs);
        assert_eq!(dl_all.languages, vec!["en".to_string(), "es".to_string()]);

        let dl_p0 = decode_vault_code("pergamon://build?preset=256&packs=P0".to_string())
            .expect("decode pergamon://build P0 deep link");
        assert!(
            dl_p0.pack_ids.is_empty(),
            "pergamon://build?packs=P0 must preserve empty pack_ids"
        );
    }

    #[test]
    fn operation_guard_blocks_concurrent_ops_and_resets_on_drop() {
        let state = AppState::default();
        assert!(!state.operation_running.load(Ordering::SeqCst));

        {
            let _guard =
                OperationGuard::try_acquire(&state.operation_running).expect("first acquire");
            assert!(state.operation_running.load(Ordering::SeqCst));
            assert!(
                OperationGuard::try_acquire(&state.operation_running).is_err(),
                "concurrent acquire must be rejected"
            );
        }

        assert!(
            !state.operation_running.load(Ordering::SeqCst),
            "guard drop must reset operation_running"
        );
        assert!(OperationGuard::try_acquire(&state.operation_running).is_ok());
    }

    #[tokio::test]
    async fn is_item_already_verified_rejects_symlinks_and_honors_cancellation() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let base_dir = std::env::temp_dir().join(format!(
            "pergamon-verify-test-{}-{nanos}",
            std::process::id()
        ));
        let packs_dir = base_dir.join("packs");
        fs::create_dir_all(&packs_dir).expect("create temp mount packs dir");

        let payload = b"verified-pergamon-pack-payload-1234567890";
        let digest = blake3::hash(payload).to_hex().to_string();
        let file_path = packs_dir.join("sample.perg");
        fs::write(&file_path, payload).expect("write valid pack file");

        let item = DownloadItem {
            id: "sample".to_string(),
            filename: "sample.perg".to_string(),
            subdir: "packs".to_string(),
            size_bytes: payload.len() as u64,
            blake3: digest.clone(),
            urls: vec!["https://example.invalid/sample.perg".to_string()],
            torrent: None,
        };

        let controller = DownloadController::new();
        let mount_str = base_dir.to_string_lossy().to_string();

        // 1. Valid regular file returns Ok(true).
        assert!(
            is_item_already_verified(&mount_str, &item, &controller)
                .await
                .expect("valid file check")
        );

        // 2. Missing subdir returns Ok(false).
        let missing_subdir_item = DownloadItem {
            subdir: "packs/missing.media".to_string(),
            ..item.clone()
        };
        assert!(
            !is_item_already_verified(&mount_str, &missing_subdir_item, &controller)
                .await
                .expect("missing subdir returns false")
        );

        // 3. Pre-cancelled controller aborts with Cancelled error.
        let cancelled_ctrl = DownloadController::new();
        cancelled_ctrl.cancel();
        let cancel_err = is_item_already_verified(&mount_str, &item, &cancelled_ctrl)
            .await
            .expect_err("pre-cancelled controller must error");
        assert!(
            cancel_err.to_ascii_lowercase().contains("cancelled"),
            "expected cancelled error, got: {cancel_err}"
        );

        // 4. Paused controller cancelled mid-check unblocks and returns Cancelled error.
        let paused_ctrl = DownloadController::new();
        paused_ctrl.pause();
        let paused_ctrl_bg = paused_ctrl.clone();
        let mount_bg = mount_str.clone();
        let item_bg = item.clone();
        let task = tokio::spawn(async move {
            is_item_already_verified(&mount_bg, &item_bg, &paused_ctrl_bg).await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        paused_ctrl.cancel();
        let paused_cancel_err = task
            .await
            .expect("join verification task")
            .expect_err("cancelled paused verification must error");
        assert!(
            paused_cancel_err.to_ascii_lowercase().contains("cancelled"),
            "expected cancelled error, got: {paused_cancel_err}"
        );

        // 5. Symlinked destination file, symlinked subdir, and symlinked mount root are rejected.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let outside_dir = base_dir.join("outside");
            fs::create_dir_all(&outside_dir).expect("create outside dir");
            let outside_file = outside_dir.join("outside.perg");
            fs::write(&outside_file, payload).expect("write outside file");

            // Symlinked destination file
            let link_dest = packs_dir.join("linked.perg");
            symlink(&outside_file, &link_dest).expect("symlink dest");
            let linked_item = DownloadItem {
                filename: "linked.perg".to_string(),
                ..item.clone()
            };
            let dest_err = is_item_already_verified(&mount_str, &linked_item, &controller)
                .await
                .expect_err("symlinked destination file must be rejected");
            assert!(
                dest_err.contains("symlink"),
                "expected symlink error, got: {dest_err}"
            );

            // Symlinked subdir
            let link_subdir = base_dir.join("models");
            symlink(&outside_dir, &link_subdir).expect("symlink subdir");
            let linked_subdir_item = DownloadItem {
                subdir: "models".to_string(),
                filename: "outside.perg".to_string(),
                ..item.clone()
            };
            let subdir_err = is_item_already_verified(&mount_str, &linked_subdir_item, &controller)
                .await
                .expect_err("symlinked subdir must be rejected");
            assert!(
                subdir_err.contains("symlink"),
                "expected symlink subdir error, got: {subdir_err}"
            );

            // Symlinked mount_dir
            let link_mount = std::env::temp_dir().join(format!(
                "pergamon-verify-mount-link-{}-{nanos}",
                std::process::id()
            ));
            symlink(&base_dir, &link_mount).expect("symlink mount");
            let mount_err =
                is_item_already_verified(&link_mount.to_string_lossy(), &item, &controller)
                    .await
                    .expect_err("symlinked mount root must be rejected");
            assert!(
                mount_err.contains("symlink"),
                "expected symlink mount error, got: {mount_err}"
            );
            let _ = fs::remove_file(&link_mount);
        }

        let _ = fs::remove_dir_all(&base_dir);
    }
}

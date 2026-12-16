//! Tauri IPC command handlers exposed to the Pergamon Imager frontend.

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State};

use crate::catalog::{CatalogView, VaultEstimate, load_embedded_catalog};
use crate::clone::{CloneRequest, ExistingStickInfo, clone_stick, inspect_stick};
use crate::download::{DownloadController, ProgressEvent, ProgressPhase};
use crate::drives::{DriveInfo, is_safe_target_drive, list_removable_drives};
use crate::vault_code::{
    VaultSelection, decode_vault_code as decode_code, encode_vault_code as encode_code,
};

/// Event name used for streaming live progress updates to the frontend.
pub const PROGRESS_EVENT_NAME: &str = "imager://progress";

/// Managed Tauri application state shared across IPC commands.
#[derive(Default)]
pub struct AppState {
    pub controller: DownloadController,
}

/// Request payload sent by the UI when starting vault creation or update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateVaultRequest {
    pub selection: VaultSelection,
    pub drive_id: String,
    pub drive_capacity_bytes: u64,
    #[serde(default)]
    pub enable_p2p: bool,
    pub existing_mount_path: Option<String>,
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
    let mut decoded = decode_code(&input).map_err(|e| e.to_string())?;
    if decoded.pack_ids.is_empty() {
        let catalog = load_embedded_catalog().map_err(|e| e.to_string())?;
        if let Ok(defaults) = catalog.default_selection_for_preset(&decoded.preset_id) {
            decoded.pack_ids = defaults.pack_ids;
            if decoded.keeper_model_id == "none" {
                decoded.keeper_model_id = defaults.keeper_model_id;
            }
        }
    }
    Ok(decoded)
}

#[tauri::command]
pub fn list_drives() -> Result<Vec<DriveInfo>, String> {
    let drives = list_removable_drives().map_err(|e| e.to_string())?;
    Ok(drives.into_iter().filter(is_safe_target_drive).collect())
}

#[tauri::command]
pub fn inspect_existing_stick(mount_path: String) -> Result<ExistingStickInfo, String> {
    inspect_stick(&mount_path).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn start_create_vault(
    app: AppHandle,
    state: State<'_, AppState>,
    request: CreateVaultRequest,
) -> Result<(), String> {
    state.controller.reset();
    state.controller.set_p2p_enabled(request.enable_p2p);

    let catalog = load_embedded_catalog().map_err(|e| e.to_string())?;
    let estimate = catalog
        .estimate_vault(&request.selection, Some(request.drive_capacity_bytes))
        .map_err(|e| e.to_string())?;

    if !estimate.fits_drive {
        return Err("Selected USB drive is smaller than the required vault size.".to_string());
    }

    let _ = app.emit(
        PROGRESS_EVENT_NAME,
        ProgressEvent {
            phase: ProgressPhase::Error,
            current_item: String::new(),
            completed_bytes: 0,
            total_bytes: estimate.content_bytes,
            speed_bps: 0,
            eta_secs: None,
            message: "Disk flashing and pack streaming will be connected in Wave 2.".to_string(),
        },
    );

    Err("Vault creation backend is not yet wired in this scaffold.".to_string())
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
    state.controller.reset();
    let result = clone_stick(&request).await;
    if let Err(err) = result {
        let _ = app.emit(
            PROGRESS_EVENT_NAME,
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
        return Err(err.to_string());
    }
    Ok(())
}

//! Pergamon Imager — Tauri v2 backend library.
//!
//! All modules are pre-declared here so parallel implementation waves can work
//! on individual modules without colliding on `lib.rs`.

pub mod catalog;
pub mod clone;
pub mod commands;
pub mod download;
pub mod drives;
pub mod flasher;
pub mod helper;
pub mod p2p;
pub mod vault_code;

/// Launch the Pergamon Imager desktop application.
pub fn run() {
    tauri::Builder::default()
        .manage(commands::AppState::default())
        .invoke_handler(tauri::generate_handler![
            commands::list_catalog,
            commands::estimate_vault,
            commands::encode_vault_code,
            commands::decode_vault_code,
            commands::list_drives,
            commands::inspect_existing_stick,
            commands::start_create_vault,
            commands::pause_download,
            commands::resume_download,
            commands::cancel_operation,
            commands::set_p2p_enabled,
            commands::start_clone_stick,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Pergamon Imager");
}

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

/// Extract the first `pergamon://` deep-link URI from process CLI arguments (skipping `argv[0]`).
#[must_use]
pub fn extract_launch_deep_link_from_args<I, S>(args: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter().skip(1).find_map(|arg| {
        let trimmed = arg.as_ref().trim();
        if trimmed
            .get(..11)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("pergamon://"))
        {
            Some(trimmed.to_string())
        } else {
            None
        }
    })
}

/// Launch the Pergamon Imager desktop application.
pub fn run() {
    let launch_deep_link = extract_launch_deep_link_from_args(std::env::args());

    tauri::Builder::default()
        .manage(commands::AppState::with_launch_deep_link(launch_deep_link))
        .invoke_handler(tauri::generate_handler![
            commands::list_catalog,
            commands::estimate_vault,
            commands::encode_vault_code,
            commands::decode_vault_code,
            commands::get_launch_deep_link,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_pergamon_deep_link_from_cli_args_case_insensitively() {
        assert_eq!(
            extract_launch_deep_link_from_args([
                "pergamon-imager",
                "--verbose",
                "PERGAMON://vault/256G-NA-EN-ALL",
            ]),
            Some("PERGAMON://vault/256G-NA-EN-ALL".to_string())
        );
        assert_eq!(
            extract_launch_deep_link_from_args(["pergamon-imager", "https://example.com"]),
            None
        );
        assert_eq!(
            extract_launch_deep_link_from_args(["pergamon://ignored-as-argv0"]),
            None
        );
    }
}

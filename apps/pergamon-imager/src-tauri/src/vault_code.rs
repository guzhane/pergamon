//! Compact URL-safe Vault Code encoder/decoder and `pergamon://` deep-link parser.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// User-selected vault configuration exchanged between the UI, catalog estimator,
/// Vault Codes, and download planner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultSelection {
    /// Imager preset key (`"256"`, `"512"`, `"1000"`) or catalog preset ID
    /// (e.g. `"civilization-180"`, `"stronghold-500"`, `"archive-1000"`).
    pub preset_id: String,
    /// Media tier: `"diagrams"`, `"standard"`, or `"full"`.
    pub media_tier: String,
    /// Selected offline map region IDs (e.g. `["world-overview", "north-america"]`).
    pub regions: Vec<String>,
    /// Selected ISO 639-1 language codes (e.g. `["en"]`).
    pub languages: Vec<String>,
    /// Selected knowledge pack IDs.
    pub pack_ids: Vec<String>,
    /// Selected Keeper AI model ID (e.g. `"none"`, `"qwen2.5-1.5b"`).
    pub keeper_model_id: String,
    /// Optional specialist model IDs (e.g. `["whisper-base"]`).
    #[serde(default)]
    pub specialist_ids: Vec<String>,
}

impl Default for VaultSelection {
    fn default() -> Self {
        Self {
            preset_id: "256".to_string(),
            media_tier: "diagrams".to_string(),
            regions: vec!["world-overview".to_string(), "north-america".to_string()],
            languages: vec!["en".to_string()],
            pack_ids: Vec::new(),
            keeper_model_id: "none".to_string(),
            specialist_ids: Vec::new(),
        }
    }
}

/// Errors returned when encoding or decoding Vault Codes or deep links.
#[derive(Debug, Error)]
pub enum VaultCodeError {
    #[error("vault code is empty")]
    EmptyInput,
    #[error("invalid vault code format: {0}")]
    InvalidFormat(String),
    #[error("unsupported deep link scheme: {0}")]
    UnsupportedScheme(String),
}

/// Encode a `VaultSelection` into a compact human-shareable Vault Code.
///
/// Example: `256G-NA-EN-ALL`
pub fn encode_vault_code(selection: &VaultSelection) -> Result<String, VaultCodeError> {
    let size_tag = match selection.preset_id.as_str() {
        "256" | "civilization-180" => "256G",
        "512" | "stronghold-500" => "512G",
        "1000" | "archive-1000" => "1TB",
        "essential-64" => "64G",
        _ => "CUSTOM",
    };

    let region_tag = selection
        .regions
        .iter()
        .find(|r| r.as_str() != "world-overview")
        .map(|r| region_to_short(r))
        .unwrap_or("GLB");

    let lang_tag = selection
        .languages
        .first()
        .map(|l| l.to_ascii_uppercase())
        .unwrap_or_else(|| "EN".to_string());

    let pack_tag = if selection.pack_ids.is_empty() || selection.pack_ids.len() >= 20 {
        "ALL".to_string()
    } else {
        format!("P{}", selection.pack_ids.len())
    };

    Ok(format!("{size_tag}-{region_tag}-{lang_tag}-{pack_tag}"))
}

/// Decode a Vault Code or `pergamon://vault/...` deep link into a `VaultSelection`.
pub fn decode_vault_code(input: &str) -> Result<VaultSelection, VaultCodeError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(VaultCodeError::EmptyInput);
    }

    let code = if trimmed.starts_with("pergamon://") {
        parse_deep_link(trimmed)?
    } else {
        trimmed.to_string()
    };

    let parts: Vec<&str> = code.split('-').collect();
    if parts.len() < 3 {
        return Err(VaultCodeError::InvalidFormat(code));
    }

    let (preset_id, media_tier) = match parts[0].to_ascii_uppercase().as_str() {
        "256G" => ("256", "diagrams"),
        "512G" => ("512", "standard"),
        "1TB" | "1000G" => ("1000", "full"),
        "64G" => ("essential-64", "diagrams"),
        other => {
            return Err(VaultCodeError::InvalidFormat(format!(
                "unknown preset tag '{other}'"
            )));
        }
    };

    let mut regions = vec!["world-overview".to_string()];
    if let Some(region_id) = short_to_region(parts[1]) {
        regions.push(region_id.to_string());
    }

    let mut languages = vec!["en".to_string()];
    let lang = parts[2].to_ascii_lowercase();
    if lang != "en" && !lang.is_empty() {
        languages.push(lang);
    }

    Ok(VaultSelection {
        preset_id: preset_id.to_string(),
        media_tier: media_tier.to_string(),
        regions,
        languages,
        pack_ids: Vec::new(),
        keeper_model_id: "none".to_string(),
        specialist_ids: Vec::new(),
    })
}

/// Extract the Vault Code payload from a `pergamon://vault/<code-or-query>` URI.
pub fn parse_deep_link(uri: &str) -> Result<String, VaultCodeError> {
    let rest = uri
        .strip_prefix("pergamon://")
        .ok_or_else(|| VaultCodeError::UnsupportedScheme(uri.to_string()))?;

    let payload = rest
        .strip_prefix("vault/")
        .unwrap_or(rest)
        .trim_matches('/');

    if payload.is_empty() {
        return Err(VaultCodeError::InvalidFormat(uri.to_string()));
    }

    Ok(payload.to_string())
}

fn region_to_short(region_id: &str) -> &'static str {
    match region_id {
        "north-america" => "NA",
        "europe" => "EU",
        "asia" => "AS",
        "africa" => "AF",
        "south-america" => "SA",
        "oceania" => "OC",
        _ => "GLB",
    }
}

fn short_to_region(short: &str) -> Option<&'static str> {
    match short.to_ascii_uppercase().as_str() {
        "NA" => Some("north-america"),
        "EU" => Some("europe"),
        "AS" => Some("asia"),
        "AF" => Some("africa"),
        "SA" => Some("south-america"),
        "OC" => Some("oceania"),
        _ => None,
    }
}

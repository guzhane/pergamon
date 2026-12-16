//! Compact URL-safe Vault Code encoder/decoder and `pergamon://` deep-link parser.
//!
//! # Vault Code Format (v1)
//!
//! ```text
//! [V1-]<PRESET>-<REGIONS>-<LANGS>-<PACKS>[-<OPT>...]
//! ```
//!
//! - Optional version prefix: `V1-` (implicit when omitted on encode; unknown versions rejected).
//! - `<PRESET>`: `64G`, `256G`, `512G`, `1TB` (also accepts `1000G` on decode).
//! - `<REGIONS>`: `+`-separated region codes (`NA`, `EU`, `AS`, `AF`, `SA`, `OC`) or `GLB`
//!   for global/world-overview only.
//! - `<LANGS>`: `+`-separated ISO 639-1 language codes (e.g. `EN`, `EN+ES`) or `NONE`.
//! - `<PACKS>`:
//!   - `ALL` — all canonical catalog packs
//!   - `ESS` — all essential catalog packs (`essential-64` set)
//!   - `P0` — empty pack list (no knowledge packs)
//!   - `P<HEX>` — uppercase hex bitmask against canonical catalog pack order
//!   - `PS.<slug1>+<slug2>` — fallback for non-catalog custom pack slugs (`-` escaped as `~`)
//! - Optional trailing segments (omitted when matching preset defaults):
//!   - `MD` / `MS` / `MF` — media tier override (`diagrams`, `standard`, `full`)
//!   - `K0`, `K360M`, `K0.5B`, `K1.7B`, `K1.5B`, `K7B`, `K14B`, `K32B`, or `K~<id>` — Keeper model
//!   - `W0` — exclude `world-overview` base map
//!   - `S<tok1>+<tok2>` — specialist models (`WB`, `OM`, `MV`, or `~<id>`)

use std::collections::HashSet;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::catalog::{Catalog, load_embedded_catalog};

/// Maximum accepted length for a Vault Code or `pergamon://` deep-link URI.
pub const MAX_INPUT_LEN: usize = 2048;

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
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VaultCodeError {
    #[error("vault code is empty")]
    EmptyInput,
    #[error("input exceeds maximum length of {max} characters (got {actual})")]
    InputTooLong { max: usize, actual: usize },
    #[error("invalid vault code format: {0}")]
    InvalidFormat(String),
    #[error("unsupported deep link scheme: {0}")]
    UnsupportedScheme(String),
}

struct CanonicalCatalogData {
    all_pack_ids: Vec<String>,
    essential_pack_ids: Vec<String>,
}

fn canonical_catalog() -> &'static CanonicalCatalogData {
    static CACHE: OnceLock<CanonicalCatalogData> = OnceLock::new();
    CACHE.get_or_init(|| {
        let catalog: Catalog =
            load_embedded_catalog().expect("embedded catalog JSON must be valid");
        let mut all_pack_ids = Vec::new();
        let mut essential_pack_ids = Vec::new();
        for pillar in &catalog.pillars {
            for pack in &pillar.packs {
                all_pack_ids.push(pack.id.clone());
                if pack.essential {
                    essential_pack_ids.push(pack.id.clone());
                }
            }
        }
        CanonicalCatalogData {
            all_pack_ids,
            essential_pack_ids,
        }
    })
}

/// Encode a `VaultSelection` into a compact, URL-safe, human-shareable Vault Code.
///
/// Standard builds use a compact readable form (e.g. `256G-NA-EN-ALL`,
/// `1TB-NA+EU-EN-ALL`). Custom packs, media tiers, Keeper models, specialists,
/// or excluded `world-overview` maps are encoded losslessly so every field of
/// `VaultSelection` round-trips cleanly.
pub fn encode_vault_code(selection: &VaultSelection) -> Result<String, VaultCodeError> {
    let (size_tag, default_tier, default_keeper) = preset_encode_info(&selection.preset_id)?;

    // Validate media tier.
    if !matches!(
        selection.media_tier.as_str(),
        "diagrams" | "standard" | "full"
    ) {
        return Err(VaultCodeError::InvalidFormat(format!(
            "unknown media tier '{}'",
            selection.media_tier
        )));
    }

    // Regions: track world-overview separately via optional W0 flag.
    let mut has_world_overview = false;
    let mut region_set: HashSet<&'static str> = HashSet::new();
    for r in &selection.regions {
        if r == "world-overview" {
            has_world_overview = true;
        } else if let Some(short) = region_to_short(r) {
            region_set.insert(short);
        } else {
            return Err(VaultCodeError::InvalidFormat(format!(
                "unknown region '{r}'"
            )));
        }
    }

    let region_codes: Vec<&'static str> = CANONICAL_REGION_SHORTS
        .iter()
        .copied()
        .filter(|code| region_set.contains(code))
        .collect();
    let region_tag = if region_codes.is_empty() {
        "GLB".to_string()
    } else {
        region_codes.join("+")
    };

    // Languages: deduplicated, preserving order.
    let mut langs_out: Vec<String> = Vec::new();
    for lang in &selection.languages {
        let trimmed = lang.trim();
        if !is_valid_lang_code(trimmed) {
            return Err(VaultCodeError::InvalidFormat(format!(
                "invalid language code '{lang}'"
            )));
        }
        let upper = trimmed.to_ascii_uppercase();
        if !langs_out.contains(&upper) {
            langs_out.push(upper);
        }
    }
    let lang_tag = if langs_out.is_empty() {
        "NONE".to_string()
    } else {
        langs_out.join("+")
    };

    // Packs: ALL, ESS, P0, P<hex>, or PS.<escaped slugs>.
    let pack_tag = encode_packs(&selection.pack_ids)?;

    let mut segments = vec![size_tag.to_string(), region_tag, lang_tag, pack_tag];

    // Optional media tier override.
    if selection.media_tier != default_tier {
        let tier_tag = match selection.media_tier.as_str() {
            "diagrams" => "MD",
            "standard" => "MS",
            "full" => "MF",
            _ => unreachable!(),
        };
        segments.push(tier_tag.to_string());
    }

    // Optional Keeper model override.
    let keeper_norm = selection.keeper_model_id.trim();
    if keeper_norm.is_empty() {
        return Err(VaultCodeError::InvalidFormat(
            "keeper model ID cannot be empty".to_string(),
        ));
    }
    if !keeper_norm.eq_ignore_ascii_case(default_keeper) {
        segments.push(encode_keeper_model(keeper_norm)?);
    }

    // Optional world-overview exclusion flag.
    if !has_world_overview {
        segments.push("W0".to_string());
    }

    // Optional specialist models.
    if !selection.specialist_ids.is_empty() {
        let mut spec_tokens: Vec<String> = Vec::new();
        for spec in &selection.specialist_ids {
            let tok = encode_specialist(spec.trim())?;
            if !spec_tokens.contains(&tok) {
                spec_tokens.push(tok);
            }
        }
        if !spec_tokens.is_empty() {
            segments.push(format!("S{}", spec_tokens.join("+")));
        }
    }

    let encoded = segments.join("-");
    if encoded.len() > MAX_INPUT_LEN {
        return Err(VaultCodeError::InputTooLong {
            max: MAX_INPUT_LEN,
            actual: encoded.len(),
        });
    }

    Ok(encoded)
}

/// Decode a Vault Code or `pergamon://` deep link into a `VaultSelection`.
pub fn decode_vault_code(input: &str) -> Result<VaultSelection, VaultCodeError> {
    if input.len() > MAX_INPUT_LEN {
        return Err(VaultCodeError::InputTooLong {
            max: MAX_INPUT_LEN,
            actual: input.len(),
        });
    }

    if input.contains('\0') {
        return Err(VaultCodeError::InvalidFormat(
            "control characters are not allowed".to_string(),
        ));
    }

    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(VaultCodeError::EmptyInput);
    }

    if trimmed.chars().any(char::is_control) {
        return Err(VaultCodeError::InvalidFormat(
            "control characters are not allowed".to_string(),
        ));
    }

    if let Some(scheme) = detect_uri_scheme(trimmed) {
        if scheme.eq_ignore_ascii_case("pergamon") {
            return parse_deep_link(trimmed);
        }
        return Err(VaultCodeError::UnsupportedScheme(scheme.to_string()));
    }

    decode_raw_vault_code(trimmed)
}

/// Parse a `pergamon://` deep-link URI into a `VaultSelection`.
///
/// Supported forms:
/// - `pergamon://vault/<vault-code>` (URL-decoded)
/// - `pergamon://build?code=<vault-code>`
/// - `pergamon://build?preset=256&regions=north-america,europe&langs=en,es&keeper=qwen2.5-1.5b&packs=...`
pub fn parse_deep_link(uri: &str) -> Result<VaultSelection, VaultCodeError> {
    if uri.len() > MAX_INPUT_LEN {
        return Err(VaultCodeError::InputTooLong {
            max: MAX_INPUT_LEN,
            actual: uri.len(),
        });
    }

    if uri.contains('\0') {
        return Err(VaultCodeError::InvalidFormat(
            "deep link contains control characters".to_string(),
        ));
    }

    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return Err(VaultCodeError::EmptyInput);
    }

    if trimmed.chars().any(char::is_control) {
        return Err(VaultCodeError::InvalidFormat(
            "deep link contains control characters".to_string(),
        ));
    }

    let rest = strip_pergamon_scheme(trimmed)?;
    // Strip any fragment (`#...`).
    let without_fragment = rest.split('#').next().unwrap_or(rest);
    let (route_part, query_part) = match without_fragment.split_once('?') {
        Some((route, query)) => (route, Some(query)),
        None => (without_fragment, None),
    };

    let route_trimmed = route_part.trim_end_matches('/');
    let (host, path) = match route_trimmed.split_once('/') {
        Some((h, p)) => (h, Some(p)),
        None => (route_trimmed, None),
    };

    if host.eq_ignore_ascii_case("vault") {
        if let Some(raw_code) = path {
            let raw_code = raw_code.trim_matches('/');
            if raw_code.is_empty() {
                return Err(VaultCodeError::InvalidFormat(
                    "missing vault code in pergamon://vault/ link".to_string(),
                ));
            }
            let decoded_code = percent_decode(raw_code)?;
            let decoded_trimmed = decoded_code.trim();
            if decoded_trimmed.is_empty() {
                return Err(VaultCodeError::EmptyInput);
            }
            if detect_uri_scheme(decoded_trimmed).is_some() {
                return Err(VaultCodeError::InvalidFormat(
                    "nested URI scheme is not allowed in vault code".to_string(),
                ));
            }
            return decode_raw_vault_code(decoded_trimmed);
        }

        if let Some(query) = query_part {
            return parse_build_query(query);
        }

        return Err(VaultCodeError::InvalidFormat(
            "missing vault code in pergamon://vault/ link".to_string(),
        ));
    }

    if host.eq_ignore_ascii_case("build") {
        if let Some(extra_path) = path
            && !extra_path.is_empty()
        {
            return Err(VaultCodeError::InvalidFormat(format!(
                "unexpected path '/{extra_path}' on pergamon://build link"
            )));
        }
        let query = query_part.ok_or_else(|| {
            VaultCodeError::InvalidFormat(
                "missing query parameters in pergamon://build link".to_string(),
            )
        })?;
        return parse_build_query(query);
    }

    Err(VaultCodeError::InvalidFormat(format!(
        "unknown pergamon:// deep link target '{host}'"
    )))
}

fn decode_raw_vault_code(code: &str) -> Result<VaultSelection, VaultCodeError> {
    let parts: Vec<&str> = code.split('-').collect();
    if parts.is_empty() {
        return Err(VaultCodeError::EmptyInput);
    }

    // Check optional version prefix (e.g. `V1-...`).
    let parts = if let Some(first) = parts.first()
        && is_version_prefix(first)
    {
        if !first.eq_ignore_ascii_case("V1") {
            return Err(VaultCodeError::InvalidFormat(format!(
                "unsupported vault code version '{first}'"
            )));
        }
        &parts[1..]
    } else {
        &parts[..]
    };

    if parts.len() < 3 {
        return Err(VaultCodeError::InvalidFormat(format!(
            "expected at least 3 dash-separated segments in '{code}'"
        )));
    }

    let (preset_id, default_tier, default_keeper, default_packs_kind) =
        preset_decode_info(parts[0])?;

    let mut media_tier = default_tier.to_string();
    let mut keeper_model_id = default_keeper.to_string();
    let mut exclude_world = false;
    let mut specialist_ids: Vec<String> = Vec::new();

    // Parse regions segment.
    let regional_ids = decode_region_segment(parts[1])?;

    // Parse languages segment.
    let languages = decode_lang_segment(parts[2])?;

    // Parse packs segment (or default to preset packs for 3-segment legacy codes).
    let pack_ids = if parts.len() >= 4 {
        decode_pack_segment(parts[3])?
    } else {
        default_packs_for_kind(default_packs_kind)
    };

    // Parse optional trailing flags.
    let mut seen_tier = false;
    let mut seen_keeper = false;
    let mut seen_world = false;
    let mut seen_specialists = false;

    for &seg in parts.iter().skip(4) {
        if seg.is_empty() {
            return Err(VaultCodeError::InvalidFormat(format!(
                "empty segment in vault code '{code}'"
            )));
        }
        let upper = seg.to_ascii_uppercase();
        if matches!(upper.as_str(), "MD" | "MS" | "MF") {
            if seen_tier {
                return Err(VaultCodeError::InvalidFormat(
                    "duplicate media tier flag".to_string(),
                ));
            }
            seen_tier = true;
            media_tier = match upper.as_str() {
                "MD" => "diagrams".to_string(),
                "MS" => "standard".to_string(),
                "MF" => "full".to_string(),
                _ => unreachable!(),
            };
        } else if upper == "W0" || upper == "W1" {
            if seen_world {
                return Err(VaultCodeError::InvalidFormat(
                    "duplicate world-overview flag".to_string(),
                ));
            }
            seen_world = true;
            exclude_world = upper == "W0";
        } else if upper.starts_with('K') {
            if seen_keeper {
                return Err(VaultCodeError::InvalidFormat(
                    "duplicate keeper model flag".to_string(),
                ));
            }
            seen_keeper = true;
            keeper_model_id = decode_keeper_model(seg)?;
        } else if upper.starts_with('S') {
            if seen_specialists {
                return Err(VaultCodeError::InvalidFormat(
                    "duplicate specialist models flag".to_string(),
                ));
            }
            seen_specialists = true;
            specialist_ids = decode_specialists_segment(&seg[1..])?;
        } else {
            return Err(VaultCodeError::InvalidFormat(format!(
                "unrecognized option segment '{seg}'"
            )));
        }
    }

    let mut regions = Vec::with_capacity(regional_ids.len() + usize::from(!exclude_world));
    if !exclude_world {
        regions.push("world-overview".to_string());
    }
    regions.extend(regional_ids);

    Ok(VaultSelection {
        preset_id: preset_id.to_string(),
        media_tier,
        regions,
        languages,
        pack_ids,
        keeper_model_id,
        specialist_ids,
    })
}

fn set_unique_param<T>(slot: &mut Option<T>, val: T, name: &str) -> Result<(), VaultCodeError> {
    if slot.is_some() {
        return Err(VaultCodeError::InvalidFormat(format!(
            "duplicate '{name}' query parameter"
        )));
    }
    *slot = Some(val);
    Ok(())
}

fn parse_build_query(query: &str) -> Result<VaultSelection, VaultCodeError> {
    if query.is_empty() {
        return Err(VaultCodeError::InvalidFormat(
            "empty query string in pergamon://build link".to_string(),
        ));
    }

    let mut code_param: Option<String> = None;
    let mut preset_param: Option<String> = None;
    let mut tier_param: Option<String> = None;
    let mut regions_param: Option<String> = None;
    let mut langs_param: Option<String> = None;
    let mut keeper_param: Option<String> = None;
    let mut packs_param: Option<String> = None;
    let mut specialists_param: Option<String> = None;
    let mut world_param: Option<bool> = None;

    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = pair.split_once('=').ok_or_else(|| {
            VaultCodeError::InvalidFormat(format!("malformed query parameter '{pair}'"))
        })?;
        let key = percent_decode(raw_k)?.to_ascii_lowercase();
        let val = percent_decode(raw_v)?;

        match key.as_str() {
            "code" => set_unique_param(&mut code_param, val, "code")?,
            "preset" => set_unique_param(&mut preset_param, val, "preset")?,
            "tier" | "media_tier" => set_unique_param(&mut tier_param, val, "tier")?,
            "regions" | "region" => set_unique_param(&mut regions_param, val, "regions")?,
            "langs" | "languages" | "lang" => set_unique_param(&mut langs_param, val, "langs")?,
            "keeper" | "keeper_model" => set_unique_param(&mut keeper_param, val, "keeper")?,
            "packs" => set_unique_param(&mut packs_param, val, "packs")?,
            "specialists" => set_unique_param(&mut specialists_param, val, "specialists")?,
            "world" | "world_overview" => {
                let parsed = match val.trim().to_ascii_lowercase().as_str() {
                    "0" | "false" | "no" => false,
                    "1" | "true" | "yes" => true,
                    other => {
                        return Err(VaultCodeError::InvalidFormat(format!(
                            "invalid world parameter '{other}'"
                        )));
                    }
                };
                set_unique_param(&mut world_param, parsed, "world")?;
            }
            _ => {
                // Ignore unrecognized query parameters (e.g. utm_*), as long as
                // at least `code` or `preset` is present.
            }
        }
    }

    if code_param.is_some() && preset_param.is_some() {
        return Err(VaultCodeError::InvalidFormat(
            "cannot specify both 'code' and 'preset' query parameters".to_string(),
        ));
    }

    let mut selection = if let Some(raw_code) = code_param {
        let trimmed = raw_code.trim();
        if trimmed.is_empty() {
            return Err(VaultCodeError::EmptyInput);
        }
        if detect_uri_scheme(trimmed).is_some() {
            return Err(VaultCodeError::InvalidFormat(
                "nested URI scheme is not allowed in code parameter".to_string(),
            ));
        }
        decode_raw_vault_code(trimmed)?
    } else if let Some(preset_raw) = preset_param {
        let (preset_id, default_tier, default_keeper, default_packs_kind) =
            preset_decode_info(preset_raw.trim())?;
        let default_regions = default_regions_for_preset(preset_id);
        VaultSelection {
            preset_id: preset_id.to_string(),
            media_tier: default_tier.to_string(),
            regions: default_regions,
            languages: vec!["en".to_string()],
            pack_ids: default_packs_for_kind(default_packs_kind),
            keeper_model_id: default_keeper.to_string(),
            specialist_ids: Vec::new(),
        }
    } else {
        return Err(VaultCodeError::InvalidFormat(
            "pergamon://build link requires a 'code' or 'preset' query parameter".to_string(),
        ));
    };

    if let Some(tier_raw) = tier_param {
        let tier = tier_raw.trim().to_ascii_lowercase();
        if !matches!(tier.as_str(), "diagrams" | "standard" | "full") {
            return Err(VaultCodeError::InvalidFormat(format!(
                "unknown media tier '{tier_raw}'"
            )));
        }
        selection.media_tier = tier;
    }

    if let Some(regions_raw) = regions_param {
        let trimmed = regions_raw.trim();
        if trimmed.is_empty() {
            return Err(VaultCodeError::InvalidFormat(
                "empty 'regions' query parameter".to_string(),
            ));
        }

        let mut parsed_regions: Vec<String> = Vec::new();
        let include_world = if trimmed.eq_ignore_ascii_case("none") {
            world_param.unwrap_or(false)
        } else {
            let mut inc = world_param
                .unwrap_or_else(|| selection.regions.iter().any(|r| r == "world-overview"));
            for token in trimmed.split([',', '+']) {
                let tok = token.trim();
                if tok.is_empty() {
                    return Err(VaultCodeError::InvalidFormat(
                        "empty region entry in query".to_string(),
                    ));
                }
                if tok.eq_ignore_ascii_case("world-overview") || tok.eq_ignore_ascii_case("glb") {
                    if world_param == Some(false) {
                        return Err(VaultCodeError::InvalidFormat(
                            "conflicting 'regions' and 'world=0' parameters".to_string(),
                        ));
                    }
                    inc = true;
                } else if let Some(canonical) = parse_region_token(tok) {
                    let s = canonical.to_string();
                    if !parsed_regions.contains(&s) {
                        parsed_regions.push(s);
                    }
                } else {
                    return Err(VaultCodeError::InvalidFormat(format!(
                        "unknown region '{tok}'"
                    )));
                }
            }
            inc
        };

        let mut final_regions =
            Vec::with_capacity(parsed_regions.len() + usize::from(include_world));
        if include_world {
            final_regions.push("world-overview".to_string());
        }
        final_regions.extend(parsed_regions);
        selection.regions = final_regions;
    } else if let Some(include_world) = world_param {
        let has_world = selection.regions.iter().any(|r| r == "world-overview");
        if include_world && !has_world {
            selection.regions.insert(0, "world-overview".to_string());
        } else if !include_world && has_world {
            selection.regions.retain(|r| r != "world-overview");
        }
    }

    if let Some(langs_raw) = langs_param {
        let trimmed = langs_raw.trim();
        let mut langs = Vec::new();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("none") {
            for token in trimmed.split([',', '+']) {
                let tok = token.trim();
                if !is_valid_lang_code(tok) {
                    return Err(VaultCodeError::InvalidFormat(format!(
                        "invalid language code '{tok}'"
                    )));
                }
                let lower = tok.to_ascii_lowercase();
                if !langs.contains(&lower) {
                    langs.push(lower);
                }
            }
        }
        selection.languages = langs;
    }

    if let Some(keeper_raw) = keeper_param {
        selection.keeper_model_id = parse_keeper_query_value(keeper_raw.trim())?;
    }

    if let Some(packs_raw) = packs_param {
        selection.pack_ids = parse_packs_query_value(packs_raw.trim())?;
    }

    if let Some(specs_raw) = specialists_param {
        let trimmed = specs_raw.trim();
        let mut specs = Vec::new();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("none") {
            for token in trimmed.split([',', '+']) {
                let tok = token.trim();
                if tok.is_empty() {
                    return Err(VaultCodeError::InvalidFormat(
                        "empty specialist entry in query".to_string(),
                    ));
                }
                let id = parse_specialist_token(tok)?;
                if !specs.contains(&id) {
                    specs.push(id);
                }
            }
        }
        selection.specialist_ids = specs;
    }

    Ok(selection)
}

#[derive(Debug, Clone, Copy)]
enum DefaultPacksKind {
    All,
    Essential,
}

fn default_packs_for_kind(kind: DefaultPacksKind) -> Vec<String> {
    let cat = canonical_catalog();
    match kind {
        DefaultPacksKind::All => cat.all_pack_ids.clone(),
        DefaultPacksKind::Essential => cat.essential_pack_ids.clone(),
    }
}

fn default_regions_for_preset(preset_id: &str) -> Vec<String> {
    match preset_id {
        "essential-64" => vec!["world-overview".to_string()],
        "1000" => vec![
            "world-overview".to_string(),
            "north-america".to_string(),
            "europe".to_string(),
        ],
        _ => vec!["world-overview".to_string(), "north-america".to_string()],
    }
}

fn preset_encode_info(
    preset_id: &str,
) -> Result<(&'static str, &'static str, &'static str), VaultCodeError> {
    match preset_id {
        "256" | "civilization-180" => Ok(("256G", "diagrams", "qwen2.5-1.5b")),
        "512" | "stronghold-500" => Ok(("512G", "standard", "qwen2.5-1.5b")),
        "1000" | "archive-1000" => Ok(("1TB", "full", "qwen2.5-7b")),
        "essential-64" | "64" => Ok(("64G", "diagrams", "none")),
        other => Err(VaultCodeError::InvalidFormat(format!(
            "unknown preset ID '{other}'"
        ))),
    }
}

fn preset_decode_info(
    tag: &str,
) -> Result<(&'static str, &'static str, &'static str, DefaultPacksKind), VaultCodeError> {
    match tag.to_ascii_uppercase().as_str() {
        "256" | "256G" | "CIVILIZATION-180" => {
            Ok(("256", "diagrams", "qwen2.5-1.5b", DefaultPacksKind::All))
        }
        "512" | "512G" | "STRONGHOLD-500" => {
            Ok(("512", "standard", "qwen2.5-1.5b", DefaultPacksKind::All))
        }
        "1000" | "1000G" | "1TB" | "ARCHIVE-1000" => {
            Ok(("1000", "full", "qwen2.5-7b", DefaultPacksKind::All))
        }
        "64" | "64G" | "ESSENTIAL-64" => Ok((
            "essential-64",
            "diagrams",
            "none",
            DefaultPacksKind::Essential,
        )),
        _ => Err(VaultCodeError::InvalidFormat(format!(
            "unknown preset tag '{tag}'"
        ))),
    }
}

const CANONICAL_REGION_SHORTS: &[&str] = &["NA", "EU", "AS", "AF", "SA", "OC"];

fn region_to_short(region_id: &str) -> Option<&'static str> {
    match region_id {
        "north-america" => Some("NA"),
        "europe" => Some("EU"),
        "asia" => Some("AS"),
        "africa" => Some("AF"),
        "south-america" => Some("SA"),
        "oceania" => Some("OC"),
        _ => None,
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

fn parse_region_token(tok: &str) -> Option<&'static str> {
    if let Some(r) = short_to_region(tok) {
        return Some(r);
    }
    match tok.to_ascii_lowercase().as_str() {
        "north-america" => Some("north-america"),
        "europe" => Some("europe"),
        "asia" => Some("asia"),
        "africa" => Some("africa"),
        "south-america" => Some("south-america"),
        "oceania" => Some("oceania"),
        _ => None,
    }
}

fn decode_region_segment(seg: &str) -> Result<Vec<String>, VaultCodeError> {
    if seg.is_empty() {
        return Err(VaultCodeError::InvalidFormat(
            "empty region segment".to_string(),
        ));
    }
    if seg.eq_ignore_ascii_case("GLB") || seg.eq_ignore_ascii_case("NONE") {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    for tok in seg.split('+') {
        if tok.is_empty() {
            return Err(VaultCodeError::InvalidFormat(format!(
                "empty region code in '{seg}'"
            )));
        }
        let region_id = short_to_region(tok)
            .ok_or_else(|| VaultCodeError::InvalidFormat(format!("unknown region code '{tok}'")))?;
        let s = region_id.to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    Ok(out)
}

fn decode_lang_segment(seg: &str) -> Result<Vec<String>, VaultCodeError> {
    if seg.is_empty() {
        return Err(VaultCodeError::InvalidFormat(
            "empty language segment".to_string(),
        ));
    }
    if seg.eq_ignore_ascii_case("NONE") {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    for tok in seg.split('+') {
        if !is_valid_lang_code(tok) {
            return Err(VaultCodeError::InvalidFormat(format!(
                "invalid language code '{tok}'"
            )));
        }
        let lower = tok.to_ascii_lowercase();
        if !out.contains(&lower) {
            out.push(lower);
        }
    }
    Ok(out)
}

fn is_valid_lang_code(code: &str) -> bool {
    (2..=3).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_alphabetic())
}

fn encode_packs(pack_ids: &[String]) -> Result<String, VaultCodeError> {
    let cat = canonical_catalog();
    encode_packs_with_catalog(pack_ids, &cat.all_pack_ids, &cat.essential_pack_ids)
}

fn encode_packs_with_catalog(
    pack_ids: &[String],
    all_pack_ids: &[String],
    essential_pack_ids: &[String],
) -> Result<String, VaultCodeError> {
    if pack_ids.is_empty() {
        return Ok("P0".to_string());
    }

    let selected: HashSet<&str> = pack_ids.iter().map(String::as_str).collect();

    // Match selected pack IDs against canonical catalog order.
    let mut matched_indices = Vec::with_capacity(selected.len());
    for (idx, catalog_id) in all_pack_ids.iter().enumerate() {
        if selected.contains(catalog_id.as_str()) {
            matched_indices.push(idx);
        }
    }

    if matched_indices.len() == selected.len() {
        if matched_indices.len() == all_pack_ids.len() {
            return Ok("ALL".to_string());
        }
        if !essential_pack_ids.is_empty()
            && selected.len() == essential_pack_ids.len()
            && essential_pack_ids
                .iter()
                .all(|id| selected.contains(id.as_str()))
        {
            return Ok("ESS".to_string());
        }

        // Encode arbitrary-width bitmask nibble-by-nibble (4 catalog indices per hex char).
        let max_idx = *matched_indices.last().expect("non-empty matched_indices");
        let nibble_count = (max_idx / 4) + 1;
        let mut nibbles = vec![0u8; nibble_count];
        for idx in matched_indices {
            nibbles[idx / 4] |= 1u8 << (idx % 4);
        }
        const HEX_CHARS: &[u8; 16] = b"0123456789ABCDEF";
        let mut hex = String::with_capacity(1 + nibble_count);
        hex.push('P');
        for &nibble in nibbles.iter().rev() {
            hex.push(HEX_CHARS[usize::from(nibble)] as char);
        }
        return Ok(hex);
    }

    // Fallback for custom/non-catalog pack slugs: deterministic sorted list.
    let mut slugs: Vec<String> = selected.into_iter().map(str::to_string).collect();
    slugs.sort();
    let mut encoded = Vec::with_capacity(slugs.len());
    for slug in &slugs {
        if !is_valid_slug(slug) {
            return Err(VaultCodeError::InvalidFormat(format!(
                "invalid pack slug '{slug}'"
            )));
        }
        encoded.push(slug.replace('-', "~"));
    }
    Ok(format!("PS.{}", encoded.join("+")))
}

fn decode_pack_segment(seg: &str) -> Result<Vec<String>, VaultCodeError> {
    let cat = canonical_catalog();
    decode_pack_segment_with_catalog(seg, &cat.all_pack_ids, &cat.essential_pack_ids)
}

fn decode_pack_segment_with_catalog(
    seg: &str,
    all_pack_ids: &[String],
    essential_pack_ids: &[String],
) -> Result<Vec<String>, VaultCodeError> {
    if seg.is_empty() {
        return Err(VaultCodeError::InvalidFormat(
            "empty packs segment".to_string(),
        ));
    }

    let upper = seg.to_ascii_uppercase();

    if upper == "ALL" {
        return Ok(all_pack_ids.to_vec());
    }
    if upper == "ESS" {
        return Ok(essential_pack_ids.to_vec());
    }
    if upper == "NONE" || upper == "P0" {
        return Ok(Vec::new());
    }

    if seg
        .as_bytes()
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"PS."))
    {
        let rest = &seg[3..];
        if rest.is_empty() {
            return Err(VaultCodeError::InvalidFormat(
                "empty custom pack list 'PS.'".to_string(),
            ));
        }
        let mut slugs = Vec::new();
        for tok in rest.split('+') {
            let unescaped = tok.replace('~', "-").to_ascii_lowercase();
            if !is_valid_slug(&unescaped) {
                return Err(VaultCodeError::InvalidFormat(format!(
                    "invalid custom pack slug '{tok}'"
                )));
            }
            if !slugs.contains(&unescaped) {
                slugs.push(unescaped);
            }
        }
        return Ok(slugs);
    }

    if let Some(hex_str) = upper.strip_prefix('P') {
        if hex_str.is_empty() || !hex_str.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(VaultCodeError::InvalidFormat(format!(
                "invalid pack bitmask '{seg}'"
            )));
        }
        let trimmed_hex = hex_str.trim_start_matches('0');
        if trimmed_hex.is_empty() {
            return Ok(Vec::new());
        }
        let mut packs = Vec::new();
        for (nibble_pos, byte) in trimmed_hex.bytes().rev().enumerate() {
            let nibble = hex_val(byte).expect("validated ASCII hex digit");
            for bit in 0..4usize {
                if (nibble >> bit) & 1 == 1 {
                    let idx = nibble_pos
                        .checked_mul(4)
                        .and_then(|v| v.checked_add(bit))
                        .ok_or_else(|| {
                            VaultCodeError::InvalidFormat(format!("pack bitmask overflow '{seg}'"))
                        })?;
                    let id = all_pack_ids.get(idx).ok_or_else(|| {
                        VaultCodeError::InvalidFormat(format!(
                            "pack bitmask '{seg}' references unknown pack bits"
                        ))
                    })?;
                    packs.push(id.clone());
                }
            }
        }
        return Ok(packs);
    }

    Err(VaultCodeError::InvalidFormat(format!(
        "unknown packs tag '{seg}'"
    )))
}

fn parse_packs_query_value(raw: &str) -> Result<Vec<String>, VaultCodeError> {
    if raw.is_empty() || raw.eq_ignore_ascii_case("none") || raw.eq_ignore_ascii_case("p0") {
        return Ok(Vec::new());
    }
    if raw.eq_ignore_ascii_case("all") {
        return Ok(canonical_catalog().all_pack_ids.clone());
    }
    if raw.eq_ignore_ascii_case("ess") || raw.eq_ignore_ascii_case("essential") {
        return Ok(canonical_catalog().essential_pack_ids.clone());
    }
    if raw
        .as_bytes()
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"PS."))
    {
        return decode_pack_segment(raw);
    }
    // Check if it is a `P<hex>` bitmask (starts with P/p followed exclusively by hex digits).
    if raw.len() >= 2
        && (raw.starts_with('P') || raw.starts_with('p'))
        && raw[1..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        return decode_pack_segment(raw);
    }

    let mut packs = Vec::new();
    for tok in raw.split([',', '+']) {
        let slug = tok.trim().to_ascii_lowercase();
        if !is_valid_slug(&slug) {
            return Err(VaultCodeError::InvalidFormat(format!(
                "invalid pack ID '{tok}'"
            )));
        }
        if !packs.contains(&slug) {
            packs.push(slug);
        }
    }
    Ok(packs)
}

fn encode_keeper_model(model_id: &str) -> Result<String, VaultCodeError> {
    let short = match model_id.to_ascii_lowercase().as_str() {
        "none" => "K0",
        "smollm2-360m" => "K360M",
        "qwen2.5-0.5b" => "K0.5B",
        "smollm2-1.7b" => "K1.7B",
        "qwen2.5-1.5b" => "K1.5B",
        "qwen2.5-7b" => "K7B",
        "qwen2.5-14b" => "K14B",
        "qwen2.5-32b" => "K32B",
        other => {
            if !is_valid_model_id(other) {
                return Err(VaultCodeError::InvalidFormat(format!(
                    "invalid keeper model ID '{model_id}'"
                )));
            }
            return Ok(format!("K~{}", other.replace('-', "~")));
        }
    };
    Ok(short.to_string())
}

fn decode_keeper_model(seg: &str) -> Result<String, VaultCodeError> {
    let upper = seg.to_ascii_uppercase();
    let model = match upper.as_str() {
        "K0" | "KNONE" => "none",
        "K360M" => "smollm2-360m",
        "K0.5B" => "qwen2.5-0.5b",
        "K1.7B" => "smollm2-1.7b",
        "K1.5B" => "qwen2.5-1.5b",
        "K7B" => "qwen2.5-7b",
        "K14B" => "qwen2.5-14b",
        "K32B" => "qwen2.5-32b",
        _ => {
            if let Some(escaped) = seg.strip_prefix("K~").or_else(|| seg.strip_prefix("k~")) {
                let id = escaped.replace('~', "-").to_ascii_lowercase();
                if !is_valid_model_id(&id) {
                    return Err(VaultCodeError::InvalidFormat(format!(
                        "invalid custom keeper model '{seg}'"
                    )));
                }
                return Ok(id);
            }
            return Err(VaultCodeError::InvalidFormat(format!(
                "unknown keeper model tag '{seg}'"
            )));
        }
    };
    Ok(model.to_string())
}

fn parse_keeper_query_value(raw: &str) -> Result<String, VaultCodeError> {
    if raw.is_empty() {
        return Err(VaultCodeError::InvalidFormat(
            "empty keeper parameter".to_string(),
        ));
    }
    let lower = raw.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "none" | "0" | "k0" => "none",
        "smollm2-360m" | "360m" | "k360m" => "smollm2-360m",
        "qwen2.5-0.5b" | "0.5b" | "k0.5b" => "qwen2.5-0.5b",
        "smollm2-1.7b" | "1.7b" | "k1.7b" => "smollm2-1.7b",
        "qwen2.5-1.5b" | "1.5b" | "k1.5b" => "qwen2.5-1.5b",
        "qwen2.5-7b" | "7b" | "k7b" => "qwen2.5-7b",
        "qwen2.5-14b" | "14b" | "k14b" => "qwen2.5-14b",
        "qwen2.5-32b" | "32b" | "k32b" => "qwen2.5-32b",
        other => {
            if !is_valid_model_id(other) {
                return Err(VaultCodeError::InvalidFormat(format!(
                    "invalid keeper model '{raw}'"
                )));
            }
            return Ok(other.to_string());
        }
    };
    Ok(mapped.to_string())
}

fn encode_specialist(spec_id: &str) -> Result<String, VaultCodeError> {
    let short = match spec_id.to_ascii_lowercase().as_str() {
        "whisper-base" => "WB",
        "opus-mt" => "OM",
        "moondream-vision" => "MV",
        other => {
            if !is_valid_slug(other) {
                return Err(VaultCodeError::InvalidFormat(format!(
                    "invalid specialist ID '{spec_id}'"
                )));
            }
            return Ok(format!("~{}", other.replace('-', "~")));
        }
    };
    Ok(short.to_string())
}

fn decode_specialists_segment(rest: &str) -> Result<Vec<String>, VaultCodeError> {
    if rest.is_empty() {
        return Err(VaultCodeError::InvalidFormat(
            "empty specialist models flag".to_string(),
        ));
    }
    let mut specs = Vec::new();
    for tok in rest.split('+') {
        if tok.is_empty() {
            return Err(VaultCodeError::InvalidFormat(format!(
                "empty specialist entry in 'S{rest}'"
            )));
        }
        let id = parse_specialist_token(tok)?;
        if !specs.contains(&id) {
            specs.push(id);
        }
    }
    Ok(specs)
}

fn parse_specialist_token(tok: &str) -> Result<String, VaultCodeError> {
    match tok.to_ascii_uppercase().as_str() {
        "WB" | "WHISPER-BASE" => Ok("whisper-base".to_string()),
        "OM" | "OPUS-MT" => Ok("opus-mt".to_string()),
        "MV" | "MOONDREAM-VISION" => Ok("moondream-vision".to_string()),
        _ => {
            if let Some(escaped) = tok.strip_prefix('~') {
                let id = escaped.replace('~', "-").to_ascii_lowercase();
                if !is_valid_slug(&id) {
                    return Err(VaultCodeError::InvalidFormat(format!(
                        "invalid custom specialist '{tok}'"
                    )));
                }
                return Ok(id);
            }
            let lower = tok.to_ascii_lowercase();
            if is_valid_slug(&lower) && lower.contains('-') {
                return Ok(lower);
            }
            Err(VaultCodeError::InvalidFormat(format!(
                "unknown specialist tag '{tok}'"
            )))
        }
    }
}

fn is_version_prefix(seg: &str) -> bool {
    seg.len() >= 2
        && (seg.starts_with('V') || seg.starts_with('v'))
        && seg[1..].bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
}

fn is_valid_model_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && !id.contains("..")
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_' || *b == b'.')
}

/// Detect an RFC 3986 URI scheme prefix (e.g. `pergamon://`, `http://`, `javascript:`).
fn detect_uri_scheme(input: &str) -> Option<&str> {
    let colon = input.find(':')?;
    if colon == 0 {
        return None;
    }
    let scheme = &input[..colon];
    let bytes = scheme.as_bytes();
    if !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    Some(scheme)
}

fn strip_pergamon_scheme(uri: &str) -> Result<&str, VaultCodeError> {
    const PREFIX: &str = "pergamon://";
    if uri
        .as_bytes()
        .get(..PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(PREFIX.as_bytes()))
    {
        return Ok(&uri[PREFIX.len()..]);
    }
    if let Some(scheme) = detect_uri_scheme(uri) {
        if scheme.eq_ignore_ascii_case("pergamon") {
            return Err(VaultCodeError::InvalidFormat(
                "pergamon deep link must start with 'pergamon://'".to_string(),
            ));
        }
        return Err(VaultCodeError::UnsupportedScheme(scheme.to_string()));
    }
    Err(VaultCodeError::InvalidFormat(
        "missing 'pergamon://' scheme in deep link".to_string(),
    ))
}

fn percent_decode(input: &str) -> Result<String, VaultCodeError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(VaultCodeError::InvalidFormat(
                    "incomplete percent-encoding in URI".to_string(),
                ));
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| {
                VaultCodeError::InvalidFormat("invalid percent-encoding in URI".to_string())
            })?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| {
                VaultCodeError::InvalidFormat("invalid percent-encoding in URI".to_string())
            })?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let decoded = String::from_utf8(out).map_err(|_| {
        VaultCodeError::InvalidFormat("invalid UTF-8 in percent-encoded URI".to_string())
    })?;
    if decoded.chars().any(char::is_control) {
        return Err(VaultCodeError::InvalidFormat(
            "decoded URI contains control characters".to_string(),
        ));
    }
    Ok(decoded)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::load_embedded_catalog;

    #[test]
    fn round_trip_256_512_1000_presets() {
        let catalog = load_embedded_catalog().expect("embedded catalog must parse");

        for (preset, expected_code) in [
            ("256", "256G-NA-EN-ALL"),
            ("512", "512G-NA-EN-ALL"),
            ("1000", "1TB-NA+EU-EN-ALL"),
            ("essential-64", "64G-GLB-EN-ESS"),
        ] {
            let sel = catalog
                .default_selection_for_preset(preset)
                .expect("preset should exist");
            let encoded = encode_vault_code(&sel).expect("encode should succeed");
            assert_eq!(encoded, expected_code, "preset {preset} compact code");

            let decoded = decode_vault_code(&encoded).expect("decode should succeed");
            assert_eq!(decoded, sel, "preset {preset} round-trip");
        }
    }

    #[test]
    fn simple_codes_compatibility_and_case_insensitivity() {
        let sel_256 = decode_vault_code("256G-NA-EN-ALL").expect("256G simple code");
        assert_eq!(sel_256.preset_id, "256");
        assert_eq!(sel_256.media_tier, "diagrams");
        assert_eq!(sel_256.regions, vec!["world-overview", "north-america"]);
        assert_eq!(sel_256.languages, vec!["en"]);
        assert_eq!(sel_256.pack_ids.len(), 21);
        assert_eq!(sel_256.keeper_model_id, "qwen2.5-1.5b");

        let sel_512 = decode_vault_code("  512g-eu-en+de-all  ").expect("512G lowercase + spaces");
        assert_eq!(sel_512.preset_id, "512");
        assert_eq!(sel_512.media_tier, "standard");
        assert_eq!(sel_512.regions, vec!["world-overview", "europe"]);
        assert_eq!(sel_512.languages, vec!["en", "de"]);
        assert_eq!(sel_512.pack_ids.len(), 21);
        assert_eq!(sel_512.keeper_model_id, "qwen2.5-1.5b");

        let sel_1tb = decode_vault_code("V1-1TB-NA+EU-EN-ALL").expect("versioned 1TB code");
        assert_eq!(sel_1tb.preset_id, "1000");
        assert_eq!(sel_1tb.media_tier, "full");
        assert_eq!(
            sel_1tb.regions,
            vec!["world-overview", "north-america", "europe"]
        );
        assert_eq!(sel_1tb.keeper_model_id, "qwen2.5-7b");

        let sel_explicit_keeper =
            decode_vault_code("512G-NA+EU-EN+ES-ALL-K1.5B").expect("explicit K1.5B");
        assert_eq!(sel_explicit_keeper.preset_id, "512");
        assert_eq!(sel_explicit_keeper.languages, vec!["en", "es"]);
        assert_eq!(sel_explicit_keeper.keeper_model_id, "qwen2.5-1.5b");
    }

    #[test]
    fn round_trip_multi_region_multi_lang_custom_keeper_and_specialists() {
        let catalog = load_embedded_catalog().expect("embedded catalog must parse");
        let mut sel = catalog.default_selection_for_preset("512").unwrap();
        sel.regions = vec![
            "world-overview".to_string(),
            "north-america".to_string(),
            "europe".to_string(),
            "asia".to_string(),
        ];
        sel.languages = vec!["en".to_string(), "es".to_string(), "fr".to_string()];
        sel.keeper_model_id = "qwen2.5-14b".to_string();
        sel.media_tier = "full".to_string();
        sel.specialist_ids = vec!["whisper-base".to_string(), "opus-mt".to_string()];

        let encoded = encode_vault_code(&sel).expect("encode custom selection");
        assert_eq!(encoded, "512G-NA+EU+AS-EN+ES+FR-ALL-MF-K14B-SWB+OM");

        let decoded = decode_vault_code(&encoded).expect("decode custom selection");
        assert_eq!(decoded, sel);
    }

    #[test]
    fn round_trip_custom_pack_subset_and_empty_packs() {
        let catalog = load_embedded_catalog().expect("embedded catalog must parse");
        let mut sel = catalog.default_selection_for_preset("256").unwrap();

        // Non-empty custom subset of catalog packs (bitmask).
        sel.pack_ids = vec![
            "open-trauma-midwifery".to_string(),
            "field-botany-mycology".to_string(),
            "wikipedia-simple".to_string(),
        ];
        sel.keeper_model_id = "qwen2.5-0.5b".to_string();

        let encoded = encode_vault_code(&sel).expect("encode pack subset");
        assert_eq!(encoded, "256G-NA-EN-P20005-K0.5B");
        let decoded = decode_vault_code(&encoded).expect("decode pack subset");
        assert_eq!(decoded, sel);

        // Empty pack list + excluded world-overview + no Keeper AI.
        sel.pack_ids.clear();
        sel.regions = vec!["europe".to_string()];
        sel.keeper_model_id = "none".to_string();

        let encoded_empty = encode_vault_code(&sel).expect("encode empty packs");
        assert_eq!(encoded_empty, "256G-EU-EN-P0-K0-W0");
        let decoded_empty = decode_vault_code(&encoded_empty).expect("decode empty packs");
        assert_eq!(decoded_empty, sel);

        // Custom non-catalog pack slug fallback.
        sel.pack_ids = vec![
            "community-radio-manual".to_string(),
            "open-trauma-midwifery".to_string(),
        ];
        let encoded_custom = encode_vault_code(&sel).expect("encode non-catalog slugs");
        assert!(encoded_custom.contains("PS.community~radio~manual+open~trauma~midwifery"));
        let decoded_custom = decode_vault_code(&encoded_custom).expect("decode non-catalog slugs");
        assert_eq!(decoded_custom, sel);
    }

    #[test]
    fn round_trip_all_keeper_models_and_world_exclusion() {
        let catalog = load_embedded_catalog().expect("embedded catalog must parse");
        let base = catalog.default_selection_for_preset("256").unwrap();

        for model in [
            "none",
            "smollm2-360m",
            "qwen2.5-0.5b",
            "smollm2-1.7b",
            "qwen2.5-1.5b",
            "qwen2.5-7b",
            "qwen2.5-14b",
            "qwen2.5-32b",
            "llama3.2-3b-custom",
        ] {
            let mut sel = base.clone();
            sel.keeper_model_id = model.to_string();
            let code = encode_vault_code(&sel).expect("encode keeper model");
            let decoded = decode_vault_code(&code).expect("decode keeper model");
            assert_eq!(decoded, sel, "round-trip for keeper model {model}");
        }

        // Completely empty regions (world-overview excluded, no regional maps).
        let mut no_regions = base;
        no_regions.regions.clear();
        let code = encode_vault_code(&no_regions).expect("encode no regions");
        assert_eq!(code, "256G-GLB-EN-ALL-W0");
        let decoded = decode_vault_code(&code).expect("decode no regions");
        assert_eq!(decoded, no_regions);
    }

    #[test]
    fn deep_link_vault_and_build_parsing() {
        // pergamon://vault/<code-percent-encoded> with surrounding whitespace trimmed.
        let sel1 = parse_deep_link("  pergamon://vault/512G-NA%2BEU-EN%2BES-ALL-K7B \n")
            .expect("vault deep link with percent-encoding");
        assert_eq!(sel1.preset_id, "512");
        assert_eq!(sel1.media_tier, "standard");
        assert_eq!(
            sel1.regions,
            vec!["world-overview", "north-america", "europe"]
        );
        assert_eq!(sel1.languages, vec!["en", "es"]);
        assert_eq!(sel1.keeper_model_id, "qwen2.5-7b");

        // decode_vault_code also accepts pergamon:// URIs directly.
        let sel1_via_decode = decode_vault_code("pergamon://vault/512G-NA%2BEU-EN%2BES-ALL-K7B")
            .expect("decode_vault_code delegates deep links");
        assert_eq!(sel1_via_decode, sel1);

        // pergamon://build?code=<vault-code>
        let sel2 = parse_deep_link("pergamon://build?code=256G-NA-EN-P7-K0")
            .expect("build?code deep link");
        assert_eq!(sel2.preset_id, "256");
        assert_eq!(
            sel2.pack_ids,
            vec![
                "open-trauma-midwifery",
                "wikimed-who",
                "field-botany-mycology"
            ]
        );
        assert_eq!(sel2.keeper_model_id, "none");

        // pergamon://build?preset=...&regions=...&langs=...&keeper=...&packs=...
        let sel3 = parse_deep_link(
            "pergamon://build?preset=256&regions=north-america%2Ceurope&langs=en,es&keeper=qwen2.5-1.5b&packs=open-trauma-midwifery,wikimed-who",
        )
        .expect("build query deep link");
        assert_eq!(sel3.preset_id, "256");
        assert_eq!(sel3.media_tier, "diagrams");
        assert_eq!(
            sel3.regions,
            vec!["world-overview", "north-america", "europe"]
        );
        assert_eq!(sel3.languages, vec!["en", "es"]);
        assert_eq!(sel3.keeper_model_id, "qwen2.5-1.5b");
        assert_eq!(sel3.pack_ids, vec!["open-trauma-midwifery", "wikimed-who"]);

        // Empty packs via query + world=0.
        let sel4 = parse_deep_link("pergamon://build?preset=512&regions=asia&packs=none&world=0")
            .expect("build query with empty packs and world=0");
        assert_eq!(sel4.regions, vec!["asia"]);
        assert!(sel4.pack_ids.is_empty());

        // regions=none defaults world-overview to false; PS.<slugs> works in packs= query.
        let sel5 = parse_deep_link(
            "pergamon://build?preset=256&regions=none&packs=PS.community~radio+open~trauma~midwifery",
        )
        .expect("build query with regions=none and PS. packs");
        assert!(sel5.regions.is_empty());
        assert_eq!(
            sel5.pack_ids,
            vec!["community-radio", "open-trauma-midwifery"]
        );

        // Overriding regions on a W0 code preserves W0 exclusion unless world=1 is set.
        let sel6 = parse_deep_link("pergamon://build?code=256G-NA-EN-ALL-W0&regions=europe")
            .expect("code with W0 + regions override");
        assert_eq!(sel6.regions, vec!["europe"]);
    }

    #[test]
    fn rejects_malformed_codes_schemes_control_chars_and_oversized_inputs() {
        // Empty input.
        assert_eq!(decode_vault_code("   "), Err(VaultCodeError::EmptyInput));
        assert_eq!(parse_deep_link(""), Err(VaultCodeError::EmptyInput));
        assert_eq!(parse_deep_link(" \t\n "), Err(VaultCodeError::EmptyInput));

        // Unknown / unsafe schemes vs missing/malformed pergamon scheme.
        assert!(matches!(
            parse_deep_link("http://example.com/256G-NA-EN-ALL"),
            Err(VaultCodeError::UnsupportedScheme(_))
        ));
        assert!(matches!(
            parse_deep_link("javascript:alert(1)"),
            Err(VaultCodeError::UnsupportedScheme(_))
        ));
        assert!(matches!(
            decode_vault_code("https://pergamon.org/vault/256G-NA-EN-ALL"),
            Err(VaultCodeError::UnsupportedScheme(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon:vault/256G-NA-EN-ALL"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("256G-NA-EN-ALL"),
            Err(VaultCodeError::InvalidFormat(_))
        ));

        // Oversized input (> 2048 chars) on both decode and encode.
        let huge = format!("pergamon://vault/{}", "A".repeat(MAX_INPUT_LEN));
        assert!(matches!(
            parse_deep_link(&huge),
            Err(VaultCodeError::InputTooLong { .. })
        ));
        assert!(matches!(
            decode_vault_code(&"A".repeat(MAX_INPUT_LEN + 1)),
            Err(VaultCodeError::InputTooLong { .. })
        ));
        let huge_sel = VaultSelection {
            pack_ids: (0..100)
                .map(|i| format!("custom-pack-with-very-long-name-{i:04}"))
                .collect(),
            ..VaultSelection::default()
        };
        assert!(matches!(
            encode_vault_code(&huge_sel),
            Err(VaultCodeError::InputTooLong { .. })
        ));

        // Control characters (embedded raw, NUL, and percent-encoded).
        assert!(matches!(
            parse_deep_link("pergamon://vault/256G-NA\n-EN-ALL"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://vault/256G-NA-EN-ALL\0"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://vault/256G-NA-EN-ALL%00"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://vault/256G-NA-EN-ALL%0A"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            decode_vault_code("256G-NA\x00-EN-ALL"),
            Err(VaultCodeError::InvalidFormat(_))
        ));

        // Truncated percent-encoding and invalid UTF-8 percent sequences.
        assert!(matches!(
            parse_deep_link("pergamon://vault/256G-NA-EN-ALL%"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://vault/256G-NA-EN-ALL%2"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://vault/256G-NA-EN-ALL%FF"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://vault/256G-NA-EN-ALL%C3%28"),
            Err(VaultCodeError::InvalidFormat(_))
        ));

        // Non-ASCII inputs must return clean errors without UTF-8 slicing panics.
        assert!(matches!(
            decode_vault_code("256G-NA-EN-aaé"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("aaaaaaaaaaé"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://build?preset=256&packs=aaé"),
            Err(VaultCodeError::InvalidFormat(_))
        ));

        // Duplicate/conflicting flags and query parameters.
        assert!(matches!(
            decode_vault_code("256G-NA-EN-ALL-MD-MF"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            decode_vault_code("256G-NA-EN-ALL-K0-K7B"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://build?code=256G-NA-EN-ALL&preset=512"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://build?preset=256&preset=512"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://build?preset=256&tier=full&media_tier=diagrams"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://build?preset=256&regions="),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://build?preset=256&regions=world-overview&world=0"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://build?preset=256&regions=glb&world=0"),
            Err(VaultCodeError::InvalidFormat(_))
        ));

        // Invalid preset, region, version, packs bitmask, slug/model boundaries, and unknown route.
        assert!(matches!(
            decode_vault_code("999G-NA-EN-ALL"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            decode_vault_code("256G-MARS-EN-ALL"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            decode_vault_code("V9-256G-NA-EN-ALL"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            decode_vault_code("256G-NA-EN-PFFFFFFFF"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            decode_vault_code("256G-NA-EN-PS.-bad-"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            decode_vault_code("256G-NA-EN-ALL-K~bad..model"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            decode_vault_code("256G-NA-EN-ALL-K~.leading"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://unknown/256G-NA-EN-ALL"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_deep_link("pergamon://build?foo=bar"),
            Err(VaultCodeError::InvalidFormat(_))
        ));
    }

    #[test]
    fn bitmask_handles_64_and_70_pack_catalogs_without_overflow() {
        for total_packs in [64usize, 70usize] {
            let all_packs: Vec<String> = (0..total_packs).map(|i| format!("pack-{i:02}")).collect();
            let ess_packs: Vec<String> = all_packs.iter().take(10).cloned().collect();

            // ALL and ESS work at 64 and 70 packs.
            assert_eq!(
                encode_packs_with_catalog(&all_packs, &all_packs, &ess_packs).unwrap(),
                "ALL"
            );
            assert_eq!(
                decode_pack_segment_with_catalog("ALL", &all_packs, &ess_packs).unwrap(),
                all_packs
            );
            assert_eq!(
                encode_packs_with_catalog(&ess_packs, &all_packs, &ess_packs).unwrap(),
                "ESS"
            );
            assert_eq!(
                decode_pack_segment_with_catalog("ESS", &all_packs, &ess_packs).unwrap(),
                ess_packs
            );

            // Round-trip subset spanning low bit 0 and highest bit (63 or 69).
            let subset = vec![
                all_packs[0].clone(),
                all_packs[31].clone(),
                all_packs[63].clone(),
                all_packs[total_packs - 1].clone(),
            ];
            let mut expected = subset.clone();
            expected.dedup();
            let encoded = encode_packs_with_catalog(&subset, &all_packs, &ess_packs)
                .expect("encode wide bitmask");
            assert!(encoded.starts_with('P'));
            let decoded = decode_pack_segment_with_catalog(&encoded, &all_packs, &ess_packs)
                .expect("decode wide bitmask");
            assert_eq!(decoded, expected);

            // Reject bit at index `total_packs` (one past the end).
            let oob_nibble_count = (total_packs / 4) + 1;
            let mut nibbles = vec![0u8; oob_nibble_count];
            nibbles[total_packs / 4] = 1u8 << (total_packs % 4);
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            let mut oob_tag = String::from("P");
            for &n in nibbles.iter().rev() {
                oob_tag.push(HEX[usize::from(n)] as char);
            }
            assert!(matches!(
                decode_pack_segment_with_catalog(&oob_tag, &all_packs, &ess_packs),
                Err(VaultCodeError::InvalidFormat(_))
            ));
        }
    }
}

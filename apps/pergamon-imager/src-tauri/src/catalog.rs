//! Embedded + remote catalog loader, Imager preset mapping, and vault size/fit estimator.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::vault_code::VaultSelection;

/// Embedded fallback catalog compiled directly from `web/build-your-ark/catalog.json`.
pub const EMBEDDED_CATALOG_JSON: &str = include_str!("../../../../web/build-your-ark/catalog.json");

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
const GB: u64 = 1_000_000_000;

/// Fixed Option A boot/OS partition overhead:
/// 1 MiB BIOS boot + 512 MiB `PERG-EFI` + 2 GiB `PERG-SYS`.
pub const OS_PARTITIONS_OVERHEAD_BYTES: u64 = MIB + 512 * MIB + 2 * GIB;

/// Drive capacity threshold separating 256 GB class (<384 GB) from 512 GB class (<768 GB).
pub const PERG_DATA_TIER1_MAX_BYTES: u64 = 384 * GB;
/// Drive capacity threshold separating 512 GB class (<768 GB) from 1 TB+ class (>=768 GB).
pub const PERG_DATA_TIER2_MAX_BYTES: u64 = 768 * GB;

/// Errors returned while loading or querying the Pergamon catalog.
#[derive(Debug, Error)]
pub enum CatalogError {
    #[error("failed to parse catalog JSON: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("unknown preset '{0}'")]
    UnknownPreset(String),
    #[error("unknown media tier '{0}'")]
    UnknownMediaTier(String),
}

/// Top-level catalog structure matching `web/build-your-ark/catalog.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Catalog {
    pub schema_version: u32,
    pub catalog_version: String,
    pub description: String,
    #[serde(default)]
    pub storage_budgets: Vec<StorageBudget>,
    #[serde(default)]
    pub media_tiers: Vec<MediaTier>,
    #[serde(default)]
    pub presets: Vec<CatalogPreset>,
    #[serde(default)]
    pub pillars: Vec<Pillar>,
    #[serde(default)]
    pub regions: Vec<RegionMap>,
    #[serde(default)]
    pub languages: Vec<LanguageOption>,
    #[serde(default)]
    pub keeper_models: Vec<KeeperModel>,
    #[serde(default)]
    pub keeper_specialists: Vec<KeeperSpecialist>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageBudget {
    pub gb: u64,
    pub label: String,
    pub tag: String,
    pub headroom_gb: u64,
    pub recommended_preset: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaTier {
    pub id: String,
    pub label: String,
    pub short: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogPreset {
    pub id: String,
    pub name: String,
    pub approx_label: String,
    pub storage_budget_gb: u64,
    pub media_tier: String,
    pub regions: Vec<String>,
    pub description: String,
    pub pack_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pillar {
    pub id: u32,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub packs: Vec<PackEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackEntry {
    pub id: String,
    pub title: String,
    pub sources: String,
    pub license: String,
    pub essential: bool,
    pub filename: String,
    pub sizes_bytes: HashMap<String, u64>,
    pub blake3: HashMap<String, String>,
    pub urls: Vec<String>,
    pub torrent: Option<String>,
    #[serde(default)]
    pub media_files: Vec<MediaFileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaFileEntry {
    pub id: String,
    pub filename: String,
    pub size_bytes: u64,
    pub blake3: String,
    pub urls: Vec<String>,
    pub torrent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegionMap {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub license: String,
    pub filename: String,
    pub size_bytes: u64,
    pub blake3: String,
    pub urls: Vec<String>,
    pub torrent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanguageOption {
    pub code: String,
    pub name: String,
    pub native: String,
    pub included_in_base: bool,
    pub pack: Option<LanguagePack>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanguagePack {
    pub id: String,
    pub filename: String,
    pub license: String,
    pub sizes_bytes: HashMap<String, u64>,
    pub blake3: HashMap<String, String>,
    pub urls: Vec<String>,
    pub torrent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeeperModel {
    pub id: String,
    pub name: String,
    pub tier: String,
    pub tier_num: u8,
    pub tier_label: String,
    pub quant: String,
    pub ram_label: String,
    pub min_ram_gb: f64,
    pub tok_s: String,
    pub capability: String,
    pub license: String,
    pub filename: Option<String>,
    pub size_bytes: u64,
    pub blake3: Option<String>,
    #[serde(default)]
    pub urls: Vec<String>,
    pub torrent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeeperSpecialist {
    pub id: String,
    pub name: String,
    pub role: String,
    pub ram_label: String,
    pub min_ram_gb: f64,
    pub tok_s: String,
    pub license: String,
    pub filename: String,
    pub size_bytes: u64,
    pub blake3: String,
    #[serde(default)]
    pub urls: Vec<String>,
    pub torrent: Option<String>,
}

/// Curated 3-card preset summary tailored for the Imager Step 1 UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImagerPresetCard {
    /// Short Imager preset key: `"256"`, `"512"`, or `"1000"`.
    pub key: String,
    /// Underlying `catalog.json` preset ID.
    pub catalog_preset_id: String,
    /// Display title (e.g. `"256 GB Core"`).
    pub title: String,
    /// Concise subtitle (e.g. `"Text + diagrams"`).
    pub subtitle: String,
    pub description: String,
    pub recommended_drive_gb: u64,
    pub media_tier: String,
    pub default_selection: VaultSelection,
    pub estimate: VaultEstimate,
}

/// Complete catalog payload returned to the Imager frontend by `list_catalog`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogView {
    pub catalog_version: String,
    pub imager_presets: Vec<ImagerPresetCard>,
    pub media_tiers: Vec<MediaTier>,
    pub pillars: Vec<Pillar>,
    pub regions: Vec<RegionMap>,
    pub languages: Vec<LanguageOption>,
    pub keeper_models: Vec<KeeperModel>,
    pub keeper_specialists: Vec<KeeperSpecialist>,
}

/// Detailed storage and fit breakdown for a `VaultSelection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultEstimate {
    pub packs_bytes: u64,
    pub regions_bytes: u64,
    pub languages_bytes: u64,
    pub models_bytes: u64,
    pub content_bytes: u64,
    pub os_partitions_bytes: u64,
    pub perg_data_bytes: u64,
    pub total_required_bytes: u64,
    pub recommended_headroom_bytes: u64,
    pub target_drive_bytes: u64,
    /// Signed difference: `target_drive_bytes - total_required_bytes`.
    pub remaining_bytes: i64,
    /// True if `total_required_bytes <= target_drive_bytes`.
    pub fits_drive: bool,
    /// True if `total_required_bytes + recommended_headroom_bytes <= target_drive_bytes`.
    pub fits_with_headroom: bool,
    pub pack_count: usize,
    pub download_item_count: usize,
}

/// Proportional `PERG-DATA` ext4 partition reservation per `docs/IMAGER.md`:
/// - Drive `< 384 GB` (256 GB class): `8 GiB`
/// - Drive `< 768 GB` (512 GB class): `16 GiB`
/// - Drive `>= 768 GB` (1 TB+ class): `32 GiB`
pub fn perg_data_reservation_bytes(drive_capacity_bytes: u64) -> u64 {
    if drive_capacity_bytes < PERG_DATA_TIER1_MAX_BYTES {
        8 * GIB
    } else if drive_capacity_bytes < PERG_DATA_TIER2_MAX_BYTES {
        16 * GIB
    } else {
        32 * GIB
    }
}

/// Load the embedded fallback catalog bundled at compile time.
pub fn load_embedded_catalog() -> Result<Catalog, CatalogError> {
    let catalog: Catalog = serde_json::from_str(EMBEDDED_CATALOG_JSON)?;
    Ok(catalog)
}

impl Catalog {
    /// Resolve either an Imager shorthand key (`"256"`, `"512"`, `"1000"`) or a raw
    /// `catalog.json` preset ID (`"civilization-180"`, `"stronghold-500"`, `"archive-1000"`).
    pub fn find_preset(&self, preset_key: &str) -> Option<&CatalogPreset> {
        let canonical = match preset_key {
            "256" => "civilization-180",
            "512" => "stronghold-500",
            "1000" | "1tb" | "1TB" => "archive-1000",
            other => other,
        };
        self.presets.iter().find(|p| p.id == canonical)
    }

    /// Build a default `VaultSelection` for a preset key (`"256"`, `"512"`, `"1000"`, etc.).
    pub fn default_selection_for_preset(
        &self,
        preset_key: &str,
    ) -> Result<VaultSelection, CatalogError> {
        let preset = self
            .find_preset(preset_key)
            .ok_or_else(|| CatalogError::UnknownPreset(preset_key.to_string()))?;

        let keeper_model_id = match preset_key {
            "256" | "civilization-180" => "qwen2.5-1.5b",
            "512" | "stronghold-500" => "qwen2.5-1.5b",
            "1000" | "archive-1000" => "qwen2.5-7b",
            _ => "none",
        };

        Ok(VaultSelection {
            preset_id: preset_key.to_string(),
            media_tier: preset.media_tier.clone(),
            regions: preset.regions.clone(),
            languages: vec!["en".to_string()],
            pack_ids: preset.pack_ids.clone(),
            keeper_model_id: keeper_model_id.to_string(),
            specialist_ids: Vec::new(),
        })
    }

    /// Compute the storage breakdown, `PERG-DATA` reservation, and drive-fit validation
    /// for a `VaultSelection`.
    pub fn estimate_vault(
        &self,
        selection: &VaultSelection,
        target_drive_bytes: Option<u64>,
    ) -> Result<VaultEstimate, CatalogError> {
        let tier = selection.media_tier.as_str();
        if !matches!(tier, "diagrams" | "standard" | "full") {
            return Err(CatalogError::UnknownMediaTier(selection.media_tier.clone()));
        }

        // Evaluate selected pack IDs literally so unchecking all packs yields 0 bytes.
        let effective_pack_ids: HashSet<&str> =
            selection.pack_ids.iter().map(String::as_str).collect();

        let mut packs_bytes = 0u64;
        let mut pack_count = 0usize;
        let mut download_item_count = 0usize;

        for pillar in &self.pillars {
            for pack in &pillar.packs {
                if effective_pack_ids.contains(pack.id.as_str())
                    && let Some(&sz) = pack.sizes_bytes.get(tier)
                {
                    packs_bytes = packs_bytes.saturating_add(sz);
                    pack_count += 1;
                    download_item_count += 1;
                    if tier == "full" {
                        download_item_count += pack.media_files.len();
                    }
                }
            }
        }

        let selected_regions: HashSet<&str> =
            selection.regions.iter().map(String::as_str).collect();
        let mut regions_bytes = 0u64;
        for region in &self.regions {
            if selected_regions.contains(region.id.as_str()) {
                regions_bytes = regions_bytes.saturating_add(region.size_bytes);
                download_item_count += 1;
            }
        }

        let selected_langs: HashSet<&str> =
            selection.languages.iter().map(String::as_str).collect();
        let mut languages_bytes = 0u64;
        for lang in &self.languages {
            if !lang.included_in_base
                && selected_langs.contains(lang.code.as_str())
                && let Some(pack) = &lang.pack
                && let Some(&sz) = pack.sizes_bytes.get(tier)
            {
                languages_bytes = languages_bytes.saturating_add(sz);
                download_item_count += 1;
            }
        }

        let mut models_bytes = 0u64;
        if let Some(model) = self
            .keeper_models
            .iter()
            .find(|m| m.id == selection.keeper_model_id)
        {
            models_bytes = models_bytes.saturating_add(model.size_bytes);
            if model.size_bytes > 0 {
                download_item_count += 1;
            }
        }

        let selected_specialists: HashSet<&str> = selection
            .specialist_ids
            .iter()
            .map(String::as_str)
            .collect();
        for spec in &self.keeper_specialists {
            if selected_specialists.contains(spec.id.as_str()) {
                models_bytes = models_bytes.saturating_add(spec.size_bytes);
                download_item_count += 1;
            }
        }

        let drive_bytes = target_drive_bytes.unwrap_or_else(|| {
            let nominal_gb = match selection.preset_id.as_str() {
                "256" | "civilization-180" => 256,
                "512" | "stronghold-500" => 512,
                "1000" | "archive-1000" => 1000,
                other => self
                    .find_preset(other)
                    .map(|p| p.storage_budget_gb)
                    .unwrap_or(256),
            };
            nominal_gb * GB
        });

        let perg_data_bytes = perg_data_reservation_bytes(drive_bytes);
        let content_bytes = packs_bytes
            .saturating_add(regions_bytes)
            .saturating_add(languages_bytes)
            .saturating_add(models_bytes);
        let total_required_bytes = content_bytes
            .saturating_add(OS_PARTITIONS_OVERHEAD_BYTES)
            .saturating_add(perg_data_bytes);

        // Recommended headroom: 5% of drive capacity, minimum 4 GiB.
        let recommended_headroom_bytes = (drive_bytes / 20).max(4 * GIB);

        let remaining_bytes = if drive_bytes >= total_required_bytes {
            i64::try_from(drive_bytes - total_required_bytes).unwrap_or(i64::MAX)
        } else {
            -i64::try_from(total_required_bytes - drive_bytes).unwrap_or(i64::MAX)
        };

        let fits_drive = total_required_bytes <= drive_bytes;
        let fits_with_headroom =
            total_required_bytes.saturating_add(recommended_headroom_bytes) <= drive_bytes;

        Ok(VaultEstimate {
            packs_bytes,
            regions_bytes,
            languages_bytes,
            models_bytes,
            content_bytes,
            os_partitions_bytes: OS_PARTITIONS_OVERHEAD_BYTES,
            perg_data_bytes,
            total_required_bytes,
            recommended_headroom_bytes,
            target_drive_bytes: drive_bytes,
            remaining_bytes,
            fits_drive,
            fits_with_headroom,
            pack_count,
            download_item_count,
        })
    }

    /// Build the `CatalogView` consumed by the Tauri frontend.
    pub fn to_view(&self) -> Result<CatalogView, CatalogError> {
        let preset_specs = [
            ("256", "256 GB Core", "Text + diagrams", 256u64),
            ("512", "512 GB With Photos", "Essential ID photos", 512u64),
            (
                "1000",
                "1 TB With Video",
                "Full video + multi-region",
                1000u64,
            ),
        ];

        let mut imager_presets = Vec::with_capacity(preset_specs.len());
        for (key, title, subtitle, drive_gb) in preset_specs {
            let preset = self
                .find_preset(key)
                .ok_or_else(|| CatalogError::UnknownPreset(key.to_string()))?;
            let default_selection = self.default_selection_for_preset(key)?;
            let estimate = self.estimate_vault(&default_selection, Some(drive_gb * GB))?;
            imager_presets.push(ImagerPresetCard {
                key: key.to_string(),
                catalog_preset_id: preset.id.clone(),
                title: title.to_string(),
                subtitle: subtitle.to_string(),
                description: preset.description.clone(),
                recommended_drive_gb: drive_gb,
                media_tier: preset.media_tier.clone(),
                default_selection,
                estimate,
            });
        }

        Ok(CatalogView {
            catalog_version: self.catalog_version.clone(),
            imager_presets,
            media_tiers: self.media_tiers.clone(),
            pillars: self.pillars.clone(),
            regions: self.regions.clone(),
            languages: self.languages.clone(),
            keeper_models: self.keeper_models.clone(),
            keeper_specialists: self.keeper_specialists.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_catalog_parses_all_sections() {
        let catalog = load_embedded_catalog().expect("embedded catalog must parse");
        assert_eq!(catalog.schema_version, 1);
        assert_eq!(
            catalog.pillars.len(),
            10,
            "expected 10 civilization pillars"
        );
        assert_eq!(catalog.regions.len(), 7, "expected 7 map regions");
        assert_eq!(catalog.languages.len(), 8, "expected 8 languages");
        assert_eq!(catalog.keeper_models.len(), 8, "expected 8 keeper models");
        assert_eq!(
            catalog.keeper_specialists.len(),
            3,
            "expected 3 keeper specialists"
        );

        let view = catalog.to_view().expect("catalog view should build");
        assert_eq!(view.imager_presets.len(), 3);
        let keys: Vec<&str> = view.imager_presets.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, vec!["256", "512", "1000"]);
    }

    #[test]
    fn perg_data_proportional_reservation() {
        // < 384 GB -> 8 GiB
        assert_eq!(perg_data_reservation_bytes(64 * GB), 8 * GIB);
        assert_eq!(perg_data_reservation_bytes(256 * GB), 8 * GIB);
        assert_eq!(perg_data_reservation_bytes(384 * GB - 1), 8 * GIB);

        // 384 GB .. < 768 GB -> 16 GiB
        assert_eq!(perg_data_reservation_bytes(384 * GB), 16 * GIB);
        assert_eq!(perg_data_reservation_bytes(512 * GB), 16 * GIB);
        assert_eq!(perg_data_reservation_bytes(768 * GB - 1), 16 * GIB);

        // >= 768 GB -> 32 GiB
        assert_eq!(perg_data_reservation_bytes(768 * GB), 32 * GIB);
        assert_eq!(perg_data_reservation_bytes(1000 * GB), 32 * GIB);
        assert_eq!(perg_data_reservation_bytes(2000 * GB), 32 * GIB);
    }

    #[test]
    fn preset_sizing_256_512_1000() {
        let catalog = load_embedded_catalog().expect("embedded catalog must parse");

        let sel_256 = catalog
            .default_selection_for_preset("256")
            .expect("256 preset");
        let sel_512 = catalog
            .default_selection_for_preset("512")
            .expect("512 preset");
        let sel_1000 = catalog
            .default_selection_for_preset("1000")
            .expect("1000 preset");

        let est_256 = catalog
            .estimate_vault(&sel_256, Some(256 * GB))
            .expect("estimate 256");
        let est_512 = catalog
            .estimate_vault(&sel_512, Some(512 * GB))
            .expect("estimate 512");
        let est_1000 = catalog
            .estimate_vault(&sel_1000, Some(1000 * GB))
            .expect("estimate 1000");

        assert_eq!(est_256.perg_data_bytes, 8 * GIB);
        assert_eq!(est_512.perg_data_bytes, 16 * GIB);
        assert_eq!(est_1000.perg_data_bytes, 32 * GIB);

        assert!(est_256.content_bytes > 100 * GB);
        assert!(est_512.content_bytes > est_256.content_bytes);
        assert!(est_1000.content_bytes > est_512.content_bytes);

        assert!(est_256.fits_drive, "256 GB Core must fit on a 256 GB drive");
        assert!(
            est_512.fits_drive,
            "512 GB With Photos must fit on a 512 GB drive"
        );
        assert!(
            est_1000.fits_drive,
            "1 TB With Video must fit on a 1 TB drive"
        );
        assert!(est_256.fits_with_headroom);
        assert!(est_512.fits_with_headroom);
        assert!(est_1000.fits_with_headroom);

        // 256 & 512: 21 packs + 2 regions + 1 keeper model = 24 items.
        assert_eq!(est_256.download_item_count, 24);
        assert_eq!(est_512.download_item_count, 24);
        // 1000 (full tier): 21 packs + 2 companion media_files + 3 regions + 1 keeper model = 27 items.
        assert_eq!(est_1000.download_item_count, 27);
    }

    #[test]
    fn empty_pack_ids_estimates_zero_packs() {
        let catalog = load_embedded_catalog().expect("embedded catalog must parse");
        let mut sel = catalog
            .default_selection_for_preset("256")
            .expect("256 preset");
        sel.pack_ids.clear();
        sel.regions.clear();
        sel.keeper_model_id = "none".to_string();

        let est = catalog
            .estimate_vault(&sel, Some(256 * GB))
            .expect("estimate with empty packs");
        assert_eq!(est.packs_bytes, 0);
        assert_eq!(est.pack_count, 0);
        assert_eq!(est.content_bytes, 0);
        assert_eq!(est.download_item_count, 0);
        assert_eq!(
            est.total_required_bytes,
            OS_PARTITIONS_OVERHEAD_BYTES + 8 * GIB
        );
    }

    #[test]
    fn drive_fit_validation_rejects_undersized_drive() {
        let catalog = load_embedded_catalog().expect("embedded catalog must parse");
        let sel_256 = catalog
            .default_selection_for_preset("256")
            .expect("256 preset");

        let est_small = catalog
            .estimate_vault(&sel_256, Some(64 * GB))
            .expect("estimate on 64 GB drive");
        assert!(!est_small.fits_drive);
        assert!(!est_small.fits_with_headroom);
        assert!(est_small.remaining_bytes < 0);
        assert_eq!(est_small.perg_data_bytes, 8 * GIB);

        let est_exact = catalog
            .estimate_vault(&sel_256, Some(256 * GB))
            .expect("estimate on 256 GB drive");
        assert!(est_exact.fits_drive);
        assert!(est_exact.remaining_bytes > 0);
    }

    #[test]
    fn custom_selection_adds_language_and_keeper_model() {
        let catalog = load_embedded_catalog().expect("embedded catalog must parse");
        let mut sel = catalog
            .default_selection_for_preset("256")
            .expect("256 preset");
        sel.keeper_model_id = "none".to_string();

        let base = catalog
            .estimate_vault(&sel, Some(256 * GB))
            .expect("base estimate");
        assert_eq!(base.languages_bytes, 0);
        assert_eq!(base.models_bytes, 0);

        sel.languages.push("es".to_string());
        sel.keeper_model_id = "qwen2.5-7b".to_string();

        let expanded = catalog
            .estimate_vault(&sel, Some(256 * GB))
            .expect("expanded estimate");
        assert_eq!(expanded.languages_bytes, 9_126_805_504);
        assert_eq!(expanded.models_bytes, 5_025_111_736);
        assert_eq!(
            expanded.total_required_bytes,
            base.total_required_bytes + 9_126_805_504 + 5_025_111_736
        );
    }
}

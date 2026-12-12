//! Hot-mountable `.perg` pack registry with bounded-RAM reader handles.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use pergamon_core::config::Config;
use pergamon_core::error::Result;
use pergamon_core::pack::reader::PackReader;

/// A mounted `.perg` pack handle tracked by [`PackRegistry`].
#[derive(Clone)]
pub struct MountedPack {
    pub pack_id: String,
    pub path: PathBuf,
    pub file_size_bytes: u64,
    pub reader: Arc<PackReader>,
}

/// Thread-safe, hot-rescanning registry of `.perg` packs in `packs_dir`.
pub struct PackRegistry {
    packs_dir: PathBuf,
    sqlite_cache_kb: usize,
    block_lru_mb: usize,
    max_open_packs: usize,
    packs: RwLock<BTreeMap<String, MountedPack>>,
}

impl PackRegistry {
    /// Creates a new [`PackRegistry`] from `cfg` and performs an initial [`Self::rescan`].
    ///
    /// If `cfg.storage.packs_dir` does not exist yet, initializes cleanly with 0 mounted packs.
    pub fn new(cfg: &Config) -> Result<Self> {
        let registry = Self {
            packs_dir: cfg.storage.packs_dir.clone(),
            sqlite_cache_kb: cfg.effective_sqlite_cache_kb(),
            block_lru_mb: cfg.effective_block_lru_mb(),
            max_open_packs: cfg.effective_max_open_packs(),
            packs: RwLock::new(BTreeMap::new()),
        };
        registry.rescan()?;
        Ok(registry)
    }

    /// Scans `packs_dir` for `*.perg` files sorted by path, opens valid packs up to
    /// `max_open_packs`, and swaps the active pack map.
    ///
    /// Invalid or corrupt `.perg` files are logged with `tracing::warn!` and skipped.
    pub fn rescan(&self) -> Result<usize> {
        let mut mounted = BTreeMap::new();

        if !self.packs_dir.exists() {
            let mut guard = self.packs.write().unwrap_or_else(|e| e.into_inner());
            *guard = mounted;
            return Ok(0);
        }

        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&self.packs_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("perg") {
                paths.push(path);
            }
        }
        paths.sort();

        for path in paths {
            if mounted.len() >= self.max_open_packs {
                tracing::warn!(
                    max_open_packs = self.max_open_packs,
                    skipped_path = %path.display(),
                    "max_open_packs cap reached; skipping remaining .perg files"
                );
                break;
            }

            let file_size_bytes = match std::fs::metadata(&path) {
                Ok(meta) => meta.len(),
                Err(err) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "failed to stat .perg pack; skipping"
                    );
                    continue;
                }
            };

            match PackReader::open(&path, self.sqlite_cache_kb, self.block_lru_mb) {
                Ok(reader) => {
                    let pack_id = reader.meta().pack_id.clone();
                    mounted.insert(
                        pack_id.clone(),
                        MountedPack {
                            pack_id,
                            path,
                            file_size_bytes,
                            reader: Arc::new(reader),
                        },
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "skipping invalid or corrupt .perg pack"
                    );
                }
            }
        }

        let count = mounted.len();
        let mut guard = self.packs.write().unwrap_or_else(|e| e.into_inner());
        *guard = mounted;
        Ok(count)
    }

    /// Returns a cloned [`MountedPack`] handle for `pack_id`, if mounted.
    #[must_use]
    pub fn get(&self, pack_id: &str) -> Option<MountedPack> {
        self.packs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(pack_id)
            .cloned()
    }

    /// Returns all currently mounted packs sorted by `pack_id`.
    #[must_use]
    pub fn list_packs(&self) -> Vec<MountedPack> {
        self.packs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Returns the total document count across all mounted packs.
    #[must_use]
    pub fn total_documents(&self) -> u64 {
        self.packs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|p| p.reader.meta().document_count)
            .sum()
    }

    /// Returns the total number of distinct documents matching `taxon_slug` (exact or prefix)
    /// summed across all mounted packs.
    #[must_use]
    pub fn count_by_taxon(&self, taxon_slug: &str) -> u64 {
        self.packs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|p| p.reader.count_documents_by_taxon(taxon_slug).unwrap_or(0))
            .sum()
    }

    /// Returns the configured packs directory path.
    #[must_use]
    pub fn packs_dir(&self) -> &Path {
        &self.packs_dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergamon_core::pack::types::{
        ContentFormat, DocType, DocumentInput, MediaTier, PackMetaInput,
    };
    use pergamon_core::pack::writer::{PackWriter, SolidBlockConfig};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str, create: bool) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("pergamon_registry_{name}_{pid}_{seq}"));
            if create {
                std::fs::create_dir_all(&path).expect("create temp dir");
            }
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn write_test_pack(path: &Path, pack_id: &str, docs: Vec<(&str, &str, &[&str])>) {
        let meta = PackMetaInput {
            pack_id: pack_id.to_owned(),
            title: format!("Title {pack_id}"),
            description: "Registry test pack".to_owned(),
            source_url: "https://example.org/test".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let config = SolidBlockConfig {
            target_block_bytes: 2048,
            compression_level: 3,
            train_dict: false,
            dict_max_bytes: 0,
        };
        let mut writer = PackWriter::create(path, meta, config).expect("create writer");
        for (slug, title, taxa) in docs {
            let body = format!("<p>{title} body text.</p>").into_bytes();
            writer.add_document(DocumentInput {
                slug: slug.to_owned(),
                parent_slug: None,
                doc_type: DocType::Article,
                title: title.to_owned(),
                subtitle: None,
                author: None,
                published_year: Some(2026),
                language: "en".to_owned(),
                summary: None,
                content_format: ContentFormat::Html,
                body,
                plain_text: format!("{title} body text."),
                toc_json: None,
                metadata_json: None,
                word_count: 4,
                taxonomy: taxa.iter().map(|s| (*s).to_owned()).collect(),
            });
        }
        writer.finish().expect("finish pack");
    }

    fn config_for_dir(dir: &Path, max_open_packs: Option<usize>) -> Config {
        let mut cfg = Config::default();
        cfg.storage.packs_dir = dir.to_path_buf();
        cfg.storage.sqlite_cache_kb = Some(512);
        cfg.storage.block_lru_mb = Some(1);
        cfg.storage.max_open_packs = max_open_packs;
        cfg
    }

    #[test]
    fn missing_packs_dir_mounts_zero_packs_cleanly() {
        let guard = TempDirGuard::new("missing_dir", false);
        assert!(!guard.path.exists());

        let cfg = config_for_dir(&guard.path, Some(10));
        let registry = PackRegistry::new(&cfg).expect("registry should not fail on missing dir");

        assert_eq!(registry.packs_dir(), guard.path.as_path());
        assert!(registry.list_packs().is_empty());
        assert_eq!(registry.total_documents(), 0);
        assert_eq!(registry.count_by_taxon("medicine"), 0);
        assert!(registry.get("anything").is_none());
    }

    #[test]
    fn auto_discovers_and_mounts_valid_packs() {
        let guard = TempDirGuard::new("discover", true);
        let pack_path = guard.path.join("alpha.perg");
        write_test_pack(
            &pack_path,
            "alpha-pack",
            vec![
                ("doc-1", "First Aid", &["medicine/first-aid"]),
                ("doc-2", "Water Boil", &["water"]),
            ],
        );
        // Non-.perg file should be ignored.
        std::fs::write(guard.path.join("notes.txt"), b"ignore me").expect("write txt");

        let cfg = config_for_dir(&guard.path, Some(10));
        let registry = PackRegistry::new(&cfg).expect("create registry");

        let packs = registry.list_packs();
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].pack_id, "alpha-pack");
        assert_eq!(packs[0].path, pack_path);
        assert!(packs[0].file_size_bytes > 0);
        assert!(registry.get("alpha-pack").is_some());
        assert_eq!(registry.total_documents(), 2);
        assert_eq!(registry.count_by_taxon("medicine"), 1);
    }

    #[test]
    fn rescan_mounts_newly_added_pack_live() {
        let guard = TempDirGuard::new("rescan_live", true);
        write_test_pack(
            &guard.path.join("01-first.perg"),
            "first-pack",
            vec![("a", "Doc A", &["medicine"])],
        );

        let cfg = config_for_dir(&guard.path, Some(10));
        let registry = PackRegistry::new(&cfg).expect("create registry");
        assert_eq!(registry.list_packs().len(), 1);
        assert_eq!(registry.total_documents(), 1);

        write_test_pack(
            &guard.path.join("02-second.perg"),
            "second-pack",
            vec![
                ("b", "Doc B", &["medicine/trauma"]),
                ("c", "Doc C", &["energy"]),
            ],
        );

        let count = registry.rescan().expect("rescan");
        assert_eq!(count, 2);
        assert!(registry.get("first-pack").is_some());
        assert!(registry.get("second-pack").is_some());
        assert_eq!(registry.total_documents(), 3);
        assert_eq!(registry.count_by_taxon("medicine"), 2);
    }

    #[test]
    fn corrupt_perg_file_is_skipped_gracefully() {
        let guard = TempDirGuard::new("corrupt", true);
        std::fs::write(guard.path.join("01-corrupt.perg"), b"not a sqlite file")
            .expect("write corrupt");
        write_test_pack(
            &guard.path.join("02-valid.perg"),
            "valid-pack",
            vec![("v1", "Valid Doc", &["shelter"])],
        );

        let cfg = config_for_dir(&guard.path, Some(10));
        let registry = PackRegistry::new(&cfg).expect("create registry");

        assert_eq!(registry.list_packs().len(), 1);
        assert!(registry.get("valid-pack").is_some());
        assert_eq!(registry.total_documents(), 1);
    }

    #[test]
    fn max_open_packs_cap_is_respected() {
        let guard = TempDirGuard::new("cap", true);
        write_test_pack(
            &guard.path.join("01.perg"),
            "pack-1",
            vec![("d1", "D1", &["water"])],
        );
        write_test_pack(
            &guard.path.join("02.perg"),
            "pack-2",
            vec![("d2", "D2", &["water"])],
        );
        write_test_pack(
            &guard.path.join("03.perg"),
            "pack-3",
            vec![("d3", "D3", &["water"])],
        );

        let cfg = config_for_dir(&guard.path, Some(2));
        let registry = PackRegistry::new(&cfg).expect("create registry");

        let packs = registry.list_packs();
        assert_eq!(packs.len(), 2);
        assert!(registry.get("pack-1").is_some());
        assert!(registry.get("pack-2").is_some());
        assert!(registry.get("pack-3").is_none());
    }
}

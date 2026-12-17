//! Hot-mountable `.perg` pack registry with full-directory cataloging,
//! global `SharedBlockCache`, true bounded LRU `PackReader` handle pooling,
//! cached civilization pillar counts, and bounded `.perg-vec` sidecar caching.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use pergamon_core::config::Config;
use pergamon_core::error::Result;
use pergamon_core::pack::reader::{PackReader, SharedBlockCache};
use pergamon_core::pack::types::{DocType, PackMeta, pack_stem_path};
use pergamon_core::taxonomy::CIVILIZATION_PILLARS;
use pergamon_core::vec_sidecar::{VecSidecarReader, sidecar_path_for_pack};

/// Maximum number of `.perg-vec` sidecars kept warm in memory per registry.
const MAX_CACHED_VEC_SIDECARS: usize = 2;

/// A mounted `.perg` pack handle tracked by [`PackRegistry`].
#[derive(Clone)]
pub struct MountedPack {
    pub pack_id: String,
    pub path: PathBuf,
    pub file_size_bytes: u64,
    pub reader: Arc<PackReader>,
}

/// Lightweight metadata entry for every valid `.perg` pack discovered in `packs_dir`.
///
/// Catalog entries remain visible and searchable even when the number of packs in
/// `packs_dir` exceeds `max_open_packs`.
#[derive(Clone, Debug)]
pub struct PackCatalogEntry {
    pub pack_id: String,
    pub path: PathBuf,
    pub file_size_bytes: u64,
    pub modified_epoch_secs: u64,
    pub meta: PackMeta,
    pub pillar_counts: HashMap<&'static str, u64>,
    pub subtopic_counts: HashMap<&'static str, u64>,
    pub doc_types: Vec<DocType>,
    pub languages: Vec<String>,
    pub vec_sidecar_path: Option<PathBuf>,
    pub media_dir: Option<PathBuf>,
}

impl PackCatalogEntry {
    /// Returns `true` if this pack contains at least one document whose `doc_type` is in `allowed`.
    #[must_use]
    pub fn has_any_doc_type(&self, allowed: &[DocType]) -> bool {
        self.doc_types.iter().any(|dt| allowed.contains(dt))
    }

    /// Returns `true` if this pack has known document types and every one of them is in `allowed`.
    /// When `true`, cached `pillar_counts` and `subtopic_counts` are exact for `allowed` with no
    /// SQLite scan needed.
    #[must_use]
    pub fn all_doc_types_in(&self, allowed: &[DocType]) -> bool {
        !self.doc_types.is_empty() && self.doc_types.iter().all(|dt| allowed.contains(dt))
    }

    /// Returns `true` for general-purpose reference encyclopedias (e.g. `wikipedia-en-*`)
    /// that should be scoped strictly to the `education` (`education/reference`) pillar
    /// rather than spilling noisy keyword matches into Medicine, Agriculture, Local, etc.
    #[must_use]
    pub fn is_education_reference_encyclopedia(&self) -> bool {
        if self.pack_id.starts_with("wikipedia-") {
            return true;
        }
        let total = self.meta.document_count;
        if total < 50_000 || !self.all_doc_types_in(&[DocType::Article]) {
            return false;
        }
        let ref_count = self
            .subtopic_counts
            .get("education/reference")
            .copied()
            .unwrap_or(0);
        ref_count.saturating_mul(100) >= total.saturating_mul(80)
    }

    /// Returns `true` if `pillar` is an allowed top-level civilization pillar for this pack.
    ///
    /// - General-purpose reference encyclopedias (e.g. `wikipedia-en-*`) are scoped strictly
    ///   to `"education"`.
    /// - Domain-specific packs (`>= 100` docs, or any Q&A pack) where one or more pillars
    ///   hold `>= 80%` of the pack's documents (e.g. `wikimed-clinical` -> `medicine`,
    ///   `gardenology-botany` -> `agriculture` + `medicine`, `bootstrap-os-compilers` ->
    ///   `computing`, `stackexchange-*` -> configured pillar(s)) are scoped strictly to those
    ///   dominant pillar(s) so body-text keyword spillover never pollutes unrelated pillars.
    #[must_use]
    pub fn allows_pillar(&self, pillar: &str) -> bool {
        if self.is_education_reference_encyclopedia() {
            return pillar == "education";
        }
        let total = self.meta.document_count;
        if total >= 100 || (total > 0 && self.all_doc_types_in(&[DocType::Qa])) {
            let has_dominant = self
                .pillar_counts
                .values()
                .any(|&count| count.saturating_mul(100) >= total.saturating_mul(80));
            if has_dominant {
                let req = self.pillar_counts.get(pillar).copied().unwrap_or(0);
                return req.saturating_mul(100) >= total.saturating_mul(80);
            }
        }
        true
    }
}

#[derive(Clone, Debug)]
struct CatalogRecord {
    entry: PackCatalogEntry,
    modified_time: Option<SystemTime>,
}

struct PooledReader {
    path: PathBuf,
    file_size_bytes: u64,
    modified_time: Option<SystemTime>,
    reader: Arc<PackReader>,
    last_used_tick: u64,
}

struct PrewarmedPack {
    pack_id: String,
    path: PathBuf,
    file_size_bytes: u64,
    modified_time: Option<SystemTime>,
    reader: Arc<PackReader>,
}

struct CachedVecSidecar {
    path: PathBuf,
    file_size_bytes: u64,
    modified_time: Option<SystemTime>,
    reader: Arc<VecSidecarReader>,
    last_used_tick: u64,
}

struct PackRegistryInner {
    packs_dir: PathBuf,
    sqlite_cache_kb: usize,
    max_open_packs: usize,
    search_worker_threads: usize,
    shared_block_cache: SharedBlockCache,
    catalog: RwLock<BTreeMap<String, CatalogRecord>>,
    reader_pool: Mutex<HashMap<String, PooledReader>>,
    vec_cache: Mutex<HashMap<String, CachedVecSidecar>>,
    lru_clock: AtomicU64,
}

/// Thread-safe, hot-rescanning registry of `.perg` packs in `packs_dir`.
///
/// Cloning [`PackRegistry`] is cheap (`Arc` clone) so blocking tasks can fetch
/// readers and cached sidecars on demand without pinning all SQLite handles open.
#[derive(Clone)]
pub struct PackRegistry {
    inner: Arc<PackRegistryInner>,
}

impl PackRegistry {
    /// Creates a new [`PackRegistry`] from `cfg` and performs an initial [`Self::rescan`].
    ///
    /// If `cfg.storage.packs_dir` does not exist yet, initializes cleanly with 0 cataloged packs.
    pub fn new(cfg: &Config) -> Result<Self> {
        let block_cache_bytes = cfg
            .effective_block_lru_mb()
            .saturating_mul(1024 * 1024)
            .max(1024 * 1024);
        let max_open_packs = cfg.effective_max_open_packs().max(1);
        let search_worker_threads = cfg.effective_worker_threads().clamp(1, 4);

        let registry = Self {
            inner: Arc::new(PackRegistryInner {
                packs_dir: cfg.storage.packs_dir.clone(),
                sqlite_cache_kb: cfg.effective_sqlite_cache_kb(),
                max_open_packs,
                search_worker_threads,
                shared_block_cache: SharedBlockCache::new(block_cache_bytes),
                catalog: RwLock::new(BTreeMap::new()),
                reader_pool: Mutex::new(HashMap::new()),
                vec_cache: Mutex::new(HashMap::new()),
                lru_clock: AtomicU64::new(1),
            }),
        };
        registry.rescan()?;
        Ok(registry)
    }

    /// Scans `packs_dir` for **all** `*.perg` and `*.perg.zdb` files sorted by path, updates the
    /// full pack catalog (reusing unchanged `(path, file_size_bytes, mtime)` entries and warm open
    /// handles), and enforces the `max_open_packs` LRU pool cap.
    ///
    /// Invalid or corrupt pack files are logged with `tracing::warn!` and skipped. If multiple
    /// files share the same `pack_id`, the first sorted path is kept deterministically and
    /// duplicates are logged and skipped.
    pub fn rescan(&self) -> Result<usize> {
        let prev_catalog = self
            .inner
            .catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let mut prev_by_path: HashMap<PathBuf, CatalogRecord> =
            HashMap::with_capacity(prev_catalog.len());
        for record in prev_catalog.into_values() {
            prev_by_path.insert(record.entry.path.clone(), record);
        }

        if !self.inner.packs_dir.exists() {
            // Maintain strict lock order: catalog -> reader_pool / vec_cache.
            let mut guard = self
                .inner
                .catalog
                .write()
                .unwrap_or_else(|e| e.into_inner());
            guard.clear();
            {
                let mut pool = self
                    .inner
                    .reader_pool
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                pool.clear();
            }
            {
                let mut vecs = self
                    .inner
                    .vec_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                vecs.clear();
            }
            return Ok(0);
        }

        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&self.inner.packs_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() && is_pack_file(&path) {
                paths.push(path);
            }
        }
        paths.sort();

        let mut next_catalog: BTreeMap<String, CatalogRecord> = BTreeMap::new();
        let mut newly_opened: Vec<PrewarmedPack> = Vec::new();

        for path in paths {
            let (file_size_bytes, modified_time, modified_epoch_secs) =
                match std::fs::metadata(&path) {
                    Ok(meta) => {
                        let mtime = meta.modified().ok();
                        let epoch = mtime
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        (meta.len(), mtime, epoch)
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "failed to stat .perg pack; skipping"
                        );
                        continue;
                    }
                };

            let vec_sidecar_path = {
                let candidate = sidecar_path_for_pack(&path);
                candidate.is_file().then_some(candidate)
            };
            let media_dir = {
                let candidate = media_dir_for_pack(&path);
                candidate.is_dir().then_some(candidate)
            };

            // Reuse unchanged catalog metadata without re-opening SQLite.
            if let Some(prev) = prev_by_path.get(&path)
                && prev.entry.file_size_bytes == file_size_bytes
                && prev.modified_time == modified_time
            {
                if let Some(existing) = next_catalog.get(&prev.entry.pack_id) {
                    tracing::warn!(
                        pack_id = %prev.entry.pack_id,
                        kept_path = %existing.entry.path.display(),
                        duplicate_path = %path.display(),
                        "duplicate pack_id in packs_dir; keeping first sorted pack"
                    );
                    continue;
                }
                let mut reused = prev.clone();
                reused.entry.vec_sidecar_path = vec_sidecar_path;
                reused.entry.media_dir = media_dir;
                next_catalog.insert(reused.entry.pack_id.clone(), reused);
                continue;
            }

            match PackReader::open_with_shared_cache(
                &path,
                self.inner.sqlite_cache_kb,
                self.inner.shared_block_cache.clone(),
            ) {
                Ok(reader) => {
                    let meta = reader.meta().clone();
                    let pack_id = meta.pack_id.clone();
                    if let Some(existing) = next_catalog.get(&pack_id) {
                        tracing::warn!(
                            pack_id = %pack_id,
                            kept_path = %existing.entry.path.display(),
                            duplicate_path = %path.display(),
                            "duplicate pack_id in packs_dir; keeping first sorted pack"
                        );
                        continue;
                    }
                    let mut pillar_counts = HashMap::with_capacity(CIVILIZATION_PILLARS.len());
                    let mut subtopic_counts = HashMap::new();
                    for pillar in CIVILIZATION_PILLARS {
                        let count = reader.count_documents_by_taxon(pillar.slug).unwrap_or(0);
                        pillar_counts.insert(pillar.slug, count);
                        if count > 0 {
                            for sub in pillar.subtopics {
                                let sub_count =
                                    reader.count_documents_by_taxon(sub.slug).unwrap_or(0);
                                if sub_count > 0 {
                                    subtopic_counts.insert(sub.slug, sub_count);
                                }
                            }
                        }
                    }

                    let doc_types = reader.distinct_doc_types().unwrap_or_default();
                    let languages = reader.distinct_languages().unwrap_or_default();

                    let entry = PackCatalogEntry {
                        pack_id: pack_id.clone(),
                        path: path.clone(),
                        file_size_bytes,
                        modified_epoch_secs,
                        meta,
                        pillar_counts,
                        subtopic_counts,
                        doc_types,
                        languages,
                        vec_sidecar_path,
                        media_dir,
                    };
                    next_catalog.insert(
                        pack_id.clone(),
                        CatalogRecord {
                            entry,
                            modified_time,
                        },
                    );

                    // Pre-warm only up to `max_open_packs` handles; beyond that, drop the
                    // temporary reader immediately so live SQLite connections stay bounded.
                    if newly_opened.len() < self.inner.max_open_packs {
                        newly_opened.push(PrewarmedPack {
                            pack_id,
                            path,
                            file_size_bytes,
                            modified_time,
                            reader: Arc::new(reader),
                        });
                    }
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

        // Collect live sidecar metadata outside locks so `vec_cache` pruning can invalidate
        // replaced or deleted `.perg-vec` files without doing filesystem I/O under locks.
        let mut live_sidecars: HashMap<String, (PathBuf, u64, Option<SystemTime>)> = HashMap::new();
        for (pack_id, rec) in &next_catalog {
            if let Some(ref sc_path) = rec.entry.vec_sidecar_path
                && let Ok(meta) = std::fs::metadata(sc_path)
            {
                live_sidecars.insert(
                    pack_id.clone(),
                    (sc_path.clone(), meta.len(), meta.modified().ok()),
                );
            }
        }

        let count = next_catalog.len();
        // Hold `catalog.write()` across pool and sidecar pruning (strict lock order:
        // catalog -> reader_pool -> vec_cache) so concurrent `get_reader`/`get_vec_sidecar`
        // calls cannot re-insert stale handles across a rescan.
        let mut catalog_guard = self
            .inner
            .catalog
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *catalog_guard = next_catalog.clone();

        // Prune removed/modified handles from the LRU pool and insert newly pre-warmed handles.
        {
            let mut pool = self
                .inner
                .reader_pool
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pool.retain(|pack_id, pooled| {
                next_catalog.get(pack_id).is_some_and(|rec| {
                    rec.entry.path == pooled.path
                        && rec.entry.file_size_bytes == pooled.file_size_bytes
                        && rec.modified_time == pooled.modified_time
                })
            });

            for item in newly_opened {
                if pool.len() >= self.inner.max_open_packs && !pool.contains_key(&item.pack_id) {
                    continue;
                }
                let tick = self.next_tick();
                pool.insert(
                    item.pack_id,
                    PooledReader {
                        path: item.path,
                        file_size_bytes: item.file_size_bytes,
                        modified_time: item.modified_time,
                        reader: item.reader,
                        last_used_tick: tick,
                    },
                );
            }

            evict_pool_to_cap(&mut pool, self.inner.max_open_packs);
        }

        // Retain `.perg-vec` cache entries only when the sidecar path, size, and mtime still match.
        {
            let mut vecs = self
                .inner
                .vec_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            vecs.retain(|pack_id, cached| {
                live_sidecars
                    .get(pack_id)
                    .is_some_and(|(path, size, mtime)| {
                        *path == cached.path
                            && *size == cached.file_size_bytes
                            && *mtime == cached.modified_time
                    })
            });
        }
        drop(catalog_guard);

        Ok(count)
    }

    /// Returns all cataloged packs sorted by `pack_id` without opening SQLite connections.
    #[must_use]
    pub fn list_catalog(&self) -> Vec<PackCatalogEntry> {
        self.inner
            .catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|r| r.entry.clone())
            .collect()
    }

    /// Returns a single catalog entry for `pack_id` without opening SQLite.
    #[must_use]
    pub fn get_catalog(&self, pack_id: &str) -> Option<PackCatalogEntry> {
        self.inner
            .catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(pack_id)
            .map(|r| r.entry.clone())
    }

    /// Returns the total number of valid `.perg` packs cataloged in `packs_dir`.
    #[must_use]
    pub fn pack_count(&self) -> usize {
        self.inner
            .catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Returns a pooled `Arc<PackReader>` for `pack_id`, opening it lazily via the shared
    /// block cache and evicting the least-recently-used handle if the pool is at capacity.
    #[must_use]
    pub fn get_reader(&self, pack_id: &str) -> Option<Arc<PackReader>> {
        // Fast path: check catalog and warm LRU handle pool under strict lock order
        // (`catalog` -> `reader_pool`).
        let record = {
            let catalog = self.inner.catalog.read().unwrap_or_else(|e| e.into_inner());
            let record = catalog.get(pack_id)?.clone();

            let mut pool = self
                .inner
                .reader_pool
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(pooled) = pool.get_mut(pack_id)
                && pooled.path == record.entry.path
                && pooled.file_size_bytes == record.entry.file_size_bytes
                && pooled.modified_time == record.modified_time
            {
                pooled.last_used_tick = self.next_tick();
                return Some(Arc::clone(&pooled.reader));
            }
            record
        };

        // Slow path: open outside locks so concurrent hits are not stalled.
        let opened = match PackReader::open_with_shared_cache(
            &record.entry.path,
            self.inner.sqlite_cache_kb,
            self.inner.shared_block_cache.clone(),
        ) {
            Ok(reader) => Arc::new(reader),
            Err(err) => {
                tracing::warn!(
                    pack_id = %pack_id,
                    path = %record.entry.path.display(),
                    error = %err,
                    "failed to lazily open .perg pack reader"
                );
                return None;
            }
        };

        // Re-verify catalog entry still matches under strict lock order (`catalog` -> `reader_pool`)
        // before caching `opened`, preventing a stale handle from surviving a concurrent `rescan()`.
        let catalog = self.inner.catalog.read().unwrap_or_else(|e| e.into_inner());
        let still_current = catalog.get(pack_id).is_some_and(|cur| {
            cur.entry.path == record.entry.path
                && cur.entry.file_size_bytes == record.entry.file_size_bytes
                && cur.modified_time == record.modified_time
        });
        if !still_current {
            return None;
        }

        let mut pool = self
            .inner
            .reader_pool
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        // Re-check if another thread raced and populated the exact same entry.
        if let Some(existing) = pool.get_mut(pack_id)
            && existing.path == record.entry.path
            && existing.file_size_bytes == record.entry.file_size_bytes
            && existing.modified_time == record.modified_time
        {
            existing.last_used_tick = self.next_tick();
            return Some(Arc::clone(&existing.reader));
        }

        let tick = self.next_tick();
        pool.insert(
            pack_id.to_owned(),
            PooledReader {
                path: record.entry.path,
                file_size_bytes: record.entry.file_size_bytes,
                modified_time: record.modified_time,
                reader: Arc::clone(&opened),
                last_used_tick: tick,
            },
        );
        evict_pool_to_cap(&mut pool, self.inner.max_open_packs);
        Some(opened)
    }

    /// Returns a cloned [`MountedPack`] handle for `pack_id`, lazily opening its reader via
    /// the bounded LRU pool if needed.
    #[must_use]
    pub fn get(&self, pack_id: &str) -> Option<MountedPack> {
        let entry = self.get_catalog(pack_id)?;
        let reader = self.get_reader(pack_id)?;
        Some(MountedPack {
            pack_id: entry.pack_id,
            path: entry.path,
            file_size_bytes: entry.file_size_bytes,
            reader,
        })
    }

    /// Returns mounted packs sorted by `pack_id`.
    ///
    /// Prefer [`Self::list_catalog`] + [`Self::get_reader`] for large pack directories so
    /// handles are not simultaneously held alive beyond `max_open_packs`.
    #[must_use]
    pub fn list_packs(&self) -> Vec<MountedPack> {
        let catalog = self.list_catalog();
        let mut out = Vec::with_capacity(catalog.len());
        for entry in catalog {
            if let Some(reader) = self.get_reader(&entry.pack_id) {
                out.push(MountedPack {
                    pack_id: entry.pack_id,
                    path: entry.path,
                    file_size_bytes: entry.file_size_bytes,
                    reader,
                });
            }
        }
        out
    }

    /// Returns the total document count across all cataloged packs without touching SQLite.
    #[must_use]
    pub fn total_documents(&self) -> u64 {
        self.inner
            .catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|r| r.entry.meta.document_count)
            .sum()
    }

    /// Sums cached per-pack counts for all 10 civilization pillars in `O(num_packs)` with
    /// zero SQLite queries.
    #[must_use]
    pub fn pillar_counts(&self) -> HashMap<&'static str, u64> {
        let mut totals: HashMap<&'static str, u64> =
            HashMap::with_capacity(CIVILIZATION_PILLARS.len());
        for pillar in CIVILIZATION_PILLARS {
            totals.insert(pillar.slug, 0);
        }
        let guard = self.inner.catalog.read().unwrap_or_else(|e| e.into_inner());
        for record in guard.values() {
            for (&slug, &count) in &record.entry.pillar_counts {
                if !record.entry.allows_pillar(slug) {
                    continue;
                }
                *totals.entry(slug).or_insert(0) += count;
            }
        }
        totals
    }

    /// Returns the total number of distinct documents matching `taxon_slug` (exact or prefix)
    /// summed across all cataloged packs.
    ///
    /// Uses cached `pillar_counts` in `O(num_packs)` for top-level civilization pillars.
    #[must_use]
    pub fn count_by_taxon(&self, taxon_slug: &str) -> u64 {
        if let Some(pillar) = CIVILIZATION_PILLARS.iter().find(|p| p.slug == taxon_slug) {
            return self
                .inner
                .catalog
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .filter(|r| r.entry.allows_pillar(pillar.slug))
                .map(|r| r.entry.pillar_counts.get(pillar.slug).copied().unwrap_or(0))
                .sum();
        }

        let catalog = self.list_catalog();
        catalog
            .iter()
            .filter_map(|entry| self.get_reader(&entry.pack_id))
            .map(|reader| reader.count_documents_by_taxon(taxon_slug).unwrap_or(0))
            .sum()
    }

    /// Returns a cached `.perg-vec` [`VecSidecarReader`] for `pack_id`, validated against
    /// `(path, file_size_bytes, mtime)` and bounded to `MAX_CACHED_VEC_SIDECARS` entries.
    #[must_use]
    pub fn get_vec_sidecar(&self, pack_id: &str) -> Option<Arc<VecSidecarReader>> {
        let record = self
            .inner
            .catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(pack_id)
            .cloned()?;
        let sidecar_path = record
            .entry
            .vec_sidecar_path
            .clone()
            .unwrap_or_else(|| sidecar_path_for_pack(&record.entry.path));
        if !sidecar_path.is_file() {
            let _catalog = self.inner.catalog.read().unwrap_or_else(|e| e.into_inner());
            let mut cache = self
                .inner
                .vec_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cache.remove(pack_id);
            return None;
        }

        let meta = std::fs::metadata(&sidecar_path).ok()?;
        let file_size_bytes = meta.len();
        let modified_time = meta.modified().ok();

        {
            let _catalog = self.inner.catalog.read().unwrap_or_else(|e| e.into_inner());
            let mut cache = self
                .inner
                .vec_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.get_mut(pack_id)
                && cached.path == sidecar_path
                && cached.file_size_bytes == file_size_bytes
                && cached.modified_time == modified_time
            {
                cached.last_used_tick = self.next_tick();
                return Some(Arc::clone(&cached.reader));
            }
        }

        let opened = match VecSidecarReader::open(&sidecar_path) {
            Ok(reader) => Arc::new(reader),
            Err(err) => {
                tracing::warn!(
                    pack_id = %pack_id,
                    path = %sidecar_path.display(),
                    error = %err,
                    "failed to open .perg-vec sidecar"
                );
                return None;
            }
        };

        // Re-verify catalog entry still matches under strict lock order (`catalog` -> `vec_cache`)
        // so a concurrent `rescan()` cannot have stale sidecars re-inserted.
        let catalog = self.inner.catalog.read().unwrap_or_else(|e| e.into_inner());
        let still_current = catalog.get(pack_id).is_some_and(|cur| {
            cur.entry.path == record.entry.path
                && cur.entry.file_size_bytes == record.entry.file_size_bytes
                && cur.modified_time == record.modified_time
        });
        if !still_current {
            return None;
        }

        let mut cache = self
            .inner
            .vec_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = cache.get_mut(pack_id)
            && existing.path == sidecar_path
            && existing.file_size_bytes == file_size_bytes
            && existing.modified_time == modified_time
        {
            existing.last_used_tick = self.next_tick();
            return Some(Arc::clone(&existing.reader));
        }

        let tick = self.next_tick();
        cache.insert(
            pack_id.to_owned(),
            CachedVecSidecar {
                path: sidecar_path,
                file_size_bytes,
                modified_time,
                reader: Arc::clone(&opened),
                last_used_tick: tick,
            },
        );
        while cache.len() > MAX_CACHED_VEC_SIDECARS {
            if let Some(evict_key) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_tick)
                .map(|(k, _)| k.clone())
            {
                cache.remove(&evict_key);
            } else {
                break;
            }
        }
        Some(opened)
    }

    /// Returns the number of currently open `PackReader` handles in the LRU pool.
    #[must_use]
    pub fn open_handle_count(&self) -> usize {
        self.inner
            .reader_pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Returns the configured maximum open `PackReader` handle pool capacity.
    #[must_use]
    pub fn max_open_packs(&self) -> usize {
        self.inner.max_open_packs
    }

    /// Returns the bounded thread count used for concurrent search fan-out.
    #[must_use]
    pub fn search_worker_threads(&self) -> usize {
        self.inner.search_worker_threads
    }

    /// Returns `(entry_count, current_bytes)` of the global shared Zstd solid-block cache.
    #[must_use]
    pub fn block_cache_stats(&self) -> (usize, usize) {
        self.inner.shared_block_cache.stats()
    }

    /// Returns the configured packs directory path.
    #[must_use]
    pub fn packs_dir(&self) -> &Path {
        &self.inner.packs_dir
    }

    fn next_tick(&self) -> u64 {
        self.inner.lru_clock.fetch_add(1, Ordering::Relaxed)
    }
}

fn evict_pool_to_cap(pool: &mut HashMap<String, PooledReader>, cap: usize) {
    while pool.len() > cap {
        if let Some(evict_key) = pool
            .iter()
            .min_by_key(|(_, entry)| entry.last_used_tick)
            .map(|(k, _)| k.clone())
        {
            pool.remove(&evict_key);
        } else {
            break;
        }
    }
}

/// Returns `true` when `path` has a non-hidden filename ending in `.perg` or `.perg.zdb`
/// (case-insensitive).
fn is_pack_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.starts_with('.') {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    (lower.ends_with(".perg") && name.len() > ".perg".len())
        || (lower.ends_with(".perg.zdb") && name.len() > ".perg.zdb".len())
}

fn media_dir_for_pack(pack_path: &Path) -> PathBuf {
    let mut root = pack_stem_path(pack_path).into_os_string();
    root.push(".media");
    PathBuf::from(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergamon_core::pack::types::{
        ContentFormat, DocType, DocumentInput, MediaTier, PackMetaInput,
    };
    use pergamon_core::pack::writer::{PackWriter, SolidBlockConfig};
    use pergamon_core::pack::zdb::{DEFAULT_ZDB_CHUNK_SIZE, pack_zdb};
    use pergamon_core::vec_sidecar::VecSidecarWriter;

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
            ..SolidBlockConfig::default()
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

    fn write_test_zdb_pack(zdb_path: &Path, pack_id: &str, docs: Vec<(&str, &str, &[&str])>) {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let staging_perg = zdb_path.with_extension(format!("src_{seq}.tmp"));
        write_test_pack(&staging_perg, pack_id, docs);
        pack_zdb(&staging_perg, zdb_path, 3, DEFAULT_ZDB_CHUNK_SIZE).expect("pack zdb");
        std::fs::remove_file(&staging_perg).expect("remove staging perg");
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
        assert!(registry.list_catalog().is_empty());
        assert!(registry.list_packs().is_empty());
        assert_eq!(registry.total_documents(), 0);
        assert_eq!(registry.count_by_taxon("medicine"), 0);
        assert!(registry.get("anything").is_none());
    }

    #[test]
    fn auto_discovers_and_mounts_valid_packs_and_caches_pillar_counts() {
        let guard = TempDirGuard::new("discover", true);
        let pack_path = guard.path.join("alpha.perg");
        write_test_pack(
            &pack_path,
            "alpha-pack",
            vec![
                ("doc-1", "First Aid", &["medicine/first-aid"]),
                ("doc-2", "Water Boil", &["agriculture/water"]),
            ],
        );
        // Non-.perg file should be ignored.
        std::fs::write(guard.path.join("notes.txt"), b"ignore me").expect("write txt");

        let cfg = config_for_dir(&guard.path, Some(10));
        let registry = PackRegistry::new(&cfg).expect("create registry");

        let catalog = registry.list_catalog();
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].pack_id, "alpha-pack");
        assert_eq!(catalog[0].path, pack_path);
        assert!(catalog[0].file_size_bytes > 0);
        assert!(registry.get("alpha-pack").is_some());
        assert_eq!(registry.total_documents(), 2);
        assert_eq!(registry.count_by_taxon("medicine"), 1);

        let pillars = registry.pillar_counts();
        assert_eq!(pillars.get("medicine").copied(), Some(1));
        assert_eq!(pillars.get("agriculture").copied(), Some(1));
        assert_eq!(pillars.get("energy").copied(), Some(0));
    }

    #[test]
    fn rescan_mounts_newly_added_pack_and_reuses_unchanged_handle() {
        let guard = TempDirGuard::new("rescan_live", true);
        write_test_pack(
            &guard.path.join("01-first.perg"),
            "first-pack",
            vec![("a", "Doc A", &["medicine"])],
        );

        let cfg = config_for_dir(&guard.path, Some(10));
        let registry = PackRegistry::new(&cfg).expect("create registry");
        let first_reader_before = registry.get_reader("first-pack").expect("first reader");
        assert_eq!(registry.list_catalog().len(), 1);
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
        let first_reader_after = registry
            .get_reader("first-pack")
            .expect("first reader again");
        assert!(
            Arc::ptr_eq(&first_reader_before, &first_reader_after),
            "unchanged pack handle should be reused across rescan"
        );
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

        assert_eq!(registry.list_catalog().len(), 1);
        assert!(registry.get("valid-pack").is_some());
        assert_eq!(registry.total_documents(), 1);
    }

    #[test]
    fn catalogs_all_packs_beyond_max_open_packs_and_enforces_lru_handle_cap() {
        let guard = TempDirGuard::new("lru_cap", true);
        for idx in 1..=5 {
            write_test_pack(
                &guard.path.join(format!("{idx:02}.perg")),
                &format!("pack-{idx}"),
                vec![(&format!("d{idx}"), &format!("Doc {idx}"), &["medicine"])],
            );
        }

        let cfg = config_for_dir(&guard.path, Some(2));
        let registry = PackRegistry::new(&cfg).expect("create registry");

        // All 5 packs are cataloged, visible, and counted even though max_open_packs = 2!
        assert_eq!(registry.pack_count(), 5);
        assert_eq!(registry.list_catalog().len(), 5);
        assert_eq!(registry.total_documents(), 5);
        assert_eq!(registry.pillar_counts().get("medicine").copied(), Some(5));
        assert!(
            registry.open_handle_count() <= 2,
            "open handles exceeded cap: {}",
            registry.open_handle_count()
        );

        // Touch pack-1 then pack-2 -> pool holds [pack-1, pack-2].
        let r1 = registry.get_reader("pack-1").expect("pack-1");
        let r2 = registry.get_reader("pack-2").expect("pack-2");
        assert_eq!(registry.open_handle_count(), 2);

        // Access pack-5 (beyond initial cap) -> succeeds and evicts LRU (pack-1).
        let r5 = registry.get_reader("pack-5").expect("pack-5");
        assert_eq!(registry.open_handle_count(), 2);
        assert_eq!(r5.meta().pack_id, "pack-5");

        // pack-2 is still warm (same Arc pointer), while pack-1 was evicted.
        let r2_again = registry.get_reader("pack-2").expect("pack-2 warm");
        assert!(Arc::ptr_eq(&r2, &r2_again));

        let r1_reopened = registry.get_reader("pack-1").expect("pack-1 reopened");
        assert!(!Arc::ptr_eq(&r1, &r1_reopened));
        assert_eq!(registry.open_handle_count(), 2);
    }

    #[test]
    fn vec_sidecar_cache_reuses_arc_and_invalidates_on_update() {
        let guard = TempDirGuard::new("vec_cache", true);
        let pack_path = guard.path.join("alpha.perg");
        write_test_pack(
            &pack_path,
            "alpha-pack",
            vec![("doc-1", "Solar Still", &["agriculture"])],
        );

        let sidecar_path = sidecar_path_for_pack(&pack_path);
        let mut sw = VecSidecarWriter::new(4, "nomic-embed-text");
        sw.add_embedding(1, 0, "Solar still excerpt", &[1.0, 0.0, 0.0, 0.0])
            .expect("add embedding");
        sw.write_to_file(&sidecar_path).expect("write sidecar");

        let cfg = config_for_dir(&guard.path, Some(4));
        let registry = PackRegistry::new(&cfg).expect("create registry");

        let v1 = registry
            .get_vec_sidecar("alpha-pack")
            .expect("first sidecar load");
        let v2 = registry
            .get_vec_sidecar("alpha-pack")
            .expect("second sidecar load");
        assert!(
            Arc::ptr_eq(&v1, &v2),
            "unchanged .perg-vec sidecar should be served from cache"
        );

        // Rewrite sidecar with an extra entry (changes file size -> invalidates cache).
        let mut sw2 = VecSidecarWriter::new(4, "nomic-embed-text");
        sw2.add_embedding(1, 0, "Solar still excerpt", &[1.0, 0.0, 0.0, 0.0])
            .expect("add emb 1");
        sw2.add_embedding(2, 0, "Second excerpt", &[0.0, 1.0, 0.0, 0.0])
            .expect("add emb 2");
        sw2.write_to_file(&sidecar_path).expect("rewrite sidecar");

        let v3 = registry
            .get_vec_sidecar("alpha-pack")
            .expect("reloaded sidecar");
        assert!(!Arc::ptr_eq(&v1, &v3));
        assert_eq!(v3.len(), 2);
    }

    #[test]
    fn is_pack_file_matches_perg_and_perg_zdb_case_insensitively() {
        assert!(is_pack_file(Path::new("/packs/wiki.perg")));
        assert!(is_pack_file(Path::new("/packs/wiki.perg.zdb")));
        assert!(is_pack_file(Path::new("/packs/wiki.PERG")));
        assert!(is_pack_file(Path::new("/packs/wiki.PERG.ZDB")));
        assert!(is_pack_file(Path::new("field.manual.v1.Perg.Zdb")));

        assert!(!is_pack_file(Path::new("/packs/.perg")));
        assert!(!is_pack_file(Path::new("/packs/.perg.zdb")));
        assert!(!is_pack_file(Path::new("/packs/.hidden.perg")));
        assert!(!is_pack_file(Path::new("/packs/.hidden.perg.zdb")));
        assert!(!is_pack_file(Path::new("/packs/wiki.perg.tmp")));
        assert!(!is_pack_file(Path::new("/packs/wiki.perg.zdb.tmp")));
        assert!(!is_pack_file(Path::new("/packs/wiki.zdb")));
        assert!(!is_pack_file(Path::new("/packs/wiki.perg-vec")));
        assert!(!is_pack_file(Path::new("/packs/notes.txt")));
        assert!(!is_pack_file(Path::new("")));
    }

    #[test]
    fn discovers_searches_and_reads_zdb_packs_alongside_standard_perg() {
        let guard = TempDirGuard::new("zdb_mixed", true);
        let perg_path = guard.path.join("01-plain.perg");
        let zdb_path = guard.path.join("02-compressed.perg.zdb");
        let upper_zdb_path = guard.path.join("03-upper.PERG.ZDB");

        write_test_pack(
            &perg_path,
            "plain-pack",
            vec![("plain-doc", "Bandage Guide", &["medicine/first-aid"])],
        );
        write_test_zdb_pack(
            &zdb_path,
            "zdb-pack",
            vec![
                ("solar-still", "Solar Still", &["agriculture/water"]),
                ("knot-tying", "Bowline Knot", &["shelter"]),
            ],
        );
        write_test_zdb_pack(
            &upper_zdb_path,
            "upper-zdb-pack",
            vec![("wind-vane", "Wind Turbine", &["energy"])],
        );
        // Hidden and non-pack files should be ignored.
        std::fs::write(guard.path.join(".hidden.perg.zdb"), b"ignored").expect("write hidden");
        std::fs::write(guard.path.join("staging.perg.zdb.tmp"), b"ignored").expect("write tmp");

        let cfg = config_for_dir(&guard.path, Some(10));
        let registry = PackRegistry::new(&cfg).expect("create registry");

        assert_eq!(registry.pack_count(), 3);
        assert_eq!(registry.total_documents(), 4);
        assert_eq!(registry.count_by_taxon("medicine"), 1);
        assert_eq!(registry.count_by_taxon("agriculture"), 1);
        assert_eq!(registry.count_by_taxon("shelter"), 1);
        assert_eq!(registry.count_by_taxon("energy"), 1);

        let zdb_entry = registry.get_catalog("zdb-pack").expect("zdb catalog entry");
        assert_eq!(zdb_entry.path, zdb_path);
        assert!(zdb_entry.file_size_bytes > 0);

        // Search and read document body through PackRegistry identically to `.perg`.
        let plain_reader = registry.get_reader("plain-pack").expect("plain reader");
        let zdb_reader = registry.get_reader("zdb-pack").expect("zdb reader");

        let plain_hits = plain_reader.search_fts("Bandage", 5).expect("plain fts");
        assert_eq!(plain_hits.len(), 1);
        assert_eq!(plain_hits[0].slug, "plain-doc");

        let zdb_hits = zdb_reader.search_fts("Solar", 5).expect("zdb fts");
        assert_eq!(zdb_hits.len(), 1);
        assert_eq!(zdb_hits[0].slug, "solar-still");

        let doc = zdb_reader
            .get_document_by_slug("solar-still")
            .expect("get zdb doc");
        let body = zdb_reader.read_document_body(&doc).expect("read zdb body");
        assert_eq!(body, b"<p>Solar Still body text.</p>");

        let upper_mounted = registry.get("upper-zdb-pack").expect("upper mounted");
        assert_eq!(upper_mounted.path, upper_zdb_path);
        let upper_doc = upper_mounted
            .reader
            .get_document_by_slug("wind-vane")
            .expect("get upper doc");
        assert_eq!(
            upper_mounted
                .reader
                .read_document_body(&upper_doc)
                .expect("read upper body"),
            b"<p>Wind Turbine body text.</p>"
        );
    }

    #[test]
    fn zdb_pack_resolves_companion_media_dir_and_vec_sidecar() {
        let guard = TempDirGuard::new("zdb_companions", true);
        let zdb_path = guard.path.join("atlas.perg.zdb");
        write_test_zdb_pack(
            &zdb_path,
            "atlas-pack",
            vec![("map-1", "Topographic Map", &["shelter"])],
        );

        let expected_media_dir = guard.path.join("atlas.media");
        std::fs::create_dir_all(&expected_media_dir).expect("create media dir");

        let expected_sidecar = guard.path.join("atlas.perg-vec");
        assert_eq!(sidecar_path_for_pack(&zdb_path), expected_sidecar);
        let mut sw = VecSidecarWriter::new(4, "nomic-embed-text");
        sw.add_embedding(1, 0, "Topographic map excerpt", &[0.0, 1.0, 0.0, 0.0])
            .expect("add embedding");
        sw.write_to_file(&expected_sidecar).expect("write sidecar");

        let cfg = config_for_dir(&guard.path, Some(4));
        let registry = PackRegistry::new(&cfg).expect("create registry");

        let entry = registry.get_catalog("atlas-pack").expect("atlas entry");
        assert_eq!(
            entry.media_dir.as_deref(),
            Some(expected_media_dir.as_path())
        );
        assert_eq!(
            entry.vec_sidecar_path.as_deref(),
            Some(expected_sidecar.as_path())
        );

        let sidecar = registry
            .get_vec_sidecar("atlas-pack")
            .expect("load zdb vec sidecar");
        assert_eq!(sidecar.len(), 1);
    }

    #[test]
    fn hot_rescan_discovers_added_and_replaced_zdb_packs() {
        let guard = TempDirGuard::new("zdb_rescan", true);
        let first_zdb = guard.path.join("01-first.perg.zdb");
        write_test_zdb_pack(
            &first_zdb,
            "first-zdb",
            vec![("a", "Water Filter", &["agriculture"])],
        );

        let cfg = config_for_dir(&guard.path, Some(10));
        let registry = PackRegistry::new(&cfg).expect("create registry");
        let first_reader_v1 = registry.get_reader("first-zdb").expect("first reader");
        assert_eq!(registry.pack_count(), 1);
        assert_eq!(registry.total_documents(), 1);

        // Add a second `.perg.zdb` pack and rescan -> first handle is reused, second is mounted.
        let second_zdb = guard.path.join("02-second.perg.zdb");
        write_test_zdb_pack(
            &second_zdb,
            "second-zdb",
            vec![("b", "Camp Stove", &["energy"])],
        );
        assert_eq!(registry.rescan().expect("rescan add"), 2);
        let first_reader_still_v1 = registry
            .get_reader("first-zdb")
            .expect("first reader reused");
        assert!(Arc::ptr_eq(&first_reader_v1, &first_reader_still_v1));
        assert_eq!(registry.total_documents(), 2);

        // Replace `01-first.perg.zdb` with an updated version containing an extra document.
        write_test_zdb_pack(
            &first_zdb,
            "first-zdb",
            vec![
                ("a", "Water Filter", &["agriculture"]),
                ("a2", "Charcoal Purifier", &["agriculture/water"]),
            ],
        );
        assert_eq!(registry.rescan().expect("rescan replace"), 2);
        let first_reader_v2 = registry
            .get_reader("first-zdb")
            .expect("first reader refreshed");
        assert!(!Arc::ptr_eq(&first_reader_v1, &first_reader_v2));
        assert_eq!(registry.total_documents(), 3);

        let hits = first_reader_v2
            .search_fts("Charcoal", 5)
            .expect("search updated zdb");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].slug, "a2");
    }

    #[test]
    fn duplicate_pack_id_across_perg_and_zdb_is_handled_deterministically() {
        let guard = TempDirGuard::new("dup_pack_id", true);
        let perg_path = guard.path.join("shared.perg");
        let zdb_path = guard.path.join("shared.perg.zdb");

        write_test_pack(
            &perg_path,
            "dup-pack",
            vec![("doc-perg", "Plain Copy", &["medicine"])],
        );
        write_test_zdb_pack(
            &zdb_path,
            "dup-pack",
            vec![("doc-zdb", "Compressed Copy", &["energy"])],
        );

        let cfg = config_for_dir(&guard.path, Some(4));
        let registry = PackRegistry::new(&cfg).expect("create registry");

        // Sorted path order puts `shared.perg` before `shared.perg.zdb`.
        assert_eq!(registry.pack_count(), 1);
        let entry = registry.get_catalog("dup-pack").expect("dup-pack entry");
        assert_eq!(entry.path, perg_path);
        assert_eq!(registry.open_handle_count(), 1);

        let reader = registry.get_reader("dup-pack").expect("reader");
        assert!(reader.get_document_by_slug("doc-perg").is_ok());

        // Removing `shared.perg` lets the next rescan cleanly switch over to `shared.perg.zdb`.
        std::fs::remove_file(&perg_path).expect("remove perg");
        assert_eq!(registry.rescan().expect("rescan after remove"), 1);

        let entry_after = registry
            .get_catalog("dup-pack")
            .expect("dup-pack entry after");
        assert_eq!(entry_after.path, zdb_path);
        let zdb_reader = registry.get_reader("dup-pack").expect("zdb reader");
        assert!(zdb_reader.get_document_by_slug("doc-zdb").is_ok());
    }
}

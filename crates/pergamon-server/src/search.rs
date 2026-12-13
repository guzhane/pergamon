//! Unified federated FTS5 search and cross-pack related document discovery.

use std::collections::HashSet;

use pergamon_core::library::LibraryDb;
use pergamon_core::library::wiki::LocalSearchHit;
use pergamon_core::pack::types::{DocType, DocumentRecord, SearchHit};

use crate::registry::{MountedPack, PackRegistry};

const DEFAULT_SEARCH_LIMIT: usize = 25;
const MAX_SEARCH_LIMIT: usize = 100;
const RELATED_MIN_KEYWORD_CHARS: usize = 4;

/// Query parameters for [`federated_search`].
#[derive(Clone, Debug, Default)]
pub struct SearchParams {
    pub q: String,
    pub pack: Option<String>,
    pub taxon: Option<String>,
    pub doc_type: Option<DocType>,
    pub limit: usize,
}

impl SearchParams {
    fn effective_limit(&self) -> usize {
        if self.limit == 0 {
            DEFAULT_SEARCH_LIMIT
        } else {
            self.limit.min(MAX_SEARCH_LIMIT)
        }
    }
}

/// A search or related-document hit enriched with its originating pack metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct FederatedHit {
    pub pack_id: String,
    pub pack_title: String,
    pub doc_id: i64,
    pub slug: String,
    pub title: String,
    pub author: Option<String>,
    pub doc_type: DocType,
    pub summary: Option<String>,
    pub score: f64,
    pub href: String,
}

fn pack_doc_href(pack_id: &str, slug: &str, doc_type: DocType) -> String {
    match doc_type {
        DocType::Video => format!("/video/{pack_id}/{slug}"),
        _ => format!("/read/{pack_id}/{slug}"),
    }
}

impl FederatedHit {
    fn from_search_hit(pack: &MountedPack, hit: SearchHit) -> Self {
        let href = pack_doc_href(&pack.pack_id, &hit.slug, hit.doc_type);
        Self {
            pack_id: pack.pack_id.clone(),
            pack_title: pack.reader.meta().title.clone(),
            doc_id: hit.doc_id,
            slug: hit.slug,
            title: hit.title,
            author: hit.author,
            doc_type: hit.doc_type,
            summary: hit.summary,
            score: hit.score,
            href,
        }
    }

    fn from_document(pack: &MountedPack, doc: DocumentRecord, score: f64) -> Self {
        let href = pack_doc_href(&pack.pack_id, &doc.slug, doc.doc_type);
        Self {
            pack_id: pack.pack_id.clone(),
            pack_title: pack.reader.meta().title.clone(),
            doc_id: doc.doc_id,
            slug: doc.slug,
            title: doc.title,
            author: doc.author,
            doc_type: doc.doc_type,
            summary: doc.summary,
            score,
            href,
        }
    }

    fn from_local_hit(hit: LocalSearchHit) -> Self {
        let (pack_id, pack_title, href) = match hit.kind.as_str() {
            "wiki" => (
                "wiki".to_owned(),
                "Field Notes (Local Wiki)".to_owned(),
                format!("/wiki/{}", hit.slug),
            ),
            "upload" => (
                "uploads".to_owned(),
                "Local Uploads".to_owned(),
                format!("/uploads/{}", hit.item_id),
            ),
            other => (
                other.to_owned(),
                "Local Archive".to_owned(),
                format!("/uploads/{}", hit.item_id),
            ),
        };
        let author = (!hit.author.trim().is_empty()).then_some(hit.author);
        let summary = (!hit.summary.trim().is_empty()).then_some(hit.summary);
        Self {
            pack_id,
            pack_title,
            doc_id: 0,
            slug: hit.slug,
            title: hit.title,
            author,
            doc_type: DocType::Article,
            summary,
            score: hit.score,
            href,
        }
    }
}

/// Sanitizes raw user input into a valid SQLite FTS5 query string.
///
/// Extracts alphanumeric tokens, wraps each in double quotes (`"token"`), and
/// joins them with spaces (implicit FTS5 `AND`) so punctuation such as `C++`,
/// `foo:bar`, `OR`, unmatched quotes, or `-` never triggers an FTS5 syntax error.
/// Returns an empty string if no alphanumeric tokens are present.
#[must_use]
pub fn sanitize_fts_query(raw: &str) -> String {
    raw.split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| format!("\"{tok}\""))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Runs a unified FTS5 search across mounted packs in `registry`.
///
/// Results are filtered by optional `pack`, `doc_type`, and `taxon` facets,
/// sorted by `score` ascending (more negative SQLite `bm25()` = better match)
/// with deterministic `(pack_id, slug)` tie-breaking, and truncated to the
/// effective limit (default `25`, maximum `100`).
#[must_use]
pub fn federated_search(registry: &PackRegistry, params: &SearchParams) -> Vec<FederatedHit> {
    let fts_query = sanitize_fts_query(&params.q);
    if fts_query.is_empty() {
        return Vec::new();
    }

    let effective_limit = params.effective_limit();
    let per_pack_limit = compute_per_pack_limit(params, effective_limit);
    let mut all_hits = search_mounted_packs(registry, &fts_query, params, per_pack_limit);

    sort_hits_by_score(&mut all_hits);
    all_hits.truncate(effective_limit);
    all_hits
}

/// Runs a unified FTS5 search across mounted `.perg` packs in `registry` AND local
/// user-authored content (`fts_local`: Field Notes / Local Wiki and Local Uploads) in `library`.
///
/// Local content is queried when `params.pack` is `None`, `"local"`, `"wiki"`, or `"uploads"`.
/// Hits from all sources are merged by SQLite `bm25()` score (most negative = best match)
/// with deterministic tie-breaking and truncated to the effective limit.
#[must_use]
pub fn federated_search_with_local(
    registry: &PackRegistry,
    library: &LibraryDb,
    params: &SearchParams,
) -> Vec<FederatedHit> {
    let fts_query = sanitize_fts_query(&params.q);
    if fts_query.is_empty() {
        return Vec::new();
    }

    let effective_limit = params.effective_limit();
    let per_pack_limit = compute_per_pack_limit(params, effective_limit);

    let mut all_hits = search_mounted_packs(registry, &fts_query, params, per_pack_limit);

    let local_kind_filter: Option<Option<&str>> = match params.pack.as_deref() {
        None | Some("local") => Some(None),
        Some("wiki") => Some(Some("wiki")),
        Some("uploads") | Some("upload") => Some(Some("upload")),
        Some(_) => None,
    };

    if let Some(kind_filter) = local_kind_filter
        && params.doc_type.is_none_or(|dt| dt == DocType::Article)
    {
        match library.search_local_fts(&fts_query, kind_filter, per_pack_limit) {
            Ok(local_hits) => {
                for hit in local_hits {
                    if let Some(ref taxon_filter) = params.taxon
                        && !local_hit_matches_taxon(library, &hit, taxon_filter)
                    {
                        continue;
                    }
                    all_hits.push(FederatedHit::from_local_hit(hit));
                }
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "local FTS5 search failed; returning mounted pack results only"
                );
            }
        }
    }

    sort_hits_by_score(&mut all_hits);
    all_hits.truncate(effective_limit);
    all_hits
}

fn compute_per_pack_limit(params: &SearchParams, effective_limit: usize) -> usize {
    let has_post_filters = params.doc_type.is_some() || params.taxon.is_some();
    if has_post_filters {
        effective_limit.saturating_mul(4).max(MAX_SEARCH_LIMIT)
    } else {
        effective_limit
    }
}

fn search_mounted_packs(
    registry: &PackRegistry,
    fts_query: &str,
    params: &SearchParams,
    per_pack_limit: usize,
) -> Vec<FederatedHit> {
    let mut all_hits = Vec::new();
    for pack in registry.list_packs() {
        if let Some(ref pack_filter) = params.pack
            && &pack.pack_id != pack_filter
        {
            continue;
        }

        let pack_hits = match pack.reader.search_fts(fts_query, per_pack_limit) {
            Ok(hits) => hits,
            Err(err) => {
                tracing::warn!(
                    pack_id = %pack.pack_id,
                    error = %err,
                    "FTS5 search failed for pack; skipping"
                );
                continue;
            }
        };

        for hit in pack_hits {
            if let Some(doc_type_filter) = params.doc_type
                && hit.doc_type != doc_type_filter
            {
                continue;
            }

            if let Some(ref taxon_filter) = params.taxon {
                match pack.reader.list_document_taxa(hit.doc_id) {
                    Ok(doc_taxa) => {
                        if !taxon_matches(&doc_taxa, taxon_filter) {
                            continue;
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            pack_id = %pack.pack_id,
                            doc_id = hit.doc_id,
                            error = %err,
                            "failed to load document taxa; skipping hit"
                        );
                        continue;
                    }
                }
            }

            all_hits.push(FederatedHit::from_search_hit(&pack, hit));
        }
    }
    all_hits
}

fn local_hit_matches_taxon(library: &LibraryDb, hit: &LocalSearchHit, taxon_filter: &str) -> bool {
    match hit.kind.as_str() {
        "wiki" => match library.get_wiki_article(&hit.slug) {
            Ok(Some(doc)) => taxon_matches(&doc.article.taxonomy, taxon_filter),
            _ => false,
        },
        "upload" => match library.get_upload(&hit.item_id) {
            Ok(Some(rec)) => taxon_matches(&rec.taxonomy, taxon_filter),
            _ => false,
        },
        _ => false,
    }
}

/// Discovers related documents in *other* mounted packs for `doc` in `current_pack_id`.
///
/// Searches other packs using OR-joined quoted significant title keywords
/// (`>= 4` characters) via FTS5, and falls back to `list_documents_by_taxon`
/// across shared `taxa` if FTS5 yields fewer than `limit` hits. Results are
/// deduplicated by `(pack_id, slug)`, never include `(current_pack_id, doc.slug)`,
/// and are truncated to `limit`.
#[must_use]
pub fn find_related_across_packs(
    registry: &PackRegistry,
    current_pack_id: &str,
    doc: &DocumentRecord,
    taxa: &[String],
    limit: usize,
) -> Vec<FederatedHit> {
    if limit == 0 {
        return Vec::new();
    }

    let other_packs: Vec<MountedPack> = registry
        .list_packs()
        .into_iter()
        .filter(|p| p.pack_id != current_pack_id)
        .collect();

    if other_packs.is_empty() {
        return Vec::new();
    }

    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut hits: Vec<FederatedHit> = Vec::new();

    let fts_query = build_related_fts_query(&doc.title);
    if !fts_query.is_empty() {
        for pack in &other_packs {
            let pack_hits = match pack.reader.search_fts(&fts_query, limit) {
                Ok(h) => h,
                Err(err) => {
                    tracing::warn!(
                        pack_id = %pack.pack_id,
                        error = %err,
                        "cross-pack related FTS5 search failed; skipping"
                    );
                    continue;
                }
            };

            for hit in pack_hits {
                if pack.pack_id == current_pack_id && hit.slug == doc.slug {
                    continue;
                }
                if seen.insert((pack.pack_id.clone(), hit.slug.clone())) {
                    hits.push(FederatedHit::from_search_hit(pack, hit));
                }
            }
        }
        sort_hits_by_score(&mut hits);
    }

    if hits.len() < limit && !taxa.is_empty() {
        'taxon_loop: for taxon in taxa {
            for pack in &other_packs {
                let related_docs = match pack.reader.list_documents_by_taxon(taxon, limit, 0) {
                    Ok(docs) => docs,
                    Err(err) => {
                        tracing::warn!(
                            pack_id = %pack.pack_id,
                            taxon = %taxon,
                            error = %err,
                            "cross-pack taxon fallback failed; skipping"
                        );
                        continue;
                    }
                };

                for related_doc in related_docs {
                    if pack.pack_id == current_pack_id && related_doc.slug == doc.slug {
                        continue;
                    }
                    if seen.insert((pack.pack_id.clone(), related_doc.slug.clone())) {
                        hits.push(FederatedHit::from_document(pack, related_doc, 0.0));
                        if hits.len() >= limit {
                            break 'taxon_loop;
                        }
                    }
                }
            }
        }
    }

    hits.truncate(limit);
    hits
}

fn taxon_matches(doc_taxa: &[String], filter_taxon: &str) -> bool {
    let prefix = format!("{filter_taxon}/");
    doc_taxa
        .iter()
        .any(|t| t == filter_taxon || t.starts_with(&prefix))
}

fn sort_hits_by_score(hits: &mut [FederatedHit]) {
    hits.sort_by(|a, b| {
        a.score
            .total_cmp(&b.score)
            .then_with(|| a.pack_id.cmp(&b.pack_id))
            .then_with(|| a.slug.cmp(&b.slug))
    });
}

fn build_related_fts_query(title: &str) -> String {
    let mut seen_terms = HashSet::new();
    let mut quoted = Vec::new();
    for tok in title.split(|c: char| !c.is_alphanumeric()) {
        if tok.chars().count() >= RELATED_MIN_KEYWORD_CHARS {
            let lower = tok.to_lowercase();
            if seen_terms.insert(lower) {
                quoted.push(format!("\"{tok}\""));
            }
        }
    }
    quoted.join(" OR ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergamon_core::config::Config;
    use pergamon_core::pack::types::{ContentFormat, DocumentInput, MediaTier, PackMetaInput};
    use pergamon_core::pack::writer::{PackWriter, SolidBlockConfig};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("pergamon_search_{name}_{pid}_{seq}"));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct TestDoc<'a> {
        slug: &'a str,
        title: &'a str,
        doc_type: DocType,
        body_text: &'a str,
        taxa: &'a [&'a str],
    }

    fn write_test_pack(path: &Path, pack_id: &str, pack_title: &str, docs: Vec<TestDoc<'_>>) {
        let meta = PackMetaInput {
            pack_id: pack_id.to_owned(),
            title: pack_title.to_owned(),
            description: "Search test pack".to_owned(),
            source_url: "https://example.org/search-test".to_owned(),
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
        for doc in docs {
            let body = format!("<p>{}</p>", doc.body_text).into_bytes();
            writer.add_document(DocumentInput {
                slug: doc.slug.to_owned(),
                parent_slug: None,
                doc_type: doc.doc_type,
                title: doc.title.to_owned(),
                subtitle: None,
                author: Some("Archivist".to_owned()),
                published_year: Some(2026),
                language: "en".to_owned(),
                summary: Some(format!("Summary for {}", doc.title)),
                content_format: ContentFormat::Html,
                body,
                plain_text: doc.body_text.to_owned(),
                toc_json: None,
                metadata_json: None,
                word_count: doc.body_text.split_whitespace().count() as u64,
                taxonomy: doc.taxa.iter().map(|s| (*s).to_owned()).collect(),
            });
        }
        writer.finish().expect("finish pack");
    }

    fn build_registry(dir: &Path) -> PackRegistry {
        let mut cfg = Config::default();
        cfg.storage.packs_dir = dir.to_path_buf();
        cfg.storage.sqlite_cache_kb = Some(512);
        cfg.storage.block_lru_mb = Some(1);
        cfg.storage.max_open_packs = Some(10);
        PackRegistry::new(&cfg).expect("create registry")
    }

    #[test]
    fn sanitize_fts_query_handles_punctuation_and_operators() {
        assert_eq!(sanitize_fts_query("C++"), "\"C\"");
        assert_eq!(sanitize_fts_query("foo:bar"), "\"foo\" \"bar\"");
        assert_eq!(sanitize_fts_query("\"unclosed"), "\"unclosed\"");
        assert_eq!(
            sanitize_fts_query("water purification"),
            "\"water\" \"purification\""
        );
        assert_eq!(sanitize_fts_query("OR"), "\"OR\"");
        assert_eq!(sanitize_fts_query("-"), "");
        assert_eq!(sanitize_fts_query(""), "");
        assert_eq!(sanitize_fts_query("   --- !!!   "), "");
    }

    #[test]
    fn federated_search_merges_and_filters_across_two_packs() {
        let guard = TempDirGuard::new("federated");
        write_test_pack(
            &guard.path.join("01-water.perg"),
            "pack-a",
            "Pack Alpha",
            vec![
                TestDoc {
                    slug: "solar-still",
                    title: "Solar Water Purification Still",
                    doc_type: DocType::Article,
                    body_text: "Emergency water purification using solar distillation.",
                    taxa: &["water/purification"],
                },
                TestDoc {
                    slug: "trauma-care",
                    title: "Field Trauma Manual",
                    doc_type: DocType::Manual,
                    body_text: "Clean water is needed for wound irrigation.",
                    taxa: &["medicine/trauma"],
                },
            ],
        );
        write_test_pack(
            &guard.path.join("02-field.perg"),
            "pack-b",
            "Pack Beta",
            vec![TestDoc {
                slug: "boiling-guide",
                title: "Boiling Water Guide",
                doc_type: DocType::Book,
                body_text: "Boiling water kills pathogens reliably.",
                taxa: &["water"],
            }],
        );

        let registry = build_registry(&guard.path);

        // Unfiltered multi-pack merge.
        let all = federated_search(
            &registry,
            &SearchParams {
                q: "water".to_owned(),
                ..Default::default()
            },
        );
        assert_eq!(all.len(), 3);
        let pack_ids: HashSet<&str> = all.iter().map(|h| h.pack_id.as_str()).collect();
        assert!(pack_ids.contains("pack-a"));
        assert!(pack_ids.contains("pack-b"));
        // Scores should be sorted ascending (most negative bm25 first).
        for win in all.windows(2) {
            assert!(win[0].score <= win[1].score);
        }

        // Filter by pack.
        let only_b = federated_search(
            &registry,
            &SearchParams {
                q: "water".to_owned(),
                pack: Some("pack-b".to_owned()),
                ..Default::default()
            },
        );
        assert_eq!(only_b.len(), 1);
        assert_eq!(only_b[0].pack_id, "pack-b");
        assert_eq!(only_b[0].pack_title, "Pack Beta");
        assert_eq!(only_b[0].slug, "boiling-guide");

        // Filter by doc_type.
        let only_manuals = federated_search(
            &registry,
            &SearchParams {
                q: "water".to_owned(),
                doc_type: Some(DocType::Manual),
                ..Default::default()
            },
        );
        assert_eq!(only_manuals.len(), 1);
        assert_eq!(only_manuals[0].slug, "trauma-care");

        // Filter by taxon (matches both exact "water" and prefix "water/purification").
        let water_taxon = federated_search(
            &registry,
            &SearchParams {
                q: "water".to_owned(),
                taxon: Some("water".to_owned()),
                ..Default::default()
            },
        );
        assert_eq!(water_taxon.len(), 2);
        let slugs: HashSet<&str> = water_taxon.iter().map(|h| h.slug.as_str()).collect();
        assert!(slugs.contains("solar-still"));
        assert!(slugs.contains("boiling-guide"));

        // Punctuation-heavy query should not error and empty query returns empty.
        let punct = federated_search(
            &registry,
            &SearchParams {
                q: "water:purification \"solar -".to_owned(),
                ..Default::default()
            },
        );
        assert_eq!(punct.len(), 1);
        assert_eq!(punct[0].slug, "solar-still");

        let unclosed = federated_search(
            &registry,
            &SearchParams {
                q: "\"unclosed".to_owned(),
                ..Default::default()
            },
        );
        assert!(unclosed.is_empty());

        let empty = federated_search(
            &registry,
            &SearchParams {
                q: "---".to_owned(),
                ..Default::default()
            },
        );
        assert!(empty.is_empty());
    }

    #[test]
    fn find_related_across_packs_surfaces_other_pack_and_excludes_self() {
        let guard = TempDirGuard::new("related");
        write_test_pack(
            &guard.path.join("01-a.perg"),
            "pack-a",
            "Pack Alpha",
            vec![
                TestDoc {
                    slug: "distillation",
                    title: "Solar Distillation Methods",
                    doc_type: DocType::Article,
                    body_text: "Solar distillation produces clean drinking water.",
                    taxa: &["water/purification"],
                },
                TestDoc {
                    slug: "solar-cooker",
                    title: "Solar Parabolic Cooker",
                    doc_type: DocType::Article,
                    body_text: "Solar energy for cooking.",
                    taxa: &["energy"],
                },
            ],
        );
        write_test_pack(
            &guard.path.join("02-b.perg"),
            "pack-b",
            "Pack Beta",
            vec![
                TestDoc {
                    slug: "filtration-guide",
                    title: "Biosand Filtration Methods",
                    doc_type: DocType::Article,
                    body_text: "Filtration methods for clean drinking water.",
                    taxa: &["water/filtration"],
                },
                TestDoc {
                    slug: "charcoal-filter",
                    title: "Activated Charcoal Filter",
                    doc_type: DocType::Article,
                    body_text: "Purifying liquids with carbon.",
                    taxa: &["water/purification"],
                },
            ],
        );

        let registry = build_registry(&guard.path);
        let pack_a = registry.get("pack-a").expect("pack-a mounted");
        let doc_a = pack_a
            .reader
            .get_document_by_slug("distillation")
            .expect("doc in pack-a");
        let taxa_a = pack_a
            .reader
            .list_document_taxa(doc_a.doc_id)
            .expect("taxa for doc_a");

        let related = find_related_across_packs(&registry, "pack-a", &doc_a, &taxa_a, 5);

        assert!(!related.is_empty());
        // Must never return the current document or anything from pack-a.
        assert!(related.iter().all(|h| h.pack_id != "pack-a"));
        assert!(
            related
                .iter()
                .all(|h| !(h.pack_id == "pack-a" && h.slug == "distillation"))
        );

        // Both the FTS title keyword match ("Methods" -> filtration-guide) and
        // the taxon fallback ("water/purification" -> charcoal-filter) from pack-b
        // should be surfaced without duplicates.
        let slugs: Vec<&str> = related.iter().map(|h| h.slug.as_str()).collect();
        assert!(slugs.contains(&"filtration-guide"));
        assert!(slugs.contains(&"charcoal-filter"));
        let unique: HashSet<(&str, &str)> = related
            .iter()
            .map(|h| (h.pack_id.as_str(), h.slug.as_str()))
            .collect();
        assert_eq!(unique.len(), related.len());
    }

    #[test]
    fn federated_search_with_local_merges_pack_wiki_and_upload_hits() {
        let guard = TempDirGuard::new("local_merge");
        let packs_dir = guard.path.join("packs");
        let uploads_dir = guard.path.join("uploads");
        std::fs::create_dir_all(&packs_dir).expect("create packs dir");

        write_test_pack(
            &packs_dir.join("01-water.perg"),
            "water-pack",
            "Water Reference Pack",
            vec![TestDoc {
                slug: "biosand-manual",
                title: "Biosand Filter Construction",
                doc_type: DocType::Article,
                body_text: "A biosand filter purifies rainwater using fine sand layers.",
                taxa: &["agriculture/water"],
            }],
        );

        let registry = build_registry(&packs_dir);
        let library = LibraryDb::open_in_memory().expect("open in-memory library");

        let wiki = library
            .create_wiki_article(
                "Village Rainwater Cistern Log",
                None,
                "Cleaned the village rainwater cistern and replaced the biosand intake screen.",
                "Ada",
                &["agriculture/water".to_owned()],
                "Initial log",
            )
            .expect("create wiki article");

        let upload = library
            .store_upload(
                &uploads_dir,
                "cistern_blueprint.md",
                Some("Rainwater Biosand Blueprint"),
                b"# Rainwater Biosand Blueprint\n\nGravity-fed biosand filter for rainwater storage.",
                &["shelter".to_owned()],
                "Ada",
                true,
            )
            .expect("store upload");

        // 1. Unfiltered unified search merges pack, local wiki, and uploaded file.
        let all = federated_search_with_local(
            &registry,
            &library,
            &SearchParams {
                q: "biosand".to_owned(),
                ..Default::default()
            },
        );
        assert_eq!(all.len(), 3);
        let hrefs: HashSet<&str> = all.iter().map(|h| h.href.as_str()).collect();
        assert!(hrefs.contains("/read/water-pack/biosand-manual"));
        assert!(hrefs.contains(format!("/wiki/{}", wiki.article.slug).as_str()));
        assert!(hrefs.contains(format!("/uploads/{}", upload.upload_id).as_str()));
        for win in all.windows(2) {
            assert!(win[0].score <= win[1].score);
        }

        // 2. Pack filter = "local" returns only wiki + upload.
        let local_only = federated_search_with_local(
            &registry,
            &library,
            &SearchParams {
                q: "biosand".to_owned(),
                pack: Some("local".to_owned()),
                ..Default::default()
            },
        );
        assert_eq!(local_only.len(), 2);
        assert!(local_only.iter().all(|h| h.pack_id != "water-pack"));

        // 3. Pack filter = "wiki" returns only wiki.
        let wiki_only = federated_search_with_local(
            &registry,
            &library,
            &SearchParams {
                q: "biosand".to_owned(),
                pack: Some("wiki".to_owned()),
                ..Default::default()
            },
        );
        assert_eq!(wiki_only.len(), 1);
        assert_eq!(wiki_only[0].href, format!("/wiki/{}", wiki.article.slug));

        // 4. Pack filter = "uploads" returns only uploads.
        let uploads_only = federated_search_with_local(
            &registry,
            &library,
            &SearchParams {
                q: "biosand".to_owned(),
                pack: Some("uploads".to_owned()),
                ..Default::default()
            },
        );
        assert_eq!(uploads_only.len(), 1);
        assert_eq!(
            uploads_only[0].href,
            format!("/uploads/{}", upload.upload_id)
        );

        // 5. Pack filter = specific .perg pack excludes local items.
        let pack_only = federated_search_with_local(
            &registry,
            &library,
            &SearchParams {
                q: "biosand".to_owned(),
                pack: Some("water-pack".to_owned()),
                ..Default::default()
            },
        );
        assert_eq!(pack_only.len(), 1);
        assert_eq!(pack_only[0].href, "/read/water-pack/biosand-manual");

        // 6. Taxon filter applies to both mounted packs and local items.
        let agri_only = federated_search_with_local(
            &registry,
            &library,
            &SearchParams {
                q: "biosand".to_owned(),
                taxon: Some("agriculture".to_owned()),
                ..Default::default()
            },
        );
        assert_eq!(agri_only.len(), 2);
        let agri_hrefs: HashSet<&str> = agri_only.iter().map(|h| h.href.as_str()).collect();
        assert!(agri_hrefs.contains("/read/water-pack/biosand-manual"));
        assert!(agri_hrefs.contains(format!("/wiki/{}", wiki.article.slug).as_str()));
    }

    #[test]
    fn video_hits_link_to_video_player_and_place_hits_link_to_reader() {
        let guard = TempDirGuard::new("video_place_hrefs");
        write_test_pack(
            &guard.path.join("01-media.perg"),
            "media-pack",
            "Media & Places",
            vec![
                TestDoc {
                    slug: "water-knot-video",
                    title: "Water Knot Video Guide",
                    doc_type: DocType::Video,
                    body_text: "Spoken transcript showing how to tie a water knot.",
                    taxa: &["engineering"],
                },
                TestDoc {
                    slug: "spring-valley",
                    title: "Spring Valley Water Source",
                    doc_type: DocType::Place,
                    body_text: "Fresh water spring located in Spring Valley.",
                    taxa: &["water"],
                },
            ],
        );

        let registry = build_registry(&guard.path);
        let hits = federated_search(
            &registry,
            &SearchParams {
                q: "water".to_owned(),
                ..Default::default()
            },
        );
        assert_eq!(hits.len(), 2);

        let video_hit = hits
            .iter()
            .find(|h| h.slug == "water-knot-video")
            .expect("video hit");
        assert_eq!(video_hit.href, "/video/media-pack/water-knot-video");

        let place_hit = hits
            .iter()
            .find(|h| h.slug == "spring-valley")
            .expect("place hit");
        assert_eq!(place_hit.href, "/read/media-pack/spring-valley");
    }
}

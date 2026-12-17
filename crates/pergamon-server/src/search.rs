//! Unified concurrent federated FTS5 search, SQL-level facet filtering,
//! cross-pack BM25 score normalization, and related document discovery.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use pergamon_core::library::LibraryDb;
use pergamon_core::library::wiki::LocalSearchHit;
use pergamon_core::pack::reader::{
    PackSearchFilter, sanitize_fts_query as core_sanitize_fts_query,
};
use pergamon_core::pack::types::{DocType, DocumentRecord, SearchHit};
use serde::Deserialize;

use crate::registry::{PackCatalogEntry, PackRegistry};

const DEFAULT_SEARCH_LIMIT: usize = 25;
const MAX_SEARCH_LIMIT: usize = 100;
const RELATED_MIN_KEYWORD_CHARS: usize = 4;

/// Query parameters for [`federated_search`] and [`federated_search_with_local`].
///
/// Preserves its exact 5-field public layout for compatibility with existing callers
/// such as `maps_routes.rs`. Use [`SearchFilterOptions`] for additional facets such as `lang`.
#[derive(Clone, Debug, Default)]
pub struct SearchParams {
    pub q: String,
    pub pack: Option<String>,
    pub taxon: Option<String>,
    pub doc_type: Option<DocType>,
    pub limit: usize,
}

/// Extended query parameters including the `lang` (Language) facet.
#[derive(Clone, Debug, Default)]
pub struct SearchFilterOptions {
    pub q: String,
    pub pack: Option<String>,
    pub taxon: Option<String>,
    pub doc_type: Option<DocType>,
    pub lang: Option<String>,
    pub limit: usize,
}

impl From<&SearchParams> for SearchFilterOptions {
    fn from(params: &SearchParams) -> Self {
        Self {
            q: params.q.clone(),
            pack: params.pack.clone(),
            taxon: params.taxon.clone(),
            doc_type: params.doc_type,
            lang: None,
            limit: params.limit,
        }
    }
}

impl SearchFilterOptions {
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

/// Normalizes a raw SQLite FTS5 `bm25()` score (more negative = stronger match) into a
/// bounded negative score in `(-1.0, 0.0]` combining saturation (`abs / (1 + abs)`) with
/// per-pack rank position so specialized 50-doc survival manuals are not buried beneath
/// million-doc encyclopedias whose IDF scale is larger.
#[must_use]
pub fn normalize_bm25_score(raw_bm25: f64, rank_in_pack: usize) -> f64 {
    let strength = if raw_bm25.is_finite() {
        (-raw_bm25).max(0.0)
    } else {
        0.0
    };
    let saturated = strength / (1.0 + strength);
    let rank_component = 1.0 / (1.0 + rank_in_pack as f64);
    -(0.7 * saturated + 0.3 * rank_component)
}

impl FederatedHit {
    fn from_catalog_hit(entry: &PackCatalogEntry, hit: SearchHit, rank_in_pack: usize) -> Self {
        let href = pack_doc_href(&entry.pack_id, &hit.slug, hit.doc_type);
        Self {
            pack_id: entry.pack_id.clone(),
            pack_title: entry.meta.title.clone(),
            doc_id: hit.doc_id,
            slug: hit.slug,
            title: hit.title,
            author: hit.author,
            doc_type: hit.doc_type,
            summary: hit.summary,
            score: normalize_bm25_score(hit.score, rank_in_pack),
            href,
        }
    }

    fn from_catalog_document(entry: &PackCatalogEntry, doc: DocumentRecord, score: f64) -> Self {
        let href = pack_doc_href(&entry.pack_id, &doc.slug, doc.doc_type);
        let summary = clean_summary_with_toc(&doc.title, doc.summary, doc.toc_json.as_deref());
        Self {
            pack_id: entry.pack_id.clone(),
            pack_title: entry.meta.title.clone(),
            doc_id: doc.doc_id,
            slug: doc.slug,
            title: doc.title,
            author: doc.author,
            doc_type: doc.doc_type,
            summary,
            score,
            href,
        }
    }

    fn from_local_hit(hit: LocalSearchHit, rank: usize) -> Self {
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
            score: normalize_bm25_score(hit.score, rank),
            href,
        }
    }
}

#[derive(Deserialize)]
struct TocHeadingTitle {
    title: String,
}

pub(crate) fn extract_toc_heading_titles(toc_json: Option<&str>) -> Vec<String> {
    let Some(raw) = toc_json else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<TocHeadingTitle>>(raw)
        .map(|entries| entries.into_iter().map(|entry| entry.title).collect())
        .unwrap_or_default()
}

fn is_excerpt_separator(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ':' | '-' | '—' | '–' | '·' | '|' | '.' | ',' | ';')
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let mut t_chars = text.char_indices();
    for p_ch in prefix.chars() {
        let (_, t_ch) = t_chars.next()?;
        if !t_ch.to_lowercase().eq(p_ch.to_lowercase()) {
            return None;
        }
    }
    let rest_start = t_chars.next().map_or(text.len(), |(idx, _)| idx);
    let rest = &text[rest_start..];
    if let Some(next_ch) = rest.chars().next() {
        if next_ch.is_alphanumeric() {
            return None;
        }
    }
    Some(rest)
}

/// Cleans a document excerpt for list cards (`/search`, `/topic/<slug>`) by collapsing
/// whitespace and iteratively stripping any repeated leading `title` or `toc_headings`
/// entries at word/punctuation boundaries.
#[must_use]
pub fn clean_list_excerpt(title: &str, summary: &str, toc_headings: &[&str]) -> String {
    let collapsed_summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed_summary.is_empty() {
        return String::new();
    }

    let clean_title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut clean_headings: Vec<String> = toc_headings
        .iter()
        .map(|h| h.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|h| !h.is_empty())
        .collect();
    clean_headings.sort_by_key(|h| std::cmp::Reverse(h.len()));

    let mut current = collapsed_summary.as_str();
    loop {
        let mut stripped = false;

        if !clean_title.is_empty() {
            if let Some(rest) = strip_prefix_ignore_case(current, &clean_title) {
                current = rest.trim_start_matches(is_excerpt_separator);
                stripped = true;
            }
        }

        if !stripped {
            for heading in &clean_headings {
                if let Some(rest) = strip_prefix_ignore_case(current, heading) {
                    current = rest.trim_start_matches(is_excerpt_separator);
                    stripped = true;
                    break;
                }
            }
        }

        if !stripped || current.is_empty() {
            break;
        }
    }

    current.to_owned()
}

fn clean_summary_with_toc(
    title: &str,
    summary: Option<String>,
    toc_json: Option<&str>,
) -> Option<String> {
    let raw = summary?;
    let headings = extract_toc_heading_titles(toc_json);
    let heading_refs: Vec<&str> = headings.iter().map(String::as_str).collect();
    let cleaned = clean_list_excerpt(title, &raw, &heading_refs);
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Sanitizes raw user input into a valid SQLite FTS5 query string.
///
/// Extracts alphanumeric tokens (capped at 64), wraps each in double quotes (`"token"`),
/// and joins them with spaces (implicit FTS5 `AND`). Returns an empty string if no
/// alphanumeric tokens are present.
#[must_use]
pub fn sanitize_fts_query(raw: &str) -> String {
    core_sanitize_fts_query(raw).unwrap_or_default()
}

/// Runs a unified concurrent FTS5 search across all cataloged packs in `registry`.
#[must_use]
pub fn federated_search(registry: &PackRegistry, params: &SearchParams) -> Vec<FederatedHit> {
    let opts = SearchFilterOptions::from(params);
    federated_search_filtered(registry, &opts)
}

/// Runs a unified concurrent FTS5 search across all cataloged packs in `registry`
/// with full SQL-level `pack`, `taxon`, `doc_type`, and `lang` facet filtering.
#[must_use]
pub fn federated_search_filtered(
    registry: &PackRegistry,
    params: &SearchFilterOptions,
) -> Vec<FederatedHit> {
    let fts_query = sanitize_fts_query(&params.q);
    if fts_query.is_empty() {
        return Vec::new();
    }

    let effective_limit = params.effective_limit();
    let mut all_hits = search_catalog_packs(registry, &fts_query, params, effective_limit);

    apply_query_relevance_boost(&params.q, &mut all_hits);
    sort_hits_by_score(&mut all_hits);
    all_hits.truncate(effective_limit);
    all_hits
}

/// Runs a unified concurrent FTS5 search across cataloged `.perg` packs in `registry` AND
/// local user-authored content (`fts_local`: Field Notes / Local Wiki and Local Uploads).
#[must_use]
pub fn federated_search_with_local(
    registry: &PackRegistry,
    library: &LibraryDb,
    params: &SearchParams,
) -> Vec<FederatedHit> {
    let opts = SearchFilterOptions::from(params);
    federated_search_with_local_filtered(registry, library, &opts)
}

/// Runs a unified concurrent FTS5 search across cataloged `.perg` packs AND local content
/// with `pack`, `taxon`, `doc_type`, and `lang` facet filtering and normalized BM25 ranking.
#[must_use]
pub fn federated_search_with_local_filtered(
    registry: &PackRegistry,
    library: &LibraryDb,
    params: &SearchFilterOptions,
) -> Vec<FederatedHit> {
    let fts_query = sanitize_fts_query(&params.q);
    if fts_query.is_empty() {
        return Vec::new();
    }

    let effective_limit = params.effective_limit();
    let mut all_hits = search_catalog_packs(registry, &fts_query, params, effective_limit);

    let local_kind_filter: Option<Option<&str>> = match params.pack.as_deref() {
        None | Some("local") => Some(None),
        Some("wiki") => Some(Some("wiki")),
        Some("uploads") | Some("upload") => Some(Some("upload")),
        Some(_) => None,
    };

    let lang_allows_local = params
        .lang
        .as_deref()
        .is_none_or(|l| l.trim().is_empty() || l.trim().eq_ignore_ascii_case("en"));

    if let Some(kind_filter) = local_kind_filter
        && params.doc_type.is_none_or(|dt| dt == DocType::Article)
        && lang_allows_local
    {
        let local_fetch_limit = if params.taxon.is_some() {
            effective_limit.saturating_mul(4).max(MAX_SEARCH_LIMIT)
        } else {
            effective_limit
        };
        match library.search_local_fts(&fts_query, kind_filter, local_fetch_limit) {
            Ok(local_hits) => {
                let mut rank = 0usize;
                for hit in local_hits {
                    if let Some(ref taxon_filter) = params.taxon
                        && !local_hit_matches_taxon(library, &hit, taxon_filter)
                    {
                        continue;
                    }
                    all_hits.push(FederatedHit::from_local_hit(hit, rank));
                    rank += 1;
                    if rank >= effective_limit {
                        break;
                    }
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

    apply_query_relevance_boost(&params.q, &mut all_hits);
    sort_hits_by_score(&mut all_hits);
    all_hits.truncate(effective_limit);
    all_hits
}

fn search_catalog_packs(
    registry: &PackRegistry,
    fts_query: &str,
    params: &SearchFilterOptions,
    per_pack_limit: usize,
) -> Vec<FederatedHit> {
    let entries: Vec<PackCatalogEntry> = registry
        .list_catalog()
        .into_iter()
        .filter(|entry| {
            if let Some(ref pack_filter) = params.pack
                && &entry.pack_id != pack_filter
            {
                return false;
            }
            true
        })
        .collect();

    if entries.is_empty() {
        return Vec::new();
    }

    let filter = PackSearchFilter {
        taxon: params.taxon.as_deref(),
        doc_type: params.doc_type,
        language: params.lang.as_deref(),
    };

    if entries.len() == 1 {
        return search_single_catalog_entry(
            registry,
            &entries[0],
            fts_query,
            filter,
            per_pack_limit,
        );
    }

    let worker_count = registry
        .search_worker_threads()
        .clamp(1, 4)
        .min(registry.max_open_packs().max(1))
        .min(entries.len());

    if worker_count <= 1 {
        let mut all = Vec::new();
        for entry in &entries {
            all.extend(search_single_catalog_entry(
                registry,
                entry,
                fts_query,
                filter,
                per_pack_limit,
            ));
        }
        return all;
    }

    let next_idx = AtomicUsize::new(0);
    let mut merged = Vec::new();

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let entries_ref = &entries;
            let next_ref = &next_idx;
            handles.push(scope.spawn(move || {
                let mut local_hits = Vec::new();
                loop {
                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                    let Some(entry) = entries_ref.get(idx) else {
                        break;
                    };
                    local_hits.extend(search_single_catalog_entry(
                        registry,
                        entry,
                        fts_query,
                        filter,
                        per_pack_limit,
                    ));
                }
                local_hits
            }));
        }

        for handle in handles {
            if let Ok(worker_hits) = handle.join() {
                merged.extend(worker_hits);
            }
        }
    });

    merged
}

fn search_single_catalog_entry(
    registry: &PackRegistry,
    entry: &PackCatalogEntry,
    fts_query: &str,
    filter: PackSearchFilter<'_>,
    per_pack_limit: usize,
) -> Vec<FederatedHit> {
    let Some(reader) = registry.get_reader(&entry.pack_id) else {
        return Vec::new();
    };

    let pack_hits = match reader.search_fts_filtered(fts_query, filter, per_pack_limit) {
        Ok(hits) => hits,
        Err(err) => {
            tracing::warn!(
                pack_id = %entry.pack_id,
                error = %err,
                "filtered FTS5 search failed for pack; skipping"
            );
            return Vec::new();
        }
    };

    pack_hits
        .into_iter()
        .enumerate()
        .map(|(rank, hit)| {
            let mut fed = FederatedHit::from_catalog_hit(entry, hit, rank);
            if fed.summary.is_some() {
                let toc_json = reader
                    .get_document_by_slug(&fed.slug)
                    .ok()
                    .and_then(|doc| doc.toc_json);
                fed.summary = clean_summary_with_toc(&fed.title, fed.summary, toc_json.as_deref());
            }
            fed
        })
        .collect()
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

/// Discovers related documents in *other* cataloged packs for `doc` in `current_pack_id`.
///
/// Searches other packs using OR-joined quoted significant title keywords (`>= 4` chars)
/// via FTS5, and falls back to `list_documents_by_taxon` across shared `taxa` if FTS5
/// yields fewer than `limit` hits. Uses `list_catalog` + `get_reader` so handles remain
/// bounded by `max_open_packs`.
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

    let all_other: Vec<PackCatalogEntry> = registry
        .list_catalog()
        .into_iter()
        .filter(|e| e.pack_id != current_pack_id)
        .collect();

    if all_other.is_empty() {
        return Vec::new();
    }

    // Cap sibling shards of the same multi-volume family (e.g. `wikipedia-en-01..20`) so
    // opening a single article never fans out into 19 sequential multi-GB FTS5 scans.
    let current_family = pack_shard_family(current_pack_id);
    let mut other_entries: Vec<PackCatalogEntry> = Vec::with_capacity(all_other.len().min(8));
    let mut sibling_entries: Vec<PackCatalogEntry> = Vec::new();
    let mut family_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for entry in all_other {
        let fam = pack_shard_family(&entry.pack_id);
        let cnt = family_counts.entry(fam.clone()).or_insert(0);
        if fam == current_family {
            if sibling_entries.len() < 2 {
                sibling_entries.push(entry);
            }
        } else if *cnt < 2 {
            *cnt += 1;
            other_entries.push(entry);
        }
    }
    // Always check distinct packs first, then up to 2 sibling shards (at most 6 total).
    other_entries.extend(sibling_entries);
    other_entries.truncate(6);

    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut hits: Vec<FederatedHit> = Vec::new();

    let fts_query = build_related_fts_query(&doc.title);
    let title_fts_query = if fts_query.is_empty() {
        String::new()
    } else {
        format!("title : ({fts_query})")
    };
    if !fts_query.is_empty() {
        let per_pack: Vec<Vec<FederatedHit>> = std::thread::scope(|s| {
            let handles: Vec<_> = other_entries
                .iter()
                .map(|entry| {
                    let fts_q = if entry.meta.document_count >= 50_000 {
                        title_fts_query.as_str()
                    } else {
                        fts_query.as_str()
                    };
                    s.spawn(move || {
                        let Some(reader) = registry.get_reader(&entry.pack_id) else {
                            return Vec::new();
                        };
                        let pack_hits = match reader.search_fts(fts_q, limit) {
                            Ok(h) => h,
                            Err(err) => {
                                tracing::warn!(
                                    pack_id = %entry.pack_id,
                                    error = %err,
                                    "cross-pack related FTS5 search failed; skipping"
                                );
                                return Vec::new();
                            }
                        };
                        pack_hits
                            .into_iter()
                            .enumerate()
                            .filter(|(_, hit)| !(entry.pack_id == current_pack_id && hit.slug == doc.slug))
                            .map(|(rank, hit)| FederatedHit::from_catalog_hit(entry, hit, rank))
                            .collect()
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().ok())
                .collect()
        });

        for batch in per_pack {
            for fed in batch {
                if seen.insert((fed.pack_id.clone(), fed.slug.clone())) {
                    hits.push(fed);
                }
            }
        }
        sort_hits_by_score(&mut hits);
    }

    if hits.len() < limit && !taxa.is_empty() {
        'taxon_loop: for taxon in taxa {
            for entry in &other_entries {
                let Some(reader) = registry.get_reader(&entry.pack_id) else {
                    continue;
                };
                let related_docs = match reader.list_documents_by_taxon(taxon, limit, 0) {
                    Ok(docs) => docs,
                    Err(err) => {
                        tracing::warn!(
                            pack_id = %entry.pack_id,
                            taxon = %taxon,
                            error = %err,
                            "cross-pack taxon fallback failed; skipping"
                        );
                        continue;
                    }
                };

                for related_doc in related_docs {
                    if entry.pack_id == current_pack_id && related_doc.slug == doc.slug {
                        continue;
                    }
                    if seen.insert((entry.pack_id.clone(), related_doc.slug.clone())) {
                        hits.push(FederatedHit::from_catalog_document(entry, related_doc, 0.0));
                        if hits.len() >= limit {
                            break 'taxon_loop;
                        }
                    }
                }
            }
        }
    }

    hits.truncate(limit);
    // Clean summaries only for the final truncated hits (at most `limit`).
    for fed in &mut hits {
        if fed.summary.is_some()
            && let Some(reader) = registry.get_reader(&fed.pack_id)
        {
            let toc_json = reader
                .get_document_by_slug(&fed.slug)
                .ok()
                .and_then(|d| d.toc_json);
            fed.summary = clean_summary_with_toc(&fed.title, fed.summary.take(), toc_json.as_deref());
        }
    }
    hits
}

/// Strips a trailing `-NN` shard suffix (e.g. `wikipedia-en-07` -> `wikipedia-en`)
/// so multi-volume shard packs can be grouped as one family.
fn pack_shard_family(pack_id: &str) -> String {
    if let Some((prefix, suffix)) = pack_id.rsplit_once('-')
        && !prefix.is_empty()
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
    {
        return prefix.to_owned();
    }
    pack_id.to_owned()
}

fn taxon_matches(doc_taxa: &[String], filter_taxon: &str) -> bool {
    let prefix = format!("{filter_taxon}/");
    doc_taxa
        .iter()
        .any(|t| t == filter_taxon || t.starts_with(&prefix))
}

fn normalize_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn contains_token_phrase(haystack: &[String], needle: &[String]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|win| win == needle)
}

/// Computes an additive negative relevance boost when query terms/phrases appear directly
/// in a hit's `title`, `author`, or `summary` so exact title matches (e.g. `"Moby-Dick"`
/// for `"moby dick"`) decisively outrank incidental body-only mentions across packs.
#[must_use]
pub fn query_relevance_boost(
    raw_query: &str,
    title: &str,
    author: Option<&str>,
    summary: Option<&str>,
) -> f64 {
    let query_tokens = normalize_tokens(raw_query);
    if query_tokens.is_empty() {
        return 0.0;
    }

    let title_tokens = normalize_tokens(title);
    let author_tokens = author.map(normalize_tokens).unwrap_or_default();
    let summary_tokens = summary.map(normalize_tokens).unwrap_or_default();

    let title_set: HashSet<&str> = title_tokens.iter().map(String::as_str).collect();
    let author_set: HashSet<&str> = author_tokens.iter().map(String::as_str).collect();

    let mut boost = 0.0_f64;

    if title_tokens == query_tokens {
        boost -= 4.0;
    } else if contains_token_phrase(&title_tokens, &query_tokens) {
        boost -= 3.0;
    } else {
        let matched_in_title = query_tokens
            .iter()
            .filter(|tok| title_set.contains(tok.as_str()))
            .count();
        if matched_in_title == query_tokens.len() {
            boost -= 2.2;
        } else {
            let matched_in_title_or_author = query_tokens
                .iter()
                .filter(|tok| {
                    title_set.contains(tok.as_str()) || author_set.contains(tok.as_str())
                })
                .count();
            if matched_in_title_or_author == query_tokens.len() && !author_tokens.is_empty() {
                boost -= 1.6;
            } else if matched_in_title > 0 {
                boost -= 0.6 * (matched_in_title as f64 / query_tokens.len() as f64);
            }
        }
    }

    if !author_tokens.is_empty()
        && (contains_token_phrase(&author_tokens, &query_tokens)
            || query_tokens
                .iter()
                .all(|tok| author_set.contains(tok.as_str())))
    {
        boost -= 1.4;
    }

    if contains_token_phrase(&summary_tokens, &query_tokens) {
        boost -= 0.8;
    }

    boost
}

fn apply_query_relevance_boost(raw_query: &str, hits: &mut [FederatedHit]) {
    for hit in hits {
        hit.score += query_relevance_boost(
            raw_query,
            &hit.title,
            hit.author.as_deref(),
            hit.summary.as_deref(),
        );
    }
}

fn sort_hits_by_score(hits: &mut [FederatedHit]) {
    hits.sort_by(|a, b| {
        a.score
            .total_cmp(&b.score)
            .then_with(|| a.pack_id.cmp(&b.pack_id))
            .then_with(|| a.slug.cmp(&b.slug))
    });
}

fn is_related_stop_word(lower: &str) -> bool {
    matches!(
        lower,
        "about"
            | "after"
            | "also"
            | "another"
            | "around"
            | "because"
            | "before"
            | "being"
            | "between"
            | "both"
            | "cannot"
            | "could"
            | "does"
            | "doing"
            | "done"
            | "each"
            | "from"
            | "have"
            | "having"
            | "here"
            | "into"
            | "just"
            | "like"
            | "make"
            | "making"
            | "many"
            | "more"
            | "most"
            | "much"
            | "need"
            | "only"
            | "other"
            | "over"
            | "possible"
            | "same"
            | "should"
            | "some"
            | "such"
            | "than"
            | "that"
            | "their"
            | "them"
            | "then"
            | "there"
            | "these"
            | "they"
            | "this"
            | "those"
            | "through"
            | "under"
            | "used"
            | "using"
            | "very"
            | "want"
            | "were"
            | "what"
            | "when"
            | "where"
            | "which"
            | "while"
            | "will"
            | "with"
            | "without"
            | "work"
            | "working"
            | "works"
            | "would"
            | "your"
    )
}

fn build_related_fts_query(title: &str) -> String {
    let mut seen_terms = HashSet::new();
    let mut candidates: Vec<&str> = Vec::new();
    for tok in title.split(|c: char| !c.is_alphanumeric()) {
        if tok.chars().count() >= RELATED_MIN_KEYWORD_CHARS {
            let lower = tok.to_lowercase();
            if !is_related_stop_word(&lower) && seen_terms.insert(lower) {
                candidates.push(tok);
            }
        }
    }
    if candidates.is_empty() {
        return String::new();
    }
    // Prefer the 4 most specific (longest) title keywords so related queries stay fast and focused.
    candidates.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()));
    candidates.truncate(4);
    let quoted: Vec<String> = candidates.into_iter().map(|t| format!("\"{t}\"")).collect();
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

    fn write_test_pack_with_lang(
        path: &Path,
        pack_id: &str,
        pack_title: &str,
        language: &str,
        docs: Vec<TestDoc<'_>>,
    ) {
        let meta = PackMetaInput {
            pack_id: pack_id.to_owned(),
            title: pack_title.to_owned(),
            description: "Search test pack".to_owned(),
            source_url: "https://example.org/search-test".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: language.to_owned(),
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
                language: language.to_owned(),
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

    fn write_test_pack(path: &Path, pack_id: &str, pack_title: &str, docs: Vec<TestDoc<'_>>) {
        write_test_pack_with_lang(path, pack_id, pack_title, "en", docs);
    }

    fn build_registry_with_cap(dir: &Path, max_open_packs: usize) -> PackRegistry {
        let mut cfg = Config::default();
        cfg.storage.packs_dir = dir.to_path_buf();
        cfg.storage.sqlite_cache_kb = Some(512);
        cfg.storage.block_lru_mb = Some(1);
        cfg.storage.max_open_packs = Some(max_open_packs);
        PackRegistry::new(&cfg).expect("create registry")
    }

    fn build_registry(dir: &Path) -> PackRegistry {
        build_registry_with_cap(dir, 10)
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
    fn normalize_bm25_score_prevents_large_pack_idf_monopoly() {
        // Specialized small manual #1 hit (raw bm25 = -1.8, rank = 0)
        // vs massive encyclopedia #5 hit (raw bm25 = -8.0, rank = 4)
        let small_top = normalize_bm25_score(-1.8, 0);
        let big_fifth = normalize_bm25_score(-8.0, 4);
        assert!(
            small_top < big_fifth,
            "top hit from specialized pack ({small_top}) should outrank weak 5th hit ({big_fifth})"
        );
        // Strictly monotonic within a pack
        assert!(normalize_bm25_score(-10.0, 0) < normalize_bm25_score(-5.0, 1));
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
    fn language_facet_and_concurrent_search_beyond_max_open_packs() {
        let guard = TempDirGuard::new("lang_and_lru");
        for idx in 1..=6 {
            let lang = if idx % 2 == 0 { "es" } else { "en" };
            write_test_pack_with_lang(
                &guard.path.join(format!("{idx:02}.perg")),
                &format!("pack-{idx}"),
                &format!("Pack {idx}"),
                lang,
                vec![TestDoc {
                    slug: &format!("solar-{idx}"),
                    title: &format!("Solar Distillation {idx}"),
                    doc_type: DocType::Manual,
                    body_text: "Solar distillation produces safe potable water.",
                    taxa: &["agriculture/water"],
                }],
            );
        }

        // Only 2 live SQLite handles allowed, yet all 6 packs must be searchable!
        let registry = build_registry_with_cap(&guard.path, 2);
        let all = federated_search_filtered(
            &registry,
            &SearchFilterOptions {
                q: "distillation".to_owned(),
                ..Default::default()
            },
        );
        assert_eq!(all.len(), 6);
        assert!(registry.open_handle_count() <= 2);

        let spanish_only = federated_search_filtered(
            &registry,
            &SearchFilterOptions {
                q: "distillation".to_owned(),
                lang: Some("es".to_owned()),
                ..Default::default()
            },
        );
        assert_eq!(spanish_only.len(), 3);
        assert!(
            spanish_only
                .iter()
                .all(|h| matches!(h.pack_id.as_str(), "pack-2" | "pack-4" | "pack-6"))
        );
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
        assert!(related.iter().all(|h| h.pack_id != "pack-a"));
        assert!(
            related
                .iter()
                .all(|h| !(h.pack_id == "pack-a" && h.slug == "distillation"))
        );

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

    #[test]
    fn clean_list_excerpt_strips_title_toc_headings_and_separators() {
        assert_eq!(
            clean_list_excerpt(
                "Water Filtration Basics",
                "Water Filtration Basics Overview Clean water is essential.",
                &["Overview", "Boiling"],
            ),
            "Clean water is essential."
        );

        assert_eq!(
            clean_list_excerpt(
                "First Aid",
                "  FIRST   AID  —  Overview:  Apply pressure to the wound.  ",
                &["Overview"],
            ),
            "Apply pressure to the wound."
        );

        assert_eq!(
            clean_list_excerpt(
                "Solar Still",
                "Solar Still · Introduction | Dig a pit in moist soil.",
                &["Introduction"],
            ),
            "Dig a pit in moist soil."
        );

        // Boundary safety: must not corrupt prose starting with title as a substring prefix.
        assert_eq!(
            clean_list_excerpt("Water", "Watering plants requires clean runoff.", &[]),
            "Watering plants requires clean runoff."
        );

        // Title-only / heading-only summaries collapse to empty string.
        assert_eq!(
            clean_list_excerpt("Water Filtration", "Water Filtration.", &[]),
            ""
        );
        assert_eq!(
            clean_list_excerpt(
                "Water Filtration",
                "Water Filtration - Overview",
                &["Overview"],
            ),
            ""
        );
    }
}

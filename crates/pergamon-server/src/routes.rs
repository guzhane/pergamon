//! Axum HTTP router, HTML handlers, base64 field-sheet export, hardened asset serving,
//! captive-portal probes, and admin token authentication.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path as FsPath, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use askama::Template;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;

use pergamon_core::config::Config;
use pergamon_core::error::PergamonError;
use pergamon_core::library::LibraryDb;
use pergamon_core::library::annotations::{Annotation, apply_inline_highlights};
use pergamon_core::library::bookmarks::JumpBackInItem;
use pergamon_core::library::wiki::LocalSearchHit;
use pergamon_core::models::{DetectedModel, scan_models_dir, verify_model_blake3};
use pergamon_core::pack::reader::{PackReader, TopicQueryOptions, TopicSort};
use pergamon_core::pack::types::{DocType, DocumentRecord};
use pergamon_core::taxonomy::{CIVILIZATION_PILLARS, find_pillar, taxon_keywords};

use crate::book_pager;
use crate::place_view;
use crate::qa_thread;
use crate::tech_doc;
use crate::wiki_article;
use crate::keeper::client::KeeperClient;
use crate::registry::{MountedPack, PackCatalogEntry, PackRegistry};
use crate::search::{self, FederatedHit, SearchFilterOptions};
use crate::security::{HeavyIoGate, SANDBOX_ASSET_CSP, SecurityState, security_middleware};
use crate::theme::{ARCHIVAL_CSS, LOGO_SVG, MANROPE_700_WOFF2, Theme};
use crate::{bookmarks_routes, notes_routes, profiles_routes, upload_routes, wiki_routes};

const TOPIC_PAGE_SIZE: usize = 25;
const MAX_TOPIC_PAGE: usize = 200;
const RELATED_LIMIT: usize = 6;
const JUMP_BACK_IN_LIMIT: usize = 6;
const MAX_FIELD_SHEET_INLINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_GGUF_VERIFY_CACHE_ENTRIES: usize = 64;

type GgufVerifyCacheKey = (PathBuf, String, u64, Option<SystemTime>);
type GgufVerifyCacheMap = HashMap<GgufVerifyCacheKey, String>;

static GGUF_VERIFY_CACHE: OnceLock<Mutex<GgufVerifyCacheMap>> = OnceLock::new();

fn gguf_verify_cache() -> &'static Mutex<GgufVerifyCacheMap> {
    GGUF_VERIFY_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Shared application state injected into every Axum handler.
///
/// Preserves its exact 4 public fields for compatibility with all callers and `maps_routes.rs`.
pub struct AppState {
    pub config: Config,
    pub registry: PackRegistry,
    pub library: Arc<LibraryDb>,
    pub keeper: Arc<KeeperClient>,
}

/// Builds the complete Pergamon HTTP router with global security middleware, CSRF protection,
/// optional `[server] admin_token` gating, and 1-permit heavy-I/O serialization.
pub fn build_router(state: Arc<AppState>) -> Router {
    let security = Arc::new(SecurityState::new(state.config.server.admin_token.clone()));
    let heavy_io_gate = HeavyIoGate::new();

    Router::new()
        .route("/", get(home_handler))
        .route("/search", get(search_handler))
        .route("/topic/{*slug}", get(topic_handler))
        .route("/read/{pack_id}/{*slug}", get(read_handler))
        .route("/asset/{pack_id}/{*path}", get(asset_handler))
        .route("/export/{pack_id}/{slug}", get(export_handler))
        .route("/static/archival.css", get(archival_css_handler))
        .route("/static/reader.js", get(reader_js_handler))
        .route("/static/logo.svg", get(logo_svg_handler))
        .route(
            "/static/fonts/manrope-700-latin.woff2",
            get(manrope_font_handler),
        )
        .route("/theme", get(theme_handler))
        .route("/admin", get(admin_handler))
        .route("/admin/login", post(admin_login_handler))
        .route("/admin/logout", post(admin_logout_handler))
        .route("/admin/rescan", post(admin_rescan_handler))
        .route("/admin/models/verify", post(admin_models_verify_handler))
        .route("/health", get(health_handler))
        // Captive-portal detection probes (iOS, Android, macOS, Windows, Firefox)
        .route("/generate_204", get(captive_probe_204_handler))
        .route("/gen_204", get(captive_probe_204_handler))
        .route("/hotspot-detect.html", get(captive_probe_html_handler))
        .route(
            "/library/test/success.html",
            get(captive_probe_html_handler),
        )
        .route("/connecttest.txt", get(captive_probe_html_handler))
        .route("/ncsi.txt", get(captive_probe_html_handler))
        .route("/canonical.html", get(captive_probe_html_handler))
        .merge(profiles_routes::router())
        .merge(bookmarks_routes::router())
        .merge(notes_routes::router())
        .merge(wiki_routes::router())
        .merge(upload_routes::router())
        .merge(crate::sync_routes::router())
        .merge(crate::media_routes::router())
        .merge(crate::maps_routes::router())
        .merge(crate::keeper::routes::router())
        .with_state(state)
        .layer(middleware::from_fn(security_middleware))
        .layer(Extension(heavy_io_gate))
        .layer(Extension(security))
}

#[derive(Template)]
#[template(path = "home.html")]
struct HomeTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    total_documents: u64,
    pack_count: usize,
    emergency_links: Vec<EmergencyLinkView>,
    jump_back_in: Vec<JumpBackInView>,
    pillars: Vec<PillarView>,
}

struct JumpBackInView {
    pack_id: String,
    title: String,
    href: String,
    status_label: String,
    list_name: Option<String>,
}

impl JumpBackInView {
    fn from_item(item: JumpBackInItem, registry: &PackRegistry) -> Self {
        let target_slug = item.chapter_slug.as_deref().unwrap_or(&item.slug);
        let href = if item.video_secs.unwrap_or(0) > 0 {
            format!(
                "/video/{}/{}?t={}",
                item.pack_id,
                target_slug,
                item.video_secs.unwrap_or(0)
            )
        } else {
            bookmarks_routes::resolve_doc_href(registry, &item.pack_id, target_slug)
        };
        let status_label = match (item.scroll_percent, item.video_secs) {
            (Some(pct), _) if pct > 0 => format!("{pct}% read"),
            (_, Some(secs)) if secs > 0 => format!("Resume {}", format_duration_secs(secs)),
            (Some(_), _) => "Recently read".to_owned(),
            (None, _) => String::new(),
        };
        Self {
            pack_id: item.pack_id,
            title: item.title,
            href,
            status_label,
            list_name: item.list_name,
        }
    }
}

struct EmergencyLinkView {
    label: String,
    href: String,
}

struct PillarView {
    slug: &'static str,
    title: &'static str,
    description: &'static str,
    doc_count: u64,
}

#[derive(Template)]
#[template(path = "search.html")]
struct SearchTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    query: String,
    selected_pack: String,
    selected_taxon: String,
    selected_type: String,
    selected_lang: String,
    packs: Vec<PackOptionView>,
    topics: Vec<TopicOptionView>,
    languages: Vec<String>,
    hits: Vec<DocCardView>,
}

struct PackOptionView {
    pack_id: String,
    title: String,
}

struct TopicOptionView {
    slug: String,
    title: String,
}

struct DocCardView {
    pack_id: String,
    pack_title: String,
    slug: String,
    href: String,
    title: String,
    author: String,
    author_href: String,
    doc_type: String,
    summary: String,
    language: String,
    published_year: Option<i64>,
    word_count: u64,
    word_count_label: String,
    is_qa: bool,
    qa_score: i64,
    qa_answer_count: usize,
    qa_has_accepted: bool,
    qa_tags: Vec<String>,
    is_place: bool,
    place_population: u64,
    place_badge: String,
}

fn format_word_count(wc: u64) -> String {
    if wc == 0 {
        String::new()
    } else if wc >= 1_000_000 {
        format!("{:.1}M words", wc as f64 / 1_000_000.0)
    } else if wc >= 1_000 {
        format!("{}k words", (wc + 500) / 1_000)
    } else {
        format!("{wc} words")
    }
}

fn format_count_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn unescape_html_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    raw.replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

impl From<FederatedHit> for DocCardView {
    fn from(hit: FederatedHit) -> Self {
        let title = unescape_html_entities(&hit.title);
        let author = hit
            .author
            .as_deref()
            .map(unescape_html_entities)
            .unwrap_or_default();
        let raw_summary = hit
            .summary
            .as_deref()
            .map(unescape_html_entities)
            .unwrap_or_default();
        let summary = search::clean_list_excerpt(&title, &raw_summary, &[]);
        Self {
            pack_id: hit.pack_id,
            pack_title: hit.pack_title,
            slug: hit.slug,
            href: hit.href,
            title,
            author,
            author_href: String::new(),
            doc_type: hit.doc_type.to_string(),
            summary,
            language: String::new(),
            published_year: None,
            word_count: 0,
            word_count_label: String::new(),
            is_qa: hit.doc_type == DocType::Qa,
            qa_score: 0,
            qa_answer_count: 0,
            qa_has_accepted: false,
            qa_tags: Vec::new(),
            is_place: hit.doc_type == DocType::Place,
            place_population: 0,
            place_badge: String::new(),
        }
    }
}

impl DocCardView {
    fn from_catalog_record(entry: &PackCatalogEntry, doc: DocumentRecord) -> Self {
        let href = if doc.doc_type == DocType::Video {
            format!("/video/{}/{}", entry.pack_id, doc.slug)
        } else {
            format!("/read/{}/{}", entry.pack_id, doc.slug)
        };
        let title = unescape_html_entities(&doc.title);
        let mut author = doc
            .author
            .as_deref()
            .map(unescape_html_entities)
            .unwrap_or_default();
        let is_qa = doc.doc_type == DocType::Qa;
        let (qa_score, qa_answer_count, qa_has_accepted, qa_tags) = if is_qa {
            if qa_thread::is_synthetic_se_author(&author) {
                author.clear();
            }
            if let Some(meta) = qa_thread::parse_qa_metadata(doc.metadata_json.as_deref()) {
                let mut tags = meta.tags;
                tags.truncate(4);
                (meta.score, meta.answer_count, meta.has_accepted_answer, tags)
            } else {
                (0, 0, false, Vec::new())
            }
        } else {
            (0, 0, false, Vec::new())
        };
        let is_place = doc.doc_type == DocType::Place;
        let (place_population, place_badge) = if is_place {
            if let Some(pm) = place_view::parse_place_metadata(doc.metadata_json.as_deref()) {
                let mut parts = Vec::new();
                if !pm.country.is_empty() {
                    parts.push(pm.country.clone());
                }
                if let Some(pop) = pm.population
                    && pop > 0
                {
                    parts.push(format!("Pop. {}", place_view::format_population_compact(pop)));
                }
                if let Some(elev) = pm.elevation_m {
                    parts.push(format!("{elev} m"));
                }
                (pm.population.unwrap_or(0), parts.join(" · "))
            } else {
                (0, String::new())
            }
        } else {
            (0, String::new())
        };
        let toc_headings = search::extract_toc_heading_titles(doc.toc_json.as_deref());
        let heading_refs: Vec<&str> = toc_headings.iter().map(String::as_str).collect();
        let raw_summary = doc
            .summary
            .as_deref()
            .map(unescape_html_entities)
            .unwrap_or_default();
        let summary = search::clean_list_excerpt(&title, &raw_summary, &heading_refs);
        let language = doc.language.trim().to_ascii_uppercase();
        let word_count = doc.word_count;
        let word_count_label = format_word_count(word_count);
        Self {
            pack_id: entry.pack_id.clone(),
            pack_title: entry.meta.title.clone(),
            slug: doc.slug,
            href,
            title,
            author,
            author_href: String::new(),
            doc_type: doc.doc_type.to_string(),
            summary,
            language,
            published_year: doc.published_year,
            word_count,
            word_count_label,
            is_qa,
            qa_score,
            qa_answer_count,
            qa_has_accepted,
            qa_tags,
            is_place,
            place_population,
            place_badge,
        }
    }

    fn from_local_hit(hit: LocalSearchHit) -> Self {
        let (pack_id, pack_title, href, doc_type) = match hit.kind.as_str() {
            "wiki" => (
                "wiki".to_owned(),
                "Field Notes (Local Wiki)".to_owned(),
                format!("/wiki/{}", hit.slug),
                "wiki".to_owned(),
            ),
            "upload" => (
                "uploads".to_owned(),
                "Local Uploads".to_owned(),
                format!("/uploads/{}", hit.item_id),
                "upload".to_owned(),
            ),
            other => (
                other.to_owned(),
                "Local Archive".to_owned(),
                format!("/uploads/{}", hit.item_id),
                "article".to_owned(),
            ),
        };
        let summary = search::clean_list_excerpt(&hit.title, &hit.summary, &[]);
        Self {
            pack_id,
            pack_title,
            slug: hit.slug,
            href,
            title: hit.title,
            author: hit.author,
            author_href: String::new(),
            doc_type,
            summary,
            language: String::new(),
            published_year: None,
            word_count: 0,
            word_count_label: String::new(),
            is_qa: false,
            qa_score: 0,
            qa_answer_count: 0,
            qa_has_accepted: false,
            qa_tags: Vec::new(),
            is_place: false,
            place_population: 0,
            place_badge: String::new(),
        }
    }
}

#[derive(Template)]
#[template(path = "topic.html")]
struct TopicTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    slug: String,
    title: String,
    pillar_title: String,
    pillar_doc_count_label: String,
    is_subtopic: bool,
    subtopics: Vec<SubtopicView>,
    packs: Vec<TopicPackOption>,
    languages: Vec<String>,
    docs: Vec<DocCardView>,
    total_count: u64,
    total_count_label: String,
    showing_start: usize,
    showing_end: usize,
    active_filter: &'static str,
    active_sort: &'static str,
    selected_lang: String,
    selected_pack: String,
    selected_author: String,
    clear_author_href: String,
    search_query: String,
    clear_search_href: String,
    has_active_filters: bool,
    clear_filters_href: String,
    pillar_href: String,
    filter_articles_href: String,
    filter_all_href: String,
    page: usize,
    prev_href: String,
    next_href: String,
    has_prev: bool,
    has_next: bool,
}

struct SubtopicView {
    title: &'static str,
    href: String,
    count_label: String,
    active: bool,
}

struct TopicPackOption {
    pack_id: String,
    title: String,
}

#[derive(Template)]
#[template(path = "read.html")]
struct ReadTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    is_signed_in: bool,
    is_bookmarked: bool,
    reading_lists: Vec<String>,
    pack_id: String,
    pack_title: String,
    pack_license: String,
    pack_root_hash: String,
    slug: String,
    title: String,
    author: String,
    doc_type: String,
    taxa: Vec<String>,
    toc: Vec<TocItemView>,
    chapters: Vec<ChapterLinkView>,
    prev_chapter: Option<ChapterLinkView>,
    next_chapter: Option<ChapterLinkView>,
    body_html: String,
    annotations: Vec<ReaderAnnotationView>,
    related: Vec<DocCardView>,
    is_book_mode: bool,
    is_wiki_article: bool,
    is_qa_thread: bool,
    is_tech_doc: bool,
    is_place_view: bool,
    wiki_read_time: String,
    tech_kind_label: String,
    tech_kind_class: String,
    tech_line_count: usize,
    tech_back_href: String,
    place_coords: String,
    place_decimal_coords: String,
    place_elevation: String,
    place_population: String,
    place_country: String,
    place_feature_label: String,
    place_map_href: String,
    place_search_href: String,
    qa_score: i64,
    qa_answer_count: usize,
    qa_has_accepted: bool,
    qa_tags: Vec<String>,
    qa_year: String,
    qa_toc: Vec<qa_thread::QaTocEntry>,
    qa_back_href: String,
    has_book_pages: bool,
    book_page: usize,
    book_total_pages: usize,
    book_percent: u8,
    book_time_left: String,
    book_prev_href: String,
    book_next_href: String,
    book_view_href: String,
    full_view_href: String,
    book_start_href: String,
    explicit_page_param: bool,
    resumed_banner: bool,
    server_resumed: bool,
}

struct ReaderAnnotationView {
    annotation_id: String,
    text_quote: String,
    note_body: String,
    color: String,
    is_public: bool,
    updated_at: String,
    is_owner: bool,
}

impl ReaderAnnotationView {
    fn from_annotation(ann: Annotation, current_profile_id: Option<&str>) -> Self {
        let is_owner = current_profile_id == Some(ann.profile_id.as_str());
        Self {
            annotation_id: ann.annotation_id,
            text_quote: ann.text_quote,
            note_body: ann.note_body,
            color: ann.color,
            is_public: ann.is_public,
            updated_at: ann.updated_at,
            is_owner,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct TocItemView {
    level: u8,
    id: String,
    title: String,
    #[serde(default)]
    href: String,
    #[serde(default)]
    page_num: usize,
}

#[derive(Clone, Debug)]
struct ChapterLinkView {
    slug: String,
    title: String,
}

impl ChapterLinkView {
    fn from_record(doc: &DocumentRecord) -> Self {
        Self {
            slug: doc.slug.clone(),
            title: doc.title.clone(),
        }
    }
}

#[derive(Template)]
#[template(path = "admin.html")]
struct AdminTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    admin_locked: bool,
    admin_auth_enabled: bool,
    admin_error: Option<String>,
    pack_count: usize,
    open_handles: usize,
    max_open_packs: usize,
    total_documents: u64,
    profile: String,
    rss_mb: String,
    disk_space: String,
    packs_dir: String,
    packs: Vec<AdminPackView>,
    models_dir: String,
    models: Vec<AdminModelView>,
    model_msg: Option<String>,
    sync_msg: Option<String>,
}

struct AdminPackView {
    pack_id: String,
    title: String,
    document_count: u64,
    size_human: String,
    media_tier: String,
    license: String,
    root_hash_short: String,
}

struct AdminModelView {
    filename: String,
    name: String,
    size_human: String,
    gguf_version: u32,
    tensor_count: u64,
    tier: String,
    role: String,
    estimated_ram_mb: u64,
    recommended_flags: String,
    has_expected_blake3: bool,
    expected_blake3_short: String,
    verify_state: String,
}

impl AdminModelView {
    fn from_detected(
        model: DetectedModel,
        verified_file: Option<&str>,
        verified_state: Option<&str>,
        cached_state: Option<&str>,
    ) -> Self {
        let effective_state = if verified_file == Some(model.filename.as_str()) {
            verified_state
        } else {
            cached_state
        };
        let verify_state = match effective_state {
            Some("ok") => "ok".to_owned(),
            Some("mismatch") => "mismatch".to_owned(),
            Some("computed") => "computed".to_owned(),
            _ => String::new(),
        };
        let (has_expected_blake3, expected_blake3_short) = match model.expected_blake3 {
            Some(ref hash) if !hash.trim().is_empty() => (true, shorten_hash(hash.trim())),
            _ => (false, String::new()),
        };

        Self {
            filename: model.filename,
            name: model.name,
            size_human: format_bytes_human(model.size_bytes),
            gguf_version: model.gguf_version,
            tensor_count: model.tensor_count,
            tier: model.tier.to_string(),
            role: model.role.to_string(),
            estimated_ram_mb: model.estimated_ram_mb,
            recommended_flags: model.recommended_flags,
            has_expected_blake3,
            expected_blake3_short,
            verify_state,
        }
    }
}

#[derive(Deserialize)]
struct SearchQueryParams {
    #[serde(default)]
    q: String,
    #[serde(default)]
    pack: String,
    #[serde(default)]
    taxon: String,
    #[serde(default)]
    doc_type: String,
    #[serde(default)]
    lang: String,
}

#[derive(Deserialize)]
struct TopicQueryParams {
    page: Option<usize>,
    filter: Option<String>,
    sort: Option<String>,
    lang: Option<String>,
    pack: Option<String>,
    author: Option<String>,
    letter: Option<String>,
    q: Option<String>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum TopicFilter {
    Books,
    Articles,
    Qa,
    Videos,
    All,
}

impl TopicFilter {
    fn from_param(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("articles") => Self::Articles,
            Some("qa") => Self::Qa,
            Some("videos") => Self::Videos,
            Some("all") => Self::All,
            _ => Self::Books,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Books => "books",
            Self::Articles => "articles",
            Self::Qa => "qa",
            Self::Videos => "videos",
            Self::All => "all",
        }
    }

    const fn pack_doc_types(self) -> Option<&'static [DocType]> {
        match self {
            Self::Books => Some(&[DocType::Book, DocType::Manual]),
            Self::Articles => Some(&[DocType::Article]),
            Self::Qa => Some(&[DocType::Qa]),
            Self::Videos => Some(&[DocType::Video]),
            Self::All => None,
        }
    }

    fn includes_local_kind(self, kind: &str) -> bool {
        match self {
            Self::Books | Self::Qa | Self::Videos => false,
            Self::Articles => kind == "wiki",
            Self::All => true,
        }
    }
}

fn topic_sort_from_param(raw: Option<&str>, has_search: bool) -> TopicSort {
    match raw.map(str::trim) {
        Some("featured") => TopicSort::Featured,
        Some("relevance") => TopicSort::Relevance,
        Some("title_asc") => TopicSort::TitleAsc,
        Some("title_desc") => TopicSort::TitleDesc,
        Some("author_asc") => TopicSort::AuthorAsc,
        Some("longest") => TopicSort::Longest,
        Some("shortest") => TopicSort::Shortest,
        Some("year_desc") => TopicSort::YearDesc,
        Some("year_asc") => TopicSort::YearAsc,
        _ => {
            if has_search {
                TopicSort::Relevance
            } else {
                TopicSort::Featured
            }
        }
    }
}

const fn topic_sort_as_str(sort: TopicSort) -> &'static str {
    match sort {
        TopicSort::Featured => "featured",
        TopicSort::Relevance => "relevance",
        TopicSort::TitleAsc => "title_asc",
        TopicSort::TitleDesc => "title_desc",
        TopicSort::AuthorAsc => "author_asc",
        TopicSort::Longest => "longest",
        TopicSort::Shortest => "shortest",
        TopicSort::YearDesc => "year_desc",
        TopicSort::YearAsc => "year_asc",
    }
}

fn normalize_letter_param(raw: Option<&str>) -> String {
    let trimmed = raw.map(str::trim).unwrap_or("");
    if trimmed == "#" {
        "#".to_owned()
    } else if trimmed.len() == 1 && trimmed.as_bytes()[0].is_ascii_alphabetic() {
        trimmed.to_ascii_uppercase()
    } else {
        String::new()
    }
}

fn url_encode_query_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => {
                let _ = write!(&mut out, "%{other:02X}");
            }
        }
    }
    out
}

#[derive(Clone)]
struct TopicUrlState {
    filter: TopicFilter,
    sort: TopicSort,
    lang: String,
    pack: String,
    author: String,
    letter: String,
    q: String,
}

impl TopicUrlState {
    fn build_query(&self, page: Option<usize>) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.filter != TopicFilter::Books {
            parts.push(format!("filter={}", self.filter.as_str()));
        }
        let default_sort = if self.q.is_empty() {
            TopicSort::Featured
        } else {
            TopicSort::Relevance
        };
        if self.sort != default_sort {
            parts.push(format!("sort={}", topic_sort_as_str(self.sort)));
        }
        if !self.lang.is_empty() {
            parts.push(format!("lang={}", url_encode_query_value(&self.lang)));
        }
        if !self.pack.is_empty() {
            parts.push(format!("pack={}", url_encode_query_value(&self.pack)));
        }
        if !self.author.is_empty() {
            parts.push(format!("author={}", url_encode_query_value(&self.author)));
        }
        if !self.letter.is_empty() {
            parts.push(format!("letter={}", url_encode_query_value(&self.letter)));
        }
        if !self.q.is_empty() {
            parts.push(format!("q={}", url_encode_query_value(&self.q)));
        }
        if let Some(p) = page
            && p > 1
        {
            parts.push(format!("page={p}"));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!("?{}", parts.join("&"))
        }
    }

    fn href_for_slug(&self, slug: &str, page: Option<usize>) -> String {
        format!("/topic/{slug}{}", self.build_query(page))
    }

    fn with_filter(&self, filter: TopicFilter) -> Self {
        let mut next = self.clone();
        next.filter = filter;
        next
    }

    fn without_search(&self) -> Self {
        let mut next = self.clone();
        next.q.clear();
        if next.sort == TopicSort::Relevance {
            next.sort = TopicSort::Featured;
        }
        next
    }

    fn with_author(&self, author: &str) -> Self {
        let mut next = self.clone();
        next.author = author.to_owned();
        next.q.clear();
        if next.sort == TopicSort::Relevance {
            next.sort = TopicSort::Featured;
        }
        next
    }

    fn without_author(&self) -> Self {
        let mut next = self.clone();
        next.author.clear();
        next
    }
}

#[derive(Deserialize, Default)]
struct ReadQueryParams {
    p: Option<usize>,
    view: Option<String>,
    resumed: Option<u8>,
}

#[derive(Deserialize)]
struct ThemeQueryParams {
    #[serde(default)]
    mode: String,
}

#[derive(Deserialize)]
struct AdminQueryParams {
    #[serde(default)]
    sync_msg: Option<String>,
    #[serde(default)]
    model_msg: Option<String>,
    #[serde(default)]
    verified_file: Option<String>,
    #[serde(default)]
    verified_state: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct AdminLoginForm {
    #[serde(default)]
    admin_token: String,
}

#[derive(Deserialize)]
struct VerifyModelForm {
    filename: String,
}

async fn home_handler(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let state_bg = Arc::clone(&state);

    let loaded = tokio::task::spawn_blocking(move || {
        let current = profiles_routes::current_profile(&state_bg, &headers);
        let active_profile = current.as_ref().map(|p| p.display_name.clone());
        let pack_count = state_bg.registry.pack_count();
        let total_documents = state_bg.registry.total_documents();
        let cached_pillars = state_bg.registry.pillar_counts();

        let jump_back_in = match current {
            Some(ref profile) => match state_bg
                .library
                .jump_back_in(&profile.profile_id, JUMP_BACK_IN_LIMIT)
            {
                Ok(items) => items
                    .into_iter()
                    .map(|item| JumpBackInView::from_item(item, &state_bg.registry))
                    .collect(),
                Err(err) => {
                    tracing::warn!(error = %err, "failed to load jump back in items");
                    Vec::new()
                }
            },
            None => Vec::new(),
        };

        let pillars = CIVILIZATION_PILLARS
            .iter()
            .map(|pillar| {
                let pack_docs = cached_pillars.get(pillar.slug).copied().unwrap_or(0);
                let local_docs = state_bg
                    .library
                    .count_local_by_taxon(pillar.slug)
                    .unwrap_or(0);
                PillarView {
                    slug: pillar.slug,
                    title: pillar.title,
                    description: pillar.description,
                    doc_count: pack_docs.saturating_add(local_docs),
                }
            })
            .collect::<Vec<_>>();

        (
            active_profile,
            pack_count,
            total_documents,
            jump_back_in,
            pillars,
        )
    })
    .await;

    let (active_profile, pack_count, total_documents, jump_back_in, pillars) = match loaded {
        Ok(tuple) => tuple,
        Err(err) => {
            tracing::error!(error = %err, "blocking home_handler task failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
        }
    };

    let emergency_links = state
        .config
        .emergency_links
        .iter()
        .map(|link| {
            let href = if link.query_or_path.starts_with('/') {
                link.query_or_path.clone()
            } else {
                format!("/search?q={}", percent_encode(&link.query_or_path))
            };
            EmergencyLinkView {
                label: link.label.clone(),
                href,
            }
        })
        .collect();

    render_template(&HomeTemplate {
        theme,
        active_profile,
        keeper_available,
        total_documents,
        pack_count,
        emergency_links,
        jump_back_in,
        pillars,
    })
}

async fn search_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<SearchQueryParams>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let normalized_taxon = params.taxon.trim().to_ascii_lowercase();
    let normalized_lang = params.lang.trim().to_ascii_lowercase();
    let pack_opt = non_empty(&params.pack);
    let taxon_opt = non_empty(&normalized_taxon);
    let lang_opt = non_empty(&normalized_lang);
    let doc_type_opt = non_empty(&params.doc_type)
        .and_then(|s| pergamon_core::pack::types::DocType::from_str(&s).ok());

    let query_bg = params.q.clone();
    let selected_taxon_bg = normalized_taxon.clone();
    let selected_lang_bg = normalized_lang.clone();
    let state_bg = Arc::clone(&state);

    let loaded = tokio::task::spawn_blocking(move || {
        let active_profile = profiles_routes::active_profile_name(&state_bg, &headers);
        let hits: Vec<DocCardView> = search::federated_search_with_local_filtered(
            &state_bg.registry,
            &state_bg.library,
            &SearchFilterOptions {
                q: query_bg,
                pack: pack_opt,
                taxon: taxon_opt,
                doc_type: doc_type_opt,
                lang: lang_opt,
                limit: 25,
            },
        )
        .into_iter()
        .map(DocCardView::from)
        .collect();

        let catalog = state_bg.registry.list_catalog();
        let packs: Vec<PackOptionView> = catalog
            .iter()
            .map(|entry| PackOptionView {
                pack_id: entry.pack_id.clone(),
                title: entry.meta.title.clone(),
            })
            .collect();

        let mut lang_set: BTreeSet<String> = BTreeSet::new();
        for entry in &catalog {
            let lang = entry.meta.language.trim().to_ascii_lowercase();
            if !lang.is_empty() {
                lang_set.insert(lang);
            }
        }
        if !selected_lang_bg.is_empty() {
            lang_set.insert(selected_lang_bg);
        }
        let languages: Vec<String> = lang_set.into_iter().collect();

        let mut topics: Vec<TopicOptionView> = CIVILIZATION_PILLARS
            .iter()
            .map(|p| TopicOptionView {
                slug: p.slug.to_owned(),
                title: p.title.to_owned(),
            })
            .collect();
        if !selected_taxon_bg.is_empty() && !topics.iter().any(|t| t.slug == selected_taxon_bg) {
            let (title, _, _, _, _, _) = resolve_topic_metadata(&selected_taxon_bg);
            topics.push(TopicOptionView {
                slug: selected_taxon_bg,
                title,
            });
        }

        (active_profile, packs, topics, languages, hits)
    })
    .await;

    let (active_profile, packs, topics, languages, hits) = match loaded {
        Ok(tuple) => tuple,
        Err(err) => {
            tracing::error!(error = %err, "blocking search_handler task failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
        }
    };

    render_template(&SearchTemplate {
        theme,
        active_profile,
        keeper_available,
        query: params.q,
        selected_pack: params.pack,
        selected_taxon: normalized_taxon,
        selected_type: params.doc_type,
        selected_lang: normalized_lang,
        packs,
        topics,
        languages,
        hits,
    })
}

/// 50 hand-picked flagship Wikipedia articles shown on Pages 1 & 2 of
/// Education -> Encyclopedias & Reference (Featured sort), followed by
/// sampled rich non-list articles on Page 3+.
const CURATED_ENCYCLOPEDIA_SLUGS: &[&str] = &[
    // Sciences & Nature
    "physics",
    "chemistry",
    "biology",
    "mathematics",
    "astronomy",
    "earth",
    "solar-system",
    "water",
    "dna",
    "evolution",
    "photosynthesis",
    "periodic-table",
    "quantum-mechanics",
    "general-relativity",
    "thermodynamics",
    "plate-tectonics",
    "climate",
    "ecology",
    // Medicine & Human Health
    "medicine",
    "human-body",
    "immune-system",
    "antibiotic",
    "vaccine",
    "surgery",
    "nutrition",
    "sanitation",
    // Engineering, Energy & Computing
    "electricity",
    "engineering",
    "agriculture",
    "metallurgy",
    "steam-engine",
    "internal-combustion-engine",
    "solar-energy",
    "architecture",
    "concrete",
    "computer",
    "internet",
    "operating-system",
    "printing-press",
    "navigation",
    // History, Civilization & Culture
    "world-war-ii",
    "world-war-i",
    "roman-empire",
    "ancient-greece",
    "industrial-revolution",
    "renaissance",
    "albert-einstein",
    "isaac-newton",
    "charles-darwin",
    "philosophy",
    "economics",
    "law",
    "writing",
    "music",
    "literature",
];

fn load_curated_encyclopedia_featured(
    registry: &PackRegistry,
    entries: &[PackCatalogEntry],
) -> Vec<DocCardView> {
    let found_batches: Vec<Vec<(usize, DocCardView)>> = std::thread::scope(|s| {
        let handles: Vec<_> = entries
            .iter()
            .map(|entry| {
                s.spawn(move || {
                    let Some(reader) = registry.get_reader(&entry.pack_id) else {
                        return Vec::new();
                    };
                    let mut hits = Vec::new();
                    for (idx, &slug) in CURATED_ENCYCLOPEDIA_SLUGS.iter().enumerate() {
                        if let Ok(doc) = reader.get_document_by_slug(slug) {
                            hits.push((idx, DocCardView::from_catalog_record(entry, doc)));
                        }
                    }
                    hits
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect()
    });

    let mut ordered: Vec<(usize, DocCardView)> = found_batches.into_iter().flatten().collect();
    ordered.sort_by_key(|(idx, _)| *idx);
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut cards = Vec::with_capacity(50);
    for (_, card) in ordered {
        if seen.insert(card.slug.clone()) {
            cards.push(card);
            if cards.len() >= 50 {
                break;
            }
        }
    }
    cards
}

/// Classifies how strongly a pack belongs to `requested_pillar` using its precomputed
/// `pillar_counts`:
/// - `0`: Primary pack for this pillar (>=50% of its docs) OR general multi-pillar pack
///   (no single *other* pillar accounts for >=80% of its docs, e.g. Wikipedia).
/// - `1`: Cross-pillar keyword spillover from a single-domain pack belonging to another
///   pillar (e.g. a 100%-`computing` StackExchange pack matching `culture/history` because
///   of bash `history` questions).
fn topic_pack_tier(entry: &crate::registry::PackCatalogEntry, requested_pillar: &str) -> u8 {
    let total = entry.meta.document_count;
    if total == 0 {
        return 0;
    }
    let req_count = entry
        .pillar_counts
        .get(requested_pillar)
        .copied()
        .unwrap_or(0);
    if req_count.saturating_mul(100) >= total.saturating_mul(50) {
        return 0;
    }
    let dominated_by_other = entry
        .pillar_counts
        .iter()
        .any(|(&pillar, &count)| {
            pillar != requested_pillar && count.saturating_mul(100) >= total.saturating_mul(80)
        });
    u8::from(dominated_by_other)
}

/// Strips leading non-alphanumeric punctuation (e.g. `!!`, `!$`, `"`) so symbol-prefixed
/// titles don't hijack the top of alphabetical topic browse pages ahead of `A`.
fn clean_alpha_sort_key(title: &str) -> String {
    let trimmed = title.trim_start_matches(|c: char| !c.is_alphanumeric());
    if trimmed.is_empty() {
        format!("\u{ffff}{}", title.to_lowercase())
    } else {
        trimmed.to_lowercase()
    }
}

fn relevance_tier(card: &DocCardView, search_terms: &[String]) -> u8 {
    if search_terms.is_empty() {
        return 0;
    }
    let author_l = card.author.to_ascii_lowercase();
    let title_l = card.title.to_ascii_lowercase();
    if search_terms.iter().all(|t| author_l.contains(t.as_str())) {
        0
    } else if search_terms.iter().all(|t| title_l.contains(t.as_str())) {
        1
    } else if search_terms
        .iter()
        .any(|t| author_l.contains(t.as_str()) || title_l.contains(t.as_str()))
    {
        2
    } else {
        3
    }
}

fn featured_rank_key(card: &DocCardView) -> (u8, u8, std::cmp::Reverse<u64>) {
    let title_l = card.title.to_ascii_lowercase();
    let author_t = card.author.trim();
    let has_author = !author_t.is_empty() && !author_t.eq_ignore_ascii_case("unknown");
    let starts_alpha = card
        .title
        .as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_alphabetic());
    let is_boilerplate = title_l.contains("project gutenberg")
        || title_l.contains("complete works")
        || title_l.contains("works of ")
        || title_l.contains("world factbook");
    let is_list_or_meta = title_l.starts_with("list of ")
        || title_l.starts_with("timeline of ")
        || title_l.starts_with("index of ")
        || title_l.starts_with("glossary of ")
        || title_l.starts_with("outline of ")
        || title_l.ends_with(" episodes")
        || title_l.ends_with(" characters")
        || title_l.ends_with(" season");
    let tier = if is_list_or_meta {
        3
    } else if card.word_count >= 15_000
        && has_author
        && card.title.len() <= 80
        && starts_alpha
        && !is_boilerplate
    {
        0
    } else if card.word_count >= 3_000 {
        1
    } else {
        2
    };
    let foundational = match card.published_year {
        Some(y) if (1971..=2002).contains(&y) => 0,
        _ => 1,
    };
    (tier, foundational, std::cmp::Reverse(card.word_count))
}

fn compare_topic_docs(
    sort: TopicSort,
    search_terms: &[String],
    a: &(u8, bool, String, DocCardView),
    b: &(u8, bool, String, DocCardView),
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let base = a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1));
    if base != Ordering::Equal {
        return base;
    }
    let primary = match sort {
        TopicSort::Featured => {
            if a.3.is_qa && b.3.is_qa {
                b.3.qa_has_accepted
                    .cmp(&a.3.qa_has_accepted)
                    .then_with(|| b.3.qa_score.cmp(&a.3.qa_score))
                    .then_with(|| b.3.qa_answer_count.cmp(&a.3.qa_answer_count))
            } else if a.3.is_place && b.3.is_place {
                b.3.place_population.cmp(&a.3.place_population)
            } else {
                featured_rank_key(&a.3).cmp(&featured_rank_key(&b.3))
            }
        }
        TopicSort::Relevance => {
            relevance_tier(&a.3, search_terms).cmp(&relevance_tier(&b.3, search_terms))
        }
        TopicSort::TitleAsc => a.2.cmp(&b.2),
        TopicSort::TitleDesc => b.2.cmp(&a.2),
        TopicSort::AuthorAsc => {
            let norm_author = |s: &str| {
                let t = s.trim();
                let missing = t.is_empty() || t.eq_ignore_ascii_case("unknown");
                (missing, t.to_lowercase())
            };
            norm_author(&a.3.author).cmp(&norm_author(&b.3.author))
        }
        TopicSort::Longest => b.3.word_count.cmp(&a.3.word_count),
        TopicSort::Shortest => {
            let ka = (a.3.word_count == 0, a.3.word_count);
            let kb = (b.3.word_count == 0, b.3.word_count);
            ka.cmp(&kb)
        }
        TopicSort::YearDesc => match (a.3.published_year, b.3.published_year) {
            (Some(ya), Some(yb)) => yb.cmp(&ya),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        },
        TopicSort::YearAsc => match (a.3.published_year, b.3.published_year) {
            (Some(ya), Some(yb)) => ya.cmp(&yb),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        },
    };
    primary
        .then_with(|| a.2.cmp(&b.2))
        .then_with(|| a.3.title.to_lowercase().cmp(&b.3.title.to_lowercase()))
        .then_with(|| a.3.title.cmp(&b.3.title))
        .then_with(|| a.3.pack_id.cmp(&b.3.pack_id))
        .then_with(|| a.3.slug.cmp(&b.3.slug))
}

fn matches_letter(title: &str, letter: &str) -> bool {
    if letter.is_empty() {
        return true;
    }
    let first = title
        .trim_start_matches(|c: char| matches!(c, '\'' | '"' | '(' | '[' | ' '))
        .chars()
        .next()
        .map(|c| c.to_ascii_uppercase());
    if letter == "#" {
        !matches!(first, Some('A'..='Z'))
    } else {
        first == letter.chars().next().map(|c| c.to_ascii_uppercase())
    }
}

async fn topic_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(raw_slug): Path<String>,
    Query(query): Query<TopicQueryParams>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let slug = raw_slug.trim_matches('/').to_owned();
    let filter = TopicFilter::from_param(query.filter.as_deref());
    let selected_lang = query
        .lang
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    let selected_pack = query.pack.as_deref().map(str::trim).unwrap_or("").to_owned();
    let selected_author = query
        .author
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let selected_letter = normalize_letter_param(query.letter.as_deref());
    let search_query = query.q.as_deref().map(str::trim).unwrap_or("").to_owned();
    let sort = topic_sort_from_param(query.sort.as_deref(), !search_query.is_empty());

    let url_state = TopicUrlState {
        filter,
        sort,
        lang: selected_lang.clone(),
        pack: selected_pack.clone(),
        author: selected_author.clone(),
        letter: selected_letter.clone(),
        q: search_query.clone(),
    };

    let allowed_doc_types = filter.pack_doc_types();
    let page = query.page.unwrap_or(1).clamp(1, MAX_TOPIC_PAGE);
    let offset = (page - 1).saturating_mul(TOPIC_PAGE_SIZE);
    let per_source_fetch = offset.saturating_add(TOPIC_PAGE_SIZE).saturating_add(1);

    let (title, _description, pillar_slug, pillar_title, is_subtopic, raw_subtopics) =
        resolve_topic_metadata(&slug);
    let state_bg = Arc::clone(&state);
    let slug_bg = slug.clone();
    let pillar_slug_bg = pillar_slug.clone();
    let lang_bg = selected_lang.clone();
    let pack_bg = selected_pack.clone();
    let author_bg = selected_author.clone();
    let letter_bg = selected_letter.clone();
    let search_bg = search_query.clone();

    let loaded = tokio::task::spawn_blocking(move || {
        let active_profile = profiles_routes::active_profile_name(&state_bg, &headers);
        let requested_pillar = slug_bg.split('/').next().unwrap_or(slug_bg.as_str());
        let mut all_docs: Vec<(u8, bool, String, DocCardView)> = Vec::new();
        let mut total_count: u64 = 0;

        let catalog = state_bg.registry.list_catalog();

        // Aggregate pillar/subtopic counts and available packs/languages for this pillar.
        let has_meta_filters = !search_bg.is_empty()
            || !author_bg.is_empty()
            || !lang_bg.is_empty()
            || !letter_bg.is_empty();
        let use_filtered_counts = has_meta_filters
            || !pack_bg.is_empty()
            || filter != TopicFilter::Books;
        let mut pillar_doc_count: u64 = 0;
        let mut subtopic_totals: HashMap<String, u64> = HashMap::new();
        let mut available_packs: Vec<TopicPackOption> = Vec::new();
        let mut lang_set: BTreeSet<String> = BTreeSet::new();

        let mut tier0_entries = Vec::new();
        let mut tier1_entries = Vec::new();
        for entry in catalog {
            if !entry.allows_pillar(requested_pillar) {
                continue;
            }
            let edu_ref_only = entry.is_education_reference_encyclopedia();
            let p_count = entry
                .pillar_counts
                .get(pillar_slug_bg.as_str())
                .copied()
                .unwrap_or(0);
            if entry.meta.document_count > 0 && p_count == 0 {
                continue;
            }
            let tier = topic_pack_tier(&entry, requested_pillar);
            // Never let cross-pillar spillover (tier 1) pollute `/topic/local`.
            if requested_pillar == "local" && tier == 1 {
                continue;
            }
            if !use_filtered_counts {
                pillar_doc_count = pillar_doc_count.saturating_add(p_count);
                for (&sub_slug, &cnt) in &entry.subtopic_counts {
                    if edu_ref_only && sub_slug != "education/reference" {
                        continue;
                    }
                    if sub_slug.starts_with(pillar_slug_bg.as_str()) {
                        *subtopic_totals.entry(sub_slug.to_owned()).or_insert(0) += cnt;
                    }
                }
            }
            available_packs.push(TopicPackOption {
                pack_id: entry.pack_id.clone(),
                title: entry.meta.title.clone(),
            });
            for lang in &entry.languages {
                lang_set.insert(lang.clone());
            }

            if !pack_bg.is_empty() && entry.pack_id != pack_bg {
                continue;
            }
            if let Some(types) = allowed_doc_types
                && !entry.has_any_doc_type(types)
            {
                continue;
            }
            if !lang_bg.is_empty()
                && !entry.languages.is_empty()
                && !entry.languages.iter().any(|l| l == &lang_bg)
            {
                continue;
            }
            if tier == 0 {
                tier0_entries.push(entry);
            } else {
                tier1_entries.push(entry);
            }
        }

        let query_opts = TopicQueryOptions {
            doc_types: allowed_doc_types,
            language: (!lang_bg.is_empty()).then_some(lang_bg.as_str()),
            author: (!author_bg.is_empty()).then_some(author_bg.as_str()),
            letter: (!letter_bg.is_empty()).then_some(letter_bg.as_str()),
            search: (!search_bg.is_empty()).then_some(search_bg.as_str()),
            sort,
        };

        // Helper: returns cached taxon count for `entry` when `entry` is homogeneous for
        // `allowed_doc_types` and no text/author/lang/letter filter is active.
        let cached_count_for = |entry: &PackCatalogEntry, t_slug: &str| -> Option<u64> {
            if has_meta_filters {
                return None;
            }
            if let Some(types) = allowed_doc_types
                && !entry.all_doc_types_in(types)
            {
                return None;
            }
            if t_slug == pillar_slug_bg {
                entry.pillar_counts.get(t_slug).copied()
            } else {
                entry.subtopic_counts.get(t_slug).copied().or(Some(0))
            }
        };

        // Accumulate filtered pillar/subtopic counts across BOTH tier0 and tier1 matching
        // packs (so clicking "Browse Wiki Articles" on e.g. Medicine never resets counts to 0).
        // Uses O(1) RAM cache for homogeneous packs (e.g. Wikipedia shards) and only queries
        // SQLite in parallel for packs that actually need filtering.
        if use_filtered_counts {
            let count_entries: Vec<&PackCatalogEntry> = tier0_entries
                .iter()
                .chain(tier1_entries.iter())
                .collect();
            let mut need_sql_counts: Vec<&PackCatalogEntry> = Vec::new();
            for entry in count_entries {
                let edu_ref_only = entry.is_education_reference_encyclopedia();
                if !has_meta_filters
                    && (allowed_doc_types.is_none()
                        || allowed_doc_types.is_some_and(|t| entry.all_doc_types_in(t)))
                {
                    let p_cnt = entry
                        .pillar_counts
                        .get(pillar_slug_bg.as_str())
                        .copied()
                        .unwrap_or(0);
                    pillar_doc_count = pillar_doc_count.saturating_add(p_cnt);
                    for (&sub_slug, &cnt) in &entry.subtopic_counts {
                        if edu_ref_only && sub_slug != "education/reference" {
                            continue;
                        }
                        if sub_slug.starts_with(pillar_slug_bg.as_str()) {
                            *subtopic_totals.entry(sub_slug.to_owned()).or_insert(0) += cnt;
                        }
                    }
                } else {
                    need_sql_counts.push(entry);
                }
            }
            if !need_sql_counts.is_empty() {
                let sql_count_batches: Vec<HashMap<String, u64>> = std::thread::scope(|s| {
                    let handles: Vec<_> = need_sql_counts
                        .iter()
                        .map(|entry| {
                            let registry = &state_bg.registry;
                            let p_slug = pillar_slug_bg.as_str();
                            let opts_ref = &query_opts;
                            s.spawn(move || {
                                let Some(reader) = registry.get_reader(&entry.pack_id) else {
                                    return HashMap::new();
                                };
                                reader
                                    .count_taxa_under_pillar_filtered(p_slug, opts_ref)
                                    .unwrap_or_default()
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .filter_map(|h| h.join().ok())
                        .collect()
                });
                for taxa_counts in sql_count_batches {
                    for (t_slug, cnt) in taxa_counts {
                        if t_slug == pillar_slug_bg {
                            pillar_doc_count = pillar_doc_count.saturating_add(cnt);
                        } else {
                            *subtopic_totals.entry(t_slug).or_insert(0) += cnt;
                        }
                    }
                }
            }
        }

        // Keep general-purpose reference encyclopedias (e.g. Wikipedia) strictly under
        // `education` and `education/reference`, never inside `education/textbooks` or
        // `education/pedagogy`.
        if slug_bg != "education" && slug_bg != "education/reference" {
            tier0_entries.retain(|e| !e.is_education_reference_encyclopedia());
            tier1_entries.retain(|e| !e.is_education_reference_encyclopedia());
        }

        let kws_for_taxon = taxon_keywords(&slug_bg);
        let can_use_fast_title_fts = !has_meta_filters
            && sort == TopicSort::Featured
            && !kws_for_taxon.is_empty();

        // Query tier0 packs in parallel. When browsing a sharded encyclopedia (> 4 large
        // article shards) with no text/meta filters in Featured mode, use the fast FTS5
        // title-keyword index across up to 8 shards so page loads stay sub-second.
        let large_shard_tier0 = tier0_entries.len() > 4
            && tier0_entries
                .iter()
                .any(|e| e.is_education_reference_encyclopedia());
        if !has_meta_filters && sort == TopicSort::Featured && large_shard_tier0 {
            for entry in &tier0_entries {
                total_count =
                    total_count.saturating_add(cached_count_for(entry, &slug_bg).unwrap_or(0));
            }
            let curated_cards =
                load_curated_encyclopedia_featured(&state_bg.registry, &tier0_entries);
            let curated_count = curated_cards.len();
            let mut seen_slugs: BTreeSet<String> = BTreeSet::new();
            for card in curated_cards {
                seen_slugs.insert(card.slug.clone());
                let sort_key = clean_alpha_sort_key(&card.title);
                all_docs.push((0, false, sort_key, card));
            }

            // If the requested page goes beyond the 2 curated pages (or some curated slugs
            // aren't mounted), fill the rest with rich non-list articles sampled in parallel.
            if all_docs.len() < per_source_fetch {
                let extra_needed = per_source_fetch.saturating_sub(curated_count);
                let per_shard_limit = (extra_needed / 4).clamp(8, 30);
                let shard_offset = offset.saturating_sub(curated_count) / 6;
                let mut sample_shards: Vec<&PackCatalogEntry> = tier0_entries.iter().collect();
                sample_shards.sort_by(|a, b| b.meta.document_count.cmp(&a.meta.document_count));
                sample_shards.truncate(8);
                let batches: Vec<Vec<(u8, bool, String, DocCardView)>> = std::thread::scope(|s| {
                    let handles: Vec<_> = sample_shards
                        .into_iter()
                        .map(|entry| {
                            let registry = &state_bg.registry;
                            s.spawn(move || {
                                let Some(reader) = registry.get_reader(&entry.pack_id) else {
                                    return Vec::new();
                                };
                                match reader.query_featured_encyclopedia_articles(
                                    per_shard_limit,
                                    shard_offset,
                                ) {
                                    Ok(docs) => docs
                                        .into_iter()
                                        .map(|doc| {
                                            let card = DocCardView::from_catalog_record(entry, doc);
                                            let sort_key = clean_alpha_sort_key(&card.title);
                                            (1, false, sort_key, card)
                                        })
                                        .collect(),
                                    Err(_) => Vec::new(),
                                }
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .filter_map(|h| h.join().ok())
                        .collect()
                });
                for batch in batches {
                    for item in batch {
                        if seen_slugs.insert(item.3.slug.clone()) {
                            all_docs.push(item);
                        }
                    }
                }
            }
        } else if !tier0_entries.is_empty() {
            let can_fast_qa_browse = filter == TopicFilter::Qa
                && sort == TopicSort::Featured
                && lang_bg.is_empty()
                && author_bg.is_empty()
                && letter_bg.is_empty()
                && search_bg.is_empty();
            let can_fast_place_browse = filter == TopicFilter::All
                && sort == TopicSort::Featured
                && lang_bg.is_empty()
                && author_bg.is_empty()
                && letter_bg.is_empty()
                && search_bg.is_empty();
            let batches: Vec<(u64, Vec<(u8, bool, String, DocCardView)>)> =
                std::thread::scope(|s| {
                    let handles: Vec<_> = tier0_entries
                        .iter()
                        .map(|entry| {
                            let registry = &state_bg.registry;
                            let t_slug = slug_bg.as_str();
                            let opts_ref = &query_opts;
                            let known = cached_count_for(entry, t_slug);
                            let use_fast_qa = can_fast_qa_browse
                                && known.is_some()
                                && entry.meta.document_count >= 50_000
                                && entry.all_doc_types_in(&[DocType::Qa]);
                            let use_fast_place = can_fast_place_browse
                                && known.is_some()
                                && entry.meta.document_count >= 50_000
                                && entry.all_doc_types_in(&[DocType::Place]);
                            s.spawn(move || {
                                let Some(reader) = registry.get_reader(&entry.pack_id) else {
                                    return (0, Vec::new());
                                };
                                if use_fast_qa {
                                    let pack_total = known.unwrap_or(0);
                                    return match reader.query_featured_qa_documents(
                                        t_slug,
                                        per_source_fetch,
                                        0,
                                    ) {
                                        Ok(docs) => {
                                            let cards = docs
                                                .into_iter()
                                                .map(|doc| {
                                                    let card =
                                                        DocCardView::from_catalog_record(entry, doc);
                                                    let sort_key = clean_alpha_sort_key(&card.title);
                                                    (0, true, sort_key, card)
                                                })
                                                .collect();
                                            (pack_total, cards)
                                        }
                                        Err(err) => {
                                            tracing::warn!(
                                                pack_id = %entry.pack_id,
                                                taxon = %t_slug,
                                                error = %err,
                                                "failed to query featured Q&A documents; skipping pack"
                                            );
                                            (0, Vec::new())
                                        }
                                    };
                                }
                                if use_fast_place {
                                    let pack_total = known.unwrap_or(0);
                                    return match reader.query_featured_place_documents(
                                        t_slug,
                                        per_source_fetch,
                                        0,
                                    ) {
                                        Ok(docs) => {
                                            let cards = docs
                                                .into_iter()
                                                .map(|doc| {
                                                    let card =
                                                        DocCardView::from_catalog_record(entry, doc);
                                                    let sort_key = clean_alpha_sort_key(&card.title);
                                                    (0, false, sort_key, card)
                                                })
                                                .collect();
                                            (pack_total, cards)
                                        }
                                        Err(err) => {
                                            tracing::warn!(
                                                pack_id = %entry.pack_id,
                                                taxon = %t_slug,
                                                error = %err,
                                                "failed to query featured place documents; skipping pack"
                                            );
                                            (0, Vec::new())
                                        }
                                    };
                                }
                                match reader.query_documents_by_taxon_with_known_total(
                                    t_slug,
                                    opts_ref,
                                    per_source_fetch,
                                    0,
                                    known,
                                ) {
                                    Ok((docs, pack_total)) => {
                                        let cards = docs
                                            .into_iter()
                                            .map(|doc| {
                                                let is_qa = doc.doc_type == DocType::Qa;
                                                let card =
                                                    DocCardView::from_catalog_record(entry, doc);
                                                let sort_key = clean_alpha_sort_key(&card.title);
                                                (0, is_qa, sort_key, card)
                                            })
                                            .collect();
                                        (pack_total, cards)
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            pack_id = %entry.pack_id,
                                            taxon = %t_slug,
                                            error = %err,
                                            "failed to query documents by taxon; skipping pack"
                                        );
                                        (0, Vec::new())
                                    }
                                }
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .filter_map(|h| h.join().ok())
                        .collect()
                });
            for (pack_total, cards) in batches {
                total_count = total_count.saturating_add(pack_total);
                all_docs.extend(cards);
            }
        }

        // Merge local Field Notes (wiki) and public uploads tagged with this taxon when
        // enabled by the active filter and pack filter.
        if filter != TopicFilter::Books
            && filter != TopicFilter::Qa
            && filter != TopicFilter::Videos
            && (pack_bg.is_empty() || pack_bg == "wiki" || pack_bg == "uploads")
            && lang_bg.is_empty()
        {
            match state_bg
                .library
                .list_local_by_taxon(&slug_bg, per_source_fetch, 0)
            {
                Ok(local_hits) => {
                    let q_lower = search_bg.to_ascii_lowercase();
                    for hit in local_hits {
                        if !filter.includes_local_kind(&hit.kind) {
                            continue;
                        }
                        if !pack_bg.is_empty()
                            && ((pack_bg == "wiki" && hit.kind != "wiki")
                                || (pack_bg == "uploads" && hit.kind != "upload"))
                        {
                            continue;
                        }
                        if !matches_letter(&hit.title, &letter_bg) {
                            continue;
                        }
                        if !q_lower.is_empty()
                            && !hit.title.to_ascii_lowercase().contains(&q_lower)
                            && !hit.summary.to_ascii_lowercase().contains(&q_lower)
                        {
                            continue;
                        }
                        total_count = total_count.saturating_add(1);
                        let card = DocCardView::from_local_hit(hit);
                        let sort_key = clean_alpha_sort_key(&card.title);
                        all_docs.push((0, false, sort_key, card));
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        taxon = %slug_bg,
                        error = %err,
                        "failed to list local documents by taxon"
                    );
                }
            }
        }

        // Only query cross-pillar spillover packs (tier 1) if primary packs didn't
        // already fill the requested page. For general encyclopedia spillover (e.g.
        // Wikipedia under Medicine/Agriculture/Science), use fast FTS5 title-keyword
        // lookup in parallel so results are genuinely on-topic and sub-second.
        if all_docs.len() < per_source_fetch && !tier1_entries.is_empty() {
            let large_shard_tier1 = tier1_entries
                .iter()
                .any(|e| e.meta.document_count >= 50_000 && e.all_doc_types_in(&[DocType::Article]));
            if can_use_fast_title_fts && large_shard_tier1 {
                for entry in &tier1_entries {
                    total_count =
                        total_count.saturating_add(cached_count_for(entry, &slug_bg).unwrap_or(0));
                }
                let per_shard_limit = (per_source_fetch / 4).clamp(8, 30);
                let sample_shards: Vec<&PackCatalogEntry> = tier1_entries.iter().take(8).collect();
                let batches: Vec<Vec<(u8, bool, String, DocCardView)>> = std::thread::scope(|s| {
                    let handles: Vec<_> = sample_shards
                        .into_iter()
                        .map(|entry| {
                            let registry = &state_bg.registry;
                            let t_slug = slug_bg.as_str();
                            let kws = &kws_for_taxon;
                            s.spawn(move || {
                                let Some(reader) = registry.get_reader(&entry.pack_id) else {
                                    return Vec::new();
                                };
                                match reader.query_documents_by_title_keywords(
                                    t_slug,
                                    kws,
                                    allowed_doc_types,
                                    per_shard_limit,
                                ) {
                                    Ok(docs) => docs
                                        .into_iter()
                                        .map(|doc| {
                                            let is_qa = doc.doc_type == DocType::Qa;
                                            let card = DocCardView::from_catalog_record(entry, doc);
                                            let sort_key = clean_alpha_sort_key(&card.title);
                                            (1, is_qa, sort_key, card)
                                        })
                                        .collect(),
                                    Err(_) => Vec::new(),
                                }
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .filter_map(|h| h.join().ok())
                        .collect()
                });
                for batch in batches {
                    all_docs.extend(batch);
                }
            } else {
                let batches: Vec<(u64, Vec<(u8, bool, String, DocCardView)>)> =
                    std::thread::scope(|s| {
                        let handles: Vec<_> = tier1_entries
                            .iter()
                            .map(|entry| {
                                let registry = &state_bg.registry;
                                let t_slug = slug_bg.as_str();
                                let opts_ref = &query_opts;
                                let known = cached_count_for(entry, t_slug);
                                s.spawn(move || {
                                    let Some(reader) = registry.get_reader(&entry.pack_id) else {
                                        return (0, Vec::new());
                                    };
                                    match reader.query_documents_by_taxon_with_known_total(
                                        t_slug,
                                        opts_ref,
                                        per_source_fetch,
                                        0,
                                        known,
                                    ) {
                                        Ok((docs, pack_total)) => {
                                            let cards = docs
                                                .into_iter()
                                                .map(|doc| {
                                                    let is_qa = doc.doc_type == DocType::Qa;
                                                    let card = DocCardView::from_catalog_record(
                                                        entry, doc,
                                                    );
                                                    let sort_key =
                                                        clean_alpha_sort_key(&card.title);
                                                    (1, is_qa, sort_key, card)
                                                })
                                                .collect();
                                            (pack_total, cards)
                                        }
                                        Err(err) => {
                                            tracing::warn!(
                                                pack_id = %entry.pack_id,
                                                taxon = %t_slug,
                                                error = %err,
                                                "failed to query documents by taxon; skipping pack"
                                            );
                                            (0, Vec::new())
                                        }
                                    }
                                })
                            })
                            .collect();
                        handles
                            .into_iter()
                            .filter_map(|h| h.join().ok())
                            .collect()
                    });
                for (pack_total, cards) in batches {
                    total_count = total_count.saturating_add(pack_total);
                    all_docs.extend(cards);
                }
            }
        }

        let search_terms: Vec<String> = search_bg
            .split_whitespace()
            .take(6)
            .map(|t| t.to_ascii_lowercase())
            .collect();
        all_docs.sort_by(|a, b| compare_topic_docs(sort, &search_terms, a, b));

        let has_next =
            page < MAX_TOPIC_PAGE && all_docs.len() > offset.saturating_add(TOPIC_PAGE_SIZE);
        let docs: Vec<DocCardView> = all_docs
            .into_iter()
            .skip(offset)
            .take(TOPIC_PAGE_SIZE)
            .map(|(_, _, _, card)| card)
            .collect();

        // Put "en" first in the language dropdown if present, followed by alphabetical order.
        let mut languages: Vec<String> = Vec::with_capacity(lang_set.len());
        if lang_set.remove("en") {
            languages.push("en".to_owned());
        }
        languages.extend(lang_set);

        (
            active_profile,
            docs,
            has_next,
            total_count,
            pillar_doc_count,
            subtopic_totals,
            available_packs,
            languages,
        )
    })
    .await;

    let (
        active_profile,
        docs,
        has_next,
        total_count,
        pillar_doc_count,
        subtopic_totals,
        packs,
        languages,
    ) = match loaded {
        Ok(res) => res,
        Err(err) => {
            tracing::error!(error = %err, "blocking topic_handler task failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
        }
    };

    let subtopics: Vec<SubtopicView> = raw_subtopics
        .into_iter()
        .map(|(sub_slug, sub_title)| {
            let cnt = subtopic_totals.get(sub_slug).copied().unwrap_or(0);
            SubtopicView {
                title: sub_title,
                href: url_state.href_for_slug(sub_slug, None),
                count_label: format_count_commas(cnt),
                active: slug == sub_slug,
            }
        })
        .collect();

    let mut docs = docs;
    for card in &mut docs {
        if !card.author.is_empty() && !card.author.eq_ignore_ascii_case("unknown") {
            card.author_href = url_state.with_author(&card.author).href_for_slug(&slug, None);
        }
    }

    let has_prev = page > 1;
    let prev_page = page.saturating_sub(1).max(1);
    let next_page = page.saturating_add(1).min(MAX_TOPIC_PAGE);
    let showing_start = if docs.is_empty() { 0 } else { offset + 1 };
    let showing_end = offset + docs.len();
    let default_sort = if search_query.is_empty() {
        TopicSort::Featured
    } else {
        TopicSort::Relevance
    };
    let has_active_filters = filter != TopicFilter::Books
        || sort != default_sort
        || !selected_lang.is_empty()
        || !selected_pack.is_empty()
        || !selected_author.is_empty()
        || !selected_letter.is_empty()
        || !search_query.is_empty();

    render_template(&TopicTemplate {
        theme,
        active_profile,
        keeper_available,
        slug: slug.clone(),
        title,
        pillar_title,
        pillar_doc_count_label: format_count_commas(pillar_doc_count),
        is_subtopic,
        subtopics,
        packs,
        languages,
        docs,
        total_count,
        total_count_label: format_count_commas(total_count),
        showing_start,
        showing_end,
        active_filter: filter.as_str(),
        active_sort: topic_sort_as_str(sort),
        selected_lang,
        selected_pack,
        selected_author,
        clear_author_href: url_state.without_author().href_for_slug(&slug, None),
        search_query,
        clear_search_href: url_state.without_search().href_for_slug(&slug, None),
        has_active_filters,
        clear_filters_href: format!("/topic/{slug}"),
        pillar_href: url_state.href_for_slug(&pillar_slug, None),
        filter_articles_href: url_state
            .with_filter(TopicFilter::Articles)
            .href_for_slug(&slug, None),
        filter_all_href: url_state.with_filter(TopicFilter::All).href_for_slug(&slug, None),
        page,
        prev_href: url_state.href_for_slug(&slug, Some(prev_page)),
        next_href: url_state.href_for_slug(&slug, Some(next_page)),
        has_prev,
        has_next,
    })
}

enum ReadOutcome {
    RedirectVideo(String),
    RedirectArticle(String),
    NotFound(&'static str),
    InternalErr(PergamonError),
    Ready(Box<ReadTemplate>),
}

async fn read_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((pack_id, slug)): Path<(String, String)>,
    Query(query): Query<ReadQueryParams>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let state_bg = Arc::clone(&state);

    let res = tokio::task::spawn_blocking(move || -> ReadOutcome {
        let current = profiles_routes::current_profile(&state_bg, &headers);
        let is_signed_in = current.is_some();
        let active_profile = current.as_ref().map(|p| p.display_name.clone());
        let Some(pack) = state_bg.registry.get(&pack_id) else {
            return ReadOutcome::NotFound("Pack not found");
        };

        let doc = match pack.reader.get_document_by_slug(&slug) {
            Ok(doc) => doc,
            Err(PergamonError::NotFound(_)) => {
                if let Some((target_pack, target_slug)) =
                    resolve_wiki_link_across_packs(&state_bg.registry, &pack_id, &slug)
                {
                    return ReadOutcome::RedirectArticle(format!(
                        "/read/{}/{}",
                        percent_encode(&target_pack),
                        percent_encode(&target_slug)
                    ));
                }
                // MediaWiki redirect alias (e.g. `Franco-Soviet_pact` -> `Franco-Soviet Treaty
                // of Mutual Assistance`): when the raw path looks like an unnormalized wiki link
                // (contains uppercase, underscores, or path segments), fall back to Search
                // instead of showing a dead 404.
                let normalized = normalize_wiki_target_slug(&slug);
                if !normalized.is_empty() && normalized != slug {
                    let query_text = slug
                        .trim_start_matches('/')
                        .trim_start_matches("A/")
                        .trim_start_matches("wiki/")
                        .replace('_', " ");
                    return ReadOutcome::RedirectArticle(format!(
                        "/search?q={}",
                        percent_encode(query_text.trim())
                    ));
                }
                return ReadOutcome::NotFound("Document not found");
            }
            Err(err) => return ReadOutcome::InternalErr(err),
        };

        if doc.doc_type == DocType::Video {
            return ReadOutcome::RedirectVideo(format!(
                "/video/{}/{}",
                percent_encode(&pack_id),
                percent_encode(&slug)
            ));
        }

        let body_bytes = match pack.reader.read_document_body(&doc) {
            Ok(bytes) => bytes,
            Err(err) => return ReadOutcome::InternalErr(err),
        };
        let raw_body_html = String::from_utf8_lossy(&body_bytes);
        let stripped_body_html = strip_leading_matching_h1(&raw_body_html, &doc.title);

        let existing_progress = current.as_ref().and_then(|profile| {
            state_bg
                .library
                .list_reading_progress(&profile.profile_id, 500)
                .ok()
                .and_then(|items| {
                    items
                        .into_iter()
                        .find(|p| p.pack_id == pack.pack_id && p.slug == doc.slug)
                })
        });
        let saved_server_page: Option<usize> = existing_progress
            .as_ref()
            .and_then(|p| p.chapter_slug.as_deref())
            .and_then(|cs| cs.strip_prefix("p:"))
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|&p| p >= 1);

        let current_profile_id = current.as_ref().map(|p| p.profile_id.as_str());
        let raw_annotations = match state_bg.library.list_annotations_for_doc(
            current_profile_id.unwrap_or(""),
            &pack.pack_id,
            &doc.slug,
        ) {
            Ok(list) => list,
            Err(err) => {
                tracing::warn!(error = %err, "failed to load document annotations");
                Vec::new()
            }
        };
        let is_qa_thread = doc.doc_type == DocType::Qa;
        let is_place_view = doc.doc_type == DocType::Place
            && place_view::parse_place_metadata(doc.metadata_json.as_deref()).is_some();
        let is_tech_doc = doc.doc_type == DocType::Article
            && tech_doc::is_technical_doc(&pack.pack_id, &doc.slug, &stripped_body_html);
        let is_wiki_article = doc.doc_type == DocType::Article && !is_tech_doc;
        let mut wiki_auto_toc: Vec<wiki_article::WikiTocEntry> = Vec::new();
        let mut tech_auto_toc: Vec<tech_doc::TechTocEntry> = Vec::new();
        let mut tech_kind_label = String::new();
        let mut tech_kind_class = String::new();
        let mut tech_line_count: usize = 0;
        let mut place_coords = String::new();
        let mut place_decimal_coords = String::new();
        let mut place_elevation = String::new();
        let mut place_population = String::new();
        let mut place_country = String::new();
        let mut place_feature_label = String::new();
        let mut place_map_href = String::new();
        let mut place_search_href = String::new();
        let mut qa_score: i64 = 0;
        let mut qa_answer_count: usize = 0;
        let mut qa_has_accepted = false;
        let mut qa_tags: Vec<String> = Vec::new();
        let mut qa_toc: Vec<qa_thread::QaTocEntry> = Vec::new();
        let formatted_body_html = if doc.doc_type == DocType::Book {
            book_pager::format_book_html(&stripped_body_html)
        } else if is_tech_doc {
            let formatted = tech_doc::format_tech_doc_html(&doc.slug, &stripped_body_html);
            tech_kind_label = formatted.kind_label;
            tech_kind_class = formatted.kind_class;
            tech_line_count = formatted.line_count;
            tech_auto_toc = formatted.toc;
            formatted.body_html
        } else if is_wiki_article {
            let formatted = wiki_article::format_wiki_article_html(&stripped_body_html, &doc.title);
            wiki_auto_toc = formatted.auto_toc;
            formatted.body_html
        } else if is_place_view {
            if let Some(pm) = place_view::parse_place_metadata(doc.metadata_json.as_deref()) {
                place_coords = place_view::format_hemisphere_coords(pm.lat, pm.lon);
                place_decimal_coords = format!("{:.5}, {:.5}", pm.lat, pm.lon);
                if let Some(elev) = pm.elevation_m {
                    place_elevation = format!("{elev} m");
                }
                if let Some(pop) = pm.population
                    && pop > 0
                {
                    place_population = place_view::format_population(pop);
                }
                place_country = pm.country.clone();
                place_feature_label = place_view::feature_class_label(&pm.feature_class);
                place_map_href = place_view::build_map_href(&pm, &doc.slug);
                place_search_href = format!("/search?q={}", percent_encode(&doc.title));
            }
            String::new()
        } else if is_qa_thread {
            let qa_meta = qa_thread::parse_qa_metadata(doc.metadata_json.as_deref());
            let formatted = qa_thread::format_qa_thread_html(&stripped_body_html, qa_meta.as_ref());
            qa_score = formatted.question_score;
            qa_answer_count = qa_meta
                .as_ref()
                .map(|m| m.answer_count.max(formatted.rendered_answer_count))
                .unwrap_or(formatted.rendered_answer_count);
            qa_has_accepted = formatted.has_accepted_answer;
            if let Some(m) = qa_meta {
                qa_tags = m.tags;
            }
            qa_toc = formatted.toc;
            formatted.body_html
        } else {
            stripped_body_html
        };
        let qa_year = if is_qa_thread {
            doc.published_year
                .map(|y| y.to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let wiki_read_time = if is_wiki_article && doc.word_count > 0 {
            let mins = doc.word_count.div_ceil(220).max(1);
            format!("{mins} min read")
        } else {
            String::new()
        };
        let full_body_html = apply_inline_highlights(&formatted_body_html, &raw_annotations);
        let annotations = raw_annotations
            .into_iter()
            .map(|ann| ReaderAnnotationView::from_annotation(ann, current_profile_id))
            .collect();

        let want_full = query
            .view
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("full"));
        let explicit_page_param = query.p.is_some();
        let is_book_doc = doc.doc_type == DocType::Book;

        let mut is_book_mode = false;
        let mut has_book_pages = false;
        let mut book_page = 1usize;
        let mut book_total_pages = 1usize;
        let mut book_percent = 100u8;
        let mut book_time_left = String::new();
        let mut server_resumed = false;
        let mut heading_pages: HashMap<String, usize> = HashMap::new();
        let mut auto_toc: Vec<book_pager::BookTocEntry> = Vec::new();

        let body_html = if is_book_doc {
            let requested_page = if want_full {
                1
            } else if let Some(p) = query.p {
                p.max(1)
            } else if let Some(saved_p) = saved_server_page {
                if saved_p > 1 {
                    server_resumed = true;
                }
                saved_p
            } else {
                1
            };
            let paged = book_pager::paginate_book_html(&full_body_html, requested_page);
            if paged.total_pages >= 2 {
                has_book_pages = true;
                book_page = paged.page;
                book_total_pages = paged.total_pages;
                book_percent = paged.percent;
                book_time_left = paged.time_left_label;
                heading_pages = paged.heading_pages;
                auto_toc = paged.auto_toc;
                if want_full {
                    server_resumed = false;
                    full_body_html
                } else {
                    is_book_mode = true;
                    paged.page_html
                }
            } else {
                server_resumed = false;
                full_body_html
            }
        } else {
            full_body_html
        };

        let (is_bookmarked, reading_lists) = if let Some(ref profile) = current {
            let (mut scroll_percent, video_secs) = existing_progress
                .as_ref()
                .map(|p| (p.scroll_percent, p.video_secs))
                .unwrap_or((0, 0));
            let chapter_slug_owned = if is_book_mode && has_book_pages {
                scroll_percent = book_percent;
                Some(format!("p:{book_page}"))
            } else {
                doc.parent_doc_id.map(|_| doc.slug.clone())
            };
            if let Err(err) = state_bg.library.upsert_reading_progress(
                &profile.profile_id,
                &pack.pack_id,
                &doc.slug,
                &doc.title,
                chapter_slug_owned.as_deref(),
                scroll_percent,
                video_secs,
            ) {
                tracing::warn!(error = %err, "failed to record reading progress");
            }

            let bookmarked = state_bg
                .library
                .is_bookmarked(&profile.profile_id, &pack.pack_id, &doc.slug)
                .unwrap_or(false);
            let lists = state_bg
                .library
                .list_reading_list_names(&profile.profile_id)
                .unwrap_or_default();
            (bookmarked, lists)
        } else {
            (false, Vec::new())
        };

        let base_read_href = format!(
            "/read/{}/{}",
            percent_encode(&pack.pack_id),
            percent_encode(&doc.slug)
        );
        let mut toc: Vec<TocItemView> = doc
            .toc_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        if is_book_mode && has_book_pages && toc.len() <= 1 && auto_toc.len() > toc.len() {
            toc = auto_toc
                .into_iter()
                .map(|entry| TocItemView {
                    level: 2,
                    href: format!("{base_read_href}?p={}#{}", entry.page, entry.id),
                    id: entry.id,
                    title: unescape_html_entities(&entry.title),
                    page_num: entry.page,
                })
                .collect();
        } else if is_tech_doc && !tech_auto_toc.is_empty() {
            toc = tech_auto_toc
                .into_iter()
                .map(|entry| TocItemView {
                    level: entry.level,
                    href: format!("#{}", entry.id),
                    id: entry.id,
                    title: unescape_html_entities(&entry.title),
                    page_num: 0,
                })
                .collect();
        } else if is_wiki_article && !wiki_auto_toc.is_empty() && wiki_auto_toc.len() >= toc.len() {
            toc = wiki_auto_toc
                .into_iter()
                .map(|entry| TocItemView {
                    level: entry.level,
                    href: format!("#{}", entry.id),
                    id: entry.id,
                    title: unescape_html_entities(&entry.title),
                    page_num: 0,
                })
                .collect();
        } else {
            for item in &mut toc {
                item.title = unescape_html_entities(&item.title);
                if is_book_mode && has_book_pages {
                    let p = heading_pages.get(&item.id).copied().unwrap_or(1);
                    item.page_num = p;
                    item.href = format!("{base_read_href}?p={p}#{}", item.id);
                } else {
                    item.page_num = 0;
                    item.href = format!("#{}", item.id);
                }
            }
        }

        let book_prev_href = if is_book_mode && has_book_pages && book_page > 1 {
            format!("{base_read_href}?p={}", book_page - 1)
        } else {
            String::new()
        };
        let book_next_href = if is_book_mode && has_book_pages && book_page < book_total_pages {
            format!("{base_read_href}?p={}", book_page + 1)
        } else {
            String::new()
        };
        let book_view_href = format!("{base_read_href}?p={book_page}");
        let full_view_href = format!("{base_read_href}?view=full");
        let book_start_href = format!("{base_read_href}?p=1");
        let resumed_banner = is_book_mode
            && has_book_pages
            && book_page > 1
            && (server_resumed || query.resumed == Some(1));

        let (chapters, prev_chapter, next_chapter) = load_chapter_navigation(&pack, &doc);

        let mut taxa = pack
            .reader
            .list_document_taxa(doc.doc_id)
            .unwrap_or_default();
        if let Some(entry) = state_bg
            .registry
            .list_catalog()
            .into_iter()
            .find(|e| e.pack_id == pack.pack_id)
        {
            taxa.retain(|t| {
                let p = t.split('/').next().unwrap_or(t);
                entry.allows_pillar(p)
            });
        }

        let related = search::find_related_across_packs(
            &state_bg.registry,
            &pack_id,
            &doc,
            &taxa,
            RELATED_LIMIT,
        )
        .into_iter()
        .map(DocCardView::from)
        .collect();

        let qa_back_href = if let Some(first_taxon) = taxa.first() {
            format!("/topic/{first_taxon}?filter=qa")
        } else {
            "/".to_owned()
        };
        let tech_back_href = if let Some(first_taxon) = taxa.first() {
            format!("/topic/{first_taxon}?filter=all")
        } else {
            "/topic/computing?filter=all".to_owned()
        };
        let mut display_author = doc
            .author
            .as_deref()
            .map(unescape_html_entities)
            .unwrap_or_default();
        if is_qa_thread && qa_thread::is_synthetic_se_author(&display_author) {
            display_author.clear();
        }

        let meta = pack.reader.meta();

        ReadOutcome::Ready(Box::new(ReadTemplate {
            theme,
            active_profile,
            keeper_available,
            is_signed_in,
            is_bookmarked,
            reading_lists,
            pack_id: pack.pack_id,
            pack_title: meta.title.clone(),
            pack_license: meta.license.clone(),
            pack_root_hash: meta.root_hash.clone(),
            slug: doc.slug,
            title: unescape_html_entities(&doc.title),
            author: display_author,
            doc_type: doc.doc_type.to_string(),
            taxa,
            toc,
            chapters,
            prev_chapter,
            next_chapter,
            body_html,
            annotations,
            related,
            is_book_mode,
            is_wiki_article,
            is_qa_thread,
            is_tech_doc,
            is_place_view,
            wiki_read_time,
            tech_kind_label,
            tech_kind_class,
            tech_line_count,
            tech_back_href,
            place_coords,
            place_decimal_coords,
            place_elevation,
            place_population,
            place_country,
            place_feature_label,
            place_map_href,
            place_search_href,
            qa_score,
            qa_answer_count,
            qa_has_accepted,
            qa_tags,
            qa_year,
            qa_toc,
            qa_back_href,
            has_book_pages,
            book_page,
            book_total_pages,
            book_percent,
            book_time_left,
            book_prev_href,
            book_next_href,
            book_view_href,
            full_view_href,
            book_start_href,
            explicit_page_param,
            resumed_banner,
            server_resumed,
        }))
    })
    .await;

    match res {
        Ok(ReadOutcome::Ready(tmpl)) => render_template(tmpl.as_ref()),
        Ok(ReadOutcome::RedirectVideo(target)) | Ok(ReadOutcome::RedirectArticle(target)) => {
            Redirect::to(&target).into_response()
        }
        Ok(ReadOutcome::NotFound(msg)) => not_found_response(msg),
        Ok(ReadOutcome::InternalErr(err)) => internal_error_response(&err),
        Err(err) => {
            tracing::error!(error = %err, "blocking read_handler task failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
        }
    }
}

/// Normalizes a raw relative MediaWiki/ZIM link target (e.g. `General_relativity`,
/// `Princeton,_New_Jersey`, `A/Pandemic_H1N1/09_virus`) into Pergamon's lowercase
/// kebab-case slug format (matching `pergamon_build::builder::slugify`).
fn normalize_wiki_target_slug(raw: &str) -> String {
    let mut s = raw.trim();
    loop {
        if let Some(rest) = s.strip_prefix('/') {
            s = rest;
        } else if let Some(rest) = s.strip_prefix("../") {
            s = rest;
        } else if let Some(rest) = s.strip_prefix("./") {
            s = rest;
        } else if let Some(rest) = s.strip_prefix("A/") {
            s = rest;
        } else if let Some(rest) = s.strip_prefix("wiki/") {
            s = rest;
        } else {
            break;
        }
    }
    if let Some(stripped) = s.strip_suffix(".html").or_else(|| s.strip_suffix(".htm")) {
        s = stripped;
    }
    let mut out = String::with_capacity(s.len());
    let mut prev_dash = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn wiki_pack_family(pack_id: &str) -> &str {
    if let Some((prefix, suffix)) = pack_id.rsplit_once('-')
        && !prefix.is_empty()
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
    {
        return prefix;
    }
    pack_id
}

/// Resolves an unnormalized or cross-shard wiki link (`General_relativity`,
/// `ETH_Zurich`, `Princeton,_New_Jersey`) across the current pack, its sibling
/// shards (in parallel), and other mounted article packs using O(log N) slug
/// index lookups.
fn resolve_wiki_link_across_packs(
    registry: &PackRegistry,
    current_pack_id: &str,
    raw_slug: &str,
) -> Option<(String, String)> {
    let cand_slug = normalize_wiki_target_slug(raw_slug);
    if cand_slug.is_empty() {
        return None;
    }

    // 1. Check current pack with normalized slug first.
    if cand_slug != raw_slug
        && let Some(reader) = registry.get_reader(current_pack_id)
        && let Ok(doc) = reader.get_document_by_slug(&cand_slug)
    {
        return Some((current_pack_id.to_owned(), doc.slug));
    }

    let current_family = wiki_pack_family(current_pack_id);
    let mut sibling_ids: Vec<String> = Vec::new();
    let mut other_article_ids: Vec<String> = Vec::new();
    for entry in registry.list_catalog() {
        if entry.pack_id == current_pack_id {
            continue;
        }
        if wiki_pack_family(&entry.pack_id) == current_family {
            sibling_ids.push(entry.pack_id);
        } else if entry.has_any_doc_type(&[DocType::Article]) {
            other_article_ids.push(entry.pack_id);
        }
    }

    let probe_parallel = |pack_ids: &[String]| -> Option<(String, String)> {
        if pack_ids.is_empty() {
            return None;
        }
        let slug_ref = cand_slug.as_str();
        let found: Vec<Option<(String, String)>> = std::thread::scope(|s| {
            let handles: Vec<_> = pack_ids
                .iter()
                .map(|pid| {
                    s.spawn(move || {
                        let reader = registry.get_reader(pid)?;
                        let doc = reader.get_document_by_slug(slug_ref).ok()?;
                        Some((pid.clone(), doc.slug))
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().ok())
                .collect()
        });
        found.into_iter().flatten().next()
    };

    // 2. Check sibling shards in parallel (e.g. wikipedia-en-01..20).
    if let Some(hit) = probe_parallel(&sibling_ids) {
        return Some(hit);
    }

    // 3. Check other mounted article packs in parallel (e.g. wikimed -> wikipedia).
    probe_parallel(&other_article_ids)
}

async fn asset_handler(
    State(state): State<Arc<AppState>>,
    Path((pack_id, raw_path)): Path<(String, String)>,
) -> Response {
    let asset_path = raw_path.trim_start_matches('/').to_owned();
    let registry = state.registry.clone();
    let asset_path_bg = asset_path.clone();

    let fetched = tokio::task::spawn_blocking(move || {
        let Some(reader) = registry.get_reader(&pack_id) else {
            return Ok::<_, PergamonError>(None);
        };
        reader.get_asset_by_path(&asset_path_bg).map(Some)
    })
    .await;

    match fetched {
        Ok(Ok(Some((mime, bytes)))) => {
            let normalized = mime
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();

            let mut response = (StatusCode::OK, bytes).into_response();
            let headers = response.headers_mut();
            headers.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=86400, immutable"),
            );

            if normalized == "image/svg+xml" {
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("image/svg+xml"),
                );
                headers.insert(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static(SANDBOX_ASSET_CSP),
                );
            } else if let Some(safe_ct) = allowlisted_inline_asset_mime(&normalized) {
                headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(safe_ct));
            } else {
                // Unknown, HTML, XML, or script MIME types are forced to download inside a sandbox.
                let safe_name = sanitize_asset_filename(&asset_path);
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/octet-stream"),
                );
                if let Ok(disp) =
                    HeaderValue::from_str(&format!("attachment; filename=\"{safe_name}\""))
                {
                    headers.insert(header::CONTENT_DISPOSITION, disp);
                }
                headers.insert(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static(SANDBOX_ASSET_CSP),
                );
            }

            response
        }
        Ok(Ok(None)) => not_found_response("Pack not found"),
        Ok(Err(PergamonError::NotFound(_))) => not_found_response("Asset not found"),
        Ok(Err(err)) => internal_error_response(&err),
        Err(err) => {
            tracing::error!(error = %err, "blocking asset_handler task failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
        }
    }
}

fn allowlisted_inline_asset_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        "image/avif" => Some("image/avif"),
        "image/x-icon" | "image/vnd.microsoft.icon" => Some("image/x-icon"),
        "font/woff2" => Some("font/woff2"),
        "font/woff" => Some("font/woff"),
        "font/ttf" => Some("font/ttf"),
        "text/css" => Some("text/css; charset=utf-8"),
        "audio/mpeg" => Some("audio/mpeg"),
        "audio/ogg" => Some("audio/ogg"),
        "video/mp4" => Some("video/mp4"),
        "video/webm" => Some("video/webm"),
        "application/pdf" => Some("application/pdf"),
        _ => None,
    }
}

fn sanitize_asset_filename(path: &str) -> String {
    let base = path.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|&c| c.is_ascii() && !c.is_control() && c != '"' && c != '\\' && c != ';')
        .take(128)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "asset.bin".to_owned()
    } else {
        trimmed.to_owned()
    }
}

enum ExportOutcome {
    RedirectVideo(String),
    NotFound(&'static str),
    InternalErr(PergamonError),
    Ready { safe_slug: String, html: String },
}

async fn export_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((pack_id, slug)): Path<(String, String)>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let registry = state.registry.clone();

    let res = tokio::task::spawn_blocking(move || -> ExportOutcome {
        let Some(pack) = registry.get(&pack_id) else {
            return ExportOutcome::NotFound("Pack not found");
        };

        let doc = match pack.reader.get_document_by_slug(&slug) {
            Ok(doc) => doc,
            Err(PergamonError::NotFound(_)) => {
                return ExportOutcome::NotFound("Document not found");
            }
            Err(err) => return ExportOutcome::InternalErr(err),
        };

        if doc.doc_type == DocType::Video {
            return ExportOutcome::RedirectVideo(format!(
                "/video/{}/{}",
                percent_encode(&pack_id),
                percent_encode(&slug)
            ));
        }

        let body_bytes = match pack.reader.read_document_body(&doc) {
            Ok(bytes) => bytes,
            Err(err) => return ExportOutcome::InternalErr(err),
        };
        let raw_body_html = String::from_utf8_lossy(&body_bytes);
        let stripped = strip_leading_matching_h1(&raw_body_html, &doc.title);
        let inlined_body = inline_field_sheet_assets(
            &stripped,
            &pack.pack_id,
            &pack.reader,
            MAX_FIELD_SHEET_INLINE_BYTES,
        );

        let meta = pack.reader.meta();
        let html = build_field_sheet_html(theme, meta, &doc, &inlined_body);
        let safe_slug = sanitize_filename_segment(&doc.slug);

        ExportOutcome::Ready { safe_slug, html }
    })
    .await;

    match res {
        Ok(ExportOutcome::Ready { safe_slug, html }) => {
            let disposition = format!("attachment; filename=\"{safe_slug}-field-sheet.html\"");
            let disposition_header = HeaderValue::from_str(&disposition).unwrap_or_else(|_| {
                HeaderValue::from_static("attachment; filename=\"pergamon-field-sheet.html\"")
            });

            (
                StatusCode::OK,
                [
                    (
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("text/html; charset=utf-8"),
                    ),
                    (header::CONTENT_DISPOSITION, disposition_header),
                ],
                html,
            )
                .into_response()
        }
        Ok(ExportOutcome::RedirectVideo(target)) => Redirect::to(&target).into_response(),
        Ok(ExportOutcome::NotFound(msg)) => not_found_response(msg),
        Ok(ExportOutcome::InternalErr(err)) => internal_error_response(&err),
        Err(err) => {
            tracing::error!(error = %err, "blocking export_handler task failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
        }
    }
}

async fn archival_css_handler() -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/css; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=86400"),
            ),
        ],
        ARCHIVAL_CSS,
    )
        .into_response()
}

const READER_JS: &str = include_str!("../static/reader.js");

async fn reader_js_handler() -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/javascript; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=86400"),
            ),
        ],
        READER_JS,
    )
        .into_response()
}

async fn logo_svg_handler() -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("image/svg+xml; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=86400"),
            ),
        ],
        LOGO_SVG,
    )
        .into_response()
}

async fn manrope_font_handler() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("font/woff2")),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            ),
        ],
        MANROPE_700_WOFF2,
    )
        .into_response()
}

async fn theme_handler(headers: HeaderMap, Query(params): Query<ThemeQueryParams>) -> Response {
    let theme = Theme::parse(&params.mode).unwrap_or_default();
    let target = safe_same_origin_redirect(&headers);
    let mut response = Redirect::to(&target).into_response();
    if let Ok(cookie_val) = HeaderValue::from_str(&theme.set_cookie_header_value()) {
        response
            .headers_mut()
            .insert(header::SET_COOKIE, cookie_val);
    }
    response
}

async fn captive_probe_204_handler(headers: HeaderMap) -> Response {
    if is_external_captive_host(&headers) {
        return captive_portal_redirect();
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn captive_probe_html_handler(headers: HeaderMap) -> Response {
    if is_external_captive_host(&headers) {
        return captive_portal_redirect();
    }
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )],
        "Success",
    )
        .into_response()
}

fn is_external_captive_host(headers: &HeaderMap) -> bool {
    let Some(raw_host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let trimmed = raw_host.trim();
    if trimmed.is_empty() {
        return false;
    }
    let host_only = if trimmed.starts_with('[') {
        trimmed
            .find(']')
            .map(|end| &trimmed[..=end])
            .unwrap_or(trimmed)
    } else {
        trimmed.split(':').next().unwrap_or(trimmed)
    };
    let host_clean = host_only.trim_end_matches('.');
    !matches!(
        host_clean.to_ascii_lowercase().as_str(),
        "pergamon.local" | "127.0.0.1" | "localhost" | "10.42.0.1" | "[::1]"
    )
}

fn captive_portal_redirect() -> Response {
    let mut resp = (StatusCode::FOUND, "Redirecting to Pergamon").into_response();
    resp.headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static("/"));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn admin_handler(
    State(state): State<Arc<AppState>>,
    security: Option<Extension<Arc<SecurityState>>>,
    headers: HeaderMap,
    Query(query): Query<AdminQueryParams>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let admin_auth_enabled = security
        .as_ref()
        .is_some_and(|Extension(sec)| sec.has_admin_token());
    let is_authenticated = security
        .as_ref()
        .is_none_or(|Extension(sec)| sec.is_admin_authenticated(&headers));

    let state_bg = Arc::clone(&state);
    let headers_bg = headers.clone();
    let active_profile = tokio::task::spawn_blocking(move || {
        profiles_routes::active_profile_name(&state_bg, &headers_bg)
    })
    .await
    .ok()
    .flatten();

    if admin_auth_enabled && !is_authenticated {
        let admin_error = match query.error.as_deref() {
            Some("invalid_token") => {
                Some("Invalid administrator token. Please try again.".to_owned())
            }
            _ => None,
        };
        return render_template(&AdminTemplate {
            theme,
            active_profile,
            keeper_available,
            admin_locked: true,
            admin_auth_enabled: true,
            admin_error,
            pack_count: 0,
            open_handles: 0,
            max_open_packs: 0,
            total_documents: 0,
            profile: String::new(),
            rss_mb: String::new(),
            disk_space: String::new(),
            packs_dir: String::new(),
            packs: Vec::new(),
            models_dir: String::new(),
            models: Vec::new(),
            model_msg: None,
            sync_msg: None,
        });
    }

    let catalog = state.registry.list_catalog();
    let total_documents = state.registry.total_documents();
    let open_handles = state.registry.open_handle_count();
    let max_open_packs = state.registry.max_open_packs();
    let sync_msg = sanitize_admin_msg(query.sync_msg);
    let model_msg = sanitize_admin_msg(query.model_msg);
    let verified_file = sanitize_admin_msg(query.verified_file);
    let verified_state = sanitize_admin_msg(query.verified_state);

    let packs = catalog
        .iter()
        .map(|entry| AdminPackView {
            pack_id: entry.pack_id.clone(),
            title: entry.meta.title.clone(),
            document_count: entry.meta.document_count,
            size_human: format_bytes_human(entry.file_size_bytes),
            media_tier: entry.meta.media_tier.to_string(),
            license: entry.meta.license.clone(),
            root_hash_short: shorten_hash(&entry.meta.root_hash),
        })
        .collect();

    let models_dir_path = state.config.storage.models_dir.clone();
    let models_dir = models_dir_path.display().to_string();
    let packs_dir_path = state.registry.packs_dir().to_path_buf();
    let packs_dir = packs_dir_path.display().to_string();

    let (detected_models, disk_space, rss_mb) = tokio::task::spawn_blocking(move || {
        let models = match scan_models_dir(&models_dir_path) {
            Ok(list) => list,
            Err(err) => {
                tracing::warn!(error = %err, "failed to scan offline models directory");
                Vec::new()
            }
        };
        let models_with_cache: Vec<(DetectedModel, Option<&'static str>)> = models
            .into_iter()
            .map(|m| {
                let cached = lookup_cached_gguf_verify(&models_dir_path, &m);
                (m, cached)
            })
            .collect();
        let disk = read_disk_space_summary(&packs_dir_path);
        let rss = read_process_rss_mb();
        (models_with_cache, disk, rss)
    })
    .await
    .unwrap_or_else(|_| (Vec::new(), "n/a".to_owned(), "n/a".to_owned()));

    let models = detected_models
        .into_iter()
        .map(|(m, cached)| {
            AdminModelView::from_detected(
                m,
                verified_file.as_deref(),
                verified_state.as_deref(),
                cached,
            )
        })
        .collect();

    render_template(&AdminTemplate {
        theme,
        active_profile,
        keeper_available,
        admin_locked: false,
        admin_auth_enabled,
        admin_error: None,
        pack_count: catalog.len(),
        open_handles,
        max_open_packs,
        total_documents,
        profile: state.config.profile.to_string(),
        rss_mb,
        disk_space,
        packs_dir,
        packs,
        models_dir,
        models,
        model_msg,
        sync_msg,
    })
}

async fn admin_login_handler(
    security: Option<Extension<Arc<SecurityState>>>,
    Form(form): Form<AdminLoginForm>,
) -> Response {
    let Some(Extension(sec)) = security else {
        return Redirect::to("/admin").into_response();
    };
    if !sec.has_admin_token() {
        return Redirect::to("/admin").into_response();
    }
    if let Some(remaining) = sec.admin_cooldown_remaining() {
        let secs = remaining.as_secs().max(1);
        let mut resp = (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many failed admin login attempts. Please wait and try again.",
        )
            .into_response();
        if let Ok(val) = HeaderValue::from_str(&secs.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, val);
        }
        return resp;
    }
    if sec.verify_admin_token_value(&form.admin_token) {
        sec.record_admin_auth_success();
        let mut resp = Redirect::to("/admin").into_response();
        if let Some(cookie) = sec.build_admin_set_cookie() {
            resp.headers_mut().append(header::SET_COOKIE, cookie);
        }
        resp
    } else {
        sec.record_admin_auth_failure();
        Redirect::to("/admin?error=invalid_token").into_response()
    }
}

async fn admin_logout_handler() -> Response {
    let mut resp = Redirect::to("/admin").into_response();
    resp.headers_mut().append(
        header::SET_COOKIE,
        SecurityState::build_admin_clear_cookie(),
    );
    resp
}

async fn admin_models_verify_handler(
    State(state): State<Arc<AppState>>,
    gate: Option<Extension<HeavyIoGate>>,
    Form(form): Form<VerifyModelForm>,
) -> Response {
    let _permit = match gate {
        Some(Extension(g)) => g.acquire().await,
        None => None,
    };

    let filename = form.filename.trim().to_owned();
    let models_dir = state.config.storage.models_dir.clone();

    let outcome = tokio::task::spawn_blocking(move || -> (String, String) {
        let models = match scan_models_dir(&models_dir) {
            Ok(list) => list,
            Err(err) => {
                return (
                    String::new(),
                    format!("Failed to scan models directory: {err}"),
                );
            }
        };
        let Some(model) = models.into_iter().find(|m| m.filename == filename) else {
            return (
                String::new(),
                format!("Model '{filename}' was not found in the models directory."),
            );
        };

        let cache_key = gguf_cache_key(&models_dir, &model);
        if let Some(key) = cache_key.as_ref()
            && let Some(cached_digest) = gguf_verify_cache()
                .lock()
                .ok()
                .and_then(|map| map.get(key).cloned())
        {
            let (state, msg) = classify_model_digest(&model, &cached_digest);
            return (state.to_owned(), msg);
        }

        let digest = match verify_model_blake3(&model) {
            Ok((digest, _)) => digest,
            Err(err) => {
                return (
                    String::new(),
                    format!("Failed to verify {}: {err}", model.filename),
                );
            }
        };

        if let Some(key) = cache_key
            && let Ok(mut map) = gguf_verify_cache().lock()
        {
            if map.len() >= MAX_GGUF_VERIFY_CACHE_ENTRIES && !map.contains_key(&key) {
                map.clear();
            }
            map.insert(key, digest.clone());
        }

        let (state, msg) = classify_model_digest(&model, &digest);
        (state.to_owned(), msg)
    })
    .await;

    let (verified_state, msg) = match outcome {
        Ok(res) => res,
        Err(err) => (
            String::new(),
            format!("Model verification task failed: {err}"),
        ),
    };

    let target = if verified_state.is_empty() {
        format!("/admin?model_msg={}", percent_encode(&msg))
    } else {
        format!(
            "/admin?verified_file={}&verified_state={}&model_msg={}",
            percent_encode(form.filename.trim()),
            percent_encode(&verified_state),
            percent_encode(&msg)
        )
    };
    Redirect::to(&target).into_response()
}

fn classify_model_digest(model: &DetectedModel, digest: &str) -> (&'static str, String) {
    match model
        .expected_blake3
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(expected) if digest.eq_ignore_ascii_case(expected) => (
            "ok",
            format!(
                "Verified {}: BLAKE3 matches manifest ({}).",
                model.filename,
                shorten_hash(digest)
            ),
        ),
        Some(_) => (
            "mismatch",
            format!(
                "FAILED verification for {}: BLAKE3 mismatch (computed {}).",
                model.filename,
                shorten_hash(digest)
            ),
        ),
        None => (
            "computed",
            format!(
                "Computed BLAKE3 for {}: {} (no expected_blake3 in sidecar .toml manifest).",
                model.filename, digest
            ),
        ),
    }
}

fn gguf_cache_key(models_dir: &FsPath, model: &DetectedModel) -> Option<GgufVerifyCacheKey> {
    let meta = std::fs::metadata(&model.path).ok()?;
    let modified = meta.modified().ok();
    Some((
        models_dir.to_path_buf(),
        model.filename.clone(),
        model.size_bytes,
        modified,
    ))
}

fn lookup_cached_gguf_verify(models_dir: &FsPath, model: &DetectedModel) -> Option<&'static str> {
    let key = gguf_cache_key(models_dir, model)?;
    let digest = gguf_verify_cache()
        .lock()
        .ok()
        .and_then(|map| map.get(&key).cloned())?;
    let (state, _) = classify_model_digest(model, &digest);
    Some(state)
}

fn sanitize_admin_msg(raw: Option<String>) -> Option<String> {
    raw.and_then(|value| {
        let cleaned: String = value
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(300)
            .collect();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

async fn admin_rescan_handler(
    State(state): State<Arc<AppState>>,
    gate: Option<Extension<HeavyIoGate>>,
) -> Response {
    let _permit = match gate {
        Some(Extension(g)) => g.acquire().await,
        None => None,
    };
    let registry = state.registry.clone();
    match tokio::task::spawn_blocking(move || registry.rescan()).await {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => tracing::error!(error = %err, "manual pack rescan failed"),
        Err(err) => tracing::error!(error = %err, "blocking pack rescan task panicked"),
    }
    Redirect::to("/admin").into_response()
}

async fn health_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let packs = state.registry.pack_count();
    let documents = state.registry.total_documents();
    Json(json!({
        "status": "ok",
        "packs": packs,
        "documents": documents,
    }))
}

fn render_template<T: Template>(tmpl: &T) -> Response {
    match tmpl.render() {
        Ok(html) => (StatusCode::OK, Html(html)).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "template render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

fn not_found_response(message: &'static str) -> Response {
    (StatusCode::NOT_FOUND, message).into_response()
}

fn internal_error_response(err: &PergamonError) -> Response {
    tracing::error!(error = %err, "request handler error");
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
}

pub(crate) fn theme_from_headers(headers: &HeaderMap) -> Theme {
    let combined = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join("; ");
    if combined.is_empty() {
        Theme::default()
    } else {
        Theme::from_cookie_header(Some(&combined))
    }
}

fn non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn resolve_topic_metadata(
    slug: &str,
) -> (
    String,
    String,
    String,
    String,
    bool,
    Vec<(&'static str, &'static str)>,
) {
    if let Some(pillar) = find_pillar(slug) {
        let subtopics = pillar
            .subtopics
            .iter()
            .map(|s| (s.slug, s.title))
            .collect();
        return (
            pillar.title.to_owned(),
            pillar.description.to_owned(),
            pillar.slug.to_owned(),
            pillar.title.to_owned(),
            false,
            subtopics,
        );
    }

    for pillar in CIVILIZATION_PILLARS {
        if let Some(sub) = pillar.subtopics.iter().find(|s| s.slug == slug) {
            let subtopics = pillar
                .subtopics
                .iter()
                .map(|s| (s.slug, s.title))
                .collect();
            return (
                sub.title.to_owned(),
                format!("{} · {}", pillar.title, pillar.description),
                pillar.slug.to_owned(),
                pillar.title.to_owned(),
                true,
                subtopics,
            );
        }
    }

    (
        slug.to_owned(),
        String::new(),
        slug.to_owned(),
        slug.to_owned(),
        false,
        Vec::new(),
    )
}

fn load_chapter_navigation(
    pack: &MountedPack,
    doc: &DocumentRecord,
) -> (
    Vec<ChapterLinkView>,
    Option<ChapterLinkView>,
    Option<ChapterLinkView>,
) {
    if let Some(parent_id) = doc.parent_doc_id {
        let siblings = pack
            .reader
            .list_child_documents(parent_id)
            .unwrap_or_default();
        let pos = siblings.iter().position(|c| c.doc_id == doc.doc_id);
        let prev = pos
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| siblings.get(i))
            .map(ChapterLinkView::from_record);
        let next = pos
            .and_then(|i| i.checked_add(1))
            .and_then(|i| siblings.get(i))
            .map(ChapterLinkView::from_record);
        let chapters = siblings.iter().map(ChapterLinkView::from_record).collect();
        (chapters, prev, next)
    } else {
        let children = pack
            .reader
            .list_child_documents(doc.doc_id)
            .unwrap_or_default();
        let next = children.first().map(ChapterLinkView::from_record);
        let chapters = children.iter().map(ChapterLinkView::from_record).collect();
        (chapters, None, next)
    }
}

/// Rewrites `/asset/{pack_id}/{asset_path}` and relative pack asset URLs inside `<img src>`
/// and `<image href|xlink:href>` tags into `data:<mime>;base64,...` URIs for 100% offline
/// standalone field sheets, bounded by `max_total_bytes` (8 MiB of encoded `data:` URI bytes).
fn inline_field_sheet_assets(
    body_html: &str,
    pack_id: &str,
    reader: &PackReader,
    max_total_bytes: usize,
) -> String {
    let mut inlined_bytes = 0usize;
    let mut out = String::with_capacity(body_html.len() + 256);
    let mut cursor = 0usize;
    let bytes = body_html.as_bytes();
    let len = body_html.len();

    while cursor < len {
        let Some(rel_lt) = body_html[cursor..].find('<') else {
            out.push_str(&body_html[cursor..]);
            break;
        };
        let tag_start = cursor + rel_lt;
        out.push_str(&body_html[cursor..tag_start]);

        // Skip HTML comments verbatim.
        if body_html[tag_start..].starts_with("<!--") {
            if let Some(rel_end) = body_html[tag_start + 4..].find("-->") {
                let end = tag_start + 4 + rel_end + 3;
                out.push_str(&body_html[tag_start..end]);
                cursor = end;
                continue;
            }
            out.push_str(&body_html[tag_start..]);
            break;
        }

        // Only treat `<` as a tag opener when followed by an ASCII letter, `/`, `!`, or `?`.
        let valid_tag_start = bytes
            .get(tag_start + 1)
            .is_some_and(|b| b.is_ascii_alphabetic() || matches!(*b, b'/' | b'!' | b'?'));
        if !valid_tag_start {
            out.push('<');
            cursor = tag_start + 1;
            continue;
        }

        let Some(tag_end) = find_html_tag_end(body_html, tag_start) else {
            out.push_str(&body_html[tag_start..]);
            break;
        };

        let tag = &body_html[tag_start..=tag_end];
        if is_tag_named(tag, "script") {
            let end = skip_raw_text_block(body_html, tag_end + 1, "</script");
            out.push_str(&body_html[tag_start..end]);
            cursor = end;
            continue;
        }
        if is_tag_named(tag, "style") {
            let end = skip_raw_text_block(body_html, tag_end + 1, "</style");
            out.push_str(&body_html[tag_start..end]);
            cursor = end;
            continue;
        }

        if is_tag_named(tag, "img") {
            let rewritten = rewrite_tag_asset_attr(
                tag,
                true,
                pack_id,
                reader,
                &mut inlined_bytes,
                max_total_bytes,
            );
            out.push_str(&rewritten);
        } else if is_tag_named(tag, "image") {
            let rewritten = rewrite_tag_asset_attr(
                tag,
                false,
                pack_id,
                reader,
                &mut inlined_bytes,
                max_total_bytes,
            );
            out.push_str(&rewritten);
        } else {
            out.push_str(tag);
        }
        cursor = tag_end + 1;
    }

    out
}

fn skip_raw_text_block(html: &str, after_open: usize, close_prefix: &str) -> usize {
    let bytes = html.as_bytes();
    let needle = close_prefix.as_bytes();
    let mut i = after_open;
    while i + needle.len() <= bytes.len() {
        if bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let next = bytes.get(i + needle.len()).copied();
            if next.is_some_and(|b| b == b'>' || b.is_ascii_whitespace() || b == b'/')
                && let Some(rel_gt) = html[i + needle.len()..].find('>')
            {
                return i + needle.len() + rel_gt + 1;
            }
        }
        i += 1;
    }
    html.len()
}

fn is_tag_named(tag: &str, expected: &str) -> bool {
    let bytes = tag.as_bytes();
    let end = 1 + expected.len();
    tag.get(1..end)
        .is_some_and(|s| s.eq_ignore_ascii_case(expected))
        && bytes
            .get(end)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
}

fn find_html_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn rewrite_tag_asset_attr(
    tag: &str,
    is_img_tag: bool,
    pack_id: &str,
    reader: &PackReader,
    inlined_bytes: &mut usize,
    max_total_bytes: usize,
) -> String {
    let bytes = tag.as_bytes();
    let len = bytes.len();
    let mut i = 1usize;
    while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/' {
        i += 1;
    }

    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len || bytes[i] == b'>' {
            break;
        }
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let attr_name = &tag[name_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let (val_start, val_end) = if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let s = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                let e = i;
                if i < len {
                    i += 1;
                }
                (s, e)
            } else {
                let s = i;
                while i < len
                    && !bytes[i].is_ascii_whitespace()
                    && bytes[i] != b'>'
                    && !(bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'>'))
                {
                    i += 1;
                }
                (s, i)
            };

            let target_attr = if is_img_tag {
                attr_name.eq_ignore_ascii_case("src")
            } else {
                attr_name.eq_ignore_ascii_case("href")
                    || attr_name.eq_ignore_ascii_case("xlink:href")
            };

            if target_attr {
                let raw_url = tag[val_start..val_end].trim();
                if let Some(asset_path) = resolve_pack_asset_path(raw_url, pack_id)
                    && let Ok((mime, asset_bytes)) = reader.get_asset_by_path(&asset_path)
                    && let Some(safe_img_mime) =
                        inlineable_field_sheet_image_mime(&mime, is_img_tag)
                    && (safe_img_mime != "image/svg+xml" || is_safe_field_sheet_svg(&asset_bytes))
                {
                    let data_uri_len = "data:".len()
                        + safe_img_mime.len()
                        + ";base64,".len()
                        + asset_bytes.len().div_ceil(3).saturating_mul(4);
                    if inlined_bytes.saturating_add(data_uri_len) <= max_total_bytes {
                        *inlined_bytes = inlined_bytes.saturating_add(data_uri_len);
                        let b64 = encode_base64(&asset_bytes);
                        let data_uri = format!("data:{safe_img_mime};base64,{b64}");
                        replacements.push((val_start, val_end, data_uri));
                    }
                }
            }
        }
    }

    if replacements.is_empty() {
        return tag.to_owned();
    }

    let mut out = String::with_capacity(tag.len() + 256);
    let mut last = 0usize;
    for (s, e, rep) in replacements {
        out.push_str(&tag[last..s]);
        out.push_str(&rep);
        last = e;
    }
    out.push_str(&tag[last..]);
    out
}

fn resolve_pack_asset_path(raw_url: &str, pack_id: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clean = trimmed.split(['?', '#']).next().unwrap_or("").trim();
    if clean.is_empty() || clean.contains('\\') {
        return None;
    }

    let prefix = format!("/asset/{pack_id}/");
    let candidate = if let Some(rest) = clean.strip_prefix(&prefix) {
        rest
    } else {
        // Skip external schemes, data URIs, anchors, or other root-relative app paths.
        if clean.starts_with('/') || clean.starts_with('#') || clean.contains(':') {
            return None;
        }
        clean.strip_prefix("./").unwrap_or(clean)
    };

    if candidate.is_empty()
        || candidate
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }

    Some(candidate.to_owned())
}

fn inlineable_field_sheet_image_mime(mime: &str, allow_svg: bool) -> Option<&'static str> {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        "image/svg+xml" if allow_svg => Some("image/svg+xml"),
        _ => None,
    }
}

/// Rejects SVG payloads containing active scripting, embedded HTML/objects, event handlers,
/// or executable URI schemes before base64 inlining into a standalone field sheet.
fn is_safe_field_sheet_svg(bytes: &[u8]) -> bool {
    let Ok(raw) = std::str::from_utf8(bytes) else {
        return false;
    };
    let lower = raw.to_ascii_lowercase();

    for forbidden in [
        "<script",
        "<foreignobject",
        "<iframe",
        "<object",
        "<embed",
        "javascript:",
        "vbscript:",
        "data:text/html",
    ] {
        if lower.contains(forbidden) {
            return false;
        }
    }

    // Check ASCII-whitespace/control-stripped text for obfuscated URI schemes
    // (e.g. `java\tscript:` or `java&#x0a;script:`).
    let compact: String = lower
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && !c.is_ascii_control())
        .collect();
    if compact.contains("javascript:")
        || compact.contains("vbscript:")
        || compact.contains("data:text/html")
    {
        return false;
    }

    // Reject inline `on*=` event handler attributes inside tags (e.g. `onload=`, `onclick =`).
    let b = lower.as_bytes();
    let mut i = 0usize;
    while i + 4 <= b.len() {
        if (b[i].is_ascii_whitespace() || b[i] == b'/')
            && b.get(i + 1) == Some(&b'o')
            && b.get(i + 2) == Some(&b'n')
            && b.get(i + 3).is_some_and(|c| c.is_ascii_alphabetic())
        {
            let mut j = i + 3;
            while j < b.len() && b[j].is_ascii_alphabetic() {
                j += 1;
            }
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if b.get(j) == Some(&b'=') {
                return false;
            }
        }
        i += 1;
    }

    true
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let b2 = chunk.get(2).copied().map(u32::from).unwrap_or(0);
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn build_field_sheet_html(
    theme: Theme,
    meta: &pergamon_core::pack::types::PackMeta,
    doc: &DocumentRecord,
    body_html: &str,
) -> String {
    let title = escape_html(&doc.title);
    let author = doc.author.as_deref().map(escape_html).unwrap_or_default();
    let pack_title = escape_html(&meta.title);
    let pack_id = escape_html(&meta.pack_id);
    let license = escape_html(&meta.license);
    let root_hash = escape_html(&meta.root_hash);
    let doc_type = escape_html(&doc.doc_type.to_string());
    let theme_cls = theme.css_class();

    let mut out = String::with_capacity(ARCHIVAL_CSS.len() + body_html.len() + 1024);
    let _ = write!(
        out,
        "<!DOCTYPE html>\n\
         <html lang=\"en\" class=\"{theme_cls}\">\n\
         <head>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline';\">\n\
         <title>{title} · Pergamon Field Sheet</title>\n\
         <style>{ARCHIVAL_CSS}</style>\n\
         </head>\n\
         <body class=\"{theme_cls}\">\n\
         <main class=\"site-main\">\n\
         <header>\n\
         <h1 class=\"reader-title\">{title}</h1>\n\
         <p class=\"reader-byline\">",
    );
    if !author.is_empty() {
        let _ = write!(out, "{author} &middot; ");
    }
    let _ = write!(
        out,
        "<span class=\"badge\">{pack_title}</span> \
         <span class=\"badge badge-doctype\">{doc_type}</span>\n\
         </p>\n\
         </header>\n\
         <article class=\"prose\">{body_html}</article>\n\
         </main>\n\
         <footer class=\"site-footer\">\n\
         <p>Pergamon Field Sheet &middot; {pack_title} ({pack_id}) &middot; License: {license} &middot; Root: <code>{root_hash}</code></p>\n\
         </footer>\n\
         </body>\n\
         </html>\n"
    );
    out
}

fn escape_html(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn strip_leading_matching_h1(body_html: &str, doc_title: &str) -> String {
    let trimmed = body_html.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("<h1") {
        return body_html.to_owned();
    }
    let Some(after_h1_prefix) = lower.as_bytes().get(3) else {
        return body_html.to_owned();
    };
    if !matches!(after_h1_prefix, b'>' | b' ' | b'\t' | b'\n' | b'\r') {
        return body_html.to_owned();
    }
    let Some(open_end) = trimmed.find('>') else {
        return body_html.to_owned();
    };
    let rest_after_open = &trimmed[open_end + 1..];
    let rest_lower = rest_after_open.to_ascii_lowercase();
    let Some(close_start) = rest_lower.find("</h1>") else {
        return body_html.to_owned();
    };
    let inner_html = &rest_after_open[..close_start];
    if normalize_heading_text(inner_html) == normalize_heading_text(doc_title) {
        rest_after_open[close_start + 5..].trim_start().to_owned()
    } else {
        body_html.to_owned()
    }
}

fn normalize_heading_text(input: &str) -> String {
    let mut plain = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => plain.push(ch),
            _ => {}
        }
    }
    let decoded = plain
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    decoded
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn sanitize_filename_segment(slug: &str) -> String {
    let cleaned: String = slug
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "document".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            b' ' => out.push_str("%20"),
            b => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

fn safe_same_origin_redirect(headers: &HeaderMap) -> String {
    let Some(referer) = headers.get(header::REFERER).and_then(|v| v.to_str().ok()) else {
        return "/".to_owned();
    };
    let referer = referer.trim();

    if referer.starts_with('/') {
        return crate::security::sanitize_same_origin_redirect(referer, "/").to_owned();
    }

    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return "/".to_owned();
    };

    let after_scheme = referer
        .strip_prefix("http://")
        .or_else(|| referer.strip_prefix("https://"));

    if let Some(rest) = after_scheme {
        let (ref_host, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        if ref_host.eq_ignore_ascii_case(host) {
            return crate::security::sanitize_same_origin_redirect(path, "/").to_owned();
        }
    }

    "/".to_owned()
}

fn format_duration_secs(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let rem = secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{rem:02}")
    } else {
        format!("{mins}:{rem:02}")
    }
}

fn format_bytes_human(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.1} GB", b / GB)
    }
}

fn shorten_hash(hash: &str) -> String {
    hash.chars().take(12).collect()
}

fn read_process_rss_mb() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:")
                    && let Some(kb_str) = rest.split_whitespace().next()
                    && let Ok(kb) = kb_str.parse::<u64>()
                {
                    return format!("{:.1}", kb as f64 / 1024.0);
                }
            }
        }
    }
    "n/a".to_owned()
}

/// Parses POSIX `df -Pk <dir>` output (zero `unsafe`) to report free/total disk space.
fn read_disk_space_summary(dir: &FsPath) -> String {
    let target = dir
        .ancestors()
        .find(|p| p.exists())
        .unwrap_or_else(|| FsPath::new("."));
    let Ok(output) = Command::new("df").arg("-Pk").arg("--").arg(target).output() else {
        return "n/a".to_owned();
    };
    if !output.status.success() {
        return "n/a".to_owned();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_df_pk_output(&stdout).unwrap_or_else(|| "n/a".to_owned())
}

fn parse_df_pk_output(stdout: &str) -> Option<String> {
    let tokens: Vec<&str> = stdout
        .lines()
        .skip(1)
        .filter(|l| !l.trim().is_empty())
        .flat_map(|l| l.split_whitespace())
        .collect();
    // POSIX `df -Pk` columns: Filesystem 1024-blocks Used Available Capacity Mounted_on
    // Locate Capacity (`<digits>%` or `-`) preceded by 3 integer block counts so wrapped
    // two-line output and spaces in filesystem source or mount point parse reliably.
    for idx in 3..tokens.len() {
        let cap = tokens[idx];
        let is_capacity = cap == "-"
            || cap
                .strip_suffix('%')
                .is_some_and(|num| !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()));
        if !is_capacity {
            continue;
        }
        let (Ok(total_kb), Ok(_used_kb), Ok(avail_kb)) = (
            tokens[idx - 3].parse::<u64>(),
            tokens[idx - 2].parse::<u64>(),
            tokens[idx - 1].parse::<u64>(),
        ) else {
            continue;
        };
        let total_bytes = total_kb.saturating_mul(1024);
        let avail_bytes = avail_kb.saturating_mul(1024);
        return Some(format!(
            "{} free / {}",
            format_bytes_human(avail_bytes),
            format_bytes_human(total_bytes)
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::{DEFAULT_HTML_CSP, fetch_test_csrf};
    use pergamon_core::pack::types::{
        BlobEncoding, ContentFormat, DocType, DocumentInput, MediaTier, PackMetaInput,
    };
    use pergamon_core::pack::writer::{PackWriter, SolidBlockConfig};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("pergamon_routes_{name}_{pid}_{seq}"));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct HttpResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl HttpResponse {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }

        fn headers_all(&self, name: &str) -> Vec<&str> {
            self.headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
                .collect()
        }

        fn body_str(&self) -> &str {
            std::str::from_utf8(&self.body).expect("utf-8 response body")
        }
    }

    async fn send_http(addr: std::net::SocketAddr, request: &str) -> HttpResponse {
        let mut stream = TcpStream::connect(addr).await.expect("connect to server");
        let wire_request = if request.to_ascii_lowercase().contains("\r\nconnection:") {
            request.to_owned()
        } else {
            request.replacen("\r\n\r\n", "\r\nConnection: close\r\n\r\n", 1)
        };
        stream
            .write_all(wire_request.as_bytes())
            .await
            .expect("write request");

        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read response");

        let split_pos = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header terminator");
        let head = std::str::from_utf8(&buf[..split_pos]).expect("utf-8 headers");
        let body = buf[split_pos + 4..].to_vec();

        let mut lines = head.split("\r\n");
        let status_line = lines.next().expect("status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status code");

        let headers = lines
            .filter_map(|line| {
                line.split_once(':')
                    .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            })
            .collect();

        HttpResponse {
            status,
            headers,
            body,
        }
    }

    fn build_two_test_packs(dir: &Path) {
        let meta_a = PackMetaInput {
            pack_id: "med-pack".to_owned(),
            title: "Field Medicine Pack".to_owned(),
            description: "Medical manual".to_owned(),
            source_url: "https://example.org/med".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Diagrams,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let cfg = SolidBlockConfig {
            target_block_bytes: 2048,
            compression_level: 3,
            train_dict: false,
            dict_max_bytes: 0,
            ..SolidBlockConfig::default()
        };
        let mut writer_a = PackWriter::create(&dir.join("01-med.perg"), meta_a, cfg.clone())
            .expect("create pack A");
        let body_a = "<h2 id=\"irrigation\">Wound Irrigation</h2><p>Use clean boiled water for wound irrigation.</p><img src=\"/asset/med-pack/diagrams/splint.svg\" alt=\"Splint\">";
        let toc_a = serde_json::to_string(&vec![TocItemView {
            level: 2,
            id: "irrigation".to_owned(),
            title: "Wound Irrigation".to_owned(),
            href: String::new(),
            page_num: 0,
        }])
        .expect("serialize toc");
        writer_a.add_document(DocumentInput {
            slug: "wound-irrigation".to_owned(),
            parent_slug: None,
            doc_type: DocType::Manual,
            title: "Emergency Wound Water Care".to_owned(),
            subtitle: None,
            author: Some("Dr. Galen".to_owned()),
            published_year: Some(2026),
            language: "en".to_owned(),
            summary: Some("Cleaning wounds with potable water.".to_owned()),
            content_format: ContentFormat::Html,
            body: body_a.as_bytes().to_vec(),
            plain_text: "Wound Irrigation Use clean boiled water for wound irrigation.".to_owned(),
            toc_json: Some(toc_a),
            metadata_json: None,
            word_count: 10,
            taxonomy: vec!["medicine/first-aid".to_owned(), "medicine".to_owned()],
        });
        let blob_id = writer_a
            .add_blob(
                "image/svg+xml",
                BlobEncoding::Zstd,
                br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10"/></svg>"#,
            )
            .expect("add svg blob");
        writer_a
            .map_asset_path("diagrams/splint.svg", blob_id)
            .expect("map svg asset");
        let html_blob = writer_a
            .add_blob(
                "text/html",
                BlobEncoding::Zstd,
                b"<html><script>alert(1)</script></html>",
            )
            .expect("add html blob");
        writer_a
            .map_asset_path("raw/untrusted.html", html_blob)
            .expect("map html asset");
        writer_a.finish().expect("finish pack A");

        let meta_b = PackMetaInput {
            pack_id: "agri-pack".to_owned(),
            title: "Water & Crops Pack".to_owned(),
            description: "Agriculture & water".to_owned(),
            source_url: "https://example.org/agri".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let mut writer_b =
            PackWriter::create(&dir.join("02-agri.perg"), meta_b, cfg).expect("create pack B");
        let body_b = "<p>Slow sand filtration produces clean drinking water.</p>";
        writer_b.add_document(DocumentInput {
            slug: "sand-filtration".to_owned(),
            parent_slug: None,
            doc_type: DocType::Article,
            title: "Biosand Water Filtration".to_owned(),
            subtitle: None,
            author: Some("A. Agricola".to_owned()),
            published_year: Some(2026),
            language: "en".to_owned(),
            summary: Some("Filtering drinking water through sand.".to_owned()),
            content_format: ContentFormat::Html,
            body: body_b.as_bytes().to_vec(),
            plain_text: "Slow sand filtration produces clean drinking water.".to_owned(),
            toc_json: None,
            metadata_json: None,
            word_count: 8,
            taxonomy: vec!["agriculture/water".to_owned(), "agriculture".to_owned()],
        });
        writer_b.finish().expect("finish pack B");
    }

    async fn spawn_test_server_with_admin(
        dir: &Path,
        admin_token: Option<&str>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let mut cfg = Config::default();
        cfg.storage.packs_dir = dir.to_path_buf();
        cfg.storage.data_dir = dir.join("data");
        cfg.storage.models_dir = dir.join("models");
        cfg.storage.sqlite_cache_kb = Some(512);
        cfg.storage.block_lru_mb = Some(1);
        cfg.storage.max_open_packs = Some(10);
        cfg.server.admin_token = admin_token.map(str::to_owned);

        let registry = PackRegistry::new(&cfg).expect("create registry");
        let library = Arc::new(
            LibraryDb::open(&cfg.storage.data_dir.join("library.db")).expect("open library.db"),
        );
        let keeper = Arc::new(KeeperClient::from_config(&cfg));
        let state = Arc::new(AppState {
            config: cfg,
            registry,
            library,
            keeper,
        });
        let router = build_router(state);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve");
        });
        (addr, handle)
    }

    async fn spawn_test_server(dir: &Path) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        spawn_test_server_with_admin(dir, None).await
    }

    #[tokio::test]
    async fn end_to_end_router_serves_all_routes_with_security_headers_and_base64_export() {
        let guard = TempDirGuard::new("e2e");
        build_two_test_packs(&guard.path);
        let (addr, server_task) = spawn_test_server(&guard.path).await;

        // 1. GET /
        let home = send_http(addr, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(home.status, 200);
        assert_eq!(home.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(home.header("referrer-policy"), Some("no-referrer"));
        assert_eq!(
            home.header("content-security-policy"),
            Some(DEFAULT_HTML_CSP)
        );
        let home_html = home.body_str();
        assert!(home_html.contains("Emergency:"));
        assert!(home_html.contains("Water Purification"));
        assert!(home_html.contains("<meta name=\"csrf-token\" content=\""));
        for pillar in CIVILIZATION_PILLARS {
            assert!(
                home_html.contains(&format!("/topic/{}", pillar.slug)),
                "missing pillar link {}",
                pillar.slug
            );
            assert!(
                home_html.contains(&pillar.title.replace('&', "&#38;"))
                    || home_html.contains(pillar.title),
                "missing pillar title {}",
                pillar.title
            );
        }

        // 2. GET /search?q=water
        let search = send_http(
            addr,
            "GET /search?q=water HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(search.status, 200);
        let search_html = search.body_str();
        assert!(search_html.contains("/read/med-pack/wound-irrigation"));
        assert!(search_html.contains("/read/agri-pack/sand-filtration"));
        assert!(search_html.contains("id=\"facet-taxon\""));
        assert!(search_html.contains("id=\"facet-lang\""));

        // 3. GET /topic/medicine
        let topic = send_http(
            addr,
            "GET /topic/medicine HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(topic.status, 200);
        let topic_html = topic.body_str();
        assert!(topic_html.contains("Emergency Wound Water Care"));
        assert!(topic_html.contains("medicine/first-aid"));

        // 4. GET /read/<pack_a>/<slug>
        let read = send_http(
            addr,
            "GET /read/med-pack/wound-irrigation HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(read.status, 200);
        let read_html = read.body_str();
        assert!(read_html.contains("Use clean boiled water for wound irrigation."));
        assert!(read_html.contains("Related Across Library"));
        assert!(read_html.contains("/read/agri-pack/sand-filtration"));

        // 5. GET /asset/<pack_a>/<svg_path> -> nosniff + sandbox CSP!
        let asset = send_http(
            addr,
            "GET /asset/med-pack/diagrams/splint.svg HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(asset.status, 200);
        assert_eq!(asset.header("content-type"), Some("image/svg+xml"));
        assert_eq!(asset.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(
            asset.header("content-security-policy"),
            Some(SANDBOX_ASSET_CSP)
        );
        assert!(asset.body_str().contains("<svg"));

        // 5b. Untrusted text/html asset forced to attachment + sandbox CSP!
        let bad_asset = send_http(
            addr,
            "GET /asset/med-pack/raw/untrusted.html HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(bad_asset.status, 200);
        assert_eq!(
            bad_asset.header("content-type"),
            Some("application/octet-stream")
        );
        assert!(
            bad_asset
                .header("content-disposition")
                .is_some_and(|v| v.starts_with("attachment;"))
        );
        assert_eq!(
            bad_asset.header("content-security-policy"),
            Some(SANDBOX_ASSET_CSP)
        );

        // 6. GET /export/<pack_a>/<slug> -> base64-inlined diagram for 100% offline use!
        let export = send_http(
            addr,
            "GET /export/med-pack/wound-irrigation HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(export.status, 200);
        let disposition = export
            .header("content-disposition")
            .expect("content-disposition");
        assert!(disposition.contains("attachment"));
        assert!(disposition.contains("wound-irrigation-field-sheet.html"));
        let export_html = export.body_str();
        assert!(export_html.contains("<style>"));
        assert!(export_html.contains("body.theme-light"));
        assert!(export_html.contains("CC-BY-SA-4.0"));
        assert!(
            export_html.contains("data:image/svg+xml;base64,"),
            "field sheet must inline SVG asset as base64 data URI"
        );
        assert!(!export_html.contains("/asset/med-pack/diagrams/splint.svg"));
        // Export attachment must not get ephemeral CSRF meta tag injected.
        assert!(!export_html.contains("name=\"csrf-token\""));

        // 7. GET /theme?mode=eink (plus open-redirect protection check)
        let theme = send_http(
            addr,
            "GET /theme?mode=eink HTTP/1.1\r\nHost: localhost\r\nReferer: https://evil.example/phish\r\n\r\n",
        )
        .await;
        assert_eq!(theme.status, 303);
        assert_eq!(theme.header("location"), Some("/"));
        let set_cookie = theme.header("set-cookie").expect("set-cookie");
        assert!(set_cookie.starts_with("pergamon_theme=eink"));

        // 8. GET /admin & GET /health
        let admin = send_http(addr, "GET /admin HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(admin.status, 200);
        assert!(admin.body_str().contains("Field Medicine Pack"));

        let health = send_http(addr, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(health.status, 200);
        let health_json: serde_json::Value =
            serde_json::from_slice(&health.body).expect("parse health json");
        assert_eq!(health_json["status"], "ok");
        assert_eq!(health_json["packs"], 2);
        assert_eq!(health_json["documents"], 2);

        // 9. Static brand assets
        let logo = send_http(
            addr,
            "GET /static/logo.svg HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(logo.status, 200);
        assert_eq!(
            logo.header("content-type"),
            Some("image/svg+xml; charset=utf-8")
        );
        assert!(logo.body_str().contains("<svg "));

        let font = send_http(
            addr,
            "GET /static/fonts/manrope-700-latin.woff2 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(font.status, 200);
        assert_eq!(font.header("content-type"), Some("font/woff2"));
        assert!(font.body.starts_with(b"wOF2"));

        // 10. Captive portal probe redirects external hosts to `/` and answers locally with 204/200.
        let ext_probe = send_http(
            addr,
            "GET /generate_204 HTTP/1.1\r\nHost: connectivitycheck.gstatic.com\r\n\r\n",
        )
        .await;
        assert_eq!(ext_probe.status, 302);
        assert_eq!(ext_probe.header("location"), Some("/"));

        let apple_probe = send_http(
            addr,
            "GET /hotspot-detect.html HTTP/1.1\r\nHost: captive.apple.com\r\n\r\n",
        )
        .await;
        assert_eq!(apple_probe.status, 302);
        assert_eq!(apple_probe.header("location"), Some("/"));

        let local_probe = send_http(
            addr,
            "GET /generate_204 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(local_probe.status, 204);

        server_task.abort();
    }

    #[test]
    fn strip_leading_matching_h1_removes_duplicate_title_only() {
        let html = "  <h1 id=\"top\">Emergency <span>Water</span> Care</h1>\n<p>Body</p>";
        assert_eq!(
            strip_leading_matching_h1(html, "emergency water care"),
            "<p>Body</p>"
        );

        let diff = "<h1>Different Heading</h1><p>Body</p>";
        assert_eq!(
            strip_leading_matching_h1(diff, "Emergency Water Care"),
            diff
        );

        let no_h1 = "<h2>Section</h2><p>Body</p>";
        assert_eq!(strip_leading_matching_h1(no_h1, "Section"), no_h1);
    }

    #[test]
    fn base64_and_df_pk_parser_unit_checks() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"Pergamon"), "UGVyZ2Ftb24=");

        let sample = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/sda1 10485760 2097152 8388608 20% /mnt/pergamon\n";
        assert_eq!(
            parse_df_pk_output(sample),
            Some("8.0 GB free / 10.0 GB".to_owned())
        );

        // Wrapped two-line POSIX df -Pk output
        let wrapped = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/mapper/very-long-volume-group-name\n    10485760 2097152 8388608 20% /mnt/pergamon\n";
        assert_eq!(
            parse_df_pk_output(wrapped),
            Some("8.0 GB free / 10.0 GB".to_owned())
        );

        // Spaces in both filesystem source and mount point
        let spaced = "Filesystem 1024-blocks Used Available Capacity Mounted on\n//fileserver/My Ark Share 10485760 2097152 8388608 20% /mnt/Pergamon Ark Drive\n";
        assert_eq!(
            parse_df_pk_output(spaced),
            Some("8.0 GB free / 10.0 GB".to_owned())
        );

        // Trailing dot on local captive-portal Host header
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("pergamon.local."));
        assert!(!is_external_captive_host(&h));
        h.insert(
            header::HOST,
            HeaderValue::from_static("pergamon.local.:8080"),
        );
        assert!(!is_external_captive_host(&h));
    }

    #[test]
    fn field_sheet_export_security_csp_budget_paths_and_svg_filtering() {
        // 1. Path traversal / backslash rejection
        assert_eq!(
            resolve_pack_asset_path("/asset/med-pack/diagrams/splint.svg", "med-pack").as_deref(),
            Some("diagrams/splint.svg")
        );
        assert_eq!(
            resolve_pack_asset_path("diagrams/splint.svg", "med-pack").as_deref(),
            Some("diagrams/splint.svg")
        );
        assert_eq!(resolve_pack_asset_path("a/../b.png", "med-pack"), None);
        assert_eq!(resolve_pack_asset_path("./../foo.png", "med-pack"), None);
        assert_eq!(
            resolve_pack_asset_path("/asset/med-pack/../foo.png", "med-pack"),
            None
        );
        assert_eq!(
            resolve_pack_asset_path("diagrams\\splint.svg", "med-pack"),
            None
        );
        assert_eq!(
            resolve_pack_asset_path("/asset/med-pack//double.png", "med-pack"),
            None
        );

        // 2. Active SVG detection
        assert!(is_safe_field_sheet_svg(
            b"<svg xmlns=\"http://www.w3.org/2000/svg\" version=\"1.1\"><circle cx=\"5\" cy=\"5\" r=\"4\"/></svg>"
        ));
        assert!(!is_safe_field_sheet_svg(
            b"<svg><script>alert(1)</script></svg>"
        ));
        assert!(!is_safe_field_sheet_svg(
            b"<svg onload=\"alert(1)\"><rect width=\"10\" height=\"10\"/></svg>"
        ));
        assert!(!is_safe_field_sheet_svg(
            b"<svg><foreignObject><body>hi</body></foreignObject></svg>"
        ));
        assert!(!is_safe_field_sheet_svg(
            b"<svg><a href=\"javascript:alert(1)\"><text>x</text></a></svg>"
        ));

        // 3. Field sheet HTML embeds strict standalone CSP meta tag, skips unsafe SVGs,
        // does not inline SVGs on `<image href>`, ignores comments/scripts, and enforces
        // the budget on the base64-encoded `data:` URI length.
        let guard = TempDirGuard::new("field_sheet_sec");
        let pack_path = guard.path.join("fs.perg");
        let meta = PackMetaInput {
            pack_id: "fs-pack".to_owned(),
            title: "Field Sheet Pack".to_owned(),
            description: "Test".to_owned(),
            source_url: "https://example.org".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Standard,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let mut writer = PackWriter::create(
            &pack_path,
            meta,
            SolidBlockConfig {
                target_block_bytes: 2048,
                compression_level: 3,
                train_dict: false,
                dict_max_bytes: 0,
                ..SolidBlockConfig::default()
            },
        )
        .expect("create pack");
        let safe_blob = writer
            .add_blob(
                "image/svg+xml",
                BlobEncoding::Raw,
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"><circle r=\"4\"/></svg>",
            )
            .expect("add safe svg");
        writer
            .map_asset_path("safe.svg", safe_blob)
            .expect("map safe svg");
        let evil_blob = writer
            .add_blob(
                "image/svg+xml",
                BlobEncoding::Raw,
                b"<svg><script>alert(1)</script></svg>",
            )
            .expect("add evil svg");
        writer
            .map_asset_path("evil.svg", evil_blob)
            .expect("map evil svg");
        let png_blob = writer
            .add_blob(
                "image/png",
                BlobEncoding::Raw,
                &[0x89, b'P', b'N', b'G', 0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
            )
            .expect("add tiny png");
        writer
            .map_asset_path("tiny.png", png_blob)
            .expect("map tiny png");
        writer.add_document(DocumentInput {
            slug: "doc".to_owned(),
            parent_slug: None,
            doc_type: DocType::Article,
            title: "Doc".to_owned(),
            subtitle: None,
            author: None,
            published_year: None,
            language: "en".to_owned(),
            summary: None,
            content_format: ContentFormat::Html,
            body: b"<p>Hi</p>".to_vec(),
            plain_text: "Hi".to_owned(),
            toc_json: None,
            metadata_json: None,
            word_count: 1,
            taxonomy: vec![],
        });
        writer.finish().expect("finish pack");

        let reader = PackReader::open(&pack_path, 4096, 4).expect("open pack");
        let html_in = "<!-- <img src=\"/asset/fs-pack/safe.svg\"> -->\
            <img src=/asset/fs-pack/safe.svg/>\
            <img src=\"/asset/fs-pack/evil.svg\">\
            <svg><image href=\"/asset/fs-pack/safe.svg\"/></svg>\
            <svg><image href=\"/asset/fs-pack/tiny.png\"/></svg>";
        let inlined = inline_field_sheet_assets(html_in, "fs-pack", &reader, 1024);
        assert!(inlined.contains("<!-- <img src=\"/asset/fs-pack/safe.svg\"> -->"));
        assert!(inlined.contains("<img src=data:image/svg+xml;base64,"));
        assert!(inlined.contains("<img src=\"/asset/fs-pack/evil.svg\">"));
        assert!(inlined.contains("<image href=\"/asset/fs-pack/safe.svg\"/>"));
        assert!(inlined.contains("<image href=\"data:image/png;base64,"));

        // Budget check on encoded `data:` URI length: raw `tiny.png` is 14 bytes,
        // but `data:image/png;base64,` (22) + 20 b64 chars = 42 bytes -> cap of 30 rejects it.
        let capped = inline_field_sheet_assets(
            "<img src=\"/asset/fs-pack/tiny.png\">",
            "fs-pack",
            &reader,
            30,
        );
        assert!(capped.contains("/asset/fs-pack/tiny.png"));
        assert!(!capped.contains("data:image/png;base64,"));

        let doc = reader.get_document_by_slug("doc").expect("doc");
        let sheet = build_field_sheet_html(Theme::Light, reader.meta(), &doc, &inlined);
        assert!(sheet.contains(
            "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline';\">"
        ));
    }

    fn extract_cookie_pair(set_cookie: &str) -> String {
        set_cookie
            .split(';')
            .next()
            .expect("cookie pair")
            .trim()
            .to_owned()
    }

    fn find_set_cookie_starting<'a>(resp: &'a HttpResponse, prefix: &str) -> Option<&'a str> {
        resp.headers_all("set-cookie")
            .into_iter()
            .find(|v| v.starts_with(prefix))
    }

    async fn post_form_csrf(
        addr: std::net::SocketAddr,
        path: &str,
        body: &str,
        csrf_cookie: &str,
        csrf_token: &str,
        extra_cookie: Option<&str>,
    ) -> HttpResponse {
        let cookie = match extra_cookie {
            Some(c) => format!("{csrf_cookie}; {c}"),
            None => csrf_cookie.to_owned(),
        };
        let sep = if path.contains('?') { '&' } else { '?' };
        let req = format!(
            "POST {path}{sep}_csrf={csrf_token} HTTP/1.1\r\n\
             Host: localhost\r\n\
             Cookie: {cookie}\r\n\
             Content-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\n\
             \r\n\
             {body}",
            body.len()
        );
        send_http(addr, &req).await
    }

    #[tokio::test]
    async fn csrf_rejects_cross_site_mismatched_origin_and_missing_tokens() {
        let guard = TempDirGuard::new("csrf_adversarial");
        build_two_test_packs(&guard.path);
        let (addr, server_task) = spawn_test_server(&guard.path).await;
        let (csrf_cookie, csrf_token) = fetch_test_csrf(addr).await;

        // 1. Missing CSRF token & cookie -> 403 Forbidden
        let no_csrf = send_http(
            addr,
            "POST /admin/rescan HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        assert_eq!(no_csrf.status, 403);

        // 2. Bad CSRF token -> 403 Forbidden
        let bad_tok = send_http(
            addr,
            &format!(
                "POST /admin/rescan?_csrf=deadbeef HTTP/1.1\r\nHost: localhost\r\nCookie: {csrf_cookie}\r\nContent-Length: 0\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(bad_tok.status, 403);

        // 3. Cross-site Sec-Fetch-Site even with valid token -> 403 Forbidden
        let cross_site = send_http(
            addr,
            &format!(
                "POST /admin/rescan?_csrf={csrf_token} HTTP/1.1\r\nHost: localhost\r\nCookie: {csrf_cookie}\r\nSec-Fetch-Site: cross-site\r\nContent-Length: 0\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(cross_site.status, 403);

        // 4. Mismatched Origin even with valid token -> 403 Forbidden
        let bad_origin = send_http(
            addr,
            &format!(
                "POST /admin/rescan?_csrf={csrf_token} HTTP/1.1\r\nHost: localhost\r\nOrigin: http://evil.example\r\nCookie: {csrf_cookie}\r\nContent-Length: 0\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(bad_origin.status, 403);

        // 5. Valid same-origin POST with X-CSRF-Token header -> 303 See Other
        let ok_hdr = send_http(
            addr,
            &format!(
                "POST /admin/rescan HTTP/1.1\r\nHost: localhost\r\nOrigin: http://localhost\r\nSec-Fetch-Site: same-origin\r\nCookie: {csrf_cookie}\r\nX-CSRF-Token: {csrf_token}\r\nContent-Length: 0\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(ok_hdr.status, 303);

        server_task.abort();
    }

    #[tokio::test]
    async fn admin_token_gate_protects_admin_page_and_mutations() {
        let guard = TempDirGuard::new("admin_gate");
        build_two_test_packs(&guard.path);
        let (addr, server_task) =
            spawn_test_server_with_admin(&guard.path, Some("secret-ark-99")).await;
        let (csrf_cookie, csrf_token) = fetch_test_csrf(addr).await;

        // 1. Unauthenticated GET /admin shows unlock prompt and hides pack titles/paths/sync.
        let locked = send_http(addr, "GET /admin HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(locked.status, 200);
        let locked_html = locked.body_str();
        assert!(locked_html.contains("Admin Unlock"));
        assert!(locked_html.contains("action=\"/admin/login?_csrf="));
        assert!(!locked_html.contains("Field Medicine Pack"));
        assert!(!locked_html.contains("/admin/sync/export"));

        // 2. Unauthenticated POST /admin/rescan -> 401 Unauthorized.
        let unauth_rescan =
            post_form_csrf(addr, "/admin/rescan", "", &csrf_cookie, &csrf_token, None).await;
        assert_eq!(unauth_rescan.status, 401);

        // 3. Invalid admin token on POST /admin/login redirects with error.
        let bad_login = post_form_csrf(
            addr,
            "/admin/login",
            "admin_token=wrong",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(bad_login.status, 303);
        assert_eq!(
            bad_login.header("location"),
            Some("/admin?error=invalid_token")
        );

        // 4. Valid admin token sets HttpOnly SameSite=Strict pergamon_admin cookie.
        let good_login = post_form_csrf(
            addr,
            "/admin/login",
            "admin_token=secret-ark-99",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(good_login.status, 303);
        assert_eq!(good_login.header("location"), Some("/admin"));
        let admin_set_cookie = find_set_cookie_starting(&good_login, "pergamon_admin=")
            .expect("pergamon_admin set-cookie");
        assert!(admin_set_cookie.contains("Path=/;"));
        assert!(!admin_set_cookie.contains("Path=/admin"));
        assert!(admin_set_cookie.contains("HttpOnly"));
        assert!(admin_set_cookie.contains("SameSite=Strict"));
        let admin_cookie_pair = extract_cookie_pair(admin_set_cookie);

        // 5. Authenticated GET /admin reveals mounted packs and controls.
        let unlocked = send_http(
            addr,
            &format!(
                "GET /admin HTTP/1.1\r\nHost: localhost\r\nCookie: {admin_cookie_pair}\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(unlocked.status, 200);
        assert!(unlocked.body_str().contains("Field Medicine Pack"));
        assert!(unlocked.body_str().contains("/admin/logout?_csrf="));

        // 6. Authenticated POST /admin/rescan succeeds.
        let ok_rescan = post_form_csrf(
            addr,
            "/admin/rescan",
            "",
            &csrf_cookie,
            &csrf_token,
            Some(&admin_cookie_pair),
        )
        .await;
        assert_eq!(ok_rescan.status, 303);

        // 7. POST /admin/logout clears cookie.
        let logout = post_form_csrf(
            addr,
            "/admin/logout",
            "",
            &csrf_cookie,
            &csrf_token,
            Some(&admin_cookie_pair),
        )
        .await;
        assert_eq!(logout.status, 303);
        let clear = find_set_cookie_starting(&logout, "pergamon_admin=").expect("clear cookie");
        assert!(clear.contains("Path=/;"));
        assert!(clear.contains("Max-Age=0"));

        server_task.abort();
    }

    #[tokio::test]
    async fn admin_login_rate_limits_repeated_bad_tokens_and_video_js_is_served() {
        let guard = TempDirGuard::new("admin_rate_limit");
        build_two_test_packs(&guard.path);
        let (addr, server_task) =
            spawn_test_server_with_admin(&guard.path, Some("secret-ark-99")).await;
        let (csrf_cookie, csrf_token) = fetch_test_csrf(addr).await;

        // First 3 invalid logins return 303 redirect to error; 3rd engages cooldown.
        for _ in 0..3 {
            let bad = post_form_csrf(
                addr,
                "/admin/login",
                "admin_token=wrong",
                &csrf_cookie,
                &csrf_token,
                None,
            )
            .await;
            assert_eq!(bad.status, 303);
        }

        // Subsequent attempt during cooldown returns 429 Too Many Requests.
        let throttled = post_form_csrf(
            addr,
            "/admin/login",
            "admin_token=secret-ark-99",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(throttled.status, 429);

        // GET /static/video.js returns 200 JS.
        let js_resp = send_http(addr, "GET /static/video.js HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(js_resp.status, 200);
        assert_eq!(
            js_resp.header("content-type"),
            Some("application/javascript; charset=utf-8")
        );
        assert!(js_resp.body_str().contains("pergamon-video"));

        server_task.abort();
    }

    #[tokio::test]
    async fn local_profiles_flow_and_open_reading_when_signed_out() {
        let guard = TempDirGuard::new("profiles");
        build_two_test_packs(&guard.path);
        let (addr, server_task) = spawn_test_server(&guard.path).await;
        let (csrf_cookie, csrf_token) = fetch_test_csrf(addr).await;

        let read = send_http(
            addr,
            "GET /read/med-pack/wound-irrigation HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(read.status, 200);
        assert!(
            read.body_str()
                .contains("Use clean boiled water for wound irrigation.")
        );
        assert!(read.body_str().contains("href=\"/profiles\""));

        let profiles_anon =
            send_http(addr, "GET /profiles HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(profiles_anon.status, 200);
        assert!(
            profiles_anon
                .body_str()
                .contains("Anonymous / Open Reading")
        );
        assert!(!profiles_anon.body_str().contains("<script"));

        let create = post_form_csrf(
            addr,
            "/profiles/create",
            "username=Ada&display_name=Ada+Lovelace&pin=secret42",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(create.status, 303);
        assert_eq!(create.header("location"), Some("/profiles"));
        let set_cookie =
            find_set_cookie_starting(&create, "pergamon_session=").expect("session set-cookie");
        assert!(set_cookie.contains("Path=/"));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Lax"));
        assert!(set_cookie.contains("Max-Age=2592000"));
        let cookie_pair = extract_cookie_pair(set_cookie);

        let profiles_signed = send_http(
            addr,
            &format!("GET /profiles HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie_pair}\r\n\r\n"),
        )
        .await;
        assert_eq!(profiles_signed.status, 200);
        assert!(profiles_signed.body_str().contains("Ada Lovelace"));
        assert!(profiles_signed.body_str().contains("@ada"));
        assert!(profiles_signed.body_str().contains("Signed in"));

        let home_signed = send_http(
            addr,
            &format!("GET / HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie_pair}\r\n\r\n"),
        )
        .await;
        assert_eq!(home_signed.status, 200);
        assert!(home_signed.body_str().contains("Ada Lovelace"));

        let dup = post_form_csrf(
            addr,
            "/profiles/create",
            "username=ada&display_name=Other&pin=",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(dup.status, 409);
        assert!(dup.body_str().contains("already taken"));

        let logout = post_form_csrf(
            addr,
            "/profiles/logout",
            "",
            &csrf_cookie,
            &csrf_token,
            Some(&cookie_pair),
        )
        .await;
        assert_eq!(logout.status, 303);
        assert_eq!(logout.header("location"), Some("/profiles"));
        let clear_cookie =
            find_set_cookie_starting(&logout, "pergamon_session=").expect("clear set-cookie");
        assert!(clear_cookie.contains("Max-Age=0"));

        let after_logout = send_http(
            addr,
            &format!("GET /profiles HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie_pair}\r\n\r\n"),
        )
        .await;
        assert_eq!(after_logout.status, 200);
        assert!(after_logout.body_str().contains("Anonymous / Open Reading"));

        let bad_login = post_form_csrf(
            addr,
            "/profiles/login",
            "username=ada&pin=wrong",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(bad_login.status, 401);
        assert!(find_set_cookie_starting(&bad_login, "pergamon_session=").is_none());
        assert!(bad_login.body_str().contains("Invalid username or PIN"));

        let good_login = post_form_csrf(
            addr,
            "/profiles/login",
            "username=ada&pin=secret42",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(good_login.status, 303);
        assert_eq!(good_login.header("location"), Some("/profiles"));
        let new_cookie = extract_cookie_pair(
            find_set_cookie_starting(&good_login, "pergamon_session=").expect("new cookie"),
        );
        assert_ne!(new_cookie, cookie_pair);

        let signed_again = send_http(
            addr,
            &format!("GET /profiles HTTP/1.1\r\nHost: localhost\r\nCookie: {new_cookie}\r\n\r\n"),
        )
        .await;
        assert_eq!(signed_again.status, 200);
        assert!(signed_again.body_str().contains("Signed in"));
        assert!(signed_again.body_str().contains("Ada Lovelace"));

        let create_open = post_form_csrf(
            addr,
            "/profiles/create",
            "username=guest_reader&display_name=Guest+Reader&pin=",
            &csrf_cookie,
            &csrf_token,
            Some(&new_cookie),
        )
        .await;
        assert_eq!(create_open.status, 303);
        let created_guest_cookie = extract_cookie_pair(
            find_set_cookie_starting(&create_open, "pergamon_session=")
                .expect("created guest cookie"),
        );

        let old_session_check = send_http(
            addr,
            &format!("GET /profiles HTTP/1.1\r\nHost: localhost\r\nCookie: {new_cookie}\r\n\r\n"),
        )
        .await;
        assert_eq!(old_session_check.status, 200);
        assert!(
            old_session_check
                .body_str()
                .contains("Anonymous / Open Reading")
        );

        let switch_open = post_form_csrf(
            addr,
            "/profiles/login",
            "username=guest_reader",
            &csrf_cookie,
            &csrf_token,
            Some(&created_guest_cookie),
        )
        .await;
        assert_eq!(switch_open.status, 303);
        let guest_cookie = extract_cookie_pair(
            find_set_cookie_starting(&switch_open, "pergamon_session=").expect("guest cookie"),
        );

        let revoked_guest_check = send_http(
            addr,
            &format!(
                "GET /profiles HTTP/1.1\r\nHost: localhost\r\nCookie: {created_guest_cookie}\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(revoked_guest_check.status, 200);
        assert!(
            revoked_guest_check
                .body_str()
                .contains("Anonymous / Open Reading")
        );

        let guest_page = send_http(
            addr,
            &format!(
                "GET /profiles HTTP/1.1\r\nHost: localhost\r\nCookie: pergamon_session=stale_tok\r\nCookie: {guest_cookie}; pergamon_theme=dark\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(guest_page.status, 200);
        assert!(guest_page.body_str().contains("Guest Reader"));
        assert!(guest_page.body_str().contains("Quick switch"));
        assert!(guest_page.body_str().contains("theme-dark"));

        server_task.abort();
    }

    async fn send_raw_http(addr: std::net::SocketAddr, request: &[u8]) -> HttpResponse {
        let mut stream = TcpStream::connect(addr).await.expect("connect to server");
        stream.write_all(request).await.expect("write raw request");

        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read response");

        let split_pos = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header terminator");
        let head = std::str::from_utf8(&buf[..split_pos]).expect("utf-8 headers");
        let body = buf[split_pos + 4..].to_vec();

        let mut lines = head.split("\r\n");
        let status_line = lines.next().expect("status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status code");

        let headers = lines
            .filter_map(|line| {
                line.split_once(':')
                    .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            })
            .collect();

        HttpResponse {
            status,
            headers,
            body,
        }
    }

    #[tokio::test]
    async fn home_jump_back_in_shows_only_after_real_bookmark_or_progress() {
        let guard = TempDirGuard::new("jump_back");
        build_two_test_packs(&guard.path);
        let (addr, server_task) = spawn_test_server(&guard.path).await;
        let (csrf_cookie, csrf_token) = fetch_test_csrf(addr).await;

        let anon_home = send_http(addr, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(anon_home.status, 200);
        let anon_html = anon_home.body_str();
        assert!(!anon_html.contains("Jump Back In"));
        assert!(!anon_html.contains("jump-back-grid"));
        assert!(anon_html.contains("href=\"/wiki\""));
        assert!(anon_html.contains("href=\"/upload\""));
        assert!(anon_html.contains("href=\"/bookmarks\""));
        assert!(anon_html.contains("href=\"/notes\""));
        assert!(!anon_html.contains("<script"));

        let create = post_form_csrf(
            addr,
            "/profiles/create",
            "username=linus&display_name=Linus&pin=",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(create.status, 303);
        let cookie = extract_cookie_pair(
            find_set_cookie_starting(&create, "pergamon_session=").expect("session cookie"),
        );

        let empty_home = send_http(
            addr,
            &format!("GET / HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\n\r\n"),
        )
        .await;
        assert_eq!(empty_home.status, 200);
        assert!(!empty_home.body_str().contains("Jump Back In"));
        assert!(!empty_home.body_str().contains("jump-back-grid"));

        let add_bm = post_form_csrf(
            addr,
            "/bookmarks/add",
            "pack_id=agri-pack&slug=sand-filtration&title=Biosand+Water+Filtration&list_name=Water&redirect_to=%2Fread%2Fagri-pack%2Fsand-filtration",
            &csrf_cookie,
            &csrf_token,
            Some(&cookie),
        )
        .await;
        assert_eq!(add_bm.status, 303);
        assert_eq!(
            add_bm.header("location"),
            Some("/read/agri-pack/sand-filtration")
        );

        let home_after_bm = send_http(
            addr,
            &format!("GET / HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\n\r\n"),
        )
        .await;
        assert_eq!(home_after_bm.status, 200);
        let html_bm = home_after_bm.body_str();
        assert!(html_bm.contains("Jump Back In"));
        assert!(html_bm.contains("jump-back-grid"));
        assert!(html_bm.contains("Biosand Water Filtration"));
        assert!(html_bm.contains("/read/agri-pack/sand-filtration"));

        let set_prog = post_form_csrf(
            addr,
            "/progress/update",
            "pack_id=med-pack&slug=wound-irrigation&title=Emergency+Wound+Water+Care&scroll_percent=65&video_secs=0&redirect_to=%2F",
            &csrf_cookie,
            &csrf_token,
            Some(&cookie),
        )
        .await;
        assert_eq!(set_prog.status, 303);

        let read_signed = send_http(
            addr,
            &format!(
                "GET /read/med-pack/wound-irrigation HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(read_signed.status, 200);
        assert!(
            read_signed
                .body_str()
                .contains("action=\"/bookmarks/add?_csrf=")
        );
        assert!(
            read_signed
                .body_str()
                .contains("action=\"/notes/add?_csrf=")
        );

        let home_after_read = send_http(
            addr,
            &format!("GET / HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\n\r\n"),
        )
        .await;
        assert_eq!(home_after_read.status, 200);
        let html_prog = home_after_read.body_str();
        assert!(html_prog.contains("Emergency Wound Water Care"));
        assert!(html_prog.contains("65% read"));

        server_task.abort();
    }

    #[tokio::test]
    async fn reader_renders_inline_highlights_and_respects_privacy() {
        let guard = TempDirGuard::new("highlights");
        build_two_test_packs(&guard.path);
        let (addr, server_task) = spawn_test_server(&guard.path).await;
        let (csrf_cookie, csrf_token) = fetch_test_csrf(addr).await;

        let create = post_form_csrf(
            addr,
            "/profiles/create",
            "username=curie&display_name=Marie+Curie&pin=",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(create.status, 303);
        let cookie = extract_cookie_pair(
            find_set_cookie_starting(&create, "pergamon_session=").expect("session cookie"),
        );

        let add_private = post_form_csrf(
            addr,
            "/notes/add",
            "pack_id=med-pack&slug=wound-irrigation&doc_title=Emergency+Wound+Water+Care&text_quote=clean+boiled+water&note_body=Boil+before+use&color=green&redirect_to=%2Fread%2Fmed-pack%2Fwound-irrigation",
            &csrf_cookie,
            &csrf_token,
            Some(&cookie),
        )
        .await;
        assert_eq!(add_private.status, 303);
        assert_eq!(
            add_private.header("location"),
            Some("/read/med-pack/wound-irrigation")
        );

        let owner_read = send_http(
            addr,
            &format!(
                "GET /read/med-pack/wound-irrigation HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(owner_read.status, 200);
        let owner_html = owner_read.body_str();
        assert!(owner_html.contains("<mark class=\"hl hl-green\""));
        assert!(owner_html.contains("Boil before use"));
        assert!(!owner_html.contains("<script"));

        let anon_read1 = send_http(
            addr,
            "GET /read/med-pack/wound-irrigation HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(anon_read1.status, 200);
        let anon_html1 = anon_read1.body_str();
        assert!(!anon_html1.contains("<mark class=\"hl hl-green\""));
        assert!(!anon_html1.contains("Boil before use"));

        let add_public = post_form_csrf(
            addr,
            "/notes/add",
            "pack_id=med-pack&slug=wound-irrigation&doc_title=Emergency+Wound+Water+Care&text_quote=wound+irrigation&note_body=Community+field+tip&color=rose&is_public=1&redirect_to=%2Fread%2Fmed-pack%2Fwound-irrigation",
            &csrf_cookie,
            &csrf_token,
            Some(&cookie),
        )
        .await;
        assert_eq!(add_public.status, 303);

        let anon_read2 = send_http(
            addr,
            "GET /read/med-pack/wound-irrigation HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(anon_read2.status, 200);
        let anon_html2 = anon_read2.body_str();
        assert!(anon_html2.contains("<mark class=\"hl hl-rose\""));
        assert!(anon_html2.contains("Community field tip"));
        assert!(!anon_html2.contains("Boil before use"));

        server_task.abort();
    }

    #[tokio::test]
    async fn unified_search_and_topic_merge_pack_local_wiki_and_upload_hits() {
        let guard = TempDirGuard::new("unified_search");
        build_two_test_packs(&guard.path);
        let (addr, server_task) = spawn_test_server(&guard.path).await;
        let (csrf_cookie, csrf_token) = fetch_test_csrf(addr).await;

        let wiki_create = post_form_csrf(
            addr,
            "/wiki/new",
            "title=Cistern+Water+Checklist&taxonomy=agriculture&body_md=Inspect+the+cistern+water+valve+weekly.&change_note=Initial",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(wiki_create.status, 303);
        let wiki_loc = wiki_create
            .header("location")
            .expect("wiki redirect")
            .to_owned();
        assert_eq!(wiki_loc, "/wiki/cistern-water-checklist");

        let boundary = "----PergamonUnifiedSearchBoundary123";
        let mut mp_body = Vec::new();
        mp_body.extend_from_slice(
            format!(
                "--{boundary}\r\n\
                 Content-Disposition: form-data; name=\"title\"\r\n\r\n\
                 Well Water Pump Diagram\r\n\
                 --{boundary}\r\n\
                 Content-Disposition: form-data; name=\"taxonomy\"\r\n\r\n\
                 engineering\r\n\
                 --{boundary}\r\n\
                 Content-Disposition: form-data; name=\"file\"; filename=\"well_water_pump.md\"\r\n\
                 Content-Type: text/markdown\r\n\r\n\
                 # Well Water Pump\n\nPrime the hand pump with clean water before pumping.\r\n\
                 --{boundary}--\r\n"
            )
            .as_bytes(),
        );
        let mut mp_req = format!(
            "POST /upload?_csrf={csrf_token} HTTP/1.1\r\n\
             Host: localhost\r\n\
             Cookie: {csrf_cookie}\r\n\
             Content-Type: multipart/form-data; boundary={boundary}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            mp_body.len()
        )
        .into_bytes();
        mp_req.extend_from_slice(&mp_body);

        let upload_resp = send_raw_http(addr, &mp_req).await;
        assert_eq!(upload_resp.status, 303);
        let upload_loc = upload_resp
            .header("location")
            .expect("upload redirect")
            .to_owned();
        assert!(upload_loc.starts_with("/uploads/"));

        // Default topic page for agriculture hides wiki articles and local Field Notes,
        // while ?filter=articles and ?filter=all include them.
        let agri_default = send_http(
            addr,
            "GET /topic/agriculture HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(agri_default.status, 200);
        assert!(
            !agri_default
                .body_str()
                .contains(&format!("href=\"{wiki_loc}\""))
        );
        assert!(!agri_default.body_str().contains("Biosand Water Filtration"));
        assert!(
            agri_default
                .body_str()
                .contains("href=\"/topic/agriculture?filter=all\"")
        );

        let agri_articles = send_http(
            addr,
            "GET /topic/agriculture?filter=articles HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(agri_articles.status, 200);
        assert!(
            agri_articles
                .body_str()
                .contains(&format!("href=\"{wiki_loc}\""))
        );
        assert!(
            agri_articles
                .body_str()
                .contains("Biosand Water Filtration")
        );

        // Topic page for engineering includes uploaded file linking /uploads/{id} under ?filter=all.
        let eng_topic = send_http(
            addr,
            "GET /topic/engineering?filter=all HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(eng_topic.status, 200);
        assert!(
            eng_topic
                .body_str()
                .contains(&format!("href=\"{upload_loc}\""))
        );

        // Topic page cap clamps page=999999 safely to Page 200.
        let capped_topic = send_http(
            addr,
            "GET /topic/agriculture?page=999999 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(capped_topic.status, 200);
        assert!(capped_topic.body_str().contains("Page 200"));

        // Unified GET /search?q=water merges pack docs, wiki article, and uploaded file.
        let search = send_http(
            addr,
            "GET /search?q=water HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(search.status, 200);
        let html = search.body_str();
        assert!(html.contains("href=\"/read/med-pack/wound-irrigation\""));
        assert!(html.contains("href=\"/read/agri-pack/sand-filtration\""));
        assert!(html.contains(&format!("href=\"{wiki_loc}\"")));
        assert!(html.contains("Cistern Water Checklist"));
        assert!(html.contains(&format!("href=\"{upload_loc}\"")));
        assert!(html.contains("Well Water Pump Diagram"));

        let wiki_filter = send_http(
            addr,
            "GET /search?q=water&pack=wiki HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(wiki_filter.status, 200);
        let wiki_html = wiki_filter.body_str();
        assert!(wiki_html.contains(&format!("href=\"{wiki_loc}\"")));
        assert!(!wiki_html.contains("href=\"/read/med-pack/wound-irrigation\""));
        assert!(!wiki_html.contains(&format!("href=\"{upload_loc}\"")));

        let upload_filter = send_http(
            addr,
            "GET /search?q=water&pack=uploads HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(upload_filter.status, 200);
        let upload_html = upload_filter.body_str();
        assert!(upload_html.contains(&format!("href=\"{upload_loc}\"")));
        assert!(!upload_html.contains(&format!("href=\"{wiki_loc}\"")));
        assert!(!upload_html.contains("href=\"/read/med-pack/wound-irrigation\""));

        server_task.abort();
    }

    #[tokio::test]
    async fn maps_route_is_mounted_and_video_read_redirects() {
        let guard = TempDirGuard::new("maps_and_video_routing");
        let pack_path = guard.path.join("01-video.perg");
        let meta = PackMetaInput {
            pack_id: "vid-pack".to_owned(),
            title: "Field Videos".to_owned(),
            description: "Video routing test pack".to_owned(),
            source_url: "https://example.org/videos".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Standard,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let mut writer = PackWriter::create(
            &pack_path,
            meta,
            SolidBlockConfig {
                target_block_bytes: 2048,
                compression_level: 3,
                train_dict: false,
                dict_max_bytes: 0,
                ..SolidBlockConfig::default()
            },
        )
        .expect("create video pack");
        writer.add_document(DocumentInput {
            slug: "solar-still-demo".to_owned(),
            parent_slug: None,
            doc_type: DocType::Video,
            title: "Solar Still Demo".to_owned(),
            subtitle: None,
            author: Some("Archivist".to_owned()),
            published_year: Some(2026),
            language: "en".to_owned(),
            summary: Some("Video demonstration of building a solar still.".to_owned()),
            content_format: ContentFormat::Html,
            body: b"<p>Solar still transcript.</p>".to_vec(),
            plain_text: "Solar still transcript.".to_owned(),
            toc_json: None,
            metadata_json: None,
            word_count: 3,
            taxonomy: vec!["water".to_owned()],
        });
        writer.finish().expect("finish video pack");

        let (addr, server_task) = spawn_test_server(&guard.path).await;

        let maps_resp = send_http(addr, "GET /maps HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(maps_resp.status, 200);
        assert!(maps_resp.body_str().contains("Offline Maps"));

        let read_video = send_http(
            addr,
            "GET /read/vid-pack/solar-still-demo HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(read_video.status, 303);
        assert_eq!(
            read_video.header("location"),
            Some("/video/vid-pack/solar-still-demo")
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn admin_lists_offline_gguf_models_and_verifies_blake3() {
        let guard = TempDirGuard::new("admin_models");
        let models_dir = guard.path.join("models");
        std::fs::create_dir_all(&models_dir).expect("create models dir");

        let mut model_bytes = pergamon_core::models::build_minimal_gguf_header(3, 128, 16).to_vec();
        model_bytes.extend_from_slice(b"synthetic gguf tensor payload");
        let expected_hash = blake3::hash(&model_bytes).to_hex().to_string();

        std::fs::write(models_dir.join("qwen2.5-1.5b-q4.gguf"), &model_bytes)
            .expect("write gguf model");
        std::fs::write(
            models_dir.join("qwen2.5-1.5b-q4.toml"),
            format!(
                "name = \"Qwen 2.5 1.5B Field\"\ntier = \"tier2\"\nram_mb = 1536\nexpected_blake3 = \"{expected_hash}\"\n"
            ),
        )
        .expect("write model sidecar manifest");

        let (addr, server_task) = spawn_test_server(&guard.path).await;
        let (csrf_cookie, csrf_token) = fetch_test_csrf(addr).await;

        let admin = send_http(addr, "GET /admin HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(admin.status, 200);
        let admin_html = admin.body_str();
        assert!(admin_html.contains("Offline AI Models"));
        assert!(admin_html.contains("qwen2.5-1.5b-q4.gguf"));
        assert!(admin_html.contains("Qwen 2.5 1.5B Field"));
        assert!(admin_html.contains("tier2"));
        assert!(admin_html.contains("~1536 MB RAM"));
        assert!(admin_html.contains("llama-server -m qwen2.5-1.5b-q4.gguf"));
        assert!(admin_html.contains("action=\"/admin/models/verify?_csrf="));

        let verify = post_form_csrf(
            addr,
            "/admin/models/verify",
            "filename=qwen2.5-1.5b-q4.gguf",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(verify.status, 303);
        let loc = verify
            .header("location")
            .expect("verify redirect location")
            .to_owned();
        assert!(loc.starts_with("/admin?"));
        assert!(loc.contains("verified_state=ok"));

        let after_verify = send_http(
            addr,
            &format!("GET {loc} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        )
        .await;
        assert_eq!(after_verify.status, 200);
        let after_html = after_verify.body_str();
        assert!(after_html.contains("BLAKE3 Verified"));
        assert!(after_html.contains("BLAKE3 matches manifest"));

        // Updating expected_blake3 in sidecar .toml must reflect mismatch immediately on cached digest.
        std::fs::write(
            models_dir.join("qwen2.5-1.5b-q4.toml"),
            "name = \"Qwen 2.5 1.5B Field\"\ntier = \"tier2\"\nram_mb = 1536\nexpected_blake3 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n",
        )
        .expect("update model sidecar manifest");
        let verify_mismatch = post_form_csrf(
            addr,
            "/admin/models/verify",
            "filename=qwen2.5-1.5b-q4.gguf",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(verify_mismatch.status, 303);
        let mismatch_loc = verify_mismatch
            .header("location")
            .expect("mismatch redirect")
            .to_owned();
        assert!(mismatch_loc.contains("verified_state=mismatch"));

        server_task.abort();
    }

    #[tokio::test]
    async fn topic_and_search_render_clean_excerpts_without_leading_title_or_toc_heading() {
        let guard = TempDirGuard::new("clean_excerpts");
        let pack_path = guard.path.join("01-water.perg");
        let meta = PackMetaInput {
            pack_id: "water-pack".to_owned(),
            title: "Water Survival".to_owned(),
            description: "Water pack".to_owned(),
            source_url: "https://example.org/water".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
        };
        let mut writer =
            PackWriter::create(&pack_path, meta, SolidBlockConfig::default()).expect("create pack");
        let toc_json = serde_json::to_string(&vec![serde_json::json!({
            "level": 2,
            "id": "overview",
            "title": "Overview"
        })])
        .expect("toc json");
        writer
            .add_document(DocumentInput {
                slug: "water-filtration-basics".to_owned(),
                parent_slug: None,
                doc_type: DocType::Article,
                title: "Water Filtration Basics".to_owned(),
                subtitle: None,
                author: None,
                published_year: Some(2025),
                language: "en".to_owned(),
                summary: Some(
                    "Water Filtration Basics Overview Clean water saves lives in the field."
                        .to_owned(),
                ),
                content_format: ContentFormat::Html,
                body: b"<h1>Water Filtration Basics</h1><h2>Overview</h2><p>Clean water saves lives in the field.</p>"
                    .to_vec(),
                plain_text: "Water Filtration Basics Overview Clean water saves lives in the field."
                    .to_owned(),
                toc_json: Some(toc_json),
                metadata_json: None,
                word_count: 11,
                taxonomy: vec!["agriculture".to_owned()],
            });
        writer.finish().expect("finish pack");

        let (addr, server_task) = spawn_test_server(&guard.path).await;

        for path in ["/topic/agriculture?filter=all", "/search?q=Clean+water"] {
            let resp = send_http(
                addr,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            )
            .await;
            assert_eq!(resp.status, 200, "{path}");
            let html = resp.body_str();
            assert!(
                html.contains("Clean water saves lives in the field."),
                "{path} missing clean excerpt: {html}"
            );
            assert!(
                !html.contains("Water Filtration Basics Overview Clean water"),
                "{path} leaked uncleaned title/heading prefix: {html}"
            );
        }

        server_task.abort();
    }

    #[tokio::test]
    async fn topic_page_defaults_to_books_and_manuals_with_article_and_all_filters() {
        let guard = TempDirGuard::new("topic_filters");
        let pack_path = guard.path.join("mixed-med.perg");
        let meta = PackMetaInput {
            pack_id: "mixed-med".to_owned(),
            title: "Mixed Medicine".to_owned(),
            description: "Mixed doc types under medicine".to_owned(),
            source_url: "https://example.org/med".to_owned(),
            license: "CC0-1.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-04-01T00:00:00Z".to_owned(),
        };

        let mut writer =
            PackWriter::create(&pack_path, meta, SolidBlockConfig::default()).expect("create pack");

        for (slug, doc_type, title) in [
            ("book-herbology", DocType::Book, "Alpine Herbology Volume"),
            ("book-herbology-ch1", DocType::Chapter, "Chapter One Roots"),
            ("manual-triage", DocType::Manual, "Field Triage Manual"),
            ("wiki-aspirin", DocType::Article, "Aspirin Wiki Stub"),
            ("qa-splint", DocType::Qa, "How to improvise a splint"),
        ] {
            writer.add_document(DocumentInput {
                slug: slug.to_owned(),
                parent_slug: None,
                doc_type,
                title: title.to_owned(),
                subtitle: None,
                author: None,
                published_year: None,
                language: "en".to_owned(),
                summary: Some(format!("Summary for {title}.")),
                content_format: ContentFormat::Html,
                body: format!("<p>{title}</p>").into_bytes(),
                plain_text: title.to_owned(),
                toc_json: None,
                metadata_json: None,
                word_count: 4,
                taxonomy: vec!["medicine/first-aid".to_owned()],
            });
        }
        writer.finish().expect("finish pack");

        let (addr, server_task) = spawn_test_server(&guard.path).await;

        // 1. Default (/topic/medicine): only Book and Manual are shown.
        let default_resp = send_http(
            addr,
            "GET /topic/medicine HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(default_resp.status, 200);
        let default_html = default_resp.body_str();
        assert!(default_html.contains("Alpine Herbology Volume"));
        assert!(default_html.contains("Field Triage Manual"));
        assert!(!default_html.contains("Chapter One Roots"));
        assert!(!default_html.contains("Aspirin Wiki Stub"));
        assert!(!default_html.contains("How to improvise a splint"));
        assert!(default_html.contains("href=\"/topic/medicine/first-aid\""));
        assert!(default_html.contains("value=\"articles\""));
        assert!(default_html.contains("value=\"all\""));

        // 2. Wiki Articles filter (/topic/medicine?filter=articles): only Article is shown,
        //    and subtopic links preserve ?filter=articles.
        let articles_resp = send_http(
            addr,
            "GET /topic/medicine?filter=articles HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(articles_resp.status, 200);
        let articles_html = articles_resp.body_str();
        assert!(articles_html.contains("Aspirin Wiki Stub"));
        assert!(!articles_html.contains("Alpine Herbology Volume"));
        assert!(!articles_html.contains("Field Triage Manual"));
        assert!(!articles_html.contains("Chapter One Roots"));
        assert!(!articles_html.contains("How to improvise a splint"));
        assert!(articles_html.contains("href=\"/topic/medicine/first-aid?filter=articles\""));

        // 3. All filter (/topic/medicine?filter=all): all 5 document types are shown,
        //    and subtopic links preserve ?filter=all.
        let all_resp = send_http(
            addr,
            "GET /topic/medicine?filter=all HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(all_resp.status, 200);
        let all_html = all_resp.body_str();
        assert!(all_html.contains("Alpine Herbology Volume"));
        assert!(all_html.contains("Chapter One Roots"));
        assert!(all_html.contains("Field Triage Manual"));
        assert!(all_html.contains("Aspirin Wiki Stub"));
        assert!(all_html.contains("How to improvise a splint"));
        assert!(all_html.contains("href=\"/topic/medicine/first-aid?filter=all\""));

        // 4. Unknown filter falls back safely to default Books & Manuals.
        let bogus_resp = send_http(
            addr,
            "GET /topic/medicine?filter=bogus HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(bogus_resp.status, 200);
        let bogus_html = bogus_resp.body_str();
        assert!(bogus_html.contains("Alpine Herbology Volume"));
        assert!(bogus_html.contains("Field Triage Manual"));
        assert!(!bogus_html.contains("Aspirin Wiki Stub"));

        server_task.abort();
    }

    #[test]
    fn templates_have_no_inline_styles_and_include_mobile_collapse_and_confirm_delete() {
        let templates_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("templates");
        let entries = std::fs::read_dir(&templates_dir).expect("read templates dir");
        let mut checked = 0usize;

        for entry in entries {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("html") {
                continue;
            }
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("<unknown>");
            let content = std::fs::read_to_string(&path).expect("read template");
            assert!(!content.contains("<style"), "{name} contains <style");
            assert!(!content.contains("style="), "{name} contains style=");
            assert!(
                !content.contains("{% block nav_keeper %}"),
                "{name} contains deprecated nav_keeper block"
            );
            assert!(
                !content.contains("{% block menu_keeper %}"),
                "{name} contains deprecated menu_keeper block"
            );
            checked += 1;
        }
        assert!(checked > 0, "expected html templates in {templates_dir:?}");

        for sidebar_tmpl in ["search.html", "read.html"] {
            let content =
                std::fs::read_to_string(templates_dir.join(sidebar_tmpl)).expect("read sidebar");
            assert!(
                content.contains("sb-collapse-toggle")
                    && content.contains("sb-collapse-btn")
                    && content.contains("sb-collapse-body"),
                "{sidebar_tmpl} missing mobile sidebar collapse markup"
            );
        }

        for delete_tmpl in ["upload_view.html", "notes.html", "read.html"] {
            let content =
                std::fs::read_to_string(templates_dir.join(delete_tmpl)).expect("read delete");
            assert!(
                content.contains("<details class=\"confirm-delete")
                    && content.contains("Confirm Delete"),
                "{delete_tmpl} missing zero-JS confirm-delete markup"
            );
        }
    }

    #[tokio::test]
    async fn maps_global_search_unpopulated_and_signed_out_prompts_and_sidebars_render() {
        let guard = TempDirGuard::new("pgm_312_regression");
        build_two_test_packs(&guard.path);
        let (addr, server_task) = spawn_test_server(&guard.path).await;

        let maps_resp = send_http(
            addr,
            "GET /maps?q=Harbor HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(maps_resp.status, 200);
        let maps_html = maps_resp.body_str();
        let input_start = maps_html
            .find("id=\"global-search-input\"")
            .expect("maps page has global-search-input");
        let input_end = maps_html[input_start..]
            .find('>')
            .map(|offset| input_start + offset)
            .expect("global-search-input tag closes");
        assert!(
            !maps_html[input_start..input_end].contains("value=\"Harbor\""),
            "maps global search input should not be populated with gazetteer query: {}",
            &maps_html[input_start..input_end]
        );

        for path in ["/bookmarks", "/notes"] {
            let resp = send_http(
                addr,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            )
            .await;
            assert_eq!(resp.status, 200, "{path}");
            let html = resp.body_str();
            assert!(
                html.contains("Local Profile Required"),
                "{path} missing shared sign-in prompt heading"
            );
            assert!(
                html.contains("Sign In or Create Profile"),
                "{path} missing shared sign-in prompt CTA"
            );
        }

        for path in ["/search?q=water", "/read/med-pack/wound-irrigation"] {
            let resp = send_http(
                addr,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            )
            .await;
            assert_eq!(resp.status, 200, "{path}");
            let html = resp.body_str();
            assert!(html.contains("sb-collapse-toggle"), "{path}");
            assert!(html.contains("sb-collapse-btn"), "{path}");
            assert!(html.contains("sb-collapse-body"), "{path}");
        }

        server_task.abort();
    }
}

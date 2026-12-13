//! Axum HTTP router, HTML handlers, field-sheet export, and asset serving.

use std::fmt::Write as _;
use std::str::FromStr;
use std::sync::Arc;

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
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
use pergamon_core::models::{DetectedModel, scan_models_dir, verify_model_blake3};
use pergamon_core::pack::types::{DocType, DocumentRecord};
use pergamon_core::taxonomy::{CIVILIZATION_PILLARS, find_pillar};

use crate::keeper::client::KeeperClient;
use crate::registry::{MountedPack, PackRegistry};
use crate::search::{self, FederatedHit, SearchParams};
use crate::theme::{ARCHIVAL_CSS, LOGO_SVG, MANROPE_700_WOFF2, Theme};
use crate::{bookmarks_routes, notes_routes, profiles_routes, upload_routes, wiki_routes};

const TOPIC_PAGE_SIZE: usize = 25;
const RELATED_LIMIT: usize = 6;
const JUMP_BACK_IN_LIMIT: usize = 6;

/// Shared application state injected into every Axum handler.
pub struct AppState {
    pub config: Config,
    pub registry: PackRegistry,
    pub library: Arc<LibraryDb>,
    pub keeper: Arc<KeeperClient>,
}

/// Builds the complete Pergamon HTTP router.
pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(home_handler))
        .route("/search", get(search_handler))
        .route("/topic/{*slug}", get(topic_handler))
        .route("/read/{pack_id}/{slug}", get(read_handler))
        .route("/asset/{pack_id}/{*path}", get(asset_handler))
        .route("/export/{pack_id}/{slug}", get(export_handler))
        .route("/static/archival.css", get(archival_css_handler))
        .route("/static/logo.svg", get(logo_svg_handler))
        .route(
            "/static/fonts/manrope-700-latin.woff2",
            get(manrope_font_handler),
        )
        .route("/theme", get(theme_handler))
        .route("/admin", get(admin_handler))
        .route("/admin/rescan", post(admin_rescan_handler))
        .route("/admin/models/verify", post(admin_models_verify_handler))
        .route("/health", get(health_handler))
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
}

#[derive(Template)]
#[template(path = "home.html")]
struct HomeTemplate {
    theme: Theme,
    active_profile: Option<String>,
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

impl From<JumpBackInItem> for JumpBackInView {
    fn from(item: JumpBackInItem) -> Self {
        let target_slug = item.chapter_slug.as_deref().unwrap_or(&item.slug);
        let href = format!("/read/{}/{}", item.pack_id, target_slug);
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
    packs: Vec<PackOptionView>,
    hits: Vec<DocCardView>,
}

struct PackOptionView {
    pack_id: String,
    title: String,
}

struct DocCardView {
    pack_id: String,
    pack_title: String,
    slug: String,
    href: String,
    title: String,
    author: String,
    doc_type: String,
    summary: String,
}

impl From<FederatedHit> for DocCardView {
    fn from(hit: FederatedHit) -> Self {
        Self {
            pack_id: hit.pack_id,
            pack_title: hit.pack_title,
            slug: hit.slug,
            href: hit.href,
            title: hit.title,
            author: hit.author.unwrap_or_default(),
            doc_type: hit.doc_type.to_string(),
            summary: hit.summary.unwrap_or_default(),
        }
    }
}

impl DocCardView {
    fn from_record(pack: &MountedPack, doc: DocumentRecord) -> Self {
        let href = if doc.doc_type == DocType::Video {
            format!("/video/{}/{}", pack.pack_id, doc.slug)
        } else {
            format!("/read/{}/{}", pack.pack_id, doc.slug)
        };
        Self {
            pack_id: pack.pack_id.clone(),
            pack_title: pack.reader.meta().title.clone(),
            slug: doc.slug,
            href,
            title: doc.title,
            author: doc.author.unwrap_or_default(),
            doc_type: doc.doc_type.to_string(),
            summary: doc.summary.unwrap_or_default(),
        }
    }
}

#[derive(Template)]
#[template(path = "topic.html")]
struct TopicTemplate {
    theme: Theme,
    active_profile: Option<String>,
    title: String,
    description: String,
    subtopics: Vec<SubtopicView>,
    docs: Vec<DocCardView>,
    page: usize,
    prev_page: usize,
    next_page: usize,
    has_prev: bool,
    has_next: bool,
}

struct SubtopicView {
    slug: &'static str,
    title: &'static str,
}

#[derive(Template)]
#[template(path = "read.html")]
struct ReadTemplate {
    theme: Theme,
    active_profile: Option<String>,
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
    pack_count: usize,
    total_documents: u64,
    profile: String,
    rss_mb: String,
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
    ) -> Self {
        let verify_state = if verified_file == Some(model.filename.as_str()) {
            match verified_state {
                Some("ok") => "ok".to_owned(),
                Some("mismatch") => "mismatch".to_owned(),
                Some("computed") => "computed".to_owned(),
                _ => String::new(),
            }
        } else {
            String::new()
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
}

#[derive(Deserialize)]
struct TopicQueryParams {
    page: Option<usize>,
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
}

#[derive(Deserialize)]
struct VerifyModelForm {
    filename: String,
}

async fn home_handler(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let theme = theme_from_headers(&headers);
    let current = profiles_routes::current_profile(&state, &headers);
    let active_profile = current.as_ref().map(|p| p.display_name.clone());
    let packs = state.registry.list_packs();
    let total_documents = state.registry.total_documents();

    let jump_back_in = match current {
        Some(ref profile) => match state
            .library
            .jump_back_in(&profile.profile_id, JUMP_BACK_IN_LIMIT)
        {
            Ok(items) => items.into_iter().map(JumpBackInView::from).collect(),
            Err(err) => {
                tracing::warn!(error = %err, "failed to load jump back in items");
                Vec::new()
            }
        },
        None => Vec::new(),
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

    let pillars = CIVILIZATION_PILLARS
        .iter()
        .map(|pillar| PillarView {
            slug: pillar.slug,
            title: pillar.title,
            description: pillar.description,
            doc_count: state.registry.count_by_taxon(pillar.slug),
        })
        .collect();

    render_template(&HomeTemplate {
        theme,
        active_profile,
        total_documents,
        pack_count: packs.len(),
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
    let active_profile = profiles_routes::active_profile_name(&state, &headers);
    let pack_opt = non_empty(&params.pack);
    let taxon_opt = non_empty(&params.taxon);
    let doc_type_opt = non_empty(&params.doc_type)
        .and_then(|s| pergamon_core::pack::types::DocType::from_str(&s).ok());

    let hits = search::federated_search_with_local(
        &state.registry,
        &state.library,
        &SearchParams {
            q: params.q.clone(),
            pack: pack_opt,
            taxon: taxon_opt,
            doc_type: doc_type_opt,
            limit: 25,
        },
    )
    .into_iter()
    .map(DocCardView::from)
    .collect();

    let packs = state
        .registry
        .list_packs()
        .into_iter()
        .map(|p| PackOptionView {
            pack_id: p.pack_id,
            title: p.reader.meta().title.clone(),
        })
        .collect();

    let keeper_available = state.keeper.is_available().await;

    render_template(&SearchTemplate {
        theme,
        active_profile,
        keeper_available,
        query: params.q,
        selected_pack: params.pack,
        selected_taxon: params.taxon,
        selected_type: params.doc_type,
        packs,
        hits,
    })
}

async fn topic_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(raw_slug): Path<String>,
    Query(query): Query<TopicQueryParams>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let active_profile = profiles_routes::active_profile_name(&state, &headers);
    let slug = raw_slug.trim_matches('/');
    let page = query.page.unwrap_or(1).max(1);
    let offset = (page - 1).saturating_mul(TOPIC_PAGE_SIZE);

    let (title, description, subtopics) = resolve_topic_metadata(slug);

    // Fetch enough rows from each pack to guarantee exact cross-pack title sorting and
    // accurate `has_next` detection for the requested page.
    let per_pack_fetch = offset.saturating_add(TOPIC_PAGE_SIZE).saturating_add(1);
    let mut all_docs = Vec::new();
    for pack in state.registry.list_packs() {
        match pack.reader.list_documents_by_taxon(slug, per_pack_fetch, 0) {
            Ok(docs) => {
                for doc in docs {
                    all_docs.push(DocCardView::from_record(&pack, doc));
                }
            }
            Err(err) => {
                tracing::warn!(
                    pack_id = %pack.pack_id,
                    taxon = %slug,
                    error = %err,
                    "failed to list documents by taxon; skipping pack"
                );
            }
        }
    }

    all_docs.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.pack_id.cmp(&b.pack_id))
            .then_with(|| a.slug.cmp(&b.slug))
    });

    let has_next = all_docs.len() > offset.saturating_add(TOPIC_PAGE_SIZE);
    let docs: Vec<DocCardView> = all_docs
        .into_iter()
        .skip(offset)
        .take(TOPIC_PAGE_SIZE)
        .collect();

    let has_prev = page > 1;
    let prev_page = page.saturating_sub(1).max(1);
    let next_page = page.saturating_add(1);

    render_template(&TopicTemplate {
        theme,
        active_profile,
        title,
        description,
        subtopics,
        docs,
        page,
        prev_page,
        next_page,
        has_prev,
        has_next,
    })
}

async fn read_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((pack_id, slug)): Path<(String, String)>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let current = profiles_routes::current_profile(&state, &headers);
    let is_signed_in = current.is_some();
    let active_profile = current.as_ref().map(|p| p.display_name.clone());
    let Some(pack) = state.registry.get(&pack_id) else {
        return not_found_response("Pack not found");
    };

    let doc = match pack.reader.get_document_by_slug(&slug) {
        Ok(doc) => doc,
        Err(PergamonError::NotFound(_)) => return not_found_response("Document not found"),
        Err(err) => return internal_error_response(&err),
    };

    if doc.doc_type == DocType::Video {
        return Redirect::to(&format!("/video/{pack_id}/{slug}")).into_response();
    }

    let body_bytes = match pack.reader.read_document_body(&doc) {
        Ok(bytes) => bytes,
        Err(err) => return internal_error_response(&err),
    };
    let raw_body_html = String::from_utf8_lossy(&body_bytes);
    let stripped_body_html = strip_leading_matching_h1(&raw_body_html, &doc.title);

    let (is_bookmarked, reading_lists) = if let Some(ref profile) = current {
        let existing_progress = state
            .library
            .list_reading_progress(&profile.profile_id, 500)
            .ok()
            .and_then(|items| {
                items
                    .into_iter()
                    .find(|p| p.pack_id == pack.pack_id && p.slug == doc.slug)
            });
        let (scroll_percent, video_secs) = existing_progress
            .map(|p| (p.scroll_percent, p.video_secs))
            .unwrap_or((0, 0));
        let chapter_slug = doc.parent_doc_id.map(|_| doc.slug.as_str());
        if let Err(err) = state.library.upsert_reading_progress(
            &profile.profile_id,
            &pack.pack_id,
            &doc.slug,
            &doc.title,
            chapter_slug,
            scroll_percent,
            video_secs,
        ) {
            tracing::warn!(error = %err, "failed to record reading progress");
        }

        let bookmarked = state
            .library
            .is_bookmarked(&profile.profile_id, &pack.pack_id, &doc.slug)
            .unwrap_or(false);
        let lists = state
            .library
            .list_reading_list_names(&profile.profile_id)
            .unwrap_or_default();
        (bookmarked, lists)
    } else {
        (false, Vec::new())
    };

    let current_profile_id = current.as_ref().map(|p| p.profile_id.as_str());
    let raw_annotations = match state.library.list_annotations_for_doc(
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
    let body_html = apply_inline_highlights(&stripped_body_html, &raw_annotations);
    let annotations = raw_annotations
        .into_iter()
        .map(|ann| ReaderAnnotationView::from_annotation(ann, current_profile_id))
        .collect();

    let toc: Vec<TocItemView> = doc
        .toc_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();

    let (chapters, prev_chapter, next_chapter) = load_chapter_navigation(&pack, &doc);

    let taxa = pack
        .reader
        .list_document_taxa(doc.doc_id)
        .unwrap_or_default();

    let related =
        search::find_related_across_packs(&state.registry, &pack_id, &doc, &taxa, RELATED_LIMIT)
            .into_iter()
            .map(DocCardView::from)
            .collect();

    let meta = pack.reader.meta();

    render_template(&ReadTemplate {
        theme,
        active_profile,
        is_signed_in,
        is_bookmarked,
        reading_lists,
        pack_id: pack.pack_id,
        pack_title: meta.title.clone(),
        pack_license: meta.license.clone(),
        pack_root_hash: meta.root_hash.clone(),
        slug: doc.slug,
        title: doc.title,
        author: doc.author.unwrap_or_default(),
        doc_type: doc.doc_type.to_string(),
        taxa,
        toc,
        chapters,
        prev_chapter,
        next_chapter,
        body_html,
        annotations,
        related,
    })
}

async fn asset_handler(
    State(state): State<Arc<AppState>>,
    Path((pack_id, raw_path)): Path<(String, String)>,
) -> Response {
    let Some(pack) = state.registry.get(&pack_id) else {
        return not_found_response("Pack not found");
    };

    let asset_path = raw_path.trim_start_matches('/');
    match pack.reader.get_asset_by_path(asset_path) {
        Ok((mime, bytes)) => {
            let content_type = HeaderValue::from_str(&mime)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, content_type),
                    (
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("public, max-age=86400, immutable"),
                    ),
                ],
                bytes,
            )
                .into_response()
        }
        Err(PergamonError::NotFound(_)) => not_found_response("Asset not found"),
        Err(err) => internal_error_response(&err),
    }
}

async fn export_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((pack_id, slug)): Path<(String, String)>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let Some(pack) = state.registry.get(&pack_id) else {
        return not_found_response("Pack not found");
    };

    let doc = match pack.reader.get_document_by_slug(&slug) {
        Ok(doc) => doc,
        Err(PergamonError::NotFound(_)) => return not_found_response("Document not found"),
        Err(err) => return internal_error_response(&err),
    };

    if doc.doc_type == DocType::Video {
        return Redirect::to(&format!("/video/{pack_id}/{slug}")).into_response();
    }

    let body_bytes = match pack.reader.read_document_body(&doc) {
        Ok(bytes) => bytes,
        Err(err) => return internal_error_response(&err),
    };
    let raw_body_html = String::from_utf8_lossy(&body_bytes);
    let body_html = strip_leading_matching_h1(&raw_body_html, &doc.title);

    let meta = pack.reader.meta();
    let html = build_field_sheet_html(theme, meta, &doc, &body_html);

    let safe_slug = sanitize_filename_segment(&doc.slug);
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

async fn admin_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<AdminQueryParams>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let active_profile = profiles_routes::active_profile_name(&state, &headers);
    let keeper_available = state.keeper.is_available().await;
    let mounted = state.registry.list_packs();
    let total_documents = state.registry.total_documents();
    let sync_msg = sanitize_admin_msg(query.sync_msg);
    let model_msg = sanitize_admin_msg(query.model_msg);
    let verified_file = sanitize_admin_msg(query.verified_file);
    let verified_state = sanitize_admin_msg(query.verified_state);

    let packs = mounted
        .iter()
        .map(|p| {
            let meta = p.reader.meta();
            AdminPackView {
                pack_id: p.pack_id.clone(),
                title: meta.title.clone(),
                document_count: meta.document_count,
                size_human: format_bytes_human(p.file_size_bytes),
                media_tier: meta.media_tier.to_string(),
                license: meta.license.clone(),
                root_hash_short: shorten_hash(&meta.root_hash),
            }
        })
        .collect();

    let models_dir_path = state.config.storage.models_dir.clone();
    let models_dir = models_dir_path.display().to_string();
    let detected_models = tokio::task::spawn_blocking(move || scan_models_dir(&models_dir_path))
        .await
        .ok()
        .and_then(|res| match res {
            Ok(list) => Some(list),
            Err(err) => {
                tracing::warn!(error = %err, "failed to scan offline models directory");
                None
            }
        })
        .unwrap_or_default();

    let models = detected_models
        .into_iter()
        .map(|m| {
            AdminModelView::from_detected(m, verified_file.as_deref(), verified_state.as_deref())
        })
        .collect();

    render_template(&AdminTemplate {
        theme,
        active_profile,
        keeper_available,
        pack_count: mounted.len(),
        total_documents,
        profile: state.config.profile.to_string(),
        rss_mb: read_process_rss_mb(),
        packs_dir: state.registry.packs_dir().display().to_string(),
        packs,
        models_dir,
        models,
        model_msg,
        sync_msg,
    })
}

async fn admin_models_verify_handler(
    State(state): State<Arc<AppState>>,
    Form(form): Form<VerifyModelForm>,
) -> Response {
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

        match verify_model_blake3(&model) {
            Ok((digest, Some(true))) => (
                "ok".to_owned(),
                format!(
                    "Verified {}: BLAKE3 matches manifest ({}).",
                    model.filename,
                    shorten_hash(&digest)
                ),
            ),
            Ok((digest, Some(false))) => (
                "mismatch".to_owned(),
                format!(
                    "FAILED verification for {}: BLAKE3 mismatch (computed {}).",
                    model.filename,
                    shorten_hash(&digest)
                ),
            ),
            Ok((digest, None)) => (
                "computed".to_owned(),
                format!(
                    "Computed BLAKE3 for {}: {} (no expected_blake3 in sidecar .toml manifest).",
                    model.filename, digest
                ),
            ),
            Err(err) => (
                String::new(),
                format!("Failed to verify {}: {err}", model.filename),
            ),
        }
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

async fn admin_rescan_handler(State(state): State<Arc<AppState>>) -> Response {
    if let Err(err) = state.registry.rescan() {
        tracing::error!(error = %err, "manual pack rescan failed");
    }
    Redirect::to("/admin").into_response()
}

async fn health_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let packs = state.registry.list_packs().len();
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

fn resolve_topic_metadata(slug: &str) -> (String, String, Vec<SubtopicView>) {
    if let Some(pillar) = find_pillar(slug) {
        let subtopics = pillar
            .subtopics
            .iter()
            .map(|s| SubtopicView {
                slug: s.slug,
                title: s.title,
            })
            .collect();
        return (
            pillar.title.to_owned(),
            pillar.description.to_owned(),
            subtopics,
        );
    }

    for pillar in CIVILIZATION_PILLARS {
        if let Some(sub) = pillar.subtopics.iter().find(|s| s.slug == slug) {
            return (
                sub.title.to_owned(),
                format!("{} · {}", pillar.title, pillar.description),
                Vec::new(),
            );
        }
    }

    (slug.to_owned(), String::new(), Vec::new())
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
            .and_then(|i| siblings.get(i + 1))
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

    let mut out = String::with_capacity(ARCHIVAL_CSS.len() + body_html.len() + 1024);
    let _ = write!(
        out,
        "<!DOCTYPE html>\n\
         <html lang=\"en\">\n\
         <head>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{title} · Pergamon Field Sheet</title>\n\
         <style>{ARCHIVAL_CSS}</style>\n\
         </head>\n\
         <body class=\"{}\">\n\
         <main class=\"site-main\">\n\
         <header>\n\
         <h1 class=\"reader-title\">{title}</h1>\n\
         <p class=\"reader-byline\">",
        theme.css_class(),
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

    if referer.starts_with('/') && !referer.starts_with("//") {
        return referer.to_owned();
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
        if ref_host.eq_ignore_ascii_case(host) && path.starts_with('/') && !path.starts_with("//") {
            return path.to_owned();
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
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    if let Some(kb_str) = rest.split_whitespace().next() {
                        if let Ok(kb) = kb_str.parse::<u64>() {
                            return format!("{:.1}", kb as f64 / 1024.0);
                        }
                    }
                }
            }
        }
    }
    "n/a".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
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
        // Pack A: Medicine manual + SVG asset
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
        };
        let mut writer_a = PackWriter::create(&dir.join("01-med.perg"), meta_a, cfg.clone())
            .expect("create pack A");
        let body_a = "<h2 id=\"irrigation\">Wound Irrigation</h2><p>Use clean boiled water for wound irrigation.</p>";
        let toc_a = serde_json::to_string(&vec![TocItemView {
            level: 2,
            id: "irrigation".to_owned(),
            title: "Wound Irrigation".to_owned(),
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
        writer_a.finish().expect("finish pack A");

        // Pack B: Agriculture/Water article sharing keyword "water"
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

    async fn spawn_test_server(dir: &Path) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let mut cfg = Config::default();
        cfg.storage.packs_dir = dir.to_path_buf();
        cfg.storage.data_dir = dir.join("data");
        cfg.storage.models_dir = dir.join("models");
        cfg.storage.sqlite_cache_kb = Some(512);
        cfg.storage.block_lru_mb = Some(1);
        cfg.storage.max_open_packs = Some(10);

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

    #[tokio::test]
    async fn end_to_end_router_serves_all_routes() {
        let guard = TempDirGuard::new("e2e");
        build_two_test_packs(&guard.path);
        let (addr, server_task) = spawn_test_server(&guard.path).await;

        // 1. GET /
        let home = send_http(addr, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(home.status, 200);
        let home_html = home.body_str();
        assert!(home_html.contains("Emergency:"));
        assert!(home_html.contains("Water Purification"));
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

        // 5. GET /asset/<pack_a>/<svg_path>
        let asset = send_http(
            addr,
            "GET /asset/med-pack/diagrams/splint.svg HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(asset.status, 200);
        assert_eq!(asset.header("content-type"), Some("image/svg+xml"));
        assert!(asset.body_str().contains("<svg"));

        // 6. GET /export/<pack_a>/<slug>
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

        // 9. Static brand assets: logo SVG & self-hosted Manrope font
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

    fn extract_cookie_pair(set_cookie: &str) -> String {
        set_cookie
            .split(';')
            .next()
            .expect("cookie pair")
            .trim()
            .to_owned()
    }

    async fn post_form(
        addr: std::net::SocketAddr,
        path: &str,
        body: &str,
        cookie: Option<&str>,
    ) -> HttpResponse {
        let mut req = format!(
            "POST {path} HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\n",
            body.len()
        );
        if let Some(c) = cookie {
            req.push_str(&format!("Cookie: {c}\r\n"));
        }
        req.push_str("\r\n");
        req.push_str(body);
        send_http(addr, &req).await
    }

    #[tokio::test]
    async fn local_profiles_flow_and_open_reading_when_signed_out() {
        let guard = TempDirGuard::new("profiles");
        build_two_test_packs(&guard.path);
        let (addr, server_task) = spawn_test_server(&guard.path).await;

        // 1. Open reading works completely when signed out.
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

        // 2. Create PIN-protected profile -> sets HttpOnly SameSite=Lax cookie and redirects.
        let create = post_form(
            addr,
            "/profiles/create",
            "username=Ada&display_name=Ada+Lovelace&pin=secret42",
            None,
        )
        .await;
        assert_eq!(create.status, 303);
        assert_eq!(create.header("location"), Some("/profiles"));
        let set_cookie = create.header("set-cookie").expect("session set-cookie");
        assert!(set_cookie.starts_with("pergamon_session="));
        assert!(set_cookie.contains("Path=/"));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Lax"));
        assert!(set_cookie.contains("Max-Age=2592000"));
        let cookie_pair = extract_cookie_pair(set_cookie);

        // 3. Follow redirect with cookie -> signed in as Ada Lovelace.
        let profiles_signed = send_http(
            addr,
            &format!("GET /profiles HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie_pair}\r\n\r\n"),
        )
        .await;
        assert_eq!(profiles_signed.status, 200);
        assert!(profiles_signed.body_str().contains("Ada Lovelace"));
        assert!(profiles_signed.body_str().contains("@ada"));
        assert!(profiles_signed.body_str().contains("Signed in"));

        // Home page also reflects active profile in Settings dropdown.
        let home_signed = send_http(
            addr,
            &format!("GET / HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie_pair}\r\n\r\n"),
        )
        .await;
        assert_eq!(home_signed.status, 200);
        assert!(home_signed.body_str().contains("Ada Lovelace"));

        // 4. Duplicate username is rejected cleanly.
        let dup = post_form(
            addr,
            "/profiles/create",
            "username=ada&display_name=Other&pin=",
            None,
        )
        .await;
        assert_eq!(dup.status, 409);
        assert!(dup.body_str().contains("already taken"));

        // 5. Logout revokes session in DB and clears cookie.
        let logout = post_form(addr, "/profiles/logout", "", Some(&cookie_pair)).await;
        assert_eq!(logout.status, 303);
        assert_eq!(logout.header("location"), Some("/profiles"));
        let clear_cookie = logout.header("set-cookie").expect("clear set-cookie");
        assert!(clear_cookie.contains("pergamon_session="));
        assert!(clear_cookie.contains("Max-Age=0"));

        // Even replaying the old cookie now sees Anonymous / Open Reading.
        let after_logout = send_http(
            addr,
            &format!("GET /profiles HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie_pair}\r\n\r\n"),
        )
        .await;
        assert_eq!(after_logout.status, 200);
        assert!(after_logout.body_str().contains("Anonymous / Open Reading"));

        // 6. Wrong PIN is rejected without setting a session cookie.
        let bad_login = post_form(addr, "/profiles/login", "username=ada&pin=wrong", None).await;
        assert_eq!(bad_login.status, 401);
        assert!(bad_login.header("set-cookie").is_none());
        assert!(bad_login.body_str().contains("Invalid username or PIN"));

        // 7. Correct PIN logs in again.
        let good_login =
            post_form(addr, "/profiles/login", "username=ada&pin=secret42", None).await;
        assert_eq!(good_login.status, 303);
        assert_eq!(good_login.header("location"), Some("/profiles"));
        let new_cookie = extract_cookie_pair(good_login.header("set-cookie").expect("new cookie"));
        assert_ne!(new_cookie, cookie_pair);

        let signed_again = send_http(
            addr,
            &format!("GET /profiles HTTP/1.1\r\nHost: localhost\r\nCookie: {new_cookie}\r\n\r\n"),
        )
        .await;
        assert_eq!(signed_again.status, 200);
        assert!(signed_again.body_str().contains("Signed in"));
        assert!(signed_again.body_str().contains("Ada Lovelace"));

        // 8. PIN-less profile creation while signed in revokes the previous session.
        let create_open = post_form(
            addr,
            "/profiles/create",
            "username=guest_reader&display_name=Guest+Reader&pin=",
            Some(&new_cookie),
        )
        .await;
        assert_eq!(create_open.status, 303);
        let created_guest_cookie = extract_cookie_pair(
            create_open
                .header("set-cookie")
                .expect("created guest cookie"),
        );

        // Previous session (`new_cookie`) must now be revoked in DB.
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

        // Switching via one-click login also revokes the prior session (`created_guest_cookie`).
        let switch_open = post_form(
            addr,
            "/profiles/login",
            "username=guest_reader",
            Some(&created_guest_cookie),
        )
        .await;
        assert_eq!(switch_open.status, 303);
        let guest_cookie =
            extract_cookie_pair(switch_open.header("set-cookie").expect("guest cookie"));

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

        // Multiple pergamon_session cookies: stale token first, active token second still resolves.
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

        // 1. Anonymous home has no Jump Back In strip, and exposes Wave 2 nav links.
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

        // 2. Freshly signed-in profile with no bookmarks or progress still has no Jump Back In tiles.
        let create = post_form(
            addr,
            "/profiles/create",
            "username=linus&display_name=Linus&pin=",
            None,
        )
        .await;
        assert_eq!(create.status, 303);
        let cookie = extract_cookie_pair(create.header("set-cookie").expect("session cookie"));

        let empty_home = send_http(
            addr,
            &format!("GET / HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\n\r\n"),
        )
        .await;
        assert_eq!(empty_home.status, 200);
        assert!(!empty_home.body_str().contains("Jump Back In"));
        assert!(!empty_home.body_str().contains("jump-back-grid"));

        // 3. Adding a real bookmark makes Jump Back In appear on home.
        let add_bm = post_form(
            addr,
            "/bookmarks/add",
            "pack_id=agri-pack&slug=sand-filtration&title=Biosand+Water+Filtration&list_name=Water&redirect_to=%2Fread%2Fagri-pack%2Fsand-filtration",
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

        // 4. Opening a reader page while signed in records reading progress and preserves existing scroll%.
        let set_prog = post_form(
            addr,
            "/progress/update",
            "pack_id=med-pack&slug=wound-irrigation&title=Emergency+Wound+Water+Care&scroll_percent=65&video_secs=0&redirect_to=%2F",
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
        assert!(read_signed.body_str().contains("action=\"/bookmarks/add\""));
        assert!(read_signed.body_str().contains("action=\"/notes/add\""));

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

        let create = post_form(
            addr,
            "/profiles/create",
            "username=curie&display_name=Marie+Curie&pin=",
            None,
        )
        .await;
        assert_eq!(create.status, 303);
        let cookie = extract_cookie_pair(create.header("set-cookie").expect("session cookie"));

        // 1. Add a private green highlight.
        let add_private = post_form(
            addr,
            "/notes/add",
            "pack_id=med-pack&slug=wound-irrigation&doc_title=Emergency+Wound+Water+Care&text_quote=clean+boiled+water&note_body=Boil+before+use&color=green&redirect_to=%2Fread%2Fmed-pack%2Fwound-irrigation",
            Some(&cookie),
        )
        .await;
        assert_eq!(add_private.status, 303);
        assert_eq!(
            add_private.header("location"),
            Some("/read/med-pack/wound-irrigation")
        );

        // Signed-in owner sees inline <mark class="hl hl-green"> and note.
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

        // Anonymous reader does NOT see private highlight or note.
        let anon_read1 = send_http(
            addr,
            "GET /read/med-pack/wound-irrigation HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(anon_read1.status, 200);
        let anon_html1 = anon_read1.body_str();
        assert!(!anon_html1.contains("<mark class=\"hl hl-green\""));
        assert!(!anon_html1.contains("Boil before use"));

        // 2. Add a public rose highlight -> anonymous reader sees it inline.
        let add_public = post_form(
            addr,
            "/notes/add",
            "pack_id=med-pack&slug=wound-irrigation&doc_title=Emergency+Wound+Water+Care&text_quote=wound+irrigation&note_body=Community+field+tip&color=rose&is_public=1&redirect_to=%2Fread%2Fmed-pack%2Fwound-irrigation",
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
    async fn unified_search_returns_pack_local_wiki_and_upload_hits() {
        let guard = TempDirGuard::new("unified_search");
        build_two_test_packs(&guard.path);
        let (addr, server_task) = spawn_test_server(&guard.path).await;

        // 1. Create a Local Wiki article via mounted POST /wiki/new.
        let wiki_create = post_form(
            addr,
            "/wiki/new",
            "title=Cistern+Water+Checklist&taxonomy=agriculture&body_md=Inspect+the+cistern+water+valve+weekly.&change_note=Initial",
            None,
        )
        .await;
        assert_eq!(wiki_create.status, 303);
        let wiki_loc = wiki_create
            .header("location")
            .expect("wiki redirect")
            .to_owned();
        assert_eq!(wiki_loc, "/wiki/cistern-water-checklist");

        // 2. Upload a Markdown file via mounted POST /upload.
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
            "POST /upload HTTP/1.1\r\n\
             Host: localhost\r\n\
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

        // 3. Unified GET /search?q=water merges pack docs, wiki article, and uploaded file.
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

        // 4. Pack filter for local wiki returns only the wiki hit.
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

        // 5. Pack filter for uploads returns only the uploaded file hit.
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

        let admin = send_http(addr, "GET /admin HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(admin.status, 200);
        let admin_html = admin.body_str();
        assert!(admin_html.contains("Offline AI Models"));
        assert!(admin_html.contains("qwen2.5-1.5b-q4.gguf"));
        assert!(admin_html.contains("Qwen 2.5 1.5B Field"));
        assert!(admin_html.contains("tier2"));
        assert!(admin_html.contains("~1536 MB RAM"));
        assert!(admin_html.contains("llama-server -m qwen2.5-1.5b-q4.gguf"));
        assert!(admin_html.contains("action=\"/admin/models/verify\""));

        let verify = post_form(
            addr,
            "/admin/models/verify",
            "filename=qwen2.5-1.5b-q4.gguf",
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

        server_task.abort();
    }
}

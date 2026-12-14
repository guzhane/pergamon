//! HTTP routes for local wiki and field notes (PGM-404 / PGM-707).

use std::collections::HashMap;
use std::io::ErrorKind;
use std::sync::Arc;

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Deserialize;

use pergamon_core::error::PergamonError;
use pergamon_core::library::LibraryDb;
use pergamon_core::library::wiki::{
    DEFAULT_WIKI_AUTHOR, WikiArticle, WikiDiffLine, WikiRevision, diff_lines,
};
use pergamon_core::taxonomy::CIVILIZATION_PILLARS;

use crate::profiles_routes;
use crate::routes::{AppState, theme_from_headers};
use crate::theme::Theme;

const WIKI_INDEX_LIMIT: usize = 200;
/// Maximum number of recently updated notes listed in the Field Notes sidebar.
const WIKI_SIDEBAR_LIMIT: usize = 40;
const MAX_HISTORY_REVISIONS: usize = 50;
const DIFF_CONTEXT_LINES: usize = 3;

/// Returns the sub-router for local wiki & field notes authoring, viewing, and history.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/wiki", get(wiki_index_handler))
        .route(
            "/wiki/new",
            get(wiki_new_form_handler).post(wiki_create_handler),
        )
        .route("/wiki/{slug}", get(wiki_view_handler))
        .route(
            "/wiki/{slug}/edit",
            get(wiki_edit_form_handler).post(wiki_edit_submit_handler),
        )
        .route("/wiki/{slug}/history", get(wiki_history_handler))
        .route("/wiki/{slug}/restore/{rev_id}", post(wiki_restore_handler))
}

#[derive(Template)]
#[template(path = "wiki_index.html")]
struct WikiIndexTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    sidebar_notes: Vec<SidebarNote>,
    articles: Vec<WikiArticle>,
}

#[derive(Template)]
#[template(path = "wiki_view.html")]
struct WikiViewTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    sidebar_notes: Vec<SidebarNote>,
    article: WikiArticle,
    revision: WikiRevision,
    rev_short_id: String,
    revision_count: usize,
    body_html: String,
}

#[derive(Template)]
#[template(path = "wiki_edit.html")]
struct WikiEditTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    sidebar_notes: Vec<SidebarNote>,
    is_edit: bool,
    slug: String,
    title: String,
    taxonomy_csv: String,
    body_md: String,
    change_note: String,
    author_name: String,
    author_placeholder: String,
    error: Option<String>,
    pillar_hints: Vec<&'static str>,
}

#[derive(Template)]
#[template(path = "wiki_history.html")]
struct WikiHistoryTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    sidebar_notes: Vec<SidebarNote>,
    article: WikiArticle,
    total_revisions: usize,
    truncated_history: bool,
    compare_label: String,
    compare_diff: Vec<DiffLineView>,
    revisions: Vec<RevisionTimelineItem>,
}

/// One entry in the shared Field Notes sidebar (`_wiki_sidebar.html`).
struct SidebarNote {
    slug: String,
    title: String,
    updated_label: String,
    is_current: bool,
}

/// Loads the most recently updated notes for the sidebar, marking `current_slug` as active.
///
/// The sidebar is navigation chrome: a failure here must never block the page itself, so
/// errors are logged and rendered as an empty list.
async fn load_sidebar_notes(state: &Arc<AppState>, current_slug: &str) -> Vec<SidebarNote> {
    let state_bg = Arc::clone(state);
    let articles = tokio::task::spawn_blocking(move || {
        state_bg.library.list_wiki_articles(WIKI_SIDEBAR_LIMIT)
    })
    .await;
    match articles {
        Ok(Ok(articles)) => sidebar_notes_from(&articles, current_slug),
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "failed to list wiki articles for sidebar");
            Vec::new()
        }
        Err(err) => {
            tracing::warn!(error = %err, "blocking wiki sidebar task failed");
            Vec::new()
        }
    }
}

fn sidebar_notes_from(articles: &[WikiArticle], current_slug: &str) -> Vec<SidebarNote> {
    articles
        .iter()
        .take(WIKI_SIDEBAR_LIMIT)
        .map(|a| SidebarNote {
            slug: a.slug.clone(),
            title: a.title.clone(),
            // `updated_at` is an ISO-8601 UTC timestamp; the sidebar only shows the date.
            updated_label: a.updated_at.chars().take(10).collect(),
            is_current: !current_slug.is_empty() && a.slug == current_slug,
        })
        .collect()
}

struct DiffLineView {
    kind: &'static str,
    prefix: &'static str,
    text: String,
}

struct RevisionTimelineItem {
    rev_id: String,
    short_id: String,
    author_name: String,
    change_note: String,
    created_at: String,
    is_current: bool,
    is_conflict: bool,
    is_compared: bool,
}

#[derive(Deserialize)]
struct CreateWikiForm {
    title: String,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    taxonomy: String,
    #[serde(default)]
    body_md: String,
    #[serde(default)]
    change_note: String,
    #[serde(default)]
    author_name: String,
}

#[derive(Deserialize)]
struct EditWikiForm {
    title: String,
    #[serde(default)]
    taxonomy: String,
    #[serde(default)]
    body_md: String,
    #[serde(default)]
    change_note: String,
    #[serde(default)]
    author_name: String,
}

#[derive(Deserialize)]
struct HistoryQueryParams {
    compare: Option<String>,
}

async fn wiki_index_handler(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let state_bg = Arc::clone(&state);

    let res = tokio::task::spawn_blocking(move || {
        let active_profile = profiles_routes::active_profile_name(&state_bg, &headers);
        let articles = state_bg.library.list_wiki_articles(WIKI_INDEX_LIMIT)?;
        Ok::<_, PergamonError>((active_profile, articles))
    })
    .await;

    let (active_profile, articles) = match res {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            tracing::error!(error = %err, "failed to list wiki articles");
            return internal_error();
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking wiki_index task failed");
            return internal_error();
        }
    };

    render_template(
        StatusCode::OK,
        &WikiIndexTemplate {
            theme,
            active_profile,
            keeper_available,
            sidebar_notes: sidebar_notes_from(&articles, ""),
            articles,
        },
    )
}

async fn wiki_new_form_handler(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let state_bg = Arc::clone(&state);
    let active_profile = tokio::task::spawn_blocking(move || {
        profiles_routes::active_profile_name(&state_bg, &headers)
    })
    .await
    .ok()
    .flatten();
    let author_placeholder = default_author_label(active_profile.as_deref());

    render_template(
        StatusCode::OK,
        &WikiEditTemplate {
            theme,
            active_profile,
            keeper_available,
            sidebar_notes: load_sidebar_notes(&state, "").await,
            is_edit: false,
            slug: String::new(),
            title: String::new(),
            taxonomy_csv: String::new(),
            body_md: String::new(),
            change_note: String::new(),
            author_name: String::new(),
            author_placeholder,
            error: None,
            pillar_hints: pillar_hint_slugs(),
        },
    )
}

async fn wiki_create_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<CreateWikiForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let state_bg = Arc::clone(&state);

    let title = form.title.clone();
    let slug = form.slug.clone();
    let taxonomy_raw = form.taxonomy.clone();
    let body_md = form.body_md.clone();
    let change_note = form.change_note.clone();
    let author_raw = form.author_name.clone();

    let res = tokio::task::spawn_blocking(move || {
        let current = profiles_routes::current_profile(&state_bg, &headers);
        let active_profile = current.as_ref().map(|p| p.display_name.clone());
        let effective_author =
            resolve_author(&state_bg.library, &author_raw, active_profile.as_deref());
        let taxonomy = parse_taxonomy_csv(&taxonomy_raw);
        let slug_override = (!slug.trim().is_empty()).then_some(slug.as_str());

        let outcome = state_bg.library.create_wiki_article(
            &title,
            slug_override,
            &body_md,
            &effective_author,
            &taxonomy,
            &change_note,
        );
        (active_profile, outcome)
    })
    .await;

    let (active_profile, outcome) = match res {
        Ok(pair) => pair,
        Err(err) => {
            tracing::error!(error = %err, "blocking wiki_create task failed");
            return internal_error();
        }
    };
    let author_placeholder = default_author_label(active_profile.as_deref());

    match outcome {
        Ok(created) => Redirect::to(&format!("/wiki/{}", created.article.slug)).into_response(),
        Err(err) => {
            let (status, message) = classify_wiki_write_error(&err);
            render_template(
                status,
                &WikiEditTemplate {
                    theme,
                    active_profile,
                    keeper_available,
                    sidebar_notes: load_sidebar_notes(&state, "").await,
                    is_edit: false,
                    slug: form.slug,
                    title: form.title,
                    taxonomy_csv: form.taxonomy,
                    body_md: form.body_md,
                    change_note: form.change_note,
                    author_name: form.author_name,
                    author_placeholder,
                    error: Some(message),
                    pillar_hints: pillar_hint_slugs(),
                },
            )
        }
    }
}

async fn wiki_view_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let state_bg = Arc::clone(&state);
    let slug_bg = slug.clone();

    let res = tokio::task::spawn_blocking(move || {
        let active_profile = profiles_routes::active_profile_name(&state_bg, &headers);
        let Some(doc) = state_bg.library.get_wiki_article(&slug_bg)? else {
            return Ok::<_, PergamonError>(None);
        };
        let revision_count = state_bg
            .library
            .list_wiki_revisions(&doc.article.article_id)
            .map(|revs| revs.len())
            .unwrap_or(1);
        Ok(Some((active_profile, doc, revision_count)))
    })
    .await;

    let (active_profile, doc, revision_count) = match res {
        Ok(Ok(Some(triple))) => triple,
        Ok(Ok(None)) => return not_found("Wiki article not found"),
        Ok(Err(err)) => {
            tracing::error!(slug = %slug, error = %err, "failed to load wiki article");
            return internal_error();
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking wiki_view task failed");
            return internal_error();
        }
    };

    let rev_short_id = short_rev_id(&doc.revision.rev_id);

    render_template(
        StatusCode::OK,
        &WikiViewTemplate {
            theme,
            active_profile,
            keeper_available,
            sidebar_notes: load_sidebar_notes(&state, &doc.article.slug).await,
            article: doc.article,
            revision: doc.revision,
            rev_short_id,
            revision_count,
            body_html: doc.body_html,
        },
    )
}

async fn wiki_edit_form_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let state_bg = Arc::clone(&state);
    let slug_bg = slug.clone();

    let res = tokio::task::spawn_blocking(move || {
        let active_profile = profiles_routes::active_profile_name(&state_bg, &headers);
        let doc = state_bg.library.get_wiki_article(&slug_bg)?;
        Ok::<_, PergamonError>((active_profile, doc))
    })
    .await;

    let (active_profile, doc) = match res {
        Ok(Ok((active_profile, Some(doc)))) => (active_profile, doc),
        Ok(Ok((_, None))) => return not_found("Wiki article not found"),
        Ok(Err(err)) => {
            tracing::error!(slug = %slug, error = %err, "failed to load wiki article for edit");
            return internal_error();
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking wiki_edit_form task failed");
            return internal_error();
        }
    };
    let author_placeholder = default_author_label(active_profile.as_deref());

    render_template(
        StatusCode::OK,
        &WikiEditTemplate {
            theme,
            active_profile,
            keeper_available,
            sidebar_notes: load_sidebar_notes(&state, &doc.article.slug).await,
            is_edit: true,
            slug: doc.article.slug,
            title: doc.article.title,
            taxonomy_csv: doc.article.taxonomy.join(", "),
            body_md: doc.revision.body_md,
            change_note: String::new(),
            author_name: String::new(),
            author_placeholder,
            error: None,
            pillar_hints: pillar_hint_slugs(),
        },
    )
}

async fn wiki_edit_submit_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Form(form): Form<EditWikiForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let state_bg = Arc::clone(&state);

    let slug_bg = slug.clone();
    let title = form.title.clone();
    let taxonomy_raw = form.taxonomy.clone();
    let body_md = form.body_md.clone();
    let change_note = form.change_note.clone();
    let author_raw = form.author_name.clone();

    let res = tokio::task::spawn_blocking(move || {
        let active_profile = profiles_routes::active_profile_name(&state_bg, &headers);
        let effective_author =
            resolve_author(&state_bg.library, &author_raw, active_profile.as_deref());
        let taxonomy = parse_taxonomy_csv(&taxonomy_raw);
        let outcome = state_bg.library.edit_wiki_article(
            &slug_bg,
            &title,
            &body_md,
            &effective_author,
            &taxonomy,
            &change_note,
        );
        (active_profile, outcome)
    })
    .await;

    let (active_profile, outcome) = match res {
        Ok(pair) => pair,
        Err(err) => {
            tracing::error!(error = %err, "blocking wiki_edit_submit task failed");
            return internal_error();
        }
    };
    let author_placeholder = default_author_label(active_profile.as_deref());

    match outcome {
        Ok(updated) => Redirect::to(&format!("/wiki/{}", updated.article.slug)).into_response(),
        Err(PergamonError::NotFound(_)) => not_found("Wiki article not found"),
        Err(err) => {
            let (status, message) = classify_wiki_write_error(&err);
            render_template(
                status,
                &WikiEditTemplate {
                    theme,
                    active_profile,
                    keeper_available,
                    sidebar_notes: load_sidebar_notes(&state, &slug).await,
                    is_edit: true,
                    slug,
                    title: form.title,
                    taxonomy_csv: form.taxonomy,
                    body_md: form.body_md,
                    change_note: form.change_note,
                    author_name: form.author_name,
                    author_placeholder,
                    error: Some(message),
                    pillar_hints: pillar_hint_slugs(),
                },
            )
        }
    }
}

async fn wiki_history_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<HistoryQueryParams>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let state_bg = Arc::clone(&state);
    let slug_bg = slug.clone();

    let res = tokio::task::spawn_blocking(move || {
        let active_profile = profiles_routes::active_profile_name(&state_bg, &headers);
        let Some(doc) = state_bg.library.get_wiki_article(&slug_bg)? else {
            return Ok::<_, PergamonError>(None);
        };
        let raw_revisions = state_bg
            .library
            .list_wiki_revisions(&doc.article.article_id)?;
        Ok(Some((active_profile, doc, raw_revisions)))
    })
    .await;

    let (active_profile, doc, raw_revisions) = match res {
        Ok(Ok(Some(triple))) => triple,
        Ok(Ok(None)) => return not_found("Wiki article not found"),
        Ok(Err(err)) => {
            tracing::error!(slug = %slug, error = %err, "failed to load wiki history");
            return internal_error();
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking wiki_history task failed");
            return internal_error();
        }
    };

    let by_id: HashMap<&str, &WikiRevision> = raw_revisions
        .iter()
        .map(|r| (r.rev_id.as_str(), r))
        .collect();

    let current_rev = doc
        .article
        .current_rev_id
        .as_deref()
        .and_then(|id| by_id.get(id).copied())
        .or_else(|| raw_revisions.first())
        .unwrap_or(&doc.revision);

    let (compare_label, compare_diff, compared_rev_id) = build_comparison_diff(
        &raw_revisions,
        &by_id,
        current_rev,
        query.compare.as_deref(),
    );

    let total_revisions = raw_revisions.len();
    let truncated_history = total_revisions > MAX_HISTORY_REVISIONS;

    let revisions = raw_revisions
        .iter()
        .take(MAX_HISTORY_REVISIONS)
        .map(|rev| RevisionTimelineItem {
            is_current: rev.rev_id == current_rev.rev_id,
            is_conflict: rev.is_conflict,
            is_compared: compared_rev_id.as_deref() == Some(rev.rev_id.as_str()),
            short_id: short_rev_id(&rev.rev_id),
            rev_id: rev.rev_id.clone(),
            author_name: rev.author_name.clone(),
            change_note: rev.change_note.clone(),
            created_at: rev.created_at.clone(),
        })
        .collect();

    render_template(
        StatusCode::OK,
        &WikiHistoryTemplate {
            theme,
            active_profile,
            keeper_available,
            sidebar_notes: load_sidebar_notes(&state, &doc.article.slug).await,
            article: doc.article,
            total_revisions,
            truncated_history,
            compare_label,
            compare_diff,
            revisions,
        },
    )
}

async fn wiki_restore_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((slug, rev_id)): Path<(String, String)>,
) -> Response {
    let state_bg = Arc::clone(&state);
    let slug_bg = slug.clone();
    let rev_bg = rev_id.clone();

    let res = tokio::task::spawn_blocking(move || {
        let active_profile = profiles_routes::active_profile_name(&state_bg, &headers);
        let author = default_author_label(active_profile.as_deref());
        state_bg
            .library
            .restore_wiki_revision(&slug_bg, &rev_bg, &author)
    })
    .await;

    match res {
        Ok(Ok(restored)) => {
            Redirect::to(&format!("/wiki/{}", restored.article.slug)).into_response()
        }
        Ok(Err(PergamonError::NotFound(_))) => not_found("Wiki article or revision not found"),
        Ok(Err(err)) => {
            tracing::error!(slug = %slug, rev_id = %rev_id, error = %err, "failed to restore wiki revision");
            internal_error()
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking wiki_restore task failed");
            internal_error()
        }
    }
}

impl From<WikiDiffLine> for DiffLineView {
    fn from(line: WikiDiffLine) -> Self {
        match line {
            WikiDiffLine::Context(text) => Self {
                kind: "context",
                prefix: " ",
                text,
            },
            WikiDiffLine::Added(text) => Self {
                kind: "added",
                prefix: "+",
                text,
            },
            WikiDiffLine::Removed(text) => Self {
                kind: "removed",
                prefix: "-",
                text,
            },
        }
    }
}

fn build_comparison_diff(
    revisions: &[WikiRevision],
    by_id: &HashMap<&str, &WikiRevision>,
    current_rev: &WikiRevision,
    requested_compare: Option<&str>,
) -> (String, Vec<DiffLineView>, Option<String>) {
    let cur_short = short_rev_id(&current_rev.rev_id);

    if let Some(cmp_id) = requested_compare.map(str::trim).filter(|s| !s.is_empty())
        && let Some(&cmp_rev) = by_id.get(cmp_id)
        && cmp_rev.rev_id != current_rev.rev_id
    {
        let cmp_short = short_rev_id(&cmp_rev.rev_id);
        let diff = trim_diff_to_hunks(
            diff_lines(&cmp_rev.body_md, &current_rev.body_md),
            DIFF_CONTEXT_LINES,
        );
        return (
            format!("Diff: revision {cmp_short} → current revision {cur_short}"),
            diff,
            Some(cmp_rev.rev_id.clone()),
        );
    }

    let previous_rev = current_rev
        .parent_rev_id
        .as_deref()
        .and_then(|pid| by_id.get(pid).copied())
        .or_else(|| revisions.iter().find(|r| r.rev_id != current_rev.rev_id));

    if let Some(prev) = previous_rev {
        let prev_short = short_rev_id(&prev.rev_id);
        let diff = trim_diff_to_hunks(
            diff_lines(&prev.body_md, &current_rev.body_md),
            DIFF_CONTEXT_LINES,
        );
        (
            format!("Latest diff: revision {prev_short} → current revision {cur_short}"),
            diff,
            Some(prev.rev_id.clone()),
        )
    } else {
        let diff = trim_diff_to_hunks(diff_lines("", &current_rev.body_md), DIFF_CONTEXT_LINES);
        (format!("Initial revision {cur_short}"), diff, None)
    }
}

/// Trims a full line diff to changed hunks plus `context` unchanged lines around each change,
/// inserting compact hunk separators where unchanged regions are omitted.
fn trim_diff_to_hunks(lines: Vec<WikiDiffLine>, context: usize) -> Vec<DiffLineView> {
    let len = lines.len();
    if len == 0 {
        return Vec::new();
    }

    let mut keep = vec![false; len];
    let mut has_changes = false;
    for (idx, line) in lines.iter().enumerate() {
        if !matches!(line, WikiDiffLine::Context(_)) {
            has_changes = true;
            let start = idx.saturating_sub(context);
            let end = (idx + context + 1).min(len);
            for slot in &mut keep[start..end] {
                *slot = true;
            }
        }
    }

    if !has_changes {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut skipped = 0usize;
    for (idx, line) in lines.into_iter().enumerate() {
        if keep[idx] {
            if skipped > 0 {
                let plural = if skipped == 1 { "" } else { "s" };
                out.push(DiffLineView {
                    kind: "hunk",
                    prefix: "⋯",
                    text: format!("{skipped} unchanged line{plural} omitted"),
                });
                skipped = 0;
            }
            out.push(DiffLineView::from(line));
        } else {
            skipped += 1;
        }
    }
    if skipped > 0 {
        let plural = if skipped == 1 { "" } else { "s" };
        out.push(DiffLineView {
            kind: "hunk",
            prefix: "⋯",
            text: format!("{skipped} unchanged line{plural} omitted"),
        });
    }
    out
}

/// Resolves wiki revision author attribution safely:
/// - Signed-in readers are always attributed to their authenticated `Profile` display name
///   (ignoring any spoofed `form_author`).
/// - Anonymous readers supplying a name that matches any PIN-protected profile's `username`
///   or `display_name` (case-insensitive) receive an `" (unverified)"` suffix so signed-in
///   authors cannot be impersonated.
fn resolve_author(library: &LibraryDb, form_author: &str, active_profile: Option<&str>) -> String {
    if let Some(authenticated) = active_profile.map(str::trim).filter(|s| !s.is_empty()) {
        return authenticated.to_owned();
    }

    let trimmed = form_author.trim();
    if trimmed.is_empty() {
        return DEFAULT_WIKI_AUTHOR.to_owned();
    }

    let candidate_norm = normalize_author_identifier(trimmed);
    if !candidate_norm.is_empty()
        && let Ok(profiles) = library.list_profiles()
    {
        let matches_protected = profiles.iter().any(|p| {
            p.has_pin
                && (normalize_author_identifier(&p.username) == candidate_norm
                    || normalize_author_identifier(&p.display_name) == candidate_norm)
        });
        if matches_protected {
            return format!("{trimmed} (unverified)");
        }
    }

    trimmed.to_owned()
}

fn normalize_author_identifier(raw: &str) -> String {
    raw.trim_start_matches('@')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn default_author_label(active_profile: Option<&str>) -> String {
    active_profile
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_WIKI_AUTHOR)
        .to_owned()
}

fn parse_taxonomy_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|part| part.trim().to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect()
}

fn pillar_hint_slugs() -> Vec<&'static str> {
    CIVILIZATION_PILLARS.iter().map(|p| p.slug).collect()
}

fn short_rev_id(rev_id: &str) -> String {
    let n = rev_id.chars().count();
    rev_id.chars().skip(n.saturating_sub(8)).collect()
}

fn classify_wiki_write_error(err: &PergamonError) -> (StatusCode, String) {
    match err {
        PergamonError::Io(io_err) if io_err.kind() == ErrorKind::AlreadyExists => (
            StatusCode::CONFLICT,
            "An article with that URL slug already exists. Choose a different title or slug."
                .to_owned(),
        ),
        PergamonError::Io(io_err) if io_err.kind() == ErrorKind::InvalidInput => {
            (StatusCode::BAD_REQUEST, io_err.to_string())
        }
        _ => {
            tracing::error!(error = %err, "failed to save wiki article");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save field note due to an internal error.".to_owned(),
            )
        }
    }
}

fn render_template<T: Template>(status: StatusCode, tmpl: &T) -> Response {
    match tmpl.render() {
        Ok(html) => (status, Html(html)).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "wiki template render failed");
            internal_error()
        }
    }
}

fn not_found(msg: &'static str) -> Response {
    (StatusCode::NOT_FOUND, msg).into_response()
}

fn internal_error() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_notes_mark_only_the_current_slug_and_shorten_dates() {
        let article = |slug: &str, title: &str| WikiArticle {
            article_id: format!("id-{slug}"),
            slug: slug.to_string(),
            title: title.to_string(),
            summary: String::new(),
            taxonomy: Vec::new(),
            current_rev_id: None,
            has_conflict: false,
            created_at: "2026-01-02T03:04:05Z".to_string(),
            updated_at: "2026-05-06T07:08:09Z".to_string(),
        };
        let articles = vec![article("cistern", "Cistern"), article("forge", "Forge")];

        let notes = sidebar_notes_from(&articles, "forge");
        assert_eq!(notes.len(), 2);
        assert!(!notes[0].is_current);
        assert!(notes[1].is_current);
        assert_eq!(notes[1].title, "Forge");
        assert_eq!(notes[0].updated_label, "2026-05-06");

        // Index and "new note" pages pass an empty slug: nothing is highlighted.
        assert!(
            sidebar_notes_from(&articles, "")
                .iter()
                .all(|n| !n.is_current)
        );

        let many: Vec<WikiArticle> = (0..WIKI_SIDEBAR_LIMIT + 5)
            .map(|i| article(&format!("n{i}"), "Note"))
            .collect();
        assert_eq!(sidebar_notes_from(&many, "").len(), WIKI_SIDEBAR_LIMIT);
    }
    use pergamon_core::config::Config;
    use pergamon_core::library::LibraryDb;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use crate::registry::PackRegistry;
    use crate::security::fetch_test_csrf;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path =
                std::env::temp_dir().join(format!("pergamon_wiki_routes_{name}_{pid}_{seq}"));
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
        body: String,
    }

    impl HttpResponse {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    async fn send_http(addr: std::net::SocketAddr, request: &str) -> HttpResponse {
        let mut stream = TcpStream::connect(addr).await.expect("connect test server");
        let wire_request = if request.to_ascii_lowercase().contains("\r\nconnection:") {
            request.to_owned()
        } else {
            request.replacen("\r\n\r\n", "\r\nConnection: close\r\n\r\n", 1)
        };
        stream
            .write_all(wire_request.as_bytes())
            .await
            .expect("write HTTP request");

        let mut buf = Vec::new();
        stream
            .read_to_end(&mut buf)
            .await
            .expect("read HTTP response");

        let split_pos = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header separator");
        let head = std::str::from_utf8(&buf[..split_pos]).expect("utf-8 headers");
        let body = String::from_utf8(buf[split_pos + 4..].to_vec()).expect("utf-8 body");

        let mut lines = head.split("\r\n");
        let status_line = lines.next().expect("status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status");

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

    fn post_form_request(
        path: &str,
        form_body: &str,
        csrf_cookie: &str,
        csrf_token: &str,
        extra_cookie: Option<&str>,
    ) -> String {
        let cookie = match extra_cookie {
            Some(c) => format!("{csrf_cookie}; {c}"),
            None => csrf_cookie.to_owned(),
        };
        format!(
            "POST {path}?_csrf={csrf_token} HTTP/1.1\r\n\
             Host: localhost\r\n\
             Cookie: {cookie}\r\n\
             Content-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\n\
             \r\n\
             {form_body}",
            form_body.len()
        )
    }

    async fn spawn_test_wiki_server() -> (
        std::net::SocketAddr,
        Arc<AppState>,
        TempDirGuard,
        tokio::task::JoinHandle<()>,
    ) {
        let guard = TempDirGuard::new("e2e");
        let packs_dir = guard.path.join("packs");
        std::fs::create_dir_all(&packs_dir).expect("create packs dir");

        let mut cfg = Config::default();
        cfg.storage.packs_dir = packs_dir;
        cfg.storage.data_dir = guard.path.join("data");
        let registry = PackRegistry::new(&cfg).expect("create registry");
        let library = Arc::new(LibraryDb::open_in_memory().expect("open in-memory library db"));

        let state = Arc::new(AppState {
            keeper: Arc::new(crate::keeper::client::KeeperClient::from_config(&cfg)),
            config: cfg,
            registry,
            library,
        });
        let app = crate::routes::build_router(Arc::clone(&state));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        (addr, state, guard, handle)
    }

    #[tokio::test]
    async fn wiki_end_to_end_create_view_edit_history_and_restore_flow() {
        let (addr, state, _guard, handle) = spawn_test_wiki_server().await;
        let (csrf_cookie, csrf_token) = fetch_test_csrf(addr).await;

        // 1. Empty index page renders cleanly with New Field Note CTA.
        let idx = send_http(addr, "GET /wiki HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(idx.status, 200);
        assert!(idx.body.contains("Field Notes"));
        assert!(idx.body.contains("/wiki/new"));

        // 2. New form renders with anonymous default placeholder.
        let new_form = send_http(addr, "GET /wiki/new HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(new_form.status, 200);
        assert!(new_form.body.contains(DEFAULT_WIKI_AUTHOR));

        // 3. Anonymous POST /wiki/new creates article, escapes raw HTML, and redirects.
        let create_body = "title=Solar+Water+Still\
            &slug=\
            &taxonomy=agriculture%2Fwater%2C+local\
            &body_md=%23+Field+Procedure%0A%0ADig+a+pit+and+place+cup.%0A%0A%3Cscript%3Ealert(1)%3C%2Fscript%3E\
            &change_note=Initial+still+notes\
            &author_name=";
        let created = send_http(
            addr,
            &post_form_request("/wiki/new", create_body, &csrf_cookie, &csrf_token, None),
        )
        .await;
        assert_eq!(created.status, 303);
        assert_eq!(created.header("location"), Some("/wiki/solar-water-still"));

        // Duplicate slug returns 409 Conflict.
        let dup = send_http(
            addr,
            &post_form_request("/wiki/new", create_body, &csrf_cookie, &csrf_token, None),
        )
        .await;
        assert_eq!(dup.status, 409);
        assert!(dup.body.contains("already exists"));

        // 4. GET /wiki/solar-water-still renders sanitized Markdown and metadata.
        let view1 = send_http(
            addr,
            "GET /wiki/solar-water-still HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(view1.status, 200);
        assert!(view1.body.contains("Solar Water Still"));
        assert!(view1.body.contains("<h1>Field Procedure</h1>"));
        assert!(view1.body.contains("Dig a pit and place cup."));
        assert!(view1.body.contains(DEFAULT_WIKI_AUTHOR));
        assert!(view1.body.contains("agriculture/water"));
        assert!(!view1.body.contains("<script>alert(1)</script>"));
        assert!(view1.body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));

        let rev1_id = state
            .library
            .get_wiki_article("solar-water-still")
            .expect("get article")
            .expect("exists")
            .revision
            .rev_id;

        // 5. Simulate a sync conflict banner on view page, then resolve via signed-in profile edit.
        state
            .library
            .conn()
            .execute(
                "UPDATE wiki_articles SET has_conflict = 1 WHERE slug = 'solar-water-still'",
                [],
            )
            .expect("set conflict flag");
        let conflict_view = send_http(
            addr,
            "GET /wiki/solar-water-still HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(conflict_view.status, 200);
        assert!(conflict_view.body.contains("Sync conflict detected"));

        // Create a PIN-protected local profile to verify both automatic attribution and anti-spoofing.
        let profile = state
            .library
            .create_profile("ada", "Ada Lovelace", Some("pin1234"))
            .expect("create profile");
        let session_token = state
            .library
            .create_session(&profile.profile_id)
            .expect("create session");
        let cookie_header = format!("{}={}", profiles_routes::SESSION_COOKIE_NAME, session_token);

        // Anonymous attempt to spoof PIN-protected author gets marked "(unverified)".
        let spoof_body =
            "title=Spoof+Check&taxonomy=local&body_md=Testing+author&author_name=Ada+Lovelace";
        let spoof_resp = send_http(
            addr,
            &post_form_request("/wiki/new", spoof_body, &csrf_cookie, &csrf_token, None),
        )
        .await;
        assert_eq!(spoof_resp.status, 303);
        let spoofed_doc = state
            .library
            .get_wiki_article("spoof-check")
            .expect("get spoof check")
            .expect("exists");
        assert_eq!(
            spoofed_doc.revision.author_name,
            "Ada Lovelace (unverified)"
        );

        let edit_form = send_http(
            addr,
            &format!(
                "GET /wiki/solar-water-still/edit HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie_header}\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(edit_form.status, 200);
        assert!(edit_form.body.contains("Ada Lovelace"));

        // Signed-in profile always attributes to authenticated Profile even if form author_name is tampered.
        let edit_body = "title=Solar+Water+Still+(Updated)\
            &taxonomy=agriculture%2Fwater%2C+medicine%2Fsanitation\
            &body_md=%23+Field+Procedure%0A%0ADig+a+pit+and+add+green+leaves+for+yield.\
            &change_note=Added+foliage+tip\
            &author_name=Impostor";
        let edited = send_http(
            addr,
            &post_form_request(
                "/wiki/solar-water-still/edit",
                edit_body,
                &csrf_cookie,
                &csrf_token,
                Some(&cookie_header),
            ),
        )
        .await;
        assert_eq!(edited.status, 303);
        assert_eq!(edited.header("location"), Some("/wiki/solar-water-still"));

        let view2 = send_http(
            addr,
            "GET /wiki/solar-water-still HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(view2.status, 200);
        assert!(view2.body.contains("Solar Water Still (Updated)"));
        assert!(view2.body.contains("Ada Lovelace"));
        assert!(!view2.body.contains("Impostor"));
        assert!(view2.body.contains("add green leaves"));
        assert!(!view2.body.contains("Sync conflict detected"));

        // 6. GET /wiki/{slug}/history shows both revisions, diff classes, and restore button.
        let history = send_http(
            addr,
            "GET /wiki/solar-water-still/history HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(history.status, 200);
        assert!(history.body.contains("wiki-diff-added"));
        assert!(history.body.contains("wiki-diff-removed"));
        assert!(history.body.contains("Added foliage tip"));
        assert!(history.body.contains("Initial still notes"));
        assert!(history.body.contains("Dig a pit and place cup."));
        assert!(history.body.contains("add green leaves"));
        assert!(
            history
                .body
                .contains(&format!("/wiki/solar-water-still/restore/{rev1_id}"))
        );

        let history_cmp = send_http(
            addr,
            &format!(
                "GET /wiki/solar-water-still/history?compare={rev1_id} HTTP/1.1\r\nHost: localhost\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(history_cmp.status, 200);
        assert!(history_cmp.body.contains("Diff: revision"));

        // 7. POST /wiki/{slug}/restore/{rev_id} appends a new revision restoring rev1.
        let restore = send_http(
            addr,
            &post_form_request(
                &format!("/wiki/solar-water-still/restore/{rev1_id}"),
                "",
                &csrf_cookie,
                &csrf_token,
                Some(&cookie_header),
            ),
        )
        .await;
        assert_eq!(restore.status, 303);
        assert_eq!(restore.header("location"), Some("/wiki/solar-water-still"));

        let view3 = send_http(
            addr,
            "GET /wiki/solar-water-still HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(view3.status, 200);
        assert!(view3.body.contains("Dig a pit and place cup."));
        assert!(view3.body.contains("Restored revision "));
        assert!(view3.body.contains("History (3)"));

        let missing = send_http(
            addr,
            "GET /wiki/does-not-exist HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(missing.status, 404);

        let idx_after = send_http(addr, "GET /wiki HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(idx_after.status, 200);
        assert!(idx_after.body.contains("Solar Water Still (Updated)"));

        handle.abort();
    }

    #[test]
    fn trim_diff_to_hunks_keeps_context_and_omits_far_unchanged_lines() {
        let old_text = (1..=15)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let new_text = (1..=15)
            .map(|i| {
                if i == 8 {
                    "line 8 EDITED".to_owned()
                } else {
                    format!("line {i}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        let trimmed = trim_diff_to_hunks(diff_lines(&old_text, &new_text), DIFF_CONTEXT_LINES);
        assert!(trimmed.iter().any(|l| l.kind == "hunk"));
        assert!(
            trimmed
                .iter()
                .any(|l| l.kind == "removed" && l.text == "line 8")
        );
        assert!(
            trimmed
                .iter()
                .any(|l| l.kind == "added" && l.text == "line 8 EDITED")
        );
        assert!(
            trimmed
                .iter()
                .any(|l| l.kind == "context" && l.text == "line 5")
        );
        assert!(
            trimmed
                .iter()
                .any(|l| l.kind == "context" && l.text == "line 11")
        );
        assert!(!trimmed.iter().any(|l| l.text == "line 1"));
        assert!(!trimmed.iter().any(|l| l.text == "line 15"));

        assert!(
            trim_diff_to_hunks(diff_lines(&old_text, &old_text), DIFF_CONTEXT_LINES).is_empty()
        );
    }

    #[test]
    fn resolve_author_normalizes_whitespace_at_prefix_and_unicode_case() {
        let guard = TempDirGuard::new("author_norm");
        let library = LibraryDb::open(&guard.path.join("library.db")).expect("open library");
        library
            .create_profile("elena_med", "Élèna   Ríos", Some("pin1234"))
            .expect("create pin-protected profile");

        // Signed-in user always gets authenticated profile name.
        assert_eq!(
            resolve_author(&library, "Anyone", Some("Dr. Smith")),
            "Dr. Smith"
        );

        // Double spaces, leading `@`, and non-ASCII case variants are flagged as unverified.
        assert_eq!(
            resolve_author(&library, "ÉLÈNA   RÍOS", None),
            "ÉLÈNA   RÍOS (unverified)"
        );
        assert_eq!(
            resolve_author(&library, "élèna ríos", None),
            "élèna ríos (unverified)"
        );
        assert_eq!(
            resolve_author(&library, "@ELENA_MED", None),
            "@ELENA_MED (unverified)"
        );
        assert_eq!(
            resolve_author(&library, "@@elena_med", None),
            "@@elena_med (unverified)"
        );
        assert_eq!(resolve_author(&library, "Field Medic", None), "Field Medic");
    }
}

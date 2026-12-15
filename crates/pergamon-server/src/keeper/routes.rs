//! Library Keeper web UI routes (SSE streaming + zero-JS POST fallback) (PGM-503).

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use askama::Template;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use futures_core::Stream;
use pergamon_core::error::PergamonError;
use pergamon_core::library::annotations::{
    MAX_DOC_TITLE_CHARS, MAX_NOTE_BODY_CHARS, MAX_PACK_ID_CHARS, MAX_SLUG_CHARS,
    MAX_TEXT_QUOTE_CHARS, NewAnnotation,
};
use pergamon_core::library::keeper_chats::{KeeperChat, KeeperChatMessage, NewKeeperMessage};
use pergamon_core::library::wiki::{DEFAULT_WIKI_AUTHOR, MAX_WIKI_SLUG_LEN, slugify_wiki_title};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::keeper::client::ChatMessage;
use crate::keeper::rag::{self, RetrievedPassage, SafetyBanner};
use crate::profiles_routes;
use crate::routes::{AppState, theme_from_headers};
use crate::theme::Theme;

/// Maximum accepted request body size for `POST /keeper/stream` (32 KiB).
const MAX_STREAM_REQUEST_BYTES: usize = 32 * 1024;

/// Maximum question length in Unicode scalar values.
const MAX_QUESTION_CHARS: usize = 2000;

/// Minimal 404 body returned whenever Keeper is unconfigured or offline.
const KEEPER_UNAVAILABLE_HTML: &str = "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<title>Not Found · Pergamon</title></head><body><h1>404 Not Found</h1>\
<p>The requested page is not available.</p><p><a href=\"/\">Return to Library</a></p></body></html>";

/// External client-side script for the Library Keeper page.
const KEEPER_JS: &str = include_str!("../../static/keeper.js");

/// Returns the sub-router for the Library Keeper web UI, SSE stream, and save actions.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/keeper", get(keeper_get_handler).post(keeper_post_handler))
        .route("/keeper/stream", post(keeper_stream_handler))
        .route(
            "/keeper/chats/{chat_id}/delete",
            post(keeper_delete_chat_handler),
        )
        .route("/keeper/save-wiki", post(keeper_save_wiki_handler))
        .route("/keeper/save-note", post(keeper_save_note_handler))
        .route("/static/keeper.js", get(keeper_js_handler))
}

async fn keeper_js_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/javascript; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=3600"),
            ),
        ],
        KEEPER_JS,
    )
}

#[derive(Template)]
#[template(path = "keeper.html")]
struct KeeperTemplate {
    theme: Theme,
    active_profile: Option<String>,
    is_signed_in: bool,
    tier: String,
    model_label: String,
    question: String,
    active_chat_id: String,
    active_chat_title: String,
    chats: Vec<KeeperChatSidebarItem>,
    messages: Vec<KeeperMessageView>,
    error: Option<String>,
    keeper_available: bool,
}

struct KeeperChatSidebarItem {
    chat_id: String,
    title: String,
    updated_label: String,
    message_count: u64,
    is_active: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct StoredSafetyBanner {
    domain: String,
    message: String,
}

struct KeeperMessageView {
    is_user: bool,
    content_raw: String,
    content_html: String,
    tier: String,
    model: String,
    safety_banner: Option<StoredSafetyBanner>,
    passages: Vec<KeeperPassageView>,
    question_for_save: String,
    citations_json: String,
    note_pack_id: String,
    note_slug: String,
    note_doc_title: String,
}

struct KeeperPassageView {
    index: usize,
    pack_title: String,
    slug: String,
    title: String,
    safe_href: Option<String>,
    excerpt: String,
}

impl From<&RetrievedPassage> for KeeperPassageView {
    fn from(p: &RetrievedPassage) -> Self {
        Self {
            index: p.index,
            pack_title: p.pack_title.clone(),
            slug: p.slug.clone(),
            title: p.title.clone(),
            safe_href: is_safe_relative_href(&p.href).then(|| p.href.clone()),
            excerpt: p.excerpt.clone(),
        }
    }
}

#[derive(Deserialize, Default)]
struct KeeperQueryParams {
    #[serde(default)]
    q: String,
    #[serde(default)]
    chat: String,
}

#[derive(Deserialize)]
struct KeeperAskForm {
    #[serde(default)]
    question: String,
    #[serde(default)]
    chat_id: String,
}

#[derive(Deserialize)]
struct SaveWikiForm {
    #[serde(default)]
    question: String,
    #[serde(default)]
    answer: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    citations_json: String,
    #[serde(default)]
    safety_banner: String,
}

#[derive(Deserialize)]
struct SaveNoteForm {
    #[serde(default)]
    question: String,
    #[serde(default)]
    answer: String,
    #[serde(default)]
    pack_id: String,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    doc_title: String,
    #[serde(default)]
    citations_json: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SavedCitation {
    index: usize,
    #[serde(default)]
    pack_title: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    href: String,
}

#[derive(Serialize)]
struct SseMetaPayload {
    chat_id: String,
    chat_title: String,
    passages: Vec<RetrievedPassage>,
    safety_banner: Option<SafetyBanner>,
    tier: String,
    model: String,
}

#[derive(Serialize)]
struct SseTokenPayload {
    text: String,
}

#[derive(Serialize)]
struct SseErrorPayload {
    message: String,
}

async fn keeper_get_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<KeeperQueryParams>,
) -> Response {
    let status = state.keeper.status().await;
    if !status.online {
        return keeper_not_found();
    }

    let theme = theme_from_headers(&headers);
    let state_bg = Arc::clone(&state);
    let current = tokio::task::spawn_blocking(move || {
        profiles_routes::current_profile(&state_bg, &headers)
    })
    .await
    .ok()
    .flatten();
    let is_signed_in = current.is_some();
    let profile_id = current.as_ref().map(|p| p.profile_id.clone());
    let active_profile = current.map(|p| p.display_name);
    let question = sanitize_question(&query.q);
    let requested_chat = query.chat.trim().to_owned();
    let model_label = status.model.unwrap_or_else(|| "local-model".to_owned());

    let (chats, active_chat, raw_messages) =
        load_chat_context(&state.library, profile_id.as_deref(), &requested_chat).await;

    let (active_chat_id, active_chat_title) = match active_chat {
        Some(chat) => (chat.chat_id, chat.title),
        None => (String::new(), "New Chat".to_owned()),
    };
    let sidebar = build_sidebar_items(&chats, &active_chat_id);
    let messages = build_message_views(&raw_messages, &model_label);

    render_template(
        StatusCode::OK,
        &KeeperTemplate {
            theme,
            active_profile,
            is_signed_in,
            tier: status.tier.to_string(),
            model_label,
            question,
            active_chat_id,
            active_chat_title,
            keeper_available: true,
            chats: sidebar,
            messages,
            error: None,
        },
    )
}

async fn keeper_post_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<KeeperAskForm>,
) -> Response {
    let status = state.keeper.status().await;
    if !status.online {
        return keeper_not_found();
    }

    let theme = theme_from_headers(&headers);
    let state_bg = Arc::clone(&state);
    let current = tokio::task::spawn_blocking(move || {
        profiles_routes::current_profile(&state_bg, &headers)
    })
    .await
    .ok()
    .flatten();
    let is_signed_in = current.is_some();
    let profile_id = current.as_ref().map(|p| p.profile_id.clone());
    let active_profile = current.map(|p| p.display_name);
    let question = sanitize_question(&form.question);
    let requested_chat = form.chat_id.trim().to_owned();
    let default_model = status.model.unwrap_or_else(|| "local-model".to_owned());

    if question.is_empty() {
        let (chats, active_chat, raw_messages) =
            load_chat_context(&state.library, profile_id.as_deref(), &requested_chat).await;
        let (active_chat_id, active_chat_title) = match active_chat {
            Some(chat) => (chat.chat_id, chat.title),
            None => (String::new(), "New Chat".to_owned()),
        };
        let sidebar = build_sidebar_items(&chats, &active_chat_id);
        let messages = build_message_views(&raw_messages, &default_model);

        return render_template(
            StatusCode::BAD_REQUEST,
            &KeeperTemplate {
                theme,
                active_profile,
                is_signed_in,
                tier: status.tier.to_string(),
                model_label: default_model,
                question,
                active_chat_id,
                active_chat_title,
                keeper_available: true,
                chats: sidebar,
                messages,
                error: Some("Please enter a question to ask the Library Keeper.".to_owned()),
            },
        );
    }

    let (chat, history) = ensure_chat_and_history(
        &state.library,
        profile_id.as_deref(),
        &requested_chat,
        &question,
    )
    .await;

    match rag::ask_keeper_shared_with_history(
        &state.registry,
        Arc::clone(&state.library),
        &state.keeper,
        &question,
        &history,
    )
    .await
    {
        Ok(result) => {
            let answer_model = if result.model.trim().is_empty() {
                default_model.clone()
            } else {
                result.model.clone()
            };
            let passages_json =
                serde_json::to_string(&result.passages).unwrap_or_else(|_| "[]".to_owned());
            let banner_json = result
                .safety_banner
                .as_ref()
                .and_then(|b| serde_json::to_string(b).ok())
                .unwrap_or_default();

            if let Some(ref active) = chat {
                let lib = Arc::clone(&state.library);
                let chat_id = active.chat_id.clone();
                let pid_bg = profile_id.clone();
                let q_clone = question.clone();
                let ans_clone = result.answer.clone();
                let tier_str = result.tier.to_string();
                let model_clone = answer_model.clone();
                let p_json = passages_json.clone();
                let b_json = banner_json.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = lib.append_keeper_message(
                        pid_bg.as_deref(),
                        NewKeeperMessage {
                            chat_id: &chat_id,
                            role: "user",
                            content: &q_clone,
                            tier: "",
                            model: "",
                            citations_json: "[]",
                            safety_banner_json: "",
                        },
                    );
                    let _ = lib.append_keeper_message(
                        pid_bg.as_deref(),
                        NewKeeperMessage {
                            chat_id: &chat_id,
                            role: "assistant",
                            content: &ans_clone,
                            tier: &tier_str,
                            model: &model_clone,
                            citations_json: &p_json,
                            safety_banner_json: &b_json,
                        },
                    );
                })
                .await;
            }

            let active_chat_id = chat.as_ref().map(|c| c.chat_id.clone()).unwrap_or_default();
            let (chats, active_chat, raw_messages) =
                load_chat_context(&state.library, profile_id.as_deref(), &active_chat_id).await;
            let active_chat_title = active_chat
                .map(|c| c.title)
                .unwrap_or_else(|| "New Chat".to_owned());
            let sidebar = build_sidebar_items(&chats, &active_chat_id);
            let messages = build_message_views(&raw_messages, &answer_model);

            render_template(
                StatusCode::OK,
                &KeeperTemplate {
                    theme,
                    active_profile,
                    is_signed_in,
                    tier: result.tier.to_string(),
                    model_label: answer_model,
                    question: String::new(),
                    active_chat_id,
                    active_chat_title,
                    keeper_available: true,
                    chats: sidebar,
                    messages,
                    error: None,
                },
            )
        }
        Err(err) => {
            tracing::warn!(error = %err, "Keeper request failed");
            let active_chat_id = chat.as_ref().map(|c| c.chat_id.clone()).unwrap_or_default();
            let (chats, active_chat, raw_messages) =
                load_chat_context(&state.library, profile_id.as_deref(), &active_chat_id).await;
            let active_chat_title = active_chat
                .map(|c| c.title)
                .unwrap_or_else(|| "New Chat".to_owned());
            let sidebar = build_sidebar_items(&chats, &active_chat_id);
            let messages = build_message_views(&raw_messages, &default_model);

            render_template(
                StatusCode::BAD_GATEWAY,
                &KeeperTemplate {
                    theme,
                    active_profile,
                    is_signed_in,
                    tier: status.tier.to_string(),
                    model_label: default_model,
                    question,
                    active_chat_id,
                    active_chat_title,
                    keeper_available: true,
                    chats: sidebar,
                    messages,
                    error: Some(format!("Library Keeper could not answer right now: {err}")),
                },
            )
        }
    }
}

async fn keeper_stream_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let status = state.keeper.status().await;
    if !status.online {
        return keeper_not_found();
    }

    if body.len() > MAX_STREAM_REQUEST_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, "Request body too large").into_response();
    }

    let (raw_question, raw_chat_id) = match parse_stream_request(&headers, &body) {
        Ok(parts) => parts,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    };
    let question = sanitize_question(&raw_question);
    if question.is_empty() {
        return (StatusCode::BAD_REQUEST, "Question must not be empty").into_response();
    }

    let state_bg = Arc::clone(&state);
    let current = tokio::task::spawn_blocking(move || {
        profiles_routes::current_profile(&state_bg, &headers)
    })
    .await
    .ok()
    .flatten();
    let profile_id = current.as_ref().map(|p| p.profile_id.clone());
    let (chat, history) = ensure_chat_and_history(
        &state.library,
        profile_id.as_deref(),
        &raw_chat_id,
        &question,
    )
    .await;

    let (passages, safety_banner, mut upstream_rx) =
        match rag::ask_keeper_stream_shared_with_history(
            &state.registry,
            Arc::clone(&state.library),
            &state.keeper,
            &question,
            &history,
        )
        .await
        {
            Ok(parts) => parts,
            Err(err) => {
                tracing::warn!(error = %err, "Keeper stream request failed");
                return (
                    StatusCode::BAD_GATEWAY,
                    format!("Library Keeper error: {err}"),
                )
                    .into_response();
            }
        };

    let model_name = status.model.unwrap_or_else(|| "local-model".to_owned());
    let tier_str = status.tier.to_string();
    let (chat_id, chat_title) = match &chat {
        Some(c) => (c.chat_id.clone(), c.title.clone()),
        None => (String::new(), "New Chat".to_owned()),
    };

    if !chat_id.is_empty() {
        let lib = Arc::clone(&state.library);
        let cid = chat_id.clone();
        let pid_bg = profile_id.clone();
        let q_clone = question.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = lib.append_keeper_message(
                pid_bg.as_deref(),
                NewKeeperMessage {
                    chat_id: &cid,
                    role: "user",
                    content: &q_clone,
                    tier: "",
                    model: "",
                    citations_json: "[]",
                    safety_banner_json: "",
                },
            );
        })
        .await;
    }

    let passages_json = serde_json::to_string(&passages).unwrap_or_else(|_| "[]".to_owned());
    let banner_json = safety_banner
        .as_ref()
        .and_then(|b| serde_json::to_string(b).ok())
        .unwrap_or_default();

    let meta_payload = SseMetaPayload {
        chat_id: chat_id.clone(),
        chat_title,
        passages,
        safety_banner,
        tier: tier_str.clone(),
        model: model_name.clone(),
    };
    let meta_json = serde_json::to_string(&meta_payload).unwrap_or_else(|_| "{}".to_owned());
    let meta_frame = Bytes::from(format!("event: meta\ndata: {meta_json}\n\n"));

    let (tx, rx) = mpsc::channel::<std::result::Result<String, String>>(64);
    let lib_persist = Arc::clone(&state.library);
    tokio::spawn(async move {
        let mut accumulated = String::new();
        let mut had_error = false;
        while let Some(item) = upstream_rx.recv().await {
            match item {
                Ok(delta) => {
                    accumulated.push_str(&delta);
                    if tx.send(Ok(delta)).await.is_err() {
                        break;
                    }
                }
                Err(err) => {
                    had_error = true;
                    let _ = tx.send(Err(err)).await;
                    break;
                }
            }
        }
        if !had_error && !chat_id.is_empty() && !accumulated.trim().is_empty() {
            let pid_bg = profile_id.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = lib_persist.append_keeper_message(
                    pid_bg.as_deref(),
                    NewKeeperMessage {
                        chat_id: &chat_id,
                        role: "assistant",
                        content: accumulated.trim(),
                        tier: &tier_str,
                        model: &model_name,
                        citations_json: &passages_json,
                        safety_banner_json: &banner_json,
                    },
                );
            })
            .await;
        }
    });

    let stream = KeeperSseStream {
        meta_frame: Some(meta_frame),
        rx,
        done_sent: false,
    };

    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-cache, no-store"),
            ),
            (
                header::HeaderName::from_static("x-accel-buffering"),
                HeaderValue::from_static("no"),
            ),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

async fn keeper_delete_chat_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(chat_id): Path<String>,
) -> Response {
    if !state.keeper.is_available().await {
        return keeper_not_found();
    }

    let cid = chat_id.trim().to_owned();
    if !cid.is_empty() {
        let state_bg = Arc::clone(&state);
        let _ = tokio::task::spawn_blocking(move || {
            let profile_id = profiles_routes::current_profile(&state_bg, &headers)
                .map(|p| p.profile_id);
            let _ = state_bg
                .library
                .delete_keeper_chat(&cid, profile_id.as_deref());
        })
        .await;
    }

    Redirect::to("/keeper").into_response()
}

async fn keeper_save_wiki_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<SaveWikiForm>,
) -> Response {
    if !state.keeper.is_available().await {
        return keeper_not_found();
    }

    let question = sanitize_question(&form.question);
    let answer = form.answer.trim();
    if question.is_empty() && answer.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "Cannot save an empty Keeper answer to the wiki.",
        )
            .into_response();
    }

    let title_source = if !form.title.trim().is_empty() {
        form.title.trim().to_owned()
    } else if !question.is_empty() {
        format!("Keeper: {question}")
    } else {
        "Library Keeper Note".to_owned()
    };
    let title = truncate_chars(&title_source, 160);

    let citations: Vec<SavedCitation> =
        serde_json::from_str(&form.citations_json).unwrap_or_default();
    let safety_notice = resolve_wiki_safety_notice(&form.safety_banner, &question, &citations);
    let body_md = build_wiki_markdown(&question, answer, &citations, safety_notice.as_deref());

    let state_bg = Arc::clone(&state);
    let headers_bg = headers;
    let title_bg = title;
    let body_bg = body_md;
    let save_res = tokio::task::spawn_blocking(move || {
        let author = profiles_routes::active_profile_name(&state_bg, &headers_bg)
            .unwrap_or_else(|| DEFAULT_WIKI_AUTHOR.to_owned());
        let taxonomy = vec!["keeper".to_owned()];

        match state_bg.library.create_wiki_article(
            &title_bg,
            None,
            &body_bg,
            &author,
            &taxonomy,
            "Saved from Library Keeper",
        ) {
            Ok(created) => Ok(created),
            Err(PergamonError::Io(io_err)) if io_err.kind() == ErrorKind::AlreadyExists => {
                let unique_slug = build_unique_wiki_slug(&title_bg, &body_bg);
                state_bg.library.create_wiki_article(
                    &title_bg,
                    Some(&unique_slug),
                    &body_bg,
                    &author,
                    &taxonomy,
                    "Saved from Library Keeper",
                )
            }
            Err(err) => Err(err),
        }
    })
    .await;

    match save_res {
        Ok(Ok(created)) => Redirect::to(&format!("/wiki/{}", created.article.slug)).into_response(),
        Ok(Err(PergamonError::Io(io_err))) if io_err.kind() == ErrorKind::InvalidInput => {
            (StatusCode::BAD_REQUEST, io_err.to_string()).into_response()
        }
        Ok(Err(err)) => {
            tracing::error!(error = %err, "failed to save Keeper answer to wiki");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save Keeper answer to Local Wiki.",
            )
                .into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking wiki save task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save Keeper answer to Local Wiki.",
            )
                .into_response()
        }
    }
}

async fn keeper_save_note_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<SaveNoteForm>,
) -> Response {
    if !state.keeper.is_available().await {
        return keeper_not_found();
    }

    let state_bg = Arc::clone(&state);
    let Some(profile) = tokio::task::spawn_blocking(move || {
        profiles_routes::current_profile(&state_bg, &headers)
    })
    .await
    .ok()
    .flatten() else {
        return Redirect::to("/profiles").into_response();
    };

    let question = sanitize_question(&form.question);
    let answer = form.answer.trim();
    if question.is_empty() && answer.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "Cannot save an empty Keeper answer to Margin Notes.",
        )
            .into_response();
    }

    let citations: Vec<SavedCitation> =
        serde_json::from_str(&form.citations_json).unwrap_or_default();

    let pack_id = {
        let trimmed = form.pack_id.trim();
        let val = if trimmed.is_empty() {
            "keeper"
        } else {
            trimmed
        };
        truncate_chars(val, MAX_PACK_ID_CHARS)
    };
    let slug = {
        let trimmed = form.slug.trim();
        let fallback = slugify_wiki_title(&question);
        let val = if !trimmed.is_empty() {
            trimmed
        } else if !fallback.is_empty() {
            fallback.as_str()
        } else {
            "keeper-note"
        };
        truncate_chars(val, MAX_SLUG_CHARS)
    };
    let doc_title = {
        let trimmed = form.doc_title.trim();
        let val = if !trimmed.is_empty() {
            trimmed
        } else if !question.is_empty() {
            question.as_str()
        } else {
            "Library Keeper Answer"
        };
        truncate_chars(val, MAX_DOC_TITLE_CHARS)
    };

    let text_quote = if question.is_empty() {
        String::new()
    } else {
        truncate_chars(&format!("Keeper Q: {question}"), MAX_TEXT_QUOTE_CHARS)
    };

    let mut full_note = answer.to_owned();
    if !citations.is_empty() {
        if !full_note.is_empty() {
            full_note.push_str("\n\n");
        }
        full_note.push_str("Sources:\n");
        for cite in &citations {
            let _ = writeln!(
                full_note,
                "[{}] {} ({})",
                cite.index,
                cite.title.trim(),
                cite.pack_title.trim()
            );
        }
    }
    let note_body = truncate_chars(full_note.trim(), MAX_NOTE_BODY_CHARS);

    let input = NewAnnotation {
        profile_id: profile.profile_id,
        pack_id,
        slug,
        doc_title,
        text_quote,
        prefix: String::new(),
        suffix: String::new(),
        note_body,
        color: "blue".to_owned(),
        is_public: false,
    };

    let library = Arc::clone(&state.library);
    match tokio::task::spawn_blocking(move || library.create_annotation(input)).await {
        Ok(Ok(_)) => Redirect::to("/notes").into_response(),
        Ok(Err(PergamonError::Io(io_err))) if io_err.kind() == ErrorKind::InvalidInput => {
            (StatusCode::BAD_REQUEST, io_err.to_string()).into_response()
        }
        Ok(Err(err)) => {
            tracing::error!(error = %err, "failed to save Keeper answer to margin notes");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save Keeper answer to Margin Notes.",
            )
                .into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking margin note save task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save Keeper answer to Margin Notes.",
            )
                .into_response()
        }
    }
}

struct KeeperSseStream {
    meta_frame: Option<Bytes>,
    rx: mpsc::Receiver<std::result::Result<String, String>>,
    done_sent: bool,
}

impl Stream for KeeperSseStream {
    type Item = std::result::Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(frame) = self.meta_frame.take() {
            return Poll::Ready(Some(Ok(frame)));
        }
        if self.done_sent {
            return Poll::Ready(None);
        }

        match self.rx.poll_recv(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(text))) => {
                let data = serde_json::to_string(&SseTokenPayload { text })
                    .unwrap_or_else(|_| "{\"text\":\"\"}".to_owned());
                let frame = format!("event: token\ndata: {data}\n\n");
                Poll::Ready(Some(Ok(Bytes::from(frame))))
            }
            Poll::Ready(Some(Err(message))) => {
                self.done_sent = true;
                let data = serde_json::to_string(&SseErrorPayload { message })
                    .unwrap_or_else(|_| "{\"message\":\"stream error\"}".to_owned());
                let frame = format!("event: error\ndata: {data}\n\n");
                Poll::Ready(Some(Ok(Bytes::from(frame))))
            }
            Poll::Ready(None) => {
                self.done_sent = true;
                Poll::Ready(Some(Ok(Bytes::from_static(b"event: done\ndata: {}\n\n"))))
            }
        }
    }
}

fn keeper_not_found() -> Response {
    (StatusCode::NOT_FOUND, Html(KEEPER_UNAVAILABLE_HTML)).into_response()
}

fn render_template<T: Template>(status: StatusCode, tmpl: &T) -> Response {
    match tmpl.render() {
        Ok(html) => (status, Html(html)).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "Keeper template render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

fn sanitize_question(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !c.is_control() || matches!(c, '\n' | '\t'))
        .take(MAX_QUESTION_CHARS)
        .collect();
    cleaned.trim().to_owned()
}

async fn load_chat_context(
    library: &Arc<pergamon_core::library::LibraryDb>,
    profile_id: Option<&str>,
    requested_chat_id: &str,
) -> (Vec<KeeperChat>, Option<KeeperChat>, Vec<KeeperChatMessage>) {
    let lib = Arc::clone(library);
    let pid = profile_id.map(str::to_owned);
    let req_cid = requested_chat_id.trim().to_owned();
    tokio::task::spawn_blocking(move || {
        let chats = lib
            .list_keeper_chats(pid.as_deref(), 50)
            .unwrap_or_default();
        if req_cid.is_empty() {
            return (chats, None, Vec::new());
        }
        let active = lib.get_keeper_chat(&req_cid, pid.as_deref()).ok().flatten();
        let messages = if active.is_some() {
            lib.list_keeper_messages(&req_cid, pid.as_deref(), 500)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        (chats, active, messages)
    })
    .await
    .unwrap_or_default()
}

async fn ensure_chat_and_history(
    library: &Arc<pergamon_core::library::LibraryDb>,
    profile_id: Option<&str>,
    requested_chat_id: &str,
    question: &str,
) -> (Option<KeeperChat>, Vec<ChatMessage>) {
    let lib = Arc::clone(library);
    let pid = profile_id.map(str::to_owned);
    let req_cid = requested_chat_id.trim().to_owned();
    let q = question.to_owned();
    tokio::task::spawn_blocking(move || {
        if !req_cid.is_empty()
            && let Ok(Some(existing)) = lib.get_keeper_chat(&req_cid, pid.as_deref())
        {
            let prior = lib
                .list_keeper_messages(&existing.chat_id, pid.as_deref(), 500)
                .unwrap_or_default()
                .into_iter()
                .map(|m| ChatMessage {
                    role: m.role,
                    content: m.content,
                })
                .collect();
            return (Some(existing), prior);
        }
        let created = lib.create_keeper_chat(pid.as_deref(), &q).ok();
        (created, Vec::new())
    })
    .await
    .unwrap_or((None, Vec::new()))
}

fn build_sidebar_items(chats: &[KeeperChat], active_chat_id: &str) -> Vec<KeeperChatSidebarItem> {
    chats
        .iter()
        .map(|c| {
            let updated_label = c.updated_at.get(0..10).unwrap_or(&c.updated_at).to_owned();
            KeeperChatSidebarItem {
                chat_id: c.chat_id.clone(),
                title: c.title.clone(),
                updated_label,
                message_count: c.message_count,
                is_active: !active_chat_id.is_empty() && c.chat_id == active_chat_id,
            }
        })
        .collect()
}

fn build_message_views(raw: &[KeeperChatMessage], fallback_model: &str) -> Vec<KeeperMessageView> {
    let mut out = Vec::with_capacity(raw.len());
    let mut last_user_question = String::new();
    for msg in raw {
        if msg.role == "user" {
            last_user_question = msg.content.clone();
            out.push(KeeperMessageView {
                is_user: true,
                content_raw: msg.content.clone(),
                content_html: String::new(),
                tier: String::new(),
                model: String::new(),
                safety_banner: None,
                passages: Vec::new(),
                question_for_save: String::new(),
                citations_json: "[]".to_owned(),
                note_pack_id: "keeper".to_owned(),
                note_slug: "keeper-note".to_owned(),
                note_doc_title: "Library Keeper Answer".to_owned(),
            });
        } else {
            let passages: Vec<RetrievedPassage> =
                serde_json::from_str(&msg.citations_json).unwrap_or_default();
            let safety_banner: Option<StoredSafetyBanner> =
                if msg.safety_banner_json.trim().is_empty() {
                    None
                } else {
                    serde_json::from_str(&msg.safety_banner_json).ok()
                };
            let content_html = render_answer_with_citations_html(&msg.content, &passages);
            let saved_citations = to_saved_citations(&passages);
            let citations_json =
                serde_json::to_string(&saved_citations).unwrap_or_else(|_| "[]".to_owned());
            let (note_pack_id, note_slug, note_doc_title) =
                resolve_note_target(&passages, &last_user_question);
            let passage_views: Vec<KeeperPassageView> =
                passages.iter().map(KeeperPassageView::from).collect();
            let model = if msg.model.trim().is_empty() {
                fallback_model.to_owned()
            } else {
                msg.model.clone()
            };
            out.push(KeeperMessageView {
                is_user: false,
                content_raw: msg.content.clone(),
                content_html,
                tier: msg.tier.clone(),
                model,
                safety_banner,
                passages: passage_views,
                question_for_save: last_user_question.clone(),
                citations_json,
                note_pack_id,
                note_slug,
                note_doc_title,
            });
        }
    }
    out
}

fn parse_stream_request(
    headers: &HeaderMap,
    body: &[u8],
) -> std::result::Result<(String, String), String> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    if content_type.contains("application/json")
        || (!content_type.contains("application/x-www-form-urlencoded")
            && body.iter().copied().find(|b| !b.is_ascii_whitespace()) == Some(b'{'))
    {
        let payload: KeeperAskForm =
            serde_json::from_slice(body).map_err(|err| format!("Invalid JSON body: {err}"))?;
        return Ok((payload.question, payload.chat_id));
    }

    let raw_str =
        std::str::from_utf8(body).map_err(|_| "Request body must be valid UTF-8".to_owned())?;
    let mut question = None;
    let mut chat_id = String::new();
    for pair in raw_str.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match percent_decode_form(k).as_str() {
            "question" => question = Some(percent_decode_form(v)),
            "chat_id" => chat_id = percent_decode_form(v),
            _ => {}
        }
    }

    let q = question.ok_or_else(|| "Missing 'question' field".to_owned())?;
    Ok((q, chat_id))
}

fn percent_decode_form(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_safe_relative_href(href: &str) -> bool {
    href.len() > 1
        && href.starts_with('/')
        && !href.starts_with("//")
        && !href.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(c, '\\' | '(' | ')' | '"' | '\'' | '<' | '>')
        })
}

fn render_answer_with_citations_html(answer: &str, passages: &[RetrievedPassage]) -> String {
    let href_by_index: HashMap<usize, &str> = passages
        .iter()
        .filter(|p| is_safe_relative_href(&p.href))
        .map(|p| (p.index, p.href.as_str()))
        .collect();

    let normalized = answer.replace("\r\n", "\n");
    let mut out = String::with_capacity(normalized.len() + 64);
    let lines: Vec<&str> = normalized.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block
        if trimmed.starts_with("```") {
            i += 1;
            out.push_str("<pre><code>");
            let mut first = true;
            while i < lines.len() && !lines[i].trim().starts_with("```") {
                if !first {
                    out.push('\n');
                }
                first = false;
                out.push_str(&escape_html(lines[i]));
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            out.push_str("</code></pre>");
            continue;
        }

        // Heading (# / ## / ###)
        if let Some(rest) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("# "))
        {
            out.push_str("<h4>");
            write_inline_markdown_with_citations(&mut out, rest.trim(), &href_by_index);
            out.push_str("</h4>");
            i += 1;
            continue;
        }

        // Unordered list (- or *)
        if strip_unordered_bullet(trimmed).is_some() {
            out.push_str("<ul>");
            while i < lines.len() {
                let t = lines[i].trim();
                if let Some(item) = strip_unordered_bullet(t) {
                    out.push_str("<li>");
                    write_inline_markdown_with_citations(&mut out, item, &href_by_index);
                    out.push_str("</li>");
                    i += 1;
                } else {
                    break;
                }
            }
            out.push_str("</ul>");
            continue;
        }

        // Ordered list (1. / 2. / ...)
        if let Some((start_num, _)) = strip_ordered_bullet(trimmed) {
            if start_num > 1 {
                let _ = write!(out, "<ol start=\"{start_num}\">");
            } else {
                out.push_str("<ol>");
            }
            while i < lines.len() {
                let t = lines[i].trim();
                if let Some((_, item)) = strip_ordered_bullet(t) {
                    out.push_str("<li>");
                    write_inline_markdown_with_citations(&mut out, item, &href_by_index);
                    out.push_str("</li>");
                    i += 1;
                } else {
                    break;
                }
            }
            out.push_str("</ol>");
            continue;
        }

        // Paragraph (group consecutive plain lines)
        out.push_str("<p>");
        let mut first_line = true;
        while i < lines.len() {
            let t = lines[i].trim();
            if t.is_empty()
                || t.starts_with("```")
                || t.starts_with("# ")
                || t.starts_with("## ")
                || t.starts_with("### ")
                || strip_unordered_bullet(t).is_some()
                || strip_ordered_bullet(t).is_some()
            {
                break;
            }
            if !first_line {
                out.push_str("<br>");
            }
            first_line = false;
            write_inline_markdown_with_citations(&mut out, lines[i], &href_by_index);
            i += 1;
        }
        out.push_str("</p>");
    }

    if out.is_empty() {
        out.push_str("<p></p>");
    }

    out
}

fn strip_unordered_bullet(trimmed: &str) -> Option<&str> {
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("• "))
}

fn strip_ordered_bullet(trimmed: &str) -> Option<(u32, &str)> {
    let bytes = trimmed.as_bytes();
    let mut digits = 0;
    while digits < bytes.len() && bytes[digits].is_ascii_digit() {
        digits += 1;
    }
    if digits == 0 || digits > 3 || digits + 2 > bytes.len() {
        return None;
    }
    if (bytes[digits] == b'.' || bytes[digits] == b')') && bytes[digits + 1] == b' ' {
        let num = trimmed[..digits].parse::<u32>().ok()?;
        Some((num, &trimmed[digits + 2..]))
    } else {
        None
    }
}

fn write_inline_markdown_with_citations(
    out: &mut String,
    line: &str,
    href_by_index: &HashMap<usize, &str>,
) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        // Inline code: `...`
        if bytes[i] == b'`'
            && let Some(end_rel) = line[i + 1..].find('`')
            && end_rel > 0
        {
            out.push_str("<code>");
            out.push_str(&escape_html(&line[i + 1..i + 1 + end_rel]));
            out.push_str("</code>");
            i += end_rel + 2;
            continue;
        }

        // Bold: **...**
        if i + 3 < len
            && bytes[i] == b'*'
            && bytes[i + 1] == b'*'
            && let Some(end_rel) = line[i + 2..].find("**")
            && end_rel > 0
        {
            out.push_str("<strong>");
            write_line_with_citations_html(out, &line[i + 2..i + 2 + end_rel], href_by_index);
            out.push_str("</strong>");
            i += end_rel + 4;
            continue;
        }

        // Citation group: [1] or [1, 2]
        if bytes[i] == b'['
            && let Some((end_bracket, nums)) = parse_citation_group(line, i)
            && nums.iter().any(|num| href_by_index.contains_key(num))
        {
            write_line_with_citations_html(out, &line[i..=end_bracket], href_by_index);
            i = end_bracket + 1;
            continue;
        }

        let Some(ch) = line[i..].chars().next() else {
            break;
        };
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
        i += ch.len_utf8();
    }
}

fn write_line_with_citations_html(
    out: &mut String,
    line: &str,
    href_by_index: &HashMap<usize, &str>,
) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] == b'['
            && let Some((end_bracket, nums)) = parse_citation_group(line, i)
            && nums.iter().any(|num| href_by_index.contains_key(num))
        {
            for (pos, num) in nums.iter().enumerate() {
                if pos > 0 {
                    out.push(' ');
                }
                if let Some(&href) = href_by_index.get(num) {
                    let _ = write!(
                        out,
                        "<a class=\"keeper-cite-ref\" href=\"{}\">[{num}]</a>",
                        escape_html(href)
                    );
                } else {
                    let _ = write!(out, "[{num}]");
                }
            }
            i = end_bracket + 1;
            continue;
        }

        let ch = line[i..].chars().next().unwrap_or(' ');
        push_escaped_char(out, ch);
        i += ch.len_utf8();
    }
}

/// Parses a single `[1]` or grouped `[1, 2]` / `[1,2,3]` citation bracket starting at `start_idx`.
fn parse_citation_group(line: &str, start_idx: usize) -> Option<(usize, Vec<usize>)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    if bytes.get(start_idx) != Some(&b'[') {
        return None;
    }

    let mut j = start_idx + 1;
    while j < len && (bytes[j].is_ascii_digit() || matches!(bytes[j], b',' | b' ')) {
        j += 1;
    }
    if j <= start_idx + 1 || bytes.get(j) != Some(&b']') {
        return None;
    }

    let inner = &line[start_idx + 1..j];
    let mut nums = Vec::new();
    for part in inner.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let num = trimmed.parse::<usize>().ok()?;
        nums.push(num);
    }

    if nums.is_empty() {
        None
    } else {
        Some((j, nums))
    }
}

fn escape_html(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        push_escaped_char(&mut escaped, ch);
    }
    escaped
}

fn push_escaped_char(out: &mut String, ch: char) {
    match ch {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' => out.push_str("&quot;"),
        '\'' => out.push_str("&#39;"),
        _ => out.push(ch),
    }
}

fn to_saved_citations(passages: &[RetrievedPassage]) -> Vec<SavedCitation> {
    passages
        .iter()
        .map(|p| SavedCitation {
            index: p.index,
            pack_title: p.pack_title.clone(),
            title: p.title.clone(),
            href: if is_safe_relative_href(&p.href) {
                p.href.clone()
            } else {
                String::new()
            },
        })
        .collect()
}

fn resolve_note_target(passages: &[RetrievedPassage], question: &str) -> (String, String, String) {
    for p in passages {
        if !is_safe_relative_href(&p.href) {
            continue;
        }
        let title = if p.title.trim().is_empty() {
            "Cited Source".to_owned()
        } else {
            p.title.clone()
        };

        if let Some(rest) = p
            .href
            .strip_prefix("/read/")
            .or_else(|| p.href.strip_prefix("/video/"))
        {
            if !p.pack_id.is_empty() && !p.slug.is_empty() {
                return (p.pack_id.clone(), p.slug.clone(), title);
            }
            if let Some((pack_id, slug)) = rest.split_once('/')
                && !pack_id.is_empty()
                && !slug.is_empty()
            {
                return (pack_id.to_owned(), slug.to_owned(), title);
            }
        } else if let Some(wiki_slug) = p.href.strip_prefix("/wiki/") {
            let slug = if !wiki_slug.is_empty() {
                wiki_slug
            } else {
                p.slug.as_str()
            };
            if !slug.is_empty() {
                return ("wiki".to_owned(), slug.to_owned(), title);
            }
        } else if let Some(upload_id) = p.href.strip_prefix("/uploads/") {
            let id = if !upload_id.is_empty() {
                upload_id
            } else {
                p.slug.as_str()
            };
            if !id.is_empty() {
                return ("uploads".to_owned(), id.to_owned(), title);
            }
        }
    }

    let slug = {
        let s = slugify_wiki_title(question);
        if s.is_empty() {
            "keeper-note".to_owned()
        } else {
            s
        }
    };
    let title = if question.is_empty() {
        "Library Keeper Answer".to_owned()
    } else {
        question.to_owned()
    };
    ("keeper".to_owned(), slug, title)
}

fn resolve_wiki_safety_notice(
    submitted_banner: &str,
    question: &str,
    citations: &[SavedCitation],
) -> Option<String> {
    let cleaned: String = submitted_banner
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\r' | '\n') {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    if !cleaned.is_empty() {
        return Some(truncate_chars(&cleaned, 600));
    }

    let synthetic_passages: Vec<RetrievedPassage> = citations
        .iter()
        .map(|c| RetrievedPassage {
            index: c.index,
            pack_id: String::new(),
            pack_title: c.pack_title.clone(),
            slug: String::new(),
            title: c.title.clone(),
            href: c.href.clone(),
            excerpt: String::new(),
            taxa: Vec::new(),
        })
        .collect();
    rag::detect_safety_banner(question, &synthetic_passages).map(|b| b.message.to_owned())
}

fn build_wiki_markdown(
    question: &str,
    answer: &str,
    citations: &[SavedCitation],
    safety_banner: Option<&str>,
) -> String {
    let mut md = String::new();
    if let Some(banner) = safety_banner.map(str::trim).filter(|b| !b.is_empty()) {
        md.push_str("> **Safety Notice:** ");
        md.push_str(banner);
        md.push_str("\n\n");
    }
    if !question.is_empty() {
        md.push_str("## Question\n\n");
        md.push_str(question);
        md.push_str("\n\n");
    }
    md.push_str("## Library Keeper Answer\n\n");
    md.push_str(answer);
    md.push('\n');

    if !citations.is_empty() {
        md.push_str("\n## Cited Sources\n\n");
        for cite in citations {
            let label = sanitize_markdown_label(if cite.title.trim().is_empty() {
                "Source"
            } else {
                cite.title.trim()
            });
            let pack = cite.pack_title.trim();
            if is_safe_relative_href(&cite.href) {
                if pack.is_empty() {
                    let _ = writeln!(md, "{}. [{}]({})", cite.index, label, cite.href);
                } else {
                    let _ = writeln!(md, "{}. [{}]({}) — {}", cite.index, label, cite.href, pack);
                }
            } else if pack.is_empty() {
                let _ = writeln!(md, "{}. {}", cite.index, label);
            } else {
                let _ = writeln!(md, "{}. {} — {}", cite.index, label, pack);
            }
        }
    }

    md
}

fn sanitize_markdown_label(input: &str) -> String {
    input
        .chars()
        .map(|c| match c {
            '[' | ']' | '\r' | '\n' => ' ',
            _ => c,
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn build_unique_wiki_slug(title: &str, body_md: &str) -> String {
    let mut base = slugify_wiki_title(title);
    if base.is_empty() {
        base = "keeper-note".to_owned();
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = blake3::Hasher::new();
    hasher.update(title.as_bytes());
    hasher.update(body_md.as_bytes());
    hasher.update(&nanos.to_le_bytes());
    let hex = hasher.finalize().to_hex().to_string();
    let suffix = &hex[..8];
    let max_base_len = MAX_WIKI_SLUG_LEN.saturating_sub(suffix.len() + 1);
    if base.len() > max_base_len {
        base.truncate(max_base_len);
        while base.ends_with('-') {
            base.pop();
        }
    }
    if base.is_empty() {
        format!("keeper-{suffix}")
    } else {
        format!("{base}-{suffix}")
    }
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    input.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use pergamon_core::config::{Config, KeeperTier};
    use pergamon_core::library::LibraryDb;
    use pergamon_core::pack::types::{
        ContentFormat, DocType, DocumentInput, MediaTier, PackMetaInput,
    };
    use pergamon_core::pack::writer::{PackWriter, SolidBlockConfig};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use crate::keeper::client::KeeperClient;
    use crate::registry::PackRegistry;
    use crate::routes::build_router;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pergamon_keeper_routes_{label}_{}_{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct RawHttpResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl RawHttpResponse {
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

    async fn send_http(addr: std::net::SocketAddr, request: &str) -> RawHttpResponse {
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
        let raw_body = &buf[split_pos + 4..];

        let mut lines = head.split("\r\n");
        let status_line = lines.next().expect("status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status code");

        let headers: Vec<(String, String)> = lines
            .filter_map(|line| {
                line.split_once(':')
                    .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            })
            .collect();

        let is_chunked = headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        });
        let body = if is_chunked {
            decode_chunked(raw_body)
        } else {
            raw_body.to_vec()
        };

        RawHttpResponse {
            status,
            headers,
            body,
        }
    }

    fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
            let size_str = std::str::from_utf8(&data[..pos]).unwrap_or("0").trim();
            let size_hex = size_str.split(';').next().unwrap_or("0").trim();
            let Ok(chunk_size) = usize::from_str_radix(size_hex, 16) else {
                break;
            };
            data = &data[pos + 2..];
            if chunk_size == 0 || data.len() < chunk_size {
                break;
            }
            out.extend_from_slice(&data[..chunk_size]);
            data = &data[chunk_size..];
            if data.starts_with(b"\r\n") {
                data = &data[2..];
            }
        }
        out
    }

    async fn post_form(
        addr: std::net::SocketAddr,
        path: &str,
        body: &str,
        cookie: Option<&str>,
    ) -> RawHttpResponse {
        let (csrf_cookie, csrf_token) = crate::security::fetch_test_csrf(addr).await;
        let combined_cookie = match cookie {
            Some(c) => format!("{csrf_cookie}; {c}"),
            None => csrf_cookie,
        };
        let req = format!(
            "POST {path} HTTP/1.1\r\n\
             Host: localhost\r\n\
             Cookie: {combined_cookie}\r\n\
             X-CSRF-Token: {csrf_token}\r\n\
             Content-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\n\r\n\
             {body}",
            body.len()
        );
        send_http(addr, &req).await
    }

    async fn post_json(addr: std::net::SocketAddr, path: &str, body: &str) -> RawHttpResponse {
        let (csrf_cookie, csrf_token) = crate::security::fetch_test_csrf(addr).await;
        let req = format!(
            "POST {path} HTTP/1.1\r\n\
             Host: localhost\r\n\
             Cookie: {csrf_cookie}\r\n\
             X-CSRF-Token: {csrf_token}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n\
             {body}",
            body.len()
        );
        send_http(addr, &req).await
    }

    fn extract_cookie_pair(set_cookie: &str) -> String {
        set_cookie
            .split(';')
            .next()
            .expect("cookie pair")
            .trim()
            .to_owned()
    }

    fn build_medical_test_pack(dir: &Path) {
        let meta = PackMetaInput {
            pack_id: "field-med".to_owned(),
            title: "Field Medicine Manual".to_owned(),
            description: "Offline emergency medical reference".to_owned(),
            source_url: "https://example.org/field-med".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Text,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let cfg = SolidBlockConfig {
            target_block_bytes: 2048,
            compression_level: 3,
            train_dict: false,
            dict_max_bytes: 0,
            ..SolidBlockConfig::default()
        };
        let mut writer =
            PackWriter::create(&dir.join("01-field-med.perg"), meta, cfg).expect("create pack");
        let body = "<p>Irrigate wounds thoroughly with clean boiled drinking water to prevent infection. Apply direct sterile pressure to control bleeding.</p>";
        writer.add_document(DocumentInput {
            slug: "wound-water-care".to_owned(),
            parent_slug: None,
            doc_type: DocType::Manual,
            title: "Wound Irrigation and Bleeding Control".to_owned(),
            subtitle: None,
            author: Some("Dr. Galen".to_owned()),
            published_year: Some(2026),
            language: "en".to_owned(),
            summary: Some("Emergency wound cleaning with boiled water and bleeding control.".to_owned()),
            content_format: ContentFormat::Html,
            body: body.as_bytes().to_vec(),
            plain_text: "Irrigate wounds thoroughly with clean boiled drinking water to prevent infection. Apply direct sterile pressure to control bleeding.".to_owned(),
            toc_json: None,
            metadata_json: None,
            word_count: 20,
            taxonomy: vec!["medicine/first-aid".to_owned(), "medicine".to_owned()],
        });
        writer.finish().expect("finish pack");
    }

    /// Spawns a local mock OpenAI-compatible `llama-server` answering `/health`,
    /// `/v1/models`, and both non-streaming and SSE streaming `/v1/chat/completions`.
    async fn spawn_mock_llama_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock llama-server");
        let addr = listener.local_addr().expect("mock addr");
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 32 * 1024];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");

                    if first_line.starts_with("GET /health ") {
                        let body = r#"{"status":"ok"}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /v1/models ") {
                        let body =
                            r#"{"object":"list","data":[{"id":"qwen2.5-1.5b-instruct-q4"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("POST /v1/chat/completions ") {
                        let req_body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                        let is_stream = req_body.contains("\"stream\":true")
                            || req_body.contains("\"stream\": true");
                        if is_stream {
                            let sse = concat!(
                                "data: {\"choices\":[{\"delta\":{\"content\":\"Clean wounds with boiled water \"}}]}\n\n",
                                "data: {\"choices\":[{\"delta\":{\"content\":\"and apply direct pressure [1].\"}}]}\n\n",
                                "data: [DONE]\n\n"
                            );
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                                sse.len()
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        } else {
                            let body = r#"{"model":"qwen2.5-1.5b-instruct-q4","choices":[{"message":{"role":"assistant","content":"Clean wounds with boiled water and apply direct sterile pressure [1]."}}],"usage":{"prompt_tokens":42,"completion_tokens":14}}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        }
                    } else {
                        let _ = socket
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    async fn spawn_server_with_config(
        cfg: Config,
    ) -> (
        std::net::SocketAddr,
        Arc<AppState>,
        tokio::task::JoinHandle<()>,
    ) {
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
        let router = build_router(Arc::clone(&state));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("server addr");
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve");
        });
        (addr, state, handle)
    }

    #[tokio::test]
    async fn disabled_or_offline_keeper_returns_404_and_hides_all_ui_markup() {
        let guard = TempDirGuard::new("disabled");
        build_medical_test_pack(&guard.path);

        let mut cfg = Config::default();
        cfg.storage.packs_dir = guard.path.clone();
        cfg.storage.data_dir = guard.path.join("data");
        cfg.storage.models_dir = guard.path.join("models");
        // Default: keeper.enabled = false
        let (addr, _state, server_task) = spawn_server_with_config(cfg).await;

        let keeper_get = send_http(addr, "GET /keeper HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(keeper_get.status, 404);

        let keeper_post = post_form(addr, "/keeper", "question=water", None).await;
        assert_eq!(keeper_post.status, 404);

        let keeper_stream = post_form(addr, "/keeper/stream", "question=water", None).await;
        assert_eq!(keeper_stream.status, 404);

        let save_wiki = post_form(
            addr,
            "/keeper/save-wiki",
            "question=water&answer=boil+it",
            None,
        )
        .await;
        assert_eq!(save_wiki.status, 404);

        let save_note = post_form(
            addr,
            "/keeper/save-note",
            "question=water&answer=boil+it",
            None,
        )
        .await;
        assert_eq!(save_note.status, 404);

        let search = send_http(
            addr,
            "GET /search?q=water HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(search.status, 200);
        let search_html = search.body_str();
        assert!(!search_html.contains("Ask the Keeper"));
        assert!(!search_html.contains("Ask the Library Keeper"));
        assert!(!search_html.contains("/keeper"));

        server_task.abort();
    }

    #[tokio::test]
    async fn online_keeper_supports_zero_js_post_sse_stream_and_save_to_wiki_and_notes() {
        let guard = TempDirGuard::new("online");
        build_medical_test_pack(&guard.path);
        let (mock_endpoint, mock_task) = spawn_mock_llama_server().await;

        let mut cfg = Config::default();
        cfg.storage.packs_dir = guard.path.clone();
        cfg.storage.data_dir = guard.path.join("data");
        cfg.storage.models_dir = guard.path.join("models");
        cfg.keeper.enabled = true;
        cfg.keeper.tier = Some(KeeperTier::Tier2);
        cfg.keeper.endpoint = Some(mock_endpoint);

        let (addr, state, server_task) = spawn_server_with_config(cfg).await;

        // 1. Search page shows compact "Ask the Library Keeper" card + Keeper nav link when online.
        let search = send_http(
            addr,
            "GET /search?q=water HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(search.status, 200);
        let search_html = search.body_str();
        assert!(search_html.contains("Ask the Library Keeper"));
        assert!(search_html.contains("href=\"/keeper\""));
        assert!(search_html.contains("/keeper?q=water"));

        // 2. GET /keeper?q=... renders Keeper UI with model, tier, and <meta name="csrf-token"> inside <head>.
        let get_keeper = send_http(
            addr,
            "GET /keeper?q=wound+bleeding+water HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(get_keeper.status, 200);
        let get_html = get_keeper.body_str();
        let head_end = get_html.find("</head>").expect("keeper </head>");
        assert!(
            get_html[..head_end].contains("<meta name=\"csrf-token\" content=\""),
            "GET /keeper must inject <meta name=\"csrf-token\"> inside <head>"
        );
        assert!(get_html.contains("Library Keeper"));
        assert!(get_html.contains("tier2"));
        assert!(get_html.contains("qwen2.5-1.5b-instruct-q4"));
        assert!(get_html.contains("wound bleeding water"));

        // 3. POST /keeper (zero-JS fallback) returns 200 OK with grounded answer, clickable citations, and medical safety banner.
        let post_keeper = post_form(
            addr,
            "/keeper",
            "question=How+do+I+clean+a+bleeding+wound+with+water%3F",
            None,
        )
        .await;
        assert_eq!(post_keeper.status, 200);
        let post_html = post_keeper.body_str();
        assert!(post_html.contains("Clean wounds with boiled water"));
        assert!(post_html.contains("href=\"/read/field-med/wound-water-care\""));
        assert!(post_html.contains("Medical Safety Notice"));
        assert!(post_html.contains("action=\"/keeper/save-wiki?_csrf="));

        // 4. POST /keeper/stream (form-encoded) returns SSE meta, token, and done events.
        let stream_resp = post_form(
            addr,
            "/keeper/stream",
            "question=How+do+I+treat+bleeding+wounds+with+water%3F",
            None,
        )
        .await;
        assert_eq!(stream_resp.status, 200);
        let ct = stream_resp.header("content-type").expect("content-type");
        assert!(ct.starts_with("text/event-stream"));
        let sse_body = stream_resp.body_str();
        assert!(sse_body.contains("event: meta\ndata: "));
        assert!(sse_body.contains("/read/field-med/wound-water-care"));
        assert!(sse_body.contains("Medical Safety Notice"));
        assert!(sse_body.contains("event: token\ndata: "));
        assert!(sse_body.contains("Clean wounds with boiled water "));
        assert!(sse_body.contains("and apply direct pressure [1]."));
        assert!(sse_body.contains("event: done\ndata: {}"));

        // 4b. POST /keeper/stream also accepts JSON payload.
        let json_stream =
            post_json(addr, "/keeper/stream", r#"{"question":"wound water care"}"#).await;
        assert_eq!(json_stream.status, 200);
        assert!(json_stream.body_str().contains("event: done\ndata: {}"));

        // 5. POST /keeper/save-wiki creates a real Local Wiki article in library.db and redirects to /wiki/{slug}.
        let citations_encoded = "%5B%7B%22index%22%3A1%2C%22pack_title%22%3A%22Field+Medicine+Manual%22%2C%22title%22%3A%22Wound+Irrigation+and+Bleeding+Control%22%2C%22href%22%3A%22%2Fread%2Ffield-med%2Fwound-water-care%22%7D%5D";
        let save_wiki = post_form(
            addr,
            "/keeper/save-wiki",
            &format!(
                "question=Wound+Water+Care&answer=Irrigate+wounds+with+boiled+water+%5B1%5D.&citations_json={citations_encoded}&safety_banner=Medical+Safety+Notice%3A+Verify+in+primary+manual."
            ),
            None,
        )
        .await;
        assert_eq!(save_wiki.status, 303);
        let wiki_loc = save_wiki
            .header("location")
            .expect("wiki redirect location")
            .to_owned();
        assert!(wiki_loc.starts_with("/wiki/"));

        let slug = wiki_loc.trim_start_matches("/wiki/");
        let stored_article = state
            .library
            .get_wiki_article(slug)
            .expect("query saved wiki article")
            .expect("saved wiki article exists in library.db");
        assert!(stored_article.revision.body_md.contains("Wound Water Care"));
        assert!(
            stored_article
                .revision
                .body_md
                .contains("Medical Safety Notice: Verify in primary manual.")
        );
        assert!(
            stored_article
                .revision
                .body_md
                .contains("/read/field-med/wound-water-care")
        );

        let view_wiki = send_http(
            addr,
            &format!("GET {wiki_loc} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        )
        .await;
        assert_eq!(view_wiki.status, 200);
        assert!(
            view_wiki
                .body_str()
                .contains("Irrigate wounds with boiled water")
        );

        // 6. POST /keeper/save-note redirects to /profiles when signed out, and saves to /notes when signed in.
        let save_note_anon = post_form(
            addr,
            "/keeper/save-note",
            "question=Wound+Water+Care&answer=Boil+water+first.",
            None,
        )
        .await;
        assert_eq!(save_note_anon.status, 303);
        assert_eq!(save_note_anon.header("location"), Some("/profiles"));

        let create_profile = post_form(
            addr,
            "/profiles/create",
            "username=medic&display_name=Field+Medic&pin=",
            None,
        )
        .await;
        assert_eq!(create_profile.status, 303);
        let cookie = extract_cookie_pair(create_profile.header("set-cookie").expect("cookie"));

        let save_note_signed = post_form(
            addr,
            "/keeper/save-note",
            &format!(
                "question=Wound+Water+Care&answer=Boil+water+first+%5B1%5D.&pack_id=field-med&slug=wound-water-care&doc_title=Wound+Irrigation+and+Bleeding+Control&citations_json={citations_encoded}"
            ),
            Some(&cookie),
        )
        .await;
        assert_eq!(save_note_signed.status, 303);
        assert_eq!(save_note_signed.header("location"), Some("/notes"));

        let notes_page = send_http(
            addr,
            &format!("GET /notes HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\n\r\n"),
        )
        .await;
        assert_eq!(notes_page.status, 200);
        assert!(notes_page.body_str().contains("Boil water first [1]."));
        assert!(
            notes_page
                .body_str()
                .contains("/read/field-med/wound-water-care")
        );

        server_task.abort();
        mock_task.abort();
    }

    #[test]
    fn render_answer_html_escapes_scripts_and_links_only_valid_citations() {
        let passages = vec![RetrievedPassage {
            index: 1,
            pack_id: "med".to_owned(),
            pack_title: "Med".to_owned(),
            slug: "water".to_owned(),
            title: "Water".to_owned(),
            href: "/read/med/water".to_owned(),
            excerpt: "Boil water.".to_owned(),
            taxa: vec![],
        }];

        let html = render_answer_with_citations_html(
            "Use <script>alert(1)</script> boiled water [1] and [99].",
            &passages,
        );
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("<a class=\"keeper-cite-ref\" href=\"/read/med/water\">[1]</a>"));
        assert!(html.contains("[99]"));
        assert!(!html.contains("href=\"99\""));
    }

    #[test]
    fn build_wiki_markdown_rejects_unsafe_relative_hrefs() {
        assert!(!is_safe_relative_href("/ /evil.example"));
        assert!(!is_safe_relative_href("/\\evil.example"));
        assert!(!is_safe_relative_href("//evil.example"));
        assert!(!is_safe_relative_href("/read/pack/doc(1)"));
        assert!(!is_safe_relative_href("javascript:alert(1)"));
        assert!(is_safe_relative_href("/read/field-med/wound-water-care"));
        assert!(is_safe_relative_href("/wiki/field-note"));

        let citations = vec![
            SavedCitation {
                index: 1,
                pack_title: "Bad Space".to_owned(),
                title: "Space Bypass".to_owned(),
                href: "/ /evil.example".to_owned(),
            },
            SavedCitation {
                index: 2,
                pack_title: "Bad Slash".to_owned(),
                title: "Backslash Bypass".to_owned(),
                href: "/\\evil.example".to_owned(),
            },
            SavedCitation {
                index: 3,
                pack_title: "Field Medicine".to_owned(),
                title: "Wound Care".to_owned(),
                href: "/read/field-med/wound-water-care".to_owned(),
            },
        ];

        let md = build_wiki_markdown("Test question", "Test answer [3].", &citations, None);
        assert!(md.contains("1. Space Bypass — Bad Space"));
        assert!(md.contains("2. Backslash Bypass — Bad Slash"));
        assert!(!md.contains("evil.example"));
        assert!(md.contains("3. [Wound Care](/read/field-med/wound-water-care) — Field Medicine"));

        let md_with_banner = build_wiki_markdown(
            "Test question",
            "Test answer [3].",
            &citations,
            Some("Medical Safety Notice: Verify dosages in primary manual."),
        );
        assert!(
            md_with_banner.starts_with(
                "> **Safety Notice:** Medical Safety Notice: Verify dosages in primary manual.\n\n"
            ),
            "safety banner must be preserved at top of saved wiki draft"
        );
    }

    #[test]
    fn render_answer_html_links_grouped_citations() {
        let passages = vec![
            RetrievedPassage {
                index: 1,
                pack_id: "med".to_owned(),
                pack_title: "Med".to_owned(),
                slug: "water".to_owned(),
                title: "Water".to_owned(),
                href: "/read/med/water".to_owned(),
                excerpt: "Boil water.".to_owned(),
                taxa: vec![],
            },
            RetrievedPassage {
                index: 2,
                pack_id: "med".to_owned(),
                pack_title: "Med".to_owned(),
                slug: "bleeding".to_owned(),
                title: "Bleeding".to_owned(),
                href: "/read/med/bleeding".to_owned(),
                excerpt: "Apply pressure.".to_owned(),
                taxa: vec![],
            },
        ];

        let html = render_answer_with_citations_html(
            "Follow both manuals [1, 2], partial [1, 99], and invalid [88, 99].",
            &passages,
        );
        assert!(html.contains(
            "<a class=\"keeper-cite-ref\" href=\"/read/med/water\">[1]</a> \
             <a class=\"keeper-cite-ref\" href=\"/read/med/bleeding\">[2]</a>"
        ));
        assert!(
            html.contains("<a class=\"keeper-cite-ref\" href=\"/read/med/water\">[1]</a> [99]")
        );
        assert!(html.contains("[88, 99]"));
        assert!(!html.contains("href=\"88\""));
    }

    #[test]
    fn resolve_note_target_handles_video_wiki_and_uploads_without_keeper_fallback() {
        let video_passages = vec![RetrievedPassage {
            index: 1,
            pack_id: "craft-vid".to_owned(),
            pack_title: "Woodworking Videos".to_owned(),
            slug: "mortise-joint".to_owned(),
            title: "Cutting a Mortise Joint".to_owned(),
            href: "/video/craft-vid/mortise-joint".to_owned(),
            excerpt: "Mark shoulders carefully.".to_owned(),
            taxa: vec![],
        }];
        assert_eq!(
            resolve_note_target(&video_passages, "How do I cut a mortise?"),
            (
                "craft-vid".to_owned(),
                "mortise-joint".to_owned(),
                "Cutting a Mortise Joint".to_owned()
            )
        );

        let wiki_passages = vec![RetrievedPassage {
            index: 1,
            pack_id: "wiki".to_owned(),
            pack_title: "Field Notes (Local Wiki)".to_owned(),
            slug: "spring-pump-log".to_owned(),
            title: "Spring Pump Maintenance".to_owned(),
            href: "/wiki/spring-pump-log".to_owned(),
            excerpt: "Replace leather cup seal.".to_owned(),
            taxa: vec![],
        }];
        assert_eq!(
            resolve_note_target(&wiki_passages, "How to repair pump?"),
            (
                "wiki".to_owned(),
                "spring-pump-log".to_owned(),
                "Spring Pump Maintenance".to_owned()
            )
        );

        let upload_passages = vec![RetrievedPassage {
            index: 1,
            pack_id: "uploads".to_owned(),
            pack_title: "Local Uploads".to_owned(),
            slug: "tractor-manual".to_owned(),
            title: "Tractor Wiring Diagram".to_owned(),
            href: "/uploads/0193a123-upload-id".to_owned(),
            excerpt: "Alternator terminals.".to_owned(),
            taxa: vec![],
        }];
        assert_eq!(
            resolve_note_target(&upload_passages, "Tractor alternator wiring?"),
            (
                "uploads".to_owned(),
                "0193a123-upload-id".to_owned(),
                "Tractor Wiring Diagram".to_owned()
            )
        );

        // Empty passages falls back gracefully to keeper.
        let fallback = resolve_note_target(&[], "General Note");
        assert_eq!(fallback.0, "keeper");
        assert_eq!(fallback.1, "general-note");
    }

    #[tokio::test]
    async fn sse_stream_does_not_emit_done_after_mid_stream_error() {
        let (tx, rx) = mpsc::channel(4);
        tx.send(Ok("partial ".to_owned()))
            .await
            .expect("send token");
        tx.send(Err("sidecar disconnected".to_owned()))
            .await
            .expect("send error");
        drop(tx);

        let mut stream = KeeperSseStream {
            meta_frame: Some(Bytes::from_static(b"event: meta\ndata: {}\n\n")),
            rx,
            done_sent: false,
        };

        let mut frames = Vec::new();
        while let Some(item) = std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await
        {
            let bytes = item.expect("infallible frame");
            frames.push(String::from_utf8(bytes.to_vec()).expect("utf8 sse frame"));
        }

        assert_eq!(frames.len(), 3);
        assert!(frames[0].starts_with("event: meta\n"));
        assert!(frames[1].starts_with("event: token\n"));
        assert!(frames[2].starts_with("event: error\n"));
        assert!(frames[2].contains("sidecar disconnected"));
        assert!(!frames.iter().any(|f| f.starts_with("event: done\n")));
    }

    #[tokio::test]
    async fn static_keeper_js_served_and_template_has_no_inline_script() {
        let guard = TempDirGuard::new("keeper-static-js");
        let mut cfg = Config::default();
        cfg.storage.packs_dir = guard.path.join("packs");
        cfg.storage.data_dir = guard.path.join("data");
        cfg.storage.models_dir = guard.path.join("models");
        cfg.keeper.enabled = true;
        cfg.keeper.tier = Some(KeeperTier::Tier2);
        cfg.keeper.endpoint = Some("http://127.0.0.1:9".to_owned());

        let (addr, _state, server_task) = spawn_server_with_config(cfg).await;

        let js_resp = send_http(
            addr,
            "GET /static/keeper.js HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert_eq!(js_resp.status, 200);
        let ct = js_resp.header("content-type").expect("content-type");
        assert!(ct.contains("application/javascript"));
        let cc = js_resp.header("cache-control").expect("cache-control");
        assert!(cc.contains("max-age=3600"));

        let js_body = js_resp.body_str();
        assert!(js_body.contains("appendCsrfToAction"));
        assert!(js_body.contains(
            "delForm.action = appendCsrfToAction(\"/keeper/chats/\" + encodeURIComponent(chatId) + \"/delete\", csrf)"
        ));
        assert!(js_body.contains("wikiForm.action = appendCsrfToAction(\"/keeper/save-wiki\", csrf)"));
        assert!(js_body.contains("noteForm.action = appendCsrfToAction(\"/keeper/save-note\", csrf)"));

        let tmpl_html = include_str!("../../templates/keeper.html");
        assert!(tmpl_html.contains("<script src=\"/static/keeper.js?v={{ crate::theme::asset_version() }}\" defer></script>"));
        assert!(!tmpl_html.contains("<script>"));

        server_task.abort();
    }
}

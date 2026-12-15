//! HTTP routes for highlights and margin notes (PGM-403 / PGM-707).

use std::io::ErrorKind;
use std::sync::Arc;

use askama::Template;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Deserialize;

use pergamon_core::error::PergamonError;
use pergamon_core::library::annotations::{Annotation, NewAnnotation};

use crate::bookmarks_routes::resolve_doc_href;
use crate::profiles_routes::current_profile;
use crate::registry::PackRegistry;
use crate::routes::{AppState, theme_from_headers};
use crate::theme::Theme;

/// Returns the sub-router for text highlights and margin notes.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/notes", get(notes_page_handler))
        .route("/notes/add", post(notes_add_handler))
        .route("/notes/edit", post(notes_edit_handler))
        .route("/notes/delete", post(notes_delete_handler))
}

struct NoteItemView {
    annotation_id: String,
    pack_id: String,
    doc_title: String,
    href: String,
    text_quote: String,
    note_body: String,
    color: String,
    is_public: bool,
    updated_at: String,
}

impl NoteItemView {
    fn from_annotation(ann: Annotation, registry: &PackRegistry) -> Self {
        let href = resolve_doc_href(registry, &ann.pack_id, &ann.slug);
        Self {
            annotation_id: ann.annotation_id,
            pack_id: ann.pack_id,
            doc_title: ann.doc_title,
            href,
            text_quote: ann.text_quote,
            note_body: ann.note_body,
            color: ann.color,
            is_public: ann.is_public,
            updated_at: ann.updated_at,
        }
    }
}

#[derive(Template)]
#[template(path = "notes.html")]
struct NotesTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    is_signed_in: bool,
    query: String,
    annotations: Vec<NoteItemView>,
}

#[derive(Deserialize, Default)]
struct NotesQuery {
    #[serde(default)]
    q: String,
}

#[derive(Deserialize)]
struct AddAnnotationForm {
    pack_id: String,
    slug: String,
    #[serde(default)]
    doc_title: String,
    #[serde(default)]
    text_quote: String,
    #[serde(default)]
    prefix: String,
    #[serde(default)]
    suffix: String,
    #[serde(default)]
    note_body: String,
    #[serde(default)]
    color: String,
    #[serde(default)]
    is_public: Option<String>,
    #[serde(default)]
    redirect_to: String,
}

#[derive(Deserialize)]
struct EditAnnotationForm {
    annotation_id: String,
    #[serde(default)]
    note_body: String,
    #[serde(default)]
    color: String,
    #[serde(default)]
    is_public: Option<String>,
    #[serde(default)]
    redirect_to: String,
}

#[derive(Deserialize)]
struct DeleteAnnotationForm {
    annotation_id: String,
    #[serde(default)]
    redirect_to: String,
}

async fn notes_page_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<NotesQuery>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let query = params.q.trim().to_owned();
    let query_bg = query.clone();
    let state_bg = Arc::clone(&state);

    let loaded = tokio::task::spawn_blocking(move || {
        let current = current_profile(&state_bg, &headers);
        let is_signed_in = current.is_some();
        let active_profile = current.as_ref().map(|p| p.display_name.clone());

        let annotations = match current {
            Some(profile) => {
                let filter = (!query_bg.is_empty()).then_some(query_bg.as_str());
                let raw = state_bg
                    .library
                    .list_annotations_for_profile(&profile.profile_id, filter)?;
                raw.into_iter()
                    .map(|ann| NoteItemView::from_annotation(ann, &state_bg.registry))
                    .collect()
            }
            None => Vec::new(),
        };
        Ok::<_, PergamonError>((is_signed_in, active_profile, annotations))
    })
    .await;

    let (is_signed_in, active_profile, annotations) = match loaded {
        Ok(Ok(triple)) => triple,
        Ok(Err(err)) => {
            tracing::error!(error = %err, "failed to list profile annotations");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load notes").into_response();
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking notes_page task failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load notes").into_response();
        }
    };

    let tmpl = NotesTemplate {
        theme,
        active_profile,
        keeper_available,
        is_signed_in,
        query,
        annotations,
    };

    match tmpl.render() {
        Ok(html) => (StatusCode::OK, Html(html)).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "notes template render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

async fn notes_add_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<AddAnnotationForm>,
) -> Response {
    let redirect_target = safe_redirect(&form.redirect_to, "/notes");
    let state_bg = Arc::clone(&state);

    let res = tokio::task::spawn_blocking(move || {
        let Some(profile) = current_profile(&state_bg, &headers) else {
            return Ok(None);
        };
        let input = NewAnnotation {
            profile_id: profile.profile_id,
            pack_id: form.pack_id,
            slug: form.slug,
            doc_title: form.doc_title,
            text_quote: form.text_quote,
            prefix: form.prefix,
            suffix: form.suffix,
            note_body: form.note_body,
            color: form.color,
            is_public: parse_checkbox(form.is_public.as_deref()),
        };
        state_bg.library.create_annotation(input).map(Some)
    })
    .await;

    match res {
        Ok(Ok(Some(_))) => Redirect::to(&redirect_target).into_response(),
        Ok(Ok(None)) => (
            StatusCode::UNAUTHORIZED,
            "Sign in to a local profile at /profiles to save highlights and notes.",
        )
            .into_response(),
        Ok(Err(PergamonError::Io(io_err))) if io_err.kind() == ErrorKind::InvalidInput => {
            (StatusCode::BAD_REQUEST, io_err.to_string()).into_response()
        }
        Ok(Err(err)) => {
            tracing::error!(error = %err, "failed to create annotation");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save annotation.",
            )
                .into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking notes_add task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save annotation.",
            )
                .into_response()
        }
    }
}

async fn notes_edit_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<EditAnnotationForm>,
) -> Response {
    let redirect_target = safe_redirect(&form.redirect_to, "/notes");
    let is_public = parse_checkbox(form.is_public.as_deref());
    let state_bg = Arc::clone(&state);

    let res = tokio::task::spawn_blocking(move || {
        let Some(profile) = current_profile(&state_bg, &headers) else {
            return Ok(None);
        };
        state_bg
            .library
            .update_annotation(
                &profile.profile_id,
                &form.annotation_id,
                &form.note_body,
                &form.color,
                is_public,
            )
            .map(Some)
    })
    .await;

    match res {
        Ok(Ok(Some(true))) => Redirect::to(&redirect_target).into_response(),
        Ok(Ok(Some(false))) => (StatusCode::NOT_FOUND, "Annotation not found.").into_response(),
        Ok(Ok(None)) => (
            StatusCode::UNAUTHORIZED,
            "Sign in to a local profile at /profiles to edit notes.",
        )
            .into_response(),
        Ok(Err(PergamonError::Io(io_err))) if io_err.kind() == ErrorKind::InvalidInput => {
            (StatusCode::BAD_REQUEST, io_err.to_string()).into_response()
        }
        Ok(Err(err)) => {
            tracing::error!(error = %err, "failed to update annotation");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update annotation.",
            )
                .into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking notes_edit task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update annotation.",
            )
                .into_response()
        }
    }
}

async fn notes_delete_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<DeleteAnnotationForm>,
) -> Response {
    let redirect_target = safe_redirect(&form.redirect_to, "/notes");
    let state_bg = Arc::clone(&state);

    let res = tokio::task::spawn_blocking(move || {
        let Some(profile) = current_profile(&state_bg, &headers) else {
            return Ok(None);
        };
        state_bg
            .library
            .delete_annotation(&profile.profile_id, &form.annotation_id)
            .map(Some)
    })
    .await;

    match res {
        Ok(Ok(Some(true))) => Redirect::to(&redirect_target).into_response(),
        Ok(Ok(Some(false))) => (StatusCode::NOT_FOUND, "Annotation not found.").into_response(),
        Ok(Ok(None)) => (
            StatusCode::UNAUTHORIZED,
            "Sign in to a local profile at /profiles to delete notes.",
        )
            .into_response(),
        Ok(Err(err)) => {
            tracing::error!(error = %err, "failed to delete annotation");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not delete annotation.",
            )
                .into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking notes_delete task failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not delete annotation.",
            )
                .into_response()
        }
    }
}

fn parse_checkbox(value: Option<&str>) -> bool {
    match value {
        Some(raw) => matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        ),
        None => false,
    }
}

/// Validates that a redirect target is a safe same-origin absolute path.
pub(crate) fn safe_redirect(target: &str, fallback: &str) -> String {
    let trimmed = target.trim();
    if trimmed.is_empty()
        || !trimmed.starts_with('/')
        || trimmed.starts_with("//")
        || trimmed.starts_with("/\\")
        || trimmed.contains('\\')
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7F)
    {
        return fallback.to_owned();
    }
    trimmed.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use pergamon_core::config::Config;
    use pergamon_core::library::LibraryDb;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use crate::profiles_routes::SESSION_COOKIE_NAME;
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
            let path = std::env::temp_dir().join(format!("pergamon_notes_{name}_{pid}_{seq}"));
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

        fn body_str(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }
    }

    async fn send_http(addr: std::net::SocketAddr, raw_req: &str) -> HttpResponse {
        let mut stream = TcpStream::connect(addr).await.expect("connect test server");
        let wire_req = if raw_req.to_ascii_lowercase().contains("\r\nconnection:") {
            raw_req.to_owned()
        } else {
            raw_req.replacen("\r\n\r\n", "\r\nConnection: close\r\n\r\n", 1)
        };
        stream
            .write_all(wire_req.as_bytes())
            .await
            .expect("write request");

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read response");

        let sep = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("http header separator");
        let head = String::from_utf8_lossy(&raw[..sep]);
        let body = raw[sep + 4..].to_vec();

        let mut lines = head.lines();
        let status_line = lines.next().expect("status line");
        let status = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse::<u16>()
            .expect("parse status");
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

    async fn post_form(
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
        let req = format!(
            "POST {path}?_csrf={csrf_token} HTTP/1.1\r\n\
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

    async fn spawn_notes_test_server(
        dir: &std::path::Path,
    ) -> (
        std::net::SocketAddr,
        Arc<AppState>,
        tokio::task::JoinHandle<()>,
    ) {
        let mut cfg = Config::default();
        cfg.storage.packs_dir = dir.join("packs");
        cfg.storage.data_dir = dir.join("data");
        std::fs::create_dir_all(&cfg.storage.packs_dir).expect("create packs dir");

        let registry = PackRegistry::new(&cfg).expect("create registry");
        let library = Arc::new(
            LibraryDb::open(&cfg.storage.data_dir.join("library.db")).expect("open library.db"),
        );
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
            axum::serve(listener, app).await.expect("serve notes");
        });
        (addr, state, handle)
    }

    #[test]
    fn safe_redirect_allows_only_same_origin_paths() {
        assert_eq!(safe_redirect("/notes", "/notes"), "/notes");
        assert_eq!(
            safe_redirect("/read/med-pack/wound-irrigation?x=1", "/notes"),
            "/read/med-pack/wound-irrigation?x=1"
        );
        assert_eq!(safe_redirect("", "/notes"), "/notes");
        assert_eq!(
            safe_redirect("https://evil.example/phish", "/notes"),
            "/notes"
        );
        assert_eq!(safe_redirect("//evil.example/phish", "/notes"), "/notes");
        assert_eq!(safe_redirect("/\\evil.example", "/notes"), "/notes");
        assert_eq!(
            safe_redirect("/notes\r\nSet-Cookie: bad=1", "/notes"),
            "/notes"
        );
    }

    #[tokio::test]
    async fn anonymous_gating_and_signed_out_notes_page() {
        let guard = TempDirGuard::new("anon");
        let (addr, _state, server) = spawn_notes_test_server(&guard.path).await;
        let (csrf_cookie, csrf_token) = fetch_test_csrf(addr).await;

        let get_notes = send_http(addr, "GET /notes HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(get_notes.status, 200);
        let html = get_notes.body_str();
        assert!(html.contains("href=\"/profiles\""));
        assert!(html.contains("Local Profile Required"));
        assert!(!html.contains("<script"));

        let add = post_form(
            addr,
            "/notes/add",
            "pack_id=med-pack&slug=water&text_quote=boil&note_body=test",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(add.status, 401);

        let edit = post_form(
            addr,
            "/notes/edit",
            "annotation_id=ann-1&note_body=new&color=green",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(edit.status, 401);

        let del = post_form(
            addr,
            "/notes/delete",
            "annotation_id=ann-1",
            &csrf_cookie,
            &csrf_token,
            None,
        )
        .await;
        assert_eq!(del.status, 401);

        server.abort();
    }

    #[tokio::test]
    async fn notes_crud_search_redirect_validation_and_isolation() {
        let guard = TempDirGuard::new("crud");
        let (addr, state, server) = spawn_notes_test_server(&guard.path).await;
        let (csrf_cookie, csrf_token) = fetch_test_csrf(addr).await;

        let alice = state
            .library
            .create_profile("alice", "Alice", None)
            .expect("create alice");
        let alice_tok = state
            .library
            .create_session(&alice.profile_id)
            .expect("alice session");
        let alice_cookie = format!("{SESSION_COOKIE_NAME}={alice_tok}");

        let bob = state
            .library
            .create_profile("bob", "Bob", None)
            .expect("create bob");
        let bob_tok = state
            .library
            .create_session(&bob.profile_id)
            .expect("bob session");
        let bob_cookie = format!("{SESSION_COOKIE_NAME}={bob_tok}");

        let add1 = post_form(
            addr,
            "/notes/add",
            "pack_id=med-pack&slug=wound-irrigation&doc_title=Wound+Care&text_quote=clean+boiled+water&prefix=Use+&suffix=+for&note_body=Boil+one+minute&color=green&is_public=on&redirect_to=%2Fread%2Fmed-pack%2Fwound-irrigation",
            &csrf_cookie,
            &csrf_token,
            Some(&alice_cookie),
        )
        .await;
        assert_eq!(add1.status, 303);
        assert_eq!(
            add1.header("location"),
            Some("/read/med-pack/wound-irrigation")
        );

        let add2 = post_form(
            addr,
            "/notes/add",
            "pack_id=wiki&slug=compost-guide&doc_title=Composting&text_quote=carbon+ratio&note_body=Add+dry+leaves&color=blue&redirect_to=https%3A%2F%2Fevil.example%2Fphish",
            &csrf_cookie,
            &csrf_token,
            Some(&alice_cookie),
        )
        .await;
        assert_eq!(add2.status, 303);
        assert_eq!(add2.header("location"), Some("/notes"));

        let list_res = send_http(
            addr,
            &format!("GET /notes HTTP/1.1\r\nHost: localhost\r\nCookie: {alice_cookie}\r\n\r\n"),
        )
        .await;
        assert_eq!(list_res.status, 200);
        let list_html = list_res.body_str();
        assert!(list_html.contains("Wound Care"));
        assert!(list_html.contains("Composting"));
        assert!(list_html.contains("/read/med-pack/wound-irrigation"));
        // Wiki note links directly to /wiki/{slug} instead of /read/wiki/{slug}!
        assert!(list_html.contains("href=\"/wiki/compost-guide\""));
        assert!(list_html.contains("Public"));
        assert!(list_html.contains("Private"));
        assert!(!list_html.contains("<script"));

        let search_res = send_http(
            addr,
            &format!(
                "GET /notes?q=compost HTTP/1.1\r\nHost: localhost\r\nCookie: {alice_cookie}\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(search_res.status, 200);
        let search_html = search_res.body_str();
        assert!(search_html.contains("Composting"));
        assert!(!search_html.contains("Wound Care"));

        let anns = state
            .library
            .list_annotations_for_profile(&alice.profile_id, None)
            .expect("list alice annotations");
        assert_eq!(anns.len(), 2);
        let target_id = anns
            .iter()
            .find(|a| a.slug == "wound-irrigation")
            .expect("wound annotation")
            .annotation_id
            .clone();

        let bob_edit = post_form(
            addr,
            "/notes/edit",
            &format!("annotation_id={target_id}&note_body=Tampered&color=rose"),
            &csrf_cookie,
            &csrf_token,
            Some(&bob_cookie),
        )
        .await;
        assert_eq!(bob_edit.status, 404);

        let bob_del = post_form(
            addr,
            "/notes/delete",
            &format!("annotation_id={target_id}"),
            &csrf_cookie,
            &csrf_token,
            Some(&bob_cookie),
        )
        .await;
        assert_eq!(bob_del.status, 404);

        let edit_res = post_form(
            addr,
            "/notes/edit",
            &format!(
                "annotation_id={target_id}&note_body=Boil+three+minutes+at+altitude&color=rose&redirect_to=%2F%2Fevil.example"
            ),
            &csrf_cookie,
            &csrf_token,
            Some(&alice_cookie),
        )
        .await;
        assert_eq!(edit_res.status, 303);
        assert_eq!(edit_res.header("location"), Some("/notes"));

        let after_edit = state
            .library
            .list_annotations_for_profile(&alice.profile_id, Some("altitude"))
            .expect("search updated note");
        assert_eq!(after_edit.len(), 1);
        assert_eq!(after_edit[0].color, "rose");
        assert!(!after_edit[0].is_public);

        let del_res = post_form(
            addr,
            "/notes/delete",
            &format!("annotation_id={target_id}&redirect_to=%2Fnotes"),
            &csrf_cookie,
            &csrf_token,
            Some(&alice_cookie),
        )
        .await;
        assert_eq!(del_res.status, 303);
        assert_eq!(del_res.header("location"), Some("/notes"));

        let remaining = state
            .library
            .list_annotations_for_profile(&alice.profile_id, None)
            .expect("list remaining");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].slug, "compost-guide");

        server.abort();
    }
}

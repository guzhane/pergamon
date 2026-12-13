//! HTTP routes for bookmarks, reading lists, and reading progress (PGM-402).

use std::fmt::Write as _;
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
use pergamon_core::library::Profile;
use pergamon_core::library::bookmarks::{Bookmark, ReadingProgress};

use crate::profiles_routes;
use crate::routes::{AppState, theme_from_headers};
use crate::theme::Theme;

const CONTINUE_READING_LIMIT: usize = 12;

/// Returns the sub-router for bookmarks, reading lists, and reading progress.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/bookmarks", get(bookmarks_page_handler))
        .route("/bookmarks/add", post(bookmarks_add_handler))
        .route("/bookmarks/remove", post(bookmarks_remove_handler))
        .route("/progress/update", post(progress_update_handler))
}

#[derive(Template)]
#[template(path = "bookmarks.html")]
struct BookmarksTemplate {
    theme: Theme,
    active_profile: Option<String>,
    current: Option<Profile>,
    active_list: Option<String>,
    current_url: String,
    reading_lists: Vec<ReadingListPillView>,
    bookmarks: Vec<BookmarkRowView>,
    progress: Vec<ProgressRowView>,
}

struct ReadingListPillView {
    name: String,
    href: String,
    active: bool,
}

struct BookmarkRowView {
    bookmark_id: String,
    pack_id: String,
    title: String,
    list_name: String,
    created_at: String,
    href: String,
}

impl From<Bookmark> for BookmarkRowView {
    fn from(bm: Bookmark) -> Self {
        let href = format!("/read/{}/{}", bm.pack_id, bm.slug);
        Self {
            bookmark_id: bm.bookmark_id,
            pack_id: bm.pack_id,
            title: bm.title,
            list_name: bm.list_name,
            created_at: bm.created_at,
            href,
        }
    }
}

struct ProgressRowView {
    pack_id: String,
    title: String,
    chapter_slug: Option<String>,
    scroll_percent: u8,
    video_label: Option<String>,
    updated_at: String,
    href: String,
}

impl From<ReadingProgress> for ProgressRowView {
    fn from(prog: ReadingProgress) -> Self {
        let target_slug = prog.chapter_slug.as_deref().unwrap_or(&prog.slug);
        let href = format!("/read/{}/{}", prog.pack_id, target_slug);
        let video_label = (prog.video_secs > 0).then(|| format_video_secs(prog.video_secs));
        Self {
            pack_id: prog.pack_id,
            title: prog.title,
            chapter_slug: prog.chapter_slug,
            scroll_percent: prog.scroll_percent,
            video_label,
            updated_at: prog.updated_at,
            href,
        }
    }
}

#[derive(Deserialize)]
struct BookmarksQueryParams {
    #[serde(default)]
    list: String,
}

#[derive(Deserialize)]
struct AddBookmarkForm {
    pack_id: String,
    slug: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    list_name: String,
    #[serde(default)]
    redirect_to: String,
}

#[derive(Deserialize)]
struct RemoveBookmarkForm {
    bookmark_id: String,
    #[serde(default)]
    redirect_to: String,
}

#[derive(Deserialize)]
struct UpdateProgressForm {
    pack_id: String,
    slug: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    chapter_slug: String,
    #[serde(default)]
    scroll_percent: String,
    #[serde(default)]
    video_secs: String,
    #[serde(default)]
    redirect_to: String,
}

async fn bookmarks_page_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<BookmarksQueryParams>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let current = profiles_routes::current_profile(&state, &headers);
    let active_profile = current.as_ref().map(|p| p.display_name.clone());

    let trimmed_list = query.list.trim();
    let active_list = (!trimmed_list.is_empty()).then(|| trimmed_list.to_owned());
    let current_url = match &active_list {
        Some(name) => format!("/bookmarks?list={}", percent_encode_query(name)),
        None => "/bookmarks".to_owned(),
    };

    let (reading_lists, bookmarks, progress) = if let Some(ref profile) = current {
        let list_names = match state.library.list_reading_list_names(&profile.profile_id) {
            Ok(names) => names,
            Err(err) => {
                tracing::error!(error = %err, "failed to list reading list names");
                Vec::new()
            }
        };

        let pills = list_names
            .into_iter()
            .map(|name| {
                let active = active_list.as_deref() == Some(name.as_str());
                let href = format!("/bookmarks?list={}", percent_encode_query(&name));
                ReadingListPillView { name, href, active }
            })
            .collect();

        let bms = match state
            .library
            .list_bookmarks(&profile.profile_id, active_list.as_deref())
        {
            Ok(items) => items.into_iter().map(BookmarkRowView::from).collect(),
            Err(err) => {
                tracing::error!(error = %err, "failed to list bookmarks");
                Vec::new()
            }
        };

        let progs = match state
            .library
            .list_reading_progress(&profile.profile_id, CONTINUE_READING_LIMIT)
        {
            Ok(items) => items.into_iter().map(ProgressRowView::from).collect(),
            Err(err) => {
                tracing::error!(error = %err, "failed to list reading progress");
                Vec::new()
            }
        };

        (pills, bms, progs)
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };

    let tmpl = BookmarksTemplate {
        theme,
        active_profile,
        current,
        active_list,
        current_url,
        reading_lists,
        bookmarks,
        progress,
    };

    match tmpl.render() {
        Ok(html) => (StatusCode::OK, Html(html)).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "bookmarks template render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

async fn bookmarks_add_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<AddBookmarkForm>,
) -> Response {
    let Some(profile) = profiles_routes::current_profile(&state, &headers) else {
        return Redirect::to("/profiles").into_response();
    };

    let target = sanitize_redirect_target(Some(&form.redirect_to), "/bookmarks");
    match state.library.add_bookmark(
        &profile.profile_id,
        &form.pack_id,
        &form.slug,
        &form.title,
        &form.list_name,
    ) {
        Ok(_) => Redirect::to(&target).into_response(),
        Err(err) => error_response("add bookmark", err),
    }
}

async fn bookmarks_remove_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<RemoveBookmarkForm>,
) -> Response {
    let Some(profile) = profiles_routes::current_profile(&state, &headers) else {
        return Redirect::to("/profiles").into_response();
    };

    let target = sanitize_redirect_target(Some(&form.redirect_to), "/bookmarks");
    match state
        .library
        .remove_bookmark(&profile.profile_id, &form.bookmark_id)
    {
        Ok(_) => Redirect::to(&target).into_response(),
        Err(err) => error_response("remove bookmark", err),
    }
}

async fn progress_update_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<UpdateProgressForm>,
) -> Response {
    let Some(profile) = profiles_routes::current_profile(&state, &headers) else {
        return Redirect::to("/profiles").into_response();
    };

    let target = sanitize_redirect_target(Some(&form.redirect_to), "/bookmarks");
    let chapter_slug = {
        let trimmed = form.chapter_slug.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    };
    let scroll_percent = form
        .scroll_percent
        .trim()
        .parse::<u64>()
        .unwrap_or(0)
        .min(100) as u8;
    let video_secs = form.video_secs.trim().parse::<u64>().unwrap_or(0);

    match state.library.upsert_reading_progress(
        &profile.profile_id,
        &form.pack_id,
        &form.slug,
        &form.title,
        chapter_slug,
        scroll_percent,
        video_secs,
    ) {
        Ok(_) => Redirect::to(&target).into_response(),
        Err(err) => error_response("update reading progress", err),
    }
}

/// Validates `redirect_to` so it only allows safe same-origin relative paths starting with `/`
/// and never protocol-relative (`//`), backslash-prefixed (`/\`), or control-character strings.
pub fn sanitize_redirect_target(redirect_to: Option<&str>, fallback: &str) -> String {
    let Some(raw) = redirect_to.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback.to_owned();
    };
    if raw.starts_with('/')
        && !raw.starts_with("//")
        && !raw.starts_with("/\\")
        && !raw.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        raw.to_owned()
    } else {
        fallback.to_owned()
    }
}

fn error_response(action: &str, err: PergamonError) -> Response {
    match err {
        PergamonError::Io(io_err) if io_err.kind() == ErrorKind::InvalidInput => {
            (StatusCode::BAD_REQUEST, io_err.to_string()).into_response()
        }
        other => {
            tracing::error!(error = %other, action, "bookmark/progress operation failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
        }
    }
}

fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

fn format_video_secs(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let rem = secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{rem:02}")
    } else {
        format!("{mins}:{rem:02}")
    }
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

    use crate::registry::PackRegistry;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("pergamon_bm_routes_{name}_{pid}_{seq}"));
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
            std::str::from_utf8(&self.body).expect("utf-8 body")
        }
    }

    async fn send_http(addr: std::net::SocketAddr, request: &str) -> HttpResponse {
        let mut stream = TcpStream::connect(addr).await.expect("connect to server");
        let wire_request = request.replacen("\r\n\r\n", "\r\nConnection: close\r\n\r\n", 1);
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

    async fn spawn_bookmarks_server(
        dir: &std::path::Path,
    ) -> (
        std::net::SocketAddr,
        Arc<AppState>,
        tokio::task::JoinHandle<()>,
    ) {
        let mut cfg = Config::default();
        cfg.storage.packs_dir = dir.to_path_buf();
        cfg.storage.data_dir = dir.join("data");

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
        let app = router().with_state(Arc::clone(&state));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        (addr, state, handle)
    }

    #[test]
    fn sanitize_redirect_blocks_open_redirects() {
        assert_eq!(
            sanitize_redirect_target(Some("/read/med-pack/wound-care"), "/bookmarks"),
            "/read/med-pack/wound-care"
        );
        assert_eq!(
            sanitize_redirect_target(Some("/bookmarks?list=Water"), "/bookmarks"),
            "/bookmarks?list=Water"
        );
        assert_eq!(
            sanitize_redirect_target(Some("https://evil.example/phish"), "/bookmarks"),
            "/bookmarks"
        );
        assert_eq!(
            sanitize_redirect_target(Some("//evil.example/phish"), "/bookmarks"),
            "/bookmarks"
        );
        assert_eq!(
            sanitize_redirect_target(Some("/\\evil.example"), "/bookmarks"),
            "/bookmarks"
        );
        assert_eq!(
            sanitize_redirect_target(Some("javascript:alert(1)"), "/bookmarks"),
            "/bookmarks"
        );
        assert_eq!(
            sanitize_redirect_target(Some("/ok\r\nSet-Cookie: bad=1"), "/bookmarks"),
            "/bookmarks"
        );
        assert_eq!(
            sanitize_redirect_target(Some("   "), "/bookmarks"),
            "/bookmarks"
        );
        assert_eq!(sanitize_redirect_target(None, "/bookmarks"), "/bookmarks");
    }

    #[tokio::test]
    async fn bookmarks_routes_end_to_end_flow_and_security() {
        let guard = TempDirGuard::new("e2e");
        let (addr, state, server_task) = spawn_bookmarks_server(&guard.path).await;

        // 1. Anonymous GET /bookmarks shows signed-out prompt linking to /profiles.
        let anon_page = send_http(addr, "GET /bookmarks HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert_eq!(anon_page.status, 200);
        assert!(anon_page.body_str().contains("href=\"/profiles\""));
        assert!(
            anon_page
                .body_str()
                .contains("Sign in to view your bookmarks")
        );
        assert!(!anon_page.body_str().contains("<script"));

        // Anonymous POSTs redirect to /profiles.
        let anon_add = post_form(
            addr,
            "/bookmarks/add",
            "pack_id=med-pack&slug=triage&title=Triage",
            None,
        )
        .await;
        assert_eq!(anon_add.status, 303);
        assert_eq!(anon_add.header("location"), Some("/profiles"));

        let anon_remove = post_form(addr, "/bookmarks/remove", "bookmark_id=123", None).await;
        assert_eq!(anon_remove.status, 303);
        assert_eq!(anon_remove.header("location"), Some("/profiles"));

        let anon_progress = post_form(
            addr,
            "/progress/update",
            "pack_id=med-pack&slug=triage&title=Triage&scroll_percent=50",
            None,
        )
        .await;
        assert_eq!(anon_progress.status, 303);
        assert_eq!(anon_progress.header("location"), Some("/profiles"));

        // 2. Create a local profile and session cookie.
        let profile = state
            .library
            .create_profile("ada", "Ada Lovelace", None)
            .expect("create profile");
        let token = state
            .library
            .create_session(&profile.profile_id)
            .expect("create session");
        let cookie = format!("pergamon_session={token}");

        // 3. Signed-in POST /bookmarks/add with safe redirect_to.
        let add1 = post_form(
            addr,
            "/bookmarks/add",
            "pack_id=med-pack&slug=wound-care&title=Wound+Care&list_name=Emergency&redirect_to=%2Fread%2Fmed-pack%2Fwound-care",
            Some(&cookie),
        )
        .await;
        assert_eq!(add1.status, 303);
        assert_eq!(add1.header("location"), Some("/read/med-pack/wound-care"));

        // Open-redirect attempt on redirect_to falls back to /bookmarks.
        let add2 = post_form(
            addr,
            "/bookmarks/add",
            "pack_id=agri-pack&slug=sand-filter&title=Sand+Filter&list_name=Water&redirect_to=https%3A%2F%2Fevil.example%2Fphish",
            Some(&cookie),
        )
        .await;
        assert_eq!(add2.status, 303);
        assert_eq!(add2.header("location"), Some("/bookmarks"));

        // Protocol-relative open-redirect attempt also falls back to /bookmarks.
        let add3 = post_form(
            addr,
            "/bookmarks/add",
            "pack_id=eng-pack&slug=solar&title=Solar+Power&redirect_to=%2F%2Fevil.example",
            Some(&cookie),
        )
        .await;
        assert_eq!(add3.status, 303);
        assert_eq!(add3.header("location"), Some("/bookmarks"));

        // 4. Signed-in POST /progress/update.
        let prog = post_form(
            addr,
            "/progress/update",
            "pack_id=med-pack&slug=wound-care&title=Wound+Care&chapter_slug=ch-2&scroll_percent=120&video_secs=125&redirect_to=%2Fbookmarks",
            Some(&cookie),
        )
        .await;
        assert_eq!(prog.status, 303);
        assert_eq!(prog.header("location"), Some("/bookmarks"));

        // 5. GET /bookmarks shows Continue Reading, reading list pills, and all bookmarks.
        let page = send_http(
            addr,
            &format!("GET /bookmarks HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\n\r\n"),
        )
        .await;
        assert_eq!(page.status, 200);
        let html = page.body_str();
        assert!(html.contains("Continue Reading"));
        assert!(html.contains("100% read"));
        assert!(html.contains("2:05"));
        assert!(html.contains("/read/med-pack/ch-2"));
        assert!(html.contains("Wound Care"));
        assert!(html.contains("Sand Filter"));
        assert!(html.contains("Solar Power"));
        assert!(html.contains("Emergency"));
        assert!(html.contains("Water"));
        assert!(html.contains("Saved"));

        // 6. Filter by reading list (?list=Water).
        let filtered = send_http(
            addr,
            &format!(
                "GET /bookmarks?list=Water HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(filtered.status, 200);
        let filtered_html = filtered.body_str();
        assert!(filtered_html.contains("Reading List: Water"));
        assert!(filtered_html.contains("Sand Filter"));
        assert!(!filtered_html.contains("Solar Power"));

        // 7. Remove a bookmark via POST /bookmarks/remove.
        let water_bms = state
            .library
            .list_bookmarks(&profile.profile_id, Some("Water"))
            .expect("list Water bookmarks");
        assert_eq!(water_bms.len(), 1);
        let bm_id = &water_bms[0].bookmark_id;

        let remove = post_form(
            addr,
            "/bookmarks/remove",
            &format!("bookmark_id={bm_id}&redirect_to=%2Fbookmarks"),
            Some(&cookie),
        )
        .await;
        assert_eq!(remove.status, 303);
        assert_eq!(remove.header("location"), Some("/bookmarks"));

        assert!(
            state
                .library
                .list_bookmarks(&profile.profile_id, Some("Water"))
                .expect("list Water after remove")
                .is_empty()
        );

        server_task.abort();
    }
}

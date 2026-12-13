//! HTTP routes for Pi-side single-file uploads (PGM-405).

use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use askama::Template;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use futures_core::Stream;
use tokio::io::{AsyncRead, ReadBuf};

use pergamon_core::error::PergamonError;
use pergamon_core::library::uploads::{MAX_UPLOAD_BYTES, UploadRecord, is_valid_blake3_hex};
use pergamon_core::taxonomy::CIVILIZATION_PILLARS;

use crate::profiles_routes;
use crate::routes::{AppState, theme_from_headers};
use crate::theme::Theme;

/// Extra multipart framing overhead allowed above `MAX_UPLOAD_BYTES` (1 MiB).
const MULTIPART_OVERHEAD_BYTES: usize = 1024 * 1024;

/// Maximum bytes accepted for non-file multipart text fields (`title`, `taxonomy`).
const MAX_TEXT_FIELD_BYTES: usize = 4 * 1024;

/// Maximum number of local uploads listed on `GET /upload`.
const UPLOAD_LIST_LIMIT: usize = 100;

/// Chunk size (64 KiB) used to stream raw upload blobs without full-file buffering.
const RAW_STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Returns the sub-router for Pi-side single-file uploads.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/upload",
            get(upload_page_handler).post(upload_post_handler),
        )
        .layer(DefaultBodyLimit::max(
            MAX_UPLOAD_BYTES + MULTIPART_OVERHEAD_BYTES,
        ))
        .route("/uploads/{upload_id}", get(upload_view_handler))
        .route("/uploads/{upload_id}/raw", get(upload_raw_handler))
}

#[derive(Template)]
#[template(path = "upload.html")]
struct UploadPageTemplate {
    theme: Theme,
    active_profile: Option<String>,
    max_upload_mb: usize,
    taxonomy_options: Vec<TaxonomyOptionView>,
    uploads: Vec<UploadListItemView>,
    error: Option<String>,
}

struct TaxonomyOptionView {
    slug: &'static str,
    title: &'static str,
}

struct UploadListItemView {
    upload_id: String,
    title: String,
    filename: String,
    mime_type: String,
    size_human: String,
    uploaded_by: String,
    taxonomy: Vec<String>,
}

impl From<UploadRecord> for UploadListItemView {
    fn from(rec: UploadRecord) -> Self {
        Self {
            upload_id: rec.upload_id,
            title: rec.title,
            filename: rec.filename,
            mime_type: rec.mime_type,
            size_human: format_bytes_human(rec.size_bytes),
            uploaded_by: rec.uploaded_by,
            taxonomy: rec.taxonomy,
        }
    }
}

#[derive(Template)]
#[template(path = "upload_view.html")]
struct UploadViewTemplate {
    theme: Theme,
    active_profile: Option<String>,
    upload: UploadRecord,
    size_human: String,
    is_image: bool,
    is_video: bool,
    has_body_html: bool,
}

async fn upload_page_handler(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    render_upload_page(&state, &headers, StatusCode::OK, None)
}

async fn upload_post_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    let mut title: Option<String> = None;
    let mut taxonomy: Vec<String> = Vec::new();
    let mut filename: Option<String> = None;
    let mut file_bytes: Vec<u8> = Vec::new();
    let mut saw_file_field = false;

    loop {
        let next_field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(err) => {
                let status = err.status();
                let msg = if status == StatusCode::PAYLOAD_TOO_LARGE {
                    format!(
                        "Uploaded file exceeds the maximum allowed size of {} MiB.",
                        MAX_UPLOAD_BYTES / (1024 * 1024)
                    )
                } else {
                    "Could not read multipart upload form. Please try again.".to_owned()
                };
                return render_upload_page(&state, &headers, status, Some(msg));
            }
        };

        let field_name = next_field.name().unwrap_or("").to_owned();
        match field_name.as_str() {
            "title" => match read_bounded_text_field(next_field, MAX_TEXT_FIELD_BYTES).await {
                Ok(val) => {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        title = Some(trimmed.to_owned());
                    }
                }
                Err((status, msg)) => {
                    return render_upload_page(&state, &headers, status, Some(msg));
                }
            },
            "taxonomy" => match read_bounded_text_field(next_field, MAX_TEXT_FIELD_BYTES).await {
                Ok(val) => {
                    for part in val.split(',') {
                        let trimmed = part.trim();
                        if !trimmed.is_empty() {
                            taxonomy.push(trimmed.to_owned());
                        }
                    }
                }
                Err((status, msg)) => {
                    return render_upload_page(&state, &headers, status, Some(msg));
                }
            },
            "file" => {
                if saw_file_field {
                    return render_upload_page(
                        &state,
                        &headers,
                        StatusCode::BAD_REQUEST,
                        Some("Only one file may be uploaded per request.".to_owned()),
                    );
                }
                saw_file_field = true;
                filename = next_field.file_name().map(str::to_owned);
                let mut field = next_field;
                loop {
                    match field.chunk().await {
                        Ok(Some(chunk)) => {
                            if file_bytes.len().saturating_add(chunk.len()) > MAX_UPLOAD_BYTES {
                                return render_upload_page(
                                    &state,
                                    &headers,
                                    StatusCode::PAYLOAD_TOO_LARGE,
                                    Some(format!(
                                        "Uploaded file exceeds the maximum allowed size of {} MiB.",
                                        MAX_UPLOAD_BYTES / (1024 * 1024)
                                    )),
                                );
                            }
                            file_bytes.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(err) => {
                            let status = err.status();
                            let msg = if status == StatusCode::PAYLOAD_TOO_LARGE {
                                format!(
                                    "Uploaded file exceeds the maximum allowed size of {} MiB.",
                                    MAX_UPLOAD_BYTES / (1024 * 1024)
                                )
                            } else {
                                "Failed while reading uploaded file bytes.".to_owned()
                            };
                            return render_upload_page(&state, &headers, status, Some(msg));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if !saw_file_field || file_bytes.is_empty() {
        return render_upload_page(
            &state,
            &headers,
            StatusCode::BAD_REQUEST,
            Some("Please choose a non-empty file to upload.".to_owned()),
        );
    }

    let final_filename = filename
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "upload.bin".to_owned());
    let uploaded_by = profiles_routes::current_profile(&state, &headers)
        .map(|p| p.display_name)
        .unwrap_or_else(|| "anonymous".to_owned());

    let library = Arc::clone(&state.library);
    let uploads_dir = state.config.storage.data_dir.join("uploads");

    let store_res = tokio::task::spawn_blocking(move || {
        library.store_upload(
            &uploads_dir,
            &final_filename,
            title.as_deref(),
            &file_bytes,
            &taxonomy,
            &uploaded_by,
            true,
        )
    })
    .await;

    match store_res {
        Ok(Ok(record)) => Redirect::to(&format!("/uploads/{}", record.upload_id)).into_response(),
        Ok(Err(PergamonError::Io(io_err))) if io_err.kind() == ErrorKind::InvalidInput => {
            render_upload_page(
                &state,
                &headers,
                StatusCode::BAD_REQUEST,
                Some(io_err.to_string()),
            )
        }
        Ok(Err(err)) => {
            tracing::error!(error = %err, "failed to store local upload");
            render_upload_page(
                &state,
                &headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("Failed to store uploaded file due to an internal error.".to_owned()),
            )
        }
        Err(err) => {
            tracing::error!(error = %err, "upload storage task panicked");
            render_upload_page(
                &state,
                &headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("Failed to store uploaded file due to an internal error.".to_owned()),
            )
        }
    }
}

async fn upload_view_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(upload_id): Path<String>,
) -> Response {
    let upload = match state.library.get_upload(&upload_id) {
        Ok(Some(rec)) => rec,
        Ok(None) => return (StatusCode::NOT_FOUND, "Upload not found").into_response(),
        Err(err) => {
            tracing::error!(error = %err, upload_id = %upload_id, "failed to fetch upload");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
        }
    };

    let theme = theme_from_headers(&headers);
    let active_profile = profiles_routes::active_profile_name(&state, &headers);
    let size_human = format_bytes_human(upload.size_bytes);
    let is_image = upload.mime_type.starts_with("image/");
    let is_video = upload.mime_type.starts_with("video/");
    let has_body_html = !upload.body_html.trim().is_empty();

    let tmpl = UploadViewTemplate {
        theme,
        active_profile,
        upload,
        size_human,
        is_image,
        is_video,
        has_body_html,
    };

    match tmpl.render() {
        Ok(html) => (StatusCode::OK, Html(html)).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "upload_view template render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

async fn upload_raw_handler(
    State(state): State<Arc<AppState>>,
    Path(upload_id): Path<String>,
) -> Response {
    let record = match state.library.get_upload(&upload_id) {
        Ok(Some(rec)) => rec,
        Ok(None) => return (StatusCode::NOT_FOUND, "Upload not found").into_response(),
        Err(err) => {
            tracing::error!(error = %err, upload_id = %upload_id, "failed to fetch upload for raw serve");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
        }
    };

    if !is_valid_blake3_hex(&record.blake3_hex) {
        tracing::error!(
            upload_id = %record.upload_id,
            blake3_hex = %record.blake3_hex,
            "invalid blake3_hex stored in uploads table"
        );
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
    }

    let blob_path = state
        .config
        .storage
        .data_dir
        .join("uploads")
        .join(&record.blake3_hex);

    let file = match tokio::fs::File::open(&blob_path).await {
        Ok(f) => f,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return (StatusCode::NOT_FOUND, "Upload file not found").into_response();
        }
        Err(err) => {
            tracing::error!(error = %err, path = %blob_path.display(), "failed to open upload blob");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
        }
    };

    let file_len = match file.metadata().await {
        Ok(meta) => meta.len(),
        Err(err) => {
            tracing::error!(error = %err, path = %blob_path.display(), "failed to stat upload blob");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
        }
    };

    if file_len > MAX_UPLOAD_BYTES as u64 {
        tracing::error!(
            path = %blob_path.display(),
            file_len,
            "stored upload blob exceeds MAX_UPLOAD_BYTES"
        );
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
    }

    let body = Body::from_stream(FileChunkStream::new(file, file_len));
    let content_type = safe_content_type(&record.mime_type);
    let safe_name = sanitize_disposition_filename(&record.filename);
    let force_attachment = requires_attachment_disposition(&record.mime_type);
    let disposition = if force_attachment {
        format!("attachment; filename=\"{safe_name}\"")
    } else {
        format!("inline; filename=\"{safe_name}\"")
    };

    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, content_type);
    if let Ok(len_val) = HeaderValue::from_str(&file_len.to_string()) {
        headers.insert(header::CONTENT_LENGTH, len_val);
    }
    if let Ok(disp_val) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, disp_val);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    if force_attachment {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox",
            ),
        );
    }

    response
}

struct FileChunkStream {
    file: tokio::fs::File,
    remaining: u64,
    buf: Vec<u8>,
}

impl FileChunkStream {
    fn new(file: tokio::fs::File, file_len: u64) -> Self {
        let buf_len = (file_len as usize).min(RAW_STREAM_CHUNK_BYTES);
        Self {
            file,
            remaining: file_len,
            buf: vec![0u8; buf_len],
        }
    }
}

impl Stream for FileChunkStream {
    type Item = std::io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.remaining == 0 {
            return Poll::Ready(None);
        }

        let to_read = (this.remaining as usize).min(this.buf.len());
        let mut read_buf = ReadBuf::new(&mut this.buf[..to_read]);
        match Pin::new(&mut this.file).poll_read(cx, &mut read_buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => {
                let n = read_buf.filled().len();
                if n == 0 {
                    this.remaining = 0;
                    return Poll::Ready(Some(Err(std::io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "upload blob truncated while streaming",
                    ))));
                }
                this.remaining = this.remaining.saturating_sub(n as u64);
                Poll::Ready(Some(Ok(Bytes::copy_from_slice(&this.buf[..n]))))
            }
            Poll::Ready(Err(err)) => {
                this.remaining = 0;
                Poll::Ready(Some(Err(err)))
            }
        }
    }
}

fn render_upload_page(
    state: &AppState,
    headers: &HeaderMap,
    status: StatusCode,
    error: Option<String>,
) -> Response {
    let theme = theme_from_headers(headers);
    let active_profile = profiles_routes::active_profile_name(state, headers);
    let uploads = match state.library.list_uploads(UPLOAD_LIST_LIMIT) {
        Ok(list) => list.into_iter().map(UploadListItemView::from).collect(),
        Err(err) => {
            tracing::error!(error = %err, "failed to list local uploads");
            Vec::new()
        }
    };
    let taxonomy_options = CIVILIZATION_PILLARS
        .iter()
        .map(|p| TaxonomyOptionView {
            slug: p.slug,
            title: p.title,
        })
        .collect();

    let tmpl = UploadPageTemplate {
        theme,
        active_profile,
        max_upload_mb: MAX_UPLOAD_BYTES / (1024 * 1024),
        taxonomy_options,
        uploads,
        error,
    };

    match tmpl.render() {
        Ok(html) => (status, Html(html)).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "upload template render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

async fn read_bounded_text_field(
    mut field: axum::extract::multipart::Field<'_>,
    max_bytes: usize,
) -> std::result::Result<String, (StatusCode, String)> {
    let mut buf = Vec::new();
    loop {
        match field.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "Form text field exceeds maximum allowed length.".to_owned(),
                    ));
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => {
                return Err((
                    err.status(),
                    "Could not read form field from multipart upload.".to_owned(),
                ));
            }
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn requires_attachment_disposition(mime_type: &str) -> bool {
    matches!(
        mime_type,
        "text/html" | "image/svg+xml" | "application/xhtml+xml" | "text/xml" | "application/xml"
    )
}

fn safe_content_type(mime_type: &str) -> HeaderValue {
    match mime_type {
        "text/markdown" => HeaderValue::from_static("text/markdown; charset=utf-8"),
        "text/html" => HeaderValue::from_static("text/html; charset=utf-8"),
        "text/plain" => HeaderValue::from_static("text/plain; charset=utf-8"),
        "application/pdf" => HeaderValue::from_static("application/pdf"),
        "application/epub+zip" => HeaderValue::from_static("application/epub+zip"),
        "application/zip" => HeaderValue::from_static("application/zip"),
        "image/png" => HeaderValue::from_static("image/png"),
        "image/jpeg" => HeaderValue::from_static("image/jpeg"),
        "image/webp" => HeaderValue::from_static("image/webp"),
        "image/svg+xml" => HeaderValue::from_static("image/svg+xml; charset=utf-8"),
        "video/mp4" => HeaderValue::from_static("video/mp4"),
        _ => HeaderValue::from_static("application/octet-stream"),
    }
}

fn sanitize_disposition_filename(filename: &str) -> String {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|&c| c.is_ascii() && !c.is_control() && c != '"' && c != '\\' && c != ';')
        .take(128)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "download.bin".to_owned()
    } else {
        trimmed.to_owned()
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

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path =
                std::env::temp_dir().join(format!("pergamon_upload_routes_{name}_{pid}_{seq}"));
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

    async fn spawn_upload_server(dir: &TempDirGuard) -> std::net::SocketAddr {
        let packs_dir = dir.path.join("packs");
        let data_dir = dir.path.join("data");
        std::fs::create_dir_all(&packs_dir).expect("create packs dir");
        std::fs::create_dir_all(&data_dir).expect("create data dir");

        let mut cfg = Config::default();
        cfg.storage.packs_dir = packs_dir;
        cfg.storage.data_dir = data_dir.clone();

        let registry = PackRegistry::new(&cfg).expect("create registry");
        let library =
            Arc::new(LibraryDb::open(&data_dir.join("library.db")).expect("open library"));
        let state = Arc::new(AppState {
            keeper: Arc::new(crate::keeper::client::KeeperClient::from_config(&cfg)),
            config: cfg,
            registry,
            library,
        });

        let app = router().with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tcp");
        let addr = listener.local_addr().expect("local addr");

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        addr
    }

    async fn send_raw_http(addr: std::net::SocketAddr, request: &[u8]) -> HttpResponse {
        let mut stream = TcpStream::connect(addr).await.expect("connect to server");
        stream.write_all(request).await.expect("write request");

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

    fn build_multipart_post(
        path: &str,
        title: &str,
        taxonomy: &str,
        filename: &str,
        content_type: &str,
        file_bytes: &[u8],
    ) -> Vec<u8> {
        let boundary = "----PergamonTestBoundary7MA4YWxkTrZu0gW";
        let mut body = Vec::new();

        body.extend_from_slice(
            format!(
                "--{boundary}\r\n\
                 Content-Disposition: form-data; name=\"title\"\r\n\r\n\
                 {title}\r\n\
                 --{boundary}\r\n\
                 Content-Disposition: form-data; name=\"taxonomy\"\r\n\r\n\
                 {taxonomy}\r\n\
                 --{boundary}\r\n\
                 Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
                 Content-Type: {content_type}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(file_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let mut req = format!(
            "POST {path} HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Type: multipart/form-data; boundary={boundary}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        req.extend_from_slice(&body);
        req
    }

    fn build_get(path: &str) -> Vec<u8> {
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").into_bytes()
    }

    #[tokio::test]
    async fn multipart_upload_view_raw_download_and_xss_headers() {
        let dir = TempDirGuard::new("lifecycle");
        let addr = spawn_upload_server(&dir).await;

        // 1. GET /upload displays multipart upload form.
        let form_page = send_raw_http(addr, &build_get("/upload")).await;
        assert_eq!(form_page.status, 200);
        assert!(
            form_page
                .body_str()
                .contains("enctype=\"multipart/form-data\"")
        );
        assert!(!form_page.body_str().contains("<script"));

        // 2. Upload a Markdown file -> redirects to /uploads/{id}.
        let md_bytes = b"# Solar Still\n\nCollect clean water <script>alert(1)</script> offline.";
        let md_req = build_multipart_post(
            "/upload",
            "Solar Still Notes",
            "agriculture",
            "solar_still.md",
            "text/markdown",
            md_bytes,
        );
        let md_resp = send_raw_http(addr, &md_req).await;
        assert_eq!(md_resp.status, 303);
        let location = md_resp
            .header("location")
            .expect("redirect Location header")
            .to_owned();
        assert!(
            location.starts_with("/uploads/"),
            "unexpected location: {location}"
        );

        // 3. View uploaded Markdown at /uploads/{id}.
        let view_resp = send_raw_http(addr, &build_get(&location)).await;
        assert_eq!(view_resp.status, 200);
        let view_html = view_resp.body_str();
        let expected_hash = blake3::hash(md_bytes).to_hex().to_string();
        assert!(view_html.contains("Solar Still Notes"));
        assert!(view_html.contains(&expected_hash));
        assert!(view_html.contains("<h1>Solar Still</h1>"));
        assert!(!view_html.contains("<script>"));
        assert!(view_html.contains(&format!("{location}/raw")));

        // 4. Download raw Markdown at /uploads/{id}/raw.
        let raw_resp = send_raw_http(addr, &build_get(&format!("{location}/raw"))).await;
        assert_eq!(raw_resp.status, 200);
        assert_eq!(raw_resp.body, md_bytes);
        assert_eq!(
            raw_resp.header("content-type"),
            Some("text/markdown; charset=utf-8")
        );
        assert_eq!(raw_resp.header("x-content-type-options"), Some("nosniff"));

        // 5. Upload an HTML file -> raw download MUST force Content-Disposition: attachment.
        let html_bytes = b"<html><body><script>alert('xss')</script><p>Safe text</p></body></html>";
        let html_req = build_multipart_post(
            "/upload",
            "HTML Sheet",
            "local",
            "sheet.html",
            "text/html",
            html_bytes,
        );
        let html_post = send_raw_http(addr, &html_req).await;
        assert_eq!(html_post.status, 303);
        let html_loc = html_post
            .header("location")
            .expect("html location")
            .to_owned();

        let html_view = send_raw_http(addr, &build_get(&html_loc)).await;
        assert_eq!(html_view.status, 200);
        assert!(html_view.body_str().contains("Safe text"));
        assert!(!html_view.body_str().contains("<script>"));

        let html_raw = send_raw_http(addr, &build_get(&format!("{html_loc}/raw"))).await;
        assert_eq!(html_raw.status, 200);
        assert_eq!(html_raw.body, html_bytes);
        let html_disp = html_raw
            .header("content-disposition")
            .expect("html content-disposition");
        assert!(
            html_disp.starts_with("attachment;"),
            "HTML raw response must use attachment disposition, got: {html_disp}"
        );
        assert_eq!(html_raw.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(
            html_raw.header("content-security-policy"),
            Some("default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox")
        );

        // 6. Upload an SVG file -> raw download MUST also force Content-Disposition: attachment.
        let svg_bytes =
            br#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert('svg')</script></svg>"#;
        let svg_req = build_multipart_post(
            "/upload",
            "Wiring Diagram",
            "energy",
            "diagram.svg",
            "image/svg+xml",
            svg_bytes,
        );
        let svg_post = send_raw_http(addr, &svg_req).await;
        assert_eq!(svg_post.status, 303);
        let svg_loc = svg_post
            .header("location")
            .expect("svg location")
            .to_owned();

        let svg_view = send_raw_http(addr, &build_get(&svg_loc)).await;
        assert_eq!(svg_view.status, 200);
        assert!(svg_view.body_str().contains("<img "));

        let svg_raw = send_raw_http(addr, &build_get(&format!("{svg_loc}/raw"))).await;
        assert_eq!(svg_raw.status, 200);
        assert_eq!(svg_raw.body, svg_bytes);
        assert_eq!(
            svg_raw.header("content-type"),
            Some("image/svg+xml; charset=utf-8")
        );
        assert_eq!(
            svg_raw.header("content-security-policy"),
            Some("default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox")
        );
        let svg_disp = svg_raw
            .header("content-disposition")
            .expect("svg content-disposition");
        assert!(
            svg_disp.starts_with("attachment;"),
            "SVG raw response must use attachment disposition, got: {svg_disp}"
        );

        // 7. Unknown upload ID returns 404 on both view and raw routes.
        let missing_view = send_raw_http(addr, &build_get("/uploads/does-not-exist")).await;
        assert_eq!(missing_view.status, 404);
        let missing_raw = send_raw_http(addr, &build_get("/uploads/does-not-exist/raw")).await;
        assert_eq!(missing_raw.status, 404);

        // 8. Empty file upload returns 400 Bad Request.
        let empty_req =
            build_multipart_post("/upload", "Empty", "local", "empty.txt", "text/plain", b"");
        let empty_resp = send_raw_http(addr, &empty_req).await;
        assert_eq!(empty_resp.status, 400);

        // 9. Duplicate "file" multipart parts return 400 Bad Request.
        let boundary = "----PergamonDupFileBoundary";
        let dup_body = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\n\
             Content-Type: text/plain\r\n\r\n\
             first file\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"b.txt\"\r\n\
             Content-Type: text/plain\r\n\r\n\
             second file\r\n\
             --{boundary}--\r\n"
        );
        let dup_req = format!(
            "POST /upload HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Type: multipart/form-data; boundary={boundary}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n\
             {dup_body}",
            dup_body.len()
        );
        let dup_resp = send_raw_http(addr, dup_req.as_bytes()).await;
        assert_eq!(dup_resp.status, 400);
        assert!(dup_resp.body_str().contains("Only one file"));

        // 10. Upload >2 MiB (2.5 MiB) succeeds, confirming DefaultBodyLimit overrides Axum's 2 MiB default.
        let large_size = 2 * 1024 * 1024 + 512 * 1024;
        let large_bytes = vec![b'A'; large_size];
        let large_req = build_multipart_post(
            "/upload",
            "Large Field Log",
            "local",
            "large_log.txt",
            "text/plain",
            &large_bytes,
        );
        let large_post = send_raw_http(addr, &large_req).await;
        assert_eq!(large_post.status, 303);
        let large_loc = large_post
            .header("location")
            .expect("large upload location")
            .to_owned();

        let large_raw = send_raw_http(addr, &build_get(&format!("{large_loc}/raw"))).await;
        assert_eq!(large_raw.status, 200);
        assert_eq!(
            large_raw.header("content-length"),
            Some(large_size.to_string().as_str())
        );
        assert_eq!(large_raw.body.len(), large_size);
        assert_eq!(large_raw.body, large_bytes);
    }
}

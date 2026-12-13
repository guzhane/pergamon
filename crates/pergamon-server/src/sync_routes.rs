//! HTTP routes for Admin sneakernet sync export/import (PGM-406).

use std::sync::Arc;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Multipart, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;

use pergamon_core::error::PergamonError;
use pergamon_core::library::sync::{
    ExportOptions, MAX_DELTA_DECOMPRESSED_BYTES, default_source_node,
};
use pergamon_core::library::utc_now_iso8601;

use crate::routes::{AppState, theme_from_headers};
use crate::theme::Theme;

/// Maximum accepted `.perg-delta` upload payload size (64 MiB).
const MAX_SYNC_IMPORT_BYTES: usize = MAX_DELTA_DECOMPRESSED_BYTES;

/// Extra multipart framing headroom above [`MAX_SYNC_IMPORT_BYTES`] (1 MiB).
const MULTIPART_OVERHEAD_BYTES: usize = 1024 * 1024;

#[derive(Debug, Default, Deserialize)]
struct SyncExportQuery {
    since: Option<String>,
    no_uploads: Option<String>,
}

/// Returns the sub-router for Admin sneakernet `.perg-delta` export and import.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/sync/export", get(sync_export_handler))
        .route(
            "/admin/sync/import",
            post(sync_import_handler).layer(DefaultBodyLimit::max(
                MAX_SYNC_IMPORT_BYTES + MULTIPART_OVERHEAD_BYTES,
            )),
        )
}

async fn sync_export_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<SyncExportQuery>,
) -> Response {
    let include_uploads = !matches!(
        query.no_uploads.as_deref().map(str::trim),
        Some("1" | "true" | "yes")
    );
    let opts = ExportOptions {
        since: query.since.filter(|s| !s.trim().is_empty()),
        include_uploads,
        source_node: default_source_node(),
    };

    let library = Arc::clone(&state.library);
    let uploads_dir = state.config.storage.data_dir.join("uploads");

    let export_res =
        tokio::task::spawn_blocking(move || library.export_delta_bytes(&uploads_dir, &opts)).await;

    match export_res {
        Ok(Ok((bytes, report))) => {
            let today = utc_now_iso8601();
            let date_part = today.get(..10).unwrap_or("bundle");
            let disposition =
                format!("attachment; filename=\"pergamon-sync-{date_part}.perg-delta\"");
            let content_len = bytes.len().to_string();

            let mut response = (StatusCode::OK, bytes).into_response();
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            if let Ok(disp) = HeaderValue::from_str(&disposition) {
                headers.insert(header::CONTENT_DISPOSITION, disp);
            }
            if let Ok(len) = HeaderValue::from_str(&content_len) {
                headers.insert(header::CONTENT_LENGTH, len);
            }
            if let Ok(digest) = HeaderValue::from_str(&report.blake3_hex) {
                headers.insert("x-pergamon-blake3", digest);
            }
            headers.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Ok(Err(err)) => {
            tracing::error!(error = %err, "failed to export .perg-delta bundle");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to export .perg-delta bundle.",
            )
                .into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "sync export task panicked");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to export .perg-delta bundle.",
            )
                .into_response()
        }
    }
}

async fn sync_import_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    let theme = theme_from_headers(&headers);
    let mut bundle_bytes = Vec::new();
    let mut saw_file_field = false;

    loop {
        let next_field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(err) => {
                let status = err.status();
                let msg = if status == StatusCode::PAYLOAD_TOO_LARGE {
                    format!(
                        "Sync bundle exceeds the maximum allowed size of {} MiB.",
                        MAX_SYNC_IMPORT_BYTES / (1024 * 1024)
                    )
                } else {
                    "Could not read multipart .perg-delta upload form. Please try again.".to_owned()
                };
                return render_sync_notice(theme, status, "Sync Import Failed", &msg);
            }
        };

        let field_name = next_field.name().unwrap_or("");
        if field_name != "file" && field_name != "bundle" {
            continue;
        }
        if saw_file_field {
            return render_sync_notice(
                theme,
                StatusCode::BAD_REQUEST,
                "Sync Import Failed",
                "Only one .perg-delta bundle may be imported per request.",
            );
        }
        saw_file_field = true;

        let mut field = next_field;
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    if bundle_bytes.len().saturating_add(chunk.len()) > MAX_SYNC_IMPORT_BYTES {
                        return render_sync_notice(
                            theme,
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "Sync Import Failed",
                            &format!(
                                "Sync bundle exceeds the maximum allowed size of {} MiB.",
                                MAX_SYNC_IMPORT_BYTES / (1024 * 1024)
                            ),
                        );
                    }
                    bundle_bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(err) => {
                    let status = err.status();
                    let msg = if status == StatusCode::PAYLOAD_TOO_LARGE {
                        format!(
                            "Sync bundle exceeds the maximum allowed size of {} MiB.",
                            MAX_SYNC_IMPORT_BYTES / (1024 * 1024)
                        )
                    } else {
                        "Failed while reading uploaded .perg-delta bytes.".to_owned()
                    };
                    return render_sync_notice(theme, status, "Sync Import Failed", &msg);
                }
            }
        }
    }

    if !saw_file_field || bundle_bytes.is_empty() {
        return render_sync_notice(
            theme,
            StatusCode::BAD_REQUEST,
            "Sync Import Failed",
            "Please choose a non-empty .perg-delta bundle file to import.",
        );
    }

    let library = Arc::clone(&state.library);
    let uploads_dir = state.config.storage.data_dir.join("uploads");

    let import_res = tokio::task::spawn_blocking(move || {
        library.import_delta_bytes(&uploads_dir, &bundle_bytes)
    })
    .await;

    match import_res {
        Ok(Ok(report)) => {
            let summary = format!(
                "Imported bundle {}: +{} articles, ~{} updated, {} conflicts, +{} revisions, +{} annotations, +{} uploads",
                report.bundle_id,
                report.articles_added,
                report.articles_updated,
                report.conflicts_created,
                report.revisions_added,
                report.annotations_added,
                report.uploads_added,
            );
            let encoded = url_encode_query_value(&summary);
            Redirect::to(&format!("/admin?sync_msg={encoded}")).into_response()
        }
        Ok(Err(
            err @ (PergamonError::InvalidPack(_)
            | PergamonError::IntegrityMismatch { .. }
            | PergamonError::Compression(_)
            | PergamonError::UnsupportedVersion(_)),
        )) => render_sync_notice(
            theme,
            StatusCode::BAD_REQUEST,
            "Bundle Verification Failed",
            &format!("Import rejected before modifying library.db: {err}"),
        ),
        Ok(Err(err)) => {
            tracing::error!(error = %err, "failed to import .perg-delta bundle");
            render_sync_notice(
                theme,
                StatusCode::INTERNAL_SERVER_ERROR,
                "Sync Import Error",
                "Failed to import .perg-delta bundle due to an internal error.",
            )
        }
        Err(err) => {
            tracing::error!(error = %err, "sync import task panicked");
            render_sync_notice(
                theme,
                StatusCode::INTERNAL_SERVER_ERROR,
                "Sync Import Error",
                "Failed to import .perg-delta bundle due to an internal error.",
            )
        }
    }
}

fn render_sync_notice(theme: Theme, status: StatusCode, heading: &str, message: &str) -> Response {
    let theme_class = theme.css_class();
    let esc_heading = escape_html(heading);
    let esc_message = escape_html(message);
    let html = format!(
        "<!doctype html>\n\
         <html lang=\"en\">\n\
         <head>\n\
           <meta charset=\"utf-8\">\n\
           <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
           <title>{esc_heading} · Pergamon</title>\n\
           <link rel=\"stylesheet\" href=\"/static/archival.css\">\n\
         </head>\n\
         <body class=\"{theme_class}\">\n\
           <main class=\"wrap\" style=\"padding-top: 2rem;\">\n\
             <div class=\"card\">\n\
               <div class=\"section-label\">Sneakernet Sync</div>\n\
               <h1 class=\"page-title\" style=\"margin-bottom: 0.75rem;\">{esc_heading}</h1>\n\
               <div class=\"form-alert\" role=\"alert\">{esc_message}</div>\n\
               <p style=\"margin-top: 1rem;\"><a class=\"btn btn-primary\" href=\"/admin\">&larr; Back to Admin</a></p>\n\
             </div>\n\
           </main>\n\
         </body>\n\
         </html>"
    );
    (status, Html(html)).into_response()
}

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn url_encode_query_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use pergamon_core::config::Config;
    use pergamon_core::library::LibraryDb;
    use pergamon_core::library::sync::PERG_DELTA_MAGIC;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use crate::registry::PackRegistry;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(name: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pergamon_sync_routes_{name}_{}_{seq}",
                std::process::id()
            ));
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

    async fn spawn_sync_instance(dir: &TempDirGuard) -> (std::net::SocketAddr, Arc<LibraryDb>) {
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
            library: Arc::clone(&library),
        });

        let app = crate::routes::build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tcp");
        let addr = listener.local_addr().expect("local addr");

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        (addr, library)
    }

    async fn send_raw_http(addr: std::net::SocketAddr, request: &[u8]) -> HttpResponse {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream.write_all(request).await.expect("write request");

        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read response");

        let split_pos = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header separator");
        let head = std::str::from_utf8(&buf[..split_pos]).expect("utf-8 headers");
        let body = buf[split_pos + 4..].to_vec();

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

    fn build_get(path: &str) -> Vec<u8> {
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").into_bytes()
    }

    fn build_multipart_import(filename: &str, bundle_bytes: &[u8]) -> Vec<u8> {
        let boundary = "----PergamonSyncTestBoundary9941";
        let mut body = Vec::new();
        body.extend_from_slice(
            format!(
                "--{boundary}\r\n\
                 Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
                 Content-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(bundle_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let mut req = format!(
            "POST /admin/sync/import HTTP/1.1\r\n\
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

    #[tokio::test]
    async fn export_from_instance_a_and_multipart_import_into_instance_b() {
        let dir_a = TempDirGuard::new("instance_a");
        let dir_b = TempDirGuard::new("instance_b");

        let (addr_a, lib_a) = spawn_sync_instance(&dir_a).await;
        let (addr_b, lib_b) = spawn_sync_instance(&dir_b).await;

        lib_a
            .create_wiki_article(
                "Gravity Drip Irrigation",
                Some("gravity-drip-irrigation"),
                "# Gravity Drip Irrigation\n\nElevate the barrel 1 meter above garden beds.",
                "Elena",
                &["agriculture".to_owned(), "water".to_owned()],
                "Initial field guide",
            )
            .expect("create wiki article on instance A");

        // 1. Export .perg-delta bundle over HTTP from instance A.
        let export_resp = send_raw_http(addr_a, &build_get("/admin/sync/export")).await;
        assert_eq!(export_resp.status, 200);
        assert_eq!(
            export_resp.header("content-type"),
            Some("application/octet-stream")
        );
        let disp = export_resp
            .header("content-disposition")
            .expect("content-disposition header");
        assert!(disp.starts_with("attachment; filename=\"pergamon-sync-"));
        assert!(disp.ends_with(".perg-delta\""));
        assert!(export_resp.body.starts_with(PERG_DELTA_MAGIC));

        // 2. POST multipart .perg-delta bundle into instance B.
        let import_req = build_multipart_import("transfer.perg-delta", &export_resp.body);
        let import_resp = send_raw_http(addr_b, &import_req).await;
        assert_eq!(import_resp.status, 303);
        let location = import_resp
            .header("location")
            .expect("redirect Location header")
            .to_owned();
        assert!(
            location.starts_with("/admin?sync_msg="),
            "unexpected redirect location: {location}"
        );

        // Follow redirect to /admin?sync_msg=... and verify status banner renders cleanly.
        let admin_resp = send_raw_http(addr_b, &build_get(&location)).await;
        assert_eq!(admin_resp.status, 200);
        assert!(admin_resp.body_str().contains("Imported bundle"));
        assert!(admin_resp.body_str().contains("+1 articles"));

        // Verify XSS payload in sync_msg query param is HTML-escaped.
        let xss_resp = send_raw_http(
            addr_b,
            &build_get("/admin?sync_msg=%3Cscript%3Ealert(1)%3C%2Fscript%3E"),
        )
        .await;
        assert_eq!(xss_resp.status, 200);
        assert!(!xss_resp.body_str().contains("<script>"));
        assert!(
            xss_resp.body_str().contains("&#60;script&#62;")
                || xss_resp.body_str().contains("&lt;script&gt;")
        );

        // 3. Verify merged wiki article exists and is searchable on instance B.
        let merged = lib_b
            .get_wiki_article("gravity-drip-irrigation")
            .expect("query wiki article on instance B")
            .expect("wiki article should be merged into instance B");
        assert_eq!(merged.article.title, "Gravity Drip Irrigation");
        assert!(
            merged
                .revision
                .body_md
                .contains("Elevate the barrel 1 meter above garden beds.")
        );
        assert!(!merged.article.has_conflict);

        // 4. Tampered upload is rejected with 400 Bad Request without corrupting instance B.
        let mut tampered = export_resp.body.clone();
        tampered[18] ^= 0xAA;
        let bad_req = build_multipart_import("corrupt.perg-delta", &tampered);
        let bad_resp = send_raw_http(addr_b, &bad_req).await;
        assert_eq!(bad_resp.status, 400);
        assert!(bad_resp.body_str().contains("Bundle Verification Failed"));
    }
}

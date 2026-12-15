//! HTTP routes for streaming Pi-side single-file uploads, private upload visibility,
//! and HTTP 206 Range streaming (PGM-405 / PGM-707).

use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use askama::Template;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Extension, Multipart, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use tokio::io::AsyncWriteExt as _;

use pergamon_core::error::PergamonError;
use pergamon_core::library::fill_os_random;
use pergamon_core::library::uploads::{MAX_UPLOAD_BYTES, UploadRecord, is_valid_blake3_hex};
use pergamon_core::taxonomy::CIVILIZATION_PILLARS;

use crate::media_routes;
use crate::profiles_routes;
use crate::routes::{AppState, theme_from_headers};
use crate::security::{HeavyIoGate, SANDBOX_ASSET_CSP, SecurityState};
use crate::theme::Theme;

/// Extra multipart framing overhead allowed above `MAX_UPLOAD_BYTES` (1 MiB).
const MULTIPART_OVERHEAD_BYTES: usize = 1024 * 1024;

/// Maximum bytes accepted for non-file multipart text fields (`title`, `taxonomy`, `visibility`).
const MAX_TEXT_FIELD_BYTES: usize = 4 * 1024;

/// Maximum number of local uploads listed on `GET /upload`.
const UPLOAD_LIST_LIMIT: usize = 100;

/// Per-chunk / per-field network read timeout while staging multipart uploads (Slowloris defense).
const MULTIPART_CHUNK_TIMEOUT: Duration = Duration::from_secs(30);

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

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
        .route("/uploads/{upload_id}/delete", post(upload_delete_handler))
}

#[derive(Template)]
#[template(path = "upload.html")]
struct UploadPageTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    is_signed_in: bool,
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
    is_public: bool,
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
            is_public: rec.is_public,
            taxonomy: rec.taxonomy,
        }
    }
}

#[derive(Template)]
#[template(path = "upload_view.html")]
struct UploadViewTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    can_delete: bool,
    upload: UploadRecord,
    size_human: String,
    is_image: bool,
    is_video: bool,
    has_body_html: bool,
}

fn random_hex_16() -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut raw = [0u8; 16];
    fill_os_random(&mut raw);
    let mut out = String::with_capacity(32);
    for b in raw {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

async fn upload_page_handler(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    render_upload_page(&state, &headers, StatusCode::OK, None).await
}

async fn upload_post_handler(
    State(state): State<Arc<AppState>>,
    gate: Option<Extension<HeavyIoGate>>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    let uploads_dir = state.config.storage.data_dir.join("uploads");
    if let Err(err) = tokio::fs::create_dir_all(&uploads_dir).await {
        tracing::error!(error = %err, "failed to create uploads_dir");
        return render_upload_page(
            &state,
            &headers,
            StatusCode::INTERNAL_SERVER_ERROR,
            Some("Failed to prepare upload storage directory.".to_owned()),
        )
        .await;
    }

    let staged_path = uploads_dir.join(format!(".upload-{}.tmp", random_hex_16()));
    let staged_guard = TempFileGuard(staged_path.clone());

    let mut title: Option<String> = None;
    let mut taxonomy: Vec<String> = Vec::new();
    let mut requested_private = false;
    let mut filename: Option<String> = None;
    let mut written_bytes: usize = 0;
    let mut saw_file_field = false;

    loop {
        let next_field =
            match tokio::time::timeout(MULTIPART_CHUNK_TIMEOUT, multipart.next_field()).await {
                Ok(Ok(Some(field))) => field,
                Ok(Ok(None)) => break,
                Ok(Err(err)) => {
                    let status = err.status();
                    let msg = if status == StatusCode::PAYLOAD_TOO_LARGE {
                        format!(
                            "Uploaded file exceeds the maximum allowed size of {} MiB.",
                            MAX_UPLOAD_BYTES / (1024 * 1024)
                        )
                    } else {
                        "Could not read multipart upload form. Please try again.".to_owned()
                    };
                    return render_upload_page(&state, &headers, status, Some(msg)).await;
                }
                Err(_) => {
                    return render_upload_page(
                        &state,
                        &headers,
                        StatusCode::REQUEST_TIMEOUT,
                        Some("Upload timed out while waiting for form data.".to_owned()),
                    )
                    .await;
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
                    return render_upload_page(&state, &headers, status, Some(msg)).await;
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
                    return render_upload_page(&state, &headers, status, Some(msg)).await;
                }
            },
            "visibility" | "is_public" => {
                match read_bounded_text_field(next_field, MAX_TEXT_FIELD_BYTES).await {
                    Ok(val) => {
                        let lower = val.trim().to_ascii_lowercase();
                        if matches!(lower.as_str(), "private" | "0" | "false" | "no") {
                            requested_private = true;
                        } else if matches!(lower.as_str(), "public" | "1" | "true" | "yes") {
                            requested_private = false;
                        }
                    }
                    Err((status, msg)) => {
                        return render_upload_page(&state, &headers, status, Some(msg)).await;
                    }
                }
            }
            "file" => {
                if saw_file_field {
                    return render_upload_page(
                        &state,
                        &headers,
                        StatusCode::BAD_REQUEST,
                        Some("Only one file may be uploaded per request.".to_owned()),
                    )
                    .await;
                }
                saw_file_field = true;
                filename = next_field.file_name().map(str::to_owned);

                let mut tmp_file = match tokio::fs::File::create(&staged_path).await {
                    Ok(f) => f,
                    Err(err) => {
                        tracing::error!(error = %err, path = %staged_path.display(), "failed to create staged upload file");
                        return render_upload_page(
                            &state,
                            &headers,
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Some("Failed to stage uploaded file to disk.".to_owned()),
                        )
                        .await;
                    }
                };

                let mut field = next_field;
                loop {
                    match tokio::time::timeout(MULTIPART_CHUNK_TIMEOUT, field.chunk()).await {
                        Ok(Ok(Some(chunk))) => {
                            if written_bytes.saturating_add(chunk.len()) > MAX_UPLOAD_BYTES {
                                return render_upload_page(
                                    &state,
                                    &headers,
                                    StatusCode::PAYLOAD_TOO_LARGE,
                                    Some(format!(
                                        "Uploaded file exceeds the maximum allowed size of {} MiB.",
                                        MAX_UPLOAD_BYTES / (1024 * 1024)
                                    )),
                                )
                                .await;
                            }
                            if let Err(err) = tmp_file.write_all(&chunk).await {
                                tracing::error!(error = %err, "failed writing upload chunk to staging file");
                                return render_upload_page(
                                    &state,
                                    &headers,
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    Some("Failed to write uploaded file bytes to disk.".to_owned()),
                                )
                                .await;
                            }
                            written_bytes = written_bytes.saturating_add(chunk.len());
                        }
                        Ok(Ok(None)) => break,
                        Ok(Err(err)) => {
                            let status = err.status();
                            let msg = if status == StatusCode::PAYLOAD_TOO_LARGE {
                                format!(
                                    "Uploaded file exceeds the maximum allowed size of {} MiB.",
                                    MAX_UPLOAD_BYTES / (1024 * 1024)
                                )
                            } else {
                                "Failed while reading uploaded file bytes.".to_owned()
                            };
                            return render_upload_page(&state, &headers, status, Some(msg)).await;
                        }
                        Err(_) => {
                            return render_upload_page(
                                &state,
                                &headers,
                                StatusCode::REQUEST_TIMEOUT,
                                Some("Upload timed out while waiting for file data.".to_owned()),
                            )
                            .await;
                        }
                    }
                }

                if let Err(err) = tmp_file.flush().await {
                    tracing::error!(error = %err, "failed flushing staged upload file");
                    return render_upload_page(
                        &state,
                        &headers,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Some("Failed to flush uploaded file to disk.".to_owned()),
                    )
                    .await;
                }
            }
            _ => {}
        }
    }

    if !saw_file_field || written_bytes == 0 {
        return render_upload_page(
            &state,
            &headers,
            StatusCode::BAD_REQUEST,
            Some("Please choose a non-empty file to upload.".to_owned()),
        )
        .await;
    }

    let final_filename = filename
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "upload.bin".to_owned());

    // Acquire HeavyIoGate only after the network stream is fully staged on disk.
    let _permit = match gate {
        Some(Extension(g)) => g.acquire().await,
        None => None,
    };

    let state_bg = Arc::clone(&state);
    let headers_bg = headers.clone();

    let store_res = tokio::task::spawn_blocking(move || {
        let _guard = staged_guard;
        let current = profiles_routes::current_profile(&state_bg, &headers_bg);
        let (uploaded_by, owner_profile_id, is_public) = match current {
            Some(profile) => (
                profile.display_name,
                Some(profile.profile_id),
                !requested_private,
            ),
            None => ("anonymous".to_owned(), None, true),
        };
        state_bg.library.store_upload_from_path(
            &uploads_dir,
            &_guard.0,
            &final_filename,
            title.as_deref(),
            &taxonomy,
            is_public,
            &uploaded_by,
            owner_profile_id.as_deref(),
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
            .await
        }
        Ok(Err(err)) => {
            tracing::error!(error = %err, "failed to store local upload");
            render_upload_page(
                &state,
                &headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("Failed to store uploaded file due to an internal error.".to_owned()),
            )
            .await
        }
        Err(err) => {
            tracing::error!(error = %err, "upload storage task panicked");
            render_upload_page(
                &state,
                &headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("Failed to store uploaded file due to an internal error.".to_owned()),
            )
            .await
        }
    }
}

async fn upload_view_handler(
    State(state): State<Arc<AppState>>,
    security: Option<Extension<Arc<SecurityState>>>,
    headers: HeaderMap,
    Path(upload_id): Path<String>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let is_admin = security.as_ref().is_some_and(|Extension(sec)| {
        sec.has_admin_token() && sec.is_admin_authenticated(&headers)
    });

    let state_bg = Arc::clone(&state);
    let headers_bg = headers.clone();
    let uid_bg = upload_id.clone();
    let fetch_res = tokio::task::spawn_blocking(move || {
        let current = profiles_routes::current_profile(&state_bg, &headers_bg);
        let viewer_id = current.as_ref().map(|p| p.profile_id.as_str());
        let record = state_bg.library.get_upload_visible(&uid_bg, viewer_id)?;
        Ok::<_, PergamonError>((current, record))
    })
    .await;

    let (current, upload) = match fetch_res {
        Ok(Ok((current, Some(rec)))) => (current, rec),
        Ok(Ok((_, None))) => return (StatusCode::NOT_FOUND, "Upload not found").into_response(),
        Ok(Err(err)) => {
            tracing::error!(error = %err, upload_id = %upload_id, "failed to fetch upload");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking upload_view task failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
        }
    };

    let is_owner = current
        .as_ref()
        .is_some_and(|p| upload.owner_profile_id.as_deref() == Some(p.profile_id.as_str()));
    let can_delete = is_owner || is_admin;
    let active_profile = current.map(|p| p.display_name);
    let size_human = format_bytes_human(upload.size_bytes);
    let is_image = upload.mime_type.starts_with("image/");
    let is_video = upload.mime_type.starts_with("video/");
    let has_body_html = !upload.body_html.trim().is_empty();

    let tmpl = UploadViewTemplate {
        theme,
        active_profile,
        keeper_available,
        can_delete,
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
    headers: HeaderMap,
    Path(upload_id): Path<String>,
) -> Response {
    let state_bg = Arc::clone(&state);
    let headers_bg = headers.clone();
    let uid_bg = upload_id.clone();

    let record_res = tokio::task::spawn_blocking(move || {
        let current = profiles_routes::current_profile(&state_bg, &headers_bg);
        let viewer_id = current.as_ref().map(|p| p.profile_id.as_str());
        state_bg.library.get_upload_visible(&uid_bg, viewer_id)
    })
    .await;

    let record = match record_res {
        Ok(Ok(Some(rec))) => rec,
        Ok(Ok(None)) => return (StatusCode::NOT_FOUND, "Upload not found").into_response(),
        Ok(Err(err)) => {
            tracing::error!(error = %err, upload_id = %upload_id, "failed to fetch upload for raw serve");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking upload_raw task failed");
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

    match tokio::fs::metadata(&blob_path).await {
        Ok(meta) if meta.is_file() => {
            if meta.len() > MAX_UPLOAD_BYTES as u64 {
                tracing::error!(
                    path = %blob_path.display(),
                    file_len = meta.len(),
                    "stored upload blob exceeds MAX_UPLOAD_BYTES"
                );
                return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
                    .into_response();
            }
        }
        Ok(_) => return (StatusCode::NOT_FOUND, "Upload file not found").into_response(),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return (StatusCode::NOT_FOUND, "Upload file not found").into_response();
        }
        Err(err) => {
            tracing::error!(error = %err, path = %blob_path.display(), "failed to stat upload blob");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
        }
    }

    let range_header = headers
        .get(header::RANGE)
        .map(|val| val.to_str().unwrap_or(""));
    let content_type_str = safe_content_type_str(&record.mime_type);

    let mut response =
        media_routes::stream_file_range(&blob_path, content_type_str, range_header).await;

    if response.status() == StatusCode::OK || response.status() == StatusCode::PARTIAL_CONTENT {
        let safe_name = sanitize_disposition_filename(&record.filename);
        let force_attachment = requires_attachment_disposition(&record.mime_type);
        let disposition = if force_attachment {
            format!("attachment; filename=\"{safe_name}\"")
        } else {
            format!("inline; filename=\"{safe_name}\"")
        };

        let resp_headers = response.headers_mut();
        resp_headers.insert(header::CONTENT_TYPE, safe_content_type(&record.mime_type));
        if let Ok(disp_val) = HeaderValue::from_str(&disposition) {
            resp_headers.insert(header::CONTENT_DISPOSITION, disp_val);
        }
        resp_headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        resp_headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=3600"),
        );
        if force_attachment {
            resp_headers.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(SANDBOX_ASSET_CSP),
            );
        }
    }

    response
}

async fn upload_delete_handler(
    State(state): State<Arc<AppState>>,
    security: Option<Extension<Arc<SecurityState>>>,
    headers: HeaderMap,
    Path(upload_id): Path<String>,
) -> Response {
    let is_admin = security.as_ref().is_some_and(|Extension(sec)| {
        sec.has_admin_token() && sec.is_admin_authenticated(&headers)
    });

    let state_bg = Arc::clone(&state);
    let headers_bg = headers.clone();
    let uid_bg = upload_id.clone();

    let res = tokio::task::spawn_blocking(move || {
        let current = profiles_routes::current_profile(&state_bg, &headers_bg);
        let viewer_id = current.as_ref().map(|p| p.profile_id.as_str());
        let uploads_dir = state_bg.config.storage.data_dir.join("uploads");

        if is_admin {
            return state_bg
                .library
                .delete_upload(&uploads_dir, &uid_bg)
                .map(|deleted| {
                    if deleted {
                        StatusCode::SEE_OTHER
                    } else {
                        StatusCode::NOT_FOUND
                    }
                });
        }

        let Some(record) = state_bg.library.get_upload_visible(&uid_bg, viewer_id)? else {
            return Ok(StatusCode::NOT_FOUND);
        };
        let is_owner = viewer_id.is_some() && record.owner_profile_id.as_deref() == viewer_id;
        if !is_owner {
            return Ok(StatusCode::FORBIDDEN);
        }

        let deleted = state_bg.library.delete_upload(&uploads_dir, &uid_bg)?;
        Ok::<_, PergamonError>(if deleted {
            StatusCode::SEE_OTHER
        } else {
            StatusCode::NOT_FOUND
        })
    })
    .await;

    match res {
        Ok(Ok(StatusCode::SEE_OTHER)) => Redirect::to("/upload").into_response(),
        Ok(Ok(StatusCode::FORBIDDEN)) => (
            StatusCode::FORBIDDEN,
            "Only the upload owner or an administrator can delete this upload.",
        )
            .into_response(),
        Ok(Ok(_)) => (StatusCode::NOT_FOUND, "Upload not found").into_response(),
        Ok(Err(err)) => {
            tracing::error!(error = %err, upload_id = %upload_id, "failed to delete upload");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "blocking upload_delete task failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
        }
    }
}

async fn render_upload_page(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    status: StatusCode,
    error: Option<String>,
) -> Response {
    let theme = theme_from_headers(headers);
    let keeper_available = state.keeper.is_available().await;
    let state_bg = Arc::clone(state);
    let headers_bg = headers.clone();

    let loaded = tokio::task::spawn_blocking(move || {
        let current = profiles_routes::current_profile(&state_bg, &headers_bg);
        let viewer_id = current.as_ref().map(|p| p.profile_id.as_str());
        let uploads = match state_bg
            .library
            .list_uploads_visible(viewer_id, UPLOAD_LIST_LIMIT)
        {
            Ok(list) => list.into_iter().map(UploadListItemView::from).collect(),
            Err(err) => {
                tracing::error!(error = %err, "failed to list visible local uploads");
                Vec::new()
            }
        };
        (current, uploads)
    })
    .await;

    let (current, uploads) = match loaded {
        Ok(pair) => pair,
        Err(err) => {
            tracing::error!(error = %err, "blocking upload page task failed");
            (None, Vec::new())
        }
    };

    let is_signed_in = current.is_some();
    let active_profile = current.map(|p| p.display_name);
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
        keeper_available,
        is_signed_in,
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
        match tokio::time::timeout(MULTIPART_CHUNK_TIMEOUT, field.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "Form text field exceeds maximum allowed length.".to_owned(),
                    ));
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(Ok(None)) => break,
            Ok(Err(err)) => {
                return Err((
                    err.status(),
                    "Could not read form field from multipart upload.".to_owned(),
                ));
            }
            Err(_) => {
                return Err((
                    StatusCode::REQUEST_TIMEOUT,
                    "Upload timed out while waiting for form field data.".to_owned(),
                ));
            }
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn requires_attachment_disposition(mime_type: &str) -> bool {
    !matches!(
        mime_type,
        "text/markdown"
            | "text/plain"
            | "application/pdf"
            | "image/png"
            | "image/jpeg"
            | "image/webp"
            | "image/gif"
            | "video/mp4"
            | "video/webm"
            | "audio/mpeg"
            | "audio/ogg"
    )
}

fn safe_content_type_str(mime_type: &str) -> &'static str {
    match mime_type {
        "text/markdown" => "text/markdown; charset=utf-8",
        "text/html" => "text/html; charset=utf-8",
        "text/plain" => "text/plain; charset=utf-8",
        "application/pdf" => "application/pdf",
        "application/epub+zip" => "application/epub+zip",
        "application/zip" => "application/zip",
        "image/png" => "image/png",
        "image/jpeg" => "image/jpeg",
        "image/webp" => "image/webp",
        "image/gif" => "image/gif",
        "image/svg+xml" => "image/svg+xml; charset=utf-8",
        "video/mp4" => "video/mp4",
        "video/webm" => "video/webm",
        "audio/mpeg" => "audio/mpeg",
        "audio/ogg" => "audio/ogg",
        _ => "application/octet-stream",
    }
}

fn safe_content_type(mime_type: &str) -> HeaderValue {
    HeaderValue::from_static(safe_content_type_str(mime_type))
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

    use crate::profiles_routes::SESSION_COOKIE_NAME;
    use crate::registry::PackRegistry;
    use crate::security::fetch_test_csrf;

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

    async fn spawn_upload_server(dir: &TempDirGuard) -> (std::net::SocketAddr, Arc<AppState>) {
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

        let app = crate::routes::build_router(Arc::clone(&state));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tcp");
        let addr = listener.local_addr().expect("local addr");

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        (addr, state)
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

    #[allow(clippy::too_many_arguments)]
    fn build_multipart_post(
        path: &str,
        title: &str,
        taxonomy: &str,
        visibility: Option<&str>,
        filename: &str,
        content_type: &str,
        file_bytes: &[u8],
        cookie: &str,
        csrf_token: &str,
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
                 {taxonomy}\r\n"
            )
            .as_bytes(),
        );
        if let Some(vis) = visibility {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\n\
                     Content-Disposition: form-data; name=\"visibility\"\r\n\r\n\
                     {vis}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend_from_slice(
            format!(
                "--{boundary}\r\n\
                 Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
                 Content-Type: {content_type}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(file_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let mut req = format!(
            "POST {path}?_csrf={csrf_token} HTTP/1.1\r\n\
             Host: localhost\r\n\
             Cookie: {cookie}\r\n\
             Content-Type: multipart/form-data; boundary={boundary}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        req.extend_from_slice(&body);
        req
    }

    fn build_get(path: &str, cookie: Option<&str>, range: Option<&str>) -> Vec<u8> {
        let mut req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n");
        if let Some(c) = cookie {
            req.push_str(&format!("Cookie: {c}\r\n"));
        }
        if let Some(r) = range {
            req.push_str(&format!("Range: {r}\r\n"));
        }
        req.push_str("Connection: close\r\n\r\n");
        req.into_bytes()
    }

    #[tokio::test]
    async fn multipart_upload_view_raw_download_range_206_and_xss_headers() {
        let dir = TempDirGuard::new("lifecycle");
        let (addr, _state) = spawn_upload_server(&dir).await;
        let (csrf_cookie, csrf_token) = fetch_test_csrf(addr).await;

        // 1. GET /upload displays multipart upload form.
        let form_page = send_raw_http(addr, &build_get("/upload", None, None)).await;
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
            None,
            "solar_still.md",
            "text/markdown",
            md_bytes,
            &csrf_cookie,
            &csrf_token,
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
        let view_resp = send_raw_http(addr, &build_get(&location, None, None)).await;
        assert_eq!(view_resp.status, 200);
        let view_html = view_resp.body_str();
        let expected_hash = blake3::hash(md_bytes).to_hex().to_string();
        assert!(view_html.contains("Solar Still Notes"));
        assert!(view_html.contains(&expected_hash));
        assert!(view_html.contains("<h1>Solar Still</h1>"));
        assert!(!view_html.contains("<script>"));
        assert!(view_html.contains(&format!("{location}/raw")));

        // 4. Download raw Markdown at /uploads/{id}/raw + HTTP 206 Range streaming!
        let raw_resp =
            send_raw_http(addr, &build_get(&format!("{location}/raw"), None, None)).await;
        assert_eq!(raw_resp.status, 200);
        assert_eq!(raw_resp.body, md_bytes);
        assert_eq!(
            raw_resp.header("content-type"),
            Some("text/markdown; charset=utf-8")
        );
        assert_eq!(raw_resp.header("accept-ranges"), Some("bytes"));
        assert_eq!(raw_resp.header("x-content-type-options"), Some("nosniff"));

        let range_resp = send_raw_http(
            addr,
            &build_get(&format!("{location}/raw"), None, Some("bytes=0-12")),
        )
        .await;
        assert_eq!(range_resp.status, 206);
        assert_eq!(range_resp.body, &md_bytes[..13]);
        assert_eq!(
            range_resp.header("content-range"),
            Some(format!("bytes 0-12/{}", md_bytes.len()).as_str())
        );

        // 5. Upload an HTML file -> raw download MUST force Content-Disposition: attachment.
        let html_bytes = b"<html><body><script>alert('xss')</script><p>Safe text</p></body></html>";
        let html_req = build_multipart_post(
            "/upload",
            "HTML Sheet",
            "local",
            None,
            "sheet.html",
            "text/html",
            html_bytes,
            &csrf_cookie,
            &csrf_token,
        );
        let html_post = send_raw_http(addr, &html_req).await;
        assert_eq!(html_post.status, 303);
        let html_loc = html_post
            .header("location")
            .expect("html location")
            .to_owned();

        let html_view = send_raw_http(addr, &build_get(&html_loc, None, None)).await;
        assert_eq!(html_view.status, 200);
        assert!(html_view.body_str().contains("Safe text"));
        assert!(!html_view.body_str().contains("<script>"));

        let html_raw =
            send_raw_http(addr, &build_get(&format!("{html_loc}/raw"), None, None)).await;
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
            Some(SANDBOX_ASSET_CSP)
        );

        // 6. Upload an SVG file -> raw download MUST also force Content-Disposition: attachment + sandbox CSP.
        let svg_bytes =
            br#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert('svg')</script></svg>"#;
        let svg_req = build_multipart_post(
            "/upload",
            "Wiring Diagram",
            "energy",
            None,
            "diagram.svg",
            "image/svg+xml",
            svg_bytes,
            &csrf_cookie,
            &csrf_token,
        );
        let svg_post = send_raw_http(addr, &svg_req).await;
        assert_eq!(svg_post.status, 303);
        let svg_loc = svg_post
            .header("location")
            .expect("svg location")
            .to_owned();

        let svg_view = send_raw_http(addr, &build_get(&svg_loc, None, None)).await;
        assert_eq!(svg_view.status, 200);
        assert!(svg_view.body_str().contains("<img "));

        let svg_raw = send_raw_http(addr, &build_get(&format!("{svg_loc}/raw"), None, None)).await;
        assert_eq!(svg_raw.status, 200);
        assert_eq!(svg_raw.body, svg_bytes);
        assert_eq!(
            svg_raw.header("content-type"),
            Some("image/svg+xml; charset=utf-8")
        );
        assert_eq!(
            svg_raw.header("content-security-policy"),
            Some(SANDBOX_ASSET_CSP)
        );
        let svg_disp = svg_raw
            .header("content-disposition")
            .expect("svg content-disposition");
        assert!(
            svg_disp.starts_with("attachment;"),
            "SVG raw response must use attachment disposition, got: {svg_disp}"
        );

        // 7. Unknown upload ID returns 404 on both view and raw routes.
        assert_eq!(
            send_raw_http(addr, &build_get("/uploads/does-not-exist", None, None))
                .await
                .status,
            404
        );
        assert_eq!(
            send_raw_http(addr, &build_get("/uploads/does-not-exist/raw", None, None))
                .await
                .status,
            404
        );

        // 8. Empty file upload returns 400 Bad Request.
        let empty_req = build_multipart_post(
            "/upload",
            "Empty",
            "local",
            None,
            "empty.txt",
            "text/plain",
            b"",
            &csrf_cookie,
            &csrf_token,
        );
        assert_eq!(send_raw_http(addr, &empty_req).await.status, 400);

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
            "POST /upload?_csrf={csrf_token} HTTP/1.1\r\n\
             Host: localhost\r\n\
             Cookie: {csrf_cookie}\r\n\
             Content-Type: multipart/form-data; boundary={boundary}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n\
             {dup_body}",
            dup_body.len()
        );
        let dup_resp = send_raw_http(addr, dup_req.as_bytes()).await;
        assert_eq!(dup_resp.status, 400);
        assert!(dup_resp.body_str().contains("Only one file"));

        // 10. Upload >2 MiB (2.5 MiB) succeeds via streaming to temp file (zero 50 MiB Vec).
        let large_size = 2 * 1024 * 1024 + 512 * 1024;
        let large_bytes = vec![b'A'; large_size];
        let large_req = build_multipart_post(
            "/upload",
            "Large Field Log",
            "local",
            None,
            "large_log.txt",
            "text/plain",
            &large_bytes,
            &csrf_cookie,
            &csrf_token,
        );
        let large_post = send_raw_http(addr, &large_req).await;
        assert_eq!(large_post.status, 303);
        let large_loc = large_post
            .header("location")
            .expect("large upload location")
            .to_owned();

        let large_raw =
            send_raw_http(addr, &build_get(&format!("{large_loc}/raw"), None, None)).await;
        assert_eq!(large_raw.status, 200);
        assert_eq!(
            large_raw.header("content-length"),
            Some(large_size.to_string().as_str())
        );
        assert_eq!(large_raw.body.len(), large_size);
        assert_eq!(large_raw.body, large_bytes);
    }

    #[tokio::test]
    async fn private_upload_is_isolated_to_owner_and_protected_on_delete() {
        let dir = TempDirGuard::new("privacy");
        let (addr, state) = spawn_upload_server(&dir).await;
        let (csrf_cookie, csrf_token) = fetch_test_csrf(addr).await;

        let alice = state
            .library
            .create_profile("alice", "Alice", None)
            .expect("alice");
        let alice_tok = state
            .library
            .create_session(&alice.profile_id)
            .expect("alice session");
        let alice_cookie = format!("{csrf_cookie}; {SESSION_COOKIE_NAME}={alice_tok}");

        let bob = state
            .library
            .create_profile("bob", "Bob", None)
            .expect("bob");
        let bob_tok = state
            .library
            .create_session(&bob.profile_id)
            .expect("bob session");
        let bob_cookie = format!("{csrf_cookie}; {SESSION_COOKIE_NAME}={bob_tok}");

        // Alice uploads a private document.
        let req = build_multipart_post(
            "/upload",
            "Alice Private Diary",
            "local",
            Some("private"),
            "diary.txt",
            "text/plain",
            b"Confidential family radio frequencies.",
            &alice_cookie,
            &csrf_token,
        );
        let resp = send_raw_http(addr, &req).await;
        assert_eq!(resp.status, 303);
        let loc = resp.header("location").expect("loc").to_owned();

        // Alice sees it on /upload, /uploads/{id}, and /uploads/{id}/raw.
        let alice_list =
            send_raw_http(addr, &build_get("/upload", Some(&alice_cookie), None)).await;
        assert!(alice_list.body_str().contains("Alice Private Diary"));
        assert_eq!(
            send_raw_http(addr, &build_get(&loc, Some(&alice_cookie), None))
                .await
                .status,
            200
        );
        assert_eq!(
            send_raw_http(
                addr,
                &build_get(&format!("{loc}/raw"), Some(&alice_cookie), None)
            )
            .await
            .status,
            200
        );

        // Anonymous and Bob cannot see it on list, view, or raw.
        let anon_list = send_raw_http(addr, &build_get("/upload", None, None)).await;
        assert!(!anon_list.body_str().contains("Alice Private Diary"));
        assert_eq!(
            send_raw_http(addr, &build_get(&loc, None, None))
                .await
                .status,
            404
        );
        assert_eq!(
            send_raw_http(addr, &build_get(&format!("{loc}/raw"), None, None))
                .await
                .status,
            404
        );
        assert_eq!(
            send_raw_http(addr, &build_get(&loc, Some(&bob_cookie), None))
                .await
                .status,
            404
        );

        // Bob cannot delete Alice's upload (404 because not visible).
        let bob_del = format!(
            "POST {loc}/delete?_csrf={csrf_token} HTTP/1.1\r\n\
             Host: localhost\r\n\
             Cookie: {bob_cookie}\r\n\
             Content-Length: 0\r\n\
             Connection: close\r\n\r\n"
        );
        assert_eq!(send_raw_http(addr, bob_del.as_bytes()).await.status, 404);

        // Alice can delete her own upload.
        let alice_del = format!(
            "POST {loc}/delete?_csrf={csrf_token} HTTP/1.1\r\n\
             Host: localhost\r\n\
             Cookie: {alice_cookie}\r\n\
             Content-Length: 0\r\n\
             Connection: close\r\n\r\n"
        );
        assert_eq!(send_raw_http(addr, alice_del.as_bytes()).await.status, 303);
        assert_eq!(
            send_raw_http(addr, &build_get(&loc, Some(&alice_cookie), None))
                .await
                .status,
            404
        );
    }
}

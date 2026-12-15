//! HTTP 206 Partial Content Range streaming and transcript-synced video player (PGM-307).

use std::fmt::Write as _;
use std::io::{ErrorKind, SeekFrom};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use askama::Template;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use futures_core::Stream;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncSeekExt, ReadBuf};

use pergamon_core::error::PergamonError;
use pergamon_core::library::uploads::is_valid_blake3_hex;

use crate::profiles_routes;
use crate::routes::{AppState, theme_from_headers};
use crate::theme::Theme;

/// Streaming I/O chunk size (64 KiB) keeping per-request RAM constant regardless of media size.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Cache policy for immutable content-addressed companion media files (24 hours).
const MEDIA_CACHE_CONTROL: &str = "public, max-age=86400";

/// Result of parsing an HTTP `Range: bytes=...` header against a file of known length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RangeParseResult {
    /// A single valid, satisfiable inclusive byte range `[start, end]`.
    Satisfiable { start: u64, end: u64 },
    /// Syntactically valid multi-range request; caller falls back to full `200 OK`.
    MultiRangeFallback,
    /// Malformed or unsatisfiable range; caller returns `416 Range Not Satisfiable`.
    Unsatisfiable,
}

/// Returns the sub-router for companion media streaming and the transcript-synced video player.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/media/{pack_id}/{filename}", get(media_stream_handler))
        .route("/video/{pack_id}/{slug}", get(video_player_handler))
        .route("/static/video.js", get(video_js_handler))
}

async fn video_js_handler() -> Response {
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
        include_str!("../static/video.js"),
    )
        .into_response()
}

/// Streams a local file with full RFC 9110 `206 Partial Content` byte-range support in
/// constant-RAM 64 KiB chunks.
///
/// Designed as a reusable streaming primitive shared by video media routes and offline
/// PMTiles map range serving.
pub async fn stream_file_range(
    path: &Path,
    mime_type: &str,
    range_header: Option<&str>,
) -> Response {
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return (StatusCode::NOT_FOUND, "Media file not found").into_response();
        }
        Err(err) => {
            tracing::error!(error = %err, path = %path.display(), "failed to open media file");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
        }
    };

    let meta = match file.metadata().await {
        Ok(meta) => meta,
        Err(err) => {
            tracing::error!(error = %err, path = %path.display(), "failed to stat media file");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response();
        }
    };

    if !meta.is_file() {
        return (StatusCode::NOT_FOUND, "Media file not found").into_response();
    }

    let file_len = meta.len();
    let content_type = safe_mime_header(mime_type);

    match range_header {
        None => build_full_response(file, file_len, content_type),
        Some(raw_range) => match parse_byte_range(raw_range, file_len) {
            RangeParseResult::MultiRangeFallback => {
                build_full_response(file, file_len, content_type)
            }
            RangeParseResult::Unsatisfiable => build_range_not_satisfiable_response(file_len),
            RangeParseResult::Satisfiable { start, end } => {
                if let Err(err) = file.seek(SeekFrom::Start(start)).await {
                    tracing::error!(
                        error = %err,
                        path = %path.display(),
                        start,
                        "failed to seek media file for range response"
                    );
                    return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
                        .into_response();
                }

                let len = end - start + 1;
                let body = Body::from_stream(RangeFileStream::new(file, len));
                let mut response = (StatusCode::PARTIAL_CONTENT, body).into_response();
                let headers = response.headers_mut();
                headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                if let Ok(range_val) =
                    HeaderValue::from_str(&format!("bytes {start}-{end}/{file_len}"))
                {
                    headers.insert(header::CONTENT_RANGE, range_val);
                }
                if let Ok(len_val) = HeaderValue::from_str(&len.to_string()) {
                    headers.insert(header::CONTENT_LENGTH, len_val);
                }
                headers.insert(header::CONTENT_TYPE, content_type);
                headers.insert(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                );
                headers.insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static(MEDIA_CACHE_CONTROL),
                );
                response
            }
        },
    }
}

fn build_full_response(
    file: tokio::fs::File,
    file_len: u64,
    content_type: HeaderValue,
) -> Response {
    let body = Body::from_stream(RangeFileStream::new(file, file_len));
    let mut response = (StatusCode::OK, body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(len_val) = HeaderValue::from_str(&file_len.to_string()) {
        headers.insert(header::CONTENT_LENGTH, len_val);
    }
    headers.insert(header::CONTENT_TYPE, content_type);
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(MEDIA_CACHE_CONTROL),
    );
    response
}

fn build_range_not_satisfiable_response(file_len: u64) -> Response {
    let mut response = (StatusCode::RANGE_NOT_SATISFIABLE, Body::empty()).into_response();
    let headers = response.headers_mut();
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(val) = HeaderValue::from_str(&format!("bytes */{file_len}")) {
        headers.insert(header::CONTENT_RANGE, val);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// Parses an HTTP `Range` header value per RFC 9110 §14.1.2.
///
/// Supports:
/// - `bytes=start-end` (inclusive; `end` clamped to `file_len - 1`)
/// - `bytes=start-` (from `start` to `file_len - 1`)
/// - `bytes=-suffix` (last `suffix` bytes, clamped to `file_len`)
/// - Multi-range `bytes=r1, r2` (falls back to full `200 OK` if syntactically valid and at
///   least one range is satisfiable; otherwise `Unsatisfiable`).
pub(crate) fn parse_byte_range(raw: &str, file_len: u64) -> RangeParseResult {
    let trimmed = raw.trim();
    let Some((unit, spec)) = trimmed.split_once('=') else {
        return RangeParseResult::Unsatisfiable;
    };
    if !unit.eq_ignore_ascii_case("bytes") {
        return RangeParseResult::Unsatisfiable;
    }

    let spec = spec.trim();
    if spec.is_empty() {
        return RangeParseResult::Unsatisfiable;
    }

    if spec.contains(',') {
        let mut any_satisfiable = false;
        let mut count = 0usize;
        for part in spec.split(',') {
            let part = part.trim();
            if part.is_empty() {
                return RangeParseResult::Unsatisfiable;
            }
            match parse_single_byte_range_spec(part, file_len) {
                SingleSpec::InvalidSyntax => return RangeParseResult::Unsatisfiable,
                SingleSpec::Unsatisfiable => {}
                SingleSpec::Satisfiable { .. } => any_satisfiable = true,
            }
            count += 1;
        }
        if count >= 2 && any_satisfiable {
            return RangeParseResult::MultiRangeFallback;
        }
        return RangeParseResult::Unsatisfiable;
    }

    match parse_single_byte_range_spec(spec, file_len) {
        SingleSpec::Satisfiable { start, end } => RangeParseResult::Satisfiable { start, end },
        SingleSpec::InvalidSyntax | SingleSpec::Unsatisfiable => RangeParseResult::Unsatisfiable,
    }
}

enum SingleSpec {
    Satisfiable { start: u64, end: u64 },
    Unsatisfiable,
    InvalidSyntax,
}

fn parse_single_byte_range_spec(part: &str, file_len: u64) -> SingleSpec {
    let Some((start_str, end_str)) = part.split_once('-') else {
        return SingleSpec::InvalidSyntax;
    };

    if start_str.is_empty() && end_str.is_empty() {
        return SingleSpec::InvalidSyntax;
    }

    if start_str.is_empty() {
        // Suffix range: `-suffix`
        let Some(suffix) = parse_ascii_u64(end_str) else {
            return SingleSpec::InvalidSyntax;
        };
        if suffix == 0 || file_len == 0 {
            return SingleSpec::Unsatisfiable;
        }
        let start = file_len.saturating_sub(suffix);
        let end = file_len - 1;
        return SingleSpec::Satisfiable { start, end };
    }

    let Some(start) = parse_ascii_u64(start_str) else {
        return SingleSpec::InvalidSyntax;
    };

    if end_str.is_empty() {
        // Open-ended range: `start-`
        if file_len == 0 || start >= file_len {
            return SingleSpec::Unsatisfiable;
        }
        return SingleSpec::Satisfiable {
            start,
            end: file_len - 1,
        };
    }

    // Explicit range: `start-end`
    let Some(end) = parse_ascii_u64(end_str) else {
        return SingleSpec::InvalidSyntax;
    };
    if start > end {
        return SingleSpec::InvalidSyntax;
    }
    if file_len == 0 || start >= file_len {
        return SingleSpec::Unsatisfiable;
    }
    SingleSpec::Satisfiable {
        start,
        end: end.min(file_len - 1),
    }
}

fn parse_ascii_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

struct RangeFileStream {
    file: tokio::fs::File,
    remaining: u64,
    buf: Vec<u8>,
}

impl RangeFileStream {
    fn new(file: tokio::fs::File, len: u64) -> Self {
        let buf_len = usize::try_from(len)
            .unwrap_or(STREAM_CHUNK_BYTES)
            .min(STREAM_CHUNK_BYTES);
        Self {
            file,
            remaining: len,
            buf: vec![0u8; buf_len],
        }
    }
}

impl Stream for RangeFileStream {
    type Item = std::io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.remaining == 0 {
            return Poll::Ready(None);
        }

        let to_read = usize::try_from(this.remaining)
            .unwrap_or(this.buf.len())
            .min(this.buf.len());
        let mut read_buf = ReadBuf::new(&mut this.buf[..to_read]);
        match Pin::new(&mut this.file).poll_read(cx, &mut read_buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => {
                let n = read_buf.filled().len();
                if n == 0 {
                    this.remaining = 0;
                    return Poll::Ready(Some(Err(std::io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "media file truncated while streaming",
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

fn safe_mime_header(mime_type: &str) -> HeaderValue {
    let trimmed = mime_type.trim();
    if trimmed.is_empty() {
        return HeaderValue::from_static("application/octet-stream");
    }
    HeaderValue::from_str(trimmed)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"))
}

/// Validates that `filename` is strictly `<64-lowercase-hex>.(mp4|webm)` with zero path traversal.
fn validate_media_filename(filename: &str) -> Option<&'static str> {
    let (stem, ext) = filename.split_once('.')?;
    if !is_valid_blake3_hex(stem) {
        return None;
    }
    match ext {
        "mp4" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        _ => None,
    }
}

/// Companion media directory matching `pergamon-build` and `verify_pack`:
/// `<pack_without_ext>.media/`.
fn media_root_for(pack_path: &Path) -> PathBuf {
    let mut root = pack_path.with_extension("").into_os_string();
    root.push(".media");
    PathBuf::from(root)
}

async fn media_stream_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath((pack_id, filename)): AxumPath<(String, String)>,
) -> Response {
    let Some(mime_type) = validate_media_filename(&filename) else {
        return (StatusCode::BAD_REQUEST, "Invalid media filename").into_response();
    };

    let Some(entry) = state.registry.get_catalog(&pack_id) else {
        return (StatusCode::NOT_FOUND, "Pack not found").into_response();
    };

    let media_path = entry
        .media_dir
        .unwrap_or_else(|| media_root_for(&entry.path))
        .join(&filename);
    let range_header = headers
        .get(header::RANGE)
        .map(|val| val.to_str().unwrap_or(""));

    stream_file_range(&media_path, mime_type, range_header).await
}

#[derive(Deserialize)]
struct VideoQueryParams {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    t: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct VideoMetadata {
    media_filename: String,
    #[serde(default)]
    mime_type: String,
    #[serde(default)]
    size_bytes: u64,
    #[serde(default)]
    duration_secs: f64,
    #[serde(default)]
    cues: Vec<VttCue>,
}

#[derive(Clone, Debug, Deserialize)]
struct VttCue {
    start_secs: f64,
    #[serde(default)]
    end_secs: f64,
    text: String,
}

#[derive(Template)]
#[template(path = "video.html")]
struct VideoTemplate {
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
    subtitle: String,
    author: String,
    summary: String,
    taxa: Vec<String>,
    media_filename: String,
    mime_type: String,
    size_human: String,
    duration_label: String,
    start_secs: u64,
    start_label: String,
    query: String,
    query_encoded: String,
    match_count: usize,
    cues: Vec<VideoCueView>,
}

struct VideoCueView {
    start_secs: f64,
    end_secs: f64,
    start_secs_int: u64,
    timestamp_label: String,
    text_html: String,
    is_match: bool,
    is_initial: bool,
}

async fn video_player_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath((pack_id, slug)): AxumPath<(String, String)>,
    Query(query): Query<VideoQueryParams>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let keeper_available = state.keeper.is_available().await;
    let state_bg = Arc::clone(&state);

    let res = tokio::task::spawn_blocking(move || -> Result<VideoTemplate, (StatusCode, &'static str)> {
        let current = profiles_routes::current_profile(&state_bg, &headers);
        let is_signed_in = current.is_some();
        let active_profile = current.as_ref().map(|p| p.display_name.clone());

        let Some(pack) = state_bg.registry.get(&pack_id) else {
            return Err((StatusCode::NOT_FOUND, "Pack not found"));
        };

        let doc = match pack.reader.get_document_by_slug(&slug) {
            Ok(doc) => doc,
            Err(PergamonError::NotFound(_)) => {
                return Err((StatusCode::NOT_FOUND, "Document not found"));
            }
            Err(err) => {
                tracing::error!(error = %err, pack_id = %pack_id, slug = %slug, "failed to load video document");
                return Err((StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"));
            }
        };

        let Some(raw_meta) = doc.metadata_json.as_deref() else {
            return Err((StatusCode::NOT_FOUND, "Video metadata not found"));
        };
        let video_meta: VideoMetadata = match serde_json::from_str(raw_meta) {
            Ok(meta) => meta,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    pack_id = %pack_id,
                    slug = %slug,
                    "invalid video metadata_json"
                );
                return Err((StatusCode::NOT_FOUND, "Video metadata not found"));
            }
        };

        let Some(validated_mime) = validate_media_filename(&video_meta.media_filename) else {
            tracing::warn!(
                pack_id = %pack_id,
                slug = %slug,
                media_filename = %video_meta.media_filename,
                "rejecting unsafe video media_filename in metadata_json"
            );
            return Err((StatusCode::NOT_FOUND, "Video metadata not found"));
        };
        let mime_type = match video_meta.mime_type.as_str() {
            "video/mp4" | "video/webm" => video_meta.mime_type.clone(),
            _ => validated_mime.to_owned(),
        };

        let explicit_t = query.t.as_deref().and_then(parse_start_secs);

        let (start_secs, is_bookmarked, reading_lists) = if let Some(ref profile) = current {
            let existing_progress = state_bg
                .library
                .list_reading_progress(&profile.profile_id, 500)
                .ok()
                .and_then(|items| {
                    items
                        .into_iter()
                        .find(|p| p.pack_id == pack.pack_id && p.slug == doc.slug)
                });
            let (scroll_percent, prev_video_secs) = existing_progress
                .map(|p| (p.scroll_percent, p.video_secs))
                .unwrap_or((0, 0));
            let resolved_secs = explicit_t.unwrap_or(prev_video_secs);
            let chapter_slug = doc.parent_doc_id.map(|_| doc.slug.as_str());
            if let Err(err) = state_bg.library.upsert_reading_progress(
                &profile.profile_id,
                &pack.pack_id,
                &doc.slug,
                &doc.title,
                chapter_slug,
                scroll_percent,
                resolved_secs,
            ) {
                tracing::warn!(error = %err, "failed to record video reading progress");
            }

            let bookmarked = state_bg
                .library
                .is_bookmarked(&profile.profile_id, &pack.pack_id, &doc.slug)
                .unwrap_or(false);
            let lists = state_bg
                .library
                .list_reading_list_names(&profile.profile_id)
                .unwrap_or_default();
            (resolved_secs, bookmarked, lists)
        } else {
            (explicit_t.unwrap_or(0), false, Vec::new())
        };

        let query_trimmed = query.q.as_deref().map(str::trim).unwrap_or("").to_owned();
        let query_encoded = percent_encode(&query_trimmed);

        let mut match_count = 0usize;
        let start_f64 = start_secs as f64;
        let mut cues = Vec::with_capacity(video_meta.cues.len());
        for cue in &video_meta.cues {
            let cue_start = if cue.start_secs.is_finite() && cue.start_secs >= 0.0 {
                cue.start_secs
            } else {
                0.0
            };
            let cue_end = if cue.end_secs.is_finite() && cue.end_secs >= cue_start {
                cue.end_secs
            } else {
                cue_start
            };
            let start_secs_int = cue_start.floor() as u64;
            let (text_html, is_match) = highlight_cue_text(&cue.text, &query_trimmed);
            if is_match {
                match_count += 1;
            }
            let is_initial = start_secs > 0
                && (start_secs_int == start_secs
                    || (cue_end > cue_start && start_f64 >= cue_start && start_f64 < cue_end));
            cues.push(VideoCueView {
                start_secs: cue_start,
                end_secs: cue_end,
                start_secs_int,
                timestamp_label: format_timestamp_label(cue_start),
                text_html,
                is_match,
                is_initial,
            });
        }

        let duration_secs = if video_meta.duration_secs.is_finite() && video_meta.duration_secs > 0.0 {
            video_meta.duration_secs
        } else {
            cues.iter().map(|c| c.end_secs).fold(0.0_f64, f64::max)
        };
        let duration_label = if duration_secs > 0.0 {
            format_timestamp_label(duration_secs)
        } else {
            String::new()
        };

        let size_bytes = if video_meta.size_bytes > 0 {
            video_meta.size_bytes
        } else {
            let media_path = media_root_for(&pack.path).join(&video_meta.media_filename);
            std::fs::metadata(&media_path).map(|m| m.len()).unwrap_or(0)
        };
        let size_human = if size_bytes > 0 {
            format_bytes_human(size_bytes)
        } else {
            String::new()
        };

        let taxa = pack
            .reader
            .list_document_taxa(doc.doc_id)
            .unwrap_or_default();
        let pack_meta = pack.reader.meta();

        Ok(VideoTemplate {
            theme,
            active_profile,
            keeper_available,
            is_signed_in,
            is_bookmarked,
            reading_lists,
            pack_id: pack.pack_id,
            pack_title: pack_meta.title.clone(),
            pack_license: pack_meta.license.clone(),
            pack_root_hash: pack_meta.root_hash.clone(),
            slug: doc.slug,
            title: doc.title,
            subtitle: doc.subtitle.unwrap_or_default(),
            author: doc.author.unwrap_or_default(),
            summary: doc.summary.unwrap_or_default(),
            taxa,
            media_filename: video_meta.media_filename,
            mime_type,
            size_human,
            duration_label,
            start_secs,
            start_label: format_timestamp_label(start_secs as f64),
            query: query_trimmed,
            query_encoded,
            match_count,
            cues,
        })
    })
    .await;

    match res {
        Ok(Ok(tmpl)) => match tmpl.render() {
            Ok(html) => (StatusCode::OK, Html(html)).into_response(),
            Err(err) => {
                tracing::error!(error = %err, "video template render failed");
                (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
            }
        },
        Ok(Err((status, msg))) => (status, msg).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "blocking video_player task failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
        }
    }
}

fn parse_start_secs(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(n) = trimmed.parse::<u64>() {
        return Some(n);
    }
    let val = trimmed.parse::<f64>().ok()?;
    if val.is_finite() && val >= 0.0 {
        Some(val.floor() as u64)
    } else {
        None
    }
}

/// HTML-escapes `text` and wraps case-insensitive matches of query terms in `<mark>...</mark>`.
fn highlight_cue_text(text: &str, query: &str) -> (String, bool) {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (escape_html(text), false);
    }

    let mut terms: Vec<String> = trimmed
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    if terms.is_empty() {
        terms = trimmed
            .split_whitespace()
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
    }
    terms.sort_by_key(|t| std::cmp::Reverse(t.len()));
    terms.dedup();

    if terms.is_empty() {
        return (escape_html(text), false);
    }

    let mut out = String::with_capacity(text.len() + 16);
    let mut matched = false;
    let mut idx = 0usize;

    while idx < text.len() {
        let rest = &text[idx..];
        let mut best_len = 0usize;
        for term in &terms {
            if let Some(len) = match_term_prefix_len(rest, term)
                && len > best_len
            {
                best_len = len;
            }
        }

        if best_len > 0 {
            out.push_str("<mark>");
            push_escaped_html(&mut out, &rest[..best_len]);
            out.push_str("</mark>");
            matched = true;
            idx += best_len;
        } else if let Some(ch) = rest.chars().next() {
            push_escaped_html_char(&mut out, ch);
            idx += ch.len_utf8();
        } else {
            break;
        }
    }

    (out, matched)
}

/// Matches a lowercase `term_lower` against the prefix of `slice` case-insensitively,
/// returning the exact UTF-8 byte length consumed from `slice`.
fn match_term_prefix_len(slice: &str, term_lower: &str) -> Option<usize> {
    let mut term_chars = term_lower.chars();
    let mut matched_bytes = 0usize;
    for ch in slice.chars() {
        for lc in ch.to_lowercase() {
            match term_chars.next() {
                Some(tc) if tc == lc => {}
                _ => return None,
            }
        }
        matched_bytes += ch.len_utf8();
        if term_chars.as_str().is_empty() {
            return Some(matched_bytes);
        }
    }
    None
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    push_escaped_html(&mut out, input);
    out
}

fn push_escaped_html(out: &mut String, input: &str) {
    for ch in input.chars() {
        push_escaped_html_char(out, ch);
    }
}

fn push_escaped_html_char(out: &mut String, ch: char) {
    match ch {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' => out.push_str("&quot;"),
        '\'' => out.push_str("&#39;"),
        c => out.push(c),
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

fn format_timestamp_label(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let hours = total / 3600;
    let mins = (total % 3600) / 60;
    let rem_secs = total % 60;
    if hours > 0 {
        format!("{hours:02}:{mins:02}:{rem_secs:02}")
    } else {
        format!("{mins:02}:{rem_secs:02}")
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
    use std::sync::atomic::{AtomicU64, Ordering};

    use pergamon_core::config::Config;
    use pergamon_core::library::LibraryDb;
    use pergamon_core::pack::types::{
        ContentFormat, DocType, DocumentInput, MediaTier, PackMetaInput,
    };
    use pergamon_core::pack::writer::{PackWriter, SolidBlockConfig};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use crate::profiles_routes::SESSION_COOKIE_NAME;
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
                std::env::temp_dir().join(format!("pergamon_media_routes_{name}_{pid}_{seq}"));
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

    struct TestServer {
        addr: std::net::SocketAddr,
        state: Arc<AppState>,
        pack_id: String,
        media_filename: String,
        media_bytes: Vec<u8>,
        slug: String,
    }

    async fn spawn_video_server(dir: &TempDirGuard, media_bytes: Vec<u8>) -> TestServer {
        let packs_dir = dir.path.join("packs");
        let data_dir = dir.path.join("data");
        std::fs::create_dir_all(&packs_dir).expect("create packs dir");
        std::fs::create_dir_all(&data_dir).expect("create data dir");

        let pack_id = "field-video-pack".to_owned();
        let slug = "water-filtration-demo".to_owned();
        let pack_path = packs_dir.join("field-video-pack.perg");
        let media_root = media_root_for(&pack_path);
        std::fs::create_dir_all(&media_root).expect("create media dir");

        let media_hash = blake3::hash(&media_bytes);
        let blake3_hex = media_hash.to_hex().to_string();
        let media_filename = format!("{blake3_hex}.mp4");
        std::fs::write(media_root.join(&media_filename), &media_bytes)
            .expect("write companion mp4");

        // Also place a sibling file outside `.media` to verify path traversal never leaks it.
        std::fs::write(packs_dir.join("secret.mp4"), b"TOP-SECRET-DATA")
            .expect("write secret file");

        let metadata_json = json!({
            "media_hash": blake3_hex,
            "media_filename": media_filename,
            "mime_type": "video/mp4",
            "size_bytes": media_bytes.len() as u64,
            "duration_secs": 95.5,
            "cues": [
                {
                    "start_secs": 2.5,
                    "end_secs": 8.0,
                    "text": "Collect river water into a clean settling bucket."
                },
                {
                    "start_secs": 12.0,
                    "end_secs": 24.5,
                    "text": "Pour through a sand & charcoal filter <step 1> before boiling."
                },
                {
                    "start_secs": 65.0,
                    "end_secs": 90.0,
                    "text": "Store the filtered water in a covered archival vessel."
                }
            ]
        })
        .to_string();

        let meta = PackMetaInput {
            pack_id: pack_id.clone(),
            title: "Field Video Demos".to_owned(),
            description: "Instructional offline field videos".to_owned(),
            source_url: "https://example.org/videos".to_owned(),
            license: "CC-BY-SA-4.0".to_owned(),
            language: "en".to_owned(),
            media_tier: MediaTier::Full,
            created_at: "2026-12-13T00:00:00Z".to_owned(),
        };
        let block_cfg = SolidBlockConfig {
            target_block_bytes: 4096,
            compression_level: 3,
            train_dict: false,
            dict_max_bytes: 0,
            ..SolidBlockConfig::default()
        };
        let mut writer = PackWriter::create(&pack_path, meta, block_cfg).expect("create pack");
        writer
            .register_media_file(&media_filename, *media_hash.as_bytes())
            .expect("register media file");
        writer.add_document(DocumentInput {
            slug: slug.clone(),
            parent_slug: None,
            doc_type: DocType::Video,
            title: "Biosand Water Filtration".to_owned(),
            subtitle: Some("Gravity-fed emergency purification".to_owned()),
            author: Some("Field Water Guild".to_owned()),
            published_year: Some(2026),
            language: "en".to_owned(),
            summary: Some("Build and operate a charcoal-sand water filter offline.".to_owned()),
            content_format: ContentFormat::VideoRef,
            body: b"<p>Transcript body</p>".to_vec(),
            plain_text: "Collect river water. Pour through a sand charcoal filter before boiling."
                .to_owned(),
            toc_json: None,
            metadata_json: Some(metadata_json),
            word_count: 24,
            taxonomy: vec!["water".to_owned()],
        });
        writer.finish().expect("finish pack");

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

        let app = router().with_state(Arc::clone(&state));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tcp");
        let addr = listener.local_addr().expect("local addr");

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        TestServer {
            addr,
            state,
            pack_id,
            media_filename,
            media_bytes,
            slug,
        }
    }

    async fn send_http(
        addr: std::net::SocketAddr,
        path: &str,
        extra_headers: &[(&str, &str)],
    ) -> HttpResponse {
        let mut req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n");
        for (k, v) in extra_headers {
            let _ = write!(req, "{k}: {v}\r\n");
        }
        req.push_str("Connection: close\r\n\r\n");

        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream.write_all(req.as_bytes()).await.expect("write req");

        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read resp");

        let split_pos = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header terminator");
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

    #[test]
    fn parse_byte_range_covers_rfc_9110_cases() {
        // Normal inclusive range.
        assert_eq!(
            parse_byte_range("bytes=4-15", 100),
            RangeParseResult::Satisfiable { start: 4, end: 15 }
        );
        // Single-byte range.
        assert_eq!(
            parse_byte_range("bytes=0-0", 1),
            RangeParseResult::Satisfiable { start: 0, end: 0 }
        );
        // Open-ended range `start-`.
        assert_eq!(
            parse_byte_range("bytes=10-", 100),
            RangeParseResult::Satisfiable { start: 10, end: 99 }
        );
        // Suffix range `-suffix`.
        assert_eq!(
            parse_byte_range("bytes=-10", 100),
            RangeParseResult::Satisfiable { start: 90, end: 99 }
        );
        // Suffix larger than file length clamps to entire file.
        assert_eq!(
            parse_byte_range("bytes=-500", 100),
            RangeParseResult::Satisfiable { start: 0, end: 99 }
        );
        // End past EOF clamps to `file_len - 1`.
        assert_eq!(
            parse_byte_range("bytes=50-9999", 100),
            RangeParseResult::Satisfiable { start: 50, end: 99 }
        );
        // Multi-range falls back to full `200 OK`.
        assert_eq!(
            parse_byte_range("bytes=0-9, 20-29", 100),
            RangeParseResult::MultiRangeFallback
        );

        // Invalid syntax -> Unsatisfiable (416).
        for invalid in [
            "",
            "items=0-5",
            "bytes=",
            "bytes=-",
            "bytes=-0",
            "bytes=10-5",
            "bytes=abc-def",
            "bytes=+0-5",
            "bytes=0-5-10",
            "bytes=0-5, bad",
            "bytes=99999999999999999999999999999-",
        ] {
            assert_eq!(
                parse_byte_range(invalid, 100),
                RangeParseResult::Unsatisfiable,
                "expected unsatisfiable for {invalid:?}"
            );
        }

        // Unsatisfiable start >= file_len.
        assert_eq!(
            parse_byte_range("bytes=100-", 100),
            RangeParseResult::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=100-150", 100),
            RangeParseResult::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=200-300, 400-500", 100),
            RangeParseResult::Unsatisfiable
        );

        // Empty file rejects all byte ranges with 416.
        assert_eq!(
            parse_byte_range("bytes=0-0", 0),
            RangeParseResult::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=0-", 0),
            RangeParseResult::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=-1", 0),
            RangeParseResult::Unsatisfiable
        );
    }

    #[test]
    fn validate_media_filename_rejects_traversal_and_invalid_extensions() {
        let valid_hex = "a".repeat(64);
        assert_eq!(
            validate_media_filename(&format!("{valid_hex}.mp4")),
            Some("video/mp4")
        );
        assert_eq!(
            validate_media_filename(&format!("{valid_hex}.webm")),
            Some("video/webm")
        );

        for bad in [
            "../secret.mp4",
            "..\\secret.mp4",
            &format!("../{valid_hex}.mp4"),
            &format!("{valid_hex}.mkv"),
            &format!("{valid_hex}.mp4.bak"),
            "short.mp4",
            &format!("{}.mp4", "A".repeat(64)),
            "",
        ] {
            assert_eq!(
                validate_media_filename(bad),
                None,
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn highlight_cue_text_escapes_html_and_marks_case_insensitive_matches() {
        let (html, matched) = highlight_cue_text("Pour <script> through a Filter & boil", "filter");
        assert!(matched);
        assert_eq!(
            html,
            "Pour &lt;script&gt; through a <mark>Filter</mark> &amp; boil"
        );
        assert!(!html.contains("<script>"));
    }

    #[tokio::test]
    async fn media_range_streaming_full_partial_unsatisfiable_and_traversal() {
        let dir = TempDirGuard::new("range_e2e");
        // 160 KiB synthetic MP4 (> 2x 64 KiB chunk size) to verify multi-chunk streaming too.
        let mut mp4 = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2".to_vec();
        for i in 0..(160 * 1024usize) {
            mp4.push((i % 251) as u8);
        }
        let srv = spawn_video_server(&dir, mp4).await;
        let total_len = srv.media_bytes.len();
        let media_url = format!("/media/{}/{}", srv.pack_id, srv.media_filename);

        // 1. Full GET without Range -> 200 OK, Accept-Ranges: bytes, exact bytes.
        let full = send_http(srv.addr, &media_url, &[]).await;
        assert_eq!(full.status, 200);
        assert_eq!(full.header("accept-ranges"), Some("bytes"));
        assert_eq!(full.header("content-type"), Some("video/mp4"));
        assert_eq!(
            full.header("content-length"),
            Some(total_len.to_string().as_str())
        );
        assert_eq!(full.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(full.header("cache-control"), Some(MEDIA_CACHE_CONTROL));
        assert_eq!(full.body, srv.media_bytes);

        // 2. Partial Range: bytes=4-15 -> 206 Partial Content, exact 12 bytes.
        let partial = send_http(srv.addr, &media_url, &[("Range", "bytes=4-15")]).await;
        assert_eq!(partial.status, 206);
        assert_eq!(partial.header("accept-ranges"), Some("bytes"));
        assert_eq!(
            partial.header("content-range"),
            Some(format!("bytes 4-15/{total_len}").as_str())
        );
        assert_eq!(partial.header("content-length"), Some("12"));
        assert_eq!(partial.header("content-type"), Some("video/mp4"));
        assert_eq!(partial.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(partial.body, &srv.media_bytes[4..=15]);

        // 3. Cross-chunk range (> 64 KiB span) -> exact streamed slice.
        let chunk_span = send_http(srv.addr, &media_url, &[("Range", "bytes=60000-140000")]).await;
        assert_eq!(chunk_span.status, 206);
        assert_eq!(chunk_span.header("content-length"), Some("80001"));
        assert_eq!(chunk_span.body, &srv.media_bytes[60000..=140000]);

        // 4. Suffix range bytes=-16 -> last 16 bytes.
        let suffix = send_http(srv.addr, &media_url, &[("Range", "bytes=-16")]).await;
        assert_eq!(suffix.status, 206);
        assert_eq!(
            suffix.header("content-range"),
            Some(format!("bytes {}-{}/{total_len}", total_len - 16, total_len - 1).as_str())
        );
        assert_eq!(suffix.body, &srv.media_bytes[total_len - 16..]);

        // 5. Multi-range fallback -> 200 OK full file.
        let multi = send_http(srv.addr, &media_url, &[("Range", "bytes=0-3, 8-11")]).await;
        assert_eq!(multi.status, 200);
        assert_eq!(multi.body, srv.media_bytes);

        // 6. Unsatisfiable Range: bytes=999999- -> 416 Range Not Satisfiable.
        let oob = send_http(srv.addr, &media_url, &[("Range", "bytes=999999-")]).await;
        assert_eq!(oob.status, 416);
        assert_eq!(
            oob.header("content-range"),
            Some(format!("bytes */{total_len}").as_str())
        );

        // 7. Path traversal attempts -> 400 or 404, never leaks sibling file.
        let trav_raw = send_http(
            srv.addr,
            &format!("/media/{}/../secret.mp4", srv.pack_id),
            &[],
        )
        .await;
        assert!(
            trav_raw.status == 400 || trav_raw.status == 404,
            "unexpected status for raw traversal: {}",
            trav_raw.status
        );
        assert!(!trav_raw.body.windows(6).any(|w| w == b"SECRET"));

        let trav_enc = send_http(
            srv.addr,
            &format!("/media/{}/..%2Fsecret.mp4", srv.pack_id),
            &[],
        )
        .await;
        assert_eq!(trav_enc.status, 400);
        assert!(!trav_enc.body.windows(6).any(|w| w == b"SECRET"));
    }

    #[tokio::test]
    async fn video_player_renders_offset_transcript_highlights_and_saves_progress() {
        let dir = TempDirGuard::new("player_e2e");
        let mp4 = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2\x00\x00\x00\x08free".to_vec();
        let srv = spawn_video_server(&dir, mp4).await;

        // Create a local profile and session to verify signed-in `video_secs` progress tracking.
        let profile = srv
            .state
            .library
            .create_profile("field_tech", "Field Tech", None)
            .expect("create profile");
        let session_token = srv
            .state
            .library
            .create_session(&profile.profile_id)
            .expect("create session");
        let cookie_val = format!("{SESSION_COOKIE_NAME}={session_token}");

        let url = format!("/video/{}/{}?q=filter&t=12", srv.pack_id, srv.slug);
        let resp = send_http(srv.addr, &url, &[("Cookie", &cookie_val)]).await;
        assert_eq!(resp.status, 200);

        let html = resp.body_str();
        // Native HTML5 <video> with #t=12 fragment offset.
        let expected_src = format!("src=\"/media/{}/{}#t=12\"", srv.pack_id, srv.media_filename);
        assert!(
            html.contains(&expected_src),
            "missing expected video src with #t=12: {expected_src}"
        );
        assert!(html.contains("id=\"pergamon-video\""));
        assert!(html.contains("controls preload=\"metadata\""));

        // Clickable zero-JS cue links with data-start attributes.
        assert!(html.contains("class=\"vtt-cue\""));
        assert!(html.contains(&format!("href=\"/video/{}/{}?t=12", srv.pack_id, srv.slug)));
        assert!(html.contains("/static/video.js?v="));
        assert!(!html.contains("<script>\n"));

        let js_resp = send_http(srv.addr, "/static/video.js", &[]).await;
        assert_eq!(js_resp.status, 200);
        assert!(js_resp.body_str().contains("pergamon-video"));
        assert!(html.contains("data-start=\"12\""));

        // Transcript query highlight `<mark>` and XSS escaping of `<step 1>`.
        assert!(html.contains("<mark>filter</mark>"));
        assert!(html.contains("&lt;step 1&gt;"));
        assert!(html.contains("Field Tech"));

        // Verify `video_secs` reading progress was persisted for the signed-in profile.
        let progress = srv
            .state
            .library
            .list_reading_progress(&profile.profile_id, 10)
            .expect("list progress");
        assert_eq!(progress.len(), 1);
        assert_eq!(progress[0].pack_id, srv.pack_id);
        assert_eq!(progress[0].slug, srv.slug);
        assert_eq!(progress[0].video_secs, 12);
    }
}

//! Global HTTP security headers, zero-buffering CSRF protection, admin token gating,
//! and heavy-I/O concurrency serialization.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Extension, Request};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio::sync::Semaphore;

use pergamon_core::library::fill_os_random;

/// Cookie storing the per-browser 32-hex CSRF nonce.
pub const CSRF_COOKIE_NAME: &str = "pergamon_csrf";

/// Request header accepted as an alternative to `?_csrf=<token>` query parameters.
pub const CSRF_HEADER_NAME: &str = "x-csrf-token";

/// Cookie storing the keyed BLAKE3 MAC proving admin token authentication.
pub const ADMIN_COOKIE_NAME: &str = "pergamon_admin";

/// Request header accepted for non-browser admin API clients.
pub const ADMIN_TOKEN_HEADER: &str = "x-pergamon-admin-token";

/// Default Content-Security-Policy applied to inline HTML pages when a route has not
/// already attached a stricter policy (such as SVG/attachment `sandbox` CSPs).
pub const DEFAULT_HTML_CSP: &str = "default-src 'self'; img-src 'self' data:; media-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self'; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'same-origin'";

/// Sandbox CSP applied to untrusted SVGs and forced-download raw assets.
pub const SANDBOX_ASSET_CSP: &str =
    "default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox";

/// Maximum HTML response size (32 MiB, matching `MAX_SOLID_BLOCK_RAW_BYTES`) buffered
/// for `<meta name="csrf-token">` and form action injection so large standalone books
/// (e.g. *Shakespeare's First Folio* or omnibus volumes) render with CSRF forms intact.
const MAX_HTML_REWRITE_BYTES: usize = 32 * 1024 * 1024;

/// Number of consecutive failed admin authentication attempts allowed before exponential
/// cooldown begins.
const ADMIN_AUTH_FREE_FAILURES: u32 = 3;

/// Exponential backoff durations (in seconds) applied after repeated consecutive admin auth failures.
const ADMIN_AUTH_BACKOFF_SECS: [u64; 5] = [1, 2, 4, 8, 15];

/// Validates that `raw` is a safe ASCII-only same-origin redirect target starting with `/`.
///
/// Rejects protocol-relative (`//`), backslash-prefixed (`/\`), backslashes anywhere,
/// ASCII control characters, non-ASCII bytes (so `Redirect::to` never panics), and any
/// value that fails `HeaderValue::from_str`. Returns `fallback` otherwise.
#[must_use]
pub fn sanitize_same_origin_redirect<'a>(raw: &'a str, fallback: &'a str) -> &'a str {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.starts_with('/')
        || trimmed.starts_with("//")
        || trimmed.starts_with("/\\")
        || trimmed.contains('\\')
        || !trimmed.is_ascii()
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
        || HeaderValue::from_str(trimmed).is_err()
    {
        fallback
    } else {
        trimmed
    }
}

#[derive(Debug, Default)]
struct AdminAuthLimiter {
    consecutive_failures: u32,
    cooldown_until: Option<Instant>,
}

impl AdminAuthLimiter {
    fn cooldown_remaining(&self) -> Option<Duration> {
        let until = self.cooldown_until?;
        until.checked_duration_since(Instant::now())
    }

    fn record_failure(&mut self) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= ADMIN_AUTH_FREE_FAILURES {
            let idx = ((self.consecutive_failures - ADMIN_AUTH_FREE_FAILURES) as usize)
                .min(ADMIN_AUTH_BACKOFF_SECS.len() - 1);
            let secs = ADMIN_AUTH_BACKOFF_SECS[idx];
            self.cooldown_until = Some(Instant::now() + Duration::from_secs(secs));
        }
    }

    fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.cooldown_until = None;
    }
}

/// Shared security state constructed in [`crate::routes::build_router`] and attached via `Extension`.
#[derive(Clone)]
pub struct SecurityState {
    csrf_secret: [u8; 32],
    admin_token: Option<String>,
    admin_limiter: Arc<Mutex<AdminAuthLimiter>>,
}

impl std::fmt::Debug for SecurityState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecurityState")
            .field("csrf_secret", &"[REDACTED]")
            .field(
                "admin_token",
                &self.admin_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl SecurityState {
    /// Creates a fresh [`SecurityState`] with an OS-random 32-byte CSRF key.
    #[must_use]
    pub fn new(admin_token: Option<String>) -> Self {
        let mut csrf_secret = [0u8; 32];
        fill_os_random(&mut csrf_secret);
        Self::new_with_secret(csrf_secret, admin_token)
    }

    /// Creates a [`SecurityState`] with an explicit CSRF secret (for deterministic unit tests).
    #[must_use]
    pub fn new_with_secret(csrf_secret: [u8; 32], admin_token: Option<String>) -> Self {
        let normalized_admin = admin_token
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty());
        Self {
            csrf_secret,
            admin_token: normalized_admin,
            admin_limiter: Arc::new(Mutex::new(AdminAuthLimiter::default())),
        }
    }

    /// Returns `true` when `[server] admin_token` is configured.
    #[must_use]
    pub fn has_admin_token(&self) -> bool {
        self.admin_token.is_some()
    }

    /// Generates a fresh 128-bit (32 lowercase hex character) CSRF cookie nonce.
    #[must_use]
    pub fn generate_nonce(&self) -> String {
        let mut raw = [0u8; 16];
        fill_os_random(&mut raw);
        encode_hex_lower(&raw)
    }

    /// Computes the expected CSRF token `hex(blake3::keyed_hash(&csrf_secret, nonce_bytes))`
    /// for a valid 32-hex `nonce_hex`, or returns `None` if `nonce_hex` is malformed.
    #[must_use]
    pub fn token_for_nonce(&self, nonce_hex: &str) -> Option<String> {
        let nonce_bytes = decode_hex_16(nonce_hex)?;
        Some(
            blake3::keyed_hash(&self.csrf_secret, &nonce_bytes)
                .to_hex()
                .to_string(),
        )
    }

    /// Computes the keyed BLAKE3 cookie MAC for the configured `admin_token`.
    #[must_use]
    pub fn admin_cookie_mac(&self) -> Option<String> {
        let expected = self.admin_token.as_deref()?;
        let mut msg = Vec::with_capacity(6 + expected.len());
        msg.extend_from_slice(b"admin:");
        msg.extend_from_slice(expected.as_bytes());
        Some(
            blake3::keyed_hash(&self.csrf_secret, &msg)
                .to_hex()
                .to_string(),
        )
    }

    /// Verifies a raw candidate admin token string in constant time.
    ///
    /// Returns `true` when admin authentication is disabled (`admin_token == None`).
    #[must_use]
    pub fn verify_admin_token_value(&self, candidate: &str) -> bool {
        let Some(expected) = self.admin_token.as_deref() else {
            return true;
        };
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.keyed_constant_time_eq(b"admin-tok:", trimmed.as_bytes(), expected.as_bytes())
    }

    /// Returns the remaining cooldown duration if admin authentication is currently rate-limited.
    #[must_use]
    pub fn admin_cooldown_remaining(&self) -> Option<Duration> {
        let limiter = self
            .admin_limiter
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        limiter.cooldown_remaining()
    }

    /// Returns `true` when admin authentication is currently in a failed-attempt cooldown.
    #[must_use]
    pub fn is_admin_rate_limited(&self) -> bool {
        self.admin_cooldown_remaining().is_some()
    }

    /// Records a failed admin token authentication attempt, engaging exponential backoff after
    /// repeated consecutive failures.
    pub fn record_admin_auth_failure(&self) {
        let mut limiter = self
            .admin_limiter
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        limiter.record_failure();
    }

    /// Clears the failed admin authentication counter and cooldown after a successful auth.
    pub fn record_admin_auth_success(&self) {
        let mut limiter = self
            .admin_limiter
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        limiter.record_success();
    }

    /// Returns `true` if `admin_token` is not configured, OR if `headers` presents a valid
    /// `Authorization: Bearer <token>`, `X-Pergamon-Admin-Token: <token>`, or
    /// `Cookie: pergamon_admin=<mac>`.
    ///
    /// Rejects all attempts while rate-limited and records failed credential attempts.
    #[must_use]
    pub fn is_admin_authenticated(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = self.admin_token.as_deref() else {
            return true;
        };

        if self.is_admin_rate_limited() {
            return false;
        }

        let mut presented_credential = false;

        // 1. Authorization: Bearer <token>
        for auth_val in headers
            .get_all(header::AUTHORIZATION)
            .iter()
            .filter_map(|v| v.to_str().ok())
        {
            let trimmed = auth_val.trim();
            if trimmed.len() > 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
                presented_credential = true;
                if self.keyed_constant_time_eq(
                    b"admin-tok:",
                    trimmed[7..].trim().as_bytes(),
                    expected.as_bytes(),
                ) {
                    self.record_admin_auth_success();
                    return true;
                }
            }
        }

        // 2. X-Pergamon-Admin-Token: <token>
        for tok_val in headers
            .get_all(ADMIN_TOKEN_HEADER)
            .iter()
            .filter_map(|v| v.to_str().ok())
        {
            presented_credential = true;
            if self.keyed_constant_time_eq(
                b"admin-tok:",
                tok_val.trim().as_bytes(),
                expected.as_bytes(),
            ) {
                self.record_admin_auth_success();
                return true;
            }
        }

        // 3. Cookie: pergamon_admin=<mac>
        if let Some(expected_mac) = self.admin_cookie_mac() {
            for cookie_val in extract_cookie_values(headers, ADMIN_COOKIE_NAME) {
                presented_credential = true;
                if constant_time_eq(cookie_val.as_bytes(), expected_mac.as_bytes()) {
                    self.record_admin_auth_success();
                    return true;
                }
            }
        }

        if presented_credential {
            self.record_admin_auth_failure();
        }

        false
    }

    /// Builds the `Set-Cookie` header value authenticating admin routes for browser sessions.
    #[must_use]
    pub fn build_admin_set_cookie(&self) -> Option<HeaderValue> {
        let mac = self.admin_cookie_mac()?;
        HeaderValue::from_str(&format!(
            "{ADMIN_COOKIE_NAME}={mac}; Path=/; HttpOnly; SameSite=Strict"
        ))
        .ok()
    }

    /// Builds the `Set-Cookie` header value clearing the admin session cookie.
    #[must_use]
    pub fn build_admin_clear_cookie() -> HeaderValue {
        HeaderValue::from_static(
            "pergamon_admin=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0",
        )
    }

    fn keyed_constant_time_eq(&self, domain: &[u8], a: &[u8], b: &[u8]) -> bool {
        let mut buf_a = Vec::with_capacity(domain.len() + a.len());
        buf_a.extend_from_slice(domain);
        buf_a.extend_from_slice(a);
        let mut buf_b = Vec::with_capacity(domain.len() + b.len());
        buf_b.extend_from_slice(domain);
        buf_b.extend_from_slice(b);
        let hash_a = blake3::keyed_hash(&self.csrf_secret, &buf_a);
        let hash_b = blake3::keyed_hash(&self.csrf_secret, &buf_b);
        hash_a == hash_b && constant_time_eq(a, b)
    }
}

/// 1-permit async semaphore serializing heavy disk/CPU endpoints (`/upload`,
/// `/admin/sync/import`, `/admin/sync/export`, `/admin/models/verify`, `/admin/rescan`)
/// so Raspberry Pi `MemoryMax=128M` appliances never spike RAM concurrently.
#[derive(Clone)]
pub struct HeavyIoGate(pub Arc<Semaphore>);

impl Default for HeavyIoGate {
    fn default() -> Self {
        Self::new()
    }
}

impl HeavyIoGate {
    /// Creates a new 1-permit heavy I/O gate.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(Semaphore::new(1)))
    }

    /// Acquires the single heavy I/O permit asynchronously.
    pub async fn acquire(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        Arc::clone(&self.0).acquire_owned().await.ok()
    }
}

/// Global Axum middleware enforcing:
/// 1. Optional `[server] admin_token` gating on `/admin/*` mutations and sync endpoints.
/// 2. Zero-buffering CSRF verification on all unsafe HTTP methods (`POST`, `PUT`, `PATCH`, `DELETE`).
/// 3. Security response headers (`X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`,
///    and default `Content-Security-Policy` on HTML responses without a stricter route CSP).
/// 4. Automatic `pergamon_csrf` cookie issuance and single-pass HTML `<meta name="csrf-token">` +
///    same-origin `<form method="post">` `?_csrf=<token>` injection on inline non-`HEAD` HTML responses.
pub async fn security_middleware(
    Extension(security): Extension<Arc<SecurityState>>,
    req: Request,
    next: Next,
) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let query_opt = req.uri().query().map(str::to_owned);
    let req_headers = req.headers().clone();

    // 1. Admin auth gate for privileged `/admin/*` endpoints (checked before body reads!).
    if security.has_admin_token()
        && requires_admin_auth(&method, &path)
        && !security.is_admin_authenticated(&req_headers)
    {
        if let Some(remaining) = security.admin_cooldown_remaining() {
            return too_many_requests_admin_response(remaining);
        }
        return unauthorized_admin_response();
    }

    // 2. Zero-buffering CSRF validation on every state-changing HTTP method.
    if is_unsafe_http_method(&method)
        && let Err(reason) = validate_post_csrf(&security, &req_headers, query_opt.as_deref())
    {
        tracing::warn!(
            method = %method,
            path = %path,
            reason,
            "rejected unsafe request failing CSRF verification"
        );
        return forbidden_csrf_response(reason);
    }

    // Reuse an existing valid `pergamon_csrf` cookie nonce if present so valid clients don't
    // receive redundant Set-Cookie headers on every page load.
    let existing_nonce = extract_valid_csrf_nonce(&req_headers);

    let mut response = next.run(req).await;
    apply_global_security_headers(&mut response);

    // 3. Inject CSRF cookie, `<meta name="csrf-token">`, and same-origin `<form method="post">`
    //    `?_csrf=` on inline `text/html` responses (never mutating `HEAD` responses or
    //    `Content-Disposition: attachment` downloads).
    if should_inject_html_csrf(&method, &response) {
        let (nonce, needs_cookie) = match existing_nonce {
            Some(n) => (n, false),
            None => (security.generate_nonce(), true),
        };
        if let Some(token) = security.token_for_nonce(&nonce) {
            if needs_cookie
                && let Ok(cookie_val) = HeaderValue::from_str(&format!(
                    "{CSRF_COOKIE_NAME}={nonce}; Path=/; HttpOnly; SameSite=Strict"
                ))
            {
                response
                    .headers_mut()
                    .append(header::SET_COOKIE, cookie_val);
            }
            response = inject_csrf_into_html_response(response, &token).await;
        }
    }

    response
}

fn is_unsafe_http_method(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

fn requires_admin_auth(method: &Method, path: &str) -> bool {
    if path == "/admin" || path == "/admin/" {
        // `GET /admin` renders the Admin Unlock form when locked; unsafe methods on `/admin` are gated.
        return method != Method::GET && method != Method::HEAD;
    }
    if path == "/admin/login" || path == "/admin/logout" {
        return false;
    }
    path.starts_with("/admin/")
}

fn unauthorized_admin_response() -> Response {
    let mut resp = (
        StatusCode::UNAUTHORIZED,
        "Admin authentication required. Sign in at /admin or supply Authorization: Bearer <token>.",
    )
        .into_response();
    resp.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer realm=\"Pergamon Admin\""),
    );
    apply_global_security_headers(&mut resp);
    resp
}

fn too_many_requests_admin_response(remaining: Duration) -> Response {
    let secs = remaining.as_secs().max(1);
    let mut resp = (
        StatusCode::TOO_MANY_REQUESTS,
        "Too many failed admin authentication attempts. Please wait and try again.",
    )
        .into_response();
    if let Ok(val) = HeaderValue::from_str(&secs.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, val);
    }
    apply_global_security_headers(&mut resp);
    resp
}

fn forbidden_csrf_response(reason: &'static str) -> Response {
    let mut resp = (StatusCode::FORBIDDEN, reason).into_response();
    apply_global_security_headers(&mut resp);
    resp
}

fn apply_global_security_headers(response: &mut Response) {
    let headers = response.headers_mut();
    if !headers.contains_key(header::X_CONTENT_TYPE_OPTIONS) {
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
    }
    if !headers.contains_key(header::REFERRER_POLICY) {
        headers.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
    }
    if is_html_content_type(headers) && !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(DEFAULT_HTML_CSP),
        );
    }
}

fn is_html_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            let mime = ct.split(';').next().unwrap_or("").trim();
            mime.eq_ignore_ascii_case("text/html")
        })
}

fn should_inject_html_csrf(method: &Method, response: &Response) -> bool {
    if *method == Method::HEAD {
        return false;
    }
    if !is_html_content_type(response.headers()) {
        return false;
    }
    let is_attachment = response
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|cd| cd.trim().to_ascii_lowercase().starts_with("attachment"));
    !is_attachment
}

async fn inject_csrf_into_html_response(response: Response, token: &str) -> Response {
    // Check declared Content-Length before consuming the body so oversized responses pass
    // through intact without buffering or losing their body.
    if let Some(declared_len) = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
        && declared_len > MAX_HTML_REWRITE_BYTES
    {
        tracing::warn!(
            declared_len,
            cap = MAX_HTML_REWRITE_BYTES,
            "skipping HTML CSRF rewrite because declared Content-Length exceeds cap"
        );
        return response;
    }

    let (mut parts, body) = response.into_parts();
    match axum::body::to_bytes(body, MAX_HTML_REWRITE_BYTES).await {
        Ok(bytes) => {
            let Ok(html) = std::str::from_utf8(&bytes) else {
                return Response::from_parts(parts, Body::from(bytes));
            };
            let rewritten = rewrite_html_with_csrf(html, token);
            let out_bytes = Bytes::from(rewritten.into_bytes());
            if let Ok(len_val) = HeaderValue::from_str(&out_bytes.len().to_string()) {
                parts.headers.insert(header::CONTENT_LENGTH, len_val);
            } else {
                parts.headers.remove(header::CONTENT_LENGTH);
            }
            Response::from_parts(parts, Body::from(out_bytes))
        }
        Err(err) => {
            tracing::error!(
                error = %err,
                cap = MAX_HTML_REWRITE_BYTES,
                "HTML response body exceeded rewrite cap while buffering"
            );
            let mut err_resp = (
                StatusCode::INTERNAL_SERVER_ERROR,
                "HTML response exceeded maximum rewrite size",
            )
                .into_response();
            err_resp.headers_mut().remove(header::CONTENT_LENGTH);
            apply_global_security_headers(&mut err_resp);
            err_resp
        }
    }
}

/// Validates an unsafe HTTP request against cross-site request forgery without reading any body bytes.
fn validate_post_csrf(
    security: &SecurityState,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<(), &'static str> {
    // 1. Validate EVERY `Sec-Fetch-Site` header (modern browsers).
    for sfs in headers.get_all("sec-fetch-site") {
        let sfs_str = sfs.to_str().map_err(|_| "Invalid Sec-Fetch-Site header")?;
        let trimmed = sfs_str.trim();
        if !trimmed.eq_ignore_ascii_case("same-origin") && !trimmed.eq_ignore_ascii_case("none") {
            return Err("Forbidden: cross-site request rejected by Sec-Fetch-Site");
        }
    }

    // Extract single Host header (rejecting duplicate Host headers).
    let host_headers: Vec<&HeaderValue> = headers.get_all(header::HOST).iter().collect();
    if host_headers.len() > 1 {
        return Err("Forbidden: multiple Host headers rejected");
    }
    let single_host = match host_headers.first() {
        Some(h) => {
            let s = h.to_str().map_err(|_| "Invalid Host header")?.trim();
            (!s.is_empty()).then_some(s)
        }
        None => None,
    };

    // 2. Validate `Origin` (rejecting duplicate Origin headers) or all `Referer` headers when Origin is absent.
    let origin_headers: Vec<&HeaderValue> = headers.get_all(header::ORIGIN).iter().collect();
    if origin_headers.len() > 1 {
        return Err("Forbidden: multiple Origin headers rejected");
    }
    if let Some(origin_val) = origin_headers.first() {
        let origin_str = origin_val
            .to_str()
            .map_err(|_| "Invalid Origin header")?
            .trim();
        if origin_str.eq_ignore_ascii_case("null") || origin_str.is_empty() {
            return Err("Forbidden: null Origin rejected");
        }
        let host_str = single_host.ok_or("Forbidden: missing Host header for Origin check")?;
        if !url_authority_matches_host(origin_str, host_str, true) {
            return Err("Forbidden: Origin does not match Host");
        }
    } else {
        for referer_val in headers.get_all(header::REFERER) {
            let referer_str = referer_val
                .to_str()
                .map_err(|_| "Invalid Referer header")?
                .trim();
            if !referer_str.is_empty() {
                let host_str =
                    single_host.ok_or("Forbidden: missing Host header for Referer check")?;
                if !url_authority_matches_host(referer_str, host_str, false) {
                    return Err("Forbidden: Referer does not match Host");
                }
            }
        }
    }

    // 3. Keyed BLAKE3 CSRF cookie + submitted token check (header or `?_csrf=` query param).
    let submitted =
        extract_submitted_csrf_token(headers, query).ok_or("Forbidden: missing CSRF token")?;

    let cookie_nonces = extract_cookie_values(headers, CSRF_COOKIE_NAME);
    if cookie_nonces.is_empty() {
        return Err("Forbidden: missing CSRF cookie");
    }

    for nonce in cookie_nonces {
        if let Some(expected) = security.token_for_nonce(&nonce)
            && constant_time_eq(submitted.as_bytes(), expected.as_bytes())
        {
            return Ok(());
        }
    }

    Err("Forbidden: invalid CSRF token")
}

fn extract_submitted_csrf_token(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(val) = headers
        .get(CSRF_HEADER_NAME)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(val.to_owned());
    }

    let q = query?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "_csrf"
        {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn extract_valid_csrf_nonce(headers: &HeaderMap) -> Option<String> {
    extract_cookie_values(headers, CSRF_COOKIE_NAME)
        .into_iter()
        .find(|v| decode_hex_16(v).is_some())
}

fn extract_cookie_values(headers: &HeaderMap, cookie_name: &str) -> Vec<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|h| h.split(';'))
        .filter_map(|pair| pair.split_once('='))
        .filter(|(name, _)| name.trim() == cookie_name)
        .filter_map(|(_, value)| {
            let trimmed = value.trim().trim_matches('"');
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
        .collect()
}

/// Checks whether the `http://` or `https://` authority in `url` matches `host_header`
/// (case-insensitive, normalizing default ports `:80` for http and `:443` for https).
fn url_authority_matches_host(url: &str, host_header: &str, strict_origin: bool) -> bool {
    let (default_port, rest) = if let Some(r) = strip_prefix_ascii_ci(url, "http://") {
        (80u16, r)
    } else if let Some(r) = strip_prefix_ascii_ci(url, "https://") {
        (443u16, r)
    } else {
        return false;
    };

    let authority = if strict_origin {
        if rest.contains(['/', '?', '#', '@']) {
            return false;
        }
        rest
    } else {
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let auth = &rest[..end];
        if auth.contains('@') {
            return false;
        }
        auth
    };

    let Some((url_host, url_port)) = parse_host_port(authority) else {
        return false;
    };
    let Some((hdr_host, hdr_port)) = parse_host_port(host_header) else {
        return false;
    };

    if !url_host.eq_ignore_ascii_case(hdr_host) {
        return false;
    }

    let eff_url_port = url_port.unwrap_or(default_port);
    let eff_hdr_port = hdr_port.unwrap_or(default_port);
    eff_url_port == eff_hdr_port
}

fn parse_host_port(raw: &str) -> Option<(&str, Option<u16>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }

    if trimmed.starts_with('[') {
        let close = trimmed.find(']')?;
        let host = &trimmed[..=close];
        let rest = &trimmed[close + 1..];
        if rest.is_empty() {
            return Some((host, None));
        }
        let port_str = rest.strip_prefix(':')?;
        let port = port_str.parse::<u16>().ok()?;
        return Some((host, Some(port)));
    }

    if let Some((host, port_str)) = trimmed.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return None;
        }
        let port = port_str.parse::<u16>().ok()?;
        Some((host, Some(port)))
    } else {
        Some((trimmed, None))
    }
}

fn strip_prefix_ascii_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let head = input.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&input[prefix.len()..])
    } else {
        None
    }
}

/// Single-pass HTML rewriter that:
/// 1. Injects `<meta name="csrf-token" content="<token>">` immediately before `</head>`
///    when no `<meta name="csrf-token">` tag exists in `&html[..head_end]`.
/// 2. Appends `?_csrf=<token>` (or `&amp;_csrf=<token>`, preserving `#fragment`) onto every
///    same-origin `<form ... method="post" ...>` `action` attribute while skipping HTML comments,
///    `<script>`, `<style>`, `<textarea>`, `<title>`, and external form targets.
#[must_use]
pub fn rewrite_html_with_csrf(html: &str, token: &str) -> String {
    let head_end = find_ascii_ci(html, "</head>");
    let mut meta_insert_at = head_end.filter(|&he| !head_has_csrf_meta(&html[..he]));

    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 192);
    let mut cursor = 0usize;

    while cursor < len {
        let Some(rel_lt) = html[cursor..].find('<') else {
            if let Some(pos) = meta_insert_at.take()
                && pos >= cursor
            {
                out.push_str(&html[cursor..pos]);
                push_csrf_meta_tag(&mut out, token);
                out.push_str(&html[pos..]);
            } else {
                out.push_str(&html[cursor..]);
            }
            break;
        };
        let tag_start = cursor + rel_lt;

        if let Some(pos) = meta_insert_at
            && pos >= cursor
            && pos <= tag_start
        {
            out.push_str(&html[cursor..pos]);
            push_csrf_meta_tag(&mut out, token);
            out.push_str(&html[pos..tag_start]);
            meta_insert_at = None;
        } else {
            out.push_str(&html[cursor..tag_start]);
        }

        // Only treat `<` as an HTML tag/comment/declaration when followed by a valid tag starter.
        let Some(&next_byte) = bytes.get(tag_start + 1) else {
            out.push('<');
            break;
        };
        if !(next_byte.is_ascii_alphabetic() || matches!(next_byte, b'/' | b'!' | b'?')) {
            out.push('<');
            cursor = tag_start + 1;
            continue;
        }

        // Skip HTML comments verbatim.
        if html[tag_start..].starts_with("<!--") {
            let end = html[tag_start + 4..]
                .find("-->")
                .map(|i| tag_start + 4 + i + 3)
                .unwrap_or(len);
            out.push_str(&html[tag_start..end]);
            cursor = end;
            continue;
        }

        // Skip raw-text / escapable-raw-text elements verbatim so JS/CSS/textarea/title contents are untouched.
        if let Some(raw_end) = skip_raw_text_element(html, tag_start, "script")
            .or_else(|| skip_raw_text_element(html, tag_start, "style"))
            .or_else(|| skip_raw_text_element(html, tag_start, "textarea"))
            .or_else(|| skip_raw_text_element(html, tag_start, "title"))
        {
            out.push_str(&html[tag_start..raw_end]);
            cursor = raw_end;
            continue;
        }

        let is_form = html
            .get(tag_start + 1..tag_start + 5)
            .is_some_and(|s| s.eq_ignore_ascii_case("form"))
            && bytes
                .get(tag_start + 5)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/');

        let Some(tag_end) = find_tag_end(html, tag_start) else {
            out.push_str(&html[tag_start..]);
            break;
        };

        let tag_slice = &html[tag_start..=tag_end];
        if is_form {
            out.push_str(&rewrite_form_open_tag(tag_slice, token));
        } else {
            out.push_str(tag_slice);
        }
        cursor = tag_end + 1;
    }

    out
}

fn push_csrf_meta_tag(out: &mut String, token: &str) {
    out.push_str("<meta name=\"csrf-token\" content=\"");
    out.push_str(token);
    out.push_str("\">\n");
}

/// Checks only the `<head>` slice (before `</head>`) for an existing `<meta>` tag with
/// `name="csrf-token"` (case-insensitive, skipping comments and `<title>`/`<script>`/`<style>`).
fn head_has_csrf_meta(head_slice: &str) -> bool {
    let bytes = head_slice.as_bytes();
    let len = bytes.len();
    let mut cursor = 0usize;

    while cursor < len {
        let Some(rel_lt) = head_slice[cursor..].find('<') else {
            break;
        };
        let tag_start = cursor + rel_lt;
        let Some(&next_byte) = bytes.get(tag_start + 1) else {
            break;
        };
        if !(next_byte.is_ascii_alphabetic() || matches!(next_byte, b'/' | b'!' | b'?')) {
            cursor = tag_start + 1;
            continue;
        }
        if head_slice[tag_start..].starts_with("<!--") {
            cursor = head_slice[tag_start + 4..]
                .find("-->")
                .map(|i| tag_start + 4 + i + 3)
                .unwrap_or(len);
            continue;
        }
        if let Some(raw_end) = skip_raw_text_element(head_slice, tag_start, "script")
            .or_else(|| skip_raw_text_element(head_slice, tag_start, "style"))
            .or_else(|| skip_raw_text_element(head_slice, tag_start, "title"))
        {
            cursor = raw_end;
            continue;
        }

        let Some(tag_end) = find_tag_end(head_slice, tag_start) else {
            break;
        };
        let is_meta = head_slice
            .get(tag_start + 1..tag_start + 5)
            .is_some_and(|s| s.eq_ignore_ascii_case("meta"))
            && bytes
                .get(tag_start + 5)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/');
        if is_meta {
            let tag = &head_slice[tag_start..=tag_end];
            let attrs = parse_tag_attrs(tag);
            if attrs.iter().any(|a| {
                a.name.eq_ignore_ascii_case("name")
                    && a.val.trim().eq_ignore_ascii_case("csrf-token")
            }) {
                return true;
            }
        }
        cursor = tag_end + 1;
    }

    false
}

fn skip_raw_text_element(html: &str, tag_start: usize, tag_name: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let name_end = tag_start + 1 + tag_name.len();
    let head = html.get(tag_start + 1..name_end)?;
    if !head.eq_ignore_ascii_case(tag_name) {
        return None;
    }
    let next = *bytes.get(name_end)?;
    if !(next.is_ascii_whitespace() || next == b'>' || next == b'/') {
        return None;
    }
    let open_end = find_tag_end(html, tag_start)?;
    let close_pat = format!("</{tag_name}");
    let mut search_from = open_end + 1;
    while let Some(rel) = find_ascii_ci(&html[search_from..], &close_pat) {
        let close_start = search_from + rel;
        let after = close_start + close_pat.len();
        if bytes
            .get(after)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
            && let Some(close_end) = html[after..].find('>')
        {
            return Some(after + close_end + 1);
        }
        search_from = after;
    }
    Some(html.len())
}

fn find_tag_end(html: &str, tag_start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = tag_start + 1;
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

struct ParsedAttr<'a> {
    name: &'a str,
    val_start: usize,
    val_end: usize,
    val: &'a str,
}

fn rewrite_form_open_tag(tag: &str, token: &str) -> String {
    let attrs = parse_tag_attrs(tag);
    let is_post = attrs.iter().any(|a| {
        a.name.eq_ignore_ascii_case("method") && a.val.trim().eq_ignore_ascii_case("post")
    });
    if !is_post {
        return tag.to_owned();
    }

    if let Some(action_attr) = attrs.iter().find(|a| a.name.eq_ignore_ascii_case("action")) {
        // Never leak the CSRF token into cross-origin or non-relative form actions.
        if !is_same_origin_form_action(action_attr.val) {
            return tag.to_owned();
        }
        let new_action = append_csrf_query_param(action_attr.val, token);
        let mut out = String::with_capacity(tag.len() + token.len() + 16);
        out.push_str(&tag[..action_attr.val_start]);
        out.push_str(&new_action);
        out.push_str(&tag[action_attr.val_end..]);
        out
    } else {
        // Form has no explicit `action` attribute; insert `action="?_csrf=<token>"` before `>` or `/>`.
        let insert_pos = if tag.ends_with("/>") {
            tag.len() - 2
        } else {
            tag.len() - 1
        };
        let mut out = String::with_capacity(tag.len() + token.len() + 24);
        out.push_str(&tag[..insert_pos]);
        out.push_str(" action=\"?_csrf=");
        out.push_str(token);
        out.push('"');
        out.push_str(&tag[insert_pos..]);
        out
    }
}

/// Returns `true` only when `action` is empty or a same-origin relative URL
/// (never `http://`, `https://`, `//host`, `/\host`, or another scheme).
fn is_same_origin_form_action(action: &str) -> bool {
    let trimmed = action.trim();
    if trimmed.is_empty() || trimmed.starts_with('?') || trimmed.starts_with('#') {
        return true;
    }
    if trimmed.starts_with('/') {
        return !trimmed.starts_with("//") && !trimmed.starts_with("/\\");
    }
    // Reject any scheme (colon appearing before `/`, `?`, or `#`) or leading backslash.
    if trimmed.starts_with('\\') {
        return false;
    }
    let first_delim = trimmed.find(['/', '?', '#']).unwrap_or(trimmed.len());
    !trimmed[..first_delim].contains(':')
}

fn parse_tag_attrs(tag: &str) -> Vec<ParsedAttr<'_>> {
    let bytes = tag.as_bytes();
    let len = bytes.len();
    let mut i = 1usize; // skip '<'
    while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/' {
        i += 1;
    }

    let mut attrs = Vec::new();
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
        let name = &tag[name_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                let val_end = i;
                if i < len {
                    i += 1;
                }
                attrs.push(ParsedAttr {
                    name,
                    val_start,
                    val_end,
                    val: &tag[val_start..val_end],
                });
            } else {
                let val_start = i;
                while i < len
                    && !bytes[i].is_ascii_whitespace()
                    && bytes[i] != b'>'
                    && !(bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'>'))
                {
                    i += 1;
                }
                let val_end = i;
                attrs.push(ParsedAttr {
                    name,
                    val_start,
                    val_end,
                    val: &tag[val_start..val_end],
                });
            }
        }
    }
    attrs
}

fn append_csrf_query_param(action: &str, token: &str) -> String {
    let (base, fragment) = match action.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (action, None),
    };

    // Avoid duplicating `_csrf` if already present.
    if let Some((_, q)) = base.split_once('?')
        && q.split(['&', ';'])
            .map(|p| p.trim_start_matches("amp;"))
            .any(|p| p.starts_with("_csrf="))
    {
        return action.to_owned();
    }

    let sep = if base.contains('?') { "&amp;" } else { "?" };
    let mut out = String::with_capacity(action.len() + token.len() + 16);
    out.push_str(base);
    out.push_str(sep);
    out.push_str("_csrf=");
    out.push_str(token);
    if let Some(frag) = fragment {
        out.push('#');
        out.push_str(frag);
    }
    out
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

/// Constant-time byte-slice equality check (zero `unsafe`).
#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = if a.len() == b.len() { 0u8 } else { 1u8 };
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let ba = a.get(i).copied().unwrap_or(0);
        let bb = b.get(i).copied().unwrap_or(0);
        diff |= ba ^ bb;
    }
    diff == 0
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_16(hex: &str) -> Option<[u8; 16]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (idx, chunk) in bytes.chunks_exact(2).enumerate() {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out[idx] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Test helper fetching a valid `(pergamon_csrf=<nonce>, <token>)` pair from `GET /`.
#[cfg(test)]
pub(crate) async fn fetch_test_csrf(addr: std::net::SocketAddr) -> (String, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    let mut stream = TcpStream::connect(addr)
        .await
        .expect("connect to server for csrf");
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write csrf GET");
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .await
        .expect("read csrf response");

    let split_pos = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header separator");
    let head = std::str::from_utf8(&buf[..split_pos]).expect("utf-8 headers");
    let body = std::str::from_utf8(&buf[split_pos + 4..]).expect("utf-8 body");

    let cookie_pair = head
        .split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .filter(|(k, _)| k.trim().eq_ignore_ascii_case("set-cookie"))
        .map(|(_, v)| v.trim())
        .find_map(|v| {
            let pair = v.split(';').next()?.trim();
            pair.starts_with("pergamon_csrf=").then(|| pair.to_owned())
        })
        .expect("pergamon_csrf Set-Cookie header");

    let marker = "<meta name=\"csrf-token\" content=\"";
    let start = body
        .find(marker)
        .map(|i| i + marker.len())
        .expect("csrf-token meta tag");
    let end = body[start..].find('"').expect("closing quote");
    let token = body[start..start + end].to_owned();

    (cookie_pair, token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::middleware;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[test]
    fn csrf_token_generation_and_constant_time_verification() {
        let state = SecurityState::new_with_secret([7u8; 32], Some("top-secret-42".to_owned()));
        let nonce = state.generate_nonce();
        assert_eq!(nonce.len(), 32);
        let tok1 = state.token_for_nonce(&nonce).expect("valid nonce");
        let tok2 = state.token_for_nonce(&nonce).expect("deterministic token");
        assert_eq!(tok1, tok2);
        assert_eq!(tok1.len(), 64);
        assert!(state.token_for_nonce("not-hex").is_none());
        assert!(state.token_for_nonce("abcd").is_none());

        assert!(constant_time_eq(b"hello", b"hello"));
        assert!(!constant_time_eq(b"hello", b"hellp"));
        assert!(!constant_time_eq(b"hello", b"hell"));

        assert!(state.verify_admin_token_value("top-secret-42"));
        assert!(!state.verify_admin_token_value("wrong"));
        assert!(!state.verify_admin_token_value(""));
        assert!(format!("{state:?}").contains("[REDACTED]"));
        assert!(!format!("{state:?}").contains("top-secret-42"));
    }

    #[test]
    fn url_authority_matches_host_handles_ports_and_case() {
        assert!(url_authority_matches_host(
            "http://localhost",
            "localhost",
            true
        ));
        assert!(url_authority_matches_host(
            "http://LOCALHOST:80",
            "localhost",
            true
        ));
        assert!(url_authority_matches_host(
            "http://127.0.0.1:8080",
            "127.0.0.1:8080",
            true
        ));
        assert!(url_authority_matches_host(
            "https://pergamon.local:443/read/a/b",
            "pergamon.local",
            false
        ));
        assert!(!url_authority_matches_host(
            "http://evil.example",
            "localhost",
            true
        ));
        assert!(!url_authority_matches_host(
            "http://localhost:9000",
            "localhost:8080",
            true
        ));
        assert!(!url_authority_matches_host("null", "localhost", true));
        assert!(!url_authority_matches_host(
            "http://localhost/path",
            "localhost",
            true
        ));
    }

    #[test]
    fn rewrite_html_with_csrf_handles_keeper_script_external_forms_textarea_and_bare_lt() {
        let html = r#"<!DOCTYPE html>
<html>
<head><title>Test <form method="post" action="/in-title"></title></head>
<body>
  <p>if x < 'a' then compare</p>
  <form action="/search" method="get"><input name="q"></form>
  <form action="/notes/add" method="post"><button>Save</button></form>
  <form method="POST" action='/wiki/edit?tab=1#sec'><button>Edit</button></form>
  <form method="post"><button>Implicit</button></form>
  <form action="https://evil.example/steal" method="post"><button>Ext</button></form>
  <form action="//evil.example/steal" method="post"><button>ProtoRel</button></form>
  <textarea><form method="post" action="/inside-textarea"></form></textarea>
  <script>
    var meta = document.querySelector('meta[name="csrf-token"]');
    var s = '<form method="post" action="/fake"></form>';
  </script>
</body>
</html>"#;

        let out = rewrite_html_with_csrf(html, "abc123");
        // Must STILL inject <meta name="csrf-token"> inside <head> even though <script> mentions name="csrf-token"!
        let head_end = find_ascii_ci(&out, "</head>").expect("head end");
        assert!(
            out[..head_end].contains("<meta name=\"csrf-token\" content=\"abc123\">"),
            "meta csrf-token must be injected inside <head>"
        );
        // Bare `< 'a'` must not desync subsequent form rewriting!
        assert!(out.contains("action=\"/search\" method=\"get\""));
        assert!(out.contains("action=\"/notes/add?_csrf=abc123\" method=\"post\""));
        assert!(out.contains("method=\"POST\" action='/wiki/edit?tab=1&amp;_csrf=abc123#sec'"));
        assert!(out.contains("<form method=\"post\" action=\"?_csrf=abc123\">"));
        // External / protocol-relative form actions must NOT receive _csrf!
        assert!(out.contains("action=\"https://evil.example/steal\" method=\"post\""));
        assert!(out.contains("action=\"//evil.example/steal\" method=\"post\""));
        // Raw-text elements (<title>, <textarea>, <script>) must remain untouched!
        assert!(out.contains("action=\"/in-title\""));
        assert!(out.contains("action=\"/inside-textarea\""));
        assert!(out.contains("action=\"/fake\""));
    }

    #[test]
    fn validate_post_csrf_checks_all_duplicate_and_multi_headers() {
        let sec = SecurityState::new_with_secret([9u8; 32], None);
        let nonce = sec.generate_nonce();
        let token = sec.token_for_nonce(&nonce).expect("token");

        let mut valid_headers = HeaderMap::new();
        valid_headers.insert(header::HOST, HeaderValue::from_static("localhost:8080"));
        valid_headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://localhost:8080"),
        );
        valid_headers.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        valid_headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("pergamon_csrf={nonce}")).unwrap(),
        );
        valid_headers.insert(CSRF_HEADER_NAME, HeaderValue::from_str(&token).unwrap());
        assert!(validate_post_csrf(&sec, &valid_headers, None).is_ok());

        // Query param `_csrf` also works without X-CSRF-Token header.
        let mut query_headers = valid_headers.clone();
        query_headers.remove(CSRF_HEADER_NAME);
        assert!(
            validate_post_csrf(&sec, &query_headers, Some(&format!("foo=1&_csrf={token}"))).is_ok()
        );

        // Second cross-site Sec-Fetch-Site header rejected even when first is same-origin.
        let mut multi_sfs = valid_headers.clone();
        multi_sfs.append("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(validate_post_csrf(&sec, &multi_sfs, None).is_err());

        // Duplicate Origin header rejected.
        let mut dup_origin = valid_headers.clone();
        dup_origin.append(
            header::ORIGIN,
            HeaderValue::from_static("http://evil.example"),
        );
        assert!(validate_post_csrf(&sec, &dup_origin, None).is_err());

        // Duplicate Host header rejected.
        let mut dup_host = valid_headers.clone();
        dup_host.append(header::HOST, HeaderValue::from_static("evil.example"));
        assert!(validate_post_csrf(&sec, &dup_host, None).is_err());

        // Null Origin rejected.
        let mut null_origin = valid_headers.clone();
        null_origin.insert(header::ORIGIN, HeaderValue::from_static("null"));
        assert!(validate_post_csrf(&sec, &null_origin, None).is_err());

        // Second mismatched Referer header rejected when Origin is absent.
        let mut multi_referer = valid_headers.clone();
        multi_referer.remove(header::ORIGIN);
        multi_referer.append(
            header::REFERER,
            HeaderValue::from_static("http://localhost:8080/page"),
        );
        multi_referer.append(
            header::REFERER,
            HeaderValue::from_static("http://evil.example/attack"),
        );
        assert!(validate_post_csrf(&sec, &multi_referer, None).is_err());

        // Bad token rejected.
        let mut bad_tok = valid_headers.clone();
        bad_tok.insert(CSRF_HEADER_NAME, HeaderValue::from_static("0000"));
        assert!(validate_post_csrf(&sec, &bad_tok, None).is_err());
    }

    #[tokio::test]
    async fn head_requests_preserve_content_length_and_unsafe_methods_require_csrf() {
        let sec = Arc::new(SecurityState::new_with_secret([3u8; 32], None));
        let app = Router::new()
            .route(
                "/page",
                get(|| async {
                    axum::response::Html("<html><head></head><body><p>Hello</p></body></html>")
                })
                .put(|| async { "updated" })
                .delete(|| async { "deleted" }),
            )
            .layer(middleware::from_fn(security_middleware))
            .layer(Extension(sec));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let send = |raw: &'static str| async move {
            let mut s = TcpStream::connect(addr).await.expect("connect");
            s.write_all(raw.as_bytes()).await.expect("write");
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.expect("read");
            String::from_utf8(buf).expect("utf-8")
        };

        let head_resp =
            send("HEAD /page HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await;
        assert!(head_resp.starts_with("HTTP/1.1 200 OK"));
        let (head_hdrs, head_body) = head_resp.split_once("\r\n\r\n").expect("split");
        assert!(head_body.is_empty(), "HEAD response must have empty body");
        let content_len: usize = head_hdrs
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())
                    .flatten()
            })
            .expect("HEAD content-length header");
        assert!(
            content_len > 0,
            "HEAD must preserve non-zero original Content-Length, got {content_len}"
        );

        // PUT and DELETE without CSRF must fail with 403 Forbidden.
        let put_resp = send("PUT /page HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        assert!(put_resp.starts_with("HTTP/1.1 403 Forbidden"));

        let del_resp = send("DELETE /page HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        assert!(del_resp.starts_with("HTTP/1.1 403 Forbidden"));

        server.abort();
    }

    #[test]
    fn sanitize_same_origin_redirect_rejects_non_ascii_and_open_redirects() {
        assert_eq!(
            sanitize_same_origin_redirect("/notes?tab=1#top", "/"),
            "/notes?tab=1#top"
        );
        assert_eq!(sanitize_same_origin_redirect("/café", "/"), "/");
        assert_eq!(sanitize_same_origin_redirect("/\\evil.example", "/"), "/");
        assert_eq!(sanitize_same_origin_redirect("//evil.example", "/"), "/");
        assert_eq!(
            sanitize_same_origin_redirect("https://evil.example", "/"),
            "/"
        );
        assert_eq!(
            sanitize_same_origin_redirect("/ok\r\nSet-Cookie: a=1", "/"),
            "/"
        );
        assert_eq!(sanitize_same_origin_redirect("/ok\\path", "/"), "/");
        assert_eq!(sanitize_same_origin_redirect("/ok\x7f", "/"), "/");
        assert_eq!(sanitize_same_origin_redirect("   ", "/"), "/");
    }

    #[test]
    fn admin_cookie_has_root_path_and_csp_blocks_unsafe_inline_scripts() {
        let sec = SecurityState::new_with_secret([1u8; 32], Some("secret".to_owned()));
        let set_cookie = sec
            .build_admin_set_cookie()
            .expect("admin set-cookie")
            .to_str()
            .expect("utf8")
            .to_owned();
        assert!(set_cookie.contains("Path=/;"));
        assert!(!set_cookie.contains("Path=/admin"));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));

        let clear_cookie = SecurityState::build_admin_clear_cookie()
            .to_str()
            .expect("utf8")
            .to_owned();
        assert!(clear_cookie.contains("Path=/;"));
        assert!(!clear_cookie.contains("Path=/admin"));

        assert!(DEFAULT_HTML_CSP.contains("script-src 'self'"));
        assert!(!DEFAULT_HTML_CSP.contains("script-src 'self' 'unsafe-inline'"));
    }

    #[test]
    fn admin_auth_limiter_blocks_after_repeated_failures_and_resets_on_success() {
        let sec = SecurityState::new_with_secret([2u8; 32], Some("correct-horse".to_owned()));
        let mut bad_headers = HeaderMap::new();
        bad_headers.insert(ADMIN_TOKEN_HEADER, HeaderValue::from_static("wrong-token"));

        let mut good_headers = HeaderMap::new();
        good_headers.insert(ADMIN_TOKEN_HEADER, HeaderValue::from_static("correct-horse"));

        assert!(!sec.is_admin_authenticated(&bad_headers));
        assert!(!sec.is_admin_rate_limited());
        assert!(!sec.is_admin_authenticated(&bad_headers));
        assert!(!sec.is_admin_rate_limited());
        // 3rd consecutive failure engages cooldown.
        assert!(!sec.is_admin_authenticated(&bad_headers));
        assert!(sec.is_admin_rate_limited());
        // Even valid credentials are rejected while in cooldown.
        assert!(!sec.is_admin_authenticated(&good_headers));

        sec.record_admin_auth_success();
        assert!(!sec.is_admin_rate_limited());
        assert!(sec.is_admin_authenticated(&good_headers));
    }
}

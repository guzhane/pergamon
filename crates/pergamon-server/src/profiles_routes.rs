//! Optional local profile management routes and session cookie helpers.

use std::io::ErrorKind;
use std::sync::Arc;

use askama::Template;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use serde::Deserialize;

use pergamon_core::error::PergamonError;
use pergamon_core::library::Profile;

use crate::routes::{AppState, theme_from_headers};
use crate::theme::Theme;

/// Cookie name holding the raw local session token (stored hashed in `library.db`).
pub const SESSION_COOKIE_NAME: &str = "pergamon_session";

/// Session cookie lifetime: 30 days in seconds.
const SESSION_COOKIE_MAX_AGE_SECS: u64 = 2_592_000;

/// Returns the sub-router for local profile management.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/profiles", get(profiles_page_handler))
        .route("/profiles/create", post(profiles_create_handler))
        .route("/profiles/login", post(profiles_login_handler))
        .route("/profiles/logout", post(profiles_logout_handler))
}

/// Extracts all non-empty `pergamon_session` cookie values across every `Cookie` header.
pub fn session_tokens_from_headers(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|h| h.split(';'))
        .filter_map(|pair| pair.split_once('='))
        .filter(|(name, _)| name.trim() == SESSION_COOKIE_NAME)
        .filter_map(|(_, value)| {
            let trimmed = value.trim().trim_matches('"');
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        })
        .collect()
}

/// Resolves the first active local profile from any `pergamon_session` cookie in `headers`.
///
/// Returns `None` for anonymous readers or expired/invalid session cookies.
pub fn current_profile(state: &AppState, headers: &HeaderMap) -> Option<Profile> {
    for token in session_tokens_from_headers(headers) {
        match state.library.get_session_profile(&token) {
            Ok(Some(profile)) => return Some(profile),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(error = %err, "failed to resolve profile session");
            }
        }
    }
    None
}

/// Convenience helper returning the active profile's display name for header navigation.
pub fn active_profile_name(state: &AppState, headers: &HeaderMap) -> Option<String> {
    current_profile(state, headers).map(|p| p.display_name)
}

#[derive(Template)]
#[template(path = "profiles.html")]
struct ProfilesTemplate {
    theme: Theme,
    active_profile: Option<String>,
    keeper_available: bool,
    current: Option<Profile>,
    profiles: Vec<Profile>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct CreateProfileForm {
    username: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    pin: String,
}

#[derive(Deserialize)]
struct LoginProfileForm {
    username: String,
    #[serde(default)]
    pin: String,
}

async fn profiles_page_handler(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    render_profiles_page(&state, &headers, StatusCode::OK, None).await
}

async fn profiles_create_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<CreateProfileForm>,
) -> Response {
    let state_bg = Arc::clone(&state);
    let headers_bg = headers.clone();
    let username = form.username;
    let display_name = form.display_name;
    let pin = form.pin;

    let create_res = tokio::task::spawn_blocking(move || {
        let pin_opt = (!pin.is_empty()).then_some(pin.as_str());
        let profile = state_bg
            .library
            .create_profile(&username, &display_name, pin_opt)?;
        let token = state_bg.library.create_session(&profile.profile_id)?;
        revoke_existing_sessions(&state_bg, &headers_bg);
        Ok::<_, PergamonError>(token)
    })
    .await;

    match create_res {
        Ok(Ok(token)) => redirect_with_session_cookie("/profiles", &token),
        Ok(Err(err)) => {
            let (status, message) = classify_profile_create_error(&err);
            render_profiles_page(&state, &headers, status, Some(message)).await
        }
        Err(err) => {
            tracing::error!(error = %err, "profile creation task panicked");
            render_profiles_page(
                &state,
                &headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("Could not create profile due to an internal error.".to_owned()),
            )
            .await
        }
    }
}

async fn profiles_login_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<LoginProfileForm>,
) -> Response {
    let state_bg = Arc::clone(&state);
    let headers_bg = headers.clone();
    let username = form.username;
    let pin = form.pin;

    let auth_res = tokio::task::spawn_blocking(move || {
        let pin_opt = (!pin.is_empty()).then_some(pin.as_str());
        match state_bg.library.authenticate_profile(&username, pin_opt)? {
            Some(profile) => {
                let token = state_bg.library.create_session(&profile.profile_id)?;
                revoke_existing_sessions(&state_bg, &headers_bg);
                Ok::<_, PergamonError>(Some(token))
            }
            None => Ok(None),
        }
    })
    .await;

    match auth_res {
        Ok(Ok(Some(token))) => redirect_with_session_cookie("/profiles", &token),
        Ok(Ok(None)) => {
            render_profiles_page(
                &state,
                &headers,
                StatusCode::UNAUTHORIZED,
                Some("Invalid username or PIN.".to_owned()),
            )
            .await
        }
        Ok(Err(PergamonError::Io(io_err))) if io_err.kind() == ErrorKind::PermissionDenied => {
            render_profiles_page(
                &state,
                &headers,
                StatusCode::TOO_MANY_REQUESTS,
                Some(io_err.to_string()),
            )
            .await
        }
        Ok(Err(err)) => {
            tracing::error!(error = %err, "profile authentication failed");
            render_profiles_page(
                &state,
                &headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("Authentication failed due to an internal error.".to_owned()),
            )
            .await
        }
        Err(err) => {
            tracing::error!(error = %err, "profile authentication task panicked");
            render_profiles_page(
                &state,
                &headers,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("Authentication failed due to an internal error.".to_owned()),
            )
            .await
        }
    }
}

async fn profiles_logout_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let state_bg = Arc::clone(&state);
    let _ = tokio::task::spawn_blocking(move || {
        revoke_existing_sessions(&state_bg, &headers);
    })
    .await;

    let mut response = Redirect::to("/profiles").into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("pergamon_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"),
    );
    response
}

fn revoke_existing_sessions(state: &AppState, headers: &HeaderMap) {
    for token in session_tokens_from_headers(headers) {
        if let Err(err) = state.library.delete_session(&token) {
            tracing::warn!(error = %err, "failed to revoke existing session");
        }
    }
}

fn redirect_with_session_cookie(target: &str, token: &str) -> Response {
    let mut response = Redirect::to(target).into_response();
    let cookie = format!(
        "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_COOKIE_MAX_AGE_SECS}"
    );
    if let Ok(cookie_val) = HeaderValue::from_str(&cookie) {
        response
            .headers_mut()
            .insert(header::SET_COOKIE, cookie_val);
    }
    response
}

async fn render_profiles_page(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    status: StatusCode,
    error: Option<String>,
) -> Response {
    let theme = theme_from_headers(headers);
    let keeper_available = state.keeper.is_available().await;
    let state_bg = Arc::clone(state);
    let headers_bg = headers.clone();

    let (current, profiles) = tokio::task::spawn_blocking(move || {
        let current = current_profile(&state_bg, &headers_bg);
        let profiles = match state_bg.library.list_profiles() {
            Ok(list) => list,
            Err(err) => {
                tracing::error!(error = %err, "failed to list local profiles");
                Vec::new()
            }
        };
        (current, profiles)
    })
    .await
    .unwrap_or((None, Vec::new()));

    let active_profile = current.as_ref().map(|p| p.display_name.clone());

    let tmpl = ProfilesTemplate {
        theme,
        active_profile,
        keeper_available,
        current,
        profiles,
        error,
    };

    match tmpl.render() {
        Ok(html) => (status, Html(html)).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "profiles template render failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

fn classify_profile_create_error(err: &PergamonError) -> (StatusCode, String) {
    match err {
        PergamonError::Io(io_err) if io_err.kind() == ErrorKind::AlreadyExists => (
            StatusCode::CONFLICT,
            "That username is already taken. Choose a different username.".to_owned(),
        ),
        PergamonError::Io(io_err) if io_err.kind() == ErrorKind::InvalidInput => {
            (StatusCode::BAD_REQUEST, io_err.to_string())
        }
        _ => {
            tracing::error!(error = %err, "failed to create local profile");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not create profile due to an internal error.".to_owned(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_token_extraction_handles_multiple_cookies_headers_and_quotes() {
        let mut headers = HeaderMap::new();
        assert!(session_tokens_from_headers(&headers).is_empty());

        headers.append(
            header::COOKIE,
            HeaderValue::from_static("pergamon_theme=dark; pergamon_session=\"tok123\"; other=1"),
        );
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("pergamon_session=tok456; pergamon_session="),
        );
        assert_eq!(
            session_tokens_from_headers(&headers),
            vec!["tok123".to_owned(), "tok456".to_owned()]
        );

        let mut empty = HeaderMap::new();
        empty.insert(
            header::COOKIE,
            HeaderValue::from_static("pergamon_session=; pergamon_theme=eink"),
        );
        assert!(session_tokens_from_headers(&empty).is_empty());
    }
}

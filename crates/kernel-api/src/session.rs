//! Staff session HTTP: sign in, probe, and sign out.
//!
//! The cookie is an opaque lookup key. The kernel stores a digest of that
//! token. Responses never echo the token, the password, or a permission list.

use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use cookie::{Cookie, SameSite};
use kernel::{KernelError, load_session, login, logout};
use serde::{Deserialize, Serialize};
use tracing::{instrument, warn};

use crate::health::AppState;

const SESSION_COOKIE: &str = "ecomrust_session";

#[derive(Debug, Deserialize)]
pub(crate) struct LoginBody {
    email: String,
    password: String,
}

/// Account behind the current session. Permission keys are not included.
#[derive(Debug, Serialize)]
struct SessionView {
    user_id: String,
    email: String,
}

/// `POST /v1/session` — staff sign-in.
///
/// A matching password returns 204 and `Set-Cookie`. A failed check returns
/// 401 with an empty body and no cookie.
#[instrument(skip(state, body))]
pub async fn login_route(State(state): State<AppState>, Json(body): Json<LoginBody>) -> Response {
    match login(state.store(), &body.email, &body.password).await {
        Ok(issued) => with_cookie(
            StatusCode::NO_CONTENT,
            session_cookie(
                &encode_hex(issued.as_bytes()),
                state.session_cookie_secure(),
            ),
        ),
        Err(err) if err.is_invalid_credentials() => empty(StatusCode::UNAUTHORIZED),
        Err(_) => {
            warn!("staff login failed");
            empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// `GET /v1/session` — the signed-in account id and email.
#[instrument(skip(state, headers))]
pub async fn whoami(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(token) = token_from_headers(&headers) else {
        return empty(StatusCode::UNAUTHORIZED);
    };
    match load_session(state.store(), &token).await {
        Ok(subject) => (
            StatusCode::OK,
            Json(SessionView {
                user_id: subject.user_id.to_string(),
                email: subject.email,
            }),
        )
            .into_response(),
        Err(err) => session_error(err, "session probe failed"),
    }
}

/// `DELETE /v1/session` — revoke the presented session.
///
/// Success is 204 plus a cleared cookie. A missing or already-revoked cookie
/// is 401 and does not set a cookie.
#[instrument(skip(state, headers))]
pub async fn logout_route(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(token) = token_from_headers(&headers) else {
        return empty(StatusCode::UNAUTHORIZED);
    };
    match logout(state.store(), &token).await {
        Ok(()) => with_cookie(
            StatusCode::NO_CONTENT,
            clearing_cookie(state.session_cookie_secure()),
        ),
        Err(err) => session_error(err, "session logout failed"),
    }
}

fn session_error(err: KernelError, message: &'static str) -> Response {
    if err.is_not_found() {
        empty(StatusCode::UNAUTHORIZED)
    } else {
        warn!("{message}");
        empty(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

fn session_cookie(token: &str, secure: bool) -> Cookie<'static> {
    Cookie::build((SESSION_COOKIE, token.to_owned()))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(secure)
        .path("/")
        .build()
}

fn clearing_cookie(secure: bool) -> Cookie<'static> {
    Cookie::build((SESSION_COOKIE, ""))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(secure)
        .path("/")
        .max_age(cookie::time::Duration::ZERO)
        .build()
}

fn with_cookie(status: StatusCode, cookie: Cookie<'_>) -> Response {
    let mut response = empty(status);
    match HeaderValue::from_str(&cookie.to_string()) {
        Ok(value) => {
            response.headers_mut().insert(SET_COOKIE, value);
            response
        }
        Err(_) => {
            warn!("session cookie could not be written");
            empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn empty(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}

pub(crate) fn token_from_headers(headers: &HeaderMap) -> Option<Vec<u8>> {
    let raw = headers.get(COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let Ok(parsed) = Cookie::parse(part.trim()) else {
            continue;
        };
        if parsed.name() == SESSION_COOKIE {
            return decode_hex(parsed.value());
        }
    }
    None
}

fn encode_hex(raw: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(raw.len() * 2);
    for byte in raw {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(value: &str) -> Option<Vec<u8>> {
    if value.len() != 64 {
        return None;
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(32);
    let mut index = 0;
    while index < bytes.len() {
        let hi = hex_value(bytes[index])?;
        let lo = hex_value(bytes[index + 1])?;
        out.push((hi << 4) | lo);
        index += 2;
    }
    Some(out)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

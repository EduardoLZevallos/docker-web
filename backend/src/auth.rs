//! Password authentication and revocable in-memory browser sessions.
use std::{
    collections::HashMap,
    str::FromStr,
    sync::OnceLock,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use actix_web::{
    HttpRequest, HttpResponse,
    cookie::{Cookie, SameSite},
    http::header,
    web,
};
use argon2::{Argon2, PasswordVerifier, password_hash::phc::PasswordHash};
use rand::Rng;
use serde::Deserialize;

use crate::config::{Auth, Config};

const COOKIE_NAME: &str = "docker_web_session";
static VERIFY_SLOTS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
#[derive(Clone)]
pub struct Sessions {
    tokens: Arc<Mutex<HashMap<String, Instant>>>,
    attempts: Arc<Mutex<HashMap<String, Instant>>>,
}
impl Default for Sessions {
    fn default() -> Self {
        Self {
            tokens: Arc::new(Mutex::new(HashMap::new())),
            attempts: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

#[derive(Deserialize)]
pub struct Credentials {
    password: String,
}

pub async fn status(
    config: web::Data<Config>,
    request: HttpRequest,
    sessions: web::Data<Sessions>,
) -> HttpResponse {
    let enabled = config.auth.is_some();
    let authenticated = !enabled || session_valid(&request, &sessions);
    let expires_in_seconds = request.cookie(COOKIE_NAME).and_then(|cookie| {
        sessions
            .tokens
            .lock()
            .ok()?
            .get(cookie.value())
            .map(|expiry| {
                let remaining = expiry.saturating_duration_since(Instant::now());
                remaining
                    .as_secs()
                    .saturating_add(u64::from(remaining.subsec_nanos() > 0))
            })
    });
    HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(serde_json::json!({"enabled": enabled, "authenticated": authenticated, "expires_in_seconds": expires_in_seconds}))
}

pub async fn login(
    config: web::Data<Config>,
    sessions: web::Data<Sessions>,
    body: web::Json<Credentials>,
    request: HttpRequest,
) -> HttpResponse {
    let Some(auth) = &config.auth else {
        return auth_response(HttpResponse::Ok()).finish();
    };
    if !same_origin(&request, auth.public_origin.as_deref()) {
        return auth_response(HttpResponse::Forbidden()).finish();
    }
    let key = request
        .peer_addr()
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    let now = Instant::now();
    {
        let Ok(mut attempts) = sessions.attempts.lock() else {
            return auth_response(HttpResponse::InternalServerError()).finish();
        };
        attempts.retain(|_, expires| *expires > now);
        if attempts.contains_key(&key) || (attempts.len() >= 4096 && !attempts.contains_key(&key)) {
            return auth_response(HttpResponse::TooManyRequests()).finish();
        }
        attempts.insert(
            key.clone(),
            now + Duration::from_secs(auth.login_throttle_seconds),
        );
    }
    let auth = auth.clone();
    let verify_auth = auth.clone();
    let password = body.password.clone();
    let permit = match VERIFY_SLOTS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(4)))
        .clone()
        .try_acquire_owned()
    {
        Ok(permit) => permit,
        Err(_) => return auth_response(HttpResponse::TooManyRequests()).finish(),
    };
    let Ok(ok) = web::block(move || {
        let _permit = permit;
        verify(&verify_auth, &password)
    })
    .await
    else {
        return auth_response(HttpResponse::InternalServerError()).finish();
    };
    if !ok {
        return auth_response(HttpResponse::Unauthorized()).finish();
    }
    if let Ok(mut attempts) = sessions.attempts.lock() {
        attempts.remove(&key);
    }
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let token = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    if let Ok(mut tokens) = sessions.tokens.lock() {
        tokens.retain(|_, expires| *expires > now);
        if let Some(old) = request.cookie(COOKIE_NAME) {
            tokens.remove(old.value());
        }
        if tokens.len() >= 10_000 {
            return auth_response(HttpResponse::ServiceUnavailable()).finish();
        }
        tokens.insert(
            token.clone(),
            now + Duration::from_secs(auth.session_ttl_seconds),
        );
    } else {
        return auth_response(HttpResponse::InternalServerError()).finish();
    }
    let cookie = session_cookie(&token, &auth, false);
    auth_response(HttpResponse::NoContent())
        .cookie(cookie)
        .finish()
}

pub async fn logout(request: HttpRequest, sessions: web::Data<Sessions>) -> HttpResponse {
    let config = request.app_data::<web::Data<Config>>();
    let public_origin = config
        .and_then(|value| value.auth.as_ref())
        .and_then(|auth| auth.public_origin.as_deref());
    if !same_origin(&request, public_origin) {
        return auth_response(HttpResponse::Forbidden()).finish();
    }
    if let Some(cookie) = request.cookie(COOKIE_NAME)
        && let Ok(mut state) = sessions.tokens.lock()
    {
        state.remove(cookie.value());
    }
    let mut response = auth_response(HttpResponse::NoContent());
    if let Some(auth) = config.and_then(|value| value.auth.as_ref()) {
        response.cookie(session_cookie("", auth, true));
    }
    response.finish()
}

pub async fn require_session(
    request: actix_web::dev::ServiceRequest,
    next: actix_web::middleware::Next<impl actix_web::body::MessageBody + 'static>,
) -> actix_web::Result<actix_web::dev::ServiceResponse<impl actix_web::body::MessageBody>> {
    let (Some(config), Some(sessions)) = (
        request.app_data::<web::Data<Config>>(),
        request.app_data::<web::Data<Sessions>>(),
    ) else {
        return Ok(
            request.into_response(auth_response(HttpResponse::InternalServerError()).finish())
        );
    };
    if matches!(
        request.path(),
        "/api/health" | "/api/auth/status" | "/api/auth/login" | "/api/auth/logout"
    ) {
        let mut response = next.call(request).await?.map_into_boxed_body();
        response.response_mut().headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        return Ok(response);
    }
    if config.auth.is_some() && !session_valid(request.request(), sessions) {
        return Ok(request.into_response(
            auth_response(HttpResponse::Unauthorized())
                .json(serde_json::json!({"error": "authentication required"})),
        ));
    }
    let mut response = next.call(request).await?.map_into_boxed_body();
    response.response_mut().headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

pub(crate) fn session_valid(request: &HttpRequest, sessions: &Sessions) -> bool {
    let Some(cookie) = request
        .cookie(COOKIE_NAME)
        .filter(|cookie| canonical_token(cookie.value()))
    else {
        return false;
    };
    let Ok(mut map) = sessions.tokens.lock() else {
        return false;
    };
    map.retain(|_, expires| *expires > Instant::now());
    map.contains_key(cookie.value())
}

/// Copy a validated session token for long-lived stream tasks.
pub(crate) fn session_token(request: &HttpRequest) -> Option<String> {
    request
        .cookie(COOKIE_NAME)
        .map(|cookie| cookie.value().to_owned())
}

/// Check a copied session token without retaining an Actix request in a worker.
pub(crate) fn session_token_valid(token: &str, sessions: &Sessions) -> bool {
    if !canonical_token(token) {
        return false;
    }
    let Ok(mut map) = sessions.tokens.lock() else {
        return false;
    };
    map.retain(|_, expires| *expires > Instant::now());
    map.contains_key(token)
}
fn same_origin(request: &HttpRequest, configured_origin: Option<&str>) -> bool {
    let Some(origin) = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Ok(origin) = url::Url::parse(origin) else {
        return false;
    };
    if !matches!(origin.scheme(), "http" | "https")
        || origin.host_str().is_none()
        || !matches!(origin.path(), "/" | "")
        || origin.query().is_some()
        || origin.fragment().is_some()
        || !origin.username().is_empty()
        || origin.password().is_some()
    {
        return false;
    }
    let Some(host) = request
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Ok(authority) = actix_web::http::uri::Authority::from_str(host) else {
        return false;
    };
    let scheme = configured_origin
        .and_then(|value| {
            url::Url::parse(value)
                .ok()
                .map(|parsed| parsed.scheme().to_owned())
        })
        .unwrap_or_else(|| request.connection_info().scheme().to_owned());
    if !matches!(scheme.as_str(), "http" | "https") || origin.scheme() != scheme {
        return false;
    }
    let expected_port = authority.port_u16().or_else(|| {
        if scheme == "https" {
            Some(443)
        } else {
            Some(80)
        }
    });
    let authority_matches = origin
        .host_str()
        .is_some_and(|origin_host| origin_host.eq_ignore_ascii_case(authority.host()))
        && origin.port_or_known_default() == expected_port;
    authority_matches
        && configured_origin
            .map(|configured| {
                url::Url::parse(configured)
                    .is_ok_and(|expected| expected.origin() == origin.origin())
            })
            .unwrap_or(true)
}
fn verify(auth: &Auth, password: &str) -> bool {
    if let Some(hash) = &auth.password_hash {
        return PasswordHash::new(hash).ok().is_some_and(|parsed| {
            Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        });
    }
    auth.password_secret
        .as_ref()
        .is_some_and(|expected| constant_time_eq(password.as_bytes(), expected.as_bytes()))
}
fn canonical_token(token: &str) -> bool {
    token.len() == 64
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
fn auth_response(mut builder: actix_web::HttpResponseBuilder) -> actix_web::HttpResponseBuilder {
    builder.insert_header((header::CACHE_CONTROL, "no-store"));
    builder
}
fn session_cookie(value: &str, auth: &Auth, expired: bool) -> Cookie<'static> {
    Cookie::build(COOKIE_NAME, value.to_owned())
        .path("/")
        .http_only(true)
        .secure(auth.secure_cookie)
        .same_site(match auth.cookie_same_site.to_ascii_lowercase().as_str() {
            "lax" => SameSite::Lax,
            "none" => SameSite::None,
            _ => SameSite::Strict,
        })
        .max_age(actix_web::cookie::time::Duration::seconds(if expired {
            0
        } else {
            auth.session_ttl_seconds as i64
        }))
        .finish()
}
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

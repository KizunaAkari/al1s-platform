use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::{no_store, reply, require_admin};

const COOKIE: &str = "al1s_admin";
const TTL: Duration = Duration::from_secs(8 * 60 * 60);
const LOGIN_WINDOW: Duration = Duration::from_secs(60);

pub struct AdminSessions {
    password: [u8; 32],
    configured: bool,
    secure: bool,
    cors_origins: Vec<String>,
    state: Mutex<Sessions>,
}

#[derive(Default)]
struct Sessions {
    tokens: HashMap<[u8; 32], Instant>,
    attempts: VecDeque<(Option<std::net::IpAddr>, Instant, u8)>,
}

impl AdminSessions {
    pub fn new(password: &str, secure: bool, cors_origins: Vec<String>) -> Self {
        Self {
            password: hash(password),
            configured: password.chars().count() >= 12,
            secure,
            cors_origins,
            state: Mutex::new(Sessions::default()),
        }
    }

    fn login(&self, password: &str, peer: Option<std::net::IpAddr>) -> Result<String, StatusCode> {
        let mut state = self.state.lock().expect("admin session lock");
        let now = Instant::now();
        let (since, count) = state
            .attempts
            .iter()
            .position(|a| a.0 == peer)
            .and_then(|index| state.attempts.remove(index))
            .filter(|a| now.duration_since(a.1) < LOGIN_WINDOW)
            .map(|a| (a.1, a.2))
            .unwrap_or((now, 0));
        state
            .attempts
            .push_back((peer, since, count.saturating_add(1)));
        if state.attempts.len() > 1024 {
            state.attempts.pop_front();
        }
        if count >= 5 {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        if !self.configured {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        if !bool::from(self.password.ct_eq(&hash(password))) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let mut random = [0_u8; 32];
        getrandom::fill(&mut random).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let token = URL_SAFE_NO_PAD.encode(random);
        state.tokens.retain(|_, expiry| *expiry > now);
        if state.tokens.len() >= 32 {
            let oldest = state
                .tokens
                .iter()
                .min_by_key(|(_, expiry)| *expiry)
                .map(|(key, _)| *key);
            if let Some(key) = oldest {
                state.tokens.remove(&key);
            }
        }
        state.tokens.insert(hash(&token), now + TTL);
        Ok(token)
    }

    pub(super) fn valid(&self, token: &str) -> bool {
        self.state
            .lock()
            .expect("admin session lock")
            .tokens
            .get(&hash(token))
            .is_some_and(|expiry| *expiry > Instant::now())
    }

    pub(super) fn csrf(&self, headers: &HeaderMap, uri: &Uri) -> bool {
        if headers.get("x-al1s-csrf").is_none_or(|v| v != "1") {
            return false;
        }
        let Some(origin) = headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()) else {
            return !headers.contains_key(header::ORIGIN);
        };
        if origin.is_empty() || self.cors_origins.iter().any(|allowed| origin == allowed) {
            return true;
        }
        let authority = uri
            .authority()
            .map(|a| a.as_str())
            .or_else(|| headers.get(header::HOST).and_then(|v| v.to_str().ok()));
        authority.is_some_and(|host| {
            let scheme = uri.scheme_str().unwrap_or("http");
            origin == format!("{scheme}://{host}")
        })
    }
}

fn hash(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

pub(super) fn cookie(headers: &HeaderMap) -> &str {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .filter(|(name, _)| *name == COOKIE)
        .map(|(_, token)| token)
        .last()
        .unwrap_or_default()
}

pub(super) fn error(status: StatusCode, code: &str) -> Response {
    reply(status, json!({"code": code, "message": code}))
}

#[derive(Deserialize)]
struct Login {
    password: String,
}

async fn login(
    State(admin): State<Arc<AdminSessions>>,
    connection: Option<Extension<ConnectInfo<SocketAddr>>>,
    uri: Uri,
    headers: HeaderMap,
    input: Result<Json<Login>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if !admin.csrf(&headers, &uri) {
        return error(StatusCode::FORBIDDEN, "admin_csrf_rejected");
    }
    let Ok(Json(input)) = input else {
        return no_store(StatusCode::UNPROCESSABLE_ENTITY.into_response());
    };
    if !(1..=4096).contains(&input.password.chars().count()) {
        return no_store(StatusCode::UNPROCESSABLE_ENTITY.into_response());
    }
    let peer = connection.map(|Extension(ConnectInfo(addr))| addr.ip());
    let token = match admin.login(&input.password, peer) {
        Ok(token) => token,
        Err(StatusCode::UNAUTHORIZED) => {
            return error(StatusCode::UNAUTHORIZED, "admin_login_failed");
        }
        Err(status) => return error(status, "admin_login_unavailable"),
    };
    let secure = if admin.secure { "; Secure" } else { "" };
    let mut response = reply(StatusCode::OK, json!({"authenticated": true}));
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&format!(
            "{COOKIE}={token}; Max-Age={}; HttpOnly; SameSite=Strict; Path=/api/v1{secure}",
            TTL.as_secs()
        ))
        .expect("URL-safe token forms valid cookie"),
    );
    response
}

async fn session(State(admin): State<Arc<AdminSessions>>, headers: HeaderMap) -> Response {
    match require_admin(&admin, &headers) {
        Ok(()) => reply(StatusCode::OK, json!({"authenticated": true})),
        Err(response) => response,
    }
}

async fn logout(State(admin): State<Arc<AdminSessions>>, uri: Uri, headers: HeaderMap) -> Response {
    if !admin.csrf(&headers, &uri) {
        return error(StatusCode::FORBIDDEN, "admin_csrf_rejected");
    }
    if let Err(response) = require_admin(&admin, &headers) {
        return response;
    }
    admin
        .state
        .lock()
        .expect("admin session lock")
        .tokens
        .remove(&hash(cookie(&headers)));
    let mut response = no_store(StatusCode::NO_CONTENT.into_response());
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("al1s_admin=; Path=/api/v1; Max-Age=0"),
    );
    response
}

pub(super) fn router(admin: Arc<AdminSessions>) -> Router {
    Router::new()
        .route("/api/v1/auth/login", post(login))
        .route("/api/v1/auth/session", get(session))
        .route("/api/v1/auth/logout", post(logout))
        .with_state(admin)
}

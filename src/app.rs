use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde_json::json;
use sqlx::PgPool;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};
use tower_http::trace::TraceLayer;

use crate::auth::google::GoogleOauth;
use crate::config::Config;
use crate::error::{AppError, ErrorCode};
use crate::events::Events;
use crate::graphql::{self, ErrorRenderer, build_schema, negotiate_locale};
use crate::i18n::I18n;
use crate::mail::MailQueue;
use crate::permissions::PermissionCache;
use crate::request::{RequestId, assign_request_id, client_ip, peer_ip};
use crate::storage::Storage;
use crate::{auth, health, rest, seo, storage};

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: PgPool,
    pub i18n: Arc<I18n>,
    pub mail: Arc<dyn MailQueue>,
    pub storage: Arc<dyn Storage>,
    pub permissions: PermissionCache,
    pub events: Events,
    pub throttle: Throttle,
    pub http: reqwest::Client,
    pub google: Option<GoogleOauth>,
}

impl AppState {
    pub fn new(
        config: Config,
        db: PgPool,
        i18n: I18n,
        mail: Arc<dyn MailQueue>,
        storage: Arc<dyn Storage>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default();
        Self {
            events: Events::new(config.jwt_access.clone()),
            throttle: Throttle::new(config.throttle.limit, config.throttle.ttl),
            google: config.google_oauth.clone().map(GoogleOauth::new),
            config: Arc::new(config),
            db,
            i18n: Arc::new(i18n),
            mail,
            storage,
            permissions: PermissionCache::default(),
            http,
        }
    }
}

/// Who sent the request: the address `trust proxy` resolves to, and the user agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientInfo {
    pub ip: Option<String>,
    pub user_agent: Option<String>,
}

impl ClientInfo {
    pub fn from_parts(parts: &Parts, trust_proxy: u32) -> Self {
        Self {
            ip: client_ip(peer_ip(parts), &parts.headers, trust_proxy),
            user_agent: parts
                .headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
        }
    }
}

impl FromRequestParts<AppState> for ClientInfo {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self::from_parts(parts, state.config.trust_proxy))
    }
}

/// (client address, path) → (window start, requests in the window)
type Hits = HashMap<(String, String), (Instant, u32)>;

/// A fixed-window request limit per client address and path.
#[derive(Clone)]
pub struct Throttle {
    limit: u32,
    window: Duration,
    hits: Arc<Mutex<Hits>>,
}

pub struct Verdict {
    pub allowed: bool,
    pub limit: u32,
    pub remaining: u32,
    pub reset: Duration,
}

impl Throttle {
    pub fn new(limit: u32, window: Duration) -> Self {
        Self {
            limit,
            window,
            hits: Arc::default(),
        }
    }

    pub fn check(&self, client: &str, path: &str) -> Verdict {
        let now = Instant::now();
        let mut hits = self
            .hits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if hits.len() > 10_000 {
            hits.retain(|_, (start, _)| now.duration_since(*start) < self.window);
        }
        let entry = hits
            .entry((client.to_owned(), path.to_owned()))
            .or_insert((now, 0));
        if now.duration_since(entry.0) >= self.window {
            *entry = (now, 0);
        }
        entry.1 = entry.1.saturating_add(1);
        Verdict {
            allowed: entry.1 <= self.limit,
            limit: self.limit,
            remaining: self.limit.saturating_sub(entry.1),
            reset: self.window.saturating_sub(now.duration_since(entry.0)),
        }
    }
}

pub fn router(state: AppState) -> Router {
    let schema = build_schema(!state.config.is_production());
    let prefix = state.config.prefix_path();

    let api = Router::new()
        .route("/", get(root))
        .route("/health", get(health::check))
        .route("/graphql", get(graphql::get_handler).post(graphql::handler))
        .nest("/auth", auth::rest::routes())
        .nest("/files", storage::rest::routes())
        .merge(seo::routes());

    let app = if prefix.is_empty() {
        api
    } else {
        Router::new().nest(&prefix, api)
    };

    app.fallback(not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            rest::render_errors,
        ))
        .layer(Extension(schema))
        .layer(CatchPanicLayer::custom(internal_error))
        .layer(CompressionLayer::new())
        .layer(middleware::from_fn_with_state(state.clone(), csrf))
        .layer(middleware::from_fn_with_state(state.clone(), throttle))
        .layer(state.events.layer())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_headers,
        ))
        .layer(cors(&state.config.cors_origins))
        .layer(TraceLayer::new_for_http())
        .layer(middleware::from_fn(assign_request_id))
        .with_state(state)
}

/// Same body Nest sends for unknown routes.
async fn not_found(
    method: Method,
    uri: Uri,
    Extension(RequestId(request_id)): Extension<RequestId>,
) -> Response {
    let body = json!({
        "message": format!("Cannot {method} {}", uri.path()),
        "error": "Not Found",
        "statusCode": 404,
        "requestId": request_id,
    });
    (StatusCode::NOT_FOUND, Json(body)).into_response()
}

fn internal_error(panic: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let reason = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("unknown panic");
    tracing::error!(panic = reason, "request handler panicked");

    let body = json!({ "statusCode": 500, "message": "Internal server error", "code": "INTERNAL_SERVER_ERROR" });
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

async fn root() -> &'static str {
    "HOORAY you have reached the backend"
}

fn cors(origins: &[String]) -> CorsLayer {
    let origins = origins
        .iter()
        .filter_map(|o| match HeaderValue::from_str(o) {
            Ok(value) => Some(value),
            Err(_) => {
                tracing::warn!(origin = %o, "ignoring CORS origin that is not a valid header value");
                None
            }
        })
        .collect::<Vec<_>>();

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_credentials(true)
        .allow_methods([
            Method::GET,
            Method::HEAD,
            Method::PUT,
            Method::PATCH,
            Method::POST,
            Method::DELETE,
        ])
        .allow_headers(AllowHeaders::mirror_request())
}

const PRODUCTION_CSP: &str = "default-src 'self';base-uri 'self';font-src 'self' https: data:;\
form-action 'self';frame-ancestors 'self';img-src 'self' data:;object-src 'none';script-src 'self';\
script-src-attr 'none';style-src 'self' https: 'unsafe-inline';upgrade-insecure-requests";

/// GraphiQL loads its scripts and styles from a CDN.
const DEVELOPMENT_CSP: &str = "default-src 'self';base-uri 'self';font-src 'self' https: data:;\
form-action 'self';frame-ancestors 'self';img-src 'self' data: https:;object-src 'none';\
script-src 'self' https: 'unsafe-inline';script-src-attr 'none';style-src 'self' https: 'unsafe-inline';\
connect-src 'self' ws: wss: https:;upgrade-insecure-requests";

/// The headers helmet sets by default.
async fn security_headers(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let csp = if state.config.is_production() {
        PRODUCTION_CSP
    } else {
        DEVELOPMENT_CSP
    };
    let headers = response.headers_mut();
    let defaults: [(&str, &str); 12] = [
        ("content-security-policy", csp),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
        ("origin-agent-cluster", "?1"),
        ("referrer-policy", "no-referrer"),
        (
            "strict-transport-security",
            "max-age=31536000; includeSubDomains",
        ),
        ("x-content-type-options", "nosniff"),
        ("x-dns-prefetch-control", "off"),
        ("x-download-options", "noopen"),
        ("x-frame-options", "SAMEORIGIN"),
        ("x-permitted-cross-domain-policies", "none"),
        ("x-xss-protection", "0"),
    ];
    for (name, value) in defaults {
        headers
            .entry(HeaderName::from_static(name))
            .or_insert(HeaderValue::from_static(value));
    }
    response
}

/// Cookie-authenticated, state-changing REST calls are refused: browsers
/// send cookies cross-site, bearer tokens they do not. GraphQL and the auth
/// routes (guarded by the SameSite refresh cookie) are exempt, as in NestJS.
async fn csrf(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let safe = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    let prefix = state.config.prefix_path();
    let Some(rest) = request.uri().path().strip_prefix(prefix.as_str()) else {
        return next.run(request).await;
    };
    let exempt = rest == "/graphql"
        || rest.starts_with("/auth/")
        || auth::bearer_token(request.headers()).is_some();
    if safe || exempt {
        return next.run(request).await;
    }
    let body = json!({ "statusCode": 403, "message": "Invalid CSRF token", "code": "FORBIDDEN" });
    (StatusCode::FORBIDDEN, Json(body)).into_response()
}

async fn throttle(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let client = ClientInfo::from_parts(&parts, state.config.trust_proxy)
        .ip
        .unwrap_or_else(|| "unknown".to_owned());
    let verdict = state.throttle.check(&client, parts.uri.path());
    let headers = rate_headers(&verdict);

    let mut response = if verdict.allowed {
        next.run(Request::from_parts(parts, body)).await
    } else {
        tracing::warn!("Rate limit hit: {client} {}", parts.uri.path());
        too_many_requests(&state, &parts, &verdict)
    };
    response.headers_mut().extend(headers);
    response
}

fn rate_headers(verdict: &Verdict) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let reset = verdict.reset.as_secs().max(1);
    for (name, value) in [
        ("x-ratelimit-limit", u64::from(verdict.limit)),
        ("x-ratelimit-remaining", u64::from(verdict.remaining)),
        ("x-ratelimit-reset", reset),
    ] {
        headers.insert(HeaderName::from_static(name), HeaderValue::from(value));
    }
    if !verdict.allowed {
        headers.insert(header::RETRY_AFTER, HeaderValue::from(reset));
    }
    headers
}

/// GraphQL clients get a GraphQL error they already know how to read; REST
/// clients get the usual error body.
fn too_many_requests(state: &AppState, parts: &Parts, verdict: &Verdict) -> Response {
    let error = AppError::new(ErrorCode::TooManyRequests).details(
        json!({ "retryAfterSeconds": verdict.reset.as_secs().max(1), "limit": verdict.limit }),
    );
    let request_id = parts
        .extensions
        .get::<RequestId>()
        .map(|r| r.0.clone())
        .unwrap_or_default();
    let locale = negotiate_locale(&state.i18n, &auth::Auth::Anonymous, &parts.headers);
    let renderer = ErrorRenderer {
        i18n: &state.i18n,
        locale: &locale,
        request_id: &request_id,
        expose_debug: !state.config.is_production(),
    };
    let extensions = renderer.app_error(&error);
    let body = if parts.uri.path().ends_with("/graphql") {
        json!({
            "data": null,
            "errors": [{ "message": extensions["message"], "extensions": extensions }],
        })
    } else {
        let mut body = json!({
            "statusCode": 429,
            "error": "Too Many Requests",
            "message": extensions["message"],
        });
        for key in ["code", "messageKey", "details", "requestId"] {
            if let Some(value) = extensions.get(key) {
                body[key] = value.clone();
            }
        }
        body
    };
    (StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttles_per_client_and_path() {
        let throttle = Throttle::new(2, Duration::from_secs(60));
        assert!(throttle.check("a", "/x").allowed);
        let second = throttle.check("a", "/x");
        assert!(second.allowed);
        assert_eq!(second.remaining, 0);
        assert!(!throttle.check("a", "/x").allowed);
        assert!(throttle.check("a", "/y").allowed);
        assert!(throttle.check("b", "/x").allowed);
    }

    #[test]
    fn starts_a_new_window_once_the_old_one_ends() {
        let throttle = Throttle::new(1, Duration::from_millis(20));
        assert!(throttle.check("a", "/x").allowed);
        assert!(!throttle.check("a", "/x").allowed);
        std::thread::sleep(Duration::from_millis(25));
        assert!(throttle.check("a", "/x").allowed);
    }
}

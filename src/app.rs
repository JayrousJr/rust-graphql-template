use std::sync::Arc;
use std::time::Duration;

use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde_json::json;
use sqlx::PgPool;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};

use crate::auth::google::GoogleOauth;
use crate::config::Config;
use crate::events::Events;
use crate::graphql::{self, build_schema};
use crate::i18n::I18n;
use crate::mail::MailQueue;
use crate::permissions::PermissionCache;
use crate::rate_limit::{MemoryRateStore, RateLimiter, RateStore};
use crate::request::{RequestId, assign_request_id, client_ip, peer_ip};
use crate::storage::Storage;
use crate::{app_version, auth, health, openapi, rest, seo, storage};
use sentry::integrations::tower::NewSentryLayer;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: PgPool,
    pub i18n: Arc<I18n>,
    pub mail: Arc<dyn MailQueue>,
    pub storage: Arc<dyn Storage>,
    pub permissions: PermissionCache,
    pub events: Events,
    pub rate_limits: RateLimiter,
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
            rate_limits: RateLimiter::new(
                config.rate_limit.clone(),
                Arc::new(MemoryRateStore::default()),
            ),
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

    /// Counters live in this process by default; production shares them
    /// across replicas through Redis.
    #[must_use]
    pub fn with_rate_store(mut self, store: Arc<dyn RateStore>) -> Self {
        self.rate_limits = RateLimiter::new(self.config.rate_limit.clone(), store);
        self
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

pub fn router(state: AppState) -> Router {
    let schema = build_schema(!state.config.is_production());
    let prefix = state.config.prefix_path();

    let api = Router::new()
        .route("/", get(root))
        .route("/health", get(health::check))
        .route("/graphql", get(graphql::get_handler).post(graphql::handler))
        .nest("/auth", auth::rest::routes(&state))
        .nest("/files", storage::rest::routes())
        .merge(seo::routes())
        .merge(app_version::routes());

    let mut app = if prefix.is_empty() {
        api
    } else {
        Router::new().nest(&prefix, api)
    };
    if state.config.swagger_enabled {
        app = app.merge(openapi::routes(&prefix));
    }

    app.fallback(not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            rest::render_errors,
        ))
        .layer(Extension(schema))
        .layer(CatchPanicLayer::custom(internal_error))
        .layer(CompressionLayer::new())
        .layer(middleware::from_fn_with_state(state.clone(), csrf))
        .layer(state.events.layer())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_headers,
        ))
        .layer(cors(&state.config.cors_origins))
        .layer(middleware::from_fn(assign_request_id))
        .layer(NewSentryLayer::<Request>::new_from_top())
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

/// Apollo Sandbox loads its script from a CDN and runs in an iframe from
/// sandbox.embed.apollographql.com.
const DEVELOPMENT_CSP: &str = "default-src 'self';base-uri 'self';font-src 'self' https: data:;\
form-action 'self';frame-ancestors 'self';img-src 'self' data: https:;object-src 'none';\
script-src 'self' https: 'unsafe-inline';script-src-attr 'none';style-src 'self' https: 'unsafe-inline';\
frame-src 'self' https://sandbox.embed.apollographql.com;connect-src 'self' ws: wss: https:;upgrade-insecure-requests";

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

mod errors;
mod loaders;

use std::sync::Arc;
use std::time::Instant;

use async_graphql::dataloader::DataLoader;
use async_graphql::extensions::{
    Extension, ExtensionContext, ExtensionFactory, NextResolve, ResolveInfo,
};
use async_graphql::http::ALL_WEBSOCKET_PROTOCOLS;
use async_graphql::{Context, Data, MergedObject, Object, Schema, ServerResult, Value};
use async_graphql_axum::{GraphQLProtocol, GraphQLRequest, GraphQLResponse, GraphQLWebSocket};
use axum::Extension as AxumExtension;
use axum::extract::State;
use axum::extract::ws::{WebSocketUpgrade, rejection::WebSocketUpgradeRejection};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};

pub use errors::ErrorRenderer;
pub use loaders::{DbLoader, FileById, RoleById, RolePermissions, UserPermissions};

use crate::app::{AppState, ClientInfo};
use crate::app_version::AppVersionQuery;
use crate::auth::{Auth, AuthMutation, AuthQuery, CurrentUser};
use crate::campaigns::{CampaignsMutation, CampaignsQuery};
use crate::content::{ContentMutation, ContentQuery};
use crate::error::{AppError, AppResult};
use crate::events::EventsSubscription;
use crate::i18n::I18n;
use crate::newsletter::{NewsletterMutation, NewsletterQuery};
use crate::notifications::{NotificationsMutation, NotificationsQuery};
use crate::permissions::PermissionsQuery;
use crate::rate_limit::{Caller, Tier, Verdict};
use crate::request::RequestId;
use crate::roles::{RolesMutation, RolesQuery};
use crate::seo::{SeoMutation, SeoQuery};
use crate::storage::{StorageMutation, StorageQuery};
use crate::users::{UsersMutation, UsersQuery};
use crate::visitors::{VisitorsMutation, VisitorsQuery};

type ProtocolRejection = <GraphQLProtocol as axum::extract::FromRequestParts<AppState>>::Rejection;

pub type AppSchema = Schema<Query, Mutation, EventsSubscription>;

#[derive(MergedObject, Default)]
pub struct Query(
    LocaleQuery,
    AuthQuery,
    UsersQuery,
    RolesQuery,
    PermissionsQuery,
    StorageQuery,
    NotificationsQuery,
    NewsletterQuery,
    CampaignsQuery,
    ContentQuery,
    SeoQuery,
    VisitorsQuery,
    AppVersionQuery,
);

#[derive(MergedObject, Default)]
pub struct Mutation(
    AuthMutation,
    UsersMutation,
    RolesMutation,
    StorageMutation,
    NotificationsMutation,
    NewsletterMutation,
    CampaignsMutation,
    ContentMutation,
    SeoMutation,
    VisitorsMutation,
);

pub fn build_schema(introspection: bool) -> AppSchema {
    let builder = Schema::build(Query::default(), Mutation::default(), EventsSubscription)
        .extension(OperationLog);
    if introspection {
        builder.finish()
    } else {
        builder.disable_introspection().finish()
    }
}

/// Everything a resolver may need about the request it serves.
#[derive(Debug, Clone)]
pub struct RequestMeta {
    pub request_id: String,
    pub locale: String,
    pub auth: Auth,
    pub client: ClientInfo,
}

impl RequestMeta {
    pub fn user(&self) -> Option<&CurrentUser> {
        match &self.auth {
            Auth::User(user) => Some(user),
            _ => None,
        }
    }
}

/// Shorthands for the data every resolver reaches for.
pub trait CtxExt {
    fn state(&self) -> &AppState;
    fn meta(&self) -> &RequestMeta;
    fn loader(&self) -> &DataLoader<DbLoader>;

    /// The signed-in user, or UNAUTHENTICATED saying why there is none.
    fn user(&self) -> AppResult<&CurrentUser> {
        self.meta().auth.user()
    }

    /// Like NestJS `@RequirePermission(permission, roles)`: a user whose role is
    /// listed passes outright, anyone else needs the permission.
    fn require(
        &self,
        permission: &'static str,
        roles: &'static [&'static str],
    ) -> impl std::future::Future<Output = AppResult<&CurrentUser>> + Send
    where
        Self: Sync,
    {
        async move {
            let user = self.user()?;
            if roles.contains(&user.role.as_str()) {
                return Ok(user);
            }
            let state = self.state();
            let granted = state.permissions.effective(&state.db, user.id).await?;
            if granted.contains(permission) {
                Ok(user)
            } else {
                Err(AppError::forbidden()
                    .message("errors.missing_permission")
                    .arg("permission", permission)
                    .details(serde_json::json!({ "requiredPermission": permission })))
            }
        }
    }

    /// Counts this call against a rate limit tier, failing with a 429 once
    /// the caller is over it. The response carries the X-RateLimit headers.
    fn rate_limit(
        &self,
        tier: Tier,
        action: &str,
        email: Option<&str>,
    ) -> impl std::future::Future<Output = AppResult<()>> + Send
    where
        Self: Sync,
    {
        async move {
            let meta = self.meta();
            let user = meta.user().map(|u| u.unique_id.as_str());
            let email = email
                .filter(|_| user.is_none())
                .map(|e| e.trim().to_lowercase());
            let caller = Caller {
                ip: meta.client.ip.as_deref(),
                user,
                email: email.as_deref(),
            };
            let (verdict, result) =
                match self.state().rate_limits.check(tier, action, &caller).await {
                    Ok(verdict) => (verdict, Ok(())),
                    Err(blocked) => (Some(blocked.verdict), Err(blocked.error)),
                };
            if let Some(verdict) = verdict {
                self.set_headers(&verdict);
            }
            result
        }
    }

    fn set_headers(&self, verdict: &Verdict);

    /// Translates a key into the request's language.
    fn t(&self, key: &str) -> String {
        self.state().i18n.translate(&self.meta().locale, key, &[])
    }
}

impl CtxExt for Context<'_> {
    fn state(&self) -> &AppState {
        self.data_unchecked::<AppState>()
    }

    fn meta(&self) -> &RequestMeta {
        self.data_unchecked::<RequestMeta>()
    }

    fn loader(&self) -> &DataLoader<DbLoader> {
        self.data_unchecked::<DataLoader<DbLoader>>()
    }

    fn set_headers(&self, verdict: &Verdict) {
        for (name, value) in verdict.headers() {
            self.insert_http_header(name, value);
        }
    }
}

/// The signed-in user's preferred language wins, then `x-lang`, then
/// `Accept-Language`, as in the NestJS template.
pub fn negotiate_locale(i18n: &I18n, auth: &Auth, headers: &HeaderMap) -> String {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let preferred = match auth {
        Auth::User(user) => Some(user.preferred_locale.as_str()),
        _ => None,
    };
    let accept = header(header::ACCEPT_LANGUAGE.as_str());
    match preferred {
        Some(locale) if i18n.supports(locale) => i18n.negotiate(Some(locale), accept),
        _ => i18n.negotiate(header("x-lang"), accept),
    }
}

fn request_data(state: &AppState, meta: RequestMeta) -> Data {
    let mut data = Data::default();
    data.insert(state.clone());
    data.insert(meta);
    data.insert(DataLoader::new(
        DbLoader::new(state.db.clone()),
        tokio::spawn,
    ));
    data
}

pub async fn handler(
    State(state): State<AppState>,
    AxumExtension(schema): AxumExtension<AppSchema>,
    AxumExtension(RequestId(request_id)): AxumExtension<RequestId>,
    client: ClientInfo,
    headers: HeaderMap,
    request: GraphQLRequest,
) -> GraphQLResponse {
    let auth = Auth::from_headers(&state, &headers).await;
    let locale = negotiate_locale(&state.i18n, &auth, &headers);
    let meta = RequestMeta {
        request_id,
        locale,
        auth,
        client,
    };

    let mut request = request.into_inner();
    if let Some(name) = &request.operation_name {
        crate::request::set_operation(name);
    }
    request.data = request_data(&state, meta.clone());
    let mut response = schema.execute(request).await;

    let renderer = ErrorRenderer {
        i18n: &state.i18n,
        locale: &meta.locale,
        request_id: &meta.request_id,
        expose_debug: !state.config.is_production(),
    };
    for error in &mut response.errors {
        renderer.render(error);
    }
    response.into()
}

/// GET: a GraphQL-over-WebSocket upgrade for subscriptions, or Apollo Sandbox
/// outside production.
pub async fn get_handler(
    State(state): State<AppState>,
    AxumExtension(schema): AxumExtension<AppSchema>,
    AxumExtension(RequestId(request_id)): AxumExtension<RequestId>,
    client: ClientInfo,
    headers: HeaderMap,
    protocol: Result<GraphQLProtocol, ProtocolRejection>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    match (upgrade, protocol.ok()) {
        (Ok(upgrade), Some(protocol)) => {
            let auth = Auth::from_headers(&state, &headers).await;
            let locale = negotiate_locale(&state.i18n, &auth, &headers);
            let data = request_data(
                &state,
                RequestMeta {
                    request_id,
                    locale,
                    auth,
                    client,
                },
            );
            upgrade
                .protocols(ALL_WEBSOCKET_PROTOCOLS)
                .on_upgrade(move |socket| {
                    GraphQLWebSocket::new(socket, schema, protocol)
                        .with_data(data)
                        .serve()
                })
        }
        _ if !state.config.is_production() => {
            let endpoint = format!("{}/graphql", state.config.prefix_path());
            Html(apollo_sandbox(&endpoint)).into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Apollo Sandbox, the same IDE the NestJS template serves. Its iframe hands
/// each request back to this page, so queries stay same-origin and need no CORS.
fn apollo_sandbox(endpoint: &str) -> String {
    let endpoint = serde_json::to_string(endpoint).unwrap_or_else(|_| "\"/graphql\"".into());
    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Apollo Sandbox</title>
<style>html, body {{ margin: 0; height: 100%; }} #sandbox {{ height: 100%; }}</style>
</head>
<body>
<div id="sandbox"></div>
<script src="https://embeddable-sandbox.cdn.apollographql.com/_latest/embeddable-sandbox.umd.production.min.js"></script>
<script>
  const endpoint = new URL({endpoint}, location.href).href;
  new window.EmbeddedSandbox({{
    target: "#sandbox",
    initialEndpoint: endpoint,
    initialSubscriptionEndpoint: endpoint.replace(/^http/, "ws"),
  }});
</script>
</body>
</html>
"##
    )
}

/// Logs every mutation, and queries slower than half a second, with who ran them.
struct OperationLog;

impl ExtensionFactory for OperationLog {
    fn create(&self) -> Arc<dyn Extension> {
        Arc::new(OperationLog)
    }
}

const SLOW_OPERATION_MS: u128 = 500;

#[async_trait::async_trait]
impl Extension for OperationLog {
    async fn resolve(
        &self,
        ctx: &ExtensionContext<'_>,
        info: ResolveInfo<'_>,
        next: NextResolve<'_>,
    ) -> ServerResult<Option<Value>> {
        if info.path_node.parent.is_some() {
            return next.run(ctx, info).await;
        }
        let started = Instant::now();
        let field = info.name.to_owned();
        let is_mutation = info.parent_type == "Mutation";
        let result = next.run(ctx, info).await;
        let elapsed = started.elapsed().as_millis();

        let actor = ctx
            .data_opt::<RequestMeta>()
            .and_then(RequestMeta::user)
            .map_or_else(
                || "anonymous".to_owned(),
                |u| format!("{} [{}]", u.email, u.role),
            );
        if is_mutation {
            tracing::info!(target: "graphql", "{field} — {actor} — {elapsed}ms");
        } else if elapsed >= SLOW_OPERATION_MS {
            tracing::warn!(target: "graphql", "{field} — {actor} — {elapsed}ms (slow)");
        }
        result
    }
}

#[derive(Default)]
pub struct LocaleQuery;

#[Object]
impl LocaleQuery {
    /// Returns the list of locales the backend supports
    async fn get_supported_locales(&self, ctx: &Context<'_>) -> Vec<String> {
        ctx.state().i18n.supported_locales()
    }
}

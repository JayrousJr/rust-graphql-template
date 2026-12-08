use axum::Router;
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::openapi::{OpenApi as Document, Server};
use utoipa::{Modify, OpenApi};
use utoipa_swagger_ui::SwaggerUi;

use crate::{app_version, auth, health, seo, storage};

/// The REST routes. GraphQL documents itself through introspection, so it is
/// left out; open `/<prefix>/graphql` in a browser for Apollo Sandbox.
#[derive(OpenApi)]
#[openapi(
    paths(
        health::check,
        app_version::version_status,
        auth::rest::register,
        auth::rest::login,
        auth::rest::refresh,
        auth::rest::logout,
        auth::rest::logout_all,
        auth::rest::verify_email,
        auth::rest::resend_verification,
        auth::rest::forgot_password,
        auth::rest::reset_password,
        auth::rest::change_password,
        auth::rest::list_sessions,
        auth::rest::revoke_session,
        auth::rest::google_start,
        auth::rest::google_callback,
        storage::rest::upload_one,
        storage::rest::upload_many,
        storage::rest::download,
        seo::sitemap,
        seo::robots,
    ),
    modifiers(&BearerAuth),
    tags(
        (name = "auth", description = "Accounts, tokens, sessions and passwords. \
            Log in, copy the accessToken, then press Authorize and paste it."),
        (name = "files", description = "Uploads and downloads"),
        (name = "app", description = "Status and the client update check"),
        (name = "seo", description = "Files for crawlers"),
    )
)]
struct ApiDoc;

struct BearerAuth;

impl Modify for BearerAuth {
    fn modify(&self, doc: &mut Document) {
        let components = doc.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearer",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("JWT")
                    .build(),
            ),
        );
    }
}

/// The OpenAPI document, with paths relative to the API prefix.
pub fn document(prefix: &str) -> Document {
    let mut doc = ApiDoc::openapi();
    doc.servers = Some(vec![Server::new(if prefix.is_empty() {
        "/"
    } else {
        prefix
    })]);
    doc
}

/// Swagger UI at `<prefix>/docs` and the raw document at `<prefix>/docs/openapi.json`.
pub fn routes<S: Clone + Send + Sync + 'static>(prefix: &str) -> Router<S> {
    SwaggerUi::new(format!("{prefix}/docs"))
        .url(format!("{prefix}/docs/openapi.json"), document(prefix))
        .into()
}

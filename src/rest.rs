use std::sync::Arc;

use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::app::AppState;
use crate::auth::Auth;
use crate::error::{AppError, AppResult, Message};
use crate::graphql::{ErrorRenderer, negotiate_locale};
use crate::request::RequestId;

/// A JSON body. Unlike `axum::Json`, a bad body fails with the field at
/// fault: missing, not allowed, or of the wrong type.
pub struct Body<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Body<T> {
    type Rejection = AppError;

    async fn from_request(req: Request, state: &S) -> AppResult<Self> {
        let bytes = bytes::Bytes::from_request(req, state).await.map_err(|e| {
            AppError::bad_input("errors.invalid_body").details(json!({ "reason": e.body_text() }))
        })?;
        parse_body(if bytes.is_empty() { b"{}" } else { &bytes }).map(Body)
    }
}

pub fn parse_body<T: DeserializeOwned>(bytes: &[u8]) -> AppResult<T> {
    let deserializer = &mut serde_json::Deserializer::from_slice(bytes);
    serde_path_to_error::deserialize(deserializer).map_err(|err| {
        let path = err.path().to_string();
        let reason = err.inner().to_string();
        let (field, rule) = if let Some(name) = between_backticks(&reason, "missing field `") {
            (join_path(&path, name), "isDefined")
        } else if let Some(name) = between_backticks(&reason, "unknown field `") {
            let field = if path.is_empty() || path == "." {
                name.to_owned()
            } else {
                path
            };
            (field, "notAllowed")
        } else if err.inner().is_syntax() || err.inner().is_eof() || path == "." {
            return AppError::bad_input("errors.invalid_body").details(json!({ "reason": reason }));
        } else {
            (path, "invalidType")
        };
        AppError::validation(Vec::new())
            .field(
                &field,
                Message::new(format!("validation.{rule}")).arg("property", &field),
            )
            .details(json!({ "reason": reason }))
    })
}

fn between_backticks<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(prefix)?;
    rest.split('`').next()
}

fn join_path(path: &str, name: &str) -> String {
    if path.is_empty() || path == "." {
        name.to_owned()
    } else {
        format!("{path}.{name}")
    }
}

/// The negotiated response language, for REST handlers that answer with text.
pub struct Locale(pub String);

impl FromRequestParts<AppState> for Locale {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(negotiate_locale(
            &state.i18n,
            &Auth::Anonymous,
            &parts.headers,
        )))
    }
}

/// A translated success message.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct MessageBody {
    pub message: String,
}

pub fn message(state: &AppState, locale: &Locale, key: &str) -> Json<MessageBody> {
    Json(MessageBody {
        message: state.i18n.translate(&locale.0, key, &[]),
    })
}

/// The body `render_errors` writes. Only `statusCode`, `message` and `error`
/// are always there.
#[derive(utoipa::ToSchema)]
#[schema(as = Error)]
#[allow(dead_code)]
pub struct ErrorBody {
    #[schema(rename = "statusCode", example = 400)]
    status_code: u16,
    /// In the caller's language.
    #[schema(example = "email must be an email")]
    message: String,
    /// The HTTP reason phrase.
    #[schema(example = "Bad Request")]
    error: String,
    #[schema(example = "BAD_USER_INPUT")]
    code: Option<String>,
    /// The translation key behind `message`.
    #[schema(rename = "messageKey", example = "errors.validation_failed")]
    message_key: Option<String>,
    /// One entry per invalid field: `field`, `messages`, `messageKeys`.
    errors: Option<Vec<Value>>,
    /// Values that help fix the request, such as the allowed file types.
    details: Option<Value>,
    #[schema(rename = "requestId")]
    request_id: Option<String>,
    /// The underlying failure; only outside production.
    debug: Option<Value>,
}

impl IntoResponse for AppError {
    /// The body is written by `render_errors`, which knows the request's
    /// language and id.
    fn into_response(self) -> Response {
        let status =
            StatusCode::from_u16(self.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut response = status.into_response();
        response.extensions_mut().insert(Arc::new(self));
        response
    }
}

/// REST error bodies keep the NestJS keys (`statusCode`, `message`, `error`)
/// and add the same detail GraphQL errors carry.
pub async fn render_errors(
    axum::extract::State(state): axum::extract::State<AppState>,
    Extension(RequestId(request_id)): Extension<RequestId>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Response {
    let response = next.run(request).await;
    let Some(error) = response.extensions().get::<Arc<AppError>>().cloned() else {
        return response;
    };
    let locale = negotiate_locale(&state.i18n, &Auth::Anonymous, &headers);
    let renderer = ErrorRenderer {
        i18n: &state.i18n,
        locale: &locale,
        request_id: &request_id,
        expose_debug: !state.config.is_production(),
    };
    let extensions = renderer.app_error(&error);
    let status = response.status();

    let mut body = json!({
        "statusCode": status.as_u16(),
        "message": extensions["message"],
        "error": status.canonical_reason().unwrap_or("Error"),
    });
    for key in [
        "code",
        "messageKey",
        "errors",
        "details",
        "requestId",
        "debug",
    ] {
        if let Some(value) = extensions.get(key) {
            body[key] = value.clone();
        }
    }
    let (mut parts, _) = response.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    parts.extensions.remove::<Arc<AppError>>();
    Response::from_parts(parts, axum::body::Body::from(body.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize, Debug)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    #[allow(dead_code)]
    struct Login {
        email: String,
        password: String,
    }

    fn field_and_key(body: &str) -> (String, String) {
        let err = parse_body::<Login>(body.as_bytes()).unwrap_err();
        let field = &err.fields[0];
        (field.field.clone(), field.messages[0].key.to_string())
    }

    #[test]
    fn names_the_field_at_fault() {
        assert_eq!(
            field_and_key(r#"{"email":"a@b.co"}"#),
            ("password".into(), "validation.isDefined".into())
        );
        assert_eq!(
            field_and_key(r#"{"email":"a@b.co","password":"x","admin":true}"#),
            ("admin".into(), "validation.notAllowed".into())
        );
        assert_eq!(
            field_and_key(r#"{"email":5,"password":"x"}"#),
            ("email".into(), "validation.invalidType".into())
        );
    }

    #[test]
    fn rejects_malformed_json_as_a_whole() {
        let err = parse_body::<Login>(b"{not json").unwrap_err();
        assert_eq!(err.message.key, "errors.invalid_body");
        assert!(err.fields.is_empty());
    }
}

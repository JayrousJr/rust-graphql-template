use async_graphql::{ServerError, Value as GqlValue};
use serde_json::{Value, json};

use crate::error::{AppError, ErrorCode};
use crate::i18n::I18n;

/// Turns every GraphQL error into the NestJS shape (`code`, `status`,
/// `message`, `errors`) plus what a client needs to act on it: `messageKey`,
/// `details`, `requestId`, and the cause chain outside production.
pub struct ErrorRenderer<'a> {
    pub i18n: &'a I18n,
    pub locale: &'a str,
    pub request_id: &'a str,
    pub expose_debug: bool,
}

impl ErrorRenderer<'_> {
    pub fn render(&self, error: &mut ServerError) {
        let extensions = if let Some(app) = error.source::<AppError>() {
            self.app_error(app)
        } else if error.source.is_none() && error.path.is_empty() {
            // Rejected before any resolver ran: syntax, unknown fields, wrong
            // argument types. async-graphql's own message says exactly what.
            json!({
                "code": "GRAPHQL_VALIDATION_FAILED",
                "status": 400,
                "message": error.message,
                "requestId": self.request_id,
            })
        } else {
            tracing::error!(error = %error.message, path = ?error.path, "unhandled resolver error");
            let mut ext = self.base(
                ErrorCode::InternalServerError,
                "errors.INTERNAL_SERVER_ERROR",
                &[],
            );
            if self.expose_debug {
                ext["debug"] = json!({ "causes": [error.message] });
            }
            ext
        };

        error.message = extensions["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let values = error.extensions.get_or_insert_with(Default::default);
        if let Value::Object(map) = extensions {
            for (key, value) in map {
                values.set(key, GqlValue::from_json(value).unwrap_or(GqlValue::Null));
            }
        }
    }

    pub fn app_error(&self, app: &AppError) -> Value {
        log(app);
        let args: Vec<(&str, &str)> = app
            .message
            .args
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let mut ext = self.base(app.code, &app.message.key, &args);

        if !app.fields.is_empty() {
            ext["errors"] = app
                .fields
                .iter()
                .map(|f| {
                    json!({
                        "field": f.field,
                        "messages": f.messages.iter().map(|m| m.translate(self.i18n, self.locale)).collect::<Vec<_>>(),
                        "messageKeys": f.messages.iter().map(|m| m.key.as_ref()).collect::<Vec<_>>(),
                    })
                })
                .collect();
        }
        if let Some(details) = &app.details {
            ext["details"] = details.clone();
        }
        let causes = app.cause_chain();
        if self.expose_debug && !causes.is_empty() {
            ext["debug"] = json!({ "causes": causes });
        }
        ext
    }

    fn base(&self, code: ErrorCode, key: &str, args: &[(&str, &str)]) -> Value {
        json!({
            "code": code.as_str(),
            "status": code.status(),
            "message": self.i18n.translate(self.locale, key, args),
            "messageKey": key,
            "requestId": self.request_id,
        })
    }
}

/// Server errors are logged at `error`, which also reports them to Sentry.
fn log(app: &AppError) {
    let status = app.code.status();
    if status >= 500 {
        tracing::error!(error = %app, status, "request failed");
        return;
    }
    if status == 401 || status == 403 {
        tracing::warn!(error = %app, status, "access denied");
    } else {
        tracing::debug!(error = %app, status, "request rejected");
    }
    crate::observability::report_client_error(app);
}

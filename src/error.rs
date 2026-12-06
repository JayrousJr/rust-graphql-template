use std::borrow::Cow;
use std::fmt;

use serde_json::{Value, json};
use sqlx::postgres::PgDatabaseError;

use crate::i18n::I18n;

/// Same codes and statuses the NestJS template sends in `extensions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    BadUserInput,
    Unauthenticated,
    Forbidden,
    NotFound,
    Conflict,
    PayloadTooLarge,
    UnprocessableEntity,
    TooManyRequests,
    InternalServerError,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadUserInput => "BAD_USER_INPUT",
            Self::Unauthenticated => "UNAUTHENTICATED",
            Self::Forbidden => "FORBIDDEN",
            Self::NotFound => "NOT_FOUND",
            Self::Conflict => "CONFLICT",
            Self::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
            Self::UnprocessableEntity => "UNPROCESSABLE_ENTITY",
            Self::TooManyRequests => "TOO_MANY_REQUESTS",
            Self::InternalServerError => "INTERNAL_SERVER_ERROR",
        }
    }

    pub fn status(self) -> u16 {
        match self {
            Self::BadUserInput => 400,
            Self::Unauthenticated => 401,
            Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::Conflict => 409,
            Self::PayloadTooLarge => 413,
            Self::UnprocessableEntity => 422,
            Self::TooManyRequests => 429,
            Self::InternalServerError => 500,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A translation key plus its placeholder values, translated only when the
/// error is sent, into the caller's language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub key: Cow<'static, str>,
    pub args: Vec<(String, String)>,
}

impl Message {
    pub fn new(key: impl Into<Cow<'static, str>>) -> Self {
        Self {
            key: key.into(),
            args: Vec::new(),
        }
    }

    pub fn arg(mut self, name: &str, value: impl fmt::Display) -> Self {
        self.args.push((name.to_owned(), value.to_string()));
        self
    }

    pub fn translate(&self, i18n: &I18n, locale: &str) -> String {
        let args: Vec<(&str, &str)> = self
            .args
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        i18n.translate(locale, &self.key, &args)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    pub field: String,
    pub messages: Vec<Message>,
}

/// Boxed so `Result<T, AppError>` stays one pointer wide on the happy path.
/// Clone because async-graphql may hand one error to several fields.
#[derive(Debug, Clone)]
pub struct AppError(Box<ErrorBody>);

#[derive(Debug, Clone)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: Message,
    pub fields: Vec<FieldError>,
    pub details: Option<Value>,
    pub source: Option<std::sync::Arc<dyn std::error::Error + Send + Sync>>,
}

impl std::ops::Deref for AppError {
    type Target = ErrorBody;

    fn deref(&self) -> &ErrorBody {
        &self.0
    }
}

impl std::ops::DerefMut for AppError {
    fn deref_mut(&mut self) -> &mut ErrorBody {
        &mut self.0
    }
}

impl std::error::Error for AppError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source.as_deref().map(|e| e as _)
    }
}

pub type AppResult<T> = Result<T, AppError>;

impl AppError {
    /// An error with the generic message for its code, e.g. `errors.FORBIDDEN`.
    pub fn new(code: ErrorCode) -> Self {
        Self(Box::new(ErrorBody {
            code,
            message: Message::new(format!("errors.{}", code.as_str())),
            fields: Vec::new(),
            details: None,
            source: None,
        }))
    }

    pub fn unauthenticated() -> Self {
        Self::new(ErrorCode::Unauthenticated)
    }

    pub fn forbidden() -> Self {
        Self::new(ErrorCode::Forbidden)
    }

    pub fn not_found(resource: &str, unique_id: impl fmt::Display) -> Self {
        Self::new(ErrorCode::NotFound)
            .message("errors.record_not_found")
            .details(json!({ "resource": resource, "uniqueId": unique_id.to_string() }))
    }

    pub fn conflict(key: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorCode::Conflict).message(key)
    }

    pub fn bad_input(key: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorCode::BadUserInput).message(key)
    }

    pub fn validation(fields: Vec<FieldError>) -> Self {
        let mut err = Self::new(ErrorCode::BadUserInput).message("validation.failed");
        err.fields = fields;
        err
    }

    pub fn internal(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self::new(ErrorCode::InternalServerError).caused_by(source)
    }

    pub fn message(mut self, key: impl Into<Cow<'static, str>>) -> Self {
        self.message = Message::new(key);
        self
    }

    pub fn arg(mut self, name: &str, value: impl fmt::Display) -> Self {
        self.message.args.push((name.to_owned(), value.to_string()));
        self
    }

    pub fn field(mut self, field: &str, message: Message) -> Self {
        match self.fields.iter_mut().find(|f| f.field == field) {
            Some(existing) => existing.messages.push(message),
            None => self.fields.push(FieldError {
                field: field.to_owned(),
                messages: vec![message],
            }),
        }
        self
    }

    /// Keeps the underlying failure for logs and non-production responses.
    pub fn caused_by(mut self, cause: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        self.source = Some(std::sync::Arc::from(cause.into()));
        self
    }

    pub fn details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// The full cause chain, for logs and non-production responses.
    pub fn cause_chain(&self) -> Vec<String> {
        let mut chain = Vec::new();
        let mut next = self
            .source
            .as_deref()
            .map(|e| e as &(dyn std::error::Error + 'static));
        while let Some(err) = next {
            chain.push(err.to_string());
            next = err.source();
        }
        chain
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.code, self.message.key)?;
        for cause in self.cause_chain() {
            write!(f, ": {cause}")?;
        }
        Ok(())
    }
}

/// Collects every invalid field before failing, so the client can fix all of
/// them in one round trip. Rules are keys in `validation.json`.
#[derive(Debug, Default)]
pub struct Validation(Vec<FieldError>);

impl Validation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check(&mut self, field: &str, valid: bool, rule: &str) -> &mut Self {
        self.check_with(field, valid, rule, &[])
    }

    pub fn check_with(
        &mut self,
        field: &str,
        valid: bool,
        rule: &str,
        args: &[(&str, &str)],
    ) -> &mut Self {
        if valid {
            return self;
        }
        let message = args.iter().fold(
            Message::new(format!("validation.{rule}")).arg("property", field),
            |message, (name, value)| message.arg(name, value),
        );
        match self.0.iter_mut().find(|f| f.field == field) {
            Some(existing) => existing.messages.push(message),
            None => self.0.push(FieldError {
                field: field.to_owned(),
                messages: vec![message],
            }),
        }
        self
    }

    pub fn finish(self) -> AppResult<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(AppError::validation(self.0))
        }
    }
}

impl From<sqlx::Error> for AppError {
    fn from(err: sqlx::Error) -> Self {
        let sqlx::Error::Database(db) = &err else {
            return match err {
                sqlx::Error::RowNotFound => {
                    Self::new(ErrorCode::NotFound).message("errors.record_not_found")
                }
                other => Self::internal(other),
            };
        };
        let pg = db.try_downcast_ref::<PgDatabaseError>();
        let detail = pg.and_then(PgDatabaseError::detail).unwrap_or_default();

        match db.code().as_deref() {
            Some("23505") => key_columns(detail).iter().fold(
                Self::conflict("errors.database_conflict").with_source(err.to_string()),
                |e, column| e.field(&api_field(column), Message::new("errors.database_conflict")),
            ),
            Some("23503") => key_columns(detail).iter().fold(
                Self::bad_input("errors.related_record_not_found").with_source(err.to_string()),
                |e, column| {
                    e.field(
                        &api_field(column),
                        Message::new("errors.related_record_not_found"),
                    )
                },
            ),
            Some("23502") => {
                let field = api_field(pg.and_then(PgDatabaseError::column).unwrap_or_default());
                Self::validation(vec![FieldError {
                    messages: vec![Message::new("validation.isNotEmpty").arg("property", &field)],
                    field,
                }])
                .with_source(err.to_string())
            }
            Some("23514") => Self::bad_input("errors.BAD_USER_INPUT").with_source(err.to_string()),
            _ => Self::internal(err),
        }
    }
}

/// DataLoader errors are shared between every field that waited on the batch.
impl From<std::sync::Arc<AppError>> for AppError {
    fn from(err: std::sync::Arc<AppError>) -> Self {
        (*err).clone()
    }
}

impl AppError {
    fn with_source(self, source: String) -> Self {
        self.caused_by(source)
    }
}

/// Column names from a Postgres key detail: `Key (tenant_id, email)=(…) already exists.`
fn key_columns(detail: &str) -> Vec<&str> {
    detail
        .strip_prefix("Key (")
        .and_then(|rest| rest.split_once(")="))
        .map(|(columns, _)| columns.split(',').map(str::trim).collect())
        .unwrap_or_default()
}

/// Maps a column to the field name clients send: foreign keys like `role_id`
/// are referenced by uniqueId in the API, so they become `roleUniqueId`.
fn api_field(column: &str) -> String {
    let camel = |s: &str| {
        let mut out = String::with_capacity(s.len());
        let mut upper = false;
        for c in s.chars() {
            if c == '_' {
                upper = true;
            } else if upper {
                out.extend(c.to_uppercase());
                upper = false;
            } else {
                out.push(c);
            }
        }
        out
    };

    match column.strip_suffix("_id") {
        Some(base) if column != "unique_id" && !base.is_empty() => {
            format!("{}UniqueId", camel(base))
        }
        _ => camel(column),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_columns_to_api_fields() {
        assert_eq!(api_field("email"), "email");
        assert_eq!(api_field("first_name"), "firstName");
        assert_eq!(api_field("unique_id"), "uniqueId");
        assert_eq!(api_field("role_id"), "roleUniqueId");
        assert_eq!(api_field("created_by_id"), "createdByUniqueId");
    }

    #[test]
    fn reads_key_columns_from_postgres_details() {
        assert_eq!(
            key_columns("Key (email)=(a@b.c) already exists."),
            ["email"]
        );
        assert_eq!(
            key_columns("Key (tenant_id, email)=(t, a@b.c) already exists."),
            ["tenant_id", "email"]
        );
        assert!(key_columns("something else").is_empty());
    }

    #[test]
    fn validation_collects_every_failure_per_field() {
        let mut v = Validation::new();
        v.check("email", false, "isEmail")
            .check("email", false, "isNotEmpty")
            .check("password", false, "minLength")
            .check("firstName", true, "isNotEmpty");

        let err = v.finish().unwrap_err();
        assert_eq!(err.code, ErrorCode::BadUserInput);
        assert_eq!(err.message.key, "validation.failed");
        assert_eq!(
            err.fields
                .iter()
                .map(|f| (f.field.as_str(), f.messages.len()))
                .collect::<Vec<_>>(),
            [("email", 2), ("password", 1)]
        );
        assert_eq!(
            err.fields[0].messages[0].args,
            [("property".to_owned(), "email".to_owned())]
        );
    }

    #[test]
    fn passing_validation_is_ok() {
        let mut v = Validation::new();
        v.check("email", true, "isEmail");
        assert!(v.finish().is_ok());
    }

    #[test]
    fn display_includes_the_cause_chain_for_logs() {
        let err = AppError::internal(std::io::Error::other("disk full"));
        assert_eq!(
            err.to_string(),
            "INTERNAL_SERVER_ERROR (errors.INTERNAL_SERVER_ERROR): disk full"
        );
        assert_eq!(err.cause_chain(), ["disk full"]);
    }
}

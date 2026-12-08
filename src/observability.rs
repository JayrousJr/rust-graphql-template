use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{HeaderMap, Method, StatusCode};
use chrono::{SecondsFormat, Utc};
use sentry::protocol::{Event, Request, SpanStatus};
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::{Level, Subscriber};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

use crate::config::{LogConfig, LogFormat, SentryConfig};
use crate::error::AppError;
use crate::request;

/// Request headers worth seeing on an error; anything else, credentials
/// included, never leaves the process.
const ALLOWED_HEADERS: [&str; 6] = [
    "user-agent",
    "content-type",
    "accept-language",
    "x-lang",
    "x-request-id",
    "referer",
];

static REPORT_CLIENT_ERRORS: AtomicBool = AtomicBool::new(false);

/// Starts error tracking and tracing; `None` when no DSN is set. Keep the
/// guard alive until shutdown so queued events are sent.
pub fn init_sentry(config: &SentryConfig) -> Option<sentry::ClientInitGuard> {
    let dsn = config.dsn.as_deref()?;
    REPORT_CLIENT_ERRORS.store(config.report_client_errors, Ordering::Relaxed);
    let options = sentry::ClientOptions {
        dsn: dsn
            .parse()
            .map_err(|err| eprintln!("SENTRY_DSN is invalid: {err}"))
            .ok(),
        environment: Some(config.environment.clone().into()),
        release: config
            .release
            .clone()
            .map(Into::into)
            .or_else(|| sentry::release_name!()),
        traces_sample_rate: config.traces_sample_rate,
        send_default_pii: false,
        before_send: Some(Arc::new(|mut event: Event<'static>| {
            scrub_event(&mut event);
            Some(event)
        })),
        ..Default::default()
    };
    Some(sentry::init(options))
}

/// Request bodies, cookies, query strings and all but a few headers are
/// dropped from every event.
pub fn scrub_event(event: &mut Event<'_>) {
    if let Some(request) = event.request.as_mut() {
        scrub_request(request);
    }
    if let Some(user) = event.user.as_mut() {
        user.email = None;
        user.ip_address = None;
        user.username = None;
    }
}

fn scrub_request(request: &mut Request) {
    request.data = None;
    request.cookies = None;
    request.query_string = None;
    request.env.clear();
    if let Some(url) = request.url.as_mut() {
        url.set_query(None);
        url.set_fragment(None);
    }
    request
        .headers
        .retain(|name, _| ALLOWED_HEADERS.contains(&name.to_ascii_lowercase().as_str()));
}

/// What Sentry sees of a request: method, URL without its query string,
/// and only the allowed headers.
pub fn sentry_request(method: &Method, url: &str, headers: &HeaderMap) -> Request {
    let mut request = Request {
        method: Some(method.to_string()),
        url: url.parse().ok(),
        headers: headers
            .iter()
            .filter(|(name, _)| ALLOWED_HEADERS.contains(&name.as_str()))
            .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
            .collect(),
        ..Default::default()
    };
    scrub_request(&mut request);
    request
}

/// The trace of one HTTP request, continuing the caller's trace when it
/// sent `sentry-trace`/`baggage` headers. Errors captured while serving the
/// request carry the same scrubbed request data.
pub struct RequestTrace(Option<sentry::TransactionOrSpan>);

impl RequestTrace {
    pub fn start(method: &Method, url: &str, headers: &HeaderMap) -> Self {
        if sentry::Hub::current()
            .client()
            .is_none_or(|c| !c.is_enabled())
        {
            return Self(None);
        }
        let request = sentry_request(method, url, headers);
        let path = request.url.as_ref().map_or("/", |u| u.path()).to_owned();
        let incoming = headers
            .iter()
            .filter_map(|(name, value)| Some((name.as_str(), value.to_str().ok()?)));
        let context = sentry::TransactionContext::continue_from_headers(
            &format!("{method} {path}"),
            "http.server",
            incoming,
        );
        let transaction: sentry::TransactionOrSpan = sentry::start_transaction(context).into();
        transaction.set_request(request.clone());
        sentry::configure_scope(|scope| {
            scope.set_span(Some(transaction.clone()));
            scope.add_event_processor(move |mut event| {
                event.request.get_or_insert_with(|| request.clone());
                if event.user.is_none() {
                    event.user = current_user();
                }
                Some(event)
            });
        });
        Self(Some(transaction))
    }

    /// GraphQL requests all share one path; the operation names them better.
    pub fn rename(&self, name: &str) {
        if let Some(transaction) = &self.0 {
            transaction.set_name(name);
        }
    }

    pub fn finish(self, status: StatusCode) {
        if let Some(transaction) = self.0 {
            transaction.set_status(span_status(status));
            if let Some(user) = current_user() {
                sentry::configure_scope(|scope| scope.set_user(Some(user)));
            }
            transaction.finish();
        }
    }
}

fn span_status(status: StatusCode) -> SpanStatus {
    match status.as_u16() {
        0..=399 => SpanStatus::Ok,
        401 => SpanStatus::Unauthenticated,
        403 => SpanStatus::PermissionDenied,
        404 => SpanStatus::NotFound,
        409 => SpanStatus::AlreadyExists,
        429 => SpanStatus::ResourceExhausted,
        400..=499 => SpanStatus::InvalidArgument,
        501 => SpanStatus::Unimplemented,
        503 => SpanStatus::Unavailable,
        504 => SpanStatus::DeadlineExceeded,
        _ => SpanStatus::InternalError,
    }
}

/// The signed-in caller, by uniqueId only. Read from the request context
/// when an event is sent, because the tracing integration gives each span
/// entry its own scope, so a user set on the scope mid-request is lost.
fn current_user() -> Option<sentry::User> {
    let context = request::current()?;
    Some(sentry::User {
        id: Some(context.user()?.to_owned()),
        ..Default::default()
    })
}

/// Client errors (4xx) reach Sentry only with `SENTRY_REPORT_CLIENT_ERRORS`.
/// Server errors are reported through their `error` log line.
pub fn report_client_error(error: &AppError) {
    if !REPORT_CLIENT_ERRORS.load(Ordering::Relaxed) {
        return;
    }
    let status = error.code.status();
    sentry::with_scope(
        |scope| {
            scope.set_level(Some(sentry::Level::Warning));
            scope.set_tag("http.status_code", status);
        },
        || sentry::capture_error(error),
    );
}

/// Logs go to stdout, as JSON lines or human-readable text, and optionally
/// to daily JSON files. `RUST_LOG` overrides `LOG_LEVEL` when set. Keep the
/// guard alive until shutdown so buffered file lines are written.
pub fn init_logging(config: &LogConfig) -> Option<WorkerGuard> {
    let filter = std::env::var("RUST_LOG")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .and_then(|v| EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| EnvFilter::new(config.level.directive()));
    let stdout = match config.format {
        LogFormat::Json => JsonLayer::new(std::io::stdout).boxed(),
        LogFormat::Pretty => tracing_subscriber::fmt::layer().boxed(),
    };
    let (file, guard) = match config.file.as_deref().map(|path| daily_file(path, config)) {
        Some(Ok((writer, guard))) => (Some(JsonLayer::new(writer)), Some(guard)),
        Some(Err(err)) => {
            eprintln!("LOG_FILE cannot be opened, logging to stdout only: {err}");
            (None, None)
        }
        None => (None, None),
    };
    let sentry = sentry::integrations::tracing::layer().event_filter(|metadata| {
        use sentry::integrations::tracing::EventFilter;
        match *metadata.level() {
            Level::ERROR => EventFilter::Event,
            Level::WARN | Level::INFO => EventFilter::Breadcrumb,
            _ => EventFilter::Ignore,
        }
    });

    tracing_subscriber::registry()
        .with(filter)
        .with(stdout)
        .with(file)
        .with(sentry)
        .init();
    guard
}

/// `logs/app.log` is written as `logs/app.2026-12-06.log`, one file a day,
/// keeping `LOG_FILE_RETENTION_DAYS` of them.
fn daily_file(
    path: &str,
    config: &LogConfig,
) -> Result<(tracing_appender::non_blocking::NonBlocking, WorkerGuard), Box<dyn std::error::Error>>
{
    let path = Path::new(path);
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("app");
    let mut builder = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(stem)
        .max_log_files(config.file_retention_days.max(1));
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        builder = builder.filename_suffix(ext);
    }
    std::fs::create_dir_all(dir)?;
    Ok(tracing_appender::non_blocking(builder.build(dir)?))
}

/// One JSON object per line, with the same fields as the NestJS template's
/// logger: `time`, `level`, `context`, `msg`, the event's own fields, then
/// `requestId` and `userId` of the request being served.
pub struct JsonLayer<W> {
    make_writer: W,
}

impl<W> JsonLayer<W> {
    pub fn new(make_writer: W) -> Self {
        Self { make_writer }
    }
}

impl<S, W> Layer<S> for JsonLayer<W>
where
    S: Subscriber,
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        let mut fields = Map::new();
        event.record(&mut JsonVisitor(&mut fields));

        let mut entry = Map::new();
        entry.insert(
            "time".into(),
            Utc::now()
                .to_rfc3339_opts(SecondsFormat::Millis, true)
                .into(),
        );
        entry.insert("level".into(), level_name(metadata.level()).into());
        entry.insert("context".into(), metadata.target().into());
        if let Some(message) = fields.remove("message") {
            entry.insert("msg".into(), message);
        }
        entry.extend(fields);
        if let Some(context) = request::current() {
            entry.insert("requestId".into(), context.request_id.clone().into());
            if let Some(user) = context.user() {
                entry.insert("userId".into(), user.into());
            }
        }

        let Ok(mut line) = serde_json::to_vec(&entry) else {
            return;
        };
        line.push(b'\n');
        let _ = self.make_writer.make_writer_for(metadata).write_all(&line);
    }
}

/// The NestJS logger's level names, so both templates' logs read alike.
fn level_name(level: &Level) -> &'static str {
    match *level {
        Level::ERROR => "error",
        Level::WARN => "warn",
        Level::INFO => "log",
        Level::DEBUG => "debug",
        Level::TRACE => "verbose",
    }
}

struct JsonVisitor<'a>(&'a mut Map<String, Value>);

impl JsonVisitor<'_> {
    fn insert(&mut self, field: &Field, value: Value) {
        self.0.insert(camel_case(field.name()), value);
    }
}

impl Visit for JsonVisitor<'_> {
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.insert(field, value.into());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert(field, value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert(field, value.into());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert(field, value.into());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert(field, value.into());
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.insert(field, value.to_string().into());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.insert(field, format!("{value:?}").into());
    }
}

/// `duration_ms` becomes `durationMs`, matching the NestJS log fields.
fn camel_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper = false;
    for c in name.chars() {
        if c == '_' {
            upper = !out.is_empty();
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Buffer {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl Buffer {
        fn lines(&self) -> Vec<Value> {
            String::from_utf8(self.0.lock().unwrap().clone())
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }

    #[tokio::test]
    async fn writes_one_json_line_per_event_with_the_request_context() {
        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::registry().with(JsonLayer::new(buffer.clone()));
        let _default = tracing::subscriber::set_default(subscriber);

        tracing::info!(target: "http", status = 200, duration_ms = 1.5, "GET /api 200");
        request::scope("req-7".to_owned(), async {
            request::set_user("user-9");
            let err = std::io::Error::other("disk full");
            tracing::error!(error = %err, "upload failed");
        })
        .await;

        let lines = buffer.lines();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["level"], "log");
        assert_eq!(lines[0]["context"], "http");
        assert_eq!(lines[0]["msg"], "GET /api 200");
        assert_eq!(lines[0]["status"], 200);
        assert_eq!(lines[0]["durationMs"], 1.5);
        assert!(lines[0].get("requestId").is_none());
        assert!(lines[0]["time"].as_str().unwrap().ends_with('Z'));

        assert_eq!(lines[1]["level"], "error");
        assert_eq!(lines[1]["error"], "disk full");
        assert_eq!(lines[1]["requestId"], "req-7");
        assert_eq!(lines[1]["userId"], "user-9");
    }

    #[test]
    fn keeps_only_safe_request_data_for_sentry() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer t".parse().unwrap());
        headers.insert("cookie", "refresh_token=abc".parse().unwrap());
        headers.insert("user-agent", "curl".parse().unwrap());

        let request = sentry_request(
            &Method::POST,
            "http://localhost/api/auth/reset?token=secret",
            &headers,
        );

        assert_eq!(request.method.as_deref(), Some("POST"));
        assert_eq!(
            request.url.unwrap().as_str(),
            "http://localhost/api/auth/reset"
        );
        assert_eq!(request.headers.len(), 1);
        assert_eq!(request.headers["user-agent"], "curl");
    }

    #[test]
    fn maps_http_statuses_to_span_statuses() {
        assert_eq!(span_status(StatusCode::OK), SpanStatus::Ok);
        assert_eq!(
            span_status(StatusCode::TOO_MANY_REQUESTS),
            SpanStatus::ResourceExhausted
        );
        assert_eq!(
            span_status(StatusCode::UNPROCESSABLE_ENTITY),
            SpanStatus::InvalidArgument
        );
        assert_eq!(
            span_status(StatusCode::BAD_GATEWAY),
            SpanStatus::InternalError
        );
    }

    #[test]
    fn camel_cases_field_names() {
        assert_eq!(camel_case("duration_ms"), "durationMs");
        assert_eq!(camel_case("request_id"), "requestId");
        assert_eq!(camel_case("message"), "message");
        assert_eq!(camel_case("_private"), "private");
    }

    #[test]
    fn strips_everything_sensitive_from_events() {
        let mut event = Event {
            request: Some(Request {
                url: "https://api.example.com/api/auth/reset?token=secret#x"
                    .parse()
                    .ok(),
                data: Some(r#"{"password":"p"}"#.into()),
                cookies: Some("refresh_token=abc".into()),
                query_string: Some("token=secret".into()),
                headers: [
                    ("Authorization", "Bearer t"),
                    ("Cookie", "refresh_token=abc"),
                    ("User-Agent", "curl"),
                    ("x-request-id", "req-1"),
                ]
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
                ..Default::default()
            }),
            user: Some(sentry::User {
                id: Some("user-1".into()),
                email: Some("a@b.co".into()),
                ..Default::default()
            }),
            ..Default::default()
        };

        scrub_event(&mut event);

        let request = event.request.unwrap();
        assert_eq!(
            request.url.unwrap().as_str(),
            "https://api.example.com/api/auth/reset"
        );
        assert!(request.data.is_none() && request.cookies.is_none());
        assert!(request.query_string.is_none());
        let mut headers: Vec<_> = request.headers.keys().cloned().collect();
        headers.sort();
        assert_eq!(headers, ["User-Agent", "x-request-id"]);
        let user = event.user.unwrap();
        assert_eq!(user.id.as_deref(), Some("user-1"));
        assert!(user.email.is_none());
    }
}

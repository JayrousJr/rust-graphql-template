use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, request::Parts};
use axum::middleware::Next;
use axum::response::Response;
use tracing::Instrument;

use crate::observability::RequestTrace;

pub const REQUEST_ID_HEADER: &str = "x-request-id";

/// Identifies one request in responses and logs. A well-formed id from a
/// proxy or client is reused, so a trace can span several services.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestId(pub String);

/// What is known about the request being served, for log lines written
/// anywhere while serving it, like the NestJS template's `RequestContext`.
#[derive(Debug, Clone, Default)]
pub struct RequestContext {
    pub request_id: String,
    user: Arc<OnceLock<String>>,
    operation: Arc<OnceLock<String>>,
}

impl RequestContext {
    /// The signed-in user's uniqueId, once authentication has run.
    pub fn user(&self) -> Option<&str> {
        self.user.get().map(String::as_str)
    }

    /// The GraphQL operation name, when the client sent one.
    pub fn operation(&self) -> Option<&str> {
        self.operation.get().map(String::as_str)
    }
}

tokio::task_local! {
    static CONTEXT: RequestContext;
}

/// The context of the request this task is serving, if any.
pub fn current() -> Option<RequestContext> {
    CONTEXT.try_with(Clone::clone).ok()
}

/// Records who is calling; the first identity seen for a request sticks.
pub fn set_user(unique_id: &str) {
    let _ = CONTEXT.try_with(|ctx| ctx.user.set(unique_id.to_owned()));
}

pub fn set_operation(name: &str) {
    let _ = CONTEXT.try_with(|ctx| ctx.operation.set(name.to_owned()));
}

/// Runs `future` as part of serving the request with this id.
pub async fn scope<F: Future>(request_id: String, future: F) -> F::Output {
    let context = RequestContext {
        request_id,
        ..RequestContext::default()
    };
    CONTEXT.scope(context, future).await
}

/// Gives every request an id, echoed in `x-request-id`, and writes one
/// access line per request when it ends. The query string is left out of
/// the line, since it can carry tokens.
pub async fn assign_request_id(mut request: Request, next: Next) -> Response {
    let id = request
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|v| is_acceptable(v))
        .map_or_else(|| uuid::Uuid::now_v7().to_string(), str::to_owned);

    request.extensions_mut().insert(RequestId(id.clone()));
    sentry::configure_scope(|scope| scope.set_tag("request_id", &id));
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let url = absolute_url(&request);
    let trace = RequestTrace::start(&method, &url, request.headers());
    let span = tracing::info_span!("request", request_id = %id);
    let started = Instant::now();

    let mut response = scope(id.clone(), async move {
        let response = next.run(request).await;
        let status = response.status();
        let operation = current().and_then(|c| c.operation().map(str::to_owned));
        if let Some(operation) = &operation {
            trace.rename(&format!("{method} {path} {operation}"));
        }
        access_log(
            &method,
            &path,
            status,
            started.elapsed(),
            operation.as_deref(),
        );
        trace.finish(status);
        response
    })
    .instrument(span)
    .await;

    if let Ok(value) = HeaderValue::from_str(&id) {
        response.headers_mut().insert(REQUEST_ID_HEADER, value);
    }
    response
}

fn access_log(
    method: &Method,
    path: &str,
    status: StatusCode,
    elapsed: Duration,
    operation: Option<&str>,
) {
    let status_code = status.as_u16();
    let duration_ms = elapsed.as_micros() as f64 / 1000.0;
    if status.is_server_error() {
        tracing::error!(target: "http", method = %method, path, status = status_code, duration_ms, operation_name = operation, "{method} {path} {status_code}");
    } else if status.is_client_error() {
        tracing::warn!(target: "http", method = %method, path, status = status_code, duration_ms, operation_name = operation, "{method} {path} {status_code}");
    } else {
        tracing::info!(target: "http", method = %method, path, status = status_code, duration_ms, operation_name = operation, "{method} {path} {status_code}");
    }
}

fn absolute_url(request: &Request) -> String {
    let host = request
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    format!("http://{host}{}", request.uri().path())
}

/// The caller's address the way Express computes `req.ip` with `trust proxy`
/// set to a hop count: the socket peer, or the entry `hops` back from the end
/// of `X-Forwarded-For`. Trusting more hops than exist yields the left-most.
pub fn client_ip(peer: Option<IpAddr>, headers: &HeaderMap, hops: u32) -> Option<String> {
    let mut chain: Vec<String> = peer.map(|ip| ip.to_string()).into_iter().collect();
    if hops > 0 {
        let forwarded = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        chain.extend(forwarded.into_iter().rev());
    }
    let index = usize::try_from(hops)
        .unwrap_or(usize::MAX)
        .min(chain.len().checked_sub(1)?);
    chain.into_iter().nth(index)
}

pub fn peer_ip(parts: &Parts) -> Option<IpAddr> {
    parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip())
}

/// Rejects ids that could forge log lines or bloat every log entry.
fn is_acceptable(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_the_client_ip_like_express_trust_proxy() {
        let peer: Option<IpAddr> = Some("10.0.0.9".parse().unwrap());
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            "203.0.113.7, 198.51.100.2".parse().unwrap(),
        );

        assert_eq!(client_ip(peer, &headers, 0).as_deref(), Some("10.0.0.9"));
        assert_eq!(
            client_ip(peer, &headers, 1).as_deref(),
            Some("198.51.100.2")
        );
        assert_eq!(client_ip(peer, &headers, 2).as_deref(), Some("203.0.113.7"));
        assert_eq!(client_ip(peer, &headers, 9).as_deref(), Some("203.0.113.7"));
        assert_eq!(client_ip(None, &HeaderMap::new(), 1), None);
    }

    #[tokio::test]
    async fn keeps_the_request_context_for_the_task_serving_it() {
        assert!(current().is_none());
        set_user("ignored outside a request");

        let seen = scope("req-1".to_owned(), async {
            set_user("user-1");
            set_user("user-2");
            set_operation("GetUsers");
            current().unwrap()
        })
        .await;

        assert_eq!(seen.request_id, "req-1");
        assert_eq!(seen.user(), Some("user-1"));
        assert_eq!(seen.operation(), Some("GetUsers"));
        assert!(current().is_none());
    }

    #[test]
    fn accepts_only_short_plain_ids() {
        assert!(is_acceptable("01JF3Z8K2M-abc_1.2:3"));
        assert!(!is_acceptable(""));
        assert!(!is_acceptable("id with spaces"));
        assert!(!is_acceptable("id\nINFO forged log line"));
        assert!(!is_acceptable(&"a".repeat(129)));
    }
}

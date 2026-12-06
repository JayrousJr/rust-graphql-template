use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, HeaderValue, request::Parts};
use axum::middleware::Next;
use axum::response::Response;
use tracing::Instrument;

pub const REQUEST_ID_HEADER: &str = "x-request-id";

/// Identifies one request in responses and logs. A well-formed id from a
/// proxy or client is reused, so a trace can span several services.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestId(pub String);

pub async fn assign_request_id(mut request: Request, next: Next) -> Response {
    let id = request
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|v| is_acceptable(v))
        .map_or_else(|| uuid::Uuid::now_v7().to_string(), str::to_owned);

    request.extensions_mut().insert(RequestId(id.clone()));
    let span = tracing::info_span!("request", request_id = %id);
    let mut response = next.run(request).instrument(span).await;

    if let Ok(value) = HeaderValue::from_str(&id) {
        response.headers_mut().insert(REQUEST_ID_HEADER, value);
    }
    response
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

    #[test]
    fn accepts_only_short_plain_ids() {
        assert!(is_acceptable("01JF3Z8K2M-abc_1.2:3"));
        assert!(!is_acceptable(""));
        assert!(!is_acceptable("id with spaces"));
        assert!(!is_acceptable("id\nINFO forged log line"));
        assert!(!is_acceptable(&"a".repeat(129)));
    }
}

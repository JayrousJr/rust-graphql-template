use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::app::{AppState, ClientInfo};
use crate::auth::{bearer_token, tokens};
use crate::config::{RateLimitConfig, RateRule};
use crate::error::{AppError, ErrorCode};

/// `strict` guards sign-in and account recovery; `refresh` guards token
/// refresh, which clients call on every page load; `list` guards listings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Strict,
    Refresh,
    List,
}

impl Tier {
    fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Refresh => "refresh",
            Self::List => "list",
        }
    }
}

/// One counter's state after a hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    pub count: u64,
    pub reset: Duration,
}

pub type StoreError = Box<dyn std::error::Error + Send + Sync>;

#[async_trait::async_trait]
pub trait RateStore: Send + Sync {
    /// Counts one request against `key`, starting a `window` on the first.
    async fn hit(&self, key: &str, window: Duration) -> Result<Hit, StoreError>;
}

/// INCR and start the window's expiry on the first hit, atomically, so
/// concurrent requests can never leave a counter without an expiry.
const HIT_SCRIPT: &str = r"
local count = redis.call('INCR', KEYS[1])
if count == 1 then redis.call('PEXPIRE', KEYS[1], ARGV[1]) end
return { count, redis.call('PTTL', KEYS[1]) }
";

/// Fixed-window counters in Redis, shared by every replica.
#[derive(Clone)]
pub struct RedisRateStore {
    redis: ConnectionManager,
    script: Arc<redis::Script>,
}

impl RedisRateStore {
    pub async fn connect(url: &str) -> Result<Self, redis::RedisError> {
        let client = redis::Client::open(url)?;
        let config = ConnectionManagerConfig::new()
            .set_response_timeout(Some(Duration::from_secs(1)))
            .set_connection_timeout(Some(Duration::from_secs(2)));
        Ok(Self {
            redis: ConnectionManager::new_with_config(client, config).await?,
            script: Arc::new(redis::Script::new(HIT_SCRIPT)),
        })
    }
}

#[async_trait::async_trait]
impl RateStore for RedisRateStore {
    async fn hit(&self, key: &str, window: Duration) -> Result<Hit, StoreError> {
        let window_ms = u64::try_from(window.as_millis()).unwrap_or(u64::MAX);
        let mut redis = self.redis.clone();
        let (count, ttl): (u64, i64) = self
            .script
            .key(format!("ratelimit:{key}"))
            .arg(window_ms)
            .invoke_async(&mut redis)
            .await?;
        let reset = u64::try_from(ttl)
            .ok()
            .filter(|ms| *ms > 0)
            .map_or(window, Duration::from_millis);
        Ok(Hit { count, reset })
    }
}

/// Counters held in this process: for tests, and for running without Redis.
#[derive(Clone, Default)]
pub struct MemoryRateStore {
    hits: Arc<Mutex<HashMap<String, (Instant, u64)>>>,
}

#[async_trait::async_trait]
impl RateStore for MemoryRateStore {
    async fn hit(&self, key: &str, window: Duration) -> Result<Hit, StoreError> {
        let now = Instant::now();
        let mut hits = self
            .hits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if hits.len() > 10_000 {
            hits.retain(|_, (ends, _)| *ends > now);
        }
        let entry = hits.entry(key.to_owned()).or_insert((now + window, 0));
        if entry.0 <= now {
            *entry = (now + window, 0);
        }
        entry.1 += 1;
        Ok(Hit {
            count: entry.1,
            reset: entry.0 - now,
        })
    }
}

/// Who is acting: counters are kept per address and per account.
#[derive(Debug, Clone, Default)]
pub struct Caller<'a> {
    pub ip: Option<&'a str>,
    /// The signed-in user's uniqueId.
    pub user: Option<&'a str>,
    /// The email a signed-out caller is acting on.
    pub email: Option<&'a str>,
}

/// What a limited request is told in its response headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    pub limit: u32,
    pub remaining: u64,
    pub retry_after_secs: u64,
    pub blocked: bool,
}

impl Verdict {
    pub fn headers(&self) -> Vec<(HeaderName, HeaderValue)> {
        let mut headers = vec![
            (
                HeaderName::from_static("x-ratelimit-limit"),
                HeaderValue::from(self.limit),
            ),
            (
                HeaderName::from_static("x-ratelimit-remaining"),
                HeaderValue::from(self.remaining),
            ),
            (
                HeaderName::from_static("x-ratelimit-reset"),
                HeaderValue::from(self.retry_after_secs),
            ),
        ];
        if self.blocked {
            headers.push((
                header::RETRY_AFTER,
                HeaderValue::from(self.retry_after_secs),
            ));
        }
        headers
    }
}

/// Over the limit: the 429 to send, and the headers that go with it.
#[derive(Debug)]
pub struct Blocked {
    pub error: AppError,
    pub verdict: Verdict,
}

#[derive(Clone)]
pub struct RateLimiter {
    config: RateLimitConfig,
    store: Arc<dyn RateStore>,
}

impl RateLimiter {
    pub fn new(config: RateLimitConfig, store: Arc<dyn RateStore>) -> Self {
        Self { config, store }
    }

    /// Counts the request. `Ok(None)` means it was not counted: limits are
    /// off, or the store is down, in which case the request goes through and
    /// the failure is logged, since limits must not take the app down.
    pub async fn check(
        &self,
        tier: Tier,
        action: &str,
        caller: &Caller<'_>,
    ) -> Result<Option<Verdict>, Blocked> {
        if !self.config.enabled {
            return Ok(None);
        }
        let rule = self.rule(tier);
        let counters = counters(tier, action, caller);
        let hits = futures_util::future::try_join_all(
            counters
                .iter()
                .map(|(key, _)| self.store.hit(key, rule.window)),
        )
        .await;
        let hits = match hits {
            Ok(hits) => hits,
            Err(err) => {
                tracing::error!(error = %err, "rate limiting skipped");
                return Ok(None);
            }
        };

        // Every counter has the same limit, so the busiest one decides.
        let (index, busiest) = hits
            .iter()
            .enumerate()
            .max_by_key(|(_, hit)| (hit.count, hit.reset))
            .map(|(i, hit)| (i, *hit))
            .unwrap_or((
                0,
                Hit {
                    count: 0,
                    reset: rule.window,
                },
            ));
        let retry_after_secs = busiest.reset.as_millis().div_ceil(1000).max(1);
        let verdict = Verdict {
            limit: rule.limit,
            remaining: u64::from(rule.limit).saturating_sub(busiest.count),
            retry_after_secs: u64::try_from(retry_after_secs).unwrap_or(u64::MAX),
            blocked: busiest.count > u64::from(rule.limit),
        };
        if !verdict.blocked {
            return Ok(Some(verdict));
        }
        let error = AppError::new(ErrorCode::TooManyRequests)
            .message("errors.rate_limited")
            .arg("seconds", verdict.retry_after_secs)
            .details(json!({
                "retryAfterSeconds": verdict.retry_after_secs,
                "limit": rule.limit,
                "windowSeconds": rule.window.as_secs(),
                "scope": counters[index].1,
            }));
        Err(Blocked { error, verdict })
    }

    fn rule(&self, tier: Tier) -> RateRule {
        match tier {
            Tier::Strict => self.config.strict,
            Tier::Refresh => self.config.refresh,
            Tier::List => self.config.list,
        }
    }
}

/// The keys to count against, each with the scope a 429 reports.
fn counters(tier: Tier, action: &str, caller: &Caller<'_>) -> Vec<(String, &'static str)> {
    let base = format!("{}:{action}", tier.as_str());
    let ip = format!("{base}:ip:{}", caller.ip.unwrap_or("unknown"));
    match tier {
        Tier::List => match caller.user {
            Some(user) => vec![(format!("{base}:user:{user}"), "user")],
            None => vec![(ip, "ip")],
        },
        // A refresh token can't be guessed, so this only stops floods.
        Tier::Refresh => vec![(ip, "ip")],
        Tier::Strict => {
            let account = match (caller.user, caller.email) {
                (Some(user), _) => Some(format!("{base}:user:{user}")),
                (None, Some(email)) => Some(format!("{base}:email:{}", digest(email))),
                (None, None) => None,
            };
            std::iter::once((ip, "ip"))
                .chain(account.map(|key| (key, "account")))
                .collect()
        }
    }
}

/// Emails are hashed so Redis never holds them.
fn digest(email: &str) -> String {
    let hash = Sha256::digest(email.trim().to_lowercase().as_bytes());
    hex::encode(hash)[..32].to_owned()
}

/// The email a signed-out caller is acting on: at the top of a JSON body or
/// GraphQL arguments, or one level down (an `input` object).
pub fn submitted_email(input: &Value) -> Option<String> {
    let object = input.as_object()?;
    let email = |value: &Value| value.get("email")?.as_str().map(str::to_owned);
    email(input)
        .or_else(|| object.values().filter(|v| v.is_object()).find_map(email))
        .map(|e| e.trim().to_lowercase())
}

/// Auth bodies are small; a bigger one is left to the handler to refuse.
const BODY_LIMIT: usize = 64 * 1024;

/// Limits one REST route. REST and GraphQL share a counter when they use
/// the same action name.
pub fn limited(
    route: MethodRouter<AppState>,
    state: &AppState,
    tier: Tier,
    action: &'static str,
) -> MethodRouter<AppState> {
    route.layer(axum::middleware::from_fn_with_state(
        (state.clone(), tier, action),
        enforce,
    ))
}

async fn enforce(
    State((state, tier, action)): State<(AppState, Tier, &'static str)>,
    request: Request,
    next: Next,
) -> Response {
    let (parts, body) = request.into_parts();
    let client = ClientInfo::from_parts(&parts, state.config.trust_proxy);
    let user = bearer_token(&parts.headers)
        .and_then(|token| tokens::verify(&state.config.jwt_access, token).ok())
        .map(|claims| claims.sub);

    let (body, email) = if tier == Tier::Strict && user.is_none() {
        match axum::body::to_bytes(body, BODY_LIMIT).await {
            Ok(bytes) => {
                let email = serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .as_ref()
                    .and_then(submitted_email);
                (axum::body::Body::from(bytes), email)
            }
            Err(_) => {
                return AppError::bad_input("errors.invalid_body").into_response();
            }
        }
    } else {
        (body, None)
    };

    let caller = Caller {
        ip: client.ip.as_deref(),
        user: user.as_deref(),
        email: email.as_deref(),
    };
    let (mut response, verdict) = match state.rate_limits.check(tier, action, &caller).await {
        Ok(verdict) => (next.run(Request::from_parts(parts, body)).await, verdict),
        Err(blocked) => (blocked.error.into_response(), Some(blocked.verdict)),
    };
    if let Some(verdict) = verdict {
        apply(response.headers_mut(), &verdict);
    }
    response
}

pub fn apply(headers: &mut HeaderMap, verdict: &Verdict) {
    for (name, value) in verdict.headers() {
        headers.insert(name, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limiter(limit: u32) -> RateLimiter {
        let rule = RateRule {
            limit,
            window: Duration::from_secs(600),
        };
        RateLimiter::new(
            RateLimitConfig {
                enabled: true,
                strict: rule,
                refresh: rule,
                list: rule,
            },
            Arc::new(MemoryRateStore::default()),
        )
    }

    fn scope(blocked: &Blocked) -> &str {
        blocked.error.details.as_ref().unwrap()["scope"]
            .as_str()
            .unwrap()
    }

    #[tokio::test]
    async fn blocks_an_address_once_it_passes_the_limit() {
        let limiter = limiter(2);
        let caller = Caller {
            ip: Some("1.1.1.1"),
            ..Caller::default()
        };
        let first = limiter
            .check(Tier::Strict, "login", &caller)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((first.remaining, first.blocked), (1, false));
        limiter.check(Tier::Strict, "login", &caller).await.unwrap();

        let blocked = limiter
            .check(Tier::Strict, "login", &caller)
            .await
            .unwrap_err();
        assert_eq!(blocked.error.code, ErrorCode::TooManyRequests);
        assert_eq!(blocked.error.message.key, "errors.rate_limited");
        assert_eq!(scope(&blocked), "ip");
        assert_eq!(blocked.verdict.retry_after_secs, 600);
        assert!(
            blocked
                .verdict
                .headers()
                .iter()
                .any(|(n, _)| n == header::RETRY_AFTER)
        );

        let other_action = limiter.check(Tier::Strict, "register", &caller).await;
        assert!(other_action.is_ok());
    }

    #[tokio::test]
    async fn counts_an_account_across_addresses() {
        let limiter = limiter(2);
        for ip in ["1.1.1.1", "2.2.2.2"] {
            let caller = Caller {
                ip: Some(ip),
                email: Some("Victim@Example.com"),
                ..Caller::default()
            };
            limiter
                .check(Tier::Strict, "forgot-password", &caller)
                .await
                .unwrap();
        }
        let caller = Caller {
            ip: Some("3.3.3.3"),
            email: Some("victim@example.com "),
            ..Caller::default()
        };
        let blocked = limiter
            .check(Tier::Strict, "forgot-password", &caller)
            .await
            .unwrap_err();
        assert_eq!(scope(&blocked), "account");
    }

    #[tokio::test]
    async fn counts_listings_per_user_when_signed_in() {
        let limiter = limiter(1);
        let alice = Caller {
            ip: Some("1.1.1.1"),
            user: Some("alice"),
            ..Caller::default()
        };
        let bob = Caller {
            user: Some("bob"),
            ..alice.clone()
        };
        limiter.check(Tier::List, "getUsers", &alice).await.unwrap();
        limiter.check(Tier::List, "getUsers", &bob).await.unwrap();
        let blocked = limiter
            .check(Tier::List, "getUsers", &alice)
            .await
            .unwrap_err();
        assert_eq!(scope(&blocked), "user");
    }

    #[test]
    fn keeps_emails_out_of_counter_keys() {
        let caller = Caller {
            ip: Some("1.1.1.1"),
            email: Some("victim@example.com"),
            ..Caller::default()
        };
        let keys = counters(Tier::Strict, "login", &caller);
        assert_eq!(keys.len(), 2);
        assert!(keys.iter().all(|(key, _)| !key.contains("victim")));
    }

    struct Down;

    #[async_trait::async_trait]
    impl RateStore for Down {
        async fn hit(&self, _: &str, _: Duration) -> Result<Hit, StoreError> {
            Err("connection refused".into())
        }
    }

    #[tokio::test]
    async fn lets_requests_through_when_the_store_is_down() {
        let rule = RateRule {
            limit: 1,
            window: Duration::from_secs(1),
        };
        let limiter = RateLimiter::new(
            RateLimitConfig {
                enabled: true,
                strict: rule,
                refresh: rule,
                list: rule,
            },
            Arc::new(Down),
        );
        let result = limiter
            .check(Tier::Strict, "login", &Caller::default())
            .await;
        assert!(matches!(result, Ok(None)));
    }

    #[tokio::test]
    async fn starts_a_new_window_once_the_old_one_ends() {
        let store = MemoryRateStore::default();
        let window = Duration::from_millis(20);
        assert_eq!(store.hit("k", window).await.unwrap().count, 1);
        assert_eq!(store.hit("k", window).await.unwrap().count, 2);
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(store.hit("k", window).await.unwrap().count, 1);
    }

    #[test]
    fn finds_the_submitted_email() {
        assert_eq!(
            submitted_email(&json!({ "email": " A@B.co " })).as_deref(),
            Some("a@b.co")
        );
        assert_eq!(
            submitted_email(&json!({ "input": { "email": "x@y.co" } })).as_deref(),
            Some("x@y.co")
        );
        assert_eq!(submitted_email(&json!({ "token": "t" })), None);
        assert_eq!(submitted_email(&json!("a@b.co")), None);
    }
}

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use rust_graphql_template::app::ClientInfo;
use rust_graphql_template::auth::{self, secrets};
use rust_graphql_template::config::Config;
use rust_graphql_template::i18n::I18n;
use rust_graphql_template::mail::{MailJob, MemoryMailQueue};
use rust_graphql_template::storage::LocalStorage;
use rust_graphql_template::users::repo;
use rust_graphql_template::{AppState, router, seed};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

pub const ALLOWED_ORIGIN: &str = "http://localhost:5173";
pub const PASSWORD: &str = "Password123!";

/// The whole app over a test database, with mail kept in memory and uploads
/// in a throwaway directory.
pub struct TestApp {
    pub router: Router,
    pub state: AppState,
    pub mail: MemoryMailQueue,
    pub uploads: PathBuf,
}

impl Drop for TestApp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.uploads);
    }
}

pub fn config(overrides: &[(&str, &str)]) -> Config {
    let defaults = [
        ("DATABASE_URL", "postgres://unused"),
        ("JWT_ACCESS_SECRET", "test-access-secret-0123456789abcdef"),
        ("JWT_REFRESH_SECRET", "test-refresh-secret-0123456789abcdef"),
        ("CORS_ORIGINS", ALLOWED_ORIGIN),
        ("RATE_LIMIT_ENABLED", "false"),
        (
            "LOCALES_DIR",
            concat!(env!("CARGO_MANIFEST_DIR"), "/locales"),
        ),
    ];
    let vars = defaults
        .iter()
        .chain(overrides)
        .map(|(k, v)| (k.to_string(), v.to_string()));
    Config::from_vars(vars).expect("test config")
}

impl TestApp {
    pub async fn new(db: PgPool) -> Self {
        Self::with(db, &[]).await
    }

    pub async fn with(db: PgPool, overrides: &[(&str, &str)]) -> Self {
        seed::run(&db, false).await.expect("seed");
        let config = config(overrides);
        let i18n = I18n::load(&config.locales_dir).expect("locales");
        let uploads = std::env::temp_dir().join(format!("uploads-{}", uuid::Uuid::now_v7()));
        let mail = MemoryMailQueue::default();
        let state = AppState::new(
            config,
            db,
            i18n,
            Arc::new(mail.clone()),
            Arc::new(LocalStorage::new(&uploads)),
        );
        Self {
            router: router(state.clone()),
            state,
            mail,
            uploads,
        }
    }

    pub fn db(&self) -> &PgPool {
        &self.state.db
    }

    pub async fn send(&self, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let response = self.router.clone().oneshot(request).await.expect("request");
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes()
            .to_vec();
        (status, headers, body)
    }

    pub async fn json(&self, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
        let (status, headers, body) = self.send(request).await;
        let value = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body)
                .unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&body)))
        };
        (status, headers, value)
    }

    /// Runs a GraphQL operation, as `token`'s user when given.
    pub async fn gql(&self, token: Option<&str>, query: &str, variables: Value) -> Value {
        let mut request =
            Request::post("/api/graphql").header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = json!({ "query": query, "variables": variables }).to_string();
        let (status, _, value) = self.json(request.body(Body::from(body)).unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        value
    }

    /// Like `gql`, but the operation must succeed; returns `data`.
    pub async fn ok(&self, token: Option<&str>, query: &str, variables: Value) -> Value {
        let response = self.gql(token, query, variables).await;
        assert!(
            response.get("errors").is_none(),
            "unexpected errors: {response:#}"
        );
        response["data"].clone()
    }

    /// Like `gql`, but the operation must fail; returns the first error.
    pub async fn err(&self, token: Option<&str>, query: &str, variables: Value) -> Value {
        let response = self.gql(token, query, variables).await;
        response["errors"][0].clone()
    }

    /// A verified, active user with `role`; returns an access token.
    pub async fn user(&self, email: &str, role: &str) -> String {
        let db = self.db();
        let role_id: i32 = sqlx::query_scalar("SELECT id FROM roles WHERE name = $1")
            .bind(role)
            .fetch_one(db)
            .await
            .expect("role");
        let hash = secrets::hash_password(PASSWORD).await.unwrap();
        let id = repo::insert(
            db,
            repo::NewUser {
                email,
                password_hash: &hash,
                first_name: "Test",
                last_name: "User",
                role_id,
                is_active: true,
                email_verified_at: Some(rust_graphql_template::common::Timestamp::now()),
                verification_token: None,
                verification_expires_at: None,
                created_by: None,
            },
        )
        .await
        .expect("insert user");
        self.token_for(id).await
    }

    pub async fn token_for(&self, user_id: i32) -> String {
        let user = repo::find_by_id(self.db(), user_id).await.unwrap();
        auth::issue_tokens(&self.state, &user, &ClientInfo::default())
            .await
            .unwrap()
            .access_token
    }

    pub async fn admin(&self) -> String {
        self.user("admin@test.dev", "ADMIN").await
    }

    pub async fn user_id(&self, email: &str) -> i32 {
        sqlx::query_scalar("SELECT id FROM users WHERE lower(email) = lower($1)")
            .bind(email)
            .fetch_one(self.db())
            .await
            .unwrap()
    }

    /// The token the last email of `name` to `email` carried.
    pub fn mailed_token(&self, to: &str) -> String {
        self.mail
            .jobs()
            .into_iter()
            .rev()
            .find_map(|job| match job {
                MailJob::VerificationEmail { email, token, .. }
                | MailJob::PasswordResetEmail { email, token, .. }
                    if email == to =>
                {
                    Some(token)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no token mailed to {to}"))
    }
}

pub fn get(uri: &str) -> Request<Body> {
    Request::get(uri).body(Body::empty()).unwrap()
}

pub fn post_json(uri: &str, body: Value) -> Request<Body> {
    Request::post(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// The error's code, message key and offending fields, for compact assertions.
pub fn code(error: &Value) -> &str {
    error["extensions"]["code"].as_str().unwrap_or_default()
}

pub fn key(error: &Value) -> &str {
    error["extensions"]["messageKey"]
        .as_str()
        .unwrap_or_default()
}

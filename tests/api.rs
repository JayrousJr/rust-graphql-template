mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{ALLOWED_ORIGIN, TestApp, code, get, post_json};
use serde_json::{Value, json};
use sqlx::PgPool;

#[sqlx::test]
async fn root_answers_like_the_nestjs_app(db: PgPool) {
    let app = TestApp::new(db).await;
    let (status, _, body) = app.send(get("/api")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"HOORAY you have reached the backend");
}

#[sqlx::test]
async fn health_reports_the_database_up(db: PgPool) {
    let app = TestApp::new(db).await;
    let (status, _, body) = app.json(get("/api/health")).await;
    assert_eq!(status, StatusCode::OK);
    let up = json!({ "database": { "status": "up" } });
    assert_eq!(
        body,
        json!({ "status": "ok", "info": up, "error": {}, "details": up })
    );
}

#[sqlx::test]
async fn health_reports_503_when_the_database_is_gone(db: PgPool) {
    let app = TestApp::new(db.clone()).await;
    db.close().await;
    let (status, _, body) = app.json(get("/api/health")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["status"], "error");
    assert_eq!(body["error"]["database"]["status"], "down");
}

#[sqlx::test]
async fn lists_supported_locales(db: PgPool) {
    let app = TestApp::new(db).await;
    let data = app.ok(None, "{ getSupportedLocales }", Value::Null).await;
    assert_eq!(data, json!({ "getSupportedLocales": ["en", "sw"] }));
}

#[sqlx::test]
async fn hides_the_schema_from_introspection_in_production(db: PgPool) {
    let query = "{ __schema { queryType { name } } }";
    let dev = TestApp::new(db.clone()).await;
    let data = dev.ok(None, query, Value::Null).await;
    assert_eq!(data["__schema"]["queryType"]["name"], "Query");

    let prod = TestApp::with(db, &[("NODE_ENV", "production")]).await;
    let response = prod.gql(None, query, Value::Null).await;
    assert!(response["data"]["__schema"].is_null(), "{response}");
}

#[sqlx::test]
async fn honours_a_custom_api_prefix(db: PgPool) {
    let app = TestApp::with(db, &[("API_PREFIX", "v1")]).await;
    assert_eq!(app.send(get("/v1/health")).await.0, StatusCode::OK);
    assert_eq!(app.send(get("/api/health")).await.0, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn unknown_routes_answer_like_nest(db: PgPool) {
    let app = TestApp::new(db).await;
    let (status, headers, body) = app.json(get("/api/nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["message"], "Cannot GET /api/nope");
    assert_eq!(body["requestId"], headers["x-request-id"].to_str().unwrap());
}

#[sqlx::test]
async fn allows_credentialed_cors_only_from_configured_origins(db: PgPool) {
    let app = TestApp::new(db).await;
    let preflight = |origin: &str| {
        Request::options("/api/graphql")
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                "content-type,authorization",
            )
            .body(Body::empty())
            .unwrap()
    };

    let (_, headers, _) = app.send(preflight(ALLOWED_ORIGIN)).await;
    assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], ALLOWED_ORIGIN);
    assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_CREDENTIALS], "true");

    let (_, headers, _) = app.send(preflight("https://evil.example")).await;
    assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
}

#[sqlx::test]
async fn sets_helmet_security_headers(db: PgPool) {
    let app = TestApp::with(db, &[("NODE_ENV", "production")]).await;
    let (_, headers, _) = app.send(get("/api/health")).await;
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["x-frame-options"], "SAMEORIGIN");
    assert_eq!(headers["referrer-policy"], "no-referrer");
    assert!(
        headers["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("script-src 'self';")
    );
}

fn limited_app_overrides(limit: &'static str) -> [(&'static str, &'static str); 4] {
    [
        ("RATE_LIMIT_ENABLED", "true"),
        ("RATE_LIMIT_STRICT_LIMIT", limit),
        ("RATE_LIMIT_LIST_LIMIT", limit),
        ("TRUST_PROXY", "1"),
    ]
}

fn forgot_password_from(ip: &str, email: &str) -> Request<Body> {
    Request::post("/api/auth/forgot-password")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-forwarded-for", ip)
        .body(Body::from(json!({ "email": email }).to_string()))
        .unwrap()
}

#[sqlx::test]
async fn strict_routes_block_an_address_past_the_limit(db: PgPool) {
    let app = TestApp::with(db, &limited_app_overrides("2")).await;
    for (n, remaining) in ["1", "0"].into_iter().enumerate() {
        let email = format!("someone{n}@example.com");
        let (status, headers, _) = app.send(forgot_password_from("203.0.113.1", &email)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(headers["x-ratelimit-limit"], "2");
        assert_eq!(headers["x-ratelimit-remaining"], remaining);
    }

    let (status, headers, body) = app
        .json(forgot_password_from("203.0.113.1", "other@example.com"))
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(headers[header::RETRY_AFTER], "600");
    assert_eq!(body["statusCode"], 429);
    assert_eq!(body["code"], "TOO_MANY_REQUESTS");
    assert_eq!(
        body["message"],
        "Too many requests. Try again in 600 seconds."
    );
    assert_eq!(body["details"]["scope"], "ip");
    assert_eq!(body["details"]["windowSeconds"], 600);
    assert!(body["requestId"].is_string());

    let (status, _, _) = app
        .send(forgot_password_from("203.0.113.2", "other@example.com"))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// Clients refresh on every page load, so refresh has its own, looser limit
/// and never eats into the strict one that guards login.
#[sqlx::test]
async fn refresh_has_its_own_limit(db: PgPool) {
    let mut overrides = limited_app_overrides("1").to_vec();
    overrides.push(("RATE_LIMIT_REFRESH_LIMIT", "3"));
    let app = TestApp::with(db, &overrides).await;
    let refresh = || {
        Request::post("/api/auth/refresh")
            .header("x-forwarded-for", "203.0.113.1")
            .body(Body::empty())
            .unwrap()
    };

    for remaining in ["2", "1", "0"] {
        let (status, headers, _) = app.send(refresh()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(headers["x-ratelimit-limit"], "3");
        assert_eq!(headers["x-ratelimit-remaining"], remaining);
    }
    let (status, _, body) = app.json(refresh()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["details"]["scope"], "ip");

    let (status, _, _) = app
        .send(forgot_password_from("203.0.113.1", "someone@example.com"))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[sqlx::test]
async fn rest_and_graphql_share_an_account_counter_across_addresses(db: PgPool) {
    let app = TestApp::with(db, &limited_app_overrides("2")).await;
    for ip in ["203.0.113.1", "203.0.113.2"] {
        let (status, _, _) = app
            .send(forgot_password_from(ip, "Victim@Example.com"))
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    let request = Request::post("/api/graphql")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-forwarded-for", "203.0.113.3")
        .body(Body::from(
            json!({ "query": r#"mutation { forgotPassword(email: "victim@example.com") }"# })
                .to_string(),
        ))
        .unwrap();
    let (status, headers, body) = app.json(request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::RETRY_AFTER], "600");
    let error = &body["errors"][0];
    assert_eq!(code(error), "TOO_MANY_REQUESTS");
    assert_eq!(error["extensions"]["details"]["scope"], "account");
}

#[sqlx::test]
async fn listings_are_limited_and_other_operations_are_not(db: PgPool) {
    let app = TestApp::with(db, &limited_app_overrides("1")).await;
    let query = |q: &str| post_json("/api/graphql", json!({ "query": q }));

    let (_, headers, body) = app.json(query("{ getPublishedPosts { total } }")).await;
    assert!(body["errors"].is_null(), "{body}");
    assert_eq!(headers["x-ratelimit-remaining"], "0");
    let (_, _, body) = app.json(query("{ getPublishedPosts { total } }")).await;
    assert_eq!(code(&body["errors"][0]), "TOO_MANY_REQUESTS");
    assert_eq!(body["errors"][0]["extensions"]["details"]["scope"], "ip");

    for _ in 0..3 {
        let (_, headers, body) = app.json(query("{ getSupportedLocales }")).await;
        assert!(body["errors"].is_null(), "{body}");
        assert!(!headers.contains_key("x-ratelimit-limit"));
    }
    let (_, headers, _) = app.send(get("/api/health")).await;
    assert!(!headers.contains_key("x-ratelimit-limit"));
}

#[sqlx::test]
async fn tells_clients_whether_they_must_or_may_update(db: PgPool) {
    let app = TestApp::with(
        db,
        &[
            ("APP_ANDROID_MIN_VERSION", "2.0.0"),
            ("APP_ANDROID_LATEST_VERSION", "2.4.1"),
            (
                "APP_ANDROID_STORE_URL",
                "https://play.google.com/store/apps/details?id=app",
            ),
        ],
    )
    .await;
    let status = "query($p: ClientPlatform!, $v: String!) { appVersionStatus(platform: $p, version: $v) \
                  { platform currentVersion minimumVersion latestVersion hardUpdate softUpdate storeUrl } }";

    let data = app
        .ok(None, status, json!({ "p": "ANDROID", "v": "1.9" }))
        .await;
    assert_eq!(
        data["appVersionStatus"],
        json!({
            "platform": "ANDROID",
            "currentVersion": "1.9",
            "minimumVersion": "2.0.0",
            "latestVersion": "2.4.1",
            "hardUpdate": true,
            "softUpdate": false,
            "storeUrl": "https://play.google.com/store/apps/details?id=app",
        })
    );
    let error = app
        .err(None, status, json!({ "p": "IOS", "v": "2.x" }))
        .await;
    assert_eq!(code(&error), "BAD_USER_INPUT");
    assert_eq!(
        error["extensions"]["details"]["expectedFormat"],
        "MAJOR.MINOR.PATCH"
    );

    let (status, _, body) = app
        .json(get("/api/app/version?platform=android&version=2.1"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (body["hardUpdate"].as_bool(), body["softUpdate"].as_bool()),
        (Some(false), Some(true))
    );

    let (status, _, body) = app
        .json(get("/api/app/version?platform=windows&debug=1"))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let fields: Vec<_> = body["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["field"].as_str().unwrap())
        .collect();
    assert_eq!(fields, ["debug", "platform", "version"]);
}

#[sqlx::test]
async fn refuses_cookie_only_state_changes_outside_auth_and_graphql(db: PgPool) {
    let app = TestApp::new(db).await;
    let request = Request::post("/api/files/upload")
        .header(header::COOKIE, "refresh_token=abc")
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = app.json(request).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body,
        json!({ "statusCode": 403, "message": "Invalid CSRF token", "code": "FORBIDDEN" })
    );
}

#[sqlx::test]
async fn translates_errors_into_the_requested_language(db: PgPool) {
    let app = TestApp::new(db).await;
    let request = Request::post("/api/graphql")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-lang", "sw")
        .body(Body::from(
            json!({ "query": "{ me { email } }" }).to_string(),
        ))
        .unwrap();
    let (_, _, body) = app.json(request).await;
    let error = &body["errors"][0];
    assert_eq!(error["extensions"]["code"], "UNAUTHENTICATED");
    assert_eq!(error["extensions"]["messageKey"], "errors.UNAUTHENTICATED");
    assert_ne!(
        error["message"],
        "Authentication required. Please log in to continue."
    );
}

#[sqlx::test]
async fn reports_graphql_validation_problems_verbatim(db: PgPool) {
    let app = TestApp::new(db).await;
    let error = app.err(None, "{ noSuchField }", Value::Null).await;
    assert_eq!(error["extensions"]["code"], "GRAPHQL_VALIDATION_FAILED");
    assert!(error["message"].as_str().unwrap().contains("noSuchField"));
}

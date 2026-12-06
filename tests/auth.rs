mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{PASSWORD, TestApp, code, get, key, post_json};
use rust_graphql_template::auth::tokens;
use rust_graphql_template::mail::MailJob;
use serde_json::{Value, json};
use sqlx::PgPool;

const REGISTER: &str = "mutation($input: RegisterUserInput!) { registerUser(registerUserInput: $input) { uniqueId email isActive emailVerifiedAt role { name } } }";

async fn register(app: &TestApp, email: &str) -> Value {
    let input = json!({ "input": { "email": email, "password": PASSWORD, "firstName": "Ann", "lastName": "Lee" } });
    app.ok(None, REGISTER, input).await["registerUser"].clone()
}

async fn login(
    app: &TestApp,
    email: &str,
    password: &str,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    app.json(post_json(
        "/api/auth/login",
        json!({ "email": email, "password": password }),
    ))
    .await
}

fn refresh_cookie(headers: &axum::http::HeaderMap) -> String {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("refresh_token=") && !c.starts_with("refresh_token=;"))
        .and_then(|c| c.split(';').next())
        .expect("refresh cookie")
        .to_owned()
}

#[sqlx::test]
async fn registers_an_inactive_user_and_emails_a_verification_link(db: PgPool) {
    let app = TestApp::new(db).await;
    let user = register(&app, "ann@test.dev").await;
    assert_eq!(user["isActive"], false);
    assert!(user["emailVerifiedAt"].is_null());
    assert_eq!(user["role"]["name"], "USER");

    let jobs = app.mail.jobs();
    assert!(
        matches!(&jobs[0], MailJob::VerificationEmail { email, token, .. } if email == "ann@test.dev" && token.len() == 64)
    );

    let stored: String =
        sqlx::query_scalar("SELECT verification_token FROM users WHERE email = 'ann@test.dev'")
            .fetch_one(app.db())
            .await
            .unwrap();
    assert_ne!(
        stored,
        app.mailed_token("ann@test.dev"),
        "only the hash is stored"
    );
}

#[sqlx::test]
async fn rejects_bad_registrations_with_every_problem_listed(db: PgPool) {
    let app = TestApp::new(db).await;
    let input = json!({ "input": { "email": "nope", "password": "short", "firstName": "A", "lastName": "B" } });
    let error = app.err(None, REGISTER, input).await;
    assert_eq!(code(&error), "BAD_USER_INPUT");
    let fields: Vec<_> = error["extensions"]["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["field"].as_str().unwrap())
        .collect();
    assert_eq!(fields, ["email", "password"]);

    register(&app, "ann@test.dev").await;
    let input = json!({ "input": { "email": "ANN@test.dev", "password": PASSWORD, "firstName": "A", "lastName": "B" } });
    let error = app.err(None, REGISTER, input).await;
    assert_eq!(code(&error), "CONFLICT");
    assert_eq!(error["extensions"]["errors"][0]["field"], "email");
}

#[sqlx::test]
async fn verifying_activates_the_account_and_welcomes_the_user(db: PgPool) {
    let app = TestApp::new(db).await;
    register(&app, "ann@test.dev").await;
    let token = app.mailed_token("ann@test.dev");

    let data = app
        .ok(
            None,
            "mutation($t: String!) { verifyEmail(token: $t) { isActive emailVerifiedAt } }",
            json!({ "t": token }),
        )
        .await;
    assert_eq!(data["verifyEmail"]["isActive"], true);
    assert!(data["verifyEmail"]["emailVerifiedAt"].is_string());

    let welcome: String = sqlx::query_scalar("SELECT title_key FROM notifications")
        .fetch_one(app.db())
        .await
        .unwrap();
    assert_eq!(welcome, "notifications.welcome_title");

    let error = app
        .err(
            None,
            "mutation($t: String!) { verifyEmail(token: $t) { isActive } }",
            json!({ "t": token }),
        )
        .await;
    assert_eq!(key(&error), "errors.invalid_token");
}

#[sqlx::test]
async fn login_refuses_unverified_accounts_and_wrong_passwords(db: PgPool) {
    let app = TestApp::new(db).await;
    register(&app, "ann@test.dev").await;
    let (status, _, body) = login(&app, "ann@test.dev", PASSWORD).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["messageKey"], "errors.email_not_verified");

    app.user("bob@test.dev", "USER").await;
    let (status, _, body) = login(&app, "bob@test.dev", "wrong-password").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["messageKey"], "errors.invalid_credentials");
    assert_eq!(body["code"], "UNAUTHENTICATED");
    assert!(body["requestId"].is_string());

    let (status, _, body) = login(&app, "nobody@test.dev", PASSWORD).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["messageKey"], "errors.invalid_credentials");
}

#[sqlx::test]
async fn locks_the_account_after_five_failed_logins(db: PgPool) {
    let app = TestApp::new(db).await;
    app.user("bob@test.dev", "USER").await;
    for _ in 0..4 {
        let (_, _, body) = login(&app, "bob@test.dev", "wrong").await;
        assert_eq!(body["messageKey"], "errors.invalid_credentials");
    }
    let (_, _, body) = login(&app, "bob@test.dev", "wrong").await;
    assert_eq!(body["messageKey"], "errors.account_locked");
    assert_eq!(body["details"]["retryAfterMinutes"], 15);

    let (status, _, body) = login(&app, "bob@test.dev", PASSWORD).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["messageKey"], "errors.account_locked");
    assert!(body["message"].as_str().unwrap().contains("15 minutes"));
}

#[sqlx::test]
async fn a_successful_login_resets_the_failure_count(db: PgPool) {
    let app = TestApp::new(db).await;
    app.user("bob@test.dev", "USER").await;
    for _ in 0..3 {
        login(&app, "bob@test.dev", "wrong").await;
    }
    assert_eq!(
        login(&app, "bob@test.dev", PASSWORD).await.0,
        StatusCode::OK
    );
    let attempts: i32 =
        sqlx::query_scalar("SELECT failed_login_attempts FROM users WHERE email = 'bob@test.dev'")
            .fetch_one(app.db())
            .await
            .unwrap();
    assert_eq!(attempts, 0);
}

#[sqlx::test]
async fn login_issues_tokens_and_an_http_only_refresh_cookie(db: PgPool) {
    let app = TestApp::new(db).await;
    app.user("bob@test.dev", "USER").await;
    let (status, headers, body) = login(&app, "Bob@Test.dev", PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let access = body["accessToken"].as_str().unwrap();
    assert!(
        body.get("refreshToken").is_none(),
        "the refresh token stays in the cookie"
    );

    let claims = tokens::verify(&app.state.config.jwt_access, access).unwrap();
    assert_eq!(claims.email, "bob@test.dev");
    assert_eq!(claims.role, "USER");

    let cookie = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_owned())
        .find(|c| c.starts_with("refresh_token="))
        .unwrap();
    assert!(cookie.contains("HttpOnly"));
    assert!(cookie.contains("Path=/api/auth"));
    assert!(cookie.contains("SameSite=Strict"));

    let me = app
        .ok(Some(access), "{ me { email role { name } } }", Value::Null)
        .await;
    assert_eq!(me["me"]["email"], "bob@test.dev");
}

#[sqlx::test]
async fn refresh_rotates_the_session(db: PgPool) {
    let app = TestApp::new(db).await;
    app.user("bob@test.dev", "USER").await;
    let (_, headers, _) = login(&app, "bob@test.dev", PASSWORD).await;
    let cookie = refresh_cookie(&headers);

    let refresh = |cookie: String| {
        Request::post("/api/auth/refresh")
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap()
    };
    let (status, headers, body) = app.json(refresh(cookie.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["accessToken"].is_string());
    let rotated = refresh_cookie(&headers);
    assert_ne!(rotated, cookie);

    let (status, _, body) = app.json(refresh(cookie)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["messageKey"], "errors.session_expired");

    let (status, _, _) = app.json(refresh(rotated)).await;
    assert_eq!(status, StatusCode::OK);
}

#[sqlx::test]
async fn refresh_accepts_the_token_in_the_body(db: PgPool) {
    let app = TestApp::new(db).await;
    app.user("bob@test.dev", "USER").await;
    let (_, headers, _) = login(&app, "bob@test.dev", PASSWORD).await;
    let token = refresh_cookie(&headers)
        .trim_start_matches("refresh_token=")
        .to_owned();
    let (status, _, _) = app
        .json(post_json(
            "/api/auth/refresh",
            json!({ "refreshToken": token }),
        ))
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, body) = app
        .json(post_json(
            "/api/auth/refresh",
            json!({ "refreshToken": "garbage" }),
        ))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["messageKey"], "errors.invalid_refresh_token");
}

#[sqlx::test]
async fn logout_revokes_the_session_and_clears_the_cookie(db: PgPool) {
    let app = TestApp::new(db).await;
    app.user("bob@test.dev", "USER").await;
    let (_, headers, _) = login(&app, "bob@test.dev", PASSWORD).await;
    let cookie = refresh_cookie(&headers);

    let logout = Request::post("/api/auth/logout")
        .header(header::COOKIE, cookie.clone())
        .body(Body::empty())
        .unwrap();
    let (status, headers, _) = app.send(logout).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );

    let refresh = Request::post("/api/auth/refresh")
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.send(refresh).await.0, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn sessions_can_be_listed_and_revoked(db: PgPool) {
    let app = TestApp::new(db).await;
    let token = app.user("bob@test.dev", "USER").await;
    login(&app, "bob@test.dev", PASSWORD).await;

    let data = app
        .ok(
            Some(&token),
            "{ mySessions { uniqueId expiresAt } }",
            Value::Null,
        )
        .await;
    let sessions = data["mySessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);

    let target = sessions[1]["uniqueId"].as_str().unwrap();
    let revoke = "mutation($id: String!) { revokeSession(uniqueId: $id) }";
    app.ok(Some(&token), revoke, json!({ "id": target })).await;
    let data = app
        .ok(Some(&token), "{ mySessions { uniqueId } }", Value::Null)
        .await;
    assert_eq!(data["mySessions"].as_array().unwrap().len(), 1);

    let error = app.err(Some(&token), revoke, json!({ "id": target })).await;
    assert_eq!(key(&error), "errors.session_not_found");
    assert_eq!(error["extensions"]["details"]["uniqueId"], target);

    let (status, _, body) = app.json(get("/api/auth/sessions")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["messageKey"], "errors.UNAUTHENTICATED");
}

#[sqlx::test]
async fn resets_a_forgotten_password_and_signs_out_everywhere(db: PgPool) {
    let app = TestApp::new(db).await;
    app.user("bob@test.dev", "USER").await;
    let (_, headers, _) = login(&app, "bob@test.dev", PASSWORD).await;
    let old_cookie = refresh_cookie(&headers);

    app.ok(
        None,
        r#"mutation { forgotPassword(email: "bob@test.dev") }"#,
        Value::Null,
    )
    .await;
    app.ok(
        None,
        r#"mutation { forgotPassword(email: "ghost@test.dev") }"#,
        Value::Null,
    )
    .await;
    assert_eq!(
        app.mail.jobs().len(),
        1,
        "unknown addresses get no email and no error"
    );
    let token = app.mailed_token("bob@test.dev");

    let reset = "mutation($t: String!, $p: String!) { resetPassword(token: $t, password: $p) }";
    let error = app
        .err(None, reset, json!({ "t": token, "p": PASSWORD }))
        .await;
    assert_eq!(key(&error), "errors.password_same_as_current");

    app.ok(None, reset, json!({ "t": token, "p": "NewPassword456!" }))
        .await;
    assert_eq!(
        login(&app, "bob@test.dev", "NewPassword456!").await.0,
        StatusCode::OK
    );

    let refresh = Request::post("/api/auth/refresh")
        .header(header::COOKIE, old_cookie)
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.send(refresh).await.0, StatusCode::UNAUTHORIZED);

    let error = app
        .err(None, reset, json!({ "t": token, "p": "Another789!" }))
        .await;
    assert_eq!(key(&error), "errors.invalid_token");
}

#[sqlx::test]
async fn changes_the_password_after_checking_the_current_one(db: PgPool) {
    let app = TestApp::new(db).await;
    let token = app.user("bob@test.dev", "USER").await;
    let change = "mutation($c: String!, $n: String!) { changePassword(currentPassword: $c, newPassword: $n) { message } }";

    let error = app
        .err(
            Some(&token),
            change,
            json!({ "c": "wrong", "n": "NewPassword456!" }),
        )
        .await;
    assert_eq!(key(&error), "errors.current_password_incorrect");
    assert_eq!(error["extensions"]["errors"][0]["field"], "currentPassword");

    let error = app
        .err(Some(&token), change, json!({ "c": PASSWORD, "n": "short" }))
        .await;
    assert_eq!(error["extensions"]["errors"][0]["field"], "newPassword");

    let data = app
        .ok(
            Some(&token),
            change,
            json!({ "c": PASSWORD, "n": "NewPassword456!" }),
        )
        .await;
    assert_eq!(
        data["changePassword"]["message"],
        "Password has been changed Successiful"
    );
}

#[sqlx::test]
async fn resends_verification_only_to_unverified_accounts(db: PgPool) {
    let app = TestApp::new(db).await;
    register(&app, "ann@test.dev").await;
    app.user("bob@test.dev", "USER").await;
    let resend = "mutation($e: String!) { resendVerification(email: $e) }";
    app.ok(None, resend, json!({ "e": "ann@test.dev" })).await;
    app.ok(None, resend, json!({ "e": "bob@test.dev" })).await;
    assert_eq!(app.mail.jobs().len(), 2);
}

#[sqlx::test]
async fn explains_why_a_token_was_refused(db: PgPool) {
    let app = TestApp::new(db).await;
    let error = app
        .err(Some("not-a-jwt"), "{ me { email } }", Value::Null)
        .await;
    assert_eq!(key(&error), "errors.access_token_invalid");

    let mut jwt = app.state.config.jwt_access.clone();
    jwt.expires_in = std::time::Duration::ZERO;
    let expired = tokens::sign(&jwt, "someone", "a@b.co", "USER", "sid").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let error = app
        .err(Some(&expired), "{ me { email } }", Value::Null)
        .await;
    assert_eq!(key(&error), "errors.access_token_expired");
}

#[sqlx::test]
async fn rest_bodies_name_the_field_at_fault(db: PgPool) {
    let app = TestApp::new(db).await;
    let (status, _, body) = app
        .json(post_json("/api/auth/login", json!({ "email": "a@b.co" })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["errors"][0]["field"], "password");
    assert_eq!(body["errors"][0]["messages"][0], "password is required.");

    let (_, _, body) = app
        .json(post_json(
            "/api/auth/login",
            json!({ "email": "a@b.co", "password": "x", "isAdmin": true }),
        ))
        .await;
    assert_eq!(body["errors"][0]["field"], "isAdmin");
}

#[sqlx::test]
async fn rest_registration_answers_201_with_a_translated_message(db: PgPool) {
    let app = TestApp::new(db).await;
    let body = json!({ "email": "ann@test.dev", "password": PASSWORD, "firstName": "Ann", "lastName": "Lee" });
    let (status, _, body) = app.json(post_json("/api/auth/register", body)).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["message"], "You have successiful created your account");
}

#[sqlx::test]
async fn rest_verify_email_does_not_leak_internal_ids(db: PgPool) {
    let app = TestApp::new(db).await;
    register(&app, "ann@test.dev").await;
    let token = app.mailed_token("ann@test.dev");
    let (status, _, body) = app
        .json(post_json(
            "/api/auth/verify-email",
            json!({ "token": token }),
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["email"], "ann@test.dev");
    assert!(body.get("id").is_none() && body.get("roleId").is_none());
}

#[sqlx::test]
async fn google_sign_in_is_404_until_configured(db: PgPool) {
    let app = TestApp::new(db).await;
    let (status, _, body) = app.json(get("/api/auth/google")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["messageKey"], "errors.oauth_not_configured");
}

#[sqlx::test]
async fn google_sign_in_redirects_to_the_consent_screen(db: PgPool) {
    let app = TestApp::with(
        db,
        &[
            ("GOOGLE_CLIENT_ID", "client"),
            ("GOOGLE_CLIENT_SECRET", "secret"),
            (
                "GOOGLE_CALLBACK_URL",
                "http://localhost:3005/api/auth/google/callback",
            ),
        ],
    )
    .await;
    let (status, headers, _) = app.send(get("/api/auth/google")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = headers[header::LOCATION].to_str().unwrap();
    assert!(location.starts_with("https://accounts.google.com/o/oauth2/v2/auth?client_id=client"));
    assert!(
        headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .starts_with("oauth_state=")
    );

    let (status, headers, _) = app
        .send(get("/api/auth/google/callback?code=x&state=forged"))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(
        headers[header::LOCATION]
            .to_str()
            .unwrap()
            .ends_with("/auth/callback#error=oauth_failed")
    );
}

#[sqlx::test]
async fn removes_unverified_accounts_past_their_window(db: PgPool) {
    let app = TestApp::new(db).await;
    register(&app, "late@test.dev").await;
    register(&app, "fresh@test.dev").await;
    sqlx::query("UPDATE users SET verification_expires_at = now() - interval '1 day' WHERE email = 'late@test.dev'")
        .execute(app.db())
        .await
        .unwrap();
    let removed = rust_graphql_template::auth::remove_unverified_accounts(&app.state)
        .await
        .unwrap();
    assert_eq!(removed, 1);
    let left: Vec<String> = sqlx::query_scalar("SELECT email FROM users")
        .fetch_all(app.db())
        .await
        .unwrap();
    assert_eq!(left, ["fresh@test.dev"]);
}

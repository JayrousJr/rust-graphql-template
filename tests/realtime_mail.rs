mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Form;
use axum::routing::{get, post};
use common::TestApp;
use futures_util::{SinkExt, StreamExt};
use rust_graphql_template::auth::google::GoogleOauth;
use rust_graphql_template::config::GoogleOauthConfig;
use rust_graphql_template::events::NotificationEvent;
use rust_graphql_template::mail::queue::MAX_ATTEMPTS;
use rust_graphql_template::mail::transport::{Email, Mailer, Outbox, SendError};
use rust_graphql_template::mail::worker::MailWorker;
use rust_graphql_template::mail::{MailJob, MailQueue, NewsletterChange, RedisMailQueue};
use rust_graphql_template::notifications::{self, Notify};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

async fn serve(router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    addr
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn next_text(ws: &mut Ws) -> String {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for a frame")
            .expect("socket closed")
            .unwrap();
        if let Message::Text(text) = frame {
            return text.to_string();
        }
    }
}

/// The next Socket.IO packet, answering engine.io pings on the way.
async fn next_packet(ws: &mut Ws) -> String {
    loop {
        let text = next_text(ws).await;
        if text == "2" {
            ws.send(Message::text("3")).await.unwrap();
            continue;
        }
        return text;
    }
}

/// Opens a Socket.IO connection to the `/ws` namespace; returns the
/// namespace's answer to the handshake.
async fn socket_io(addr: SocketAddr, token: &str) -> (Ws, String) {
    let url = format!("ws://{addr}/socket.io/?EIO=4&transport=websocket");
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    assert!(
        next_text(&mut ws).await.starts_with('0'),
        "engine.io open packet"
    );
    ws.send(Message::text(format!(
        "40/ws,{}",
        json!({ "token": token })
    )))
    .await
    .unwrap();
    let answer = next_packet(&mut ws).await;
    (ws, answer)
}

#[sqlx::test]
async fn pushes_notifications_to_the_owners_sockets_only(db: PgPool) {
    let app = TestApp::new(db).await;
    let bob = app.user("bob@test.dev", "USER").await;
    let eve = app.user("eve@test.dev", "USER").await;
    let addr = serve(app.router.clone()).await;

    let (mut bob_ws, answer) = socket_io(addr, &bob).await;
    assert!(answer.starts_with("40/ws,"), "{answer}");
    let (mut eve_ws, _) = socket_io(addr, &eve).await;

    let bob_id = app.user_id("bob@test.dev").await;
    notifications::notify(
        &app.state,
        bob_id,
        Notify {
            title_key: "hello".into(),
            message_key: "world".into(),
            ..Default::default()
        },
    )
    .await;

    let packet = next_packet(&mut bob_ws).await;
    let payload: Value =
        serde_json::from_str(packet.strip_prefix("42/ws,").expect("event packet")).unwrap();
    assert_eq!(payload[0], "notification");
    assert_eq!(payload[1]["titleKey"], "hello");
    assert_eq!(payload[1]["type"], "INFO");
    assert!(
        payload[1].get("id").is_none() && payload[1].get("userId").is_none(),
        "no internal ids"
    );

    let quiet = tokio::time::timeout(Duration::from_millis(300), next_packet(&mut eve_ws)).await;
    assert!(
        quiet.is_err(),
        "eve must not get bob's notification: {quiet:?}"
    );
}

#[sqlx::test]
async fn refuses_sockets_without_a_valid_token(db: PgPool) {
    let app = TestApp::new(db).await;
    let addr = serve(app.router.clone()).await;
    let (_, answer) = socket_io(addr, "forged").await;
    assert!(answer.starts_with("44/ws,"), "{answer}");
    assert!(answer.contains("Unauthorized"));
}

#[sqlx::test]
async fn streams_graphql_subscriptions_over_websocket(db: PgPool) {
    let app = TestApp::new(db).await;
    let addr = serve(app.router.clone()).await;

    let mut request = format!("ws://{addr}/api/graphql")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "sec-websocket-protocol",
        "graphql-transport-ws".parse().unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    ws.send(Message::text(
        json!({ "type": "connection_init" }).to_string(),
    ))
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&next_text(&mut ws).await).unwrap()["type"],
        "connection_ack"
    );
    let subscribe = json!({ "id": "1", "type": "subscribe", "payload": { "query": "subscription { onNotification { type title body resourceId } }" } });
    ws.send(Message::text(subscribe.to_string())).await.unwrap();

    let event = NotificationEvent {
        kind: "campaign".into(),
        title: "Sent".into(),
        body: None,
        resource_id: Some("abc".into()),
    };
    let mut received = None;
    for _ in 0..20 {
        app.state.events.publish(event.clone());
        if let Ok(text) = tokio::time::timeout(Duration::from_millis(100), next_text(&mut ws)).await
        {
            received = Some(serde_json::from_str::<Value>(&text).unwrap());
            break;
        }
    }
    let message = received.expect("no subscription event arrived");
    assert_eq!(message["type"], "next");
    assert_eq!(
        message["payload"]["data"]["onNotification"],
        json!({ "type": "campaign", "title": "Sent", "body": null, "resourceId": "abc" })
    );
}

#[sqlx::test]
async fn serves_apollo_sandbox_outside_production_only(db: PgPool) {
    let dev = TestApp::new(db.clone()).await;
    let (status, _, body) = dev.send(common::get("/api/graphql")).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert!(String::from_utf8(body).unwrap().contains("EmbeddedSandbox"));

    let prod = TestApp::with(db, &[("NODE_ENV", "production")]).await;
    assert_eq!(
        prod.send(common::get("/api/graphql")).await.0,
        axum::http::StatusCode::NOT_FOUND
    );
}

fn worker(app: &TestApp, mailer: Arc<dyn Mailer>) -> MailWorker {
    MailWorker {
        config: app.state.config.clone(),
        i18n: app.state.i18n.clone(),
        db: app.state.db.clone(),
        mailer,
    }
}

#[sqlx::test]
async fn renders_emails_in_the_recipients_language(db: PgPool) {
    let app = TestApp::new(db).await;
    let outbox = Outbox::default();
    let worker = worker(&app, Arc::new(outbox.clone()));
    worker
        .process(&MailJob::VerificationEmail {
            email: "ann@test.dev".into(),
            first_name: "<Ann>".into(),
            token: "tok".into(),
            locale: "sw".into(),
        })
        .await
        .unwrap();
    worker
        .process(&MailJob::NewsletterConfirmation {
            email: "ann@test.dev".into(),
            first_name: "Ann".into(),
            locale: "en".into(),
            kind: NewsletterChange::Unsubscribe,
        })
        .await
        .unwrap();

    let sent = outbox.sent();
    assert_eq!(sent[0].to, "ann@test.dev");
    assert_ne!(sent[0].subject, "Verify your email address");
    assert!(sent[0].html.contains("&lt;Ann&gt;"), "names are escaped");
    assert!(
        sent[0]
            .text
            .contains("http://localhost:3005/auth/verify-email?token=tok")
    );
    assert_eq!(sent[1].subject, "You've been unsubscribed");
}

struct Broken;

#[async_trait::async_trait]
impl Mailer for Broken {
    async fn send(&self, _: &Email) -> Result<(), SendError> {
        Err("SMTP said no".into())
    }
}

#[sqlx::test]
async fn records_campaign_delivery_on_the_recipient(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let reader = app.user("reader@test.dev", "USER").await;
    app.ok(
        Some(&reader),
        "mutation { subscribeToNewsletter { message } }",
        Value::Null,
    )
    .await;
    let id = app
        .ok(Some(&admin), r#"mutation { createCampaign(input: { subject: "S", bodyHtml: "<p>B</p>", bodyText: "B" }) { data { uniqueId } } }"#, Value::Null)
        .await["createCampaign"]["data"]["uniqueId"]
        .clone();
    app.ok(
        Some(&admin),
        "mutation($id: String!) { sendCampaign(uniqueId: $id) { message } }",
        json!({ "id": id }),
    )
    .await;
    let job = app
        .mail
        .jobs()
        .into_iter()
        .find(|j| matches!(j, MailJob::CampaignEmail { .. }))
        .unwrap();

    let error = worker(&app, Arc::new(Broken))
        .process(&job)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "SMTP said no");
    let row: (String, Option<String>) =
        sqlx::query_as("SELECT status::text, error FROM campaign_recipients")
            .fetch_one(app.db())
            .await
            .unwrap();
    assert_eq!(row, ("FAILED".into(), Some("SMTP said no".into())));

    let outbox = Outbox::default();
    worker(&app, Arc::new(outbox.clone()))
        .process(&job)
        .await
        .unwrap();
    let row: (String, Option<String>) =
        sqlx::query_as("SELECT status::text, error FROM campaign_recipients")
            .fetch_one(app.db())
            .await
            .unwrap();
    assert_eq!(row, ("SENT".into(), None));
    assert!(outbox.sent()[0].html.contains("max-width:600px"));
}

fn redis_url() -> String {
    let host = std::env::var("REDIS_HOST").unwrap_or_else(|_| "localhost".into());
    let port = std::env::var("REDIS_PORT").unwrap_or_else(|_| "6379".into());
    format!("redis://{host}:{port}")
}

#[tokio::test]
async fn the_redis_queue_retries_with_backoff_then_parks_failures() {
    let prefix = format!("mail-test-{}", uuid::Uuid::now_v7());
    let queue = RedisMailQueue::connect(&redis_url(), &prefix)
        .await
        .expect("Redis is running");
    let idle = queue.pop(Duration::from_secs(1)).await;
    assert!(
        matches!(idle, Ok(None)),
        "an idle wait is not an error: {idle:?}"
    );
    let job = MailJob::PasswordResetEmail {
        email: "a@test.dev".into(),
        first_name: "A".into(),
        token: "t".into(),
        locale: "en".into(),
    };
    queue.push(job.clone()).await.unwrap();

    let mut envelope = queue
        .pop(Duration::from_secs(1))
        .await
        .unwrap()
        .expect("queued job");
    assert_eq!(envelope.job, job);
    assert_eq!(envelope.attempts, 0);

    for attempt in 1..MAX_ATTEMPTS {
        assert!(
            queue.retry_or_fail(envelope).await.unwrap(),
            "attempt {attempt} is retried"
        );
        assert_eq!(queue.delayed_count().await.unwrap(), 1);
        assert!(
            queue
                .pop(Duration::from_millis(100))
                .await
                .unwrap()
                .is_none(),
            "not due yet"
        );
        tokio::time::sleep(Duration::from_millis(1000 * 2u64.pow(attempt - 1) + 50)).await;
        envelope = queue
            .pop(Duration::from_secs(1))
            .await
            .unwrap()
            .expect("due again");
        assert_eq!(envelope.attempts, attempt);
    }
    assert!(!queue.retry_or_fail(envelope).await.unwrap());
    let failed = queue.failed().await.unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].attempts, MAX_ATTEMPTS);

    let client = redis::Client::open(redis_url()).unwrap();
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    let _: () = redis::cmd("DEL")
        .arg(format!("{prefix}:waiting"))
        .arg(format!("{prefix}:delayed"))
        .arg(format!("{prefix}:failed"))
        .query_async(&mut conn)
        .await
        .unwrap();
}

#[derive(serde::Deserialize)]
struct TokenForm {
    code: String,
    grant_type: String,
}

#[sqlx::test]
async fn google_sign_in_creates_a_verified_account(db: PgPool) {
    let app = TestApp::new(db).await;
    let provider = Router::new()
        .route(
            "/token",
            post(|Form(form): Form<TokenForm>| async move {
                assert_eq!(form.grant_type, "authorization_code");
                if form.code == "good" {
                    axum::Json(json!({ "access_token": "google-token" })).into_response_ok()
                } else {
                    (axum::http::StatusCode::BAD_REQUEST, "bad code").into_response_ok()
                }
            }),
        )
        .route(
            "/userinfo",
            get(|| async {
                axum::Json(json!({ "email": "gina@gmail.test", "email_verified": true, "given_name": "Gina", "family_name": "G" }))
            }),
        );
    let addr = serve(provider).await;
    let google = GoogleOauth {
        config: GoogleOauthConfig {
            client_id: "id".into(),
            client_secret: "secret".into(),
            callback_url: "http://localhost/cb".into(),
        },
        token_url: format!("http://{addr}/token"),
        userinfo_url: format!("http://{addr}/userinfo"),
    };

    let error = google
        .exchange_code(&app.state.http, "bad")
        .await
        .unwrap_err();
    assert_eq!(error.message.key, "errors.oauth_failed");
    assert!(error.to_string().contains("400"), "{error}");

    let profile = google.exchange_code(&app.state.http, "good").await.unwrap();
    assert_eq!(profile.first_name, "Gina");
    let client = rust_graphql_template::app::ClientInfo::default();
    let tokens = rust_graphql_template::auth::oauth_login(&app.state, &profile, &client)
        .await
        .unwrap();
    let me = app
        .ok(
            Some(&tokens.access_token),
            "{ me { email isActive emailVerifiedAt } }",
            Value::Null,
        )
        .await;
    assert_eq!(me["me"]["email"], "gina@gmail.test");
    assert_eq!(me["me"]["isActive"], true);

    rust_graphql_template::auth::oauth_login(&app.state, &profile, &client)
        .await
        .unwrap();
    let accounts: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(app.db())
        .await
        .unwrap();
    assert_eq!(accounts, 1, "signing in again reuses the account");
}

trait IntoResponseOk {
    fn into_response_ok(self) -> axum::response::Response;
}

impl<T: axum::response::IntoResponse> IntoResponseOk for T {
    fn into_response_ok(self) -> axum::response::Response {
        self.into_response()
    }
}

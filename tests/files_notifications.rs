mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{TestApp, code, key};
use rust_graphql_template::common::Timestamp;
use rust_graphql_template::notifications::{self, NotificationType, Notify};
use serde_json::{Value, json};
use sqlx::PgPool;

const BOUNDARY: &str = "x-test-boundary";

/// A multipart body: `(field, filename, content type, bytes)` parts plus text fields.
fn multipart(files: &[(&str, &str, &str, &[u8])], fields: &[(&str, &str)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .bytes(),
        );
    }
    for (name, filename, mime, bytes) in files {
        body.extend(
            format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n")
                .bytes(),
        );
        body.extend(*bytes);
        body.extend(b"\r\n");
    }
    body.extend(format!("--{BOUNDARY}--\r\n").bytes());
    body
}

fn upload(uri: &str, token: &str, body: Vec<u8>) -> Request<Body> {
    Request::post(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(body))
        .unwrap()
}

fn authed_get(uri: &str, token: &str) -> Request<Body> {
    Request::get(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

#[sqlx::test]
async fn uploads_downloads_lists_and_deletes_files(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;

    let body = multipart(
        &[("file", "photo.png.html", "image/png", b"\x89PNG")],
        &[("folder", "../avatars")],
    );
    let (status, _, json) = app.json(upload("/api/files/upload", &admin, body)).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let file = &json["data"];
    let uri = file["uri"].as_str().unwrap();
    assert!(
        uri.starts_with("avatars/") && uri.ends_with(".png"),
        "{uri}"
    );
    assert_eq!(file["filename"], "photo.png.html");
    assert!(file.get("id").is_none());
    assert!(app.uploads.join(uri).exists());

    let (status, headers, bytes) = app
        .send(authed_get(&format!("/api/files/download/{uri}"), &admin))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "image/png");
    assert_eq!(headers[header::CONTENT_DISPOSITION], "inline");
    assert_eq!(bytes, b"\x89PNG");

    let data = app
        .ok(
            Some(&admin),
            r#"{ getFiles(filter: { mimeType: "png" }) { total data { uniqueId uri } } }"#,
            Value::Null,
        )
        .await;
    assert_eq!(data["getFiles"]["total"], 1);

    let id = file["uniqueId"].as_str().unwrap();
    app.ok(
        Some(&admin),
        "mutation($id: String!) { deleteFile(uniqueId: $id) }",
        json!({ "id": id }),
    )
    .await;
    assert!(!app.uploads.join(uri).exists());
    let error = app
        .err(
            Some(&admin),
            "query($id: String!) { getFile(uniqueId: $id) { uri } }",
            json!({ "id": id }),
        )
        .await;
    assert_eq!(code(&error), "NOT_FOUND");
}

#[sqlx::test]
async fn refuses_unsafe_uploads_and_paths(db: PgPool) {
    let app = TestApp::new(db).await;
    let token = app.user("bob@test.dev", "USER").await;

    let body = multipart(&[("file", "x.svg", "image/svg+xml", b"<svg/>")], &[]);
    let (status, _, json) = app.json(upload("/api/files/upload", &token, body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["messageKey"], "errors.unsupported_file_type");
    assert_eq!(json["details"]["mimeType"], "image/svg+xml");

    let (status, _, json) = app
        .json(upload("/api/files/upload", &token, multipart(&[], &[])))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["errors"][0]["field"], "file");

    let big = vec![0u8; rust_graphql_template::storage::MAX_FILE_SIZE + 1];
    let body = multipart(&[("file", "big.pdf", "application/pdf", &big)], &[]);
    let (status, _, json) = app.json(upload("/api/files/upload", &token, body)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(json["messageKey"], "errors.file_too_large");

    std::fs::create_dir_all(&app.uploads).unwrap();
    std::fs::write(app.uploads.parent().unwrap().join("secret.txt"), "x").ok();
    let (status, _, _) = app
        .json(authed_get("/api/files/download/..%2Fsecret.txt", &token))
        .await;
    assert!(
        status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND,
        "{status}"
    );

    let (status, _, _) = app
        .json(
            Request::get("/api/files/download/a.png")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn uploads_several_files_at_once(db: PgPool) {
    let app = TestApp::new(db).await;
    let token = app.user("bob@test.dev", "USER").await;
    let body = multipart(
        &[
            ("files", "a.pdf", "application/pdf", b"%PDF-a"),
            ("files", "b.csv", "text/csv", b"a,b"),
        ],
        &[],
    );
    let (status, _, json) = app
        .json(upload("/api/files/upload-many", &token, body))
        .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["message"], "2 file(s) uploaded successfully");

    let uri = json["data"][1]["uri"].as_str().unwrap();
    let (_, headers, _) = app
        .send(authed_get(&format!("/api/files/download/{uri}"), &token))
        .await;
    assert!(
        headers[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("attachment;")
    );
}

#[sqlx::test]
async fn replacing_an_avatar_deletes_the_old_one_only(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let mut ids = Vec::new();
    for name in ["a.png", "b.png"] {
        let body = multipart(&[("file", name, "image/png", b"png")], &[]);
        let (_, _, json) = app.json(upload("/api/files/upload", &admin, body)).await;
        ids.push(json["data"]["uniqueId"].as_str().unwrap().to_owned());
    }
    let me: String = sqlx::query_scalar("SELECT unique_id FROM users")
        .fetch_one(app.db())
        .await
        .unwrap();
    let update = "mutation($i: UpdateUserInput!) { updateUser(updateUserInput: $i) { data { avatar { uniqueId } } } }";
    for id in [&ids[0], &ids[0], &ids[1]] {
        let data = app
            .ok(
                Some(&admin),
                update,
                json!({ "i": { "uniqueId": me, "avatarUniqueId": id } }),
            )
            .await;
        assert_eq!(data["updateUser"]["data"]["avatar"]["uniqueId"], json!(id));
    }
    let live: Vec<String> =
        sqlx::query_scalar("SELECT unique_id FROM files WHERE is_deleted = false")
            .fetch_all(app.db())
            .await
            .unwrap();
    assert_eq!(live, [ids[1].clone()]);
}

#[sqlx::test]
async fn notifications_belong_to_their_owner(db: PgPool) {
    let app = TestApp::new(db).await;
    let bob = app.user("bob@test.dev", "USER").await;
    let eve = app.user("eve@test.dev", "USER").await;
    let bob_id = app.user_id("bob@test.dev").await;
    for title in ["one", "two", "three"] {
        notifications::notify(
            &app.state,
            bob_id,
            Notify {
                kind: NotificationType::Warning,
                title_key: title.into(),
                message_key: "m".into(),
                params: Some(json!({ "n": 1 })),
                link: Some("/x".into()),
            },
        )
        .await;
    }

    let list = "query($f: NotificationFilterInput) { getMyNotifications(filter: $f) { total unreadCount data { uniqueId titleKey type params readAt } } }";
    let data = app.ok(Some(&bob), list, Value::Null).await;
    let page = &data["getMyNotifications"];
    assert_eq!(page["total"], 3);
    assert_eq!(page["unreadCount"], 3);
    assert_eq!(page["data"][0]["titleKey"], "three");
    assert_eq!(page["data"][0]["type"], "WARNING");
    assert_eq!(page["data"][0]["params"], r#"{"n": 1}"#);
    let first = page["data"][0]["uniqueId"].as_str().unwrap().to_owned();

    let mark = "mutation($id: String!) { markNotificationRead(uniqueId: $id) { message data { readAt } } }";
    let error = app.err(Some(&eve), mark, json!({ "id": first })).await;
    assert_eq!(code(&error), "NOT_FOUND");

    let data = app.ok(Some(&bob), mark, json!({ "id": first })).await;
    let read_at = data["markNotificationRead"]["data"]["readAt"].clone();
    assert!(read_at.is_string());
    let again = app.ok(Some(&bob), mark, json!({ "id": first })).await;
    assert_eq!(
        again["markNotificationRead"]["data"]["readAt"], read_at,
        "reading twice keeps the first time"
    );

    let data = app
        .ok(Some(&bob), list, json!({ "f": { "unreadOnly": true } }))
        .await;
    assert_eq!(data["getMyNotifications"]["total"], 2);

    app.ok(
        Some(&bob),
        "mutation { markAllNotificationsRead { message } }",
        Value::Null,
    )
    .await;
    let data = app.ok(Some(&bob), list, Value::Null).await;
    assert_eq!(data["getMyNotifications"]["unreadCount"], 0);
    let data = app.ok(Some(&eve), list, Value::Null).await;
    assert_eq!(data["getMyNotifications"]["total"], 0);
}

#[sqlx::test]
async fn newsletter_subscription_round_trip(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let bob = app.user("bob@test.dev", "USER").await;
    let subscribe =
        "mutation { subscribeToNewsletter { message data { isActive userUniqueId email } } }";
    let unsubscribe = "mutation { unsubscribeFromNewsletter { message data { isActive } } }";

    let error = app.err(Some(&bob), unsubscribe, Value::Null).await;
    assert_eq!(key(&error), "errors.already_unsubscribed");

    let data = app.ok(Some(&bob), subscribe, Value::Null).await;
    assert_eq!(
        data["subscribeToNewsletter"]["message"],
        "You're subscribed to our newsletter"
    );
    assert_eq!(data["subscribeToNewsletter"]["data"]["isActive"], true);
    assert_eq!(
        key(&app.err(Some(&bob), subscribe, Value::Null).await),
        "errors.already_subscribed"
    );

    let data = app.ok(Some(&bob), unsubscribe, Value::Null).await;
    assert_eq!(data["unsubscribeFromNewsletter"]["data"]["isActive"], false);
    let data = app.ok(Some(&bob), subscribe, Value::Null).await;
    assert_eq!(data["subscribeToNewsletter"]["data"]["isActive"], true);

    let kinds: Vec<_> = app
        .mail
        .jobs()
        .into_iter()
        .map(|job| serde_json::to_value(job).unwrap()["data"]["type"].clone())
        .collect();
    assert_eq!(
        kinds,
        [json!("subscribe"), json!("unsubscribe"), json!("subscribe")]
    );

    let mine = app
        .ok(
            Some(&bob),
            "{ myNewsletterSubscription { isActive } }",
            Value::Null,
        )
        .await;
    assert_eq!(mine["myNewsletterSubscription"]["isActive"], true);

    let list = app
        .ok(Some(&admin), r#"{ getNewsletterSubscribers(filter: { email: "BOB" }) { total data { email firstName } } }"#, Value::Null)
        .await;
    assert_eq!(
        list["getNewsletterSubscribers"]["data"],
        json!([{ "email": "bob@test.dev", "firstName": "Test" }])
    );
    let error = app
        .err(
            Some(&bob),
            "{ getNewsletterSubscribers { total } }",
            Value::Null,
        )
        .await;
    assert_eq!(code(&error), "FORBIDDEN");
}

#[sqlx::test]
async fn soft_deleted_files_are_purged_with_their_blobs(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let body = multipart(&[("file", "a.png", "image/png", b"png")], &[]);
    let (_, _, json) = app.json(upload("/api/files/upload", &admin, body)).await;
    let uri = json["data"]["uri"].as_str().unwrap().to_owned();
    sqlx::query("UPDATE files SET is_deleted = true, deleted_at = now() - interval '40 days'")
        .execute(app.db())
        .await
        .unwrap();
    let cutoff = Timestamp::from(chrono::Utc::now() - chrono::Duration::days(30));
    let purged = rust_graphql_template::storage::purge_soft_deleted_before(&app.state, cutoff)
        .await
        .unwrap();
    assert_eq!(purged, 1);
    assert!(!app.uploads.join(uri).exists());
}

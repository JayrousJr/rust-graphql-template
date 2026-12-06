mod common;

use axum::http::{StatusCode, header};
use common::{TestApp, code, get, key};
use rust_graphql_template::mail::MailJob;
use rust_graphql_template::{campaigns, retention, visitors};
use serde_json::{Value, json};
use sqlx::PgPool;

const CREATE_CAMPAIGN: &str = "mutation($i: CreateCampaignInput!) { createCampaign(input: $i) { message data { uniqueId status recipientCount } } }";
const SEND: &str = "mutation($id: String!) { sendCampaign(uniqueId: $id) { message data { status sentAt recipientCount } } }";

async fn subscribe(app: &TestApp, email: &str) -> String {
    let token = app.user(email, "USER").await;
    app.ok(
        Some(&token),
        "mutation { subscribeToNewsletter { data { isActive } } }",
        Value::Null,
    )
    .await;
    token
}

async fn create_campaign(app: &TestApp, admin: &str) -> String {
    let input = json!({ "i": { "subject": "Hello", "bodyHtml": "<p>Hi</p>", "bodyText": "Hi" } });
    let data = app.ok(Some(admin), CREATE_CAMPAIGN, input).await;
    assert_eq!(data["createCampaign"]["data"]["status"], "DRAFT");
    data["createCampaign"]["data"]["uniqueId"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn campaign_jobs(app: &TestApp) -> Vec<String> {
    app.mail
        .jobs()
        .into_iter()
        .filter_map(|job| match job {
            MailJob::CampaignEmail { email, .. } => Some(email),
            _ => None,
        })
        .collect()
}

#[sqlx::test]
async fn sends_a_campaign_to_every_active_subscriber(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    subscribe(&app, "a@test.dev").await;
    let quitter = subscribe(&app, "b@test.dev").await;
    app.ok(
        Some(&quitter),
        "mutation { unsubscribeFromNewsletter { message } }",
        Value::Null,
    )
    .await;
    subscribe(&app, "c@test.dev").await;

    let id = create_campaign(&app, &admin).await;
    let data = app.ok(Some(&admin), SEND, json!({ "id": id })).await;
    let sent = &data["sendCampaign"]["data"];
    assert_eq!(sent["status"], "SENT");
    assert_eq!(sent["recipientCount"], 2);
    assert!(sent["sentAt"].is_string());
    assert_eq!(campaign_jobs(&app), ["a@test.dev", "c@test.dev"]);

    let recipients = app
        .ok(
            Some(&admin),
            "query($id: String!) { getCampaignRecipients(campaignUniqueId: $id, filter: { status: QUEUED }) { total data { subscriberEmail status } } }",
            json!({ "id": id }),
        )
        .await;
    assert_eq!(recipients["getCampaignRecipients"]["total"], 2);

    let error = app.err(Some(&admin), SEND, json!({ "id": id })).await;
    assert_eq!(key(&error), "errors.campaign_invalid_status");
    assert_eq!(error["extensions"]["details"]["currentStatus"], "SENT");
    assert_eq!(
        error["message"],
        "Cannot send a campaign that is SENT; it must be DRAFT, SCHEDULED."
    );

    let creator_told: String =
        sqlx::query_scalar("SELECT title_key FROM notifications ORDER BY id DESC LIMIT 1")
            .fetch_one(app.db())
            .await
            .unwrap();
    assert_eq!(creator_told, "notifications.campaign_sent_title");
}

#[sqlx::test]
async fn only_drafts_can_be_edited_or_scheduled(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let id = create_campaign(&app, &admin).await;

    let update =
        "mutation($i: UpdateCampaignInput!) { updateCampaign(input: $i) { data { subject } } }";
    let data = app
        .ok(
            Some(&admin),
            update,
            json!({ "i": { "uniqueId": id, "subject": "New subject" } }),
        )
        .await;
    assert_eq!(data["updateCampaign"]["data"]["subject"], "New subject");
    let error = app
        .err(
            Some(&admin),
            update,
            json!({ "i": { "uniqueId": id, "subject": " " } }),
        )
        .await;
    assert_eq!(error["extensions"]["errors"][0]["field"], "subject");

    let schedule = "mutation($i: ScheduleCampaignInput!) { scheduleCampaign(input: $i) { data { status scheduledAt } } }";
    let data = app
        .ok(
            Some(&admin),
            schedule,
            json!({ "i": { "uniqueId": id, "scheduledAt": "2030-01-01T09:00:00.000Z" } }),
        )
        .await;
    assert_eq!(
        data["scheduleCampaign"]["data"],
        json!({ "status": "SCHEDULED", "scheduledAt": "2030-01-01T09:00:00.000Z" })
    );

    let error = app
        .err(
            Some(&admin),
            update,
            json!({ "i": { "uniqueId": id, "subject": "Late" } }),
        )
        .await;
    assert_eq!(
        error["extensions"]["details"]["allowedStatuses"],
        json!(["DRAFT"])
    );

    let filtered = app
        .ok(Some(&admin), r#"{ getCampaigns(filter: { status: SCHEDULED }, orderBy: { field: SUBJECT, direction: ASC }) { total } }"#, Value::Null)
        .await;
    assert_eq!(filtered["getCampaigns"]["total"], 1);

    app.ok(
        Some(&admin),
        "mutation($id: String!) { deleteCampaign(uniqueId: $id) { message } }",
        json!({ "id": id }),
    )
    .await;
    let error = app
        .err(
            Some(&admin),
            "query($id: String!) { getCampaign(uniqueId: $id) { subject } }",
            json!({ "id": id }),
        )
        .await;
    assert_eq!(code(&error), "NOT_FOUND");
}

#[sqlx::test]
async fn due_scheduled_campaigns_are_sent_once(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    subscribe(&app, "a@test.dev").await;
    let due = create_campaign(&app, &admin).await;
    let later = create_campaign(&app, &admin).await;
    for (id, minutes) in [(&due, -1), (&later, 24 * 60)] {
        sqlx::query("UPDATE campaigns SET status = 'SCHEDULED', scheduled_at = now() + make_interval(mins => $2) WHERE unique_id = $1")
            .bind(id)
            .bind(minutes)
            .execute(app.db())
            .await
            .unwrap();
    }
    let (first, second) = tokio::join!(
        campaigns::process_scheduled(&app.state),
        campaigns::process_scheduled(&app.state)
    );
    assert_eq!(first.unwrap() + second.unwrap(), 1);
    assert_eq!(campaign_jobs(&app).len(), 1);

    let statuses: Vec<(String, String)> =
        sqlx::query_as("SELECT unique_id, status::text FROM campaigns ORDER BY id")
            .fetch_all(app.db())
            .await
            .unwrap();
    assert_eq!(
        statuses,
        [(due, "SENT".into()), (later, "SCHEDULED".into())]
    );
}

#[sqlx::test]
async fn editors_need_the_campaign_permissions(db: PgPool) {
    let app = TestApp::new(db).await;
    let token = app.user("bob@test.dev", "USER").await;
    let input = json!({ "i": { "subject": "x", "bodyHtml": "x", "bodyText": "x" } });
    let error = app.err(Some(&token), CREATE_CAMPAIGN, input).await;
    assert_eq!(
        error["extensions"]["details"]["requiredPermission"],
        "campaigns.manage"
    );
}

const CREATE_POST: &str = "mutation($i: CreatePostInput!) { createPost(input: $i) { data { uniqueId slug status publishedAt bodyHtml translationKey locale coverImage } } }";

#[sqlx::test]
async fn publishes_posts_with_unique_slugs_and_clean_html(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let input = json!({ "i": { "title": "Café Opening!", "bodyHtml": "<p>Hi</p><script>x()</script>", "status": "PUBLISHED" } });
    let first =
        app.ok(Some(&admin), CREATE_POST, input.clone()).await["createPost"]["data"].clone();
    assert_eq!(first["slug"], "cafe-opening");
    assert_eq!(first["bodyHtml"], "<p>Hi</p>");
    assert!(first["publishedAt"].is_string());
    assert_eq!(first["locale"], "en");

    let second = app.ok(Some(&admin), CREATE_POST, input).await["createPost"]["data"].clone();
    assert_eq!(second["slug"], "cafe-opening-2");

    let sw = json!({ "i": { "title": "Café Opening!", "bodyHtml": "x", "locale": "sw", "translationKey": first["translationKey"] } });
    let draft = app.ok(Some(&admin), CREATE_POST, sw).await["createPost"]["data"].clone();
    assert_eq!(draft["slug"], "cafe-opening", "slugs are unique per locale");
    assert!(draft["publishedAt"].is_null());

    let error = app
        .err(
            Some(&admin),
            CREATE_POST,
            json!({ "i": { "title": "!!!", "bodyHtml": "x" } }),
        )
        .await;
    assert_eq!(key(&error), "errors.invalid_slug");
    let error = app
        .err(
            Some(&admin),
            CREATE_POST,
            json!({ "i": { "title": "T", "bodyHtml": "x", "metaTitle": "x".repeat(71) } }),
        )
        .await;
    assert_eq!(error["extensions"]["errors"][0]["field"], "metaTitle");

    let published = app
        .ok(
            None,
            r#"{ getPublishedPosts { total data { slug } } }"#,
            Value::Null,
        )
        .await;
    assert_eq!(published["getPublishedPosts"]["total"], 2);

    let by_slug = app
        .ok(
            None,
            r#"{ getPostBySlug(slug: "cafe-opening") { title } }"#,
            Value::Null,
        )
        .await;
    assert_eq!(by_slug["getPostBySlug"]["title"], "Café Opening!");
    let error = app
        .err(
            None,
            r#"{ getPostBySlug(slug: "cafe-opening", locale: "sw") { title } }"#,
            Value::Null,
        )
        .await;
    assert_eq!(code(&error), "NOT_FOUND", "drafts are not public");
    assert_eq!(error["extensions"]["details"]["locale"], "sw");
}

#[sqlx::test]
async fn renaming_a_slug_leaves_a_redirect_without_chains(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let post = app
        .ok(
            Some(&admin),
            CREATE_POST,
            json!({ "i": { "title": "First", "bodyHtml": "x", "status": "PUBLISHED" } }),
        )
        .await["createPost"]["data"]["uniqueId"]
        .clone();
    let update = "mutation($i: UpdatePostInput!) { updatePost(input: $i) { data { slug } } }";
    for slug in ["second", "third"] {
        let data = app
            .ok(
                Some(&admin),
                update,
                json!({ "i": { "uniqueId": post, "slug": slug } }),
            )
            .await;
        assert_eq!(data["updatePost"]["data"]["slug"], slug);
    }
    let resolve = "query($p: String!) { resolveRedirect(path: $p) { toPath statusCode } }";
    for old in ["/blog/first", "/blog/second"] {
        let data = app.ok(None, resolve, json!({ "p": old })).await;
        assert_eq!(
            data["resolveRedirect"],
            json!({ "toPath": "/blog/third", "statusCode": 301 })
        );
    }
    let data = app.ok(None, resolve, json!({ "p": "/blog/third" })).await;
    assert!(data["resolveRedirect"].is_null());

    app.ok(
        Some(&admin),
        update,
        json!({ "i": { "uniqueId": post, "slug": "first" } }),
    )
    .await;
    let data = app.ok(None, resolve, json!({ "p": "/blog/first" })).await;
    assert!(
        data["resolveRedirect"].is_null(),
        "the live URL is not redirected away"
    );

    let hits: i32 =
        sqlx::query_scalar("SELECT hit_count FROM redirects WHERE from_path = '/blog/second'")
            .fetch_one(app.db())
            .await
            .unwrap();
    assert_eq!(hits, 1);
}

#[sqlx::test]
async fn deleted_posts_and_redirects_disappear(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let id = app
        .ok(
            Some(&admin),
            CREATE_POST,
            json!({ "i": { "title": "Gone", "bodyHtml": "x", "status": "PUBLISHED" } }),
        )
        .await["createPost"]["data"]["uniqueId"]
        .clone();
    app.ok(
        Some(&admin),
        "mutation($id: String!) { deletePost(uniqueId: $id) { message } }",
        json!({ "id": id }),
    )
    .await;
    let error = app
        .err(
            None,
            r#"{ getPostBySlug(slug: "gone") { title } }"#,
            Value::Null,
        )
        .await;
    assert_eq!(code(&error), "NOT_FOUND");

    let create = "mutation($i: CreateRedirectInput!) { createRedirect(input: $i) { data { uniqueId statusCode } } }";
    let redirect = app
        .ok(
            Some(&admin),
            create,
            json!({ "i": { "fromPath": "/old", "toPath": "/new" } }),
        )
        .await["createRedirect"]["data"]
        .clone();
    assert_eq!(redirect["statusCode"], 301);
    app.ok(
        Some(&admin),
        "mutation($id: String!) { deleteRedirect(uniqueId: $id) { message } }",
        json!({ "id": redirect["uniqueId"] }),
    )
    .await;
    let data = app
        .ok(
            None,
            r#"{ resolveRedirect(path: "/old") { toPath } }"#,
            Value::Null,
        )
        .await;
    assert!(data["resolveRedirect"].is_null());

    let error = app
        .err(
            Some(&admin),
            create,
            json!({ "i": { "fromPath": "old", "toPath": "/new", "statusCode": 200 } }),
        )
        .await;
    let fields: Vec<_> = error["extensions"]["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["field"].clone())
        .collect();
    assert_eq!(fields, [json!("fromPath"), json!("statusCode")]);
    assert_eq!(
        error["extensions"]["errors"][1]["messages"][0],
        "statusCode must be one of: 301, 302, 307, 308."
    );
}

#[sqlx::test]
async fn serves_sitemap_and_robots(db: PgPool) {
    let app = TestApp::with(db, &[("FRONTEND_URL", "https://site.test")]).await;
    let admin = app.admin().await;
    for (title, no_index) in [("Visible", false), ("Hidden", true)] {
        let input = json!({ "i": { "title": title, "bodyHtml": "x", "status": "PUBLISHED", "noIndex": no_index } });
        app.ok(Some(&admin), CREATE_POST, input).await;
    }
    let (status, headers, body) = app.send(get("/api/sitemap.xml")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/xml");
    let xml = String::from_utf8(body).unwrap();
    assert!(xml.contains("<loc>https://site.test/blog/visible</loc>"));
    assert!(!xml.contains("hidden"));

    let (_, headers, body) = app.send(get("/api/robots.txt")).await;
    assert_eq!(headers[header::CACHE_CONTROL], "public, max-age=86400");
    assert!(
        String::from_utf8(body)
            .unwrap()
            .ends_with("Sitemap: https://site.test/sitemap.xml\n")
    );
}

#[sqlx::test]
async fn tracks_page_views_and_rolls_them_up(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    let bob = app.user("bob@test.dev", "USER").await;
    let track = "mutation($i: TrackPageViewInput!) { trackPageView(input: $i) { path sessionId userUniqueId } }";
    for (token, path, session) in [
        (None, "/a", "s1"),
        (None, "/a", "s1"),
        (Some(bob.as_str()), "/a", "s2"),
        (None, "/b", "s1"),
    ] {
        let data = app
            .ok(
                token,
                track,
                json!({ "i": { "path": path, "sessionId": session } }),
            )
            .await;
        assert_eq!(
            data["trackPageView"]["userUniqueId"].is_string(),
            token.is_some()
        );
    }
    let error = app
        .err(
            None,
            track,
            json!({ "i": { "path": "", "sessionId": "s" } }),
        )
        .await;
    assert_eq!(error["extensions"]["errors"][0]["field"], "path");

    let views = app
        .ok(
            Some(&admin),
            r#"{ getPageViews(filter: { path: "/a" }) { total data { userUniqueId } } }"#,
            Value::Null,
        )
        .await;
    assert_eq!(views["getPageViews"]["total"], 3);

    let today = chrono::Utc::now().date_naive();
    assert_eq!(visitors::aggregate_day(app.db(), today).await.unwrap(), 2);
    assert_eq!(
        visitors::aggregate_day(app.db(), today).await.unwrap(),
        2,
        "re-running overwrites"
    );
    let stats = app
        .ok(
            Some(&admin),
            "{ getVisitorStats { total data { path viewCount uniqueVisitorCount date } } }",
            Value::Null,
        )
        .await;
    let rows = stats["getVisitorStats"]["data"].as_array().unwrap();
    let a = rows.iter().find(|r| r["path"] == "/a").unwrap();
    assert_eq!(
        (a["viewCount"].clone(), a["uniqueVisitorCount"].clone()),
        (json!(3), json!(2))
    );
    assert!(a["date"].as_str().unwrap().ends_with("T00:00:00.000Z"));
}

#[sqlx::test]
async fn retention_purges_only_what_is_past_its_window(db: PgPool) {
    let app = TestApp::new(db).await;
    let admin = app.admin().await;
    app.user("old@test.dev", "USER").await;
    app.user("recent@test.dev", "USER").await;
    app.ok(
        Some(&admin),
        "mutation { trackPageView(input: { path: \"/\", sessionId: \"s\" }) { path } }",
        Value::Null,
    )
    .await;

    sqlx::query("UPDATE users SET is_deleted = true, deleted_at = now() - interval '31 days' WHERE email = 'old@test.dev'")
        .execute(app.db())
        .await
        .unwrap();
    sqlx::query("UPDATE users SET is_deleted = true, deleted_at = now() - interval '1 day' WHERE email = 'recent@test.dev'")
        .execute(app.db())
        .await
        .unwrap();
    sqlx::query("UPDATE page_views SET created_at = now() - interval '91 days'")
        .execute(app.db())
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET expires_at = now() - interval '1 second'")
        .execute(app.db())
        .await
        .unwrap();

    retention::run_daily(&app.state).await.unwrap();

    let users: Vec<String> = sqlx::query_scalar("SELECT email FROM users ORDER BY email")
        .fetch_all(app.db())
        .await
        .unwrap();
    assert_eq!(users, ["admin@test.dev", "recent@test.dev"]);
    let views: i64 = sqlx::query_scalar("SELECT count(*) FROM page_views")
        .fetch_one(app.db())
        .await
        .unwrap();
    assert_eq!(views, 0);
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions")
        .fetch_one(app.db())
        .await
        .unwrap();
    assert_eq!(sessions, 0);
}

#[sqlx::test]
async fn retention_can_be_switched_off(db: PgPool) {
    let app = TestApp::with(
        db,
        &[
            ("RETENTION_SOFT_DELETED_DAYS", "0"),
            ("RETENTION_PAGE_VIEWS_DAYS", "0"),
        ],
    )
    .await;
    app.user("old@test.dev", "USER").await;
    sqlx::query("UPDATE users SET is_deleted = true, deleted_at = now() - interval '999 days'")
        .execute(app.db())
        .await
        .unwrap();
    retention::run_daily(&app.state).await.unwrap();
    let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(app.db())
        .await
        .unwrap();
    assert_eq!(users, 1);
}

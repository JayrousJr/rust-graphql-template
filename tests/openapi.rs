mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::TestApp;
use serde_json::Value;
use sqlx::PgPool;

#[sqlx::test]
async fn serves_swagger_outside_production_only(db: PgPool) {
    let dev = TestApp::new(db.clone()).await;
    let (status, _, body) = dev.send(common::get("/api/docs/")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8(body).unwrap().contains("swagger-ui"));

    let prod = TestApp::with(db.clone(), &[("NODE_ENV", "production")]).await;
    assert_eq!(
        prod.send(common::get("/api/docs/")).await.0,
        StatusCode::NOT_FOUND
    );

    let forced = TestApp::with(
        db,
        &[("NODE_ENV", "production"), ("SWAGGER_ENABLED", "true")],
    )
    .await;
    assert_eq!(
        forced.send(common::get("/api/docs/")).await.0,
        StatusCode::OK
    );
}

/// A typo in a documented path would send Swagger users to the 404 fallback.
#[sqlx::test]
async fn every_documented_route_exists(db: PgPool) {
    let app = TestApp::new(db).await;
    let (status, _, body) = app.send(common::get("/api/docs/openapi.json")).await;
    assert_eq!(status, StatusCode::OK);
    let doc: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(doc["servers"][0]["url"], "/api");

    let paths = doc["paths"].as_object().unwrap();
    assert!(paths.len() >= 20, "only {} paths documented", paths.len());
    for (path, operations) in paths {
        let uri = format!(
            "/api{}",
            path.replace("{uniqueId}", "x").replace("{path}", "x")
        );
        for method in operations.as_object().unwrap().keys() {
            let method = Method::from_bytes(method.to_uppercase().as_bytes()).unwrap();
            let request = Request::builder()
                .method(method.clone())
                .uri(&uri)
                .body(Body::empty())
                .unwrap();
            let (_, _, body) = app.send(request).await;
            let text = String::from_utf8_lossy(&body);
            assert!(
                !text.contains("Cannot "),
                "{method} {uri} is documented but not routed"
            );
        }
    }
}

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::app::AppState;

/// Checks the database. The body has the @nestjs/terminus shape, so uptime
/// checks written for it keep working.
#[utoipa::path(get, path = "/health", tag = "app",
    responses(
        (status = 200, body = Object, example = json!({ "status": "ok", "info": { "database": { "status": "up" } }, "error": {}, "details": { "database": { "status": "up" } } })),
        (status = 503, description = "The database is down", body = Object,
            example = json!({ "status": "error", "info": {}, "error": { "database": { "status": "down" } }, "details": { "database": { "status": "down" } } })),
    ))]
pub async fn check(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    let database = match sqlx::query("SELECT 1").execute(&state.db).await {
        Ok(_) => json!({ "database": { "status": "up" } }),
        Err(err) => {
            tracing::error!(error = %err, "database health check failed");
            json!({ "database": { "status": "down" } })
        }
    };

    if database["database"]["status"] == "up" {
        let body = json!({ "status": "ok", "info": database, "error": {}, "details": database });
        (StatusCode::OK, Json(body))
    } else {
        let body = json!({ "status": "error", "info": {}, "error": database, "details": database });
        (StatusCode::SERVICE_UNAVAILABLE, Json(body))
    }
}

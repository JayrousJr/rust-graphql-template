use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::app::AppState;

/// Same body as @nestjs/terminus, so existing uptime checks keep working.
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

use async_graphql::SimpleObject;
use sqlx::{FromRow, PgPool};

use crate::common::{Timestamp, new_unique_id, soft_delete};
use crate::error::AppResult;

/// One issued refresh token. Its uniqueId is the `sid` claim of the tokens.
#[derive(
    SimpleObject, FromRow, Debug, Clone, PartialEq, Eq, serde::Serialize, utoipa::ToSchema,
)]
#[graphql(name = "SessionEntity")]
#[serde(rename_all = "camelCase")]
pub struct SessionEntity {
    pub unique_id: String,
    pub user_agent: Option<String>,
    pub ip_address: Option<String>,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
}

#[derive(FromRow, Debug, Clone)]
pub struct SessionRow {
    pub id: i32,
    pub unique_id: String,
    pub user_id: i32,
}

pub async fn create(
    db: &PgPool,
    user_id: i32,
    expires_at: Timestamp,
    user_agent: Option<&str>,
    ip_address: Option<&str>,
) -> AppResult<String> {
    let unique_id = new_unique_id();
    sqlx::query(
        "INSERT INTO sessions (unique_id, user_id, user_agent, ip_address, expires_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(&unique_id)
    .bind(user_id)
    .bind(user_agent)
    .bind(ip_address)
    .bind(expires_at)
    .bind(Timestamp::now())
    .execute(db)
    .await?;
    Ok(unique_id)
}

pub async fn find_active(db: &PgPool, unique_id: &str) -> AppResult<Option<SessionRow>> {
    Ok(sqlx::query_as::<_, SessionRow>(
        "SELECT id, unique_id, user_id FROM sessions \
         WHERE unique_id = $1 AND is_deleted = false AND is_active = true AND expires_at > $2",
    )
    .bind(unique_id)
    .bind(Timestamp::now())
    .fetch_optional(db)
    .await?)
}

pub async fn list_active_for_user(db: &PgPool, user_id: i32) -> AppResult<Vec<SessionEntity>> {
    Ok(sqlx::query_as::<_, SessionEntity>(
        "SELECT unique_id, user_agent, ip_address, created_at, expires_at FROM sessions \
         WHERE user_id = $1 AND is_deleted = false AND expires_at > $2 \
         ORDER BY created_at DESC, id DESC",
    )
    .bind(user_id)
    .bind(Timestamp::now())
    .fetch_all(db)
    .await?)
}

/// Revokes one of the user's live sessions. False when there is none.
pub async fn revoke_for_user(db: &PgPool, user_id: i32, unique_id: &str) -> AppResult<bool> {
    let done = sqlx::query(
        "UPDATE sessions SET is_deleted = true, deleted_at = $1, updated_at = $1 \
         WHERE unique_id = $2 AND user_id = $3 AND is_deleted = false AND expires_at > $1",
    )
    .bind(Timestamp::now())
    .bind(unique_id)
    .bind(user_id)
    .execute(db)
    .await?;
    Ok(done.rows_affected() == 1)
}

pub async fn revoke(db: &PgPool, unique_id: &str) -> AppResult<bool> {
    soft_delete(db, "sessions", unique_id, None).await
}

pub async fn revoke_all_for_user(db: &PgPool, user_id: i32) -> AppResult<u64> {
    let done = sqlx::query(
        "UPDATE sessions SET is_deleted = true, deleted_at = $1, updated_at = $1 \
         WHERE user_id = $2 AND is_deleted = false",
    )
    .bind(Timestamp::now())
    .bind(user_id)
    .execute(db)
    .await?;
    Ok(done.rows_affected())
}

pub async fn purge_expired(db: &PgPool) -> AppResult<u64> {
    let done = sqlx::query("DELETE FROM sessions WHERE expires_at < $1")
        .bind(Timestamp::now())
        .execute(db)
        .await?;
    Ok(done.rows_affected())
}

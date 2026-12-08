use std::time::Duration;

use crate::app::AppState;
use crate::common::Timestamp;
use crate::error::AppResult;
use sqlx::AssertSqlSafe;

/// Tables whose soft-deleted rows are purged, children before parents so a
/// row is never blocked by one that is about to go anyway. Files are purged
/// separately because their blobs must go too.
const SOFT_DELETED_TABLES: &[&str] = &[
    "campaign_recipients",
    "campaigns",
    "newsletter_subscribers",
    "notifications",
    "sessions",
    "redirects",
    "posts",
    "users",
    "permissions",
];

fn days_ago(days: u32) -> Timestamp {
    Timestamp::from(chrono::Utc::now() - Duration::from_secs(u64::from(days) * 24 * 60 * 60))
}

/// The daily retention run: expired sessions, soft-deleted rows past their
/// window, and raw page views already rolled up into `visitor_stats`. Every
/// purge is idempotent, so overlapping runs on several replicas are harmless.
pub async fn run_daily(state: &AppState) -> AppResult<()> {
    purge_expired_sessions(state).await?;
    purge_soft_deleted(state).await?;
    prune_page_views(state).await?;
    Ok(())
}

pub async fn purge_expired_sessions(state: &AppState) -> AppResult<u64> {
    let count = crate::auth::sessions::purge_expired(&state.db).await?;
    if count > 0 {
        tracing::info!("Purged {count} expired session(s)");
    }
    Ok(count)
}

/// Hard-deletes rows soft-deleted more than RETENTION_SOFT_DELETED_DAYS ago.
/// A role still assigned to users is kept: users reference it.
pub async fn purge_soft_deleted(state: &AppState) -> AppResult<Vec<(&'static str, u64)>> {
    let days = state.config.retention.soft_deleted_days;
    if days == 0 {
        return Ok(Vec::new());
    }
    let cutoff = days_ago(days);
    let db = &state.db;
    let mut purged = Vec::new();

    for table in SOFT_DELETED_TABLES {
        let done = sqlx::query(AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE is_deleted = true AND deleted_at < $1"
        )))
        .bind(cutoff)
        .execute(db)
        .await?;
        purged.push((*table, done.rows_affected()));
    }
    let roles = sqlx::query(
        "DELETE FROM roles r WHERE r.is_deleted = true AND r.deleted_at < $1 \
         AND NOT EXISTS (SELECT 1 FROM users u WHERE u.role_id = r.id)",
    )
    .bind(cutoff)
    .execute(db)
    .await?;
    purged.push(("roles", roles.rows_affected()));
    purged.push((
        "files",
        crate::storage::purge_soft_deleted_before(state, cutoff).await?,
    ));

    let summary = purged
        .iter()
        .filter(|(_, count)| *count > 0)
        .map(|(table, count)| format!("{table}: {count}"))
        .collect::<Vec<_>>()
        .join(", ");
    if !summary.is_empty() {
        tracing::info!("Purged soft-deleted rows past {days}d — {summary}");
    }
    Ok(purged)
}

pub async fn prune_page_views(state: &AppState) -> AppResult<u64> {
    let days = state.config.retention.page_view_days;
    if days == 0 {
        return Ok(0);
    }
    let count = sqlx::query("DELETE FROM page_views WHERE created_at < $1")
        .bind(days_ago(days))
        .execute(&state.db)
        .await?
        .rows_affected();
    if count > 0 {
        tracing::info!("Pruned {count} raw page view(s) older than {days}d");
    }
    Ok(count)
}

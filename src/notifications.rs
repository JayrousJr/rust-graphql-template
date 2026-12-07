use async_graphql::{Context, Enum, InputObject, Object, SimpleObject};
use serde::Serialize;
use sqlx::AssertSqlSafe;
use sqlx::{FromRow, Postgres, QueryBuilder};

use crate::app::AppState;
use crate::common::{Filter, Page, PaginationInput, Timestamp, clamp_i32, new_unique_id};
use crate::error::{AppError, AppResult};
use crate::graphql::CtxExt;
use crate::rate_limit::Tier;
use crate::{message_response, mutation_response};

/// Stored as the Postgres enum `"NotificationType"`; read and written as text.
#[derive(Enum, sqlx::Type, Serialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[sqlx(type_name = "TEXT", rename_all = "SCREAMING_SNAKE_CASE")]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum NotificationType {
    #[default]
    Info,
    Success,
    Warning,
    Error,
}

#[derive(SimpleObject, FromRow, Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NotificationEntity {
    #[graphql(skip)]
    #[serde(skip)]
    pub id: i32,
    #[graphql(skip)]
    #[serde(skip)]
    pub user_id: i32,
    pub unique_id: String,
    #[graphql(name = "type")]
    #[serde(rename = "type")]
    pub kind: NotificationType,
    /// Frontend i18n key for the notification title
    pub title_key: String,
    /// Frontend i18n key for the notification body
    pub message_key: String,
    /// JSON-encoded interpolation values for the i18n keys
    pub params: Option<String>,
    /// In-app route to navigate to when clicked
    pub link: Option<String>,
    pub read_at: Option<Timestamp>,
    pub is_active: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

const COLUMNS: &str = "n.id, n.user_id, n.unique_id, n.type::text AS kind, n.title_key, n.message_key, \
     n.params::text AS params, n.link, n.read_at, n.is_active, n.created_at, n.updated_at";

/// What to tell a user. The keys are frontend i18n keys, so the UI renders
/// them in whatever language the user has chosen by then.
#[derive(Debug, Clone, Default)]
pub struct Notify {
    pub kind: NotificationType,
    pub title_key: String,
    pub message_key: String,
    pub params: Option<serde_json::Value>,
    pub link: Option<String>,
}

/// Stores the notification and pushes it to the user's open sockets. Never
/// fails the caller: a broken notification must not undo the operation
/// that produced it.
pub async fn notify(state: &AppState, user_id: i32, input: Notify) {
    if let Err(err) = try_notify(state, user_id, input).await {
        tracing::error!(error = %err, "Failed to notify user {user_id}");
    }
}

async fn try_notify(state: &AppState, user_id: i32, input: Notify) -> AppResult<()> {
    let now = Timestamp::now();
    let row = sqlx::query_as::<_, NotificationEntity>(AssertSqlSafe(format!(
        "INSERT INTO notifications AS n (unique_id, user_id, type, title_key, message_key, params, link, updated_at) \
         VALUES ($1, $2, $3::\"NotificationType\", $4, $5, $6::jsonb, $7, $8) RETURNING {COLUMNS}"
    )))
    .bind(new_unique_id())
    .bind(user_id)
    .bind(input.kind)
    .bind(&input.title_key)
    .bind(&input.message_key)
    .bind(input.params.map(|p| p.to_string()))
    .bind(&input.link)
    .bind(now)
    .fetch_one(&state.db)
    .await?;

    let owner: String = sqlx::query_scalar("SELECT unique_id FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(&state.db)
        .await?;
    state
        .events
        .emit_to_user(&owner, "notification", &row)
        .await;
    Ok(())
}

#[derive(InputObject, Debug, Clone, Copy, Default)]
pub struct NotificationFilterInput {
    pub unread_only: Option<bool>,
}

#[derive(SimpleObject)]
pub struct NotificationListResponse {
    pub data: Vec<NotificationEntity>,
    pub total: i32,
    pub page: i32,
    pub limit: i32,
    pub total_pages: i32,
    pub has_next_page: bool,
    pub has_prev_page: bool,
    /// Total unread notifications for the current user
    pub unread_count: i32,
}

mutation_response!(NotificationMutationResponse, NotificationEntity);
message_response!(MarkAllNotificationsReadResponse);

fn push_where(qb: &mut QueryBuilder<Postgres>, user_id: i32, unread_only: bool) {
    let mut f = Filter::audited(qb, "n");
    f.eq("user_id", Some(user_id));
    if unread_only {
        f.raw("n.read_at IS NULL");
    }
}

#[derive(Default)]
pub struct NotificationsQuery;

#[Object]
impl NotificationsQuery {
    async fn get_my_notifications(
        &self,
        ctx: &Context<'_>,
        pagination: Option<PaginationInput>,
        filter: Option<NotificationFilterInput>,
    ) -> AppResult<NotificationListResponse> {
        ctx.rate_limit(Tier::List, "getMyNotifications", None)
            .await?;
        let user = ctx.user()?;
        let page = Page::from_input(pagination)?;
        let unread_only = filter.and_then(|f| f.unread_only).unwrap_or(false);
        let db = &ctx.state().db;

        let mut select = QueryBuilder::new(format!("SELECT {COLUMNS} FROM notifications n"));
        push_where(&mut select, user.id, unread_only);
        select.push(" ORDER BY n.created_at DESC, n.id DESC");
        page.push_limit(&mut select);

        let mut count = QueryBuilder::new("SELECT count(*) FROM notifications n");
        push_where(&mut count, user.id, unread_only);
        let mut unread = QueryBuilder::new("SELECT count(*) FROM notifications n");
        push_where(&mut unread, user.id, true);

        let (rows, total, unread_count) = tokio::try_join!(
            select.build_query_as::<NotificationEntity>().fetch_all(db),
            count.build_query_scalar::<i64>().fetch_one(db),
            unread.build_query_scalar::<i64>().fetch_one(db),
        )?;
        let paged = page.wrap(rows, total);
        let total_pages = paged.total_pages();
        Ok(NotificationListResponse {
            total: clamp_i32(paged.total),
            page: clamp_i32(page.page),
            limit: clamp_i32(page.limit),
            total_pages: clamp_i32(total_pages),
            has_next_page: page.page < total_pages,
            has_prev_page: page.page > 1,
            unread_count: clamp_i32(unread_count),
            data: paged.data,
        })
    }
}

#[derive(Default)]
pub struct NotificationsMutation;

#[Object]
impl NotificationsMutation {
    /// Only the owner may mark a notification; someone else's uniqueId looks
    /// exactly like a missing one.
    async fn mark_notification_read(
        &self,
        ctx: &Context<'_>,
        unique_id: String,
    ) -> AppResult<NotificationMutationResponse> {
        let user = ctx.user()?;
        let data = sqlx::query_as::<_, NotificationEntity>(AssertSqlSafe(format!(
            "UPDATE notifications AS n SET read_at = COALESCE(n.read_at, $1), \
             updated_at = CASE WHEN n.read_at IS NULL THEN $1 ELSE n.updated_at END \
             WHERE n.unique_id = $2 AND n.user_id = $3 AND n.is_deleted = false RETURNING {COLUMNS}"
        )))
        .bind(Timestamp::now())
        .bind(&unique_id)
        .bind(user.id)
        .fetch_optional(&ctx.state().db)
        .await?
        .ok_or_else(|| AppError::not_found("Notification", &unique_id))?;
        Ok(NotificationMutationResponse {
            message: ctx.t("success.NOTIFICATION_READ"),
            data,
        })
    }

    async fn mark_all_notifications_read(
        &self,
        ctx: &Context<'_>,
    ) -> AppResult<MarkAllNotificationsReadResponse> {
        let user = ctx.user()?;
        sqlx::query(
            "UPDATE notifications SET read_at = $1, updated_at = $1 \
             WHERE user_id = $2 AND read_at IS NULL AND is_deleted = false",
        )
        .bind(Timestamp::now())
        .bind(user.id)
        .execute(&ctx.state().db)
        .await?;
        Ok(MarkAllNotificationsReadResponse {
            message: ctx.t("success.NOTIFICATION_READ_ALL"),
        })
    }
}

use async_graphql::{Context, Enum, InputObject, Object, SimpleObject};
use serde_json::json;
use sqlx::AssertSqlSafe;
use sqlx::{FromRow, PgPool, Postgres, QueryBuilder};

use crate::app::AppState;
use crate::common::{
    BaseFilter, DateRangeInput, Filter, OrderDirection, Page, Paginated, PaginationInput,
    Timestamp, Update, new_unique_id, soft_delete,
};
use crate::error::{AppError, AppResult, Validation};
use crate::graphql::CtxExt;
use crate::mail::MailJob;
use crate::notifications::{self, NotificationType, Notify};
use crate::permissions::keys;
use crate::rate_limit::Tier;
use crate::{list_response, message_response, mutation_response};

#[derive(Enum, sqlx::Type, Debug, Clone, Copy, PartialEq, Eq)]
#[sqlx(type_name = "TEXT", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CampaignStatus {
    Draft,
    Scheduled,
    Sending,
    Sent,
    Failed,
}

impl CampaignStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "DRAFT",
            Self::Scheduled => "SCHEDULED",
            Self::Sending => "SENDING",
            Self::Sent => "SENT",
            Self::Failed => "FAILED",
        }
    }
}

#[derive(Enum, sqlx::Type, Debug, Clone, Copy, PartialEq, Eq)]
#[sqlx(type_name = "TEXT", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CampaignRecipientStatus {
    Pending,
    Queued,
    Sent,
    Failed,
}

#[derive(SimpleObject, FromRow, Debug, Clone, PartialEq, Eq)]
pub struct CampaignEntity {
    #[graphql(skip)]
    pub id: i32,
    #[graphql(skip)]
    pub created_by_id: Option<i32>,
    pub unique_id: String,
    pub subject: String,
    pub body_html: String,
    pub body_text: String,
    pub status: CampaignStatus,
    pub scheduled_at: Option<Timestamp>,
    pub sent_at: Option<Timestamp>,
    pub recipient_count: i32,
    pub is_active: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

const COLUMNS: &str = "c.id, c.created_by_id, c.unique_id, c.subject, c.body_html, c.body_text, \
     c.status::text AS status, c.scheduled_at, c.sent_at, c.recipient_count, c.is_active, c.created_at, c.updated_at";

#[derive(SimpleObject, FromRow, Debug, Clone, PartialEq, Eq)]
pub struct CampaignRecipientEntity {
    pub unique_id: String,
    pub status: CampaignRecipientStatus,
    pub sent_at: Option<Timestamp>,
    pub error: Option<String>,
    /// Recipient email (via subscriber)
    pub subscriber_email: String,
    /// Recipient first name
    pub subscriber_first_name: String,
    /// Recipient last name
    pub subscriber_last_name: String,
    pub is_active: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

const RECIPIENT_COLUMNS: &str = "r.unique_id, r.status::text AS status, r.sent_at, r.error, \
     u.email AS subscriber_email, u.first_name AS subscriber_first_name, u.last_name AS subscriber_last_name, \
     r.is_active, r.created_at, r.updated_at";
const RECIPIENT_FROM: &str = "campaign_recipients r \
     JOIN newsletter_subscribers s ON s.id = r.subscriber_id JOIN users u ON u.id = s.user_id";

list_response!(CampaignListResponse, CampaignEntity);
list_response!(CampaignRecipientListResponse, CampaignRecipientEntity);
mutation_response!(CampaignMutationResponse, CampaignEntity);
message_response!(DeleteCampaignResponse);

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CampaignOrderField {
    Subject,
    Status,
    ScheduledAt,
    #[default]
    CreatedAt,
}

impl CampaignOrderField {
    fn column(self) -> &'static str {
        match self {
            Self::Subject => "subject",
            Self::Status => "status",
            Self::ScheduledAt => "scheduled_at",
            Self::CreatedAt => "created_at",
        }
    }
}

#[derive(InputObject, Debug, Clone, Copy, Default)]
pub struct CampaignOrderInput {
    #[graphql(default)]
    pub field: CampaignOrderField,
    #[graphql(default)]
    pub direction: OrderDirection,
}

#[derive(InputObject, Debug, Clone, Default)]
pub struct CampaignFilterInput {
    pub unique_id: Option<String>,
    pub is_active: Option<bool>,
    pub is_deleted: Option<bool>,
    pub created_at: Option<DateRangeInput>,
    pub updated_at: Option<DateRangeInput>,
    pub subject: Option<String>,
    pub status: Option<CampaignStatus>,
}

#[derive(InputObject, Debug, Clone, Copy, Default)]
pub struct CampaignRecipientFilterInput {
    pub status: Option<CampaignRecipientStatus>,
}

#[derive(InputObject, Debug, Clone)]
pub struct CreateCampaignInput {
    pub subject: String,
    pub body_html: String,
    pub body_text: String,
}

#[derive(InputObject, Debug, Clone)]
pub struct UpdateCampaignInput {
    pub unique_id: String,
    pub subject: Option<String>,
    pub body_html: Option<String>,
    pub body_text: Option<String>,
}

#[derive(InputObject, Debug, Clone)]
pub struct ScheduleCampaignInput {
    pub unique_id: String,
    pub scheduled_at: Timestamp,
}

pub async fn find(db: &PgPool, unique_id: &str) -> AppResult<CampaignEntity> {
    sqlx::query_as::<_, CampaignEntity>(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM campaigns c WHERE c.unique_id = $1 AND c.is_deleted = false"
    )))
    .bind(unique_id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| AppError::not_found("Campaign", unique_id))
}

/// The campaign is in a state that does not allow `action`.
fn wrong_status(action: &str, campaign: &CampaignEntity, allowed: &[CampaignStatus]) -> AppError {
    let allowed: Vec<_> = allowed.iter().map(|s| s.as_str()).collect();
    AppError::bad_input("errors.campaign_invalid_status")
        .arg("action", action)
        .arg("status", campaign.status.as_str())
        .arg("allowed", allowed.join(", "))
        .details(json!({
            "uniqueId": campaign.unique_id,
            "currentStatus": campaign.status.as_str(),
            "allowedStatuses": allowed,
        }))
}

fn validate_content(
    subject: Option<&str>,
    body_html: Option<&str>,
    body_text: Option<&str>,
) -> AppResult<()> {
    let mut v = Validation::new();
    for (field, value) in [
        ("subject", subject),
        ("bodyHtml", body_html),
        ("bodyText", body_text),
    ] {
        if let Some(value) = value {
            v.check(field, !value.trim().is_empty(), "isNotEmpty");
        }
    }
    v.finish()
}

fn push_where(qb: &mut QueryBuilder<Postgres>, filter: &CampaignFilterInput) {
    Filter::audited(qb, "c")
        .base(&BaseFilter {
            unique_id: filter.unique_id.as_deref(),
            is_active: filter.is_active,
            is_deleted: filter.is_deleted,
            created_at: filter.created_at,
            updated_at: filter.updated_at,
        })
        .contains("subject", filter.subject.as_deref())
        .eq("status::text", filter.status.map(|s| s.as_str()));
}

pub async fn list(
    db: &PgPool,
    filter: &CampaignFilterInput,
    order: CampaignOrderInput,
    page: Page,
) -> AppResult<Paginated<CampaignEntity>> {
    let mut select = QueryBuilder::new(format!("SELECT {COLUMNS} FROM campaigns c"));
    push_where(&mut select, filter);
    let dir = order.direction.sql();
    select.push(format_args!(
        " ORDER BY c.{} {dir}, c.id {dir}",
        order.field.column()
    ));
    page.push_limit(&mut select);

    let mut count = QueryBuilder::new("SELECT count(*) FROM campaigns c");
    push_where(&mut count, filter);

    let (rows, total) = tokio::try_join!(
        select.build_query_as::<CampaignEntity>().fetch_all(db),
        count.build_query_scalar::<i64>().fetch_one(db),
    )?;
    Ok(page.wrap(rows, total))
}

pub async fn recipients(
    db: &PgPool,
    campaign_id: i32,
    status: Option<CampaignRecipientStatus>,
    page: Page,
) -> AppResult<Paginated<CampaignRecipientEntity>> {
    let push_where = |qb: &mut QueryBuilder<Postgres>| {
        qb.push(" WHERE r.campaign_id = ").push_bind(campaign_id);
        if let Some(status) = status {
            qb.push(" AND r.status = ")
                .push_bind(status)
                .push("::\"CampaignRecipientStatus\"");
        }
    };
    let mut select = QueryBuilder::new(format!("SELECT {RECIPIENT_COLUMNS} FROM {RECIPIENT_FROM}"));
    push_where(&mut select);
    select.push(" ORDER BY r.created_at DESC, r.id DESC");
    page.push_limit(&mut select);

    let mut count = QueryBuilder::new("SELECT count(*) FROM campaign_recipients r");
    push_where(&mut count);

    let (rows, total) = tokio::try_join!(
        select
            .build_query_as::<CampaignRecipientEntity>()
            .fetch_all(db),
        count.build_query_scalar::<i64>().fetch_one(db),
    )?;
    Ok(page.wrap(rows, total))
}

pub async fn create(
    state: &AppState,
    input: &CreateCampaignInput,
    actor: i32,
) -> AppResult<CampaignEntity> {
    validate_content(
        Some(&input.subject),
        Some(&input.body_html),
        Some(&input.body_text),
    )?;
    Ok(sqlx::query_as::<_, CampaignEntity>(AssertSqlSafe(format!(
        "INSERT INTO campaigns AS c (unique_id, subject, body_html, body_text, created_by_id, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING {COLUMNS}"
    )))
    .bind(new_unique_id())
    .bind(&input.subject)
    .bind(&input.body_html)
    .bind(&input.body_text)
    .bind(actor)
    .bind(Timestamp::now())
    .fetch_one(&state.db)
    .await?)
}

pub async fn update(
    state: &AppState,
    input: UpdateCampaignInput,
    actor: i32,
) -> AppResult<CampaignEntity> {
    let db = &state.db;
    let campaign = find(db, &input.unique_id).await?;
    if campaign.status != CampaignStatus::Draft {
        return Err(wrong_status("update", &campaign, &[CampaignStatus::Draft]));
    }
    validate_content(
        input.subject.as_deref(),
        input.body_html.as_deref(),
        input.body_text.as_deref(),
    )?;
    Update::new("campaigns", Some(actor))
        .set_if("subject", input.subject)
        .set_if("body_html", input.body_html)
        .set_if("body_text", input.body_text)
        .by_id(db, campaign.id)
        .await?;
    find(db, &input.unique_id).await
}

pub async fn schedule(
    state: &AppState,
    input: ScheduleCampaignInput,
    actor: i32,
) -> AppResult<CampaignEntity> {
    let db = &state.db;
    let campaign = find(db, &input.unique_id).await?;
    if campaign.status != CampaignStatus::Draft {
        return Err(wrong_status(
            "schedule",
            &campaign,
            &[CampaignStatus::Draft],
        ));
    }
    Update::new("campaigns", Some(actor))
        .set_raw("status = 'SCHEDULED'")
        .set("scheduled_at", input.scheduled_at)
        .by_id(db, campaign.id)
        .await?;
    find(db, &input.unique_id).await
}

pub async fn delete(state: &AppState, unique_id: &str, actor: i32) -> AppResult<()> {
    if soft_delete(&state.db, "campaigns", unique_id, Some(actor)).await? {
        Ok(())
    } else {
        Err(AppError::not_found("Campaign", unique_id))
    }
}

/// Sends a draft or scheduled campaign now.
pub async fn send(state: &AppState, unique_id: &str, actor: i32) -> AppResult<CampaignEntity> {
    let db = &state.db;
    let campaign = find(db, unique_id).await?;
    let claimed = sqlx::query(
        "UPDATE campaigns SET status = 'SENDING', updated_at = $1, updated_by_id = $2 \
         WHERE id = $3 AND status IN ('DRAFT', 'SCHEDULED')",
    )
    .bind(Timestamp::now())
    .bind(actor)
    .bind(campaign.id)
    .execute(db)
    .await?;
    if claimed.rows_affected() == 0 {
        return Err(wrong_status(
            "send",
            &find(db, unique_id).await?,
            &[CampaignStatus::Draft, CampaignStatus::Scheduled],
        ));
    }
    deliver(state, &campaign).await?;
    find(db, unique_id).await
}

/// Fans the campaign out and records how it ended, telling its creator.
async fn deliver(state: &AppState, campaign: &CampaignEntity) -> AppResult<()> {
    let outcome = fan_out(state, campaign).await;
    let (status, sent) = if outcome.is_ok() {
        ("SENT", "sent")
    } else {
        ("FAILED", "failed")
    };
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE campaigns SET status = '{status}', updated_at = $1{} WHERE id = $2",
        if outcome.is_ok() {
            ", sent_at = $1"
        } else {
            ""
        }
    )))
    .bind(Timestamp::now())
    .bind(campaign.id)
    .execute(&state.db)
    .await?;

    if let Some(creator) = campaign.created_by_id {
        notifications::notify(
            state,
            creator,
            Notify {
                kind: if outcome.is_ok() {
                    NotificationType::Success
                } else {
                    NotificationType::Error
                },
                title_key: format!("notifications.campaign_{sent}_title"),
                message_key: format!("notifications.campaign_{sent}_message"),
                params: Some(json!({ "subject": campaign.subject })),
                link: Some(format!("/campaigns/{}", campaign.unique_id)),
            },
        )
        .await;
    }
    outcome.map(drop)
}

/// One recipient row per active subscriber, one queued email per row.
/// Re-running skips subscribers who already have a row.
pub async fn fan_out(state: &AppState, campaign: &CampaignEntity) -> AppResult<usize> {
    let db = &state.db;
    let now = Timestamp::now();
    let candidates: Vec<i32> = sqlx::query_scalar(
        "SELECT s.id FROM newsletter_subscribers s JOIN users u ON u.id = s.user_id \
         WHERE s.is_active = true AND s.is_deleted = false AND u.is_deleted = false ORDER BY s.id",
    )
    .fetch_all(db)
    .await?;
    let unique_ids: Vec<String> = candidates.iter().map(|_| new_unique_id()).collect();
    sqlx::query(
        "INSERT INTO campaign_recipients (unique_id, campaign_id, subscriber_id, status, updated_at) \
         SELECT uid, $1, sid, 'PENDING', $2 FROM unnest($3::text[], $4::int[]) AS t(uid, sid) \
         ON CONFLICT (campaign_id, subscriber_id) DO NOTHING",
    )
    .bind(campaign.id)
    .bind(now)
    .bind(&unique_ids)
    .bind(&candidates)
    .execute(db)
    .await?;

    let rows: Vec<(i32, String, String)> = sqlx::query_as(
        "SELECT r.id, u.email, r.status::text FROM campaign_recipients r \
         JOIN newsletter_subscribers s ON s.id = r.subscriber_id JOIN users u ON u.id = s.user_id \
         WHERE r.campaign_id = $1 ORDER BY r.id",
    )
    .bind(campaign.id)
    .fetch_all(db)
    .await?;

    let mut queued = Vec::new();
    let mut result = Ok(());
    for (id, email, status) in &rows {
        if status != "PENDING" {
            continue;
        }
        let job = MailJob::CampaignEmail {
            email: email.clone(),
            subject: campaign.subject.clone(),
            body_html: campaign.body_html.clone(),
            body_text: campaign.body_text.clone(),
            campaign_recipient_id: *id,
        };
        if let Err(err) = state.mail.push(job).await {
            result = Err(err);
            break;
        }
        queued.push(*id);
    }
    sqlx::query(
        "UPDATE campaign_recipients SET status = 'QUEUED', updated_at = $1 \
         WHERE id = ANY($2) AND status = 'PENDING'",
    )
    .bind(Timestamp::now())
    .bind(&queued)
    .execute(db)
    .await?;
    sqlx::query("UPDATE campaigns SET recipient_count = $1 WHERE id = $2")
        .bind(i32::try_from(rows.len()).unwrap_or(i32::MAX))
        .bind(campaign.id)
        .execute(db)
        .await?;
    result.map(|()| rows.len())
}

/// Sends every scheduled campaign that is due. Each is claimed with a
/// conditional update, so several replicas never send the same one twice.
pub async fn process_scheduled(state: &AppState) -> AppResult<usize> {
    let due: Vec<CampaignEntity> = sqlx::query_as(AssertSqlSafe(format!(
        "UPDATE campaigns AS c SET status = 'SENDING', updated_at = $1 \
         WHERE c.status = 'SCHEDULED' AND c.scheduled_at <= $1 AND c.is_deleted = false \
         RETURNING {COLUMNS}"
    )))
    .bind(Timestamp::now())
    .fetch_all(&state.db)
    .await?;
    for campaign in &due {
        match deliver(state, campaign).await {
            Ok(()) => tracing::info!("Scheduled campaign {} sent", campaign.unique_id),
            Err(err) => tracing::error!("Scheduled campaign {} failed: {err}", campaign.unique_id),
        }
    }
    Ok(due.len())
}

#[derive(Default)]
pub struct CampaignsQuery;

#[Object]
impl CampaignsQuery {
    async fn get_campaigns(
        &self,
        ctx: &Context<'_>,
        pagination: Option<PaginationInput>,
        filter: Option<CampaignFilterInput>,
        order_by: Option<CampaignOrderInput>,
    ) -> AppResult<CampaignListResponse> {
        ctx.rate_limit(Tier::List, "getCampaigns", None).await?;
        ctx.require(keys::CAMPAIGNS_READ, &[]).await?;
        let page = Page::from_input(pagination)?;
        let filter = filter.unwrap_or_default();
        Ok(
            list(&ctx.state().db, &filter, order_by.unwrap_or_default(), page)
                .await?
                .into(),
        )
    }

    async fn get_campaign(
        &self,
        ctx: &Context<'_>,
        unique_id: String,
    ) -> AppResult<CampaignEntity> {
        ctx.require(keys::CAMPAIGNS_READ, &[]).await?;
        find(&ctx.state().db, &unique_id).await
    }

    async fn get_campaign_recipients(
        &self,
        ctx: &Context<'_>,
        campaign_unique_id: String,
        pagination: Option<PaginationInput>,
        filter: Option<CampaignRecipientFilterInput>,
    ) -> AppResult<CampaignRecipientListResponse> {
        ctx.rate_limit(Tier::List, "getCampaignRecipients", None)
            .await?;
        ctx.require(keys::CAMPAIGNS_READ, &[]).await?;
        let page = Page::from_input(pagination)?;
        let db = &ctx.state().db;
        let campaign = find(db, &campaign_unique_id).await?;
        let status = filter.and_then(|f| f.status);
        Ok(recipients(db, campaign.id, status, page).await?.into())
    }
}

#[derive(Default)]
pub struct CampaignsMutation;

#[Object]
impl CampaignsMutation {
    async fn create_campaign(
        &self,
        ctx: &Context<'_>,
        input: CreateCampaignInput,
    ) -> AppResult<CampaignMutationResponse> {
        let actor = ctx.require(keys::CAMPAIGNS_MANAGE, &[]).await?.id;
        let data = create(ctx.state(), &input, actor).await?;
        Ok(CampaignMutationResponse {
            message: ctx.t("success.CAMPAIGN_CREATE"),
            data,
        })
    }

    async fn update_campaign(
        &self,
        ctx: &Context<'_>,
        input: UpdateCampaignInput,
    ) -> AppResult<CampaignMutationResponse> {
        let actor = ctx.require(keys::CAMPAIGNS_MANAGE, &[]).await?.id;
        let data = update(ctx.state(), input, actor).await?;
        Ok(CampaignMutationResponse {
            message: ctx.t("success.CAMPAIGN_UPDATE"),
            data,
        })
    }

    async fn delete_campaign(
        &self,
        ctx: &Context<'_>,
        unique_id: String,
    ) -> AppResult<DeleteCampaignResponse> {
        let actor = ctx.require(keys::CAMPAIGNS_MANAGE, &[]).await?.id;
        delete(ctx.state(), &unique_id, actor).await?;
        Ok(DeleteCampaignResponse {
            message: ctx.t("success.CAMPAIGN_DELETE"),
        })
    }

    async fn send_campaign(
        &self,
        ctx: &Context<'_>,
        unique_id: String,
    ) -> AppResult<CampaignMutationResponse> {
        let actor = ctx.require(keys::CAMPAIGNS_MANAGE, &[]).await?.id;
        let data = send(ctx.state(), &unique_id, actor).await?;
        Ok(CampaignMutationResponse {
            message: ctx.t("success.CAMPAIGN_SEND"),
            data,
        })
    }

    async fn schedule_campaign(
        &self,
        ctx: &Context<'_>,
        input: ScheduleCampaignInput,
    ) -> AppResult<CampaignMutationResponse> {
        let actor = ctx.require(keys::CAMPAIGNS_MANAGE, &[]).await?.id;
        let data = schedule(ctx.state(), input, actor).await?;
        Ok(CampaignMutationResponse {
            message: ctx.t("success.CAMPAIGN_SCHEDULE"),
            data,
        })
    }
}

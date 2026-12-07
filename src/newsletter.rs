use async_graphql::{Context, InputObject, Object, SimpleObject};
use sqlx::AssertSqlSafe;
use sqlx::{FromRow, PgPool, Postgres, QueryBuilder};

use crate::app::AppState;
use crate::auth::CurrentUser;
use crate::common::{Filter, Page, Paginated, PaginationInput, Timestamp, new_unique_id};
use crate::error::{AppError, AppResult};
use crate::graphql::CtxExt;
use crate::mail::{MailJob, NewsletterChange};
use crate::permissions::keys;
use crate::rate_limit::Tier;
use crate::{list_response, mutation_response};

#[derive(SimpleObject, FromRow, Debug, Clone, PartialEq, Eq)]
pub struct NewsletterSubscriberEntity {
    #[graphql(skip)]
    pub id: i32,
    pub unique_id: String,
    /// Subscriber's user uniqueId
    pub user_unique_id: String,
    /// Subscriber email (via user), populated on admin listings
    pub email: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub is_active: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

const COLUMNS: &str = "s.id, s.unique_id, u.unique_id AS user_unique_id, u.email, u.first_name, \
     u.last_name, s.is_active, s.created_at, s.updated_at";
const FROM: &str = "newsletter_subscribers s JOIN users u ON u.id = s.user_id";

list_response!(NewsletterSubscriberListResponse, NewsletterSubscriberEntity);
mutation_response!(NewsletterMutationResponse, NewsletterSubscriberEntity);

#[derive(InputObject, Debug, Clone, Default)]
pub struct NewsletterSubscriberFilterInput {
    pub is_active: Option<bool>,
    pub email: Option<String>,
}

async fn find_for_user(db: &PgPool, user_id: i32) -> AppResult<Option<NewsletterSubscriberEntity>> {
    Ok(sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM {FROM} WHERE s.user_id = $1 AND s.is_deleted = false"
    )))
    .bind(user_id)
    .fetch_optional(db)
    .await?)
}

fn push_where(qb: &mut QueryBuilder<Postgres>, filter: &NewsletterSubscriberFilterInput) {
    let mut f = Filter::audited(qb, "s");
    f.eq("is_active", filter.is_active);
    if let Some(email) = filter.email.as_deref().filter(|e| !e.is_empty()) {
        f.query()
            .push(" AND u.email ILIKE ")
            .push_bind(crate::common::like_pattern(email));
    }
}

pub async fn list(
    db: &PgPool,
    filter: &NewsletterSubscriberFilterInput,
    page: Page,
) -> AppResult<Paginated<NewsletterSubscriberEntity>> {
    let mut select = QueryBuilder::new(format!("SELECT {COLUMNS} FROM {FROM}"));
    push_where(&mut select, filter);
    select.push(" ORDER BY s.created_at DESC, s.id DESC");
    page.push_limit(&mut select);

    let mut count = QueryBuilder::new(format!("SELECT count(*) FROM {FROM}"));
    push_where(&mut count, filter);

    let (rows, total) = tokio::try_join!(
        select
            .build_query_as::<NewsletterSubscriberEntity>()
            .fetch_all(db),
        count.build_query_scalar::<i64>().fetch_one(db),
    )?;
    Ok(page.wrap(rows, total))
}

/// Subscribes the user, reviving a lapsed or deleted subscription.
pub async fn subscribe(
    state: &AppState,
    user: &CurrentUser,
) -> AppResult<NewsletterSubscriberEntity> {
    let db = &state.db;
    if find_for_user(db, user.id)
        .await?
        .is_some_and(|s| s.is_active)
    {
        return Err(AppError::bad_input("errors.already_subscribed"));
    }
    let now = Timestamp::now();
    sqlx::query(
        "INSERT INTO newsletter_subscribers (unique_id, user_id, is_active, created_by_id, updated_at) \
         VALUES ($1, $2, true, $2, $3) \
         ON CONFLICT (user_id) DO UPDATE SET is_active = true, is_deleted = false, deleted_at = NULL, \
         deleted_by_id = NULL, updated_at = $3, updated_by_id = $2",
    )
    .bind(new_unique_id())
    .bind(user.id)
    .bind(now)
    .execute(db)
    .await?;
    confirm(state, user, NewsletterChange::Subscribe).await
}

pub async fn unsubscribe(
    state: &AppState,
    user: &CurrentUser,
) -> AppResult<NewsletterSubscriberEntity> {
    let db = &state.db;
    match find_for_user(db, user.id).await? {
        Some(s) if s.is_active => {}
        _ => return Err(AppError::bad_input("errors.already_unsubscribed")),
    }
    crate::common::Update::new("newsletter_subscribers", Some(user.id))
        .set("is_active", false)
        .by(db, "user_id", user.id)
        .await?;
    confirm(state, user, NewsletterChange::Unsubscribe).await
}

async fn confirm(
    state: &AppState,
    user: &CurrentUser,
    kind: NewsletterChange,
) -> AppResult<NewsletterSubscriberEntity> {
    let subscriber = find_for_user(&state.db, user.id)
        .await?
        .ok_or_else(|| AppError::not_found("NewsletterSubscriber", &user.unique_id))?;
    state
        .mail
        .push(MailJob::NewsletterConfirmation {
            email: user.email.clone(),
            first_name: subscriber.first_name.clone().unwrap_or_default(),
            locale: user.preferred_locale.clone(),
            kind,
        })
        .await?;
    Ok(subscriber)
}

#[derive(Default)]
pub struct NewsletterQuery;

#[Object]
impl NewsletterQuery {
    async fn my_newsletter_subscription(
        &self,
        ctx: &Context<'_>,
    ) -> AppResult<Option<NewsletterSubscriberEntity>> {
        let user = ctx.user()?;
        find_for_user(&ctx.state().db, user.id).await
    }

    async fn get_newsletter_subscribers(
        &self,
        ctx: &Context<'_>,
        pagination: Option<PaginationInput>,
        filter: Option<NewsletterSubscriberFilterInput>,
    ) -> AppResult<NewsletterSubscriberListResponse> {
        ctx.rate_limit(Tier::List, "getNewsletterSubscribers", None)
            .await?;
        ctx.require(keys::NEWSLETTER_READ, &[]).await?;
        let page = Page::from_input(pagination)?;
        let filter = filter.unwrap_or_default();
        Ok(list(&ctx.state().db, &filter, page).await?.into())
    }
}

#[derive(Default)]
pub struct NewsletterMutation;

#[Object]
impl NewsletterMutation {
    async fn subscribe_to_newsletter(
        &self,
        ctx: &Context<'_>,
    ) -> AppResult<NewsletterMutationResponse> {
        let data = subscribe(ctx.state(), ctx.user()?).await?;
        Ok(NewsletterMutationResponse {
            message: ctx.t("success.NEWSLETTER.subscribe_message"),
            data,
        })
    }

    async fn unsubscribe_from_newsletter(
        &self,
        ctx: &Context<'_>,
    ) -> AppResult<NewsletterMutationResponse> {
        let data = unsubscribe(ctx.state(), ctx.user()?).await?;
        Ok(NewsletterMutationResponse {
            message: ctx.t("success.NEWSLETTER.unsubscribe_message"),
            data,
        })
    }
}

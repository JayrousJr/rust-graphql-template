use async_graphql::{Context, InputObject, Object, SimpleObject};
use chrono::NaiveDate;
use sha2::{Digest, Sha256};
use sqlx::AssertSqlSafe;
use sqlx::{FromRow, PgPool, Postgres, QueryBuilder};

use crate::common::{Page, Paginated, PaginationInput, Timestamp, like_pattern};
use crate::error::{AppResult, Validation};
use crate::graphql::CtxExt;
use crate::list_response;
use crate::permissions::keys;
use crate::rate_limit::Tier;

const MAX_PATH_LENGTH: usize = 2048;

#[derive(SimpleObject, FromRow, Debug, Clone, PartialEq, Eq)]
pub struct PageViewEntity {
    pub path: String,
    pub referrer: Option<String>,
    pub user_agent: Option<String>,
    pub country: Option<String>,
    pub session_id: String,
    /// uniqueId of the signed-in user who viewed the page
    pub user_unique_id: Option<String>,
    pub created_at: Timestamp,
}

const COLUMNS: &str = "v.path, v.referrer, v.user_agent, v.country, v.session_id, \
     u.unique_id AS user_unique_id, v.created_at";
const FROM: &str = "page_views v LEFT JOIN users u ON u.id = v.user_id";

#[derive(SimpleObject, FromRow, Debug, Clone, PartialEq, Eq)]
pub struct VisitorStatEntity {
    pub date: Timestamp,
    pub path: String,
    pub view_count: i32,
    pub unique_visitor_count: i32,
}

list_response!(PageViewListResponse, PageViewEntity);
list_response!(VisitorStatListResponse, VisitorStatEntity);

#[derive(InputObject, Debug, Clone)]
pub struct TrackPageViewInput {
    pub path: String,
    pub session_id: String,
    pub referrer: Option<String>,
}

#[derive(InputObject, Debug, Clone, Default)]
pub struct PageViewFilterInput {
    pub path: Option<String>,
    pub session_id: Option<String>,
    pub from: Option<Timestamp>,
    pub to: Option<Timestamp>,
}

#[derive(InputObject, Debug, Clone, Default)]
pub struct VisitorStatFilterInput {
    pub path: Option<String>,
    pub from: Option<Timestamp>,
    pub to: Option<Timestamp>,
}

/// Enough to count distinct visitors without storing their address.
pub fn hash_ip(ip: &str) -> String {
    hex::encode(Sha256::digest(ip.as_bytes()))[..16].to_owned()
}

pub struct Visit<'a> {
    pub input: &'a TrackPageViewInput,
    pub ip: Option<&'a str>,
    pub user_agent: Option<&'a str>,
    pub user_id: Option<i32>,
}

pub async fn track(db: &PgPool, visit: Visit<'_>) -> AppResult<PageViewEntity> {
    let mut v = Validation::new();
    v.check("path", !visit.input.path.is_empty(), "isNotEmpty");
    crate::validate::max_length(&mut v, "path", Some(&visit.input.path), MAX_PATH_LENGTH);
    v.check(
        "sessionId",
        !visit.input.session_id.is_empty(),
        "isNotEmpty",
    );
    v.finish()?;

    Ok(sqlx::query_as::<_, PageViewEntity>(AssertSqlSafe(format!(
        "WITH v AS (INSERT INTO page_views (path, session_id, referrer, user_agent, ip_hash, user_id) \
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING *) SELECT {COLUMNS} FROM v LEFT JOIN users u ON u.id = v.user_id"
    )))
    .bind(&visit.input.path)
    .bind(&visit.input.session_id)
    .bind(&visit.input.referrer)
    .bind(visit.user_agent)
    .bind(visit.ip.map(hash_ip))
    .bind(visit.user_id)
    .fetch_one(db)
    .await?)
}

pub async fn page_views(
    db: &PgPool,
    filter: &PageViewFilterInput,
    page: Page,
) -> AppResult<Paginated<PageViewEntity>> {
    let push_where = |qb: &mut QueryBuilder<Postgres>| {
        qb.push(" WHERE TRUE");
        if let Some(path) = filter.path.as_deref().filter(|p| !p.is_empty()) {
            qb.push(" AND v.path ILIKE ").push_bind(like_pattern(path));
        }
        if let Some(session) = filter.session_id.as_deref().filter(|s| !s.is_empty()) {
            qb.push(" AND v.session_id = ")
                .push_bind(session.to_owned());
        }
        if let Some(from) = filter.from {
            qb.push(" AND v.created_at >= ").push_bind(from);
        }
        if let Some(to) = filter.to {
            qb.push(" AND v.created_at <= ").push_bind(to);
        }
    };
    let mut select = QueryBuilder::new(format!("SELECT {COLUMNS} FROM {FROM}"));
    push_where(&mut select);
    select.push(" ORDER BY v.created_at DESC, v.id DESC");
    page.push_limit(&mut select);

    let mut count = QueryBuilder::new("SELECT count(*) FROM page_views v");
    push_where(&mut count);

    let (rows, total) = tokio::try_join!(
        select.build_query_as::<PageViewEntity>().fetch_all(db),
        count.build_query_scalar::<i64>().fetch_one(db),
    )?;
    Ok(page.wrap(rows, total))
}

pub async fn stats(
    db: &PgPool,
    filter: &VisitorStatFilterInput,
    page: Page,
) -> AppResult<Paginated<VisitorStatEntity>> {
    let push_where = |qb: &mut QueryBuilder<Postgres>| {
        qb.push(" WHERE TRUE");
        if let Some(path) = filter.path.as_deref().filter(|p| !p.is_empty()) {
            qb.push(" AND s.path ILIKE ").push_bind(like_pattern(path));
        }
        if let Some(from) = filter.from {
            qb.push(" AND s.date >= ").push_bind(from);
        }
        if let Some(to) = filter.to {
            qb.push(" AND s.date <= ").push_bind(to);
        }
    };
    let mut select = QueryBuilder::new(
        "SELECT s.date::timestamp(3) AS date, s.path, s.view_count, s.unique_visitor_count FROM visitor_stats s",
    );
    push_where(&mut select);
    select.push(" ORDER BY s.date DESC, s.id DESC");
    page.push_limit(&mut select);

    let mut count = QueryBuilder::new("SELECT count(*) FROM visitor_stats s");
    push_where(&mut count);

    let (rows, total) = tokio::try_join!(
        select.build_query_as::<VisitorStatEntity>().fetch_all(db),
        count.build_query_scalar::<i64>().fetch_one(db),
    )?;
    Ok(page.wrap(rows, total))
}

/// Rolls one UTC day of raw page views up into `visitor_stats`, one row per
/// path. Re-running a day overwrites its rows. Returns how many were written.
pub async fn aggregate_day(db: &PgPool, day: NaiveDate) -> AppResult<u64> {
    let start = Timestamp::from(day);
    let end = Timestamp::from(day + chrono::Days::new(1));
    let done = sqlx::query(
        "INSERT INTO visitor_stats (date, path, view_count, unique_visitor_count) \
         SELECT $1::date, path, count(*), count(DISTINCT session_id) FROM page_views \
         WHERE created_at >= $2 AND created_at < $3 GROUP BY path \
         ON CONFLICT (date, path) DO UPDATE SET view_count = EXCLUDED.view_count, \
         unique_visitor_count = EXCLUDED.unique_visitor_count",
    )
    .bind(day)
    .bind(start)
    .bind(end)
    .execute(db)
    .await?;
    Ok(done.rows_affected())
}

pub async fn aggregate_yesterday(db: &PgPool) -> AppResult<u64> {
    let yesterday = chrono::Utc::now().date_naive() - chrono::Days::new(1);
    let count = aggregate_day(db, yesterday).await?;
    if count > 0 {
        tracing::info!("Aggregated {count} visitor stat(s) for yesterday");
    }
    Ok(count)
}

#[derive(Default)]
pub struct VisitorsQuery;

#[Object]
impl VisitorsQuery {
    async fn get_page_views(
        &self,
        ctx: &Context<'_>,
        pagination: Option<PaginationInput>,
        filter: Option<PageViewFilterInput>,
    ) -> AppResult<PageViewListResponse> {
        ctx.rate_limit(Tier::List, "getPageViews", None).await?;
        ctx.require(keys::ANALYTICS_READ, &[]).await?;
        let page = Page::from_input(pagination)?;
        Ok(
            page_views(&ctx.state().db, &filter.unwrap_or_default(), page)
                .await?
                .into(),
        )
    }

    async fn get_visitor_stats(
        &self,
        ctx: &Context<'_>,
        pagination: Option<PaginationInput>,
        filter: Option<VisitorStatFilterInput>,
    ) -> AppResult<VisitorStatListResponse> {
        ctx.rate_limit(Tier::List, "getVisitorStats", None).await?;
        ctx.require(keys::ANALYTICS_READ, &[]).await?;
        let page = Page::from_input(pagination)?;
        Ok(stats(&ctx.state().db, &filter.unwrap_or_default(), page)
            .await?
            .into())
    }
}

#[derive(Default)]
pub struct VisitorsMutation;

#[Object]
impl VisitorsMutation {
    /// Public. Linked to the user when the request carries a valid token.
    async fn track_page_view(
        &self,
        ctx: &Context<'_>,
        input: TrackPageViewInput,
    ) -> AppResult<PageViewEntity> {
        let meta = ctx.meta();
        track(
            &ctx.state().db,
            Visit {
                input: &input,
                ip: meta.client.ip.as_deref(),
                user_agent: meta.client.user_agent.as_deref(),
                user_id: meta.user().map(|u| u.id),
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_ips_like_nestjs() {
        assert_eq!(hash_ip("127.0.0.1"), "12ca17b49af22894");
        assert_eq!(hash_ip("127.0.0.1").len(), 16);
    }
}

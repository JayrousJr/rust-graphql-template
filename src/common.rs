use async_graphql::{
    Enum, InputObject, InputValueError, InputValueResult, Scalar, ScalarType, Value,
};
use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use sqlx::AssertSqlSafe;
use sqlx::{Postgres, QueryBuilder};

use crate::error::{AppResult, Validation};

/// A UTC instant. The schema stores `TIMESTAMP(3)` without a zone, and the API
/// sends `2019-12-03T09:54:33.000Z`, exactly like the NestJS `DateTime` scalar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, sqlx::Type)]
#[sqlx(transparent)]
pub struct Timestamp(pub NaiveDateTime);

/// Sent as an ISO 8601 string in UTC, so the OpenAPI document says so.
impl utoipa::PartialSchema for Timestamp {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{KnownFormat, ObjectBuilder, SchemaFormat, Type};
        ObjectBuilder::new()
            .schema_type(Type::String)
            .format(Some(SchemaFormat::KnownFormat(KnownFormat::DateTime)))
            .examples(["2026-12-03T09:54:33.000Z"])
            .into()
    }
}

impl utoipa::ToSchema for Timestamp {}

impl Timestamp {
    pub fn now() -> Self {
        Self::from(Utc::now())
    }

    pub fn utc(self) -> DateTime<Utc> {
        self.0.and_utc()
    }

    pub fn to_iso(self) -> String {
        self.utc().to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if let Ok(at) = DateTime::parse_from_rfc3339(raw) {
            return Some(Self::from(at.with_timezone(&Utc)));
        }
        NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
            .ok()
            .or_else(|| {
                NaiveDate::parse_from_str(raw, "%Y-%m-%d")
                    .ok()
                    .and_then(|d| d.and_hms_opt(0, 0, 0))
            })
            .map(|at| Self::from(at.and_utc()))
    }
}

impl From<DateTime<Utc>> for Timestamp {
    /// Truncated to milliseconds, the precision Postgres keeps for these columns.
    fn from(at: DateTime<Utc>) -> Self {
        let millis = at.timestamp_millis();
        Self(
            DateTime::from_timestamp_millis(millis)
                .unwrap_or(at)
                .naive_utc(),
        )
    }
}

impl From<NaiveDate> for Timestamp {
    fn from(date: NaiveDate) -> Self {
        Self(date.and_time(chrono::NaiveTime::MIN))
    }
}

/// A date-time string at UTC, such as 2019-12-03T09:54:33Z, compliant with the date-time format.
#[Scalar(name = "DateTime")]
impl ScalarType for Timestamp {
    fn parse(value: Value) -> InputValueResult<Self> {
        match &value {
            Value::String(raw) => Timestamp::parse(raw).ok_or_else(|| {
                InputValueError::custom(format!("{raw:?} is not an ISO 8601 date-time"))
            }),
            Value::Number(n) => n
                .as_i64()
                .and_then(DateTime::from_timestamp_millis)
                .map(Timestamp::from)
                .ok_or_else(|| InputValueError::custom("expected milliseconds since the epoch")),
            _ => Err(InputValueError::expected_type(value)),
        }
    }

    fn to_value(&self) -> Value {
        Value::String(self.to_iso())
    }
}

impl serde::Serialize for Timestamp {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_iso())
    }
}

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OrderDirection {
    Asc,
    #[default]
    Desc,
}

impl OrderDirection {
    pub fn sql(self) -> &'static str {
        match self {
            Self::Asc => "ASC",
            Self::Desc => "DESC",
        }
    }
}

#[derive(InputObject, Debug, Clone, Copy, Default)]
pub struct DateRangeInput {
    pub from: Option<Timestamp>,
    pub to: Option<Timestamp>,
}

pub const MAX_PAGE_SIZE: i64 = 100;

#[derive(InputObject, Debug, Clone, Copy)]
pub struct PaginationInput {
    #[graphql(default = 1)]
    pub page: Option<i32>,
    #[graphql(default = 10)]
    pub limit: Option<i32>,
}

/// A validated page request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Page {
    pub page: i64,
    pub limit: i64,
}

impl Default for Page {
    fn default() -> Self {
        Self { page: 1, limit: 10 }
    }
}

impl Page {
    /// Same rules as the NestJS `PaginationInput`: page ≥ 1, 1 ≤ limit ≤ 100.
    pub fn from_input(input: Option<PaginationInput>) -> AppResult<Self> {
        let Some(input) = input else {
            return Ok(Self::default());
        };
        let page = input.page.unwrap_or(1);
        let limit = input.limit.unwrap_or(10);

        let mut v = Validation::new();
        v.check_with("page", page >= 1, "min", &[("constraint1", "1")])
            .check_with("limit", limit >= 1, "min", &[("constraint1", "1")])
            .check_with(
                "limit",
                i64::from(limit) <= MAX_PAGE_SIZE,
                "max",
                &[("constraint1", "100")],
            );
        v.finish()?;
        Ok(Self {
            page: page.into(),
            limit: limit.into(),
        })
    }

    pub fn offset(self) -> i64 {
        (self.page - 1) * self.limit
    }

    pub fn push_limit(self, qb: &mut QueryBuilder<Postgres>) {
        qb.push(" LIMIT ").push_bind(self.limit);
        qb.push(" OFFSET ").push_bind(self.offset());
    }

    pub fn wrap<T>(self, data: Vec<T>, total: i64) -> Paginated<T> {
        Paginated {
            data,
            total,
            page: self,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Paginated<T> {
    pub data: Vec<T>,
    pub total: i64,
    pub page: Page,
}

impl<T> Paginated<T> {
    pub fn total_pages(&self) -> i64 {
        (self.total + self.page.limit - 1) / self.page.limit
    }

    pub fn map<U>(self, f: impl FnMut(T) -> U) -> Paginated<U> {
        Paginated {
            data: self.data.into_iter().map(f).collect(),
            total: self.total,
            page: self.page,
        }
    }
}

pub fn clamp_i32(value: i64) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// `{ data, total, page, limit, totalPages, hasNextPage, hasPrevPage }`, the
/// NestJS `QueryListResponse` shape.
#[macro_export]
macro_rules! list_response {
    ($name:ident, $entity:ty) => {
        #[derive(async_graphql::SimpleObject)]
        pub struct $name {
            pub data: Vec<$entity>,
            pub total: i32,
            pub page: i32,
            pub limit: i32,
            pub total_pages: i32,
            pub has_next_page: bool,
            pub has_prev_page: bool,
        }

        impl From<$crate::common::Paginated<$entity>> for $name {
            fn from(paged: $crate::common::Paginated<$entity>) -> Self {
                let total_pages = paged.total_pages();
                Self {
                    total: $crate::common::clamp_i32(paged.total),
                    page: $crate::common::clamp_i32(paged.page.page),
                    limit: $crate::common::clamp_i32(paged.page.limit),
                    total_pages: $crate::common::clamp_i32(total_pages),
                    has_next_page: paged.page.page < total_pages,
                    has_prev_page: paged.page.page > 1,
                    data: paged.data,
                }
            }
        }
    };
}

/// `{ message, data }`, the NestJS `MutationResponse` shape.
#[macro_export]
macro_rules! mutation_response {
    ($name:ident, $entity:ty) => {
        #[derive(async_graphql::SimpleObject)]
        pub struct $name {
            pub message: String,
            pub data: $entity,
        }
    };
}

/// `{ message }`, the NestJS `createMessageResponse` shape.
#[macro_export]
macro_rules! message_response {
    ($name:ident) => {
        #[derive(async_graphql::SimpleObject)]
        pub struct $name {
            pub message: String,
        }
    };
}

/// The filters every audited entity shares (`BaseFilterInput` in NestJS).
#[derive(Debug, Clone, Default)]
pub struct BaseFilter<'a> {
    pub unique_id: Option<&'a str>,
    pub is_active: Option<bool>,
    pub is_deleted: Option<bool>,
    pub created_at: Option<DateRangeInput>,
    pub updated_at: Option<DateRangeInput>,
}

/// Adds `AND` conditions to a query that already has a `WHERE`.
pub struct Filter<'q> {
    qb: &'q mut QueryBuilder<Postgres>,
    alias: &'static str,
}

impl<'q> Filter<'q> {
    /// Starts the `WHERE` clause. Soft-deleted rows of audited tables are never visible.
    pub fn audited(qb: &'q mut QueryBuilder<Postgres>, alias: &'static str) -> Self {
        qb.push(format_args!(" WHERE {alias}.is_deleted = false"));
        Self { qb, alias }
    }

    pub fn plain(qb: &'q mut QueryBuilder<Postgres>, alias: &'static str) -> Self {
        qb.push(" WHERE TRUE");
        Self { qb, alias }
    }

    pub fn eq<T>(&mut self, column: &str, value: Option<T>) -> &mut Self
    where
        T: sqlx::Encode<'static, Postgres> + sqlx::Type<Postgres>,
    {
        if let Some(value) = value {
            self.qb
                .push(format_args!(" AND {}.{column} = ", self.alias))
                .push_bind(value);
        }
        self
    }

    /// Case-insensitive substring match, like Prisma's `contains` with `mode: insensitive`.
    pub fn contains(&mut self, column: &str, needle: Option<&str>) -> &mut Self {
        if let Some(needle) = needle.filter(|n| !n.is_empty()) {
            self.qb
                .push(format_args!(" AND {}.{column} ILIKE ", self.alias))
                .push_bind(like_pattern(needle));
        }
        self
    }

    pub fn range(&mut self, column: &str, range: Option<DateRangeInput>) -> &mut Self {
        let Some(range) = range else { return self };
        if let Some(from) = range.from {
            self.qb
                .push(format_args!(" AND {}.{column} >= ", self.alias))
                .push_bind(from);
        }
        if let Some(to) = range.to {
            self.qb
                .push(format_args!(" AND {}.{column} <= ", self.alias))
                .push_bind(to);
        }
        self
    }

    pub fn base(&mut self, base: &BaseFilter<'_>) -> &mut Self {
        self.contains("unique_id", base.unique_id)
            .eq("is_active", base.is_active)
            .eq("is_deleted", base.is_deleted)
            .range("created_at", base.created_at)
            .range("updated_at", base.updated_at)
    }

    pub fn raw(&mut self, sql: &str) -> &mut Self {
        self.qb.push(" AND ").push(sql);
        self
    }

    pub fn query(&mut self) -> &mut QueryBuilder<Postgres> {
        self.qb
    }
}

/// `UPDATE <table> SET …` on one live row, stamping `updated_at` and, when
/// someone is signed in, `updated_by_id`.
pub struct Update {
    qb: QueryBuilder<Postgres>,
}

impl Update {
    pub fn new(table: &str, actor: Option<i32>) -> Self {
        let mut qb = QueryBuilder::new(format!("UPDATE {table} SET updated_at = "));
        qb.push_bind(Timestamp::now());
        if let Some(actor) = actor {
            qb.push(", updated_by_id = ").push_bind(actor);
        }
        Self { qb }
    }

    pub fn set<T>(mut self, column: &str, value: T) -> Self
    where
        T: sqlx::Encode<'static, Postgres> + sqlx::Type<Postgres>,
    {
        self.qb.push(format_args!(", {column} = ")).push_bind(value);
        self
    }

    pub fn set_if<T>(self, column: &str, value: Option<T>) -> Self
    where
        T: sqlx::Encode<'static, Postgres> + sqlx::Type<Postgres>,
    {
        match value {
            Some(value) => self.set(column, value),
            None => self,
        }
    }

    pub fn set_raw(mut self, sql: &str) -> Self {
        self.qb.push(", ").push(sql);
        self
    }

    /// False when no live row has that id.
    pub async fn by_id<'e>(self, db: impl sqlx::PgExecutor<'e>, id: i32) -> AppResult<bool> {
        self.by(db, "id", id).await
    }

    /// Updates the live rows whose `column` equals `value`; false when there are none.
    pub async fn by<'e, T>(
        mut self,
        db: impl sqlx::PgExecutor<'e>,
        column: &str,
        value: T,
    ) -> AppResult<bool>
    where
        T: sqlx::Encode<'static, Postgres> + sqlx::Type<Postgres>,
    {
        self.qb
            .push(format_args!(" WHERE is_deleted = false AND {column} = "))
            .push_bind(value);
        Ok(self.qb.build().execute(db).await?.rows_affected() > 0)
    }
}

/// Marks a live row deleted. False when no live row has that uniqueId.
pub async fn soft_delete<'e>(
    db: impl sqlx::PgExecutor<'e>,
    table: &str,
    unique_id: &str,
    actor: Option<i32>,
) -> AppResult<bool> {
    let done = sqlx::query(AssertSqlSafe(format!(
        "UPDATE {table} SET is_deleted = true, deleted_at = $1, deleted_by_id = $2, updated_at = $1 \
         WHERE unique_id = $3 AND is_deleted = false"
    )))
    .bind(Timestamp::now())
    .bind(actor)
    .bind(unique_id)
    .execute(db)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// `%needle%` with LIKE wildcards in the needle escaped.
pub fn like_pattern(needle: &str) -> String {
    let mut pattern = String::with_capacity(needle.len() + 2);
    pattern.push('%');
    for c in needle.chars() {
        if matches!(c, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

pub fn new_unique_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_render_like_javascript_dates() {
        let at = Timestamp::parse("2024-03-05T07:08:09.123456+03:00").unwrap();
        assert_eq!(at.to_iso(), "2024-03-05T04:08:09.123Z");
        assert_eq!(
            Timestamp::parse("2024-03-05").unwrap().to_iso(),
            "2024-03-05T00:00:00.000Z"
        );
        assert_eq!(
            Timestamp::parse("2024-03-05T10:00:00").unwrap().to_iso(),
            "2024-03-05T10:00:00.000Z"
        );
        assert!(Timestamp::parse("next tuesday").is_none());
    }

    #[test]
    fn validates_pagination_like_nestjs() {
        assert_eq!(Page::from_input(None).unwrap(), Page { page: 1, limit: 10 });
        let page = Page::from_input(Some(PaginationInput {
            page: Some(3),
            limit: Some(20),
        }))
        .unwrap();
        assert_eq!(page.offset(), 40);

        let err = Page::from_input(Some(PaginationInput {
            page: Some(0),
            limit: Some(101),
        }))
        .unwrap_err();
        let fields: Vec<_> = err.fields.iter().map(|f| f.field.as_str()).collect();
        assert_eq!(fields, ["page", "limit"]);
        assert_eq!(err.fields[1].messages[0].key, "validation.max");
    }

    #[test]
    fn computes_page_metadata() {
        let paged = Page { page: 2, limit: 10 }.wrap(vec![1, 2, 3], 23);
        assert_eq!(paged.total_pages(), 3);
        let empty = Page::default().wrap(Vec::<i32>::new(), 0);
        assert_eq!(empty.total_pages(), 0);
    }

    #[test]
    fn escapes_like_wildcards() {
        assert_eq!(like_pattern("50%_off\\"), "%50\\%\\_off\\\\%");
    }
}

use sqlx::{FromRow, PgExecutor, PgPool, Postgres, QueryBuilder};

use crate::common::{Filter, Page, Paginated, Timestamp, new_unique_id};
use crate::error::{AppError, AppResult};
use sqlx::AssertSqlSafe;

use super::{UserFilterInput, UserOrderInput};

/// Every column of `users`, with the role's name joined in.
#[derive(FromRow, Debug, Clone)]
pub struct UserRow {
    pub id: i32,
    pub unique_id: String,
    pub email: String,
    pub password: String,
    pub first_name: String,
    pub last_name: String,
    pub role_id: i32,
    pub role_name: String,
    pub tenant_id: Option<String>,
    pub preferred_locale: String,
    pub email_verified_at: Option<Timestamp>,
    pub verification_token: Option<String>,
    pub verification_expires_at: Option<Timestamp>,
    pub password_reset_token: Option<String>,
    pub password_reset_expires_at: Option<Timestamp>,
    pub failed_login_attempts: i32,
    pub locked_until: Option<Timestamp>,
    pub avatar_id: Option<i32>,
    pub is_active: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

const SELECT_USER: &str = "SELECT u.id, u.unique_id, u.email, u.password, u.first_name, u.last_name, \
     u.role_id, r.name AS role_name, u.tenant_id, u.preferred_locale, u.email_verified_at, \
     u.verification_token, u.verification_expires_at, u.password_reset_token, \
     u.password_reset_expires_at, u.failed_login_attempts, u.locked_until, u.avatar_id, \
     u.is_active, u.created_at, u.updated_at \
     FROM users u JOIN roles r ON r.id = u.role_id";

async fn find_where<'e>(
    db: impl PgExecutor<'e>,
    condition: &str,
    value: &str,
) -> AppResult<Option<UserRow>> {
    Ok(sqlx::query_as::<_, UserRow>(AssertSqlSafe(format!(
        "{SELECT_USER} WHERE u.is_deleted = false AND {condition} = $1"
    )))
    .bind(value)
    .fetch_optional(db)
    .await?)
}

pub async fn find_by_unique_id<'e>(
    db: impl PgExecutor<'e>,
    unique_id: &str,
) -> AppResult<Option<UserRow>> {
    find_where(db, "u.unique_id", unique_id).await
}

/// Emails are matched case-insensitively, so `Ann@x.com` cannot register twice.
pub async fn find_by_email<'e>(db: impl PgExecutor<'e>, email: &str) -> AppResult<Option<UserRow>> {
    find_where(db, "lower(u.email)", &email.to_lowercase()).await
}

pub async fn find_by_verification_token(db: &PgPool, hash: &str) -> AppResult<Option<UserRow>> {
    find_where(db, "u.verification_token", hash).await
}

pub async fn find_by_password_reset_token(db: &PgPool, hash: &str) -> AppResult<Option<UserRow>> {
    find_where(db, "u.password_reset_token", hash).await
}

pub async fn require_by_unique_id(db: &PgPool, unique_id: &str) -> AppResult<UserRow> {
    find_by_unique_id(db, unique_id)
        .await?
        .ok_or_else(|| AppError::not_found("User", unique_id))
}

pub struct NewUser<'a> {
    pub email: &'a str,
    pub password_hash: &'a str,
    pub first_name: &'a str,
    pub last_name: &'a str,
    pub role_id: i32,
    pub is_active: bool,
    pub email_verified_at: Option<Timestamp>,
    pub verification_token: Option<&'a str>,
    pub verification_expires_at: Option<Timestamp>,
    pub created_by: Option<i32>,
}

pub async fn insert<'e>(db: impl PgExecutor<'e>, user: NewUser<'_>) -> AppResult<i32> {
    let now = Timestamp::now();
    let id = sqlx::query_scalar(
        "INSERT INTO users (unique_id, email, password, first_name, last_name, role_id, is_active, \
         email_verified_at, verification_token, verification_expires_at, created_by_id, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) RETURNING id",
    )
    .bind(new_unique_id())
    .bind(user.email)
    .bind(user.password_hash)
    .bind(user.first_name)
    .bind(user.last_name)
    .bind(user.role_id)
    .bind(user.is_active)
    .bind(user.email_verified_at)
    .bind(user.verification_token)
    .bind(user.verification_expires_at)
    .bind(user.created_by)
    .bind(now)
    .fetch_one(db)
    .await?;
    Ok(id)
}

pub async fn find_by_id<'e>(db: impl PgExecutor<'e>, id: i32) -> AppResult<UserRow> {
    Ok(
        sqlx::query_as::<_, UserRow>(AssertSqlSafe(format!("{SELECT_USER} WHERE u.id = $1")))
            .bind(id)
            .fetch_one(db)
            .await?,
    )
}

fn push_list_where(qb: &mut QueryBuilder<Postgres>, filter: &UserFilterInput) {
    let mut f = Filter::audited(qb, "u");
    f.base(&filter.base())
        .contains("email", filter.email.as_deref())
        .contains("first_name", filter.first_name.as_deref())
        .contains("last_name", filter.last_name.as_deref());
    if let Some(role) = &filter.role {
        f.query().push(" AND r.name = ").push_bind(role.as_str());
    }
}

pub async fn list(
    db: &PgPool,
    filter: &UserFilterInput,
    order: UserOrderInput,
    page: Page,
) -> AppResult<Paginated<UserRow>> {
    let mut select = QueryBuilder::new(SELECT_USER);
    push_list_where(&mut select, filter);
    let dir = order.direction.sql();
    select.push(format_args!(
        " ORDER BY u.{} {dir}, u.id {dir}",
        order.field.column()
    ));
    page.push_limit(&mut select);

    let mut count =
        QueryBuilder::new("SELECT count(*) FROM users u JOIN roles r ON r.id = u.role_id");
    push_list_where(&mut count, filter);

    let (rows, total) = tokio::try_join!(
        select.build_query_as::<UserRow>().fetch_all(db),
        count.build_query_scalar::<i64>().fetch_one(db),
    )?;
    Ok(page.wrap(rows, total))
}

/// Replaces a user's direct permission grants with `names`.
pub async fn set_permissions(
    tx: &mut sqlx::PgConnection,
    user_id: i32,
    names: &[String],
) -> AppResult<()> {
    sqlx::query(r#"DELETE FROM "_UserPermissions" WHERE "B" = $1"#)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"INSERT INTO "_UserPermissions" ("A", "B")
           SELECT id, $1 FROM permissions WHERE name = ANY($2) AND is_deleted = false"#,
    )
    .bind(user_id)
    .bind(names)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Accounts that never verified their email within the window are removed.
pub async fn delete_unverified_expired(db: &PgPool) -> AppResult<u64> {
    let done = sqlx::query(
        "DELETE FROM users WHERE email_verified_at IS NULL AND verification_expires_at < $1",
    )
    .bind(Timestamp::now())
    .execute(db)
    .await?;
    Ok(done.rows_affected())
}

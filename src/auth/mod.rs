pub mod google;
pub mod rest;
pub mod secrets;
pub mod sessions;
pub mod tokens;

use std::time::Duration;

use async_graphql::{Context, InputObject, Object};
use axum::extract::FromRequestParts;
use axum::http::{HeaderMap, header, request::Parts};
use serde::Serialize;

use crate::app::{AppState, ClientInfo};
use crate::common::Timestamp;
use crate::error::{AppError, AppResult, ErrorCode, Message, Validation};
use crate::graphql::CtxExt;
use crate::mail::MailJob;
use crate::message_response;
use crate::notifications::{self, NotificationType, Notify};
use crate::permissions::DEFAULT_ROLE_NAME;
use crate::rate_limit::Tier;
use crate::roles::require_by_name;
use crate::users::{self, UserEntity, UserRow, repo};
use crate::validate;

use sessions::SessionEntity;
use tokens::TokenError;

const VERIFICATION_WINDOW: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const PASSWORD_RESET_WINDOW: Duration = Duration::from_secs(60 * 60);
const MAX_LOGIN_ATTEMPTS: i32 = 5;
const LOCKOUT: Duration = Duration::from_secs(15 * 60);

/// The signed-in user, as the access token's subject resolves today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentUser {
    pub id: i32,
    pub unique_id: String,
    pub email: String,
    pub role: String,
    pub preferred_locale: String,
    pub tenant_id: Option<String>,
}

impl From<&UserRow> for CurrentUser {
    fn from(row: &UserRow) -> Self {
        Self {
            id: row.id,
            unique_id: row.unique_id.clone(),
            email: row.email.clone(),
            role: row.role_name.clone(),
            preferred_locale: row.preferred_locale.clone(),
            tenant_id: row.tenant_id.clone(),
        }
    }
}

/// Who is calling. A bad token does not fail the request outright: public
/// operations still run, and protected ones say why the token was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Auth {
    Anonymous,
    User(CurrentUser),
    Rejected(&'static str),
}

impl Auth {
    pub async fn from_headers(state: &AppState, headers: &HeaderMap) -> Self {
        match bearer_token(headers) {
            Some(token) => Self::from_token(state, token).await,
            None => Self::Anonymous,
        }
    }

    pub async fn from_token(state: &AppState, token: &str) -> Self {
        let claims = match tokens::verify(&state.config.jwt_access, token) {
            Ok(claims) => claims,
            Err(TokenError::Expired) => return Self::Rejected("errors.access_token_expired"),
            Err(TokenError::Invalid) => return Self::Rejected("errors.access_token_invalid"),
        };
        match repo::find_by_unique_id(&state.db, &claims.sub).await {
            Ok(Some(user)) if user.is_active => {
                crate::request::set_user(&user.unique_id);
                Self::User(CurrentUser::from(&user))
            }
            Ok(_) => Self::Rejected("errors.account_unavailable"),
            Err(err) => {
                tracing::error!(error = %err, "could not load the token's user");
                Self::Rejected("errors.UNAUTHENTICATED")
            }
        }
    }

    pub fn user(&self) -> AppResult<&CurrentUser> {
        match self {
            Self::User(user) => Ok(user),
            Self::Anonymous => Err(AppError::unauthenticated().message("errors.UNAUTHENTICATED")),
            Self::Rejected(key) => Err(AppError::unauthenticated().message(*key)),
        }
    }
}

/// `Authorization: Bearer <token>`, scheme matched case-insensitively.
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty()).then(|| token.trim())
}

/// REST extractor for routes that need a signed-in user.
pub struct AuthUser(pub CurrentUser);

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> AppResult<Self> {
        Auth::from_headers(state, &parts.headers)
            .await
            .user()
            .cloned()
            .map(Self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuthTokens {
    pub access_token: String,
    #[serde(skip)]
    pub refresh_token: String,
}

fn later(duration: Duration) -> Timestamp {
    Timestamp::from(chrono::Utc::now() + duration)
}

pub struct Registration<'a> {
    pub email: &'a str,
    pub password: &'a str,
    pub first_name: &'a str,
    pub last_name: &'a str,
}

pub fn validate_registration(r: &Registration<'_>) -> AppResult<()> {
    let mut v = Validation::new();
    v.check("email", validate::is_email(r.email), "isEmail");
    validate::min_length(&mut v, "password", r.password, 8);
    v.finish()
}

/// Creates an inactive account and emails a verification link valid for 7 days.
pub async fn register(state: &AppState, r: Registration<'_>) -> AppResult<UserEntity> {
    validate_registration(&r)?;
    let db = &state.db;
    if repo::find_by_email(db, r.email).await?.is_some() {
        return Err(users::email_in_use());
    }
    let role = require_by_name(db, DEFAULT_ROLE_NAME).await?;
    let token = secrets::random_token();
    let hash = secrets::hash_password(r.password).await?;

    let id = repo::insert(
        db,
        repo::NewUser {
            email: r.email.trim(),
            password_hash: &hash,
            first_name: r.first_name,
            last_name: r.last_name,
            role_id: role.id,
            is_active: false,
            email_verified_at: None,
            verification_token: Some(&secrets::sha256_hex(&token)),
            verification_expires_at: Some(later(VERIFICATION_WINDOW)),
            created_by: None,
        },
    )
    .await?;
    let user = repo::find_by_id(db, id).await?;
    state
        .mail
        .push(MailJob::VerificationEmail {
            email: user.email.clone(),
            first_name: user.first_name.clone(),
            token,
            locale: user.preferred_locale.clone(),
        })
        .await?;
    tracing::info!("Registered: {}", user.email);
    Ok(user.into())
}

fn invalid_token() -> AppError {
    AppError::bad_input("errors.invalid_token").field("token", Message::new("errors.invalid_token"))
}

fn is_live(expires_at: Option<Timestamp>) -> bool {
    expires_at.is_some_and(|at| at > Timestamp::now())
}

pub async fn verify_email(state: &AppState, token: &str) -> AppResult<UserEntity> {
    let db = &state.db;
    let user = repo::find_by_verification_token(db, &secrets::sha256_hex(token))
        .await?
        .filter(|u| is_live(u.verification_expires_at))
        .ok_or_else(invalid_token)?;

    mark_verified(db, user.id).await?;
    tracing::info!("Email verified: {}", user.email);
    welcome(state, &user).await;
    Ok(repo::find_by_id(db, user.id).await?.into())
}

async fn mark_verified(db: &sqlx::PgPool, id: i32) -> AppResult<()> {
    crate::common::Update::new("users", None)
        .set("email_verified_at", Timestamp::now())
        .set("is_active", true)
        .set_raw("verification_token = NULL, verification_expires_at = NULL")
        .by_id(db, id)
        .await?;
    Ok(())
}

async fn welcome(state: &AppState, user: &UserRow) {
    notifications::notify(
        state,
        user.id,
        Notify {
            kind: NotificationType::Success,
            title_key: "notifications.welcome_title".into(),
            message_key: "notifications.welcome_message".into(),
            params: Some(serde_json::json!({ "firstName": user.first_name })),
            link: None,
        },
    )
    .await;
}

fn locked(minutes: i64) -> AppError {
    AppError::unauthenticated()
        .message("errors.account_locked")
        .arg("minutes", minutes)
        .details(serde_json::json!({ "retryAfterMinutes": minutes }))
}

pub async fn login(
    state: &AppState,
    email: &str,
    password: &str,
    client: &ClientInfo,
) -> AppResult<AuthTokens> {
    let db = &state.db;
    let user = repo::find_by_email(db, email).await?;

    if let Some(until) = user.as_ref().and_then(|u| u.locked_until) {
        let remaining = until.utc() - chrono::Utc::now();
        if remaining > chrono::TimeDelta::zero() {
            tracing::warn!("Login blocked (locked): {email}");
            return Err(locked((remaining.num_seconds() + 59) / 60));
        }
    }

    let password_ok = match &user {
        Some(u) => secrets::verify_password(password, &u.password).await?,
        None => false,
    };
    let Some(user) = user.filter(|_| password_ok) else {
        return Err(failed_login(state, email).await?);
    };

    if user.email_verified_at.is_none() {
        tracing::warn!("Login blocked (unverified): {email}");
        return Err(AppError::unauthenticated().message("errors.email_not_verified"));
    }
    if !user.is_active {
        tracing::warn!("Login blocked (deactivated): {email}");
        return Err(AppError::unauthenticated().message("errors.account_unavailable"));
    }
    if user.failed_login_attempts > 0 || user.locked_until.is_some() {
        crate::common::Update::new("users", None)
            .set("failed_login_attempts", 0)
            .set_raw("locked_until = NULL")
            .by_id(db, user.id)
            .await?;
    }
    tracing::info!("Login: {} [{}]", user.email, user.role_name);
    issue_tokens(state, &user, client).await
}

/// Counts the failure against the account, locking it after too many.
async fn failed_login(state: &AppState, email: &str) -> AppResult<AppError> {
    let attempts: Option<(i32, i32)> = sqlx::query_as(
        "UPDATE users SET failed_login_attempts = failed_login_attempts + 1, updated_at = $1 \
         WHERE lower(email) = $2 AND is_deleted = false RETURNING id, failed_login_attempts",
    )
    .bind(Timestamp::now())
    .bind(email.to_lowercase())
    .fetch_optional(&state.db)
    .await?;

    if let Some((id, count)) = attempts
        && count >= MAX_LOGIN_ATTEMPTS
    {
        sqlx::query("UPDATE users SET locked_until = $1 WHERE id = $2")
            .bind(later(LOCKOUT))
            .bind(id)
            .execute(&state.db)
            .await?;
        tracing::warn!("Account locked after {MAX_LOGIN_ATTEMPTS} failed attempts: {email}");
        return Ok(locked(i64::try_from(LOCKOUT.as_secs() / 60).unwrap_or(15)));
    }
    tracing::warn!("Login failed: {email}");
    Ok(AppError::unauthenticated().message("errors.invalid_credentials"))
}

pub async fn issue_tokens(
    state: &AppState,
    user: &UserRow,
    client: &ClientInfo,
) -> AppResult<AuthTokens> {
    let config = &state.config;
    let sid = sessions::create(
        &state.db,
        user.id,
        later(config.jwt_refresh.expires_in),
        client.user_agent.as_deref(),
        client.ip.as_deref(),
    )
    .await?;
    let sign = |jwt| tokens::sign(jwt, &user.unique_id, &user.email, &user.role_name, &sid);
    Ok(AuthTokens {
        access_token: sign(&config.jwt_access)?,
        refresh_token: sign(&config.jwt_refresh)?,
    })
}

fn invalid_refresh_token() -> AppError {
    AppError::unauthenticated().message("errors.invalid_refresh_token")
}

/// Rotates the session: the old refresh token stops working.
pub async fn refresh(
    state: &AppState,
    refresh_token: &str,
    client: &ClientInfo,
) -> AppResult<AuthTokens> {
    let claims = tokens::verify(&state.config.jwt_refresh, refresh_token)
        .map_err(|_| invalid_refresh_token())?;
    let db = &state.db;
    let session = sessions::find_active(db, &claims.sid)
        .await?
        .ok_or_else(|| AppError::unauthenticated().message("errors.session_expired"))?;
    let user = repo::find_by_unique_id(db, &claims.sub)
        .await?
        .filter(|u| u.is_active && u.id == session.user_id)
        .ok_or_else(|| AppError::unauthenticated().message("errors.user_not_found"))?;

    sessions::revoke(db, &session.unique_id).await?;
    issue_tokens(state, &user, client).await
}

/// Idempotent: an invalid or already revoked token is not an error.
pub async fn logout(state: &AppState, refresh_token: &str) -> AppResult<()> {
    if let Ok(claims) = tokens::verify(&state.config.jwt_refresh, refresh_token) {
        sessions::revoke(&state.db, &claims.sid).await?;
    }
    Ok(())
}

/// Never reveals whether the address has an account.
pub async fn forgot_password(state: &AppState, email: &str) -> AppResult<()> {
    let mut v = Validation::new();
    v.check("email", validate::is_email(email), "isEmail");
    v.finish()?;

    let Some(user) = repo::find_by_email(&state.db, email)
        .await?
        .filter(|u| u.is_active)
    else {
        return Ok(());
    };
    let token = secrets::random_token();
    crate::common::Update::new("users", None)
        .set("password_reset_token", secrets::sha256_hex(&token))
        .set("password_reset_expires_at", later(PASSWORD_RESET_WINDOW))
        .by_id(&state.db, user.id)
        .await?;
    state
        .mail
        .push(MailJob::PasswordResetEmail {
            email: user.email.clone(),
            first_name: user.first_name,
            token,
            locale: user.preferred_locale,
        })
        .await?;
    tracing::info!("Password reset initiated: {}", user.email);
    Ok(())
}

fn validate_new_password(field: &str, password: &str) -> AppResult<()> {
    let mut v = Validation::new();
    validate::min_length(&mut v, field, password, 8);
    v.finish()
}

fn same_password(field: &str) -> AppError {
    AppError::bad_input("errors.password_same_as_current")
        .field(field, Message::new("errors.password_same_as_current"))
}

/// Sets the new password and signs the account out everywhere.
pub async fn reset_password(state: &AppState, token: &str, password: &str) -> AppResult<()> {
    validate_new_password("password", password)?;
    let db = &state.db;
    let user = repo::find_by_password_reset_token(db, &secrets::sha256_hex(token))
        .await?
        .filter(|u| is_live(u.password_reset_expires_at))
        .ok_or_else(invalid_token)?;
    if secrets::verify_password(password, &user.password).await? {
        return Err(same_password("password"));
    }

    let hash = secrets::hash_password(password).await?;
    crate::common::Update::new("users", None)
        .set("password", hash)
        .set_raw("password_reset_token = NULL, password_reset_expires_at = NULL")
        .by_id(db, user.id)
        .await?;
    sessions::revoke_all_for_user(db, user.id).await?;
    tracing::info!("Password reset complete: {}", user.email);
    Ok(())
}

pub async fn resend_verification(state: &AppState, email: &str) -> AppResult<()> {
    let mut v = Validation::new();
    v.check("email", validate::is_email(email), "isEmail");
    v.finish()?;

    let Some(user) = repo::find_by_email(&state.db, email)
        .await?
        .filter(|u| u.email_verified_at.is_none())
    else {
        return Ok(());
    };
    let token = secrets::random_token();
    crate::common::Update::new("users", None)
        .set("verification_token", secrets::sha256_hex(&token))
        .set("verification_expires_at", later(VERIFICATION_WINDOW))
        .by_id(&state.db, user.id)
        .await?;
    state
        .mail
        .push(MailJob::VerificationEmail {
            email: user.email,
            first_name: user.first_name,
            token,
            locale: user.preferred_locale,
        })
        .await
}

pub async fn change_password(
    state: &AppState,
    current: &CurrentUser,
    current_password: &str,
    new_password: &str,
) -> AppResult<()> {
    validate_new_password("newPassword", new_password)?;
    let db = &state.db;
    let user = repo::find_by_unique_id(db, &current.unique_id)
        .await?
        .ok_or_else(|| AppError::unauthenticated().message("errors.user_not_found"))?;

    if !secrets::verify_password(current_password, &user.password).await? {
        tracing::warn!(
            "Password change failed (wrong current password): {}",
            user.email
        );
        return Err(AppError::unauthenticated()
            .message("errors.current_password_incorrect")
            .field(
                "currentPassword",
                Message::new("errors.current_password_incorrect"),
            ));
    }
    if secrets::verify_password(new_password, &user.password).await? {
        return Err(same_password("newPassword"));
    }
    let hash = secrets::hash_password(new_password).await?;
    crate::common::Update::new("users", Some(user.id))
        .set("password", hash)
        .by_id(db, user.id)
        .await?;
    tracing::info!("Password changed: {}", user.email);
    Ok(())
}

pub async fn revoke_session(state: &AppState, user_id: i32, unique_id: &str) -> AppResult<()> {
    if sessions::revoke_for_user(&state.db, user_id, unique_id).await? {
        Ok(())
    } else {
        Err(AppError::new(ErrorCode::BadUserInput)
            .message("errors.session_not_found")
            .details(serde_json::json!({ "resource": "Session", "uniqueId": unique_id })))
    }
}

/// Signs in, or signs up, an identity a provider has already verified.
/// The lockout counters are left alone: no password is involved.
pub async fn oauth_login(
    state: &AppState,
    profile: &google::OAuthProfile,
    client: &ClientInfo,
) -> AppResult<AuthTokens> {
    let db = &state.db;
    let user = match repo::find_by_email(db, &profile.email).await? {
        Some(user) if user.email_verified_at.is_some() && !user.is_active => {
            tracing::warn!("OAuth login blocked (inactive): {}", profile.email);
            return Err(AppError::unauthenticated().message("errors.account_unavailable"));
        }
        Some(user) if user.email_verified_at.is_none() => {
            mark_verified(db, user.id).await?;
            repo::find_by_id(db, user.id).await?
        }
        Some(user) => user,
        None => {
            if !profile.email_verified {
                return Err(AppError::unauthenticated().message("errors.oauth_failed"));
            }
            let role = require_by_name(db, DEFAULT_ROLE_NAME).await?;
            let hash = secrets::hash_password(&secrets::random_token()).await?;
            let id = repo::insert(
                db,
                repo::NewUser {
                    email: &profile.email,
                    password_hash: &hash,
                    first_name: &profile.first_name,
                    last_name: &profile.last_name,
                    role_id: role.id,
                    is_active: true,
                    email_verified_at: Some(Timestamp::now()),
                    verification_token: None,
                    verification_expires_at: None,
                    created_by: None,
                },
            )
            .await?;
            let user = repo::find_by_id(db, id).await?;
            tracing::info!("Registered via OAuth: {}", user.email);
            welcome(state, &user).await;
            user
        }
    };
    tracing::info!("OAuth login: {} [{}]", user.email, user.role_name);
    issue_tokens(state, &user, client).await
}

#[derive(InputObject, Debug, Clone)]
pub struct RegisterUserInput {
    pub first_name: String,
    pub last_name: String,
    pub email: String,
    pub password: String,
}

message_response!(ChangePasswordResponse);

#[derive(Default)]
pub struct AuthQuery;

#[Object]
impl AuthQuery {
    async fn my_sessions(&self, ctx: &Context<'_>) -> AppResult<Vec<SessionEntity>> {
        ctx.rate_limit(Tier::List, "sessions", None).await?;
        let user = ctx.user()?;
        sessions::list_active_for_user(&ctx.state().db, user.id).await
    }
}

#[derive(Default)]
pub struct AuthMutation;

#[Object]
impl AuthMutation {
    async fn register_user(
        &self,
        ctx: &Context<'_>,
        register_user_input: RegisterUserInput,
    ) -> AppResult<UserEntity> {
        ctx.rate_limit(Tier::Strict, "register", Some(&register_user_input.email))
            .await?;
        let input = register_user_input;
        register(
            ctx.state(),
            Registration {
                email: &input.email,
                password: &input.password,
                first_name: &input.first_name,
                last_name: &input.last_name,
            },
        )
        .await
    }

    async fn verify_email(&self, ctx: &Context<'_>, token: String) -> AppResult<UserEntity> {
        ctx.rate_limit(Tier::Strict, "verify-email", None).await?;
        verify_email(ctx.state(), &token).await
    }

    async fn forgot_password(&self, ctx: &Context<'_>, email: String) -> AppResult<bool> {
        ctx.rate_limit(Tier::Strict, "forgot-password", Some(&email))
            .await?;
        forgot_password(ctx.state(), &email).await?;
        Ok(true)
    }

    async fn reset_password(
        &self,
        ctx: &Context<'_>,
        token: String,
        password: String,
    ) -> AppResult<bool> {
        ctx.rate_limit(Tier::Strict, "reset-password", None).await?;
        reset_password(ctx.state(), &token, &password).await?;
        Ok(true)
    }

    async fn resend_verification(&self, ctx: &Context<'_>, email: String) -> AppResult<bool> {
        ctx.rate_limit(Tier::Strict, "resend-verification", Some(&email))
            .await?;
        resend_verification(ctx.state(), &email).await?;
        Ok(true)
    }

    async fn change_password(
        &self,
        ctx: &Context<'_>,
        current_password: String,
        new_password: String,
    ) -> AppResult<ChangePasswordResponse> {
        ctx.rate_limit(Tier::Strict, "change-password", None)
            .await?;
        let user = ctx.user()?;
        change_password(ctx.state(), user, &current_password, &new_password).await?;
        Ok(ChangePasswordResponse {
            message: ctx.t("success.UPDATE_PASSWORD"),
        })
    }

    async fn revoke_session(&self, ctx: &Context<'_>, unique_id: String) -> AppResult<bool> {
        let user = ctx.user()?;
        revoke_session(ctx.state(), user.id, &unique_id).await?;
        Ok(true)
    }
}

/// Removes accounts that were never verified within their window.
pub async fn remove_unverified_accounts(state: &AppState) -> AppResult<u64> {
    let count = repo::delete_unverified_expired(&state.db).await?;
    if count > 0 {
        tracing::info!("Deleted {count} unverified account(s) past the 7-day verification window");
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_bearer_tokens() {
        let mut headers = HeaderMap::new();
        assert_eq!(bearer_token(&headers), None);
        headers.insert(header::AUTHORIZATION, "Bearer abc.def".parse().unwrap());
        assert_eq!(bearer_token(&headers), Some("abc.def"));
        headers.insert(header::AUTHORIZATION, "bearer xyz".parse().unwrap());
        assert_eq!(bearer_token(&headers), Some("xyz"));
        headers.insert(header::AUTHORIZATION, "Basic abc".parse().unwrap());
        assert_eq!(bearer_token(&headers), None);
        headers.insert(header::AUTHORIZATION, "Bearer ".parse().unwrap());
        assert_eq!(bearer_token(&headers), None);
    }

    #[test]
    fn explains_why_a_request_is_unauthenticated() {
        assert_eq!(
            Auth::Anonymous.user().unwrap_err().message.key,
            "errors.UNAUTHENTICATED"
        );
        assert_eq!(
            Auth::Rejected("errors.access_token_expired")
                .user()
                .unwrap_err()
                .message
                .key,
            "errors.access_token_expired"
        );
    }
}

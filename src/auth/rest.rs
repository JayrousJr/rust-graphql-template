use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use axum_extra::extract::CookieJar;
use axum_extra::extract::cookie::{Cookie, SameSite as CookieSameSite};
use serde::Deserialize;

use crate::app::{AppState, ClientInfo};
use crate::config::SameSite;
use crate::error::{AppError, AppResult, ErrorCode};
use crate::rate_limit::{Tier, limited};
use crate::rest::{Body, Locale, message};

use super::{AuthTokens, AuthUser, Registration, sessions};

pub const REFRESH_COOKIE: &str = "refresh_token";
const OAUTH_STATE_COOKIE: &str = "oauth_state";

/// Action names match the GraphQL mutations, so both share one counter.
pub fn routes(state: &AppState) -> Router<AppState> {
    let strict = |route, action| limited(route, state, Tier::Strict, action);
    Router::new()
        .route("/register", strict(post(register), "register"))
        .route("/google", get(google_start))
        .route("/google/callback", get(google_callback))
        .route("/verify-email", strict(post(verify_email), "verify-email"))
        .route(
            "/resend-verification",
            strict(post(resend_verification), "resend-verification"),
        )
        .route(
            "/forgot-password",
            strict(post(forgot_password), "forgot-password"),
        )
        .route(
            "/reset-password",
            strict(post(reset_password), "reset-password"),
        )
        .route(
            "/change-password",
            strict(post(change_password), "change-password"),
        )
        .route(
            "/sessions",
            limited(get(list_sessions), state, Tier::List, "sessions"),
        )
        .route("/sessions/{unique_id}", delete(revoke_session))
        .route("/login", strict(post(login), "login"))
        .route("/refresh", strict(post(refresh), "refresh"))
        .route("/logout", post(logout))
        .route("/logout-all", post(logout_all))
}

/// The refresh token lives in an HttpOnly cookie scoped to the auth routes,
/// out of reach of page scripts; SameSite keeps other sites from using it.
fn refresh_cookie(state: &AppState, token: String) -> Cookie<'static> {
    let config = &state.config;
    let same_site = match config.cookie_same_site {
        SameSite::Strict => CookieSameSite::Strict,
        SameSite::Lax => CookieSameSite::Lax,
        SameSite::None => CookieSameSite::None,
    };
    let max_age = cookie::time::Duration::seconds(
        i64::try_from(config.jwt_refresh.expires_in.as_secs()).unwrap_or(i64::MAX),
    );
    Cookie::build((REFRESH_COOKIE, token))
        .http_only(true)
        .secure(config.is_production())
        .same_site(same_site)
        .path(auth_path(state))
        .max_age(max_age)
        .build()
}

fn auth_path(state: &AppState) -> String {
    format!("{}/auth", state.config.prefix_path())
}

fn with_tokens(
    state: &AppState,
    jar: CookieJar,
    tokens: AuthTokens,
) -> (CookieJar, Json<AuthTokens>) {
    let jar = jar.add(refresh_cookie(state, tokens.refresh_token.clone()));
    (jar, Json(tokens))
}

fn clear_refresh_cookie(state: &AppState, jar: CookieJar) -> CookieJar {
    jar.remove(Cookie::build(REFRESH_COOKIE).path(auth_path(state)).build())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RegisterDto {
    email: String,
    password: String,
    first_name: String,
    last_name: String,
}

async fn register(
    State(state): State<AppState>,
    locale: Locale,
    Body(dto): Body<RegisterDto>,
) -> AppResult<(StatusCode, Json<serde_json::Value>)> {
    super::register(
        &state,
        Registration {
            email: &dto.email,
            password: &dto.password,
            first_name: &dto.first_name,
            last_name: &dto.last_name,
        },
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        message(&state, &locale, "success.REGISTER"),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenDto {
    token: String,
}

async fn verify_email(
    State(state): State<AppState>,
    Body(dto): Body<TokenDto>,
) -> AppResult<Response> {
    let user = super::verify_email(&state, &dto.token).await?;
    Ok(Json(user).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmailDto {
    email: String,
}

async fn resend_verification(
    State(state): State<AppState>,
    Body(dto): Body<EmailDto>,
) -> AppResult<StatusCode> {
    super::resend_verification(&state, &dto.email).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn forgot_password(
    State(state): State<AppState>,
    Body(dto): Body<EmailDto>,
) -> AppResult<StatusCode> {
    super::forgot_password(&state, &dto.email).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetPasswordDto {
    token: String,
    password: String,
}

async fn reset_password(
    State(state): State<AppState>,
    Body(dto): Body<ResetPasswordDto>,
) -> AppResult<StatusCode> {
    super::reset_password(&state, &dto.token, &dto.password).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ChangePasswordDto {
    current_password: String,
    new_password: String,
}

async fn change_password(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Body(dto): Body<ChangePasswordDto>,
) -> AppResult<StatusCode> {
    super::change_password(&state, &user, &dto.current_password, &dto.new_password).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_sessions(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> AppResult<Json<Vec<sessions::SessionEntity>>> {
    Ok(Json(
        sessions::list_active_for_user(&state.db, user.id).await?,
    ))
}

async fn revoke_session(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(unique_id): Path<String>,
) -> AppResult<StatusCode> {
    super::revoke_session(&state, user.id, &unique_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginDto {
    email: String,
    password: String,
}

async fn login(
    State(state): State<AppState>,
    client: ClientInfo,
    jar: CookieJar,
    Body(dto): Body<LoginDto>,
) -> AppResult<(CookieJar, Json<AuthTokens>)> {
    let mut v = crate::error::Validation::new();
    v.check("email", crate::validate::is_email(&dto.email), "isEmail");
    v.finish()?;
    let tokens = super::login(&state, &dto.email, &dto.password, &client).await?;
    Ok(with_tokens(&state, jar, tokens))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RefreshDto {
    refresh_token: Option<String>,
}

/// The cookie first (browsers), the body for clients without cookies.
fn read_refresh_token(jar: &CookieJar, dto: RefreshDto) -> Option<String> {
    jar.get(REFRESH_COOKIE)
        .map(|c| c.value().to_owned())
        .or(dto.refresh_token)
}

async fn refresh(
    State(state): State<AppState>,
    client: ClientInfo,
    jar: CookieJar,
    Body(dto): Body<RefreshDto>,
) -> AppResult<(CookieJar, Json<AuthTokens>)> {
    let token = read_refresh_token(&jar, dto)
        .ok_or_else(|| AppError::unauthenticated().message("errors.invalid_refresh_token"))?;
    let tokens = super::refresh(&state, &token, &client).await?;
    Ok(with_tokens(&state, jar, tokens))
}

async fn logout(
    State(state): State<AppState>,
    jar: CookieJar,
    Body(dto): Body<RefreshDto>,
) -> AppResult<(StatusCode, CookieJar)> {
    if let Some(token) = read_refresh_token(&jar, dto) {
        super::logout(&state, &token).await?;
    }
    Ok((StatusCode::NO_CONTENT, clear_refresh_cookie(&state, jar)))
}

async fn logout_all(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    jar: CookieJar,
) -> AppResult<(StatusCode, CookieJar)> {
    sessions::revoke_all_for_user(&state.db, user.id).await?;
    Ok((StatusCode::NO_CONTENT, clear_refresh_cookie(&state, jar)))
}

fn google(state: &AppState) -> AppResult<&super::google::GoogleOauth> {
    state
        .google
        .as_ref()
        .ok_or_else(|| AppError::new(ErrorCode::NotFound).message("errors.oauth_not_configured"))
}

/// Sets a short-lived state cookie against CSRF and sends the browser to
/// Google's consent screen. 404 unless GOOGLE_CLIENT_ID/SECRET are set.
async fn google_start(
    State(state): State<AppState>,
    jar: CookieJar,
) -> AppResult<(CookieJar, Redirect)> {
    let google = google(&state)?;
    let nonce = super::secrets::random_token()[..32].to_owned();
    let cookie = Cookie::build((OAUTH_STATE_COOKIE, nonce.clone()))
        .http_only(true)
        .same_site(CookieSameSite::Lax)
        .path("/")
        .max_age(cookie::time::Duration::minutes(10))
        .build();
    Ok((jar.add(cookie), Redirect::to(&google.auth_url(&nonce))))
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// Exchanges the code and hands the access token to the SPA in the URL
/// fragment, which never reaches server logs or Referer headers.
async fn google_callback(
    State(state): State<AppState>,
    client: ClientInfo,
    jar: CookieJar,
    Query(query): Query<CallbackQuery>,
) -> AppResult<(CookieJar, Redirect)> {
    let google = google(&state)?.clone();
    let callback = format!(
        "{}/auth/callback",
        state.config.frontend_url.trim_end_matches('/')
    );
    let expected = jar.get(OAUTH_STATE_COOKIE).map(|c| c.value().to_owned());
    let jar = jar.remove(Cookie::build(OAUTH_STATE_COOKIE).path("/").build());
    let failed = |jar| (jar, Redirect::to(&format!("{callback}#error=oauth_failed")));

    let code = match (&query.error, query.code, query.state, expected) {
        (None, Some(code), Some(given), Some(expected)) if given == expected => code,
        _ => return Ok(failed(jar)),
    };

    let tokens = match google.exchange_code(&state.http, &code).await {
        Ok(profile) => super::oauth_login(&state, &profile, &client).await,
        Err(err) => Err(err),
    };
    match tokens {
        Ok(tokens) => {
            let jar = jar.add(refresh_cookie(&state, tokens.refresh_token));
            let fragment = format!(
                "accessToken={}",
                super::google::urlencode(&tokens.access_token)
            );
            Ok((jar, Redirect::to(&format!("{callback}#{fragment}"))))
        }
        Err(err) => {
            tracing::warn!(error = %err, "Google sign-in failed");
            Ok(failed(jar))
        }
    }
}

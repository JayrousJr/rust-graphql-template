use std::cmp::Ordering;
use std::collections::HashMap;

use async_graphql::{Context, Enum, Object, SimpleObject};
use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use serde_json::json;

use crate::AppState;
use crate::error::{AppError, AppResult, Validation};
use crate::graphql::CtxExt;

#[derive(Enum, Serialize, Debug, Clone, Copy, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum ClientPlatform {
    Ios,
    Android,
    Web,
}

impl ClientPlatform {
    pub const ALL: [Self; 3] = [Self::Ios, Self::Android, Self::Web];

    /// The name used in env vars and accepted, in any case, by the REST route.
    pub fn name(self) -> &'static str {
        match self {
            Self::Ios => "IOS",
            Self::Android => "ANDROID",
            Self::Web => "WEB",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|p| p.name().eq_ignore_ascii_case(raw))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppVersionPolicy {
    pub minimum: Option<String>,
    pub latest: Option<String>,
    pub store_url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppVersions {
    pub ios: AppVersionPolicy,
    pub android: AppVersionPolicy,
    pub web: AppVersionPolicy,
}

impl AppVersions {
    pub fn get(&self, platform: ClientPlatform) -> &AppVersionPolicy {
        match platform {
            ClientPlatform::Ios => &self.ios,
            ClientPlatform::Android => &self.android,
            ClientPlatform::Web => &self.web,
        }
    }

    pub fn get_mut(&mut self, platform: ClientPlatform) -> &mut AppVersionPolicy {
        match platform {
            ClientPlatform::Ios => &mut self.ios,
            ClientPlatform::Android => &mut self.android,
            ClientPlatform::Web => &mut self.web,
        }
    }
}

/// MAJOR[.MINOR[.PATCH[.BUILD]]], each part a number of at most 9 digits.
pub fn parse_version(version: &str) -> Option<Vec<u32>> {
    let parts = version
        .split('.')
        .map(|part| {
            let digits =
                !part.is_empty() && part.len() <= 9 && part.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| part.parse().ok()).flatten()
        })
        .collect::<Option<Vec<u32>>>()?;
    (parts.len() <= 4).then_some(parts)
}

/// Missing parts count as 0, so 2 and 2.0.0 are the same version.
pub fn compare_versions(a: &[u32], b: &[u32]) -> Ordering {
    (0..a.len().max(b.len()))
        .map(|i| a.get(i).unwrap_or(&0).cmp(b.get(i).unwrap_or(&0)))
        .find(|o| o.is_ne())
        .unwrap_or(Ordering::Equal)
}

#[derive(SimpleObject, Serialize, Debug, Clone, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AppVersionStatus {
    pub platform: ClientPlatform,
    /// The version the client reported
    pub current_version: String,
    /// Oldest version still allowed to run
    pub minimum_version: Option<String>,
    pub latest_version: Option<String>,
    /// The client is older than minimumVersion and must update before it can be used
    pub hard_update: bool,
    /// A newer version is available; the client may offer to update and carry on
    pub soft_update: bool,
    pub store_url: Option<String>,
}

pub fn check(
    versions: &AppVersions,
    platform: ClientPlatform,
    version: &str,
) -> AppResult<AppVersionStatus> {
    let version = version.trim();
    let current = parse_version(version).ok_or_else(|| {
        AppError::bad_input("errors.invalid_app_version")
            .arg("version", version)
            .details(json!({ "version": version, "expectedFormat": "MAJOR.MINOR.PATCH" }))
    })?;

    let policy = versions.get(platform);
    let older_than = |bound: &Option<String>| {
        bound
            .as_deref()
            .and_then(parse_version)
            .is_some_and(|bound| compare_versions(&current, &bound).is_lt())
    };
    let hard_update = older_than(&policy.minimum);

    Ok(AppVersionStatus {
        platform,
        current_version: version.to_owned(),
        minimum_version: policy.minimum.clone(),
        latest_version: policy.latest.clone(),
        hard_update,
        soft_update: !hard_update && older_than(&policy.latest),
        store_url: policy.store_url.clone(),
    })
}

#[derive(Default)]
pub struct AppVersionQuery;

#[Object]
impl AppVersionQuery {
    /// Clients call this on launch to learn whether they must or may update.
    async fn app_version_status(
        &self,
        ctx: &Context<'_>,
        platform: ClientPlatform,
        version: String,
    ) -> AppResult<AppVersionStatus> {
        check(&ctx.state().config.app_versions, platform, &version)
    }
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/app/version", get(version_status))
}

/// Tells a client whether it must update (`hardUpdate`) or may (`softUpdate`).
/// Same answer as the `appVersionStatus` query.
#[utoipa::path(get, path = "/app/version", tag = "app",
    params(
        ("platform" = ClientPlatform, Query, description = "Any case: ios, android, web"),
        ("version" = String, Query, description = "MAJOR[.MINOR[.PATCH]]", example = "2.1.0"),
    ),
    responses(
        (status = 200, body = AppVersionStatus),
        (status = 400, description = "Missing or invalid platform or version", body = crate::rest::ErrorBody),
    ))]
async fn version_status(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> AppResult<Json<AppVersionStatus>> {
    let mut v = Validation::new();
    let mut unknown = query
        .keys()
        .filter(|k| !matches!(k.as_str(), "platform" | "version"))
        .collect::<Vec<_>>();
    unknown.sort();
    for key in unknown {
        v.check(key, false, "notAllowed");
    }
    let platform = query.get("platform").and_then(|p| ClientPlatform::parse(p));
    v.check("platform", platform.is_some(), "isEnum");
    v.check("version", query.contains_key("version"), "isString");
    v.finish()?;

    let (Some(platform), Some(version)) = (platform, query.get("version")) else {
        unreachable!("validated above");
    };
    check(&state.config.app_versions, platform, version).map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn versions() -> AppVersions {
        AppVersions {
            ios: AppVersionPolicy {
                minimum: Some("2.0.0".into()),
                latest: Some("2.4.1".into()),
                store_url: Some("https://apps.apple.com/app/id1".into()),
            },
            ..AppVersions::default()
        }
    }

    fn flags(platform: ClientPlatform, version: &str) -> (bool, bool) {
        let status = check(&versions(), platform, version).unwrap();
        (status.hard_update, status.soft_update)
    }

    #[test]
    fn parses_one_to_four_numeric_parts_and_nothing_else() {
        assert_eq!(parse_version("2"), Some(vec![2]));
        assert_eq!(parse_version("2.4.1.30"), Some(vec![2, 4, 1, 30]));
        for bad in [
            "",
            "v2.4.1",
            "2.4.1-beta",
            "2..1",
            "1.2.3.4.5",
            "2.x",
            "1234567890",
        ] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
    }

    #[test]
    fn compares_numerically_with_missing_parts_as_zero() {
        assert!(compare_versions(&[2, 10], &[2, 9]).is_gt());
        assert!(compare_versions(&[2], &[2, 0, 0]).is_eq());
        assert!(compare_versions(&[1, 9, 9], &[2]).is_lt());
    }

    #[test]
    fn requires_an_update_below_the_minimum() {
        assert_eq!(
            check(&versions(), ClientPlatform::Ios, "1.9.9").unwrap(),
            AppVersionStatus {
                platform: ClientPlatform::Ios,
                current_version: "1.9.9".into(),
                minimum_version: Some("2.0.0".into()),
                latest_version: Some("2.4.1".into()),
                hard_update: true,
                soft_update: false,
                store_url: Some("https://apps.apple.com/app/id1".into()),
            }
        );
    }

    #[test]
    fn offers_an_update_between_the_minimum_and_the_latest() {
        assert_eq!(flags(ClientPlatform::Ios, "2.0"), (false, true));
    }

    #[test]
    fn asks_nothing_on_or_past_the_latest_or_without_a_policy() {
        assert_eq!(flags(ClientPlatform::Ios, "2.4.1"), (false, false));
        assert_eq!(flags(ClientPlatform::Ios, " 2.10 "), (false, false));
        assert_eq!(flags(ClientPlatform::Android, "0.1"), (false, false));
    }

    #[test]
    fn refuses_a_version_it_cannot_compare() {
        let err = check(&versions(), ClientPlatform::Ios, "2.4-beta").unwrap_err();
        assert_eq!(err.message.key, "errors.invalid_app_version");
    }

    #[test]
    fn platform_names_match_graphql_and_parse_in_any_case() {
        assert_eq!(serde_json::to_value(ClientPlatform::Ios).unwrap(), "IOS");
        assert_eq!(
            ClientPlatform::parse("android"),
            Some(ClientPlatform::Android)
        );
        assert_eq!(ClientPlatform::parse("windows"), None);
    }
}

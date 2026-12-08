use serde::Deserialize;

use crate::config::GoogleOauthConfig;
use crate::error::{AppError, AppResult};

pub const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const USERINFO_URL: &str = "https://openidconnect.googleapis.com/v1/userinfo";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthProfile {
    pub email: String,
    pub email_verified: bool,
    pub first_name: String,
    pub last_name: String,
}

/// Google's authorization-code flow, called directly over HTTP. The endpoint
/// URLs are fields so tests can point them at a stub server.
#[derive(Debug, Clone)]
pub struct GoogleOauth {
    pub config: GoogleOauthConfig,
    pub token_url: String,
    pub userinfo_url: String,
}

impl GoogleOauth {
    pub fn new(config: GoogleOauthConfig) -> Self {
        Self {
            config,
            token_url: TOKEN_URL.into(),
            userinfo_url: USERINFO_URL.into(),
        }
    }

    pub fn auth_url(&self, state: &str) -> String {
        let query = [
            ("client_id", self.config.client_id.as_str()),
            ("redirect_uri", self.config.callback_url.as_str()),
            ("response_type", "code"),
            ("scope", "openid email profile"),
            ("state", state),
        ]
        .iter()
        .map(|(k, v)| format!("{k}={}", urlencode(v)))
        .collect::<Vec<_>>()
        .join("&");
        format!("{AUTH_URL}?{query}")
    }

    pub async fn exchange_code(
        &self,
        http: &reqwest::Client,
        code: &str,
    ) -> AppResult<OAuthProfile> {
        #[derive(Deserialize)]
        struct TokenResponse {
            access_token: Option<String>,
        }
        #[derive(Deserialize)]
        struct UserInfo {
            email: Option<String>,
            email_verified: Option<bool>,
            given_name: Option<String>,
            family_name: Option<String>,
            name: Option<String>,
        }
        let failed = |cause: String| {
            AppError::unauthenticated()
                .message("errors.oauth_failed")
                .caused_by(cause)
        };

        let response = http
            .post(&self.token_url)
            .form(&[
                ("code", code),
                ("client_id", &self.config.client_id),
                ("client_secret", &self.config.client_secret),
                ("redirect_uri", &self.config.callback_url),
                ("grant_type", "authorization_code"),
            ])
            .send()
            .await
            .map_err(|e| failed(e.to_string()))?;
        if !response.status().is_success() {
            return Err(failed(format!(
                "token endpoint answered {}",
                response.status()
            )));
        }
        let access_token = response
            .json::<TokenResponse>()
            .await
            .map_err(|e| failed(e.to_string()))?
            .access_token
            .ok_or_else(|| failed("no access_token in the token response".into()))?;

        let response = http
            .get(&self.userinfo_url)
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|e| failed(e.to_string()))?;
        if !response.status().is_success() {
            return Err(failed(format!(
                "userinfo endpoint answered {}",
                response.status()
            )));
        }
        let info = response
            .json::<UserInfo>()
            .await
            .map_err(|e| failed(e.to_string()))?;
        let email = info
            .email
            .ok_or_else(|| failed("the profile has no email".into()))?;
        Ok(OAuthProfile {
            email,
            email_verified: info.email_verified.unwrap_or(false),
            first_name: info.given_name.or(info.name).unwrap_or_default(),
            last_name: info.family_name.unwrap_or_default(),
        })
    }
}

pub fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_the_consent_url() {
        let google = GoogleOauth::new(GoogleOauthConfig {
            client_id: "client id".into(),
            client_secret: "secret".into(),
            callback_url: "http://localhost:3005/api/auth/google/callback".into(),
        });
        let url = google.auth_url("abc123");
        assert!(
            url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?client_id=client%20id&")
        );
        assert!(url.contains(
            "redirect_uri=http%3A%2F%2Flocalhost%3A3005%2Fapi%2Fauth%2Fgoogle%2Fcallback"
        ));
        assert!(url.contains("scope=openid%20email%20profile"));
        assert!(url.ends_with("&state=abc123"));
    }
}

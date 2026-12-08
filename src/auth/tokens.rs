use std::time::Duration;

use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, errors::ErrorKind};
use serde::{Deserialize, Serialize};

use crate::config::JwtConfig;
use crate::error::{AppError, AppResult};

/// Same claims the NestJS template signs, so tokens mean the same thing to
/// both backends: `sub` is the user's uniqueId and `sid` the session's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub email: String,
    pub role: String,
    pub sid: String,
    pub iat: i64,
    pub exp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenError {
    Expired,
    Invalid,
}

pub fn sign(jwt: &JwtConfig, sub: &str, email: &str, role: &str, sid: &str) -> AppResult<String> {
    let now = chrono::Utc::now().timestamp();
    let claims = Claims {
        sub: sub.to_owned(),
        email: email.to_owned(),
        role: role.to_owned(),
        sid: sid.to_owned(),
        iat: now,
        exp: now + seconds(jwt.expires_in),
    };
    let key = EncodingKey::from_secret(jwt.secret.as_bytes()).map_err(AppError::internal)?;
    jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claims, &key).map_err(AppError::internal)
}

pub fn verify(jwt: &JwtConfig, token: &str) -> Result<Claims, TokenError> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 0;
    validation.set_required_spec_claims(&["exp", "sub"]);

    let key = DecodingKey::from_secret(jwt.secret.as_bytes()).map_err(|_| TokenError::Invalid)?;
    jsonwebtoken::decode::<Claims>(token, &key, &validation)
        .map(|data| data.claims)
        .map_err(|err| match err.kind() {
            ErrorKind::ExpiredSignature => TokenError::Expired,
            _ => TokenError::Invalid,
        })
}

fn seconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(expires_in: Duration) -> JwtConfig {
        JwtConfig {
            secret: "0123456789abcdef0123456789abcdef".into(),
            expires_in,
        }
    }

    #[test]
    fn round_trips_the_nestjs_claims() {
        let config = jwt(Duration::from_secs(60));
        let token = sign(&config, "user-1", "a@b.c", "ADMIN", "session-1").unwrap();
        let claims = verify(&config, &token).unwrap();

        assert_eq!(
            (
                claims.sub.as_str(),
                claims.email.as_str(),
                claims.role.as_str(),
                claims.sid.as_str()
            ),
            ("user-1", "a@b.c", "ADMIN", "session-1")
        );
        assert_eq!(claims.exp - claims.iat, 60);
    }

    #[test]
    fn tells_expired_tokens_from_forged_ones() {
        let config = jwt(Duration::ZERO);
        let mut claims_token = sign(&config, "u", "e", "r", "s").unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(verify(&config, &claims_token), Err(TokenError::Expired));

        claims_token = sign(&jwt(Duration::from_secs(60)), "u", "e", "r", "s").unwrap();
        let other = JwtConfig {
            secret: "another-secret-another-secret-0000".into(),
            expires_in: Duration::from_secs(60),
        };
        assert_eq!(verify(&other, &claims_token), Err(TokenError::Invalid));
        assert_eq!(verify(&other, "not.a.jwt"), Err(TokenError::Invalid));
    }
}

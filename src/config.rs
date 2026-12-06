use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Environment {
    Development,
    Production,
    Test,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    Strict,
    Lax,
    None,
}

#[derive(Debug, Clone)]
pub struct RedisConfig {
    pub host: String,
    pub port: u16,
    pub password: Option<String>,
}

impl RedisConfig {
    pub fn url(&self) -> String {
        match &self.password {
            Some(password) => format!(
                "redis://:{}@{}:{}",
                crate::auth::google::urlencode(password),
                self.host,
                self.port
            ),
            None => format!("redis://{}:{}", self.host, self.port),
        }
    }
}

#[derive(Debug, Clone)]
pub struct JwtConfig {
    pub secret: String,
    pub expires_in: Duration,
}

#[derive(Debug, Clone)]
pub struct ThrottleConfig {
    pub ttl: Duration,
    pub limit: u32,
}

#[derive(Debug, Clone)]
pub struct GoogleOauthConfig {
    pub client_id: String,
    pub client_secret: String,
    pub callback_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailTransport {
    Smtp(SmtpConfig),
    Resend {
        api_key: String,
        from: String,
    },
    /// Nothing configured: emails are logged and dropped.
    Log,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub password: Option<String>,
    pub from: String,
    /// `SMTP_ENCRYPTION=SSL` connects over TLS; anything else uses STARTTLS.
    pub implicit_tls: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageConfig {
    Local {
        dir: String,
    },
    S3 {
        region: String,
        access_key_id: String,
        secret_access_key: String,
        bucket: String,
        endpoint: Option<String>,
    },
}

/// Retention windows in days; 0 keeps rows forever.
#[derive(Debug, Clone)]
pub struct RetentionConfig {
    pub soft_deleted_days: u32,
    pub page_view_days: u32,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub environment: Environment,
    pub port: u16,
    pub api_prefix: String,
    pub app_url: String,
    pub frontend_url: String,
    pub database_url: String,
    pub redis: RedisConfig,
    pub jwt_access: JwtConfig,
    pub jwt_refresh: JwtConfig,
    pub cors_origins: Vec<String>,
    pub throttle: ThrottleConfig,
    pub trust_proxy: u32,
    pub cookie_same_site: SameSite,
    pub multi_tenancy: bool,
    pub retention: RetentionConfig,
    pub locales_dir: String,
    pub sitemap_url: String,
    pub google_oauth: Option<GoogleOauthConfig>,
    pub mail: MailTransport,
    pub storage: StorageConfig,
}

#[derive(Debug, thiserror::Error)]
pub struct ConfigError(Vec<String>);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid environment: {}", self.0.join("; "))
    }
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_vars(std::env::vars())
    }

    /// Every problem is reported at once, so a broken `.env` is fixed in one pass.
    pub fn from_vars(
        vars: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self, ConfigError> {
        let mut env = Env {
            vars: vars
                .into_iter()
                .filter(|(_, v)| !v.trim().is_empty())
                .collect(),
            errors: Vec::new(),
        };

        let config = Config {
            environment: env.parse("NODE_ENV", Environment::Development),
            port: env.parse("PORT", 3005),
            api_prefix: env.string("API_PREFIX", "api"),
            app_url: env.string("APP_URL", "http://localhost:3005"),
            frontend_url: env.string("FRONTEND_URL", "http://localhost:5173"),
            database_url: env.required("DATABASE_URL"),
            redis: RedisConfig {
                host: env.string("REDIS_HOST", "localhost"),
                port: env.parse("REDIS_PORT", 6379),
                password: env.optional("REDIS_PASSWORD"),
            },
            jwt_access: env.jwt("JWT_ACCESS", "15m"),
            jwt_refresh: env.jwt("JWT_REFRESH", "7d"),
            cors_origins: env.list("CORS_ORIGINS", "http://localhost:3005"),
            throttle: ThrottleConfig {
                ttl: Duration::from_millis(env.parse("THROTTLE_TTL", 60_000)),
                limit: env.parse("THROTTLE_LIMIT", 100),
            },
            trust_proxy: env.parse("TRUST_PROXY", 0),
            cookie_same_site: env.parse("COOKIE_SAMESITE", SameSite::Strict),
            multi_tenancy: env.parse("ENABLE_MULTI_TENANCY", false),
            retention: RetentionConfig {
                soft_deleted_days: env.parse("RETENTION_SOFT_DELETED_DAYS", 30),
                page_view_days: env.parse("RETENTION_PAGE_VIEWS_DAYS", 90),
            },
            locales_dir: env.string("LOCALES_DIR", "locales"),
            sitemap_url: String::new(),
            google_oauth: None,
            mail: MailTransport::Log,
            storage: StorageConfig::Local { dir: String::new() },
        };
        let config = Config {
            sitemap_url: env.optional("SITEMAP_URL").unwrap_or_else(|| {
                format!("{}/sitemap.xml", config.frontend_url.trim_end_matches('/'))
            }),
            google_oauth: env.google_oauth(),
            mail: env.mail(),
            storage: env.storage(),
            ..config
        };

        if env.errors.is_empty() {
            Ok(config)
        } else {
            Err(ConfigError(env.errors))
        }
    }

    pub fn is_production(&self) -> bool {
        self.environment == Environment::Production
    }

    pub fn is_development(&self) -> bool {
        self.environment == Environment::Development
    }

    /// The API prefix as a path: `/api`, or empty when there is none.
    pub fn prefix_path(&self) -> String {
        match self.api_prefix.trim_matches('/') {
            "" => String::new(),
            prefix => format!("/{prefix}"),
        }
    }
}

struct Env {
    vars: HashMap<String, String>,
    errors: Vec<String>,
}

impl Env {
    fn optional(&self, key: &str) -> Option<String> {
        self.vars.get(key).map(|v| v.trim().to_owned())
    }

    fn string(&self, key: &str, default: &str) -> String {
        self.optional(key).unwrap_or_else(|| default.to_owned())
    }

    fn required(&mut self, key: &str) -> String {
        self.optional(key).unwrap_or_else(|| {
            self.errors.push(format!("{key} is required"));
            String::new()
        })
    }

    fn list(&self, key: &str, default: &str) -> Vec<String> {
        self.string(key, default)
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }

    fn parse<T: FromStr>(&mut self, key: &str, default: T) -> T {
        match self.optional(key) {
            None => default,
            Some(raw) => raw.parse().unwrap_or_else(|_| {
                self.errors
                    .push(format!("{key} has an invalid value: {raw:?}"));
                default
            }),
        }
    }

    fn google_oauth(&self) -> Option<GoogleOauthConfig> {
        Some(GoogleOauthConfig {
            client_id: self.optional("GOOGLE_CLIENT_ID")?,
            client_secret: self.optional("GOOGLE_CLIENT_SECRET")?,
            callback_url: self.string(
                "GOOGLE_CALLBACK_URL",
                "http://localhost:3005/api/auth/google/callback",
            ),
        })
    }

    /// SMTP when `MAIL_MAILER=smtp` and a host is set, then Resend when it has
    /// an API key, otherwise emails are only logged.
    fn mail(&mut self) -> MailTransport {
        let smtp_host = self
            .optional("SMTP_HOST")
            .filter(|_| self.optional("MAIL_MAILER").as_deref() == Some("smtp"));
        if let Some(host) = smtp_host {
            return MailTransport::Smtp(SmtpConfig {
                host,
                port: self.parse("SMTP_PORT", 465),
                user: self.optional("SMTP_USER"),
                password: self.optional("SMTP_PASSWORD"),
                from: self.string("SMTP_FROM", ""),
                implicit_tls: self
                    .optional("SMTP_ENCRYPTION")
                    .is_some_and(|e| e.eq_ignore_ascii_case("ssl")),
            });
        }
        match self.optional("RESEND_API_KEY") {
            Some(api_key) => MailTransport::Resend {
                api_key,
                from: self.string("MAIL_FROM", ""),
            },
            None => MailTransport::Log,
        }
    }

    fn storage(&mut self) -> StorageConfig {
        match self.string("STORAGE_DRIVER", "local").as_str() {
            "local" => StorageConfig::Local {
                dir: self.string("UPLOADS_DIR", "uploads"),
            },
            "s3" => StorageConfig::S3 {
                region: self.string("AWS_REGION", "us-east-1"),
                access_key_id: self.required("AWS_ACCESS_KEY_ID"),
                secret_access_key: self.required("AWS_SECRET_ACCESS_KEY"),
                bucket: self.required("AWS_S3_BUCKET"),
                endpoint: self
                    .optional("AWS_S3_ENDPOINT")
                    .map(|e| e.trim_end_matches('/').to_owned()),
            },
            other => {
                self.errors.push(format!(
                    "STORAGE_DRIVER has an invalid value: {other:?} (use local or s3)"
                ));
                StorageConfig::Local { dir: String::new() }
            }
        }
    }

    fn jwt(&mut self, prefix: &str, default_expiry: &str) -> JwtConfig {
        let secret_key = format!("{prefix}_SECRET");
        let secret = self.required(&secret_key);
        if !secret.is_empty() && secret.chars().count() < 32 {
            self.errors
                .push(format!("{secret_key} must be at least 32 characters"));
        }

        let expiry_key = format!("{prefix}_EXPIRES_IN");
        let raw = self.string(&expiry_key, default_expiry);
        let expires_in = parse_duration(&raw).unwrap_or_else(|| {
            self.errors
                .push(format!("{expiry_key} has an invalid duration: {raw:?}"));
            Duration::ZERO
        });

        JwtConfig { secret, expires_in }
    }
}

/// Parses the `ms`-style durations the NestJS template accepts: `900`, `30s`, `15m`, `7d`.
/// A bare number is milliseconds.
pub fn parse_duration(raw: &str) -> Option<Duration> {
    let raw = raw.trim();
    let split = raw
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(raw.len());
    let (number, unit) = raw.split_at(split);
    let value: f64 = number.parse().ok()?;

    let ms_per_unit = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => 1.0,
        "s" | "sec" | "secs" | "second" | "seconds" => 1_000.0,
        "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
        "d" | "day" | "days" => 86_400_000.0,
        "w" | "week" | "weeks" => 604_800_000.0,
        "y" | "yr" | "yrs" | "year" | "years" => 31_557_600_000.0,
        _ => return None,
    };

    Some(Duration::from_millis((value * ms_per_unit).round() as u64))
}

impl FromStr for Environment {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "development" => Ok(Self::Development),
            "production" => Ok(Self::Production),
            "test" => Ok(Self::Test),
            _ => Err(()),
        }
    }
}

impl FromStr for SameSite {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "strict" => Ok(Self::Strict),
            "lax" => Ok(Self::Lax),
            "none" => Ok(Self::None),
            _ => Err(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut all = vec![
            ("DATABASE_URL", "postgres://localhost/app"),
            ("JWT_ACCESS_SECRET", SECRET),
            ("JWT_REFRESH_SECRET", SECRET),
        ];
        all.extend_from_slice(pairs);
        all.into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    #[test]
    fn applies_the_same_defaults_as_the_nestjs_template() {
        let config = Config::from_vars(vars(&[])).unwrap();

        assert_eq!(config.environment, Environment::Development);
        assert_eq!(config.port, 3005);
        assert_eq!(config.api_prefix, "api");
        assert_eq!(config.jwt_access.expires_in, Duration::from_secs(15 * 60));
        assert_eq!(
            config.jwt_refresh.expires_in,
            Duration::from_secs(7 * 86_400)
        );
        assert_eq!(config.throttle.ttl, Duration::from_secs(60));
        assert_eq!(config.throttle.limit, 100);
        assert_eq!(config.cookie_same_site, SameSite::Strict);
        assert_eq!(config.retention.soft_deleted_days, 30);
        assert_eq!(config.retention.page_view_days, 90);
        assert!(!config.multi_tenancy);
        assert_eq!(config.redis.password, None);
    }

    #[test]
    fn treats_blank_values_as_unset() {
        let config = Config::from_vars(vars(&[("PORT", ""), ("REDIS_PASSWORD", "  ")])).unwrap();

        assert_eq!(config.port, 3005);
        assert_eq!(config.redis.password, None);
    }

    #[test]
    fn splits_and_trims_cors_origins() {
        let config = Config::from_vars(vars(&[(
            "CORS_ORIGINS",
            "http://localhost:5173, http://localhost:4173,",
        )]))
        .unwrap();

        assert_eq!(
            config.cors_origins,
            ["http://localhost:5173", "http://localhost:4173"]
        );
    }

    #[test]
    fn reports_every_problem_at_once() {
        let err = Config::from_vars(vec![
            ("JWT_ACCESS_SECRET".into(), "short".into()),
            ("PORT".into(), "eighty".into()),
            ("NODE_ENV".into(), "staging".into()),
        ])
        .unwrap_err();

        let message = err.to_string();
        for expected in [
            "DATABASE_URL is required",
            "JWT_ACCESS_SECRET must be at least 32 characters",
            "JWT_REFRESH_SECRET is required",
            "PORT has an invalid value",
            "NODE_ENV has an invalid value",
        ] {
            assert!(
                message.contains(expected),
                "missing {expected:?} in {message}"
            );
        }
    }

    #[test]
    fn rejects_unparseable_token_lifetimes() {
        let err = Config::from_vars(vars(&[("JWT_ACCESS_EXPIRES_IN", "soon")])).unwrap_err();
        assert!(
            err.to_string()
                .contains("JWT_ACCESS_EXPIRES_IN has an invalid duration")
        );
    }

    #[test]
    fn derives_optional_integrations_from_the_environment() {
        let config = Config::from_vars(vars(&[])).unwrap();
        assert!(config.google_oauth.is_none());
        assert_eq!(config.mail, MailTransport::Log);
        assert_eq!(
            config.storage,
            StorageConfig::Local {
                dir: "uploads".into()
            }
        );
        assert_eq!(config.sitemap_url, "http://localhost:5173/sitemap.xml");

        let config = Config::from_vars(vars(&[
            ("GOOGLE_CLIENT_ID", "id"),
            ("GOOGLE_CLIENT_SECRET", "secret"),
            ("MAIL_MAILER", "smtp"),
            ("SMTP_HOST", "smtp.example.com"),
            ("SMTP_ENCRYPTION", "ssl"),
            ("FRONTEND_URL", "https://example.com/"),
        ]))
        .unwrap();
        assert_eq!(config.google_oauth.unwrap().client_id, "id");
        let MailTransport::Smtp(smtp) = config.mail else {
            panic!("expected SMTP");
        };
        assert_eq!(
            (smtp.host.as_str(), smtp.port, smtp.implicit_tls),
            ("smtp.example.com", 465, true)
        );
        assert_eq!(config.sitemap_url, "https://example.com/sitemap.xml");
    }

    #[test]
    fn s3_storage_requires_its_credentials() {
        let err = Config::from_vars(vars(&[("STORAGE_DRIVER", "s3")])).unwrap_err();
        let message = err.to_string();
        for key in [
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_S3_BUCKET",
        ] {
            assert!(message.contains(&format!("{key} is required")), "{message}");
        }
    }

    #[test]
    fn parses_ms_style_durations() {
        assert_eq!(parse_duration("900"), Some(Duration::from_millis(900)));
        assert_eq!(parse_duration("30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("15m"), Some(Duration::from_secs(900)));
        assert_eq!(parse_duration("1.5h"), Some(Duration::from_secs(5_400)));
        assert_eq!(parse_duration("7 days"), Some(Duration::from_secs(604_800)));
        assert_eq!(parse_duration("2W"), Some(Duration::from_secs(1_209_600)));
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("m"), None);
        assert_eq!(parse_duration("10 parsecs"), None);
    }
}

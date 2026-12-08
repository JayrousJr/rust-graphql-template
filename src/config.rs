use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use crate::app_version::{AppVersions, ClientPlatform, compare_versions, parse_version};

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

/// At most `limit` requests per `window`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateRule {
    pub limit: u32,
    pub window: Duration,
}

/// `strict` guards sign-in and account recovery, `list` guards listings;
/// other endpoints are not limited.
#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    pub enabled: bool,
    pub strict: RateRule,
    pub refresh: RateRule,
    pub list: RateRule,
}

/// The NestJS logger's level names, so both templates read the same `.env`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Fatal,
    Error,
    Warn,
    Log,
    Debug,
    Verbose,
}

impl LogLevel {
    /// The tracing filter directive for this level.
    pub fn directive(self) -> &'static str {
        match self {
            Self::Fatal | Self::Error => "error",
            Self::Warn => "warn",
            Self::Log => "info",
            Self::Debug => "debug",
            Self::Verbose => "trace",
        }
    }
}

impl FromStr for LogLevel {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "fatal" => Self::Fatal,
            "error" => Self::Error,
            "warn" => Self::Warn,
            "log" => Self::Log,
            "debug" => Self::Debug,
            "verbose" => Self::Verbose,
            _ => return Err(()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Json,
    Pretty,
}

impl FromStr for LogFormat {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "json" => Ok(Self::Json),
            "pretty" => Ok(Self::Pretty),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LogConfig {
    pub level: LogLevel,
    pub format: LogFormat,
    /// Also write JSON lines to daily files: `logs/app.log` becomes
    /// `logs/app.2026-12-06.log`.
    pub file: Option<String>,
    pub file_retention_days: usize,
}

#[derive(Debug, Clone)]
pub struct SentryConfig {
    /// Empty disables reporting.
    pub dsn: Option<String>,
    pub environment: String,
    pub release: Option<String>,
    pub traces_sample_rate: f32,
    /// 5xx and unexpected errors are always reported; this adds 4xx ones.
    pub report_client_errors: bool,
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
    pub rate_limit: RateLimitConfig,
    pub log: LogConfig,
    pub sentry: SentryConfig,
    pub trust_proxy: u32,
    pub cookie_same_site: SameSite,
    pub multi_tenancy: bool,
    pub retention: RetentionConfig,
    pub locales_dir: String,
    pub sitemap_url: String,
    pub app_versions: AppVersions,
    pub google_oauth: Option<GoogleOauthConfig>,
    pub mail: MailTransport,
    pub storage: StorageConfig,
    /// Swagger UI at `/<prefix>/docs`; on by default outside production.
    pub swagger_enabled: bool,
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
            rate_limit: RateLimitConfig {
                enabled: env.parse("RATE_LIMIT_ENABLED", true),
                strict: env.rate_rule("RATE_LIMIT_STRICT", 5, 600),
                refresh: env.rate_rule("RATE_LIMIT_REFRESH", 60, 600),
                list: env.rate_rule("RATE_LIMIT_LIST", 60, 60),
            },
            log: LogConfig {
                level: LogLevel::Log,
                format: LogFormat::Json,
                file: env.optional("LOG_FILE"),
                file_retention_days: env.parse("LOG_FILE_RETENTION_DAYS", 14),
            },
            sentry: SentryConfig {
                dsn: env.optional("SENTRY_DSN"),
                environment: String::new(),
                release: env.optional("SENTRY_RELEASE"),
                traces_sample_rate: 0.1,
                report_client_errors: env.parse("SENTRY_REPORT_CLIENT_ERRORS", false),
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
            app_versions: env.app_versions(),
            google_oauth: None,
            mail: MailTransport::Log,
            storage: StorageConfig::Local { dir: String::new() },
            swagger_enabled: false,
        };
        let development = config.environment == Environment::Development;
        let config = Config {
            sitemap_url: env.optional("SITEMAP_URL").unwrap_or_else(|| {
                format!("{}/sitemap.xml", config.frontend_url.trim_end_matches('/'))
            }),
            google_oauth: env.google_oauth(),
            mail: env.mail(),
            storage: env.storage(),
            swagger_enabled: env.parse(
                "SWAGGER_ENABLED",
                config.environment != Environment::Production,
            ),
            log: LogConfig {
                level: env.parse(
                    "LOG_LEVEL",
                    if development {
                        LogLevel::Debug
                    } else {
                        LogLevel::Log
                    },
                ),
                format: env.parse(
                    "LOG_FORMAT",
                    if development {
                        LogFormat::Pretty
                    } else {
                        LogFormat::Json
                    },
                ),
                ..config.log
            },
            sentry: SentryConfig {
                environment: env.string("SENTRY_ENVIRONMENT", config.environment.as_str()),
                traces_sample_rate: env.sample_rate(
                    "SENTRY_TRACES_SAMPLE_RATE",
                    if development { 1.0 } else { 0.1 },
                ),
                ..config.sentry
            },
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

    fn rate_rule(&mut self, prefix: &str, limit: u32, window_seconds: u64) -> RateRule {
        let limit_key = format!("{prefix}_LIMIT");
        let window_key = format!("{prefix}_WINDOW_SECONDS");
        let rule = RateRule {
            limit: self.parse(&limit_key, limit),
            window: Duration::from_secs(self.parse(&window_key, window_seconds)),
        };
        if rule.limit == 0 {
            self.errors.push(format!("{limit_key} must be at least 1"));
        }
        if rule.window.is_zero() {
            self.errors.push(format!("{window_key} must be at least 1"));
        }
        rule
    }

    fn sample_rate(&mut self, key: &str, default: f32) -> f32 {
        let rate = self.parse(key, default);
        if (0.0..=1.0).contains(&rate) {
            rate
        } else {
            self.errors.push(format!("{key} must be between 0 and 1"));
            default
        }
    }

    /// `APP_<PLATFORM>_MIN_VERSION`, `_LATEST_VERSION` and `_STORE_URL` per platform.
    fn app_versions(&mut self) -> AppVersions {
        let mut versions = AppVersions::default();
        for platform in ClientPlatform::ALL {
            let name = platform.name();
            let policy = versions.get_mut(platform);
            policy.minimum = self.version(&format!("APP_{name}_MIN_VERSION"));
            policy.latest = self.version(&format!("APP_{name}_LATEST_VERSION"));
            let store_key = format!("APP_{name}_STORE_URL");
            policy.store_url = self.optional(&store_key);
            if policy
                .store_url
                .as_deref()
                .is_some_and(|url| reqwest::Url::parse(url).is_err())
            {
                self.errors.push(format!("{store_key} must be a URL"));
            }
            let parsed = |v: &Option<String>| v.as_deref().and_then(parse_version);
            if let (Some(min), Some(max)) = (parsed(&policy.minimum), parsed(&policy.latest))
                && compare_versions(&min, &max).is_gt()
            {
                let (min, max) = (
                    policy.minimum.clone().unwrap(),
                    policy.latest.clone().unwrap(),
                );
                self.errors.push(format!(
                    "APP_{name}_MIN_VERSION ({min}) is newer than APP_{name}_LATEST_VERSION ({max})"
                ));
            }
        }
        versions
    }

    fn version(&mut self, key: &str) -> Option<String> {
        let raw = self.optional(key)?;
        if parse_version(&raw).is_none() {
            self.errors.push(format!(
                "{key} must look like MAJOR.MINOR.PATCH, got {raw:?}"
            ));
            return None;
        }
        Some(raw)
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

impl Environment {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::Production => "production",
            Self::Test => "test",
        }
    }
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
        assert!(config.rate_limit.enabled);
        assert_eq!(
            config.rate_limit.strict,
            RateRule {
                limit: 5,
                window: Duration::from_secs(600)
            }
        );
        assert_eq!(
            config.rate_limit.list,
            RateRule {
                limit: 60,
                window: Duration::from_secs(60)
            }
        );
        assert_eq!(config.log.level, LogLevel::Debug);
        assert_eq!(config.log.format, LogFormat::Pretty);
        assert_eq!(config.sentry.dsn, None);
        assert_eq!(config.sentry.environment, "development");
        assert!((config.sentry.traces_sample_rate - 1.0).abs() < f32::EPSILON);
        assert_eq!(config.cookie_same_site, SameSite::Strict);
        assert_eq!(config.retention.soft_deleted_days, 30);
        assert_eq!(config.retention.page_view_days, 90);
        assert!(!config.multi_tenancy);
        assert_eq!(config.redis.password, None);
    }

    #[test]
    fn logs_json_and_samples_fewer_traces_outside_development() {
        let config = Config::from_vars(vars(&[("NODE_ENV", "production")])).unwrap();

        assert_eq!(config.log.level, LogLevel::Log);
        assert_eq!(config.log.format, LogFormat::Json);
        assert_eq!(config.sentry.environment, "production");
        assert!((config.sentry.traces_sample_rate - 0.1).abs() < f32::EPSILON);
    }

    #[test]
    fn rejects_unusable_observability_and_rate_limit_values() {
        let err = Config::from_vars(vars(&[
            ("RATE_LIMIT_STRICT_LIMIT", "0"),
            ("RATE_LIMIT_LIST_WINDOW_SECONDS", "0"),
            ("SENTRY_TRACES_SAMPLE_RATE", "2"),
            ("LOG_LEVEL", "loud"),
        ]))
        .unwrap_err()
        .to_string();

        for key in [
            "RATE_LIMIT_STRICT_LIMIT",
            "RATE_LIMIT_LIST_WINDOW_SECONDS",
            "SENTRY_TRACES_SAMPLE_RATE",
            "LOG_LEVEL",
        ] {
            assert!(err.contains(key), "{key} missing from: {err}");
        }
    }

    #[test]
    fn reads_app_version_policies_per_platform() {
        let config = Config::from_vars(vars(&[
            ("APP_IOS_MIN_VERSION", "2.0"),
            ("APP_IOS_LATEST_VERSION", "2.0.0"),
            ("APP_IOS_STORE_URL", "itms-apps://apps.apple.com/app/id1"),
            ("APP_ANDROID_LATEST_VERSION", "3.1.0"),
        ]))
        .unwrap();

        let ios = config.app_versions.get(ClientPlatform::Ios);
        assert_eq!(ios.minimum.as_deref(), Some("2.0"));
        assert_eq!(
            ios.store_url.as_deref(),
            Some("itms-apps://apps.apple.com/app/id1")
        );
        let android = config.app_versions.get(ClientPlatform::Android);
        assert_eq!(android.minimum, None);
        assert_eq!(android.latest.as_deref(), Some("3.1.0"));
        assert_eq!(config.app_versions.web, Default::default());
    }

    #[test]
    fn rejects_unusable_app_version_policies() {
        let err = Config::from_vars(vars(&[
            ("APP_ANDROID_MIN_VERSION", "2.10.0"),
            ("APP_ANDROID_LATEST_VERSION", "2.9.0"),
            ("APP_IOS_MIN_VERSION", "v2"),
            ("APP_WEB_STORE_URL", "not a link"),
        ]))
        .unwrap_err()
        .to_string();

        assert!(
            err.contains("APP_ANDROID_MIN_VERSION (2.10.0) is newer"),
            "{err}"
        );
        assert!(err.contains("APP_IOS_MIN_VERSION"), "{err}");
        assert!(err.contains("APP_WEB_STORE_URL must be a URL"), "{err}");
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

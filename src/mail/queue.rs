use std::sync::{Arc, Mutex};
use std::time::Duration;

use redis::AsyncCommands;
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use serde::{Deserialize, Serialize};

use super::MailJob;
use crate::error::{AppError, AppResult};

/// Where outgoing email waits for the worker.
#[async_trait::async_trait]
pub trait MailQueue: Send + Sync {
    async fn push(&self, job: MailJob) -> AppResult<()>;
}

/// Keeps jobs in memory instead of sending them, so tests can read the
/// tokens an email would have carried.
#[derive(Clone, Default)]
pub struct MemoryMailQueue(Arc<Mutex<Vec<MailJob>>>);

impl MemoryMailQueue {
    pub fn jobs(&self) -> Vec<MailJob> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[async_trait::async_trait]
impl MailQueue for MemoryMailQueue {
    async fn push(&self, job: MailJob) -> AppResult<()> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(job);
        Ok(())
    }
}

pub const MAX_ATTEMPTS: u32 = 3;
const BACKOFF_BASE: Duration = Duration::from_secs(1);

/// A job as stored in Redis, with how often it has been tried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub id: String,
    pub attempts: u32,
    #[serde(flatten)]
    pub job: MailJob,
}

/// Three Redis keys: `waiting` (a list the worker pops), `delayed` (a sorted
/// set of retries scored by when they are due) and `failed` (jobs that used
/// up their attempts, kept for inspection).
#[derive(Clone)]
pub struct RedisMailQueue {
    redis: ConnectionManager,
    prefix: String,
}

const PROMOTE_DUE: &str = r"
local due = redis.call('ZRANGEBYSCORE', KEYS[1], '-inf', ARGV[1], 'LIMIT', 0, 100)
for _, job in ipairs(due) do
  redis.call('ZREM', KEYS[1], job)
  redis.call('RPUSH', KEYS[2], job)
end
return #due
";

impl RedisMailQueue {
    pub async fn connect(url: &str, prefix: &str) -> Result<Self, redis::RedisError> {
        let client = redis::Client::open(url)?;
        // The worker blocks on BLPOP for up to a second; the default 500ms
        // response timeout would cut every idle wait short as an error.
        let config = ConnectionManagerConfig::new()
            .set_connection_timeout(Some(Duration::from_secs(5)))
            .set_response_timeout(Some(Duration::from_secs(10)));
        Ok(Self {
            redis: ConnectionManager::new_with_config(client, config).await?,
            prefix: prefix.to_owned(),
        })
    }

    fn key(&self, name: &str) -> String {
        format!("{}:{name}", self.prefix)
    }

    /// Takes the next job, waiting up to `timeout` for one.
    pub async fn pop(&self, timeout: Duration) -> Result<Option<Envelope>, redis::RedisError> {
        self.promote_due().await?;
        let mut redis = self.redis.clone();
        let popped: Option<(String, String)> = redis
            .blpop(self.key("waiting"), timeout.as_secs_f64())
            .await?;
        Ok(
            popped.and_then(|(_, raw)| match serde_json::from_str(&raw) {
                Ok(envelope) => Some(envelope),
                Err(err) => {
                    tracing::error!(error = %err, job = %raw, "dropping an unreadable mail job");
                    None
                }
            }),
        )
    }

    /// Schedules another attempt with exponential backoff, or parks the job
    /// in `failed` once it has used its attempts. Returns true if retried.
    pub async fn retry_or_fail(&self, mut envelope: Envelope) -> Result<bool, redis::RedisError> {
        envelope.attempts += 1;
        let raw = serde_json::to_string(&envelope).map_err(json_error)?;
        let mut redis = self.redis.clone();
        if envelope.attempts >= MAX_ATTEMPTS {
            let _: () = redis.rpush(self.key("failed"), raw).await?;
            return Ok(false);
        }
        let delay = BACKOFF_BASE * 2u32.pow(envelope.attempts - 1);
        let due =
            chrono::Utc::now().timestamp_millis() + i64::try_from(delay.as_millis()).unwrap_or(0);
        let _: () = redis.zadd(self.key("delayed"), raw, due).await?;
        Ok(true)
    }

    async fn promote_due(&self) -> Result<(), redis::RedisError> {
        let mut redis = self.redis.clone();
        let _: i64 = redis::Script::new(PROMOTE_DUE)
            .key(self.key("delayed"))
            .key(self.key("waiting"))
            .arg(chrono::Utc::now().timestamp_millis())
            .invoke_async(&mut redis)
            .await?;
        Ok(())
    }

    pub async fn failed(&self) -> Result<Vec<Envelope>, redis::RedisError> {
        let mut redis = self.redis.clone();
        let raw: Vec<String> = redis.lrange(self.key("failed"), 0, -1).await?;
        Ok(raw
            .iter()
            .filter_map(|r| serde_json::from_str(r).ok())
            .collect())
    }

    pub async fn delayed_count(&self) -> Result<usize, redis::RedisError> {
        let mut redis = self.redis.clone();
        redis.zcard(self.key("delayed")).await
    }
}

fn json_error(err: serde_json::Error) -> redis::RedisError {
    redis::RedisError::from((
        redis::ErrorKind::Client,
        "cannot encode a mail job",
        err.to_string(),
    ))
}

#[async_trait::async_trait]
impl MailQueue for RedisMailQueue {
    async fn push(&self, job: MailJob) -> AppResult<()> {
        let envelope = Envelope {
            id: uuid::Uuid::now_v7().to_string(),
            attempts: 0,
            job,
        };
        let raw = serde_json::to_string(&envelope).map_err(AppError::internal)?;
        let mut redis = self.redis.clone();
        let _: () = redis
            .rpush(self.key("waiting"), raw)
            .await
            .map_err(AppError::internal)?;
        Ok(())
    }
}

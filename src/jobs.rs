use std::future::Future;
use std::time::Duration;

use chrono::{DateTime, NaiveTime, Utc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::app::AppState;
use crate::error::AppResult;

/// How long from `now` until the next `at` o'clock, UTC. Exactly at `at`
/// means the next day, so a job never runs twice in the same minute.
pub fn until_next(now: DateTime<Utc>, at: NaiveTime) -> Duration {
    let today = now.date_naive().and_time(at).and_utc();
    let next = if today > now {
        today
    } else {
        today + chrono::Days::new(1)
    };
    (next - now).to_std().unwrap_or_default()
}

/// Until the start of the next whole minute.
pub fn until_next_minute(now: DateTime<Utc>) -> Duration {
    let into_minute = Duration::from_secs(now.timestamp().rem_euclid(60).unsigned_abs())
        + Duration::from_nanos(u64::from(now.timestamp_subsec_nanos()));
    Duration::from_secs(60) - into_minute
}

/// Runs `job` whenever `wait` elapses, until cancelled. A failed run is
/// logged and the schedule carries on.
fn every<F, Fut>(
    tasks: &mut JoinSet<()>,
    shutdown: &CancellationToken,
    name: &'static str,
    wait: fn(DateTime<Utc>) -> Duration,
    job: F,
) where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = AppResult<()>> + Send,
{
    let shutdown = shutdown.clone();
    tasks.spawn(async move {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(wait(Utc::now())) => {}
            }
            if let Err(err) = job().await {
                tracing::error!(job = name, error = %err, "scheduled job failed");
            }
        }
    });
}

fn midnight(now: DateTime<Utc>) -> Duration {
    until_next(now, NaiveTime::MIN)
}

fn three_am(now: DateTime<Utc>) -> Duration {
    until_next(
        now,
        NaiveTime::from_hms_opt(3, 0, 0).unwrap_or(NaiveTime::MIN),
    )
}

/// The NestJS `@Cron` jobs, on UTC: scheduled campaigns every minute,
/// unverified-account cleanup and visitor stats at midnight, retention at 03:00.
pub fn spawn(state: AppState, shutdown: &CancellationToken) -> JoinSet<()> {
    let mut tasks = JoinSet::new();

    let s = state.clone();
    every(
        &mut tasks,
        shutdown,
        "scheduled-campaigns",
        until_next_minute,
        move || {
            let s = s.clone();
            async move { crate::campaigns::process_scheduled(&s).await.map(drop) }
        },
    );

    let s = state.clone();
    every(
        &mut tasks,
        shutdown,
        "account-cleanup",
        midnight,
        move || {
            let s = s.clone();
            async move { crate::auth::remove_unverified_accounts(&s).await.map(drop) }
        },
    );

    let s = state.clone();
    every(&mut tasks, shutdown, "visitor-stats", midnight, move || {
        let s = s.clone();
        async move { crate::visitors::aggregate_yesterday(&s.db).await.map(drop) }
    });

    every(&mut tasks, shutdown, "retention", three_am, move || {
        let s = state.clone();
        async move { crate::retention::run_daily(&s).await }
    });
    tasks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(raw: &str) -> DateTime<Utc> {
        raw.parse().unwrap()
    }

    #[test]
    fn waits_until_the_next_occurrence() {
        let three = NaiveTime::from_hms_opt(3, 0, 0).unwrap();
        assert_eq!(
            until_next(at("2024-05-01T01:30:00Z"), three),
            Duration::from_secs(90 * 60)
        );
        assert_eq!(
            until_next(at("2024-05-01T03:00:00Z"), three),
            Duration::from_secs(24 * 3600)
        );
        assert_eq!(
            until_next(at("2024-05-01T23:59:59Z"), NaiveTime::MIN),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn aligns_to_whole_minutes() {
        assert_eq!(
            until_next_minute(at("2024-05-01T10:00:45Z")),
            Duration::from_secs(15)
        );
        assert_eq!(
            until_next_minute(at("2024-05-01T10:00:00Z")),
            Duration::from_secs(60)
        );
        assert_eq!(
            until_next_minute(at("2024-05-01T10:00:59.500Z")),
            Duration::from_millis(500)
        );
    }
}

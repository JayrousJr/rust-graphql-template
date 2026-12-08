use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use super::MailJob;
use super::queue::RedisMailQueue;
use super::templates::{self, LinkEmail, Rendered};
use super::transport::{Email, Mailer, SendError};
use crate::common::Timestamp;
use crate::config::Config;
use crate::i18n::I18n;

/// Renders a job into an email and sends it.
pub struct MailWorker {
    pub config: Arc<Config>,
    pub i18n: Arc<I18n>,
    pub db: PgPool,
    pub mailer: Arc<dyn Mailer>,
}

impl MailWorker {
    fn t(&self, locale: &str, key: &str, args: &[(&str, &str)]) -> String {
        self.i18n.translate(locale, key, args)
    }

    pub fn render(&self, job: &MailJob) -> Email {
        let (subject, Rendered { html, text }) = match job {
            MailJob::VerificationEmail {
                first_name,
                token,
                locale,
                ..
            } => self.link_email(
                "verification",
                locale,
                first_name,
                &format!(
                    "{}/auth/verify-email?token={token}",
                    self.config.app_url.trim_end_matches('/')
                ),
            ),
            MailJob::PasswordResetEmail {
                first_name,
                token,
                locale,
                ..
            } => self.link_email(
                "password_reset",
                locale,
                first_name,
                &format!(
                    "{}/auth/reset-password?token={token}",
                    self.config.frontend_url.trim_end_matches('/')
                ),
            ),
            MailJob::CampaignEmail {
                subject,
                body_html,
                body_text,
                ..
            } => (
                subject.clone(),
                templates::campaign_email(body_html, body_text),
            ),
            MailJob::NewsletterConfirmation {
                first_name,
                locale,
                kind,
                ..
            } => {
                let key = |part: &str| format!("mail.newsletter.{}_{part}", kind.as_str());
                (
                    self.t(locale, &key("subject"), &[]),
                    templates::newsletter_confirmation(
                        &self.t(locale, &key("greeting"), &[("firstName", first_name)]),
                        &self.t(locale, &key("body"), &[]),
                    ),
                )
            }
        };
        Email {
            to: job.recipient().to_owned(),
            subject,
            html,
            text,
        }
    }

    fn link_email(
        &self,
        kind: &str,
        locale: &str,
        first_name: &str,
        url: &str,
    ) -> (String, Rendered) {
        let t = |part: &str, args: &[(&str, &str)]| {
            self.t(locale, &format!("mail.{kind}.{part}"), args)
        };
        (
            t("subject", &[]),
            templates::link_email(&LinkEmail {
                url,
                greeting: &t("greeting", &[("firstName", first_name)]),
                body: &t("body", &[]),
                cta: &t("cta", &[]),
                expiry: &t("expiry", &[]),
                ignore: &t("ignore", &[]),
            }),
        )
    }

    /// Sends one job. Campaign emails also record the outcome on their recipient row.
    pub async fn process(&self, job: &MailJob) -> Result<(), SendError> {
        let email = self.render(job);
        let result = self.mailer.send(&email).await;

        if let MailJob::CampaignEmail {
            campaign_recipient_id,
            ..
        } = job
        {
            let update = match &result {
                Ok(()) => sqlx::query(
                    "UPDATE campaign_recipients SET status = 'SENT', sent_at = $1, error = NULL, updated_at = $1 WHERE id = $2",
                )
                .bind(Timestamp::now())
                .bind(campaign_recipient_id),
                Err(err) => sqlx::query(
                    "UPDATE campaign_recipients SET status = 'FAILED', error = $3, updated_at = $1 WHERE id = $2",
                )
                .bind(Timestamp::now())
                .bind(campaign_recipient_id)
                .bind(err.to_string()),
            };
            update.execute(&self.db).await?;
        }

        result?;
        tracing::info!("Sent {} to {}", job.name(), email.to);
        Ok(())
    }

    /// Pulls jobs until cancelled. A failed job is retried with backoff,
    /// then parked in the failed list.
    pub async fn run(self, queue: RedisMailQueue, shutdown: CancellationToken) {
        loop {
            let popped = tokio::select! {
                () = shutdown.cancelled() => return,
                popped = queue.pop(Duration::from_secs(1)) => popped,
            };
            let envelope = match popped {
                Ok(Some(envelope)) => envelope,
                Ok(None) => continue,
                Err(err) => {
                    tracing::error!(error = %err, "mail queue unavailable; retrying in 5s");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
            if let Err(err) = self.process(&envelope.job).await {
                let name = envelope.job.name();
                let id = envelope.id.clone();
                match queue.retry_or_fail(envelope).await {
                    Ok(true) => tracing::warn!("Mail job {id} ({name}) failed, will retry: {err}"),
                    Ok(false) => tracing::error!("Mail job {id} ({name}) failed: {err}"),
                    Err(redis) => {
                        tracing::error!(error = %redis, "could not reschedule mail job {id}")
                    }
                }
            }
        }
    }
}

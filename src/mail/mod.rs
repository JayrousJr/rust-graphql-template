pub mod queue;
pub mod templates;
pub mod transport;
pub mod worker;

use serde::{Deserialize, Serialize};

pub use queue::{MailQueue, MemoryMailQueue, RedisMailQueue};
pub use transport::{Email, Mailer};

/// One email to send, as queued. Field names match the NestJS BullMQ job
/// payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "name", content = "data", rename_all = "kebab-case")]
pub enum MailJob {
    #[serde(rename_all = "camelCase")]
    VerificationEmail {
        email: String,
        first_name: String,
        token: String,
        locale: String,
    },
    #[serde(rename_all = "camelCase")]
    PasswordResetEmail {
        email: String,
        first_name: String,
        token: String,
        locale: String,
    },
    #[serde(rename_all = "camelCase")]
    CampaignEmail {
        email: String,
        subject: String,
        body_html: String,
        body_text: String,
        campaign_recipient_id: i32,
    },
    #[serde(rename_all = "camelCase")]
    NewsletterConfirmation {
        email: String,
        first_name: String,
        locale: String,
        #[serde(rename = "type")]
        kind: NewsletterChange,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NewsletterChange {
    Subscribe,
    Unsubscribe,
}

impl NewsletterChange {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Subscribe => "subscribe",
            Self::Unsubscribe => "unsubscribe",
        }
    }
}

impl MailJob {
    pub fn name(&self) -> &'static str {
        match self {
            Self::VerificationEmail { .. } => "verification-email",
            Self::PasswordResetEmail { .. } => "password-reset-email",
            Self::CampaignEmail { .. } => "campaign-email",
            Self::NewsletterConfirmation { .. } => "newsletter-confirmation",
        }
    }

    pub fn recipient(&self) -> &str {
        match self {
            Self::VerificationEmail { email, .. }
            | Self::PasswordResetEmail { email, .. }
            | Self::CampaignEmail { email, .. }
            | Self::NewsletterConfirmation { email, .. } => email,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_like_the_nestjs_job_payloads() {
        let job = MailJob::NewsletterConfirmation {
            email: "a@b.co".into(),
            first_name: "Ann".into(),
            locale: "sw".into(),
            kind: NewsletterChange::Unsubscribe,
        };
        let json = serde_json::to_value(&job).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "name": "newsletter-confirmation",
                "data": { "email": "a@b.co", "firstName": "Ann", "locale": "sw", "type": "unsubscribe" }
            })
        );
        assert_eq!(serde_json::from_value::<MailJob>(json).unwrap(), job);
        assert_eq!(job.name(), "newsletter-confirmation");
    }
}

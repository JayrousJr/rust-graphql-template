use std::sync::{Arc, Mutex};
use std::time::Duration;

use lettre::message::MultiPart;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

use crate::config::{MailTransport, SmtpConfig};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Email {
    pub to: String,
    pub subject: String,
    pub html: String,
    pub text: String,
}

pub type SendError = Box<dyn std::error::Error + Send + Sync>;

#[async_trait::async_trait]
pub trait Mailer: Send + Sync {
    async fn send(&self, email: &Email) -> Result<(), SendError>;
}

/// Chosen from the configuration: SMTP, Resend, or log-and-skip.
pub fn from_config(
    transport: &MailTransport,
    http: reqwest::Client,
) -> Result<Arc<dyn Mailer>, SendError> {
    Ok(match transport {
        MailTransport::Smtp(config) => {
            tracing::info!("Mail transport: SMTP ({})", config.host);
            Arc::new(Smtp::new(config)?)
        }
        MailTransport::Resend { api_key, from } => {
            tracing::info!("Mail transport: Resend");
            Arc::new(Resend {
                http,
                api_key: api_key.clone(),
                from: from.clone(),
                endpoint: "https://api.resend.com/emails".into(),
            })
        }
        MailTransport::Log => {
            tracing::warn!("No mail transport configured (set MAIL_MAILER=smtp or RESEND_API_KEY)");
            Arc::new(LogOnly)
        }
    })
}

pub struct Smtp {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: String,
}

impl Smtp {
    pub fn new(config: &SmtpConfig) -> Result<Self, SendError> {
        let builder = if config.implicit_tls {
            AsyncSmtpTransport::<Tokio1Executor>::relay(&config.host)?
        } else {
            AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&config.host)?
        };
        let mut builder = builder
            .port(config.port)
            .timeout(Some(Duration::from_secs(30)));
        if let (Some(user), Some(password)) = (&config.user, &config.password) {
            builder = builder.credentials(Credentials::new(user.clone(), password.clone()));
        }
        Ok(Self {
            transport: builder.build(),
            from: config.from.clone(),
        })
    }
}

#[async_trait::async_trait]
impl Mailer for Smtp {
    async fn send(&self, email: &Email) -> Result<(), SendError> {
        let message = Message::builder()
            .from(self.from.parse()?)
            .to(email.to.parse()?)
            .subject(&email.subject)
            .multipart(MultiPart::alternative_plain_html(
                email.text.clone(),
                email.html.clone(),
            ))?;
        self.transport.send(message).await?;
        Ok(())
    }
}

pub struct Resend {
    pub http: reqwest::Client,
    pub api_key: String,
    pub from: String,
    pub endpoint: String,
}

#[async_trait::async_trait]
impl Mailer for Resend {
    async fn send(&self, email: &Email) -> Result<(), SendError> {
        let response = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .json(&serde_json::json!({
                "from": self.from,
                "to": email.to,
                "subject": email.subject,
                "html": email.html,
                "text": email.text,
            }))
            .send()
            .await?;
        if response.status().is_success() {
            Ok(())
        } else {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            Err(format!("Resend answered {status}: {body}").into())
        }
    }
}

pub struct LogOnly;

#[async_trait::async_trait]
impl Mailer for LogOnly {
    async fn send(&self, email: &Email) -> Result<(), SendError> {
        tracing::warn!("No mail transport — skipping email to {}", email.to);
        Ok(())
    }
}

/// Collects sent emails; for tests.
#[derive(Clone, Default)]
pub struct Outbox(pub Arc<Mutex<Vec<Email>>>);

impl Outbox {
    pub fn sent(&self) -> Vec<Email> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[async_trait::async_trait]
impl Mailer for Outbox {
    async fn send(&self, email: &Email) -> Result<(), SendError> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(email.clone());
        Ok(())
    }
}

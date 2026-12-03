//! Sending mail through the configured SMTP server.

use std::time::Duration;

use anyhow::Context;
use lettre::message::header::ContentType;
use lettre::message::Mailbox;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

use super::settings::{EmailConfig, Encryption};

const TIMEOUT: Duration = Duration::from_secs(30);

pub struct Mailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
    reply_to: Option<Mailbox>,
}

impl Mailer {
    /// Checks the settings; nothing connects until a mail is sent.
    pub fn new(c: &EmailConfig) -> anyhow::Result<Self> {
        anyhow::ensure!(!c.host.is_empty(), "email.host is required");
        let mailbox = |key: &str, v: &str| -> anyhow::Result<Mailbox> {
            v.parse()
                .with_context(|| format!("email.{key}: {v:?} is not a mail address"))
        };
        let from = mailbox("from", &c.from)?;
        let reply_to = match c.reply_to.as_str() {
            "" => None,
            v => Some(mailbox("replyTo", v)?),
        };
        let mut b = match c.encryption {
            Encryption::Starttls => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&c.host)?,
            Encryption::Tls => AsyncSmtpTransport::<Tokio1Executor>::relay(&c.host)?,
            Encryption::None => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&c.host),
        };
        if let Some(port) = c.port {
            b = b.port(port);
        }
        if !c.username.is_empty() {
            if c.encryption == Encryption::None {
                tracing::warn!("email: the SMTP password is sent without encryption");
            }
            b = b.credentials(Credentials::new(c.username.clone(), c.password.clone()));
        }
        Ok(Self {
            transport: b.timeout(Some(TIMEOUT)).build(),
            from,
            reply_to,
        })
    }

    /// Sends a plain text mail.
    pub async fn send(&self, to: Address, subject: &str, text: String) -> anyhow::Result<()> {
        let mut m = Message::builder()
            .from(self.from.clone())
            .to(Mailbox::new(None, to))
            .subject(subject)
            .header(ContentType::TEXT_PLAIN);
        if let Some(r) = &self.reply_to {
            m = m.reply_to(r.clone());
        }
        self.transport.send(m.body(text)?).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(encryption: Encryption) -> EmailConfig {
        EmailConfig {
            host: "smtp.example.com".into(),
            encryption,
            username: "u".into(),
            password: "p".into(),
            from: "Goatgan Repo <goatgan@example.com>".into(),
            ..Default::default()
        }
    }

    /// Building loads the TLS stack, so a missing crypto provider or
    /// certificate verifier shows here and not at the first reset request.
    #[tokio::test]
    async fn every_encryption_builds() {
        for e in [Encryption::Starttls, Encryption::Tls, Encryption::None] {
            Mailer::new(&config(e)).unwrap();
        }
    }

    #[tokio::test]
    async fn bad_settings_name_the_key() {
        for (key, c) in [
            (
                "email.host",
                EmailConfig {
                    host: String::new(),
                    ..config(Encryption::Tls)
                },
            ),
            (
                "email.from",
                EmailConfig {
                    from: "nobody".into(),
                    ..config(Encryption::Tls)
                },
            ),
            (
                "email.replyTo",
                EmailConfig {
                    reply_to: "@".into(),
                    ..config(Encryption::Tls)
                },
            ),
        ] {
            let err = Mailer::new(&c).err().expect(key).to_string();
            assert!(err.contains(key), "{err}");
        }
    }
}

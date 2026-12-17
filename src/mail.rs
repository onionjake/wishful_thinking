//! Outgoing email: password-reset links and family invites.
//!
//! Mail goes out through an SMTP server that the app signs in to like a mail client (see
//! `WT_SMTP_*` in the README). Without one, the features that send email are hidden, unless
//! `WT_MAIL_LOG=1` asks for emails to be written to the log instead (for local development).
//!
//! Every email is first recorded in `email_log` by [`allow`], which enforces the limits: the
//! server is someone else's and its reputation is at stake, and anyone can make accounts.

use std::sync::{Arc, Mutex};

use lettre::message::{header::ContentType, Mailbox};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

use crate::db::Db;

/// How to send mail, as configured.
#[derive(Clone, Debug)]
pub enum MailConfig {
    /// No email: the features that need it are hidden.
    Off,
    /// Write each email to the log instead of sending it.
    Log,
    /// Keep sent emails in memory, for tests to read back with [`Mailer::sent`].
    Memory,
    Smtp(SmtpConfig),
}

#[derive(Clone)]
pub struct SmtpConfig {
    pub host: String,
    /// 465 means TLS from the start; any other port must offer STARTTLS.
    pub port: u16,
    pub user: String,
    pub password: String,
    /// The From address, e.g. `Wishful Thinking <wishes@example.com>`.
    pub from: String,
    /// At most this many emails in any 24 hours, from the whole site.
    pub daily_limit: i64,
}

// Never print the password.
impl std::fmt::Debug for SmtpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmtpConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("from", &self.from)
            .field("daily_limit", &self.daily_limit)
            .finish_non_exhaustive()
    }
}

/// One plain-text email.
#[derive(Clone, Debug)]
pub struct Email {
    pub to: String,
    /// Where replies go, when that isn't the From address (an invite's replies go to the inviter).
    pub reply_to: Option<Mailbox>,
    pub subject: String,
    pub body: String,
}

#[derive(Clone)]
pub struct Mailer(Inner);

#[derive(Clone)]
enum Inner {
    Off,
    Log,
    Memory(Arc<Mutex<Vec<Email>>>),
    Smtp {
        transport: AsyncSmtpTransport<Tokio1Executor>,
        from: Mailbox,
    },
}

/// The site-wide daily limit when mail is logged or kept in memory.
const DEFAULT_DAILY_LIMIT: i64 = 100;

impl Mailer {
    pub fn new(config: &MailConfig) -> anyhow::Result<Self> {
        Ok(Mailer(match config {
            MailConfig::Off => Inner::Off,
            MailConfig::Log => Inner::Log,
            MailConfig::Memory => Inner::Memory(Arc::default()),
            MailConfig::Smtp(c) => {
                let builder = if c.port == 465 {
                    AsyncSmtpTransport::<Tokio1Executor>::relay(&c.host)?
                } else {
                    AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&c.host)?
                };
                let transport = builder
                    .port(c.port)
                    .credentials(Credentials::new(c.user.clone(), c.password.clone()))
                    .timeout(Some(std::time::Duration::from_secs(30)))
                    .build();
                Inner::Smtp {
                    transport,
                    from: parse_from(&c.from)?,
                }
            }
        }))
    }

    /// Whether the app can send email (sending it to the log counts).
    pub fn enabled(&self) -> bool {
        !matches!(self.0, Inner::Off)
    }

    /// Send an email and wait for the mail server to take it.
    pub async fn send_now(&self, email: Email) -> anyhow::Result<()> {
        match &self.0 {
            Inner::Off => anyhow::bail!("email is turned off"),
            Inner::Log => tracing::info!(
                to = %email.to,
                subject = %email.subject,
                "email (WT_MAIL_LOG is set, so it's logged instead of sent):\n{}",
                email.body
            ),
            Inner::Memory(sent) => sent.lock().unwrap().push(email),
            Inner::Smtp { transport, from } => {
                transport.send(build(from, &email)?).await?;
                tracing::info!(subject = %email.subject, "email sent");
            }
        }
        Ok(())
    }

    /// Send an email in the background, logging a failure rather than reporting it: the person
    /// asking for a reset link mustn't learn whether the address has an account, by the answer
    /// or by how long it takes. Tests' in-memory mailer records it straight away.
    pub fn send(&self, email: Email) {
        if let Inner::Memory(sent) = &self.0 {
            sent.lock().unwrap().push(email);
            return;
        }
        let mailer = self.clone();
        tokio::spawn(async move {
            let subject = email.subject.clone();
            if let Err(e) = mailer.send_now(email).await {
                tracing::warn!(error = %e, %subject, "email failed");
            }
        });
    }

    /// Everything sent so far, for the in-memory mailer tests use; empty otherwise.
    pub fn sent(&self) -> Vec<Email> {
        match &self.0 {
            Inner::Memory(sent) => sent.lock().unwrap().clone(),
            _ => Vec::new(),
        }
    }
}

fn parse_from(from: &str) -> anyhow::Result<Mailbox> {
    from.parse()
        .map_err(|e| anyhow::anyhow!("WT_MAIL_FROM {from:?} isn't an email address: {e}"))
}

fn build(from: &Mailbox, email: &Email) -> anyhow::Result<Message> {
    // lettre doesn't add a Message-ID by itself, and some spam filters count that against a
    // message. Use the From address's domain rather than this machine's name.
    let id = format!(
        "<{}@{}>",
        crate::util::random_token(18),
        from.email.domain()
    );
    let mut m = Message::builder()
        .from(from.clone())
        .to(email.to.parse()?)
        .subject(&email.subject)
        .message_id(Some(id))
        .header(ContentType::TEXT_PLAIN);
    if let Some(reply_to) = &email.reply_to {
        m = m.reply_to(reply_to.clone());
    }
    Ok(m.body(email.body.clone())?)
}

/// A display name and address as one mailbox, for Reply-To; `None` if the address won't parse.
pub fn mailbox(name: &str, email: &str) -> Option<Mailbox> {
    let addr = email.parse::<lettre::Address>().ok()?;
    Some(Mailbox::new(Some(name.to_string()), addr))
}

/// Whether this looks like an address we can send to.
pub fn valid_address(email: &str) -> bool {
    email.len() <= 254 && email.parse::<lettre::Address>().is_ok()
}

/// What an email is, for its limits.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Reset,
    Invite,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Reset => "reset",
            Kind::Invite => "invite",
        }
    }
}

/// Any one address gets at most this many emails of each kind a day, and one every few minutes
/// (counted per kind, so invites can't stop someone getting a reset link).
const PER_ADDRESS_PER_DAY: i64 = 5;
const PER_ADDRESS_GAP_MINUTES: i64 = 2;
/// One person can send at most this many invites a day.
const INVITES_PER_SENDER_PER_DAY: i64 = 20;
/// Invites stop at this share of the site's daily limit, leaving the rest for reset links.
const INVITE_SHARE_PERCENT: i64 = 80;

/// Why an email wasn't allowed.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// The whole site has sent its day's worth.
    SiteLimit,
    /// This address was sent a lot lately.
    AddressLimit,
    /// This person has sent a lot of invites today.
    SenderLimit,
}

/// Check an email against the limits and, if it's allowed, record it as sent. The log is kept
/// apart from what the email is about, so deleting a family or an account doesn't reset the
/// counts. `sender` is who asked for it to be sent (the inviter; `None` for a reset link).
pub async fn allow(
    db: &Db,
    daily_limit: i64,
    kind: Kind,
    sender: Option<i64>,
    to: &str,
) -> sqlx::Result<Result<(), Refused>> {
    let to = to.trim().to_lowercase();
    let mut tx = db.begin().await?;
    let (site, invites, address, address_recent, by_sender): (i64, i64, i64, i64, i64) =
        sqlx::query_as(
            "SELECT COUNT(*),
                    COALESCE(SUM(kind = 'invite'), 0),
                    COALESCE(SUM(to_addr = ?1 AND kind = ?4), 0),
                    COALESCE(SUM(to_addr = ?1 AND kind = ?4
                                 AND created_at > datetime('now', '-' || ?2 || ' minutes')), 0),
                    COALESCE(SUM(sender_id = ?3 AND kind = 'invite'), 0)
               FROM email_log WHERE created_at > datetime('now', '-1 day')",
        )
        .bind(&to)
        .bind(PER_ADDRESS_GAP_MINUTES)
        .bind(sender)
        .bind(kind.as_str())
        .fetch_one(&mut *tx)
        .await?;
    let invite_limit = daily_limit * INVITE_SHARE_PERCENT / 100;
    let refused = if site >= daily_limit
        || (matches!(kind, Kind::Invite) && invites >= invite_limit)
    {
        Some(Refused::SiteLimit)
    } else if address >= PER_ADDRESS_PER_DAY || address_recent > 0 {
        Some(Refused::AddressLimit)
    } else if matches!(kind, Kind::Invite) && by_sender >= INVITES_PER_SENDER_PER_DAY {
        Some(Refused::SenderLimit)
    } else {
        None
    };
    if let Some(refused) = refused {
        tracing::warn!(?kind, ?refused, "email not sent: over a limit");
        return Ok(Err(refused));
    }
    sqlx::query("INSERT INTO email_log (kind, sender_id, to_addr) VALUES (?, ?, ?)")
        .bind(kind.as_str())
        .bind(sender)
        .bind(&to)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Ok(()))
}

/// The site-wide daily limit for this configuration.
pub fn daily_limit(config: &MailConfig) -> i64 {
    match config {
        MailConfig::Smtp(c) => c.daily_limit,
        _ => DEFAULT_DAILY_LIMIT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn email(reply_to: Option<Mailbox>) -> Email {
        Email {
            to: "sarah@example.com".into(),
            reply_to,
            subject: "Zoë invited you to \"The Lees\", the family".into(),
            body: "Hi\n".into(),
        }
    }

    /// The From address production uses, and inviters with awkward names, make real messages.
    #[test]
    fn production_shaped_messages_build() {
        let from = parse_from("Wishful Thinking <wishes@willoughbys.net>").unwrap();
        for name in ["Zoë O'Brien", "Lee, Sarah", "\"Nana\" Smith", "José 🎁", "a\\b"] {
            let reply_to = mailbox(name, "zoe@example.com").expect(name);
            let raw = String::from_utf8(build(&from, &email(Some(reply_to))).unwrap().formatted())
                .unwrap();
            assert!(raw.contains("From: \"Wishful Thinking\" <wishes@willoughbys.net>") || raw.contains("From: Wishful Thinking <wishes@willoughbys.net>"), "{raw}");
            assert!(raw.contains("Reply-To:"), "{raw}");
            assert!(raw.contains("<zoe@example.com>"), "{raw}");
            assert!(raw.contains("@willoughbys.net>\r\n"), "Message-ID: {raw}");
            assert!(raw.contains("Message-ID: <"), "{raw}");
        }
        assert!(parse_from("wishes@willoughbys.net").is_ok());
        assert!(parse_from("Wishful Thinking").is_err());
        assert!(mailbox("Ann", "not an address").is_none());
    }

    /// The SMTP mailer can be set up from production-shaped settings without connecting, on
    /// either kind of port, and never prints its password.
    #[tokio::test]
    async fn smtp_mailer_builds() {
        let smtp = |port| {
            MailConfig::Smtp(SmtpConfig {
                host: "mail.example.com".into(),
                port,
                user: "wishes".into(),
                password: "hunter2-secret".into(),
                from: "Wishful Thinking <wishes@willoughbys.net>".into(),
                daily_limit: 100,
            })
        };
        assert!(Mailer::new(&smtp(465)).unwrap().enabled());
        assert!(Mailer::new(&smtp(587)).unwrap().enabled());
        assert!(!format!("{:?}", smtp(465)).contains("hunter2"));
    }

    /// Connect to a real mail server without signing in, checking TLS and its certificate:
    /// `WT_SMTP_TEST_HOST=mail.example.com cargo test -- --ignored smtp_connects`.
    #[tokio::test]
    #[ignore]
    async fn smtp_connects() {
        let host = std::env::var("WT_SMTP_TEST_HOST").expect("WT_SMTP_TEST_HOST");
        let port = std::env::var("WT_SMTP_TEST_PORT").map_or(465, |p| p.parse().unwrap());
        let builder = if port == 465 {
            AsyncSmtpTransport::<Tokio1Executor>::relay(&host).unwrap()
        } else {
            AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&host).unwrap()
        };
        let transport: AsyncSmtpTransport<Tokio1Executor> = builder.port(port).build();
        assert!(transport.test_connection().await.unwrap());
    }
}

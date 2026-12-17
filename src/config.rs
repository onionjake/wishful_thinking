use std::env;

use crate::importer::llm::{LlmConfig, LlmMode};
use crate::mail::{MailConfig, SmtpConfig};

/// Runtime configuration, read from environment variables.
#[derive(Clone, Debug)]
pub struct Config {
    pub bind: String,
    pub database_url: String,
    /// Absolute base URL used when building share links (e.g. `https://wishes.example.com`).
    /// When unset, links are derived from the request's Host header.
    pub base_url: Option<String>,
    /// Mark cookies `Secure` (enable when serving over HTTPS).
    pub secure_cookies: bool,
    /// Allow the URL importer to fetch private/loopback addresses. Only for local development.
    pub allow_private_fetch: bool,
    pub llm: Option<LlmConfig>,
    pub llm_mode: LlmMode,
    /// Where downloaded pictures are kept: an `object_store` URL (`file:///…`, `memory:///`, or
    /// `s3://…` once that feature is enabled) or a directory. Defaults to `storage/` next to the
    /// database file.
    pub storage_url: String,
    /// How email is sent (password resets, invites).
    pub mail: MailConfig,
}

fn var(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn flag(name: &str) -> bool {
    matches!(var(name).as_deref(), Some("1" | "true" | "yes" | "on"))
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let llm = LlmConfig::from_env()?;
        let llm_mode = match var("WT_LLM_MODE").as_deref() {
            None => LlmMode::Fallback,
            Some(m) => m.parse()?,
        };
        let database_url = var("WT_DATABASE_URL").unwrap_or_else(|| "sqlite://wishful.db".into());
        let storage_url = match var("WT_STORAGE_URL") {
            Some(url) => url,
            None => default_storage(&database_url)?,
        };
        Ok(Config {
            bind: var("WT_BIND").unwrap_or_else(|| "127.0.0.1:3000".into()),
            database_url,
            base_url: var("WT_BASE_URL").map(|u| u.trim_end_matches('/').to_string()),
            secure_cookies: flag("WT_SECURE_COOKIES"),
            allow_private_fetch: flag("WT_ALLOW_PRIVATE_FETCH"),
            llm,
            llm_mode,
            storage_url,
            // A mistake here turns email off rather than stopping the whole site.
            mail: mail_from_env().unwrap_or_else(|e| {
                tracing::error!("email disabled: {e:#}");
                MailConfig::Off
            }),
        })
    }

    /// A configuration suitable for tests: in-memory database, no LLM.
    pub fn for_tests() -> Self {
        Config {
            bind: "127.0.0.1:0".into(),
            database_url: "sqlite::memory:".into(),
            base_url: Some("http://wishful.test".into()),
            secure_cookies: false,
            allow_private_fetch: true,
            llm: None,
            llm_mode: LlmMode::Off,
            storage_url: "memory:///".into(),
            mail: MailConfig::Memory,
        }
    }
}

/// `storage/` beside the SQLite file, so the database and its pictures live (and get backed up)
/// together. An in-memory database gets in-memory storage.
fn default_storage(database_url: &str) -> anyhow::Result<String> {
    use std::str::FromStr;
    if database_url.contains(":memory:") {
        return Ok("memory:///".into());
    }
    let opts = sqlx::sqlite::SqliteConnectOptions::from_str(database_url)?;
    let dir = opts
        .get_filename()
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."))
        .join("storage");
    Ok(dir.to_string_lossy().into_owned())
}

/// `WT_SMTP_HOST` (with `WT_SMTP_USER`, `WT_SMTP_PASSWORD`, `WT_MAIL_FROM` and optionally
/// `WT_SMTP_PORT`, default 465, and `WT_MAIL_DAILY_LIMIT`, default 100) sends real email;
/// otherwise `WT_MAIL_LOG=1` logs it.
pub fn mail_from_env() -> anyhow::Result<MailConfig> {
    let Some(host) = var("WT_SMTP_HOST") else {
        return Ok(if flag("WT_MAIL_LOG") {
            MailConfig::Log
        } else {
            MailConfig::Off
        });
    };
    let need = |name: &str| {
        var(name).ok_or_else(|| anyhow::anyhow!("WT_SMTP_HOST is set, so {name} is needed too"))
    };
    let port = match var("WT_SMTP_PORT") {
        None => 465,
        Some(p) => p
            .parse()
            .map_err(|_| anyhow::anyhow!("WT_SMTP_PORT {p:?} isn't a port number"))?,
    };
    Ok(MailConfig::Smtp(SmtpConfig {
        host,
        port,
        user: need("WT_SMTP_USER")?,
        password: need("WT_SMTP_PASSWORD")?,
        from: need("WT_MAIL_FROM")?,
        daily_limit: match var("WT_MAIL_DAILY_LIMIT") {
            None => 100,
            Some(n) => n
                .parse()
                .map_err(|_| anyhow::anyhow!("WT_MAIL_DAILY_LIMIT {n:?} isn't a number"))?,
        },
    }))
}

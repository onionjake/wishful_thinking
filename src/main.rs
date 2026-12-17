use std::str::FromStr;

use sqlx::sqlite::SqliteConnectOptions;
use tracing_subscriber::EnvFilter;
use wishful_thinking::{app, auth, db, images, AppState, Config};

const USAGE: &str =
    "usage: wishful_thinking [reset-password EMAIL | test-email ADDRESS | retry-pictures | reset-pictures]";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => {}
        ["reset-password", email] => return reset_password(email).await,
        ["test-email", to] => return test_email(to).await,
        ["retry-pictures"] => return retry_pictures().await,
        ["reset-pictures"] => return reset_pictures().await,
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "wishful_thinking=info,tower_http=info".into()),
        )
        .init();

    let config = Config::from_env()?;
    match &config.llm {
        Some(llm) => {
            tracing::info!(provider = ?llm.kind, model = %llm.model, mode = ?config.llm_mode, "LLM-assisted import enabled")
        }
        None => tracing::info!("LLM-assisted import disabled (set WT_LLM_PROVIDER to enable)"),
    }
    let bind = config.bind.clone();
    let state = AppState::new(config).await?;
    tracing::info!(storage = ?state.storage, "pictures are kept in this store");
    match (&state.config.mail, state.mailer.enabled()) {
        (wishful_thinking::mail::MailConfig::Smtp(smtp), true) => {
            tracing::info!(host = %smtp.host, port = smtp.port, from = %smtp.from, "email enabled")
        }
        (wishful_thinking::mail::MailConfig::Log, _) => {
            tracing::info!("email is written to the log (WT_MAIL_LOG)")
        }
        _ => tracing::info!("email disabled"),
    }
    images::spawn_worker(state.clone());

    // Expired sessions, reset links, OAuth codes and app connections are swept hourly.
    let db = state.db.clone();
    tokio::spawn(async move {
        loop {
            let now = time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default();
            if let Err(e) = sqlx::query("DELETE FROM sessions WHERE expires_at < ?")
                .bind(now)
                .execute(&db)
                .await
            {
                tracing::warn!(error = %e, "session cleanup failed");
            }
            for sweep in [
                "DELETE FROM password_resets WHERE used = 1 OR expires_at < datetime('now')",
                "DELETE FROM email_log WHERE created_at < datetime('now', '-2 days')",
            ] {
                if let Err(e) = sqlx::query(sweep).execute(&db).await {
                    tracing::warn!(error = %e, "reset link or email log cleanup failed");
                }
            }
            if let Err(e) = wishful_thinking::oauth::sweep(&db).await {
                tracing::warn!(error = %e, "OAuth cleanup failed");
            }
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        }
    });

    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!(
        "Wishful Thinking listening on http://{}",
        listener.local_addr()?
    );
    axum::serve(listener, app(state)).await?;
    Ok(())
}

/// `wishful_thinking test-email ADDRESS`: send one email with the server's mail settings and
/// say whether the mail server took it. Doesn't count towards the sending limits.
async fn test_email(to: &str) -> anyhow::Result<()> {
    let mail = wishful_thinking::config::mail_from_env()?;
    let mailer = wishful_thinking::mail::Mailer::new(&mail)?;
    match &mail {
        wishful_thinking::mail::MailConfig::Smtp(smtp) => {
            println!("Sending through {}:{} as {} ...", smtp.host, smtp.port, smtp.from)
        }
        _ => anyhow::bail!("no mail server set up (WT_SMTP_HOST is empty)"),
    }
    mailer
        .send_now(wishful_thinking::mail::Email {
            to: to.to_string(),
            reply_to: None,
            subject: "Wishful Thinking test email".into(),
            body: "This is a test email from Wishful Thinking. If you can read it, email works.\n"
                .into(),
        })
        .await?;
    println!("The mail server took it. Check {to}'s inbox (and spam folder).");
    Ok(())
}

/// `wishful_thinking reset-password EMAIL`: print a new password for the account and sign it
/// out everywhere. The app sends no email, so this is how someone who forgot their password gets back in.
async fn reset_password(email: &str) -> anyhow::Result<()> {
    let db = existing_db().await?;
    match auth::reset_password(&db, email).await? {
        Some(password) => println!("New password for {email}: {password}"),
        None => anyhow::bail!("no account with email {email}"),
    }
    Ok(())
}

/// `wishful_thinking retry-pictures`: give pictures that ran out of download attempts (say,
/// after a long outage) a fresh set. Stored pictures are untouched.
async fn retry_pictures() -> anyhow::Result<()> {
    let db = existing_db().await?;
    let reset = images::retry_all(&db).await?;
    println!("Gave {reset} pictures fresh download attempts. Restart the server to start at once.");
    Ok(())
}

/// `wishful_thinking reset-pictures`: forget every stored picture so each wish shows its original
/// address and downloads it again. For when the picture store's files really are lost; the
/// server won't conclude that by itself, since an empty store usually means a wrong path.
async fn reset_pictures() -> anyhow::Result<()> {
    let db = existing_db().await?;
    let storage = wishful_thinking::storage::Storage::open(&Config::from_env()?.storage_url)?;
    let detached = images::reset_all(&db, &storage).await?;
    println!(
        "Forgot the stored pictures of {detached} wishes and gifts. Restart the server; it will download them again."
    );
    Ok(())
}

async fn existing_db() -> anyhow::Result<db::Db> {
    let config = Config::from_env()?;
    // Pointed at the wrong place, connecting would create an empty database instead.
    let opts = SqliteConnectOptions::from_str(&config.database_url)?;
    let path = opts.get_filename();
    anyhow::ensure!(
        path.exists(),
        "no database at {} (set WT_DATABASE_URL)",
        path.display()
    );
    db::connect(&config.database_url).await
}

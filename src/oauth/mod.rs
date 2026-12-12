//! OAuth 2.1 so AI agents (MCP clients) can act for someone without their password.
//!
//! Wishful Thinking is its own authorization server: someone signed in to the site approves an
//! app on a consent page, and the app gets a short-lived access token for `/mcp` plus a refresh
//! token. Tokens are random and stored only as SHA-256 hashes, like sessions. Each approval is a
//! grant row, which the Account page lists as a connected app and can disconnect.
//!
//! The endpoints (discovery metadata, registration, authorize, token) are in [`endpoints`].

pub mod endpoints;

use crate::db::{Db, User};
use crate::util;

/// Read lists, wishes, the shopping list, gift history and families.
pub const SCOPE_READ: &str = "wishlists:read";
/// Change them: add wishes, reserve gifts, make lists...
pub const SCOPE_WRITE: &str = "wishlists:write";
pub const ALL_SCOPES: &str = "wishlists:read wishlists:write";

const ACCESS_TOKEN_SECS: i64 = 3600;
const REFRESH_TOKEN_DAYS: i64 = 90;
const ACCESS_PREFIX: &str = "wta_";
const REFRESH_PREFIX: &str = "wtr_";

/// The scope to grant for a request: the known scopes asked for, or everything if none were.
/// Writing implies reading.
pub fn normalize_scope(requested: Option<&str>) -> String {
    let asked: Vec<&str> = requested
        .unwrap_or("")
        .split_whitespace()
        .filter(|s| *s == SCOPE_READ || *s == SCOPE_WRITE)
        .collect();
    if asked.is_empty() || asked.contains(&SCOPE_WRITE) {
        ALL_SCOPES.into()
    } else {
        SCOPE_READ.into()
    }
}

pub fn scope_can_write(scope: &str) -> bool {
    scope.split_whitespace().any(|s| s == SCOPE_WRITE)
}

/// Who an access token acts for, and what it may do.
#[derive(Clone, Debug)]
pub struct Grant {
    pub id: i64,
    pub user: User,
    pub can_write: bool,
    pub client_name: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Tokens {
    pub access_token: String,
    pub token_type: &'static str,
    pub expires_in: i64,
    pub refresh_token: String,
    pub scope: String,
}

fn now() -> String {
    rfc3339(time::OffsetDateTime::now_utc())
}

fn rfc3339(t: time::OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn new_pair(scope: &str) -> (Tokens, String, String) {
    let access = format!("{ACCESS_PREFIX}{}", util::random_token(32));
    let refresh = format!("{REFRESH_PREFIX}{}", util::random_token(32));
    let now = time::OffsetDateTime::now_utc();
    let access_exp = rfc3339(now + time::Duration::seconds(ACCESS_TOKEN_SECS));
    let refresh_exp = rfc3339(now + time::Duration::days(REFRESH_TOKEN_DAYS));
    (
        Tokens {
            access_token: access,
            token_type: "Bearer",
            expires_in: ACCESS_TOKEN_SECS,
            refresh_token: refresh,
            scope: scope.to_string(),
        },
        access_exp,
        refresh_exp,
    )
}

/// Start a grant: `user_id` lets `client_id` act for them with `scope`.
pub async fn issue(db: &Db, client_id: &str, user_id: i64, scope: &str) -> sqlx::Result<Tokens> {
    let (tokens, access_exp, refresh_exp) = new_pair(scope);
    sqlx::query(
        "INSERT INTO oauth_grants (client_id, user_id, scope, access_hash, access_expires_at, refresh_hash, refresh_expires_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(client_id)
    .bind(user_id)
    .bind(scope)
    .bind(util::sha256_hex(&tokens.access_token))
    .bind(access_exp)
    .bind(util::sha256_hex(&tokens.refresh_token))
    .bind(refresh_exp)
    .execute(db)
    .await?;
    Ok(tokens)
}

/// Swap a refresh token for a new pair. The old refresh token stops working, so a stolen one
/// is only good until the app next refreshes. `None` if it's unknown, expired, or another app's.
pub async fn refresh(db: &Db, client_id: &str, refresh_token: &str) -> sqlx::Result<Option<Tokens>> {
    let row: Option<(i64, String)> = sqlx::query_as(
        "SELECT id, scope FROM oauth_grants
          WHERE refresh_hash = ? AND client_id = ? AND refresh_expires_at > ?",
    )
    .bind(util::sha256_hex(refresh_token))
    .bind(client_id)
    .bind(now())
    .fetch_optional(db)
    .await?;
    let Some((id, scope)) = row else {
        return Ok(None);
    };
    let (tokens, access_exp, refresh_exp) = new_pair(&scope);
    // Matching the old hash again makes two refreshes at once give only one of them new tokens.
    let updated = sqlx::query(
        "UPDATE oauth_grants SET access_hash = ?, access_expires_at = ?, refresh_hash = ?, refresh_expires_at = ?
          WHERE id = ? AND refresh_hash = ?",
    )
    .bind(util::sha256_hex(&tokens.access_token))
    .bind(access_exp)
    .bind(util::sha256_hex(&tokens.refresh_token))
    .bind(refresh_exp)
    .bind(id)
    .bind(util::sha256_hex(refresh_token))
    .execute(db)
    .await?
    .rows_affected();
    Ok((updated == 1).then_some(tokens))
}

#[derive(sqlx::FromRow)]
struct GrantRow {
    id: i64,
    scope: String,
    client_name: String,
    user_id: i64,
    email: String,
    display_name: String,
}

/// The grant an access token belongs to, if it's current.
pub async fn authenticate(db: &Db, access_token: &str) -> sqlx::Result<Option<Grant>> {
    if !access_token.starts_with(ACCESS_PREFIX) {
        return Ok(None);
    }
    let row: Option<GrantRow> = sqlx::query_as(
        "SELECT g.id, g.scope, c.client_name, u.id AS user_id, u.email, u.display_name
           FROM oauth_grants g JOIN users u ON u.id = g.user_id
           JOIN oauth_clients c ON c.client_id = g.client_id
          WHERE g.access_hash = ? AND g.access_expires_at > ?",
    )
    .bind(util::sha256_hex(access_token))
    .bind(now())
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    // Only roughly, so every call isn't a write.
    sqlx::query(
        "UPDATE oauth_grants SET last_used_at = datetime('now')
          WHERE id = ? AND (last_used_at IS NULL OR last_used_at < datetime('now', '-5 minutes'))",
    )
    .bind(row.id)
    .execute(db)
    .await?;
    Ok(Some(Grant {
        id: row.id,
        can_write: scope_can_write(&row.scope),
        client_name: row.client_name,
        user: User {
            id: row.user_id,
            email: row.email,
            display_name: row.display_name,
        },
    }))
}

/// Disconnect every app from an account (after a password change or reset, say).
pub async fn revoke_all(conn: impl sqlx::SqliteExecutor<'_>, user_id: i64) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM oauth_grants WHERE user_id = ?")
        .bind(user_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// An app someone connected, for the Account page.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ConnectedApp {
    pub id: i64,
    pub client_name: String,
    pub client_uri: Option<String>,
    pub scope: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

impl ConnectedApp {
    pub fn can_write(&self) -> bool {
        scope_can_write(&self.scope)
    }
    pub fn connected_on(&self) -> String {
        util::pretty_date(self.created_at.get(..10).unwrap_or(&self.created_at))
    }
    pub fn last_used(&self) -> Option<String> {
        self.last_used_at
            .as_deref()
            .map(|t| util::pretty_date(t.get(..10).unwrap_or(t)))
    }
}

pub async fn connected_apps(db: &Db, user_id: i64) -> sqlx::Result<Vec<ConnectedApp>> {
    sqlx::query_as(
        "SELECT g.id, c.client_name, c.client_uri, g.scope, g.created_at, g.last_used_at
           FROM oauth_grants g JOIN oauth_clients c ON c.client_id = g.client_id
          WHERE g.user_id = ? AND g.refresh_expires_at > ?
          ORDER BY g.created_at DESC",
    )
    .bind(user_id)
    .bind(now())
    .fetch_all(db)
    .await
}

/// Disconnect one app. Returns whether it was theirs to disconnect.
pub async fn disconnect(db: &Db, user_id: i64, grant_id: i64) -> sqlx::Result<bool> {
    Ok(sqlx::query("DELETE FROM oauth_grants WHERE id = ? AND user_id = ?")
        .bind(grant_id)
        .bind(user_id)
        .execute(db)
        .await?
        .rows_affected()
        > 0)
}

/// Forget expired codes and grants whose refresh token has run out.
pub async fn sweep(db: &Db) -> sqlx::Result<()> {
    let now = now();
    sqlx::query("DELETE FROM oauth_codes WHERE expires_at < ?")
        .bind(&now)
        .execute(db)
        .await?;
    sqlx::query("DELETE FROM oauth_grants WHERE refresh_expires_at < ?")
        .bind(&now)
        .execute(db)
        .await?;
    // Registration needs no account, so apps that registered but were never connected go.
    sqlx::query(
        "DELETE FROM oauth_clients WHERE metadata_doc = 0 AND created_at < datetime('now', ?)
            AND client_id NOT IN (SELECT client_id FROM oauth_grants)",
    )
    .bind(format!("-{} days", endpoints::UNUSED_CLIENT_DAYS))
    .execute(db)
    .await?;
    Ok(())
}

/// Record an app that registered itself (RFC 7591). Returns its new client id.
pub async fn register_client(
    db: &Db,
    client_name: &str,
    client_uri: Option<&str>,
    redirect_uris: &[String],
) -> sqlx::Result<String> {
    let client_id = format!("wtc_{}", util::random_token(18));
    sqlx::query(
        "INSERT INTO oauth_clients (client_id, client_name, client_uri, redirect_uris) VALUES (?, ?, ?, ?)",
    )
    .bind(&client_id)
    .bind(client_name)
    .bind(client_uri)
    .bind(serde_json::to_string(redirect_uris).unwrap_or_else(|_| "[]".into()))
    .execute(db)
    .await?;
    Ok(client_id)
}

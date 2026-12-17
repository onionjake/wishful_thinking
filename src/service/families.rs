//! Families: the groups lists are shared with, and the invite links that grow them.

use crate::db::{self, Db, FamilySummary};
use crate::error::{AppError, AppResult};
use crate::service::Actor;
use crate::util;

/// Start a family with the actor as its owner. Returns its id.
pub async fn create(db: &Db, actor: &Actor, name: &str, description: Option<&str>) -> AppResult<i64> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 80 {
        return Err(AppError::BadRequest(
            "Give the family a name (up to 80 characters).".into(),
        ));
    }
    let mut tx = db.begin().await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO families (name, description, created_by) VALUES (?, ?, ?) RETURNING id",
    )
    .bind(name)
    .bind(util::non_empty(description))
    .bind(actor.id())
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO family_members (family_id, user_id, role) VALUES (?, ?, 'owner')")
        .bind(id)
        .bind(actor.id())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(id)
}

/// The family summary for a member, or `NotFound` for non-members.
pub async fn member_family(db: &Db, family_id: i64, user_id: i64) -> AppResult<FamilySummary> {
    db::families_for_user(db, user_id)
        .await?
        .into_iter()
        .find(|f| f.id == family_id)
        .ok_or(AppError::NotFound)
}

/// Make an invite link for a family the actor belongs to. It can expire after `expires_days`
/// (up to a year) and stop after `max_uses` joins. Returns its token (`/join/<token>`).
pub async fn create_invite(
    db: &Db,
    actor: &Actor,
    family_id: i64,
    expires_days: Option<i64>,
    max_uses: Option<i64>,
) -> AppResult<String> {
    member_family(db, family_id, actor.id()).await?;
    let expires = expires_days.filter(|d| *d > 0).map(|d| d.min(365));
    let max_uses = max_uses.filter(|m| *m > 0);
    let token = util::random_token(18);
    sqlx::query(
        "INSERT INTO family_invites (family_id, token, created_by, expires_at, max_uses)
         VALUES (?, ?, ?, CASE WHEN ? IS NULL THEN NULL ELSE datetime('now', '+' || ? || ' days') END, ?)",
    )
    .bind(family_id)
    .bind(&token)
    .bind(actor.id())
    .bind(expires)
    .bind(expires)
    .bind(max_uses)
    .execute(db)
    .await?;
    Ok(token)
}

#[derive(sqlx::FromRow)]
pub struct InviteInfo {
    pub id: i64,
    pub family_id: i64,
    pub family_name: String,
    pub inviter_name: String,
}

/// An invite that still works.
pub async fn valid_invite(db: &Db, token: &str) -> AppResult<Option<InviteInfo>> {
    Ok(sqlx::query_as(
        "SELECT i.id, i.family_id, f.name AS family_name, u.display_name AS inviter_name
           FROM family_invites i JOIN families f ON f.id = i.family_id JOIN users u ON u.id = i.created_by
          WHERE i.token = ? AND i.revoked = 0
            AND (i.expires_at IS NULL OR i.expires_at > datetime('now'))
            AND (i.max_uses IS NULL OR i.uses < i.max_uses)",
    )
    .bind(token)
    .fetch_optional(db)
    .await?)
}

/// Join a family with an invite token. Joining one you're already in changes nothing.
pub async fn join(db: &Db, actor: &Actor, token: &str) -> AppResult<InviteInfo> {
    let Some(invite) = valid_invite(db, token).await? else {
        return Err(AppError::BadRequest(
            "This invite link has expired or was turned off. Ask whoever sent it for a new one."
                .into(),
        ));
    };
    let mut tx = db.begin().await?;
    let res = sqlx::query(
        "INSERT OR IGNORE INTO family_members (family_id, user_id, role) VALUES (?, ?, 'member')",
    )
    .bind(invite.family_id)
    .bind(actor.id())
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() > 0 {
        sqlx::query("UPDATE family_invites SET uses = uses + 1 WHERE id = ?")
            .bind(invite.id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(invite)
}

#[derive(sqlx::FromRow)]
pub struct Invite {
    pub id: i64,
    pub token: String,
    pub created_by: i64,
    pub created_by_name: String,
    pub expires_at: Option<String>,
    pub uses: i64,
    pub max_uses: Option<i64>,
    /// Who it was emailed to, if anyone.
    pub emailed_to: Option<String>,
}

/// A family's invite links that still work.
pub async fn open_invites(db: &Db, family_id: i64) -> sqlx::Result<Vec<Invite>> {
    sqlx::query_as(
        "SELECT i.id, i.token, i.created_by, u.display_name AS created_by_name, i.expires_at, i.uses, i.max_uses,
                i.emailed_to
           FROM family_invites i JOIN users u ON u.id = i.created_by
          WHERE i.family_id = ? AND i.revoked = 0
            AND (i.expires_at IS NULL OR i.expires_at > datetime('now'))
            AND (i.max_uses IS NULL OR i.uses < i.max_uses)
          ORDER BY i.id DESC",
    )
    .bind(family_id)
    .fetch_all(db)
    .await
}

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Form;
use serde::Deserialize;

use crate::auth::redirect_flash;
use crate::db::{self, FamilySummary};
use crate::error::{AppError, AppResult};
use crate::mail::Email;
use crate::templates::{render, Ctx, FamiliesPage, FamilyPage, InviteView, JoinPage};
use crate::service::families;
use crate::util;
use crate::AppState;

pub async fn families_page(State(state): State<AppState>, ctx: Ctx) -> AppResult<Response> {
    let user = ctx.require_user()?.clone();
    let families = db::families_for_user(&state.db, user.id).await?;
    render(FamiliesPage {
        ctx,
        families,
        error: None,
    })
}

#[derive(Deserialize)]
pub struct FamilyForm {
    name: String,
    description: Option<String>,
}

pub async fn create_family(
    State(state): State<AppState>,
    ctx: Ctx,
    Form(f): Form<FamilyForm>,
) -> AppResult<Response> {
    let actor = ctx.actor()?;
    match families::create(&state.db, &actor, &f.name, f.description.as_deref()).await {
        Ok(id) => Ok(redirect_flash(
            &format!("/families/{id}"),
            "ok",
            "Family created. Make an invite link to bring everyone in.",
        )),
        Err(AppError::BadRequest(msg)) => {
            let families = db::families_for_user(&state.db, actor.id()).await?;
            render(FamiliesPage {
                ctx,
                families,
                error: Some(msg),
            })
        }
        Err(e) => Err(e),
    }
}

/// The family summary for a member, or 404 for non-members.
async fn member_family(state: &AppState, family_id: i64, user_id: i64) -> AppResult<FamilySummary> {
    families::member_family(&state.db, family_id, user_id).await
}

pub async fn family_page(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let user = ctx.require_user()?.clone();
    let family = member_family(&state, id, user.id).await?;
    let members = db::family_members(&state.db, id).await?;
    let lists = db::lists_in_family(&state.db, id).await?;
    let invites = families::open_invites(&state.db, id).await?;
    let invites = invites
        .into_iter()
        .map(|i| InviteView {
            id: i.id,
            url: state.absolute(&ctx.base_url, &format!("/join/{}", i.token)),
            created_by_name: i.created_by_name,
            created_by: i.created_by,
            expires_at: i
                .expires_at
                .map(|e| util::pretty_date(&e[..10.min(e.len())])),
            uses: i.uses,
            max_uses: i.max_uses,
            emailed_to: i.emailed_to,
        })
        .collect();
    let is_owner = family.role == "owner";
    render(FamilyPage {
        ctx,
        family,
        members,
        lists,
        invites,
        is_owner,
        me: user.id,
        can_email: state.mailer.enabled(),
    })
}

pub async fn rename_family(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    Form(f): Form<FamilyForm>,
) -> AppResult<Response> {
    let user = ctx.require_user()?.clone();
    let family = member_family(&state, id, user.id).await?;
    if family.role != "owner" {
        return Err(AppError::Forbidden);
    }
    let name = f.name.trim();
    if name.is_empty() || name.chars().count() > 80 {
        return Ok(redirect_flash(
            &format!("/families/{id}"),
            "error",
            "Family names need 1–80 characters.",
        ));
    }
    sqlx::query("UPDATE families SET name = ?, description = ? WHERE id = ?")
        .bind(name)
        .bind(util::non_empty(f.description.as_deref()))
        .bind(id)
        .execute(&state.db)
        .await?;
    Ok(redirect_flash(
        &format!("/families/{id}"),
        "ok",
        "Family updated.",
    ))
}

#[derive(Deserialize)]
pub struct InviteForm {
    expires_days: Option<i64>,
    max_uses: Option<i64>,
    /// Email the new link to this address too.
    email: Option<String>,
}

pub async fn create_invite(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    Form(f): Form<InviteForm>,
) -> AppResult<Response> {
    let actor = ctx.actor()?;
    let back = format!("/families/{id}#invites");
    let to = util::non_empty(f.email.as_deref())
        .map(|e| e.to_lowercase())
        .filter(|_| state.mailer.enabled());
    if let Some(to) = &to {
        if !crate::mail::valid_address(to) {
            return Ok(redirect_flash(&back, "error", "That email address doesn't look right."));
        }
        // Check membership before anything counts against the limits.
        member_family(&state, id, actor.id()).await?;
        if let Err(refused) = state
            .allow_email(crate::mail::Kind::Invite, Some(actor.id()), to)
            .await?
        {
            use crate::mail::Refused;
            let why = match refused {
                Refused::SenderLimit => "You've emailed a lot of invites today.",
                Refused::AddressLimit => "That address was sent several emails from here lately.",
                Refused::SiteLimit => "This site has sent all the email it can today.",
            };
            return Ok(redirect_flash(
                &back,
                "error",
                &format!("{why} Nothing was sent: make a link without an email address and send it yourself, or try again tomorrow."),
            ));
        }
    }
    let token =
        families::create_invite(&state.db, &actor, id, f.expires_days, f.max_uses).await?;
    let Some(to) = to else {
        return Ok(redirect_flash(
            &back,
            "ok",
            "Invite link ready — copy it and send it to your family.",
        ));
    };
    let family = member_family(&state, id, actor.id()).await?;
    let me = ctx.require_user()?;
    let link = state.absolute(&ctx.base_url, &format!("/join/{token}"));
    let expires = match f.expires_days.filter(|d| *d > 0) {
        Some(days) => format!("The link works for {} days.\n", days.min(365)),
        None => String::new(),
    };
    let email = Email {
        to: to.clone(),
        reply_to: crate::mail::mailbox(&me.display_name, &me.email),
        subject: format!("{} invited you to {} on Wishful Thinking", me.display_name, family.name),
        body: format!(
            "{inviter} invited you to join \"{family}\" on Wishful Thinking, where your family \
             keeps wish lists and quietly reserves gifts for each other.\n\n\
             Join here (you can make an account from the link):\n{link}\n\n\
             {expires}\
             Questions? Reply to this email to reach {inviter}.\n",
            inviter = me.display_name,
            family = family.name,
        ),
    };
    // Wait for the mail server, so the page can say whether it worked.
    if let Err(e) = state.mailer.send_now(email).await {
        tracing::warn!(error = %e, "invite email failed");
        return Ok(redirect_flash(
            &back,
            "error",
            "The invite link is ready, but the email couldn't be sent. Copy the link below and send it yourself.",
        ));
    }
    sqlx::query("UPDATE family_invites SET emailed_to = ? WHERE token = ?")
        .bind(&to)
        .bind(&token)
        .execute(&state.db)
        .await?;
    Ok(redirect_flash(&back, "ok", &format!("Invite emailed to {to}.")))
}

pub async fn revoke_invite(
    State(state): State<AppState>,
    ctx: Ctx,
    Path((id, iid)): Path<(i64, i64)>,
) -> AppResult<Response> {
    let user = ctx.require_user()?.clone();
    let family = member_family(&state, id, user.id).await?;
    let res = sqlx::query("UPDATE family_invites SET revoked = 1 WHERE id = ? AND family_id = ? AND (created_by = ? OR ?)")
        .bind(iid)
        .bind(id)
        .bind(user.id)
        .bind(family.role == "owner")
        .execute(&state.db)
        .await?;
    if res.rows_affected() == 0 {
        return Err(AppError::Forbidden);
    }
    Ok(redirect_flash(
        &format!("/families/{id}#invites"),
        "ok",
        "Invite link revoked.",
    ))
}

/// Remove a user from a family, unsharing their lists from it and handing over ownership if needed.
async fn remove_from_family(state: &AppState, family_id: i64, user_id: i64) -> AppResult<bool> {
    let mut tx = state.db.begin().await?;
    sqlx::query("DELETE FROM family_members WHERE family_id = ? AND user_id = ?")
        .bind(family_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM wishlist_families WHERE family_id = ? AND wishlist_id IN (SELECT id FROM wishlists WHERE owner_id = ?)")
        .bind(family_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM family_members WHERE family_id = ?")
            .bind(family_id)
            .fetch_one(&mut *tx)
            .await?;
    let deleted = if remaining == 0 {
        sqlx::query("DELETE FROM families WHERE id = ?")
            .bind(family_id)
            .execute(&mut *tx)
            .await?;
        true
    } else {
        // Promote the longest-standing member if no owner is left.
        sqlx::query(
            "UPDATE family_members SET role = 'owner'
              WHERE family_id = ?1 AND NOT EXISTS (SELECT 1 FROM family_members WHERE family_id = ?1 AND role = 'owner')
                AND user_id = (SELECT user_id FROM family_members WHERE family_id = ?1 ORDER BY joined_at, user_id LIMIT 1)",
        )
        .bind(family_id)
        .execute(&mut *tx)
        .await?;
        false
    };
    tx.commit().await?;
    Ok(deleted)
}

pub async fn remove_member(
    State(state): State<AppState>,
    ctx: Ctx,
    Path((id, uid)): Path<(i64, i64)>,
) -> AppResult<Response> {
    let user = ctx.require_user()?.clone();
    let family = member_family(&state, id, user.id).await?;
    if family.role != "owner" || uid == user.id {
        return Err(AppError::Forbidden);
    }
    remove_from_family(&state, id, uid).await?;
    Ok(redirect_flash(
        &format!("/families/{id}"),
        "ok",
        "Member removed.",
    ))
}

pub async fn leave_family(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let user = ctx.require_user()?.clone();
    let family = member_family(&state, id, user.id).await?;
    remove_from_family(&state, id, user.id).await?;
    Ok(redirect_flash(
        "/families",
        "ok",
        &format!("You left {}.", family.name),
    ))
}

pub async fn delete_family(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let user = ctx.require_user()?.clone();
    let family = member_family(&state, id, user.id).await?;
    if family.role != "owner" {
        return Err(AppError::Forbidden);
    }
    sqlx::query("DELETE FROM families WHERE id = ?")
        .bind(id)
        .execute(&state.db)
        .await?;
    Ok(redirect_flash(
        "/families",
        "ok",
        &format!(
            "Deleted {}. Lists are kept, just no longer shared there.",
            family.name
        ),
    ))
}

// ---------------------------------------------------------------- joining

pub async fn join_page(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(token): Path<String>,
) -> AppResult<Response> {
    let Some(invite) = families::valid_invite(&state.db, &token).await? else {
        return Err(AppError::BadRequest(
            "This invite link has expired or was turned off. Ask whoever sent it for a new one."
                .into(),
        ));
    };
    let member_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM family_members WHERE family_id = ?")
            .bind(invite.family_id)
            .fetch_one(&state.db)
            .await?;
    let already_member = match &ctx.user {
        Some(u) => db::family_role(&state.db, invite.family_id, u.id)
            .await?
            .is_some(),
        None => false,
    };
    render(JoinPage {
        ctx,
        token,
        family_name: invite.family_name,
        inviter_name: invite.inviter_name,
        member_count,
        already_member,
        family_id: invite.family_id,
    })
}

pub async fn join(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(token): Path<String>,
) -> AppResult<Response> {
    let Some(user) = ctx.user.clone() else {
        return Ok(Redirect::to(&format!(
            "/signup?next={}",
            util::urlencode(&format!("/join/{token}"))
        ))
        .into_response());
    };
    let invite = families::join(&state.db, &crate::service::Actor::new(user), &token).await?;
    Ok(redirect_flash(
        &format!("/families/{}", invite.family_id),
        "ok",
        &format!(
            "Welcome to {}! Lists shared with the family now show up on your home page.",
            invite.family_name
        ),
    ))
}

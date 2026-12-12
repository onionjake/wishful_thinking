//! Wish lists: creating, changing, sharing and viewing them.

use crate::db::{self, Access, Claim, Db, Wishlist};
use crate::error::{AppError, AppResult};
use crate::service::Actor;
use crate::templates::ItemView;
use crate::util;
use crate::AppState;

/// Load a list the user may edit (owner or co-manager). A list they can see but not edit is
/// `Forbidden`; one they can't see at all is `NotFound`.
pub async fn editable(db: &Db, user_id: i64, list_id: i64) -> AppResult<(Wishlist, Access)> {
    let list = db::get_list(db, list_id).await?.ok_or(AppError::NotFound)?;
    let access = db::list_access(db, &list, Some(user_id)).await?;
    if !access.can_edit() {
        return Err(if access.can_view() {
            AppError::Forbidden
        } else {
            AppError::NotFound
        });
    }
    Ok((list, access))
}

/// Load a list the user may look at. Archived lists are only visible to those who manage them.
pub async fn viewable(db: &Db, user_id: i64, list_id: i64) -> AppResult<(Wishlist, Access)> {
    let list = db::get_list(db, list_id).await?.ok_or(AppError::NotFound)?;
    let access = db::list_access(db, &list, Some(user_id)).await?;
    if !access.can_view() || (list.archived && !access.can_edit()) {
        return Err(AppError::NotFound);
    }
    Ok((list, access))
}

/// A list's details as typed in.
#[derive(Clone, Debug, Default)]
pub struct ListInput {
    pub title: String,
    pub recipient_name: Option<String>,
    pub description: Option<String>,
    /// `YYYY-MM-DD`.
    pub event_date: Option<String>,
    /// Whether the owner sees what's been reserved.
    pub show_claims_to_owner: bool,
}

impl ListInput {
    /// Trim and check the fields.
    pub fn clean(self) -> Result<ListInput, String> {
        let title = self.title.trim().to_string();
        if title.is_empty() || title.chars().count() > 100 {
            return Err("Give the list a name (up to 100 characters).".into());
        }
        let event_date = util::non_empty(self.event_date.as_deref());
        if let Some(d) = &event_date {
            if util::parse_date(d).is_none() {
                return Err("The event date should look like 2026-12-25.".into());
            }
        }
        Ok(ListInput {
            title,
            recipient_name: util::non_empty(self.recipient_name.as_deref())
                .map(|s| s.chars().take(60).collect()),
            description: util::non_empty(self.description.as_deref())
                .map(|s| s.chars().take(2000).collect()),
            event_date,
            show_claims_to_owner: self.show_claims_to_owner,
        })
    }
}

/// Create a list owned by the actor and share it with those of `families` they belong to.
pub async fn create(db: &Db, actor: &Actor, input: ListInput, families: &[i64]) -> AppResult<i64> {
    let input = input.clean().map_err(AppError::BadRequest)?;
    let mut tx = db.begin().await?;
    // The limit is checked in the insert itself, so two at once can't both get past it.
    let id: Option<i64> = sqlx::query_scalar(&format!(
        "INSERT INTO wishlists (owner_id, title, recipient_name, description, event_date, show_claims_to_owner)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6 WHERE {}
         RETURNING id",
        db::owner_has_room("?1")
    ))
    .bind(actor.id())
    .bind(&input.title)
    .bind(&input.recipient_name)
    .bind(&input.description)
    .bind(&input.event_date)
    .bind(input.show_claims_to_owner)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(id) = id else {
        return Err(AppError::BadRequest(db::too_many_lists_message("You")));
    };
    for fam in families {
        // Only families the creator belongs to.
        sqlx::query(
            "INSERT OR IGNORE INTO wishlist_families (wishlist_id, family_id)
             SELECT ?, family_id FROM family_members WHERE family_id = ? AND user_id = ?",
        )
        .bind(id)
        .bind(fam)
        .bind(actor.id())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(id)
}

/// Change a list's details. "Show me what's been reserved" is the owner's own choice, so a
/// co-manager's value for it is ignored.
pub async fn update(db: &Db, actor: &Actor, list_id: i64, input: ListInput) -> AppResult<Wishlist> {
    let (list, access) = editable(db, actor.id(), list_id).await?;
    let input = input.clean().map_err(AppError::BadRequest)?;
    let show_claims = if access == Access::Owner {
        input.show_claims_to_owner
    } else {
        list.show_claims_to_owner
    };
    sqlx::query(
        "UPDATE wishlists SET title = ?, recipient_name = ?, description = ?, event_date = ?, show_claims_to_owner = ?,
                updated_at = datetime('now') WHERE id = ?",
    )
    .bind(&input.title)
    .bind(&input.recipient_name)
    .bind(&input.description)
    .bind(&input.event_date)
    .bind(show_claims)
    .bind(list_id)
    .execute(db)
    .await?;
    Ok(db::get_list(db, list_id).await?.ok_or(AppError::NotFound)?)
}

/// An admin acting as someone mustn't use that to see reservations meant to surprise the admin.
pub fn refuse_admin_uncovering_own_surprises(actor: &Actor, user_id: i64) -> AppResult<()> {
    if actor.acting_admin_id() == Some(user_id) {
        return Err(AppError::BadRequest(
            "That's you. You're acting as someone else, so this would show you your own surprises. Stop acting and change it as yourself.".into(),
        ));
    }
    Ok(())
}

/// Delete a list with all its wishes. Only its owner may. Gift history keeps its own copies.
pub async fn delete(state: &AppState, actor: &Actor, list_id: i64) -> AppResult<Wishlist> {
    let (list, access) = editable(&state.db, actor.id(), list_id).await?;
    if access != Access::Owner {
        return Err(AppError::Forbidden);
    }
    sqlx::query("DELETE FROM wishlists WHERE id = ?")
        .bind(list_id)
        .execute(&state.db)
        .await?;
    // Deleting the list deleted its wishes; this deletes their pictures.
    state.image_jobs.wake();
    Ok(list)
}

/// Archive a list (family members stop seeing it) or restore it. Restoring counts against the
/// owner's active lists.
pub async fn set_archived(db: &Db, actor: &Actor, list_id: i64, archived: bool) -> AppResult<()> {
    let (list, _) = editable(db, actor.id(), list_id).await?;
    if list.archived == archived {
        return Ok(());
    }
    if archived {
        sqlx::query("UPDATE wishlists SET archived = 1 WHERE id = ?")
            .bind(list_id)
            .execute(db)
            .await?;
        return Ok(());
    }
    let restored = sqlx::query(&format!(
        "UPDATE wishlists SET archived = 0 WHERE id = ? AND {}",
        db::owner_has_room("wishlists.owner_id")
    ))
    .bind(list_id)
    .execute(db)
    .await?
    .rows_affected();
    if restored == 0 {
        let whose = if list.owner_id == actor.id() {
            "You"
        } else {
            "This list's owner"
        };
        return Err(AppError::BadRequest(db::too_many_lists_message(whose)));
    }
    Ok(())
}

/// Share the list with exactly these of the editor's families. Families the editor isn't in
/// (shared by a co-manager) stay as they are.
pub async fn set_families(db: &Db, actor: &Actor, list_id: i64, families: &[i64]) -> AppResult<()> {
    editable(db, actor.id(), list_id).await?;
    let mut tx = db.begin().await?;
    sqlx::query(
        "DELETE FROM wishlist_families WHERE wishlist_id = ?
            AND family_id IN (SELECT family_id FROM family_members WHERE user_id = ?)",
    )
    .bind(list_id)
    .bind(actor.id())
    .execute(&mut *tx)
    .await?;
    for fam in families {
        sqlx::query(
            "INSERT OR IGNORE INTO wishlist_families (wishlist_id, family_id)
             SELECT ?, family_id FROM family_members WHERE family_id = ? AND user_id = ?",
        )
        .bind(list_id)
        .bind(fam)
        .bind(actor.id())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Names of the families a list is shared with.
pub async fn family_names(db: &Db, list_id: i64) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT f.name FROM wishlist_families wf JOIN families f ON f.id = wf.family_id WHERE wf.wishlist_id = ? ORDER BY f.name",
    )
    .bind(list_id)
    .fetch_all(db)
    .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicLink {
    /// Turn the link on, keeping the current one if it's already on.
    On,
    /// Make a new link; the old one stops working.
    Regenerate,
    Off,
}

/// Turn a list's public link on or off. Returns the token now in use.
pub async fn set_public_link(
    db: &Db,
    actor: &Actor,
    list_id: i64,
    link: PublicLink,
) -> AppResult<Option<String>> {
    let (list, _) = editable(db, actor.id(), list_id).await?;
    let token = match link {
        PublicLink::On if list.public_token.is_some() => return Ok(list.public_token),
        PublicLink::On | PublicLink::Regenerate => Some(util::random_token(18)),
        PublicLink::Off => None,
    };
    sqlx::query("UPDATE wishlists SET public_token = ? WHERE id = ?")
        .bind(&token)
        .bind(list_id)
        .execute(db)
        .await?;
    Ok(token)
}

/// A list's public (no sign-in) list, by its link token.
pub async fn by_public_token(db: &Db, token: &str) -> AppResult<Wishlist> {
    sqlx::query_as::<_, Wishlist>(&format!(
        "SELECT {} FROM wishlists WHERE public_token = ? AND archived = 0",
        db::WISHLIST_COLS
    ))
    .bind(token)
    .fetch_optional(db)
    .await?
    .ok_or(AppError::NotFound)
}

/// Who is looking at a list.
#[derive(Clone, Debug, Default)]
pub struct Viewer {
    pub user_id: Option<i64>,
    /// An admin acting as `user_id`; their own surprises stay hidden.
    pub acting_admin: Option<i64>,
    /// A guest on the public link, recognised by their cookie.
    pub guest_token: Option<String>,
}

impl From<&Actor> for Viewer {
    fn from(actor: &Actor) -> Self {
        Viewer {
            user_id: Some(actor.id()),
            acting_admin: actor.acting_admin_id(),
            guest_token: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Sort {
    #[default]
    Priority,
    Price,
    PriceDesc,
    Newest,
}

impl Sort {
    pub fn parse(s: &str) -> Sort {
        match s {
            "price" => Sort::Price,
            "price_desc" => Sort::PriceDesc,
            "newest" => Sort::Newest,
            _ => Sort::Priority,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Sort::Priority => "priority",
            Sort::Price => "price",
            Sort::PriceDesc => "price_desc",
            Sort::Newest => "newest",
        }
    }
}

/// A list as one viewer may see it. Every reservation detail in here is already filtered for
/// that viewer: someone a surprise is for only learns of a gift once its reveal month arrives.
pub struct ListView {
    pub list: Wishlist,
    pub access: Access,
    pub owner_name: String,
    /// Whether reservation status is shown at all.
    pub claims_visible: bool,
    /// Whether claimer names may be shown (family members), not just "reserved" (public link).
    pub claim_names_visible: bool,
    pub can_claim: bool,
    /// Reservations are hidden from someone managing the list, so givers pick a reveal month.
    pub secret_reservations: bool,
    /// Wishes still open to reserve (or, when reservations are hidden, every unreceived wish).
    pub items: Vec<ItemView>,
    /// Wishes fully reserved by gift-givers; only filled when reservations are shown.
    pub taken: Vec<ItemView>,
    pub received: Vec<ItemView>,
    /// Families it's shared with; only for those who manage it.
    pub family_names: Vec<String>,
    /// The reveal month to suggest: the month after the occasion, if it's not too soon.
    pub default_reveal: Option<time::Date>,
}

/// Build the view of a list for `viewer`, who has `access` to it (already checked).
pub async fn view(
    db: &Db,
    viewer: &Viewer,
    list: Wishlist,
    access: Access,
    public_view: bool,
    sort: Sort,
) -> AppResult<ListView> {
    let me = viewer.user_id;
    // The owner and co-managers each choose whether they see reservations (a parent running a
    // child's list does; the child, as a co-manager, doesn't).
    let mut claims_visible = db::sees_claims(db, &list, access, me).await?;
    // An admin acting as someone sees what they see, except the admin's own surprises.
    if let Some(admin) = viewer.acting_admin {
        if db::claims_hidden_from(db, list.id, admin).await? {
            claims_visible = false;
        }
    }
    let secret_reservations = db::has_secret_reservations(db, &list).await?;
    let claim_names_visible = claims_visible && access != Access::None;
    let can_claim = claims_visible && (me.is_some() || public_view);

    let mut items = db::items_for_list(db, list.id).await?;
    let mut claims = db::claims_for_list(db, list.id).await?;
    if !claims_visible {
        // Editors only learn about a gift once its giver's reveal month arrives.
        claims.retain(Claim::is_revealed);
        for it in &mut items {
            it.claimed_qty = claims
                .iter()
                .filter(|c| c.item_id == it.id)
                .map(|c| c.quantity)
                .sum();
        }
    }
    match sort {
        Sort::Price => items.sort_by_key(|i| {
            (
                i.received,
                i.price_cents.is_none(),
                i.price_cents.unwrap_or(0),
            )
        }),
        Sort::PriceDesc => items.sort_by_key(|i| {
            (
                i.received,
                i.price_cents.is_none(),
                -i.price_cents.unwrap_or(0),
            )
        }),
        Sort::Newest => items.sort_by_key(|i| (i.received, -i.id)),
        Sort::Priority => {}
    }

    let mut active = Vec::new();
    let mut taken = Vec::new();
    let mut received = Vec::new();
    for item in items {
        let item_claims: Vec<_> = claims
            .iter()
            .filter(|c| c.item_id == item.id)
            .cloned()
            .collect();
        let my_claim = item_claims
            .iter()
            .find(
                |c| match (me, c.user_id, &viewer.guest_token, &c.guest_token) {
                    (Some(me), Some(uid), _, _) => me == uid,
                    (None, None, Some(g), Some(cg)) => g == cg,
                    _ => false,
                },
            )
            .cloned();
        let view = ItemView {
            item,
            claims: item_claims,
            my_claim,
        };
        if view.item.received {
            received.push(view);
        } else if claims_visible && view.item.fully_claimed() {
            // Gift-givers see nothing left to get on these, so they sink below the open wishes.
            taken.push(view);
        } else {
            active.push(view);
        }
    }

    let owner_name: String = sqlx::query_scalar("SELECT display_name FROM users WHERE id = ?")
        .bind(list.owner_id)
        .fetch_one(db)
        .await?;
    let family_names = if access.can_edit() {
        family_names(db, list.id).await?
    } else {
        vec![]
    };
    let default_reveal = list
        .event_date
        .as_deref()
        .and_then(util::parse_date)
        .filter(|d| *d >= util::today())
        .map(util::next_month)
        .filter(|d| *d >= util::earliest_reveal_month());
    Ok(ListView {
        list,
        access,
        owner_name,
        claims_visible,
        claim_names_visible,
        can_claim,
        secret_reservations,
        items: active,
        taken,
        received,
        family_names,
        default_reveal,
    })
}

/// A list as `actor` may see it, after checking they may see it at all. Anything showing
/// reservations to someone other than the web pages should come through here.
pub async fn view_for(db: &Db, actor: &Actor, list_id: i64, sort: Sort) -> AppResult<ListView> {
    let (list, access) = viewable(db, actor.id(), list_id).await?;
    view(db, &Viewer::from(actor), list, access, false, sort).await
}

/// The families (of the actor's own) a list is shared with, as ids.
pub async fn my_shared_families(db: &Db, actor: &Actor, list_id: i64) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar(
        "SELECT wf.family_id FROM wishlist_families wf JOIN family_members fm
            ON fm.family_id = wf.family_id AND fm.user_id = ?
          WHERE wf.wishlist_id = ?",
    )
    .bind(actor.id())
    .bind(list_id)
    .fetch_all(db)
    .await
}

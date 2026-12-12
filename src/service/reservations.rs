//! Reservations ("I'll get this"), the shopping list and gift history.

use std::collections::BTreeMap;

use crate::db::{self, Db, Gift, Item, Wishlist};
use crate::error::{AppError, AppResult};
use crate::importer::price;
use crate::service::Actor;
use crate::util;
use crate::AppState;

/// The reveal date to store for a new reservation, from a month like "2027-01". Required when
/// reservations are hidden from anyone managing the list.
pub async fn reveal_choice(db: &Db, list: &Wishlist, raw: Option<&str>) -> AppResult<Option<String>> {
    let secret = db::has_secret_reservations(db, list).await?;
    match util::non_empty(raw) {
        None if !secret => Ok(None),
        None => Err(AppError::BadRequest(
            "Please pick the month when it's okay for them to see this was bought.".into(),
        )),
        Some(m) => util::reveal_month(&m)
            .map(|d| Some(d.to_string()))
            .ok_or_else(|| AppError::BadRequest(reveal_month_help())),
    }
}

/// What a valid reveal month looks like.
pub fn reveal_month_help() -> String {
    format!(
        "Please pick a month from the list: {} or later, within five years, written like {}.",
        util::pretty_month(util::earliest_reveal_month()),
        util::month_value(util::earliest_reveal_month())
    )
}

pub enum Claimer {
    User(i64),
    Guest { name: String, token: String },
}

#[derive(Clone, Copy, Debug)]
pub enum Quantity {
    /// Reserve this many more (default 1), up to what's left.
    Add(Option<i64>),
    /// Make the claimer's reservation this many in all, up to what's left.
    Total(i64),
}

/// A reservation, after making or changing it.
#[derive(Clone, Copy, Debug)]
pub struct Reserved {
    pub claim_id: i64,
    /// How many the claimer has reserved in all.
    pub quantity: i64,
}

/// Reserve a wish if it still has unreserved quantity. The caller must already have checked the
/// claimer may see reservations on its list: the errors here say whether it's taken.
pub async fn insert_claim(
    db: &Db,
    item_id: i64,
    claimer: &Claimer,
    qty: Quantity,
    reveal_on: Option<&str>,
) -> AppResult<Reserved> {
    let mut tx = db.begin().await?;
    let row: Option<(i64, i64, bool)> = sqlx::query_as(
        "SELECT i.quantity, COALESCE((SELECT SUM(quantity) FROM claims WHERE item_id = i.id), 0), i.received FROM items i WHERE i.id = ?",
    )
    .bind(item_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((quantity, claimed, received)) = row else {
        return Err(AppError::NotFound);
    };
    if received {
        return Err(AppError::BadRequest(
            "That gift has already been received.".into(),
        ));
    }
    let existing: Option<(i64, i64)> = match claimer {
        Claimer::User(uid) => {
            sqlx::query_as("SELECT id, quantity FROM claims WHERE item_id = ? AND user_id = ?")
                .bind(item_id)
                .bind(uid)
                .fetch_optional(&mut *tx)
                .await?
        }
        Claimer::Guest { token, .. } => {
            sqlx::query_as("SELECT id, quantity FROM claims WHERE item_id = ? AND guest_token = ?")
                .bind(item_id)
                .bind(token)
                .fetch_optional(&mut *tx)
                .await?
        }
    };
    let mine = existing.map(|(_, q)| q).unwrap_or(0);
    let remaining = quantity - claimed;
    let new_total = match qty {
        Quantity::Add(n) => {
            if remaining <= 0 {
                return Err(AppError::BadRequest(
                    "Someone already reserved that one.".into(),
                ));
            }
            mine + n.unwrap_or(1).clamp(1, remaining)
        }
        Quantity::Total(n) => {
            if n < 1 {
                return Err(AppError::BadRequest(
                    "Reserve at least 1, or cancel the reservation instead.".into(),
                ));
            }
            if remaining <= 0 && mine == 0 {
                return Err(AppError::BadRequest(
                    "Someone already reserved that one.".into(),
                ));
            }
            n.min(mine + remaining)
        }
    };
    let claim_id = if let Some((claim_id, _)) = existing {
        sqlx::query("UPDATE claims SET quantity = ?, reveal_on = COALESCE(?, reveal_on) WHERE id = ?")
            .bind(new_total)
            .bind(reveal_on)
            .bind(claim_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE gift_history SET quantity = (SELECT quantity FROM claims WHERE id = ?1) WHERE claim_id = ?1",
        )
        .bind(claim_id)
        .execute(&mut *tx)
        .await?;
        claim_id
    } else {
        match claimer {
            Claimer::User(uid) => {
                sqlx::query_scalar(
                    "INSERT INTO claims (item_id, user_id, quantity, reveal_on) VALUES (?, ?, ?, ?) RETURNING id",
                )
                .bind(item_id)
                .bind(uid)
                .bind(new_total)
                .bind(reveal_on)
                .fetch_one(&mut *tx)
                .await?
            }
            Claimer::Guest { name, token } => {
                sqlx::query_scalar("INSERT INTO claims (item_id, guest_name, guest_token, quantity, reveal_on) VALUES (?, ?, ?, ?, ?) RETURNING id")
                    .bind(item_id)
                    .bind(name)
                    .bind(token)
                    .bind(new_total)
                    .bind(reveal_on)
                    .fetch_one(&mut *tx)
                    .await?
            }
        }
    };
    tx.commit().await?;
    Ok(Reserved {
        claim_id,
        quantity: new_total,
    })
}

/// Reserve a wish on a list shared with the actor (or that they manage and see reservations on).
pub async fn reserve(
    db: &Db,
    actor: &Actor,
    item_id: i64,
    qty: Quantity,
    reveal_month: Option<&str>,
) -> AppResult<(Reserved, Item, Wishlist)> {
    let item = db::get_item(db, item_id).await?.ok_or(AppError::NotFound)?;
    let (list, access) = crate::service::lists::viewable(db, actor.id(), item.wishlist_id).await?;
    // Reserving needs the list's reservations not to be hidden from this user. This is checked
    // before anything else, since the answers below would say whether it's been reserved.
    if !db::sees_claims(db, &list, access, Some(actor.id())).await? {
        return Err(AppError::Forbidden);
    }
    // Nor can an admin acting as someone reserve their own surprises (the answer would tell).
    if let Some(admin) = actor.acting_admin_id() {
        if db::claims_hidden_from(db, list.id, admin).await? {
            return Err(AppError::Forbidden);
        }
    }
    // Changing how many of something you've already reserved keeps its reveal month unless a new
    // one is given.
    let already: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM claims WHERE item_id = ? AND user_id = ?)")
            .bind(item_id)
            .bind(actor.id())
            .fetch_one(db)
            .await?;
    let reveal_on = if already && util::non_empty(reveal_month).is_none() {
        None
    } else {
        reveal_choice(db, &list, reveal_month).await?
    };
    let reserved = insert_claim(
        db,
        item_id,
        &Claimer::User(actor.id()),
        qty,
        reveal_on.as_deref(),
    )
    .await?;
    Ok((reserved, item, list))
}

#[derive(sqlx::FromRow)]
pub struct ClaimOwner {
    pub user_id: Option<i64>,
    pub guest_token: Option<String>,
    pub wishlist_id: i64,
    pub purchased: bool,
}

pub async fn claim_owner(db: &Db, claim_id: i64) -> AppResult<ClaimOwner> {
    sqlx::query_as::<_, ClaimOwner>(
        "SELECT c.user_id, c.guest_token, i.wishlist_id, c.purchased FROM claims c JOIN items i ON i.id = c.item_id WHERE c.id = ?",
    )
    .bind(claim_id)
    .fetch_optional(db)
    .await?
    .ok_or(AppError::NotFound)
}

/// A reservation of the actor's own.
async fn own_claim(db: &Db, actor: &Actor, claim_id: i64) -> AppResult<ClaimOwner> {
    let owner = claim_owner(db, claim_id).await?;
    if owner.user_id != Some(actor.id()) {
        return Err(AppError::Forbidden);
    }
    Ok(owner)
}

/// Delete a reservation at its buyer's request. A gift they say they're no longer giving leaves
/// their history too, unlike a claim that disappears because the list owner removed the item.
pub async fn release_claim(state: &AppState, claim_id: i64) -> AppResult<()> {
    let mut tx = state.db.begin().await?;
    sqlx::query("DELETE FROM gift_history WHERE claim_id = ?")
        .bind(claim_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM claims WHERE id = ?")
        .bind(claim_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    state.image_jobs.wake();
    Ok(())
}

/// Cancel one of the actor's own reservations. Returns the list it was on.
pub async fn release(state: &AppState, actor: &Actor, claim_id: i64) -> AppResult<i64> {
    let owner = own_claim(&state.db, actor, claim_id).await?;
    release_claim(state, claim_id).await?;
    Ok(owner.wishlist_id)
}

/// Copy a reservation that's now bought into its buyer's gift history.
pub async fn record_gift(conn: &mut sqlx::SqliteConnection, claim_id: i64) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO gift_history (buyer_id, claim_id, wishlist_id, wishlist_created_at, title, url, image_url, image_blob_id, price_cents, currency, store, quantity, recipient, occasion, event_date)
         SELECT c.user_id, c.id, w.id, w.created_at, i.title, i.url, i.image_url, i.image_blob_id, i.price_cents, i.currency, i.store, c.quantity,
                COALESCE(w.recipient_name, u.display_name), w.title, w.event_date
           FROM claims c JOIN items i ON i.id = c.item_id JOIN wishlists w ON w.id = i.wishlist_id
           JOIN users u ON u.id = w.owner_id
          WHERE c.id = ? AND c.user_id IS NOT NULL",
    )
    .bind(claim_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Mark one of the actor's reservations bought (it goes into their gift history) or not.
pub async fn set_purchased(state: &AppState, actor: &Actor, claim_id: i64, purchased: bool) -> AppResult<()> {
    let owner = own_claim(&state.db, actor, claim_id).await?;
    if owner.purchased == purchased {
        return Ok(());
    }
    let mut tx = state.db.begin().await?;
    sqlx::query("UPDATE claims SET purchased = ? WHERE id = ?")
        .bind(purchased)
        .bind(claim_id)
        .execute(&mut *tx)
        .await?;
    if purchased {
        record_gift(&mut tx, claim_id).await?;
    } else {
        sqlx::query("DELETE FROM gift_history WHERE claim_id = ?")
            .bind(claim_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    state.image_jobs.wake();
    Ok(())
}

/// Change the month from which the list's owner may see one of the actor's reservations.
pub async fn set_reveal(db: &Db, actor: &Actor, claim_id: i64, month: &str) -> AppResult<time::Date> {
    own_claim(db, actor, claim_id).await?;
    let month = util::reveal_month(month).ok_or_else(|| AppError::BadRequest(reveal_month_help()))?;
    sqlx::query("UPDATE claims SET reveal_on = ? WHERE id = ?")
        .bind(month.to_string())
        .bind(claim_id)
        .execute(db)
        .await?;
    Ok(month)
}

/// One of the actor's reservations, for their shopping list.
pub struct Reservation {
    pub claim_id: i64,
    pub quantity: i64,
    pub purchased: bool,
    /// The list hides reservations from its owner or a co-manager, so the reveal month matters.
    pub surprise: bool,
    pub reveal_on: Option<String>,
    pub item: Item,
    pub list_id: i64,
    pub list_title: String,
    pub recipient: String,
    pub event_date: Option<String>,
}

pub struct ShoppingList {
    pub to_buy: Vec<Reservation>,
    pub purchased: Vec<Reservation>,
    /// Still to spend on what isn't bought yet, per currency.
    pub totals: BTreeMap<String, i64>,
}

impl ShoppingList {
    /// "$120.00 + €30.00".
    pub fn total_display(&self) -> Option<String> {
        (!self.totals.is_empty()).then(|| {
            self.totals
                .iter()
                .map(|(cur, c)| price::format(*c, cur))
                .collect::<Vec<_>>()
                .join(" + ")
        })
    }
}

#[derive(sqlx::FromRow)]
struct ReservationRow {
    claim_id: i64,
    claim_qty: i64,
    purchased: bool,
    reveal_on: Option<String>,
    surprise: bool,
    list_id: i64,
    list_title: String,
    recipient: String,
    event_date: Option<String>,
    item_id: i64,
}

/// Every gift the actor has promised, with what's still to buy.
pub async fn shopping_list(db: &Db, actor: &Actor) -> AppResult<ShoppingList> {
    let rows: Vec<ReservationRow> = sqlx::query_as(
        "SELECT c.id AS claim_id, c.quantity AS claim_qty, c.purchased, c.reveal_on,
                (w.show_claims_to_owner = 0 OR EXISTS (SELECT 1 FROM wishlist_managers m
                   WHERE m.wishlist_id = w.id AND m.sees_claims = 0)) AS surprise,
                w.id AS list_id, w.title AS list_title,
                COALESCE(w.recipient_name, u.display_name) AS recipient, w.event_date, i.id AS item_id
           FROM claims c JOIN items i ON i.id = c.item_id JOIN wishlists w ON w.id = i.wishlist_id
           JOIN users u ON u.id = w.owner_id
          WHERE c.user_id = ? ORDER BY COALESCE(w.event_date, '9999'), w.title, i.title",
    )
    .bind(actor.id())
    .fetch_all(db)
    .await?;
    let mut out = ShoppingList {
        to_buy: vec![],
        purchased: vec![],
        totals: BTreeMap::new(),
    };
    for r in rows {
        if let Some(admin) = actor.acting_admin_id() {
            if db::claim_is_secret_from(db, r.list_id, r.reveal_on.as_deref(), admin).await? {
                continue;
            }
        }
        let Some(item) = db::get_item(db, r.item_id).await? else {
            continue;
        };
        if !r.purchased {
            if let Some(c) = item.price_cents {
                *out.totals.entry(item.currency.clone()).or_default() += c * r.claim_qty;
            }
        }
        let res = Reservation {
            claim_id: r.claim_id,
            quantity: r.claim_qty,
            purchased: r.purchased,
            surprise: r.surprise,
            reveal_on: r.reveal_on,
            item,
            list_id: r.list_id,
            list_title: r.list_title,
            recipient: r.recipient,
            event_date: r.event_date,
        };
        if res.purchased {
            out.purchased.push(res);
        } else {
            out.to_buy.push(res);
        }
    }
    Ok(out)
}

/// Everything the actor has marked bought, by recipient, newest first.
pub async fn gift_history(db: &Db, actor: &Actor) -> AppResult<Vec<Gift>> {
    let gifts: Vec<Gift> = sqlx::query_as(
        "SELECT g.id, g.title, g.url, g.image_url, b.key AS image_key, g.price_cents, g.currency, g.quantity,
                g.recipient, g.occasion, g.purchased_at
           FROM gift_history g LEFT JOIN blobs b ON b.id = g.image_blob_id
         AND EXISTS (SELECT 1 FROM blob_variants v WHERE v.blob_id = b.id AND v.missing_at IS NULL)
          WHERE g.buyer_id = ? ORDER BY g.recipient COLLATE NOCASE, g.purchased_at DESC, g.id DESC",
    )
    .bind(actor.id())
    .fetch_all(db)
    .await?;
    Ok(match actor.acting_admin_id() {
        None => gifts,
        Some(admin) => {
            let hide = db::gifts_secret_from(db, actor.id(), admin).await?;
            gifts
                .into_iter()
                .filter(|g| !hide.contains(&g.id))
                .collect()
        }
    })
}

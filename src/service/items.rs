//! Wishes on a list: adding, changing, moving and importing them.

use crate::db::{self, Db, Item, Wishlist};
use crate::error::{AppError, AppResult};
use crate::importer::{amazon_list, price};
use crate::service::lists::editable;
use crate::service::reservations::record_gift;
use crate::service::{touch_list, Actor};
use crate::util;
use crate::AppState;

/// A wish's details as typed in (or filled in by an import).
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct ItemInput {
    pub url: Option<String>,
    pub title: String,
    /// As typed: "24.99", "1.299,00".
    pub price: Option<String>,
    pub currency: Option<String>,
    pub image_url: Option<String>,
    pub store: Option<String>,
    pub notes: Option<String>,
    /// 1 most wanted, 2 would love, 3 nice to have.
    pub priority: Option<i64>,
    pub quantity: Option<i64>,
    pub import_source: Option<String>,
}

/// A wish's details, checked.
#[derive(Clone, Debug)]
pub struct CleanItem {
    pub url: Option<String>,
    pub title: String,
    pub price_cents: Option<i64>,
    pub currency: String,
    pub image_url: Option<String>,
    pub store: Option<String>,
    pub notes: Option<String>,
    pub priority: i64,
    pub quantity: i64,
    pub import_source: Option<String>,
}

/// An http(s) address, adding `https://` when it was left off.
fn http_url(raw: Option<&str>) -> Result<Option<String>, ()> {
    match util::non_empty(raw) {
        None => Ok(None),
        Some(u) => {
            let candidate = if u.contains("://") {
                u
            } else {
                format!("https://{u}")
            };
            match url::Url::parse(&candidate) {
                Ok(parsed)
                    if matches!(parsed.scheme(), "http" | "https") && parsed.host().is_some() =>
                {
                    Ok(Some(parsed.to_string()))
                }
                _ => Err(()),
            }
        }
    }
}

impl ItemInput {
    pub fn validate(&self) -> Result<CleanItem, String> {
        let title = self.title.trim().to_string();
        if title.is_empty() || title.chars().count() > 200 {
            return Err("Every wish needs a name (up to 200 characters).".into());
        }
        let url = http_url(self.url.as_deref()).map_err(|_| {
            "The link should be a web address starting with http:// or https://".to_string()
        })?;
        let image_url = http_url(self.image_url.as_deref())
            .map_err(|_| "The picture should be a web address.".to_string())?;
        let currency = self
            .currency
            .as_deref()
            .and_then(price::normalize_currency)
            .unwrap_or_else(|| "USD".into());
        let price_cents = match util::non_empty(self.price.as_deref()) {
            None => None,
            Some(p) => Some(
                price::parse_amount(&p, &currency)
                    .filter(|c| *c >= 0 && *c < 10_000_000_000)
                    .ok_or_else(|| "The price should be a number like 24.99.".to_string())?,
            ),
        };
        Ok(CleanItem {
            url,
            title,
            price_cents,
            currency,
            image_url,
            store: util::non_empty(self.store.as_deref()).map(|s| s.chars().take(80).collect()),
            notes: util::non_empty(self.notes.as_deref()).map(|s| s.chars().take(2000).collect()),
            priority: self.priority.unwrap_or(2).clamp(1, 3),
            quantity: self.quantity.unwrap_or(1).clamp(1, 99),
            import_source: util::non_empty(self.import_source.as_deref())
                .map(|s| s.chars().take(40).collect()),
        })
    }
}

impl From<&Item> for ItemInput {
    fn from(item: &Item) -> Self {
        ItemInput {
            url: item.url.clone(),
            title: item.title.clone(),
            price: Some(item.price_input()),
            currency: Some(item.currency.clone()),
            image_url: item.image_url.clone(),
            store: item.store.clone(),
            notes: item.notes.clone(),
            priority: Some(item.priority),
            quantity: Some(item.quantity),
            import_source: item.import_source.clone(),
        }
    }
}

/// Load a wish and its list, requiring edit rights to the list.
pub async fn editable_item(db: &Db, actor: &Actor, item_id: i64) -> AppResult<(Item, Wishlist)> {
    let item = db::get_item(db, item_id).await?.ok_or(AppError::NotFound)?;
    let (list, _) = editable(db, actor.id(), item.wishlist_id).await?;
    Ok((item, list))
}

/// Add a wish to a list the actor manages. Returns its id.
pub async fn add(state: &AppState, actor: &Actor, list_id: i64, clean: &CleanItem) -> AppResult<i64> {
    let (list, _) = editable(&state.db, actor.id(), list_id).await?;
    let id: Option<i64> = sqlx::query_scalar(&format!(
        "INSERT INTO items (wishlist_id, title, url, image_url, price_cents, currency, store, notes, priority, quantity, import_source)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11 WHERE {}
         RETURNING id",
        db::list_has_room("?1")
    ))
    .bind(list_id)
    .bind(&clean.title)
    .bind(&clean.url)
    .bind(&clean.image_url)
    .bind(clean.price_cents)
    .bind(&clean.currency)
    .bind(&clean.store)
    .bind(&clean.notes)
    .bind(clean.priority)
    .bind(clean.quantity)
    .bind(&clean.import_source)
    .fetch_optional(&state.db)
    .await?;
    let Some(id) = id else {
        return Err(AppError::BadRequest(db::list_full_message(&list.title)));
    };
    touch_list(&state.db, list_id).await?;
    if clean.image_url.is_some() {
        state.image_jobs.wake();
    }
    Ok(id)
}

/// Replace a wish's details.
pub async fn update(state: &AppState, actor: &Actor, item_id: i64, clean: &CleanItem) -> AppResult<Wishlist> {
    let (item, list) = editable_item(&state.db, actor, item_id).await?;
    // A new picture address drops the stored copy of the old one and queues a fresh download.
    sqlx::query(
        "UPDATE items SET title = ?2, url = ?3, image_url = ?4,
                image_blob_id = CASE WHEN image_url IS ?4 THEN image_blob_id END,
                image_attempts = CASE WHEN image_url IS ?4 THEN image_attempts ELSE 0 END,
                image_attempted_at = CASE WHEN image_url IS ?4 THEN image_attempted_at END,
                price_cents = ?5, currency = ?6, store = ?7, notes = ?8, priority = ?9, quantity = ?10,
                import_source = COALESCE(?11, import_source), updated_at = datetime('now')
          WHERE id = ?1",
    )
    .bind(item_id)
    .bind(&clean.title)
    .bind(&clean.url)
    .bind(&clean.image_url)
    .bind(clean.price_cents)
    .bind(&clean.currency)
    .bind(&clean.store)
    .bind(&clean.notes)
    .bind(clean.priority)
    .bind(clean.quantity)
    .bind(&clean.import_source)
    .execute(&state.db)
    .await?;
    if clean.image_url != item.image_url {
        // Fetch the new picture and/or delete the old one.
        state.image_jobs.wake();
    }
    Ok(list)
}

/// Delete a wish (and any reservations on it).
pub async fn delete(state: &AppState, actor: &Actor, item_id: i64) -> AppResult<(Item, Wishlist)> {
    let (item, list) = editable_item(&state.db, actor, item_id).await?;
    sqlx::query("DELETE FROM items WHERE id = ?")
        .bind(item_id)
        .execute(&state.db)
        .await?;
    // Its picture is deleted too, unless another wish or someone's gift history still uses it.
    state.image_jobs.wake();
    Ok((item, list))
}

/// What marking a wish received did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Received {
    /// It already was in that state.
    Unchanged,
    Changed,
    /// Marked received, and the actor's own reservation of it went to their gift history.
    ChangedAndBought,
}

/// Mark a wish received (got it) or put it back on the list.
pub async fn set_received(
    state: &AppState,
    actor: &Actor,
    item_id: i64,
    received: bool,
) -> AppResult<(Received, Wishlist)> {
    let (item, list) = editable_item(&state.db, actor, item_id).await?;
    if item.received == received {
        return Ok((Received::Unchanged, list));
    }
    let mut tx = state.db.begin().await?;
    // Back on the list counts as an open wish again, so it needs room.
    let room = if received {
        String::new()
    } else {
        format!(" AND {}", db::list_has_room("items.wishlist_id"))
    };
    let changed = sqlx::query(&format!("UPDATE items SET received = ? WHERE id = ?{room}"))
        .bind(received)
        .bind(item_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if changed == 0 {
        return Err(AppError::BadRequest(db::list_full_message(&list.title)));
    }
    // A manager who reserved the gift themselves (a parent buying from their child's list) is
    // done with it once it's received: the item's reservation buttons go away, so mark their
    // reservation bought here or it never reaches their gift history.
    let mut bought = false;
    if received {
        let mine: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM claims WHERE item_id = ? AND user_id = ? AND purchased = 0",
        )
        .bind(item_id)
        .bind(actor.id())
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(claim_id) = mine {
            sqlx::query("UPDATE claims SET purchased = 1 WHERE id = ?")
                .bind(claim_id)
                .execute(&mut *tx)
                .await?;
            record_gift(&mut tx, claim_id).await?;
            bought = true;
        }
    }
    tx.commit().await?;
    if bought {
        state.image_jobs.wake();
        return Ok((Received::ChangedAndBought, list));
    }
    Ok((Received::Changed, list))
}

/// Copy a wish, as it is, to another list the actor manages. Returns the copy's id.
pub async fn copy(state: &AppState, actor: &Actor, item_id: i64, target_list: i64) -> AppResult<(i64, Wishlist)> {
    let (item, _) = editable_item(&state.db, actor, item_id).await?;
    let (target, _) = editable(&state.db, actor.id(), target_list).await?;
    let id: Option<i64> = sqlx::query_scalar(&format!(
        "INSERT INTO items (wishlist_id, title, url, image_url, image_blob_id, price_cents, currency, store, notes, priority, quantity, import_source)
         SELECT ?1, title, url, image_url, image_blob_id, price_cents, currency, store, notes, priority, quantity, import_source
           FROM items WHERE id = ?2 AND {}
         RETURNING id",
        db::list_has_room("?1")
    ))
    .bind(target.id)
    .bind(item.id)
    .fetch_optional(&state.db)
    .await?;
    let Some(id) = id else {
        return Err(AppError::BadRequest(db::list_full_message(&target.title)));
    };
    if item.image_url.is_some() && item.image_blob_id.is_none() {
        state.image_jobs.wake();
    }
    Ok((id, target))
}

/// Move a wish to another list the actor manages. Its reservations are cancelled, since they
/// were made by the old list's audience. Returns the target list, or `None` if already there.
pub async fn move_to(state: &AppState, actor: &Actor, item_id: i64, target_list: i64) -> AppResult<Option<Wishlist>> {
    let (_, list) = editable_item(&state.db, actor, item_id).await?;
    let (target, _) = editable(&state.db, actor.id(), target_list).await?;
    if target.id == list.id {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    // A received wish doesn't take up room.
    let moved = sqlx::query(&format!(
        "UPDATE items SET wishlist_id = ?1 WHERE id = ?2 AND (received = 1 OR {})",
        db::list_has_room("?1")
    ))
    .bind(target.id)
    .bind(item_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if moved == 0 {
        return Err(AppError::BadRequest(db::list_full_message(&target.title)));
    }
    sqlx::query("DELETE FROM claims WHERE item_id = ?")
        .bind(item_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(target))
}

/// What makes two wishes the same product: the ASIN for Amazon links, otherwise the link or name.
pub fn wish_key(url: Option<&str>, title: &str) -> String {
    url.and_then(amazon_list::asin_from_url)
        .or_else(|| url.map(str::to_string))
        .unwrap_or_else(|| title.to_lowercase())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Saved {
    Added(i64),
    /// The same product is already on the list.
    AlreadyThere,
}

/// Copy a wish from a list the actor is browsing onto one of their own lists. Only what
/// describes the product comes along: the other person's notes, priority and quantity are left
/// behind. The caller checks the actor may see `item`.
pub async fn save_to_own_list(
    state: &AppState,
    actor: &Actor,
    item: &Item,
    target_list: i64,
) -> AppResult<(Saved, Wishlist)> {
    let (target, _) = editable(&state.db, actor.id(), target_list).await?;
    if target.id == item.wishlist_id {
        return Err(AppError::BadRequest(
            "That wish is already on this list.".into(),
        ));
    }
    let key = wish_key(item.url.as_deref(), &item.title);
    let already = db::items_for_list(&state.db, target.id)
        .await?
        .iter()
        .any(|i| wish_key(i.url.as_deref(), &i.title) == key);
    if already {
        return Ok((Saved::AlreadyThere, target));
    }
    let id: Option<i64> = sqlx::query_scalar(&format!(
        // The picture may have been purged since `item` was read; then the copy downloads it anew.
        "INSERT INTO items (wishlist_id, title, url, image_url, image_blob_id, price_cents, currency, store, import_source)
         SELECT ?1, ?2, ?3, ?4, (SELECT blob_id FROM blob_variants WHERE blob_id = ?5 LIMIT 1), ?6, ?7, ?8, ?9
          WHERE {}
         RETURNING id",
        db::list_has_room("?1")
    ))
    .bind(target.id)
    .bind(&item.title)
    .bind(&item.url)
    .bind(&item.image_url)
    .bind(item.image_blob_id)
    .bind(item.price_cents)
    .bind(&item.currency)
    .bind(&item.store)
    .bind(&item.import_source)
    .fetch_optional(&state.db)
    .await?;
    let Some(id) = id else {
        return Err(AppError::BadRequest(db::list_full_message(&target.title)));
    };
    touch_list(&state.db, target.id).await?;
    if item.image_url.is_some() {
        // In case its picture isn't stored yet, or was purged since `item` was read.
        state.image_jobs.wake();
    }
    Ok((Saved::Added(id), target))
}

/// A wish the actor may see (on a list shared with them, or one they manage), for saving to
/// their own list.
pub async fn visible_item(db: &Db, actor: &Actor, item_id: i64) -> AppResult<Item> {
    let item = db::get_item(db, item_id).await?.ok_or(AppError::NotFound)?;
    crate::service::lists::viewable(db, actor.id(), item.wishlist_id).await?;
    Ok(item)
}

/// The actor's own lists (owned or co-managed, not archived) other than `except`, as (id, title).
pub async fn other_lists(db: &Db, user_id: i64, except: i64) -> sqlx::Result<Vec<(i64, String)>> {
    Ok(db::lists_managed_by(db, user_id)
        .await?
        .into_iter()
        .filter(|l| l.id != except && !l.archived)
        .map(|l| (l.id, l.title))
        .collect())
}

/// What importing an Amazon wish list did.
#[derive(Clone, Debug, Default)]
pub struct AmazonImport {
    pub added: u64,
    /// Already on the list.
    pub duplicates: usize,
    /// Left out because the list would be over its limit.
    pub left_out: usize,
    /// Already bought on Amazon, so not copied.
    pub already_bought: usize,
    /// Amazon stopped before the end; importing again gets the rest.
    pub incomplete: bool,
    /// The Amazon list had nothing on it.
    pub empty: bool,
}

impl AmazonImport {
    pub fn message(&self) -> String {
        let mut msg = match self.added {
            1 => "Added 1 wish from Amazon.".to_string(),
            n => format!("Added {n} wishes from Amazon."),
        };
        if self.duplicates > 0 {
            msg.push_str(&format!(" {} already on this list.", self.duplicates));
        }
        if self.left_out > 0 {
            msg.push_str(&format!(
                " Left out {}: a list can hold {} wishes.",
                self.left_out,
                db::MAX_WISHES_PER_LIST
            ));
        }
        if self.already_bought > 0 {
            msg.push_str(&format!(
                " Left out {} already bought on Amazon.",
                self.already_bought
            ));
        }
        if self.incomplete {
            msg.push_str(
                " Amazon stopped before the end of the list, so import again to get the rest.",
            );
        }
        msg
    }
}

/// Copy every wish on a public or shared Amazon wish list onto a list the actor manages,
/// skipping ones already there. Errors fetching or reading the Amazon list are `BadRequest`.
pub async fn import_amazon_list(
    state: &AppState,
    actor: &Actor,
    list_id: i64,
    url: &str,
) -> AppResult<AmazonImport> {
    editable(&state.db, actor.id(), list_id).await?;
    let imported = state
        .importer
        .import_amazon_list(url)
        .await
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    let mut seen: std::collections::HashSet<String> = db::items_for_list(&state.db, list_id)
        .await?
        .iter()
        .map(|i| wish_key(i.url.as_deref(), &i.title))
        .collect();
    let mut duplicates = 0;
    let mut new_items = Vec::new();
    for item in &imported.items {
        if seen.insert(wish_key(item.url.as_deref(), &item.title)) {
            new_items.push(item);
        } else {
            duplicates += 1;
        }
    }
    // If the list can't take them all, keep the ones at the top of the Amazon list.
    let room =
        (db::MAX_WISHES_PER_LIST - db::wish_count(&state.db, list_id).await?).max(0) as usize;
    let left_out = new_items.len().saturating_sub(room);
    new_items.truncate(room);
    let mut added = 0;
    let mut tx = state.db.begin().await?;
    // Lists show newest first, so insert bottom-up to keep the order Amazon shows.
    for item in new_items.into_iter().rev() {
        added += sqlx::query(&format!(
            "INSERT INTO items (wishlist_id, title, url, image_url, price_cents, currency, store, notes, priority, quantity, import_source)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, 'Amazon', ?7, ?8, ?9, 'amazon-list' WHERE {}",
            db::list_has_room("?1")
        ))
        .bind(list_id)
        .bind(&item.title)
        .bind(&item.url)
        .bind(&item.image_url)
        .bind(item.price_cents)
        .bind(&item.currency)
        .bind(&item.notes)
        .bind(item.priority)
        .bind(item.quantity)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    }
    touch_list(&mut *tx, list_id).await?;
    tx.commit().await?;
    if added > 0 {
        state.image_jobs.wake();
    }
    Ok(AmazonImport {
        added,
        duplicates,
        left_out,
        already_bought: imported.already_bought,
        incomplete: imported.incomplete,
        empty: imported.items.is_empty() && imported.already_bought == 0,
    })
}

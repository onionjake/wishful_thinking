use axum::extract::{Path, Query, State};
use axum::http::header::SET_COOKIE;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::{Form, Json};
use serde::{Deserialize, Serialize};

use crate::auth::{self, redirect_flash};
use crate::db::{self, Gift, Item, Wishlist};
use crate::error::{AppError, AppResult};
use crate::importer::snapshot::PageSnapshot;
use crate::importer::{price, ImportOutcome};
use crate::routes::lists::editable_list;
use crate::service::items::{self, ItemInput};
use crate::service::lists;
use crate::service::reservations::{self, Claimer, Quantity};
use crate::templates::{
    month_options, render, AddPage, Ctx, HistoryPage, ItemFormPage, ItemFormValues, ListImportPage,
    ReservationView, ReservationsPage,
};
use crate::util;
use crate::AppState;

/// The user's own lists (owned or co-managed, not archived) other than `except`, as (id, title).
pub async fn other_lists(
    state: &AppState,
    user_id: i64,
    except: i64,
) -> AppResult<Vec<(i64, String)>> {
    Ok(items::other_lists(&state.db, user_id, except).await?)
}

fn values_from_import(imp: &ImportOutcome) -> ItemFormValues {
    let currency = imp.info.currency.clone().unwrap_or_else(|| "USD".into());
    ItemFormValues {
        url: imp.url.clone(),
        title: imp.info.title.clone().unwrap_or_default(),
        price: imp
            .info
            .price_cents
            .map(|c| price::to_input(c, &currency))
            .unwrap_or_default(),
        currency,
        image_url: imp.info.image_url.clone().unwrap_or_default(),
        store: imp
            .info
            .store
            .clone()
            .or_else(|| imp.info.brand.clone())
            .unwrap_or_default(),
        notes: String::new(),
        priority: 2,
        quantity: 1,
        import_source: imp.source_label().to_string(),
    }
}

fn values_from_item(item: &Item) -> ItemFormValues {
    ItemFormValues {
        url: item.url.clone().unwrap_or_default(),
        title: item.title.clone(),
        price: item.price_input(),
        currency: item.currency.clone(),
        image_url: item.image_url.clone().unwrap_or_default(),
        store: item.store.clone().unwrap_or_default(),
        notes: item.notes.clone().unwrap_or_default(),
        priority: item.priority,
        quantity: item.quantity,
        import_source: item.import_source.clone().unwrap_or_default(),
    }
}

#[derive(Deserialize, Default)]
pub struct NewItemQuery {
    url: Option<String>,
    /// Set by the bookmarklet, which hands the page's details to the browser-side script
    /// instead of having the server fetch the page.
    clip: Option<String>,
}

pub async fn new_item_page(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(list_id): Path<i64>,
    Query(q): Query<NewItemQuery>,
) -> AppResult<Response> {
    let (list, _, user) = editable_list(&state, &ctx, list_id).await?;
    let mut form = ItemFormValues {
        priority: 2,
        quantity: 1,
        currency: "USD".into(),
        ..Default::default()
    };
    let mut import = None;
    let mut import_error = None;
    if let Some(url) = util::non_empty(q.url.as_deref()) {
        if q.clip.is_some() {
            form.url = url;
        } else {
            match state.importer.import(&url).await {
                Ok(outcome) => {
                    form = values_from_import(&outcome);
                    import = Some(outcome);
                }
                Err(e) => {
                    form.url = url;
                    import_error = Some(e.to_string());
                }
            }
        }
    }
    let other_lists = other_lists(&state, user.id, list.id).await?;
    render(ItemFormPage {
        ctx,
        list,
        item_id: None,
        form,
        import,
        import_error,
        error: None,
        other_lists,
    })
}

/// The form's fields, for showing it again after a problem.
fn form_values(f: &ItemInput) -> ItemFormValues {
    ItemFormValues {
        url: f.url.clone().unwrap_or_default(),
        title: f.title.clone(),
        price: f.price.clone().unwrap_or_default(),
        currency: f.currency.clone().unwrap_or_else(|| "USD".into()),
        image_url: f.image_url.clone().unwrap_or_default(),
        store: f.store.clone().unwrap_or_default(),
        notes: f.notes.clone().unwrap_or_default(),
        priority: f.priority.unwrap_or(2),
        quantity: f.quantity.unwrap_or(1),
        import_source: f.import_source.clone().unwrap_or_default(),
    }
}

pub async fn create_item(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(list_id): Path<i64>,
    Form(f): Form<ItemInput>,
) -> AppResult<Response> {
    let (list, _, user) = editable_list(&state, &ctx, list_id).await?;
    let result = match f.validate() {
        Ok(clean) => items::add(&state, &ctx.actor()?, list_id, &clean)
            .await
            .map(|_| clean),
        Err(msg) => Err(AppError::BadRequest(msg)),
    };
    match result {
        Ok(clean) => Ok(redirect_flash(
            &format!("/lists/{list_id}"),
            "ok",
            &format!("Added “{}”.", clean.title),
        )),
        Err(AppError::BadRequest(msg)) => {
            let other_lists = other_lists(&state, user.id, list.id).await?;
            render(ItemFormPage {
                ctx,
                list,
                item_id: None,
                form: form_values(&f),
                import: None,
                import_error: None,
                error: Some(msg),
                other_lists,
            })
        }
        Err(e) => Err(e),
    }
}

/// Load an item and its list, requiring edit rights.
async fn editable_item(
    state: &AppState,
    ctx: &Ctx,
    item_id: i64,
) -> AppResult<(Item, Wishlist, i64)> {
    let actor = ctx.actor()?;
    let (item, list) = items::editable_item(&state.db, &actor, item_id).await?;
    Ok((item, list, actor.id()))
}

pub async fn edit_item_page(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let (item, list, uid) = editable_item(&state, &ctx, id).await?;
    let other_lists = other_lists(&state, uid, list.id).await?;
    render(ItemFormPage {
        ctx,
        list,
        item_id: Some(item.id),
        form: values_from_item(&item),
        import: None,
        import_error: None,
        error: None,
        other_lists,
    })
}

pub async fn update_item(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    Form(f): Form<ItemInput>,
) -> AppResult<Response> {
    let (item, list, uid) = editable_item(&state, &ctx, id).await?;
    let result = match f.validate() {
        Ok(clean) => items::update(&state, &ctx.actor()?, id, &clean).await,
        Err(msg) => Err(AppError::BadRequest(msg)),
    };
    match result {
        Ok(list) => Ok(redirect_flash(
            &format!("/lists/{}#item-{id}", list.id),
            "ok",
            "Saved.",
        )),
        Err(AppError::BadRequest(msg)) => {
            let other_lists = other_lists(&state, uid, list.id).await?;
            render(ItemFormPage {
                ctx,
                list,
                item_id: Some(item.id),
                form: form_values(&f),
                import: None,
                import_error: None,
                error: Some(msg),
                other_lists,
            })
        }
        Err(e) => Err(e),
    }
}

pub async fn delete_item(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let (item, list) = items::delete(&state, &ctx.actor()?, id).await?;
    Ok(redirect_flash(
        &format!("/lists/{}", list.id),
        "ok",
        &format!("Removed “{}”.", item.title),
    ))
}

pub async fn toggle_received(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let (item, list, _) = editable_item(&state, &ctx, id).await?;
    let back = format!("/lists/{}", list.id);
    let outcome = match items::set_received(&state, &ctx.actor()?, id, !item.received).await {
        Ok((outcome, _)) => outcome,
        Err(AppError::BadRequest(msg)) => return Ok(redirect_flash(&back, "error", &msg)),
        Err(e) => return Err(e),
    };
    let msg = if item.received {
        "Moved back to the wish list."
    } else if outcome == items::Received::ChangedAndBought {
        "Marked as received 🎉 It's in your gift history."
    } else {
        "Marked as received 🎉"
    };
    Ok(redirect_flash(&back, "ok", msg))
}

#[derive(Deserialize)]
pub struct CopyForm {
    target_list: i64,
    mode: String,
}

pub async fn copy_item(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    Form(f): Form<CopyForm>,
) -> AppResult<Response> {
    let actor = ctx.actor()?;
    let (_, list) = items::editable_item(&state.db, &actor, id).await?;
    let back = format!("/lists/{}", list.id);
    let result = if f.mode == "move" {
        items::move_to(&state, &actor, id, f.target_list)
            .await
            .map(|moved| match moved {
                Some(target) => format!("Moved to “{}”.", target.title),
                None => "Already here.".to_string(),
            })
    } else {
        items::copy(&state, &actor, id, f.target_list)
            .await
            .map(|(_, target)| format!("Copied to “{}”.", target.title))
    };
    match result {
        Ok(msg) => Ok(redirect_flash(&back, "ok", &msg)),
        Err(AppError::BadRequest(msg)) => Ok(redirect_flash(&back, "error", &msg)),
        Err(e) => Err(e),
    }
}

#[derive(Deserialize)]
pub struct SaveForm {
    target_list: i64,
}

/// Copy a wish from a list the user is browsing onto one of their own lists.
async fn save_to_own_list(
    state: &AppState,
    ctx: &Ctx,
    item: &Item,
    target_list: i64,
    back: &str,
) -> AppResult<Response> {
    Ok(
        match items::save_to_own_list(state, &ctx.actor()?, item, target_list).await {
            Ok((items::Saved::Added(_), target)) => redirect_flash(
                back,
                "ok",
                &format!("Added “{}” to “{}”.", item.title, target.title),
            ),
            Ok((items::Saved::AlreadyThere, target)) => redirect_flash(
                back,
                "ok",
                &format!("“{}” is already on “{}”.", item.title, target.title),
            ),
            Err(AppError::BadRequest(msg)) => redirect_flash(back, "error", &msg),
            Err(e) => return Err(e),
        },
    )
}

/// Save a wish from a list shared with the user (through a family) to one of their own lists.
pub async fn save_item(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    Form(f): Form<SaveForm>,
) -> AppResult<Response> {
    let item = items::visible_item(&state.db, &ctx.actor()?, id).await?;
    let back = format!("/lists/{}#item-{id}", item.wishlist_id);
    save_to_own_list(&state, &ctx, &item, f.target_list, &back).await
}

/// Save a wish seen through a list's public link to one of the signed-in user's own lists.
pub async fn public_save_item(
    State(state): State<AppState>,
    ctx: Ctx,
    Path((token, id)): Path<(String, i64)>,
    Form(f): Form<SaveForm>,
) -> AppResult<Response> {
    ctx.require_user()?;
    let list = lists::by_public_token(&state.db, &token).await?;
    let item = db::get_item(&state.db, id)
        .await?
        .filter(|i| i.wishlist_id == list.id)
        .ok_or(AppError::NotFound)?;
    let back = format!("/p/{token}#item-{id}");
    save_to_own_list(&state, &ctx, &item, f.target_list, &back).await
}

// ---------------------------------------------------------------- reservations

#[derive(Deserialize)]
pub struct ClaimForm {
    quantity: Option<i64>,
    guest_name: Option<String>,
    /// "2027-01": the month from which the list owner may see this reservation.
    reveal_month: Option<String>,
}

pub async fn claim_item(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    Form(f): Form<ClaimForm>,
) -> AppResult<Response> {
    let actor = ctx.actor()?;
    let item = db::get_item(&state.db, id)
        .await?
        .ok_or(AppError::NotFound)?;
    let back = format!("/lists/{}#item-{id}", item.wishlist_id);
    Ok(
        match reservations::reserve(
            &state.db,
            &actor,
            id,
            Quantity::Add(f.quantity),
            f.reveal_month.as_deref(),
        )
        .await
        {
            Ok(_) => redirect_flash(
                &back,
                "ok",
                &format!(
                    "You're getting “{}”. It's on your shopping list.",
                    item.title
                ),
            ),
            Err(AppError::BadRequest(msg)) => redirect_flash(&back, "error", &msg),
            Err(e) => return Err(e),
        },
    )
}

pub async fn public_claim(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    Path((token, id)): Path<(String, i64)>,
    Form(f): Form<ClaimForm>,
) -> AppResult<Response> {
    let list = lists::by_public_token(&state.db, &token).await?;
    let item = db::get_item(&state.db, id)
        .await?
        .filter(|i| i.wishlist_id == list.id)
        .ok_or(AppError::NotFound)?;
    let back = format!("/p/{token}#item-{id}");
    let reveal_on =
        match reservations::reveal_choice(&state.db, &list, f.reveal_month.as_deref()).await {
            Ok(r) => r,
            Err(AppError::BadRequest(msg)) => return Ok(redirect_flash(&back, "error", &msg)),
            Err(e) => return Err(e),
        };
    let mut set_cookie = None;
    let claimer = match &ctx.user {
        Some(user) => {
            let access = db::list_access(&state.db, &list, Some(user.id)).await?;
            if access.can_edit()
                && !db::sees_claims(&state.db, &list, access, Some(user.id)).await?
            {
                return Ok(redirect_flash(
                    &back,
                    "error",
                    "You manage this list, so reservations are hidden from you.",
                ));
            }
            if let Some(admin) = ctx.acting_admin() {
                if db::claims_hidden_from(&state.db, list.id, admin.id).await? {
                    return Err(AppError::Forbidden);
                }
            }
            Claimer::User(user.id)
        }
        None => {
            let Some(name) = util::non_empty(f.guest_name.as_deref())
                .map(|n| n.chars().take(60).collect::<String>())
            else {
                return Ok(redirect_flash(
                    &back,
                    "error",
                    "Please enter your name so others know this gift is taken.",
                ));
            };
            let guest_token = auth::read_cookie(&headers, auth::GUEST_COOKIE)
                .filter(|t| t.len() >= 20 && t.len() <= 64);
            let guest_token = match guest_token {
                Some(t) => t,
                None => {
                    let t = util::random_token(24);
                    set_cookie = Some(auth::cookie_header(
                        auth::GUEST_COOKIE,
                        &t,
                        365 * 86400,
                        state.config.secure_cookies,
                    ));
                    t
                }
            };
            Claimer::Guest {
                name,
                token: guest_token,
            }
        }
    };
    let mut resp = match reservations::insert_claim(
        &state.db,
        item.id,
        &claimer,
        Quantity::Add(f.quantity),
        reveal_on.as_deref(),
    )
    .await
    {
        Ok(_) => redirect_flash(
            &back,
            "ok",
            &format!("Thanks! “{}” is reserved for you.", item.title),
        ),
        Err(AppError::BadRequest(msg)) => redirect_flash(&back, "error", &msg),
        Err(e) => return Err(e),
    };
    if let Some(c) = set_cookie {
        resp.headers_mut().append(SET_COOKIE, c);
    }
    Ok(resp)
}

#[derive(Deserialize, Default)]
pub struct BackForm {
    back: Option<String>,
}

pub async fn unclaim(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    Form(f): Form<BackForm>,
) -> AppResult<Response> {
    let list_id = reservations::release(&state, &ctx.actor()?, id).await?;
    let back = f
        .back
        .map(|b| util::safe_next(Some(&b)))
        .unwrap_or_else(|| format!("/lists/{list_id}"));
    Ok(redirect_flash(
        &back,
        "ok",
        "Reservation released — someone else can get it now.",
    ))
}

pub async fn public_unclaim(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    Path((token, id)): Path<(String, i64)>,
) -> AppResult<Response> {
    let list = lists::by_public_token(&state.db, &token).await?;
    let owner = reservations::claim_owner(&state.db, id).await?;
    let guest = auth::read_cookie(&headers, auth::GUEST_COOKIE);
    let mine = owner.wishlist_id == list.id
        && match (&ctx.user, owner.user_id) {
            (Some(u), Some(uid)) => u.id == uid,
            (None, None) => guest.is_some() && guest == owner.guest_token,
            _ => false,
        };
    if !mine {
        return Err(AppError::Forbidden);
    }
    reservations::release_claim(&state, id).await?;
    Ok(redirect_flash(
        &format!("/p/{token}"),
        "ok",
        "Reservation released.",
    ))
}

pub async fn toggle_purchased(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    Form(f): Form<BackForm>,
) -> AppResult<Response> {
    let actor = ctx.actor()?;
    let owner = reservations::claim_owner(&state.db, id).await?;
    if owner.user_id != Some(actor.id()) {
        return Err(AppError::Forbidden);
    }
    reservations::set_purchased(&state, &actor, id, !owner.purchased).await?;
    let back = f
        .back
        .map(|b| util::safe_next(Some(&b)))
        .unwrap_or_else(|| "/reservations".into());
    let msg = if owner.purchased {
        "Marked as not yet bought."
    } else {
        "Marked as bought. Nice!"
    };
    Ok(redirect_flash(&back, "ok", msg))
}

#[derive(Deserialize)]
pub struct RevealForm {
    reveal_month: Option<String>,
    back: Option<String>,
}

/// Change when the list owner may see one of your reservations.
pub async fn set_reveal(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    Form(f): Form<RevealForm>,
) -> AppResult<Response> {
    let back = f
        .back
        .map(|b| util::safe_next(Some(&b)))
        .unwrap_or_else(|| "/reservations".into());
    let month = f.reveal_month.unwrap_or_default();
    Ok(
        match reservations::set_reveal(&state.db, &ctx.actor()?, id, &month).await {
            Ok(month) => redirect_flash(
                &back,
                "ok",
                &format!(
                    "They'll be able to see it from {}.",
                    util::pretty_month(month)
                ),
            ),
            Err(AppError::BadRequest(_)) => {
                redirect_flash(&back, "error", "Please pick a month from the list.")
            }
            Err(e) => return Err(e),
        },
    )
}

pub async fn reservations(State(state): State<AppState>, ctx: Ctx) -> AppResult<Response> {
    let list = reservations::shopping_list(&state.db, &ctx.actor()?).await?;
    let total_to_buy = list.total_display();
    let view = |r: reservations::Reservation| ReservationView {
        reveal_options: if r.surprise {
            month_options(r.reveal_on.as_deref().and_then(util::parse_date))
        } else {
            vec![]
        },
        claim_id: r.claim_id,
        quantity: r.quantity,
        purchased: r.purchased,
        surprise: r.surprise,
        reveal_on: r.reveal_on,
        item: r.item,
        list_id: r.list_id,
        list_title: r.list_title,
        recipient: r.recipient,
        event_date: r.event_date,
    };
    render(ReservationsPage {
        ctx,
        to_buy: list.to_buy.into_iter().map(view).collect(),
        purchased: list.purchased.into_iter().map(view).collect(),
        total_to_buy,
    })
}

// ---------------------------------------------------------------- gift history

#[derive(Deserialize, Default)]
pub struct HistoryQuery {
    q: Option<String>,
}

pub async fn history(
    State(state): State<AppState>,
    ctx: Ctx,
    Query(query): Query<HistoryQuery>,
) -> AppResult<Response> {
    let gifts = reservations::gift_history(&state.db, &ctx.actor()?).await?;
    let total = gifts.len();
    let q = util::non_empty(query.q.as_deref()).unwrap_or_default();
    let needle = q.to_lowercase();
    let mut groups: Vec<(String, Vec<Gift>)> = Vec::new();
    for gift in gifts.into_iter().filter(|g| g.matches(&needle)) {
        match groups.last_mut() {
            Some((recipient, list)) if *recipient == gift.recipient => list.push(gift),
            _ => groups.push((gift.recipient.clone(), vec![gift])),
        }
    }
    render(HistoryPage {
        ctx,
        q,
        total,
        groups,
    })
}

pub async fn delete_history(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let user = ctx.require_user()?.clone();
    let res = sqlx::query("DELETE FROM gift_history WHERE id = ? AND buyer_id = ?")
        .bind(id)
        .bind(user.id)
        .execute(&state.db)
        .await?;
    if res.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    state.image_jobs.wake();
    Ok(redirect_flash(
        "/history",
        "ok",
        "Removed from your gift history.",
    ))
}

// ---------------------------------------------------------------- import

#[derive(Deserialize, Default)]
pub struct AddQuery {
    url: Option<String>,
    clip: Option<String>,
}

/// Target of the "Add to Wishful Thinking" bookmarklet: pick a list for the current page.
pub async fn add_page(
    State(state): State<AppState>,
    ctx: Ctx,
    Query(q): Query<AddQuery>,
) -> AppResult<Response> {
    let user = ctx.require_user()?.clone();
    let lists: Vec<_> = db::lists_managed_by(&state.db, user.id)
        .await?
        .into_iter()
        .filter(|l| !l.archived)
        .collect();
    let url = q.url.unwrap_or_default();
    let clip = q.clip.is_some();
    if lists.len() == 1 && !url.is_empty() {
        // Browsers carry the bookmarklet's #clip=… data across this redirect.
        return Ok(axum::response::Redirect::to(&format!(
            "/lists/{}/items/new?url={}{}",
            lists[0].id,
            util::urlencode(&url),
            if clip { "&clip=1" } else { "" }
        ))
        .into_response());
    }
    render(AddPage {
        ctx,
        url,
        clip,
        lists,
    })
}

pub async fn import_list_page(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(list_id): Path<i64>,
) -> AppResult<Response> {
    let (list, _, _) = editable_list(&state, &ctx, list_id).await?;
    render(ListImportPage {
        ctx,
        list,
        url: String::new(),
        error: None,
    })
}

#[derive(Deserialize)]
pub struct ImportListForm {
    url: String,
}

pub async fn import_list(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(list_id): Path<i64>,
    Form(f): Form<ImportListForm>,
) -> AppResult<Response> {
    let (list, _, _) = editable_list(&state, &ctx, list_id).await?;
    let error = match items::import_amazon_list(&state, &ctx.actor()?, list_id, &f.url).await {
        Ok(imported) if !imported.empty => {
            return Ok(redirect_flash(
                &format!("/lists/{list_id}"),
                "ok",
                &imported.message(),
            ))
        }
        Ok(_) => "That Amazon list opened fine, but it has no items on it.".to_string(),
        Err(AppError::BadRequest(msg)) => msg,
        Err(e) => return Err(e),
    };
    render(ListImportPage {
        ctx,
        list,
        url: f.url,
        error: Some(error),
    })
}

#[derive(Deserialize)]
pub struct ImportRequest {
    url: String,
}

#[derive(Serialize)]
pub struct ImportResponse {
    ok: bool,
    error: Option<String>,
    url: String,
    title: String,
    price: String,
    currency: String,
    image_url: String,
    store: String,
    import_source: String,
    llm_used: Option<String>,
    warnings: Vec<String>,
    found: Vec<&'static str>,
}

/// JSON import endpoint used by the item form to fill fields without a page reload.
pub async fn import_api(
    State(state): State<AppState>,
    ctx: Ctx,
    Json(req): Json<ImportRequest>,
) -> AppResult<Json<ImportResponse>> {
    ctx.require_user()?;
    let result = state.importer.import(&req.url).await;
    Ok(Json(import_response(result, req.url)))
}

#[derive(Deserialize)]
pub struct PageImportRequest {
    url: String,
    page: PageSnapshot,
}

/// Like [`import_api`], but reads product data the bookmarklet collected in the user's own
/// browser instead of fetching the page, so stores that block servers still work.
pub async fn import_page_api(
    State(state): State<AppState>,
    ctx: Ctx,
    Json(req): Json<PageImportRequest>,
) -> AppResult<Json<ImportResponse>> {
    ctx.require_user()?;
    let result = state.importer.import_snapshot(&req.url, &req.page).await;
    Ok(Json(import_response(result, req.url)))
}

fn import_response(
    result: Result<ImportOutcome, crate::importer::fetch::FetchError>,
    url: String,
) -> ImportResponse {
    match result {
        Ok(outcome) => {
            let v = values_from_import(&outcome);
            let mut found = vec![];
            if outcome.info.title.is_some() {
                found.push("name");
            }
            if outcome.info.price_cents.is_some() {
                found.push("price");
            }
            if outcome.info.image_url.is_some() {
                found.push("picture");
            }
            if outcome.info.store.is_some() {
                found.push("store");
            }
            ImportResponse {
                ok: true,
                error: None,
                url: v.url,
                title: v.title,
                price: v.price,
                currency: v.currency,
                image_url: v.image_url,
                store: v.store,
                import_source: v.import_source,
                llm_used: outcome.llm_used,
                warnings: outcome.warnings,
                found,
            }
        }
        Err(e) => ImportResponse {
            ok: false,
            error: Some(e.to_string()),
            url,
            title: String::new(),
            price: String::new(),
            currency: String::new(),
            image_url: String::new(),
            store: String::new(),
            import_source: String::new(),
            llm_used: None,
            warnings: vec![],
            found: vec![],
        },
    }
}

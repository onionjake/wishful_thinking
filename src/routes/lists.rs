use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::Form;
use serde::Deserialize;

use crate::auth::{self, redirect_flash};
use crate::db::{self, Access, User, Wishlist};
use crate::error::{AppError, AppResult};
use crate::service::items;
use crate::service::lists::{self, ListInput, PublicLink, Sort, Viewer};
use crate::templates::{month_options, render, Ctx, ListFormPage, ListPage, SharePage};
use crate::AppState;

/// Load a list and check the current user may edit it.
pub async fn editable_list(
    state: &AppState,
    ctx: &Ctx,
    list_id: i64,
) -> AppResult<(Wishlist, Access, User)> {
    let user = ctx.require_user()?.clone();
    let (list, access) = lists::editable(&state.db, user.id, list_id).await?;
    Ok((list, access, user))
}

#[derive(Deserialize)]
pub struct ListForm {
    title: String,
    recipient_name: Option<String>,
    description: Option<String>,
    event_date: Option<String>,
    show_claims_to_owner: Option<String>,
    #[serde(default)]
    families: Vec<i64>,
}

impl ListForm {
    fn input(&self) -> ListInput {
        ListInput {
            title: self.title.clone(),
            recipient_name: self.recipient_name.clone(),
            description: self.description.clone(),
            event_date: self.event_date.clone(),
            show_claims_to_owner: self.show_claims_to_owner.is_some(),
        }
    }
}

pub async fn new_list_page(State(state): State<AppState>, ctx: Ctx) -> AppResult<Response> {
    let user = ctx.require_user()?.clone();
    let families = db::families_for_user(&state.db, user.id)
        .await?
        .into_iter()
        .map(|f| (f, true))
        .collect();
    render(ListFormPage {
        ctx,
        list: None,
        title: String::new(),
        recipient_name: String::new(),
        description: String::new(),
        event_date: String::new(),
        show_claims_to_owner: false,
        can_set_claims: true,
        families,
        error: None,
    })
}

pub async fn create_list(
    State(state): State<AppState>,
    ctx: Ctx,
    axum_extra::extract::Form(f): axum_extra::extract::Form<ListForm>,
) -> AppResult<Response> {
    let actor = ctx.actor()?;
    match lists::create(&state.db, &actor, f.input(), &f.families).await {
        Ok(id) => Ok(redirect_flash(
            &format!("/lists/{id}"),
            "ok",
            "List created. Add your first wish!",
        )),
        Err(AppError::BadRequest(msg)) => {
            let families = db::families_for_user(&state.db, actor.id())
                .await?
                .into_iter()
                .map(|fam| {
                    let on = f.families.contains(&fam.id);
                    (fam, on)
                })
                .collect();
            render(ListFormPage {
                ctx,
                list: None,
                title: f.title.clone(),
                recipient_name: f.recipient_name.clone().unwrap_or_default(),
                description: f.description.clone().unwrap_or_default(),
                event_date: f.event_date.clone().unwrap_or_default(),
                show_claims_to_owner: f.show_claims_to_owner.is_some(),
                can_set_claims: true,
                families,
                error: Some(msg),
            })
        }
        Err(e) => Err(e),
    }
}

pub async fn edit_list_page(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let (list, access, _) = editable_list(&state, &ctx, id).await?;
    render(ListFormPage {
        ctx,
        title: list.title.clone(),
        recipient_name: list.recipient_name.clone().unwrap_or_default(),
        description: list.description.clone().unwrap_or_default(),
        event_date: list.event_date.clone().unwrap_or_default(),
        show_claims_to_owner: list.show_claims_to_owner,
        can_set_claims: access == Access::Owner,
        list: Some(list),
        families: vec![],
        error: None,
    })
}

pub async fn update_list(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    axum_extra::extract::Form(f): axum_extra::extract::Form<ListForm>,
) -> AppResult<Response> {
    let actor = ctx.actor()?;
    match lists::update(&state.db, &actor, id, f.input()).await {
        Ok(_) => Ok(redirect_flash(
            &format!("/lists/{id}"),
            "ok",
            "List updated.",
        )),
        Err(AppError::BadRequest(msg)) => {
            let (list, access, _) = editable_list(&state, &ctx, id).await?;
            render(ListFormPage {
                ctx,
                title: f.title.clone(),
                recipient_name: f.recipient_name.clone().unwrap_or_default(),
                description: f.description.clone().unwrap_or_default(),
                event_date: f.event_date.clone().unwrap_or_default(),
                show_claims_to_owner: f.show_claims_to_owner.is_some(),
                can_set_claims: access == Access::Owner,
                list: Some(list),
                families: vec![],
                error: Some(msg),
            })
        }
        Err(e) => Err(e),
    }
}

pub async fn delete_list(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let list = lists::delete(&state, &ctx.actor()?, id).await?;
    Ok(redirect_flash(
        "/",
        "ok",
        &format!("Deleted “{}”.", list.title),
    ))
}

pub async fn toggle_archive(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let (list, _, _) = editable_list(&state, &ctx, id).await?;
    let back = format!("/lists/{id}");
    match lists::set_archived(&state.db, &ctx.actor()?, id, !list.archived).await {
        Ok(()) => {}
        Err(AppError::BadRequest(msg)) => return Ok(redirect_flash(&back, "error", &msg)),
        Err(e) => return Err(e),
    }
    let msg = if list.archived {
        "List restored."
    } else {
        "List archived. Family members won't see it until you restore it."
    };
    Ok(redirect_flash(&back, "ok", msg))
}

// ---------------------------------------------------------------- viewing

#[derive(Deserialize, Default)]
pub struct ViewQuery {
    sort: Option<String>,
}

pub async fn view_list(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    Query(q): Query<ViewQuery>,
) -> AppResult<Response> {
    let list = db::get_list(&state.db, id)
        .await?
        .ok_or(AppError::NotFound)?;
    let access = db::list_access(&state.db, &list, ctx.user.as_ref().map(|u| u.id)).await?;
    if !access.can_view() {
        return Err(if ctx.user.is_none() {
            AppError::LoginRequired(ctx.path.clone())
        } else {
            AppError::NotFound
        });
    }
    if list.archived && !access.can_edit() {
        return Err(AppError::NotFound);
    }
    let page = build_list_page(&state, ctx, list, access, false, None, q.sort).await?;
    render(page)
}

pub async fn public_list(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    Path(token): Path<String>,
    Query(q): Query<ViewQuery>,
) -> AppResult<Response> {
    let list = lists::by_public_token(&state.db, &token).await?;
    let access = db::list_access(&state.db, &list, ctx.user.as_ref().map(|u| u.id)).await?;
    let guest = auth::read_cookie(&headers, auth::GUEST_COOKIE);
    let page = build_list_page(&state, ctx, list, access, true, guest, q.sort).await?;
    render(page)
}

pub async fn build_list_page(
    state: &AppState,
    ctx: Ctx,
    list: Wishlist,
    access: Access,
    public_view: bool,
    guest_token: Option<String>,
    sort: Option<String>,
) -> AppResult<ListPage> {
    let viewer = Viewer {
        user_id: ctx.user.as_ref().map(|u| u.id),
        acting_admin: ctx.acting_admin().map(|a| a.id),
        guest_token,
    };
    let sort = Sort::parse(sort.as_deref().unwrap_or(""));
    let view = lists::view(&state.db, &viewer, list, access, public_view, sort).await?;
    let public_url = view
        .list
        .public_token
        .as_ref()
        .map(|t| state.absolute(&ctx.base_url, &format!("/p/{t}")));
    // Signed-in visitors can save wishes they like to one of their own lists.
    let my_lists = match viewer.user_id {
        Some(uid) if !access.can_edit() => items::other_lists(&state.db, uid, view.list.id).await?,
        _ => vec![],
    };
    Ok(ListPage {
        reveal_options: month_options(view.default_reveal),
        secret_reservations: view.secret_reservations,
        owner_name: view.owner_name,
        is_editor: access.can_edit(),
        is_owner: access == Access::Owner,
        public_view,
        claims_visible: view.claims_visible,
        claim_names_visible: view.claim_names_visible,
        can_claim: view.can_claim,
        items: view.items,
        taken: view.taken,
        received: view.received,
        family_names: view.family_names,
        public_url,
        guest_name: String::new(),
        my_lists,
        sort: sort.as_str().to_string(),
        list: view.list,
        ctx,
    })
}

// ---------------------------------------------------------------- sharing

pub async fn share_page(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let (list, access, user) = editable_list(&state, &ctx, id).await?;
    let shared: Vec<i64> =
        sqlx::query_scalar("SELECT family_id FROM wishlist_families WHERE wishlist_id = ?")
            .bind(id)
            .fetch_all(&state.db)
            .await?;
    let families = db::families_for_user(&state.db, user.id)
        .await?
        .into_iter()
        .map(|f| {
            let on = shared.contains(&f.id);
            (f, on)
        })
        .collect();
    let owner: User = sqlx::query_as("SELECT id, email, display_name FROM users WHERE id = ?")
        .bind(list.owner_id)
        .fetch_one(&state.db)
        .await?;
    let managers: Vec<db::Manager> = sqlx::query_as(
        "SELECT u.id, u.email, u.display_name, m.sees_claims FROM wishlist_managers m JOIN users u ON u.id = m.user_id
          WHERE m.wishlist_id = ? ORDER BY u.display_name",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    // Co-manager candidates: anyone in a family with the owner.
    let candidates: Vec<User> = sqlx::query_as(
        "SELECT DISTINCT u.id, u.email, u.display_name FROM family_members a
           JOIN family_members b ON b.family_id = a.family_id
           JOIN users u ON u.id = b.user_id
          WHERE a.user_id = ?1 AND b.user_id != ?1
            AND u.id NOT IN (SELECT user_id FROM wishlist_managers WHERE wishlist_id = ?2)
          ORDER BY u.display_name",
    )
    .bind(list.owner_id)
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    let public_url = list
        .public_token
        .as_ref()
        .map(|t| state.absolute(&ctx.base_url, &format!("/p/{t}")));
    render(SharePage {
        ctx,
        list,
        is_owner: access == Access::Owner,
        families,
        public_url,
        owner,
        managers,
        candidates,
    })
}

#[derive(Deserialize)]
pub struct FamiliesForm {
    #[serde(default)]
    families: Vec<i64>,
}

pub async fn update_families(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    axum_extra::extract::Form(f): axum_extra::extract::Form<FamiliesForm>,
) -> AppResult<Response> {
    lists::set_families(&state.db, &ctx.actor()?, id, &f.families).await?;
    Ok(redirect_flash(
        &format!("/lists/{id}/share"),
        "ok",
        "Family sharing updated.",
    ))
}

#[derive(Deserialize)]
pub struct PublicForm {
    action: String,
}

pub async fn update_public_link(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    Form(f): Form<PublicForm>,
) -> AppResult<Response> {
    let (link, msg) = match f.action.as_str() {
        "enable" => (
            PublicLink::On,
            "Public link created. Anyone with the link can view this list.",
        ),
        "regenerate" => (
            PublicLink::Regenerate,
            "New link created. The old link no longer works.",
        ),
        "disable" => (PublicLink::Off, "Public link turned off."),
        _ => return Err(AppError::BadRequest("Unknown action".into())),
    };
    lists::set_public_link(&state.db, &ctx.actor()?, id, link).await?;
    Ok(redirect_flash(&format!("/lists/{id}/share"), "ok", msg))
}

#[derive(Deserialize)]
pub struct ManagerForm {
    user_id: i64,
    /// Checked when the new co-manager should see reservations (e.g. the other parent).
    sees_claims: Option<String>,
}

pub async fn add_manager(
    State(state): State<AppState>,
    ctx: Ctx,
    Path(id): Path<i64>,
    Form(f): Form<ManagerForm>,
) -> AppResult<Response> {
    let (list, access, _) = editable_list(&state, &ctx, id).await?;
    if access != Access::Owner {
        return Err(AppError::Forbidden);
    }
    // Must share a family with the owner.
    let res = sqlx::query(
        "INSERT OR IGNORE INTO wishlist_managers (wishlist_id, user_id, sees_claims)
         SELECT ?1, b.user_id, ?4 FROM family_members a JOIN family_members b ON b.family_id = a.family_id
          WHERE a.user_id = ?2 AND b.user_id = ?3 AND b.user_id != ?2 LIMIT 1",
    )
    .bind(id)
    .bind(list.owner_id)
    .bind(f.user_id)
    .bind(f.sees_claims.is_some())
    .execute(&state.db)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(redirect_flash(
            &format!("/lists/{id}/share"),
            "error",
            "Co-managers must be in one of your families.",
        ));
    }
    Ok(redirect_flash(
        &format!("/lists/{id}/share"),
        "ok",
        if f.sees_claims.is_some() {
            "Co-manager added. They can add and edit items, and see what's been reserved."
        } else {
            "Co-manager added. They can add and edit items, but won't see what's been reserved."
        },
    ))
}

#[derive(Deserialize)]
pub struct SeesClaimsForm {
    sees_claims: String,
}

/// Change whether one manager of a list (the owner or a co-manager) sees reservations.
/// The owner decides for everyone; a co-manager may only hide them from themselves, so a child
/// who co-manages their own list can't peek.
pub async fn set_sees_claims(
    State(state): State<AppState>,
    ctx: Ctx,
    Path((id, uid)): Path<(i64, i64)>,
    Form(f): Form<SeesClaimsForm>,
) -> AppResult<Response> {
    // An admin acting as the owner mustn't uncover their own surprises this way.
    if f.sees_claims == "1" && ctx.acting_admin().is_some_and(|a| a.id == uid) {
        return Err(AppError::BadRequest(
            "That's you. You're acting as someone else, so this would show you your own surprises. Stop acting and change it as yourself.".into(),
        ));
    }
    let (list, access, user) = editable_list(&state, &ctx, id).await?;
    let sees = f.sees_claims == "1";
    let is_owner = access == Access::Owner;
    if !(is_owner || (user.id == uid && !sees)) {
        return Err(AppError::Forbidden);
    }
    let changed = if uid == list.owner_id {
        sqlx::query("UPDATE wishlists SET show_claims_to_owner = ? WHERE id = ?")
            .bind(sees)
            .bind(id)
            .execute(&state.db)
            .await?
    } else {
        sqlx::query(
            "UPDATE wishlist_managers SET sees_claims = ? WHERE wishlist_id = ? AND user_id = ?",
        )
        .bind(sees)
        .bind(id)
        .bind(uid)
        .execute(&state.db)
        .await?
    };
    if changed.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    let msg = match (user.id == uid, sees) {
        (true, true) => "You'll now see what's been reserved.",
        (true, false) => "Reservations are now hidden from you.",
        (false, true) => "They'll now see what's been reserved.",
        (false, false) => "Reservations are now hidden from them.",
    };
    Ok(redirect_flash(&format!("/lists/{id}/share"), "ok", msg))
}

pub async fn remove_manager(
    State(state): State<AppState>,
    ctx: Ctx,
    Path((id, uid)): Path<(i64, i64)>,
) -> AppResult<Response> {
    // An admin acting as the owner mustn't uncover their own surprises this way.
    if ctx.acting_admin().is_some_and(|a| a.id == uid) {
        return Err(AppError::BadRequest(
            "That's you. You're acting as someone else, so this would show you your own surprises. Stop acting and change it as yourself.".into(),
        ));
    }
    let (_, access, user) = editable_list(&state, &ctx, id).await?;
    // Owners can remove anyone; a manager can remove themselves.
    if access != Access::Owner && user.id != uid {
        return Err(AppError::Forbidden);
    }
    sqlx::query("DELETE FROM wishlist_managers WHERE wishlist_id = ? AND user_id = ?")
        .bind(id)
        .bind(uid)
        .execute(&state.db)
        .await?;
    if user.id == uid && access != Access::Owner {
        return Ok(redirect_flash(
            "/",
            "ok",
            "You're no longer a co-manager of that list.",
        ));
    }
    Ok(redirect_flash(
        &format!("/lists/{id}/share"),
        "ok",
        "Co-manager removed.",
    ))
}

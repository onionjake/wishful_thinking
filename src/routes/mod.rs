mod account;
mod admin;
mod families;
mod items;
mod lists;
mod pages;

use axum::middleware;
use axum::routing::{get, post};
use axum::Router;
use tower_http::trace::TraceLayer;

use crate::AppState;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(pages::home))
        .route("/static/style.css", get(pages::stylesheet))
        .route("/static/app.js", get(pages::script))
        .route("/favicon.svg", get(pages::favicon))
        .route("/manifest.webmanifest", get(pages::manifest))
        .route("/sw.js", get(pages::service_worker))
        .route("/apple-touch-icon.png", get(pages::apple_touch_icon))
        .route("/static/icon-192.png", get(pages::icon_192))
        .route("/static/icon-512.png", get(pages::icon_512))
        .route(
            "/static/icon-maskable-512.png",
            get(pages::icon_maskable_512),
        )
        .route("/healthz", get(|| async { "ok" }))
        .route("/images/{key}/{variant}", get(pages::stored_image))
        // accounts
        .route("/signup", get(account::signup_page).post(account::signup))
        .route("/login", get(account::login_page).post(account::login))
        .route("/logout", post(account::logout))
        .route("/forgot", get(account::forgot_page).post(account::forgot))
        .route(
            "/reset/{token}",
            get(account::reset_page).post(account::reset),
        )
        .route(
            "/account",
            get(account::account_page).post(account::update_account),
        )
        .route("/account/password", post(account::change_password))
        // lists
        .route("/lists/new", get(lists::new_list_page))
        .route("/lists", post(lists::create_list))
        .route("/lists/{id}", get(lists::view_list))
        .route(
            "/lists/{id}/edit",
            get(lists::edit_list_page).post(lists::update_list),
        )
        .route("/lists/{id}/delete", post(lists::delete_list))
        .route("/lists/{id}/archive", post(lists::toggle_archive))
        .route(
            "/lists/{id}/share",
            get(lists::share_page).post(lists::update_families),
        )
        .route("/lists/{id}/public", post(lists::update_public_link))
        .route("/lists/{id}/managers", post(lists::add_manager))
        .route(
            "/lists/{id}/managers/{uid}/claims",
            post(lists::set_sees_claims),
        )
        .route(
            "/lists/{id}/managers/{uid}/remove",
            post(lists::remove_manager),
        )
        .route("/p/{token}", get(lists::public_list))
        // items
        .route("/lists/{id}/items/new", get(items::new_item_page))
        .route(
            "/lists/{id}/import",
            get(items::import_list_page).post(items::import_list),
        )
        .route("/lists/{id}/items", post(items::create_item))
        .route(
            "/items/{id}/edit",
            get(items::edit_item_page).post(items::update_item),
        )
        .route("/items/{id}/delete", post(items::delete_item))
        .route("/items/{id}/received", post(items::toggle_received))
        .route("/items/{id}/copy", post(items::copy_item))
        .route("/items/{id}/claim", post(items::claim_item))
        .route("/items/{id}/save", post(items::save_item))
        .route("/claims/{id}/delete", post(items::unclaim))
        .route("/claims/{id}/purchased", post(items::toggle_purchased))
        .route("/claims/{id}/reveal", post(items::set_reveal))
        .route("/p/{token}/items/{id}/claim", post(items::public_claim))
        .route("/p/{token}/claims/{id}/delete", post(items::public_unclaim))
        .route("/p/{token}/items/{id}/save", post(items::public_save_item))
        .route("/reservations", get(items::reservations))
        .route("/history", get(items::history))
        .route("/history/{id}/delete", post(items::delete_history))
        .route("/add", get(items::add_page))
        .route("/api/import", post(items::import_api))
        .route("/api/import-page", post(items::import_page_api))
        // families
        .route(
            "/families",
            get(families::families_page).post(families::create_family),
        )
        .route("/families/{id}", get(families::family_page))
        .route("/families/{id}/edit", post(families::rename_family))
        .route("/families/{id}/invites", post(families::create_invite))
        .route(
            "/families/{id}/invites/{iid}/revoke",
            post(families::revoke_invite),
        )
        .route(
            "/families/{id}/members/{uid}/remove",
            post(families::remove_member),
        )
        .route("/families/{id}/leave", post(families::leave_family))
        .route("/families/{id}/delete", post(families::delete_family))
        // admin
        .route("/admin", get(admin::users_page))
        .route("/admin/users/{id}", get(admin::user_page))
        .route("/admin/users/{id}/act", post(admin::act_as))
        .route(
            "/admin/users/{id}/reset-password",
            post(admin::reset_password),
        )
        .route(
            "/admin/users/{id}/sign-out",
            post(admin::sign_out_everywhere),
        )
        .route("/admin/stop", post(admin::stop_acting))
        // connecting AI agents (the consent page is behind the cookie sign-in)
        .route(
            "/oauth/authorize",
            get(crate::oauth::endpoints::authorize_page)
                .post(crate::oauth::endpoints::authorize_decision),
        )
        .route("/account/apps/{id}/disconnect", post(account::disconnect_app))
        .route(
            "/join/{token}",
            get(families::join_page).post(families::join),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::auth::middleware,
        ))
        .with_state(state.clone())
        // Agents authenticate with bearer tokens, not cookies, so the MCP endpoint sits outside
        // the cookie/CSRF middleware.
        .merge(mcp_routes(state))
        .layer(TraceLayer::new_for_http())
}

/// `/mcp`, behind its bearer-token check, and the OAuth endpoints apps call directly. Browser-
/// based MCP clients call them from other origins; that's safe because they never use cookies.
fn mcp_routes(state: AppState) -> Router {
    Router::new()
        .route_service(crate::mcp::PATH, crate::mcp::service(state.clone()))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            crate::mcp::require_token,
        ))
        .merge(crate::oauth::endpoints::api_routes().with_state(state))
        .layer(cors())
}

pub(crate) fn cors() -> tower_http::cors::CorsLayer {
    use axum::http::{header, HeaderName, Method};
    tower_http::cors::CorsLayer::new()
        .allow_origin(tower_http::cors::Any)
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::ACCEPT,
            HeaderName::from_static("mcp-protocol-version"),
            HeaderName::from_static("mcp-method"),
            HeaderName::from_static("mcp-name"),
            HeaderName::from_static("mcp-session-id"),
            HeaderName::from_static("last-event-id"),
        ])
        .expose_headers([header::WWW_AUTHENTICATE, HeaderName::from_static("mcp-session-id")])
}

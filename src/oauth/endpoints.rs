//! The OAuth endpoints MCP clients use to connect:
//!
//! - `/.well-known/oauth-protected-resource[/mcp]` (RFC 9728) names this site as the
//!   authorization server for `/mcp`.
//! - `/.well-known/oauth-authorization-server` (RFC 8414) lists the endpoints below.
//! - `POST /oauth/register` (RFC 7591) lets an app register itself. Apps can instead use an
//!   https URL as their client id, pointing at a client ID metadata document.
//! - `GET/POST /oauth/authorize` is the consent page, behind the normal sign-in.
//! - `POST /oauth/token` swaps a code (with PKCE) or a refresh token for tokens.
//! - `POST /oauth/revoke` (RFC 7009) lets an app disconnect itself.
//!
//! Only public clients (no client secret) and PKCE with S256 are supported, as OAuth 2.1 and the
//! MCP authorization spec expect of agent apps.

use askama::Template;
use axum::extract::{Query, State};
use axum::http::header::{CACHE_CONTROL, PRAGMA};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::AppResult;
use crate::mcp;
use crate::oauth::{self, normalize_scope, SCOPE_READ};
use crate::templates::{render, Ctx};
use crate::util;
use crate::AppState;

const CODE_MINUTES: i64 = 10;
/// Registered apps that never got connected are forgotten after this long.
pub const UNUSED_CLIENT_DAYS: i64 = 30;
/// At most this many registrations an hour, so an anonymous endpoint can't fill the database.
const REGISTRATIONS_PER_HOUR: i64 = 500;
/// How long a client metadata document is trusted before it's fetched again.
const METADATA_REFRESH_HOURS: i64 = 24;

/// Endpoints apps call directly (from anywhere, without cookies).
pub fn api_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server),
        )
        .route("/oauth/register", post(register))
        .route("/oauth/token", post(token))
        .route("/oauth/revoke", post(revoke))
}

fn resource_url(base: &str) -> String {
    format!("{base}{}", mcp::PATH)
}

async fn protected_resource(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let base = mcp::base_url(&state, &headers);
    Json(json!({
        "resource": resource_url(&base),
        "authorization_servers": [base],
        "scopes_supported": [oauth::SCOPE_READ, oauth::SCOPE_WRITE],
        "bearer_methods_supported": ["header"],
        "resource_name": "Wishful Thinking",
        "resource_documentation": format!("{base}/account#agents"),
    }))
    .into_response()
}

async fn authorization_server(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let base = mcp::base_url(&state, &headers);
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "revocation_endpoint": format!("{base}/oauth/revoke"),
        "scopes_supported": [oauth::SCOPE_READ, oauth::SCOPE_WRITE],
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"],
        "revocation_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
        "client_id_metadata_document_supported": true,
        "authorization_response_iss_parameter_supported": true,
        "service_documentation": format!("{base}/account#agents"),
    }))
    .into_response()
}

// ---------------------------------------------------------------- errors

/// An RFC 6749 error response.
fn oauth_error(status: StatusCode, error: &str, description: &str) -> Response {
    no_store(
        (
            status,
            Json(json!({ "error": error, "error_description": description })),
        )
            .into_response(),
    )
}

fn no_store(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut()
        .insert(PRAGMA, HeaderValue::from_static("no-cache"));
    resp
}

fn server_error(e: impl std::fmt::Display) -> Response {
    tracing::error!(error = %e, "OAuth endpoint failed");
    oauth_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server_error",
        "Something went wrong. Try again.",
    )
}

// ---------------------------------------------------------------- clients

/// An app that may ask for access.
#[derive(Clone, Debug)]
pub struct Client {
    pub client_id: String,
    pub name: String,
    pub client_uri: Option<String>,
    pub redirect_uris: Vec<String>,
    /// Its client id is the https address of its metadata document, so its name and addresses
    /// come from the domain in that id.
    pub metadata_doc: bool,
}

fn is_loopback_http(u: &Url) -> bool {
    u.scheme() == "http"
        && matches!(
            u.host(),
            Some(url::Host::Domain("localhost"))
                | Some(url::Host::Ipv4(std::net::Ipv4Addr::LOCALHOST))
                | Some(url::Host::Ipv6(std::net::Ipv6Addr::LOCALHOST))
        )
}

/// A redirect URI an app may register: https anywhere, http only back to the same computer,
/// or an app's own scheme (`cursor://…`), never one that runs code in the browser.
pub fn acceptable_redirect(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw) else {
        return false;
    };
    if raw.len() > 2000 || u.fragment().is_some() {
        return false;
    }
    match u.scheme() {
        "https" => u.host().is_some(),
        "http" => is_loopback_http(&u),
        "javascript" | "data" | "file" | "vbscript" | "about" | "blob" | "ftp" | "ws" | "wss" => {
            false
        }
        _ => true,
    }
}

/// Whether `given` is one of the app's redirect URIs. Loopback ones match on any port, since
/// desktop apps listen on whichever port is free (RFC 8252).
fn redirect_matches(registered: &[String], given: &str) -> bool {
    registered.iter().any(|r| {
        if r == given {
            return true;
        }
        match (Url::parse(r), Url::parse(given)) {
            (Ok(mut a), Ok(mut b)) if is_loopback_http(&a) && is_loopback_http(&b) => {
                let _ = a.set_port(None);
                let _ = b.set_port(None);
                a == b
            }
            _ => false,
        }
    })
}

#[derive(sqlx::FromRow)]
struct ClientRow {
    client_id: String,
    client_name: String,
    client_uri: Option<String>,
    redirect_uris: String,
    metadata_doc: bool,
    fresh: bool,
}

impl From<ClientRow> for Client {
    fn from(r: ClientRow) -> Self {
        Client {
            client_id: r.client_id,
            name: r.client_name,
            client_uri: r.client_uri,
            redirect_uris: serde_json::from_str(&r.redirect_uris).unwrap_or_default(),
            metadata_doc: r.metadata_doc,
        }
    }
}

async fn stored_client(state: &AppState, client_id: &str) -> sqlx::Result<Option<ClientRow>> {
    sqlx::query_as(
        "SELECT client_id, client_name, client_uri, redirect_uris, metadata_doc,
                COALESCE(fetched_at > datetime('now', ?), 0) AS fresh
           FROM oauth_clients WHERE client_id = ?",
    )
    .bind(format!("-{METADATA_REFRESH_HOURS} hours"))
    .bind(client_id)
    .fetch_optional(&state.db)
    .await
}

/// Find an app by its client id: one that registered, or one whose id is the https address of
/// its metadata document (fetched, checked and cached).
pub async fn find_client(state: &AppState, client_id: &str) -> Result<Option<Client>, String> {
    let stored = stored_client(state, client_id)
        .await
        .map_err(|e| e.to_string())?;
    if !client_id.starts_with("https://") {
        return Ok(stored.map(Client::from));
    }
    if let Some(row) = stored.filter(|r| r.fresh) {
        return Ok(Some(row.into()));
    }
    let doc = state
        .importer
        .fetch_json(client_id)
        .await
        .map_err(|e| format!("Couldn't read the app's details from {client_id}: {e}"))?;
    let client = parse_metadata_doc(client_id, &doc)?;
    sqlx::query(
        "INSERT INTO oauth_clients (client_id, client_name, client_uri, redirect_uris, metadata_doc, fetched_at)
         VALUES (?1, ?2, ?3, ?4, 1, datetime('now'))
         ON CONFLICT (client_id) DO UPDATE SET client_name = ?2, client_uri = ?3, redirect_uris = ?4,
                fetched_at = datetime('now')",
    )
    .bind(&client.client_id)
    .bind(&client.name)
    .bind(&client.client_uri)
    .bind(serde_json::to_string(&client.redirect_uris).unwrap_or_default())
    .execute(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(Some(client))
}

/// Check a client ID metadata document.
fn parse_metadata_doc(client_id: &str, doc: &serde_json::Value) -> Result<Client, String> {
    if doc["client_id"].as_str() != Some(client_id) {
        return Err("The app's details document names a different client_id.".into());
    }
    let redirect_uris: Vec<String> = doc["redirect_uris"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if redirect_uris.is_empty()
        || redirect_uris.len() > 20
        || !redirect_uris.iter().all(|r| acceptable_redirect(r))
    {
        return Err("The app's details document has missing or unacceptable redirect_uris.".into());
    }
    match doc["token_endpoint_auth_method"].as_str() {
        None | Some("none") => {}
        Some(m) => return Err(format!("Only public apps are supported, not {m}.")),
    }
    let host = Url::parse(client_id)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    Ok(Client {
        client_id: client_id.to_string(),
        name: clean_name(doc["client_name"].as_str()).unwrap_or(host),
        client_uri: doc["client_uri"]
            .as_str()
            .filter(|u| u.starts_with("https://"))
            .map(str::to_string),
        redirect_uris,
        metadata_doc: true,
    })
}

fn clean_name(raw: Option<&str>) -> Option<String> {
    util::non_empty(raw).map(|n| crate::mcp::one_line(&n).chars().take(80).collect())
}

#[derive(Deserialize)]
struct RegisterRequest {
    #[serde(default)]
    redirect_uris: Vec<String>,
    client_name: Option<String>,
    client_uri: Option<String>,
    token_endpoint_auth_method: Option<String>,
    grant_types: Option<Vec<String>>,
}

async fn register(State(state): State<AppState>, body: axum::body::Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<RegisterRequest>(&body) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Send the client metadata as JSON.",
        );
    };
    if req.redirect_uris.is_empty()
        || req.redirect_uris.len() > 20
        || !req.redirect_uris.iter().all(|r| acceptable_redirect(r))
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uris must be https addresses, http://localhost ones, or an app's own scheme.",
        );
    }
    if let Some(m) = req
        .token_endpoint_auth_method
        .as_deref()
        .filter(|m| *m != "none")
    {
        // Confidential clients aren't supported; register it as public, as RFC 7591 allows.
        tracing::info!(method = m, "registering a client as public");
    }
    if let Some(g) = &req.grant_types {
        if g.iter()
            .any(|g| g != "authorization_code" && g != "refresh_token")
        {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                "Only the authorization_code and refresh_token grant types are supported.",
            );
        }
    }
    let recent: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM oauth_clients WHERE metadata_doc = 0 AND created_at > datetime('now', '-1 hour')",
    )
    .fetch_one(&state.db)
    .await
    {
        Ok(n) => n,
        Err(e) => return server_error(e),
    };
    if recent >= REGISTRATIONS_PER_HOUR {
        return oauth_error(
            StatusCode::TOO_MANY_REQUESTS,
            "temporarily_unavailable",
            "Too many apps registered recently. Try again later.",
        );
    }
    let name = clean_name(req.client_name.as_deref()).unwrap_or_else(|| "An app".into());
    let client_uri = req
        .client_uri
        .filter(|u| u.starts_with("https://") && u.len() < 500);
    let client_id =
        match oauth::register_client(&state.db, &name, client_uri.as_deref(), &req.redirect_uris)
            .await
        {
            Ok(id) => id,
            Err(e) => return server_error(e),
        };
    no_store(
        (
            StatusCode::CREATED,
            Json(json!({
                "client_id": client_id,
                "client_id_issued_at": time::OffsetDateTime::now_utc().unix_timestamp(),
                "client_name": name,
                "client_uri": client_uri,
                "redirect_uris": req.redirect_uris,
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
            })),
        )
            .into_response(),
    )
}

// ---------------------------------------------------------------- authorize

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct AuthorizeParams {
    #[serde(default)]
    pub response_type: String,
    #[serde(default)]
    pub client_id: String,
    pub redirect_uri: Option<String>,
    pub code_challenge: Option<String>,
    pub code_challenge_method: Option<String>,
    pub state: Option<String>,
    pub scope: Option<String>,
    pub resource: Option<String>,
}

/// A request that checked out, ready to show or approve.
struct Checked {
    client: Client,
    redirect_uri: String,
    code_challenge: String,
    scope: String,
}

enum Refusal {
    /// Can't be sent back to the app (unknown app or redirect URI): shown to the person.
    Page(String),
    /// Sent back to the app's redirect URI.
    Redirect(String),
}

fn redirect_with(uri: &str, pairs: &[(&str, &str)]) -> String {
    let mut u = Url::parse(uri).expect("checked redirect URI");
    {
        let mut q = u.query_pairs_mut();
        for (k, v) in pairs {
            q.append_pair(k, v);
        }
    }
    u.to_string()
}

/// The resource an app asked for, if any, must be our MCP endpoint (or the site itself).
fn resource_ok(base: &str, resource: Option<&str>) -> bool {
    match resource {
        None => true,
        Some(r) => {
            let r = r.trim_end_matches('/');
            r == resource_url(base) || r == base
        }
    }
}

async fn check(state: &AppState, base: &str, p: &AuthorizeParams) -> Result<Checked, Refusal> {
    let client = match find_client(state, &p.client_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return Err(Refusal::Page(
                "This app isn't registered here. Try connecting it again from the app.".into(),
            ))
        }
        Err(e) => return Err(Refusal::Page(e)),
    };
    let redirect_uri = match p.redirect_uri.as_deref() {
        Some(r) if redirect_matches(&client.redirect_uris, r) => r.to_string(),
        None if client.redirect_uris.len() == 1 => client.redirect_uris[0].clone(),
        _ => {
            return Err(Refusal::Page(
                "The app asked to send you back to an address it didn't register, so this was stopped.".into(),
            ))
        }
    };
    let back = |error: &str, description: &str| {
        let mut pairs = vec![
            ("error", error),
            ("error_description", description),
            ("iss", base),
        ];
        if let Some(s) = p.state.as_deref() {
            pairs.push(("state", s));
        }
        Refusal::Redirect(redirect_with(&redirect_uri, &pairs))
    };
    if p.response_type != "code" {
        return Err(back(
            "unsupported_response_type",
            "Only response_type=code is supported.",
        ));
    }
    let challenge = match (p.code_challenge.as_deref(), p.code_challenge_method.as_deref()) {
        (Some(c), Some("S256")) if (43..=128).contains(&c.len()) => c.to_string(),
        _ => {
            return Err(back(
                "invalid_request",
                "PKCE with code_challenge_method=S256 is required.",
            ))
        }
    };
    if !resource_ok(base, p.resource.as_deref()) {
        return Err(back(
            "invalid_target",
            "This server only issues tokens for its /mcp endpoint.",
        ));
    }
    Ok(Checked {
        client,
        redirect_uri,
        code_challenge: challenge,
        scope: normalize_scope(p.scope.as_deref()),
    })
}

#[derive(Template)]
#[template(path = "oauth_consent.html")]
pub struct ConsentPage {
    pub ctx: Ctx,
    pub app_name: String,
    /// Where the app is from: its metadata document's domain, or where it sends you back to.
    pub app_from: String,
    pub verified: bool,
    pub asks_write: bool,
    pub params: Vec<(&'static str, String)>,
    pub error: Option<String>,
}

fn params_list(p: &AuthorizeParams) -> Vec<(&'static str, String)> {
    let mut v = vec![
        ("response_type", p.response_type.clone()),
        ("client_id", p.client_id.clone()),
    ];
    for (k, val) in [
        ("redirect_uri", &p.redirect_uri),
        ("code_challenge", &p.code_challenge),
        ("code_challenge_method", &p.code_challenge_method),
        ("state", &p.state),
        ("scope", &p.scope),
        ("resource", &p.resource),
    ] {
        if let Some(val) = val {
            v.push((k, val.clone()));
        }
    }
    v
}

fn host_of(u: &str) -> String {
    Url::parse(u)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| u.split(':').next().unwrap_or(u).to_string())
}

/// The consent page can't be shown inside another site's frame (clickjacking).
fn no_framing(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert("x-frame-options", HeaderValue::from_static("DENY"));
    resp.headers_mut().insert(
        "content-security-policy",
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    no_store(resp)
}

fn refusal_page(ctx: Ctx, message: String) -> AppResult<Response> {
    Ok(no_framing(render(ConsentPage {
        ctx,
        app_name: String::new(),
        app_from: String::new(),
        verified: false,
        asks_write: false,
        params: vec![],
        error: Some(message),
    })?))
}

const ACTING_REFUSAL: &str = "You're acting as someone else. Apps can only be connected by the account's own person: stop acting first.";

pub async fn authorize_page(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    Query(p): Query<AuthorizeParams>,
) -> AppResult<Response> {
    // Signing in (or up) comes back here with the whole request.
    ctx.require_user()?;
    if ctx.is_acting() {
        return refusal_page(ctx, ACTING_REFUSAL.into());
    }
    let base = mcp::base_url(&state, &headers);
    let checked = match check(&state, &base, &p).await {
        Ok(c) => c,
        Err(Refusal::Page(m)) => return refusal_page(ctx, m),
        Err(Refusal::Redirect(to)) => return Ok(Redirect::to(&to).into_response()),
    };
    let app_from = if checked.client.metadata_doc {
        host_of(&checked.client.client_id)
    } else {
        host_of(&checked.redirect_uri)
    };
    Ok(no_framing(render(ConsentPage {
        ctx,
        app_name: checked.client.name,
        app_from,
        verified: checked.client.metadata_doc,
        asks_write: oauth::scope_can_write(&checked.scope),
        params: params_list(&p),
        error: None,
    })?))
}

#[derive(Deserialize)]
pub struct ConsentForm {
    #[serde(flatten)]
    params: AuthorizeParams,
    /// "allow" or "deny".
    decision: String,
    /// "write" or "read".
    access: Option<String>,
}

pub async fn authorize_decision(
    State(state): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    Form(f): Form<ConsentForm>,
) -> AppResult<Response> {
    let user = ctx.require_user()?.clone();
    if ctx.is_acting() {
        return refusal_page(ctx, ACTING_REFUSAL.into());
    }
    let base = mcp::base_url(&state, &headers);
    // Everything is checked again: the form came back from the browser.
    let checked = match check(&state, &base, &f.params).await {
        Ok(c) => c,
        Err(Refusal::Page(m)) => return refusal_page(ctx, m),
        Err(Refusal::Redirect(to)) => return Ok(Redirect::to(&to).into_response()),
    };
    let mut pairs: Vec<(&str, String)> = vec![("iss", base.clone())];
    if let Some(s) = &f.params.state {
        pairs.push(("state", s.clone()));
    }
    if f.decision != "allow" {
        pairs.push(("error", "access_denied".into()));
        pairs.push((
            "error_description",
            "The person didn't allow access.".into(),
        ));
    } else {
        let scope = if f.access.as_deref() == Some("read") {
            SCOPE_READ.to_string()
        } else {
            checked.scope.clone()
        };
        let code = util::random_token(32);
        let expires = time::OffsetDateTime::now_utc() + time::Duration::minutes(CODE_MINUTES);
        sqlx::query(
            "INSERT INTO oauth_codes (code_hash, client_id, user_id, redirect_uri, code_challenge, scope, expires_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(util::sha256_hex(&code))
        .bind(&checked.client.client_id)
        .bind(user.id)
        .bind(&checked.redirect_uri)
        .bind(&checked.code_challenge)
        .bind(&scope)
        .bind(
            expires
                .format(&time::format_description::well_known::Rfc3339)
                .map_err(anyhow::Error::from)?,
        )
        .execute(&state.db)
        .await?;
        pairs.push(("code", code));
    }
    let pairs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    Ok(Redirect::to(&redirect_with(&checked.redirect_uri, &pairs)).into_response())
}

// ---------------------------------------------------------------- token

#[derive(Deserialize)]
struct TokenRequest {
    grant_type: String,
    code: Option<String>,
    redirect_uri: Option<String>,
    client_id: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
    resource: Option<String>,
}

#[derive(sqlx::FromRow)]
struct CodeRow {
    client_id: String,
    user_id: i64,
    redirect_uri: String,
    code_challenge: String,
    scope: String,
    expires_at: String,
}

fn pkce_ok(verifier: &str, challenge: &str) -> bool {
    let valid = (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b));
    valid
        && base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()))
            == challenge
}

async fn token(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<TokenRequest>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Ok(Form(req)) = form else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Send a form-encoded token request with a grant_type.",
        );
    };
    let base = mcp::base_url(&state, &headers);
    if !resource_ok(&base, req.resource.as_deref()) {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "This server only issues tokens for its /mcp endpoint.",
        );
    }
    let Some(client_id) = req.client_id.as_deref() else {
        return oauth_error(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "client_id is required.",
        );
    };
    match req.grant_type.as_str() {
        "authorization_code" => {
            let (Some(code), Some(verifier)) = (req.code.as_deref(), req.code_verifier.as_deref())
            else {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "code and code_verifier are required.",
                );
            };
            // Deleting it as it's read makes each code usable once.
            let row: Option<CodeRow> = match sqlx::query_as(
                "DELETE FROM oauth_codes WHERE code_hash = ?
                 RETURNING client_id, user_id, redirect_uri, code_challenge, scope, expires_at",
            )
            .bind(util::sha256_hex(code))
            .fetch_optional(&state.db)
            .await
            {
                Ok(r) => r,
                Err(e) => return server_error(e),
            };
            let now = time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default();
            let valid = row.as_ref().is_some_and(|r| {
                r.client_id == client_id
                    && r.expires_at > now
                    && req.redirect_uri.as_deref().is_none_or(|u| u == r.redirect_uri)
                    && pkce_ok(verifier, &r.code_challenge)
            });
            let Some(row) = row.filter(|_| valid) else {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "The code is invalid, expired, already used, or doesn't match this request.",
                );
            };
            match oauth::issue(&state.db, &row.client_id, row.user_id, &row.scope).await {
                Ok(t) => no_store(Json(t).into_response()),
                Err(e) => server_error(e),
            }
        }
        "refresh_token" => {
            let Some(refresh) = req.refresh_token.as_deref() else {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "refresh_token is required.",
                );
            };
            match oauth::refresh(&state.db, client_id, refresh).await {
                Ok(Some(t)) => no_store(Json(t).into_response()),
                Ok(None) => oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "The refresh token is invalid, expired or was disconnected. Connect the app again.",
                ),
                Err(e) => server_error(e),
            }
        }
        _ => oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "Use authorization_code or refresh_token.",
        ),
    }
}

#[derive(Deserialize)]
struct RevokeRequest {
    token: String,
}

/// Disconnect the grant a token belongs to. Always "ok", as RFC 7009 asks.
async fn revoke(State(state): State<AppState>, Form(req): Form<RevokeRequest>) -> Response {
    let hash = util::sha256_hex(&req.token);
    if let Err(e) = sqlx::query("DELETE FROM oauth_grants WHERE access_hash = ?1 OR refresh_hash = ?1")
        .bind(hash)
        .execute(&state.db)
        .await
    {
        return server_error(e);
    }
    no_store(StatusCode::OK.into_response())
}

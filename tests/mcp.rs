//! The MCP server at /mcp, driven in-process the way an agent would.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use wishful_thinking::{app, oauth, AppState, Config};

struct Mcp {
    app: Router,
    token: String,
}

async fn post_mcp(app: &Router, token: Option<&str>, body: Value, version: &str) -> (StatusCode, Value, Option<String>) {
    let mut req = Request::post("/mcp")
        .header(header::HOST, "wishful.test")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", version);
    if let Some(m) = body["method"].as_str() {
        req = req.header("mcp-method", m);
    }
    if let Some(n) = body["params"]["name"].as_str().or(body["params"]["uri"].as_str()) {
        req = req.header("mcp-name", n);
    }
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let challenge = resp
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value, challenge)
}

fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"}
    })
}

impl Mcp {
    async fn rpc(&self, method: &str, mut params: Value) -> Value {
        params["_meta"] = meta();
        let (status, body, _) = post_mcp(
            &self.app,
            Some(&self.token),
            json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
            "2026-07-28",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// Call a tool; returns its result (with `isError`, `content` and `structuredContent`).
    async fn call(&self, name: &str, args: Value) -> Value {
        let body = self
            .rpc("tools/call", json!({"name": name, "arguments": args}))
            .await;
        assert!(body["error"].is_null(), "{name} failed: {body}");
        body["result"].clone()
    }

    /// Call a tool that should work; returns its structured content.
    async fn ok(&self, name: &str, args: Value) -> Value {
        let r = self.call(name, args.clone()).await;
        assert_eq!(r["isError"], false, "{name}({args}) failed: {r}");
        r["structuredContent"].clone()
    }

    /// Call a tool that should fail; returns its message.
    async fn err(&self, name: &str, args: Value) -> String {
        let r = self.call(name, args).await;
        assert_eq!(r["isError"], true, "{name} should have failed: {r}");
        r["content"][0]["text"].as_str().unwrap().to_string()
    }

    async fn tool_names(&self) -> Vec<String> {
        self.rpc("tools/list", json!({})).await["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }
}

async fn user(state: &AppState, name: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash) VALUES (?, ?, 'x') RETURNING id",
    )
    .bind(format!("{}@example.com", name.to_lowercase()))
    .bind(name)
    .fetch_one(&state.db)
    .await
    .unwrap()
}

async fn connect(state: &AppState, app: &Router, user_id: i64, scope: &str) -> Mcp {
    let client = oauth::register_client(&state.db, "Test agent", None, &["http://localhost/cb".into()])
        .await
        .unwrap();
    let tokens = oauth::issue(&state.db, &client, user_id, scope).await.unwrap();
    Mcp {
        app: app.clone(),
        token: tokens.access_token,
    }
}

async fn setup() -> (AppState, Router) {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    (state, app)
}

/// "YYYY-MM" for the month this many months from now.
fn month_from_now(months: u8) -> String {
    let mut d = time::OffsetDateTime::now_utc().date();
    for _ in 0..months {
        d = d.replace_day(1).unwrap() + time::Duration::days(32);
    }
    format!("{:04}-{:02}", d.year(), u8::from(d.month()))
}

#[tokio::test]
async fn needs_a_token_and_says_where_to_get_one() {
    let (_, app) = setup().await;
    let (status, _, challenge) = post_mcp(
        &app,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {"_meta": meta()}}),
        "2026-07-28",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let challenge = challenge.unwrap();
    assert!(challenge.contains(
        "resource_metadata=\"http://wishful.test/.well-known/oauth-protected-resource/mcp\""
    ));
    let (status, _, challenge) = post_mcp(&app, Some("wta_nope"), json!({}), "2026-07-28").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(challenge.unwrap().contains("invalid_token"));
}

#[tokio::test]
async fn older_clients_that_initialize_still_work() {
    let (state, app) = setup().await;
    let me = user(&state, "Ana").await;
    let c = connect(&state, &app, me, oauth::ALL_SCOPES).await;
    let (status, init, _) = post_mcp(
        &app,
        Some(&c.token),
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "old", "version": "1"}}}),
        "2025-06-18",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(init["result"]["serverInfo"]["name"], "wishful-thinking");
    assert!(init["result"]["instructions"].as_str().unwrap().contains("get_overview"));
    let (_, call, _) = post_mcp(
        &app,
        Some(&c.token),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
               "params": {"name": "get_overview", "arguments": {}}}),
        "2025-06-18",
    )
    .await;
    assert_eq!(call["result"]["structuredContent"]["you"], "Ana");
}

#[tokio::test]
async fn tools_say_what_they_do_and_read_only_tokens_only_read() {
    let (state, app) = setup().await;
    let me = user(&state, "Ana").await;
    let writer = connect(&state, &app, me, oauth::ALL_SCOPES).await;
    let tools = writer.rpc("tools/list", json!({})).await["result"]["tools"].clone();
    let tools = tools.as_array().unwrap();
    assert!(tools.len() >= 20);
    for t in tools {
        let a = &t["annotations"];
        // Every hint is stated, so clients don't fall back to "destructive, open world".
        for hint in ["readOnlyHint", "destructiveHint", "idempotentHint", "openWorldHint"] {
            assert!(a[hint].is_boolean(), "{} has no {hint}", t["name"]);
        }
        assert!(t["outputSchema"].is_object(), "{} has no output schema", t["name"]);
        assert!(t["title"].is_string());
    }
    let find = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap().clone();
    assert_eq!(find("view_list")["annotations"]["readOnlyHint"], true);
    assert_eq!(find("delete_list")["annotations"]["destructiveHint"], true);
    assert_eq!(find("move_wish")["annotations"]["destructiveHint"], true);
    assert_eq!(find("add_wish")["annotations"]["openWorldHint"], true);
    assert_eq!(find("reserve_wish")["annotations"]["idempotentHint"], true);
    assert_eq!(
        find("view_list")["_meta"]["ui"]["resourceUri"],
        "ui://wishful-thinking/wishes-v1.html"
    );

    let reader = connect(&state, &app, me, oauth::SCOPE_READ).await;
    let names = reader.tool_names().await;
    assert!(names.contains(&"view_list".to_string()));
    assert!(!names.contains(&"add_wish".to_string()));
    let msg = reader.err("create_list", json!({"title": "Sneaky"})).await;
    assert!(msg.contains("read-only"), "{msg}");
}

#[tokio::test]
async fn the_app_view_is_served_as_an_mcp_app() {
    let (state, app) = setup().await;
    let me = user(&state, "Ana").await;
    let c = connect(&state, &app, me, oauth::ALL_SCOPES).await;
    let list = c.rpc("resources/list", json!({})).await;
    assert_eq!(
        list["result"]["resources"][0]["mimeType"],
        "text/html;profile=mcp-app"
    );
    let read = c
        .rpc("resources/read", json!({"uri": "ui://wishful-thinking/wishes-v1.html"}))
        .await;
    let contents = &read["result"]["contents"][0];
    assert_eq!(contents["mimeType"], "text/html;profile=mcp-app");
}

/// Maya's list is a surprise for her. Grandma reserves from it. Nothing Maya's agent can call
/// may tell her what's reserved until the reveal month comes.
#[tokio::test]
async fn agents_keep_gifts_a_surprise() {
    let (state, app) = setup().await;
    let maya_id = user(&state, "Maya").await;
    let grandma_id = user(&state, "Grandma").await;
    let maya = connect(&state, &app, maya_id, oauth::ALL_SCOPES).await;
    let grandma = connect(&state, &app, grandma_id, oauth::ALL_SCOPES).await;

    let fam = maya.ok("create_family", json!({"name": "The Smiths"})).await["family_id"].clone();
    let invite = maya.ok("create_family_invite", json!({"family_id": fam})).await["url"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(invite.starts_with("http://wishful.test/join/"));
    grandma.ok("join_family", json!({"invite": invite})).await;

    let list = maya
        .ok("create_list", json!({"title": "Birthday", "event_date": "2030-05-10", "share_with_family_ids": [fam]}))
        .await["list_id"]
        .clone();
    let kite = maya
        .ok("add_wish", json!({"list_id": list, "title": "Kite", "price": 24.5, "priority": "most_wanted", "quantity": 2}))
        .await["wish_id"]
        .clone();
    let book = maya
        .ok("add_wish", json!({"list_id": list, "title": "Book", "price": "12.00"}))
        .await["wish_id"]
        .clone();

    // Grandma sees the list, and must pick a reveal month to reserve.
    let view = grandma.ok("view_list", json!({"list_id": list})).await;
    assert_eq!(view["your_role"], "family");
    assert_eq!(view["reservations"], "visible");
    assert_eq!(view["reserving"]["reveal_month_required"], true);
    assert_eq!(view["reserving"]["suggested_reveal_month"], "2030-06");
    let msg = grandma.err("reserve_wish", json!({"wish_id": kite})).await;
    assert!(msg.contains("month"), "{msg}");
    let msg = grandma
        .err("reserve_wish", json!({"wish_id": kite, "reveal_month": month_from_now(0)}))
        .await;
    assert!(msg.contains("or later"), "{msg}");
    let reveal = month_from_now(3);
    let r = grandma
        .ok("reserve_wish", json!({"wish_id": kite, "quantity": 1, "reveal_month": reveal}))
        .await;
    let claim = r["reservation_id"].clone();
    // Reserving again sets the total instead of adding: safe to retry.
    let again = grandma
        .ok("reserve_wish", json!({"wish_id": kite, "quantity": 1, "reveal_month": reveal}))
        .await;
    assert_eq!(again["reservation_id"], claim);
    let view = grandma.ok("view_list", json!({"list_id": list})).await;
    let kite_view = view["wishes"].as_array().unwrap().iter().find(|w| w["wish_id"] == kite).unwrap().clone();
    assert_eq!(kite_view["reservations"]["reserved"], 1);
    assert_eq!(kite_view["reservations"]["still_wanted"], 1);
    assert_eq!(kite_view["reservations"]["your_reservation_id"], claim);

    // Everything Maya's agent sees.
    let mut seen = vec![
        maya.call("view_list", json!({"list_id": list, "include_received": true})).await,
        maya.call("get_overview", json!({})).await,
        maya.call("get_shopping_list", json!({})).await,
        maya.call("search_gift_history", json!({})).await,
        maya.call("update_wish", json!({"wish_id": kite, "notes": "Red please"})).await,
        maya.call("reserve_wish", json!({"wish_id": kite, "reveal_month": reveal})).await,
        maya.call("reserve_wish", json!({"wish_id": book, "reveal_month": reveal})).await,
        maya.call("update_reservation", json!({"reservation_id": claim, "bought": true})).await,
        maya.call("cancel_reservation", json!({"reservation_id": claim})).await,
    ];
    let view = maya.ok("view_list", json!({"list_id": list})).await;
    assert_eq!(view["reservations"], "hidden_from_you");
    assert_eq!(view["reserving"]["you_can_reserve"], false);
    for w in view["wishes"].as_array().unwrap() {
        assert!(w.get("reservations").is_none(), "{w}");
        assert_eq!(w["status"], "open");
    }
    // Received, the kite still doesn't say who gave it.
    seen.push(maya.call("update_wish", json!({"wish_id": kite, "received": true})).await);
    seen.push(maya.call("view_list", json!({"list_id": list, "include_received": true})).await);
    seen.push(maya.call("move_wish", json!({"wish_id": book, "to_list_id": list})).await);
    // Changes to reserved wishes say nothing either: copying, moving away, removing, deleting.
    let other = maya
        .ok("create_list", json!({"title": "Spare", "share_with_family_ids": [fam]}))
        .await["list_id"]
        .clone();
    let mut reserved = vec![];
    for (list_id, title) in [(&list, "Ball"), (&list, "Yo-yo"), (&other, "Top")] {
        let id = maya.ok("add_wish", json!({"list_id": list_id, "title": title})).await["wish_id"].clone();
        grandma
            .ok("reserve_wish", json!({"wish_id": id, "reveal_month": reveal}))
            .await;
        reserved.push(id);
    }
    seen.push(maya.call("view_list", json!({"list_id": other})).await);
    seen.push(maya.call("copy_wish", json!({"wish_id": reserved[0], "to_list_id": other})).await);
    seen.push(maya.call("move_wish", json!({"wish_id": reserved[0], "to_list_id": other})).await);
    seen.push(maya.call("remove_wish", json!({"wish_id": reserved[1]})).await);
    seen.push(maya.call("delete_list", json!({"list_id": other})).await);
    // A co-manager who chose not to see reservations (say, the child on their own list) is
    // kept in the dark the same way, even though they're also in the family.
    let leo_id = user(&state, "Leo").await;
    let leo = connect(&state, &app, leo_id, oauth::ALL_SCOPES).await;
    leo.ok("join_family", json!({"invite": invite})).await;
    sqlx::query("INSERT INTO wishlist_managers (wishlist_id, user_id, sees_claims) VALUES (?, ?, 0)")
        .bind(list.as_i64().unwrap())
        .bind(leo_id)
        .execute(&state.db)
        .await
        .unwrap();
    let leo_view = leo.call("view_list", json!({"list_id": list})).await;
    assert_eq!(leo_view["structuredContent"]["reservations"], "hidden_from_you");
    assert_eq!(leo_view["structuredContent"]["your_role"], "co-manager");
    seen.push(leo_view);
    seen.push(leo.call("reserve_wish", json!({"wish_id": kite, "reveal_month": reveal})).await);
    for result in &seen {
        let text = result.to_string();
        assert!(!text.contains("Grandma"), "leaked the giver: {text}");
        assert!(!text.contains("\"reserved\""), "leaked a count: {text}");
        assert!(!text.contains("already reserved"), "leaked a reservation: {text}");
    }
    // Her own reservation stayed put.
    let shopping = grandma.ok("get_shopping_list", json!({})).await;
    assert_eq!(shopping["to_buy"][0]["reservation_id"], claim);
    assert_eq!(shopping["to_buy"][0]["reveal_month"], reveal);

    // Once the reveal month comes, Maya may know.
    sqlx::query("UPDATE claims SET reveal_on = date('now', 'start of month') WHERE id = ?")
        .bind(claim.as_i64().unwrap())
        .execute(&state.db)
        .await
        .unwrap();
    let view = maya.ok("view_list", json!({"list_id": list, "include_received": true})).await;
    let kite_view = view["wishes"].as_array().unwrap().iter().find(|w| w["wish_id"] == kite).unwrap().clone();
    assert_eq!(kite_view["revealed_gifts"][0]["name"], "Grandma");
}

#[tokio::test]
async fn gift_givers_shop_and_remember() {
    let (state, app) = setup().await;
    let dad_id = user(&state, "Dad").await;
    let ana_id = user(&state, "Ana").await;
    let dad = connect(&state, &app, dad_id, oauth::ALL_SCOPES).await;
    let ana = connect(&state, &app, ana_id, oauth::ALL_SCOPES).await;
    let fam = dad.ok("create_family", json!({"name": "Home"})).await["family_id"].clone();
    let url = dad.ok("create_family_invite", json!({"family_id": fam, "max_uses": 1})).await["url"].clone();
    ana.ok("join_family", json!({"invite": url})).await;
    // A list Dad runs for his son, where he sees reservations.
    let list = dad
        .ok("create_list", json!({"title": "Leo's list", "recipient_name": "Leo", "share_with_family_ids": [fam], "show_reservations_to_owner": true}))
        .await["list_id"]
        .clone();
    let train = dad.ok("add_wish", json!({"list_id": list, "title": "Train set", "price": 40})).await["wish_id"].clone();
    let view = ana.ok("view_list", json!({"list_id": list})).await;
    assert_eq!(view["reserving"]["reveal_month_required"], false);
    let claim = ana.ok("reserve_wish", json!({"wish_id": train})).await["reservation_id"].clone();
    // Dad sees it, with who.
    let view = dad.ok("view_list", json!({"list_id": list})).await;
    assert_eq!(view["wishes"][0]["status"], "fully_reserved");
    assert_eq!(view["wishes"][0]["reservations"]["by_others"][0]["name"], "Ana");
    // Ana's shopping list and history.
    let shopping = ana.ok("get_shopping_list", json!({})).await;
    assert_eq!(shopping["still_to_spend"], "$40.00");
    assert_eq!(shopping["to_buy"][0]["recipient"], "Leo");
    ana.ok("update_reservation", json!({"reservation_id": claim, "bought": true})).await;
    let history = ana.ok("search_gift_history", json!({"query": "leo"})).await;
    assert_eq!(history["matches"], 1);
    assert_eq!(history["gifts"][0]["title"], "Train set");
    // Only Ana can change her reservation; only Dad his list.
    let msg = dad.err("cancel_reservation", json!({"reservation_id": claim})).await;
    assert!(msg.contains("no reservation of yours"), "{msg}");
    let msg = ana.err("update_wish", json!({"wish_id": train, "title": "Mine now"})).await;
    assert!(msg.contains("owner and co-managers"), "{msg}");
    // Ana saves the product to her own list.
    let mine = ana.ok("create_list", json!({"title": "Ana's ideas"})).await["list_id"].clone();
    let copied = ana.ok("copy_wish", json!({"wish_id": train, "to_list_id": mine})).await;
    assert!(copied["wish_id"].is_number());
    let again = ana.ok("copy_wish", json!({"wish_id": train, "to_list_id": mine})).await;
    assert!(again["message"].as_str().unwrap().contains("already"));
    // Ids that aren't hers to see read as not found.
    let msg = ana.err("view_list", json!({"list_id": 9999})).await;
    assert!(msg.contains("no list with that id"), "{msg}");
}

#[tokio::test]
async fn lists_are_shared_unshared_and_archived() {
    let (state, app) = setup().await;
    let me = user(&state, "Ana").await;
    let c = connect(&state, &app, me, oauth::ALL_SCOPES).await;
    let fam = c.ok("create_family", json!({"name": "Home"})).await["family_id"].clone();
    let list = c.ok("create_list", json!({"title": "Wishes"})).await["list_id"].clone();
    let shared = c.ok("share_list", json!({"list_id": list, "add_family_ids": [fam], "public_link": true})).await;
    let link = shared["url"].as_str().unwrap().to_string();
    assert!(link.starts_with("http://wishful.test/p/"));
    // Sharing again keeps the same link.
    let again = c.ok("share_list", json!({"list_id": list, "public_link": true})).await;
    assert_eq!(again["url"], link.as_str());
    let view = c.ok("view_list", json!({"list_id": list})).await;
    assert_eq!(view["shared_with_families"][0], "Home");
    assert_eq!(view["public_link"], link.as_str());
    let new = c.ok("unshare_list", json!({"list_id": list, "remove_family_ids": [fam], "public_link": "new"})).await;
    assert_ne!(new["url"], link.as_str());
    c.ok("update_list", json!({"list_id": list, "title": "Old wishes", "archived": true})).await;
    let overview = c.ok("get_overview", json!({})).await;
    assert_eq!(overview["your_lists"][0]["title"], "Old wishes");
    assert_eq!(overview["your_lists"][0]["archived"], true);
    c.ok("delete_list", json!({"list_id": list})).await;
    c.err("view_list", json!({"list_id": list})).await;
}

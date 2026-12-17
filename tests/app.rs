//! End-to-end tests that drive the HTTP app in-process against an in-memory database.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use tower::ServiceExt;
use wishful_thinking::{app, auth, AppState, Config};

struct Client {
    app: Router,
    cookies: Vec<(String, String)>,
}

struct Resp {
    status: StatusCode,
    location: Option<String>,
    body: String,
}

impl Client {
    fn new(app: &Router) -> Self {
        Client {
            app: app.clone(),
            cookies: vec![],
        }
    }

    fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    async fn send(&mut self, req: Request<Body>) -> Resp {
        let resp = self.app.clone().oneshot(req).await.unwrap();
        for sc in resp.headers().get_all(header::SET_COOKIE) {
            let sc = sc.to_str().unwrap();
            let pair = sc.split(';').next().unwrap();
            let (k, v) = pair.split_once('=').unwrap();
            self.cookies.retain(|(ck, _)| ck != k);
            if !v.is_empty() && !sc.contains("Max-Age=0") {
                self.cookies.push((k.to_string(), v.to_string()));
            }
        }
        let status = resp.status();
        let location = resp
            .headers()
            .get(header::LOCATION)
            .map(|l| l.to_str().unwrap().to_string());
        let body = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        Resp {
            status,
            location,
            body,
        }
    }

    async fn get(&mut self, path: &str) -> Resp {
        let req = Request::get(path)
            .header(header::COOKIE, self.cookie_header())
            .body(Body::empty())
            .unwrap();
        self.send(req).await
    }

    async fn post(&mut self, path: &str, form: &[(&str, &str)]) -> Resp {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let req = Request::post(path)
            .header(header::COOKIE, self.cookie_header())
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        self.send(req).await
    }

    async fn post_json(&mut self, path: &str, json: &serde_json::Value) -> Resp {
        let req = Request::post(path)
            .header(header::COOKIE, self.cookie_header())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json.to_string()))
            .unwrap();
        self.send(req).await
    }

    async fn signup(&mut self, name: &str, email: &str) {
        let r = self
            .post(
                "/signup",
                &[
                    ("display_name", name),
                    ("email", email),
                    ("password", "correct horse"),
                ],
            )
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "signup failed: {}", r.body);
    }
}

async fn test_app() -> Router {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    app(state)
}

/// "YYYY-MM" for the month this many months from now.
fn month_from_now(months: u8) -> String {
    let mut d = time::OffsetDateTime::now_utc().date();
    for _ in 0..months {
        d = d.replace_day(1).unwrap() + time::Duration::days(32);
    }
    format!("{:04}-{:02}", d.year(), u8::from(d.month()))
}

/// Givers can't pick a reveal month sooner than two months out, so make a reservation's month
/// arrive by moving it to the start of this one, straight in the database.
async fn reveal_now(state: &AppState, claim_id: i64) {
    sqlx::query("UPDATE claims SET reveal_on = date('now', 'start of month') WHERE id = ?")
        .bind(claim_id)
        .execute(&state.db)
        .await
        .unwrap();
}

/// The id of the reservation on an item (the test only makes one per item).
async fn claim_on(state: &AppState, item_id: i64) -> i64 {
    sqlx::query_scalar("SELECT id FROM claims WHERE item_id = ?")
        .bind(item_id)
        .fetch_one(&state.db)
        .await
        .unwrap()
}

fn id_from_location(loc: &str, prefix: &str) -> i64 {
    loc.trim_start_matches(prefix)
        .split(['/', '#', '?'])
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

/// Pull the invite token out of a family page.
/// "YYYY" for a year this many years from now.
fn year_from_now(years: i32) -> i32 {
    time::OffsetDateTime::now_utc().date().year() + years
}

fn invite_token(body: &str) -> String {
    let start = body.find("/join/").expect("invite link on page") + "/join/".len();
    body[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

#[tokio::test]
async fn signup_login_logout() {
    let app = test_app().await;
    let mut c = Client::new(&app);
    assert!(c
        .get("/")
        .await
        .body
        .contains("Wish lists for the whole family"));
    c.signup("Sarah Lee", "sarah@example.com").await;
    let home = c.get("/").await;
    assert!(home.body.contains("Hi Sarah Lee"));
    // Flash message shown once.
    assert!(home.body.contains("Welcome to Wishful Thinking"));
    assert!(!c
        .get("/")
        .await
        .body
        .contains("Welcome to Wishful Thinking"));

    c.post("/logout", &[]).await;
    assert!(c.get("/").await.body.contains("Start a wish list"));
    let bad = c
        .post(
            "/login",
            &[
                ("email", "sarah@example.com"),
                ("password", "wrong password"),
            ],
        )
        .await;
    assert!(bad.body.contains("don&#x27;t match") || bad.body.contains("don't match"));
    let ok = c
        .post(
            "/login",
            &[
                ("email", "SARAH@example.com"),
                ("password", "correct horse"),
                ("next", "/families"),
            ],
        )
        .await;
    assert_eq!(ok.location.as_deref(), Some("/families"));

    // Duplicate email rejected.
    let mut other = Client::new(&app);
    let dup = other
        .post(
            "/signup",
            &[
                ("display_name", "X"),
                ("email", "sarah@example.com"),
                ("password", "12345678"),
            ],
        )
        .await;
    assert_eq!(dup.status, StatusCode::OK);
    assert!(dup.body.contains("already exists"));
}

#[tokio::test]
async fn reset_password_replaces_password_and_ends_sessions() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let db = state.db.clone();
    let app = app(state);
    let mut c = Client::new(&app);
    c.signup("Sarah Lee", "sarah@example.com").await;
    assert!(c.get("/").await.body.contains("Hi Sarah Lee"));

    assert!(auth::reset_password(&db, "nobody@example.com")
        .await
        .unwrap()
        .is_none());
    let password = auth::reset_password(&db, " Sarah@Example.com ")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(password.len(), 12);

    // Signed out, and only the new password works.
    assert!(c.get("/").await.body.contains("Start a wish list"));
    let old = c
        .post(
            "/login",
            &[
                ("email", "sarah@example.com"),
                ("password", "correct horse"),
            ],
        )
        .await;
    assert_eq!(old.status, StatusCode::OK);
    let new = c
        .post(
            "/login",
            &[("email", "sarah@example.com"), ("password", &password)],
        )
        .await;
    assert_eq!(new.status, StatusCode::SEE_OTHER);
    assert!(c.get("/").await.body.contains("Hi Sarah Lee"));
}

#[tokio::test]
async fn protected_pages_redirect_to_login() {
    let app = test_app().await;
    let mut c = Client::new(&app);
    let r = c.get("/lists/new").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location.as_deref(), Some("/login?next=%2Flists%2Fnew"));
}

#[tokio::test]
async fn family_sharing_and_secret_reservations() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());

    // Mom creates a family and a list for her kid.
    let mut mom = Client::new(&app);
    mom.signup("Mom", "mom@example.com").await;
    let r = mom.post("/families", &[("name", "The Lees")]).await;
    let family_id = id_from_location(r.location.as_deref().unwrap(), "/families/");
    mom.post(
        &format!("/families/{family_id}/invites"),
        &[("expires_days", "30"), ("max_uses", "0")],
    )
    .await;
    let token = invite_token(&mom.get(&format!("/families/{family_id}")).await.body);

    let next_year = year_from_now(1);
    let event_date = format!("{next_year}-05-01");
    let june = format!("{next_year}-06");
    let r = mom
        .post(
            "/lists",
            &[
                ("title", "Maya's Birthday"),
                ("recipient_name", "Maya"),
                ("event_date", &event_date),
                ("families", &family_id.to_string()),
            ],
        )
        .await;
    let list_id = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    let r = mom
        .post(
            &format!("/lists/{list_id}/items"),
            &[
                ("title", "Robot kit"),
                ("price", "49.99"),
                ("currency", "USD"),
                ("priority", "1"),
                ("quantity", "1"),
                ("url", "https://shop.example.com/robot"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    mom.post(
        &format!("/lists/{list_id}/items"),
        &[("title", "Socks"), ("quantity", "3")],
    )
    .await;
    let page = mom.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.contains("Robot kit") && page.contains("$49.99") && page.contains("Most wanted"));

    // A stranger can't see the list.
    let mut stranger = Client::new(&app);
    stranger.signup("Stranger", "stranger@example.com").await;
    assert_eq!(
        stranger.get(&format!("/lists/{list_id}")).await.status,
        StatusCode::NOT_FOUND
    );

    // Grandma follows the invite link, signs up from it, and lands in the family.
    let mut grandma = Client::new(&app);
    let join = grandma.get(&format!("/join/{token}")).await;
    assert!(join.body.contains("Join The Lees"));
    let r = grandma
        .post(
            "/signup",
            &[
                ("display_name", "Grandma"),
                ("email", "grandma@example.com"),
                ("password", "cookies123"),
                ("next", &format!("/join/{token}")),
            ],
        )
        .await;
    assert_eq!(
        r.location.as_deref(),
        Some(format!("/join/{token}").as_str())
    );
    let r = grandma.post(&format!("/join/{token}"), &[]).await;
    assert_eq!(
        r.location.as_deref(),
        Some(format!("/families/{family_id}").as_str())
    );

    // Grandma sees the list on her home page and reserves the robot kit.
    assert!(
        grandma.get("/").await.body.contains("Maya&#x27;s Birthday")
            || grandma.get("/").await.body.contains("Maya's Birthday")
    );
    let page = grandma.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.contains("I&#x27;ll get this") || page.contains("I'll get this"));
    let robot_id: i64 = {
        let idx = page.find("/items/").unwrap() + "/items/".len();
        page[idx..].split('/').next().unwrap().parse().unwrap()
    };
    // The picker suggests the month after the occasion (the list's date is May 1).
    let june_option = format!(r#"<option value="{june}" selected>June {next_year}</option>"#);
    assert!(page.contains(&june_option));
    // Reserving without saying when Mom may find out is refused.
    let r = grandma.post(&format!("/items/{robot_id}/claim"), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(grandma
        .get(&format!("/lists/{list_id}"))
        .await
        .body
        .contains("Please pick the month"));
    let r = grandma
        .post(
            &format!("/items/{robot_id}/claim"),
            &[("reveal_month", &june)],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let shopping = grandma.get("/reservations").await.body;
    assert!(shopping.contains("Robot kit"));
    assert!(shopping.contains(&june_option));

    // Mom does not see the reservation (surprise preserved)...
    let page = mom.get(&format!("/lists/{list_id}")).await.body;
    assert!(!page.contains("Grandma"));
    assert!(page.contains("hidden from you"));
    // ...until she opts in, as a parent managing a child's list would.
    mom.post(
        &format!("/lists/{list_id}/edit"),
        &[
            ("title", "Maya's Birthday"),
            ("recipient_name", "Maya"),
            ("show_claims_to_owner", "1"),
        ],
    )
    .await;
    assert!(mom
        .get(&format!("/lists/{list_id}"))
        .await
        .body
        .contains("Reserved by Grandma"));

    // Once she turns it back off, nothing is revealed before June.
    mom.post(
        &format!("/lists/{list_id}/edit"),
        &[("title", "Maya's Birthday"), ("recipient_name", "Maya")],
    )
    .await;
    assert!(!mom
        .get(&format!("/lists/{list_id}"))
        .await
        .body
        .contains("Grandma"));
    // Grandma can change the month from her shopping list, but not to one under two months away.
    let claim_id: i64 = {
        let idx = shopping.find("/claims/").unwrap() + "/claims/".len();
        shopping[idx..].split('/').next().unwrap().parse().unwrap()
    };
    let this_month = month_from_now(0);
    for too_soon in [month_from_now(0), month_from_now(1)] {
        let r = grandma
            .post(
                &format!("/claims/{claim_id}/reveal"),
                &[("reveal_month", &too_soon), ("back", "/reservations")],
            )
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER);
        let shopping = grandma.get("/reservations").await.body;
        assert!(shopping.contains("pick a month from the list"));
        assert!(shopping.contains(&june_option));
        assert!(!shopping.contains(&format!(r#"value="{too_soon}""#)));
    }
    let r = grandma
        .post(
            &format!("/claims/{claim_id}/reveal"),
            &[
                ("reveal_month", &month_from_now(2)),
                ("back", "/reservations"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(grandma
        .get("/reservations")
        .await
        .body
        .contains(&format!(r#"value="{}" selected"#, month_from_now(2))));
    // Once the month arrives, Mom sees who gave it.
    reveal_now(&state, claim_id).await;
    assert!(grandma
        .get("/reservations")
        .await
        .body
        .contains("Maya can see this now"));
    let page = mom.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.contains("From Grandma"));
    // Nobody else can change Grandma's reservation.
    assert_eq!(
        mom.post(
            &format!("/claims/{claim_id}/reveal"),
            &[("reveal_month", &this_month)]
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    mom.post(
        &format!("/lists/{list_id}/edit"),
        &[
            ("title", "Maya's Birthday"),
            ("recipient_name", "Maya"),
            ("show_claims_to_owner", "1"),
        ],
    )
    .await;

    // A second claim on a single-quantity item is refused.
    let r = mom.post(&format!("/items/{robot_id}/claim"), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let page = mom.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.contains("already reserved"));

    // Grandma can't edit Mom's items.
    assert_eq!(
        grandma.get(&format!("/items/{robot_id}/edit")).await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn public_link_guest_reservation() {
    let app = test_app().await;
    let mut owner = Client::new(&app);
    owner.signup("Alex", "alex@example.com").await;
    let r = owner.post("/lists", &[("title", "Wedding registry")]).await;
    let list_id = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    owner
        .post(
            &format!("/lists/{list_id}/items"),
            &[("title", "Teapot"), ("price", "35"), ("quantity", "2")],
        )
        .await;

    // No public link yet: the list is private.
    let share = owner.get(&format!("/lists/{list_id}/share")).await.body;
    assert!(share.contains("Create public link"));
    owner
        .post(&format!("/lists/{list_id}/public"), &[("action", "enable")])
        .await;
    let share = owner.get(&format!("/lists/{list_id}/share")).await.body;
    let start = share.find("/p/").unwrap() + 3;
    let token: String = share[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    assert!(
        token.len() >= 24,
        "public token should be long and unguessable"
    );

    // An anonymous guest views and reserves one of two teapots.
    let mut guest = Client::new(&app);
    let page = guest.get(&format!("/p/{token}")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Teapot") && page.body.contains("Your name"));
    let item_id: i64 = {
        let idx = page.body.find("/items/").unwrap() + "/items/".len();
        page.body[idx..].split('/').next().unwrap().parse().unwrap()
    };
    let r = guest
        .post(
            &format!("/p/{token}/items/{item_id}/claim"),
            &[
                ("guest_name", "Jamie"),
                ("quantity", "1"),
                ("reveal_month", &month_from_now(12)),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let page = guest.get(&format!("/p/{token}")).await.body;
    assert!(page.contains("You&#x27;re getting this") || page.contains("You're getting this"));
    // Guests don't see other people's names, only that something is reserved.
    let mut guest2 = Client::new(&app);
    let page2 = guest2.get(&format!("/p/{token}")).await.body;
    assert!(page2.contains("Reserved (1 of 2)"));
    assert!(!page2.contains("Jamie"));

    // Owner turns the link off; it stops working.
    owner
        .post(
            &format!("/lists/{list_id}/public"),
            &[("action", "disable")],
        )
        .await;
    assert_eq!(
        guest.get(&format!("/p/{token}")).await.status,
        StatusCode::NOT_FOUND
    );
    // A made-up token never works.
    assert_eq!(
        guest.get("/p/not-a-real-token").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn invites_can_be_revoked_and_limited() {
    let app = test_app().await;
    let mut a = Client::new(&app);
    a.signup("A", "a@example.com").await;
    let r = a.post("/families", &[("name", "Fam")]).await;
    let fid = id_from_location(r.location.as_deref().unwrap(), "/families/");
    a.post(
        &format!("/families/{fid}/invites"),
        &[("expires_days", "7"), ("max_uses", "1")],
    )
    .await;
    let token = invite_token(&a.get(&format!("/families/{fid}")).await.body);

    let mut b = Client::new(&app);
    b.signup("B", "b@example.com").await;
    b.post(&format!("/join/{token}"), &[]).await;
    assert_eq!(
        b.get(&format!("/families/{fid}")).await.status,
        StatusCode::OK
    );

    // Single-use link is now spent.
    let mut c = Client::new(&app);
    c.signup("C", "c@example.com").await;
    assert_eq!(
        c.get(&format!("/join/{token}")).await.status,
        StatusCode::BAD_REQUEST
    );

    // Owner can remove a member.
    let bid = 2;
    a.post(&format!("/families/{fid}/members/{bid}/remove"), &[])
        .await;
    assert_eq!(
        b.get(&format!("/families/{fid}")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn cross_site_posts_are_blocked() {
    let app = test_app().await;
    let mut c = Client::new(&app);
    c.signup("Pat", "pat@example.com").await;
    let req = Request::post("/lists")
        .header(header::COOKIE, c.cookie_header())
        .header(header::HOST, "wishful.test")
        .header(header::ORIGIN, "https://evil.example")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("title=Hacked"))
        .unwrap();
    assert_eq!(c.send(req).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn reservations_are_revealed_in_the_chosen_month() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    let mut alex = Client::new(&app);
    alex.signup("Alex Kim", "alex@example.com").await;
    let r = alex.post("/lists", &[("title", "Christmas")]).await;
    let list_id = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    for title in ["Scarf", "Board game"] {
        alex.post(&format!("/lists/{list_id}/items"), &[("title", title)])
            .await;
    }
    alex.post(&format!("/lists/{list_id}/public"), &[("action", "enable")])
        .await;
    let share = alex.get(&format!("/lists/{list_id}/share")).await.body;
    let start = share.find("/p/").unwrap() + 3;
    let token: String = share[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();

    let mut guest = Client::new(&app);
    let page = guest.get(&format!("/p/{token}")).await.body;
    assert!(page.contains("Alex can see it"));
    let ids: Vec<i64> = page
        .match_indices("/items/")
        .map(|(i, _)| page[i + 7..].split('/').next().unwrap().parse().unwrap())
        .collect();
    // The list has no date, so nothing is suggested, and the picker starts two months out: a
    // gift can't be shown as given right away by picking this month.
    assert!(page.contains(r#"<option value="">Pick a month…</option>"#));
    assert!(page.contains(&format!(r#"<option value="{}">"#, month_from_now(2))));
    for too_soon in [month_from_now(0), month_from_now(1)] {
        assert!(!page.contains(&format!(r#"value="{too_soon}""#)));
    }
    assert!(page.contains("data-reveal-confirm"));
    // A gift given already (its month has come), and one still secret.
    let in_a_year = month_from_now(12);
    for id in [ids[0], ids[1]] {
        let r = guest
            .post(
                &format!("/p/{token}/items/{id}/claim"),
                &[("guest_name", "Jamie"), ("reveal_month", &in_a_year)],
            )
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER);
    }
    reveal_now(&state, claim_on(&state, ids[0]).await).await;
    let page = guest.get(&format!("/p/{token}")).await.body;
    assert_eq!(page.matches("You're getting this").count(), 2);
    // A month in the past, or under two months away, is refused.
    for (i, month) in ["2001-01".to_string(), month_from_now(0), month_from_now(1)]
        .iter()
        .enumerate()
    {
        let mut guest2 = Client::new(&app);
        let name = format!("Sam {i}");
        guest2
            .post(
                &format!("/p/{token}/items/{}/claim", ids[1]),
                &[("guest_name", &name), ("reveal_month", month)],
            )
            .await;
        assert!(guest2
            .get(&format!("/p/{token}"))
            .await
            .body
            .contains("pick a month from the list"));
    }

    let page = alex.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.contains("From Jamie"));
    assert_eq!(page.matches("From Jamie").count(), 1);
    assert!(page.contains("1 wish has been given to you"));
}

/// Sign up, create a list with one priced item, share it into a new family and bring in a second
/// person who can reserve from it. Returns (owner, buyer, list id, item id).
async fn family_with_item(app: &Router) -> (Client, Client, i64, i64) {
    let mut owner = Client::new(app);
    owner.signup("Grandpa Joe", "joe@example.com").await;
    let fam = owner.post("/families", &[("name", "The Joes")]).await;
    let fam_id = id_from_location(&fam.location.unwrap(), "/families/");
    owner
        .post(&format!("/families/{fam_id}/invites"), &[("expires", "")])
        .await;
    let token = invite_token(&owner.get(&format!("/families/{fam_id}")).await.body);
    let list = owner
        .post(
            "/lists",
            &[
                ("title", "Birthday"),
                ("families", fam_id.to_string().as_str()),
            ],
        )
        .await;
    let list_id = id_from_location(&list.location.unwrap(), "/lists/");
    owner
        .post(
            &format!("/lists/{list_id}/items"),
            &[("title", "Fishing rod"), ("price", "40.00")],
        )
        .await;
    let page = owner.get(&format!("/lists/{list_id}")).await.body;
    let start = page.find("id=\"item-").unwrap() + "id=\"item-".len();
    let item_id: i64 = page[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap();
    let mut buyer = Client::new(app);
    buyer.signup("Mom", "mom@example.com").await;
    buyer.post(&format!("/join/{token}"), &[]).await;
    (owner, buyer, list_id, item_id)
}

/// Pull a claim id for one of the viewer's reservations out of the shopping list.
fn claim_id(body: &str) -> i64 {
    let start = body.find("/claims/").expect("claim on page") + "/claims/".len();
    body[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn gift_history_outlives_the_list_and_stays_private() {
    let app = test_app().await;
    let (mut owner, mut buyer, list_id, item_id) = family_with_item(&app).await;
    buyer
        .post(
            &format!("/items/{item_id}/claim"),
            &[("reveal_month", &month_from_now(12))],
        )
        .await;

    // Reserving alone isn't buying.
    assert!(buyer
        .get("/history")
        .await
        .body
        .contains("Nothing here yet"));

    let claim = claim_id(&buyer.get("/reservations").await.body);
    buyer.post(&format!("/claims/{claim}/purchased"), &[]).await;
    let history = buyer.get("/history").await.body;
    assert!(history.contains("Fishing rod"));
    assert!(history.contains("For Grandpa Joe"));
    assert!(history.contains("Birthday"));

    // Undoing the purchase takes it back out.
    buyer.post(&format!("/claims/{claim}/purchased"), &[]).await;
    assert!(!buyer.get("/history").await.body.contains("Fishing rod"));
    buyer.post(&format!("/claims/{claim}/purchased"), &[]).await;

    // The list owner can't see it, on the history page or by guessing a delete.
    assert!(!owner.get("/history").await.body.contains("Fishing rod"));
    let page = buyer.get("/history").await.body;
    let start = page.find("/history/").unwrap() + "/history/".len();
    let gift: String = page[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let r = owner.post(&format!("/history/{gift}/delete"), &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Search finds gifts by name and by person.
    assert!(buyer
        .get("/history?q=FISHING")
        .await
        .body
        .contains("Fishing rod"));
    assert!(buyer
        .get("/history?q=grandpa")
        .await
        .body
        .contains("Fishing rod"));
    assert!(buyer
        .get("/history?q=socks")
        .await
        .body
        .contains("No gifts match"));

    // It survives the owner renaming the item and then deleting the whole list.
    owner
        .post(&format!("/items/{item_id}/edit"), &[("title", "Renamed")])
        .await;
    owner.post(&format!("/lists/{list_id}/delete"), &[]).await;
    let history = buyer.get("/history").await.body;
    assert!(history.contains("Fishing rod"));
    assert!(!history.contains("Renamed"));

    // Buyers can tidy up detached entries themselves.
    buyer.post(&format!("/history/{gift}/delete"), &[]).await;
    assert!(!buyer.get("/history").await.body.contains("Fishing rod"));
}

#[tokio::test]
async fn releasing_a_bought_gift_removes_it_from_history() {
    let app = test_app().await;
    let (_owner, mut buyer, _list_id, item_id) = family_with_item(&app).await;
    buyer
        .post(
            &format!("/items/{item_id}/claim"),
            &[("reveal_month", &month_from_now(12))],
        )
        .await;
    let claim = claim_id(&buyer.get("/reservations").await.body);
    buyer.post(&format!("/claims/{claim}/purchased"), &[]).await;
    assert!(buyer.get("/history").await.body.contains("Fishing rod"));
    buyer.post(&format!("/claims/{claim}/delete"), &[]).await;
    assert!(!buyer.get("/history").await.body.contains("Fishing rod"));
}

const AMAZON_PAGE_1: &str = r#"<html><head><title>Amazon.com</title></head><body>
  <span id="profile-list-name">Birthday ideas</span>
  <ul id="g-items">
    <li data-itemId="I1" data-price="12.50" data-reposition-action-params="{&quot;itemExternalId&quot;:&quot;ASIN:B000000001|X&quot;}">
      <a id="itemName_I1" title="Kite" href="/dp/B000000001/?coliid=I1"></a>
      <span id="itemPrice_I1" class="a-price"><span class="a-offscreen">$12.50</span></span>
      <span id="itemPriority_I1">2</span><span id="itemRequested_I1">2</span><span id="itemPurchased_I1">0</span>
    </li>
    <li data-itemId="I2" data-reposition-action-params="{&quot;itemExternalId&quot;:&quot;ASIN:B000000002|X&quot;}">
      <a id="itemName_I2" title="Already bought" href="/dp/B000000002/"></a>
      <span id="itemRequested_I2">1</span><span id="itemPurchased_I2">1</span>
    </li>
  </ul>
  <a class="wl-see-more" href="/hz/wishlist/slv/items?paginationToken=2">See more</a>
</body></html>"#;

const AMAZON_PAGE_2: &str = r#"<li data-itemId="I3" data-reposition-action-params="{&quot;itemExternalId&quot;:&quot;ASIN:B000000003|X&quot;}">
    <a aria-label="Yo-yo" href="/dp/B000000003/"><img alt="Yo-yo" src="/images/I/yoyo._SS135_.jpg"></a>
    <span class="a-price"><span class="a-offscreen">$3.00</span></span>
  </li><div id="endOfListMarker"></div>"#;

async fn fake_amazon() -> String {
    let app = Router::new()
        .route(
            "/hz/wishlist/ls/L1",
            axum::routing::get(|| async { axum::response::Html(AMAZON_PAGE_1) }),
        )
        .route(
            "/hz/wishlist/slv/items",
            axum::routing::get(|| async { axum::response::Html(AMAZON_PAGE_2) }),
        )
        .route(
            "/hz/wishlist/ls/dead",
            axum::routing::get(|| async {
                axum::response::Html("<title>Amazon.com</title>not a functioning page")
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn amazon_list_import_walks_pages_and_skips_duplicates() {
    let app = test_app().await;
    let amazon = fake_amazon().await;
    let mut c = Client::new(&app);
    c.signup("Sam", "sam@example.com").await;
    let list = c.post("/lists", &[("title", "Wishes")]).await;
    let list_id = id_from_location(&list.location.unwrap(), "/lists/");
    let import = format!("/lists/{list_id}/import");
    let link = format!("{amazon}/hz/wishlist/ls/L1");

    let r = c.post(&import, &[("url", &link)]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let page = c.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.contains("Added 2 wishes from Amazon."), "{page}");
    assert!(page.contains("Left out 1 already bought"));
    assert!(page.contains("Kite") && page.contains("Yo-yo"));
    assert!(!page.contains("Already bought"));
    assert!(page.contains("wants 2"));
    assert!(page.contains("Most wanted"));
    assert!(!page.contains("coliid"), "tracking parameters are stripped");

    // Importing again adds nothing.
    c.post(&import, &[("url", &link)]).await;
    let page = c.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.contains("Added 0 wishes from Amazon. 2 already on this list."));
    assert_eq!(page.matches("id=\"item-").count(), 2);

    // A dead or private list explains itself and adds nothing.
    let r = c
        .post(
            &import,
            &[("url", &format!("{amazon}/hz/wishlist/ls/dead"))],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("Public or Shared"));
}

#[tokio::test]
async fn amazon_list_import_only_fetches_amazon() {
    let config = Config {
        allow_private_fetch: false,
        ..Config::for_tests()
    };
    let app = app(AppState::new(config).await.unwrap());
    let mut c = Client::new(&app);
    c.signup("Sam", "sam@example.com").await;
    let list = c.post("/lists", &[("title", "Wishes")]).await;
    let list_id = id_from_location(&list.location.unwrap(), "/lists/");
    let import = format!("/lists/{list_id}/import");
    for bad in [
        "https://example.com/hz/wishlist/ls/L1",
        "https://amazon.evil.example/hz/wishlist/ls/L1",
        "not a link",
    ] {
        let r = c.post(&import, &[("url", bad)]).await;
        assert!(
            r.body.contains("look like an Amazon wish list"),
            "{bad}: {}",
            r.body
        );
    }

    // Other people can't import into your list.
    let mut other = Client::new(&app);
    other.signup("Pat", "pat@example.com").await;
    let r = other.post(&import, &[("url", "https://a.co/d/x")]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

/// The id in the `<option value="…">` for this person on a page's people picker.
fn option_value(body: &str, name: &str) -> String {
    let at = body
        .find(&format!(">{name}</option>"))
        .expect("person in picker");
    let open = body[..at].rfind("value=\"").unwrap() + 7;
    body[open..].split('"').next().unwrap().to_string()
}

fn item_ids(page: &str) -> Vec<i64> {
    page.match_indices("id=\"item-")
        .map(|(i, _)| {
            page[i + 9..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .unwrap()
        })
        .collect()
}

#[tokio::test]
async fn each_manager_chooses_whether_they_see_reservations() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());

    // Mom makes Maya's list before Maya has an account, and sees reservations so she can buy.
    let mut mom = Client::new(&app);
    mom.signup("Mom", "mom@example.com").await;
    let r = mom.post("/families", &[("name", "The Lees")]).await;
    let family_id = id_from_location(r.location.as_deref().unwrap(), "/families/");
    mom.post(
        &format!("/families/{family_id}/invites"),
        &[("expires", "")],
    )
    .await;
    let token = invite_token(&mom.get(&format!("/families/{family_id}")).await.body);
    let r = mom
        .post(
            "/lists",
            &[
                ("title", "Maya's Christmas"),
                ("recipient_name", "Maya"),
                ("show_claims_to_owner", "1"),
                ("families", &family_id.to_string()),
            ],
        )
        .await;
    let list_id = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    for title in ["Robot kit", "Puzzle", "Scooter"] {
        mom.post(&format!("/lists/{list_id}/items"), &[("title", title)])
            .await;
    }
    let ids = item_ids(&mom.get(&format!("/lists/{list_id}")).await.body);
    let (robot, puzzle, scooter) = (ids[0], ids[1], ids[2]);
    // Nobody is kept in the dark yet, so no reveal month is needed.
    let r = mom.post(&format!("/items/{robot}/claim"), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(mom
        .get(r.location.as_deref().unwrap())
        .await
        .body
        .contains("You&#x27;re getting"));

    // Later Maya gets an account; Mom adds her as a co-manager without reservations, and adds
    // Dad with them.
    let mut maya = Client::new(&app);
    maya.signup("Maya Lee", "maya@example.com").await;
    maya.post(&format!("/join/{token}"), &[]).await;
    let mut dad = Client::new(&app);
    dad.signup("Dad", "dad@example.com").await;
    dad.post(&format!("/join/{token}"), &[]).await;
    let mut grandma = Client::new(&app);
    grandma.signup("Grandma", "grandma@example.com").await;
    grandma.post(&format!("/join/{token}"), &[]).await;
    let share = mom.get(&format!("/lists/{list_id}/share")).await.body;
    let maya_id = option_value(&share, "Maya Lee");
    let dad_id = option_value(&share, "Dad");
    let r = mom
        .post(
            &format!("/lists/{list_id}/managers"),
            &[("user_id", &maya_id)],
        )
        .await;
    assert!(mom
        .get(r.location.as_deref().unwrap())
        .await
        .body
        .contains("won&#x27;t see what&#x27;s been reserved"));
    mom.post(
        &format!("/lists/{list_id}/managers"),
        &[("user_id", &dad_id), ("sees_claims", "1")],
    )
    .await;

    // Now that Maya mustn't see, Grandma has to pick when she may find out.
    let r = grandma.post(&format!("/items/{puzzle}/claim"), &[]).await;
    assert!(grandma
        .get(r.location.as_deref().unwrap())
        .await
        .body
        .contains("pick the month"));
    let in_a_year = month_from_now(12);
    grandma
        .post(
            &format!("/items/{puzzle}/claim"),
            &[("reveal_month", &month_from_now(2))],
        )
        .await;
    // Grandma's month has come (she gave the puzzle early).
    reveal_now(&state, claim_on(&state, puzzle).await).await;
    dad.post(
        &format!("/items/{scooter}/claim"),
        &[("reveal_month", &in_a_year)],
    )
    .await;

    // Mom and Dad see everything that's taken.
    let page = mom.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.contains("Reserved by Grandma") && page.contains("Reserved by Dad"));
    let page = dad.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.contains("Reserved by Mom") && page.contains("Reserved by Grandma"));

    // Maya can add wishes, but sees no reservations except a gift whose reveal month has come.
    let r = maya
        .post(
            &format!("/lists/{list_id}/items"),
            &[("title", "Paint set")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let page = maya.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.contains("Paint set") && page.contains("Robot kit"));
    assert!(!page.contains("Reserved"));
    assert!(!page.contains("I&#x27;ll get this"));
    assert!(page.contains("Reservations are hidden from you"));
    assert_eq!(page.matches("🎁 From").count(), 1);
    assert!(page.contains("🎁 From Grandma"));
    assert_eq!(
        maya.post(
            &format!("/items/{robot}/claim"),
            &[("reveal_month", &in_a_year)]
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );

    // Maya can't switch reservations on for herself, or change Mom's setting.
    for uid in [maya_id.as_str(), &dad_id] {
        assert_eq!(
            maya.post(
                &format!("/lists/{list_id}/managers/{uid}/claims"),
                &[("sees_claims", "1")]
            )
            .await
            .status,
            StatusCode::FORBIDDEN
        );
    }
    maya.post(
        &format!("/lists/{list_id}/edit"),
        &[("title", "Maya's Christmas!!"), ("recipient_name", "Maya")],
    )
    .await;
    assert!(mom
        .get(&format!("/lists/{list_id}"))
        .await
        .body
        .contains("Reserved by Grandma"));
    assert!(!maya
        .get(&format!("/lists/{list_id}/edit"))
        .await
        .body
        .contains("show_claims_to_owner"));

    // Mom can change anyone's setting from the share page.
    let share = mom.get(&format!("/lists/{list_id}/share")).await.body;
    assert_eq!(share.matches("Reservations hidden").count(), 1);
    mom.post(
        &format!("/lists/{list_id}/managers/{dad_id}/claims"),
        &[("sees_claims", "0")],
    )
    .await;
    assert!(!dad
        .get(&format!("/lists/{list_id}"))
        .await
        .body
        .contains("Reserved"));

    // On Mom's shopping list, her robot reservation stays secret from Maya until she picks a month.
    assert!(mom
        .get("/reservations")
        .await
        .body
        .contains("Secret from Maya for now"));
}

#[tokio::test]
async fn installable_as_a_web_app() {
    let app = test_app().await;
    let mut c = Client::new(&app);
    let home = c.get("/").await;
    assert!(home
        .body
        .contains(r#"<link rel="manifest" href="/manifest.webmanifest">"#));
    assert!(home.body.contains(r#"href="/apple-touch-icon.png""#));

    let r = c.get("/manifest.webmanifest").await;
    assert_eq!(r.status, StatusCode::OK);
    let manifest: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(manifest["display"], "standalone");
    assert_eq!(manifest["start_url"], "/");
    let icons = manifest["icons"].as_array().unwrap();
    assert!(icons.iter().any(|i| i["sizes"] == "192x192"));
    assert!(icons.iter().any(|i| i["sizes"] == "512x512"));

    // Every icon the manifest names is actually served, as a PNG or SVG.
    for icon in icons {
        let src = icon["src"].as_str().unwrap();
        let resp = app
            .clone()
            .oneshot(Request::get(src).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{src}");
        assert_eq!(
            resp.headers()[header::CONTENT_TYPE],
            icon["type"].as_str().unwrap(),
            "{src}"
        );
    }

    let sw = c.get("/sw.js").await;
    assert_eq!(sw.status, StatusCode::OK);
    assert!(sw.body.contains("addEventListener"));
}

#[tokio::test]
async fn receiving_a_gift_you_reserved_on_your_own_list_records_it() {
    let app = test_app().await;
    let (mut grandpa, mut mom, grandpas_list, fishing_rod) = family_with_item(&app).await;
    // Mom runs Maya's list and sees reservations so she can buy from it.
    let r = mom
        .post(
            "/lists",
            &[
                ("title", "Maya's Christmas"),
                ("recipient_name", "Maya"),
                ("show_claims_to_owner", "1"),
            ],
        )
        .await;
    let maya_list = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    for title in ["Robot kit", "Puzzle"] {
        mom.post(&format!("/lists/{maya_list}/items"), &[("title", title)])
            .await;
    }
    // Newest wishes are listed first.
    let ids = item_ids(&mom.get(&format!("/lists/{maya_list}")).await.body);
    let (puzzle, robot) = (ids[0], ids[1]);
    mom.post(&format!("/items/{robot}/claim"), &[]).await;

    // When it arrives she taps "Got it ✓" rather than "Mark bought"; it still counts as bought.
    let r = mom.post(&format!("/items/{robot}/received"), &[]).await;
    assert!(mom
        .get(r.location.as_deref().unwrap())
        .await
        .body
        .contains("in your gift history"));
    let history = mom.get("/history").await.body;
    assert!(history.contains("Robot kit") && history.contains("For Maya"));
    let shopping = mom.get("/reservations").await.body;
    assert!(!shopping.contains("To buy") && shopping.contains("Bought ✓"));

    // Moving it back and receiving it again doesn't duplicate or lose it.
    mom.post(&format!("/items/{robot}/received"), &[]).await;
    mom.post(&format!("/items/{robot}/received"), &[]).await;
    assert_eq!(
        mom.get("/history").await.body.matches("Robot kit").count(),
        1
    );

    // Receiving something she didn't reserve adds nothing to her history.
    mom.post(&format!("/items/{puzzle}/received"), &[]).await;
    assert!(!mom.get("/history").await.body.contains("Puzzle"));

    // When a list owner receives a gift someone else reserved, that giver's reservation is
    // left for them to mark bought.
    let r = mom
        .post(
            &format!("/items/{fishing_rod}/claim"),
            &[("reveal_month", &month_from_now(12))],
        )
        .await;
    mom.get(r.location.as_deref().unwrap()).await; // use up the flash naming the gift
    let r = grandpa
        .post(&format!("/items/{fishing_rod}/received"), &[])
        .await;
    grandpa.get(r.location.as_deref().unwrap()).await;
    assert_eq!(
        r.location.as_deref(),
        Some(format!("/lists/{grandpas_list}").as_str())
    );
    assert!(!mom.get("/history").await.body.contains("Fishing rod"));
    assert!(!grandpa.get("/history").await.body.contains("Fishing rod"));
    let shopping = mom.get("/reservations").await.body;
    assert!(shopping.contains("To buy") && shopping.contains("Fishing rod"));
}

#[tokio::test]
async fn signed_in_viewers_can_save_wishes_to_their_own_lists() {
    let app = test_app().await;
    let (mut owner, mut mom, list_id, item_id) = family_with_item(&app).await;
    owner
        .post(
            &format!("/items/{item_id}/edit"),
            &[
                ("title", "Fishing rod"),
                ("price", "40.00"),
                ("url", "https://shop.example.com/rod"),
                ("notes", "Joe's size"),
                ("priority", "1"),
                ("quantity", "2"),
            ],
        )
        .await;

    // Without a list of her own there is nothing to offer.
    let page = mom.get(&format!("/lists/{list_id}")).await.body;
    assert!(!page.contains("Copy to one of my own lists"));

    let r = mom.post("/lists", &[("title", "Mom's wishes")]).await;
    let mine = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    let page = mom.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.contains("Copy to one of my own lists"));
    assert!(page.contains(&format!("/items/{item_id}/save")));
    // The owner already edits this list, so they get Copy/Move on the edit page instead.
    let own_page = owner.get(&format!("/lists/{list_id}")).await.body;
    assert!(!own_page.contains("Copy to one of my own lists"));

    let r = mom
        .post(
            &format!("/items/{item_id}/save"),
            &[("target_list", &mine.to_string())],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        r.location.as_deref(),
        Some(format!("/lists/{list_id}#item-{item_id}").as_str())
    );
    let my_page = mom.get(&format!("/lists/{mine}")).await.body;
    assert!(my_page.contains("Fishing rod") && my_page.contains("$40.00"));
    assert!(my_page.contains("https://shop.example.com/rod"));
    // Joe's notes, priority and quantity stay on Joe's list.
    assert!(!my_page.contains("Joe&#x27;s size") && !my_page.contains("Joe's size"));
    assert!(!my_page.contains("wants 2"));
    assert_eq!(item_ids(&my_page).len(), 1);

    // Saving it again doesn't add a second copy.
    mom.post(
        &format!("/items/{item_id}/save"),
        &[("target_list", &mine.to_string())],
    )
    .await;
    assert_eq!(
        item_ids(&mom.get(&format!("/lists/{mine}")).await.body).len(),
        1
    );

    // Only onto lists you manage, and only from lists you can see.
    let r = mom
        .post(
            &format!("/items/{item_id}/save"),
            &[("target_list", &list_id.to_string())],
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let mut stranger = Client::new(&app);
    stranger.signup("Stranger", "stranger@example.com").await;
    let r = stranger.post("/lists", &[("title", "Mine")]).await;
    let theirs = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    let r = stranger
        .post(
            &format!("/items/{item_id}/save"),
            &[("target_list", &theirs.to_string())],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Through the public link, a signed-in visitor can save it too.
    owner
        .post(&format!("/lists/{list_id}/public"), &[("action", "enable")])
        .await;
    let share = owner.get(&format!("/lists/{list_id}/share")).await.body;
    let start = share.find("/p/").unwrap() + 3;
    let token: String = share[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let page = stranger.get(&format!("/p/{token}")).await.body;
    assert!(page.contains(&format!("/p/{token}/items/{item_id}/save")));
    let r = stranger
        .post(
            &format!("/p/{token}/items/{item_id}/save"),
            &[("target_list", &theirs.to_string())],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let their_page = stranger.get(&format!("/lists/{theirs}")).await.body;
    assert!(their_page.contains("Fishing rod"));

    // Guests aren't offered it, and can't use it.
    let mut guest = Client::new(&app);
    assert!(!guest
        .get(&format!("/p/{token}"))
        .await
        .body
        .contains("Copy to one of my own lists"));
    let r = guest
        .post(
            &format!("/p/{token}/items/{item_id}/save"),
            &[("target_list", &theirs.to_string())],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(r.location.unwrap().starts_with("/login"));
    assert_eq!(
        item_ids(&stranger.get(&format!("/lists/{theirs}")).await.body).len(),
        1
    );
}

#[tokio::test]
async fn new_wishes_show_first_within_their_priority() {
    let app = test_app().await;
    let (mut owner, _, list_id, rod_id) = family_with_item(&app).await;
    owner
        .post(
            &format!("/lists/{list_id}/items"),
            &[("title", "Kite"), ("priority", "2")],
        )
        .await;
    let page = owner.get(&format!("/lists/{list_id}")).await.body;
    let ids = item_ids(&page);
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], rod_id, "the newly added kite comes first");
    assert!(page.find("Kite").unwrap() < page.find("Fishing rod").unwrap());
}

#[tokio::test]
async fn reserved_wishes_sink_below_open_ones() {
    let app = test_app().await;
    let (mut owner, mut buyer, list_id, rod_id) = family_with_item(&app).await;
    owner
        .post(
            &format!("/lists/{list_id}/items"),
            &[
                ("title", "Jigsaw puzzle"),
                ("price", "15.00"),
                ("priority", "3"),
            ],
        )
        .await;
    let page = buyer.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.find("Fishing rod").unwrap() < page.find("Jigsaw puzzle").unwrap());
    assert!(!page.contains("Already reserved"));

    let r = buyer
        .post(
            &format!("/items/{rod_id}/claim"),
            &[("reveal_month", &month_from_now(12))],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);

    // The reserved rod now comes after the open puzzle, under its own heading.
    let page = buyer.get(&format!("/lists/{list_id}")).await.body;
    let heading = page.find("Already reserved (1)").expect("reserved section");
    assert!(page.find("Jigsaw puzzle").unwrap() < heading);
    assert!(heading < page.find(&format!("id=\"item-{rod_id}\"")).unwrap());
    assert!(page.contains("1 still available"));

    // The owner, who can't see reservations, keeps their own order and no hint of a section.
    let page = owner.get(&format!("/lists/{list_id}")).await.body;
    assert!(!page.contains("Already reserved"));
    let rod = page.find(&format!("id=\"item-{rod_id}\"")).unwrap();
    assert!(page[rod..].contains("Jigsaw puzzle"));
}

#[tokio::test]
async fn bookmarklet_imports_from_the_page_in_the_browser() {
    let app = test_app().await;
    let mut user = Client::new(&app);
    user.signup("Sam", "sam@example.com").await;
    let r = user.post("/lists", &[("title", "Christmas")]).await;
    let list_id = id_from_location(&r.location.unwrap(), "/lists/");

    // The account page offers the bookmarklet, pointed at this site.
    let account = user.get("/account").await.body;
    assert!(account.contains("javascript:(function"));
    assert!(account.contains("/add?clip=1&amp;url="));

    // With one list, /add goes straight to the form and keeps the clip flag; the server
    // doesn't fetch the store page itself.
    let page_url = "https://www.walmart.com/ip/15094307760?sid=abc";
    let r = user
        .get(&format!("/add?clip=1&url={}", urlencode(page_url)))
        .await;
    let loc = r.location.expect("redirect to the form");
    assert_eq!(
        loc,
        format!(
            "/lists/{list_id}/items/new?url={}&clip=1",
            urlencode(page_url)
        )
    );
    let form = user.get(&loc).await;
    assert_eq!(form.status, StatusCode::OK);
    assert!(form.body.contains("walmart.com/ip/15094307760"));
    assert!(!form.body.contains("robot check"));

    // The browser then posts what the bookmarklet saw on the page.
    let r = user
        .post_json(
            "/api/import-page",
            &serde_json::json!({
                "url": page_url,
                "page": {
                    "title": "Mini Brands - Walmart.com",
                    "meta": [["og:image", "https://i5.walmartimages.com/seo/mini.jpeg"]],
                    "json_ld": [r#"{"@type":"Product","name":"Zuru 5 Surprise Mini Brands","offers":{"price":"9.97","priceCurrency":"USD"}}"#],
                }
            }),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let data: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(data["ok"], true);
    assert_eq!(data["title"], "Zuru 5 Surprise Mini Brands");
    assert_eq!(data["price"], "9.97");
    assert_eq!(
        data["image_url"],
        "https://i5.walmartimages.com/seo/mini.jpeg"
    );
    assert_eq!(data["store"], "Walmart");

    // A tab still stuck on the robot check gets a helpful warning, not a bogus title.
    let r = user
        .post_json(
            "/api/import-page",
            &serde_json::json!({"url": "https://www.walmart.com/blocked?url=x", "page": {"title": "Robot or human?"}}),
        )
        .await;
    let data: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    assert_ne!(data["title"], "Robot or human?");
    assert!(data["warnings"][0]
        .as_str()
        .unwrap()
        .contains("robot check"));

    // Signed-out visitors can't use it.
    let mut guest = Client::new(&app);
    let r = guest
        .post_json(
            "/api/import-page",
            &serde_json::json!({"url": page_url, "page": {}}),
        )
        .await;
    assert_ne!(r.status, StatusCode::OK);
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// A small real PNG: a flat colour, which PNG stores far smaller than any re-encoding, so the
/// app serves it as is.
fn small_png() -> Vec<u8> {
    let img = image::RgbImage::from_pixel(40, 30, image::Rgb([200, 120, 40]));
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

static SAME_B_CHANGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

async fn fake_image_host() -> String {
    let app = Router::new()
        .route(
            "/lamp.png",
            axum::routing::get(|| async { ([(header::CONTENT_TYPE, "image/png")], small_png()) }),
        )
        .route(
            "/big.png",
            axum::routing::get(|| async {
                let img = image::RgbImage::from_fn(1200, 600, |x, y| {
                    image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x ^ y) % 256) as u8])
                });
                let mut out = std::io::Cursor::new(Vec::new());
                img.write_to(&mut out, image::ImageFormat::Png).unwrap();
                ([(header::CONTENT_TYPE, "image/png")], out.into_inner())
            }),
        )
        .route(
            // Two addresses serving the same picture, until the second changes.
            "/same-{which}",
            axum::routing::get(
                |axum::extract::Path(which): axum::extract::Path<String>| async move {
                    let changed = which == "b.png"
                        && SAME_B_CHANGED.load(std::sync::atomic::Ordering::SeqCst);
                    let img = image::RgbImage::from_fn(700, 700, |x, y| {
                        let v = if changed {
                            255 - (x % 256) as u8
                        } else {
                            (x % 256) as u8
                        };
                        image::Rgb([v, (y % 256) as u8, 77])
                    });
                    let mut out = std::io::Cursor::new(Vec::new());
                    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
                    ([(header::CONTENT_TYPE, "image/png")], out.into_inner())
                },
            ),
        )
        .route(
            // A picture that is only there once: its link dies after the first download.
            "/once.png",
            axum::routing::get(|| async {
                static SERVED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if SERVED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    return axum::response::IntoResponse::into_response(StatusCode::NOT_FOUND);
                }
                let img = image::RgbImage::from_fn(900, 900, |x, y| {
                    image::Rgb([(x % 256) as u8, (y % 200) as u8, ((x + y) % 256) as u8])
                });
                let mut out = std::io::Cursor::new(Vec::new());
                img.write_to(&mut out, image::ImageFormat::Png).unwrap();
                axum::response::IntoResponse::into_response((
                    [(header::CONTENT_TYPE, "image/png")],
                    out.into_inner(),
                ))
            }),
        )
        .route(
            // A server that lies about the type: it's HTML, which must not be kept.
            "/fake.png",
            axum::routing::get(|| async {
                (
                    [(header::CONTENT_TYPE, "image/png")],
                    "<script>alert(1)</script>",
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// The `/images/<key>` address on a page, if any.
fn stored_image_path(page: &str) -> Option<String> {
    let at = page.find("src=\"/images/")? + 5;
    Some(page[at..].split('"').next().unwrap().to_string())
}

#[tokio::test]
async fn pictures_are_downloaded_and_served_locally() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    let host = fake_image_host().await;
    let mut c = Client::new(&app);
    c.signup("Sam", "sam@example.com").await;
    let list = c.post("/lists", &[("title", "Wishes")]).await;
    let list_id = id_from_location(&list.location.unwrap(), "/lists/");
    let lamp = format!("{host}/lamp.png");
    let r = c
        .post(
            &format!("/lists/{list_id}/items"),
            &[("title", "Lamp"), ("image_url", &lamp)],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    // Until the download runs, the page shows the store's address.
    let page = c.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.contains(&format!("src=\"{lamp}\"")));
    assert!(stored_image_path(&page).is_none());

    assert_eq!(
        wishful_thinking::images::store_pending(&state)
            .await
            .unwrap(),
        1
    );
    let page = c.get(&format!("/lists/{list_id}")).await.body;
    let src = stored_image_path(&page).expect("stored picture on the list page");
    assert!(!page.contains(&format!("src=\"{lamp}\"")));
    let home = c.get("/").await.body;
    assert!(home.contains(&src), "list previews use the stored copy");

    let resp = app
        .clone()
        .oneshot(Request::get(&src).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/png");
    assert!(resp.headers()[header::CACHE_CONTROL]
        .to_str()
        .unwrap()
        .contains("immutable"));
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.as_ref(), small_png());
    for bad in [
        "/images/../../etc/passwd",
        &format!("/images/{}", "0".repeat(64)),
    ] {
        let resp = app
            .clone()
            .oneshot(Request::get(bad).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{bad}");
    }

    // Nothing left to do: a second pass downloads nothing.
    assert_eq!(
        wishful_thinking::images::store_pending(&state)
            .await
            .unwrap(),
        0
    );

    // A copy shares the stored picture without downloading it again.
    let other = c.post("/lists", &[("title", "Other")]).await;
    let other_id = id_from_location(&other.location.unwrap(), "/lists/");
    let item_id = item_ids(&page)[0];
    c.post(
        &format!("/items/{item_id}/copy"),
        &[("target_list", &other_id.to_string()), ("mode", "copy")],
    )
    .await;
    let copied = c.get(&format!("/lists/{other_id}")).await.body;
    assert_eq!(stored_image_path(&copied).as_deref(), Some(src.as_str()));

    // Changing the picture to something that isn't an image drops the stored copy and falls
    // back to the address; the bogus file is never kept.
    let fake = format!("{host}/fake.png");
    c.post(
        &format!("/items/{item_id}/edit"),
        &[("title", "Lamp"), ("image_url", &fake)],
    )
    .await;
    assert_eq!(
        wishful_thinking::images::store_pending(&state)
            .await
            .unwrap(),
        0
    );
    let page = c.get(&format!("/lists/{list_id}")).await.body;
    assert!(page.contains(&format!("src=\"{fake}\"")));
    assert!(stored_image_path(&page).is_none());
    let blobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blobs")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(blobs, 1);
    // It isn't retried straight away.
    assert_eq!(
        wishful_thinking::images::store_pending(&state)
            .await
            .unwrap(),
        0
    );
    let attempts: i64 = sqlx::query_scalar("SELECT image_attempts FROM items WHERE id = ?")
        .bind(item_id)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(attempts, 1);

    // `retry-pictures` gives it fresh attempts, leaving stored pictures alone.
    assert_eq!(
        wishful_thinking::images::retry_all(&state.db)
            .await
            .unwrap(),
        1
    );
    let stored_before: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM items WHERE image_blob_id IS NOT NULL")
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(stored_before, 1, "the copy keeps its stored picture");
    assert_eq!(
        wishful_thinking::images::store_pending(&state)
            .await
            .unwrap(),
        0
    );
    let attempts: i64 = sqlx::query_scalar("SELECT image_attempts FROM items WHERE id = ?")
        .bind(item_id)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(attempts, 1, "tried again");

    // Once no wish uses a picture any more, the purge deletes it.
    let copy_id = item_ids(&copied)[0];
    c.post(&format!("/items/{copy_id}/delete"), &[]).await;
    let purge = || wishful_thinking::images::purge_unused(&state);
    assert_eq!(purge().await.unwrap(), 1);
    let resp = app
        .clone()
        .oneshot(Request::get(&src).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let key = src.trim_start_matches("/images/").trim_end_matches("/card");
    assert!(state
        .storage
        .get(&format!("{key}-card"))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn large_pictures_are_resized_and_cleaned_up_with_their_wish() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    let host = fake_image_host().await;
    let mut c = Client::new(&app);
    c.signup("Sam", "sam@example.com").await;
    let list = c.post("/lists", &[("title", "Wishes")]).await;
    let list_id = id_from_location(&list.location.unwrap(), "/lists/");
    let poster = format!("{host}/big.png");
    c.post(
        &format!("/lists/{list_id}/items"),
        &[("title", "Poster"), ("image_url", &poster)],
    )
    .await;
    assert_eq!(
        wishful_thinking::images::store_pending(&state)
            .await
            .unwrap(),
        1
    );
    let page = c.get(&format!("/lists/{list_id}")).await.body;
    let card = stored_image_path(&page).unwrap();
    assert!(card.ends_with("/card"), "{card}");
    let key = card.split('/').nth(2).unwrap().to_string();

    let get = |path: String| {
        let app = app.clone();
        async move {
            let resp = app
                .oneshot(Request::get(&path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .map(|v| v.to_str().unwrap().to_string());
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            (status, ct, body)
        }
    };
    let (status, ct, body) = get(card.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("image/jpeg"));
    let img = image::load_from_memory(&body).unwrap();
    assert_eq!((img.width(), img.height()), (480, 240));
    let (_, _, again) = get(card.clone()).await;
    assert_eq!(again, body, "made once, then served from storage");
    let (_, _, thumb) = get(format!("/images/{key}/thumb")).await;
    let img = image::load_from_memory(&thumb).unwrap();
    assert_eq!((img.width(), img.height()), (160, 80));
    // The full original isn't kept or served.
    assert_eq!(get(format!("/images/{key}")).await.0, StatusCode::NOT_FOUND);
    assert!(state.storage.get(&key).await.unwrap().is_none());
    assert_eq!(
        get(format!("/images/{key}/huge")).await.0,
        StatusCode::NOT_FOUND
    );
    for name in ["card", "thumb"] {
        assert!(state
            .storage
            .get(&format!("{key}-{name}"))
            .await
            .unwrap()
            .is_some());
    }

    // Pointed at the wrong store (a typo, a disk not mounted), pages fall back to the store's
    // address and nothing is stored, forgotten or deleted; once it's fixed, our copy is back.
    let wrong = AppState {
        storage: wishful_thinking::storage::Storage::open("memory:///").unwrap(),
        ..state.clone()
    };
    let wrong_app = wishful_thinking::app(wrong.clone());
    let fetch = |app: Router, path: String| async move {
        app.oneshot(Request::get(&path).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    };
    assert_eq!(
        fetch(wrong_app.clone(), card.clone()).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fetch(wrong_app.clone(), format!("/images/{key}/thumb")).await,
        StatusCode::NOT_FOUND
    );
    let fallback = c.get(&format!("/lists/{list_id}")).await.body;
    assert!(
        fallback.contains(&format!("src=\"{poster}\"")),
        "falls back"
    );
    assert!(
        !wishful_thinking::storage::check_identity(&wrong.db, &wrong.storage)
            .await
            .unwrap()
    );
    assert_eq!(
        wishful_thinking::images::store_pending(&wrong)
            .await
            .unwrap(),
        0
    );
    wishful_thinking::images::store_pending(&state)
        .await
        .unwrap();
    let back = c.get(&format!("/lists/{list_id}")).await.body;
    assert_eq!(stored_image_path(&back).as_deref(), Some(card.as_str()));

    // A new database pointed at this store doesn't recognise it either, so it won't sweep away
    // files it knows nothing about.
    let other = AppState::new(Config::for_tests()).await.unwrap();
    assert!(
        !wishful_thinking::storage::check_identity(&other.db, &state.storage)
            .await
            .unwrap()
    );

    // If the files really are lost from the right store, the picture is downloaded again.
    for name in ["card", "thumb"] {
        state
            .storage
            .delete(&format!("{key}-{name}"))
            .await
            .unwrap();
    }
    assert_eq!(get(card.clone()).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        get(format!("/images/{key}/thumb")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        wishful_thinking::images::store_pending(&state)
            .await
            .unwrap(),
        1
    );
    assert_eq!(get(card.clone()).await.0, StatusCode::OK);

    // And if the whole store is replaced, `reset-pictures` pairs the new one and everything is
    // downloaded into it.
    let replaced = AppState {
        storage: wishful_thinking::storage::Storage::open("memory:///").unwrap(),
        ..state.clone()
    };
    wishful_thinking::images::reset_all(&replaced.db, &replaced.storage)
        .await
        .unwrap();
    assert_eq!(
        wishful_thinking::images::store_pending(&replaced)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        fetch(wishful_thinking::app(replaced.clone()), card.clone()).await,
        StatusCode::OK
    );
    // (Back to the original store, the same way.)
    wishful_thinking::images::reset_all(&state.db, &state.storage)
        .await
        .unwrap();
    assert_eq!(
        wishful_thinking::images::store_pending(&state)
            .await
            .unwrap(),
        1
    );

    // A stray file with no blob behind it is swept away; stored pictures are left alone.
    let stray = "ab".repeat(32);
    state.storage.put(&stray, b"junk".to_vec()).await.unwrap();
    let sweep =
        |min_age| wishful_thinking::storage::sweep_orphans(&state.db, &state.storage, min_age);
    assert_eq!(
        sweep(std::time::Duration::from_secs(3600)).await.unwrap(),
        0,
        "too new"
    );
    assert_eq!(sweep(std::time::Duration::ZERO).await.unwrap(), 1);
    assert!(state.storage.get(&stray).await.unwrap().is_none());
    assert!(state
        .storage
        .get(&format!("{key}-card"))
        .await
        .unwrap()
        .is_some());

    // If a stored size goes missing, the other size is served in its place while the worker
    // downloads the picture again. Page requests never decode anything themselves.
    let item_id = item_ids(&page)[0];
    state.storage.delete(&format!("{key}-card")).await.unwrap();
    let resp = app
        .clone()
        .oneshot(Request::get(&card).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "served from the other size meanwhile"
    );
    let stand_in = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(image::load_from_memory(&stand_in).unwrap().width(), 160);
    assert_eq!(
        wishful_thinking::images::store_pending(&state)
            .await
            .unwrap(),
        1
    );
    let page = c.get(&format!("/lists/{list_id}")).await.body;
    assert_eq!(stored_image_path(&page).as_deref(), Some(card.as_str()));
    let (status, _, remade) = get(card.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(image::load_from_memory(&remade).unwrap().width(), 480);

    // Deleting the wish deletes the picture and every size of it.
    c.post(&format!("/items/{item_id}/delete"), &[]).await;
    assert_eq!(
        wishful_thinking::images::purge_unused(&state)
            .await
            .unwrap(),
        1
    );
    for stored in [key.clone(), format!("{key}-card"), format!("{key}-thumb")] {
        assert!(
            state.storage.get(&stored).await.unwrap().is_none(),
            "{stored}"
        );
    }
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blob_variants")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    assert_eq!(get(card).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn losing_one_size_never_costs_the_others_when_the_link_has_died() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    let host = fake_image_host().await;
    let mut c = Client::new(&app);
    c.signup("Sam", "sam@example.com").await;
    let list = c.post("/lists", &[("title", "Wishes")]).await;
    let list_id = id_from_location(&list.location.unwrap(), "/lists/");
    let once = format!("{host}/once.png");
    c.post(
        &format!("/lists/{list_id}/items"),
        &[("title", "Rare"), ("image_url", &once)],
    )
    .await;
    assert_eq!(
        wishful_thinking::images::store_pending(&state)
            .await
            .unwrap(),
        1
    );
    let card = stored_image_path(&c.get(&format!("/lists/{list_id}")).await.body).unwrap();
    let key = card.split('/').nth(2).unwrap().to_string();

    // The thumbnail is lost, and the store's link no longer works.
    state.storage.delete(&format!("{key}-thumb")).await.unwrap();
    let status = |path: String| {
        let app = app.clone();
        async move {
            app.oneshot(Request::get(&path).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(status(format!("/images/{key}/thumb")).await, StatusCode::OK);
    assert_eq!(
        wishful_thinking::images::store_pending(&state)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        wishful_thinking::images::purge_unused(&state)
            .await
            .unwrap(),
        0
    );

    // The card is untouched and still served; the wish still uses our copy.
    assert_eq!(status(card.clone()).await, StatusCode::OK);
    let page = c.get(&format!("/lists/{list_id}")).await.body;
    assert_eq!(stored_image_path(&page).as_deref(), Some(card.as_str()));
}

#[tokio::test]
async fn a_shared_picture_never_follows_someone_elses_address() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    let host = fake_image_host().await;
    // Pat adds a picture first; Sam adds the same picture from another address.
    let mut pat = Client::new(&app);
    pat.signup("Pat", "pat@example.com").await;
    let pats = pat.post("/lists", &[("title", "Pat's")]).await;
    let pats = id_from_location(&pats.location.unwrap(), "/lists/");
    let b = format!("{host}/same-b.png");
    pat.post(
        &format!("/lists/{pats}/items"),
        &[("title", "Mug"), ("image_url", &b)],
    )
    .await;
    assert_eq!(
        wishful_thinking::images::store_pending(&state)
            .await
            .unwrap(),
        1
    );
    let mut sam = Client::new(&app);
    sam.signup("Sam", "sam@example.com").await;
    let sams = sam.post("/lists", &[("title", "Sam's")]).await;
    let sams = id_from_location(&sams.location.unwrap(), "/lists/");
    let a = format!("{host}/same-a.png");
    sam.post(
        &format!("/lists/{sams}/items"),
        &[("title", "Mug"), ("image_url", &a)],
    )
    .await;
    assert_eq!(
        wishful_thinking::images::store_pending(&state)
            .await
            .unwrap(),
        1
    );
    let pats_card = stored_image_path(&pat.get(&format!("/lists/{pats}")).await.body).unwrap();
    let sams_card = stored_image_path(&sam.get(&format!("/lists/{sams}")).await.body).unwrap();
    assert_eq!(pats_card, sams_card, "same bytes, stored once");
    let key = pats_card.split('/').nth(2).unwrap().to_string();

    // Pat's address now serves something else, and a size goes missing, so the picture is
    // downloaded again. Nobody's viewers are sent to Pat's address, nobody's wish moves to what
    // it serves now, and the lost size comes back from Sam's address, which still has it.
    SAME_B_CHANGED.store(true, std::sync::atomic::Ordering::SeqCst);
    state.storage.delete(&format!("{key}-thumb")).await.unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/images/{key}/thumb"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get(header::LOCATION).is_none());
    wishful_thinking::images::store_pending(&state)
        .await
        .unwrap();
    for (client, list) in [(&mut pat, pats), (&mut sam, sams)] {
        let now = stored_image_path(&client.get(&format!("/lists/{list}")).await.body);
        assert_eq!(now.as_deref(), Some(sams_card.as_str()));
    }
    // And Sam's picture got its lost size back from Sam's own address.
    assert!(state
        .storage
        .get(&format!("{key}-thumb"))
        .await
        .unwrap()
        .is_some());
}

/// Fill a list with filler wishes, straight in the database, until it holds `total`.
async fn fill_list(state: &AppState, list_id: i64, total: i64) {
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
         INSERT INTO items (wishlist_id, title) SELECT ?1, 'Filler ' || i FROM n
          WHERE i > (SELECT COUNT(*) FROM items WHERE wishlist_id = ?1)",
    )
    .bind(list_id)
    .bind(total)
    .execute(&state.db)
    .await
    .unwrap();
}

async fn wishes_on(state: &AppState, list_id: i64) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM items WHERE wishlist_id = ?")
        .bind(list_id)
        .fetch_one(&state.db)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_list_holds_at_most_200_wishes_however_they_arrive() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    let (_owner, mut mom, shared_list, shared_item) = family_with_item(&app).await;
    let r = mom.post("/lists", &[("title", "Mom's wishes")]).await;
    let full = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    let r = mom.post("/lists", &[("title", "Spare")]).await;
    let spare = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    fill_list(&state, full, 199).await;

    // The 200th wish fits; the 201st doesn't, and the form keeps what was typed.
    let add = format!("/lists/{full}/items");
    let r = mom.post(&add, &[("title", "Kite")]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let r = mom
        .post(&add, &[("title", "Yo-yo"), ("notes", "red")])
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("already has 200 open wishes"), "{}", r.body);
    assert!(r.body.contains("Yo-yo") && r.body.contains("red"));
    assert_eq!(wishes_on(&state, full).await, 200);

    // Copying, moving and saving into a full list are refused too.
    let r = mom
        .post(&format!("/lists/{spare}/items"), &[("title", "Ball")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let ball = item_ids(&mom.get(&format!("/lists/{spare}")).await.body)[0];
    for mode in ["copy", "move"] {
        mom.post(
            &format!("/items/{ball}/copy"),
            &[("target_list", &full.to_string()), ("mode", mode)],
        )
        .await;
        let page = mom.get(&format!("/lists/{spare}")).await.body;
        assert!(page.contains("already has 200 open wishes"), "{mode}");
    }
    let r = mom
        .post(
            &format!("/items/{shared_item}/save"),
            &[("target_list", &full.to_string())],
        )
        .await;
    let page = mom.get(r.location.as_deref().unwrap()).await.body;
    assert!(page.contains("already has 200 open wishes"));
    assert_eq!(wishes_on(&state, full).await, 200);
    assert_eq!(wishes_on(&state, spare).await, 1, "the ball stayed put");
    assert!(item_ids(&mom.get(&format!("/lists/{shared_list}")).await.body).contains(&shared_item));

    // Removing one makes room again.
    let first = item_ids(&mom.get(&format!("/lists/{full}")).await.body)[0];
    mom.post(&format!("/items/{first}/delete"), &[]).await;
    let r = mom.post(&add, &[("title", "Yo-yo")]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(wishes_on(&state, full).await, 200);

    // So does marking one received: received wishes don't count, so a list kept for years never
    // fills up with old gifts.
    let got = item_ids(&mom.get(&format!("/lists/{full}")).await.body)[0];
    mom.post(&format!("/items/{got}/received"), &[]).await;
    let r = mom.post(&add, &[("title", "Top")]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(wishes_on(&state, full).await, 201);
    // A received wish can be moved into a full list, since it doesn't take up room...
    let r = mom
        .post(&format!("/lists/{spare}/items"), &[("title", "Old bike")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let bike = item_ids(&mom.get(&format!("/lists/{spare}")).await.body)[0];
    mom.post(&format!("/items/{bike}/received"), &[]).await;
    mom.post(
        &format!("/items/{bike}/copy"),
        &[("target_list", &full.to_string()), ("mode", "move")],
    )
    .await;
    assert_eq!(wishes_on(&state, full).await, 202);
    // ...but putting one back on a full list needs room.
    mom.post(&format!("/items/{got}/received"), &[]).await;
    let page = mom.get(&format!("/lists/{full}")).await.body;
    assert!(page.contains("already has 200 open wishes"));
    let still: bool = sqlx::query_scalar("SELECT received FROM items WHERE id = ?")
        .bind(got)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert!(still, "stays received");
}

#[tokio::test]
async fn an_amazon_import_stops_when_the_list_is_full() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    let amazon = fake_amazon().await;
    let mut c = Client::new(&app);
    c.signup("Sam", "sam@example.com").await;
    let list = c.post("/lists", &[("title", "Wishes")]).await;
    let list_id = id_from_location(&list.location.unwrap(), "/lists/");
    fill_list(&state, list_id, 199).await;
    let r = c
        .post(
            &format!("/lists/{list_id}/import"),
            &[("url", &format!("{amazon}/hz/wishlist/ls/L1"))],
        )
        .await;
    let page = c.get(r.location.as_deref().unwrap()).await.body;
    assert!(page.contains("Added 1 wish from Amazon."), "{page}");
    assert!(page.contains("Left out 1: a list can hold 200 wishes."));
    // The one kept is the one at the top of the Amazon list.
    assert!(page.contains("Kite") && !page.contains("Yo-yo"));
    assert_eq!(wishes_on(&state, list_id).await, 200);
}

#[tokio::test]
async fn one_person_can_own_at_most_50_lists() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    let mut c = Client::new(&app);
    c.signup("Sam", "sam@example.com").await;
    for n in 1..=49 {
        let r = c.post("/lists", &[("title", &format!("List {n}"))]).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER);
    }
    let r = c.post("/lists", &[("title", "List 50")]).await;
    let fiftieth = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    let r = c.post("/lists", &[("title", "One too many")]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(
        r.body.contains("already have 50 active lists"),
        "{}",
        r.body
    );
    assert!(
        r.body.contains("One too many"),
        "the form keeps what was typed"
    );

    // Archived lists don't count, so archiving one makes room...
    c.post(&format!("/lists/{fiftieth}/archive"), &[]).await;
    let r = c.post("/lists", &[("title", "Room now")]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let room_now = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    // ...and restoring it needs room again.
    c.post(&format!("/lists/{fiftieth}/archive"), &[]).await;
    let page = c.get(&format!("/lists/{fiftieth}")).await.body;
    assert!(page.contains("already have 50 active lists"), "{page}");
    let archived: bool = sqlx::query_scalar("SELECT archived FROM wishlists WHERE id = ?")
        .bind(fiftieth)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert!(archived, "stays archived");
    let owned: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wishlists")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(owned, 51);

    // Someone else isn't affected, and deleting one makes room.
    let mut pat = Client::new(&app);
    pat.signup("Pat", "pat@example.com").await;
    assert_eq!(
        pat.post("/lists", &[("title", "Pat's")]).await.status,
        StatusCode::SEE_OTHER
    );
    c.post(&format!("/lists/{room_now}/delete"), &[]).await;
    assert_eq!(
        c.post("/lists", &[("title", "Room again")]).await.status,
        StatusCode::SEE_OTHER
    );
}

#[tokio::test]
async fn admins_can_see_and_act_for_any_account() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    let mut admin = Client::new(&app);
    admin.signup("Ada Admin", "ada@example.com").await;
    let mut sam = Client::new(&app);
    sam.signup("Sam Smith", "sam@example.com").await;
    let r = sam.post("/lists", &[("title", "Sam's Birthday")]).await;
    let list_id = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    sam.post(&format!("/lists/{list_id}/public"), &[("action", "enable")])
        .await;
    let sam_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE email = 'sam@example.com'")
        .fetch_one(&state.db)
        .await
        .unwrap();

    // Until the flag is set by hand, the admin pages don't exist for anyone.
    assert_eq!(admin.get("/admin").await.status, StatusCode::NOT_FOUND);
    assert!(!admin.get("/").await.body.contains("href=\"/admin\""));
    let r = admin
        .post(&format!("/admin/users/{sam_id}/act"), &[("next", "/")])
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(
        Client::new(&app).get("/admin").await.status,
        StatusCode::SEE_OTHER
    );
    // Profile edits can't make someone an admin.
    admin
        .post(
            "/account",
            &[
                ("display_name", "Ada Admin"),
                ("email", "ada@example.com"),
                ("is_admin", "1"),
            ],
        )
        .await;
    assert_eq!(admin.get("/admin").await.status, StatusCode::NOT_FOUND);

    sqlx::query("UPDATE users SET is_admin = 1 WHERE email = 'ada@example.com'")
        .execute(&state.db)
        .await
        .unwrap();
    let page = admin.get("/admin").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("Sam Smith") && page.body.contains("sam@example.com"));
    assert!(admin.get("/admin?q=SAM").await.body.contains("Sam Smith"));
    assert!(!admin
        .get("/admin?q=nobody")
        .await
        .body
        .contains("Sam Smith"));
    let detail = admin.get(&format!("/admin/users/{sam_id}")).await.body;
    assert!(detail.contains("Sam&#x27;s Birthday") || detail.contains("Sam's Birthday"));
    assert!(
        detail.contains("http://wishful.test/p/"),
        "public link shown"
    );
    // Non-admins still can't.
    assert_eq!(sam.get("/admin").await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        sam.get(&format!("/admin/users/{sam_id}")).await.status,
        StatusCode::NOT_FOUND
    );

    // Acting as Sam: their pages, their actions.
    let r = admin
        .post(
            &format!("/admin/users/{sam_id}/act"),
            &[("next", &format!("/lists/{list_id}"))],
        )
        .await;
    assert_eq!(
        r.location.as_deref(),
        Some(format!("/lists/{list_id}").as_str())
    );
    let page = admin.get(&format!("/lists/{list_id}")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("you&#x27;re acting as") || page.body.contains("you're acting as"));
    let r = admin
        .post(
            &format!("/lists/{list_id}/items"),
            &[("title", "Kite"), ("priority", "2"), ("quantity", "1")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(sam
        .get(&format!("/lists/{list_id}"))
        .await
        .body
        .contains("Kite"));
    let item_id: i64 = sqlx::query_scalar("SELECT id FROM items WHERE title = 'Kite'")
        .fetch_one(&state.db)
        .await
        .unwrap();
    admin
        .post(
            &format!("/items/{item_id}/edit"),
            &[("title", "Red kite"), ("priority", "1"), ("quantity", "2")],
        )
        .await;
    assert!(sam
        .get(&format!("/lists/{list_id}"))
        .await
        .body
        .contains("Red kite"));
    admin
        .post(
            "/account",
            &[
                ("display_name", "Samuel Smith"),
                ("email", "sam@example.com"),
            ],
        )
        .await;
    assert!(sam.get("/account").await.body.contains("Samuel Smith"));
    // The admin's own account is untouched.
    let ada: String =
        sqlx::query_scalar("SELECT display_name FROM users WHERE email = 'ada@example.com'")
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(ada, "Ada Admin");
    admin.post(&format!("/items/{item_id}/delete"), &[]).await;
    assert!(!sam
        .get(&format!("/lists/{list_id}"))
        .await
        .body
        .contains("Red kite"));

    // Taking the flag away ends acting at once.
    sqlx::query("UPDATE users SET is_admin = 0 WHERE email = 'ada@example.com'")
        .execute(&state.db)
        .await
        .unwrap();
    assert!(admin.get("/").await.body.contains("Ada Admin"));
    assert_eq!(
        admin.get(&format!("/lists/{list_id}")).await.status,
        StatusCode::NOT_FOUND
    );
    sqlx::query("UPDATE users SET is_admin = 1 WHERE email = 'ada@example.com'")
        .execute(&state.db)
        .await
        .unwrap();

    // Stopping goes back to the admin page for Sam.
    admin
        .post(&format!("/admin/users/{sam_id}/act"), &[("next", "/")])
        .await;
    let r = admin.post("/admin/stop", &[]).await;
    assert_eq!(
        r.location.as_deref(),
        Some(format!("/admin/users/{sam_id}").as_str())
    );
    assert!(admin.get("/").await.body.contains("Ada Admin"));

    // Reset password shows a new one once and signs Sam out; the admin stays signed in.
    let r = admin
        .post(&format!("/admin/users/{sam_id}/reset-password"), &[])
        .await;
    assert_eq!(
        r.location,
        Some(format!("/admin/users/{sam_id}")),
        "redirects, so a reload can't reset it again"
    );
    let shown = admin.get(&format!("/admin/users/{sam_id}")).await.body;
    assert!(shown.contains("New password for sam@example.com"));
    assert!(
        !admin
            .get(&format!("/admin/users/{sam_id}"))
            .await
            .body
            .contains("New password for"),
        "shown once"
    );
    assert!(sam.get("/").await.body.contains("Start a wish list"));
    assert!(admin.get("/").await.body.contains("Ada Admin"));
    let mut sam = Client::new(&app);
    sam.post(
        "/login",
        &[("email", "sam@example.com"), ("password", "correct horse")],
    )
    .await;
    let r = admin
        .post(&format!("/admin/users/{sam_id}/sign-out"), &[])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    // Admins can't lock themselves out from here.
    let ada_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE email = 'ada@example.com'")
        .fetch_one(&state.db)
        .await
        .unwrap();
    let r = admin
        .post(&format!("/admin/users/{ada_id}/sign-out"), &[])
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(admin.get("/").await.body.contains("Ada Admin"));
}

async fn make_admin(state: &AppState, email: &str) -> i64 {
    sqlx::query_scalar("UPDATE users SET is_admin = 1 WHERE email = ? RETURNING id")
        .bind(email)
        .fetch_one(&state.db)
        .await
        .unwrap()
}

#[tokio::test]
async fn acting_admins_keep_their_own_surprises() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    // Grandpa Joe is the admin; Mom reserves a gift on his list and buys it.
    let (mut joe, mut mom, list_id, item_id) = family_with_item(&app).await;
    mom.post(
        &format!("/items/{item_id}/claim"),
        &[("reveal_month", &month_from_now(12))],
    )
    .await;
    let claim = claim_id(&mom.get("/reservations").await.body);
    mom.post(&format!("/claims/{claim}/purchased"), &[]).await;
    make_admin(&state, "joe@example.com").await;
    let mom_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE email = 'mom@example.com'")
        .fetch_one(&state.db)
        .await
        .unwrap();

    let detail = joe.get(&format!("/admin/users/{mom_id}")).await.body;
    assert!(!detail.contains("Fishing rod"), "{detail}");
    assert!(detail.contains("could be a surprise for you"));

    joe.post(&format!("/admin/users/{mom_id}/act"), &[("next", "/")])
        .await;
    let list = joe.get(&format!("/lists/{list_id}")).await.body;
    assert!(list.contains("Fishing rod"));
    assert!(!list.contains("Reserved by"), "{list}");
    assert!(
        !list.contains(&format!("/claims/{claim}/")),
        "her reservation stays hidden"
    );
    // Not even by posting a reservation by hand.
    let r = joe
        .post(
            &format!("/items/{item_id}/claim"),
            &[("reveal_month", &month_from_now(12))],
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let shopping = joe.get("/reservations").await.body;
    assert!(!shopping.contains("Fishing rod"), "{shopping}");
    assert!(shopping.contains("could be a surprise for you"));
    let history = joe.get("/history").await.body;
    assert!(!history.contains("Fishing rod"), "{history}");
    assert!(history.contains("could be a surprise for you"));
    // Mom herself still sees it all.
    assert!(mom.get("/reservations").await.body.contains("Fishing rod"));
    assert!(mom.get("/history").await.body.contains("Fishing rod"));

    // Acting as the list's owner can't be used to uncover them.
    joe.post("/admin/stop", &[]).await;
    let mut kid = Client::new(&app);
    kid.signup("Kid", "kid@example.com").await;
    let kid_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE email = 'kid@example.com'")
        .fetch_one(&state.db)
        .await
        .unwrap();
    let joe_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE email = 'joe@example.com'")
        .fetch_one(&state.db)
        .await
        .unwrap();
    let r = kid.post("/lists", &[("title", "Kid's list")]).await;
    let kid_list = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    sqlx::query(
        "INSERT INTO wishlist_managers (wishlist_id, user_id, sees_claims) VALUES (?, ?, 0)",
    )
    .bind(kid_list)
    .bind(joe_id)
    .execute(&state.db)
    .await
    .unwrap();
    joe.post(&format!("/admin/users/{kid_id}/act"), &[]).await;
    for (path, form) in [
        (
            format!("/lists/{kid_list}/managers/{joe_id}/claims"),
            vec![("sees_claims", "1")],
        ),
        (
            format!("/lists/{kid_list}/managers/{joe_id}/remove"),
            vec![],
        ),
    ] {
        let r = joe.post(&path, &form).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{path}");
    }
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT sees_claims = 0 FROM wishlist_managers WHERE wishlist_id = ? AND user_id = ?"
    )
    .bind(kid_list)
    .bind(joe_id)
    .fetch_one(&state.db)
    .await
    .unwrap());
    joe.post("/admin/stop", &[]).await;

    // Once the wish is deleted the reservation goes, but the gift stays hidden from Joe.
    joe.post(&format!("/items/{item_id}/delete"), &[]).await;
    joe.post(&format!("/admin/users/{mom_id}/act"), &[]).await;
    let history = joe.get("/history").await.body;
    assert!(!history.contains("Fishing rod"), "{history}");
    // And from a list that's gone, where it can't be checked.
    joe.post("/admin/stop", &[]).await;
    joe.post(&format!("/lists/{list_id}/delete"), &[]).await;
    joe.post(&format!("/admin/users/{mom_id}/act"), &[]).await;
    assert!(!joe.get("/history").await.body.contains("Fishing rod"));
    assert!(mom.get("/history").await.body.contains("Fishing rod"));
    // Even once SQLite hands the deleted list's id to a new list Joe doesn't manage.
    let r = mom.post("/lists", &[("title", "Mom's list")]).await;
    let reused = id_from_location(r.location.as_deref().unwrap(), "/lists/");
    // (A real reuse comes later; here both lists may share a creation second.)
    sqlx::query("UPDATE wishlists SET id = ?, created_at = '2099-01-01 00:00:00' WHERE id = ?")
        .bind(list_id)
        .bind(reused)
        .execute(&state.db)
        .await
        .unwrap();
    assert!(!joe.get("/history").await.body.contains("Fishing rod"));
}

#[tokio::test]
async fn a_stale_tab_cannot_act_as_the_wrong_person() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    let mut admin = Client::new(&app);
    admin.signup("Ada Admin", "ada@example.com").await;
    let ada_id = make_admin(&state, "ada@example.com").await;
    let mut sam = Client::new(&app);
    sam.signup("Sam Smith", "sam@example.com").await;
    let mut bob = Client::new(&app);
    bob.signup("Bob Jones", "bob@example.com").await;
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM users WHERE email IN ('sam@example.com', 'bob@example.com') ORDER BY email DESC",
    )
    .fetch_all(&state.db)
    .await
    .unwrap();
    let (sam_id, bob_id) = (ids[0], ids[1]);

    // Pages say whose they are, for app.js to send back.
    admin.post(&format!("/admin/users/{sam_id}/act"), &[]).await;
    assert!(admin
        .get("/")
        .await
        .body
        .contains(&format!("data-as=\"{sam_id}\"")));
    assert!(!sam.get("/").await.body.contains("data-as="));

    // A tab opened as Sam, after switching to Bob in another one.
    admin.post(&format!("/admin/users/{bob_id}/act"), &[]).await;
    let r = admin
        .post(&format!("/lists?wt_as={sam_id}"), &[("title", "Oops")])
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("reload the page"));
    // A tab opened as the admin themselves.
    let r = admin
        .post(&format!("/lists?wt_as={ada_id}"), &[("title", "Oops")])
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let none: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wishlists")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(none, 0);
    // The right tab works.
    let r = admin
        .post(
            &format!("/lists?wt_as={bob_id}"),
            &[("title", "Bob's list")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let owner: i64 = sqlx::query_scalar("SELECT owner_id FROM wishlists")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(owner, bob_id);

    // Losing the flag forgets who they were acting as, so it can't come back later, even
    // with no request in between.
    sqlx::query("UPDATE users SET is_admin = 0 WHERE id = ?")
        .bind(ada_id)
        .execute(&state.db)
        .await
        .unwrap();
    make_admin(&state, "ada@example.com").await;
    let home = admin.get("/").await.body;
    assert!(
        home.contains("Ada Admin") && !home.contains("acting as"),
        "{home}"
    );
}

/// The link in an email body that starts with this path.
fn link_in(body: &str, path: &str) -> String {
    let start = body.find(&format!("http://wishful.test{path}")).expect("link in email");
    body[start + "http://wishful.test".len()..]
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn forgotten_password_is_reset_by_email() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    let mut c = Client::new(&app);
    c.signup("Sarah Lee", "sarah@example.com").await;
    let mut other_device = Client::new(&app);
    other_device
        .post(
            "/login",
            &[("email", "sarah@example.com"), ("password", "correct horse")],
        )
        .await;
    c.post("/logout", &[]).await;
    assert!(c.get("/login").await.body.contains("/forgot"));

    // An unknown address gets the same answer, and no email.
    let r = c.post("/forgot", &[("email", "nobody@example.com")]).await;
    assert!(r.body.contains("we&#x27;ve emailed") || r.body.contains("we've emailed"));
    assert!(state.mailer.sent().is_empty());

    let r = c.post("/forgot", &[("email", " Sarah@Example.com ")]).await;
    assert!(r.body.contains("emailed it a link"));
    let sent = state.mailer.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, "sarah@example.com");
    let link = link_in(&sent[0].body, "/reset/");

    // Asking again straight away doesn't send another.
    c.post("/forgot", &[("email", "sarah@example.com")]).await;
    assert_eq!(state.mailer.sent().len(), 1);

    assert!(c.get(&link).await.body.contains("Choose a new password"));
    let short = c.post(&link, &[("password", "short")]).await;
    assert!(short.body.contains("at least 8 characters"));
    let done = c.post(&link, &[("password", "new battery staple")]).await;
    assert_eq!(done.location.as_deref(), Some("/"));
    assert!(c.get("/").await.body.contains("Hi Sarah Lee"));

    // Other sessions are signed out, the old password is gone, and the link is spent.
    assert!(other_device.get("/").await.body.contains("Start a wish list"));
    let old = other_device
        .post(
            "/login",
            &[("email", "sarah@example.com"), ("password", "correct horse")],
        )
        .await;
    assert_eq!(old.status, StatusCode::OK);
    let new = other_device
        .post(
            "/login",
            &[("email", "sarah@example.com"), ("password", "new battery staple")],
        )
        .await;
    assert_eq!(new.status, StatusCode::SEE_OTHER);
    assert!(Client::new(&app).get(&link).await.body.contains("expired"));
    let again = Client::new(&app)
        .post(&link, &[("password", "another password")])
        .await;
    assert!(again.body.contains("expired"));
    assert_eq!(again.location, None);
}

#[tokio::test]
async fn invites_can_be_emailed() {
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    let mut a = Client::new(&app);
    a.signup("Ann", "ann@example.com").await;
    let r = a.post("/families", &[("name", "The Lees")]).await;
    let fid = id_from_location(r.location.as_deref().unwrap(), "/families/");
    assert!(a.get(&format!("/families/{fid}")).await.body.contains("Email it to"));

    let bad = a
        .post(
            &format!("/families/{fid}/invites"),
            &[("expires_days", "7"), ("max_uses", "1"), ("email", "not an address")],
        )
        .await;
    assert!(bad.location.is_some());
    assert!(state.mailer.sent().is_empty());

    a.post(
        &format!("/families/{fid}/invites"),
        &[("expires_days", "7"), ("max_uses", "1"), ("email", "bob@example.com")],
    )
    .await;
    let sent = state.mailer.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, "bob@example.com");
    assert!(sent[0].subject.contains("Ann invited you to The Lees"));
    assert_eq!(sent[0].reply_to.as_ref().unwrap().email.to_string(), "ann@example.com");
    assert!(sent[0].body.contains("7 days"));
    let page = a.get(&format!("/families/{fid}")).await.body;
    assert!(page.contains("emailed to bob@example.com"));

    let join = link_in(&sent[0].body, "/join/");
    let mut b = Client::new(&app);
    b.signup("Bob", "bob@example.com").await;
    b.post(&join, &[]).await;
    assert_eq!(b.get(&format!("/families/{fid}")).await.status, StatusCode::OK);
}

#[tokio::test]
async fn without_email_its_features_are_hidden() {
    let config = Config {
        mail: wishful_thinking::mail::MailConfig::Off,
        ..Config::for_tests()
    };
    let app = app(AppState::new(config).await.unwrap());
    let mut c = Client::new(&app);
    assert!(!c.get("/login").await.body.contains("/forgot"));
    assert_eq!(c.get("/forgot").await.status, StatusCode::NOT_FOUND);
    c.signup("Ann", "ann@example.com").await;
    let r = c.post("/families", &[("name", "Fam")]).await;
    let fid = id_from_location(r.location.as_deref().unwrap(), "/families/");
    assert!(!c.get(&format!("/families/{fid}")).await.body.contains("Email it to"));
}

#[tokio::test]
async fn email_limits_survive_deleting_things() {
    use wishful_thinking::mail::{allow, Kind, Refused};
    let state = AppState::new(Config::for_tests()).await.unwrap();
    let app = app(state.clone());
    let mut a = Client::new(&app);
    a.signup("Ann", "ann@example.com").await;

    // Emailing an address again straight away is refused, even from a different family that
    // has since been deleted.
    let r = a.post("/families", &[("name", "One")]).await;
    let one = id_from_location(r.location.as_deref().unwrap(), "/families/");
    a.post(&format!("/families/{one}/invites"), &[("email", "bob@example.com")])
        .await;
    a.post(&format!("/families/{one}/delete"), &[]).await;
    let r = a.post("/families", &[("name", "Two")]).await;
    let two = id_from_location(r.location.as_deref().unwrap(), "/families/");
    a.post(&format!("/families/{two}/invites"), &[("email", "BOB@example.com")])
        .await;
    assert_eq!(state.mailer.sent().len(), 1);
    assert!(!a.get(&format!("/families/{two}")).await.body.contains("emailed to"));

    // Invites to an address don't stop it getting a reset link; a second link straight away
    // isn't sent.
    let mut b = Client::new(&app);
    b.signup("Bob", "bob@example.com").await;
    b.post("/logout", &[]).await;
    b.post("/forgot", &[("email", "bob@example.com")]).await;
    assert_eq!(state.mailer.sent().len(), 2);
    b.post("/forgot", &[("email", "bob@example.com")]).await;
    assert_eq!(state.mailer.sent().len(), 2);

    // Someone who isn't in the family can't use up anyone's limits.
    let mut c = Client::new(&app);
    c.signup("Cy", "cy@example.com").await;
    let r = c
        .post(&format!("/families/{two}/invites"), &[("email", "carol@example.com")])
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let logged: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM email_log")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(logged, 2);

    // The whole site has a daily limit, whoever sends and to whoever (two sent so far, one an
    // invite). Invites stop at 80% of it, leaving room for reset links.
    let db = &state.db;
    assert_eq!(
        allow(db, 3, Kind::Invite, Some(7), "x@example.com").await.unwrap(),
        Ok(())
    );
    assert_eq!(
        allow(db, 3, Kind::Invite, Some(7), "y@example.com").await.unwrap(),
        Err(Refused::SiteLimit)
    );
    assert_eq!(allow(db, 4, Kind::Reset, None, "y@example.com").await.unwrap(), Ok(()));
    assert_eq!(
        allow(db, 4, Kind::Reset, None, "z@example.com").await.unwrap(),
        Err(Refused::SiteLimit)
    );
    // And one person can only send so many invites.
    for i in 0..20 {
        let to = format!("p{i}@example.com");
        assert_eq!(allow(db, 1000, Kind::Invite, Some(9), &to).await.unwrap(), Ok(()));
    }
    assert_eq!(
        allow(db, 1000, Kind::Invite, Some(9), "q@example.com").await.unwrap(),
        Err(Refused::SenderLimit)
    );
}

#[tokio::test]
async fn bad_mail_settings_turn_email_off_instead_of_stopping_the_site() {
    use wishful_thinking::mail::{MailConfig, SmtpConfig};
    let smtp = SmtpConfig {
        host: "mail.example.com".into(),
        port: 465,
        user: "wishes".into(),
        password: "secret".into(),
        from: "Wishful Thinking".into(), // no address
        daily_limit: 100,
    };
    let state = AppState::new(Config {
        mail: MailConfig::Smtp(smtp.clone()),
        ..Config::for_tests()
    })
    .await
    .unwrap();
    assert!(!state.mailer.enabled());
    // Nor is email sent with links built from the Host header.
    let state = AppState::new(Config {
        mail: MailConfig::Smtp(SmtpConfig {
            from: "wishes@example.com".into(),
            ..smtp
        }),
        base_url: None,
        ..Config::for_tests()
    })
    .await
    .unwrap();
    assert!(!state.mailer.enabled());
}

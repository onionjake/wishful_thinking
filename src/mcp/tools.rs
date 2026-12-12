//! The tools agents can call. Each one checks who's calling, goes through [`crate::service`],
//! and answers with structured content plus a Markdown summary. Problems the agent can fix
//! (bad input, not allowed, list full) come back as tool errors (`isError`) with a message
//! saying what to do; only protocol problems are JSON-RPC errors.

use rmcp::handler::server::common::schema_for_output;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::*;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::out::*;
use super::{ui, Caller, Wishful};
use crate::db;
use crate::error::AppError;
use crate::importer::price;
use crate::service::items::{self, ItemInput, Received, Saved};
use crate::service::lists::{self, ListInput, PublicLink, Sort};
use crate::service::reservations::{self, Quantity};
use crate::service::families;
use crate::util;

type Parts = axum::http::request::Parts;
type ToolResult = Result<CallToolResult, String>;

pub fn is_read_only(tool: &Tool) -> bool {
    tool.annotations
        .as_ref()
        .and_then(|a| a.read_only_hint)
        .unwrap_or(false)
}

fn caller(parts: &Parts) -> Result<&Caller, String> {
    parts
        .extensions
        .get::<Caller>()
        .ok_or_else(|| "Not signed in.".to_string())
}

/// The caller, if their connection may make changes.
fn writer(parts: &Parts) -> Result<&Caller, String> {
    let c = caller(parts)?;
    if !c.can_write {
        return Err("This connection is read-only: it was approved to look at wish lists, not change them. Ask the person to reconnect the app and allow changes.".into());
    }
    Ok(c)
}

/// Turn a service error into a message the agent can act on. `what` names the thing the ids
/// pointed at; `forbidden` says who may do this.
fn fail(e: AppError, what: &str, forbidden: &str) -> String {
    match e {
        AppError::NotFound => format!(
            "There's no {what} with that id that this person can see. Ids come from get_overview, view_list and get_shopping_list."
        ),
        AppError::Forbidden => forbidden.to_string(),
        AppError::BadRequest(m) => m,
        AppError::LoginRequired(_) => "Not signed in.".into(),
        other => {
            tracing::error!(error = %other, "MCP tool failed");
            "Something went wrong on the Wishful Thinking server. Try again in a moment.".into()
        }
    }
}

/// A reservation that isn't the caller's reads exactly like one that doesn't exist.
fn fail_reservation(e: AppError) -> String {
    match e {
        AppError::NotFound | AppError::Forbidden => ONLY_YOURS.to_string(),
        other => fail(other, "reservation", ONLY_YOURS),
    }
}

const ONLY_MANAGERS: &str = "Only the list's owner and co-managers can change it or its wishes.";
const ONLY_OWNER: &str = "Only the list's owner can do that.";
/// The same answer whether the reservation exists or not: someone else's ids say nothing.
const ONLY_YOURS: &str = "There's no reservation of yours with that id. Your reservation ids are in get_shopping_list.";

/// A tool result: the summary is what the model reads; `value` is the structured content,
/// matching the tool's output schema.
fn ok<T: Serialize>(summary: impl Into<String>, value: &T) -> ToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(summary.into())]);
    result.structured_content = Some(serde_json::to_value(value).map_err(|e| e.to_string())?);
    Ok(result)
}

fn done(d: Done) -> ToolResult {
    ok(d.message.clone(), &d)
}

// ---------------------------------------------------------------- parameters

#[derive(Deserialize, JsonSchema)]
pub struct NoArgs {}

#[derive(Deserialize, JsonSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum SortBy {
    /// Most wanted first (the default).
    Priority,
    /// Cheapest first.
    Price,
    /// Most expensive first.
    PriceDesc,
    /// Most recently added first.
    Newest,
}

#[derive(Deserialize, JsonSchema)]
pub struct ViewListArgs {
    pub list_id: i64,
    pub sort: Option<SortBy>,
    /// Also list wishes already received. Default false.
    #[serde(default)]
    pub include_received: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct HistoryArgs {
    /// Words to look for in the gift, the recipient or the occasion. Leave out for everything.
    pub query: Option<String>,
    /// At most this many (default 50, up to 200).
    pub limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct FamilyArgs {
    pub family_id: i64,
}

#[derive(Deserialize, JsonSchema)]
pub struct UrlArgs {
    /// A product page, e.g. https://www.example.com/products/robot-kit
    pub url: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateListArgs {
    /// e.g. "Christmas 2026" or "Maya's birthday". Up to 100 characters.
    pub title: String,
    /// Who the wishes are for, when it's not the person themselves (e.g. a child).
    pub recipient_name: Option<String>,
    /// Notes for gift-givers: sizes, favourite colours…
    pub description: Option<String>,
    /// The occasion, YYYY-MM-DD.
    pub event_date: Option<String>,
    /// Families to share it with (family_id from get_overview). Their members can see it and
    /// reserve gifts.
    #[serde(default)]
    pub share_with_family_ids: Vec<i64>,
    /// Let the owner see what's been reserved. Leave false for a list of their own wishes, so
    /// gifts stay a surprise; true for a list they run for someone else, like a young child.
    /// It can only be turned on when creating the list here; later only on the website.
    #[serde(default)]
    pub show_reservations_to_owner: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct UpdateListArgs {
    pub list_id: i64,
    /// Fields left out stay as they are; an empty string clears one.
    pub title: Option<String>,
    pub recipient_name: Option<String>,
    pub description: Option<String>,
    /// YYYY-MM-DD.
    pub event_date: Option<String>,
    /// Archive (true) to hide it from family members, or restore it (false).
    pub archived: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ListIdArgs {
    pub list_id: i64,
}

#[derive(Deserialize, JsonSchema)]
pub struct ShareListArgs {
    pub list_id: i64,
    /// Families to share it with, in addition to any it's shared with already.
    #[serde(default)]
    pub add_family_ids: Vec<i64>,
    /// Turn on the public link, so anyone with it can see the list and reserve without an
    /// account. An existing link stays the same.
    #[serde(default)]
    pub public_link: bool,
}

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PublicLinkChange {
    /// Leave the public link alone.
    Keep,
    /// Turn it off; the link stops working.
    Off,
    /// Replace it with a new link; the old one stops working.
    New,
}

#[derive(Deserialize, JsonSchema)]
pub struct UnshareListArgs {
    pub list_id: i64,
    /// Families to stop sharing it with.
    #[serde(default)]
    pub remove_family_ids: Vec<i64>,
    pub public_link: Option<PublicLinkChange>,
}

#[derive(Deserialize, JsonSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    MostWanted,
    WouldLove,
    NiceToHave,
}

impl Priority {
    fn level(self) -> i64 {
        match self {
            Priority::MostWanted => 1,
            Priority::WouldLove => 2,
            Priority::NiceToHave => 3,
        }
    }
}

/// A price: a number like 24.99, or text like "24,99".
#[derive(Deserialize, JsonSchema, Clone)]
#[serde(untagged)]
pub enum Amount {
    Number(f64),
    Text(String),
}

impl Amount {
    fn text(&self) -> String {
        match self {
            Amount::Number(n) => format!("{n:.2}"),
            Amount::Text(t) => t.clone(),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct AddWishArgs {
    pub list_id: i64,
    /// The product page. When given, its name, price, picture and store are looked up and
    /// fill in whatever you leave out.
    pub url: Option<String>,
    /// The wish's name. Needed unless `url` is given and its page names the product.
    pub title: Option<String>,
    pub price: Option<Amount>,
    /// Three-letter code, e.g. USD, EUR, GBP. Default USD or the store's.
    pub currency: Option<String>,
    /// Size, colour, or anything else a giver should know.
    pub notes: Option<String>,
    /// Default would_love.
    pub priority: Option<Priority>,
    /// How many they'd like (1–99). Default 1.
    pub quantity: Option<i64>,
    /// A picture's web address.
    pub image_url: Option<String>,
    pub store: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct UpdateWishArgs {
    pub wish_id: i64,
    /// Fields left out stay as they are; an empty string clears one.
    pub title: Option<String>,
    pub url: Option<String>,
    pub price: Option<Amount>,
    pub currency: Option<String>,
    pub notes: Option<String>,
    pub priority: Option<Priority>,
    pub quantity: Option<i64>,
    pub image_url: Option<String>,
    pub store: Option<String>,
    /// Mark it received (they have it now), or put it back on the list.
    pub received: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WishIdArgs {
    pub wish_id: i64,
}

#[derive(Deserialize, JsonSchema)]
pub struct WishToListArgs {
    pub wish_id: i64,
    /// One of the person's own lists (owned or co-managed).
    pub to_list_id: i64,
}

#[derive(Deserialize, JsonSchema)]
pub struct AmazonArgs {
    pub list_id: i64,
    /// The Amazon wish list's link (it must be public or shared by link).
    pub amazon_url: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReserveArgs {
    pub wish_id: i64,
    /// How many you're getting in all (default 1). Calling again with a different number
    /// changes your reservation rather than adding to it.
    pub quantity: Option<i64>,
    /// YYYY-MM. Needed when view_list says reveal_month_required: the month from which the
    /// recipient may see who gave it. At least two months out; the month after the occasion
    /// is a good choice.
    pub reveal_month: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct UpdateReservationArgs {
    pub reservation_id: i64,
    /// Mark it bought (it goes into the gift history) or not bought yet.
    pub bought: Option<bool>,
    /// YYYY-MM: when the recipient may see who gave it.
    pub reveal_month: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReservationIdArgs {
    pub reservation_id: i64,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateFamilyArgs {
    /// e.g. "The Smiths". Up to 80 characters.
    pub name: String,
    pub description: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct InviteArgs {
    pub family_id: i64,
    /// Stop working after this many days (up to 365). Leave out to never expire.
    pub expires_in_days: Option<i64>,
    /// Stop working after this many people join. Leave out for no limit.
    pub max_uses: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct JoinArgs {
    /// The invite link someone sent (https://…/join/…), or just its last part.
    pub invite: String,
}

/// Overlay what the agent gave onto a wish's current details. `Some("")` clears a field.
fn overlay(base: &mut Option<String>, new: Option<String>) {
    if let Some(v) = new {
        *base = Some(v);
    }
}

fn list_input(list: &db::Wishlist) -> ListInput {
    ListInput {
        title: list.title.clone(),
        recipient_name: list.recipient_name.clone(),
        description: list.description.clone(),
        event_date: list.event_date.clone(),
        show_claims_to_owner: list.show_claims_to_owner,
    }
}

// ---------------------------------------------------------------- tools

#[tool_router(vis = "pub(super)")]
impl Wishful {
    #[tool(
        title = "Overview",
        description = "Start here. The person's own lists, lists family members shared with them, their families, and how many gifts they still have to buy, with the ids other tools need.",
        output_schema = schema_for_output::<Overview>(),
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn get_overview(&self, Extension(parts): Extension<Parts>, Parameters(_): Parameters<NoArgs>) -> ToolResult {
        let c = caller(&parts)?;
        let f = |e: sqlx::Error| fail(e.into(), "account", "");
        let db = &self.state.db;
        let uid = c.actor.id();
        let your_lists = db::lists_managed_by(db, uid).await.map_err(f)?;
        let shared = db::lists_shared_with(db, uid).await.map_err(f)?;
        let fams = db::families_for_user(db, uid).await.map_err(f)?;
        let shopping = reservations::shopping_list(db, &c.actor)
            .await
            .map_err(|e| fail(e, "account", ""))?;
        let overview = Overview {
            you: c.actor.user.display_name.clone(),
            your_lists: your_lists.iter().map(|l| ListSummaryOut::from(l, &c.links)).collect(),
            shared_with_you: shared.iter().map(|l| ListSummaryOut::from(l, &c.links)).collect(),
            families: fams
                .into_iter()
                .map(|f| FamilyOut {
                    family_id: f.id,
                    name: one_line(&f.name),
                    your_role: f.role,
                    members: f.member_count,
                    lists: f.list_count,
                })
                .collect(),
            gifts_to_buy: shopping.to_buy.len(),
            still_to_spend: shopping.total_display(),
        };
        ok(overview.markdown(), &overview)
    }

    #[tool(
        title = "View a wish list",
        description = "One list's wishes with prices, links and notes. For gift-givers, also what's reserved, by whom, and what's still free to reserve; for the people a list is a surprise for, reservations stay hidden. Hosts that support MCP Apps show it as an interactive list.",
        output_schema = schema_for_output::<ListOut>(),
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        meta = ui::tool_meta()
    )]
    async fn view_list(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<ViewListArgs>) -> ToolResult {
        let c = caller(&parts)?;
        let sort = match a.sort {
            None | Some(SortBy::Priority) => Sort::Priority,
            Some(SortBy::Price) => Sort::Price,
            Some(SortBy::PriceDesc) => Sort::PriceDesc,
            Some(SortBy::Newest) => Sort::Newest,
        };
        let view = lists::view_for(&self.state.db, &c.actor, a.list_id, sort)
            .await
            .map_err(|e| fail(e, "list", ""))?;
        let mut out = ListOut::from(&view, &c.links, a.include_received);
        out.reserving.you_can_reserve &= c.can_write;
        ok(out.markdown(view.received.len()), &out)
    }

    #[tool(
        title = "Shopping list",
        description = "Every gift this person promised to get (their reservations), what's still to buy and what it comes to, and what they've marked bought. Hosts that support MCP Apps show it as an interactive checklist.",
        output_schema = schema_for_output::<ShoppingListOut>(),
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        meta = ui::tool_meta()
    )]
    async fn get_shopping_list(&self, Extension(parts): Extension<Parts>, Parameters(_): Parameters<NoArgs>) -> ToolResult {
        let c = caller(&parts)?;
        let list = reservations::shopping_list(&self.state.db, &c.actor)
            .await
            .map_err(|e| fail(e, "account", ""))?;
        let mut out = ShoppingListOut::from(&list, &c.links);
        out.can_mark_bought = c.can_write;
        ok(out.markdown(), &out)
    }

    #[tool(
        title = "Search gift history",
        description = "Gifts this person has bought for others over the years (from their reservations marked bought), newest first. Useful for \"what did I get Grandma last year?\".",
        output_schema = schema_for_output::<GiftHistoryOut>(),
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn search_gift_history(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<HistoryArgs>) -> ToolResult {
        let c = caller(&parts)?;
        let gifts = reservations::gift_history(&self.state.db, &c.actor)
            .await
            .map_err(|e| fail(e, "account", ""))?;
        let needle = util::non_empty(a.query.as_deref()).unwrap_or_default().to_lowercase();
        let mut matched: Vec<_> = gifts.iter().filter(|g| g.matches(&needle)).collect();
        matched.sort_by(|x, y| y.purchased_at.cmp(&x.purchased_at).then(y.id.cmp(&x.id)));
        let limit = a.limit.unwrap_or(50).clamp(1, 200);
        let out = GiftHistoryOut {
            matches: matched.len(),
            gifts: matched.iter().take(limit).map(|g| GiftOut::from(g)).collect(),
        };
        let mut s = format!("{} gifts found", out.matches);
        if out.matches > out.gifts.len() {
            s.push_str(&format!(" (showing the newest {}; narrow the query or raise limit)", out.gifts.len()));
        }
        s.push_str(":\n");
        for g in &out.gifts {
            s.push_str(&format!(
                "- {} — for {} ({}), bought {}{}\n",
                g.title,
                g.recipient,
                g.occasion,
                g.bought_on,
                g.price_each.as_ref().map(|p| format!(", {p}")).unwrap_or_default()
            ));
        }
        ok(s, &out)
    }

    #[tool(
        title = "View a family",
        description = "A family's members, the lists shared into it, and its invite links that still work.",
        output_schema = schema_for_output::<FamilyDetailOut>(),
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn get_family(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<FamilyArgs>) -> ToolResult {
        let c = caller(&parts)?;
        let db = &self.state.db;
        let f = |e: AppError| fail(e, "family", "");
        let family = families::member_family(db, a.family_id, c.actor.id()).await.map_err(f)?;
        let members = db::family_members(db, a.family_id).await.map_err(|e| f(e.into()))?;
        let lists = db::lists_in_family(db, a.family_id).await.map_err(|e| f(e.into()))?;
        let invites = families::open_invites(db, a.family_id).await.map_err(|e| f(e.into()))?;
        let out = FamilyDetailOut {
            family_id: family.id,
            name: one_line(&family.name),
            description: family.description,
            your_role: family.role,
            members: members
                .into_iter()
                .map(|m| MemberOut { name: one_line(&m.display_name), role: m.role })
                .collect(),
            lists: lists.iter().map(|l| ListSummaryOut::from(l, &c.links)).collect(),
            invite_links: invites
                .into_iter()
                .map(|i| InviteOut {
                    url: c.links.abs(&format!("/join/{}", i.token)),
                    expires: i.expires_at.map(|e| e.chars().take(10).collect()),
                    uses: i.uses,
                    max_uses: i.max_uses,
                    made_by: one_line(&i.created_by_name),
                })
                .collect(),
        };
        let mut s = format!("# {} (family_id {})\nYou're {}.\n\nMembers: {}\n\n## Lists\n", out.name, out.family_id, out.your_role,
            out.members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>().join(", "));
        for l in &out.lists {
            s.push_str(&format!("{} · by {}\n", l.line(), l.owner));
        }
        if !out.invite_links.is_empty() {
            s.push_str("\n## Invite links\n");
            for i in &out.invite_links {
                s.push_str(&format!("- {}\n", i.url));
            }
        }
        ok(s, &out)
    }

    #[tool(
        title = "Look up a product",
        description = "Read a product page and say what it is: name, price, currency, picture and store. Changes nothing; use it to check a link before add_wish (which can also look links up itself). Fetches the page from the store, so it can take several seconds; some stores block it.",
        output_schema = schema_for_output::<ProductOut>(),
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = true)
    )]
    async fn look_up_product(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<UrlArgs>) -> ToolResult {
        caller(&parts)?;
        let outcome = self.state.importer.import(&a.url).await.map_err(|e| e.to_string())?;
        let out = ProductOut::from(&outcome);
        let mut s = format!(
            "{}{}{}",
            out.title.as_deref().unwrap_or("(no product name found)"),
            out.price.as_ref().map(|p| format!(" · {p} {}", out.currency.as_deref().unwrap_or(""))).unwrap_or_default(),
            out.store.as_ref().map(|st| format!(" · {st}")).unwrap_or_default()
        );
        for w in &out.warnings {
            s.push_str(&format!("\nWarning: {w}"));
        }
        ok(s, &out)
    }

    // ------------------------------------------------------------ lists

    #[tool(
        title = "Create a list",
        description = "Make a new wish list owned by this person, optionally shared with their families.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false)
    )]
    async fn create_list(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<CreateListArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let input = ListInput {
            title: a.title,
            recipient_name: a.recipient_name,
            description: a.description,
            event_date: a.event_date,
            show_claims_to_owner: a.show_reservations_to_owner,
        };
        let id = lists::create(&self.state.db, &c.actor, input, &a.share_with_family_ids)
            .await
            .map_err(|e| fail(e, "family", ""))?;
        let list = db::get_list(&self.state.db, id).await.map_err(|e| fail(e.into(), "list", ""))?;
        let title = list.map(|l| l.title).unwrap_or_default();
        done(Done {
            message: format!("Created “{title}” (list_id {id}). Add wishes with add_wish."),
            list_id: Some(id),
            url: Some(c.links.list(id)),
            ..Default::default()
        })
    }

    #[tool(
        title = "Change a list",
        description = "Rename a list, change who it's for, its notes or occasion date, or archive/restore it. Only the fields you pass change. Whether the owner sees reservations can't be changed here.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn update_list(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<UpdateListArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let db = &self.state.db;
        let f = |e| fail(e, "list", ONLY_MANAGERS);
        let (list, _) = lists::editable(db, c.actor.id(), a.list_id).await.map_err(f)?;
        let mut input = list_input(&list);
        let details = a.title.is_some() || a.recipient_name.is_some() || a.description.is_some() || a.event_date.is_some();
        if let Some(t) = a.title {
            input.title = t;
        }
        overlay(&mut input.recipient_name, a.recipient_name);
        overlay(&mut input.description, a.description);
        overlay(&mut input.event_date, a.event_date);
        if details {
            lists::update(db, &c.actor, a.list_id, input).await.map_err(f)?;
        }
        if let Some(archived) = a.archived {
            lists::set_archived(db, &c.actor, a.list_id, archived).await.map_err(f)?;
        }
        done(Done {
            message: match a.archived {
                Some(true) => "List updated and archived: family members won't see it until it's restored.".into(),
                Some(false) => "List updated and restored.".into(),
                None if details => "List updated.".into(),
                None => "Nothing to change: pass the fields to update.".into(),
            },
            list_id: Some(a.list_id),
            url: Some(c.links.list(a.list_id)),
            ..Default::default()
        })
    }

    #[tool(
        title = "Share a list",
        description = "Share a list with more of this person's families, and/or turn on its public link (anyone with the link can see it and reserve gifts without an account). Never takes sharing away; see unshare_list.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn share_list(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<ShareListArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let db = &self.state.db;
        let f = |e| fail(e, "list", ONLY_MANAGERS);
        lists::editable(db, c.actor.id(), a.list_id).await.map_err(f)?;
        let mut fams = lists::my_shared_families(db, &c.actor, a.list_id).await.map_err(|e| f(e.into()))?;
        fams.extend(&a.add_family_ids);
        lists::set_families(db, &c.actor, a.list_id, &fams).await.map_err(f)?;
        let link = if a.public_link {
            lists::set_public_link(db, &c.actor, a.list_id, PublicLink::On).await.map_err(f)?
        } else {
            None
        };
        let names = lists::family_names(db, a.list_id).await.map_err(|e| f(e.into()))?;
        let mut message = if names.is_empty() {
            "Not shared with any family.".to_string()
        } else {
            format!("Shared with {}.", names.join(", "))
        };
        let url = link.map(|t| c.links.abs(&format!("/p/{t}")));
        if let Some(u) = &url {
            message.push_str(&format!(" Public link: {u}"));
        }
        done(Done { message, list_id: Some(a.list_id), url, ..Default::default() })
    }

    #[tool(
        title = "Unshare a list",
        description = "Stop sharing a list with some families, and/or turn off or replace its public link. People lose access, and an old public link stops working, so check with the person first.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = false, open_world_hint = false),
        meta = ui::model_only()
    )]
    async fn unshare_list(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<UnshareListArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let db = &self.state.db;
        let f = |e| fail(e, "list", ONLY_MANAGERS);
        lists::editable(db, c.actor.id(), a.list_id).await.map_err(f)?;
        let fams: Vec<i64> = lists::my_shared_families(db, &c.actor, a.list_id)
            .await
            .map_err(|e| f(e.into()))?
            .into_iter()
            .filter(|id| !a.remove_family_ids.contains(id))
            .collect();
        lists::set_families(db, &c.actor, a.list_id, &fams).await.map_err(f)?;
        let mut url = None;
        let link_msg = match a.public_link.unwrap_or(PublicLinkChange::Keep) {
            PublicLinkChange::Keep => "",
            PublicLinkChange::Off => {
                lists::set_public_link(db, &c.actor, a.list_id, PublicLink::Off).await.map_err(f)?;
                " The public link is off."
            }
            PublicLinkChange::New => {
                let t = lists::set_public_link(db, &c.actor, a.list_id, PublicLink::Regenerate).await.map_err(f)?;
                url = t.map(|t| c.links.abs(&format!("/p/{t}")));
                " The old public link no longer works; here's the new one."
            }
        };
        let names = lists::family_names(db, a.list_id).await.map_err(|e| f(e.into()))?;
        let message = format!(
            "{}{link_msg}",
            if names.is_empty() { "Not shared with any family now.".to_string() } else { format!("Still shared with {}.", names.join(", ")) }
        );
        done(Done { message, list_id: Some(a.list_id), url, ..Default::default() })
    }

    #[tool(
        title = "Delete a list",
        description = "Delete a list and all its wishes for good, cancelling any reservations on them. Only its owner can. Consider update_list with archived=true instead, which can be undone. Confirm with the person first.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false),
        meta = ui::model_only()
    )]
    async fn delete_list(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<ListIdArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let list = lists::delete(&self.state, &c.actor, a.list_id).await.map_err(|e| fail(e, "list", ONLY_OWNER))?;
        done(Done { message: format!("Deleted “{}”.", list.title), ..Default::default() })
    }

    // ------------------------------------------------------------ wishes

    #[tool(
        title = "Add a wish",
        description = "Add a wish to one of this person's lists. Give a product link and the name, price, picture and store are looked up from the store's page (this can take several seconds; anything you pass yourself wins). Or just give a title for something without a link.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = true)
    )]
    async fn add_wish(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<AddWishArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let f = |e| fail(e, "list", ONLY_MANAGERS);
        // Check before spending time fetching the page.
        lists::editable(&self.state.db, c.actor.id(), a.list_id).await.map_err(f)?;
        let mut input = ItemInput {
            url: a.url.clone(),
            title: a.title.clone().unwrap_or_default(),
            price: a.price.as_ref().map(Amount::text),
            currency: a.currency.clone(),
            image_url: a.image_url.clone(),
            store: a.store.clone(),
            notes: a.notes.clone(),
            priority: a.priority.map(Priority::level),
            quantity: a.quantity,
            import_source: None,
        };
        let mut warnings = vec![];
        let wants_lookup = a.title.is_none() || a.price.is_none() || a.image_url.is_none() || a.store.is_none();
        if let Some(url) = util::non_empty(a.url.as_deref()).filter(|_| wants_lookup) {
            match self.state.importer.import(&url).await {
                Ok(found) => {
                    let p = ProductOut::from(&found);
                    input.url = Some(found.url.clone());
                    if input.title.trim().is_empty() {
                        input.title = p.title.clone().unwrap_or_default();
                    }
                    if input.price.is_none() {
                        input.price = p.price.clone();
                        if input.currency.is_none() {
                            input.currency = p.currency.clone();
                        }
                    }
                    input.image_url = input.image_url.or(p.picture.clone());
                    input.store = input.store.or(p.store.clone());
                    input.import_source = Some(found.source_label().to_string());
                    warnings = found.warnings;
                }
                Err(e) => warnings.push(e.to_string()),
            }
        }
        if input.title.trim().is_empty() {
            let mut msg = "Couldn't tell what the product is called. Pass a title.".to_string();
            for w in &warnings {
                msg.push_str(&format!(" ({w})"));
            }
            return Err(msg);
        }
        let clean = input.validate()?;
        let id = items::add(&self.state, &c.actor, a.list_id, &clean).await.map_err(f)?;
        let mut message = format!(
            "Added “{}”{} (wish_id {id}).",
            clean.title,
            clean.price_cents.map(|p| format!(" at {}", price::format(p, &clean.currency))).unwrap_or_default()
        );
        for w in &warnings {
            message.push_str(&format!(" Note: {w}"));
        }
        done(Done { message, list_id: Some(a.list_id), wish_id: Some(id), url: Some(c.links.list(a.list_id)), ..Default::default() })
    }

    #[tool(
        title = "Change a wish",
        description = "Change a wish's name, link, price, notes, priority, quantity or picture, or mark it received (they got it). Only the fields you pass change.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn update_wish(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<UpdateWishArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let f = |e| fail(e, "wish", ONLY_MANAGERS);
        let (item, list) = items::editable_item(&self.state.db, &c.actor, a.wish_id).await.map_err(f)?;
        let mut input = ItemInput::from(&item);
        let details = a.title.is_some() || a.url.is_some() || a.price.is_some() || a.currency.is_some()
            || a.notes.is_some() || a.priority.is_some() || a.quantity.is_some() || a.image_url.is_some() || a.store.is_some();
        if let Some(t) = a.title {
            input.title = t;
        }
        overlay(&mut input.url, a.url);
        overlay(&mut input.price, a.price.as_ref().map(Amount::text));
        overlay(&mut input.currency, a.currency);
        overlay(&mut input.notes, a.notes);
        overlay(&mut input.image_url, a.image_url);
        overlay(&mut input.store, a.store);
        if let Some(p) = a.priority {
            input.priority = Some(p.level());
        }
        if let Some(q) = a.quantity {
            input.quantity = Some(q);
        }
        if details {
            let clean = input.validate()?;
            items::update(&self.state, &c.actor, a.wish_id, &clean).await.map_err(f)?;
        }
        let mut message = if details { "Saved.".to_string() } else { String::new() };
        if let Some(received) = a.received {
            let (outcome, _) = items::set_received(&self.state, &c.actor, a.wish_id, received).await.map_err(f)?;
            message.push_str(match (received, outcome) {
                (_, Received::Unchanged) => " It was already marked that way.",
                (true, Received::ChangedAndBought) => " Marked received; their own reservation of it went into their gift history.",
                (true, _) => " Marked received.",
                (false, _) => " Back on the list.",
            });
        }
        if message.is_empty() {
            message = "Nothing to change: pass the fields to update.".into();
        }
        done(Done { message: message.trim().to_string(), list_id: Some(list.id), wish_id: Some(a.wish_id), ..Default::default() })
    }

    #[tool(
        title = "Remove a wish",
        description = "Delete a wish from its list for good, cancelling any reservations on it. To record that they got it, use update_wish with received=true instead. Confirm with the person first.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false),
        meta = ui::model_only()
    )]
    async fn remove_wish(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<WishIdArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let (item, list) = items::delete(&self.state, &c.actor, a.wish_id).await.map_err(|e| fail(e, "wish", ONLY_MANAGERS))?;
        done(Done { message: format!("Removed “{}” from “{}”.", item.title, list.title), list_id: Some(list.id), ..Default::default() })
    }

    #[tool(
        title = "Copy a wish",
        description = "Copy a wish onto one of this person's own lists. From a list they manage, the whole wish is copied; from someone else's list, only the product (name, link, price, picture), and nothing happens if it's already there.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false)
    )]
    async fn copy_wish(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<WishToListArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let db = &self.state.db;
        let f = |e| fail(e, "wish or list", "You can only copy wishes onto lists you own or co-manage.");
        let item = items::visible_item(db, &c.actor, a.wish_id).await.map_err(f)?;
        let (_, access) = lists::viewable(db, c.actor.id(), item.wishlist_id).await.map_err(f)?;
        let (message, wish_id) = if access.can_edit() {
            let (id, target) = items::copy(&self.state, &c.actor, a.wish_id, a.to_list_id).await.map_err(f)?;
            (format!("Copied “{}” to “{}” (wish_id {id}).", item.title, target.title), Some(id))
        } else {
            match items::save_to_own_list(&self.state, &c.actor, &item, a.to_list_id).await.map_err(f)? {
                (Saved::Added(id), target) => (format!("Added “{}” to “{}” (wish_id {id}).", item.title, target.title), Some(id)),
                (Saved::AlreadyThere, target) => (format!("“{}” is already on “{}”.", item.title, target.title), None),
            }
        };
        done(Done { message, list_id: Some(a.to_list_id), wish_id, ..Default::default() })
    }

    #[tool(
        title = "Move a wish",
        description = "Move a wish to another list this person manages. Any reservations on it are cancelled, since they were made by the old list's family. Confirm with the person first.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false),
        meta = ui::model_only()
    )]
    async fn move_wish(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<WishToListArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let moved = items::move_to(&self.state, &c.actor, a.wish_id, a.to_list_id)
            .await
            .map_err(|e| fail(e, "wish or list", ONLY_MANAGERS))?;
        let message = match moved {
            Some(target) => format!("Moved to “{}”.", target.title),
            None => "It's already on that list.".into(),
        };
        done(Done { message, list_id: Some(a.to_list_id), wish_id: Some(a.wish_id), ..Default::default() })
    }

    #[tool(
        title = "Import an Amazon wish list",
        description = "Copy every item from a public or shared Amazon wish list onto one of this person's lists, with comments, priorities and quantities. Items already on the list are skipped, so importing again only adds new ones. Reads Amazon page by page, so it can take a minute.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = true)
    )]
    async fn import_amazon_wishlist(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<AmazonArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let imported = items::import_amazon_list(&self.state, &c.actor, a.list_id, &a.amazon_url)
            .await
            .map_err(|e| fail(e, "list", ONLY_MANAGERS))?;
        let message = if imported.empty {
            "That Amazon list opened fine, but it has no items on it.".to_string()
        } else {
            imported.message()
        };
        done(Done { message, list_id: Some(a.list_id), url: Some(c.links.list(a.list_id)), ..Default::default() })
    }

    // ------------------------------------------------------------ reservations

    #[tool(
        title = "Reserve a wish",
        description = "Reserve a wish on a list shared with this person (\"I'll get this\"), so other gift-givers know it's taken. It goes on their shopping list. Calling again sets how many they're getting rather than adding more. Hosts that support MCP Apps can also do this from view_list's interactive view.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn reserve_wish(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<ReserveArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let (r, item, list) = reservations::reserve(
            &self.state.db,
            &c.actor,
            a.wish_id,
            Quantity::Total(a.quantity.unwrap_or(1)),
            a.reveal_month.as_deref(),
        )
        .await
        .map_err(|e| fail(e, "wish", "This person manages that list and reservations are hidden from them, so they can't reserve on it."))?;
        let mut message = format!("Reserved “{}”", item.title);
        if r.quantity > 1 {
            message.push_str(&format!(" ×{}", r.quantity));
        }
        message.push_str(&format!(" from “{}” (reservation_id {}). It's on the shopping list.", list.title, r.claim_id));
        if a.quantity.is_some_and(|q| q > r.quantity) {
            message.push_str(&format!(" Only {} were still wanted.", r.quantity));
        }
        done(Done { message, list_id: Some(list.id), wish_id: Some(item.id), reservation_id: Some(r.claim_id), ..Default::default() })
    }

    #[tool(
        title = "Update a reservation",
        description = "Mark one of this person's reservations bought (it moves to their gift history) or not bought, and/or change the month from which the recipient may see who gave it.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn update_reservation(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<UpdateReservationArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let f = fail_reservation;
        let mut message = String::new();
        if let Some(month) = &a.reveal_month {
            let m = reservations::set_reveal(&self.state.db, &c.actor, a.reservation_id, month).await.map_err(f)?;
            message.push_str(&format!("They'll be able to see it from {}. ", util::pretty_month(m)));
        }
        if let Some(bought) = a.bought {
            reservations::set_purchased(&self.state, &c.actor, a.reservation_id, bought).await.map_err(f)?;
            message.push_str(if bought { "Marked bought; it's in the gift history." } else { "Marked not bought yet." });
        }
        if message.is_empty() {
            return Err("Nothing to change: pass bought and/or reveal_month.".into());
        }
        done(Done { message: message.trim().into(), reservation_id: Some(a.reservation_id), ..Default::default() })
    }

    #[tool(
        title = "Cancel a reservation",
        description = "Cancel one of this person's reservations, so someone else can get the gift. It also leaves their gift history if it was marked bought. Confirm with the person first.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false),
        meta = ui::model_only()
    )]
    async fn cancel_reservation(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<ReservationIdArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let list_id = reservations::release(&self.state, &c.actor, a.reservation_id)
            .await
            .map_err(fail_reservation)?;
        done(Done { message: "Reservation cancelled; someone else can get it now.".into(), list_id: Some(list_id), ..Default::default() })
    }

    // ------------------------------------------------------------ families

    #[tool(
        title = "Create a family",
        description = "Start a family (a group to share lists with) with this person as its owner. Then make an invite link with create_family_invite.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false)
    )]
    async fn create_family(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<CreateFamilyArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let id = families::create(&self.state.db, &c.actor, &a.name, a.description.as_deref())
            .await
            .map_err(|e| fail(e, "family", ""))?;
        done(Done { message: format!("Created the family “{}” (family_id {id}).", a.name.trim()), family_id: Some(id), ..Default::default() })
    }

    #[tool(
        title = "Make a family invite link",
        description = "Make a link that lets people join one of this person's families (and sign up first if they need to). Pass it on to them; anyone with it can join until it expires or runs out.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = false, open_world_hint = false)
    )]
    async fn create_family_invite(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<InviteArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let token = families::create_invite(&self.state.db, &c.actor, a.family_id, a.expires_in_days, a.max_uses)
            .await
            .map_err(|e| fail(e, "family", ""))?;
        let url = c.links.abs(&format!("/join/{token}"));
        done(Done { message: format!("Invite link: {url}"), family_id: Some(a.family_id), url: Some(url), ..Default::default() })
    }

    #[tool(
        title = "Join a family",
        description = "Join a family with an invite link someone sent this person. Lists shared with the family then show up in get_overview.",
        output_schema = schema_for_output::<Done>(),
        annotations(read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false)
    )]
    async fn join_family(&self, Extension(parts): Extension<Parts>, Parameters(a): Parameters<JoinArgs>) -> ToolResult {
        let c = writer(&parts)?;
        let invite = a.invite.trim();
        let token = invite
            .split("/join/")
            .nth(1)
            .unwrap_or(invite)
            .split(['?', '#', '/'])
            .next()
            .unwrap_or_default();
        let joined = families::join(&self.state.db, &c.actor, token).await.map_err(|e| fail(e, "invite", ""))?;
        done(Done {
            message: format!("Joined {} (invited by {}).", joined.family_name, joined.inviter_name),
            family_id: Some(joined.family_id),
            ..Default::default()
        })
    }
}


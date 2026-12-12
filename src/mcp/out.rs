//! What the MCP tools return: structured content (with an output schema) plus a short Markdown
//! summary for the model. Everything about reservations is built from a [`ListView`], which has
//! already hidden what the viewer mustn't see.

use schemars::JsonSchema;
use serde::Serialize;

use crate::db::{self, Access, EventDate, Item, ListSummary};
use crate::importer::price;
use crate::service::lists::ListView;
use crate::service::reservations::{Reservation, ShoppingList};
use crate::templates::ItemView;
use crate::util;

/// Absolute addresses, for links and pictures.
#[derive(Clone, Debug)]
pub struct Links {
    pub base: String,
}

impl Links {
    pub fn abs(&self, path: &str) -> String {
        if path.starts_with('/') {
            format!("{}{path}", self.base)
        } else {
            path.to_string()
        }
    }
    pub fn list(&self, id: i64) -> String {
        format!("{}/lists/{id}", self.base)
    }
}

/// Text someone else typed, as one line: no line breaks or control characters to make it look
/// like more than a field (say, a fake instruction on a line of its own).
pub fn one_line(s: &str) -> String {
    s.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn opt_line(s: &Option<String>) -> Option<String> {
    s.as_deref().map(one_line)
}

fn priority_name(p: i64) -> &'static str {
    match p {
        1 => "most_wanted",
        3 => "nice_to_have",
        _ => "would_love",
    }
}

/// A list in an overview.
#[derive(Serialize, JsonSchema)]
pub struct ListSummaryOut {
    pub list_id: i64,
    pub title: String,
    /// Who the wishes are for, when it's not the owner.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipient: Option<String>,
    pub owner: String,
    /// YYYY-MM-DD.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_date: Option<String>,
    /// "in 12 days".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub countdown: Option<String>,
    /// Wishes not yet received.
    pub open_wishes: i64,
    pub archived: bool,
    pub web_url: String,
}

impl ListSummaryOut {
    pub fn from(l: &ListSummary, links: &Links) -> Self {
        ListSummaryOut {
            list_id: l.id,
            title: one_line(&l.title),
            recipient: opt_line(&l.recipient_name),
            owner: one_line(&l.owner_name),
            event_date: l.event_date.clone(),
            countdown: l.countdown(),
            open_wishes: l.item_count,
            archived: l.archived,
            web_url: links.list(l.id),
        }
    }

    pub fn line(&self) -> String {
        let mut s = format!("- **{}** (list_id {})", self.title, self.list_id);
        if let Some(r) = &self.recipient {
            s.push_str(&format!(", for {r}"));
        }
        s.push_str(&format!(" · {} open wishes", self.open_wishes));
        if let (Some(d), Some(c)) = (&self.event_date, &self.countdown) {
            s.push_str(&format!(" · {d} ({c})"));
        }
        if self.archived {
            s.push_str(" · archived");
        }
        s
    }
}

#[derive(Serialize, JsonSchema)]
pub struct FamilyOut {
    pub family_id: i64,
    pub name: String,
    /// "owner" or "member".
    pub your_role: String,
    pub members: i64,
    pub lists: i64,
}

#[derive(Serialize, JsonSchema)]
pub struct Overview {
    pub you: String,
    /// Lists you own or co-manage.
    pub your_lists: Vec<ListSummaryOut>,
    /// Lists family members shared with you: the ones you can reserve gifts from.
    pub shared_with_you: Vec<ListSummaryOut>,
    pub families: Vec<FamilyOut>,
    /// Gifts you've promised and not yet marked bought.
    pub gifts_to_buy: usize,
    /// What they come to, e.g. "$120.00".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub still_to_spend: Option<String>,
}

impl Overview {
    pub fn markdown(&self) -> String {
        let mut s = format!("Signed in as {}.\n\n## Your lists\n", self.you);
        if self.your_lists.is_empty() {
            s.push_str("(none yet: create_list makes one)\n");
        }
        for l in &self.your_lists {
            s.push_str(&l.line());
            s.push('\n');
        }
        s.push_str("\n## Shared with you\n");
        if self.shared_with_you.is_empty() {
            s.push_str("(none: join a family to see its lists)\n");
        }
        for l in &self.shared_with_you {
            s.push_str(&format!("{} · by {}\n", l.line(), l.owner));
        }
        s.push_str("\n## Families\n");
        if self.families.is_empty() {
            s.push_str("(none)\n");
        }
        for f in &self.families {
            s.push_str(&format!(
                "- **{}** (family_id {}) · {} members · {} lists · you're {}\n",
                f.name, f.family_id, f.members, f.lists, f.your_role
            ));
        }
        s.push_str(&format!(
            "\nShopping list: {} gifts to buy{}.",
            self.gifts_to_buy,
            self.still_to_spend
                .as_ref()
                .map(|t| format!(", {t} in all"))
                .unwrap_or_default()
        ));
        s
    }
}

/// A gift-giver's reservation of a wish.
#[derive(Serialize, JsonSchema)]
pub struct GiverOut {
    pub name: String,
    pub quantity: i64,
}

/// Reservations on a wish, as the viewer may see them.
#[derive(Serialize, JsonSchema)]
pub struct ReservationsOut {
    /// How many are reserved, by anyone.
    pub reserved: i64,
    /// How many are still free to reserve.
    pub still_wanted: i64,
    /// Everyone else who reserved some.
    pub by_others: Vec<GiverOut>,
    /// Your own reservation's id, for update_reservation and cancel_reservation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub your_reservation_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub your_quantity: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
pub struct WishOut {
    pub wish_id: i64,
    pub title: String,
    /// "open", "fully_reserved" (nothing left to get) or "received" (they have it).
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
    /// Formatted, e.g. "$24.99".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// "most_wanted", "would_love" or "nice_to_have".
    pub priority: &'static str,
    /// How many they want.
    pub quantity: i64,
    /// Missing when reservations are hidden from you on this list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reservations: Option<ReservationsOut>,
    /// On a list whose reservations are hidden from you: gifts whose giver's chosen reveal
    /// month has arrived, so you may know about them now.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub revealed_gifts: Vec<GiverOut>,
}

impl WishOut {
    fn from(v: &ItemView, lv: &ListView, links: &Links) -> Self {
        let item: &Item = &v.item;
        let status = if item.received {
            "received"
        } else if lv.claims_visible && item.fully_claimed() {
            "fully_reserved"
        } else {
            "open"
        };
        let givers = |mine: Option<i64>| -> Vec<GiverOut> {
            v.claims
                .iter()
                .filter(|c| Some(c.id) != mine)
                .map(|c| GiverOut {
                    name: one_line(&c.claimer_name),
                    quantity: c.quantity,
                })
                .collect()
        };
        let (reservations, revealed_gifts) = if lv.claims_visible {
            let mine = v.my_claim.as_ref();
            (
                Some(ReservationsOut {
                    reserved: item.claimed_qty,
                    still_wanted: item.remaining(),
                    by_others: if lv.claim_names_visible {
                        givers(mine.map(|c| c.id))
                    } else {
                        vec![]
                    },
                    your_reservation_id: mine.map(|c| c.id),
                    your_quantity: mine.map(|c| c.quantity),
                }),
                vec![],
            )
        } else {
            // Only gifts whose reveal month has come are left in the view.
            (None, givers(None))
        };
        WishOut {
            wish_id: item.id,
            title: one_line(&item.title),
            status,
            url: item.url.clone(),
            picture: item.image_card().map(|p| links.abs(&p)),
            price: item.price_display(),
            store: opt_line(&item.store),
            notes: item.notes.clone(),
            priority: priority_name(item.priority),
            quantity: item.quantity,
            reservations,
            revealed_gifts,
        }
    }

    fn line(&self) -> String {
        let mut s = format!("- [wish_id {}] **{}**", self.wish_id, self.title);
        if let Some(p) = &self.price {
            s.push_str(&format!(" · {p}"));
        }
        if let Some(st) = &self.store {
            s.push_str(&format!(" · {st}"));
        }
        s.push_str(&format!(" · {}", self.priority.replace('_', " ")));
        if self.quantity > 1 {
            s.push_str(&format!(" · wants {}", self.quantity));
        }
        if let Some(r) = &self.reservations {
            if r.reserved > 0 {
                s.push_str(&format!(" · {} of {} reserved", r.reserved, self.quantity));
            }
            let names: Vec<_> = r.by_others.iter().map(|g| g.name.as_str()).collect();
            if !names.is_empty() {
                s.push_str(&format!(" (by {})", names.join(", ")));
            }
            if let Some(id) = r.your_reservation_id {
                s.push_str(&format!(
                    " · **you reserved {}** (reservation_id {id})",
                    r.your_quantity.unwrap_or(1)
                ));
            }
        }
        for g in &self.revealed_gifts {
            s.push_str(&format!(" · 🎁 from {}", g.name));
        }
        if let Some(n) = &self.notes {
            s.push_str(&format!("\n  Note: {}", n.replace('\n', " ")));
        }
        if let Some(u) = &self.url {
            s.push_str(&format!("\n  {u}"));
        }
        s
    }
}

/// What a gift-giver needs to reserve on this list.
#[derive(Serialize, JsonSchema)]
pub struct ReservingOut {
    /// Whether you can reserve wishes here (never on a connection that can only look).
    pub you_can_reserve: bool,
    /// The list is a surprise for someone managing it, so reserve_wish needs a reveal_month:
    /// the month from which they may see who gave what.
    pub reveal_month_required: bool,
    /// The soonest reveal month you may pick (YYYY-MM).
    pub earliest_reveal_month: String,
    /// A good default: the month after the occasion (YYYY-MM).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_reveal_month: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct ListOut {
    pub list_id: i64,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipient: Option<String>,
    pub owner: String,
    /// "owner", "co-manager" or "family" (shared with you).
    pub your_role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub countdown: Option<String>,
    pub archived: bool,
    /// "visible", or "hidden_from_you": you manage this list and chose not to see what's been
    /// reserved, so nothing here says whether a wish is taken. That is not the same as nothing
    /// being reserved.
    pub reservations: &'static str,
    pub reserving: ReservingOut,
    /// Families it's shared with (only shown to those who manage it).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shared_with_families: Vec<String>,
    /// The no-sign-in link, when it's on (only shown to those who manage it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_link: Option<String>,
    pub web_url: String,
    /// Open wishes first (by priority unless sorted otherwise), then fully reserved, then
    /// received ones if asked for.
    pub wishes: Vec<WishOut>,
}

impl ListOut {
    pub fn from(lv: &ListView, links: &Links, include_received: bool) -> Self {
        let l = &lv.list;
        let manages = lv.access.can_edit();
        let mut wishes: Vec<WishOut> = lv
            .items
            .iter()
            .chain(&lv.taken)
            .map(|v| WishOut::from(v, lv, links))
            .collect();
        if include_received {
            wishes.extend(lv.received.iter().map(|v| WishOut::from(v, lv, links)));
        }
        ListOut {
            list_id: l.id,
            title: one_line(&l.title),
            recipient: opt_line(&l.recipient_name),
            owner: one_line(&lv.owner_name),
            your_role: match lv.access {
                Access::Owner => "owner",
                Access::Manager => "co-manager",
                _ => "family",
            },
            description: l.description.clone(),
            event_date: l.event_date.clone(),
            countdown: l.countdown(),
            archived: l.archived,
            reservations: if lv.claims_visible {
                "visible"
            } else {
                "hidden_from_you"
            },
            reserving: ReservingOut {
                you_can_reserve: lv.can_claim,
                reveal_month_required: lv.secret_reservations,
                earliest_reveal_month: util::month_value(util::earliest_reveal_month()),
                suggested_reveal_month: lv.default_reveal.map(util::month_value),
            },
            shared_with_families: if manages {
                lv.family_names.iter().map(|n| one_line(n)).collect()
            } else {
                vec![]
            },
            public_link: if manages {
                l.public_token.as_ref().map(|t| links.abs(&format!("/p/{t}")))
            } else {
                None
            },
            web_url: links.list(l.id),
            wishes,
        }
    }

    pub fn markdown(&self, received_count: usize) -> String {
        let mut s = format!("# {} (list_id {})\n", self.title, self.list_id);
        s.push_str(&format!("Owner: {}", self.owner));
        if let Some(r) = &self.recipient {
            s.push_str(&format!(" · for {r}"));
        }
        s.push_str(&format!(" · you are: {}", self.your_role));
        if let (Some(d), Some(c)) = (&self.event_date, &self.countdown) {
            s.push_str(&format!(" · occasion {d} ({c})"));
        }
        if self.archived {
            s.push_str(" · ARCHIVED");
        }
        s.push('\n');
        if let Some(d) = &self.description {
            s.push_str(&format!("\n{d}\n"));
        }
        if self.reservations == "hidden_from_you" {
            s.push_str("\nReservations are hidden from you on this list, so this doesn't say what's been reserved (don't assume nothing has). Gifts show up here once their giver's reveal month arrives.\n");
        } else if self.reserving.you_can_reserve {
            s.push_str("\nYou can reserve wishes with reserve_wish");
            if self.reserving.reveal_month_required {
                s.push_str(&format!(
                    ", giving a reveal_month (YYYY-MM, {} or later{})",
                    self.reserving.earliest_reveal_month,
                    self.reserving
                        .suggested_reveal_month
                        .as_ref()
                        .map(|m| format!("; {m} suggested"))
                        .unwrap_or_default()
                ));
            }
            s.push_str(".\n");
        }
        if !self.shared_with_families.is_empty() {
            s.push_str(&format!(
                "Shared with: {}\n",
                self.shared_with_families.join(", ")
            ));
        }
        if let Some(p) = &self.public_link {
            s.push_str(&format!("Public link: {p}\n"));
        }
        s.push_str(&format!("\n## Wishes ({})\n", self.wishes.len()));
        if self.wishes.is_empty() {
            s.push_str("(none)\n");
        }
        let mut last_status = "";
        for w in &self.wishes {
            if w.status != last_status && w.status != "open" {
                s.push_str(match w.status {
                    "fully_reserved" => "\n### Fully reserved\n",
                    _ => "\n### Received\n",
                });
            }
            last_status = w.status;
            s.push_str(&w.line());
            s.push('\n');
        }
        if received_count > 0 && !self.wishes.iter().any(|w| w.status == "received") {
            s.push_str(&format!(
                "\n({received_count} received wishes not shown: pass include_received.)\n"
            ));
        }
        s.push_str(&format!("\nOn the web: {}", self.web_url));
        s
    }
}

#[derive(Serialize, JsonSchema)]
pub struct ReservationOut {
    pub reservation_id: i64,
    pub wish_id: i64,
    pub title: String,
    pub quantity: i64,
    pub bought: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_each: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    pub recipient: String,
    pub list_id: i64,
    pub list_title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_date: Option<String>,
    /// For surprise lists: the month (YYYY-MM) from which the recipient may see you gave it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reveal_month: Option<String>,
}

impl ReservationOut {
    fn from(r: &Reservation, links: &Links) -> Self {
        ReservationOut {
            reservation_id: r.claim_id,
            wish_id: r.item.id,
            title: one_line(&r.item.title),
            quantity: r.quantity,
            bought: r.purchased,
            price_each: r.item.price_display(),
            url: r.item.url.clone(),
            picture: r.item.image_card().map(|p| links.abs(&p)),
            store: opt_line(&r.item.store),
            recipient: one_line(&r.recipient),
            list_id: r.list_id,
            list_title: one_line(&r.list_title),
            event_date: r.event_date.clone(),
            reveal_month: r
                .surprise
                .then(|| {
                    r.reveal_on
                        .as_deref()
                        .and_then(util::parse_date)
                        .map(util::month_value)
                })
                .flatten(),
        }
    }

    fn line(&self) -> String {
        let mut s = format!(
            "- [reservation_id {}] **{}** for {}",
            self.reservation_id, self.title, self.recipient
        );
        if self.quantity > 1 {
            s.push_str(&format!(" ×{}", self.quantity));
        }
        if let Some(p) = &self.price_each {
            s.push_str(&format!(" · {p}"));
        }
        if let Some(st) = &self.store {
            s.push_str(&format!(" · {st}"));
        }
        s.push_str(&format!(" · from “{}” (list_id {})", self.list_title, self.list_id));
        if let Some(m) = &self.reveal_month {
            s.push_str(&format!(" · they may see it from {m}"));
        }
        if let Some(u) = &self.url {
            s.push_str(&format!("\n  {u}"));
        }
        s
    }
}

#[derive(Serialize, JsonSchema)]
pub struct ShoppingListOut {
    pub to_buy: Vec<ReservationOut>,
    pub bought: Vec<ReservationOut>,
    /// Whether this connection may mark gifts bought (false when it can only look).
    pub can_mark_bought: bool,
    /// What's still to buy comes to, e.g. "$120.00 + €30.00".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub still_to_spend: Option<String>,
}

impl ShoppingListOut {
    pub fn from(list: &ShoppingList, links: &Links) -> Self {
        ShoppingListOut {
            can_mark_bought: true,
            to_buy: list.to_buy.iter().map(|r| ReservationOut::from(r, links)).collect(),
            bought: list
                .purchased
                .iter()
                .map(|r| ReservationOut::from(r, links))
                .collect(),
            still_to_spend: list.total_display(),
        }
    }

    pub fn markdown(&self) -> String {
        let mut s = format!("## To buy ({})\n", self.to_buy.len());
        if self.to_buy.is_empty() {
            s.push_str("(nothing: reserve wishes from lists shared with you)\n");
        }
        for r in &self.to_buy {
            s.push_str(&r.line());
            s.push('\n');
        }
        if let Some(t) = &self.still_to_spend {
            s.push_str(&format!("\nStill to spend: {t}\n"));
        }
        s.push_str(&format!("\n## Bought ({})\n", self.bought.len()));
        for r in &self.bought {
            s.push_str(&r.line());
            s.push('\n');
        }
        s
    }
}

#[derive(Serialize, JsonSchema)]
pub struct GiftOut {
    pub gift_id: i64,
    pub title: String,
    pub recipient: String,
    /// The list it was on, e.g. "Christmas 2026".
    pub occasion: String,
    pub quantity: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_each: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// YYYY-MM-DD.
    pub bought_on: String,
}

impl GiftOut {
    pub fn from(g: &db::Gift) -> Self {
        GiftOut {
            gift_id: g.id,
            title: one_line(&g.title),
            recipient: one_line(&g.recipient),
            occasion: one_line(&g.occasion),
            quantity: g.quantity,
            price_each: g.price_display(),
            url: g.url.clone(),
            bought_on: g.purchased_at.get(..10).unwrap_or(&g.purchased_at).into(),
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub struct GiftHistoryOut {
    /// How many gifts matched (more than `gifts` holds when cut off by `limit`).
    pub matches: usize,
    pub gifts: Vec<GiftOut>,
}

#[derive(Serialize, JsonSchema)]
pub struct MemberOut {
    pub name: String,
    /// "owner" or "member".
    pub role: String,
}

#[derive(Serialize, JsonSchema)]
pub struct InviteOut {
    pub url: String,
    /// YYYY-MM-DD, if it expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    pub uses: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_uses: Option<i64>,
    pub made_by: String,
}

#[derive(Serialize, JsonSchema)]
pub struct FamilyDetailOut {
    pub family_id: i64,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub your_role: String,
    pub members: Vec<MemberOut>,
    /// Lists shared into this family.
    pub lists: Vec<ListSummaryOut>,
    /// Invite links that still work.
    pub invite_links: Vec<InviteOut>,
}

#[derive(Serialize, JsonSchema)]
pub struct ProductOut {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// As a plain amount, e.g. "24.99", ready for add_wish's price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Problems, e.g. the store showed a robot check instead of the product.
    pub warnings: Vec<String>,
}

impl ProductOut {
    pub fn from(o: &crate::importer::ImportOutcome) -> Self {
        let currency = o.info.currency.clone();
        ProductOut {
            url: o.url.clone(),
            title: o.info.title.clone(),
            price: o
                .info
                .price_cents
                .map(|c| price::to_input(c, currency.as_deref().unwrap_or("USD"))),
            currency,
            picture: o.info.image_url.clone(),
            store: o.info.store.clone().or_else(|| o.info.brand.clone()),
            description: o
                .info
                .description
                .as_ref()
                .map(|d| d.chars().take(500).collect()),
            warnings: o.warnings.clone(),
        }
    }
}

/// The result of a change.
#[derive(Serialize, JsonSchema, Default)]
pub struct Done {
    /// What happened, in words to pass on.
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wish_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reservation_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family_id: Option<i64>,
    /// A link to open or share.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

//! What people can do with their wish lists, independent of how they asked: the web pages and
//! the MCP server for AI agents both go through here, so permission checks and the rules that
//! keep reservations a surprise live in one place.
//!
//! Functions return [`AppError`](crate::error::AppError): `NotFound` for anything the actor
//! can't see (so ids don't reveal what exists), `Forbidden` for things they can see but not
//! change, and `BadRequest` with a message meant for the person (or agent) to act on.

pub mod families;
pub mod items;
pub mod lists;
pub mod reservations;

use crate::db::User;
use crate::templates::Ctx;

/// Who is doing something.
#[derive(Clone, Debug)]
pub struct Actor {
    pub user: User,
    /// The admin, when an admin is acting on this user's behalf from the web pages. Their own
    /// surprises stay hidden from them. Agents never act on someone else's behalf.
    pub acting_admin: Option<User>,
}

impl Actor {
    pub fn new(user: User) -> Self {
        Actor {
            user,
            acting_admin: None,
        }
    }

    pub fn id(&self) -> i64 {
        self.user.id
    }

    pub fn acting_admin_id(&self) -> Option<i64> {
        self.acting_admin.as_ref().map(|a| a.id)
    }
}

impl Ctx {
    /// The signed-in user as an [`Actor`], or a redirect to the login page.
    pub fn actor(&self) -> crate::error::AppResult<Actor> {
        Ok(Actor {
            user: self.require_user()?.clone(),
            acting_admin: self.acting_admin().cloned(),
        })
    }
}

/// Bump a list's `updated_at`.
pub(crate) async fn touch_list(
    conn: impl sqlx::SqliteExecutor<'_>,
    list_id: i64,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE wishlists SET updated_at = datetime('now') WHERE id = ?")
        .bind(list_id)
        .execute(conn)
        .await?;
    Ok(())
}

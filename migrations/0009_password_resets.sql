-- "Forgot your password?" links, emailed to the account's address. Hashed like sessions; a link
-- works once, for an hour.
CREATE TABLE password_resets (
    token_hash TEXT    PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at TEXT    NOT NULL DEFAULT (datetime('now')),
    expires_at TEXT    NOT NULL,
    used       INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX password_resets_user ON password_resets(user_id);

-- Every email the app sends, for its limits (see src/mail.rs): the whole site, any one address
-- and any one inviter can only send so many a day. Plain ids with no foreign keys, so deleting a
-- family or an account doesn't reset the counts. Swept after a couple of days.
CREATE TABLE email_log (
    id         INTEGER PRIMARY KEY,
    kind       TEXT    NOT NULL,
    sender_id  INTEGER,
    to_addr    TEXT    NOT NULL,
    created_at TEXT    NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX email_log_created ON email_log(created_at);

-- Who an invite link was emailed to, if it was, to show on the family page.
ALTER TABLE family_invites ADD COLUMN emailed_to TEXT;

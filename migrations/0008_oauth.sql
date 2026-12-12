-- OAuth 2.1 for AI agents (MCP clients) acting on someone's behalf. See src/oauth.rs.

-- Apps that can ask for access. Either registered through dynamic client registration (a random
-- client_id), or described by a client ID metadata document (the client_id is that document's
-- https URL, and the row caches what it said).
CREATE TABLE oauth_clients (
    client_id     TEXT    PRIMARY KEY,
    client_name   TEXT    NOT NULL,
    client_uri    TEXT,
    -- JSON array of the exact redirect URIs the app may use.
    redirect_uris TEXT    NOT NULL,
    -- 1 for a metadata-document client, whose row is refreshed from its URL now and then.
    metadata_doc  INTEGER NOT NULL DEFAULT 0,
    created_at    TEXT    NOT NULL DEFAULT (datetime('now')),
    fetched_at    TEXT
);

-- One-time codes from the consent page, swapped for tokens within minutes. Hashed like sessions.
CREATE TABLE oauth_codes (
    code_hash      TEXT    PRIMARY KEY,
    client_id      TEXT    NOT NULL REFERENCES oauth_clients(client_id) ON DELETE CASCADE,
    user_id        INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    redirect_uri   TEXT    NOT NULL,
    code_challenge TEXT    NOT NULL,
    scope          TEXT    NOT NULL,
    expires_at     TEXT    NOT NULL
);

-- A connected app: what someone allowed an app to do. Its access token is short-lived; its
-- refresh token is swapped for a new pair on each use. Deleting the row disconnects the app.
CREATE TABLE oauth_grants (
    id                 INTEGER PRIMARY KEY,
    client_id          TEXT    NOT NULL REFERENCES oauth_clients(client_id) ON DELETE CASCADE,
    user_id            INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    scope              TEXT    NOT NULL,
    access_hash        TEXT    NOT NULL UNIQUE,
    access_expires_at  TEXT    NOT NULL,
    refresh_hash       TEXT    NOT NULL UNIQUE,
    refresh_expires_at TEXT    NOT NULL,
    created_at         TEXT    NOT NULL DEFAULT (datetime('now')),
    last_used_at       TEXT
);
CREATE INDEX oauth_grants_user ON oauth_grants(user_id);

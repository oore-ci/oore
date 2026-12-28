-- Codes that register one runner each, so a new machine needs no API token.
CREATE TABLE runner_invites (
    id TEXT PRIMARY KEY,
    code_hash TEXT NOT NULL UNIQUE,
    -- The owner, for a code made on the host itself.
    created_by TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    expires_at INTEGER NOT NULL,
    runner_id TEXT,
    consumed_at INTEGER,
    created_at INTEGER NOT NULL
);

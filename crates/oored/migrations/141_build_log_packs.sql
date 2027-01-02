-- Logs of finished builds, packed. A pack holds up to 1,000 consecutive
-- stored lines of one build: gzip of a versioned binary list of
-- (sequence, stream, content). `build_logs` keeps the lines of builds that
-- are running or finished only minutes ago; a background task moves them
-- here, and a late append moves a build's lines back before it stores.
CREATE TABLE build_log_packs (
    build_id TEXT NOT NULL REFERENCES builds(id) ON DELETE CASCADE,
    first_sequence INTEGER NOT NULL,
    last_sequence INTEGER NOT NULL,
    line_count INTEGER NOT NULL,
    -- Newest `created_at` of the packed lines.
    created_at INTEGER NOT NULL,
    data BLOB NOT NULL,
    UNIQUE(build_id, first_sequence)
);

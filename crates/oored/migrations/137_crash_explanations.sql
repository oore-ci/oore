-- AI explanations of crashes. One row per explained crash, also while pending
-- or after it failed. Holds only what the model wrote.
CREATE TABLE crash_explanations (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    -- The Firebase app the crash belongs to.
    app_id TEXT NOT NULL,
    crash_id TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'ready', 'failed')),
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    summary TEXT,
    cause TEXT,
    fix_steps TEXT NOT NULL DEFAULT '[]',
    example TEXT,
    confidence TEXT,
    relevant_lines TEXT NOT NULL DEFAULT '[]',
    error_code TEXT,
    error_message TEXT,
    requested_by TEXT,
    requested_at INTEGER NOT NULL,
    finished_at INTEGER,
    PRIMARY KEY (project_id, app_id, crash_id)
);

-- Whether crashes may be sent to the model too, apart from builds.
ALTER TABLE ai_settings ADD COLUMN explain_crashes INTEGER NOT NULL DEFAULT 0;

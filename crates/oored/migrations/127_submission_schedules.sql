-- An App Store version someone chose to submit for review at a set time.
CREATE TABLE submission_schedules (
    id TEXT PRIMARY KEY NOT NULL,
    release_id TEXT NOT NULL REFERENCES releases(id) ON DELETE CASCADE,
    -- Unix seconds, UTC.
    submit_at INTEGER NOT NULL,
    -- scheduled, submitting, submitted, failed or canceled. A row turns
    -- submitting before Apple is asked for anything.
    status TEXT NOT NULL DEFAULT 'scheduled'
        CHECK (status IN ('scheduled', 'submitting', 'submitted', 'failed', 'canceled')),
    -- The daemon run that claimed the row. A submitting row of another run,
    -- or of none, was interrupted.
    claimed_by TEXT,
    claimed_at INTEGER,
    -- Why it failed or was canceled.
    error TEXT,
    -- Whose permission the submission runs with.
    created_by TEXT REFERENCES users(id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
-- One open schedule per release.
CREATE UNIQUE INDEX idx_submission_schedules_open ON submission_schedules (release_id)
    WHERE status IN ('scheduled', 'submitting');
CREATE INDEX idx_submission_schedules_release ON submission_schedules (release_id, created_at);
CREATE INDEX idx_submission_schedules_due ON submission_schedules (status, submit_at);

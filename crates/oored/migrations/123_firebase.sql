-- The Firebase project of an app, read for what Crashlytics counts per build.
CREATE TABLE project_firebase (
    project_id TEXT PRIMARY KEY NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    -- The secret holding a service account JSON key, resolved app -> instance.
    service_account_secret TEXT NOT NULL,
    updated_by TEXT REFERENCES users(id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

-- Its Firebase apps, one per platform, and the latest read of each.
CREATE TABLE firebase_apps (
    project_id TEXT NOT NULL REFERENCES project_firebase(project_id) ON DELETE CASCADE,
    platform TEXT NOT NULL CHECK (platform IN ('android', 'ios')),
    app_id TEXT NOT NULL,
    -- `Vec<VersionUse>` without shares, which come from firebase_days.
    versions_json TEXT,
    -- Why the newest read failed; the numbers are then from `read_at`.
    error TEXT,
    read_at INTEGER,
    next_read_at INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (project_id, platform)
);

CREATE INDEX idx_firebase_apps_due ON firebase_apps (next_read_at);

-- Users per version and UTC day, kept after Crashlytics forgets them (90
-- days). An empty version_name and build is the whole app.
CREATE TABLE firebase_days (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    app_id TEXT NOT NULL,
    version_name TEXT NOT NULL,
    build TEXT NOT NULL,
    day TEXT NOT NULL,
    users INTEGER NOT NULL,
    PRIMARY KEY (project_id, app_id, version_name, build, day)
) WITHOUT ROWID;

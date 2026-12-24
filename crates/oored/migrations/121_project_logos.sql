-- The picture an app wears: one a person uploaded, the app icon found in its
-- repository, or the repository's own picture, in that order.
CREATE TABLE project_logos (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    source TEXT NOT NULL CHECK (source IN ('custom', 'app', 'repository')),
    -- Random, new with every new picture: the address the image is served at.
    image_key TEXT NOT NULL UNIQUE,
    -- A PNG of at most 192 by 192 pixels.
    image BLOB NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (project_id, source)
);

-- When Oore last looked for a logo in an app's repository.
CREATE TABLE project_logo_scans (
    project_id TEXT PRIMARY KEY NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    -- The commit that was read; NULL until a read succeeds.
    sha TEXT,
    error TEXT,
    scanned_at INTEGER NOT NULL
);

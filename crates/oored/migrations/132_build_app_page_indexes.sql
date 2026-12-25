-- The app list asks each app for its newest build, and an app's or a
-- pipeline's page lists its newest builds. Without these, both read every
-- build of the app. As with migration 125, SQLite uses them only for a query
-- that says `created_at >= 0`, which always holds: a query with another filter
-- would otherwise walk an app in page order to find a handful of builds.
CREATE INDEX idx_builds_project_page ON builds (project_id, created_at, id) WHERE created_at >= 0;
CREATE INDEX idx_builds_pipeline_page ON builds (pipeline_id, created_at, id) WHERE created_at >= 0;

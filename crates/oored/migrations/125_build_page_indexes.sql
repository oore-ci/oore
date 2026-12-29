-- The builds list by status or branch reads one page in page order instead of
-- sorting every match. `created_at >= 0` always holds, and SQLite uses these
-- indexes only for a query that says it too. Without it, a query that also
-- names an app, pipeline or person would walk every build of a status or
-- branch, because it finds the page order first.
-- Three other indexes start with status, and only that list read by branch alone.
DROP INDEX IF EXISTS idx_builds_status;
DROP INDEX IF EXISTS idx_builds_branch;
CREATE INDEX idx_builds_status_page ON builds (status, created_at, id) WHERE created_at >= 0;
CREATE INDEX idx_builds_branch_page ON builds (branch, created_at, id) WHERE created_at >= 0;

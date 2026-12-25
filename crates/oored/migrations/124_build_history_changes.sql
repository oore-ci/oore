-- The builds whose start or outcome changed lately, newest last, so the daemon
-- can keep build history in memory and re-read only these. Triggers write it,
-- so no writer of `builds` can forget to.
CREATE TABLE build_history_changes (
    -- Rises by one per change; the newest rows are always kept.
    seq INTEGER PRIMARY KEY,
    build_id TEXT NOT NULL
);

CREATE TRIGGER build_history_insert
AFTER INSERT ON builds
WHEN NEW.started_at IS NOT NULL OR NEW.finished_at IS NOT NULL
BEGIN
    INSERT INTO build_history_changes (build_id) VALUES (NEW.id);
    DELETE FROM build_history_changes WHERE seq <= last_insert_rowid() - 1000;
END;

-- Waiting builds have no history yet, so queueing and assigning write nothing.
CREATE TRIGGER build_history_update
AFTER UPDATE OF project_id, pipeline_id, build_number, status, expired_from,
    queued_at, approval_decided_at, started_at, finished_at ON builds
WHEN COALESCE(OLD.started_at, OLD.finished_at, NEW.started_at, NEW.finished_at) IS NOT NULL
BEGIN
    INSERT INTO build_history_changes (build_id) VALUES (NEW.id);
    DELETE FROM build_history_changes WHERE seq <= last_insert_rowid() - 1000;
END;

CREATE TRIGGER build_history_delete
AFTER DELETE ON builds
WHEN OLD.started_at IS NOT NULL OR OLD.finished_at IS NOT NULL
BEGIN
    INSERT INTO build_history_changes (build_id) VALUES (OLD.id);
    DELETE FROM build_history_changes WHERE seq <= last_insert_rowid() - 1000;
END;

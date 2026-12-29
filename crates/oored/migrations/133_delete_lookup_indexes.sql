-- Deleting a build looks for the rows that point at it, its artifacts and its
-- releases. Without these indexes each lookup reads the whole table, so
-- deleting an app with thousands of builds held the write lock for seconds,
-- longer than other writers wait for it.
CREATE INDEX idx_releases_artifact ON releases (artifact_id) WHERE artifact_id IS NOT NULL;
CREATE INDEX idx_releases_promoted_from ON releases (promoted_from_release_id)
    WHERE promoted_from_release_id IS NOT NULL;
CREATE INDEX idx_scm_check_runs_build ON scm_check_runs (build_id) WHERE build_id IS NOT NULL;
CREATE INDEX idx_artifact_installs_artifact ON artifact_installs (artifact_id);

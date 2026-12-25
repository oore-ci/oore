-- The build status `scm_report_attempts` and `scm_report_after` are about.
-- Both count for nothing once the build has moved on to another status.
ALTER TABLE builds ADD COLUMN scm_attempted_status TEXT;

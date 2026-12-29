-- What TestFlight counts for the build of a TestFlight release.
ALTER TABLE app_store_release_links ADD COLUMN beta_usage_json TEXT;
ALTER TABLE app_store_release_links ADD COLUMN beta_usage_due_at INTEGER NOT NULL DEFAULT 0;

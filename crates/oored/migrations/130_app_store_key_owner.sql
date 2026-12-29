-- An App Store Connect key belongs to the organization, or to one app.
-- NULL is the organization, which every stored key belonged to so far.
ALTER TABLE app_store_connect_keys
ADD COLUMN project_id TEXT REFERENCES projects(id) ON DELETE CASCADE;

CREATE INDEX IF NOT EXISTS idx_app_store_connect_keys_project
ON app_store_connect_keys(project_id);

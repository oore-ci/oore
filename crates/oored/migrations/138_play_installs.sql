-- The Cloud Storage bucket with a Google Play account's monthly reports, and
-- the devices that have each version installed, as they last said.
ALTER TABLE project_store_connections ADD COLUMN reports_bucket TEXT;
ALTER TABLE store_app_vitals ADD COLUMN installs_json TEXT;

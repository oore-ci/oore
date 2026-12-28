-- Google Play and Firebase connections named their service account, and an
-- app's own secret won over a shared one of the same name. They now point at
-- one stored secret by its id: the one the name means today. A name that
-- nothing answers to yet stays a name.
UPDATE project_store_connections AS c
SET service_account_secret = COALESCE((
        SELECT s.id FROM secrets s
        WHERE s.name = c.service_account_secret
          AND (s.scope = 'instance' OR (s.scope = 'project' AND s.project_id = c.project_id))
        ORDER BY CASE s.scope WHEN 'project' THEN 0 ELSE 1 END
        LIMIT 1
    ), service_account_secret)
WHERE store = 'google_play' AND service_account_secret IS NOT NULL;

UPDATE project_firebase AS f
SET service_account_secret = COALESCE((
        SELECT s.id FROM secrets s
        WHERE s.name = f.service_account_secret
          AND (s.scope = 'instance' OR (s.scope = 'project' AND s.project_id = f.project_id))
        ORDER BY CASE s.scope WHEN 'project' THEN 0 ELSE 1 END
        LIMIT 1
    ), service_account_secret);

-- What a store read is doing, and why the last one failed, in a shape the
-- app can explain. `sync_problem` is the same for the read of releases.
ALTER TABLE store_app_vitals ADD COLUMN reading_since INTEGER;
ALTER TABLE store_app_vitals ADD COLUMN checked_at INTEGER;
ALTER TABLE store_app_vitals ADD COLUMN problem TEXT;
ALTER TABLE store_app_vitals ADD COLUMN sync_problem TEXT;
ALTER TABLE firebase_apps ADD COLUMN reading_since INTEGER;
ALTER TABLE firebase_apps ADD COLUMN checked_at INTEGER;
ALTER TABLE firebase_apps ADD COLUMN problem TEXT;

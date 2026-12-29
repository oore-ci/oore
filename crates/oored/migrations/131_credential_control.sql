-- The secrets and signing identities a config file names, as a JSON list.
-- NULL on files read before Oore noted them; those are read again on start.
ALTER TABLE repository_config_files ADD COLUMN credentials TEXT;

-- Pipelines still hold copies of App Store Connect keys from before keys
-- were stored apart. Those copies are listed nowhere, so nobody can delete
-- them. Each pipeline now points at a stored key instead.

-- A copy beside a chosen key is not used.
UPDATE pipeline_ios_signing_settings
SET api_key_id = NULL, api_issuer_id = NULL, api_private_key_encrypted = NULL
WHERE shared_api_key_id IS NOT NULL;

-- A key that is no longer stored comes back as the app's own.
CREATE TEMP TABLE pipeline_held_keys AS
SELECT lower(hex(randomblob(16))) AS id, project_id, project_name, api_key_id, api_issuer_id,
       api_private_key_encrypted, updated_by, updated_at
FROM (
    SELECT p.project_id, pr.name AS project_name, s.api_key_id, s.api_issuer_id,
           s.api_private_key_encrypted, s.updated_by, s.updated_at,
           ROW_NUMBER() OVER (
               PARTITION BY p.project_id, s.api_key_id, s.api_issuer_id
               ORDER BY s.updated_at DESC, s.pipeline_id
           ) AS position
    FROM pipeline_ios_signing_settings s
    JOIN pipelines p ON p.id = s.pipeline_id
    JOIN projects pr ON pr.id = p.project_id
    WHERE s.api_key_id IS NOT NULL AND s.api_issuer_id IS NOT NULL
      AND s.api_private_key_encrypted IS NOT NULL
      AND NOT EXISTS (
          SELECT 1 FROM app_store_connect_keys k
          WHERE k.key_id = s.api_key_id AND k.issuer_id = s.api_issuer_id
            AND (k.project_id IS NULL OR k.project_id = p.project_id)
      )
)
WHERE position = 1;

INSERT INTO app_store_connect_keys (
    id, name, key_id, issuer_id, private_key_encrypted, created_by, updated_by,
    created_at, updated_at, project_id
)
SELECT id, substr(project_name, 1, 30) || ' (' || substr(api_key_id, 1, 16) || ') ' || substr(id, 1, 6),
       api_key_id, api_issuer_id, api_private_key_encrypted, updated_by, updated_by,
       updated_at, updated_at, project_id
FROM pipeline_held_keys;

DROP TABLE pipeline_held_keys;

UPDATE pipeline_ios_signing_settings AS s
SET shared_api_key_id = (
        SELECT k.id FROM app_store_connect_keys k
        JOIN pipelines p ON p.id = s.pipeline_id
        WHERE k.key_id = s.api_key_id AND k.issuer_id = s.api_issuer_id
          AND (k.project_id IS NULL OR k.project_id = p.project_id)
        ORDER BY k.project_id IS NULL, k.created_at, k.id LIMIT 1
    ),
    api_key_id = NULL, api_issuer_id = NULL, api_private_key_encrypted = NULL
WHERE s.api_key_id IS NOT NULL AND s.api_issuer_id IS NOT NULL
  AND s.api_private_key_encrypted IS NOT NULL;

-- Half a key works nowhere.
UPDATE pipeline_ios_signing_settings
SET api_key_id = NULL, api_issuer_id = NULL, api_private_key_encrypted = NULL
WHERE shared_api_key_id IS NULL;

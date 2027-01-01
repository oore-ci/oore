-- The share link an install link was opened from, by its token hash, so the
-- install link ends when its share link is revoked.
ALTER TABLE artifact_download_tokens ADD COLUMN made_from TEXT;

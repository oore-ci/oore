-- Apple's phased release of an App Store version as Oore last read it, and
-- why the phased release policy has not completed it early. The policy itself
-- lives in releases.policy_json, where no existing release has one, so
-- nothing is completed early until someone turns it on for new releases.
ALTER TABLE app_store_release_links ADD COLUMN phased_state TEXT;
ALTER TABLE app_store_release_links ADD COLUMN phased_day INTEGER;
ALTER TABLE app_store_release_links ADD COLUMN phased_read_at INTEGER;
ALTER TABLE app_store_release_links ADD COLUMN phased_policy_note TEXT;

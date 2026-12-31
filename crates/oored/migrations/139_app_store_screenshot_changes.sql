-- Screenshot sets of an App Store version that Oore has begun to change and
-- not finished. While a version has one, Oore does not submit it for review.
CREATE TABLE app_store_screenshot_changes (
    asc_version_id TEXT NOT NULL,
    locale TEXT NOT NULL,
    display_type TEXT NOT NULL,
    -- The release whose screenshots go into the set. No reference: the set
    -- stays half changed when the release is deleted.
    release_id TEXT NOT NULL,
    PRIMARY KEY (asc_version_id, locale, display_type)
);

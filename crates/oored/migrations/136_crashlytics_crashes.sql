-- How often the app crashed and its top crashes, as Crashlytics last said.
ALTER TABLE firebase_apps ADD COLUMN crashes_json TEXT;

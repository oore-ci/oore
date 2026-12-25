-- The notification channel that gets an environment's release and promotion
-- events. NULL, a channel that is off, or one limited to another app means
-- the channels that match by app and event get them, as before.
ALTER TABLE project_environments ADD COLUMN notification_channel_id TEXT
    REFERENCES notification_channels(id) ON DELETE SET NULL;

# Get told what happened

Send builds, releases and offline runners to Slack, a webhook or email.

1. For Slack, make an app with an incoming webhook for the channel: https://api.slack.com/apps.
2. In Oore open **Settings > Notifications > Add**. Pick the kind, paste the address, choose one app or every app, and which events to send.
3. Open the channel and select **Send test**. A script can use `[test_notification_channel]`.

Links in the messages need the **Public URL** under **Settings > General > External access**.

See the channels: `[list_notification_channels]`. What was sent, and what failed: `[list_notification_deliveries]`. What a webhook receives: https://docs.oore.build/reference/webhooks. Each person sets their own notifications from their account menu.

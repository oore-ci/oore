# Invite people

Give teammates and testers an account, a role and the apps they work on.

Inviting takes an owner or admin, and an Oore that others can open: **Settings > General > External access**.

1. Open **Settings > Users > Invite**. Enter the emails, pick a role and tick the apps.
   - **Admin** manages settings, people and every app.
   - **Developer** builds and changes the apps they are added to.
   - **Tester** installs builds of the apps they are added to.
2. Oore sends no email. Copy the sign-in link it shows and send it yourself.
3. The person signs in with the same email and is active.

From a terminal: `oore user invite dana@example.com --role developer --app Kite`. A tester's role is `qa-viewer`.

More apps later: the app's **Settings > Access > Add**, or `oore app member add dana@example.com --app Kite`. To end all access: `oore user disable dana@example.com`.

Who has access: `oore user list`, and per app `oore app member list --app Kite`. For agents: `[list_users]` and `[list_project_members]`.

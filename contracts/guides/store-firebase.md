# See crashes from Firebase

Connect Firebase, and each build shows its devices, its crash-free share and its new crashes.

1. Get a key: open https://shell.cloud.google.com and run `curl -fsSL https://oore.build/google-key | bash`. Name your Firebase projects when it asks. It turns on the API and gives the account the role in each. Run it again for a new Firebase project: it keeps the account.
2. By hand instead: turn on https://console.cloud.google.com/apis/library/firebasecrashlytics.googleapis.com in the project of the service account, then give its email the role **Firebase Crashlytics Viewer** under **IAM > Grant access** in the Firebase app's own project. The account Oore uses for Google Play works too.
3. Find the app IDs in the Firebase console under **Project settings > Your apps**. They look like `1:1234567890:android:321abc456def`.
4. Connect: `oore store connect firebase --app Kite --android-app-id 1:123:android:abc --ios-app-id 1:123:ios:def`. Add `--key firebase.json` for a new account. In the web UI: the app's **Releases** tab.
5. See whether Google answers: `oore store status --app Kite`.

Read the numbers: `[get_project_version_use]`. They never stop a rollout by themselves.

Read the crashes: `[list_crashes]` for one version (with `non_fatal` for the errors the app caught), `[get_crash]` for a crash with its stack trace, versions, and devices. `[explain_crash]` has the AI in **Settings > AI and agents** say why it crashes and how to fix it, once the owner turns on **Explain crashes from Firebase** there. The AI gets the stack trace, counts, versions, and devices, never user IDs, custom keys, or logs.

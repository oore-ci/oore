# See crashes from Firebase

Connect Firebase, and each build shows its devices, its crash-free share and its new crashes.

1. Turn on the Crashlytics API for the project of your service account: https://console.cloud.google.com/apis/library/firebasecrashlytics.googleapis.com. The account Oore uses for Google Play works too.
2. In the Google Cloud project of the Firebase app, open **IAM > Grant access** and give that account's email the role **Firebase Crashlytics Viewer**.
3. Find the app IDs in the Firebase console under **Project settings > Your apps**. They look like `1:1234567890:android:321abc456def`.
4. Connect: `oore store connect firebase --app Kite --android-app-id 1:123:android:abc --ios-app-id 1:123:ios:def`. Add `--key firebase.json` for a new account. In the web app: the app's **Releases** tab.
5. See whether Google answers: `oore store status --app Kite`.

Read the numbers: `[get_project_version_use]`. They never stop a rollout by themselves.

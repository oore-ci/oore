# Send builds to Google Play

Give Oore a service account, connect the app, and name a track in the pipeline file.

1. The app must exist in Play Console with one release uploaded by hand. Google does not let the API make the first one.
2. Get a key: open https://shell.cloud.google.com and run `curl -fsSL https://oore.build/google-key | bash`. It turns on the Google APIs, creates a service account, and downloads its JSON key. Any Google Cloud project will do. The same key reads Firebase crashes. Then invite the email it prints in Play Console under **Users and permissions**, with release permissions for the app.
3. Connect the app, on the computer that has the file: `oore store connect google-play --app Kite --key play.json --package com.example.kite`. Add `--shared` when every app is in the same Play account. An account that Oore already has needs no `--key`. In the web UI: the app's **Releases** tab.
4. See whether Google answers: `oore store status --app Kite`. It says what is wrong and where to fix it.
5. Send a finished `.aab` build by hand: `[send_build]`, to `internal` first. Nothing is built again.
6. To send every build by itself, say so in the pipeline file of a signed `.aab` build (see signing-android):

   ```yaml
   targets:
     android:
       build: flutter build appbundle --release
       artifacts: ['build/app/outputs/bundle/release/*.aab']
       publish:
         play: { track: internal }
   ```

   Tracks are `internal`, `closed`, `open`, `production`, or a custom name. `rollout: 0.05` starts with 5% of users; `draft: true` leaves the release for you to start.

7. Check what Google would refuse: `[get_store_readiness]`. Then build.

Devices per version: Google says how many devices have each version installed only in its monthly reports, 3 to 7 days late. In Play Console open **Download reports > Statistics**, press **Copy Cloud Storage URI**, and give it to Oore: `oore store connect google-play --app Kite --reports-bucket gs://pubsite_prod_rev_0123`. The account needs **View app information and download bulk reports** for the whole developer account, under **Users and permissions**. `[get_store_vitals]` then has `installs` for the app.

Each upload needs a higher version code: the number after `+` in `pubspec.yaml`. What comes after the upload: the releases guide. Never paste the key into a chat with an agent.

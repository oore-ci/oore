# Send builds to TestFlight and the App Store

Give Oore an App Store Connect key, connect the app, and name a destination in the pipeline file.

1. The app must exist in App Store Connect with its bundle ID.
2. Get a key: in https://appstoreconnect.apple.com/access/integrations/api make a team key with the role **App Manager**. Download the `.p8` file, which works only once, and copy the issuer ID above the list.
3. Connect the app, on the computer that has the file: `oore store connect app-store --app Kite --key AuthKey_ABC123.p8 --issuer-id 69a6de70-0000-0000-0000-000000000000 --package com.example.kite`. Add `--shared` when every app is in the same team. A key that Oore already has needs no `--key`. In the web app: the app's **Releases** tab.
4. See whether Apple answers: `oore store status --app Kite`.
5. Say where builds go, in the pipeline file of a signed build with an App Store profile (see signing-ios):

   ```yaml
   targets:
     ios:
       build: flutter build ipa --release
       artifacts: [build/ios/ipa/*.ipa]
       publish:
         app_store: { destination: testflight, groups: [Internal] }
   ```

   For the App Store: `app_store: { destination: app_store, submit_for_review: true, phased_release: true }`.

6. Check what Apple would refuse: `[get_store_readiness]`. Then build.

What comes after the upload: the releases guide. Never paste the key into a chat with an agent.

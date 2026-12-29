# Sign an Android app

Save the upload keystore in Oore and name it in the pipeline file.

1. Use the keystore the app already ships with. For a new app, make one: `keytool -genkeypair -v -keystore upload-keystore.jks -keyalg RSA -keysize 2048 -validity 10000 -alias upload`. Keep a backup outside Oore.
2. Save it, on the computer that has the file: `oore signing add --app Kite --name upload-key --keystore upload-keystore.jks --alias upload`. It asks for the passwords, or reads them from `OORE_KEYSTORE_PASSWORD` and `OORE_KEY_PASSWORD`. In the web app: the app's **Settings > Signing files > Add signing**.
3. Name it in the pipeline file:

   ```yaml
   signing:
     android: upload-key
   targets:
     android:
       build: flutter build appbundle --release
       artifacts: ['build/app/outputs/bundle/release/*.aab']
   ```

4. Check with `[validate_pipeline_file]`, push and build. The build has a step **Verify Android signing**.

The app needs no signing settings of its own: Oore gives Gradle the key and replaces what the project sets. If Gradle fails on a missing `key.properties`, let the Gradle file skip it when it does not exist.

See what an app has, and what expires: `[list_signing_identities]`. Never paste a keystore or a password into a chat with an agent.

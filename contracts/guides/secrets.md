# Use a secret in a build

Save an API key or password in Oore and read it by name in the pipeline file.

1. Save it, from standard input so it stays out of the shell's history: `oore secret set SENTRY_DSN --app Kite < dsn.txt`. Without `--app` every app gets it. With `--pipeline Kite/Android` one pipeline does. In the web app: the app's **Settings > Signing and secrets**, or **Settings > Secrets and credentials** for all apps.
2. Read it in the pipeline file:

   ```yaml
   env:
     SENTRY_DSN: ${{ secrets.SENTRY_DSN }}
   ```

3. Check that every name the file uses exists: `[validate_pipeline_file]`, or `oore pipeline validate --app Kite`.

The narrower one wins when names repeat: pipeline, then app, then every app. Nobody can read a value back, and logs show it as `***`. To see the names: `oore secret list --app Kite`.

Store keys and signing files have their own places: see signing-android, signing-ios, store-google-play and store-app-store. Never paste a secret into a chat with an agent.

# Sign an iOS app

Save the distribution certificate and its profiles in Oore and name them in the pipeline file.

1. Export the distribution certificate with its key from Keychain Access as a `.p12` file, and download a provisioning profile for each bundle ID from https://developer.apple.com/account. App Store builds need an App Store profile; installs from Oore need an Ad Hoc profile that lists the phones.
2. Save them, on the computer that has the files: `oore signing add --app Kite --name app-store --p12 dist.p12 --profile Kite.mobileprovision`. Repeat `--profile` for each extension. It asks for the certificate's password, or reads it from `OORE_P12_PASSWORD`. In the web app: the app's **Settings > Signing and secrets > Add**.
3. Name it in the pipeline file:

   ```yaml
   signing:
     ios: app-store
   targets:
     ios:
       build: flutter build ipa --release --export-method app-store-connect
       artifacts: [build/ios/ipa/*.ipa]
   ```

4. Check with `[validate_pipeline_file]`, push and build.

See what an app has, and when it expires: `[list_signing_identities]` and `[list_expiring_signing]`. Never paste a certificate or a password into a chat with an agent.

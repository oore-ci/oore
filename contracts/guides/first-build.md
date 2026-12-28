# From nothing to a first build

Connect the code, add the app, write its pipeline file, run a build.

1. Check that a runner is online: `[list_runners]`. Builds run on it. Without one, run `oore install` on the Mac that should build and pick a role with a runner.
2. Connect the code, once per instance. An Oore that only one Mac uses builds a Git folder on that Mac and needs nothing here. For GitHub or GitLab, open **Settings > Git sources** in the web app and select **Connect**. It needs external access, so that GitHub can reach Oore.
3. Add the app: see the add-app guide.
4. In the app's repository, run `oore init`. It reads the Flutter project and writes a starter `.oore.yaml`. Check it with `oore pipeline validate`, then commit and push it.
5. Oore adds a pipeline for the file by itself. See it with `[list_pipelines]`.
6. Run it: `[run_build]`. Follow it: `[wait_for_build]`.
7. If it fails: `[diagnose_build]` names the step, the likely cause and the fix.

Then sign it (signing-android, signing-ios), give it to testers (testers), and send it to a store (store-google-play, store-app-store).

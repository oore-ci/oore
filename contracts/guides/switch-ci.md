# Switch from another CI

Turn a Codemagic, Bitrise, GitHub Actions or fastlane setup into an Oore pipeline file with one command.

1. In a clone of the app's repository, run `oore import`. It reads `codemagic.yaml`, `bitrise.yml`, `.github/workflows/` or a `Fastfile`, writes `.oore.yaml`, and checks it. Nothing is sent anywhere, and the old setup is left alone.
2. More than one setup in the folder? Pick one: `oore import --from bitrise` (`codemagic`, `github`, `fastlane`). To look before writing: `oore import --print`. To replace a file from an earlier try: `oore import --force`.
3. Read the report. It has four parts:
   - **Before the first build**: what Oore cannot copy from the old CI, each with its command. Mostly secrets (`oore secret set`), signing files (`oore signing add`) and store keys (`oore store connect`). Add `--app <name>` to get the commands ready to paste.
   - **Changed on the way**: what works differently here, such as tool versions the runner must have.
   - **Not carried over**: what has no twin in Oore, such as uploads to other services.
   - **Left out**: what Oore does itself, such as the checkout, caches and signing setup.
4. A step the import could not translate stays in the file as a comment where it ran. Write its command, or delete it.
5. See what each workflow will run: `oore pipeline plan`. Then commit the file and add the app: see the add-app guide.

What is carried over: the build commands, the steps around them, triggers by branch, tag and path, variables, tests on an emulator or simulator, and uploads to Google Play and TestFlight. Oore signs Android builds and the iOS builds of Flutter apps; another iOS build keeps the signing commands it had.

For an agent: `oore import --json` gives the file, the workflows and every note as data.

No CI yet? `oore init` writes a starter file instead.

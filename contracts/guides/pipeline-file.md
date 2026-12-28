# Write the pipeline file

`.oore.yaml` in the repository says what to build, how to sign it and where it goes.

```yaml
version: 2

signing:
  android: upload-key # the name of a signing file in Oore

targets:
  android:
    build: flutter build appbundle --release
    artifacts: ['build/app/outputs/bundle/release/*.aab']
    publish:
      play: { track: internal }

steps:
  - name: Get packages
    run: flutter pub get
  - name: Tests
    run: flutter test
  - build # the targets run here

env:
  SENTRY_DSN: ${{ secrets.SENTRY_DSN }}

workflows:
  pull-request:
    on: { pull_request: true }
    steps: [Get packages, Tests]
```

1. Start from `oore init`, which reads the Flutter project.
2. `build` is the whole command. Oore adds nothing to it.
3. Without `workflows`, the file is one workflow. A workflow takes over what it does not set itself.
4. Check it: `[validate_pipeline_file]` finds unknown keys, names and secrets. See the steps each workflow runs: `oore pipeline plan`.
5. Commit and push. Oore reads the file from the commit it builds.

What starts a build: `on` in the file, with `push`, `pull_request` and `tag`. Schedules, time limits and approval are settings of the pipeline, on its **Settings** tab.

Every key is in the reference: the yaml-reference guide. Editors can use https://docs.oore.build/schema/oore-yaml-v2.json.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/wordmark-dark.svg" />
    <img src=".github/wordmark.svg" alt="Oore" width="188" height="50" />
  </picture>
</p>

<p align="center">Self-hosted mobile CI and internal app distribution platform.</p>

<p align="center">
  <a href="https://docs.oore.build">Documentation</a>
  ·
  <a href="https://demo.oore.build">Live Demo</a>
  ·
  <a href="https://ci.oore.build">Hosted UI</a>
</p>

<p align="center">
  <a href="https://zerodha.tech"><img src="https://zerodha.tech/static/images/github-badge.svg" /></a>
  <br />
  <a href="https://github.com/oore-ci/oore/actions/workflows/validate.yml"><img src="https://github.com/oore-ci/oore/actions/workflows/validate.yml/badge.svg?branch=master" alt="CI" /></a>
</p>

> **Alpha** — APIs, configuration formats, and CLI flags can change before the stable release.

<p align="center">
  <a href="https://oore.build/#tour"><img src="shared/media/product/intro-video.jpg" alt="Watch the 47-second tour of Oore: a push starts a build, a tester installs it, and it rolls out to the stores" width="800" /></a>
</p>

## Overview

Oore builds mobile apps on machines you control and ships them to testers, Google Play, and the App Store. Builds, signing keys, and artifacts stay on your own hardware. Flutter apps build for Android, iOS, and macOS; React Native, Expo, Capacitor, and Kotlin apps build for Android. Android builds run on Linux or a Mac, iOS and macOS builds on a Mac. Without a Mac, [run Oore in Docker](https://docs.oore.build/start/docker).

Oore has three parts:

- A daemon (`oored`) that serves the API and schedules builds.
- A runner (`oore runner`) that runs builds directly on the host or in a fresh macOS VM.
- An operator CLI (`oore`) for install, setup, upgrades, and runner management, and a web UI for everything else.

## What you can do

- **Start the day from Home.** It lists what needs attention across every app, the worst first, then the builds and releases under way. The sidebar marks each app that needs you. [Tour the demo](https://demo.oore.build).
- **Keep pipelines in the repository.** A `.oore.yaml` file names one or more workflows. Oore finds the files in the repository, shows what will run, and lets you pick the workflow when you start a build. Pushes and pull requests fan out to every workflow they trigger. [Files, pipelines, and workflows](https://docs.oore.build/concepts/files-pipelines-workflows).
- **Sign once per app.** Store Android keystores and iOS certificates in the app's signing library, and let each workflow sign by name. The runner injects the keystore into Gradle, so apps need no committed keys. [Use the project signing library](https://docs.oore.build/build/sign/project-library).
- **See why a build failed.** The build page leads with the step and the tests that failed, then the steps, the log, the tests, the files, and the release notes. Pull request checks report app size against the base branch and can fail on a size budget. [See builds on pull requests](https://docs.oore.build/build/run/pull-request-checks).
- **Ship through environments.** Promote a build from internal testing to beta and production, with approvers per environment. Set staged rollouts to an exact percentage. Releases puts every rollout and review in one list, stopped ones first, with store refusals and crash rates on each release. [Promote builds between environments](https://docs.oore.build/build/distribute/environments).
- **Hand builds to testers.** QA Viewers sign in on their phone, install the latest build from any iPhone browser or on Android, and send feedback that lands on the build. A share link sends one file without an account. [Share builds with testers](https://docs.oore.build/build/distribute/testers).
- **Scale out on your own Macs.** Run several builds at once on one Mac, add runners on other Macs, and isolate builds in VMs that start from a warm image per app. [Run builds in VMs](https://docs.oore.build/operate/runners/vm-isolation).
- **Let the team in.** Turn on Remote mode with OIDC, invite people, and give many of them app roles at once. [Let the team sign in](https://docs.oore.build/team/access).

## Screenshots

<picture><source media="(prefers-color-scheme: dark)" srcset="shared/media/product/demo-dashboard-dark.png" /><img src="shared/media/product/demo-dashboard.png" alt="Oore Home listing what needs attention across apps, starting with a blocked App Store release" /></picture>

| Failed build                                                                                                                                                                                                                                                             | Builds                                                                                                                                                                                                                                                                                            |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| <picture><source media="(prefers-color-scheme: dark)" srcset="shared/media/product/demo-build-detail-dark.png" /><img src="shared/media/product/demo-build-detail.png" alt="A failed build with the test that failed, its steps, release notes and details" /></picture> | <picture><source media="(prefers-color-scheme: dark)" srcset="shared/media/product/demo-builds-dark.png" /><img src="shared/media/product/demo-builds.png" alt="The builds table with the state, commit, branch and duration of each build" /></picture>                                          |
| **App**                                                                                                                                                                                                                                                                  | **App releases**                                                                                                                                                                                                                                                                                  |
| <picture><source media="(prefers-color-scheme: dark)" srcset="shared/media/product/demo-app-dark.png" /><img src="shared/media/product/demo-app.png" alt="An app page with what needs attention, install links and releases" /></picture>                                | <picture><source media="(prefers-color-scheme: dark)" srcset="shared/media/product/demo-environments-dark.png" /><img src="shared/media/product/demo-environments.png" alt="An app's releases with a staged rollout at 20 percent, a halted rollout and a blocked App Store release" /></picture> |

## Prerequisites

- A Mac on `arm64` (Apple silicon) or `x86_64` (Intel) with administrator access
- `curl`, `tar`, `ssh-keygen`, and the macOS system `/usr/bin/stat`, `/usr/bin/lockf`, and `/usr/bin/shasum`
- Flutter and the platform tools your app builds with. See [Check that your Mac is ready](https://docs.oore.build/start/prerequisites).

For source development, also install [Rust](https://rustup.rs/) and [Bun](https://bun.sh/).

`oore install` manages macOS hosts only. A Web node can also run on Linux from the published web archive; see [Run a Web node on Linux](https://docs.oore.build/operate/deploy/linux-web-node).

## Quick start

```bash
# Install the latest stable Oore CLI
curl -fsSL https://oore.build/install | bash

# Choose this device role and continue to setup
~/.oore/bin/oore install
```

The download script verifies a signed release manifest and installs only the `oore` CLI. The guided command then offers five device roles:

| Role          | Purpose                                                          |
| ------------- | ---------------------------------------------------------------- |
| Complete      | Run the control plane, local web UI, and builds on this Mac.     |
| Control plane | Manage pipelines and runners without a local web UI or runner.   |
| Runner        | Run builds for a control plane on another Mac.                   |
| Web node      | Serve the web UI for a control plane on another Mac.             |
| CLI only      | Connect the CLI to a ready control plane without local services. |

Interactive installation continues to `oore setup`. SSH sessions use terminal setup. Local Complete installations use browser setup by default.

Or run Oore and an Android runner in Docker, on Linux or anywhere else, and add a Mac later for iOS:

```bash
curl -fsSLO https://oore.build/compose.yaml
docker compose up -d
docker compose exec oore link
```

The images start with v0.1.54. For an alpha, first put `OORE_VERSION=alpha` in a file named `.env` beside `compose.yaml`. See [Run Oore in Docker](https://docs.oore.build/start/docker).

Then follow the docs for your first app:

- [Install Oore on one Mac](https://docs.oore.build/start)
- [Ship an Android app to testers](https://docs.oore.build/start/android/first-build)
- [Ship an iOS app to TestFlight](https://docs.oore.build/start/ios/first-build)
- [Decide which setup you need](https://docs.oore.build/concepts/which-setup)
- [Known limitations](https://docs.oore.build/reference/known-limitations)
- [Report an issue](https://docs.oore.build/operate/support/report-an-issue)

Install prerelease channels:

```bash
# Bootstrap the CLI from the latest alpha
curl -fsSL https://oore.build/install | OORE_CHANNEL=alpha bash
~/.oore/bin/oore install

# Bootstrap the CLI from the latest beta
curl -fsSL https://oore.build/install | OORE_CHANNEL=beta bash
~/.oore/bin/oore install
```

Check for an update:

```bash
oore update --check
```

`oore update` updates ready Complete and Control plane installations in place. It drains active runner work, creates a backup, restarts managed services, and restores the prior release if verification fails. Use `oore-web update` on a separate Web node. See [Upgrade Oore](https://docs.oore.build/operate/maintain/upgrade) for the full procedure.

## Development (from source)

```bash
make setup
make dev
```

Open the local URL printed by Vite. Run `make setup-token` in another terminal
if you need a setup token. Ctrl-C stops both processes. See the
[contributor guide](CONTRIBUTING.md#working-across-core-and-web) for custom
checkouts, preview SDKs, and the web update workflow.

To explore the UI with seeded data and no daemon, run `make dev-demo`. It opens signed in as the owner; sign out to pick another demo account. This is the same demo as [demo.oore.build](https://demo.oore.build).

Notes:

- `make dev-fresh-setup` resets development state, builds the project, and starts the daemon.
- It also starts a Cloudflare quick tunnel and prints the public URL.
- Disable the tunnel with `OORE_DEV_ENABLE_TUNNEL=0 make dev-fresh-setup`.
- The default setup mode uses a token for the hosted UI.
- Use `OORE_DEV_SETUP_MODE=cli make dev-fresh-setup` for CLI-based OIDC setup.
- Development commands store state in `~/.oore/dev.noindex`.

## Project structure

```
tools/web/               Standalone oore-web server and updater
contracts/               Core API, CLI, pipeline, and daemon reference files
crates/oored/            Daemon — Axum HTTP server
crates/oore/             Operator CLI — Clap (includes `oore runner`)
crates/oore-runner/      Build execution library
crates/oore-contract/    Shared data types (Serde structs)
crates/oore-ops/         Operations shared by the CLI and the MCP server
crates/oore-google-play/ Google Play Developer API client
crates/oore-import/      `oore import` from other CI systems
crates/oore-cli-ui/      Shared terminal presentation for the CLIs
crates/oore-fakes/       Stand-ins for Apple, Google, GitHub, and GitLab (tests only)
shared/media/            Product screenshots used by the README
```

## Documentation

[Oore Docs](https://github.com/oore-ci/oore-docs) hosts the Astro and
Fumadocs source. Run `make setup-docs` and `make dev-docs` to preview it
with the current core contracts. The release bot proposes validated docs
updates in one rolling PR for `tools/docs.commit`, which core CI and channel previews build. The live
site does not wait for that pin: see [Website](#website). See the [contributor guide](CONTRIBUTING.md#building-documentation)
for local checkouts and reference generation.

## Product UI

[Oore Web](https://github.com/oore-ci/oore-web) contains the Solid application.
`make setup-web` creates a sibling checkout at the pinned commit when missing
and installs its locked dependencies. It leaves an existing checkout on its
current revision. Set `WEB_DIR` to use another checkout.

The Sync Oore Web workflow proposes validated commits from web's `main`
in one rolling pull request. Review and merge the pin in `tools/web.commit`
to include that revision in the next release. CI checks the locked client
against the daemon schema and validates the launcher. The release builds the pin from the tagged core revision. Production
assets feed both Pages and the downloadable bundles. Demo assets are separate.
Historical tags containing `apps/web` retain their bundled UI. To roll back the
UI, pin a compatible earlier commit and ship a new core release.

## Standalone web runtime

`make build-web` builds the production UI in `$(WEB_DIR)/dist`. Run
`make validate-web-launcher` to build the UI and check the native launcher,
or `make validate-web-dist WEB_DIST=/path/to/dist` to check a prebuilt UI.
The release workflow uses the same production directory for hosted deployment
and every web bundle. The installed launcher in `bin/oore-web` still resolves
`web-dist` beside `bin`. Demo builds are for the demo deployment only.

## Website

The [oore.build source](https://github.com/oore-ci/oore-website) lives separately.
Merging to its `main` puts the change live a few minutes later, with no Oore
release. The **Publish sites** workflow here does that for the website
and the docs. The site repository starts it once the commit has passed CI,
with the `PUBLISH_SITES_TOKEN` secret. You can also dispatch it yourself. To take a change back, revert it on `main`.
Core owns the Pages worker, headers, and installer endpoints.

## Releases

Releases are published via GitHub Actions.

- A merge to `alpha` creates a `vX.Y.Z-alpha.N` prerelease.
- A merge to `beta` creates a `vX.Y.Z-beta.N` prerelease.
- A merge to `stable` creates a `vX.Y.Z` release.
- A tag builds macOS artifacts, deploys the hosted app, demo, and installer, and publishes a GitHub release.

The release workflow requires two protected secrets:

- `OORE_RELEASE_SIGNING_KEY` contains the Ed25519 private key.
- `OORE_RELEASE_PUBLICATION_TOKEN` has `Administration: read`, `Contents: write`, and `Workflows: write` for this repository only.

The Ed25519 public key must match [`tools/release-signing-key.pub`](tools/release-signing-key.pub).

Advance `workspace.package.version` in `Cargo.toml` before each release. The autotag workflow never increments patch versions.

## Contributing

- Read [CONTRIBUTING.md](CONTRIBUTING.md) before you submit a pull request.
- Read [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) for community rules.
- Use [SUPPORT.md](SUPPORT.md) for support and issue reporting.

## License

[MIT](LICENSE)

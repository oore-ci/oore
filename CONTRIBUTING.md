# Contributing to Oore

## Repository boundaries

Start in the repository that owns the change. Core coordinates releases and
self-hosted upgrades. Each release uses the full commit IDs recorded in that
core revision.

| Repository                                                  | Owns                                                                               | How core consumes it                                                                                |
| ----------------------------------------------------------- | ---------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------- |
| [oore](https://github.com/oore-ci/oore)                     | Daemon, CLI, runner, contracts, native web runtime, installers and release tooling | Builds and signs the release bundles                                                                |
| [oore-web](https://github.com/oore-ci/oore-web)             | Solid UI and demo                                                                  | Rolling PR for `tools/web.commit`                                                                   |
| [oore-docs](https://github.com/oore-ci/oore-docs)           | Docs site and authored guides                                                      | Rolling PR for `tools/docs.commit`                                                                  |
| [oore-website](https://github.com/oore-ci/oore-website)     | Marketing site                                                                     | Manual update to `tools/website.commit`                                                             |
| [oore-client-js](https://github.com/oore-ci/oore-client-js) | JavaScript SDK generator and npm package                                           | `tools/client-js.commit` selects the preview generator. Web locks the published package separately. |

Keep the [brand guidelines and artwork](shared/brand/BRAND.md) in core.
Copy changed assets into each affected site in its own PR. Sites build from
their own files. The screenshots in `shared/media/product/` illustrate the core README.

## Requirements

Install these tools before you start:

- Rust and Cargo
- Bun and Node.js 24
- actionlint (`make install-actionlint`)
- Go
- ShellCheck

## Setup

Fork the repository, then clone your fork.

```bash
git clone https://github.com/<your-name>/oore.git
cd oore
make setup
```

`make setup` installs core tooling and sets up `../oore-web` and `../oore-docs`.
Missing siblings start at their pinned commits with detached HEADs. Create
a branch in each checkout you plan to edit. Existing checkouts stay on their
current revisions, so local validation can differ from CI. Pass `WEB_DIR`
and `DOCS_DIR` to each Make invocation if your checkouts live elsewhere.

## Working across repositories

- **UI or guide only** — Run `make dev` or `make dev-docs` from core. Merge the
  source PR first, then review the rolling pin PR in core.
- **API or CLI** — Update the [reference contracts](#reference-contracts)
  in the same core PR. Test the [preview SDK](#try-an-api-change-before-publishing-the-sdk)
  for API changes and [preview the docs](#cross-repository-previews) for
  reference changes. Link paired PRs and verify the final pins together.
- **Website** — In a separate `oore-website` checkout, run
  `bun install --frozen-lockfile`, then `make dev` and `make validate`.
  After CI passes, propose the reviewed commit in core. Core stages the
  installer scripts, worker and headers. The local site omits those routes.
- **Installer or runtime** — Edit `scripts/`, `tools/website/` or `tools/web/`
  in core. For bootstrap changes, use `make smoke-install` on a clean host. Run
  `make validate-web-launcher` for the standalone server and updater.

## Local checks

Create a branch for one focused change.

```bash
git switch -c fix/short-description
```

Use the root Makefile for common tasks.

```bash
make dev-web
make validate-frontend
make validate-rust
make validate
```

Run the smallest relevant check during development. Run `make validate` before
you open a pull request.

For interface changes, inspect the result at desktop and compact widths. Check
keyboard navigation, focus order, loading states, empty states, and errors.

## Reference contracts

Core owns `contracts/`. The daemon and CLI embed `contracts/openapi.json`,
and the MCP resource embeds `contracts/reference/oore-yaml-v2.mdx`.
Rust builds and SDK previews can use these files without the docs app.

| Change                       | How to update the reference                                                                                                                 |
| ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| Rust API                     | Run `make gen-openapi` and commit `contracts/openapi.json`.                                                                                 |
| CLI commands or flags        | Run `make gen-cli-reference` and commit `contracts/cli/commands.mdx`. The version-specific `commands.json` export is ignored.               |
| Daemon error catalog         | Run `make gen-error-codes` to refresh the table in `contracts/reference/errors.mdx`.                                                        |
| Pipeline or webhook behavior | Edit the schema in `contracts/schema/` and the relevant page in `contracts/reference/`. Run `make test-rust` for parser and payload checks. |

Run `make gen-docs-reference` to refresh all generated files and
`make check-docs-reference` to check them without rewriting anything.
`make test-rust` checks authored pipeline examples when a sibling docs
checkout is available. CI checks those examples at the exact docs pin.

## Building documentation

The Astro site lives in [Oore Docs](https://github.com/oore-ci/oore-docs).
Run `make setup-docs` to create a sibling checkout at the pinned revision
and install its locked dependencies. An existing checkout stays on its
current branch. Set `DOCS_DIR` to use a different path.

Run `make dev-docs` to preview the current core reference files or
`make validate-docs` to run the site checks and verify its output. Both
refresh the ignored reference inputs from this checkout. Run
`make sync-docs-reference` to refresh a running dev server.

### Rolling docs updates

**Sync Oore Docs** checks the tip of `oore-ci/oore-docs` main every 30 minutes.
It requires a successful Validate push run for that exact SHA and a forward
change from `tools/docs.commit`. The release bot maintains one
`automation/oore-docs` PR. Review the linked range, preview and core checks
before merging. Keep unrelated changes off that branch. Closing a proposal
suppresses it until a newer SHA arrives. Run `bash tools/sync-docs-pin.sh`
for a read-only check. Manual workflow dispatch also defaults to a dry run.

### Cross-repository previews

Docs PRs build against core master. Core validates the pinned site with the
contracts from the **core revision being tested or released**. Authored
pipeline examples run through the Rust parser and schema tests. The
standalone site's `tools/core.commit` is a local development default.

Core validation runs that build docs upload two seven-day artifacts.
`docs-preview-<sha>` contains the static site. `docs-contracts-<sha>`
contains the reference inputs and is available even if the site build fails.
Extract the latter, then run these commands in the docs checkout.

```sh
make sync-reference CONTRACTS_DIR=/path/to/extracted-contracts
make validate
make preview
```

For paired PRs, dispatch **Validate** on the docs branch with the full
core SHA. Preview builds do not deploy or qualify a commit for the rolling
PR. If the changes must land together, pin the reviewed docs SHA directly
in the core PR and verify its preview before merging.

The build job produces a static artifact. The Pages job downloads it
without running the docs build with deployment credentials. Historical
tags containing the bundled Astro app use their own source and Makefile.
SDK consumers should read `contracts/openapi.json` from a published tag,
using `apps/docs/public/openapi.json` only for tags missing the new path.

## Working across core and web

Run `make dev` to start the daemon and Vite together. For example,
`make dev WEB_DIR=../my-web OORED_DEV_LISTEN_ADDR=127.0.0.1:9090` forwards
the UI's API calls to port 9090. To use a running daemon, run
`OORED_URL=http://127.0.0.1:9090 make dev-web`. Use `make web-status` to
compare your checkout and local changes with the release pin. Create a web
branch before editing a newly cloned detached checkout.

### Try an API change before publishing the SDK

From core, with the matching web branch checked out, run these commands.

```sh
make gen-openapi       # refresh the schema after changing the Rust API
make preview-sdk       # build dist/sdk-preview/client.tgz
make check-web-preview # run UI tests, type checks and the production build
make dev-web-preview   # use a separately running daemon, e.g. make run-daemon
```

The generator uses the exact oore-client-js revision in `tools/client-js.commit`
from a sibling checkout when available, otherwise from GitHub. Rebuild after
schema changes. The preview runs in a disposable directory with a temporary
lockfile. The dev server links your live web `src` directory. Restart it after
changing config or static files. Neither command changes your installed client.

The **Preview web SDK** workflow builds the same package for schema PRs or
manual runs and tests it with the pinned UI. Download the artifact within
seven days, extract it and run `make check-web-preview SDK_PREVIEW=/path/to/client.tgz`
against the corresponding core schema. Only use trusted builds. Artifacts
are visible to workflow readers. The package is marked private and never
published to npm.

Preview checks leave the normal compatibility check in place. Before merging
an API change, publish the matching client, update web's dependency and lockfile,
then include that validated web SHA in the core API PR if both must land together.

### Review web updates

Every 30 minutes **Sync Oore Web** checks the tip of web's `main`. A successful
Validate run for that exact SHA allows a forward update to `tools/web.commit`.
The release bot refreshes one `automation/oore-web` PR. Review the linked range
and the current core checks before merging. Keep other edits off this branch.
Run `bash tools/sync-web-pin.sh` for a read-only check. Workflow dispatch also
defaults to a dry run. For a rollback, manually pin the compatible SHA and
pause scheduled sync if you need to hold that revision.

## Pull requests

Keep each pull request focused. Explain the problem, the change, and the manual
checks. Link the related issue when one exists.

Use conventional commit messages, such as:

```text
fix(auth): reject an expired setup token
feat(runners): show runner capacity
docs: clarify local setup
```

Do not commit credentials, local data, generated build output, or internal work
notes.

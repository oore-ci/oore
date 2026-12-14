# Contributing to Oore

Thank you for contributing to Oore.

## Requirements

Install these tools before you start:

- Rust and Cargo
- Bun
- Go
- ShellCheck

## Setup

Fork the repository, then clone your fork.

```bash
git clone https://github.com/<your-name>/oore.git
cd oore
make setup
```

The UI lives in [oore-web](https://github.com/oore-ci/oore-web). Set
`WEB_DIR` to use a checkout outside the default `../oore-web` location.
`make setup-web` installs dependencies without switching an existing checkout.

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
| Rust API                     | Run `make gen-openapi` and commit both JSON files.                                                                                          |
| CLI commands or flags        | Run `make gen-cli-reference` and commit `contracts/cli/commands.mdx`. The version-specific `commands.json` export is ignored.               |
| Daemon error catalog         | Run `make gen-error-codes` to refresh the table in `contracts/reference/errors.mdx`.                                                        |
| Pipeline or webhook behavior | Edit the schema in `contracts/schema/` and the relevant page in `contracts/reference/`. Run `make test-rust` for parser and payload checks. |

Run `make gen-docs-reference` to refresh all generated files and
`make check-docs-reference` to check them without rewriting anything.
`make test-rust` also reads authored pipeline examples from the docs app.
Set `OORE_DOCS_CONTENT` to test another content directory.

The docs app links to the core reference pages and schema. Keep
`apps/docs/public/openapi.json` as a regular, byte-identical copy while
`oore-client-js` downloads that raw path from release tags. A Git symlink
would serve the target path as text. `make build-docs` checks these inputs
and verifies the published files and reference routes.

## Verify the extracted documentation

[Oore Docs](https://github.com/oore-ci/oore-docs) contains the standalone
Astro site. Releases still publish `apps/docs` during the transition.
Keep authored changes in both trees until the release build switches over.
For generated pages, edit only the core contracts.

Run `make validate-extracted-docs` after installing core dependencies.
It builds the bundled site and the exact revision in `tools/docs.commit`
using this checkout's contracts, then compares the complete output. It
uses the pinned Git objects from `../oore-docs` or `DOCS_DIR` when available
and fetches them otherwise. Your sibling working files stay untouched.

To preview uncommitted edits in the sibling checkout, run
`make -C ../oore-docs setup CORE_DIR="$PWD"` and `make -C ../oore-docs dev`.
Run `make -C ../oore-docs sync-reference CORE_DIR="$PWD"` after regenerating
contracts. No Rust toolchain is needed to build the standalone site.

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

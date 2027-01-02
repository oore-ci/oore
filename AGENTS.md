# Repository guidance

## Agent behavior

- Consult the Visualize skill before explanations. Create a visual only when it materially improves the explanation.
- Be concise, direct, and candid.
- Challenge weak assumptions. Distinguish verified facts from uncertainty.
- Ground research in authoritative, current sources. Link important evidence.
- Preserve the original goal and constraints.
- Finish authorized work end to end. Verify the actual result before claiming completion.
- Ask questions only when a decision is materially ambiguous, risky, or requires approval.
- Use relevant skills.
- Spawn subagents only for genuinely independent work. Synthesize their findings.
- Keep changes focused and simple.
- Avoid unrelated edits, unnecessary abstractions, and low-signal tests.
- Test observable behavior. Review substantial changes.
- Validate user-facing work in the real interface when applicable.
- Preserve unrelated work.
- Never take destructive, production, or external actions beyond the user's authorization.
- Report meaningful blockers, outcomes, and evidence without noisy progress.

## Layout

| Path                            | Holds                                                                |
| ------------------------------- | -------------------------------------------------------------------- |
| `crates/oored`                  | Daemon: HTTP API, scheduler, MCP server at `/mcp`, SQLite migrations |
| `crates/oore`                   | The `oore` CLI, including the runner command                         |
| `crates/oore-runner`            | Build execution (library)                                            |
| `crates/oore-ops`               | Operations shared by the CLI and MCP                                 |
| `crates/oore-contract`          | API types, OpenAPI export, pipeline file                             |
| `crates/oore-google-play`       | Google Play and Firebase clients                                     |
| `crates/oore-import`            | `oore import` from other CI systems                                  |
| `crates/oore-cli-ui`            | Terminal presentation                                                |
| `crates/oore-fakes`             | Stand-ins for Apple, Google, GitHub and GitLab (tests only)          |
| `contracts/`                    | OpenAPI, CLI reference, guides, pipeline schema                      |
| `tools/`, `scripts/`, `docker/` | Release and dev tooling, installer, images                           |

The web app is oore-ci/oore-web, the docs oore-ci/oore-docs, the website
oore-ci/oore-website and the TypeScript client oore-ci/oore-client-js.
Decisions and their reasons are in `docs/adr/`.

## Commands

| Task                         | Command                                                            |
| ---------------------------- | ------------------------------------------------------------------ |
| First checkout               | `make setup` (clones the pinned web and docs next to this one)     |
| Daemon and web UI            | `make dev`                                                         |
| Rust checks                  | `make validate-rust`                                               |
| The stricter lint CI runs    | `make lint-rust-full`                                              |
| Whole releases on stand-ins  | `make test-whole-release`                                          |
| Hunt flaky tests             | `make flake-hunt ROUNDS=16 COPIES=8`                               |
| Measure daemon speed         | `make perf-instance`, `make perf-compare` (`tools/perf/README.md`) |
| One Rust test                | `cargo test -p <crate> --locked <name>`                            |
| Workflows, shell, tool tests | `make validate-ci` (needs actionlint and ShellCheck)               |
| Copy and terminology check   | `make check-copy`                                                  |
| Web app and client match     | `make validate-frontend`                                           |
| Docs site                    | `make validate-docs`                                               |
| Regenerate contracts         | `make gen-docs-reference`                                          |

Skills in `.claude/skills/` cover choosing checks, changing the API, adding a
CLI command or MCP tool, and releases.

## Traps

- Never edit a migration that has been released. Add the next number in
  `crates/oored/migrations`, after checking open pull requests for the same one.
- A transaction that reads and then writes opens with `BEGIN IMMEDIATE`, or a
  busy database answers `database is locked` at once.
- Tests copy an already migrated database (`test_db::pool()`). Never assert
  wall-clock time.
- Draft pull requests skip CI. Marking one ready starts it.

## Product boundaries

- Keep frontend and backend code separate.
- Remote mode signs people in with OIDC or a trusted proxy.
- Passwordless local login needs a loopback client. In a container, or for
  recovery in Remote mode, it needs a one-time link instead.
- The backend runs on macOS, or on Linux in the Docker images. Linux also runs
  the CLI, the Web node and host runners for Android. iOS and macOS builds need
  a Mac.
- Keep `ci.oore.build` as a UI-only hosted service.
- Keep `oored` for daemon lifecycle commands.
- Keep `oore` for setup, administration, and operator commands.

## Frontend

- Use Bun for frontend package and tool commands.
- The product UI lives in oore-ci/oore-web. Pin a reviewed full commit in `tools/web.commit`.
- Keep the standalone server and updater in `tools/web`. Keep demo output out of release bundles.
- Never commit PR screenshots to the repository. Attach them to the pull request instead.
- The Astro and Fumadocs site lives in oore-ci/oore-docs. Pin its reviewed SHA in `tools/docs.commit`.
- Keep contract files in `contracts/`. Build the pinned docs with the release revision’s contracts.
- The website lives in oore-ci/oore-website. Keep installer and Pages routing here.
- `publish-sites.yml` puts the main branch of oore-website and oore-docs live. Neither needs a release.

## Backend

- Keep `/v1/public/setup-status` free of sensitive data.
- Protect setup mutations with a token.
- Disable setup mutations after setup reaches `ready`.
- Keep the Local Only first-login setup exception.

## Releases

- The Release train workflow ships `master` to `alpha` nightly and bumps the workspace version after a stable release.
- Run Release train with channel `stable` to promote the newest published alpha to `stable`.
- Merge to `alpha` for `vX.Y.Z-alpha.N` releases.
- Merge to `beta` for `vX.Y.Z-beta.N` releases.
- Merge to `stable` for `vX.Y.Z` releases.
- Validate `master` without automatic tags.
- Bump the workspace version with `make bump-version VERSION=X.Y.Z`.

## Maintenance

- Follow `shared/brand/BRAND.md` for user-facing copy, terminology, and US English mechanics. Run `make check-copy` after editing docs or user-facing strings.
- This file and `.claude/skills/` are tracked. Fix them in the change that makes
  them wrong.
- Add a root Make target for each build, test, lint, or development command.
- Use conventional commit messages.
- Run `make validate` before handoff. If the machine cannot run a part of it,
  say which.

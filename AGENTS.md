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

## Product boundaries

- Keep frontend and backend code separate.
- Use OIDC for non-loopback access.
- Allow passwordless local login only on loopback.
- Target macOS for the V1 backend runtime.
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

- Add a root Make target for each build, test, lint, or development command.
- Use conventional commit messages.
- Run `make validate` before handoff.

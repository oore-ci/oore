---
name: release
description: Explain or, when a person asks for it, run an Oore alpha or stable release, and check that it published.
---

# Release

Only release when a person asked for this release. Stable always needs their
explicit word.

- Alpha: `gh workflow run release-train.yml --ref master -f channel=alpha`. It
  also runs nightly. Add `-f dry-run=true` to see the move without making it.
- Stable: `gh workflow run release-train.yml --ref master -f channel=stable`,
  with `-f tag=vX.Y.Z-alpha.N` to promote one other than the newest alpha.

The train opens a pull request into the release branch, `autotag.yml` cuts the
tag, and `release.yml` builds and publishes. Release pull requests use a merge
commit, never squash.

Before an alpha, include the newest web app by merging the `automation/oore-web`
pull request, if one is open and wanted. A stable release has only what its alpha
had.

Afterwards check the Release run is green and the GitHub release exists:
`gh api repos/karyalabs/oore/releases/tags/<tag>`.

The website and docs do not need a release. `publish-sites.yml` puts their
`main` live.

# 0004: Releases move from master to alpha to stable

Status: accepted

## Decision

The Release train workflow ships `master` to `alpha` nightly, and promotes a
published alpha to `stable` when a person asks. Merging into a release branch
tags it. Release pull requests use merge commits.

## Why

Stable is what was already tried as an alpha. A squashed release pull request
broke the next nightly train, because the branches no longer shared history.

## Consequences

A fix reaches stable through an alpha. The workspace version moves on after a
stable release.

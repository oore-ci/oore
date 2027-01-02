# 0006: Release tests run against stand-in services

Status: accepted, December 2026 (#1311)

## Decision

`crates/oore-fakes` holds stateful local servers for Apple, Google, GitHub, and
GitLab, written from their public documents and never from what Oore expects.
Whole releases run on a real daemon and runner against them. The switches
(`OORE_STAND_IN_*`) accept loopback addresses only.

## Why

Tests that mock what our own code expects cannot show that the code reads the
real service wrongly. The stand-ins found such bugs.

## Consequences

`oore-fakes` stays a dev-dependency. Client changes come with the stand-in
behavior they rely on. Real services can still differ.

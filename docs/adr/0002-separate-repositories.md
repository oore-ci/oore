# 0002: Web, docs, website and client live apart from core

Status: accepted, December 2026

## Decision

The web app (oore-web), docs (oore-docs), website (oore-website) and TypeScript
client (oore-client-js) have their own repositories. Core pins the web app and
docs by full commit (`tools/web.commit`, `tools/docs.commit`). Core keeps the
web server, updater, signing, installer, Pages routing and every deployment
credential. The website and docs go live from `main` without a release.

## Why

Each part changes at its own pace, and a text fix should not wait for a product
release. Repositories that build untrusted changes hold no deployment secrets.

## Consequences

A change across core and web needs several pull requests in order. The product
UI and demo still ship with releases.

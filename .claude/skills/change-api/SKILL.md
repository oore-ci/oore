---
name: change-api
description: Change an HTTP API route, request or response type in Oore, and carry it through the OpenAPI contract, agent access, the TypeScript client and the web app.
---

# Change the API

1. Change the types in `crates/oore-contract` and the handler in `crates/oored`.
2. Label the operation in `crates/oored/src/mcp/exposure.rs`: what agents may
   read or change, or why only a person does. Unlabelled operations fail tests.
3. `make gen-openapi`, and commit `contracts/openapi.json`.
4. If errors changed, `make gen-error-codes`. Keep error messages and hints
   aligned with `shared/brand/BRAND.md` (US English, `app` not `project`,
   sentence-case hints ending with a period).
5. Try the web app against it before any publish: `make preview-sdk`, then
   `make check-web-preview`.
6. `make validate-rust lint-rust-full test-whole-release`.

## Keeping the client in step

`make check-client-openapi` fails CI unless the `@oore/client` that the pinned
web app locks was generated from exactly this spec. So a spec change needs:

1. A pull request in oore-ci/oore-client-js with the regenerated package
   (see its `AGENTS.md`), then its release pull request merged and on npm.
2. A pull request in oore-ci/oore-web that bumps `@oore/client` and `bun.lock`.
3. `tools/web.commit` here moved to that web commit, in this same change.

Merging and publishing need a person's approval. Prepare the pull requests,
then say which order to merge them in.

Keep the API backward compatible. Older CLIs and runners talk to newer daemons.

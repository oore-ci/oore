# 0003: Core owns the contracts and the client must match them

Status: accepted

## Decision

Core publishes the OpenAPI spec, CLI reference, guides and pipeline schema in
`contracts/`. The spec and CLI reference are generated from the code. `@oore/client` is generated from the spec. CI compares the
client the web app locks with the daemon's spec and requires them to be equal.

## Why

A nearly matching client fails at run time, in front of a person.

## Consequences

Every spec change needs a client release and a web dependency bump before the
core pull request can pass. `make preview-sdk` lets you try it before then.

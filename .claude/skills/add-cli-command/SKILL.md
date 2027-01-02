---
name: add-cli-command
description: Add or change an `oore` CLI command, an MCP tool or a built-in guide.
---

# Add a CLI command or MCP tool

One operation serves both (`docs/adr/0001-one-definition-for-cli-and-mcp.md`).

1. In `crates/oore-ops`, write a struct that implements `Op` (`src/op.rs`):
   `META`, `Out` (what `--json` prints), `View` (what an agent gets, without
   nulls), `run`, `view`, `text`. Writes use `Act`, which adds dry-run and a
   question first. Add it to `REGISTRY`.
2. The struct is the clap arguments and the tool's input schema. Give every
   argument a doc comment: it is the help text. Follow the terminology and
   writing mechanics in `shared/brand/BRAND.md` (US English, `app` not
   `project`, no contractions, no leaked MCP arg names in CLI help).
3. In hints write `[operation]`, such as `[list_apps]`. Each side shows its own
   name for it.
4. Add sample arguments in `crates/oored/src/mcp/ops.rs`
   (`operations_do_what_they_say`), or that test panics.
5. For a command, set `META.command` and declare the subcommand in `crates/oore`
   with `about = X::META.about`. A new top-level command also goes in `GROUPS`
   (`crates/oore/src/help.rs`); add `EXAMPLES` where flags alone are unclear.
6. A guide is a file in `contracts/guides` (title, one summary line, short
   steps, at most 4,000 bytes) plus a `guide!()` line in
   `crates/oore-ops/src/guides.rs`.
7. Exit codes are in `crates/oore-ops/src/exit.rs`.
8. `make gen-cli-reference`, then
   `make validate-rust lint-rust-full test-whole-release`. `make test-rust` runs
   the MCP tests twice, the second time through `oore mcp`.

Tests keep the MCP tool list at 40 tools and 40,000 bytes or fewer. Extend
`find` or `read_data` before adding a tool.

oore-docs checks command usage against `contracts/`. A changed command usually
needs a docs pull request, and `tools/docs.commit` moved to it.

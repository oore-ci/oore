# 0001: CLI commands and MCP tools are defined once

Status: accepted, December 2026 (#1154)

## Decision

Each operation is one `Op` in `crates/oore-ops`. The CLI takes its arguments
and help from it, and the daemon's MCP server takes its tool and schema from it.

## Why

Two hand-written surfaces drift: names, arguments and behaviour differ, and a
feature reaches people without reaching agents.

## Consequences

The MCP server runs inside the daemon. `oore mcp` bridges it over stdio. The
tool list has a tested size limit, so not every command gets its own tool.

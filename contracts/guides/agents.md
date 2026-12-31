# Let an agent or script use Oore

Make a token that can do only what it should, then use the CLI, the API or MCP.

1. Make a token: `oore token create --name claude-code`. It can read and build. Add what else it may do with `--ability`: `release-operate`, `release-manage`, `manage` or `read-admin`. Limit it with `--app Kite`. With `--ask-first release-manage` a person has to approve each such call.
2. **CLI:** set `OORE_URL` and `OORE_TOKEN`. `oore whoami` shows what the token may do. `oore find "what you want to do"` finds the command, every command takes `--json`, and exit code 2 means a person has to act. A JSON error says `needs_ability` when only the token is short of something, and `retryable` when the same call may work later.
3. **MCP:** an owner turns on **Settings > AI and agents > MCP server**. Then, in Claude Code: `claude mcp add --transport http oore $OORE_URL/mcp --header "Authorization: Bearer $OORE_TOKEN"`. For clients that start a program: `oore mcp`.
4. **API:** `oore api --list` lists every operation, and `oore api <operation> --describe` says what one takes.
5. Teach an app's repository about Oore: `oore init --agents` writes instructions for coding agents.

A token that acts as a machine and not as you: make a service account under **Settings > Users** and pass `--service-account`. See, replace and revoke tokens: `oore token list`, `oore token rotate`, `oore token revoke`.

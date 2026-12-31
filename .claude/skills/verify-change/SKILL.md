---
name: verify-change
description: Pick and run the checks CI will run for the files you changed in this repository, before handing off or opening a pull request.
---

# Verify a change

1. List what changed: `git diff --name-only origin/master...HEAD` plus
   uncommitted files.
2. Run every row that matches. `.github/workflows/validate.yml` has the exact
   path filters and wins over this table.

| Changed | Run |
| --- | --- |
| `crates/`, `Cargo.*`, `rust-toolchain.toml` | `make validate-rust lint-rust-full test-whole-release` |
| `contracts/` | The Rust row, then `make validate-docs validate-frontend` |
| `scripts/` | The Rust row, then `make validate-ci` |
| `tools/`, `.github/` | `make validate-ci` |
| `tools/web.commit`, `tools/web/` | `make validate-frontend` |
| `tools/docs.commit` | `make validate-rust validate-docs` |
| `Makefile` | `make validate lint-rust-full test-whole-release` |
| Only Markdown outside `contracts/` and `crates/` | `make format-check` |

3. Report each command with its result. Say which you could not run and why.

CI also runs `make smoke-install` for most CLI, runner and shared crate changes
and for `scripts/`. It installs and uninstalls Oore, so run it only on a
throwaway machine. CI repeats it in a macOS VM, which Linux cannot reproduce, and
macOS-only code is not compiled or tested on Linux.

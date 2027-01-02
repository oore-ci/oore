.PHONY: \
	build build-demo build-docs build-release-index build-web bump-version \
	check check-copy check-docs-dist check-docs-reference check-docs-types check-openapi check-rust \
	clean-dev-state compile-web-release-launchers deployment-header-smoke dev-demo dev-docs dev-fresh-setup dev-web doctor \
	deploy-demo deploy-demo-dist deploy-docs deploy-docs-dist \
	deploy-release-index-dist deploy-site-dist deploy-web deploy-web-dist \
	fix format format-check format-rust format-rust-check \
	gen-cli-reference gen-docs-reference gen-error-codes gen-openapi install-actionlint install-local \
	lint lint-docs lint-rust lint-rust-full lint-web lint-web-runtime \
	package-release-assets perf-compare perf-instance preview-docs preview-web \
	register-runner release-smoke run-daemon run-runner setup-token setup-web setup-docs sync-docs-reference \
	rust-target-size clean-rust-debug-dry-run clean-rust-debug \
	check-client-openapi smoke-install \
	test-deployment-headers test-docs test-rust flake-hunt test-tools test-whole-release test-web test-web-runtime \
	validate validate-ci validate-docs validate-frontend validate-rust \
	validate-shell validate-web-dist validate-web-launcher validate-workflows

RUNNER_DAEMON_URL ?= http://127.0.0.1:8787
CARGO_BUILD_JOBS ?= 4
export CARGO_BUILD_JOBS
RUNNER_CONFIG ?= $(HOME)/.oore/runner.json
RUNNER_SESSION_TOKEN ?=
RUNNER_NAME ?= $(shell hostname)
OORED_LOG_LEVEL ?= info
OORED_DEV_DATA_DIR ?= $(HOME)/.oore/dev.noindex
OORE_DEV_SETUP_STATE_FILE ?= $(OORED_DEV_DATA_DIR)/oore.db
OORED_DEV_LISTEN_ADDR ?= 127.0.0.1:8787
OORED_DEV_DAEMON_URL ?= http://$(OORED_DEV_LISTEN_ADDR)
OORE_DEV_ENABLE_TUNNEL ?= 1
OORE_DEV_SETUP_MODE ?= token
# Wrangler is Node-backed. Running it via `bunx --bun` has proven flaky on macOS
# (observed silent failures in CI and locally). Use the real `wrangler` binary
# by default and install/pin it in CI.
WRANGLER ?= wrangler
PAGES_PROJECT_WEB ?= oore-ci
PAGES_PROJECT_DEMO ?= oore-demo
PAGES_PROJECT_SITE ?= oore
PAGES_PROJECT_DOCS ?= oore-docs
PAGES_PROJECT_RELEASES ?= oore-releases
PAGES_RELEASES_BRANCH ?= production
PAGES_BRANCH ?=
PAGES_COMMIT_HASH ?=
PAGES_COMMIT_MESSAGE ?=
RELEASE_INDEX_SOURCE ?= dist/github-releases.json
RELEASE_INDEX_OUTPUT ?= dist/release-index
# Not a link to update. Installed CLIs and web servers recorded this name and
# refuse an index whose download URLs name another repository. GitHub redirects
# it to wherever the repository lives.
RELEASE_INDEX_REPOSITORY ?= oore-ci/oore.build
WEB_RELEASE_ENTRY ?= tools/web/oore-web.js
# Local development may use a sibling checkout. Releases only consume artifacts.
DOCS_DIR ?= ../oore-docs
DOCS_DIST ?= $(DOCS_DIR)/dist
WEB_DIR ?= ../oore-web
WEB_DIST ?= $(WEB_DIR)/dist
DEMO_DIST ?= $(WEB_DIR)/dist
WEB_RELEASE_OUTPUT ?= dist
RELEASE_TAG ?=
RELEASE_OUTPUT ?= dist/releases/$(RELEASE_TAG)
HEADER_SMOKE_BASE_DOMAIN ?= oore.build
RELEASE_FULL_ARM64_STAGE ?= dist/stage-arm64
RELEASE_FULL_X86_64_STAGE ?= dist/stage-x86_64
RELEASE_CLI_ARM64_STAGE ?= dist/stage-cli-darwin-arm64
RELEASE_CLI_X86_64_STAGE ?= dist/stage-cli-darwin-x86_64
RELEASE_WEB_DARWIN_ARM64_STAGE ?= dist/stage-web-darwin-arm64
RELEASE_WEB_DARWIN_X86_64_STAGE ?= dist/stage-web-darwin-x86_64
RELEASE_WEB_LINUX_ARM64_STAGE ?= dist/stage-web-linux-arm64
RELEASE_WEB_LINUX_X86_64_STAGE ?= dist/stage-web-linux-x86_64
RELEASE_CLI_LINUX_ARM64_STAGE ?= dist/stage-cli-linux-arm64
RELEASE_CLI_LINUX_X86_64_STAGE ?= dist/stage-cli-linux-x86_64
ACTIONLINT_VERSION ?= v1.7.12
# If PAGES_BRANCH is set (e.g. alpha/beta), deploy to a Pages preview branch.
# Important: avoid leaving behind extra whitespace in the shell command when unset.
# `$(if ...)` preserves the leading space in the "then" clause, while plain `:=` assignments do not.
PAGES_BRANCH_FLAG :=$(if $(strip $(PAGES_BRANCH)), --branch=$(PAGES_BRANCH),)
PAGES_COMMIT_HASH_FLAG :=$(if $(strip $(PAGES_COMMIT_HASH)), --commit-hash=$(PAGES_COMMIT_HASH),)
PAGES_COMMIT_MESSAGE_FLAG :=$(if $(strip $(PAGES_COMMIT_MESSAGE)), --commit-message=$(PAGES_COMMIT_MESSAGE),)

.PHONY: setup dev web-status preview-sdk check-web-preview dev-web-preview

setup: setup-web setup-docs
	bun install --frozen-lockfile

dev:
	WEB_DIR="$(abspath $(WEB_DIR))" OORED_URL="$(OORED_DEV_DAEMON_URL)" bun tools/dev.ts

web-status:
	@echo "Release pin: $$(cat tools/web.commit)"
	@git -C "$(WEB_DIR)" status --short --branch
	@git -C "$(WEB_DIR)" rev-parse HEAD

preview-sdk:
	bash tools/preview-sdk.sh

check-web-preview:
	WEB_DIR="$(WEB_DIR)" bash tools/web-preview.sh check

dev-web-preview:
	WEB_DIR="$(WEB_DIR)" OORED_URL="$(OORED_DEV_DAEMON_URL)" bash tools/web-preview.sh dev

# Web app
setup-web:
	@if [ ! -e "$(WEB_DIR)" ]; then \
		sha="$$(cat tools/web.commit)" && \
		printf '%s\n' "$$sha" | grep -Eq '^[0-9a-f]{40}$$' && \
		git clone --no-checkout https://github.com/oore-ci/oore-web.git "$(WEB_DIR)" && \
		git -C "$(WEB_DIR)" checkout --detach "$$sha"; \
	fi
	cd "$(WEB_DIR)" && bun install --frozen-lockfile

dev-web:
	cd "$(WEB_DIR)" && OORED_URL="$${OORED_URL:-$(OORED_DEV_DAEMON_URL)}" bun run dev

dev-demo:
	cd "$(WEB_DIR)" && bun run dev:demo

preview-web:
	cd "$(WEB_DIR)" && bun run preview

# The build is checked against budget.json: allowed runtime dependencies,
# first-paint script size, one stylesheet, and no demo code in production.
build-web:
	cd "$(WEB_DIR)" && bun run build && bun run check:build

deploy-web: build-web
	$(WRANGLER) pages deploy "$(WEB_DIR)/dist" --project-name=$(PAGES_PROJECT_WEB)$(PAGES_BRANCH_FLAG)$(PAGES_COMMIT_HASH_FLAG)$(PAGES_COMMIT_MESSAGE_FLAG) --commit-dirty=true

deploy-web-dist:
	$(WRANGLER) pages deploy "$(WEB_DIST)" --project-name=$(PAGES_PROJECT_WEB)$(PAGES_BRANCH_FLAG)$(PAGES_COMMIT_HASH_FLAG)$(PAGES_COMMIT_MESSAGE_FLAG) --commit-dirty=true

build-demo:
	cd "$(WEB_DIR)" && bun run build:demo && bun run check:build --demo

deploy-demo: build-demo
	$(WRANGLER) pages deploy "$(WEB_DIR)/dist" --project-name=$(PAGES_PROJECT_DEMO)$(PAGES_BRANCH_FLAG)$(PAGES_COMMIT_HASH_FLAG)$(PAGES_COMMIT_MESSAGE_FLAG) --commit-dirty=true

deploy-demo-dist:
	$(WRANGLER) pages deploy "$(DEMO_DIST)" --project-name=$(PAGES_PROJECT_DEMO)$(PAGES_BRANCH_FLAG)$(PAGES_COMMIT_HASH_FLAG)$(PAGES_COMMIT_MESSAGE_FLAG) --commit-dirty=true

lint-web: lint-web-runtime
	cd "$(WEB_DIR)" && bun run lint

lint-web-runtime:
	bun run oxlint --type-aware tools/web

test-web: test-web-runtime
	cd "$(WEB_DIR)" && bun --conditions=browser --conditions=development test --isolate ./src ./tools

test-web-runtime:
	bun test ./tools/web/

# Documentation and website publication
setup-docs:
	@if [ ! -e "$(DOCS_DIR)" ]; then bash tools/checkout-docs.sh "$(DOCS_DIR)"; fi
	$(MAKE) -C "$(DOCS_DIR)" setup CORE_DIR="$(CURDIR)"

sync-docs-reference:
	$(MAKE) -C "$(DOCS_DIR)" sync-reference CORE_DIR="$(CURDIR)"

dev-docs: sync-docs-reference
	$(MAKE) -C "$(DOCS_DIR)" dev

preview-docs:
	$(MAKE) -C "$(DOCS_DIR)" preview

build-docs: sync-docs-reference
	$(MAKE) -C "$(DOCS_DIR)" build
	$(MAKE) check-docs-dist

check-docs-dist:
	cmp contracts/openapi.json "$(DOCS_DIR)/dist/openapi.json"
	cmp contracts/schema/oore-yaml-v2.json "$(DOCS_DIR)/dist/schema/oore-yaml-v2.json"
	cmp contracts/cli/commands.mdx "$(DOCS_DIR)/content/docs/reference/cli/commands.mdx"

deploy-site-dist:
	$(WRANGLER) pages deploy dist/website --project-name=$(PAGES_PROJECT_SITE)$(PAGES_BRANCH_FLAG)$(PAGES_COMMIT_HASH_FLAG)$(PAGES_COMMIT_MESSAGE_FLAG) --commit-dirty=true

deploy-docs: build-docs
	$(WRANGLER) pages deploy "$(DOCS_DIST)" --project-name=$(PAGES_PROJECT_DOCS)$(PAGES_BRANCH_FLAG)$(PAGES_COMMIT_HASH_FLAG)$(PAGES_COMMIT_MESSAGE_FLAG) --commit-dirty=true

deploy-docs-dist:
	$(WRANGLER) pages deploy "$(DOCS_DIST)" --project-name=$(PAGES_PROJECT_DOCS)$(PAGES_BRANCH_FLAG)$(PAGES_COMMIT_HASH_FLAG)$(PAGES_COMMIT_MESSAGE_FLAG) --commit-dirty=true

# ── Release discovery index ───────────────────────────────────────
build-release-index:
	bun tools/generate-release-index.ts $(RELEASE_INDEX_SOURCE) $(RELEASE_INDEX_OUTPUT) $(RELEASE_INDEX_REPOSITORY)

compile-web-release-launchers:
	bash tools/compile-web-release-launchers.sh "$(WEB_RELEASE_ENTRY)" "$(WEB_RELEASE_OUTPUT)"

package-release-assets:
	@test -n "$(strip $(RELEASE_TAG))" || (echo "RELEASE_TAG is required" >&2; exit 2)
	bash tools/package-release-assets.sh \
		"$(RELEASE_TAG)" \
		"$(RELEASE_OUTPUT)" \
		"$(RELEASE_FULL_ARM64_STAGE)" \
		"$(RELEASE_FULL_X86_64_STAGE)" \
		"$(RELEASE_CLI_ARM64_STAGE)" \
		"$(RELEASE_CLI_X86_64_STAGE)" \
		"$(RELEASE_WEB_DARWIN_ARM64_STAGE)" \
		"$(RELEASE_WEB_DARWIN_X86_64_STAGE)" \
		"$(RELEASE_WEB_LINUX_ARM64_STAGE)" \
		"$(RELEASE_WEB_LINUX_X86_64_STAGE)" \
		"$(RELEASE_CLI_LINUX_ARM64_STAGE)" \
		"$(RELEASE_CLI_LINUX_X86_64_STAGE)"

deploy-release-index-dist:
	$(WRANGLER) pages deploy $(RELEASE_INDEX_OUTPUT) --project-name=$(PAGES_PROJECT_RELEASES) --branch=$(PAGES_RELEASES_BRANCH)$(PAGES_COMMIT_HASH_FLAG)$(PAGES_COMMIT_MESSAGE_FLAG) --commit-dirty=true

check-docs-types: sync-docs-reference
	cd "$(DOCS_DIR)" && bun run types:check

lint-docs: sync-docs-reference
	cd "$(DOCS_DIR)" && bun run lint

test-docs: sync-docs-reference
	cd "$(DOCS_DIR)" && bun run test

test-deployment-headers:
	bun test tools/check-deployment-headers.test.ts

# Rust
# Static checks do not need incremental compiler state. This prevents repeated checks from growing target/debug/incremental
# and avoids invalidating Cargo fingerprints between Clippy, OpenAPI export, and tests.
check-rust test-rust test-whole-release lint-rust lint-rust-full check-openapi gen-error-codes smoke-install: export CARGO_INCREMENTAL = 0

gen-error-codes:
	OORE_UPDATE_ERROR_CODES=1 cargo test -p oored --locked --lib error_catalog::tests::docs_error_code_table_is_current

check-rust:
	cargo check --workspace --locked

# The workspace has no executable doc-tests; skip rustdoc invocation across all crates.
ifneq ($(wildcard $(DOCS_DIR)/content/docs),)
test-rust: export OORE_DOCS_CONTENT ?= $(abspath $(DOCS_DIR))/content/docs
endif
test-rust:
	bash tools/side-by-side-tests.sh --workspace --locked --lib --bins --tests
	# The MCP tests again, through `oore mcp`, with what was just built.
	OORE_BRIDGE="$(abspath $(or $(CARGO_TARGET_DIR),target))/debug/oore" cargo test --workspace --locked --lib --bins --tests mcp::tests

# The suite many times, several copies at once, to find tests that fail
# only under load. `make flake-hunt ROUNDS=16 COPIES=8`.
flake-hunt:
	tools/flake-hunt.sh $(or $(ROUNDS),16) $(or $(COPIES),8)

# Whole releases on the real daemon and runner, against the stand-ins of
# crates/oore-fakes. `test-rust` runs only the quick first set.
test-whole-release:
	cargo build -p oore --locked
	bash tools/side-by-side-tests.sh -p oored --locked --features whole-release-tests --test 'whole_release*'

run-daemon:
	OORED_DATA_DIR=$(OORED_DEV_DATA_DIR) OORE_SETUP_STATE_FILE=$(OORE_DEV_SETUP_STATE_FILE) RUST_LOG=$(OORED_LOG_LEVEL) cargo run -p oored --bin oored -- run --listen $(OORED_DEV_LISTEN_ADDR)

run-runner:
	cargo run -p oore -- runner start --daemon-url $(RUNNER_DAEMON_URL) --config $(RUNNER_CONFIG)

register-runner:
	@test -n "$(RUNNER_SESSION_TOKEN)" || (echo "RUNNER_SESSION_TOKEN is required"; exit 1)
	cargo run -p oore -- runner register --daemon-url $(RUNNER_DAEMON_URL) --token $(RUNNER_SESSION_TOKEN) --name "$(RUNNER_NAME)"

setup-token:
	OORED_DATA_DIR=$(OORED_DEV_DATA_DIR) OORE_SETUP_STATE_FILE=$(OORE_DEV_SETUP_STATE_FILE) OORE_DAEMON_URL=$(OORED_DEV_DAEMON_URL) cargo run -p oore -- setup --daemon-url $(OORED_DEV_DAEMON_URL) token --ttl 15m

doctor:
	cargo run -p oore -- doctor

clean-dev-state:
	OORED_DEV_DATA_DIR=$(OORED_DEV_DATA_DIR) OORED_DEV_LISTEN_ADDR=$(OORED_DEV_LISTEN_ADDR) OORE_DEV_DAEMON_URL=$(OORED_DEV_DAEMON_URL) bash tools/clean-dev-state.sh

dev-fresh-setup:
	OORED_DEV_DATA_DIR=$(OORED_DEV_DATA_DIR) OORE_DEV_SETUP_STATE_FILE=$(OORE_DEV_SETUP_STATE_FILE) OORED_DEV_LISTEN_ADDR=$(OORED_DEV_LISTEN_ADDR) OORE_DEV_DAEMON_URL=$(OORED_DEV_DAEMON_URL) OORE_DEV_ENABLE_TUNNEL=$(OORE_DEV_ENABLE_TUNNEL) OORE_DEV_SETUP_MODE=$(OORE_DEV_SETUP_MODE) bash tools/dev-fresh-setup.sh

# What the Docker images copy. DOCKER_BINARIES names, for each architecture,
# the directory that holds its Linux oored, oore and oore-web.
DOCKER_WEB_DIST ?= $(WEB_DIST)
DOCKER_BINARIES ?=
.PHONY: docker-context docker-images
docker-context:
	rm -rf dist/docker
	bash tools/docker-context.sh dist/docker "$(DOCKER_WEB_DIST)" $(DOCKER_BINARIES)

# For this computer's own architecture. Then: OORE_VERSION=dev docker compose -f docker/compose.yaml up
docker-images: docker-context
	docker build dist/docker --file docker/Dockerfile --target server --tag ghcr.io/oore-ci/oore:dev
	docker build dist/docker --file docker/Dockerfile --target runner --tag ghcr.io/oore-ci/oore-android:dev

install-local:
	bash tools/sync-install-scripts.sh dist/website
	bash dist/website/install

format-rust:
	cargo fmt

format-rust-check:
	cargo fmt --check

# Synthetic instances and side-by-side timing: see tools/perf/README.md.
perf-instance:
	tools/perf/instance.sh "$(DIR)" "$(SIZE)" $(OORED)

perf-compare:
	python3 tools/perf/compare.py "$(OLD)" "$(NEW)" "$(DB)" $(RUNS)

lint-rust:
	cargo clippy --workspace --locked -- -D warnings

# CI and release validation compile every Cargo target. This can be expensive locally.
lint-rust-full:
	cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

rust-target-size:
	@du -sh target 2>/dev/null || echo "target directory does not exist"
	@du -sh target/debug/build target/debug/incremental 2>/dev/null || true

clean-rust-debug-dry-run:
	cargo clean --profile dev --dry-run

clean-rust-debug:
	cargo clean --profile dev

# Core contracts and their public documentation paths
gen-docs-reference: gen-openapi gen-cli-reference gen-error-codes

gen-cli-reference:
	@set -eu; tmp="$$(mktemp)"; trap 'rm -f "$$tmp"' EXIT; \
		cargo run -p oore --locked -- commands --markdown > "$$tmp"; \
		cp "$$tmp" contracts/cli/commands.mdx; \
		cargo run -p oore --locked -- commands --json > "$$tmp"; \
		cp "$$tmp" contracts/cli/commands.json

gen-openapi:
	@set -eu; tmp="$$(mktemp)"; trap 'rm -f "$$tmp"' EXIT; \
		cargo run -p oore-contract --features openapi --bin openapi-export --locked > "$$tmp"; \
		cp "$$tmp" contracts/openapi.json

check-docs-reference: check-openapi
	cargo test -p oore --locked --bin oore the_reference_page_matches_the_cli
	cargo test -p oored --locked --lib error_catalog::tests::docs_error_code_table_is_current

check-openapi:
	@set -eu; \
		openapi_tmp="$$(mktemp)"; \
		trap 'rm -f "$$openapi_tmp"' EXIT; \
		cargo run -p oore-contract --features openapi --bin openapi-export --locked > "$$openapi_tmp"; \
		if ! cmp -s contracts/openapi.json "$$openapi_tmp"; then \
			echo "contracts/openapi.json is stale; run make gen-openapi"; \
			exit 1; \
		fi

# Repository commands
format:
	bun run format

format-check:
	bun run format:check

fix:
	bun run format
	bun run lint:fix

build: build-web build-docs

check: format-check lint check-rust

lint: lint-web lint-docs lint-rust

install-actionlint:
	go install github.com/rhysd/actionlint/cmd/actionlint@$(ACTIONLINT_VERSION)

validate-workflows:
	actionlint .github/workflows/*.yml

SHELL_SCRIPTS = scripts/*.sh tools/*.sh tools/perf/*.sh docker/scripts/*
validate-shell:
	shellcheck $(SHELL_SCRIPTS)
	@for script in $(SHELL_SCRIPTS); do bash -n "$$script" || exit 1; done

test-tools:
	bun test ./tools/

check-copy:
	bun tools/check-copy.ts

validate-ci: validate-workflows validate-shell test-tools check-copy

# Bootstraps the CLI built from this checkout through scripts/install.sh and
# scripts/uninstall.sh over the unsigned loopback path. macOS and Linux.
smoke-install:
	bash tools/install-smoke.sh

# The web app builds against the published @oore/client; its bundled spec must
# match the daemon's.
check-client-openapi:
	bun tools/check-client-openapi.ts contracts/openapi.json "$(WEB_DIR)"

validate-web-launcher: build-web
validate-web-launcher validate-web-dist:
	WEB_DIST="$(WEB_DIST)" WEB_RELEASE_ENTRY="$(WEB_RELEASE_ENTRY)" bash tools/validate-standalone-web.sh

validate-frontend: format-check lint-web test-web check-client-openapi validate-web-launcher

validate-docs: sync-docs-reference
	$(MAKE) -C "$(DOCS_DIR)" validate
	$(MAKE) check-docs-dist

validate-rust: format-rust-check lint-rust test-rust check-openapi

validate: validate-ci validate-frontend validate-docs validate-rust

bump-version:
	@test -n "$(VERSION)" || { echo 'Usage: make bump-version VERSION=X.Y.Z' >&2; exit 1; }
	bash tools/bump-workspace-version.sh "$(VERSION)"

release-smoke:
	bash tools/release-smoke.sh

deployment-header-smoke:
	OORE_HEADER_SMOKE_BASE_DOMAIN=$(HEADER_SMOKE_BASE_DOMAIN) bun tools/check-deployment-headers.ts

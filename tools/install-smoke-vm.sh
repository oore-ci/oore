#!/usr/bin/env bash
# Runs tools/install-smoke.sh in a throwaway macOS VM. The self-hosted Macs run
# real Oore services, which the bootstrap guard rightly refuses to install over.
# The CLI is built on the host, where Cargo's target directory is warm.
set -euo pipefail

TART_VERSION=2.43.0
TART_SHA256=5816bc7d7c292bea1255a0f6a394d3765b07fe776ed899cf8e8de4459a2c1411
IMAGE=ghcr.io/cirruslabs/macos-tahoe-base@sha256:4aaa751fa7538902d73c767f27a066fc87e83f183069da4e4b5022863abd4c77

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"
tart_root="${OORE_CI_TART_ROOT:-$HOME/.cache/oore-ci/tart}"
export TART_HOME="$tart_root/home"
tart="$tart_root/$TART_VERSION/tart.app/Contents/MacOS/tart"
vm="oore-ci-${RUNNER_NAME:-local}"

log() {
  printf '[install-smoke-vm] %s\n' "$*"
}

share="$(mktemp -d "${TMPDIR:-/tmp}/oore-install-smoke-vm.XXXXXX")"
vm_pid=""
cleanup() {
  if [[ -n "$vm_pid" ]]; then
    "$tart" stop --timeout 5 "$vm" > /dev/null 2>&1 || true
    wait "$vm_pid" 2> /dev/null || true
    "$tart" delete "$vm" > /dev/null 2>&1 || true
  fi
  rm -rf "$share"
}
trap cleanup EXIT

if [[ ! -x "$tart" ]]; then
  log "Installing Tart $TART_VERSION..."
  curl -fsSL -o "$share/tart.tar.gz" \
    "https://github.com/openai/tart/releases/download/$TART_VERSION/tart.tar.gz"
  printf '%s  %s\n' "$TART_SHA256" "$share/tart.tar.gz" | shasum -a 256 -c -
  mkdir -p "${tart%/tart.app/*}" "$TART_HOME"
  tar -xzf "$share/tart.tar.gz" -C "${tart%/tart.app/*}"
  rm "$share/tart.tar.gz"
fi

cargo build -p oore --locked
mkdir "$share/oore"
cp -R Cargo.toml scripts tools "$share/oore/"
cp "${CARGO_TARGET_DIR:-$ROOT_DIR/target}/debug/oore" "$share/oore/oore-cli"

# A cancelled run can leave its VM behind.
"$tart" stop --timeout 5 "$vm" > /dev/null 2>&1 || true
"$tart" delete "$vm" > /dev/null 2>&1 || true
log 'Starting the VM...'
"$tart" clone "$IMAGE" "$vm"
"$tart" run "$vm" --no-graphics --no-audio --no-clipboard --dir="oore:$share/oore:ro" \
  > "$share/vm.log" 2>&1 &
vm_pid=$!
deadline=$((SECONDS + 180))
guest='/Volumes/My Shared Files/oore'
until "$tart" exec "$vm" test -f "$guest/oore-cli" > /dev/null 2>&1; do
  if ((SECONDS > deadline)) || ! kill -0 "$vm_pid" 2> /dev/null; then
    log 'FAILED: the VM did not start' >&2
    cat "$share/vm.log" >&2
    exit 1
  fi
  sleep 1
done

"$tart" exec "$vm" /usr/bin/env OORE_SMOKE_CLI="$guest/oore-cli" \
  /bin/bash "$guest/tools/install-smoke.sh"

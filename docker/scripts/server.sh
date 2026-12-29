#!/usr/bin/env bash
# Runs the daemon and the web app, and lets the Android builder beside them in.
set -euo pipefail

export OORE_WEB_URL="${OORE_WEB_URL:-$OORE_PUBLIC_URL}"

oored run --listen 127.0.0.1:8787 &
# The port is published to this computer only, or sits behind HTTPS.
OORE_INSTALL_ROOT="$HOME/.oore" oore-web --listen 0.0.0.0:4173 --backend-url http://127.0.0.1:8787 \
  --browser-transport-protected &

ready() {
  curl -fsS "$OORE_DAEMON_URL/v1/public/setup-status" 2>/dev/null
}

greet() {
  until ready >/dev/null; do sleep 1; done
  printf '\n'
  link || true
  printf '\nThis link again, or a new one to sign in: docker compose exec oore link\n\n'
}

# A builder that has not joined yet leaves /join/wanted and waits for a code.
admit() {
  while sleep 2; do
    [[ -e /join/wanted ]] || continue
    [[ "$(ready | jq -r .is_configured)" == true ]] || continue
    (umask 077 && oore runner invite --ttl 10m > /join/code.new) 2>/dev/null || continue
    rm -f /join/wanted
    mv /join/code.new /join/code
  done
}

greet &
greeting=$!
if [[ -w /join ]]; then admit & fi

# One of the two servers ending ends the container, so Docker restarts both.
servers=("$(jobs -p | sed -n 1p)" "$(jobs -p | sed -n 2p)")
trap 'kill "${servers[@]}" 2>/dev/null; wait "${servers[@]}" 2>/dev/null; exit 0' TERM INT
wait -n "${servers[@]}"
status=$?
kill "$greeting" 2>/dev/null || true
exit "$status"

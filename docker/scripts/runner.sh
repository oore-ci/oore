#!/usr/bin/env bash
# Gets the Android tools, joins the server and builds.
set -euo pipefail

if [[ "${ACCEPT_ANDROID_SDK_LICENSES:-}" != yes ]]; then
  echo 'Set ACCEPT_ANDROID_SDK_LICENSES=yes to accept the Android SDK licenses:' >&2
  echo 'https://developer.android.com/studio/terms' >&2
  exit 1
fi

if [[ ! -x "$ANDROID_HOME/cmdline-tools/latest/bin/sdkmanager" ]]; then
  echo 'Downloading the Android command-line tools (first start only)...'
  work="$(mktemp -d)"
  curl -fsSL -o "$work/tools.zip" \
    "https://dl.google.com/android/repository/commandlinetools-linux-${ANDROID_TOOLS_BUILD:-17093898}_latest.zip"
  unzip -q "$work/tools.zip" -d "$work"
  mkdir -p "$ANDROID_HOME/cmdline-tools"
  mv "$work/cmdline-tools" "$ANDROID_HOME/cmdline-tools/latest"
  rm -rf "$work"
fi
if [[ ! -d "$ANDROID_HOME/platform-tools" ]]; then
  # Gradle adds the platform and build tools each app asks for. `yes` ends
  # with SIGPIPE once every license is accepted.
  said="$({ (yes || true) | sdkmanager --licenses; sdkmanager platform-tools; } 2>&1)" || {
    echo "$said" >&2
    exit 1
  }
fi

until curl -fsS "$OORE_DAEMON_URL/healthz" >/dev/null 2>&1; do sleep 2; done

if [[ ! -s "$HOME/.oore/runner.json" ]]; then
  code="${OORE_JOIN_CODE:-}"
  if [[ -z "$code" ]]; then
    echo 'Waiting for Oore setup to finish before registering this runner...'
    rm -f /join/code
    touch /join/wanted
    until [[ -s /join/code ]]; do sleep 2; done
    code="$(cat /join/code)"
    rm -f /join/code
  fi
  oore runner register --name "${OORE_RUNNER_NAME:-Docker}" --token "$code"
fi
exec oore runner start

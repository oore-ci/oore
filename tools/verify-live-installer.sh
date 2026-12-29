#!/usr/bin/env bash
# Pages can report a successful upload before production has switched over.
set -euo pipefail

dist="${1:?expected staged website directory}"
origin="${OORE_SITE_ORIGIN:-https://oore.build}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

verify() {
  local file="$1"
  curl --fail --silent --show-error --max-time 15 "$origin/$file" \
    -o "$tmp/$file" && cmp "$dist/$file" "$tmp/$file"
}

for file in install uninstall google-key compose.yaml; do
  test -s "$dist/$file"
done

for delay in 0 5 10 20 30 45; do
  sleep "$delay"
  if verify install && verify uninstall && verify google-key && verify compose.yaml; then
    echo 'Production scripts match the staged files.'
    exit 0
  fi
done

echo 'Production scripts differ or are unreachable. Check the stable deployment of oore.build.' >&2
exit 1

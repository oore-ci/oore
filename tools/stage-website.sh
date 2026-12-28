#!/usr/bin/env bash
# Run from the protected workflow checkout, after downloading static assets.
set -euo pipefail

tools="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
dist="${1:?expected website output directory}"
[[ -s "$dist/index.html" && ! -L "$dist" ]] || exit 1
if [[ -n "$(find "$dist" -type l -print -quit)" ]]; then
  echo 'Website assets must not include symlinks.' >&2
  exit 1
fi
for path in install uninstall google-key compose.yaml install.html uninstall.html google-key.html _worker.js _headers _redirects _routes.json; do
  if [[ -e "$dist/$path" ]]; then
    echo "Reserved website path: $path" >&2
    exit 1
  fi
done

bash "$tools/sync-install-scripts.sh" "$dist"
install -m 0644 "$tools/website/_worker.js" "$tools/website/_headers" "$dist/"

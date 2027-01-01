#!/usr/bin/env bash
# Run from the protected workflow checkout, after downloading static assets.
#
# Usage: stage-website.sh <dist> [--live-installer]
#
# A release ships the installer scripts of this checkout. --live-installer
# keeps the ones oore.build serves now, so that publishing the website between
# releases cannot ship an unreleased installer.
set -euo pipefail

tools="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
dist="${1:?expected website output directory}"
live=false
case "${2:-}" in
  '') ;;
  --live-installer) live=true ;;
  *) echo "Unexpected option: $2" >&2; exit 2 ;;
esac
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

if [[ "$live" == true ]]; then
  origin="${OORE_SITE_ORIGIN:-https://oore.build}"
  for path in install uninstall google-key compose.yaml; do
    curl --fail --silent --show-error --retry 3 --max-time 30 "$origin/$path" -o "$dist/$path"
    # Pages answers a missing path with the home page and status 200.
    first="$(head -c 1 "$dist/$path")"
    [[ "$first" == '#' ]] || {
      echo "$origin/$path is not a script. Leaving the website alone." >&2
      exit 1
    }
  done
else
  bash "$tools/sync-install-scripts.sh" "$dist"
fi
install -m 0644 "$tools/website/_worker.js" "$tools/website/_headers" "$dist/"

#!/usr/bin/env bash
# Lays out what docker/Dockerfile copies: the Linux binaries of each
# architecture, the web app and the start scripts.
#
#   tools/docker-context.sh <output> <web-dist> <arch>=<directory with oored, oore and oore-web>...
set -euo pipefail

output="${1:?an output directory}"
web_dist="${2:?the built web app}"
shift 2
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

[[ -f "$web_dist/index.html" ]] || {
  echo "$web_dist holds no built web app." >&2
  exit 1
}
mkdir -p "$output"
[[ -z "$(ls -A "$output")" ]] || {
  echo "$output is not empty." >&2
  exit 1
}
cp -R "$web_dist" "$output/web-dist"
cp -R "$root/docker/scripts" "$output/scripts"
for pair in "$@"; do
  arch="${pair%%=*}"
  mkdir -p "$output/bin/$arch"
  for name in oored oore oore-web; do
    install -m 0755 "${pair#*=}/$name" "$output/bin/$arch/$name"
  done
done

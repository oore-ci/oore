#!/usr/bin/env bash
# Compare both sites during the extraction. Releases still build apps/docs.
set -euo pipefail
cd "$(dirname "$0")/.."
sha="$(cat tools/docs.commit)"
[[ "$sha" =~ ^[0-9a-f]{40}$ ]] || { echo "Invalid tools/docs.commit" >&2; exit 1; }

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
source_dir="${DOCS_DIR:-../oore-docs}"
if ! git -C "$source_dir" cat-file -e "$sha^{commit}" 2>/dev/null; then
  source_dir="$tmp/source"
  git init -q "$source_dir"
  git -C "$source_dir" fetch --quiet --depth=1 --no-tags https://github.com/oore-ci/oore-docs.git "$sha"
  test "$(git -C "$source_dir" rev-parse FETCH_HEAD)" = "$sha"
fi

# Ignore uncommitted sibling changes and leave the checkout untouched.
mkdir "$tmp/docs"
git -C "$source_dir" archive "$sha" | tar -x -C "$tmp/docs"
make -C "$tmp/docs" setup CORE_DIR="$PWD"
make -C "$tmp/docs" build
diff -qr apps/docs/dist "$tmp/docs/dist"
echo "Bundled docs and oore-docs $sha match."

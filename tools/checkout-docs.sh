#!/usr/bin/env bash
# Always start CI from a fresh directory. Local setup skips existing checkouts.
set -euo pipefail
destination="${1:?expected a new docs checkout path}"
sha="$(cat tools/docs.commit)"
[[ "$sha" =~ ^[0-9a-f]{40}$ ]] || { echo "Invalid tools/docs.commit" >&2; exit 1; }
mkdir "$destination"
git -C "$destination" init -q
git -C "$destination" remote add origin https://github.com/karyalabs/oore-docs.git
git -C "$destination" fetch -q --depth=1 --no-tags origin "$sha"
test "$(git -C "$destination" rev-parse FETCH_HEAD)" = "$sha"
git -C "$destination" checkout -q --detach "$sha"

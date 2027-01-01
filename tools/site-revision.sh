#!/usr/bin/env bash
# Print the newest commit on a site repository's main that passed its own
# Validate run. That commit is what the public site should show.
#
# Usage: site-revision.sh <website|docs>
set -euo pipefail
case "${1:-}" in
  website | docs) repo="${GITHUB_REPOSITORY_OWNER:-oore-ci}/oore-$1" ;;
  *) echo "Usage: $0 <website|docs>" >&2; exit 2 ;;
esac
sha="$(gh api "repos/$repo/actions/workflows/validate.yml/runs?branch=main&event=push&status=success&per_page=1" \
  --jq '.workflow_runs[0].head_sha // empty')"
[[ "$sha" =~ ^[0-9a-f]{40}$ ]] || { echo "No validated commit on $repo main." >&2; exit 1; }
echo "$sha"

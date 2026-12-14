#!/usr/bin/env bash
# Use only public metadata from oore-web. Never check out web code with the bot token.
set -euo pipefail
branch=automation/oore-web
ref="refs/heads/$branch"
pin=tools/web.commit
api=https://api.github.com/repos/oore-ci/oore-web
public() {
  curl -fsSL --retry 3 --max-time 30 "$api/$1"
}
current="$(cat "$pin")"
target="$(public commits/main | jq -er '.sha')"
[[ "$current" =~ ^[0-9a-f]{40}$ && "$target" =~ ^[0-9a-f]{40}$ ]] || exit 1
if [[ "$current" == "$target" ]]; then
  echo "Already pinned to $target."
  exit 0
fi

# Accept a manual validation of main as well as a push, never a PR run.
run="$(public "actions/workflows/validate.yml/runs?branch=main&head_sha=$target&per_page=30" |
  jq -r --arg sha "$target" '[.workflow_runs[] | select(
    .head_sha == $sha and .head_branch == "main" and
    .head_repository.full_name == "oore-ci/oore-web" and
    (.event == "push" or .event == "workflow_dispatch")
  )] | max_by(.id) | if .conclusion == "success" then .id else empty end')"
if [[ -z "$run" ]]; then
  echo "Waiting for successful web validation of $target."
  exit 0
fi
[[ "$run" =~ ^[0-9]+$ ]] || exit 1
if [[ "$(public "compare/$current...$target" | jq -er .status)" != ahead ]]; then
  echo "Refusing a non-forward pin change." >&2
  exit 1
fi
if [[ "${DRY_RUN:-true}" != false ]]; then
  echo "Would propose $current -> $target (web run $run)."
  exit 0
fi

# Only the dedicated, single-commit pin branch can be replaced.
previous="$(git ls-remote --heads origin "$ref" | cut -f1)"
title="chore(web): update the pinned Oore Web revision"
if [[ -n "$previous" ]]; then
  git fetch --quiet --depth=2 origin "$ref"
  [[ "$(git rev-parse FETCH_HEAD)" == "$previous" &&
     "$(git log -1 --format=%s FETCH_HEAD)" == "$title" &&
     "$(git diff --name-only FETCH_HEAD^ FETCH_HEAD)" == "$pin" ]] || {
    echo "Unexpected changes on $branch. Leaving it alone." >&2
    exit 1
  }
fi

pr="$(gh pr list --repo oore-ci/oore --head "$branch" --base master --state all --json number,state,isCrossRepository,body --jq '[.[] | select(.isCrossRepository == false)][0] // {}')"
state="$(jq -r '.state // empty' <<<"$pr")"
if [[ "$state" == CLOSED && "$(jq -r '.body // empty' <<<"$pr")" == *" to $target."* ]]; then
  echo "This proposal was closed. Waiting for a new web revision."
  exit 0
fi

base="$(git rev-parse HEAD)"
[[ "$(git ls-remote origin refs/heads/master | cut -f1)" == "$base" ]] || {
  echo "Master moved during sync. Retry from the latest master."
  exit 0
}
if [[ -n "$previous" && "$state" == OPEN &&
      "$(git show "$previous:$pin")" == "$target" &&
      "$(jq -r '.body // empty' <<<"$pr")" == *" to $target."* ]]; then
  echo "The rolling PR is current."
  exit 0
fi
printf '%s\n' "$target" > "$pin"
git add -- "$pin"
git -c user.name='github-actions[bot]' -c user.email='41898282+github-actions[bot]@users.noreply.github.com' \
  commit --only -m "$title" -m "Web revision $target" -- "$pin"
git push --force-with-lease="$ref:$previous" origin "HEAD:$ref"

body="Update the web pin from $current to $target.

[Review web changes](https://github.com/oore-ci/oore-web/compare/$current...$target) · [Web validation](https://github.com/oore-ci/oore-web/actions/runs/$run)

Core validates the pinned SDK, production build, demo and launcher. Merge after review. This branch is maintained automatically."
if [[ "$state" == OPEN ]]; then
  number="$(jq -er .number <<<"$pr")"
  gh api --method PATCH "repos/oore-ci/oore/pulls/$number" -f body="$body" --silent
else
  gh pr create --repo oore-ci/oore --head "$branch" --base master --title "$title" --body "$body"
fi

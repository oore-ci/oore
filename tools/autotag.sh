#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

CHANNEL="${AUTOTAG_CHANNEL:-}"
TARGET_SHA="${AUTOTAG_SHA:?AUTOTAG_SHA is required}"

if [[ -z "$CHANNEL" ]]; then
  echo "AUTOTAG_CHANNEL is required (stable|alpha|beta)." >&2
  exit 1
fi

case "$CHANNEL" in
  stable|alpha|beta) ;;
  *)
    echo "Unsupported AUTOTAG_CHANNEL=$CHANNEL (expected stable|alpha|beta)." >&2
    exit 1
    ;;
esac

# shellcheck source=tools/release-lib.sh
source "$ROOT_DIR/tools/release-lib.sh"

summary() {
  if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
    printf '%s\n' "$*" >>"$GITHUB_STEP_SUMMARY"
  fi
  echo "$*"
}

emit_tag() {
  if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
    printf 'tag=%s\n' "$1" >>"$GITHUB_OUTPUT"
  fi
}

# Annotated tags need an identity; hosted Linux runners have none.
tag_release() {
  git -c user.name='github-actions[bot]' \
    -c user.email='41898282+github-actions[bot]@users.noreply.github.com' \
    tag -a "$1" -m "$2" "$TARGET_SHA"
  git push origin "$1"
  summary "[autotag:$CHANNEL] cut $1 at ${TARGET_SHA:0:12}."
  emit_tag "$1"
}

existing_tag_for_commit() {
  local pattern="$1"
  local candidate=""
  local candidate_commit=""
  local match=""
  local count=0
  while IFS= read -r candidate; do
    [[ -n "$candidate" ]] || continue
    candidate_commit="$(git rev-parse "refs/tags/$candidate^{commit}")"
    if [[ "$candidate_commit" == "$TARGET_SHA" ]]; then
      match="$candidate"
      count="$((count + 1))"
    fi
  done < <(git tag -l "$pattern")
  if (( count > 1 )); then
    echo "Multiple release tags for $TARGET_SHA match $pattern." >&2
    return 1
  fi
  printf '%s\n' "$match"
}

git fetch origin "+refs/heads/$CHANNEL:refs/remotes/origin/$CHANNEL" "+refs/tags/*:refs/tags/*"
git merge-base --is-ancestor "$TARGET_SHA" "origin/$CHANNEL" \
  || { echo "Validated commit $TARGET_SHA is not on origin/$CHANNEL" >&2; exit 1; }
git checkout --detach "$TARGET_SHA"

cargo_ver="$(workspace_version Cargo.toml)"
if [[ ! "$cargo_ver" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Failed to read a valid workspace.package.version from Cargo.toml" >&2
  exit 1
fi

latest_prod_ver="$(latest_stable_version)"

if [[ "$CHANNEL" == stable ]]; then
  replay_tag="$(existing_tag_for_commit "v$cargo_ver")"
else
  replay_tag="$(existing_tag_for_commit "v$cargo_ver-$CHANNEL.*")"
fi
if [[ -n "$replay_tag" ]]; then
  summary "[autotag:$CHANNEL] $replay_tag already tags ${TARGET_SHA:0:12}. Starting its release again."
  emit_tag "$replay_tag"
  exit 0
fi

if ! semver_gt "$cargo_ver" "$latest_prod_ver"; then
  # A release branch push that cuts no tag is a release that silently did
  # not happen. Fail so it shows up.
  summary "[autotag:$CHANNEL] no tag: workspace version $cargo_ver has not advanced beyond stable $latest_prod_ver. Bump master with \`make bump-version\` (the Release train does this) and merge again."
  exit 1
fi

if [[ "$CHANNEL" == "stable" ]]; then
  tag="v$cargo_ver"
  if git show-ref --tags --quiet "refs/tags/$tag"; then
    echo "[autotag:stable] $tag exists on a different commit." >&2
    exit 1
  fi
  tag_release "$tag" "Release $tag"
  exit 0
fi

# alpha/beta
tag="$(next_prerelease_tag "$cargo_ver" "$CHANNEL")"
if git show-ref --tags --quiet "refs/tags/$tag"; then
  echo "[autotag:$CHANNEL] $tag already exists on a different commit." >&2
  exit 1
fi
if [[ "$CHANNEL" == "alpha" ]]; then
  label="Alpha"
else
  label="Beta"
fi
tag_release "$tag" "$label $tag"

#!/usr/bin/env bash
# Runs the Rust test suite many times, several copies at once, and counts
# which tests fail. Load is what shows a flaky test: ten quiet runs find
# nothing that eight runs side by side find in minutes.
#
#   tools/flake-hunt.sh [rounds] [copies at once] [-- extra cargo test args]
#
# Writes one log per run under $FLAKE_HUNT_DIR (default target/flake-hunt)
# and prints the failing tests with how many runs each failed in.
set -euo pipefail

rounds="${1:-16}"
copies="${2:-8}"
shift $(( $# > 2 ? 2 : $# ))
[ "${1:-}" = "--" ] && shift
extra=("$@")

cd "$(dirname "$0")/.."
out="${FLAKE_HUNT_DIR:-target/flake-hunt}"
rm -rf "$out"
mkdir -p "$out"

export CARGO_INCREMENTAL=0
test_args=(--workspace --locked --lib --bins --tests)
if [ "${#extra[@]}" -gt 0 ]; then test_args=("${extra[@]}"); fi

# Build once, so that the copies only run.
cargo test "${test_args[@]}" --no-run >/dev/null 2>&1 || {
  echo "the tests do not build" >&2
  exit 2
}

started=$(date +%s)
for round in $(seq 1 "$rounds"); do
  pids=()
  for copy in $(seq 1 "$copies"); do
    log="$out/run-$round-$copy.log"
    (
      # --no-fail-fast: one failure must not hide the tests after it.
      if cargo test "${test_args[@]}" --no-fail-fast >"$log" 2>&1; then
        echo ok >"$log.status"
      else
        echo failed >"$log.status"
      fi
    ) &
    pids+=("$!")
  done
  wait "${pids[@]}"
  failed=$({ grep -l failed "$out"/run-"$round"-*.status 2>/dev/null || true; } | wc -l | tr -d ' ')
  echo "round $round of $rounds: $failed of $copies runs failed"
done

runs=$(( rounds * copies ))
failed_runs=$({ grep -l failed "$out"/*.status 2>/dev/null || true; } | wc -l | tr -d ' ')
echo
echo "$failed_runs of $runs runs failed in $(( $(date +%s) - started )) s ($copies at once)"
# `test a::b ... FAILED` lines, one per failing test per run.
{ grep -hE '^test .* \.\.\. FAILED$' "$out"/*.log 2>/dev/null || true; } |
  sed -E 's/^test (.*) \.\.\. FAILED$/\1/' | sort | uniq -c | sort -rn
# A run can also fail without a FAILED line: a crashed or hung test binary.
for status in "$out"/*.status; do
  log="${status%.status}"
  if grep -q failed "$status" && ! grep -qE '^test .* \.\.\. FAILED$' "$log"; then
    echo "no failing test named, see $log"
  fi
done
[ "$failed_runs" -eq 0 ]

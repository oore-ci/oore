#!/usr/bin/env bash
# `cargo test`, with the test programs running side by side instead of one
# after another:
#
#   tools/side-by-side-tests.sh <cargo test arguments>
#
# Every program runs to its end, also after another one failed. Prints a line
# for each, then only what failed.
set -euo pipefail

# Cargo hands every test program to this script, as its `runner`. It writes
# down how to start the program, as Cargo would have: same folder, same
# environment.
if [[ "${1:-}" == --write-down ]]; then
  programs="$2"
  shift 2
  name="$(basename "$1")"
  count="$(find "$programs" -name '*.sh' | wc -l)"
  {
    export -p
    printf 'cd %q\n' "$PWD"
    printf 'exec'
    printf ' %q' "$@"
    echo
  } > "$programs/$(printf '%03d' "$count")-${name%-*}.sh"
  exit
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/oore-tests.XXXXXX")"
# The tests' files go to memory where Linux offers it. Each daemon waits for
# the disk at every change, and a release building on the same machine can make
# that take seconds. The tests use about 100 MB.
files=
if [[ -z "${TMPDIR:-}${OORE_WHOLE_RELEASE_KEEP:-}" && -w /dev/shm ]] &&
  [[ "$(df --output=avail -m /dev/shm | tail -n 1)" -ge 2048 ]]; then
  files="$(mktemp -d /dev/shm/oore-tests.XXXXXX)"
fi
echo "The tests keep their files in ${files:-${TMPDIR:-/tmp}}"
pids=()
# An interrupted run leaves no test program and no daemon of one behind. The
# program goes first, or it would start the next daemon meanwhile.
# shellcheck disable=SC2329 # the trap below calls it
stop() {
  local pid children
  for pid in ${pids[@]+"${pids[@]}"}; do
    kill -STOP "$pid" 2>/dev/null || continue
    children="$(pgrep -P "$pid" || true)"
    kill -KILL "$pid" 2>/dev/null || true
    # shellcheck disable=SC2086 # one word for each child
    [[ -z "$children" ]] || kill $children 2>/dev/null || true
  done
  rm -rf "$work" ${files:+"$files"} || true
}
trap stop EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

self="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
cargo test --config "target.'cfg(all())'.runner = ['bash', '$self', '--write-down', '$work']" "$@"

names=()
for program in "$work"/*.sh; do
  [[ -e "$program" ]] || {
    echo "cargo test $* has no test program" >&2
    exit 1
  }
  name="$(basename "$program" .sh)"
  names+=("$name")
  env ${files:+"TMPDIR=$files"} bash "$program" > "$work/$name.log" 2>&1 &
  pids+=("$!")
done

failed=()
for at in "${!names[@]}"; do
  name="${names[$at]}"
  status=0
  wait "${pids[$at]}" || status=$?
  # A program that ran no test has not passed.
  if [[ "$status" -ne 0 ]] || ! grep -Eq '^test result: ok\. [1-9][0-9]* passed' "$work/$name.log"; then
    failed+=("$name")
    echo "FAILED ${name#*-} (exit $status)"
  else
    echo "ok     ${name#*-}: $(sed -n 's/^test result: ok\. //p' "$work/$name.log")"
  fi
done
pids=()

[[ "${#failed[@]}" -eq 0 ]] && exit 0
for name in "${failed[@]}"; do
  echo
  echo "===== ${name#*-} ====="
  # From libtest's list of failures on. A program that crashed has none.
  if grep -q '^failures:$' "$work/$name.log"; then
    sed -n '/^failures:$/,$p' "$work/$name.log"
  else
    tail -n 200 "$work/$name.log"
  fi
done
echo
echo "Failed:"
for name in "${failed[@]}"; do
  grep -E '^test .* \.\.\. FAILED$' "$work/$name.log" || echo "${name#*-}, with no test by name: see above"
done
exit 1

#!/usr/bin/env bash
# Builds the whole-release tests and runs their programs side by side. They
# mostly wait on Oore's own timers, so one after another they left the machine
# idle. Every program runs to its end, also after another one failed, and the
# failures are printed last.
set -euo pipefail

cd "$(dirname "$0")/.."

cargo build -p oore --locked
run=(cargo test -p oored --locked --features whole-release-tests)
"${run[@]}" --test 'whole_release*' --no-run

logs="$(mktemp -d "${TMPDIR:-/tmp}/oore-whole-release.XXXXXX")"
pids=()
# shellcheck disable=SC2329 # the trap below calls it
stop() {
  local pid
  # An interrupted run leaves no test program behind.
  for pid in ${pids[@]+"${pids[@]}"}; do kill "$pid" 2>/dev/null || true; done
  rm -rf "$logs"
}
trap stop EXIT

names=()
for main in crates/oored/tests/whole_release*/main.rs; do
  name="$(basename "$(dirname "$main")")"
  names+=("$name")
  "${run[@]}" --test "$name" > "$logs/$name" 2>&1 &
  pids+=("$!")
done

failed=()
for at in "${!names[@]}"; do
  name="${names[$at]}"
  status=0
  wait "${pids[$at]}" || status=$?
  # A program that ran no test at all has not passed.
  if [[ "$status" -ne 0 ]] || ! grep -Eq '^test result: ok\. [1-9][0-9]* passed' "$logs/$name"; then
    failed+=("$name")
    echo "FAILED $name (exit $status)"
  else
    echo "ok     $name: $(sed -n 's/^test result: ok\. //p' "$logs/$name")"
  fi
done
pids=()

[[ "${#failed[@]}" -eq 0 ]] && exit 0
for name in "${failed[@]}"; do
  echo
  echo "===== $name ====="
  # From libtest's list of failures on. A program that crashed has none.
  if grep -q '^failures:$' "$logs/$name"; then
    sed -n '/^failures:$/,$p' "$logs/$name"
  else
    tail -n 200 "$logs/$name"
  fi
done
echo
echo "Failed:"
grep -hE '^test .* \.\.\. FAILED$' "${failed[@]/#/$logs/}" || echo "no test by name: see the output above"
exit 1

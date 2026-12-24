#!/usr/bin/env bash
# Checks that the end-to-end scenarios notice real bugs.
#
#   scripts/run-e2e-controls.sh                 # every control
#   scripts/run-e2e-controls.sh whitelist-ignored pause-ignored
#
# Each patch in tests/integration/controls/ breaks one rule in the relayer and names
# the scenario that must fail because of it. The patches are applied to a separate
# worktree of HEAD (target/e2e-controls/src), never to your files, so commit first.
# About a minute per control. Needs the same tools as run-e2e.sh.
#
#   DETECTED   the scenario passes on the real code and fails on the broken code
#   MISSED     the scenario passed although the rule is broken: it tests nothing
#   STALE      the patch no longer applies; update it to the current code
#   NOT RUN    the broken code did not build or start, or the scenario fails anyway
#
# Exit codes: 0 everything detected, 1 otherwise.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
controls="$root/tests/integration/controls"
work="$root/target/e2e-controls"
tree="$work/src"

names=("$@")
if [[ ${#names[@]} -eq 0 ]]; then
  for patch in "$controls"/*.patch; do names+=("$(basename "$patch" .patch)"); done
fi
for name in "${names[@]}"; do
  [[ -f "$controls/$name.patch" ]] || {
    echo "no such control: $name" >&2
    exit 1
  }
done

field() { sed -n "s/^$2: //p" "$controls/$1.patch" | head -n 1; }

for name in "${names[@]}"; do
  [[ -n "$(field "$name" Breaks)" && -n "$(field "$name" 'Caught by')" &&
    "$(field "$name" Storage)" =~ ^(in_memory|redis)$ ]] || {
    echo "$name.patch needs the headers Breaks, Caught by and Storage (in_memory or redis)" >&2
    exit 1
  }
done

cleanup() { git -C "$root" worktree remove --force "$tree" 2>/dev/null || true; }
trap cleanup EXIT
cleanup
mkdir -p "$work/logs"
git -C "$root" worktree add --quiet --detach "$tree" HEAD
(cd "$tree/plugins" && pnpm install --frozen-lockfile >"$work/logs/pnpm.log" 2>&1)
export CARGO_TARGET_DIR="$work/build"

# Runs scenarios in the worktree; same exit codes as run-e2e.sh.
run() {
  local log="$1" storage="$2" status=0
  shift 2
  (cd "$tree" && scripts/run-e2e.sh --storage "$storage" "$@") >"$work/logs/$log.log" 2>&1 || status=$?
  return "$status"
}

# On the real code every scenario must pass, otherwise a failure proves nothing.
broken_baselines=" "  # a string, because macOS ships a bash without associative arrays
for storage in in_memory redis; do
  scenarios=()
  for name in "${names[@]}"; do
    if [[ "$(field "$name" Storage)" == "$storage" ]]; then scenarios+=("$(field "$name" 'Caught by')"); fi
  done
  [[ ${#scenarios[@]} -eq 0 ]] && continue
  run "baseline-$storage" "$storage" "${scenarios[@]}" || broken_baselines+="$storage "
done

failed=0
for name in "${names[@]}"; do
  storage="$(field "$name" Storage)"
  scenario="$(field "$name" 'Caught by')"
  if [[ "$broken_baselines" == *" $storage "* ]]; then
    verdict="NOT RUN"
    note="fails without the patch too, see baseline-$storage.log"
  elif ! git -C "$tree" apply "$controls/$name.patch" 2>"$work/logs/$name.log"; then
    verdict="STALE"
    note="the patch does not apply"
  else
    status=0
    run "$name" "$storage" "$scenario" || status=$?
    note="$(field "$name" Breaks)"
    if [[ $status -eq 0 ]]; then
      verdict="MISSED"
    elif [[ $status -eq 1 ]] && grep -q '^test result: FAILED' "$work/logs/$name.log"; then
      verdict="DETECTED"
    else
      verdict="NOT RUN"
    fi
  fi
  git -C "$tree" checkout --quiet .
  [[ "$verdict" == DETECTED ]] || failed=1
  printf '%-9s %-28s %s\n' "$verdict" "$name" "$note"
done
echo "logs: $work/logs"
exit "$failed"

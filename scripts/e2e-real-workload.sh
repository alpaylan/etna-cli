#!/usr/bin/env bash
# End-to-end check of etna against a real workload from the catalog:
# add it, smoke-test it, run a small experiment, then check and compare.
# The fixture harness in tests/ can't catch breakage in real adapters or in
# the way etna drives a real build; this does.
#
# Usage: scripts/e2e-real-workload.sh [ETNA_BINARY]
# Env:   E2E_WORKLOAD (default bst-rust), E2E_MUTATIONS (default
#        "insert_1 delete_4"), E2E_STRATEGIES (default "proptest quickcheck"),
#        E2E_TRIALS (default 3), E2E_TIMEOUT (default 5).
set -euo pipefail

ETNA=${1:-etna}
WORKLOAD=${E2E_WORKLOAD:-bst-rust}
MUTATIONS=${E2E_MUTATIONS:-"insert_1 delete_4"}
STRATEGIES=${E2E_STRATEGIES:-"proptest quickcheck"}
TRIALS=${E2E_TRIALS:-3}
TIMEOUT=${E2E_TIMEOUT:-5}

work=$(mktemp -d)
export ETNA_HOME="$work/home"
trap 'rm -rf "$work"' EXIT
cd "$work"

step() { printf '\n== %s\n' "$*"; }

step "setup"
"$ETNA" setup >/dev/null
"$ETNA" experiment new e2e >/dev/null

step "workload add $WORKLOAD"
"$ETNA" workload add --experiment e2e "$WORKLOAD"

step "workload test $WORKLOAD (unmutated; build + one run per task)"
# A pre-existing bug on the unmutated program is reported, not fatal here:
# `experiment check` below is where it is judged.
"$ETNA" workload test --experiment e2e "$WORKLOAD" --timeout "$TIMEOUT" || true

step "experiment run ($MUTATIONS x $STRATEGIES, $TRIALS trials)"
python3 - "$work/e2e/tests/$WORKLOAD.json" "$work/e2e/tests/e2e.json" \
  "$MUTATIONS" "$STRATEGIES" "$TRIALS" "$TIMEOUT" <<'PY'
import json, sys
src, dst, muts, strats, trials, timeout = sys.argv[1:]
muts, strats = muts.split(), strats.split()
tests = [t for t in json.load(open(src)) if t["mutations"] and all(m in muts for m in t["mutations"])]
for t in tests:
    t["trials"], t["timeout"] = int(trials), float(timeout)
    t["tasks"] = [k for k in t["tasks"] if k.get("strategy") in strats]
tests = [t for t in tests if t["tasks"]]
assert tests, f"no tests for mutations {muts} and strategies {strats}"
json.dump(tests, open(dst, "w"), indent=2)
print(f"{len(tests)} test(s), {sum(len(t['tasks']) for t in tests)} task(s)")
PY
"$ETNA" experiment run --name e2e --tests e2e

store="$work/e2e/store.jsonl"
found=$(grep -c '"status":"\(found_bug\|failed\)"' "$store" || true)
total=$(grep -c . "$store")
echo "store: $total trial(s), $found found the bug"
if [ "$found" -eq 0 ]; then
  echo "no trial found any injected bug; the workload or etna is broken" >&2
  exit 1
fi

step "experiment compare"
"$ETNA" experiment compare --name e2e --tests e2e --bootstrap 200
for f in compare_summary.csv compare_km.csv compare_km.svg; do
  test -s "$work/e2e/figures/$f" || { echo "missing figures/$f" >&2; exit 1; }
done

step "experiment check"
# 0 = clean, 2 = follow-ups only; 1 (a failed check) is reported but, like
# the smoke test, not fatal: it describes the workload, not etna.
set +e
"$ETNA" experiment check --name e2e --tests e2e
code=$?
set -e
echo "experiment check exited $code"
[ "$code" -le 2 ]

echo
echo "e2e: ok"

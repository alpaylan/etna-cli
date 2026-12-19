#!/usr/bin/env bash
# Check `etna experiment compare`'s shrinking statistics against the
# "Evaluating Shrinking" artifact (https://github.com/alpaylan/shrinking-evaluation):
# for every workload and generator family, the Friedman / post-hoc
# Wilcoxon lines must equal figures/STATS_FRIEDMAN.md, number for number.
#
# Usage: scripts/validate-shrinking-artifact.sh <artifact checkout> [etna binary]
set -euo pipefail
ART=$(cd "$1" && pwd)
ETNA=${2:-etna}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export ETNA_HOME="$work/home"
"$ETNA" setup >/dev/null
out="$work/ours.md"
: > "$out"
for wl in bst rbt stlc fsub; do
  exp="$work/$wl"
  mkdir -p "$exp/figures" "$exp/workloads"
  (cd "$exp" && git init -q)
  echo "name = \"sev-$wl\"" > "$exp/etna.toml"
  cat "$ART/store.$wl.det.jsonl" "$ART"/store."$wl".{quick,hedgehog,falsify}.shrink-default.jsonl > "$exp/store.jsonl"
  "$ETNA" experiment register "sev-$wl" "$exp" >/dev/null
  for fam in "vanilla:Quick Hedgehog Falsify" "qbe:QuickGbE HedgehogGbE FalsifyGbE" \
             "cbc:QuickCBC HedgehogCBC FalsifyCBC" "cbc:Correct HedgehogCBC FalsifyCBC"; do
    name=${fam%%:*}; libs=${fam#*:}
    grep -q "\"strategy\":\"${libs%% *}\"" "$exp/store.jsonl" || continue
    echo "## $wl/$name" >> "$out"
    # shellcheck disable=SC2086
    "$ETNA" experiment compare --name "sev-$wl" --only $libs --ground-truth Lean LeanRev \
      --within property mutations --bootstrap 10 --figure v 2>/dev/null \
      | grep -E 'Friedman|  vs |^    [A-Za-z]+ vs ' >> "$out" || true
  done
done
python3 - "$ART/figures/STATS_FRIEDMAN.md" "$out" <<'PY'
import re, sys
num = re.compile(r'[-+]?\d+\.?\d*(?:e[-+]\d+)?')
def blocks(text, header):
    out, cur = {}, None
    for line in text.splitlines():
        m = re.match(header, line)
        if m:
            cur = (m.group(1).lower(), m.group(2)); out[cur] = []; continue
        if cur and ('Friedman' in line or ' vs ' in line):
            line = re.sub(r'avg ranks:.*', '', line).replace('χ²', '').replace('chi2', '')
            line = re.sub(r'^.*?(Friedman|median)', r'\1', line)
            out[cur].append(num.findall(line))
    return out
paper = blocks(open(sys.argv[1]).read(), r'## (\w+) / (\w+)')
ours = blocks(open(sys.argv[2]).read(), r'## (\w+)/(\w+)')
bad = [k for k in paper if paper[k] != ours.get(k)]
lines = sum(len(v) for v in paper.values())
print(f"{len(paper) - len(bad)} of {len(paper)} workload/family blocks identical ({lines} lines)")
sys.exit(1 if bad else 0)
PY

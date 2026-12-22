#!/usr/bin/env bash
# Run every recipe against a reference and print one summary line per recipe.
#
# Environment:
#   REF       sim (default, hexagon-sim: the authoritative reference) | sdk (the SDK's QEMU)
#   QEMU      QEMU under test        (required: path to qemu-system-hexagon)
#   INSTSET   instruction database   (default: test_run_sept20_93f5afbe76/instructions.json)
#   RECIPES   glob of recipe names   (default: * except the v79/v85 recipes 33-37, see run_v85.sh)
#   N, P, T   iterations, packets per program, threads (default 60, 30, 8)
#   SEED      base seed (default: random per recipe, printed in each log)
#   OUT       results directory      (default: results)
#   BIN       hex-verif binary       (default: ./target/release/hex-verif)
#   DRIVER    direct (default, the program prints its registers) | lldb (slower cross-check)
set -u
cd "$(dirname "$0")"
SDK=/opt/Hexagon_SDK/6.4.0.2
: "${QEMU:?set QEMU to the qemu-system-hexagon under test}"
OUT=${OUT:-results}
mkdir -p "$OUT"
# The default database is generated, not tracked: see test_run_sept20_93f5afbe76/instructions.PROVENANCE.md
# (hex-dump --llvm-project <llvm-project tree> -o <file>), or pass INSTSET=instsets/hexagon_v85.json.
INSTSET=${INSTSET:-test_run_sept20_93f5afbe76/instructions.json}
[ -r "$INSTSET" ] || { echo "instruction database $INSTSET not found; set INSTSET or generate it (see run_all.sh)" >&2; exit 2; }
ref_args=()
case "${REF:-sim}" in
  sim) ;;
  sdk) ref_args=(--ref-qemu "$SDK/tools/Tools/QEMUHexagon/bin/qemu-system-hexagon") ;;
  *) echo "REF must be sim or sdk" >&2; exit 2 ;;
esac
seed_args=()
[ -n "${SEED:-}" ] && seed_args=(--seed "$SEED")
fail=0
for r in recipes/${RECIPES:-*}.toml; do
  n=$(basename "$r" .toml)
  [ -z "${RECIPES:-}" ] && case "$n" in 3[3-7]_*|39_*|40_*) continue ;; esac
  "${BIN:-./target/release/hex-verif}" \
    --instset "$INSTSET" --recipe "$r" \
    --toolchain "$SDK/tools/HEXAGON_Tools/19.0.04" \
    "${ref_args[@]}" \
    --qemu "$QEMU" \
    --machine V81QA_1 --isa-version v73 -n "${N:-60}" -p "${P:-30}" -t "${T:-8}" \
    "${seed_args[@]}" --driver "${DRIVER:-direct}" --coverage-file "$OUT/coverage.json" \
    --results-dir "$OUT/$n" > "$OUT/$n.log" 2>&1
  rc=$?
  [ $rc -ne 0 ] && fail=1
  echo "$n: rc=$rc $(grep -E 'Passed|Mismatches|Build fail|QEMU crashes|Harness' "$OUT/$n/summary.txt" 2>/dev/null | tr -s ' ' | tr '\n' ' ')"
done
exit $fail

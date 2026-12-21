#!/usr/bin/env bash
# Run the recipes that need a newer toolchain, instruction database and machine than run_all.sh:
# HLX, HMX and DMA (33-35, 37 and 38, ISA v85; 39 is known to fail on QEMU, run it with RECIPES=39_dma_ext) and the HVX floating point recipe (36, ISA v79).
#
# Environment:
#   QEMU      QEMU under test        (required: a build with HLX and HMX, e.g. libqemu_)
#   RECIPES   glob of recipe names   (default: 3[3-8]_*)
#   N, P, T   iterations, packets per program, threads (default 60, 40, 8)
#   SEED      base seed (default: random per recipe, printed in each log)
#   OUT       results directory      (default: results_v85)
#   BIN       hex-verif binary       (default: ./target/release/hex-verif)
#
# hexagon-sim is the reference. SDK 6.7.0.0's sim returns zero for HVX floating point on its v81 and v85
# models, so recipe 36 runs as ISA v79.
set -u
cd "$(dirname "$0")"
: "${QEMU:?set QEMU to the qemu-system-hexagon under test}"
TOOLS=/opt/Hexagon_SDK/6.7.0.0/tools/HEXAGON_Tools/21.0.04
OUT=${OUT:-results_v85}
mkdir -p "$OUT"
seed_args=()
[ -n "${SEED:-}" ] && seed_args=(--seed "$SEED")
fail=0
for r in recipes/${RECIPES:-3[3-8]_*}.toml; do
  n=$(basename "$r" .toml)
  case "$n" in
    36_*) isa=v79; machine=V79NA_1 ;;
    *) isa=v85; machine=V85NA_1 ;;
  esac
  "${BIN:-./target/release/hex-verif}" \
    --instset instsets/hexagon_v85.json --recipe "$r" \
    --toolchain "$TOOLS" --qemu "$QEMU" \
    --machine "$machine" --isa-version "$isa" -n "${N:-60}" -p "${P:-40}" -t "${T:-8}" \
    "${seed_args[@]}" --coverage-file "$OUT/coverage.json" \
    --results-dir "$OUT/$n" > "$OUT/$n.log" 2>&1
  rc=$?
  [ $rc -ne 0 ] && fail=1
  echo "$n: rc=$rc $(grep -E 'Passed|Mismatches|Build fail|QEMU crashes|Harness' "$OUT/$n/summary.txt" 2>/dev/null | tr -s ' ' | tr '\n' ' ')"
done
exit $fail

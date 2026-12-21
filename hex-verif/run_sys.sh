#!/usr/bin/env bash
# System-mode campaign: interrupts (swi, IMASK, IAD, SSR.IE, wait) and the
# qtimer/L2VIC, on hexagon-sim (with the qtimer/l2vic cosims) against QEMU.
# Runs the single-thread, two-thread and TLB variants.
#
# env: QEMU (required: the qemu-system-hexagon under test), REF=sim|sdk, N, T,
#      SEED, OUT, BIN, EXTRA
set -eu
cd "$(dirname "$0")"
BIN=${BIN:-./target/release/hex-verif}
: "${QEMU:?set QEMU to the qemu-system-hexagon under test}"
N=${N:-200}
T=${T:-6}
SEED=${SEED:-1}
OUT=${OUT:-sys_results_$(date +%Y%m%d_%H%M%S)}
REFARG=()
[ "${REF:-sim}" = sdk ] && REFARG=(--ref-qemu /opt/Hexagon_SDK/6.4.0.2/tools/Tools/QEMUHexagon/bin/qemu-system-hexagon)
for mode in "" "--mt" "--tlb"; do
  name=${mode:-single}; name=${name#--}
  echo "== $name"
  # shellcheck disable=SC2086
  "$BIN" --system-mode $mode --qemu "$QEMU" "${REFARG[@]}" --machine V81QA_1 \
    -n "$N" -t "$T" --seed "$SEED" --results-dir "$OUT/$name" ${EXTRA:-}
done

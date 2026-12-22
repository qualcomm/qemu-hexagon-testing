# Instruction databases

`hexagon_v85.json`: scalar, HVX, HLX (`LX_*`) and HMX (`M8_*`) instructions, 2637 in all (1742 scalar,
723 HVX, 162 HLX, 10 HMX).

Generated with

    hex-dump --llvm-project <toolchain_for_hexagon>/llvm-project -o instsets/hexagon_v85.json

from the LLVM Hexagon `.td` files at revision `51210fa88027` (the llvm-project of
`/home/brian/src/toolchain_for_hexagon`). The instruction database `hex-verif` used before
(`test_run_sept20_93f5afbe76/instructions.json`) predates HLX and HMX.

Use it with `--isa-version v85` and a toolchain that knows `-mv85 -mhlx -mhmx` (SDK 6.7.0.0, clang
21.0.04). The machine for QEMU is `V85NA_1`.

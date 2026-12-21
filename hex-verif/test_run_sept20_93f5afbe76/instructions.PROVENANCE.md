# Provenance of `instructions.json`

`instructions.json` is produced by `hex-dump` from LLVM's
`llvm/lib/Target/Hexagon/HexagonDepInstrInfo.td`:

    hex-dump --llvm-project <llvm-project tree> -o instructions.json

This file was regenerated from the LLVM 23.1.6 tree that the Hexagon toolchain
build unpacks at

    toolchain_for_hexagon/build-dec08/obj_buildroot_23.1.5_qemu/build/llvm-23.1.6

(a source tree, not a git checkout, so there is no LLVM revision). The `.td`
file's SHA-256 is recorded in the file's `provenance` object
(`source_sha256`, `ba4c4403610b83161abc786a47d84a2dce92cd4199fd7aabf8996a24209caddf`).

The database written before provenance was recorded (September 2026) has
exactly the same 2970 parsed defs and the same 2384 instructions: the
instruction lists compare equal, so earlier results and the coverage history
stay valid. Only the `provenance` object is new.

`hex-dump` records `llvm_revision` and `llvm_dirty` only when the given path is
itself the root of a git checkout. A tree unpacked inside another repository
used to be reported with that repository's revision, which is not LLVM's.

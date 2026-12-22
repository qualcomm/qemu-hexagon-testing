//! Every generated block must be accepted by the Hexagon assembler.
//!
//! Skipped (with a message) when the SDK toolchain is not installed, so the
//! test is harmless in environments without it. Set `HEXAGON_CLANG` to point
//! at a different `hexagon-clang`.

use std::path::PathBuf;
use std::process::Command;

use hex_prog::blocks::{gen_block, BlockKind};
use rand::rngs::StdRng;
use rand::SeedableRng;

fn clang() -> Option<PathBuf> {
    let p = std::env::var_os("HEXAGON_CLANG")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            "/opt/Hexagon_SDK/6.4.0.2/tools/HEXAGON_Tools/19.0.04/Tools/bin/hexagon-clang".into()
        });
    p.exists().then_some(p)
}

#[test]
fn all_blocks_assemble() {
    let Some(clang) = clang() else {
        eprintln!("skipping: hexagon-clang not found");
        return;
    };
    let kinds = [
        BlockKind::AddrModes,
        BlockKind::NewValue,
        BlockKind::CtrlRegs,
        BlockKind::Atomics,
        BlockKind::HvxMemForms,
        BlockKind::Faults,
    ];
    let dir = tempfile::tempdir().unwrap();
    for hvx in [false, true] {
        for kind in kinds {
            if kind == BlockKind::HvxMemForms && !hvx {
                continue;
            }
            let mut rng = StdRng::seed_from_u64(0x5eed);
            let mut src = String::from(
                ".text\n.globl main\nmain:\n.data\n.balign 65536\nmem_region:\n.space 65536\n\
                 .balign 128\nhvx_mem_region:\n.space 65536\n.text\n",
            );
            for _ in 0..300 {
                let b = gen_block(kind, &mut rng, hvx);
                for line in &b.lines {
                    src.push_str(line);
                    src.push('\n');
                }
            }
            let s = dir.path().join("blocks.s");
            std::fs::write(&s, &src).unwrap();
            let mut cmd = Command::new(&clang);
            cmd.args(["-c", "-mv73", "-ferror-limit=0"]);
            if hvx {
                cmd.arg("-mhvx");
            }
            let out = cmd
                .arg(&s)
                .arg("-o")
                .arg(dir.path().join("blocks.o"))
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            // Show the first few diagnostics with the offending source line.
            assert!(
                out.status.success(),
                "{:?} (hvx={}) does not assemble:\n{}",
                kind,
                hvx,
                err.lines().take(12).collect::<Vec<_>>().join("\n")
            );
        }
    }
}

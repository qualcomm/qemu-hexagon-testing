//! Which generated packets actually ran.
//!
//! Coverage by generation overstates what was tested: packets behind a taken
//! branch, a skipped loop body, or after a fault never execute. This module
//! runs the program once more on hexagon-sim with its per-packet PC trace,
//! restricted to the generated code, and maps the executed PCs back to
//! source lines through the DWARF line table (programs are built with `-g`).

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::exec::run_with_timeout;
use crate::harness::ToolchainPaths;

/// Addresses of the generated code: from `steps` up to `crc_all`, which the
/// template places after every generated function.
fn code_range(toolchain: &ToolchainPaths, elf: &Path) -> Result<(u32, u32)> {
    let out = Command::new(toolchain.tool("hexagon-nm"))
        .arg(elf)
        .output()
        .context("failed to run hexagon-nm")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let addr = |sym: &str| -> Result<u32> {
        text.lines()
            .filter_map(|l| {
                let mut f = l.split_whitespace();
                let a = f.next()?;
                let _kind = f.next()?;
                (f.next()? == sym).then(|| u32::from_str_radix(a, 16).ok())?
            })
            .next()
            .with_context(|| format!("symbol `{}` not found", sym))
    };
    Ok((addr("steps")?, addr("crc_all")?))
}

/// PCs of executed packets in a hexagon-sim `--pctrace_min` file.
pub fn parse_pc_trace(trace: &str) -> BTreeSet<u32> {
    let mut pcs = BTreeSet::new();
    for line in trace.lines() {
        if !line.starts_with("TNUM=") {
            continue;
        }
        if let Some(rest) = line.split("PC=").nth(1) {
            let hex: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
            if let Ok(pc) = u32::from_str_radix(&hex, 16) {
                pcs.insert(pc);
            }
        }
    }
    pcs
}

/// Address -> source line rows from `llvm-dwarfdump --debug-line`.
pub fn parse_line_table(dump: &str) -> Vec<(u32, u32)> {
    let mut rows = Vec::new();
    for line in dump.lines() {
        let line = line.trim_start();
        if !line.starts_with("0x") {
            continue;
        }
        let mut f = line.split_whitespace();
        let (Some(a), Some(l)) = (f.next(), f.next()) else {
            continue;
        };
        if let (Ok(a), Ok(l)) = (
            u32::from_str_radix(a.trim_start_matches("0x"), 16),
            l.parse::<u32>(),
        ) {
            rows.push((a, l));
        }
    }
    rows
}

/// Source lines (1-based, in the assembly file) of the packets that ran.
pub fn executed_lines(
    toolchain: &ToolchainPaths,
    elf: &Path,
    work_dir: &Path,
    timeout: Duration,
) -> Result<BTreeSet<u32>> {
    let (start, end) = code_range(toolchain, elf)?;
    let trace_path = work_dir.join("pctrace.txt");
    let _ = std::fs::remove_file(&trace_path);

    let mut cmd = Command::new(toolchain.tool("hexagon-sim"));
    cmd.arg(format!("--m{}", toolchain.isa_version))
        .arg("--pctrace_min")
        .arg(&trace_path)
        .arg("--pcfilter")
        .arg(format!("{:#x}-{:#x}", start, end))
        .arg(elf)
        // hexagon-sim writes pmu_stats.txt and q6ss.cfg to its working directory.
        .current_dir(work_dir);
    let (_, timed_out) = run_with_timeout(cmd, timeout)?;
    if timed_out {
        bail!("hexagon-sim timed out while tracing");
    }
    let trace = std::fs::read_to_string(&trace_path).context("no pctrace output")?;
    let _ = std::fs::remove_file(&trace_path);
    let pcs: BTreeSet<u32> = parse_pc_trace(&trace)
        .into_iter()
        .filter(|pc| (start..end).contains(pc))
        .collect();

    let dump = Command::new(toolchain.tool("hexagon-llvm-dwarfdump"))
        .arg("--debug-line")
        .arg(elf)
        .output()
        .context("failed to run hexagon-llvm-dwarfdump")?;
    let rows = parse_line_table(&String::from_utf8_lossy(&dump.stdout));
    let line_of: std::collections::HashMap<u32, u32> = rows.into_iter().collect();
    Ok(pcs
        .iter()
        .filter_map(|pc| line_of.get(pc).copied())
        .collect())
}

/// The instruction texts in a packet line: `{ a ; b }{ c }` gives a, b, c.
pub fn packet_instruction_texts(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open..].find('}') else {
            break;
        };
        let body = &rest[open + 1..open + close];
        out.extend(
            body.split(" ; ")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        );
        rest = &rest[open + close + 1..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pc_trace() {
        let t = "TNUM=0:PCYC=3:PC=0\tjump PC+152 //slot=3:tag=J2_jump\n\nThread registers:\nr00 : 0x1\nTNUM=0:PCYC=9:PC=722c\n{\n\tR3 = x\n}\nTNUM=0:PCYC=11:PC=7230\n";
        let pcs = parse_pc_trace(t);
        assert_eq!(pcs.into_iter().collect::<Vec<_>>(), vec![0, 0x722c, 0x7230]);
    }

    #[test]
    fn parses_line_table() {
        let d = "Address Line Column\n------\n0x00000000000070d8      8      0      1   0             0       0  is_stmt\n0x00000000000070dc      9      0      1\nfoo 1 2\n";
        assert_eq!(parse_line_table(d), vec![(0x70d8, 8), (0x70dc, 9)]);
    }

    #[test]
    fn splits_packets() {
        assert_eq!(
            packet_instruction_texts("    { r1 = add(r2,r3) ; if (p0) r4 = #1 } { nop }"),
            vec!["r1 = add(r2,r3)", "if (p0) r4 = #1", "nop"]
        );
        assert!(packet_instruction_texts(".Lcf_1:").is_empty());
    }
}

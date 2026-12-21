//! Failure minimization.
//!
//! A failing program is reduced in four steps, each keeping only changes
//! that still reproduce *the same failure* (see [`Outcome::same_failure_as`]):
//!
//! 1. fewer body iterations,
//! 2. ddmin over whole packets of `steps`,
//! 3. removal of single instructions inside the remaining packets,
//! 4. simplification of initial register values to zero.
//!
//! Candidates of one round are tested in parallel (`jobs` at a time).

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;

use crate::harness::{build, evaluate, Outcome, RunSpec};

/// Upper bound on candidate evaluations for one failure.
const MAX_TESTS: usize = 400;

/// Result of the minimization process.
#[derive(Debug)]
pub struct MinimizationResult {
    pub original_packets: usize,
    pub minimized_packets: usize,
    pub minimized_asm: String,
    /// Candidate programs evaluated.
    pub tests: usize,
}

struct Ctx<'a> {
    spec: &'a RunSpec,
    work_dir: &'a Path,
    original: &'a Outcome,
    jobs: usize,
    counter: AtomicUsize,
}

impl Ctx<'_> {
    fn tests_run(&self) -> usize {
        self.counter.load(Ordering::Relaxed)
    }

    /// Does `asm` (run with `checkpoints` iterations) show the same failure?
    fn reproduces(&self, asm: &str, checkpoints: usize) -> bool {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        let dir = self.work_dir.join(format!("min_{}", n));
        if std::fs::create_dir_all(&dir).is_err() {
            return false;
        }
        let (src, elf) = (dir.join("test.S"), dir.join("test.elf"));
        if std::fs::write(&src, asm).is_err() {
            return false;
        }
        let mut spec = self.spec.clone();
        spec.checkpoints = checkpoints;
        // Candidates that hang for an unrelated reason must not cost a
        // full timeout each; only hang failures need the long one.
        if !matches!(self.original, Outcome::Mismatch { signature, .. } if signature.iter().any(|s| s.starts_with("hang")))
        {
            spec.timeout = spec.timeout.min(Duration::from_secs(20));
        }
        let hit = matches!(build(&spec, &src, &elf), Ok(true))
            && matches!(evaluate(&spec, &dir, &elf), Ok((_, o)) if o.same_failure_as(self.original));
        let _ = std::fs::remove_dir_all(&dir);
        hit
    }

    /// Test candidates in batches of `jobs`; return the index of the first
    /// (lowest) candidate that reproduces.
    fn first_hit(&self, candidates: &[(String, usize)]) -> Option<usize> {
        for (batch_no, batch) in candidates.chunks(self.jobs.max(1)).enumerate() {
            if self.tests_run() >= MAX_TESTS {
                return None;
            }
            let hits: Vec<bool> = std::thread::scope(|scope| {
                let handles: Vec<_> = batch
                    .iter()
                    .map(|(asm, n)| scope.spawn(move || self.reproduces(asm, *n)))
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or(false))
                    .collect()
            });
            if let Some(i) = hits.iter().position(|&h| h) {
                return Some(batch_no * self.jobs.max(1) + i);
            }
        }
        None
    }
}

/// Minimize a failing program.
pub fn minimize_failure(
    spec: &RunSpec,
    work_dir: &Path,
    asm_content: &str,
    original: &Outcome,
    jobs: usize,
) -> Result<MinimizationResult> {
    let ctx = Ctx {
        spec,
        work_dir,
        original,
        jobs,
        counter: AtomicUsize::new(0),
    };
    let mut asm = asm_content.to_string();
    let mut checkpoints = spec.checkpoints;
    let original_packets = extract_step_packet_indices(&asm).len();

    // 1. Fewer iterations (the failure often shows up in the first one).
    let candidates: Vec<(String, usize)> = (1..checkpoints)
        .map(|n| (set_iterations(&asm, n), n))
        .collect();
    if let Some(i) = ctx.first_hit(&candidates) {
        let (a, n) = candidates[i].clone();
        eprintln!("  min: iterations {} -> {}", checkpoints, n);
        asm = a;
        checkpoints = n;
    }

    // 2. ddmin over whole packets.
    asm = ddmin_packets(&ctx, asm, checkpoints);

    // 3. Single instructions inside packets.
    asm = reduce_inside_packets(&ctx, asm, checkpoints);

    // 4. Initial register values.
    asm = zero_init_values(&ctx, asm, checkpoints);

    let minimized_packets = extract_step_packet_indices(&asm).len();
    eprintln!(
        "  min: done, {} -> {} packets in {} tests",
        original_packets,
        minimized_packets,
        ctx.tests_run()
    );
    Ok(MinimizationResult {
        original_packets,
        minimized_packets,
        minimized_asm: asm,
        tests: ctx.tests_run(),
    })
}

/// Replace the body-loop iteration count (`{ r28 = #N }` in `init`).
fn set_iterations(asm: &str, n: usize) -> String {
    asm.lines()
        .map(|l| {
            if l.trim().starts_with("{ r28 = #") && l.trim().ends_with('}') {
                format!("    {{ r28 = #{} }}", n)
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

fn ddmin_packets(ctx: &Ctx, asm: String, checkpoints: usize) -> String {
    let all_indices = extract_step_packet_indices(&asm);
    if all_indices.is_empty() {
        return asm;
    }
    let all_set: HashSet<usize> = all_indices.iter().copied().collect();
    let mut current = all_indices;
    let mut n = 2usize;

    'outer: while current.len() >= 2 && ctx.tests_run() < MAX_TESTS {
        let chunks = partition(&current, n);

        // Reduce to a single chunk...
        let subsets: Vec<(String, usize)> = chunks
            .iter()
            .map(|c| (rebuild_with_packets(&asm, &all_set, c), checkpoints))
            .collect();
        if let Some(i) = ctx.first_hit(&subsets) {
            eprintln!("  ddmin: subset {} -> {}", current.len(), chunks[i].len());
            current = chunks[i].clone();
            n = 2;
            continue 'outer;
        }

        // ...or drop one chunk.
        let complements: Vec<Vec<usize>> = (0..chunks.len())
            .map(|i| {
                chunks
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| *j != i)
                    .flat_map(|(_, c)| c.iter().copied())
                    .collect()
            })
            .collect();
        let cands: Vec<(String, usize)> = complements
            .iter()
            .map(|c| (rebuild_with_packets(&asm, &all_set, c), checkpoints))
            .collect();
        if let Some(i) = ctx.first_hit(&cands) {
            eprintln!(
                "  ddmin: complement {} -> {}",
                current.len(),
                complements[i].len()
            );
            current = complements[i].clone();
            n = n.saturating_sub(1).max(2);
            continue 'outer;
        }

        if n < current.len() {
            n = (2 * n).min(current.len());
        } else {
            break; // 1-minimal
        }
    }
    rebuild_with_packets(&asm, &all_set, &current)
}

/// Split `{ a ; b ; c }` into its instructions. Only for lines with exactly
/// one packet and no loop-end suffix.
fn split_packet(line: &str) -> Option<Vec<String>> {
    let t = line.trim();
    if !t.starts_with('{') || !t.ends_with('}') || t.matches('{').count() != 1 {
        return None;
    }
    let inner = &t[1..t.len() - 1];
    Some(inner.split(';').map(|s| s.trim().to_string()).collect())
}

fn reduce_inside_packets(ctx: &Ctx, mut asm: String, checkpoints: usize) -> String {
    loop {
        if ctx.tests_run() >= MAX_TESTS {
            return asm;
        }
        let lines: Vec<String> = asm.lines().map(|l| l.to_string()).collect();
        let packets = extract_step_packet_indices(&asm);
        // Candidates: (line index, instruction index) pairs, in order.
        let mut cands: Vec<(usize, usize, String)> = Vec::new();
        for &li in &packets {
            if let Some(insns) = split_packet(&lines[li]) {
                if insns.len() < 2 {
                    continue;
                }
                for j in 0..insns.len() {
                    let rest: Vec<&str> = insns
                        .iter()
                        .enumerate()
                        .filter(|(k, _)| *k != j)
                        .map(|(_, s)| s.as_str())
                        .collect();
                    let mut new_lines = lines.clone();
                    new_lines[li] = format!("    {{ {} }}", rest.join(" ; "));
                    cands.push((li, j, new_lines.join("\n") + "\n"));
                }
            }
        }
        if cands.is_empty() {
            return asm;
        }
        let tests: Vec<(String, usize)> = cands
            .iter()
            .map(|(_, _, a)| (a.clone(), checkpoints))
            .collect();
        match ctx.first_hit(&tests) {
            Some(i) => asm = cands[i].2.clone(),
            None => return asm,
        }
    }
}

fn zero_init_values(ctx: &Ctx, mut asm: String, checkpoints: usize) -> String {
    // The `{ rN = ##0xXXXXXXXX }` lines right after the `// init values` marker. Other lines of
    // that shape (HMX/VTCM base addresses) come before the marker and must keep their values.
    let is_value_line = |l: &str| {
        let t = l.trim();
        t.starts_with("{ r") && t.contains("= ##0x") && t.ends_with('}')
    };
    let is_init_line = |l: &str| is_value_line(l) && !l.contains("= ##0x00000000");
    let lines: Vec<String> = asm.lines().map(|l| l.to_string()).collect();
    let Some(a) = lines
        .iter()
        .position(|l| l.trim().starts_with("// init values"))
    else {
        return asm;
    };
    let b = (a + 1..lines.len())
        .find(|&i| !is_value_line(&lines[i]))
        .unwrap_or(lines.len());
    let zero = |l: &str| {
        let reg = l
            .trim()
            .trim_start_matches("{ ")
            .split(' ')
            .next()
            .unwrap_or("r0");
        format!("    {{ {} = ##0x00000000 }}", reg)
    };

    // All at once first.
    let all: Vec<String> = lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            if i > a && i < b && is_init_line(l) {
                zero(l)
            } else {
                l.clone()
            }
        })
        .collect();
    let all_asm = all.join("\n") + "\n";
    if all_asm != asm && ctx.first_hit(&[(all_asm.clone(), checkpoints)]).is_some() {
        return all_asm;
    }

    // Otherwise one register at a time.
    let targets: Vec<usize> = (a + 1..b).filter(|&i| is_init_line(&lines[i])).collect();
    for i in targets {
        if ctx.tests_run() >= MAX_TESTS {
            break;
        }
        let mut cur_lines: Vec<String> = asm.lines().map(|l| l.to_string()).collect();
        cur_lines[i] = zero(&cur_lines[i]);
        let cand = cur_lines.join("\n") + "\n";
        if ctx.first_hit(&[(cand.clone(), checkpoints)]).is_some() {
            asm = cand;
        }
    }
    asm
}

/// Extract line indices of removable packets within the `steps` function.
///
/// A removable packet is any `{ ... }` line between the `steps:` label and
/// the `.globl test_end` / `test_end:` marker.
pub fn extract_step_packet_indices(asm: &str) -> Vec<usize> {
    let mut indices = Vec::new();
    let mut in_steps = false;

    for (i, line) in asm.lines().enumerate() {
        let trimmed = line.trim();

        if trimmed == "steps:" {
            in_steps = true;
            continue;
        }

        if in_steps && (trimmed.starts_with(".globl test_end") || trimmed == "test_end:") {
            break;
        }

        // Loop setup/end, frame management and loop counters are structure,
        // not removable content.
        if in_steps
            && trimmed.starts_with('{')
            && trimmed.ends_with('}')
            && !hex_prog::control_flow::is_structural(trimmed)
        {
            indices.push(i);
        }
    }

    indices
}

/// Partition `items` into `n` roughly-equal chunks.
fn partition(items: &[usize], n: usize) -> Vec<Vec<usize>> {
    let n = n.min(items.len()).max(1);
    let chunk_size = items.len().div_ceil(n);
    items.chunks(chunk_size).map(|c| c.to_vec()).collect()
}

/// Rebuild assembly keeping only the specified packet lines (and all non-packet lines).
///
/// `all_packet_set` is the full set of packet line indices (computed once).
/// `included` is the subset of packet indices to keep.
fn rebuild_with_packets(asm: &str, all_packet_set: &HashSet<usize>, included: &[usize]) -> String {
    let included_set: HashSet<usize> = included.iter().copied().collect();
    let mut out = asm
        .lines()
        .enumerate()
        .filter(|(i, _)| !all_packet_set.contains(i) || included_set.contains(i))
        .map(|(_, line)| line)
        .collect::<Vec<_>>()
        .join("\n");
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASM: &str = "\
.text
steps:
    { r0 = add(r1,r2) }
    { r3 = sub(r4,r5) }
    { r6 = and(r7,r8) }
.globl test_end
test_end:
    { jumpr r31 }
.data";

    #[test]
    fn test_extract_step_packet_indices() {
        assert_eq!(extract_step_packet_indices(ASM).len(), 3);
    }

    #[test]
    fn test_rebuild_with_packets_subset() {
        let indices = extract_step_packet_indices(ASM);
        let all_set: HashSet<usize> = indices.iter().copied().collect();
        let rebuilt = rebuild_with_packets(ASM, &all_set, &[indices[0], indices[2]]);
        assert!(rebuilt.contains("r0 = add"));
        assert!(!rebuilt.contains("r3 = sub"));
        assert!(rebuilt.contains("r6 = and"));
        assert!(rebuilt.contains("test_end:"));
        assert!(rebuilt.ends_with('\n'));
    }

    #[test]
    fn test_rebuild_with_packets_none() {
        let indices = extract_step_packet_indices(ASM);
        let all_set: HashSet<usize> = indices.iter().copied().collect();
        let rebuilt = rebuild_with_packets(ASM, &all_set, &[]);
        assert!(!rebuilt.contains("r0 = add"));
        assert!(rebuilt.contains("test_end:"));
    }

    #[test]
    fn test_partition() {
        let items: Vec<usize> = (0..5).collect();
        let chunks = partition(&items, 2);
        assert_eq!(chunks, vec![vec![0, 1, 2], vec![3, 4]]);
        let items: Vec<usize> = (0..4).collect();
        assert_eq!(partition(&items, 4).len(), 4);
        let items: Vec<usize> = (0..3).collect();
        assert_eq!(partition(&items, 10).len(), 3);
        let items: Vec<usize> = (0..6).collect();
        assert_eq!(
            partition(&items, 3),
            vec![vec![0, 1], vec![2, 3], vec![4, 5]]
        );
    }

    #[test]
    fn test_extract_ignores_non_steps() {
        let asm = "\
main:
    { allocframe(#64) }
    { call init }
steps:
    { r0 = add(r1,r2) }
.globl test_end
test_end:
    { jumpr r31 }";
        assert_eq!(extract_step_packet_indices(asm).len(), 1);
    }

    #[test]
    fn test_split_packet() {
        assert_eq!(
            split_packet("    { r0 = add(r1,r2) ; r3 = sub(r4,r5) }"),
            Some(vec![
                "r0 = add(r1,r2)".to_string(),
                "r3 = sub(r4,r5)".to_string()
            ])
        );
        // several packets on one line (blocks) are left alone
        assert_eq!(split_packet("{ r6 = #1 } { r7 = #2 }"), None);
        assert_eq!(split_packet(".Lcf_1:"), None);
    }

    #[test]
    fn test_set_iterations() {
        let asm = "init:\n    { r28 = #3 }\n    { r27 = ##mem_region }\n";
        let out = set_iterations(asm, 1);
        assert!(out.contains("{ r28 = #1 }"));
        assert!(out.contains("r27 = ##mem_region"));
    }
}

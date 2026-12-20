use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use hex_instset::database::InstructionDb;
use hex_prog::recipe::Recipe;
use hex_prog::template::ProgramGenerator;

use crate::coverage::{CoverageCounts, CoverageTracker, EncodingSpace};
pub use crate::harness::ToolchainPaths;
use crate::harness::{build, evaluate, validate_packets, Outcome, RunSpec};
use crate::reproducer::minimize_failure;
use crate::stats::Stats;

/// Configuration for a verification run.
#[derive(Debug, Clone)]
pub struct VerificationConfig {
    pub toolchain: ToolchainPaths,
    pub results_dir: PathBuf,
    /// Keep artifacts of passing iterations.
    pub keep_passing: bool,
    /// Maximum number of iterations. `None` means unlimited (run until deadline or Ctrl-C).
    pub max_iterations: Option<usize>,
    /// Deadline after which no new iterations start. `None` means no time limit.
    pub deadline: Option<Instant>,
    pub packets_per_test: usize,
    pub base_seed: u64,
    pub num_threads: usize,
    /// Template recipe with filter/synthesis settings. Seed is overridden per iteration.
    pub template_recipe: Recipe,
    /// Per-side timeout.
    pub timeout: Duration,
    /// Candidates the minimizer evaluates concurrently.
    pub minimize_jobs: usize,
    /// Persistent generation counts, read at start (to bias selection toward
    /// instructions generated least) and updated at the end.
    pub coverage_file: Option<PathBuf>,
    /// Trace each program on hexagon-sim to count executed instructions.
    pub executed_coverage: bool,
    /// How registers are read at each checkpoint.
    pub driver: crate::exec::Driver,
}

/// Run the full verification loop.
///
/// Threads claim iterations via an atomic counter and run until one of:
/// - The iteration limit is reached (`max_iterations`)
/// - The time deadline expires (`deadline`)
/// - The shutdown flag is set (Ctrl-C)
///
/// In-progress iterations always complete before the thread exits.
/// Reports are always printed, even on early shutdown.
pub fn run_verification(
    config: &VerificationConfig,
    db: &InstructionDb,
    shutdown: Arc<AtomicBool>,
) -> Result<()> {
    std::fs::create_dir_all(&config.results_dir)
        .with_context(|| format!("Failed to create {}", config.results_dir.display()))?;

    // Prior coverage biases selection. The snapshot is taken once per run, so
    // all programs of a run see the same counts. A program is reproducible from
    // its seed only with the same coverage file contents (each run rewrites the
    // file); the saved test.S and minimized.S do not depend on it.
    let prior = match &config.coverage_file {
        Some(p) => CoverageCounts::load(p)
            .with_context(|| format!("Failed to read coverage file {}", p.display()))?,
        None => CoverageCounts::default(),
    };
    let mut config = config.clone();
    config.template_recipe.hit_counts = prior.instructions.clone();

    let stats = Arc::new(Stats::new());
    let coverage = Arc::new(CoverageTracker::new());
    let full_space = EncodingSpace::compute(db);
    let db = Arc::new(db.clone());
    let config = Arc::new(config);
    let next_iteration = Arc::new(AtomicUsize::new(0));
    let minimized = Arc::new(Mutex::new(HashSet::new()));

    std::thread::scope(|scope| {
        let mut handles = Vec::new();

        for _thread_id in 0..config.num_threads {
            let stats = Arc::clone(&stats);
            let coverage = Arc::clone(&coverage);
            let minimized = Arc::clone(&minimized);
            let db = Arc::clone(&db);
            let config = Arc::clone(&config);
            let shutdown = Arc::clone(&shutdown);
            let next_iteration = Arc::clone(&next_iteration);

            let handle = scope.spawn(move || {
                loop {
                    if shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some(deadline) = config.deadline {
                        if Instant::now() >= deadline {
                            break;
                        }
                    }

                    let iter_num = next_iteration.fetch_add(1, Ordering::Relaxed);
                    if let Some(max) = config.max_iterations {
                        if iter_num >= max {
                            break;
                        }
                    }

                    // Run the iteration (always completes even if shutdown fires mid-run)
                    if let Err(e) =
                        run_single_iteration(&config, &db, &stats, &coverage, &minimized, iter_num)
                    {
                        // Assembler failures are counted inside run_single_iteration, and
                        // every outcome is recorded before anything fallible follows it, so
                        // an error here is an iteration that never produced an outcome.
                        eprintln!("Iteration {} failed: {:#}", iter_num, e);
                        stats.record_harness_error();
                    }
                }
            });
            handles.push(handle);
        }

        for handle in handles {
            handle.join().expect("Thread panicked");
        }
    });

    let was_interrupted = shutdown.load(Ordering::Relaxed);

    // Compute synthesizable encoding space from candidate names
    let synth_space = match coverage.candidate_names() {
        Some(names) => EncodingSpace::compute_from_names(&db, &names),
        None => EncodingSpace::compute_from_names(&db, &[]),
    };

    let stats_report = stats.report();
    let coverage_report = coverage.report_with_prior(&full_space, &synth_space, &prior);

    let mut summary = String::new();
    if was_interrupted {
        summary.push_str("(interrupted by Ctrl-C)\n\n");
    }
    summary.push_str(&stats_report);
    summary.push('\n');
    summary.push_str(&coverage_report);
    summary.push('\n');

    println!("{}", summary);

    let summary_path = config.results_dir.join("summary.txt");
    if let Err(e) = std::fs::write(&summary_path, &summary) {
        eprintln!("Warning: failed to write {}: {}", summary_path.display(), e);
    }

    // Fold this run into the persistent history.
    if let Some(path) = &config.coverage_file {
        let mut merged = prior;
        merged.merge(&coverage.counts());
        if let Err(e) = merged.save(path) {
            eprintln!("Warning: failed to write {}: {}", path.display(), e);
        }
    }

    Ok(())
}

/// Trace `elf` on hexagon-sim and record the instructions on executed lines.
/// A failure to trace only loses coverage data, so it is reported, not fatal.
fn record_executed(
    config: &VerificationConfig,
    instructions: &[hex_prog::template::GeneratedInstruction],
    assembly: &str,
    elf: &std::path::Path,
    iter_dir: &std::path::Path,
    coverage: &CoverageTracker,
) {
    let lines = match crate::trace::executed_lines(&config.toolchain, elf, iter_dir, config.timeout)
    {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Warning: executed-coverage trace failed: {:#}", e);
            return;
        }
    };
    let by_text: std::collections::HashMap<&str, &hex_prog::template::GeneratedInstruction> =
        instructions
            .iter()
            .map(|i| (i.asm_text.as_str(), i))
            .collect();
    let src: Vec<&str> = assembly.lines().collect();
    let mut executed = Vec::new();
    for n in lines {
        let Some(line) = src.get((n as usize).wrapping_sub(1)) else {
            continue;
        };
        for text in crate::trace::packet_instruction_texts(line) {
            if let Some(i) = by_text.get(text.as_str()) {
                executed.push(crate::coverage::GeneratedInstruction {
                    name: i.name.clone(),
                    itype: i.itype.clone(),
                    asm_text: i.asm_text.clone(),
                });
            }
        }
    }
    coverage.record_executed(&executed);
}

/// Run a single verification iteration.
fn run_single_iteration(
    config: &VerificationConfig,
    db: &InstructionDb,
    stats: &Stats,
    coverage: &CoverageTracker,
    minimized: &Mutex<HashSet<String>>,
    iteration: usize,
) -> Result<()> {
    let iter_dir = config.results_dir.join(format!("iter_{}", iteration));
    std::fs::create_dir_all(&iter_dir)?;

    let seed = config.base_seed.wrapping_add(iteration as u64);

    // Generate test program from template recipe with per-iteration seed
    let mut recipe = config.template_recipe.clone();
    recipe.seed = seed;
    recipe.num_packets = config.packets_per_test;
    recipe.isa_version = config.toolchain.isa_version.clone();
    recipe.direct_dump = config.driver == crate::exec::Driver::Direct;

    let spec = RunSpec {
        toolchain: config.toolchain.clone(),
        hvx: recipe.hvx,
        checkpoints: recipe.num_iterations,
        extra_words: if recipe.threads > 1 {
            (recipe.threads - 1) * hex_prog::template::THREAD_DUMP_WORDS + 1
        } else {
            0
        },
        timeout: config.timeout,
        driver: config.driver,
    };

    let gen = ProgramGenerator::new(db);
    let validator = |packets: &[String]| validate_packets(&spec, &iter_dir, packets);
    let program = gen
        .generate_validated(&recipe, Some(&validator))
        .context("Failed to generate test program")?;

    // Record coverage data
    let gi: Vec<crate::coverage::GeneratedInstruction> = program
        .instructions
        .iter()
        .map(|i| crate::coverage::GeneratedInstruction {
            name: i.name.clone(),
            itype: i.itype.clone(),
            asm_text: i.asm_text.clone(),
        })
        .collect();
    coverage.record(&gi);
    coverage.set_candidate_names(program.candidate_names);
    let n_instructions = program.instructions.len();

    let asm_content = &program.assembly;
    let asm_path = iter_dir.join("test.S");
    let elf_path = iter_dir.join("test.elf");
    std::fs::write(&asm_path, asm_content)?;

    if !build(&spec, &asm_path, &elf_path)? {
        eprintln!(
            "Build failed in iteration {} (see {})",
            iteration,
            asm_path.with_extension("build.log").display()
        );
        stats.record_build_failure();
        return Ok(());
    }

    if config.executed_coverage {
        record_executed(
            config,
            &program.instructions,
            asm_content,
            &elf_path,
            &iter_dir,
            coverage,
        );
    }

    let (pair, outcome) = evaluate(&spec, &iter_dir, &elf_path)?;
    std::fs::write(iter_dir.join("ref_output.txt"), &pair.ref_run.lldb_output)?;
    std::fs::write(iter_dir.join("test_output.txt"), &pair.test_run.lldb_output)?;
    std::fs::write(
        iter_dir.join("outcome.txt"),
        format!("{:?}\n\n{}\n", outcome, outcome.report()),
    )?;

    let packets = recipe.num_packets;
    let keep = match &outcome {
        Outcome::Pass { faulted } => {
            stats.record_success(packets, n_instructions, *faulted);
            false
        }
        Outcome::Mismatch { signature, .. } => {
            eprintln!(
                "MISMATCH in iteration {} ({}):\n{}",
                iteration,
                signature.iter().cloned().collect::<Vec<_>>().join(","),
                outcome.report()
            );
            std::fs::write(iter_dir.join("diff_0.txt"), outcome.report())?;
            if signature.iter().any(|s| s.starts_with("hang:")) {
                stats.record_hang(packets, n_instructions);
            } else {
                stats.record_mismatch(packets, n_instructions);
            }
            true
        }
        Outcome::QemuCrash { .. } => {
            eprintln!(
                "QEMU CRASH in iteration {}:\n{}",
                iteration,
                outcome.report()
            );
            std::fs::write(iter_dir.join("diff_0.txt"), outcome.report())?;
            stats.record_qemu_crash();
            true
        }
        Outcome::BothHang => {
            eprintln!(
                "Iteration {}: both sides timed out (non-terminating program)",
                iteration
            );
            stats.record_both_hang();
            true
        }
        Outcome::HarnessError(e) => {
            eprintln!("Iteration {}: harness error: {}", iteration, e);
            stats.record_harness_error();
            true
        }
    };

    // Minimize once per failing iteration, and only the first time a given
    // kind of failure shows up in this run (a bug that hits a quarter of the
    // programs would otherwise spend most of the run in the minimizer).
    let first_of_kind =
        outcome.is_failure() && minimized.lock().unwrap().insert(outcome.class_key());
    if outcome.is_failure() && !first_of_kind {
        eprintln!(
            "  Iteration {}: same failure as one already minimized; not minimizing",
            iteration
        );
    }
    if first_of_kind {
        match minimize_failure(
            &spec,
            &iter_dir,
            asm_content,
            &outcome,
            config.minimize_jobs,
        ) {
            Ok(min) => {
                eprintln!(
                    "  Minimized iteration {}: {} -> {} packets ({} tests)",
                    iteration, min.original_packets, min.minimized_packets, min.tests
                );
                // The outcome is already counted, so a failed write must not fail the iteration.
                if let Err(e) = std::fs::write(iter_dir.join("minimized.S"), &min.minimized_asm) {
                    eprintln!("  Could not write minimized.S: {}", e);
                }
            }
            Err(e) => eprintln!("  Minimization failed: {}", e),
        }
    }

    // Clean up passing iterations to save disk space
    if !keep && !config.keep_passing {
        let _ = std::fs::remove_dir_all(&iter_dir);
    }

    Ok(())
}

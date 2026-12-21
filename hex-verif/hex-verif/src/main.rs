//! Hexagon ISA emulator verification tool.
//!
//! `hex-verif` is a differential testing tool that compares the execution of
//! randomly generated Hexagon programs on two backends: a reference emulator
//! (hexagon-sim) and a test emulator (QEMU). It catches emulator bugs by
//! detecting register state mismatches after executing identical programs on
//! both backends.
//!
//! # How it works
//!
//! For each test iteration, hex-verif:
//!
//! 1. **Generates** a random Hexagon assembly program using [`hex_prog`].
//!    The program contains synthesized VLIW packets with randomized register
//!    and immediate operands.
//!
//! 2. **Compiles** the assembly with `hexagon-clang` into an ELF binary.
//!
//! 3. **Runs** the ELF on the reference (hexagon-sim, or a reference QEMU)
//!    and on the QEMU under test, concurrently, to completion. At the
//!    `checkpoint` label, which the program reaches once per body
//!    iteration, the program prints all compared registers and the
//!    `mem_crc` words itself as a line of hex text (the program checksums
//!    its data regions into `mem_crc` before each checkpoint, so stores are
//!    verified, not only loads). `--driver lldb` has hexagon-lldb read the
//!    same state at each checkpoint instead; it is about three times slower
//!    and is the cross-check for the guest-side dump.
//!
//! 4. **Compares** every checkpoint. ISA-relevant registers (r0-r28, r31,
//!    predicates, HVX vectors, loop/modifier/control regs, USR), SP/FP
//!    relative to the first checkpoint, and the memory checksums are
//!    compared. Performance counters, timers and revision registers are
//!    excluded. A register missing from one side, a different number of
//!    dumps, a different exception (the guest crash handler's `I think the
//!    exception was:` line) or exit status, a one-sided timeout, and a QEMU
//!    killed by a signal are all failures, each with its own category.
//!
//! 5. **On failure**, minimizes the program (iterations, ddmin over
//!    packets, instructions inside packets, initial register values) while
//!    requiring the *same* failure.
//!
//! # Usage
//!
//! ```sh
//! # Basic run: 10 iterations, 10 packets each, seed 42
//! hex-verif --instset instructions.json
//!
//! # Run for 40 minutes
//! hex-verif --instset instructions.json --runtime 40m -p 50 -t 4
//!
//! # Run for 1.5 hours with a recipe
//! hex-verif --instset instructions.json --runtime 1h30m --recipe my_recipe.toml
//!
//! # Fixed iteration count (original behavior)
//! hex-verif --instset instructions.json -n 100 -p 50 --seed 0 -t 4
//!
//! # Custom toolchain and results directory
//! hex-verif --instset instructions.json \
//!     --toolchain /path/to/hexagon/tools \
//!     --qemu /path/to/qemu-system-hexagon \
//!     --results-dir /tmp/hex_verif_results
//! ```
//!
//! # Options
//!
//! | Flag | Default | Description |
//! |------|---------|-------------|
//! | `--instset` | (required) | Path to instruction database JSON |
//! | `-n`, `--iterations` | 10 | Number of test iterations (with --runtime: stop at whichever limit comes first) |
//! | `-p`, `--packets` | 10 | VLIW packets per test program |
//! | `--runtime` | (none) | Maximum runtime duration (e.g., `1h30m`, `40m`, `2h`) |
//! | `--seed` | random per run | Base seed (printed at start; pass it to reproduce) |
//! | `-t`, `--threads` | 1 | Worker threads for parallel testing |
//! | `--toolchain` | SDK 6.4.0.2 `HEXAGON_Tools/19.0.04` | Hexagon toolchain root |
//! | `--timeout` | 60 (30 with `--system-mode`) | Per-side timeout (seconds) |
//! | `--minimize-jobs` | 4 | Minimizer candidates tested concurrently |
//! | `--coverage-file` | (none) | Accumulate/read generation counts across runs |
//! | `--no-executed-coverage` | off | Skip the hexagon-sim PC trace that counts executed instructions |
//! | `--system-mode` | off | Test interrupts and timers with generated C programs (see `sysmode.rs`); also `--mt`, `--known-bugs`, `--wide-imask`, `--readback` |
//! | `--ref-qemu` | (none) | Use this QEMU as the reference instead of hexagon-sim |
//! | `--machine` | (none) | `-machine` for the QEMU binaries |
//! | `--qemu` | `/opt/Hexagon_SDK/.../qemu-system-hexagon` | QEMU binary |
//! | `--isa-version` | `v73` | ISA version for compilation |
//! | `--results-dir` | `results_<timestamp>` | Output directory |
//! | `--recipe` | (none) | TOML recipe file for instruction filtering and generation settings; its `[state]` section starts programs from archived register states |
//! | `--extract-state` | (none) | Archive a register state from a run's output for `[state]` (with `--state-checkpoint`, `--state-mode`, `--state-out`) |
//!
//! # Signal handling
//!
//! Press Ctrl-C to gracefully stop verification. In-progress iterations will
//! complete, and the normal verification summary and coverage report will be
//! printed. Press Ctrl-C a second time to abort immediately.
//!
//! # Output
//!
//! On completion, hex-verif prints a verification summary (pass/fail/mismatch
//! counts, throughput) and an encoding space coverage report showing how much
//! of the instruction encoding space was exercised.
//!
//! Failing iterations are preserved in the results directory with:
//! - `test.S` -- the generated assembly
//! - `ref_output.txt` / `test_output.txt` -- raw LLDB output
//! - `outcome.txt`, `diff_0.txt` -- classification and the differences
//! - `ref_qemu.*`/`test_qemu.*` -- QEMU console, stderr and `-d guest_errors` log
//! - `minimized.S` -- the delta-debugged minimal reproducer
//!
//! Passing iterations are cleaned up to save disk space.
//!
//! # Crate architecture
//!
//! hex-verif is built from five workspace crates:
//!
//! - [`hex_dump`] -- Parses LLVM tablegen into structured instruction definitions
//! - [`hex_instset`] -- Indexed instruction database with filtering and register classes
//! - [`hex_packet`] -- VLIW packet synthesis with constraint validation
//! - [`hex_prog`] -- Complete test program generation (assembly templates)
//! - `hex-verif` (this crate) -- Differential testing orchestration

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;

mod comparison;
mod coverage;
mod direct;
mod exec;
mod harness;
mod lldb_script;
mod reproducer;
mod runner;
mod stats;
mod sysmode;
mod trace;

use hex_prog::recipe_file::RecipeFile;
use runner::{ToolchainPaths, VerificationConfig};

#[derive(Parser)]
#[command(name = "hex-verif", about = "Hexagon ISA emulator verification tool")]
struct Cli {
    /// Path to the instruction set JSON database (not needed with
    /// --system-mode).
    #[arg(long, required_unless_present_any = ["system_mode", "extract_state"])]
    instset: Option<PathBuf>,

    /// Test interrupts and timers instead of instructions: generated C
    /// programs drive swi/IMASK/IAD/SSR.IE and the qtimer/L2VIC, run to
    /// completion on both sides, and their printed output is compared.
    /// Uses -n, --seed, -t, --timeout and --qemu/--ref-qemu; the options
    /// for generated instruction programs (--runtime, -p, --driver,
    /// --recipe, --coverage-file, --minimize-jobs, --no-executed-coverage)
    /// are rejected.
    #[arg(long)]
    system_mode: bool,

    /// Instead of testing, turn the register state in a run's output into a
    /// state archive for recipes (`[state] files`). INPUT is a program's
    /// output with the register dumps of the direct driver, e.g. an
    /// iteration's `ref_output.txt` (see --keep-passing). The archive is
    /// written to standard output, or to --state-out.
    #[arg(long, value_name = "INPUT", conflicts_with = "system_mode")]
    extract_state: Option<PathBuf>,

    /// With --extract-state: which checkpoint's state to archive (0-based;
    /// default: the first, taken after one pass of the packets).
    #[arg(long, requires = "extract_state", default_value = "0")]
    state_checkpoint: usize,

    /// With --extract-state: the privilege mode the archive asks for
    /// (supervisor, guest or user).
    #[arg(long, requires = "extract_state", default_value = "supervisor")]
    state_mode: String,

    /// With --extract-state: the archive's `description` (default: where the
    /// state came from).
    #[arg(long, requires = "extract_state")]
    state_description: Option<String>,

    /// With --extract-state: write the archive here instead of to standard
    /// output.
    #[arg(long, requires = "extract_state")]
    state_out: Option<PathBuf>,

    /// With --system-mode, also write random upper bits into IMASK (the
    /// register is 16 bits wide on hexagon-sim).
    #[arg(long)]
    wide_imask: bool,

    /// With --system-mode, include IPEND and IAD readbacks in the state
    /// snapshots (known to differ between hexagon-sim and QEMU).
    #[arg(long)]
    readback: bool,

    /// With --system-mode, also generate operations that hit known QEMU
    /// differences.
    #[arg(long)]
    known_bugs: bool,

    /// With --system-mode, start a second hardware thread that spins and can
    /// take interrupts; thread 1's IMASK is driven with setimask.
    #[arg(long)]
    mt: bool,

    /// How registers are read at each checkpoint: `direct` (the program prints
    /// them itself and both emulators run to completion; fast) or `lldb`
    /// (hexagon-lldb stops at each checkpoint; slow, independent of the
    /// guest-side printing, so it is the cross-check).
    #[arg(
        long,
        value_enum,
        default_value = "direct",
        conflicts_with = "system_mode"
    )]
    driver: exec::Driver,

    /// With --system-mode, generate TLB operations (page mappings, accesses
    /// through them, `tlbp`, `tlbr`) instead of interrupt operations.
    #[arg(long)]
    tlb: bool,

    /// Number of test iterations to run. With --runtime, the run stops at
    /// whichever limit is reached first; --runtime alone has no iteration limit.
    #[arg(short = 'n', long)]
    iterations: Option<usize>,

    /// Number of packets per test program.
    #[arg(
        short = 'p',
        long,
        default_value = "10",
        conflicts_with = "system_mode"
    )]
    packets: usize,

    /// Maximum runtime duration (e.g., "1h30m", "40m", "2h", "90s").
    /// When set, runs iterations until the time budget expires.
    #[arg(long, value_parser = parse_duration_arg, conflicts_with = "system_mode")]
    runtime: Option<Duration>,

    /// Base random seed. Defaults to a fresh seed per run (printed at
    /// start) so repeated runs explore different programs; pass a value to
    /// reproduce a run exactly.
    #[arg(long)]
    seed: Option<u64>,

    /// Number of worker threads.
    #[arg(short = 't', long, default_value = "1")]
    threads: usize,

    /// Path to Hexagon toolchain root (the directory containing `Tools/bin`).
    #[arg(
        long,
        default_value = "/opt/Hexagon_SDK/6.4.0.2/tools/HEXAGON_Tools/19.0.04"
    )]
    toolchain: PathBuf,

    /// Per-side timeout in seconds. A side that exceeds it is reported as
    /// a hang. Default: 60 (30 with --system-mode, whose programs are short).
    #[arg(long)]
    timeout: Option<u64>,

    /// Minimizer candidates evaluated concurrently (per failing iteration).
    #[arg(long, default_value = "4", conflicts_with = "system_mode")]
    minimize_jobs: usize,

    /// JSON file accumulating per-instruction generation counts across
    /// runs. Read at start to bias selection toward instructions generated
    /// least so far; updated at the end of the run.
    #[arg(long, conflicts_with = "system_mode")]
    coverage_file: Option<PathBuf>,

    /// Do not trace programs on hexagon-sim to count executed instructions
    /// (saves about 0.2 s per iteration).
    #[arg(long, conflicts_with = "system_mode")]
    no_executed_coverage: bool,

    /// Path to QEMU binary.
    #[arg(
        long,
        default_value = "/opt/Hexagon_SDK/6.4.0.2/tools/Tools/QEMUHexagon/bin/qemu-system-hexagon"
    )]
    qemu: PathBuf,

    /// Keep artifacts of passing iterations too.
    #[arg(long)]
    keep_passing: bool,

    /// Use this QEMU binary as the reference instead of hexagon-sim.
    #[arg(long)]
    ref_qemu: Option<PathBuf>,

    /// QEMU machine (-machine) passed to both QEMU binaries. Defaults differ
    /// between QEMU builds, so set this for a fair comparison.
    #[arg(long)]
    machine: Option<String>,

    /// ISA version (e.g., v73).
    #[arg(long, default_value = "v73")]
    isa_version: String,

    /// Results output directory.
    #[arg(long)]
    results_dir: Option<PathBuf>,

    /// Path to a TOML recipe file for instruction filtering and synthesis settings.
    #[arg(long, conflicts_with = "system_mode")]
    recipe: Option<PathBuf>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    // Set up Ctrl-C handler
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_hook = Arc::clone(&shutdown);
    ctrlc::set_handler(move || {
        if shutdown_hook.load(Ordering::Relaxed) {
            // Second Ctrl-C: abort immediately
            eprintln!("\nForced abort.");
            exec::kill_all_children();
            std::process::exit(1);
        }
        eprintln!("\nReceived Ctrl-C, finishing in-progress iterations...");
        shutdown_hook.store(true, Ordering::Relaxed);
    })
    .expect("Failed to set Ctrl-C handler");

    if cli.system_mode {
        let seed = cli.seed.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(42)
                & 0xffff_ffff
        });
        return sysmode::run(
            sysmode::SysConfig {
                toolchain: ToolchainPaths {
                    toolchain_root: cli.toolchain,
                    qemu_path: cli.qemu,
                    ref_qemu_path: cli.ref_qemu,
                    machine: cli.machine,
                    isa_version: cli.isa_version,
                },
                results_dir: absolute_dir(cli.results_dir.unwrap_or_else(|| {
                    PathBuf::from(format!("sys_results_{}", chrono_like_timestamp()))
                }))?,
                iterations: cli.iterations.unwrap_or(10),
                base_seed: seed,
                threads: cli.threads,
                timeout: Duration::from_secs(cli.timeout.unwrap_or(30)),
                wide_imask: cli.wide_imask,
                readback: cli.readback,
                known_bugs: cli.known_bugs,
                mt: cli.mt,
                tlb: cli.tlb,
                keep_passing: cli.keep_passing,
            },
            shutdown,
        );
    }
    if let Some(input) = &cli.extract_state {
        return extract_state(
            input,
            cli.state_checkpoint,
            &cli.state_mode,
            cli.state_description.as_deref(),
            cli.state_out.as_deref(),
        );
    }
    let instset = cli.instset.clone().expect("clap requires --instset");

    // Load instruction database
    let db = hex_instset::database::InstructionDb::load_from_json(&instset).with_context(|| {
        format!(
            "Failed to load instruction database from {}",
            instset.display()
        )
    })?;

    eprintln!(
        "Loaded {} instructions from {}",
        db.len(),
        instset.display()
    );

    // Load recipe file if provided
    let recipe_file = if let Some(ref path) = cli.recipe {
        Some(
            RecipeFile::load(path)
                .with_context(|| format!("Failed to load recipe from {}", path.display()))?,
        )
    } else {
        None
    };

    // Build a template recipe (seed=0 placeholder, will be overridden per iteration)
    let template_recipe = if let Some(rf) = recipe_file {
        rf.into_recipe(0)?
    } else {
        hex_prog::recipe::Recipe::default()
    };

    // CLI overrides for packets and isa_version
    let mut template_recipe = template_recipe;
    template_recipe.num_packets = cli.packets;
    template_recipe.isa_version = cli.isa_version.clone();

    // Determine iteration limit:
    //   --runtime set: no iteration limit (run until time expires)
    //   --iterations set: use that value
    //   neither: default to 10
    let max_iterations = match (cli.iterations, cli.runtime) {
        (Some(n), _) => Some(n),  // explicit -n always respected
        (None, Some(_)) => None,  // runtime-only: no iteration limit
        (None, None) => Some(10), // default: 10 iterations
    };

    // Determine deadline
    let deadline = cli.runtime.map(|d| Instant::now() + d);

    // Seed: explicit, or fresh per run.
    let base_seed = cli.seed.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(42)
            & 0xffff_ffff_ffff
    });

    // Determine results directory
    let results_dir = absolute_dir(cli.results_dir.unwrap_or_else(|| {
        let now = chrono_like_timestamp();
        PathBuf::from(format!("results_{}", now))
    }))?;

    let config = VerificationConfig {
        toolchain: ToolchainPaths {
            toolchain_root: cli.toolchain,
            qemu_path: cli.qemu,
            ref_qemu_path: cli.ref_qemu,
            machine: cli.machine,
            isa_version: cli.isa_version,
        },
        results_dir,
        keep_passing: cli.keep_passing,
        max_iterations,
        deadline,
        packets_per_test: cli.packets,
        base_seed,
        num_threads: cli.threads,
        template_recipe,
        timeout: Duration::from_secs(cli.timeout.unwrap_or(60)),
        minimize_jobs: cli.minimize_jobs,
        coverage_file: cli.coverage_file,
        executed_coverage: !cli.no_executed_coverage,
        driver: cli.driver,
    };

    // Print startup message
    let limit_desc = match (config.max_iterations, cli.runtime) {
        (Some(n), Some(d)) => format!("{} iterations or {}", n, format_duration(d)),
        (Some(n), None) => format!("{} iterations", n),
        (None, Some(d)) => format!("runtime {}", format_duration(d)),
        (None, None) => "unlimited (Ctrl-C to stop)".to_string(),
    };
    eprintln!(
        "Starting verification: {}, {} packets/test, {} thread(s), seed={} (pass --seed {} to reproduce)",
        limit_desc,
        config.packets_per_test,
        config.num_threads,
        config.base_seed,
        config.base_seed
    );

    runner::run_verification(&config, &db, shutdown)?;

    Ok(())
}

/// Parse a duration string like "1h30m", "40m", "2h", "90s", "1h30m45s".
///
/// Supports hours (`h`), minutes (`m`), and seconds (`s`) in any combination.
fn parse_duration_arg(s: &str) -> Result<Duration, String> {
    parse_duration(s).ok_or_else(|| {
        format!(
            "invalid duration '{}': expected format like '1h30m', '40m', '2h', '90s'",
            s
        )
    })
}

/// Parse a duration string into a `Duration`.
///
/// Returns `None` if the format is invalid.
fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }

    let mut total_secs: u64 = 0;
    let mut current_num = String::new();
    let mut found_any = false;

    for c in s.chars() {
        if c.is_ascii_digit() {
            current_num.push(c);
        } else {
            let n: u64 = current_num.parse().ok()?;
            current_num.clear();
            let secs = match c {
                'h' => n.checked_mul(3600)?,
                'm' => n.checked_mul(60)?,
                's' => n,
                _ => return None,
            };
            total_secs = total_secs.checked_add(secs)?;
            found_any = true;
        }
    }

    // Trailing digits without a suffix are invalid
    if !current_num.is_empty() || !found_any {
        return None;
    }

    Some(Duration::from_secs(total_secs))
}

/// Format a `Duration` for human display (e.g., "1h 30m", "40m", "2h").
pub fn format_duration(d: Duration) -> String {
    let total_secs = d.as_secs();
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;

    let mut parts = Vec::new();
    if h > 0 {
        parts.push(format!("{}h", h));
    }
    if m > 0 {
        parts.push(format!("{}m", m));
    }
    if s > 0 || parts.is_empty() {
        parts.push(format!("{}s", s));
    }
    parts.join(" ")
}

/// `--extract-state`: archive one checkpoint's registers from a run's output.
fn extract_state(
    input: &std::path::Path,
    checkpoint: usize,
    mode: &str,
    description: Option<&str>,
    out: Option<&std::path::Path>,
) -> Result<()> {
    let mode = hex_prog::state::Mode::parse(mode)?;
    let text = std::fs::read_to_string(input)
        .with_context(|| format!("Failed to read {}", input.display()))?;
    let states = direct::parse_direct_output(&text);
    let st = states.get(checkpoint).with_context(|| {
        format!(
            "{} has {} register dump(s); there is no checkpoint {}",
            input.display(),
            states.len(),
            checkpoint
        )
    })?;
    let archive = hex_prog::state::ArchivedState::to_toml(
        &st.registers,
        mode,
        &description.map(str::to_string).unwrap_or_else(|| {
            format!(
                "checkpoint {} of {}",
                checkpoint,
                input.file_name().unwrap_or_default().to_string_lossy()
            )
        }),
    );
    match out {
        Some(p) => std::fs::write(p, archive)
            .with_context(|| format!("Failed to write {}", p.display()))?,
        None => print!("{}", archive),
    }
    Ok(())
}

/// Make a results directory absolute. Child processes run with their working
/// directory set to the iteration directory, so every path handed to them
/// must not depend on the harness's own working directory.
fn absolute_dir(p: PathBuf) -> Result<PathBuf> {
    std::path::absolute(&p).with_context(|| format!("Cannot resolve {}", p.display()))
}

/// Generate a timestamp string without requiring the chrono crate.
fn chrono_like_timestamp() -> String {
    use std::time::SystemTime;
    let duration = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}", duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_duration_minutes() {
        assert_eq!(parse_duration("40m"), Some(Duration::from_secs(40 * 60)));
    }

    #[test]
    fn test_parse_duration_hours() {
        assert_eq!(parse_duration("2h"), Some(Duration::from_secs(2 * 3600)));
    }

    #[test]
    fn test_parse_duration_hours_minutes() {
        assert_eq!(
            parse_duration("1h30m"),
            Some(Duration::from_secs(3600 + 30 * 60))
        );
    }

    #[test]
    fn test_parse_duration_hours_minutes_seconds() {
        assert_eq!(
            parse_duration("1h30m45s"),
            Some(Duration::from_secs(3600 + 30 * 60 + 45))
        );
    }

    #[test]
    fn test_parse_duration_seconds() {
        assert_eq!(parse_duration("90s"), Some(Duration::from_secs(90)));
    }

    #[test]
    fn test_parse_duration_invalid() {
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("abc"), None);
        assert_eq!(parse_duration("40"), None); // no suffix
        assert_eq!(parse_duration("40x"), None); // bad suffix
    }

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(Duration::from_secs(40 * 60)), "40m");
        assert_eq!(format_duration(Duration::from_secs(2 * 3600)), "2h");
        assert_eq!(
            format_duration(Duration::from_secs(3600 + 30 * 60)),
            "1h 30m"
        );
        assert_eq!(
            format_duration(Duration::from_secs(3600 + 30 * 60 + 45)),
            "1h 30m 45s"
        );
        assert_eq!(format_duration(Duration::from_secs(0)), "0s");
        assert_eq!(format_duration(Duration::from_secs(90)), "1m 30s");
    }
}

#[cfg(test)]
mod duration_overflow_tests {
    use super::parse_duration;
    use std::time::Duration;

    #[test]
    fn huge_values_are_rejected_not_wrapped() {
        assert_eq!(parse_duration("99999999999999999999h"), None);
        assert_eq!(parse_duration("9999999999999999999h"), None);
        assert_eq!(parse_duration("18446744073709551615s1s"), None);
        assert_eq!(parse_duration("1h30m"), Some(Duration::from_secs(5400)));
    }
}

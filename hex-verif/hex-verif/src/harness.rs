//! Build, run and classify one program on the reference and the test side.
//!
//! The iteration runner and the minimizer share this code, so the
//! minimizer reproduces exactly the failure kinds the runner reports.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::comparison::{add_derived, compare_states, format_diff};
use crate::exec::{run_side, Side, SideRun};
use crate::lldb_script::{parse_observation, Observation};

/// Paths to toolchain binaries.
#[derive(Debug, Clone)]
pub struct ToolchainPaths {
    pub toolchain_root: PathBuf,
    pub qemu_path: PathBuf,
    /// When set, this QEMU is the reference instead of hexagon-sim.
    pub ref_qemu_path: Option<PathBuf>,
    /// `-machine` passed to QEMU (both reference and test) when set.
    pub machine: Option<String>,
    pub isa_version: String,
}

impl ToolchainPaths {
    pub fn hexagon_clang(&self) -> PathBuf {
        self.toolchain_root.join("Tools/bin/hexagon-clang")
    }

    /// A tool from the toolchain's `Tools/bin`.
    pub fn tool(&self, name: &str) -> PathBuf {
        self.toolchain_root.join("Tools/bin").join(name)
    }

    pub fn hexagon_lldb(&self) -> PathBuf {
        self.toolchain_root.join("Tools/bin/hexagon-lldb")
    }

    fn ref_side(&self) -> Side {
        match &self.ref_qemu_path {
            Some(p) => Side::Qemu {
                path: p.clone(),
                machine: self.machine.clone(),
            },
            None => Side::Sim,
        }
    }

    fn test_side(&self) -> Side {
        Side::Qemu {
            path: self.qemu_path.clone(),
            machine: self.machine.clone(),
        }
    }
}

/// How a program is built and run.
#[derive(Debug, Clone)]
pub struct RunSpec {
    pub toolchain: ToolchainPaths,
    /// Program uses HVX (`-mhvx`).
    pub hvx: bool,
    /// Program uses HLX (`-mhlx`).
    pub hlx: bool,
    /// Program uses HMX (`-mhmx`).
    pub hmx: bool,
    /// Program uses the HVX floating point forms (`-mhvx-ieee-fp -mhvx-qfloat`).
    pub hvx_fp: bool,
    /// Checkpoints the program passes (= body iterations).
    pub checkpoints: usize,
    /// Words after `mem_crc` to read at each checkpoint (thread dumps).
    pub extra_words: usize,
    pub timeout: Duration,
    pub driver: crate::exec::Driver,
}

/// Compile `asm` to `elf`. Returns Ok(false) when the assembler rejects it
/// (stderr is saved next to the source as `<asm>.build.log`).
pub fn build(spec: &RunSpec, asm: &Path, elf: &Path) -> Result<bool> {
    let clang = spec.toolchain.hexagon_clang();
    let mut cmd = Command::new(&clang);
    cmd.args([
        "-O2",
        "-g",
        "-G0",
        &format!("-m{}", spec.toolchain.isa_version),
    ]);
    if spec.hvx {
        cmd.arg("-mhvx");
        if spec.hvx_fp {
            cmd.args(["-mhvx-ieee-fp", "-mhvx-qfloat"]);
        }
    }
    if spec.hlx {
        cmd.arg("-mhlx");
    }
    if spec.hmx {
        cmd.arg("-mhmx");
    }
    let output = cmd
        .arg(asm)
        .arg("-o")
        .arg(elf)
        .output()
        .with_context(|| format!("Failed to run {}", clang.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let _ = std::fs::write(asm.with_extension("build.log"), stderr.as_bytes());
        return Ok(false);
    }
    Ok(true)
}

/// Ask the assembler which of `packets` (one assembly line each) it accepts.
///
/// All packets are assembled in a single run with `-ferror-limit=0`, and
/// rejected lines are read from the diagnostics. If the assembler cannot be
/// run, or fails without naming a packet, every packet is reported as
/// accepted and the real build reports the problem.
pub fn validate_packets(spec: &RunSpec, work_dir: &Path, packets: &[String]) -> Vec<bool> {
    let all_ok = vec![true; packets.len()];
    let src = work_dir.join("validate.s");
    let mut text = String::from(".text\n");
    for p in packets {
        text.push_str(p.trim_end());
        text.push('\n');
    }
    if std::fs::write(&src, text).is_err() {
        return all_ok;
    }
    let mut cmd = Command::new(spec.toolchain.hexagon_clang());
    cmd.args([
        "-c",
        &format!("-m{}", spec.toolchain.isa_version),
        "-ferror-limit=0",
    ]);
    if spec.hvx {
        cmd.arg("-mhvx");
        if spec.hvx_fp {
            cmd.args(["-mhvx-ieee-fp", "-mhvx-qfloat"]);
        }
    }
    if spec.hlx {
        cmd.arg("-mhlx");
    }
    if spec.hmx {
        cmd.arg("-mhmx");
    }
    let Ok(out) = cmd
        .arg(&src)
        .arg("-o")
        .arg(work_dir.join("validate.o"))
        .output()
    else {
        return all_ok;
    };
    let mut ok = all_ok;
    let prefix = format!("{}:", src.display());
    for line in String::from_utf8_lossy(&out.stderr).lines() {
        if let Some(rest) = line.strip_prefix(&prefix) {
            if !rest.contains("error") {
                continue;
            }
            // `<line>:<col>: error: ...`; line 1 is `.text`.
            if let Some(n) = rest.split(':').next().and_then(|n| n.parse::<usize>().ok()) {
                if n >= 2 && n - 2 < ok.len() {
                    ok[n - 2] = false;
                }
            }
        }
    }
    ok
}

/// The two sides' raw runs and parsed observations.
pub struct PairResult {
    /// Checkpoint dumps a fault-free run must produce.
    pub expected_checkpoints: usize,
    pub ref_run: SideRun,
    pub test_run: SideRun,
    pub ref_obs: Observation,
    pub test_obs: Observation,
}

/// What a comparison concluded.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Same observations. `faulted`: both raised the same exception.
    Pass { faulted: bool },
    /// The sides differ. `signature` names what differs (register names,
    /// `fault`, `exit_status`, `dump_count`, `hang:ref`, `hang:test`).
    Mismatch {
        signature: BTreeSet<String>,
        report: String,
    },
    /// QEMU died from a signal on one side.
    QemuCrash {
        signature: BTreeSet<String>,
        report: String,
    },
    /// Both sides ran past the timeout: not a divergence, but the program
    /// does not terminate (a generator problem).
    BothHang,
    /// No usable output from a side even after retries.
    HarnessError(String),
}

impl Outcome {
    /// An outcome that should be reported and minimized.
    pub fn is_failure(&self) -> bool {
        matches!(self, Outcome::Mismatch { .. } | Outcome::QemuCrash { .. })
    }

    /// Does `self` show the same failure as `original`? Used by the
    /// minimizer so a reduction cannot drift to an unrelated bug: the
    /// failure kind must match and the differing-register sets must
    /// intersect (for hangs and crashes the signature must be equal).
    pub fn same_failure_as(&self, original: &Outcome) -> bool {
        match (self, original) {
            (Outcome::Mismatch { signature: a, .. }, Outcome::Mismatch { signature: b, .. }) => {
                let only_flags = |s: &BTreeSet<String>| s.iter().all(|x| x.contains(':'));
                if only_flags(a) || only_flags(b) {
                    a == b
                } else {
                    a.intersection(b).next().is_some()
                }
            }
            (Outcome::QemuCrash { signature: a, .. }, Outcome::QemuCrash { signature: b, .. }) => {
                a == b
            }
            _ => false,
        }
    }

    /// Identifies the kind of failure, so repeats of a bug already minimized
    /// in this run can skip the (slow) minimizer.
    pub fn class_key(&self) -> String {
        match self {
            Outcome::Mismatch { signature, .. } => format!("mismatch:{:?}", signature),
            Outcome::QemuCrash { signature, .. } => format!("crash:{:?}", signature),
            other => format!("{:?}", std::mem::discriminant(other)),
        }
    }

    /// Human-readable detail.
    pub fn report(&self) -> String {
        match self {
            Outcome::Pass { faulted: false } => "States match.".to_string(),
            Outcome::Pass { faulted: true } => "States match (both faulted identically).".into(),
            Outcome::Mismatch { report, .. } | Outcome::QemuCrash { report, .. } => report.clone(),
            Outcome::BothHang => "Both sides timed out.".to_string(),
            Outcome::HarnessError(e) => format!("Harness error: {}", e),
        }
    }
}

/// A side that produced neither dumps nor a fault, and did not time out:
/// almost certainly a startup race, worth retrying.
fn looks_like_startup_failure(run: &SideRun, obs: &Observation) -> bool {
    obs.states.is_empty() && obs.fault.is_none() && !run.timed_out && run.crash.is_none()
}

/// What one run showed, whichever way its registers were read.
fn observe(driver: crate::exec::Driver, run: &SideRun) -> Observation {
    let mut obs = parse_observation(&run.lldb_output, &run.guest_stdout);
    if driver == crate::exec::Driver::Direct {
        obs.states = crate::direct::parse_direct_output(&run.lldb_output);
        // The emulators disagree on the exit code of a crashed program
        // (hexagon-sim returns 0, QEMU 255) without it meaning anything: a
        // crash is compared through the crash handler's text.
    }
    obs
}

/// Run both sides (concurrently) and retry up to 3 times if one side shows
/// signs of a startup race.
pub fn run_pair(spec: &RunSpec, work_dir: &Path, elf: &Path) -> Result<PairResult> {
    let lldb = spec.toolchain.hexagon_lldb();
    let (ref_side, test_side) = (spec.toolchain.ref_side(), spec.toolchain.test_side());
    let mut last: Option<PairResult> = None;
    for attempt in 0..3 {
        let (r, t) = std::thread::scope(|scope| {
            let rh = scope.spawn(|| {
                run_side(
                    &ref_side,
                    spec.driver,
                    &spec.toolchain.isa_version,
                    &lldb,
                    elf,
                    work_dir,
                    "ref",
                    spec.checkpoints,
                    spec.extra_words,
                    spec.timeout,
                )
            });
            let th = scope.spawn(|| {
                run_side(
                    &test_side,
                    spec.driver,
                    &spec.toolchain.isa_version,
                    &lldb,
                    elf,
                    work_dir,
                    "test",
                    spec.checkpoints,
                    spec.extra_words,
                    spec.timeout,
                )
            });
            (rh.join().unwrap(), th.join().unwrap())
        });
        // A QEMU that fails to come up is the same kind of startup problem.
        let (ref_run, test_run) = match (r, t) {
            (Ok(r), Ok(t)) => (r, t),
            (Err(e), _) | (_, Err(e)) => {
                if attempt == 2 {
                    return Err(e);
                }
                continue;
            }
        };
        let ref_obs = observe(spec.driver, &ref_run);
        let test_obs = observe(spec.driver, &test_run);
        let retry = looks_like_startup_failure(&ref_run, &ref_obs)
            || looks_like_startup_failure(&test_run, &test_obs);
        last = Some(PairResult {
            expected_checkpoints: spec.checkpoints,
            ref_run,
            test_run,
            ref_obs,
            test_obs,
        });
        if !retry {
            break;
        }
    }
    last.context("no run completed")
}

/// Compare the two sides' observations.
pub fn classify(pair: &PairResult) -> Outcome {
    let (r, t) = (&pair.ref_run, &pair.test_run);

    if r.crash.is_some() || t.crash.is_some() {
        let mut sig = BTreeSet::new();
        let mut report = String::new();
        for (name, run) in [("ref", r), ("test", t)] {
            if let Some(c) = &run.crash {
                sig.insert(format!("crash:{}", name));
                report.push_str(&format!("{} side: {}\n", name, c));
            }
        }
        return Outcome::QemuCrash {
            signature: sig,
            report,
        };
    }

    match (r.timed_out, t.timed_out) {
        (true, true) => return Outcome::BothHang,
        (true, false) | (false, true) => {
            let side = if r.timed_out { "ref" } else { "test" };
            return Outcome::Mismatch {
                signature: [format!("hang:{}", side)].into(),
                report: format!(
                    "{} side did not finish within the timeout; the other side did.",
                    side
                ),
            };
        }
        _ => {}
    }

    if looks_like_startup_failure(r, &pair.ref_obs) || looks_like_startup_failure(t, &pair.test_obs)
    {
        return Outcome::HarnessError(format!(
            "ref produced {} dumps, test produced {} (and no fault)",
            pair.ref_obs.states.len(),
            pair.test_obs.states.len()
        ));
    }

    let (ro, to) = (&pair.ref_obs, &pair.test_obs);

    // Without a fault every checkpoint must have been dumped on both sides.
    // Fewer means the script died or the program stopped early: that is a
    // harness problem, and must not pass just because both sides agree.
    if ro.fault.is_none() && to.fault.is_none() {
        let expected = pair.expected_checkpoints;
        if ro.states.len() < expected && to.states.len() < expected {
            return Outcome::HarnessError(format!(
                "expected {} checkpoint dumps, got ref={} test={} (no fault reported)",
                expected,
                ro.states.len(),
                to.states.len()
            ));
        }
    }

    let mut sig = BTreeSet::new();
    let mut lines = Vec::new();

    if ro.fault != to.fault {
        sig.insert("fault".to_string());
        lines.push(format!("fault: ref={:?} test={:?}", ro.fault, to.fault));
    }
    if ro.exit_status != to.exit_status {
        sig.insert("exit_status".to_string());
        lines.push(format!(
            "exit status: ref={:?} test={:?}",
            ro.exit_status, to.exit_status
        ));
    }
    if ro.states.len() != to.states.len() {
        sig.insert("dump_count".to_string());
        lines.push(format!(
            "dump count: ref={} test={}",
            ro.states.len(),
            to.states.len()
        ));
    }

    let (mut rs, mut ts) = (ro.states.clone(), to.states.clone());
    add_derived(&mut rs);
    add_derived(&mut ts);
    for i in 0..rs.len().min(ts.len()) {
        let result = compare_states(&rs[i], &ts[i]);
        if !result.matches {
            for d in &result.diffs {
                sig.insert(d.register.clone());
            }
            lines.push(format!("checkpoint {}: {}", i, format_diff(&result)));
        }
    }

    if sig.is_empty() {
        Outcome::Pass {
            faulted: ro.fault.is_some(),
        }
    } else {
        Outcome::Mismatch {
            signature: sig,
            report: lines.join("\n"),
        }
    }
}

/// Run one built program and classify it.
pub fn evaluate(spec: &RunSpec, work_dir: &Path, elf: &Path) -> Result<(PairResult, Outcome)> {
    let pair = run_pair(spec, work_dir, elf)?;
    let outcome = classify(&pair);
    Ok((pair, outcome))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lldb_script::RegisterState;

    fn state(pairs: &[(&str, &str)]) -> RegisterState {
        RegisterState {
            registers: pairs
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
        }
    }

    fn pair(rs: Vec<RegisterState>, ts: Vec<RegisterState>) -> PairResult {
        PairResult {
            expected_checkpoints: rs.len().max(ts.len()),
            ref_run: SideRun::default(),
            test_run: SideRun::default(),
            ref_obs: Observation {
                states: rs,
                ..Default::default()
            },
            test_obs: Observation {
                states: ts,
                ..Default::default()
            },
        }
    }

    #[test]
    fn identical_states_pass() {
        let s = state(&[("r0", "0x1"), ("crc0", "0xabc")]);
        assert_eq!(
            classify(&pair(vec![s.clone()], vec![s])),
            Outcome::Pass { faulted: false }
        );
    }

    #[test]
    fn memory_checksum_difference_is_a_mismatch() {
        let a = state(&[("r0", "0x1"), ("crc0", "0xabc")]);
        let b = state(&[("r0", "0x1"), ("crc0", "0xabd")]);
        match classify(&pair(vec![a], vec![b])) {
            Outcome::Mismatch { signature, .. } => assert!(signature.contains("crc0")),
            o => panic!("{:?}", o),
        }
    }

    #[test]
    fn dump_count_difference_is_a_mismatch() {
        let a = state(&[("r0", "0x1")]);
        match classify(&pair(vec![a.clone(), a.clone()], vec![a])) {
            Outcome::Mismatch { signature, .. } => assert!(signature.contains("dump_count")),
            o => panic!("{:?}", o),
        }
    }

    #[test]
    fn empty_output_is_a_harness_error_not_a_pass() {
        assert!(matches!(
            classify(&pair(vec![], vec![])),
            Outcome::HarnessError(_)
        ));
    }

    #[test]
    fn truncated_dumps_on_both_sides_are_a_harness_error() {
        let a = state(&[("r0", "0x1")]);
        let mut p = pair(vec![a.clone()], vec![a]);
        p.expected_checkpoints = 3;
        assert!(matches!(classify(&p), Outcome::HarnessError(_)));
    }

    #[test]
    fn one_sided_timeout_is_a_hang_mismatch() {
        let a = state(&[("r0", "0x1")]);
        let mut p = pair(vec![a.clone()], vec![a]);
        p.test_run.timed_out = true;
        match classify(&p) {
            Outcome::Mismatch { signature, .. } => assert!(signature.contains("hang:test")),
            o => panic!("{:?}", o),
        }
        p.ref_run.timed_out = true;
        assert_eq!(classify(&p), Outcome::BothHang);
    }

    #[test]
    fn qemu_crash_is_classified() {
        let a = state(&[("r0", "0x1")]);
        let mut p = pair(vec![a.clone()], vec![a]);
        p.test_run.crash = Some("QEMU killed by SIGSEGV (11)".into());
        assert!(matches!(classify(&p), Outcome::QemuCrash { .. }));
    }

    #[test]
    fn identical_faults_pass_and_differing_faults_do_not() {
        let mut p = pair(vec![], vec![]);
        p.ref_obs.fault = Some("0x20, Misaligned Load @ 0x1".into());
        p.test_obs.fault = Some("0x20, Misaligned Load @ 0x1".into());
        assert_eq!(classify(&p), Outcome::Pass { faulted: true });
        p.test_obs.fault = Some("0x21, Misaligned Store @ 0x1".into());
        assert!(classify(&p).is_failure());
    }

    #[test]
    fn same_failure_requires_overlapping_registers() {
        let m = |regs: &[&str]| Outcome::Mismatch {
            signature: regs.iter().map(|s| s.to_string()).collect(),
            report: String::new(),
        };
        assert!(m(&["r1"]).same_failure_as(&m(&["r1", "r2"])));
        assert!(!m(&["r5"]).same_failure_as(&m(&["r1", "r2"])));
        assert!(m(&["hang:test"]).same_failure_as(&m(&["hang:test"])));
        assert!(!m(&["hang:ref"]).same_failure_as(&m(&["hang:test"])));
        assert!(!Outcome::BothHang.same_failure_as(&m(&["r1"])));
    }
}

//! Running one side of a comparison: hexagon-sim or QEMU, driven by lldb.
//!
//! Every child runs in its own process group so that a timeout or Ctrl-C
//! can kill lldb together with whatever it spawned (hexagon-sim is a
//! child of hexagon-lldb). Output is drained by reader threads while the
//! child runs, so a chatty child can never block on a full pipe.

use std::collections::HashSet;
use std::io::Read;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::lldb_script::{generate_qemu_script, generate_sim_script};

/// Process groups of children that are currently running.
static LIVE_GROUPS: Mutex<Option<HashSet<i32>>> = Mutex::new(None);
static SOCKET_COUNTER: AtomicU64 = AtomicU64::new(0);

fn register_group(pid: i32) {
    LIVE_GROUPS
        .lock()
        .unwrap()
        .get_or_insert_with(HashSet::new)
        .insert(pid);
}

fn unregister_group(pid: i32) {
    if let Some(set) = LIVE_GROUPS.lock().unwrap().as_mut() {
        set.remove(&pid);
    }
}

/// Kill the process group of `pid` (the child must have been spawned with
/// `process_group(0)`).
fn kill_group(pid: i32) {
    // SAFETY: plain signal delivery to a process group we created.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

/// Kill every child that is still running. Called on forced shutdown so no
/// QEMU or hexagon-sim processes are left behind.
pub fn kill_all_children() {
    let groups: Vec<i32> = LIVE_GROUPS
        .lock()
        .unwrap()
        .as_ref()
        .map(|s| s.iter().copied().collect())
        .unwrap_or_default();
    for g in groups {
        kill_group(g);
    }
}

/// Which emulator a run uses.
#[derive(Debug, Clone)]
pub enum Side {
    /// hexagon-sim, launched by hexagon-lldb.
    Sim,
    /// qemu-system-hexagon with a gdb stub, attached to by hexagon-lldb.
    Qemu {
        path: PathBuf,
        machine: Option<String>,
    },
}

/// How a program's registers get from the emulator to the harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum Driver {
    /// The program prints its own registers at every checkpoint and both
    /// emulators run to completion. Fast: no debugger.
    #[default]
    Direct,
    /// hexagon-lldb stops at every checkpoint and reads the registers. Slow,
    /// and independent of the guest code that does the printing, so it is
    /// the cross-check for [`Driver::Direct`].
    Lldb,
}

/// What one run produced.
#[derive(Debug, Clone, Default)]
pub struct SideRun {
    /// stdout and stderr of hexagon-lldb.
    pub lldb_output: String,
    /// QEMU's stdout (the guest console); empty for hexagon-sim, whose
    /// console output is part of `lldb_output`.
    pub guest_stdout: String,
    /// The run exceeded the timeout and was killed.
    pub timed_out: bool,
    /// QEMU was killed by a signal on its own (description).
    pub crash: Option<String>,
}

fn spawn_reader<R: Read + Send + 'static>(r: Option<R>) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = r {
            let _ = r.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// Run `cmd` to completion or until `timeout`. Returns stdout+stderr and
/// whether it timed out. The whole process group is killed on timeout.
pub fn run_with_timeout(cmd: Command, timeout: Duration) -> Result<(String, bool)> {
    let (text, timed_out, _) = run_with_status(cmd, timeout)?;
    Ok((text, timed_out))
}

/// [`run_with_timeout`], also returning how the child ended (`None` when it
/// was killed for running too long).
pub fn run_with_status(
    mut cmd: Command,
    timeout: Duration,
) -> Result<(String, bool, Option<std::process::ExitStatus>)> {
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to run {:?}", cmd.get_program()))?;
    let pid = child.id() as i32;
    register_group(pid);

    let out = spawn_reader(child.stdout.take());
    let err = spawn_reader(child.stderr.take());

    let start = Instant::now();
    let mut timed_out = false;
    let mut status = None;
    loop {
        match child.try_wait()? {
            Some(st) => {
                status = Some(st);
                break;
            }
            None => {
                if start.elapsed() > timeout {
                    timed_out = true;
                    kill_group(pid);
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    // Anything the child left behind would keep the pipes open.
    kill_group(pid);
    unregister_group(pid);
    let text = format!(
        "{}\n{}",
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default()
    );
    Ok((text, timed_out, status))
}

/// A unix socket path short enough for `sun_path` (108 bytes).
fn socket_path() -> PathBuf {
    let n = SOCKET_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("hexverif-{}-{}.sock", std::process::id(), n))
}

fn start_qemu(
    qemu: &Path,
    machine: Option<&str>,
    elf: &Path,
    socket: &Path,
    work_dir: &Path,
    tag: &str,
) -> Result<(Child, PathBuf, PathBuf)> {
    let out_path = work_dir.join(format!("{}_qemu.out", tag));
    let log_path = work_dir.join(format!("{}_qemu.log", tag));
    let err_path = work_dir.join(format!("{}_qemu.err", tag));
    let mut cmd = Command::new(qemu);
    if let Some(m) = machine {
        cmd.arg("-machine").arg(m);
    }
    let child = cmd
        .arg("-kernel")
        .arg(elf)
        .arg("-gdb")
        .arg(format!("unix:{},server=on,wait=off", socket.display()))
        .arg("-S")
        .arg("-nographic")
        .arg("-display")
        .arg("none")
        // Unimplemented/invalid guest behaviour is logged, not silent.
        .arg("-d")
        .arg("guest_errors,unimp")
        .arg("-D")
        .arg(&log_path)
        .stdout(Stdio::from(std::fs::File::create(&out_path)?))
        .stderr(Stdio::from(std::fs::File::create(&err_path)?))
        .process_group(0)
        .spawn()
        .with_context(|| format!("failed to start QEMU: {}", qemu.display()))?;
    register_group(child.id() as i32);
    Ok((child, out_path, err_path))
}

/// Wait until QEMU's gdb socket exists. Fails if QEMU exits first.
fn wait_for_socket(child: &mut Child, socket: &Path) -> Result<()> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        if socket.exists() {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            anyhow::bail!("QEMU exited before opening its gdb socket ({})", status);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    anyhow::bail!("QEMU did not open its gdb socket within 15s")
}

pub fn describe_signal(status: std::process::ExitStatus) -> Option<String> {
    status.signal().map(|sig| {
        let name = match sig {
            libc::SIGSEGV => "SIGSEGV",
            libc::SIGABRT => "SIGABRT",
            libc::SIGBUS => "SIGBUS",
            libc::SIGILL => "SIGILL",
            libc::SIGFPE => "SIGFPE",
            _ => "signal",
        };
        format!("QEMU killed by {} ({})", name, sig)
    })
}

/// Run `elf` on one side to completion; the program prints its own registers
/// (see `hex_prog::dump`).
fn run_direct(
    side: &Side,
    isa_version: &str,
    sim: &Path,
    elf: &Path,
    work_dir: &Path,
    tag: &str,
    timeout: Duration,
) -> Result<SideRun> {
    match side {
        Side::Sim => {
            let mut cmd = Command::new(sim);
            cmd.arg(format!("--m{}", isa_version))
                .arg(elf)
                .current_dir(work_dir);
            let (text, timed_out, _) = run_with_status(cmd, timeout)?;
            Ok(SideRun {
                lldb_output: text,
                timed_out,
                ..Default::default()
            })
        }
        Side::Qemu { path, machine } => {
            let log_path = work_dir.join(format!("{}_qemu.log", tag));
            let mut cmd = Command::new(path);
            if let Some(m) = machine {
                cmd.arg("-machine").arg(m);
            }
            cmd.arg("-kernel")
                .arg(elf)
                .args(["-nographic", "-display", "none", "-monitor", "none"])
                .args(["-d", "guest_errors,unimp", "-D"])
                .arg(&log_path)
                .stdin(Stdio::null());
            let (text, timed_out, status) = run_with_status(cmd, timeout)?;
            Ok(SideRun {
                lldb_output: text,
                guest_stdout: std::fs::read_to_string(&log_path).unwrap_or_default(),
                timed_out,
                crash: status.and_then(describe_signal),
            })
        }
    }
}

/// Run `elf` on one side and collect `checkpoints` register/memory dumps.
///
/// `tag` names this side's files in `work_dir` (`ref`, `test`, ...).
#[allow(clippy::too_many_arguments)]
pub fn run_side(
    side: &Side,
    driver: Driver,
    isa_version: &str,
    lldb: &Path,
    elf: &Path,
    work_dir: &Path,
    tag: &str,
    checkpoints: usize,
    extra_words: usize,
    timeout: Duration,
) -> Result<SideRun> {
    if driver == Driver::Direct {
        // hexagon-sim sits next to hexagon-lldb.
        let sim = lldb.with_file_name("hexagon-sim");
        return run_direct(side, isa_version, &sim, elf, work_dir, tag, timeout);
    }
    match side {
        Side::Sim => {
            let script = work_dir.join(format!("{}_debug.lldb", tag));
            std::fs::write(&script, generate_sim_script(checkpoints, extra_words))?;
            let mut cmd = Command::new(lldb);
            cmd.arg("-b").arg("-s").arg(&script).arg(elf);
            let (lldb_output, timed_out) = run_with_timeout(cmd, timeout)?;
            Ok(SideRun {
                lldb_output,
                timed_out,
                ..Default::default()
            })
        }
        Side::Qemu { path, machine } => {
            let socket = socket_path();
            let _ = std::fs::remove_file(&socket);
            let (mut qemu, out_path, _err_path) =
                start_qemu(path, machine.as_deref(), elf, &socket, work_dir, tag)?;
            let qemu_pid = qemu.id() as i32;

            let result = (|| -> Result<(String, bool)> {
                wait_for_socket(&mut qemu, &socket)?;
                let script = work_dir.join(format!("{}_debug.lldb", tag));
                std::fs::write(
                    &script,
                    generate_qemu_script(checkpoints, extra_words, &socket),
                )?;
                let mut cmd = Command::new(lldb);
                cmd.arg("-b").arg("-s").arg(&script).arg(elf);
                run_with_timeout(cmd, timeout)
            })();

            // Did QEMU die on its own? Check before we kill it.
            let crash = match qemu.try_wait() {
                Ok(Some(status)) => describe_signal(status),
                _ => None,
            };
            kill_group(qemu_pid);
            let _ = qemu.wait();
            unregister_group(qemu_pid);
            let _ = std::fs::remove_file(&socket);

            let (lldb_output, timed_out) = result?;
            Ok(SideRun {
                lldb_output,
                // With `-D <file>`, QEMU routes semihosting console output
                // (the guest's crash report) into the log file rather than
                // stdout, so read both.
                guest_stdout: {
                    let mut g = std::fs::read_to_string(&out_path).unwrap_or_default();
                    g.push('\n');
                    g.push_str(
                        &std::fs::read_to_string(work_dir.join(format!("{}_qemu.log", tag)))
                            .unwrap_or_default(),
                    );
                    g
                },
                timed_out,
                crash,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comparison::{add_derived, compare_states};
    use crate::direct::parse_direct_output;
    use crate::lldb_script::parse_lldb_output;

    /// Cross-check of the two drivers: the registers hexagon-lldb reads at
    /// each checkpoint must equal what the program prints itself.
    ///
    /// Needs the toolchain, so it is ignored by default. Point
    /// `HEXV_XCHECK_DIR` at a results directory of `--driver direct` runs
    /// (`iter_*/test.elf`, kept with `--keep-passing`) and, to check QEMU
    /// too, `HEXV_XCHECK_QEMU` at a QEMU binary.
    #[test]
    #[ignore]
    fn direct_dump_equals_lldb_registers() {
        let dir = std::env::var("HEXV_XCHECK_DIR").expect("HEXV_XCHECK_DIR");
        let root = PathBuf::from(std::env::var("HEXV_TOOLCHAIN").unwrap_or_else(|_| {
            "/opt/Hexagon_SDK/6.4.0.2/tools/HEXAGON_Tools/19.0.04/Tools".to_string()
        }));
        let lldb = root.join("bin/hexagon-lldb");
        let mut sides = vec![Side::Sim];
        if let Ok(q) = std::env::var("HEXV_XCHECK_QEMU") {
            sides.push(Side::Qemu {
                path: q.into(),
                machine: Some("V81QA_1".into()),
            });
        }
        let work = std::env::temp_dir().join(format!("hexv-xcheck-{}", std::process::id()));
        std::fs::create_dir_all(&work).unwrap();
        let mut elfs: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| Some(e.ok()?.path().join("test.elf")))
            .filter(|p| p.exists())
            .collect();
        elfs.sort();
        assert!(!elfs.is_empty(), "no iter_*/test.elf under {}", dir);
        let mut compared = 0;
        for elf in &elfs {
            for side in &sides {
                let t = Duration::from_secs(60);
                let d =
                    run_side(side, Driver::Direct, "v73", &lldb, elf, &work, "d", 0, 0, t).unwrap();
                let direct = parse_direct_output(&d.lldb_output);
                if direct.is_empty() {
                    continue; // faulting program: no dumps to compare
                }
                // the thread-dump words after mem_crc are part of both
                let extra = direct[0]
                    .registers
                    .iter()
                    .filter(|(n, _)| n.starts_with("thr"))
                    .count();
                let l = run_side(
                    side,
                    Driver::Lldb,
                    "v73",
                    &lldb,
                    elf,
                    &work,
                    "l",
                    direct.len(),
                    extra,
                    t,
                )
                .unwrap();
                let (mut a, mut b) = (direct, parse_lldb_output(&l.lldb_output));
                assert_eq!(a.len(), b.len(), "{} {:?}", elf.display(), side);
                add_derived(&mut a);
                add_derived(&mut b);
                for (i, (x, y)) in a.iter().zip(&b).enumerate() {
                    // lldb also lists the vector registers of a program that
                    // does not use HVX; the guest only dumps what it uses.
                    let mut y = y.clone();
                    y.registers
                        .retain(|(n, _)| x.registers.iter().any(|(m, _)| m == n));
                    let r = compare_states(x, &y);
                    assert!(
                        r.matches,
                        "{} checkpoint {} on {:?}: {:?}",
                        elf.display(),
                        i,
                        side,
                        r.diffs
                    );
                    compared += 1;
                }
            }
        }
        eprintln!("{} checkpoints identical", compared);
    }
}

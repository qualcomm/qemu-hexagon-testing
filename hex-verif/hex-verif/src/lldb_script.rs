//! LLDB batch scripts and parsing of their output.
//!
//! Generated programs call `checkpoint` once per body iteration, after
//! `steps` has run and the memory checksums in `mem_crc` are up to date.
//! The scripts break there (without skipping a prologue, so the stop is at
//! the label itself), dump the registers and the checksum words, and
//! continue. Exactly `checkpoints` stops are read; the script then quits
//! instead of letting the program run on.

use std::path::Path;

/// Symbol the harness stops at, once per iteration.
pub const CHECKPOINT: &str = "checkpoint";

/// Symbol holding the memory checksums.
pub const CRC_SYMBOL: &str = "mem_crc";

/// Number of 32-bit checksum words read at each stop (before any thread
/// dump words that follow `mem_crc` in memory).
pub const CRC_WORDS: usize = hex_prog::template::CRC_WORDS;

fn dump_commands(lines: &mut Vec<String>, checkpoints: usize, extra_words: usize) {
    for i in 0..checkpoints {
        lines.push("register read --all".to_string());
        lines.push(format!(
            "memory read --force --size 4 --count {} --format x &{}",
            CRC_WORDS + extra_words,
            CRC_SYMBOL
        ));
        if i + 1 < checkpoints {
            lines.push("continue".to_string());
        }
    }
    lines.push("quit".to_string());
}

/// Script for hexagon-sim (direct launch): `hexagon-lldb -b -s <script> <elf>`.
pub fn generate_sim_script(checkpoints: usize, extra_words: usize) -> String {
    let mut lines = vec![
        "settings set auto-confirm true".to_string(),
        format!("breakpoint set -K false --name {}", CHECKPOINT),
        // Launch the process: runs to the first checkpoint.
        "run".to_string(),
    ];
    dump_commands(&mut lines, checkpoints, extra_words);
    lines.join("\n")
}

/// Script for QEMU: connect to the gdb stub on a unix socket. QEMU must
/// already be listening and stopped at the entry point (`-S`).
pub fn generate_qemu_script(checkpoints: usize, extra_words: usize, socket: &Path) -> String {
    let mut lines = vec![
        "settings set auto-confirm true".to_string(),
        format!("process connect unix-connect://{}", socket.display()),
        format!("breakpoint set -K false --name {}", CHECKPOINT),
        "continue".to_string(),
    ];
    dump_commands(&mut lines, checkpoints, extra_words);
    lines.join("\n")
}

/// A snapshot of register state at one checkpoint.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RegisterState {
    pub registers: Vec<(String, String)>,
}

/// Everything observed about one run.
#[derive(Debug, Clone, Default)]
pub struct Observation {
    /// One state per checkpoint stop that was dumped.
    pub states: Vec<RegisterState>,
    /// Exception text printed by the guest runtime's crash handler, e.g.
    /// `0x20, Misaligned Load @ 0xc001`.
    pub fault: Option<String>,
    /// Exit status when the process ended on its own.
    pub exit_status: Option<i32>,
}

/// Parse an [`Observation`] from the lldb transcript and the guest's own
/// console output (QEMU prints guest stdout on its own stdout; hexagon-sim
/// output already appears in the lldb transcript).
pub fn parse_observation(lldb_output: &str, guest_stdout: &str) -> Observation {
    let mut obs = Observation {
        states: parse_lldb_output(lldb_output),
        ..Default::default()
    };
    for text in [lldb_output, guest_stdout] {
        for line in text.lines() {
            if let Some(rest) = line.split("I think the exception was:").nth(1) {
                // QEMU's runtime report appends "@ 0x0" when there is no bad
                // address; hexagon-sim's does not.
                let fault = rest.trim();
                let fault = fault.strip_suffix(" @ 0x0").unwrap_or(fault);
                obs.fault.get_or_insert_with(|| fault.to_string());
            }
            if let Some(rest) = line.split("exited with status =").nth(1) {
                if let Some(n) = rest.split_whitespace().next() {
                    if let Ok(v) = n.parse::<i32>() {
                        obs.exit_status.get_or_insert(v);
                    }
                }
            }
        }
    }
    obs
}

/// Parse register and checksum dumps. A new state starts at every
/// `stop reason = breakpoint` line; registers and checksum words that
/// follow belong to it. Output before the first breakpoint stop (the
/// initial stop when attaching to QEMU) is ignored.
pub fn parse_lldb_output(output: &str) -> Vec<RegisterState> {
    let mut states: Vec<RegisterState> = Vec::new();
    let mut current: Option<RegisterState> = None;
    let mut crc_words = 0usize;

    for line in output.lines() {
        let trimmed = line.trim();

        if trimmed.contains("stop reason = breakpoint") {
            if let Some(s) = current.take() {
                if !s.registers.is_empty() {
                    states.push(s);
                }
            }
            current = Some(RegisterState::default());
            crc_words = 0;
            continue;
        }

        let Some(state) = current.as_mut() else {
            continue;
        };

        if let Some(words) = parse_memory_line(trimmed) {
            for w in words {
                // The first CRC_WORDS words are the memory checksums; what
                // follows (extra threads' register dumps) is `thr<N>`.
                let name = if crc_words < CRC_WORDS {
                    format!("crc{}", crc_words)
                } else {
                    format!("thr{}", crc_words - CRC_WORDS)
                };
                state.registers.push((name, w));
                crc_words += 1;
            }
        } else if let Some((name, value)) = parse_register_line(trimmed) {
            state.registers.push((name, value));
        }
    }

    if let Some(s) = current {
        if !s.registers.is_empty() {
            states.push(s);
        }
    }
    states
}

/// Parse an lldb `memory read` line: `0x0001d000: 0x1234 0x5678 ...`.
fn parse_memory_line(line: &str) -> Option<Vec<String>> {
    let (addr, rest) = line.split_once(':')?;
    if !addr.starts_with("0x")
        || addr.len() < 3
        || !addr[2..].chars().all(|c| c.is_ascii_hexdigit())
    {
        return None;
    }
    let words: Vec<String> = rest
        .split_whitespace()
        .take_while(|w| w.starts_with("0x"))
        .map(|w| w.to_string())
        .collect();
    if words.is_empty() {
        None
    } else {
        Some(words)
    }
}

/// Normalize register name to canonical form.
/// QEMU uses sp/fp/ra/lr aliases; hexagon-sim uses r29/r30/r31.
///
/// hexagon-sim also zero-pads single-digit GPRs (`r00`..`r09`); without
/// normalizing, those registers would never match QEMU's `r0`..`r9` and
/// would silently drop out of the comparison.
fn normalize_reg_name(name: &str) -> String {
    match name {
        "sp" => "r29".to_string(),
        "fp" => "r30".to_string(),
        "ra" | "lr" => "r31".to_string(),
        other => {
            if let Some(d) = other.strip_prefix("r0") {
                if d.len() == 1 && d.chars().all(|c| c.is_ascii_digit()) {
                    return format!("r{}", d);
                }
            }
            other.to_string()
        }
    }
}

/// Parse a single register line like `  r0 = 0x00000001  sym + 3`.
fn parse_register_line(line: &str) -> Option<(String, String)> {
    let (raw_name, rest) = line.split_once('=')?;
    let raw_name = raw_name.trim();
    if raw_name.is_empty()
        || !raw_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let value = rest.split_whitespace().next()?;
    if !value.starts_with("0x") || !value[2..].chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some((normalize_reg_name(raw_name), value.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_sim_script() {
        let script = generate_sim_script(3, 0);
        assert!(script.contains("breakpoint set -K false --name checkpoint"));
        assert_eq!(script.matches("register read --all").count(), 3);
        assert_eq!(script.matches("memory read").count(), 3);
        // continue between dumps, not after the last one
        assert_eq!(script.matches("\ncontinue").count(), 2);
        assert!(script.contains("run"));
        assert!(script.trim_end().ends_with("quit"));
    }

    #[test]
    fn test_generate_qemu_script() {
        let script = generate_qemu_script(2, 0, Path::new("/tmp/x.sock"));
        assert!(script.contains("process connect unix-connect:///tmp/x.sock"));
        assert!(script.contains("breakpoint set -K false --name checkpoint"));
        // initial continue + one between the two dumps
        assert_eq!(script.matches("\ncontinue").count(), 2);
        assert_eq!(script.matches("register read --all").count(), 2);
        let lines: Vec<&str> = script.lines().collect();
        assert!(!lines.iter().any(|l| l.trim() == "run"));
        assert!(script.trim_end().ends_with("quit"));
    }

    #[test]
    fn test_parse_register_line() {
        assert_eq!(
            parse_register_line("  r0 = 0x00000001"),
            Some(("r0".to_string(), "0x00000001".to_string()))
        );
        assert_eq!(
            parse_register_line("  p3_0 = 0x000000ff  test.elf`sym + 103"),
            Some(("p3_0".to_string(), "0x000000ff".to_string()))
        );
        assert_eq!(parse_register_line("some random text"), None);
        // source listing lines must not be mistaken for registers
        assert_eq!(
            parse_register_line("   77  \t    { r27 = ##mem_region }"),
            None
        );
        assert_eq!(parse_register_line("-> 77   { r5 = 0x1 }"), None);
    }

    #[test]
    fn test_sim_zero_padded_gprs_are_normalized() {
        assert_eq!(
            parse_register_line("       r00 = 0x694a0000"),
            Some(("r0".to_string(), "0x694a0000".to_string()))
        );
        assert_eq!(parse_register_line("r09 = 0x1").unwrap().0, "r9");
        assert_eq!(parse_register_line("r10 = 0x1").unwrap().0, "r10");
        assert_eq!(parse_register_line("r0 = 0x1").unwrap().0, "r0");
    }

    #[test]
    fn test_parse_register_line_aliases() {
        assert_eq!(
            parse_register_line("  sp = 0x0411d7e0"),
            Some(("r29".to_string(), "0x0411d7e0".to_string()))
        );
        assert_eq!(
            parse_register_line("  fp = 0x0411d7e8"),
            Some(("r30".to_string(), "0x0411d7e8".to_string()))
        );
        assert_eq!(
            parse_register_line("  ra = 0x000070e0"),
            Some(("r31".to_string(), "0x000070e0".to_string()))
        );
    }

    #[test]
    fn test_parse_memory_line() {
        assert_eq!(
            parse_memory_line("0x0001d000: 0x11111111 0x22222222 0x33333333 0x44444444"),
            Some(vec![
                "0x11111111".to_string(),
                "0x22222222".to_string(),
                "0x33333333".to_string(),
                "0x44444444".to_string()
            ])
        );
        assert_eq!(parse_memory_line("r0 = 0x1"), None);
        assert_eq!(parse_memory_line("(lldb) memory read x"), None);
    }

    #[test]
    fn test_parse_lldb_output() {
        let output = "\
Process 1 stopped
* thread #1, stop reason = signal SIGTRAP
  r9 = 0x00000099
Process 1 stopped
* thread #1, stop reason = breakpoint 1.1
    frame #0: 0x000072b8 test.elf`checkpoint at test.S:112
General Purpose Registers:
  r0 = 0x00000001
  r1 = 0x00000002
0x0001d000: 0x11111111 0x22222222 0x33333333 0x44444444
0x0001d010: 0x55555555 0x66666666 0x77777777 0x88888888
Process 1 resuming
Process 1 stopped
* thread #1, stop reason = breakpoint 1.1
  r0 = 0x00000004
  r1 = 0x00000005
";
        let states = parse_lldb_output(output);
        assert_eq!(states.len(), 2);
        // r9 before the first breakpoint stop is ignored
        assert_eq!(states[0].registers.len(), 2 + 8);
        assert_eq!(
            states[0].registers[0],
            ("r0".to_string(), "0x00000001".to_string())
        );
        assert_eq!(
            states[0].registers[9],
            ("crc7".to_string(), "0x88888888".to_string())
        );
        assert_eq!(states[1].registers.len(), 2);
    }

    #[test]
    fn test_parse_observation_fault_and_exit() {
        let lldb = "Process 1 exited with status = 255 (0x000000ff)\n";
        let guest = "CRASH!\nI think the exception was: 0x20, Misaligned Load @ 0xc001\n";
        let obs = parse_observation(lldb, guest);
        assert_eq!(obs.exit_status, Some(255));
        assert_eq!(obs.fault.as_deref(), Some("0x20, Misaligned Load @ 0xc001"));
        assert!(obs.states.is_empty());
    }

    #[test]
    fn words_past_the_checksums_are_thread_dumps() {
        let mut out = String::from("stop reason = breakpoint 1.1\n");
        let words: Vec<String> = (0..CRC_WORDS + 3).map(|i| format!("0x{:08x}", i)).collect();
        out.push_str(&format!("0x00020000: {}\n", words.join(" ")));
        let states = parse_lldb_output(&out);
        let names: Vec<&str> = states[0]
            .registers
            .iter()
            .map(|(n, _)| n.as_str())
            .collect();
        let last = format!("crc{}", CRC_WORDS - 1);
        assert!(names.contains(&last.as_str()));
        assert!(names.contains(&"thr0") && names.contains(&"thr2"));
        assert!(!names.contains(&format!("crc{}", CRC_WORDS).as_str()));
    }
}

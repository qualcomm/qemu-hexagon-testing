//! Archived register states a generated program can start from.
//!
//! By default `init` fills the registers with seed-derived values, so every
//! program starts in the same architectural situation: the reset state of the
//! standalone OS, in supervisor mode. A recipe's `[state]` section names one
//! or more *archived states* instead; each iteration restores one of them (the
//! seed picks which) before the random packets run. An archive can come from
//! an earlier run (`hex-verif --extract-state`) or be written by hand, and it
//! also says in which privilege mode the packets run.
//!
//! # File format
//!
//! TOML. Register names are the ones the harness compares (`r0`..`r31`,
//! `p3_0`, `usr`, `sa0`, `lc0`, `sa1`, `lc1`, `m0`, `m1`, `ugp`, `gp`, `cs0`,
//! `cs1`, `v0`..`v31`, `q0`..`q3`) so a dump converts without renaming.
//! Values are hex strings: up to 8 digits for the scalar registers, exactly
//! 256 digits for a vector and 32 for a predicate (most significant digit
//! first, as the harness prints them).
//!
//! ```toml
//! description = "r0-r25 and predicates from a run of recipe 16"
//! mode = "user"            # supervisor (default) | guest | user
//!
//! [registers]
//! r0 = "0x0000cafe"
//! p3_0 = "0x000000a5"
//! usr = "0x00000000"
//! ```
//!
//! # What is restored
//!
//! Only what the generated program does not need for itself:
//!
//! - r0-r25 (and r26 when the program does not use it as the HVX base);
//!   r26-r31 hold the memory bases, the iteration counter, the stack and the
//!   return address and are always set by `init`, so any value given for
//!   them is ignored;
//! - `p3_0`, `usr`, `sa0`, `lc0`, `sa1`, `lc1`, `m0`, `m1`, `cs0`, `cs1`;
//!   not `ugp` and `gp`, which the runtime uses;
//! - with HVX, `v0`-`v31` and `q0`-`q3`.
//!
//! Anything missing from the file keeps the value the program would have had
//! without a state.
//!
//! # Modes
//!
//! `init` runs in supervisor mode. After the registers are restored it sets
//! SSR.GM (`guest`) or SSR.UM (`user`), so the generated packets run with
//! those privileges: privileged instructions then raise the privilege
//! exception, which both emulators must report the same way. The checkpoint
//! dump only needs semihosting (`trap0`) and a cache clean, which user mode
//! may use. Extra hardware threads are not supported in the non-supervisor
//! modes.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::dump::{CTL_REGS, VECTOR_BYTES};

/// SSR bit numbers (Hexagon system architecture).
const SSR_UM: u32 = 16;
const SSR_GM: u32 = 19;

/// Control registers restored by `init`, by their name in archives.
const RESTORED_CTL: [&str; 10] = [
    "p3_0", "usr", "sa0", "lc0", "sa1", "lc1", "m0", "m1", "cs0", "cs1",
];

/// Bytes of a predicate register, one bit per vector byte.
const PRED_BYTES: usize = VECTOR_BYTES / 8;

/// Privilege mode the packets run in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// The reset state of the standalone OS.
    #[default]
    Supervisor,
    /// SSR.GM set.
    Guest,
    /// SSR.UM set.
    User,
}

impl Mode {
    /// Parse `supervisor`, `guest` or `user`.
    pub fn parse(s: &str) -> Result<Mode> {
        match s {
            "supervisor" | "monitor" => Ok(Mode::Supervisor),
            "guest" => Ok(Mode::Guest),
            "user" => Ok(Mode::User),
            _ => bail!("unknown mode '{}': expected supervisor, guest or user", s),
        }
    }

    /// The name used in archives.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Supervisor => "supervisor",
            Mode::Guest => "guest",
            Mode::User => "user",
        }
    }

    fn ssr_bit(self) -> Option<u32> {
        match self {
            Mode::Supervisor => None,
            Mode::Guest => Some(SSR_GM),
            Mode::User => Some(SSR_UM),
        }
    }
}

/// One archived register state.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ArchivedState {
    /// Name used in the generated program's comments (the file stem).
    pub name: String,
    /// Mode the packets run in.
    pub mode: Mode,
    /// r0-r31.
    pub gprs: BTreeMap<usize, u32>,
    /// Control registers by name (see [`CTL_REGS`]).
    pub ctl: BTreeMap<String, u32>,
    /// Vector registers, 128 bytes each, least significant byte first.
    pub vectors: BTreeMap<usize, Vec<u8>>,
    /// Predicate registers, 16 bytes each, least significant byte first.
    pub preds: BTreeMap<usize, Vec<u8>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StateFile {
    #[allow(dead_code)]
    description: Option<String>,
    mode: Option<String>,
    #[serde(default)]
    registers: BTreeMap<String, String>,
}

fn parse_hex(text: &str, digits: Option<usize>, what: &str) -> Result<Vec<u8>> {
    let h = text
        .strip_prefix("0x")
        .with_context(|| format!("{}: '{}' is not a 0x... hex string", what, text))?;
    if h.is_empty() || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{}: '{}' is not a hex string", what, text);
    }
    match digits {
        Some(n) if h.len() != n => bail!("{}: expected {} hex digits, got {}", what, n, h.len()),
        None if h.len() > 8 => bail!("{}: more than 8 hex digits", what),
        _ => {}
    }
    // Least significant byte first.
    let padded = if h.len() % 2 == 1 {
        format!("0{}", h)
    } else {
        h.to_string()
    };
    let mut bytes: Vec<u8> = padded
        .as_bytes()
        .chunks(2)
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
        .collect();
    bytes.reverse();
    Ok(bytes)
}

fn word_of(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .enumerate()
        .fold(0u32, |w, (i, b)| w | (*b as u32) << (8 * i))
}

fn ctl_name(name: &str) -> Option<&'static str> {
    CTL_REGS.iter().map(|(n, _)| *n).find(|n| *n == name)
}

fn indexed(name: &str, prefix: char, count: usize) -> Option<usize> {
    let n: usize = name.strip_prefix(prefix)?.parse().ok()?;
    (n < count && name == format!("{}{}", prefix, n)).then_some(n)
}

impl ArchivedState {
    /// Parse an archive. `name` labels it in the generated program.
    pub fn from_toml_str(name: &str, text: &str) -> Result<ArchivedState> {
        let f: StateFile = toml::from_str(text).context("not a valid state archive")?;
        let mut st = ArchivedState {
            name: name.to_string(),
            mode: match &f.mode {
                Some(m) => Mode::parse(m)?,
                None => Mode::Supervisor,
            },
            ..Default::default()
        };
        for (reg, val) in &f.registers {
            if let Some(n) = indexed(reg, 'r', 32) {
                st.gprs.insert(n, word_of(&parse_hex(val, None, reg)?));
            } else if let Some(c) = ctl_name(reg) {
                st.ctl
                    .insert(c.to_string(), word_of(&parse_hex(val, None, reg)?));
            } else if let Some(n) = indexed(reg, 'v', 32) {
                st.vectors
                    .insert(n, parse_hex(val, Some(2 * VECTOR_BYTES), reg)?);
            } else if let Some(n) = indexed(reg, 'q', 4) {
                st.preds
                    .insert(n, parse_hex(val, Some(2 * PRED_BYTES), reg)?);
            } else {
                bail!("unknown register '{}'", reg);
            }
        }
        Ok(st)
    }

    /// Load an archive from disk; the file stem names it.
    pub fn load(path: &Path) -> Result<ArchivedState> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read state archive {}", path.display()))?;
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "state".into());
        Self::from_toml_str(&name, &text)
            .with_context(|| format!("in state archive {}", path.display()))
    }

    /// Write an archive from register values as the harness prints them
    /// (`(name, "0x...")` pairs). Names that are not restorable (checksum
    /// words, thread dumps) are left out.
    pub fn to_toml(registers: &[(String, String)], mode: Mode, description: &str) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "description = {:?}", description);
        let _ = writeln!(out, "mode = \"{}\"\n\n[registers]", mode.name());
        for (name, val) in registers {
            let known = indexed(name, 'r', 32).is_some()
                || ctl_name(name).is_some()
                || indexed(name, 'v', 32).is_some()
                || indexed(name, 'q', 4).is_some();
            if known {
                let _ = writeln!(out, "{} = \"{}\"", name, val);
            }
        }
        out
    }

    /// The value r`n` starts with, if the archive restores it.
    pub fn gpr(&self, n: usize) -> Option<u32> {
        self.gprs.get(&n).copied()
    }

    /// Whether the archive sets the predicate registers (so `init` does not
    /// derive them from r0-r5).
    pub fn has_predicates(&self) -> bool {
        self.ctl.contains_key("p3_0")
    }

    /// Whether the vector registers are restored for a program using HVX
    /// (then `init` must not splat v0-v3 over them).
    pub fn restores_vectors(&self, hvx: bool) -> bool {
        hvx && (!self.vectors.is_empty() || !self.preds.is_empty())
    }

    /// Assembly for `init`: everything but the general registers, which the
    /// template loads last (`r0` is scratch here).
    pub fn restore_code(&self, hvx: bool, mode: Mode) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "// Restored state: {} (mode {})", self.name, mode.name());
        if self.restores_vectors(hvx) {
            s.push_str("    { r0 = ##state_vecs }\n");
            // Predicates first, through v0: they come first in `state_vecs`.
            s.push_str("    { r1 = ##0x01010101 }\n");
            for q in 0..4 {
                let _ = writeln!(s, "    {{ v0 = vmem(r0++#1) }}");
                let _ = writeln!(s, "    {{ q{q} = vand(v0,r1) }}");
            }
            for v in 0..32 {
                let _ = writeln!(s, "    {{ v{v} = vmem(r0++#1) }}");
            }
        }
        for reg in RESTORED_CTL {
            if let Some(val) = self.ctl.get(reg) {
                let asm = CTL_REGS.iter().find(|(n, _)| *n == reg).unwrap().1;
                let _ = writeln!(s, "    {{ r0 = ##0x{:08x} }}", val);
                let _ = writeln!(s, "    {{ {} = r0 }}", asm);
            }
        }
        if let Some(bit) = mode.ssr_bit() {
            let _ = writeln!(s, "    {{ r0 = ssr }}");
            let _ = writeln!(s, "    {{ r0 = setbit(r0,#{bit}) }}");
            let _ = writeln!(s, "    {{ ssr = r0 }}");
            s.push_str("    { isync }\n");
        }
        s
    }

    /// Data for [`restore_code`](Self::restore_code): predicates (expanded to
    /// one byte per bit) then vectors, 128 bytes each, aligned for `vmem`.
    pub fn data(&self, hvx: bool) -> String {
        if !self.restores_vectors(hvx) {
            return String::new();
        }
        let mut s = String::from(".balign 128\nstate_vecs:\n");
        let mut slot = |bytes: &[u8]| {
            for chunk in bytes.chunks(16) {
                let list: Vec<String> = chunk.iter().map(|b| format!("0x{:02x}", b)).collect();
                let _ = writeln!(s, "    .byte {}", list.join(","));
            }
        };
        for q in 0..4 {
            let bits = self.preds.get(&q);
            let expanded: Vec<u8> = (0..VECTOR_BYTES)
                .map(|i| match bits {
                    Some(b) if b[i / 8] >> (i % 8) & 1 != 0 => 1,
                    _ => 0,
                })
                .collect();
            slot(&expanded);
        }
        for v in 0..32 {
            match self.vectors.get(&v) {
                Some(b) => slot(b),
                None => slot(&[0u8; VECTOR_BYTES]),
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
description = "test"
mode = "user"
[registers]
r0 = "0xdeadbeef"
r5 = "0x1"
p3_0 = "0x000000a5"
usr = "0x00000000"
lc0 = "0x00000003"
"#;

    #[test]
    fn parses_registers_and_mode() {
        let s = ArchivedState::from_toml_str("t", SAMPLE).unwrap();
        assert_eq!(s.mode, Mode::User);
        assert_eq!(s.gpr(0), Some(0xdead_beef));
        assert_eq!(s.gpr(5), Some(1));
        assert_eq!(s.gpr(6), None);
        assert!(s.has_predicates());
        assert_eq!(s.ctl["lc0"], 3);
    }

    #[test]
    fn rejects_bad_archives() {
        for bad in [
            "mode = \"hypervisor\"",
            "[registers]\nr32 = \"0x1\"",
            "[registers]\nr01 = \"0x1\"",
            "[registers]\nr0 = \"1\"",
            "[registers]\nr0 = \"0x123456789\"",
            "[registers]\nv0 = \"0x00\"",
            "[registers]\nq0 = \"0x00\"",
            "[registers]\nsr = \"0x00\"",
            "extra = 1",
        ] {
            assert!(ArchivedState::from_toml_str("t", bad).is_err(), "{}", bad);
        }
    }

    #[test]
    fn code_restores_and_enters_the_mode() {
        let s = ArchivedState::from_toml_str("t", SAMPLE).unwrap();
        let c = s.restore_code(false, s.mode);
        assert!(c.contains("{ r0 = ##0x000000a5 }\n    { p3:0 = r0 }"));
        assert!(c.contains("{ lc0 = r0 }"));
        assert!(c.contains("setbit(r0,#16)"));
        assert!(!c.contains("vmem"));
        let sup = s.restore_code(false, Mode::Supervisor);
        assert!(!sup.contains("ssr"));
        let guest = s.restore_code(false, Mode::Guest);
        assert!(guest.contains("setbit(r0,#19)"));
    }

    #[test]
    fn vectors_are_restored_only_with_hvx() {
        let mut text = String::from(SAMPLE);
        text.push_str(&format!("v3 = \"0x{}7f\"\n", "00".repeat(127)));
        text.push_str(&format!("q1 = \"0x{}0201\"\n", "00".repeat(14)));
        let s = ArchivedState::from_toml_str("t", &text).unwrap();
        assert!(s.data(false).is_empty());
        assert!(!s.restore_code(false, s.mode).contains("vmem"));
        let c = s.restore_code(true, s.mode);
        assert_eq!(c.matches("vmem(r0++#1)").count(), 36);
        assert_eq!(c.matches("= vand(v0,r1)").count(), 4);
        let d = s.data(true);
        // 36 slots of 128 bytes, 16 per line.
        assert_eq!(d.matches(".byte").count(), 36 * 8);
        // v3 is slot 4 + 3; its lowest byte is 0x7f.
        let lines: Vec<&str> = d.lines().filter(|l| l.contains(".byte")).collect();
        assert!(lines[(4 + 3) * 8].starts_with("    .byte 0x7f,"));
        // q1 (slot 1): bits 0 and 9 set -> bytes 0 and 9 are 1.
        let q1: Vec<&str> = lines[8]
            .trim_start_matches("    .byte ")
            .split(',')
            .collect();
        assert_eq!((q1[0], q1[9], q1[1]), ("0x01", "0x01", "0x00"));
    }

    #[test]
    fn dump_registers_round_trip() {
        let regs = vec![
            ("r2".to_string(), "0x00000007".to_string()),
            ("p3_0".to_string(), "0x000000ff".to_string()),
            ("crc0".to_string(), "0x12345678".to_string()),
            ("thr0".to_string(), "0x1".to_string()),
        ];
        let text = ArchivedState::to_toml(&regs, Mode::Guest, "from a run");
        assert!(!text.contains("crc0") && !text.contains("thr0"));
        let s = ArchivedState::from_toml_str("rt", &text).unwrap();
        assert_eq!(s.mode, Mode::Guest);
        assert_eq!(s.gpr(2), Some(7));
        assert_eq!(s.ctl["p3_0"], 0xff);
        assert_eq!(s.gprs.len(), 1);
    }
}

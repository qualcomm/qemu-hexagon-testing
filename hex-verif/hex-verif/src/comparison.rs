use crate::lldb_script::RegisterState;

/// Result of comparing two register states.
#[derive(Debug)]
pub struct ComparisonResult {
    pub matches: bool,
    pub diffs: Vec<RegisterDiff>,
}

/// A single register mismatch.
#[derive(Debug)]
pub struct RegisterDiff {
    pub register: String,
    pub reference_value: String,
    pub test_value: String,
}

/// Value shown when a register is absent from one side's dump.
pub const MISSING: &str = "<missing>";

/// Registers that are relevant for ISA verification.
///
/// Excludes performance counters, timers, revision and system registers
/// that legitimately differ between backends. The stack registers are
/// compared through derived values (see [`add_derived`]) because the initial
/// SP depends on the runtime setup; r31 is compared directly because the
/// text layout is identical on both sides.
pub fn is_comparable_register(name: &str) -> bool {
    // GPRs r0-r28 (r28 is the iteration counter) and r31 (return address).
    if let Some(suffix) = name.strip_prefix('r') {
        if let Ok(num) = suffix.parse::<u32>() {
            return num <= 28 || num == 31;
        }
    }

    // Predicates. Only the combined p3_0 is compared: hexagon-sim does not
    // list p0..p3 separately, and QEMU's are just views of p3_0.
    if name == "p3_0" {
        return true;
    }

    // HVX vector registers v0-v31 and predicates q0-q3.
    if let Some(suffix) = name.strip_prefix('v') {
        if let Ok(num) = suffix.parse::<u32>() {
            return num <= 31;
        }
    }
    if let Some(suffix) = name.strip_prefix('q') {
        if let Ok(num) = suffix.parse::<u32>() {
            return num <= 3;
        }
    }

    // Memory checksums and derived stack values.
    if let Some(suffix) = name
        .strip_prefix("crc")
        .or_else(|| name.strip_prefix("thr"))
    {
        return suffix.parse::<u32>().is_ok();
    }
    if matches!(name, "sp_delta" | "fp_minus_sp") {
        return true;
    }

    // Loop, modifier, user-control registers.
    matches!(
        name,
        "sa0" | "lc0" | "sa1" | "lc1" | "m0" | "m1" | "usr" | "ugp" | "gp" | "cs0" | "cs1"
    )
}

fn parse_hex(v: &str) -> Option<u64> {
    u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok()
}

fn get<'a>(state: &'a RegisterState, name: &str) -> Option<&'a str> {
    state
        .registers
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

/// Add stack values that are comparable between backends to every state:
/// `sp_delta` (SP relative to the first state) and `fp_minus_sp`.
pub fn add_derived(states: &mut [RegisterState]) {
    let Some(sp0) = states
        .first()
        .and_then(|s| get(s, "r29"))
        .and_then(parse_hex)
    else {
        return;
    };
    for st in states.iter_mut() {
        let sp = get(st, "r29").and_then(parse_hex);
        let fp = get(st, "r30").and_then(parse_hex);
        if let Some(sp) = sp {
            st.registers.push((
                "sp_delta".to_string(),
                format!("{:#x}", sp.wrapping_sub(sp0)),
            ));
            if let Some(fp) = fp {
                st.registers.push((
                    "fp_minus_sp".to_string(),
                    format!("{:#x}", fp.wrapping_sub(sp)),
                ));
            }
        }
    }
}

/// Compare two register states, normalizing hex formatting.
///
/// A comparable register present on one side only is a mismatch: it means
/// the two dumps are not describing the same machine state.
pub fn compare_states(reference: &RegisterState, test: &RegisterState) -> ComparisonResult {
    let mut diffs = Vec::new();

    for (name, ref_val) in &reference.registers {
        if !is_comparable_register(name) {
            continue;
        }
        match get(test, name) {
            Some(test_val) => {
                if normalize_hex(ref_val) != normalize_hex(test_val) {
                    diffs.push(RegisterDiff {
                        register: name.clone(),
                        reference_value: ref_val.clone(),
                        test_value: test_val.to_string(),
                    });
                }
            }
            None => diffs.push(RegisterDiff {
                register: name.clone(),
                reference_value: ref_val.clone(),
                test_value: MISSING.to_string(),
            }),
        }
    }
    for (name, test_val) in &test.registers {
        if is_comparable_register(name) && get(reference, name).is_none() {
            diffs.push(RegisterDiff {
                register: name.clone(),
                reference_value: MISSING.to_string(),
                test_value: test_val.clone(),
            });
        }
    }

    ComparisonResult {
        matches: diffs.is_empty(),
        diffs,
    }
}

/// Normalize a hex value string for comparison.
/// Strips leading zeros, ensures consistent formatting.
fn normalize_hex(value: &str) -> String {
    let s = value.trim().to_lowercase();
    if let Some(hex) = s.strip_prefix("0x") {
        // Remove leading zeros but keep at least one digit
        let trimmed = hex.trim_start_matches('0');
        if trimmed.is_empty() {
            "0x0".to_string()
        } else {
            format!("0x{}", trimmed)
        }
    } else {
        s
    }
}

/// Format a comparison result as a human-readable diff.
pub fn format_diff(result: &ComparisonResult) -> String {
    if result.matches {
        return "States match.".to_string();
    }

    let mut lines = Vec::new();
    lines.push(format!(
        "MISMATCH: {} register(s) differ:",
        result.diffs.len()
    ));
    for diff in &result.diffs {
        lines.push(format!(
            "  {} : ref={} test={}",
            diff.register, diff.reference_value, diff.test_value
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_hex() {
        assert_eq!(normalize_hex("0x00000001"), "0x1");
        assert_eq!(normalize_hex("0x00000000"), "0x0");
        assert_eq!(normalize_hex("0xFF"), "0xff");
        assert_eq!(normalize_hex("0x0000ABCD"), "0xabcd");
    }

    #[test]
    fn test_compare_matching_states() {
        let ref_state = RegisterState {
            registers: vec![
                ("r0".to_string(), "0x00000001".to_string()),
                ("r1".to_string(), "0x00000002".to_string()),
            ],
        };
        let test_state = RegisterState {
            registers: vec![
                ("r0".to_string(), "0x1".to_string()),
                ("r1".to_string(), "0x00000002".to_string()),
            ],
        };
        let result = compare_states(&ref_state, &test_state);
        assert!(result.matches);
    }

    #[test]
    fn test_compare_mismatching_states() {
        let ref_state = RegisterState {
            registers: vec![
                ("r0".to_string(), "0x00000001".to_string()),
                ("r1".to_string(), "0x00000002".to_string()),
            ],
        };
        let test_state = RegisterState {
            registers: vec![
                ("r0".to_string(), "0x00000001".to_string()),
                ("r1".to_string(), "0x00000099".to_string()),
            ],
        };
        let result = compare_states(&ref_state, &test_state);
        assert!(!result.matches);
        assert_eq!(result.diffs.len(), 1);
        assert_eq!(result.diffs[0].register, "r1");
    }

    #[test]
    fn test_missing_register_is_a_mismatch() {
        let a = RegisterState {
            registers: vec![("r0".into(), "0x1".into()), ("usr".into(), "0x0".into())],
        };
        let b = RegisterState {
            registers: vec![("r0".into(), "0x1".into())],
        };
        let r = compare_states(&a, &b);
        assert!(!r.matches);
        assert_eq!(r.diffs[0].register, "usr");
        assert_eq!(r.diffs[0].test_value, MISSING);
        // and in the other direction
        let r = compare_states(&b, &a);
        assert!(!r.matches);
        assert_eq!(r.diffs[0].reference_value, MISSING);
        // registers that are not comparable never count
        let c = RegisterState {
            registers: vec![("pc".into(), "0x1".into())],
        };
        assert!(compare_states(&c, &RegisterState::default()).matches);
    }

    #[test]
    fn test_comparable_registers() {
        for r in [
            "r0", "r27", "r28", "r31", "v31", "q3", "usr", "crc7", "cs0", "ugp", "p3_0",
        ] {
            assert!(is_comparable_register(r), "{r}");
        }
        for r in [
            "r29",
            "r30",
            "pc",
            "pktcountlo",
            "utimerlo",
            "v32",
            "q4",
            "elr",
            "p0",
        ] {
            assert!(!is_comparable_register(r), "{r}");
        }
    }

    #[test]
    fn test_derived_stack_values() {
        let mk = |sp: &str, fp: &str| RegisterState {
            registers: vec![("r29".into(), sp.into()), ("r30".into(), fp.into())],
        };
        let mut a = vec![mk("0x1000", "0x1040"), mk("0x1000", "0x1040")];
        let mut b = vec![mk("0x5000", "0x5040"), mk("0x4ff0", "0x5040")];
        add_derived(&mut a);
        add_derived(&mut b);
        // Different absolute SP but the same layout compares equal...
        assert!(compare_states(&a[0], &b[0]).matches);
        // ...while SP drift (an unbalanced frame) is reported.
        let r = compare_states(&a[1], &b[1]);
        assert!(!r.matches);
        assert!(r.diffs.iter().any(|d| d.register == "sp_delta"));
    }

    #[test]
    fn test_format_diff() {
        let result = ComparisonResult {
            matches: false,
            diffs: vec![RegisterDiff {
                register: "r1".to_string(),
                reference_value: "0x02".to_string(),
                test_value: "0x99".to_string(),
            }],
        };
        let formatted = format_diff(&result);
        assert!(formatted.contains("MISMATCH"));
        assert!(formatted.contains("r1"));
    }
}

use hex_dump::types::InstructionDef;
use hex_instset::database::slot_mask_for_itype;

use crate::slot::assign_slots;
use crate::synthesizer::{expand_reg_aliases, ConcreteInsn};

/// Result of packet validation.
#[derive(Debug)]
pub struct ValidationResult {
    pub valid: bool,
    pub reason: Option<String>,
}

impl ValidationResult {
    fn ok() -> Self {
        Self {
            valid: true,
            reason: None,
        }
    }

    fn fail(reason: impl Into<String>) -> Self {
        Self {
            valid: false,
            reason: Some(reason.into()),
        }
    }
}

/// HVX instruction types that compete for the same execution unit, so two of
/// them cannot share a packet. Derived from the assembler's verdicts on
/// thousands of synthesized packets (`hex-prog/examples/probe_packets.rs`):
/// every listed pair was rejected in all samples. Pairs that are only
/// sometimes rejected (VA+VS, VP+VS) depend on the specific instruction and
/// are left to the assembler-backed validation pass.
const CVI_CONFLICTS: [(&str, &str); 8] = [
    ("TypeCVI_VP", "TypeCVI_VP"),
    ("TypeCVI_VP", "TypeCVI_VP_VS"),
    ("TypeCVI_VP_VS", "TypeCVI_VP_VS"),
    ("TypeCVI_VP_VS", "TypeCVI_VS"),
    ("TypeCVI_VS", "TypeCVI_VS"),
    ("TypeCVI_VX", "TypeCVI_VX_DV"),
    ("TypeCVI_VX_DV", "TypeCVI_VX_DV"),
    ("TypeCVI_VX_DV", "TypeCVI_VX_LATE"),
];

/// True if no pair of instructions (given by name and itype) hits a resource
/// conflict that depends on the specific instruction.
///
/// The one known case: the pair-input narrowing shifts `V6_vasrv*`
/// (`Vd.ub = vasr(Vuu.uh,Vv.ub):sat`, ...) in a packet with an unaligned
/// vector load or store. The assembler accepts the packet, hexagon-sim raises
/// exception 0x15 ("Invalid packet"), and QEMU executes it (found by recipe 24).
pub fn cvi_names_ok(insns: &[(&str, &str)]) -> bool {
    let unaligned = insns
        .iter()
        .any(|(_, t)| matches!(*t, "TypeCVI_VM_STU" | "TypeCVI_VM_VP_LDU"));
    let pair_shift = insns.iter().any(|(n, _)| n.starts_with("V6_vasrv"));
    !(unaligned && pair_shift)
}

/// True if no two of `itypes` need the same HVX execution unit.
pub fn cvi_resources_ok(itypes: &[&str]) -> bool {
    for (i, a) in itypes.iter().enumerate() {
        for b in &itypes[i + 1..] {
            if CVI_CONFLICTS
                .iter()
                .any(|(x, y)| (x == a && y == b) || (x == b && y == a))
            {
                return false;
            }
        }
    }
    true
}

/// Validate that a set of instructions can legally form a VLIW packet.
pub fn validate_packet(insns: &[&InstructionDef]) -> ValidationResult {
    if insns.is_empty() {
        return ValidationResult::fail("Empty packet");
    }
    if insns.len() > 4 {
        return ValidationResult::fail("Packet too large (max 4)");
    }

    // Rule 1: Solo instructions must be alone
    for insn in insns {
        if insn.is_solo && insns.len() > 1 {
            return ValidationResult::fail(format!(
                "{} is solo but packet has {} insns",
                insn.name,
                insns.len()
            ));
        }
    }

    // Rule 2: SoloAX - other instructions must be A-type or X-type (ALU32 or extender)
    for insn in insns {
        if insn.is_solo_ax {
            for other in insns {
                if std::ptr::eq(*insn, *other) {
                    continue;
                }
                let is_a_type = other.itype.starts_with("TypeALU32");
                let is_x_type = other.itype == "TypeEXTENDER";
                if !is_a_type && !is_x_type {
                    return ValidationResult::fail(format!(
                        "{} is soloAX but {} is type {}",
                        insn.name, other.name, other.itype
                    ));
                }
            }
        }
    }

    // Rule 3: At most 2 memory operations (loads + stores)
    let mem_ops = insns.iter().filter(|i| i.may_load || i.may_store).count();
    if mem_ops > 2 {
        return ValidationResult::fail(format!("Too many memory ops: {}", mem_ops));
    }

    // Rule 4: CVI resource limits
    let cvi_loads = insns
        .iter()
        .filter(|i| i.is_cvi && i.may_load && i.itype != "TypeCVI_ZW")
        .count();
    let cvi_zw = insns.iter().filter(|i| i.itype == "TypeCVI_ZW").count();
    let cvi_stores = insns.iter().filter(|i| i.is_cvi && i.may_store).count();
    if cvi_loads > 1 {
        return ValidationResult::fail(format!("Too many CVI loads: {}", cvi_loads));
    }
    if cvi_zw > 1 {
        return ValidationResult::fail(format!("Too many CVI ZW: {}", cvi_zw));
    }
    if cvi_stores > 1 {
        return ValidationResult::fail(format!("Too many CVI stores: {}", cvi_stores));
    }

    // Rule 5: At most 2 branches
    let branches = insns
        .iter()
        .filter(|i| matches!(i.itype.as_str(), "TypeJ" | "TypeCJ" | "TypeNCJ"))
        .count();
    if branches > 2 {
        return ValidationResult::fail(format!("Too many branches: {}", branches));
    }

    // Rule 6: cofMax1 constraint - at most one cofMax1 instruction
    let cof_max1 = insns.iter().filter(|i| i.cof_max1).count();
    if cof_max1 > 1 {
        return ValidationResult::fail(format!("Too many cofMax1 instructions: {}", cof_max1));
    }

    // Rule 7: Slot assignment must succeed
    let itypes: Vec<&str> = insns.iter().map(|i| i.itype.as_str()).collect();
    let named: Vec<(&str, &str)> = insns
        .iter()
        .map(|i| (i.name.as_str(), i.itype.as_str()))
        .collect();
    if !cvi_resources_ok(&itypes) || !cvi_names_ok(&named) {
        return ValidationResult::fail("HVX resource conflict");
    }
    if assign_slots(&itypes).is_none() {
        return ValidationResult::fail("Slot assignment failed");
    }

    ValidationResult::ok()
}

/// Validate a packet of concrete instructions (with register assignments).
/// Checks register conflict rules in addition to the basic packet rules.
pub fn validate_concrete_packet(insns: &[ConcreteInsn]) -> ValidationResult {
    // First validate the instruction-level rules
    let defs: Vec<&InstructionDef> = insns.iter().map(|ci| ci.def).collect();
    let result = validate_packet(&defs);
    if !result.valid {
        return result;
    }

    // Rule: two instructions may write the same register (or overlapping
    // registers, such as `r1` and `r1:0`) only if both are predicated on
    // opposite senses of the same predicate, so at most one of them executes.
    let mut writes: Vec<(&str, Option<(String, bool)>)> = Vec::new();
    for ci in insns {
        let pred = predicate_of(&ci.asm_text);
        for dest in &ci.dest_regs {
            for (existing, existing_pred) in &writes {
                if !regs_overlap(existing, dest) {
                    continue;
                }
                let exclusive = match (existing_pred, &pred) {
                    (Some((ra, na)), Some((rb, nb))) => ra == rb && na != nb,
                    _ => false,
                };
                if !exclusive {
                    return ValidationResult::fail(format!("Double-write to {}", dest));
                }
            }
            writes.push((dest, pred.clone()));
        }
    }

    ValidationResult::ok()
}

/// True if two register names (`r1`, `r1:0`, `v3:2`, ...) share a register.
fn regs_overlap(a: &str, b: &str) -> bool {
    a == b
        || expand_reg_aliases(a).iter().any(|x| x == b)
        || expand_reg_aliases(b).iter().any(|x| x == a)
}

/// The guarding predicate of an instruction as `(register, negated)`, e.g.
/// `if (!p1.new) r0 = ...` gives `("p1", true)`.
fn predicate_of(asm: &str) -> Option<(String, bool)> {
    let rest = asm.trim_start().strip_prefix("if (")?;
    let inner = rest.split(')').next()?;
    let (neg, name) = match inner.strip_prefix('!') {
        Some(n) => (true, n),
        None => (false, inner),
    };
    let name = name.split('.').next()?;
    Some((name.to_string(), neg))
}

/// Check if an instruction is a "slot 0 only" type (most restricted).
pub fn is_slot0_only(itype: &str) -> bool {
    slot_mask_for_itype(itype) == 0x1
}

/// Check if an instruction is restricted to slots 0-1.
pub fn is_slot01(itype: &str) -> bool {
    slot_mask_for_itype(itype) == 0x3
}

/// Check if an instruction is restricted to slots 2-3.
pub fn is_slot23(itype: &str) -> bool {
    slot_mask_for_itype(itype) == 0xC
}

#[cfg(test)]
mod tests {
    use super::*;
    use hex_dump::types::InstructionDef;

    fn make_insn(name: &str, itype: &str) -> InstructionDef {
        let mut insn = InstructionDef::new(name.to_string());
        insn.itype = itype.to_string();
        insn
    }

    #[test]
    fn test_valid_single_insn() {
        let insn = make_insn("A2_add", "TypeALU32_3op");
        let result = validate_packet(&[&insn]);
        assert!(result.valid);
    }

    #[test]
    fn test_solo_with_others() {
        let mut solo = make_insn("J2_ploop0si", "TypeJ");
        solo.is_solo = true;
        let other = make_insn("A2_add", "TypeALU32_3op");
        let result = validate_packet(&[&solo, &other]);
        assert!(!result.valid);
        assert!(result.reason.unwrap().contains("solo"));
    }

    #[test]
    fn test_solo_alone_ok() {
        let mut solo = make_insn("J2_ploop0si", "TypeJ");
        solo.is_solo = true;
        let result = validate_packet(&[&solo]);
        assert!(result.valid);
    }

    #[test]
    fn test_too_many_mem_ops() {
        let mut l1 = make_insn("L2_loadri", "TypeLD");
        l1.may_load = true;
        let mut l2 = make_insn("L2_loadrh", "TypeLD");
        l2.may_load = true;
        let mut s1 = make_insn("S2_storeri", "TypeST");
        s1.may_store = true;
        let result = validate_packet(&[&l1, &l2, &s1]);
        assert!(!result.valid);
        assert!(result.reason.unwrap().contains("memory ops"));
    }

    #[test]
    fn test_two_stores_slot_conflict() {
        let mut s1 = make_insn("S2_storeri", "TypeST");
        s1.may_store = true;
        let mut s2 = make_insn("S2_storerh", "TypeST");
        s2.may_store = true;
        let result = validate_packet(&[&s1, &s2]);
        assert!(!result.valid);
    }

    #[test]
    fn unaligned_vector_memory_and_pair_shift_conflict() {
        assert!(!cvi_names_ok(&[
            ("V6_vS32Ub_ai", "TypeCVI_VM_STU"),
            ("V6_vasrvuhubsat", "TypeCVI_VS")
        ]));
        assert!(cvi_names_ok(&[
            ("V6_vS32b_ai", "TypeCVI_VM_ST"),
            ("V6_vasrvuhubsat", "TypeCVI_VS")
        ]));
    }

    #[test]
    fn test_cvi_resource_conflicts() {
        assert!(!cvi_resources_ok(&["TypeCVI_VX_DV", "TypeCVI_VX_DV"]));
        assert!(!cvi_resources_ok(&[
            "TypeCVI_VS",
            "TypeALU32_3op",
            "TypeCVI_VS"
        ]));
        assert!(cvi_resources_ok(&["TypeCVI_VX", "TypeCVI_VX"]));
        assert!(cvi_resources_ok(&["TypeCVI_VA", "TypeCVI_VX_DV"]));
        assert!(cvi_resources_ok(&["TypeALU32_3op", "TypeALU64"]));
    }

    #[test]
    fn test_predicate_parsing() {
        assert_eq!(
            predicate_of("if (!p1.new) r0 = #1"),
            Some(("p1".into(), true))
        );
        assert_eq!(predicate_of("if (p0) r0 = #1"), Some(("p0".into(), false)));
        assert_eq!(predicate_of("r0 = add(r1,r2)"), None);
    }

    #[test]
    fn test_register_overlap() {
        assert!(regs_overlap("r1:0", "r1"));
        assert!(regs_overlap("r1", "r1:0"));
        assert!(regs_overlap("r3:2", "r2"));
        assert!(!regs_overlap("r4", "r5"));
        assert!(!regs_overlap("r1:0", "r3:2"));
        assert!(regs_overlap("v5", "v5"));
    }

    #[test]
    fn test_valid_full_packet() {
        let mut s = make_insn("S2_storeri", "TypeST");
        s.may_store = true;
        let mut l = make_insn("L2_loadri", "TypeLD");
        l.may_load = true;
        let alu1 = make_insn("A2_add", "TypeALU64");
        let alu2 = make_insn("A2_sub", "TypeALU32_3op");
        let result = validate_packet(&[&s, &l, &alu1, &alu2]);
        assert!(result.valid);
    }
}

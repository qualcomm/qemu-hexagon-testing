use hex_instset::database::slot_mask_for_itype;

/// A VLIW execution slot (0-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Slot {
    Slot0 = 0,
    Slot1 = 1,
    Slot2 = 2,
    Slot3 = 3,
}

impl Slot {
    pub fn all() -> [Slot; 4] {
        [Slot::Slot0, Slot::Slot1, Slot::Slot2, Slot::Slot3]
    }

    pub fn mask(self) -> u8 {
        1 << (self as u8)
    }
}

/// Attempt to assign slots to a list of instructions (given as IType strings).
/// Returns Some(vec of slot assignments) on success, None if no valid assignment exists.
///
/// This is a bipartite matching of instructions to slots. It is solved by
/// backtracking (at most 4 instructions, 4 slots), because a greedy choice
/// of the lowest free slot can reject packets that do have a legal layout
/// (for example masks {0,2}, {0,1}, {1}).
pub fn assign_slots(itypes: &[&str]) -> Option<Vec<Slot>> {
    let n = itypes.len();
    if n == 0 || n > 4 {
        return None;
    }
    let masks: Vec<u8> = itypes.iter().map(|t| slot_mask_for_itype(t)).collect();
    let reserved: Vec<u8> = itypes.iter().map(|t| reserved_slots_for_itype(t)).collect();
    let mut chosen = vec![0usize; n];
    if place(&masks, &reserved, 0, 0, &mut chosen) {
        Some(chosen.iter().map(|&s| Slot::all()[s]).collect())
    } else {
        None
    }
}

/// Slots an instruction occupies in addition to the one it issues from.
///
/// The assembler reports "Instruction has reserved slots: 1" for the
/// unaligned HVX load and store (`vmemu`), which issue from slot 0 and also
/// take slot 1; a packet holding one can have at most two other
/// instructions, in slots 2-3.
pub fn reserved_slots_for_itype(itype: &str) -> u8 {
    match itype {
        "TypeCVI_VM_STU" | "TypeCVI_VM_VP_LDU" => 0b0010,
        _ => 0,
    }
}

fn place(masks: &[u8], reserved: &[u8], idx: usize, used: u8, chosen: &mut [usize]) -> bool {
    if idx == masks.len() {
        return true;
    }
    for slot in 0..4usize {
        let bit = 1u8 << slot;
        if masks[idx] & bit != 0 && used & (bit | reserved[idx]) == 0 {
            chosen[idx] = slot;
            if place(masks, reserved, idx + 1, used | bit | reserved[idx], chosen) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unaligned_vector_store_reserves_slot_1() {
        // vmemu + three scalar ops: the assembler rejects it.
        assert!(assign_slots(&[
            "TypeCVI_VM_STU",
            "TypeALU32_3op",
            "TypeALU32_3op",
            "TypeALU32_3op"
        ])
        .is_none());
        // Two ops fit: the store takes slots 0-1, the other op slot 2 or 3.
        assert!(assign_slots(&["TypeCVI_VM_STU", "TypeALU64", "TypeALU32_3op"]).is_some());
        // Two loads need slots 0 and 1, which vmemu holds.
        assert!(assign_slots(&["TypeCVI_VM_STU", "TypeLD"]).is_none());
    }

    #[test]
    fn unaligned_vector_load_reserves_slot_1() {
        assert!(assign_slots(&["TypeCVI_VM_VP_LDU", "TypeALU32_3op", "TypeALU32_3op"]).is_some());
        assert!(assign_slots(&[
            "TypeCVI_VM_VP_LDU",
            "TypeALU32_3op",
            "TypeALU32_3op",
            "TypeALU32_3op"
        ])
        .is_none());
        assert!(assign_slots(&["TypeCVI_VM_VP_LDU", "TypeCVI_VM_ST"]).is_none());
    }

    #[test]
    fn test_assign_single_alu() {
        let result = assign_slots(&["TypeALU32_3op"]);
        assert!(result.is_some());
    }

    #[test]
    fn test_assign_store_and_load() {
        let result = assign_slots(&["TypeST", "TypeLD"]);
        assert!(result.is_some());
        let slots = result.unwrap();
        assert_eq!(slots[0], Slot::Slot0); // ST goes to slot 0
        assert_eq!(slots[1], Slot::Slot1); // LD goes to slot 1
    }

    #[test]
    fn test_assign_two_stores_fails() {
        let result = assign_slots(&["TypeST", "TypeST"]);
        assert!(result.is_none()); // Both need slot 0
    }

    #[test]
    fn test_assign_full_packet() {
        let result = assign_slots(&["TypeST", "TypeLD", "TypeALU64", "TypeALU32_3op"]);
        assert!(result.is_some());
        let slots = result.unwrap();
        assert_eq!(slots[0], Slot::Slot0); // ST
        assert_eq!(slots[1], Slot::Slot1); // LD
        assert!(slots[2] == Slot::Slot2 || slots[2] == Slot::Slot3); // ALU64
    }

    #[test]
    fn test_matching_beats_greedy() {
        // Masks {0,2}, {0,1}, {1}: greedy by lowest slot fails, a matching exists.
        let masks = [0b0101u8, 0b0011, 0b0010];
        let mut chosen = vec![0usize; 3];
        assert!(place(&masks, &[0, 0, 0], 0, 0, &mut chosen));
        assert_eq!(chosen, vec![2, 0, 1]);
    }

    #[test]
    fn test_assign_empty() {
        assert!(assign_slots(&[]).is_none());
    }

    #[test]
    fn test_assign_too_many() {
        let result = assign_slots(&[
            "TypeALU32_3op",
            "TypeALU32_3op",
            "TypeALU32_3op",
            "TypeALU32_3op",
            "TypeALU32_3op",
        ]);
        assert!(result.is_none());
    }
}

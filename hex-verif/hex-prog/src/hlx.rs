//! HLX load/store blocks.
//!
//! HLX has four memory instructions: `Ld.tmp = mem(Rs)` (the loaded vector is
//! only visible to the other instructions of the same packet),
//! `mem(Rs) = Lk.new` (stores what an instruction of the same packet writes
//! to `Lk`), and the forms predicated on a `p` register. Each needs a
//! producer or consumer in its packet, so the packet synthesizer cannot make
//! them; the `hlx_mem` blocks do.
//!
//! The vectors live in VTCM (hexagon-sim raises exception 0x26 anywhere else):
//! eight 2 KiB slots after the area where `hlx_dump_all` copies L0-L14. The
//! program zeroes them in `init` and checksums them with the registers.
//!
//! Blocks clobber `r6` and L0-L14 as the synthesized HLX instructions do.

use crate::blocks::Block;
use rand::rngs::StdRng;
use rand::Rng;

/// Where the dump area of L0-L14 starts (`hlx_dump_all`).
pub const VTCM_HLX_DUMP: u32 = 0xd900_0000 + 0x1_8000;
/// Number of 2 KiB scratch slots after the dump area.
pub const SCRATCH_SLOTS: u32 = 8;
const REGISTER_BLOCKS: u32 = 15;

fn slot(rng: &mut StdRng) -> u32 {
    VTCM_HLX_DUMP + 2048 * (REGISTER_BLOCKS + rng.gen_range(0..SCRATCH_SLOTS))
}

fn reg(rng: &mut StdRng) -> u32 {
    rng.gen_range(0..15)
}

/// One `hlx_mem` block.
pub fn gen_block(rng: &mut StdRng) -> Block {
    let mut lines = Vec::new();
    let tag = match rng.gen_range(0..4) {
        0 => {
            // store a register, load it back into another
            let (a, b) = (reg(rng), reg(rng));
            let addr = slot(rng);
            lines.push(format!("{{ r6 = ##{:#x} }}", addr));
            lines.push(format!("{{ L{a} = or(L{a},L{a}) ; mem(r6) = L{a}.new }}"));
            lines.push(format!("{{ L{b}.tmp = mem(r6) ; L{b} = or(L{b},L{b}) }}"));
            "BLK_hlx_roundtrip"
        }
        1 => {
            // store a combination of two registers
            let (a, b, c) = (reg(rng), reg(rng), reg(rng));
            let addr = slot(rng);
            lines.push(format!("{{ r6 = ##{:#x} }}", addr));
            lines.push(format!("{{ L{a} = and(L{b},L{c}) ; mem(r6) = L{a}.new }}"));
            "BLK_hlx_store"
        }
        2 => {
            // load a scratch slot (stored earlier or still zero) into a register
            let b = reg(rng);
            let addr = slot(rng);
            lines.push(format!("{{ r6 = ##{:#x} }}", addr));
            lines.push(format!("{{ L{b}.tmp = mem(r6) ; L{b} = or(L{b},L{b}) }}"));
            "BLK_hlx_load"
        }
        _ => {
            // predicated forms (the assembler takes no negated predicate): p0-p3 hold
            // whatever the program left there
            let (a, b) = (reg(rng), reg(rng));
            let (p, q) = (rng.gen_range(0..4), rng.gen_range(0..4));
            let addr = slot(rng);
            lines.push(format!("{{ r6 = ##{:#x} }}", addr));
            lines.push(format!(
                "{{ L{a} = or(L{a},L{a}) ; if (p{p}) mem(r6) = L{a}.new }}"
            ));
            lines.push(format!(
                "{{ if (p{q}) L{b}.tmp = mem(r6) ; L{b} = or(L{b},L{b}) }}"
            ));
            "BLK_hlx_pred"
        }
    };
    Block {
        tag: tag.to_string(),
        lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;

    #[test]
    fn addresses_are_in_the_scratch_slots() {
        for seed in 0..500 {
            let b = gen_block(&mut StdRng::seed_from_u64(seed));
            let first = &b.lines[0];
            let v = u32::from_str_radix(
                first
                    .trim_start_matches("{ r6 = ##0x")
                    .trim_end_matches(" }"),
                16,
            )
            .unwrap();
            let off = v - VTCM_HLX_DUMP;
            assert_eq!(off % 2048, 0, "{:?}", b.lines);
            assert!(
                (REGISTER_BLOCKS * 2048..(REGISTER_BLOCKS + SCRATCH_SLOTS) * 2048).contains(&off)
            );
        }
    }
}

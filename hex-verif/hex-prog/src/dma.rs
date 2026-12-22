//! User-DMA blocks and their data area.
//!
//! The Hexagon user DMA engine (ISA v68 and later) moves data between
//! memory ranges as described by descriptors that live in memory. Its
//! instructions (`dmstart`, `dmlink`, `dmpoll`, `dmwait`, `dmpause`,
//! `dmresume`, and `release` for the descriptors) take a descriptor address
//! in a register and only make sense with a descriptor built by the program,
//! so the packet synthesizer skips them and the `dma` block family builds
//! each sequence itself: write one to four descriptors with scalar stores,
//! `release` them, start the engine, optionally link more descriptors, and
//! wait for the engine to go idle.
//!
//! The descriptor formats follow `hexagon-arch-tests/src/bin/test_dma.rs`:
//!
//! | descriptor | size | notes |
//! |---|---|---|
//! | linear | 16 B | `next, info, source, destination`; `info` = flags and byte count |
//! | type 0 / 2 | 32 B | 2D copy, 16-bit shape and strides (type 2: 39-bit addresses, v81+) |
//! | type 9 / 10 | 32 B | wide 2D copy, 24-bit width and strides (v75+; type 10 is 39-bit, v81+) |
//! | type 8 | 32 B | constant fill (v73+) |
//! | type 4 / 5 | 32 B | gather rows named by a list of addresses (v73+; type 5 v81+) |
//! | type 3 | 32 B | L2 fetch, moves nothing (v73+) |
//! | type 14 / 15 | 32 B | command to the cache engine, moves nothing (v79+; type 15 v81+) |
//!
//! Which types a recipe may use depends on the DMA version of the core
//! ([`version_for_isa`]). The `dma` family uses types 0, 3, 4, 8, 9 and the
//! linear descriptor; the `dma_ext` family uses the 39-bit types 2, 5 and 10
//! and the cache engine commands 14 and 15. They are separate because the
//! QEMU builds tried so far report a DMA error (`dmwait` returns 2) for
//! every type of `dma_ext` and copy nothing, which hexagon-sim does not.
//!
//! Gathers use destinations aligned to 128 bytes and list entries aligned to
//! 32 bytes (QEMU raises a DMA error for anything else, hexagon-sim does
//! not), and L2 fetches use a stride of 128 (hexagon-sim aborts on some
//! other strides).
//!
//! After `dmwait` each block rewrites the progress fields of the
//! descriptors it used: hexagon-sim clears the byte count of a linear
//! descriptor (`info` bits 23:0) and the shape word (word 5) of a 32-byte
//! descriptor when the descriptor completes, and QEMU leaves them as they
//! were. The done bit, the flags, the addresses, the strides and the data
//! that moved are still compared.
//!
//! All memory lives in one area, `dma_area`, laid out as below (offsets in
//! bytes). The program fills the source with a pattern and the destination
//! with a sentinel, and every checkpoint checksums the whole area, so the
//! descriptors (the engine sets their done bit) are compared as well.
//!
//! | offset | size | use |
//! |---|---|---|
//! | `0x0000` | 8 KiB | source pattern |
//! | `0x2000` | 1 KiB | sixteen 64-byte descriptor slots |
//! | `0x2400` | 512 B | gather address list |
//! | `0x3000` | 16 KiB | destination, sentinel at reset |
//!
//! Every block waits for the engine with `dmwait`, so what the engine reports
//! in between (which depends on timing) is never compared except through the
//! final status in `r7`.
//!
//! Blocks clobber `r2`..`r9`. `dmwait`, `dmpoll` and `dmpause` are each in a
//! packet of their own: when the engine reports an error there, the
//! exception handler resumes after the packet.

use crate::blocks::Block;
use rand::rngs::StdRng;
use rand::Rng;

/// Symbol of the area.
pub const AREA: &str = "dma_area";
/// Size of the area in bytes.
pub const AREA_SIZE: usize = 0x7000;
/// Bytes of the source pattern at the start of the area.
pub const SRC_SIZE: u32 = 0x2000;

const DESC: u32 = 0x2000;
const DESC_SLOTS: u32 = 16;
const DESC_BYTES: u32 = 64;
const LIST: u32 = 0x2400;
const DST: u32 = 0x3000;
const DST_SIZE: u32 = 0x4000;

/// What the destination holds before any DMA writes it.
pub const SENTINEL: u8 = 0xee;

const ORDERED: u32 = 0x4000_0000;
const SRC_BYPASS: u32 = 0x2000_0000;
const DST_BYPASS: u32 = 0x1000_0000;
const SIZE_32: u32 = 0x0100_0000;
const BYPASS_BOTH: u32 = SRC_BYPASS | DST_BYPASS;

const TYPE_2D: u32 = 0;
const TYPE_2D_EXT: u32 = 2;
const TYPE_L2FETCH: u32 = 3;
const TYPE_GATHER: u32 = 4;
const TYPE_GATHER_EXT: u32 = 5;
const TYPE_FILL: u32 = 8;
const TYPE_WIDE: u32 = 9;
const TYPE_WIDE_EXT: u32 = 10;

/// The DMA engine version of the core for an ISA version name (`"v73"`), 0
/// if the core has no user DMA. The versions are the ones `test_dma.rs`
/// expects: 1 on v68, 2 on v73, 4 on v75, 6 on v79, 8 on v81, 12 on v85.
pub fn version_for_isa(isa: &str) -> u32 {
    let n: u32 = isa.trim_start_matches('v').parse().unwrap_or(0);
    match n {
        85.. => 12,
        81..=84 => 8,
        79..=80 => 6,
        75..=78 => 4,
        73..=74 => 2,
        68..=72 => 1,
        _ => 0,
    }
}

/// A descriptor word: a constant, or an address in the area.
#[derive(Clone, Copy)]
enum Word {
    Imm(u32),
    Area(u32),
}

impl Word {
    fn expr(self) -> String {
        match self {
            Word::Imm(v) => format!("{:#x}", v),
            Word::Area(off) => format!("{}+{:#x}", AREA, off),
        }
    }
}

fn slot_offset(slot: u32) -> u32 {
    assert!(slot < DESC_SLOTS);
    DESC + slot * DESC_BYTES
}

/// Write `words` into descriptor slot `slot` and release it to the engine.
/// Uses `r2` (the slot address) and `r3`/`r4` (two words at a time).
fn put_descriptor(lines: &mut Vec<String>, slot: u32, words: &[Word]) {
    assert!(words.len().is_multiple_of(2));
    lines.push(format!("{{ r2 = ##{}+{:#x} }}", AREA, slot_offset(slot)));
    for (i, pair) in words.chunks(2).enumerate() {
        lines.push(format!(
            "{{ r3 = ##{} ; r4 = ##{} }}",
            pair[0].expr(),
            pair[1].expr()
        ));
        lines.push(format!(
            "{{ memw(r2+#{}) = r3 ; memw(r2+#{}) = r4 }}",
            i * 8,
            i * 8 + 4
        ));
    }
    lines.push("{ release(r2):at }".to_string());
}

/// The `dmstart` of the descriptor in `slot`.
fn start(lines: &mut Vec<String>, slot: u32) {
    lines.push(format!("{{ r2 = ##{}+{:#x} }}", AREA, slot_offset(slot)));
    lines.push("{ dmstart(r2) }".to_string());
}

/// `dmlink` of `slot` behind the descriptor in `tail`.
fn link(lines: &mut Vec<String>, tail: u32, slot: u32) {
    lines.push(format!(
        "{{ r5 = ##{}+{:#x} ; r6 = ##{}+{:#x} }}",
        AREA,
        slot_offset(tail),
        AREA,
        slot_offset(slot)
    ));
    lines.push("{ dmlink(r5, r6) }".to_string());
}

/// A descriptor a block used: its slot and whether it is 32 bytes (else 16).
type Used = (u32, bool);

/// Wait for the engine, in a packet of its own (the status, 0 when all went
/// well, stays in `r7`), then clear the progress fields of the descriptors
/// in `used` (see the module documentation).
fn finish(lines: &mut Vec<String>, used: &[Used]) {
    lines.push("{ r7 = dmwait }".to_string());
    for &(slot, is32) in used {
        lines.push(format!("{{ r2 = ##{}+{:#x} }}", AREA, slot_offset(slot)));
        if is32 {
            lines.push("{ memw(r2+#20) = #0 }".to_string());
        } else {
            lines.push("{ r3 = memw(r2+#4) }".to_string());
            lines.push("{ r3 = and(r3,##0xff000000) }".to_string());
            lines.push("{ memw(r2+#4) = r3 }".to_string());
        }
    }
}

fn bypass_flags(rng: &mut StdRng) -> u32 {
    match rng.gen_range(0..4) {
        0 => BYPASS_BOTH,
        1 => 0,
        2 => SRC_BYPASS,
        _ => DST_BYPASS,
    }
}

/// An offset for a range of `span` bytes inside `[base, base + size)`.
fn place(rng: &mut StdRng, base: u32, size: u32, span: u32) -> u32 {
    assert!(span <= size);
    base + rng.gen_range(0..=size - span)
}

/// One to four linear descriptors that copy to disjoint ranges, either
/// linked through `next` pointers or started and linked with `dmlink`.
fn linear(rng: &mut StdRng) -> Block {
    let n = rng.gen_range(1..=4u32);
    let prelinked = rng.gen_bool(0.5);
    let mut lines = Vec::new();
    let mut cursor = DST + rng.gen_range(0..64);
    for i in 0..n {
        let len = if rng.gen_ratio(1, 4) {
            rng.gen_range(1..=16)
        } else {
            rng.gen_range(1..=400)
        };
        let src = place(rng, 0, SRC_SIZE, len);
        let mut info = bypass_flags(rng) | len;
        if rng.gen_ratio(1, 4) {
            info |= ORDERED;
        }
        let next = if prelinked && i + 1 < n {
            Word::Area(slot_offset(i + 1))
        } else {
            Word::Imm(0)
        };
        put_descriptor(
            &mut lines,
            i,
            &[next, Word::Imm(info), Word::Area(src), Word::Area(cursor)],
        );
        cursor += len + rng.gen_range(0..48);
    }
    start(&mut lines, 0);
    if !prelinked {
        for i in 1..n {
            link(&mut lines, i - 1, i);
        }
    }
    let used: Vec<Used> = (0..n).map(|i| (i, false)).collect();
    finish(&mut lines, &used);
    Block {
        tag: if prelinked {
            "BLK_dma_chain".to_string()
        } else {
            "BLK_dma_link".to_string()
        },
        lines,
    }
}

/// Two or three copies where each reads what the previous wrote; the order
/// bit makes the engine finish one before it starts the next.
fn hop(rng: &mut StdRng) -> Block {
    let stages = rng.gen_range(2..=3u32);
    let len = rng.gen_range(1..=600);
    let mut lines = Vec::new();
    let mut from = place(rng, 0, SRC_SIZE, len);
    for i in 0..stages {
        let to = DST + i * 0x1000 + rng.gen_range(0..256);
        let mut info = BYPASS_BOTH | len;
        if i > 0 {
            info |= ORDERED;
        }
        let next = if i + 1 < stages {
            Word::Area(slot_offset(i + 1))
        } else {
            Word::Imm(0)
        };
        put_descriptor(
            &mut lines,
            i,
            &[next, Word::Imm(info), Word::Area(from), Word::Area(to)],
        );
        from = to;
    }
    start(&mut lines, 0);
    let used: Vec<Used> = (0..stages).map(|i| (i, false)).collect();
    finish(&mut lines, &used);
    Block {
        tag: "BLK_dma_hop".to_string(),
        lines,
    }
}

/// A 2D copy of one of `types` (0, 9, 2 or 10).
fn rectangle(rng: &mut StdRng, types: &[u32]) -> Block {
    let ty = types[rng.gen_range(0..types.len())];
    let wide = ty == TYPE_WIDE || ty == TYPE_WIDE_EXT;
    let ext = ty == TYPE_2D_EXT || ty == TYPE_WIDE_EXT;
    // The 39-bit types need both bypass bits.
    let flags = if ext { BYPASS_BOTH } else { bypass_flags(rng) };

    let width: u32 = if rng.gen_ratio(1, 8) {
        rng.gen_range(1..=8)
    } else {
        rng.gen_range(1..=200)
    };
    let src_stride = width
        + if rng.gen_bool(0.25) {
            0
        } else {
            rng.gen_range(0..80)
        };
    let dst_stride = width
        + if rng.gen_bool(0.25) {
            0
        } else {
            rng.gen_range(0..80)
        };
    let mut height = rng.gen_range(1..=12u32);
    let span = |stride: u32, h: u32| (h - 1) * stride + width;
    while span(src_stride, height) > SRC_SIZE || span(dst_stride, height) > DST_SIZE {
        height -= 1;
    }
    let src = place(rng, 0, SRC_SIZE, span(src_stride, height));
    let dst = place(rng, DST, DST_SIZE, span(dst_stride, height));

    let words = if wide {
        [
            Word::Imm(0),
            Word::Imm(SIZE_32 | flags | (dst_stride & 0xff_ffff)),
            Word::Area(src),
            Word::Area(dst),
            Word::Imm(ty),
            Word::Imm(((height & 0xff) << 24) | (width & 0xff_ffff)),
            Word::Imm(((src_stride & 0xff_ffff) << 8) | (height >> 8)),
            Word::Imm(0),
        ]
    } else {
        [
            Word::Imm(0),
            Word::Imm(SIZE_32 | flags),
            Word::Area(src),
            Word::Area(dst),
            Word::Imm(ty),
            Word::Imm((height << 16) | width),
            Word::Imm((dst_stride << 16) | src_stride),
            Word::Imm(0),
        ]
    };
    let mut lines = Vec::new();
    put_descriptor(&mut lines, 0, &words);
    start(&mut lines, 0);
    finish(&mut lines, &[(0, true)]);
    Block {
        tag: format!("BLK_dma_2d_t{}", ty),
        lines,
    }
}

/// Type 8: fill rows of the destination with one byte.
fn fill(rng: &mut StdRng) -> Block {
    let width = rng.gen_range(1..=128);
    let dst_stride = width + rng.gen_range(0..64);
    let mut height = rng.gen_range(1..=8u32);
    while (height - 1) * dst_stride + width > DST_SIZE {
        height -= 1;
    }
    let dst = place(rng, DST, DST_SIZE, (height - 1) * dst_stride + width);
    let value: u32 = rng.gen_range(0..256);
    let flags = if rng.gen_ratio(1, 4) { 0 } else { DST_BYPASS };
    let mut lines = Vec::new();
    put_descriptor(
        &mut lines,
        0,
        &[
            Word::Imm(0),
            Word::Imm(SIZE_32 | flags),
            Word::Imm(0),
            Word::Area(dst),
            Word::Imm(value << 8 | TYPE_FILL),
            Word::Imm((height << 16) | width),
            Word::Imm(dst_stride << 16),
            Word::Imm(0),
        ],
    );
    start(&mut lines, 0);
    finish(&mut lines, &[(0, true)]);
    Block {
        tag: "BLK_dma_fill".to_string(),
        lines,
    }
}

/// Type 4 (type 5 if `ext`): gather rows whose source addresses are in a
/// list into rows of the destination.
fn gather(rng: &mut StdRng, ext: bool) -> Block {
    let entry_bytes: u32 = if ext { 8 } else { 4 };
    let rows = rng.gen_range(1..=5u32);
    let width = 32 * rng.gen_range(1..=4u32);
    let dst_stride = 128;
    let mut lines = Vec::new();
    lines.push(format!("{{ r5 = ##{}+{:#x} }}", AREA, LIST));
    for row in 0..rows {
        let src = 32 * rng.gen_range(0..(SRC_SIZE - 128) / 32);
        let at = row * entry_bytes;
        lines.push(format!("{{ r6 = ##{} ; r8 = #0 }}", Word::Area(src).expr()));
        if ext {
            lines.push(format!(
                "{{ memw(r5+#{}) = r6 ; memw(r5+#{}) = r8 }}",
                at,
                at + 4
            ));
        } else {
            lines.push(format!("{{ memw(r5+#{}) = r6 }}", at));
        }
    }
    lines.push("{ release(r5):at }".to_string());
    // QEMU reports a DMA error for a gather whose destination is not 128-byte aligned (and for
    // list entries that are not 32-byte aligned, above); hexagon-sim accepts both. The arch tests
    // only gather to aligned destinations, so the block stays inside that.
    let dst = DST + 128 * rng.gen_range(0..=(DST_SIZE - rows * dst_stride) / 128);
    put_descriptor(
        &mut lines,
        0,
        &[
            Word::Imm(0),
            Word::Imm(SIZE_32 | BYPASS_BOTH),
            Word::Area(LIST),
            Word::Area(dst),
            Word::Imm(if ext { TYPE_GATHER_EXT } else { TYPE_GATHER }),
            Word::Imm((rows << 16) | width),
            Word::Imm((dst_stride << 16) | entry_bytes),
            Word::Imm(0),
        ],
    );
    start(&mut lines, 0);
    finish(&mut lines, &[(0, true)]);
    Block {
        tag: format!(
            "BLK_dma_gather_t{}",
            if ext { TYPE_GATHER_EXT } else { TYPE_GATHER }
        ),
        lines,
    }
}

/// Type 3: prefetch rows of the source into the cache. Moves nothing.
fn l2_fetch(rng: &mut StdRng) -> Block {
    let rows = rng.gen_range(1..=8u32);
    let stride = 128;
    let src = place(rng, 0, SRC_SIZE, (rows - 1) * stride + 64);
    let mut lines = Vec::new();
    put_descriptor(
        &mut lines,
        0,
        &[
            Word::Imm(0),
            Word::Imm(SIZE_32),
            Word::Area(src),
            Word::Imm(0),
            Word::Imm(TYPE_L2FETCH),
            Word::Imm((rows << 16) | 64),
            Word::Imm(stride),
            Word::Imm(0),
        ],
    );
    start(&mut lines, 0);
    finish(&mut lines, &[(0, true)]);
    Block {
        tag: "BLK_dma_l2fetch".to_string(),
        lines,
    }
}

/// The status commands on an idle engine: each returns the idle state.
fn idle_commands() -> Block {
    Block {
        tag: "BLK_dma_idle".to_string(),
        lines: vec![
            "{ r6 = dmpoll }".to_string(),
            "{ r7 = dmwait }".to_string(),
            "{ r8 = dmpause }".to_string(),
            "{ dmresume(r8) }".to_string(),
            "{ r9 = dmpoll }".to_string(),
        ],
    }
}

/// Pause a copy in flight and resume it with the state `dmpause` returned.
/// What `dmpause` returns depends on how far the engine got, so `r8` is
/// cleared; the copy and the final status are what is compared.
fn pause_resume(rng: &mut StdRng) -> Block {
    let len = rng.gen_range(64..=900);
    let src = place(rng, 0, SRC_SIZE, len);
    let dst = place(rng, DST, DST_SIZE, len);
    let mut lines = Vec::new();
    put_descriptor(
        &mut lines,
        0,
        &[
            Word::Imm(0),
            Word::Imm(BYPASS_BOTH | len),
            Word::Area(src),
            Word::Area(dst),
        ],
    );
    start(&mut lines, 0);
    lines.push("{ r8 = dmpause }".to_string());
    lines.push("{ dmresume(r8) }".to_string());
    lines.push("{ r8 = #0 }".to_string());
    finish(&mut lines, &[(0, false)]);
    Block {
        tag: "BLK_dma_pause".to_string(),
        lines,
    }
}

/// Types 14 and 15: a command to the cache engine (0 and 1 are the two
/// cache cleans over an empty aperture). Moves nothing.
fn peripheral(rng: &mut StdRng, ty: u32) -> Block {
    let command = rng.gen_range(0..2);
    let mut lines = Vec::new();
    put_descriptor(
        &mut lines,
        0,
        &[
            Word::Imm(0),
            Word::Imm(SIZE_32 | command),
            Word::Imm(0),
            Word::Imm(0),
            Word::Imm(ty),
            Word::Imm(0),
            Word::Imm(0),
            Word::Imm(0),
        ],
    );
    start(&mut lines, 0);
    finish(&mut lines, &[(0, true)]);
    Block {
        tag: format!("BLK_dma_cmd_t{}", ty),
        lines,
    }
}

/// One `dma` block for a core with DMA engine `version` (see
/// [`version_for_isa`]).
pub fn gen_block(rng: &mut StdRng, version: u32) -> Block {
    let mut kinds: Vec<u32> = vec![0, 1, 2, 3, 4, 5];
    if version >= 2 {
        // fill, gather, l2 fetch
        kinds.extend([6, 7, 8]);
    }
    match kinds[rng.gen_range(0..kinds.len())] {
        0 | 1 => linear(rng),
        2 => hop(rng),
        3 | 4 => rectangle(
            rng,
            if version >= 4 {
                &[TYPE_2D, TYPE_WIDE]
            } else {
                &[TYPE_2D]
            },
        ),
        5 => {
            if rng.gen_bool(0.5) {
                idle_commands()
            } else {
                pause_resume(rng)
            }
        }
        6 => fill(rng),
        7 => gather(rng, false),
        _ => l2_fetch(rng),
    }
}

/// Whether a core with DMA engine `version` has any descriptor type of the
/// `dma_ext` family.
pub fn has_ext(version: u32) -> bool {
    version >= 6
}

/// One `dma_ext` block: the 39-bit types (v81+) and the cache engine
/// commands (v79+).
pub fn gen_ext_block(rng: &mut StdRng, version: u32) -> Block {
    assert!(has_ext(version));
    let mut kinds = vec![14u32];
    if version >= 8 {
        kinds.extend([2, 5, 10, 15]);
    }
    match kinds[rng.gen_range(0..kinds.len())] {
        2 => rectangle(rng, &[TYPE_2D_EXT]),
        10 => rectangle(rng, &[TYPE_WIDE_EXT]),
        5 => gather(rng, true),
        ty => peripheral(rng, ty),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;

    fn offsets(lines: &[String]) -> Vec<u32> {
        let text = lines.join("\n");
        text.match_indices("dma_area+0x")
            .map(|(i, _)| {
                let rest = &text[i + "dma_area+0x".len()..];
                let end = rest
                    .find(|c: char| !c.is_ascii_hexdigit())
                    .unwrap_or(rest.len());
                u32::from_str_radix(&rest[..end], 16).unwrap()
            })
            .collect()
    }

    #[test]
    fn versions_follow_the_isa() {
        assert_eq!(version_for_isa("v67"), 0);
        assert_eq!(version_for_isa("v68"), 1);
        assert_eq!(version_for_isa("v73"), 2);
        assert_eq!(version_for_isa("v75"), 4);
        assert_eq!(version_for_isa("v79"), 6);
        assert_eq!(version_for_isa("v81"), 8);
        assert_eq!(version_for_isa("v85"), 12);
    }

    #[test]
    fn blocks_stay_in_the_area_and_wait() {
        for version in [1, 2, 4, 8, 12] {
            for seed in 0..1000 {
                let b = gen_block(&mut StdRng::seed_from_u64(seed), version);
                for off in offsets(&b.lines) {
                    assert!((off as usize) < AREA_SIZE, "{:#x} {:?}", off, b.lines);
                }
                assert!(
                    b.lines.contains(&"{ r7 = dmwait }".to_string()),
                    "{:?}",
                    b.lines
                );
                // Every wait-type command is in a packet of its own.
                for l in &b.lines {
                    if l.contains("dmwait") || l.contains("dmpoll") || l.contains("dmpause") {
                        assert_eq!(l.matches(';').count(), 0, "{}", l);
                    }
                }
            }
        }
    }

    #[test]
    fn destinations_lie_inside_the_destination_area() {
        // Descriptor words 3 (destination) of every non-fetch descriptor.
        for seed in 0..2000 {
            let b = gen_block(&mut StdRng::seed_from_u64(seed), 12);
            if b.tag == "BLK_dma_l2fetch" || b.tag.starts_with("BLK_dma_gather") {
                continue;
            }
            for off in offsets(&b.lines) {
                let in_src = off < SRC_SIZE;
                let in_desc = (DESC..LIST).contains(&off);
                let in_dst = (DST..DST + DST_SIZE).contains(&off);
                assert!(in_src || in_desc || in_dst, "{:#x} {:?}", off, b.lines);
            }
        }
    }

    #[test]
    fn types_follow_the_version() {
        let mut seen = std::collections::BTreeSet::new();
        for version in [1, 2, 4, 6, 8, 12] {
            for seed in 0..3000 {
                let b = gen_block(&mut StdRng::seed_from_u64(seed), version);
                if version == 1 {
                    assert!(
                        !b.tag.contains("fill")
                            && !b.tag.contains("gather")
                            && !b.tag.contains("l2fetch"),
                        "{}",
                        b.tag
                    );
                }
                if version < 4 {
                    assert!(!b.tag.ends_with("t9"), "{}", b.tag);
                }
                // The 39-bit and command types belong to `dma_ext` only.
                assert!(
                    !["t2", "t5", "t10", "t14", "t15"]
                        .iter()
                        .any(|t| b.tag.ends_with(t)),
                    "{}",
                    b.tag
                );
                seen.insert(b.tag);
            }
        }
        for tag in [
            "BLK_dma_chain",
            "BLK_dma_link",
            "BLK_dma_hop",
            "BLK_dma_2d_t0",
            "BLK_dma_2d_t9",
            "BLK_dma_fill",
            "BLK_dma_gather_t4",
            "BLK_dma_l2fetch",
            "BLK_dma_idle",
            "BLK_dma_pause",
        ] {
            assert!(seen.contains(tag), "{} never generated", tag);
        }
    }

    #[test]
    fn ext_types_follow_the_version() {
        let mut seen = std::collections::BTreeSet::new();
        for version in [6, 8, 12] {
            for seed in 0..2000 {
                let b = gen_ext_block(&mut StdRng::seed_from_u64(seed), version);
                if version < 8 {
                    assert!(b.tag.ends_with("t14"), "{}", b.tag);
                }
                assert!(b.lines.contains(&"{ r7 = dmwait }".to_string()));
                for off in offsets(&b.lines) {
                    assert!((off as usize) < AREA_SIZE, "{:#x} {:?}", off, b.lines);
                }
                seen.insert(b.tag);
            }
        }
        for tag in [
            "BLK_dma_cmd_t14",
            "BLK_dma_cmd_t15",
            "BLK_dma_2d_t2",
            "BLK_dma_2d_t10",
            "BLK_dma_gather_t5",
        ] {
            assert!(seen.contains(tag), "{} never generated", tag);
        }
        assert!(!has_ext(4) && has_ext(6));
    }

    #[test]
    fn progress_fields_are_cleared_after_the_wait() {
        let b = linear(&mut StdRng::seed_from_u64(3));
        let wait = b.lines.iter().position(|l| l == "{ r7 = dmwait }").unwrap();
        assert!(b.lines[wait + 1..]
            .iter()
            .any(|l| l == "{ r3 = and(r3,##0xff000000) }"));
        let b = rectangle(&mut StdRng::seed_from_u64(3), &[TYPE_2D]);
        assert!(b.lines.contains(&"{ memw(r2+#20) = #0 }".to_string()));
    }
}

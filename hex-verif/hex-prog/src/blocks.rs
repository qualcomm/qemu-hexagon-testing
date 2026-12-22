//! Self-contained instruction blocks for features the packet synthesizer
//! cannot generate on its own.
//!
//! The synthesizer builds independent packets over registers and a fixed
//! `r27` base. Many interesting forms need setup (a pointer, M/CS registers,
//! a producer in the same packet as a `.new` consumer, ...). Each block
//! here carries its own setup, runs a short run of operations and falls
//! through, so it can be dropped between synthesized packets.
//!
//! Blocks clobber scratch registers `r6`, `r7`, `r8`, `r9`, `m0`/`m1`,
//! `cs0`/`cs1` (and `v28`..`v31` for the gather/scatter forms in
//! [`crate::control_flow`]); those registers hold ordinary data as far as
//! the rest of the program is concerned.
//!
//! All memory blocks address `mem_region` (64 KiB, 64 KiB-aligned) or
//! `hvx_mem_region` (256 KiB) and stay in bounds, except
//! [`BlockKind::Faults`], which deliberately raises an exception. A fault
//! ends the program, so at most one is placed per program.

use rand::rngs::StdRng;
use rand::Rng;

/// Size of `mem_region` in bytes.
pub const MEM_SIZE: u32 = 65536;

/// Which family of blocks a recipe enables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    /// Post-increment, circular, bit-reversed, absolute, absolute-set,
    /// register-offset and memop forms.
    AddrModes,
    /// `.new` stores, `.new` predicates and new-value compare-jumps.
    NewValue,
    /// Control-register transfers: `usr`, `p3:0`, `ugp`, `cs0/1`, `m0/1`,
    /// `sa0/lc0/sa1/lc1`, and reads of `gp`/`pc`.
    CtrlRegs,
    /// Locked loads/stores and data-cache operations.
    Atomics,
    /// HVX `.cur`/`.tmp` loads, new-value vector stores, unaligned and
    /// predicated vector memory forms.
    HvxMemForms,
    /// Exceptions: misaligned scalar accesses and gather/scatter outside
    /// VTCM. Terminates the program.
    Faults,
    /// HLX loads and stores over VTCM scratch slots ([`crate::hlx`]); needs
    /// `hlx = true`.
    HlxMem,
    /// HMX multiply/convert/store sequences over a VTCM window
    /// ([`crate::hmx`]); needs `hmx = true`.
    Hmx,
    /// Every HMX form ([`crate::hmx_ext`]) for one ISA version; `off`
    /// disables features.
    HmxAll { arch: u32, off: u64, base: u32 },
    /// User DMA sequences over a data area ([`crate::dma`]). The number is
    /// the DMA engine version of the core, which decides the descriptor
    /// types ([`crate::dma::version_for_isa`]); [`BlockKind::parse`] leaves
    /// it 0 and the program generator fills it in from the recipe's ISA.
    Dma(u32),
    /// The descriptor types of [`crate::dma`] that need a newer DMA engine
    /// (the 39-bit types and the cache engine commands); the number is as
    /// for [`BlockKind::Dma`].
    DmaExt(u32),
}

impl BlockKind {
    /// Parse a recipe name (`"addr_modes"`, ...).
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "addr_modes" => Self::AddrModes,
            "new_value" => Self::NewValue,
            "ctrl_regs" => Self::CtrlRegs,
            "atomics" => Self::Atomics,
            "hvx_mem_forms" => Self::HvxMemForms,
            "faults" => Self::Faults,
            "hmx" => Self::Hmx,
            "hmx_all" => Self::HmxAll {
                arch: 0,
                off: 0,
                base: 0,
            },
            "hlx_mem" => Self::HlxMem,
            "dma" => Self::Dma(0),
            "dma_ext" => Self::DmaExt(0),
            _ => return None,
        })
    }
}

/// A generated block: a tag for coverage accounting and the assembly lines.
///
/// Normally a single line holding one `{ ... }` packet after another; blocks
/// that need a label (new-value jumps) use several lines.
pub struct Block {
    pub tag: String,
    pub lines: Vec<String>,
}

impl Block {
    fn one(tag: impl Into<String>, pk: &[String]) -> Self {
        Self {
            tag: tag.into(),
            lines: vec![join(pk)],
        }
    }
}

fn join(pk: &[String]) -> String {
    pk.iter()
        .map(|p| format!("{{ {} }}", p))
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Clone, Copy)]
struct Width {
    /// Mnemonic, e.g. `memuh`.
    mn: &'static str,
    bytes: i32,
    /// Double-word access (register pair).
    pair: bool,
}

const LOAD_WIDTHS: [Width; 6] = [
    Width {
        mn: "memb",
        bytes: 1,
        pair: false,
    },
    Width {
        mn: "memub",
        bytes: 1,
        pair: false,
    },
    Width {
        mn: "memh",
        bytes: 2,
        pair: false,
    },
    Width {
        mn: "memuh",
        bytes: 2,
        pair: false,
    },
    Width {
        mn: "memw",
        bytes: 4,
        pair: false,
    },
    Width {
        mn: "memd",
        bytes: 8,
        pair: true,
    },
];

const STORE_WIDTHS: [Width; 4] = [
    Width {
        mn: "memb",
        bytes: 1,
        pair: false,
    },
    Width {
        mn: "memh",
        bytes: 2,
        pair: false,
    },
    Width {
        mn: "memw",
        bytes: 4,
        pair: false,
    },
    Width {
        mn: "memd",
        bytes: 8,
        pair: true,
    },
];

/// A data register that is not the block's pointer/index (r6/r7).
fn data_reg(rng: &mut StdRng) -> String {
    let mut n = rng.gen_range(0..25usize);
    if n == 6 || n == 7 {
        n += 2;
    }
    format!("r{}", n)
}

/// A register or even register pair for an access of width `w`.
fn data_operand(w: Width, rng: &mut StdRng) -> String {
    if w.pair {
        let n = [0usize, 2, 4, 8, 10, 12, 14, 16, 18, 20, 22][rng.gen_range(0..11)];
        format!("r{}:{}", n + 1, n)
    } else {
        data_reg(rng)
    }
}

/// Region offset that is 8-aligned with `slack` bytes free on both sides.
fn region_off(rng: &mut StdRng, slack: u32) -> u32 {
    let lo = slack.next_multiple_of(8);
    let hi = (MEM_SIZE - slack) / 8;
    rng.gen_range(lo / 8..hi) * 8
}

fn pred(rng: &mut StdRng) -> String {
    let neg = if rng.gen_bool(0.5) { "!" } else { "" };
    format!("if ({}p{}) ", neg, rng.gen_range(0..4))
}

/// An immediate for an `s4:N` field with access width `bytes`.
fn s4_scaled(rng: &mut StdRng, bytes: i32) -> i32 {
    rng.gen_range(-8..=7) * bytes
}

fn load_or_store(
    rng: &mut StdRng,
    w_load: Width,
    w_store: Width,
    allow_pred: bool,
    addr: &dyn Fn(&mut StdRng, i32) -> String,
) -> String {
    let p = if allow_pred && rng.gen_bool(0.25) {
        pred(rng)
    } else {
        String::new()
    };
    if rng.gen_bool(0.5) {
        let (a, d) = (addr(rng, w_load.bytes), data_operand(w_load, rng));
        format!("{}{} = {}({})", p, d, w_load.mn, a)
    } else {
        let (a, s) = (addr(rng, w_store.bytes), data_operand(w_store, rng));
        // Occasionally store the high half of a register.
        if w_store.bytes == 2 && p.is_empty() && rng.gen_bool(0.2) {
            format!("{}({}) = {}.h", w_store.mn, a, s)
        } else {
            format!("{}{}({}) = {}", p, w_store.mn, a, s)
        }
    }
}

/// Pick a width pair (load, store) of the same byte size.
fn same_size(rng: &mut StdRng) -> (Width, Width) {
    let sz = [1, 2, 4, 8][rng.gen_range(0..4usize)];
    let l: Vec<Width> = LOAD_WIDTHS
        .iter()
        .copied()
        .filter(|w| w.bytes == sz)
        .collect();
    let s: Vec<Width> = STORE_WIDTHS
        .iter()
        .copied()
        .filter(|w| w.bytes == sz)
        .collect();
    (l[rng.gen_range(0..l.len())], s[rng.gen_range(0..s.len())])
}

/// Dispatch to a block generator of the given kind.
pub fn gen_block(kind: BlockKind, rng: &mut StdRng, hvx: bool) -> Block {
    match kind {
        BlockKind::AddrModes => addr_mode_block(rng),
        BlockKind::NewValue => new_value_block(rng, hvx),
        BlockKind::CtrlRegs => ctrl_reg_block(rng),
        BlockKind::Atomics => atomic_block(rng),
        BlockKind::HvxMemForms => hvx_mem_block(rng),
        BlockKind::Faults => fault_block(rng, hvx),
        BlockKind::Hmx => crate::hmx::gen_block(rng),
        BlockKind::HmxAll { arch, off, base } => crate::hmx_ext::gen_block(rng, arch, off, base),
        BlockKind::HlxMem => crate::hlx::gen_block(rng),
        BlockKind::Dma(version) => crate::dma::gen_block(rng, version),
        BlockKind::DmaExt(version) => crate::dma::gen_ext_block(rng, version),
    }
}

// ---------------------------------------------------------------------
// Addressing modes
// ---------------------------------------------------------------------

fn addr_mode_block(rng: &mut StdRng) -> Block {
    match rng.gen_range(0..7) {
        0 => post_inc_imm(rng),
        1 => post_inc_reg(rng),
        2 => circular(rng),
        3 => bit_reverse(rng),
        4 => absolute(rng),
        5 => reg_offset(rng),
        _ => memop(rng),
    }
}

fn post_inc_imm(rng: &mut StdRng) -> Block {
    let (wl, ws) = same_size(rng);
    let mut pk = vec![format!("r6 = ##mem_region+{}", region_off(rng, 1024))];
    for _ in 0..rng.gen_range(2..=5) {
        let op = load_or_store(rng, wl, ws, true, &|rng, b| {
            format!("r6++#{}", s4_scaled(rng, b))
        });
        pk.push(op);
    }
    Block::one(format!("BLK_postinc_imm_{}", wl.bytes), &pk)
}

fn post_inc_reg(rng: &mut StdRng) -> Block {
    let (wl, ws) = same_size(rng);
    let m = rng.gen_range(0..2);
    let stride = rng.gen_range(-32..=32) * wl.bytes;
    let mut pk = vec![
        format!("r6 = ##mem_region+{}", region_off(rng, 4096)),
        format!("r7 = #{}", stride),
        format!("m{} = r7", m),
    ];
    for _ in 0..rng.gen_range(2..=5) {
        let op = load_or_store(rng, wl, ws, false, &|_, _| format!("r6++m{}", m));
        pk.push(op);
    }
    Block::one(format!("BLK_postinc_m_{}", wl.bytes), &pk)
}

fn circular(rng: &mut StdRng) -> Block {
    let (wl, ws) = same_size(rng);
    let m = rng.gen_range(0..2);
    // Buffer: 2^(K+2) bytes, aligned to its size inside mem_region.
    let k: u32 = [6, 8, 10][rng.gen_range(0..3usize)];
    let len: u32 = 1 << (k + 2);
    let base = rng.gen_range(0..MEM_SIZE / len) * len;
    let start = rng.gen_range(0..len / 8) * 8;
    let mut pk = vec![
        format!("r6 = ##mem_region+{}", base + start),
        format!("r7 = ##{:#x}", (k << 24) | len),
        format!("m{} = r7", m),
        format!("r7 = ##mem_region+{}", base),
        format!("cs{} = r7", m),
    ];
    for _ in 0..rng.gen_range(3..=6) {
        let op = load_or_store(rng, wl, ws, false, &|rng, b| {
            format!("r6++#{}:circ(m{})", s4_scaled(rng, b), m)
        });
        pk.push(op);
    }
    Block::one(format!("BLK_circ_{}", wl.bytes), &pk)
}

fn bit_reverse(rng: &mut StdRng) -> Block {
    // Reversed addresses are not generally aligned, so mostly use bytes.
    let (wl, ws) = if rng.gen_bool(0.8) {
        (LOAD_WIDTHS[rng.gen_range(0..2)], STORE_WIDTHS[0])
    } else {
        same_size(rng)
    };
    let m = rng.gen_range(0..2);
    // The effective address is the pointer with its low 16 bits reversed, so
    // bit 15 of the pointer becomes address bit 0, bit 14 bit 1, and so on.
    // An access of `size` bytes is only aligned while the top log2(size) of
    // those bits stay clear, and the pointer must not carry out of bit 15
    // (past that the access leaves the region and sim and QEMU disagree: a
    // misuse of the addressing mode, not a useful test). Budget the base and
    // the five post-increments inside `cap`.
    let size = wl.bytes.max(ws.bytes);
    let cap = 0x1_0000u32 >> size.trailing_zeros();
    let mut pk = vec![
        format!("r6 = ##mem_region+{}", rng.gen_range(0..cap / 16) * 8),
        format!("r7 = ##{:#x}", rng.gen_range(0..cap / 10)),
        format!("m{} = r7", m),
    ];
    for _ in 0..rng.gen_range(2..=5) {
        let op = load_or_store(rng, wl, ws, false, &|_, _| format!("r6++m{}:brev", m));
        pk.push(op);
    }
    Block::one(format!("BLK_brev_{}", wl.bytes), &pk)
}

fn absolute(rng: &mut StdRng) -> Block {
    let (wl, ws) = same_size(rng);
    let mut pk = Vec::new();
    for _ in 0..rng.gen_range(2..=4) {
        let off = region_off(rng, 8192);
        let op = match rng.gen_range(0..3) {
            // absolute
            0 => load_or_store(rng, wl, ws, true, &|_, _| format!("##mem_region+{}", off)),
            // absolute-set: also writes the address to r6
            1 => load_or_store(rng, wl, ws, false, &|_, _| {
                format!("r6=##mem_region+{}", off)
            }),
            // scaled index + absolute
            _ => {
                let sh = rng.gen_range(0..4);
                pk.push(format!("r7 = #{}", rng.gen_range(0..100) * 8));
                load_or_store(rng, wl, ws, false, &|_, _| {
                    format!("r7<<#{}+##mem_region+{}", sh, off)
                })
            }
        };
        pk.push(op);
    }
    Block::one(format!("BLK_abs_{}", wl.bytes), &pk)
}

fn reg_offset(rng: &mut StdRng) -> Block {
    let (wl, ws) = same_size(rng);
    let mut pk = vec![format!("r6 = ##mem_region+{}", region_off(rng, 1024))];
    for _ in 0..rng.gen_range(2..=4) {
        let sh = rng.gen_range(0..4);
        // Index multiple of 8 keeps every access aligned for any shift.
        pk.push(format!("r7 = #{}", rng.gen_range(-16..16) * 8));
        let op = load_or_store(rng, wl, ws, true, &|_, _| format!("r6+r7<<#{}", sh));
        pk.push(op);
    }
    Block::one(format!("BLK_regoff_{}", wl.bytes), &pk)
}

fn memop(rng: &mut StdRng) -> Block {
    let mut pk = vec![format!("r6 = ##mem_region+{}", region_off(rng, 1024))];
    for _ in 0..rng.gen_range(2..=4) {
        let (mn, bytes, bits) =
            [("memb", 1, 8), ("memh", 2, 16), ("memw", 4, 32)][rng.gen_range(0..3)];
        let off = rng.gen_range(0..64) * bytes;
        let off = off.min(63 * bytes);
        let rhs = match rng.gen_range(0..8) {
            0 => format!("+= {}", data_reg(rng)),
            1 => format!("-= {}", data_reg(rng)),
            2 => format!("&= {}", data_reg(rng)),
            3 => format!("|= {}", data_reg(rng)),
            4 => format!("+= #{}", rng.gen_range(0..32)),
            5 => format!("-= #{}", rng.gen_range(0..32)),
            6 => format!("= clrbit(#{})", rng.gen_range(0..bits)),
            _ => format!("= setbit(#{})", rng.gen_range(0..bits)),
        };
        pk.push(format!("{}(r6+#{}) {}", mn, off, rhs));
    }
    Block::one("BLK_memop", &pk)
}

// ---------------------------------------------------------------------
// New-value and .new predicate forms
// ---------------------------------------------------------------------

fn nv_producer(rng: &mut StdRng, dst: &str) -> String {
    let (a, b) = (data_reg(rng), data_reg(rng));
    match rng.gen_range(0..7) {
        0 => format!("{} = add({},{})", dst, a, b),
        1 => format!("{} = sub({},{})", dst, a, b),
        2 => format!("{} = and({},{})", dst, a, b),
        3 => format!("{} = or({},{})", dst, a, b),
        4 => format!("{} = xor({},{})", dst, a, b),
        5 => format!("{} = add({},#{})", dst, a, rng.gen_range(-128..128)),
        _ => format!("{} = asl({},#{})", dst, a, rng.gen_range(0..32)),
    }
}

#[allow(clippy::needless_late_init)] // the tag is chosen alongside each arm
fn new_value_block(rng: &mut StdRng, hvx: bool) -> Block {
    let nv = format!("r{}", rng.gen_range(0..6));
    let (mn, bytes) = [("memb", 1), ("memh", 2), ("memw", 4)][rng.gen_range(0..3)];
    let mut pk = vec![format!("r6 = ##mem_region+{}", region_off(rng, 1024))];
    let tag;
    match rng.gen_range(0..6) {
        0 => {
            // new-value store, base+offset
            let off = rng.gen_range(0..32) * bytes;
            pk.push(format!(
                "{} ; {}(r6+#{}) = {}.new",
                nv_producer(rng, &nv),
                mn,
                off,
                nv
            ));
            tag = "BLK_nvstore";
        }
        1 => {
            // new-value store, post-increment
            let inc = s4_scaled(rng, bytes);
            pk.push(format!(
                "{} ; {}(r6++#{}) = {}.new",
                nv_producer(rng, &nv),
                mn,
                inc,
                nv
            ));
            tag = "BLK_nvstore_pi";
        }
        2 => {
            // predicated new-value store
            let p = format!("p{}", rng.gen_range(0..4));
            let neg = if rng.gen_bool(0.5) { "!" } else { "" };
            pk.push(format!(
                "{} ; if ({}{}) {}(r6+#{}) = {}.new",
                nv_producer(rng, &nv),
                neg,
                p,
                mn,
                rng.gen_range(0..32) * bytes,
                nv
            ));
            tag = "BLK_nvstore_pred";
        }
        3 => {
            // load feeding a new-value store
            let off = rng.gen_range(0..16) * 4;
            pk.push(format!(
                "{} = memw(r6+#{}) ; {}(r6+#{}) = {}.new",
                nv,
                off,
                mn,
                64 + rng.gen_range(0..16) * bytes,
                nv
            ));
            tag = "BLK_nvstore_ld";
        }
        4 => {
            // `.new` predicate: compare feeding a predicated op
            let p = rng.gen_range(0..2);
            let neg = if rng.gen_bool(0.5) { "!" } else { "" };
            let cmp = ["eq", "gt", "gtu"][rng.gen_range(0..3usize)];
            let (a, b) = (data_reg(rng), data_reg(rng));
            let consumer = match rng.gen_range(0..3) {
                0 => format!(
                    "if ({}p{}.new) {} = add({},{})",
                    neg,
                    p,
                    data_reg(rng),
                    data_reg(rng),
                    data_reg(rng)
                ),
                1 => format!(
                    "if ({}p{}.new) {}(r6+#{}) = {}",
                    neg,
                    p,
                    mn,
                    rng.gen_range(0..32) * bytes,
                    data_reg(rng)
                ),
                _ => format!(
                    "if ({}p{}.new) {} = {}(r6+#{})",
                    neg,
                    p,
                    data_reg(rng),
                    ["memw", "memb"][rng.gen_range(0..2)],
                    rng.gen_range(0..16) * 4
                ),
            };
            pk.push(format!("p{} = cmp.{}({},{}) ; {}", p, cmp, a, b, consumer));
            tag = "BLK_pred_new";
        }
        _ => {
            // new-value compare-jump over one packet
            let id: u32 = rng.gen();
            let cmp = ["eq", "gt", "gtu"][rng.gen_range(0..3usize)];
            let neg = if rng.gen_bool(0.5) { "!" } else { "" };
            let hint = if rng.gen_bool(0.5) { "t" } else { "nt" };
            let rhs = if rng.gen_bool(0.5) {
                data_reg(rng)
            } else {
                format!("#{}", rng.gen_range(0..32))
            };
            pk.push(format!(
                "{} ; if ({}cmp.{}({}.new,{})) jump:{} .Lnv_{:x}",
                nv_producer(rng, &nv),
                neg,
                cmp,
                nv,
                rhs,
                hint,
                id
            ));
            let skipped = format!("{} = add({},#1)", data_reg(rng), data_reg(rng));
            return Block {
                tag: "BLK_nvjump".to_string(),
                lines: vec![join(&pk), join(&[skipped]), format!(".Lnv_{:x}:", id)],
            };
        }
    }
    let _ = hvx;
    Block::one(tag, &pk)
}

// ---------------------------------------------------------------------
// Control-register transfers
// ---------------------------------------------------------------------

fn ctrl_reg_block(rng: &mut StdRng) -> Block {
    let mut pk: Vec<String> = Vec::new();
    for _ in 0..rng.gen_range(1..=3) {
        match rng.gen_range(0..6) {
            0 => {
                // USR: flags/OVF and rounding mode only, no trap enables.
                let set = rng.gen::<u32>() & 0x00c0_003f;
                pk.push("r7 = usr".to_string());
                pk.push(format!("r8 = ##{:#x}", !0x00c0_003f_u32));
                pk.push("r7 = and(r7,r8)".to_string());
                pk.push(format!("r8 = ##{:#x}", set));
                pk.push("r7 = or(r7,r8)".to_string());
                pk.push("usr = r7".to_string());
                pk.push("r8 = usr".to_string());
            }
            1 => {
                pk.push(format!("r7 = ##{:#x}", rng.gen::<u32>()));
                pk.push("p3:0 = r7".to_string());
                pk.push("r8 = p3:0".to_string());
            }
            2 => {
                pk.push(format!("r7 = ##{:#x}", rng.gen::<u32>()));
                pk.push("ugp = r7".to_string());
                pk.push("r8 = ugp".to_string());
                pk.push("r9 = gp".to_string());
            }
            3 => {
                pk.push(format!("r7 = ##{:#x}", rng.gen::<u32>()));
                pk.push(format!("cs{} = r7", rng.gen_range(0..2)));
                pk.push(format!("r8 = cs{}", rng.gen_range(0..2)));
                pk.push(format!("m{} = r7", rng.gen_range(0..2)));
                pk.push(format!("r9 = m{}", rng.gen_range(0..2)));
            }
            4 => {
                // Only one operand of `combine` may be a constant-extended immediate.
                pk.push(format!(
                    "r9:8 = combine(##{:#x},#{})",
                    rng.gen::<u32>(),
                    rng.gen_range(-32..32)
                ));
                pk.push(
                    if rng.gen_bool(0.5) {
                        "c1:0 = r9:8"
                    } else {
                        "c3:2 = r9:8"
                    }
                    .to_string(),
                );
                pk.push("r9:8 = c1:0".to_string());
            }
            _ => {
                pk.push("r8 = pc".to_string());
            }
        }
    }
    Block::one("BLK_ctrl_regs", &pk)
}

// ---------------------------------------------------------------------
// Atomics and cache operations
// ---------------------------------------------------------------------

fn atomic_block(rng: &mut StdRng) -> Block {
    // 8-byte aligned; dczeroa zeroes the 32-byte line containing the address.
    let mut pk = vec![format!("r6 = ##mem_region+{}", region_off(rng, 1024) & !31)];
    for _ in 0..rng.gen_range(1..=3) {
        let p = rng.gen_range(0..4);
        match rng.gen_range(0..6) {
            0 => {
                // Matched load-locked / store-conditional.
                let d = data_reg(rng);
                pk.push(format!("{} = memw_locked(r6)", d));
                pk.push(format!("{} = add({},#{})", d, d, rng.gen_range(1..8)));
                pk.push(format!("memw_locked(r6,p{}) = {}", p, d));
            }
            1 => {
                pk.push("r9:8 = memd_locked(r6)".to_string());
                pk.push("r9:8 = add(r9:8,r9:8)".to_string());
                pk.push(format!("memd_locked(r6,p{}) = r9:8", p));
            }
            2 => {
                // Store-conditional without a prior load-locked.
                pk.push(format!("memw_locked(r6,p{}) = {}", p, data_reg(rng)));
            }
            3 => pk.push("dczeroa(r6)".to_string()),
            4 => pk.push(format!("dcfetch(r6+#{})", rng.gen_range(0..8) * 8)),
            _ => pk.push("dccleana(r6)".to_string()),
        }
    }
    Block::one("BLK_atomics", &pk)
}

// ---------------------------------------------------------------------
// HVX memory forms
// ---------------------------------------------------------------------

fn vreg(rng: &mut StdRng) -> String {
    format!("v{}", rng.gen_range(0..28))
}

#[allow(clippy::needless_late_init)] // the tag is chosen alongside each arm
fn hvx_mem_block(rng: &mut StdRng) -> Block {
    // r6 -> middle of hvx_mem_region, 128-byte aligned, +-8 vectors of room.
    let vec_off = rng.gen_range(0..64) * 128;
    let mut pk = vec![format!("r6 = ##hvx_mem_region+{}", 4096 + vec_off)];
    let (a, mut b, c) = (vreg(rng), vreg(rng), vreg(rng));
    // A packet may not write the same vector register twice.
    while b == a {
        b = vreg(rng);
    }
    let alu = [
        "vadd({0}.w,{1}.w)",
        "vsub({0}.w,{1}.w)",
        "vmax({0}.w,{1}.w)",
        "vavg({0}.w,{1}.w)",
    ][rng.gen_range(0..4)];
    let off = rng.gen_range(-8..8);
    let tag;
    match rng.gen_range(0..8) {
        0 => {
            // .cur: loaded value visible to the consumer in the same packet
            let consumer = alu.replace("{0}", &a).replace("{1}", &c);
            pk.push(format!(
                "{}.cur = vmem(r6+#{}) ; {}.w = {}",
                a, off, b, consumer
            ));
            tag = "BLK_hvx_cur";
        }
        1 => {
            // .tmp: loaded value is consumed but not written back
            let consumer = alu.replace("{0}", &a).replace("{1}", &c);
            pk.push(format!(
                "{}.tmp = vmem(r6+#{}) ; {}.w = {}",
                a, off, b, consumer
            ));
            tag = "BLK_hvx_tmp";
        }
        2 => {
            // new-value vector store
            let consumer = alu.replace("{0}", &b).replace("{1}", &c);
            pk.push(format!(
                "{}.w = {} ; vmem(r6+#{}) = {}.new",
                a, consumer, off, a
            ));
            tag = "BLK_hvx_nvstore";
        }
        3 => {
            // unaligned load/store at an arbitrary byte address
            pk.push(format!("r6 = add(r6,#{})", rng.gen_range(0..256)));
            pk.push(format!("{} = vmemu(r6)", a));
            pk.push(format!("r6 = add(r6,#{})", rng.gen_range(0..128)));
            pk.push(format!("vmemu(r6+#0) = {}", b));
            tag = "BLK_hvx_vmemu";
        }
        4 => {
            // predicated vector stores/loads
            let neg = if rng.gen_bool(0.5) { "!" } else { "" };
            if rng.gen_bool(0.5) {
                pk.push(format!(
                    "if ({}p{}) vmem(r6+#{}) = {}",
                    neg,
                    rng.gen_range(0..4),
                    off,
                    a
                ));
            } else {
                pk.push(format!(
                    "if ({}q{}) vmem(r6+#{}) = {}",
                    neg,
                    rng.gen_range(0..4),
                    off,
                    a
                ));
            }
            pk.push(format!(
                "if ({}p{}) {} = vmem(r6+#{})",
                neg,
                rng.gen_range(0..4),
                b,
                off
            ));
            tag = "BLK_hvx_pred";
        }
        5 => {
            // post-increment forms
            pk.push(format!("{} = vmem(r6++#{})", a, rng.gen_range(-4..4)));
            pk.push(format!("vmem(r6++#{}) = {}", rng.gen_range(-4..4), b));
            let consumer = alu.replace("{0}", &a).replace("{1}", &c);
            pk.push(format!("{}.cur = vmem(r6++#1) ; {}.w = {}", a, b, consumer));
            tag = "BLK_hvx_pi";
        }
        6 => {
            // vmem with a misaligned address: the low bits are ignored
            pk.push(format!("r6 = add(r6,#{})", rng.gen_range(1..128)));
            pk.push(format!("{} = vmem(r6+#0)", a));
            pk.push(format!("vmem(r6+#1) = {}", b));
            tag = "BLK_hvx_vmem_unaligned";
        }
        _ => {
            // non-temporal hints
            pk.push(format!("{} = vmem(r6+#{}):nt", a, off));
            pk.push(format!("vmem(r6+#{}):nt = {}", off, b));
            tag = "BLK_hvx_nt";
        }
    }
    Block::one(tag, &pk)
}

// ---------------------------------------------------------------------
// Faults
// ---------------------------------------------------------------------

#[allow(clippy::needless_late_init)] // the tag is chosen alongside each arm
fn fault_block(rng: &mut StdRng, hvx: bool) -> Block {
    let mut pk = vec![format!("r6 = ##mem_region+{}", region_off(rng, 1024))];
    let tag;
    // Gather/scatter outside VTCM raises "Coprocessor VMEM address error".
    let kind = if hvx {
        rng.gen_range(0..4)
    } else {
        rng.gen_range(0..2)
    };
    match kind {
        0 => {
            let (mn, bytes) = [("memh", 2), ("memw", 4), ("memd", 8)][rng.gen_range(0..3)];
            let mis = rng.gen_range(1..bytes);
            pk.push(format!("r6 = add(r6,#{})", mis));
            let d = if bytes == 8 {
                "r9:8".to_string()
            } else {
                data_reg(rng)
            };
            pk.push(format!("{} = {}(r6+#0)", d, mn));
            tag = "BLK_fault_misaligned_load";
        }
        1 => {
            let (mn, bytes) = [("memh", 2), ("memw", 4), ("memd", 8)][rng.gen_range(0..3)];
            let mis = rng.gen_range(1..bytes);
            pk.push(format!("r6 = add(r6,#{})", mis));
            let s = if bytes == 8 {
                "r9:8".to_string()
            } else {
                data_reg(rng)
            };
            pk.push(format!("{}(r6+#0) = {}", mn, s));
            tag = "BLK_fault_misaligned_store";
        }
        2 => {
            // gather outside VTCM
            pk[0] = "r6 = ##hvx_mem_region+4096".to_string();
            pk.push("r7 = ##0x03fc".to_string());
            pk.push("v31 = vsplat(r7)".to_string());
            pk.push(format!("v30 = vand({},v31)", vreg(rng)));
            pk.push("r7 = #1023".to_string());
            pk.push("m0 = r7".to_string());
            pk.push("vtmp.w = vgather(r6,m0,v30.w).w ; vmem(r6+#0) = vtmp.new".to_string());
            tag = "BLK_fault_gather_non_vtcm";
        }
        _ => {
            // scatter outside VTCM
            pk[0] = "r6 = ##hvx_mem_region+4096".to_string();
            pk.push("r7 = ##0x03fc".to_string());
            pk.push("v31 = vsplat(r7)".to_string());
            pk.push(format!("v30 = vand({},v31)", vreg(rng)));
            pk.push("r7 = #1023".to_string());
            pk.push("m0 = r7".to_string());
            pk.push(format!("vscatter(r6,m0,v30.w).w = {}", vreg(rng)));
            pk.push("vmem(r6+#0):scatter_release".to_string());
            tag = "BLK_fault_scatter_non_vtcm";
        }
    }
    Block::one(tag, &pk)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;

    #[test]
    fn blocks_are_deterministic_and_wellformed() {
        for kind in [
            BlockKind::AddrModes,
            BlockKind::NewValue,
            BlockKind::CtrlRegs,
            BlockKind::Atomics,
            BlockKind::HvxMemForms,
            BlockKind::Faults,
            BlockKind::Hmx,
            BlockKind::HlxMem,
            BlockKind::Dma(12),
            BlockKind::DmaExt(12),
        ] {
            for seed in 0..200 {
                let a = gen_block(kind, &mut StdRng::seed_from_u64(seed), true);
                let b = gen_block(kind, &mut StdRng::seed_from_u64(seed), true);
                assert_eq!(a.lines, b.lines);
                assert!(a.lines[0].trim_start().starts_with('{'), "{:?}", a.lines);
                assert!(!a.tag.is_empty());
                let text = a.lines.join("\n");
                assert_eq!(
                    text.matches('{').count(),
                    text.matches('}').count(),
                    "{}",
                    text
                );
            }
        }
    }

    #[test]
    fn bit_reverse_blocks_stay_aligned_and_in_window() {
        // Every pointer value the block can reach must keep the top
        // log2(size) bits of its 16-bit window clear (see `bit_reverse`).
        let mut rng = StdRng::seed_from_u64(7);
        for _ in 0..3000 {
            let b = bit_reverse(&mut rng);
            let text = &b.lines[0];
            let num = |after: &str| -> u32 {
                let rest = text.split(after).nth(1).unwrap();
                let end = rest
                    .find(|c: char| !c.is_ascii_alphanumeric())
                    .unwrap_or(rest.len());
                let tok = &rest[..end];
                match tok.strip_prefix("0x") {
                    Some(h) => u32::from_str_radix(h, 16).unwrap(),
                    None => tok.parse().unwrap(),
                }
            };
            let base = num("mem_region+");
            let m = num("r7 = ##");
            let ops = text.matches(":brev").count() as u32;
            let size: u32 = b.tag.rsplit('_').next().unwrap().parse().unwrap();
            let cap = 0x1_0000u32 >> size.trailing_zeros();
            assert!(
                base + ops * m < cap,
                "{} reaches {:#x}",
                text,
                base + ops * m
            );
        }
    }

    #[test]
    fn region_offsets_are_aligned_and_in_bounds() {
        let mut rng = StdRng::seed_from_u64(1);
        for _ in 0..2000 {
            let o = region_off(&mut rng, 1024);
            assert_eq!(o % 8, 0);
            assert!((1024..=MEM_SIZE - 1024).contains(&o));
        }
    }

    #[test]
    fn parse_kinds() {
        assert_eq!(BlockKind::parse("faults"), Some(BlockKind::Faults));
        assert_eq!(BlockKind::parse("nope"), None);
    }
}

use anyhow::{Context, Result};
use askama::Template;
use hex_instset::database::InstructionDb;
use hex_instset::filter::{AttributeFilter, Filter};
use hex_packet::synthesizer::{Packet, PacketSynthesizer, SynthConfig};
use rand::prelude::*;
use rand::rngs::StdRng;
use rand::SeedableRng;

use crate::blocks::BlockKind;
use crate::control_flow::{self, CfOptions};
use crate::recipe::Recipe;

/// Values that exercise boundary conditions: sign extension edges, carry
/// propagation, saturation limits, power-of-two boundaries, and mixed
/// byte patterns.
const INTERESTING_VALUES: &[u32] = &[
    0x0000_0000, // zero
    0x0000_0001, // one
    0x0000_0010, // small power of 2
    0x0000_0020, // 32
    0x0000_0040, // 64
    0x0000_007f, // max signed i8
    0x0000_0080, // min unsigned > i8, i8 sign bit
    0x0000_00ff, // max u8
    0x0000_0100, // u8 overflow
    0x0000_0200, // 512
    0x0000_0400, // 1024
    0x0000_1000, // 4096
    0x0000_7fff, // max signed i16
    0x0000_8000, // min unsigned > i16, i16 sign bit
    0x0000_ffff, // max u16
    0x0001_0000, // u16 overflow
    0x05ff_ff05, // mixed byte pattern
    0x7fff_ffff, // max signed i32
    0x8000_0000, // min signed i32 / i32 sign bit
    0xfa00_00fa, // mixed byte pattern
    0xffff_7fff, // ~0x8000
    0xffff_8000, // sign-extend of -32768
    0xffff_ff7f, // ~0x80
    0xffff_ff80, // sign-extend of -128
    0xffff_ffff, // -1 / all ones
];

/// A register initialization entry for the template.
struct InitReg {
    num: usize,
    hex: String,
}

/// A memory region whose checksum is recorded at every checkpoint.
struct CrcRegion {
    /// Symbol or literal address of the region start.
    sym: String,
    /// Length in double-words.
    dwords: usize,
    /// Index into `mem_crc` (two words per slot).
    slot: usize,
}

/// Base address of VTCM on the machines under test (`V81QA_1`).
const VTCM_BASE: u32 = 0xd900_0000;
/// Bytes of VTCM the gather/scatter blocks use.
const VTCM_WINDOW: usize = 1024;
/// HLX loads and stores only reach VTCM (hexagon-sim raises exception 0x26
/// anywhere else). Initial values of L0-L14 (2 KiB each) ...
const VTCM_HLX_INIT: u32 = VTCM_BASE + 0x1_0000;
/// ... and the copy `hlx_dump_all` makes of them at every checkpoint,
/// followed by the scratch area of the `hlx_mem` blocks.
const VTCM_HLX_DUMP: u32 = crate::hlx::VTCM_HLX_DUMP;
/// Checksum words `hlx_dump_all` writes after `mem_crc`: one for each 2 KiB
/// block of the dump area (15 registers and eight scratch vectors). The
/// harness reports them as `thr0`..`thr22`.
pub const HLX_CRC_WORDS: usize = 23;

/// Checksum words of `mem_crc`: two for each of the five regions (main
/// memory, HVX memory, gather/scatter VTCM, HMX window, DMA area).
pub const CRC_WORDS: usize = 10;

/// The seed data of the HMX window as `.word` lines (empty without HMX).
fn hmx_data(recipe: &Recipe) -> String {
    if !recipe.hmx {
        return String::new();
    }
    let mut rng = StdRng::seed_from_u64(recipe.seed ^ 0x0068_6d78_696d_6167);
    let words = crate::hmx::image_words(&mut rng);
    words
        .chunks(8)
        .map(|c| {
            let w: Vec<String> = c.iter().map(|w| format!("{:#x}", w)).collect();
            format!("    .word {}\n", w.join(","))
        })
        .collect()
}

/// The DMA engine version of the recipe's core if the recipe asks for a
/// `dma` or `dma_ext` block family, else 0.
fn dma_version(recipe: &Recipe) -> u32 {
    if recipe
        .synth
        .blocks
        .iter()
        .any(|b| b == "dma" || b == "dma_ext")
    {
        crate::dma::version_for_isa(&recipe.isa_version)
    } else {
        0
    }
}

/// The DMA data area as assembly: a source pattern, zeroed descriptor
/// slots and gather list, and a destination holding the sentinel.
fn dma_data(recipe: &Recipe) -> String {
    if dma_version(recipe) == 0 {
        return String::new();
    }
    let seed = StdRng::seed_from_u64(recipe.seed ^ 0x0064_6d61_6172_6561).gen::<u32>() | 1;
    let sentinel = u32::from(crate::dma::SENTINEL) * 0x0101_0101;
    format!(
        ".balign 4096\n.globl {area}\n{area}:\n    .set lcg4, {seed:#x}\n    .rept {src}\n    .word lcg4\n    .set lcg4, (lcg4 * 1664525 + 1013904223) & 0xffffffff\n    .endr\n    .space 0x1000\n    .rept {dst}\n    .word {sentinel:#x}\n    .endr\n",
        area = crate::dma::AREA,
        seed = seed,
        src = crate::dma::SRC_SIZE / 4,
        dst = (crate::dma::AREA_SIZE as u32 - 0x3000) / 4,
        sentinel = sentinel,
    )
}

/// Words after `mem_crc` the harness reads for `recipe`.
pub fn extra_words_for(recipe: &Recipe) -> usize {
    if recipe.threads > 1 {
        (recipe.threads - 1) * THREAD_DUMP_WORDS + 1
    } else if recipe.hlx {
        HLX_CRC_WORDS
    } else {
        0
    }
}

/// The askama template for the generated assembly program.
///
/// The template file lives at `hex-prog/templates/test_program.S` and looks
/// like readable Hexagon assembly with Jinja2-style tags for the dynamic parts.
#[derive(Template)]
#[template(path = "test_program.S", escape = "none")]
struct TestProgramTemplate<'a> {
    init_regs: Vec<InitReg>,
    num_iterations: usize,
    hvx: bool,
    hlx: bool,
    hmx: bool,
    /// Seed of the LCG that fills the initial L registers.
    hlx_seed: u32,
    /// HMX window: seed data (`.word` lines), its size and the size of the
    /// zeroed rest in double-words, and the window's address.
    hmx_data: String,
    /// The DMA area (empty without the `dma` blocks).
    dma_data: String,
    hmx_image_dwords: usize,
    hmx_zero_dwords: usize,
    hmx_base: String,
    hlx_crc_words: usize,
    crc_words: usize,
    hlx_init_addr: String,
    hlx_dump_addr: String,
    hvx_mem: bool,
    framed: bool,
    crc_regions: Vec<CrcRegion>,
    /// Number of dwords of VTCM to seed in `init` (0: none).
    vtcm_window: usize,
    vtcm_base: String,
    packets: &'a [String],
    functions: &'a [String],
    threads: usize,
    thread_packets: Vec<String>,
    thread_init: Vec<ThreadInit>,
    /// Bitmask of started threads, for `thread_join`.
    thread_mask: u32,
    /// Register dump code at the checkpoint and its data (empty when the
    /// debugger reads the registers).
    dump_code: String,
    dump_data: String,
    /// Restoring an archived state (see [`crate::state`]): code that runs
    /// before the general registers are loaded, its data, and whether it
    /// sets the predicates.
    state_code: String,
    state_data: String,
    state_preds: bool,
    /// The state restores the vector registers.
    state_vecs: bool,
}

/// Initial register values of one extra thread (r0-r27).
struct ThreadInit {
    words: Vec<u32>,
}

/// Words one thread writes to `thread_dump`: r0-r27, p3:0, usr, and padding.
pub const THREAD_DUMP_WORDS: usize = 32;

/// Generate initial values for `count` registers using a mix of interesting
/// edge-case values and random values. Roughly half the registers get an
/// interesting value, the other half get a random 32-bit value.
fn gen_init_values(rng: &mut StdRng, count: usize) -> Vec<InitReg> {
    (0..count)
        .map(|num| {
            let val = if rng.gen_bool(0.5) {
                INTERESTING_VALUES[rng.gen_range(0..INTERESTING_VALUES.len())]
            } else {
                rng.gen::<u32>()
            };
            InitReg {
                num,
                hex: format!("{:08x}", val),
            }
        })
        .collect()
}

/// Checks synthesized packets with the assembler: given one assembly line per
/// packet, returns whether each is accepted.
pub type PacketValidator<'a> = dyn Fn(&[String]) -> Vec<bool> + 'a;

/// Metadata for a single generated instruction.
#[derive(Debug, Clone)]
pub struct GeneratedInstruction {
    /// Instruction name, e.g. "A2_add".
    pub name: String,
    /// Instruction type, e.g. "TypeALU32_3op".
    pub itype: String,
    /// Fully resolved assembly text, e.g. "r0 = add(r1,r2)".
    pub asm_text: String,
}

/// Result of program generation including assembly and instruction metadata.
pub struct GeneratedProgram {
    /// The complete assembly program text.
    pub assembly: String,
    /// Metadata for each instruction word generated in the steps function.
    pub instructions: Vec<GeneratedInstruction>,
    /// Names of all synthesizable candidate instructions.
    pub candidate_names: Vec<String>,
    /// Words after `mem_crc` the harness reads as well (thread register
    /// dumps and the shared counter); 0 for single-threaded programs.
    pub extra_words: usize,
}

/// Packet lines, block lines, instruction metadata and candidate names for a
/// synthesized `steps` body.
type SynthesizedBody = (
    Vec<String>,
    Vec<String>,
    Vec<GeneratedInstruction>,
    Vec<String>,
);

/// Build the packet synthesizer configuration for `recipe`.
///
/// Public so tools (such as the packet-validity probe) can build exactly the
/// synthesizer a recipe uses.
pub fn synth_config_for(recipe: &Recipe) -> SynthConfig {
    // Build skip_terms and exclude_filters. When any memory class is
    // enabled, remove "mem" from skip terms and instead whitelist only
    // safe base+offset forms by excluding everything else.
    let synth = &recipe.synth;
    let any_mem = synth.allow_mem_ops || synth.allow_hvx_mem_ops;
    let skip_terms: Vec<String> = if any_mem {
        recipe
            .filters
            .skip_terms
            .iter()
            .filter(|t| t.to_lowercase() != "mem")
            .cloned()
            .collect()
    } else {
        recipe.filters.skip_terms.clone()
    };
    let mut exclude_filters = recipe.filters.exclude.clone();
    let is_cvi = || Filter::ByAttribute(AttributeFilter::IsCvi(true));
    let touches_mem = || {
        Filter::Or(vec![
            Filter::ByAttribute(AttributeFilter::MayLoad(true)),
            Filter::ByAttribute(AttributeFilter::MayStore(true)),
        ])
    };
    let name = |s: &str| Filter::ByNameContains(s.to_string());
    if any_mem {
        // Scalar memory: only when enabled, and only `_io` forms. This
        // excludes absolute, auto-increment, register-offset, memops
        // (read-modify-write) and locked/cache operations.
        let scalar_mem = Filter::And(vec![Filter::Not(Box::new(is_cvi())), touches_mem()]);
        if synth.allow_mem_ops {
            exclude_filters.push(Filter::And(vec![
                scalar_mem,
                Filter::Or(vec![Filter::Not(Box::new(name("_io"))), name("memop")]),
            ]));
        } else {
            exclude_filters.push(scalar_mem);
        }
        // HVX memory: only when enabled, and only base+immediate forms
        // that neither produce/consume temporaries nor scatter/gather.
        let hvx_mem = Filter::And(vec![is_cvi(), touches_mem()]);
        if synth.allow_hvx_mem_ops {
            exclude_filters.push(Filter::And(vec![
                hvx_mem,
                Filter::Or(vec![
                    Filter::Not(Box::new(name("_ai"))),
                    name("cur"),
                    name("tmp"),
                    name("scatter"),
                    name("gather"),
                    name("new"),
                ]),
            ]));
        } else {
            exclude_filters.push(hvx_mem);
        }
    }

    SynthConfig {
        max_packet_size: recipe.synth.max_packet_size,
        allow_predicated: true,
        allow_predicated_new: recipe.synth.allow_predicated_new,
        allow_new_value: recipe.synth.allow_new_value,
        max_cvi_per_packet: if recipe.hvx {
            recipe.synth.max_cvi_per_packet
        } else {
            0
        },
        skip_terms,
        exclude_filters,
        include_filter: recipe.filters.include.clone(),
        blocked_features: recipe.filters.blocked_features.clone(),
        allow_mem_ops: recipe.synth.allow_mem_ops,
        allow_hvx_mem_ops: recipe.synth.allow_hvx_mem_ops,
        extra_reserved_regs: if recipe.synth.allow_sw_loops {
            vec![control_flow::SW_LOOP_COUNTER]
        } else {
            Vec::new()
        },
        mem_region_size: 65536,
        hit_counts: recipe.hit_counts.clone(),
    }
}

/// Generates a complete assembly test program from a recipe.
pub struct ProgramGenerator<'a> {
    db: &'a InstructionDb,
}

impl<'a> ProgramGenerator<'a> {
    pub fn new(db: &'a InstructionDb) -> Self {
        Self { db }
    }

    /// Generate a complete assembly program with instruction metadata.
    pub fn generate(&self, recipe: &Recipe) -> Result<GeneratedProgram> {
        self.generate_validated(recipe, None)
    }

    /// Like [`generate`](Self::generate), but every synthesized packet is
    /// checked with `validator` (one verdict per packet line, `true` =
    /// accepted by the assembler). Rejected packets are re-synthesized.
    ///
    /// Packet legality for HVX depends on execution-unit usage of the
    /// specific instruction, which the synthesizer's type-level rules only
    /// approximate; the assembler is the authority.
    pub fn generate_validated(
        &self,
        recipe: &Recipe,
        validator: Option<&PacketValidator<'_>>,
    ) -> Result<GeneratedProgram> {
        let mut rng = StdRng::seed_from_u64(recipe.seed);

        // Generate init register values. r26 (HVX base) is only overwritten
        // by `init` when HVX memory is enabled; r27/r28 always are.
        let hvx_mem = recipe.hvx && recipe.synth.allow_hvx_mem_ops;
        let mut init_regs = gen_init_values(&mut rng, if hvx_mem { 26 } else { 27 });

        // Archived state: one of the recipe's, picked by the seed from an RNG
        // of its own so that programs without states are unchanged.
        let state = if recipe.states.is_empty() {
            None
        } else {
            let mut srng = StdRng::seed_from_u64(recipe.seed ^ 0x0073_7461_7465_7321);
            Some(&recipe.states[srng.gen_range(0..recipe.states.len())])
        };
        let mode = state.map(|s| recipe.state_mode.unwrap_or(s.mode));
        if mode.is_some_and(|m| m != crate::state::Mode::Supervisor) && recipe.threads > 1 {
            anyhow::bail!("threads > 1 needs a supervisor-mode state");
        }
        let state_vecs = state.is_some_and(|s| s.restores_vectors(recipe.hvx));
        let (state_code, state_data, state_preds) = match (state, mode) {
            (Some(s), Some(m)) => {
                for r in &mut init_regs {
                    if let Some(v) = s.gpr(r.num) {
                        r.hex = format!("{:08x}", v);
                    }
                }
                (
                    s.restore_code(recipe.hvx, m),
                    s.data(recipe.hvx),
                    s.has_predicates(),
                )
            }
            _ => (String::new(), String::new(), false),
        };

        // Synthesize packets and collect metadata
        let (packets, functions, instructions, candidate_names) =
            self.synthesize_packets(recipe, &mut rng, validator)?;

        // Regions to checksum at each checkpoint.
        let mut crc_regions = vec![CrcRegion {
            sym: "mem_region".to_string(),
            dwords: 65536 / 8,
            slot: 0,
        }];
        if recipe.hvx {
            crc_regions.push(CrcRegion {
                sym: "hvx_mem_region".to_string(),
                dwords: 65536 * 4 / 8,
                slot: 1,
            });
        }
        if recipe.hmx {
            crc_regions.push(CrcRegion {
                sym: format!("{:#x}", recipe.vtcm_base + crate::hmx::HMX_OFFSET),
                dwords: crate::hmx::HMX_SIZE / 8,
                slot: 3,
            });
        }
        if dma_version(recipe) > 0 {
            crc_regions.push(CrcRegion {
                sym: crate::dma::AREA.to_string(),
                dwords: crate::dma::AREA_SIZE / 8,
                slot: 4,
            });
        }
        if recipe.hvx && recipe.synth.allow_hvx_gather_scatter {
            crc_regions.push(CrcRegion {
                sym: format!("{:#x}", VTCM_BASE),
                dwords: VTCM_WINDOW / 8,
                slot: 2,
            });
        }

        // Extra hardware threads: their own register-only code and initial
        // registers, from an independent RNG so single-threaded programs
        // are unchanged.
        let mut thread_packets = Vec::new();
        let mut thread_init = Vec::new();
        let mut instructions = instructions;
        if recipe.threads > 1 {
            if recipe.hvx {
                anyhow::bail!("threads > 1 is not supported together with hvx");
            }
            let mut trng = StdRng::seed_from_u64(recipe.seed ^ 0x0074_6872_6561_6473);
            let mut trecipe = recipe.clone();
            trecipe.synth.allow_mem_ops = false;
            trecipe.synth.allow_hvx_mem_ops = false;
            trecipe.synth.allow_control_flow = false;
            trecipe.synth.allow_hw_loops = false;
            trecipe.synth.allow_sw_loops = false;
            trecipe.synth.allow_calls = false;
            trecipe.synth.allow_hvx_gather_scatter = false;
            trecipe.synth.blocks.clear();
            let synth = PacketSynthesizer::new(self.db, synth_config_for(&trecipe));
            if synth.candidates().is_empty() {
                anyhow::bail!("No candidate instructions for the extra threads");
            }
            for _ in 0..recipe.num_packets {
                let p = synth.synthesize_packet(&mut trng)?;
                thread_packets.push(p.to_asm());
                for ci in &p.insns {
                    instructions.push(GeneratedInstruction {
                        name: ci.def.name.clone(),
                        itype: ci.def.itype.clone(),
                        asm_text: ci.asm_text.clone(),
                    });
                }
            }
            for _ in 1..recipe.threads {
                thread_init.push(ThreadInit {
                    words: gen_init_values(&mut trng, 28)
                        .iter()
                        .map(|r| u32::from_str_radix(&r.hex, 16).unwrap())
                        .collect(),
                });
            }
        }
        let extra_words = extra_words_for(recipe);

        let crc_bytes = 4 * CRC_WORDS + 4 * extra_words;
        let (dump_code, dump_data) = if recipe.direct_dump {
            (
                crate::dump::checkpoint_code(recipe.hvx, crc_bytes),
                crate::dump::data(recipe.hvx, crc_bytes),
            )
        } else {
            (String::new(), String::new())
        };

        // Render the assembly template
        let template = TestProgramTemplate {
            init_regs,
            num_iterations: recipe.num_iterations,
            hvx: recipe.hvx,
            hlx: recipe.hlx,
            hmx: recipe.hmx,
            hlx_crc_words: HLX_CRC_WORDS,
            crc_words: CRC_WORDS,
            hmx_data: hmx_data(recipe),
            dma_data: dma_data(recipe),
            hmx_image_dwords: crate::hmx::IMAGE_BYTES / 8,
            hmx_zero_dwords: (crate::hmx::HMX_SIZE - crate::hmx::IMAGE_BYTES) / 8,
            hmx_base: format!("{:#x}", recipe.vtcm_base + crate::hmx::HMX_OFFSET),
            hlx_init_addr: format!("{:#x}", VTCM_HLX_INIT),
            hlx_dump_addr: format!("{:#x}", VTCM_HLX_DUMP),
            hlx_seed: StdRng::seed_from_u64(recipe.seed ^ 0x0068_6c78_696e_6974).gen(),
            hvx_mem,
            framed: recipe.synth.allow_calls,
            crc_regions,
            vtcm_window: if recipe.hvx && recipe.synth.allow_hvx_gather_scatter {
                VTCM_WINDOW / 8
            } else {
                0
            },
            vtcm_base: format!("{:#x}", VTCM_BASE),
            packets: &packets,
            functions: &functions,
            threads: recipe.threads,
            thread_packets,
            thread_init,
            thread_mask: (1u32 << recipe.threads) - 2,
            dump_code,
            dump_data,
            state_code,
            state_data,
            state_preds,
            state_vecs,
        };

        let assembly = template
            .render()
            .context("Failed to render assembly template")?;

        Ok(GeneratedProgram {
            assembly,
            instructions,
            candidate_names,
            extra_words,
        })
    }

    /// Synthesize all packets for the steps function.
    ///
    /// Returns (packet_asm_lines, instruction_metadata, candidate_names).
    fn synthesize_packets(
        &self,
        recipe: &Recipe,
        rng: &mut StdRng,
        validator: Option<&PacketValidator<'_>>,
    ) -> Result<SynthesizedBody> {
        let config = synth_config_for(recipe);

        let synth = PacketSynthesizer::new(self.db, config);

        if synth.candidates().is_empty() {
            anyhow::bail!("No candidate instructions after filtering");
        }

        let candidate_names: Vec<String> =
            synth.candidates().iter().map(|c| c.name.clone()).collect();

        // Function bodies are not validated packet by packet, so keep them
        // to the always-legal single-HVX-instruction packets.
        let fn_synth = {
            let mut c = synth_config_for(recipe);
            c.max_cvi_per_packet = c.max_cvi_per_packet.min(1);
            PacketSynthesizer::new(self.db, c)
        };

        let mut synthesized = Vec::with_capacity(recipe.num_packets);
        for _ in 0..recipe.num_packets {
            synthesized.push(synth.synthesize_packet(rng)?);
        }

        // Re-synthesize packets the assembler rejects. Only needed when more
        // than one HVX instruction may share a packet, or for HLX, whose
        // instructions mostly need the same slot.
        if let Some(validate) = validator {
            if recipe.hlx || (recipe.hvx && recipe.synth.max_cvi_per_packet > 1) {
                for _round in 0..40 {
                    let asm: Vec<String> = synthesized.iter().map(|p| p.to_asm()).collect();
                    let ok = validate(&asm);
                    if ok.iter().all(|&b| b) {
                        break;
                    }
                    for (i, good) in ok.iter().enumerate() {
                        if !good {
                            synthesized[i] = synth.synthesize_packet(rng)?;
                        }
                    }
                }
                // Anything still rejected becomes a nop rather than a build failure.
                let asm: Vec<String> = synthesized.iter().map(|p| p.to_asm()).collect();
                let ok = validate(&asm);
                for (i, good) in ok.iter().enumerate() {
                    if !good {
                        synthesized[i] = Packet { insns: Vec::new() };
                    }
                }
            }
        }

        let mut packets: Vec<String> = Vec::with_capacity(recipe.num_packets);
        let mut instructions = Vec::new();
        for packet in &synthesized {
            if packet.insns.is_empty() {
                packets.push("    { nop }".to_string());
                continue;
            }
            packets.push(packet.to_asm());
            for ci in &packet.insns {
                instructions.push(GeneratedInstruction {
                    name: ci.def.name.clone(),
                    itype: ci.def.itype.clone(),
                    asm_text: ci.asm_text.clone(),
                });
            }
        }

        let mut block_kinds = Vec::new();
        // `-hmx:NAME` entries switch off features of the `hmx_all` family.
        let mut hmx_off = 0u64;
        for name in recipe
            .synth
            .blocks
            .iter()
            .filter_map(|b| b.strip_prefix("-hmx:"))
        {
            hmx_off |= crate::hmx_ext::feature_bit(name)
                .with_context(|| format!("unknown HMX feature '{}'", name))?;
        }
        for b in recipe
            .synth
            .blocks
            .iter()
            .filter(|b| !b.starts_with("-hmx:"))
        {
            let kind =
                BlockKind::parse(b).with_context(|| format!("unknown block family '{}'", b))?;
            // HVX families need HVX data; ignore them in scalar recipes.
            if matches!(kind, BlockKind::HvxMemForms) && !recipe.hvx {
                continue;
            }
            // HMX blocks need the unit enabled and their VTCM window set up.
            if matches!(kind, BlockKind::Hmx) && !recipe.hmx {
                continue;
            }
            if matches!(kind, BlockKind::HmxAll { .. }) && !recipe.hmx {
                continue;
            }
            if matches!(kind, BlockKind::HlxMem) && !recipe.hlx {
                continue;
            }
            // DMA blocks depend on the core's DMA version; cores without
            // user DMA get none.
            let kind = match kind {
                BlockKind::Dma(_) => match dma_version(recipe) {
                    0 => continue,
                    v => BlockKind::Dma(v),
                },
                BlockKind::DmaExt(_) => match dma_version(recipe) {
                    v if crate::dma::has_ext(v) => BlockKind::DmaExt(v),
                    _ => continue,
                },
                BlockKind::HmxAll { .. } => BlockKind::HmxAll {
                    arch: recipe
                        .isa_version
                        .trim_start_matches('v')
                        .parse()
                        .context("ISA version for hmx_all")?,
                    off: hmx_off,
                    base: recipe.vtcm_base + crate::hmx::HMX_OFFSET,
                },
                k => k,
            };
            block_kinds.push(kind);
        }
        let cf = CfOptions {
            forward: recipe.synth.allow_control_flow,
            hw_loops: recipe.synth.allow_hw_loops,
            sw_loops: recipe.synth.allow_sw_loops,
            calls: recipe.synth.allow_calls,
            hvx_gather_scatter: recipe.hvx && recipe.synth.allow_hvx_gather_scatter,
            blocks: block_kinds,
            hvx: recipe.hvx,
        };
        let mut functions = Vec::new();
        if cf.any() {
            // Instructions in generated function bodies count for coverage too.
            let fn_insns: std::cell::RefCell<Vec<GeneratedInstruction>> = Default::default();
            let fn_err: std::cell::RefCell<Option<anyhow::Error>> = Default::default();
            let out = control_flow::apply(packets, &cf, rng, &mut |rng| {
                let packet = match fn_synth.synthesize_packet(rng) {
                    Ok(p) => p,
                    Err(e) => {
                        fn_err.borrow_mut().get_or_insert(e);
                        return "    { nop }".to_string();
                    }
                };
                fn_insns
                    .borrow_mut()
                    .extend(packet.insns.iter().map(|ci| GeneratedInstruction {
                        name: ci.def.name.clone(),
                        itype: ci.def.itype.clone(),
                        asm_text: ci.asm_text.clone(),
                    }));
                packet.to_asm()
            });
            if let Some(e) = fn_err.into_inner() {
                return Err(e);
            }
            packets = out.body;
            functions = out.functions;
            instructions.extend(fn_insns.into_inner());
            for (tag, text) in out.blocks {
                instructions.push(GeneratedInstruction {
                    name: tag,
                    itype: "Block".to_string(),
                    asm_text: text,
                });
            }
        }

        Ok((packets, functions, instructions, candidate_names))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hex_dump::types::{InstructionDef, InstructionSetDump, Operand};

    fn make_simple_db() -> InstructionDb {
        let mut insns = Vec::new();

        let mut add = InstructionDef::new("A2_add".to_string());
        add.itype = "TypeALU32_3op".to_string();
        add.asm_syntax = "$Rd32 = add($Rs32,$Rt32)".to_string();
        add.has_new_value = true;
        add.outs = vec![Operand {
            name: "Rd32".to_string(),
            reg_class: Some("IntRegs".to_string()),
            is_immediate: false,
            imm_type: None,
        }];
        add.ins = vec![
            Operand {
                name: "Rs32".to_string(),
                reg_class: Some("IntRegs".to_string()),
                is_immediate: false,
                imm_type: None,
            },
            Operand {
                name: "Rt32".to_string(),
                reg_class: Some("IntRegs".to_string()),
                is_immediate: false,
                imm_type: None,
            },
        ];
        insns.push(add);

        let mut sub = InstructionDef::new("A2_sub".to_string());
        sub.itype = "TypeALU32_3op".to_string();
        sub.asm_syntax = "$Rd32 = sub($Rt32,$Rs32)".to_string();
        sub.has_new_value = true;
        sub.outs = vec![Operand {
            name: "Rd32".to_string(),
            reg_class: Some("IntRegs".to_string()),
            is_immediate: false,
            imm_type: None,
        }];
        sub.ins = vec![
            Operand {
                name: "Rt32".to_string(),
                reg_class: Some("IntRegs".to_string()),
                is_immediate: false,
                imm_type: None,
            },
            Operand {
                name: "Rs32".to_string(),
                reg_class: Some("IntRegs".to_string()),
                is_immediate: false,
                imm_type: None,
            },
        ];
        insns.push(sub);

        let mut asr = InstructionDef::new("S2_asr_r_r".to_string());
        asr.itype = "TypeS_3op".to_string();
        asr.asm_syntax = "$Rd32 = asr($Rs32,$Rt32)".to_string();
        asr.has_new_value = true;
        asr.outs = vec![Operand {
            name: "Rd32".to_string(),
            reg_class: Some("IntRegs".to_string()),
            is_immediate: false,
            imm_type: None,
        }];
        asr.ins = vec![
            Operand {
                name: "Rs32".to_string(),
                reg_class: Some("IntRegs".to_string()),
                is_immediate: false,
                imm_type: None,
            },
            Operand {
                name: "Rt32".to_string(),
                reg_class: Some("IntRegs".to_string()),
                is_immediate: false,
                imm_type: None,
            },
        ];
        insns.push(asr);

        let dump = InstructionSetDump {
            version: "1.0".to_string(),
            total_parsed: 3,
            provenance: None,
            instructions: insns,
        };
        InstructionDb::from_dump(dump)
    }

    #[test]
    fn test_generate_program() {
        let db = make_simple_db();
        let gen = ProgramGenerator::new(&db);
        let recipe = Recipe {
            num_packets: 5,
            num_iterations: 2,
            seed: 42,
            ..Recipe::default()
        };
        let program = gen.generate(&recipe).unwrap();

        // Verify key labels are present
        assert!(program.assembly.contains("main:"));
        assert!(program.assembly.contains("init:"));
        assert!(program.assembly.contains("body:"));
        assert!(program.assembly.contains("steps:"));
        assert!(program.assembly.contains("test_end:"));
        assert!(program.assembly.contains("mem_region:"));

        // Verify instruction metadata was collected
        assert!(!program.instructions.is_empty());
        assert!(!program.candidate_names.is_empty());
    }

    fn state(name: &str, mode: &str, r0: u32) -> std::sync::Arc<crate::state::ArchivedState> {
        let text =
            format!("mode = \"{mode}\"\n[registers]\nr0 = \"0x{r0:08x}\"\np3_0 = \"0x000000a5\"\n");
        std::sync::Arc::new(crate::state::ArchivedState::from_toml_str(name, &text).unwrap())
    }

    #[test]
    fn a_state_replaces_the_initial_registers_and_sets_the_mode() {
        let db = make_simple_db();
        let gen = ProgramGenerator::new(&db);
        let base = Recipe {
            num_packets: 5,
            seed: 7,
            ..Recipe::default()
        };
        let plain = gen.generate(&base).unwrap().assembly;
        assert!(!plain.contains("Restored state"));
        assert!(plain.contains("{ p0 = cmp.eq(r0,r0) }"));

        let with = Recipe {
            states: vec![state("s", "user", 0xcafe_f00d)],
            ..base.clone()
        };
        let asm = gen.generate(&with).unwrap().assembly;
        assert!(asm.contains("// Restored state: s (mode user)"));
        assert!(asm.contains("{ r0 = ##0xcafef00d }"));
        assert!(asm.contains("{ p3:0 = r0 }"));
        assert!(asm.contains("setbit(r0,#16)"));
        // The predicates come from the state, not from r0-r5.
        assert!(!asm.contains("{ p0 = cmp.eq(r0,r0) }"));
        // Registers the state does not give keep their seed-derived values.
        let r1 = |a: &str| {
            a.lines()
                .find(|l| l.contains("{ r1 = ##0x"))
                .map(String::from)
        };
        assert_eq!(r1(&plain), r1(&asm));
        // The packets themselves are the same: the state has its own RNG.
        let steps =
            |a: &str| a[a.find("steps:").unwrap()..a.find("test_end:").unwrap()].to_string();
        assert_eq!(steps(&plain), steps(&asm));

        // The recipe can override the mode of the archive.
        let sup = Recipe {
            state_mode: Some(crate::state::Mode::Supervisor),
            ..with.clone()
        };
        assert!(!gen.generate(&sup).unwrap().assembly.contains("ssr"));
    }

    #[test]
    fn the_seed_picks_among_the_states() {
        let db = make_simple_db();
        let gen = ProgramGenerator::new(&db);
        let states = vec![state("a", "supervisor", 1), state("b", "guest", 2)];
        let mut seen = std::collections::BTreeSet::new();
        for seed in 0..32 {
            let r = Recipe {
                num_packets: 2,
                seed,
                states: states.clone(),
                ..Recipe::default()
            };
            let asm = gen.generate(&r).unwrap().assembly;
            let again = gen.generate(&r).unwrap().assembly;
            assert_eq!(asm, again);
            seen.insert(
                asm.lines()
                    .find(|l| l.contains("Restored state"))
                    .unwrap()
                    .to_string(),
            );
        }
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn extra_threads_need_the_supervisor_mode() {
        let db = make_simple_db();
        let gen = ProgramGenerator::new(&db);
        let r = Recipe {
            threads: 2,
            states: vec![state("u", "user", 1)],
            ..Recipe::default()
        };
        assert!(gen.generate(&r).is_err());
    }

    #[test]
    fn test_generate_deterministic() {
        let db = make_simple_db();
        let gen = ProgramGenerator::new(&db);
        let recipe = Recipe {
            num_packets: 5,
            seed: 42,
            ..Recipe::default()
        };
        let p1 = gen.generate(&recipe).unwrap();
        let p2 = gen.generate(&recipe).unwrap();
        assert_eq!(p1.assembly, p2.assembly);
    }

    #[test]
    fn test_generate_has_gpr_init() {
        let db = make_simple_db();
        let gen = ProgramGenerator::new(&db);
        let recipe = Recipe::default();
        let program = gen.generate(&recipe).unwrap();
        // Should initialize registers r0 through r27
        assert!(program.assembly.contains("r0 = ##0x"));
        assert!(program.assembly.contains("r27 = ##mem_region"));
    }

    #[test]
    fn hlx_programs_enable_the_unit_and_dump_l_registers() {
        let db = make_simple_db();
        let gen = ProgramGenerator::new(&db);
        let plain = gen.generate(&Recipe::default()).unwrap();
        assert!(!plain.assembly.contains("hlx_dump_all"));
        assert_eq!(plain.extra_words, 0);
        let recipe = Recipe {
            num_packets: 3,
            hlx: true,
            ..Recipe::default()
        };
        let program = gen.generate(&recipe).unwrap();
        assert!(program.assembly.contains("setbit(r0,#28)"));
        assert!(program.assembly.contains("{ call hlx_dump_all }"));
        // HLX memory accesses must be in VTCM.
        assert!(program.assembly.contains("r1 = ##0xd9010000"));
        assert_eq!(program.extra_words, HLX_CRC_WORDS);
    }

    #[test]
    fn dma_programs_have_the_area_and_checksum_it() {
        let db = make_simple_db();
        let gen = ProgramGenerator::new(&db);
        let plain = gen.generate(&Recipe::default()).unwrap();
        assert!(!plain.assembly.contains("dma_area"));
        let mut recipe = Recipe {
            num_packets: 40,
            isa_version: "v81".to_string(),
            ..Recipe::default()
        };
        recipe.synth.blocks = vec!["dma".to_string()];
        let program = gen.generate(&recipe).unwrap();
        assert!(program.assembly.contains("dma_area:"));
        // The area is the fifth checksummed region.
        assert!(program.assembly.contains("{ r0 = ##dma_area }"));
        assert!(program.assembly.contains("##mem_crc+32"));
        // A core without user DMA gets neither the blocks nor the area.
        recipe.isa_version = "v67".to_string();
        let old = gen.generate(&recipe).unwrap();
        assert!(!old.assembly.contains("dma_area"));
        assert!(!old.assembly.contains("dmstart"));
    }

    #[test]
    fn threads_emit_thread_code_and_dump_words() {
        let db = make_simple_db();
        let gen = ProgramGenerator::new(&db);
        let recipe = Recipe {
            num_packets: 3,
            threads: 3,
            ..Recipe::default()
        };
        let program = gen.generate(&recipe).unwrap();
        assert!(program.assembly.contains("thread_main:"));
        assert!(program.assembly.contains("call thread_create"));
        assert_eq!(program.extra_words, 2 * THREAD_DUMP_WORDS + 1);
        let single = gen.generate(&Recipe::default()).unwrap();
        assert!(!single.assembly.contains("thread_main"));
        assert_eq!(single.extra_words, 0);
    }
}

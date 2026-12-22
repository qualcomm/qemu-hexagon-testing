//! HMX (matrix extension) blocks and their VTCM data.
//!
//! HMX multiplies 2 KiB "croutons" of activations by weights held in VTCM,
//! accumulates in internal state, and converts the accumulator to memory
//! through a per-channel scale/bias register set. None of it is reachable from
//! the packet synthesizer: every instruction takes address and range
//! operands in registers with strict formats, so the `hmx` block family builds
//! each sequence itself (clear accumulator, load a bias set, one to three
//! activation/weight multiplies, convert, store) over a fixed VTCM layout.
//!
//! The layout, relative to [`VTCM_HMX_BASE`] (offsets in bytes):
//!
//! | offset | size | use |
//! |---|---|---|
//! | `0x0000` | 8 KiB | activations, four croutons |
//! | `0x2000` | 8 KiB | weights |
//! | `0x4000` | 1 KiB | four bias register images (256 B each) |
//! | `0x4800` | 1 KiB | where `mxmem2(Rs) = bias` stores |
//! | `0x6000` | 8 KiB | convert/accumulator output |
//!
//! `init` copies [`image_words`] over the first part of the window and zeroes
//! the rest, and every checkpoint checksums all [`HMX_SIZE`] bytes.
//!
//! Blocks clobber `r2`..`r9`.

use crate::blocks::Block;
use rand::rngs::StdRng;
use rand::Rng;

/// Where the HMX window starts: VTCM base plus 256 KiB (clear of the
/// gather/scatter window and of the HLX areas).
pub const VTCM_HMX_BASE: u32 = 0xd900_0000 + HMX_OFFSET;
/// Offset of the window from the VTCM base.
pub const HMX_OFFSET: u32 = 0x4_0000;
/// Size of the window in bytes.
pub const HMX_SIZE: usize = 0x8000;
/// Bytes at the start of the window that hold seed data.
pub const IMAGE_BYTES: usize = 0x4400;

const ACT: u32 = 0x0000;
const WGT: u32 = 0x2000;
const BIAS: u32 = 0x4000;
const BIAS_OUT: u32 = 0x4800;
const OUT: u32 = 0x6000;

/// Seed data for the first [`IMAGE_BYTES`] of the window: activations, weights
/// and four bias images.
///
/// Mostly half-precision values with exponents near 1.0 so sums stay finite;
/// one 128-byte chunk in sixteen is raw random bytes (for the fixed point
/// forms and for special values), and each element is occasionally a zero,
/// infinity or NaN.
pub fn image_words(rng: &mut StdRng) -> Vec<u32> {
    let mut words = Vec::with_capacity(IMAGE_BYTES / 4);
    let data_words = (BIAS - ACT) as usize / 4;
    while words.len() < data_words {
        if rng.gen_ratio(1, 16) {
            for _ in 0..32 {
                words.push(rng.gen());
            }
        } else {
            for _ in 0..32 {
                let lo = fp16(rng, 11, 19);
                let hi = fp16(rng, 11, 19);
                words.push(u32::from(lo) | u32::from(hi) << 16);
            }
        }
    }
    // Bias images: one 64-bit entry per output channel. The scale is bits
    // [15:0] with extension [35:32], the output bias bits [31:16] with
    // extension [39:36], the shaping function [42:40], the input bias
    // [63:43].
    while words.len() < IMAGE_BYTES / 4 {
        let scale = if rng.gen_ratio(1, 8) {
            0x3c00
        } else {
            fp16(rng, 12, 18)
        };
        let out_bias = if rng.gen_ratio(1, 3) {
            0
        } else {
            fp16(rng, 8, 17)
        };
        let mut hi = 0u32;
        if rng.gen_ratio(1, 4) {
            hi |= rng.gen_range(0..256);
        }
        if rng.gen_ratio(1, 5) {
            hi |= rng.gen_range(0..8) << 8;
        }
        if rng.gen_ratio(1, 5) {
            hi |= rng.gen_range(0..1u32 << 21) << 11;
        }
        words.push(u32::from(scale) | u32::from(out_bias) << 16);
        words.push(hi);
    }
    words
}

/// A half-precision value with a biased exponent in `lo..hi` and a random
/// sign and mantissa, or (one in 1024) a special value.
fn fp16(rng: &mut StdRng, lo: u16, hi: u16) -> u16 {
    if rng.gen_ratio(1, 1024) {
        return [0x0000, 0x8000, 0x7c00, 0xfc00, 0x7e00, 0x0001, 0x7bff][rng.gen_range(0..7)];
    }
    let sign: u16 = rng.gen_range(0..2);
    let exp = rng.gen_range(lo..hi);
    let man: u16 = rng.gen_range(0..1024);
    sign << 15 | exp << 10 | man
}

/// Spatial mask bits as they appear in `Rt`/`Rs`: mask[4:1] at [10:7] and
/// mask[0] at [1].
pub(crate) fn sm_bits(mask: u32) -> u32 {
    ((mask >> 1) << 7) | ((mask & 1) << 1)
}

fn spatial_mask(rng: &mut StdRng) -> u32 {
    if rng.gen_ratio(2, 3) {
        0b11100
    } else {
        rng.gen_range(0..32)
    }
}

/// How one activation/weight pair is formed.
#[derive(Clone, Copy)]
enum Kind {
    /// `activation.hf` / `weight.hf`.
    Hf,
    /// `activation.ub` / `weight.b`.
    Fxp,
    /// `activation.f8` / `weight.f8`.
    F8,
}

impl Kind {
    fn act(self) -> &'static str {
        match self {
            Kind::Hf => "hf",
            Kind::Fxp => "ub",
            Kind::F8 => "f8",
        }
    }
    fn wgt(self) -> &'static str {
        match self {
            Kind::Hf => "hf",
            Kind::Fxp => "b",
            Kind::F8 => "f8",
        }
    }
    /// Bytes of weights per crouton.
    fn wgt_bytes(self) -> u32 {
        match self {
            Kind::Hf => 2048,
            Kind::Fxp | Kind::F8 => 1024,
        }
    }
}

/// Lines under construction: scalar setup packets and HMX packets.
struct Seq {
    pk: Vec<String>,
}

impl Seq {
    fn set(&mut self, reg: u32, value: u32) {
        self.pk.push(format!("r{} = ##{:#x}", reg, value));
    }
    fn ins(&mut self, text: String) {
        self.pk.push(text);
    }
}

/// One activation/weight multiply (`n` croutons when deep).
fn mac(s: &mut Seq, rng: &mut StdRng, kind: Kind) {
    let deep = rng.gen_ratio(1, 3);
    let n: u32 = if deep { rng.gen_range(1..=3) } else { 1 };
    let single = !deep && rng.gen_ratio(1, 6);
    let cm = matches!(kind, Kind::Fxp) && rng.gen_ratio(1, 4);

    let crouton = rng.gen_range(0..=(4 - n));
    let (start, stop) = if rng.gen_ratio(2, 3) {
        (0, 31)
    } else {
        let a = rng.gen_range(0..32u32);
        let b = rng.gen_range(0..32u32);
        (a.min(b), a.max(b))
    };
    let offset = if rng.gen_ratio(1, 8) {
        sm_bits(rng.gen_range(0..4))
    } else {
        0
    };
    let act_rs = VTCM_HMX_BASE + ACT + 2048 * crouton + (start << 2) + offset;
    let dyc = if deep { n - 1 } else { 0 };
    let act_rt = (dyc << 11) | sm_bits(spatial_mask(rng)) | (stop << 2);

    let wbytes = kind.wgt_bytes() * n;
    let slots = (0x2000 - wbytes) / 128;
    let negate = if rng.gen_ratio(1, 6) { 1 << 5 } else { 0 };
    let wgt_rs = VTCM_HMX_BASE + WGT + 128 * rng.gen_range(0..=slots) + negate;
    let wgt_rt = if rng.gen_ratio(1, 6) { 0 } else { wbytes - 1 };

    s.set(2, act_rs);
    s.set(3, act_rt);
    s.set(4, wgt_rs);
    s.set(5, wgt_rt);
    let mut a = format!("activation.{} = mxmem(r2,r3)", kind.act());
    if deep {
        a.push_str(":deep");
    } else if single && matches!(kind, Kind::Hf | Kind::Fxp) {
        a.push_str(":single");
    }
    if cm {
        a.push_str(":cm");
    }
    let mut w = format!("weight.{} = mxmem(r4,r5)", kind.wgt());
    if deep {
        w.push_str(":deep");
    }
    s.ins(format!("{} ; {}", a, w));
}

/// Load a bias set (`dst`) from one of the four seed images.
fn bias_load(s: &mut Seq, rng: &mut StdRng, dst: u32) {
    let src = rng.gen_range(0..4);
    s.set(6, VTCM_HMX_BASE + BIAS + 256 * src + dst);
    s.ins("bias = mxmem2(r6)".to_string());
}

fn out_slot(rng: &mut StdRng) -> u32 {
    VTCM_HMX_BASE + OUT + 2048 * rng.gen_range(0..4)
}

/// `cvt` operand: bias set, accumulator retention, overflow behavior and
/// rounding position.
fn cvt_rs(rng: &mut StdRng, set: u32) -> u32 {
    let mut v = set << 12;
    if rng.gen_ratio(1, 5) {
        v |= 1;
    }
    if rng.gen_ratio(1, 3) {
        v |= 1 << 6;
    }
    if rng.gen_ratio(1, 3) {
        v |= 1 << 8;
    }
    v
}

/// The accumulator clear that matches `kind`. Every sequence starts with one:
/// hexagon-sim and QEMU disagree about leftover state when the clear or swap
/// is for the other accumulator type.
fn clear(kind: Kind) -> String {
    match kind {
        Kind::Fxp => "mxclracc",
        // f8 products accumulate in the half-precision accumulator, which a
        // plain `mxclracc` leaves alone
        Kind::Hf | Kind::F8 => "mxclracc.hf",
    }
    .to_string()
}

/// A multiply/convert/store sequence.
fn mac_block(rng: &mut StdRng, kind: Kind) -> Block {
    let mut s = Seq { pk: Vec::new() };
    let tag = match kind {
        Kind::Hf => "BLK_hmx_hf",
        Kind::Fxp => "BLK_hmx_fxp",
        Kind::F8 => "BLK_hmx_f8",
    };
    s.ins(clear(kind));
    let set = rng.gen_range(0..4);
    bias_load(&mut s, rng, set);
    for _ in 0..rng.gen_range(1..=3) {
        mac(&mut s, rng, kind);
    }
    let out = out_slot(rng);
    let mask = sm_bits(spatial_mask(rng));
    let mut retained = false;
    match kind {
        Kind::Hf | Kind::F8 => {
            let rs = cvt_rs(rng, set);
            retained = rs & 1 != 0;
            s.set(7, rs);
            s.ins(
                match kind {
                    Kind::Hf => "cvt.hf = acc(r7)",
                    _ => "cvt.f8 = acc(r7)",
                }
                .to_string(),
            );
            s.set(8, out);
            s.set(9, mask);
            let cm = if rng.gen_ratio(1, 5) { ":cm" } else { "" };
            s.ins(match kind {
                Kind::Hf => format!("mxmem(r8,r9){} = cvt", cm),
                _ => "mxmem(r8,r9).f8 = cvt".to_string(),
            });
        }
        Kind::Fxp => {
            s.set(8, out);
            s.set(9, mask);
            if rng.gen_ratio(1, 4) {
                let rs = cvt_rs(rng, set);
                s.set(7, rs);
                s.ins("cvt.ub = acc(r7)".to_string());
                s.ins("mxmem(r8,r9) = cvt".to_string());
            } else {
                let when = if rng.gen_bool(0.5) { "after" } else { "before" };
                let cm = if rng.gen_ratio(1, 4) { ":cm" } else { "" };
                s.ins(format!("mxmem(r8,r9):{}{}:sat.ub = acc", when, cm));
            }
        }
    }
    if rng.gen_ratio(1, 4) {
        s.set(
            6,
            VTCM_HMX_BASE + BIAS_OUT + 256 * rng.gen_range(0..4) + set,
        );
        s.ins("mxmem2(r6) = bias".to_string());
    }
    if retained {
        // A later fixed-point store would clear a retained half-precision
        // accumulator in QEMU and not in hexagon-sim.
        s.ins("mxclracc.hf".to_string());
    }
    block(tag, s)
}

/// Accumulate without converting, then clear or swap, so a following block's
/// convert sees the leftover state.
fn acc_block(rng: &mut StdRng) -> Block {
    let mut s = Seq { pk: Vec::new() };
    let kind = if rng.gen_bool(0.6) {
        Kind::Hf
    } else {
        Kind::Fxp
    };
    s.ins(clear(kind));
    for _ in 0..rng.gen_range(1..=3) {
        mac(&mut s, rng, kind);
    }
    let hf = matches!(kind, Kind::Hf);
    if rng.gen_bool(0.5) {
        // a swap leaves the products in the other accumulator
        s.ins(if hf { "mxswapacc.hf" } else { "mxswapacc" }.to_string());
    }
    s.ins(clear(kind));
    block("BLK_hmx_acc", s)
}

/// Load a bias set and store it back.
fn bias_block(rng: &mut StdRng) -> Block {
    let mut s = Seq { pk: Vec::new() };
    let set = rng.gen_range(0..4);
    bias_load(&mut s, rng, set);
    s.set(
        7,
        VTCM_HMX_BASE + BIAS_OUT + 256 * rng.gen_range(0..4) + set,
    );
    s.ins("mxmem2(r7) = bias".to_string());
    block("BLK_hmx_bias", s)
}

fn block(tag: &str, s: Seq) -> Block {
    // One line per packet, so a failing sequence can be minimized.
    Block {
        tag: tag.to_string(),
        lines: s.pk.iter().map(|p| format!("{{ {} }}", p)).collect(),
    }
}

/// Generate one `hmx` block.
pub fn gen_block(rng: &mut StdRng) -> Block {
    match rng.gen_range(0..12) {
        0..=4 => mac_block(rng, Kind::Hf),
        5..=7 => mac_block(rng, Kind::Fxp),
        8 => mac_block(rng, Kind::F8),
        9 | 10 => acc_block(rng),
        _ => bias_block(rng),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;

    #[test]
    fn image_fills_the_seed_area() {
        let w = image_words(&mut StdRng::seed_from_u64(1));
        assert_eq!(w.len(), IMAGE_BYTES / 4);
    }

    #[test]
    fn blocks_stay_inside_the_window_and_are_aligned() {
        for seed in 0..2000 {
            let b = gen_block(&mut StdRng::seed_from_u64(seed));
            for packet in b.lines.iter().map(|l| l.trim_start_matches("{ ")) {
                let Some(rest) = packet.strip_prefix("r") else {
                    continue;
                };
                let (reg, value) = rest.split_once(" = ##0x").unwrap();
                let v = u32::from_str_radix(value.trim_end_matches(" }").trim(), 16).unwrap();
                match reg {
                    // addresses (activation, weight, bias, output)
                    "2" | "4" | "6" | "8" => {
                        assert!(v >= VTCM_HMX_BASE, "{:?}", b.lines);
                        assert!(v - VTCM_HMX_BASE < HMX_SIZE as u32, "{:?}", b.lines);
                    }
                    _ => {}
                }
                if reg == "8" {
                    assert_eq!(v % 2048, 0, "{:?}", b.lines);
                }
            }
        }
    }
}
